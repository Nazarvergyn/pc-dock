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
    thread: Option<JoinHandle<Result<Option<PathBuf>, String>>>,
}

struct FrameWatch<'a>(&'a dyn Backend, u32);

impl Drop for FrameWatch<'_> {
    fn drop(&mut self) {
        self.0.release(self.1);
    }
}

/// Записывает JPEG-кадры сразу в контейнер AVI/MJPEG.
pub fn start(backend: Arc<dyn Backend>, phone: u32, fps: f64, dir: &Path) -> Recorder {
    let path = dir.join(format!("rec-{phone}.avi"));
    let stop = Arc::new(AtomicBool::new(false));
    let worker_stop = stop.clone();
    let thread = std::thread::Builder::new()
        .name(format!("rec-{phone}"))
        .spawn(move || {
            let period = Duration::try_from_secs_f64(1.0 / fps).map_err(|e| e.to_string())?;
            backend.acquire(phone)?;
            let _watch = FrameWatch(backend.as_ref(), phone);
            let deadline = Instant::now() + MAX_RECORDING_DURATION;
            let (mut last_seq, mut next, mut avi) = (None, Instant::now(), None);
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
                    if avi.is_none() {
                        let Some((width, height)) = crate::jpeg::jpeg_size(&frame.jpeg) else { continue };
                        if width == 0 || height == 0 {
                            continue;
                        }
                        avi = Some(Avi::create(
                            &path,
                            width as u16,
                            height as u16,
                            period,
                            MAX_RECORDING_BYTES,
                        )?);
                    }
                    if !avi.as_mut().unwrap().frame(&frame.jpeg)? {
                        log::info!("запись телефона {phone} достигла предела размера");
                        break;
                    }
                    next = now + period;
                }
                Ok(())
            })();
            let frames = write_result.and_then(|()| avi.map_or(Ok(0), Avi::finish));
            match frames {
                Ok(n) if n > 0 => Ok(Some(path)),
                Ok(_) => {
                    let _ = fs::remove_file(&path);
                    Ok(None)
                }
                Err(e) => {
                    let _ = fs::remove_file(&path);
                    Err(e.to_string())
                }
            }
        })
        .ok();
    Recorder { stop, thread }
}

impl Recorder {
    pub fn finish(mut self) -> Result<Option<PathBuf>, String> {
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
