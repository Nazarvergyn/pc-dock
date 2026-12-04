//! Windows: блокирующая локальная труба с отменой.
//!
//! Раньше обе стороны работали в режиме `PIPE_NOWAIT` и опрашивали трубу со сном 5 мс. `interprocess`
//! создаёт канал с буфером 512 байт, а в `PIPE_NOWAIT` `WriteFile` кладёт только то, что влезает в буфер, —
//! получалось 30–100 КБ/с, и первый большой пакет (кадр после `Watch`, крупный ответ, `FilePut`) не успевал
//! за 5 с: писатель сдавался, соединение рвалось.
//!
//! Теперь труба блокирующая: `interprocess` открывает её с `FILE_FLAG_OVERLAPPED` и ждёт каждую операцию
//! (`ReadFileEx`/`WriteFileEx`), поэтому чтение и запись на копиях дескриптора идут одновременно, а запись
//! целого пакета — одна операция. Таймаутов у такой трубы нет, поэтому каждая операция идёт через [`PipeGate`]:
//! общий сторож раз в 100 мс отменяет (`CancelIoEx`) операцию закрытого затвора, затвора, чьё соединение
//! больше не живо, и операцию дольше заданного срока.

use std::io::{self, Read, Write};
use std::os::windows::io::{AsHandle, AsRawHandle};
use std::sync::{Arc, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use interprocess::local_socket;

const WATCH_TICK: Duration = Duration::from_millis(100);

/// Проверка «соединение ещё живо» для сторожа.
pub type Alive = Box<dyn Fn() -> bool + Send + Sync>;

#[derive(Default)]
struct GateState {
    closed: bool,
    /// Когда началась текущая операция; `None` — операции нет и дескриптор трогать нельзя.
    busy_since: Option<Instant>,
    timed_out: bool,
}

/// Затвор одного дескриптора трубы: следит за текущей операцией и умеет её отменить.
pub struct PipeGate {
    state: Mutex<GateState>,
    handle: usize,
    limit: Option<Duration>,
    alive: Option<Alive>,
}

impl PipeGate {
    /// Закрывает затвор: текущая операция отменяется, новые сразу завершаются.
    pub fn close(&self) {
        let mut st = self.state.lock().unwrap();
        st.closed = true;
        self.cancel_locked(&st);
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    fn cancel_locked(&self, st: &GateState) {
        if st.busy_since.is_some() {
            // SAFETY: операция идёт, значит владелец дескриптора (`GatedPipe`) жив и ждёт её под этим же
            // замком при выходе; отмена несуществующей операции безвредна.
            unsafe {
                windows_sys::Win32::System::IO::CancelIoEx(self.handle as _, std::ptr::null());
            }
        }
    }

    fn enter(&self) -> io::Result<()> {
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        st.busy_since = Some(Instant::now());
        Ok(())
    }

    fn leave(&self, result: io::Result<usize>) -> io::Result<usize> {
        let mut st = self.state.lock().unwrap();
        st.busy_since = None;
        if st.timed_out {
            return Err(io::ErrorKind::TimedOut.into());
        }
        if st.closed && result.is_err() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        result
    }

    /// Шаг сторожа: закрывает затвор мёртвого соединения и отменяет зависшую операцию.
    /// Отмену повторяем на каждом шаге: она могла прийти раньше, чем операция успела начаться.
    fn watch(&self) {
        let alive = self.alive.as_ref().is_none_or(|alive| alive());
        let mut st = self.state.lock().unwrap();
        if !alive {
            st.closed = true;
        }
        if let (Some(limit), Some(since)) = (self.limit, st.busy_since) {
            if since.elapsed() >= limit {
                st.timed_out = true;
                st.closed = true;
            }
        }
        if st.closed {
            self.cancel_locked(&st);
        }
    }
}

/// Сторона трубы (чтение или запись) под затвором. Для чтения и записи — разные копии дескриптора.
pub struct GatedPipe {
    stream: local_socket::Stream,
    gate: Arc<PipeGate>,
}

impl GatedPipe {
    /// `limit` — предельная длительность одной операции (для записи); `alive` — пока `false` не вернёт,
    /// соединение живо (для сервера: стоп, простой, закрытый ящик).
    pub fn new(stream: local_socket::Stream, limit: Option<Duration>, alive: Option<Alive>) -> Self {
        let local_socket::Stream::NamedPipe(pipe) = &stream;
        let handle = pipe.as_handle().as_raw_handle() as usize;
        let gate = Arc::new(PipeGate { state: Mutex::default(), handle, limit, alive });
        register(&gate);
        Self { stream, gate }
    }

    pub fn gate(&self) -> Arc<PipeGate> {
        self.gate.clone()
    }
}

impl Read for GatedPipe {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.gate.enter()?;
        let result = self.stream.read(dst);
        self.gate.leave(result)
    }
}

impl Write for GatedPipe {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.gate.enter()?;
        let result = self.stream.write(data);
        self.gate.leave(result)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Drop for GatedPipe {
    fn drop(&mut self) {
        self.gate.close();
    }
}

static GATES: Mutex<Vec<Weak<PipeGate>>> = Mutex::new(Vec::new());

fn register(gate: &Arc<PipeGate>) {
    let mut gates = GATES.lock().unwrap();
    let start = gates.is_empty();
    gates.push(Arc::downgrade(gate));
    if start {
        // Сторож живёт, пока есть затворы; последний ушедший затвор его останавливает.
        let _ = thread::Builder::new().name("pipe-watch".into()).spawn(|| loop {
            thread::sleep(WATCH_TICK);
            let live: Vec<Arc<PipeGate>> = {
                let mut gates = GATES.lock().unwrap();
                gates.retain(|g| g.strong_count() > 0);
                if gates.is_empty() {
                    return;
                }
                gates.iter().filter_map(Weak::upgrade).collect()
            };
            for gate in live {
                gate.watch();
            }
        });
    }
}
