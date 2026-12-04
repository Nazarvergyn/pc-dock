//! Клиент протокола демонов PC Dock (`pcdockd`, `pcdock-autod`) для Rust: TCP и локальная труба.
//!
//! ```no_run
//! use pcdock_client::Client;
//! use serde_json::json;
//!
//! let client = Client::connect_tcp("127.0.0.1:9001", None)?;
//! let phones = client.request(json!({"op": "List"}))?;          // ответ с тем же id
//! client.request(json!({"op": "Watch", "phone": 1, "fps": 2}))?;
//! let events = client.take_events().unwrap();
//! while let Ok(msg) = events.recv() { /* события JSON */ }
//! # Ok::<(), pcdock_client::Error>(())
//! ```

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use interprocess::local_socket::{traits::Stream as _, GenericNamespaced, Stream as LocalStream, ToNsName};
use interprocess::TryClone;
use pcdock_net::{envelope, KIND_JSON, MAX_PACKET_SIZE};
use serde_json::{json, Value};

/// Версия протокола, с которой умеет работать клиент.
pub const PROTOCOL_VERSION: u64 = 1;

/// Тип бинарного пакета: видеокадр (см. `daemon.md`).
pub const KIND_VIDEO: u8 = 1;
/// Тип бинарного пакета: звук.
pub const KIND_AUDIO: u8 = 2;
/// Тип бинарного пакета: данные файла.
pub const KIND_FILE: u8 = 3;
/// Тип бинарного пакета: вложение прогона.
pub const KIND_ARTIFACT: u8 = 4;

/// Часть вложения из ответа `Artifact` с `chunked: true`.
pub struct ArtifactChunk<'a> {
    pub name: &'a str,
    pub offset: u64,
    pub data: &'a [u8],
}

impl<'a> ArtifactChunk<'a> {
    pub fn parse(payload: &'a [u8]) -> Option<Self> {
        let name_end = 1 + usize::from(*payload.first()?);
        let offset_end = name_end + 8;
        Some(Self {
            name: std::str::from_utf8(payload.get(1..name_end)?).ok()?,
            offset: u64::from_le_bytes(payload.get(name_end..offset_end)?.try_into().ok()?),
            data: payload.get(offset_end..)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Error {
    /// Ошибка соединения.
    Io(String),
    /// Сервер прислал неожиданное.
    Protocol(String),
    /// Сервер ответил ошибкой на запрос.
    Remote(String),
    /// Ответ не пришёл вовремя.
    Timeout,
    /// Соединение закрыто.
    Closed,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => write!(f, "ошибка соединения: {e}"),
            Self::Protocol(e) => write!(f, "ошибка протокола: {e}"),
            Self::Remote(e) => write!(f, "сервер: {e}"),
            Self::Timeout => write!(f, "ответ не пришёл вовремя"),
            Self::Closed => write!(f, "соединение закрыто"),
        }
    }
}

impl std::error::Error for Error {}

/// Видеокадр из бинарного пакета.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VideoFrame {
    pub phone: u32,
    /// Порядковый номер кадра телефона: пропуск значит потерю.
    pub seq: u64,
    pub codec: u8,
    pub key: bool,
    pub pts_us: u64,
    pub jpeg: Vec<u8>,
}

impl VideoFrame {
    /// Разбирает нагрузку видеопакета (без байта типа).
    pub fn parse(payload: &[u8]) -> Option<Self> {
        if payload.len() < 22 {
            return None;
        }
        Some(Self {
            phone: u32::from_le_bytes(payload[0..4].try_into().ok()?),
            seq: u64::from_le_bytes(payload[4..12].try_into().ok()?),
            codec: payload[12],
            key: payload[13] != 0,
            pts_us: u64::from_le_bytes(payload[14..22].try_into().ok()?),
            jpeg: payload[22..].to_vec(),
        })
    }
}

/// Бинарный пакет сервера: тип и нагрузка.
pub type Binary = (u8, Vec<u8>);

/// Сообщения соединения в порядке доставки, без ответов на запросы.
pub enum Received {
    Event(Value),
    Binary(u8, Vec<u8>),
    Closed,
}

type ReceiveHandler = Arc<dyn Fn(Received) + Send + Sync>;

// Оба ограничения применяются до доставки в очереди SDK.
const JSON_INBOX_PACKETS: usize = 16;
const BINARY_INBOX_PACKETS: usize = 4;

struct TcpWriter(TcpStream);

impl Write for TcpWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Drop for TcpWriter {
    fn drop(&mut self) {
        let _ = self.0.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(unix)]
struct UnixWriter(LocalStream);

#[cfg(unix)]
impl Write for UnixWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.write(data)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(unix)]
impl Drop for UnixWriter {
    fn drop(&mut self) {
        let LocalStream::UdSocket(socket) = &self.0;
        let _ = socket.inner().shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(windows)]
struct PipeReader(LocalStream, Arc<std::sync::atomic::AtomicBool>);

#[cfg(windows)]
impl Read for PipeReader {
    fn read(&mut self, data: &mut [u8]) -> std::io::Result<usize> {
        while !self.1.load(Ordering::Acquire) {
            match pcdock_net::read_nonblocking_pipe(&mut self.0, data) {
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5));
                }
                result => return result,
            }
        }
        Ok(0)
    }
}

#[cfg(windows)]
struct PipeWriter(LocalStream, Arc<std::sync::atomic::AtomicBool>);

#[cfg(windows)]
impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.0.write(data)
    }

    fn write_all(&mut self, mut data: &[u8]) -> std::io::Result<()> {
        let end = std::time::Instant::now() + Duration::from_secs(5);
        while !data.is_empty() {
            if std::time::Instant::now() >= end {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            match self.write(data) {
                Ok(0) => thread::sleep(Duration::from_millis(5)),
                Ok(n) => data = &data[n..],
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(5)),
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for PipeWriter {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Release);
    }
}

type Writer = Arc<Mutex<Option<Box<dyn Write + Send>>>>;

type ReplyHandler = Box<dyn FnOnce(&Value) + Send>;
type Pending = Arc<Mutex<HashMap<u64, (SyncSender<Value>, Option<ReplyHandler>)>>>;

struct Inner {
    write: Writer,
    pending: Pending,
    receive: Arc<Mutex<Option<ReceiveHandler>>>,
    next_id: AtomicU64,
    hello: Value,
    closed: Arc<std::sync::atomic::AtomicBool>,
}

/// Соединение с демоном. Дёшево копируется.
#[derive(Clone)]
pub struct Client {
    inner: Arc<Inner>,
    events: Arc<Mutex<Option<Receiver<Value>>>>,
    binary: Arc<Mutex<Option<Receiver<Binary>>>>,
    event_reader: Arc<std::sync::atomic::AtomicBool>,
}

impl Client {
    /// Подключается по TCP. `token` — пароль демона, если он задан.
    pub fn connect_tcp(addr: &str, token: Option<&str>) -> Result<Self, Error> {
        let stream = TcpStream::connect(addr).map_err(|e| Error::Io(e.to_string()))?;
        let _ = stream.set_nodelay(true);
        stream.set_write_timeout(Some(Duration::from_secs(5))).map_err(|e| Error::Io(e.to_string()))?;
        let mut reader = stream.try_clone().map_err(|e| Error::Io(e.to_string()))?;
        let hello = read_hello(|remaining, bytes| {
            reader.set_read_timeout(Some(remaining))?;
            reader.read(bytes)
        })?;
        reader.set_read_timeout(None).map_err(|e| Error::Io(e.to_string()))?;
        Self::start(Box::new(reader), Box::new(TcpWriter(stream)), hello, token)
    }

    /// Подключается к локальной трубе (имя как у `pcdockd --local`).
    pub fn connect_local(name: &str, token: Option<&str>) -> Result<Self, Error> {
        let ns = name.to_ns_name::<GenericNamespaced>().map_err(|e| Error::Io(format!("{e:?}")))?;
        let stream = LocalStream::connect(ns).map_err(|e| Error::Io(e.to_string()))?;
        #[cfg(windows)]
        stream.set_nonblocking(true).map_err(|e| Error::Io(e.to_string()))?;
        #[cfg(unix)]
        stream.set_send_timeout(Some(Duration::from_secs(5))).map_err(|e| Error::Io(e.to_string()))?;
        let mut reader = stream.try_clone().map_err(|e| Error::Io(e.to_string()))?;
        #[cfg(windows)]
        let hello = read_hello(|_, bytes| pcdock_net::read_nonblocking_pipe(&mut reader, bytes))?;
        #[cfg(unix)]
        let hello = read_hello(|remaining, bytes| {
            reader.set_recv_timeout(Some(remaining))?;
            reader.read(bytes)
        })?;
        #[cfg(unix)]
        reader.set_recv_timeout(None).map_err(|e| Error::Io(e.to_string()))?;
        #[cfg(windows)]
        {
            let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
            Self::start(Box::new(PipeReader(reader, closed.clone())), Box::new(PipeWriter(stream, closed)), hello, token)
        }
        #[cfg(unix)]
        Self::start(Box::new(reader), Box::new(UnixWriter(stream)), hello, token)
    }

    fn start(
        mut reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        hello: Value,
        token: Option<&str>,
    ) -> Result<Self, Error> {
        let version = hello["protocol"].as_u64().unwrap_or(0);
        if version != PROTOCOL_VERSION {
            return Err(Error::Protocol(format!(
                "версия протокола сервера {version}, клиент знает {PROTOCOL_VERSION}"
            )));
        }

        let pending: Pending = Arc::new(Mutex::new(HashMap::new()));
        let (events_tx, events_rx) = mpsc::sync_channel::<Value>(JSON_INBOX_PACKETS);
        let (bin_tx, bin_rx) = mpsc::sync_channel::<Binary>(BINARY_INBOX_PACKETS);
        let event_reader = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let write: Writer = Arc::new(Mutex::new(Some(writer)));
        let receive: Arc<Mutex<Option<ReceiveHandler>>> = Arc::new(Mutex::new(None));
        let closed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        {
            let (pending, closed, receive) = (pending.clone(), closed.clone(), receive.clone());
            let handler = move || receive.lock().unwrap().clone();
            let (event_reader, write) = (event_reader.clone(), Arc::downgrade(&write));
            thread::Builder::new()
                .name("pcdock-client-read".into())
                .spawn(move || {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        while let Ok((kind, body)) = read_packet(&mut reader) {
                            if kind != KIND_JSON {
                                if let Some(handle) = handler() {
                                    handle(Received::Binary(kind, body));
                                } else if matches!(kind, KIND_ARTIFACT | KIND_FILE) {
                                    if !send_reliable(&bin_tx, (kind, body)) {
                                        break;
                                    }
                                } else {
                                    // Медленный потребитель кадров пропускает устаревшие данные.
                                    let _ = bin_tx.try_send((kind, body));
                                }
                                continue;
                            }
                            if body.len() > pcdock_net::MAX_JSON_PACKET {
                                break;
                            }
                            let Ok(v) = serde_json::from_slice::<Value>(&body) else { continue };
                            if let Some(id) = v.get("id").and_then(Value::as_u64) {
                                let waiting = pending.lock().unwrap().remove(&id);
                                if let Some((tx, on_reply)) = waiting {
                                    if let Some(on_reply) = on_reply {
                                        on_reply(&v);
                                    }
                                    let _ = tx.send(v);
                                    continue;
                                }
                            }
                            if let Some(handle) = handler() {
                                handle(Received::Event(v));
                            } else if let Err(mpsc::TrySendError::Full(_)) = events_tx.try_send(v) {
                                if event_reader.load(Ordering::Acquire) {
                                    break;
                                }
                            }
                        }
                    }));
                    closed.store(true, Ordering::SeqCst);
                    // Все ждущие получают отказ: отправитель отпускается.
                    pending.lock().unwrap().clear();
                    if let Some(write) = write.upgrade() {
                        write.lock().unwrap().take();
                    }
                    if let Some(handle) = handler() {
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(Received::Closed)));
                    }
                })
                .map_err(|e| Error::Io(e.to_string()))?;
        }
        let client = Self {
            inner: Arc::new(Inner {
                write,
                pending,
                receive,
                next_id: AtomicU64::new(1),
                hello,
                closed,
            }),
            events: Arc::new(Mutex::new(Some(events_rx))),
            binary: Arc::new(Mutex::new(Some(bin_rx))),
            event_reader,
        };
        if let Some(t) = token {
            client.request(json!({"op": "Auth", "token": t}))?;
        }
        Ok(client)
    }

    /// Приветствие сервера (`{"ev":"Hello","protocol":…,"server":…}`).
    pub fn hello(&self) -> &Value {
        &self.inner.hello
    }

    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Отправляет команду без ожидания ответа (без `id`).
    pub fn send(&self, msg: Value) -> Result<(), Error> {
        self.write(&msg)
    }

    fn write(&self, msg: &Value) -> Result<(), Error> {
        self.send_binary(KIND_JSON, msg.to_string().as_bytes())
    }

    /// Отправляет бинарный пакет (например, данные файла).
    pub fn send_binary(&self, kind: u8, payload: &[u8]) -> Result<(), Error> {
        let mut writer = self.inner.write.lock().unwrap();
        self.write_locked(&mut writer, kind, payload)
    }

    fn write_locked(&self, writer: &mut Option<Box<dyn Write + Send>>, kind: u8, payload: &[u8]) -> Result<(), Error> {
        if self.is_closed() {
            return Err(Error::Closed);
        }
        if payload.len() >= MAX_PACKET_SIZE {
            return Err(Error::Protocol("пакет превышает 32 МиБ".into()));
        }
        let w = writer.as_mut().ok_or(Error::Closed)?;
        if let Err(error) = w.write_all(&envelope(kind, payload)).and_then(|_| w.flush()) {
            self.inner.closed.store(true, Ordering::SeqCst);
            writer.take();
            self.inner.pending.lock().unwrap().clear();
            return Err(Error::Io(error.to_string()));
        }
        Ok(())
    }

    /// Запрос с ответом. Назначает `id` и выбирает срок по операции.
    pub fn request(&self, msg: Value) -> Result<Value, Error> {
        let timeout = operation_timeout(&msg);
        self.request_timeout(msg, timeout)
    }

    pub fn request_timeout(&self, msg: Value, timeout: Duration) -> Result<Value, Error> {
        self.request_inner(msg, timeout, None, &|| false, &|_| {})
    }

    pub fn request_until(
        &self,
        msg: Value,
        cancelled: &dyn Fn() -> bool,
        abandon: &dyn Fn(u64),
    ) -> Result<Value, Error> {
        let timeout = operation_timeout(&msg);
        self.request_inner(msg, timeout, None, cancelled, abandon)
    }

    /// Вызывает обработчик ответа в потоке чтения до следующих пакетов.
    /// Обработчик должен завершиться без ожидания ответов клиента.
    pub fn request_with_reply(
        &self,
        msg: Value,
        handler: impl FnOnce(&Value) + Send + 'static,
    ) -> Result<Value, Error> {
        let timeout = operation_timeout(&msg);
        self.request_inner(msg, timeout, Some(Box::new(handler)), &|| false, &|_| {})
    }

    /// Прерывает ожидание ответа. При уходе без ответа передаёт номер отправленного запроса.
    pub fn request_with_reply_until(
        &self,
        msg: Value,
        handler: impl FnOnce(&Value) + Send + 'static,
        cancelled: &dyn Fn() -> bool,
        abandon: &dyn Fn(u64),
    ) -> Result<Value, Error> {
        let timeout = operation_timeout(&msg);
        self.request_inner(msg, timeout, Some(Box::new(handler)), cancelled, abandon)
    }

    fn request_inner(
        &self,
        mut msg: Value,
        timeout: Duration,
        handler: Option<ReplyHandler>,
        cancelled: &dyn Fn() -> bool,
        abandon: &dyn Fn(u64),
    ) -> Result<Value, Error> {
        let started = Instant::now();
        let wire_timeout = msg["pcdock_timeout_ms"].as_u64().map(Duration::from_millis);
        let timeout = wire_timeout.map_or(timeout, |wire| timeout.min(wire));
        let expired = || cancelled() || started.elapsed() >= timeout;
        if expired() {
            return Err(Error::Timeout);
        }
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let obj = msg.as_object_mut().ok_or_else(|| Error::Protocol("запрос должен быть объектом".into()))?;
        obj.insert("id".into(), id.into());
        let has_handler = handler.is_some();
        let (tx, rx) = mpsc::sync_channel::<Value>(1);
        {
            let mut writer = loop {
                if expired() {
                    return Err(Error::Timeout);
                }
                match self.inner.write.try_lock() {
                    Ok(writer) => break writer,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        thread::sleep(timeout.saturating_sub(started.elapsed()).min(Duration::from_millis(5)));
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => return Err(Error::Closed),
                }
            };
            if wire_timeout.is_some() {
                msg["pcdock_timeout_ms"] = (timeout.saturating_sub(started.elapsed()).as_millis() as u64).into();
            }
            let payload = msg.to_string();
            if expired() {
                return Err(Error::Timeout);
            }
            self.inner.pending.lock().unwrap().insert(id, (tx, handler));
            if let Err(error) = self.write_locked(&mut writer, KIND_JSON, payload.as_bytes()) {
                self.inner.pending.lock().unwrap().remove(&id);
                return Err(error);
            }
        }
        let reply = loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            if cancelled() || remaining.is_zero() {
                let was_pending = self.inner.pending.lock().unwrap().remove(&id).is_some();
                if !was_pending && !has_handler {
                    if let Ok(reply) = rx.try_recv() {
                        break reply;
                    }
                }
                if !was_pending && has_handler {
                    // Читатель уже обрабатывает принятый ответ, включая регистрацию потоков данных.
                    if let Ok(reply) = rx.recv_timeout(Duration::from_secs(5)) {
                        break reply;
                    }
                }
                abandon(id);
                return Err(Error::Timeout);
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(100))) {
                Ok(reply) => break reply,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(Error::Closed),
            }
        };
        if reply["ev"] == "Error" {
            return Err(Error::Remote(reply["detail"].as_str().unwrap_or("").to_string()));
        }
        Ok(reply)
    }

    /// Заменяет отдельные очереди обработчиком новых сообщений в порядке доставки.
    /// Обработчик вызывается в потоке чтения и не должен ждать ответов клиента.
    pub fn receive_in_order(&self, handle: impl Fn(Received) + Send + Sync + 'static) {
        *self.inner.receive.lock().unwrap() = Some(Arc::new(handle));
    }

    /// Забирает очередь JSON один раз. До подписки хранится только её начальный буфер.
    /// После подписки переполнение очереди закрывает соединение.
    pub fn take_events(&self) -> Option<Receiver<Value>> {
        let receiver = self.events.lock().unwrap().take()?;
        self.event_reader.store(true, Ordering::Release);
        Some(receiver)
    }

    /// Забирает очередь бинарных пакетов один раз. Видео и звук могут пропускаться.
    /// Если потребитель надёжных данных не освобождает место, соединение закрывается.
    pub fn take_binary(&self) -> Option<Receiver<Binary>> {
        self.binary.lock().unwrap().take()
    }
}

fn send_reliable(tx: &SyncSender<Binary>, mut packet: Binary) -> bool {
    let end = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match tx.try_send(packet) {
            Ok(()) | Err(mpsc::TrySendError::Disconnected(_)) => return true,
            Err(mpsc::TrySendError::Full(value)) => packet = value,
        }
        if std::time::Instant::now() >= end {
            return false;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn operation_timeout(msg: &Value) -> Duration {
    let seconds = match msg["op"].as_str() {
        Some("InstallApk" | "CompanionInstall") => 360,
        Some("AppInfo") => 300,
        Some("Stop") => 300,
        Some("SyncRunSettings" | "GetRunSetting" | "RestoreRunSetting" | "SetWifi" | "StayAwake" | "SetMobileData"
            | "SetMobileDataScoped" | "SetAirplaneMode") => 150,
        Some("Logcat" | "DeviceInfo" | "DeviceStats" | "MobileNetworkInfo" | "RecordStart" | "FileGet" | "FilePut") => 60,
        Some("WaitFor") => (msg["timeout"].as_f64().unwrap_or(10.0).clamp(0.0, 120.0).ceil() as u64) + 40,
        Some("UiDump" | "UiFind" | "UiElements" | "UiAt" | "UiFocused" | "SystemDialog") => 40,
        _ => 10,
    };
    Duration::from_secs(seconds)
}

fn read_hello(mut read: impl FnMut(Duration, &mut [u8]) -> std::io::Result<usize>) -> Result<Value, Error> {
    struct Reader<F> {
        end: Instant,
        read: F,
    }

    impl<F: FnMut(Duration, &mut [u8]) -> std::io::Result<usize>> Read for Reader<F> {
        fn read(&mut self, bytes: &mut [u8]) -> std::io::Result<usize> {
            loop {
                let remaining = self.end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                match (self.read)(remaining, bytes) {
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(remaining.min(Duration::from_millis(5)));
                    }
                    result => return result,
                }
            }
        }
    }

    let mut reader = Reader { end: Instant::now() + Duration::from_secs(5), read: &mut read };
    let (kind, body) = read_packet(&mut reader).map_err(|error| {
        if error.kind() == std::io::ErrorKind::TimedOut { Error::Timeout } else { Error::Io(error.to_string()) }
    })?;
    let reply: Value = serde_json::from_slice(&body).map_err(|e| Error::Protocol(e.to_string()))?;
    if kind != KIND_JSON || reply["ev"] != "Hello" {
        return Err(Error::Protocol(format!("ждали Hello, пришло {reply}")));
    }
    Ok(reply)
}

fn read_packet(rd: &mut impl Read) -> std::io::Result<(u8, Vec<u8>)> {
    let mut len = [0u8; 4];
    rd.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len == 0 || len > MAX_PACKET_SIZE {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "плохая длина пакета"));
    }
    let mut buf = vec![0u8; len];
    rd.read_exact(&mut buf)?;
    let kind = buf[0];
    buf.remove(0);
    Ok((kind, buf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slow_device_operations_get_a_larger_timeout_and_packets_share_the_server_limit() {
        assert_eq!(operation_timeout(&json!({"op": "List"})), Duration::from_secs(10));
        assert!(operation_timeout(&json!({"op": "InstallApk"})) > Duration::from_secs(300));
        assert!(operation_timeout(&json!({"op": "WaitFor", "timeout": 90})) > Duration::from_secs(90));
        let size = (MAX_PACKET_SIZE as u32 + 1).to_le_bytes();
        assert_eq!(read_packet(&mut size.as_slice()).unwrap_err().kind(), std::io::ErrorKind::InvalidData);
    }
    use pcdock_core::link::{InputCmd, LinkError, PhoneLink};
    use pcdock_core::session::Event;
    use pcdock_farm::Farm;
    use pcdock_serve::Serve;
    use std::collections::VecDeque;

    struct Fake {
        connected: bool,
        events: Arc<Mutex<VecDeque<Event>>>,
    }

    impl PhoneLink for Fake {
        fn is_connected(&self) -> bool {
            self.connected
        }
        fn connect(&mut self) -> Result<(), LinkError> {
            self.connected = true;
            Ok(())
        }
        fn poll(&mut self) -> Result<Vec<Event>, LinkError> {
            thread::sleep(Duration::from_millis(2));
            Ok(self.events.lock().unwrap().pop_front().into_iter().collect())
        }
        fn input(&mut self, _: &InputCmd) -> Result<(), LinkError> {
            Ok(())
        }
        fn shutdown(&mut self) {}
    }

    fn serve() -> (Serve, Arc<Mutex<VecDeque<Event>>>, std::net::SocketAddr) {
        let events = Arc::new(Mutex::new(VecDeque::from([Event::Connected {
            version: 2,
            capabilities: 0,
            peer_name: "fake".into(),
        }])));
        let mut farm = Farm::new();
        farm.add_phone(1, Box::new(Fake { connected: false, events: events.clone() })).unwrap();
        let serve = Serve::new(farm);
        let addr = serve.run_tcp("127.0.0.1:0").unwrap();
        (serve, events, addr)
    }

    #[test]
    fn request_returns_the_matching_reply_and_remote_errors() {
        let (_s, _e, addr) = serve();
        let c = Client::connect_tcp(&addr.to_string(), None).unwrap();
        assert_eq!(c.hello()["protocol"], 1);
        let r = c.request(json!({"op": "List"})).unwrap();
        assert_eq!(r["phones"], json!([1]));
        let err = c.request(json!({"op": "Wake", "phone": 99})).unwrap_err();
        assert!(matches!(err, Error::Remote(_)), "{err:?}");
    }

    #[test]
    fn frames_arrive_on_the_binary_channel() {
        let (_s, events, addr) = serve();
        let c = Client::connect_tcp(&addr.to_string(), None).unwrap();
        let bin = c.take_binary().unwrap();
        c.request(json!({"op": "Watch", "phone": 1})).unwrap();
        events.lock().unwrap().push_back(Event::Video(pcdock_core::packet::VideoFrame {
            codec: 1,
            key_frame: true,
            pts_us: 5,
            data: vec![1, 2, 3],
        }));
        let (kind, payload) = bin.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(kind, KIND_VIDEO);
        let f = VideoFrame::parse(&payload).unwrap();
        assert_eq!((f.phone, f.pts_us, f.jpeg), (1, 5, vec![1, 2, 3]));
    }

    #[test]
    fn local_pipe_hello_list_and_frames() {
        // На Windows сервер и клиент читают трубу в режиме PIPE_NOWAIT: «данных пока нет» не должно рвать связь.
        let events = Arc::new(Mutex::new(VecDeque::from([Event::Connected {
            version: 2,
            capabilities: 0,
            peer_name: "fake".into(),
        }])));
        let mut farm = Farm::new();
        farm.add_phone(1, Box::new(Fake { connected: false, events: events.clone() })).unwrap();
        let serve = Serve::with_token(farm, Some("pw".into()));
        let name = format!("pcdock-client-test-{}", std::process::id());
        serve.run_local(&name).unwrap();
        thread::sleep(Duration::from_millis(100));
        let c = Client::connect_local(&name, Some("pw")).unwrap();
        assert_eq!(c.hello()["protocol"], 1);
        // Пауза: сервер и клиент успевают несколько раз прочитать пустую трубу.
        thread::sleep(Duration::from_millis(300));
        assert_eq!(c.request(json!({"op": "List"})).unwrap()["phones"], json!([1]));
        let bin = c.take_binary().unwrap();
        c.request(json!({"op": "Watch", "phone": 1})).unwrap();
        events.lock().unwrap().push_back(Event::Video(pcdock_core::packet::VideoFrame {
            codec: 1,
            key_frame: true,
            pts_us: 7,
            data: vec![4, 5],
        }));
        let (kind, payload) = bin.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(kind, KIND_VIDEO);
        assert_eq!(VideoFrame::parse(&payload).unwrap().pts_us, 7);
    }

    #[test]
    fn token_is_sent_on_connect() {
        let events = Arc::new(Mutex::new(VecDeque::new()));
        let mut farm = Farm::new();
        farm.add_phone(1, Box::new(Fake { connected: false, events })).unwrap();
        let serve = Serve::with_token(farm, Some("pw".into()));
        let addr = serve.run_tcp("127.0.0.1:0").unwrap();
        assert!(Client::connect_tcp(&addr.to_string(), Some("bad")).is_err());
        let c = Client::connect_tcp(&addr.to_string(), Some("pw")).unwrap();
        assert_eq!(c.request(json!({"op": "List"})).unwrap()["phones"], json!([1]));
    }
}
