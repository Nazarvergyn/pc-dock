//! Запись экрана прогона и журналы телефона как вложения прогона.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde_json::json;

use crate::avi::Avi;
use crate::backend::Backend;
use crate::events::Sink;

const MAX_RECORDING_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RECORDING_DURATION: Duration = Duration::from_secs(15 * 60);

/// Идущая запись одного телефона.
pub struct Recorder {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<Result<(Vec<PathBuf>, Option<String>), String>>>,
}

struct FrameWatch<'a>(&'a dyn Backend, u32);

impl Drop for FrameWatch<'_> {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

/// Записывает JPEG-кадры сразу в контейнер AVI/MJPEG.
pub fn start(backend: Arc<dyn Backend>, phone: u32, fps: f64, dir: &Path) -> Recorder {
    let dir = dir.to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name(format!("rec-{phone}"))
        .spawn(move || {
            let period = Duration::try_from_secs_f64(1.0 / fps).map_err(|e| e.to_string())?;
            if period.is_zero() || period > MAX_RECORDING_DURATION {
                return Err("частота кадров выходит за пределы записи".into());
            }
            backend.acquire(phone)?;
            let _watch = FrameWatch(backend.as_ref(), phone);
            let deadline = Instant::now() + MAX_RECORDING_DURATION;
            let (mut last_seq, mut next, mut avi) = (None, Instant::now(), None::<Avi>);
            let mut previous = None::<Arc<Vec<u8>>>;
            let mut dimensions = None;
            let mut paths = Vec::new();
            let mut remaining_bytes = MAX_RECORDING_BYTES;
            let mut path = dir.join(format!("rec-{phone}.avi"));
            let write_result = (|| -> std::io::Result<()> {
                while !worker_stop.load(Ordering::Acquire) {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        log::info!("запись телефона {phone} достигла предела длительности");
                        break;
                    }
                    let Some(frame) =
                        backend.wait_frame(phone, last_seq, remaining.min(Duration::from_millis(500)))
                    else {
                        continue;
                    };
                    last_seq = Some(frame.seq);
                    let now = Instant::now();
                    if now < next {
                        continue;
                    }
                    let Some((width, height)) = crate::jpeg::jpeg_size(&frame.jpeg) else { continue };
                    if width == 0 || height == 0 || width > u16::MAX as u32 || height > u16::MAX as u32 {
                        continue;
                    }
                    if let (Some(video), Some(jpeg)) = (&mut avi, &previous) {
                        while next + period <= now {
                            if !video.frame(jpeg)? {
                                return Ok(());
                            }
                            next += period;
                        }
                    } else {
                        next = now;
                    }
                    if dimensions.is_some_and(|size| size != (width, height)) {
                        let video = avi.take().unwrap();
                        if video.finish()? > 0 {
                            paths.push(path.clone());
                            remaining_bytes = remaining_bytes.saturating_sub(fs::metadata(&path)?.len());
                        } else {
                            let _ = fs::remove_file(&path);
                        }
                        if remaining_bytes < 256 {
                            return Ok(());
                        }
                        path = dir.join(format!("rec-{phone}-{}.avi", paths.len() + 1));
                    }
                    if avi.is_none() {
                        dimensions = Some((width, height));
                        avi = Some(Avi::create(
                            &path,
                            width as u16,
                            height as u16,
                            period,
                            remaining_bytes,
                        )?);
                    }
                    let video = avi.as_mut().unwrap();
                    if !video.frame(&frame.jpeg)? {
                        log::info!("запись телефона {phone} достигла предела размера");
                        break;
                    }
                    previous = Some(frame.jpeg);
                    next += period;
                }
                if let (Some(video), Some(jpeg)) = (&mut avi, &previous) {
                    let end = Instant::now().min(deadline);
                    while next < end {
                        if !video.frame(jpeg)? {
                            break;
                        }
                        next += period;
                    }
                }
                Ok(())
            })();
            let frames = write_result.and_then(|()| avi.map_or(Ok(0), Avi::finish));
            match frames {
                Ok(n) if n > 0 => {
                    paths.push(path);
                    Ok((paths, None))
                }
                Ok(_) => {
                    if paths.last() != Some(&path) {
                        let _ = fs::remove_file(&path);
                    }
                    Ok((paths, None))
                }
                Err(error) => {
                    if paths.last() != Some(&path) {
                        let _ = fs::remove_file(&path);
                    }
                    Ok((paths, Some(error.to_string())))
                }
            }
        })
        .ok();
    Recorder { stop, thread }
}

impl Recorder {
    pub fn finish(self) -> Result<Option<PathBuf>, String> {
        let (paths, error) = self.finish_segments()?;
        match error {
            Some(error) => Err(format!("{error}; завершённые сегменты: {paths:?}")),
            None => Ok(paths.into_iter().next()),
        }
    }

    pub fn finish_segments(mut self) -> Result<(Vec<PathBuf>, Option<String>), String> {
        self.stop.store(true, Ordering::Release);
        let thread = self.thread.take().ok_or("не удалось запустить запись экрана")?;
        thread.join().map_err(|_| "поток записи экрана аварийно завершился")?
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
    }
}

/// `logcat` телефона и `ExitInfo` по пакетам: файлы в папке прогона. Сбой одного не мешает остальным.
pub fn save_device_logs(
    backend: &dyn Backend,
    phone: u32,
    packages: &[String],
    dir: &Path,
    sink: &Arc<dyn Sink>,
) {
    let save = |name: String, op: serde_json::Value| match backend.device(phone, op) {
        Ok(v) => {
            let text = v["text"].as_str().unwrap_or("");
            if let Err(e) = fs::write(dir.join(&name), text) {
                sink.emit("log", json!({"level": "warn", "text": format!("{name}: {e}")}));
            }
        }
        Err(e) => sink.emit("log", json!({"level": "warn", "text": format!("телефон {phone}: {name}: {e}")})),
    };
    save(format!("phone-{phone}-logcat.txt"), json!({"op": "Logcat", "lines": 2000}));
    for p in packages {
        if p.starts_with('.')
            || !p.contains('.')
            || p.len() > 90
            || !p.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
        {
            sink.emit("log", json!({"level": "warn", "text": "ExitInfo: недопустимое имя пакета"}));
            continue;
        }
        save(format!("phone-{phone}-exit-{p}.txt"), json!({"op": "ExitInfo", "package": p}));
    }
}
