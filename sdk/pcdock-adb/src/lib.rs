//! ADB-транспорт: связь с телефоном через ADB-сервер.
//!
//! Как устроено: демон говорит с локальным ADB-сервером по TCP
//! (127.0.0.1:5037), просит список устройств и пробрасывает порт
//! (`forward`) на сокет приложения в телефоне. Дальше по этому TCP
//! идут те же пакеты v2, что и по USB bulk: сессия ядра разницы не видит.
//!
//! Телефонная сторона (сокет в приложении) — следующим шагом; без неё
//! `connect` честно сообщает, что трубке не во что воткнуться.

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::{Duration, Instant};

use pcdock_core::input::{TouchPhase, TouchPoint};
use pcdock_core::link::{InputCmd, LinkError, PhoneLink};
use pcdock_core::packet::{caps, Packet, PacketType, SetStream};
use pcdock_core::session::{Config, Event, Session, State, Transmit};

/// Таймауты по умолчанию.
pub const IO_TIMEOUT: Duration = Duration::from_millis(500);

/// ВРЕМЕННО (pynelo, 07.12.2026): начало ошибки ввода, который Android отклонил; удерживаемое уже отпущено (ReleaseAll),
/// связь цела — убрать, когда автор сделает своё; см. docs/pcdock-requests/input-rejected.md (pynelo).
pub const INPUT_REJECTED: &str = "input_rejected: ";

/// Источник фактов для фермы: устройства, видимые ADB-серверу. Нет сервера — пусто.
pub struct AdbDiscovery {
    adb: Adb,
}

impl AdbDiscovery {
    pub fn new(adb: Adb) -> Self {
        Self { adb }
    }
}

impl pcdock_core::link::Discovery for AdbDiscovery {
    fn scan(&mut self) -> Vec<pcdock_core::link::Sighting> {
        use pcdock_core::link::{Issue, Sighting, Transport};
        self.adb
            .device_states()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|(serial, state)| {
                let issue = match state.as_str() {
                    "device" => None,
                    "unauthorized" => Some(Issue::Unauthorized),
                    // offline, bootloader и прочее: не наш случай или временно.
                    _ => return None,
                };
                Some((serial, issue))
            })
            .map(|(serial, issue)| Sighting {
                transport: Transport::Adb,
                address: serial.clone(),
                serial: Some(serial),
                issue,
            })
            .collect()
    }
}

/// Минимальный клиент ADB-сервера (протокол smart socket): список устройств, проброс портов,
/// загрузка файла и запуск процесса на телефоне.
pub struct Adb {
    addr: String,
}

impl Adb {
    pub fn new(addr: impl Into<String>) -> Self {
        Self { addr: addr.into() }
    }

    pub fn local() -> Self {
        Self::new("127.0.0.1:5037")
    }

    /// Адрес сервера ADB.
    pub fn addr(&self) -> &str {
        &self.addr
    }

    fn connect_until(&self, deadline: Instant) -> std::io::Result<TcpStream> {
        let addresses: Vec<_> = self.addr.to_socket_addrs()?.collect();
        let mut error = std::io::Error::new(std::io::ErrorKind::AddrNotAvailable, "нет адреса ADB-сервера");
        for (index, addr) in addresses.iter().enumerate() {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            let share = left / (addresses.len() - index) as u32;
            match TcpStream::connect_timeout(addr, share.max(Duration::from_nanos(1))) {
                Ok(stream) => return Ok(stream),
                Err(cause) => error = cause,
            }
        }
        Err(error)
    }

    fn open(&self) -> std::io::Result<TcpStream> {
        let s = self.connect_until(Instant::now() + Duration::from_secs(3))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.set_write_timeout(Some(Duration::from_secs(5)))?;
        Ok(s)
    }

    fn connect(&self) -> Result<TcpStream, String> {
        self.open().map_err(|e| format!("нет ADB-сервера {}: {e}", self.addr))
    }

    /// Шлёт сервис и читает статус `OKAY`/`FAIL<причина>`.
    fn call(s: &mut TcpStream, service: &str) -> Result<(), String> {
        send_msg(s, service).map_err(|e| format!("запрос {service}: {e}"))?;
        Self::read_status(s, service)
    }

    fn read_status(s: &mut TcpStream, service: &str) -> Result<(), String> {
        let status = read_n(s, 4).map_err(|e| format!("статус {service}: {e}"))?;
        match &status[..] {
            b"OKAY" => Ok(()),
            b"FAIL" => Err(format!("ADB {service}: {}", read_msg(s).unwrap_or_default())),
            _ => Err(format!("ADB {service}: плохой статус")),
        }
    }

    /// Запрос с ответом-телом (`host:devices`).
    fn request(&self, service: &str) -> Result<String, String> {
        let mut s = self.connect()?;
        Self::call(&mut s, service)?;
        read_msg(&mut s).map_err(|e| format!("тело {service}: {e}"))
    }

    /// Проброс ADB подтверждает выбор сервиса и результат операции отдельными статусами.
    fn command(&self, service: &str) -> Result<(), String> {
        let mut s = self.connect()?;
        Self::call(&mut s, service)?;
        Self::read_status(&mut s, service)
    }

    /// Серийники и состояния всех устройств ADB (`device`, `unauthorized`, `offline`…).
    pub fn device_states(&self) -> Result<Vec<(String, String)>, String> {
        let body = self.request("host:devices")?;
        Ok(body
            .lines()
            .filter_map(|l| {
                let mut it = l.split_whitespace();
                Some((it.next()?.to_owned(), it.next()?.to_owned()))
            })
            .collect())
    }

    /// Серийники устройств в состоянии `device`.
    pub fn devices(&self) -> Result<Vec<String>, String> {
        Ok(self.device_states()?.into_iter().filter(|(_, st)| st == "device").map(|(s, _)| s).collect())
    }

    /// Проброс `tcp:local -> remote` (`tcp:47631`, `localabstract:pcdock`…).
    pub fn forward_to(&self, serial: &str, local_port: u16, remote: &str) -> Result<(), String> {
        self.command(&format!("host-serial:{serial}:forward:tcp:{local_port};{remote}"))
    }

    /// ADB держит локальный порт за нами до снятия проброса.
    fn reserve_forward(&self, serial: &str, port: u16, remote: &str) -> Result<u16, String> {
        let service = format!("host-serial:{serial}:forward:norebind:tcp:{port};{remote}");
        let mut stream = self.connect()?;
        Self::call(&mut stream, &service)?;
        Self::read_status(&mut stream, &service)?;
        if port != 0 {
            return Ok(port);
        }
        read_msg(&mut stream)
            .map_err(|e| format!("номер порта ADB: {e}"))?
            .parse::<u16>()
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| "ADB не вернул номер выделенного порта".into())
    }

    /// Проброс `tcp:local -> tcp:remote`.
    pub fn forward(&self, serial: &str, local_port: u16, remote_port: u16) -> Result<(), String> {
        self.forward_to(serial, local_port, &format!("tcp:{remote_port}"))
    }

    /// Снять проброс.
    pub fn kill_forward(&self, serial: &str, local_port: u16) -> Result<(), String> {
        self.command(&format!("host-serial:{serial}:killforward:tcp:{local_port}"))
    }

    /// Открывает на телефоне сервис (`exec:…`) и отдаёт сырой поток: после `OKAY` это канал к процессу.
    pub fn open_service(&self, serial: &str, service: &str) -> Result<TcpStream, String> {
        let mut s = self.connect()?;
        Self::call(&mut s, &format!("host:transport:{serial}"))?;
        Self::call(&mut s, service)?;
        Ok(s)
    }

    fn open_service_until(&self, serial: &str, service: &str, deadline: Instant) -> Result<TcpStream, String> {
        let mut stream = self.connect_until(deadline.min(Instant::now() + Duration::from_secs(3)))
            .map_err(|error| error.to_string())?;
        let transport = format!("host:transport:{serial}");
        for request in [transport.as_str(), service] {
            let left = time_left(deadline)?.min(Duration::from_secs(5));
            stream.set_read_timeout(Some(left)).map_err(|error| error.to_string())?;
            stream.set_write_timeout(Some(left)).map_err(|error| error.to_string())?;
            Self::call(&mut stream, request)?;
        }
        Ok(stream)
    }

    pub fn push_until(&self, serial: &str, remote_path: &str, mut data: &[u8], deadline: Instant) -> Result<(), String> {
        check_remote_path(remote_path)?;
        let mut stream = self.open_service_until(serial, &format!("exec:cat > {remote_path}"), deadline)?;
        while !data.is_empty() {
            stream.set_write_timeout(Some(time_left(deadline)?)).map_err(|error| error.to_string())?;
            match stream.write(data) {
                Ok(0) => return Err("запись ADB остановилась".into()),
                Ok(n) => data = &data[n..],
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error.to_string()),
            }
        }
        PushWriter { stream, path: remote_path.to_owned() }.finish_until(deadline).map(|_| ())
    }

    /// Кладёт файл на телефон (`cat > путь`). Путь без пробелов и кавычек.
    pub fn push(&self, serial: &str, remote_path: &str, data: &[u8]) -> Result<(), String> {
        let mut w = self.open_push(serial, remote_path)?;
        w.write(data)?;
        w.finish().map(|_| ())
    }

    /// Открывает запись файла на телефоне: данные пишутся кусками, `finish` завершает и сообщает вывод команды.
    pub fn open_push(&self, serial: &str, remote_path: &str) -> Result<PushWriter, String> {
        check_remote_path(remote_path)?;
        self.open_push_command(serial, &format!("cat > {remote_path}"), remote_path)
    }

    /// Открывает поток записи для команды, сформированной доверенным вызывающим кодом.
    pub fn open_push_command(&self, serial: &str, command: &str, label: &str) -> Result<PushWriter, String> {
        let s = self.open_service(serial, &format!("exec:{command}"))?;
        s.set_write_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        Ok(PushWriter { stream: s, path: label.to_string() })
    }

    /// Открывает чтение файла с телефона (`cat путь`): читайте поток до конца. Ошибки команды приходят в том же
    /// потоке текстом, поэтому проверяйте размер заранее (`file_size`) и после чтения.
    pub fn open_pull(&self, serial: &str, remote_path: &str) -> Result<TcpStream, String> {
        check_remote_path(remote_path)?;
        let s = self.open_service(serial, &format!("exec:cat {remote_path}"))?;
        s.set_read_timeout(Some(Duration::from_secs(30))).map_err(|e| e.to_string())?;
        Ok(s)
    }

    /// Выполняет команду на телефоне и возвращает её вывод (stdout вместе со stderr).
    pub fn exec_text(&self, serial: &str, command: &str) -> Result<String, String> {
        self.exec_text_with_timeout(serial, command, Duration::from_secs(30))
    }

    pub fn exec_text_with_timeout(
        &self,
        serial: &str,
        command: &str,
        timeout: Duration,
    ) -> Result<String, String> {
        let started = Instant::now();
        let deadline = started.checked_add(timeout).ok_or("слишком большой таймаут ADB")?;
        let mut s = self.open_service_until(serial, &format!("exec:{command}"), deadline)?;
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            if remaining.is_zero() {
                return Err(format!("{command}: вышло время команды ADB"));
            }
            s.set_read_timeout(Some(remaining)).map_err(|e| e.to_string())?;
            match s.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e)
                    if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
                {
                    return Err(format!("{command}: вышло время команды ADB"));
                }
                Err(e) => return Err(format!("{command}: {e}")),
            }
            if out.len() > 8 * 1024 * 1024 {
                return Err(format!("{command}: слишком длинный вывод"));
            }
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }

    /// Размер файла на телефоне в байтах; ошибка, если файла нет.
    pub fn file_size(&self, serial: &str, remote_path: &str) -> Result<u64, String> {
        check_remote_path(remote_path)?;
        let out = self.exec_text(serial, &format!("stat -c %s {remote_path}"))?;
        out.trim().parse::<u64>().map_err(|_| format!("нет файла {remote_path}: {}", out.trim()))
    }

    /// Имена в папке на телефоне (у папок на конце `/`).
    pub fn list_dir(&self, serial: &str, remote_path: &str) -> Result<Vec<String>, String> {
        check_remote_path(remote_path)?;
        let out = self.exec_text(serial, &format!("ls -1p {remote_path}"))?;
        if out.contains("No such file")
            || out.contains("Permission denied")
            || out.contains("Not a directory")
        {
            return Err(format!("{remote_path}: {}", out.trim()));
        }
        Ok(out.lines().map(str::trim).filter(|l| !l.is_empty()).map(String::from).collect())
    }

    /// Удаляет файл на телефоне.
    pub fn remove_file(&self, serial: &str, remote_path: &str) -> Result<(), String> {
        check_remote_path(remote_path)?;
        let out = self.exec_text(serial, &format!("rm -f {remote_path}"))?;
        if out.trim().is_empty() {
            Ok(())
        } else {
            Err(format!("{remote_path}: {}", out.trim()))
        }
    }

    /// Просит галерею и системные приложения заметить файл (рассылка `MEDIA_SCANNER_SCAN_FILE`; на новых
    /// версиях Android действует не везде).
    pub fn media_scan(&self, serial: &str, remote_path: &str) -> Result<(), String> {
        check_remote_path(remote_path)?;
        self.exec_text(
            serial,
            &format!("am broadcast -a android.intent.action.MEDIA_SCANNER_SCAN_FILE -d file://{remote_path}"),
        )
        .map(|_| ())
    }

    /// Запускает команду на телефоне и держит её поток: пока он открыт, процесс живёт; закрытие потока
    /// (наш выход или обрыв) завершает сервер, который следит за своим stdin.
    pub fn spawn(&self, serial: &str, command: &str) -> Result<TcpStream, String> {
        let s = self.open_service(serial, &format!("exec:{command}"))?;
        s.set_read_timeout(None).map_err(|e| e.to_string())?;
        Ok(s)
    }
}

/// Соединение живое, если за короткое время нет ни конца потока, ни ошибки.
fn is_alive(s: &TcpStream) -> bool {
    if s.set_read_timeout(Some(Duration::from_millis(300))).is_err() {
        return false;
    }
    let mut b = [0u8; 1];
    match s.peek(&mut b) {
        Ok(0) => false,
        Ok(_) => true,
        Err(e) => matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut),
    }
}

/// Путь на телефоне: абсолютный, без `..`, пробелов и символов, которые оболочка поймёт по-своему.
pub fn check_remote_path(path: &str) -> Result<(), String> {
    let bad = |why: &str| Err(format!("плохой путь на телефоне {path:?}: {why}"));
    if !path.starts_with('/') {
        return bad("нужен абсолютный путь");
    }
    if path.len() > 512 {
        return bad("слишком длинный");
    }
    if path.split('/').any(|p| p == "..") {
        return bad("«..» не допускается");
    }
    if path.chars().any(|c| c.is_whitespace() || c.is_control() || "'\"\\$`;&|<>*?()[]{}!#~".contains(c)) {
        return bad("пробелы и спецсимволы не поддерживаются");
    }
    Ok(())
}

/// Запись файла на телефон куском за куском (см. [`Adb::open_push`]).
pub struct PushWriter {
    stream: TcpStream,
    path: String,
}

fn time_left(deadline: Instant) -> Result<Duration, String> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        Err("вышло время команды ADB".into())
    } else {
        Ok(remaining)
    }
}

impl PushWriter {
    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.stream.write_all(data).map_err(|e| format!("загрузка {}: {e}", self.path))
    }

    /// Завершает запись и возвращает вывод команды (пустой, если всё прошло гладко).
    pub fn finish(self) -> Result<String, String> {
        self.finish_until(Instant::now() + Duration::from_secs(30))
    }

    fn finish_until(mut self, deadline: Instant) -> Result<String, String> {
        self.stream.shutdown(std::net::Shutdown::Write).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut buf = [0u8; 256];
        loop {
            if out.len() >= 8 * 1024 {
                return Err(format!("загрузка {}: слишком длинный вывод", self.path));
            }
            self.stream.set_read_timeout(Some(time_left(deadline)?)).map_err(|e| e.to_string())?;
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) => return Err(format!("загрузка {}: {e}", self.path)),
            }
        }
        let text = String::from_utf8_lossy(&out).trim().to_string();
        if text.is_empty() {
            Ok(text)
        } else {
            Err(format!("{}: {text}", self.path))
        }
    }
}

fn send_msg(s: &mut TcpStream, body: &str) -> std::io::Result<()> {
    if body.len() > u16::MAX as usize {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "запрос ADB длиннее 65535 байт"));
    }
    s.write_all(format!("{:04X}{body}", body.len()).as_bytes())
}

fn read_n(s: &mut TcpStream, n: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    s.read_exact(&mut buf)?;
    Ok(buf)
}

fn read_msg(s: &mut TcpStream) -> std::io::Result<String> {
    let len = read_n(s, 4)?;
    let len = usize::from_str_radix(&String::from_utf8_lossy(&len), 16)
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, "длина ADB"))?;
    Ok(String::from_utf8_lossy(&read_n(s, len)?).into_owned())
}

/// Связь с одной трубкой по ADB: сессия ядра + TCP через проброс.
/// Насос как в USB-`Dock`, только внизу сокет, а не bulk-эндпоинты.
pub struct AdbLink {
    session: Session,
    adb: Adb,
    serial: String,
    local_port: u16,
    port_count: u16,
    forwarded_port: Option<u16>,
    remote_apk: Option<String>,
    /// Серверный процесс на телефоне (решение 32): APK кладётся и запускается с ПК.
    server: Option<ServerSpec>,
    /// Поток процесса сервера: пока открыт, сервер жив.
    held: Option<TcpStream>,
    stream: Option<TcpStream>,
    buf: Vec<u8>,
    next_input: u32,
    rotation_ack: Option<(u32, std::time::Instant)>,
    t0: std::time::Instant,
}

/// Где лежит сервер на ПК и как он называется на телефоне.
#[derive(Clone, Debug)]
pub struct ServerSpec {
    /// APK сервера на ПК (`server-adb`).
    pub apk: std::path::PathBuf,
    /// Имя abstract-сокета на телефоне.
    pub socket: String,
}

/// Путь APK для ручного запуска сервера. AdbLink создаёт отдельный файл на сессию.
pub const REMOTE_APK: &str = "/data/local/tmp/pcdock-server.apk";
/// Главный класс сервера.
pub const SERVER_MAIN: &str = "com.device.server.Main";

impl AdbLink {
    pub fn new(mut config: Config, serial: impl Into<String>, local_port: u16) -> Self {
        config.capabilities |= caps::ADB_INPUT_ACK;
        Self {
            session: Session::new(config),
            adb: Adb::local(),
            serial: serial.into(),
            local_port,
            port_count: 1,
            forwarded_port: None,
            remote_apk: None,
            server: None,
            held: None,
            stream: None,
            buf: vec![0u8; 65536],
            next_input: 0,
            rotation_ack: None,
            t0: std::time::Instant::now(),
        }
    }

    /// Связь через серверный процесс на телефоне (без приложения и диалога записи экрана).
    pub fn with_server(mut self, adb: Adb, server: ServerSpec) -> Self {
        self.adb = adb;
        self.server = Some(server);
        self
    }

    /// Для явно заданного первого порта использовать свободный порт в этом диапазоне.
    pub fn with_port_count(mut self, count: u16) -> Self {
        self.port_count = count.max(1);
        self
    }

    /// Запускает сервер и выбирает прямой сервис ADB или локальный проброс.
    fn start_server(&mut self, spec: &ServerSpec) -> Result<(String, Option<u16>), LinkError> {
        let socket = session_socket(&spec.socket)?;
        let apk = std::fs::read(&spec.apk)
            .map_err(|e| LinkError::Fatal(format!("нет APK сервера {}: {e}", spec.apk.display())))?;
        let remote_apk = format!("/data/local/tmp/pcdock-{socket}.apk");
        self.remote_apk = Some(remote_apk.clone());
        self.adb.push(&self.serial, &remote_apk, &apk).map_err(LinkError::Gone)?;
        let cmd = format!("CLASSPATH={remote_apk} app_process / {SERVER_MAIN} {socket}");
        let held = self.adb.spawn(&self.serial, &cmd).map_err(LinkError::Gone)?;
        let local_adb = held.peer_addr().map_err(|e| LinkError::Gone(e.to_string()))?.ip().is_loopback();
        self.held = Some(held);
        let remote = format!("localabstract:{socket}");
        if !local_adb {
            return Ok((remote, None));
        }
        for offset in 0..self.port_count {
            let Some(local) = self.local_port.checked_add(offset) else { break };
            match self.adb.reserve_forward(&self.serial, local, &remote) {
                Ok(port) => {
                    self.forwarded_port = Some(port);
                    return Ok((remote, Some(port)));
                }
                Err(e) if local != 0 && (e.contains("cannot bind") || e.contains("cannot rebind")) => {}
                Err(e) => return Err(LinkError::Gone(e)),
            }
        }
        Err(LinkError::Gone("нет свободного порта в диапазоне ADB".into()))
    }

    /// Конструктор для тестов: готовый сокет вместо проброса.
    #[cfg(test)]
    fn with_stream(session: Session, stream: TcpStream) -> Self {
        Self {
            session,
            adb: Adb::local(),
            serial: "test".into(),
            local_port: 0,
            port_count: 1,
            forwarded_port: None,
            remote_apk: None,
            server: None,
            held: None,
            stream: Some(stream),
            buf: vec![0u8; 65536],
            next_input: 0,
            rotation_ack: None,
            t0: std::time::Instant::now(),
        }
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    /// Отправляет всё, что накопило ядро.
    fn flush(&mut self) -> Result<(), LinkError> {
        self.flush_reports(false)
    }

    fn flush_reports(&mut self, confirm_rotation: bool) -> Result<(), LinkError> {
        let mut release = Vec::new();
        while let Some(tx) = self.session.poll_transmit() {
            let s = self.stream.as_mut().ok_or_else(|| LinkError::Gone("нет сокета".into()))?;
            match tx {
                Transmit::Stream(bytes) => {
                    s.write_all(&bytes).map_err(|e| LinkError::Gone(format!("запись: {e}")))?;
                }
                Transmit::Control(req) => {
                    if confirm_rotation && req.request == pcdock_core::hid::AOA_SEND_HID_EVENT {
                        release.push(req.value as u8);
                        release.extend_from_slice(&(req.data.len() as u16).to_be_bytes());
                        release.extend_from_slice(&req.data);
                        continue;
                    }
                    // Control-запросы (HID) по ADB идут тем же каналом:
                    // телефонная сторона выполняет их как HID-события.
                    // Формат: [0xC0][request u8][value u16LE][index u16LE][len u16LE][data].
                    let mut pkt = Vec::with_capacity(8 + req.data.len());
                    pkt.push(0xC0);
                    pkt.push(req.request);
                    pkt.extend_from_slice(&req.value.to_le_bytes());
                    pkt.extend_from_slice(&req.index.to_le_bytes());
                    pkt.extend_from_slice(&(req.data.len() as u16).to_le_bytes());
                    pkt.extend_from_slice(&req.data);
                    s.write_all(&pkt).map_err(|e| LinkError::Gone(format!("запись control: {e}")))?;
                }
            }
        }
        if !release.is_empty() {
            if self.rotation_ack.is_some() || self.session.negotiated_capabilities() & caps::ADB_INPUT_ACK == 0 {
                return Err(LinkError::Gone("не удалось подтвердить отпускание после поворота".into()));
            }
            self.next_input = self.next_input.wrapping_add(1);
            let req = self.next_input;
            let mut payload = req.to_be_bytes().to_vec();
            payload.extend_from_slice(&release);
            let packet = Packet::new(PacketType::AdbInput, payload).encode();
            self.stream.as_mut().ok_or_else(|| LinkError::Gone("нет сокета".into()))?
                .write_all(&packet).map_err(|error| LinkError::Gone(format!("отпускание после поворота: {error}")))?;
            self.rotation_ack = Some((req, std::time::Instant::now() + Duration::from_secs(3)));
        }
        Ok(())
    }
}

impl PhoneLink for AdbLink {
    fn is_connected(&self) -> bool {
        self.stream.is_some()
    }

    fn connect(&mut self) -> Result<(), LinkError> {
        if self.stream.is_some() {
            return Ok(());
        }
        let result = self.connect_inner();
        if result.is_err() {
            self.shutdown_inner();
        }
        result
    }

    fn poll(&mut self) -> Result<Vec<Event>, LinkError> {
        let r = self.poll_inner();
        if matches!(r, Err(LinkError::Gone(_))) || self.session.state() == pcdock_core::session::State::Idle {
            // Канал потерян: следующий `connect` поднимет его заново (и сервер на телефоне тоже).
            self.shutdown_inner();
        }
        r
    }

    fn input(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        if needs_input_ack(cmd) || self.rotation_ack.is_some() {
            self.input_confirmed(cmd)
        } else {
            self.input_inner(cmd)
        }
    }

    fn input_confirmed(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        let result = self.wait_rotation_ack().and_then(|()| if needs_input_ack(cmd) {
            self.confirm_input(cmd)
        } else {
            if matches!(cmd, InputCmd::RequestFrame | InputCmd::Wake | InputCmd::Command { .. } | InputCmd::SetStream { .. })
                && self.session.state() != State::Active
            {
                return Err(LinkError::Fatal("сессия телефона ещё не готова".into()));
            }
            self.input_inner(cmd)?;
            self.flush()
        });
        if matches!(&result, Err(LinkError::Gone(_))) {
            self.shutdown_inner();
        }
        result
    }

    fn shutdown(&mut self) {
        self.shutdown_inner()
    }
}

impl AdbLink {
    fn connect_inner(&mut self) -> Result<(), LinkError> {
        let spec = self.server.clone().ok_or_else(|| {
            LinkError::Fatal("для ADB нужен APK сервера (`server-adb`): ServerSpec не задан".into())
        })?;
        let (service, port) = self.start_server(&spec)?;
        let addr = port.map(|port| std::net::SocketAddr::from(([127, 0, 0, 1], port)));
        // Холодный запуск Android и обработка DEX на медленном устройстве занимают несколько секунд.
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        let stream = loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                let output = self.held.as_mut().and_then(startup_output);
                let detail = output.map_or_else(String::new, |output| format!(": {output}"));
                return Err(LinkError::Gone(format!("сервер на телефоне не открыл сокет {service}{detail}")));
            }
            if let Some(addr) = addr {
                if let Ok(stream) = TcpStream::connect_timeout(&addr, remaining.min(Duration::from_millis(250))) {
                    // Проброс принимает TCP и до старта процесса на телефоне.
                    if is_alive(&stream) {
                        break stream;
                    }
                }
            } else if let Ok(stream) = self.adb.open_service(&self.serial, &service) {
                break stream;
            }
            std::thread::sleep(Duration::from_millis(100).min(remaining));
        };
        stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(|e| LinkError::Fatal(e.to_string()))?;
        stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(|e| LinkError::Fatal(e.to_string()))?;
        stream.set_nodelay(true).map_err(|e| LinkError::Fatal(e.to_string()))?;
        self.stream = Some(stream);
        self.session.start(self.now_ms());
        self.flush()
    }

    fn confirm_input(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        let Err(body) = self.send_confirmed(cmd)? else { return Ok(()) };
        // Отказ самого ReleaseAll, вызванного снаружи, — как у автора: закрытие канала инициирует releaseAll на телефоне.
        if matches!(cmd, InputCmd::ReleaseAll) {
            return Err(LinkError::Gone(body));
        }
        // ВРЕМЕННО (pynelo, 07.12.2026; 15.12.2026): Android отклонил событие (injectInputEvent = false) — это отказ
        // команды, а не потеря телефона: явный ReleaseAll вместо закрытия канала, ошибка `input_rejected:` без
        // переподключения. Телефон ответил и на ReleaseAll (пусть отказом: Android не принял ACTION_CANCEL уже
        // отменённого жеста) — канал жив, это тоже `input_rejected:`; `Gone` — только если ответа нет или сокет упал.
        // Исходная причина отказа остаётся в тексте. Убрать, когда автор сделает своё; см.
        // docs/pcdock-requests/input-rejected.md (pynelo).
        match self.send_confirmed(&InputCmd::ReleaseAll) {
            Ok(Ok(())) => Err(LinkError::Fatal(format!("{INPUT_REJECTED}{body}"))),
            Ok(Err(release)) => Err(LinkError::Fatal(format!("{INPUT_REJECTED}{body}; releaseAll: {release}"))),
            Err(LinkError::Fatal(e)) => Err(LinkError::Fatal(format!("{INPUT_REJECTED}{body}; releaseAll: {e}"))),
            Err(LinkError::Gone(e)) => Err(LinkError::Gone(format!("{body}; releaseAll: {e}"))),
            Err(e) => Err(e),
        }
    }

    /// Отправляет ввод с подтверждением. Внешняя ошибка — беда канала или сессии; `Ok(Err(текст))` — телефон ответил
    /// отказом (канал жив).
    fn send_confirmed(&mut self, cmd: &InputCmd) -> Result<Result<(), String>, LinkError> {
        if self.session.state() != State::Active {
            return Err(LinkError::Fatal("сессия телефона ещё не готова".into()));
        }
        if self.session.negotiated_capabilities() & caps::ADB_INPUT_ACK == 0 {
            return Err(LinkError::Fatal("для подтверждения ввода обновите APK сервера ADB".into()));
        }
        self.flush()?;
        self.input_inner(cmd)?;

        self.next_input = self.next_input.wrapping_add(1);
        let req = self.next_input;
        let mut payload = req.to_be_bytes().to_vec();
        let release_all = matches!(cmd, InputCmd::ReleaseAll);
        while let Some(tx) = self.session.poll_transmit() {
            if let Transmit::Control(report) = tx {
                if !release_all && report.request == pcdock_core::hid::AOA_SEND_HID_EVENT {
                    payload.push(report.value as u8);
                    payload.extend_from_slice(&(report.data.len() as u16).to_be_bytes());
                    payload.extend_from_slice(&report.data);
                }
            }
        }
        let packet = Packet::new(PacketType::AdbInput, payload).with_flags(u8::from(release_all));
        self.stream.as_mut().ok_or_else(|| LinkError::Gone("нет сокета".into()))?
            .write_all(&packet.encode()).map_err(|e| LinkError::Gone(format!("запись ввода: {e}")))?;
        let end = std::time::Instant::now() + Duration::from_secs(3);
        while self.session.state() == State::Active && std::time::Instant::now() < end {
            self.poll_wire()?;
            if let Some(reply) = self.session.take_command_result(req) {
                if reply.ok {
                    return self.wait_rotation_ack().map(Ok);
                }
                return Ok(Err(reply.body));
            }
        }
        Err(LinkError::Gone("ADB-сервер не подтвердил применение ввода".into()))
    }

    fn poll_inner(&mut self) -> Result<Vec<Event>, LinkError> {
        self.poll_wire()?;
        let mut events = Vec::new();
        while let Some(ev) = self.session.poll_event() {
            events.push(ev);
        }
        Ok(events)
    }

    fn wait_rotation_ack(&mut self) -> Result<(), LinkError> {
        while self.rotation_ack.is_some() {
            self.poll_wire()?;
        }
        Ok(())
    }

    fn poll_wire(&mut self) -> Result<(), LinkError> {
        self.flush()?;
        let s = self.stream.as_mut().ok_or_else(|| LinkError::Gone("нет сокета".into()))?;
        let n = match s.read(&mut self.buf) {
            Ok(0) => return Err(LinkError::Gone("сокет телефона закрыт".into())),
            Ok(n) => n,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                0
            }
            Err(e) => return Err(LinkError::Gone(format!("чтение: {e}"))),
        };
        let now = self.now_ms();
        if n > 0 {
            self.session.handle_input(now, &self.buf[..n]);
        }
        if self.session.next_timeout().is_some_and(|t| now >= t) {
            self.session.handle_timeout(now);
        }
        if let Some((req, end)) = self.rotation_ack {
            if let Some(reply) = self.session.take_command_result(req) {
                self.rotation_ack = None;
                if !reply.ok {
                    return Err(LinkError::Gone(format!("отпускание после поворота: {}", reply.body)));
                }
            } else if self.session.state() != State::Active || std::time::Instant::now() >= end {
                return Err(LinkError::Gone("Android не подтвердил отпускание после поворота".into()));
            }
        }
        let confirm_rotation = self.session.take_rotation_release();
        self.flush_reports(confirm_rotation)
    }

    fn input_inner(&mut self, cmd: &InputCmd) -> Result<(), LinkError> {
        let s = &mut self.session;
        let r = match cmd {
            InputCmd::DeviceEnable { kind, on } => {
                s.device_enable(*kind, *on).map_err(|e| e.to_string())
            }
            InputCmd::Touch { cid, phase, x, y, width, height, pressure } => {
                let mut pt = TouchPoint::new(*cid, *phase, *x, *y);
                pt.width = *width;
                pt.height = *height;
                pt.pressure = *pressure;
                s.touch(pt).map_err(|e| e.to_string())
            }
            InputCmd::CursorMoveAbs { x, y } => s.cursor_move_abs(*x, *y).map_err(|e| e.to_string()),
            InputCmd::CursorMoveRel { dx, dy } => s.cursor_move_rel(*dx, *dy).map_err(|e| e.to_string()),
            InputCmd::CursorResync => {
                s.cursor_resync();
                Ok(())
            }
            InputCmd::MouseButton { button, down } => {
                s.mouse_button(*button, *down).map_err(|e| e.to_string())
            }
            InputCmd::Scroll { ticks } => s.scroll(*ticks).map_err(|e| e.to_string()),
            InputCmd::ScrollH { ticks } => s.scroll_h(*ticks).map_err(|e| e.to_string()),
            InputCmd::Key { usage, down } => s.key(*usage, *down).map_err(|e| e.to_string()),
            InputCmd::ReleaseAll => {
                s.release_all().map_err(|e| e.to_string())
            }
            InputCmd::RequestFrame => {
                s.request_frame().map_err(|e| e.to_string())
            }
            InputCmd::Wake => {
                s.wake().map_err(|e| e.to_string())
            }
            InputCmd::Command { req, body } => {
                s.command(*req, body).map_err(|e| e.to_string())
            }
            InputCmd::SetStream { video, audio, max_fps } => {
                s.set_stream(SetStream {
                    video: *video,
                    audio: *audio,
                    max_fps: *max_fps,
                    ..SetStream::default()
                }).map_err(|e| e.to_string())
            }
        };
        r.map_err(LinkError::Fatal)
    }

    fn shutdown_inner(&mut self) {
        self.rotation_ack = None;
        self.session.close();
        while self.session.poll_event().is_some() {}
        self.stream = None;
        self.held = None; // сервер на телефоне видит закрытый поток и завершается
        if let Some(apk) = self.remote_apk.take() {
            let _ = self.adb.exec_text_with_timeout(&self.serial, &format!("rm -f -- {apk}"), Duration::from_secs(2));
        }
        if let Some(port) = self.forwarded_port.take() {
            let _ = self.adb.kill_forward(&self.serial, port);
        }
    }
}

fn needs_input_ack(cmd: &InputCmd) -> bool {
    matches!(cmd,
        InputCmd::Touch { phase: TouchPhase::Down | TouchPhase::Up | TouchPhase::Cancel, .. }
            | InputCmd::Key { .. }
            | InputCmd::MouseButton { .. }
            | InputCmd::DeviceEnable { on: false, .. }
            | InputCmd::ReleaseAll
    )
}

fn startup_output(stream: &mut TcpStream) -> Option<String> {
    stream.set_nonblocking(true).ok()?;
    let mut buf = [0u8; 4096];
    let n = stream.read(&mut buf).ok()?;
    let output = String::from_utf8_lossy(&buf[..n]);
    let output = output.trim();
    (!output.is_empty()).then(|| output.to_owned())
}

impl Drop for AdbLink {
    fn drop(&mut self) {
        self.shutdown_inner();
    }
}

fn session_socket(prefix: &str) -> Result<String, LinkError> {
    use std::fmt::Write;
    if prefix.is_empty()
        || prefix.len() > 64
        || !prefix.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return Err(LinkError::Fatal("неверный префикс сокета ADB".into()));
    }
    let mut random = [0; 16];
    getrandom::getrandom(&mut random)
        .map_err(|e| LinkError::Fatal(format!("случайное имя сокета ADB: {e}")))?;
    let mut name = format!("{prefix}-");
    for byte in random {
        let _ = write!(name, "{byte:02x}");
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcdock_core::input::{MouseButton, TouchPhase};
    use pcdock_core::packet::{Hello, Role};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// Что видел фейковый ADB-сервер: запросы и объём загруженных файлов.
    #[derive(Default)]
    struct Seen {
        services: Vec<String>,
        pushed: Vec<usize>,
        /// Файлы «телефона»: путь → содержимое.
        files: std::collections::HashMap<String, Vec<u8>>,
        /// Соединения запущенного сервера, которые ещё открыты.
        spawned_open: usize,
    }

    /// Фейковый ADB-сервер по настоящему протоколу: `host:devices` с телом, `host:transport` без тела,
    /// затем сервис на том же соединении (`exec:` отдаёт сырой поток), `forward` отвечает двойным OKAY.
    fn fake_adb(devices: &str) -> (String, Arc<Mutex<Seen>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let seen = Arc::new(Mutex::new(Seen::default()));
        let seen2 = seen.clone();
        let body = devices.to_owned();
        std::thread::spawn(move || {
            for stream in listener.incoming().take(16) {
                let Ok(mut s) = stream else { break };
                let seen = seen2.clone();
                let body = body.clone();
                std::thread::spawn(move || {
                    s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    loop {
                        let Ok(len) = read_n(&mut s, 4) else { return };
                        let len = usize::from_str_radix(&String::from_utf8_lossy(&len), 16).unwrap_or(0);
                        let mut svc = vec![0u8; len];
                        if s.read_exact(&mut svc).is_err() {
                            return;
                        }
                        let svc = String::from_utf8_lossy(&svc).into_owned();
                        seen.lock().unwrap().services.push(svc.clone());
                        if svc == "host:devices" {
                            let _ = s.write_all(b"OKAY");
                            let _ = s.write_all(format!("{:04X}{body}", body.len()).as_bytes());
                            return;
                        } else if svc.starts_with("host:transport:") {
                            let _ = s.write_all(b"OKAY");
                        } else if let Some(path) = svc.strip_prefix("exec:cat > ") {
                            let _ = s.write_all(b"OKAY");
                            let mut data = Vec::new();
                            let mut buf = [0u8; 4096];
                            while let Ok(n) = s.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                                data.extend_from_slice(&buf[..n]);
                            }
                            let mut st = seen.lock().unwrap();
                            st.pushed.push(data.len());
                            st.files.insert(path.to_string(), data);
                            return;
                        } else if let Some(path) = svc.strip_prefix("exec:cat ") {
                            let _ = s.write_all(b"OKAY");
                            let content = seen.lock().unwrap().files.get(path).cloned();
                            let _ = match content {
                                Some(c) => s.write_all(&c),
                                None => s.write_all(
                                    format!("cat: {path}: No such file or directory\n").as_bytes(),
                                ),
                            };
                            return;
                        } else if let Some(path) = svc.strip_prefix("exec:stat -c %s ") {
                            let _ = s.write_all(b"OKAY");
                            let size = seen.lock().unwrap().files.get(path).map(|c| c.len());
                            let _ = match size {
                                Some(n) => s.write_all(format!("{n}\n").as_bytes()),
                                None => s.write_all(
                                    format!("stat: '{path}': No such file or directory\n").as_bytes(),
                                ),
                            };
                            return;
                        } else if let Some(dir) = svc.strip_prefix("exec:ls -1p ") {
                            let _ = s.write_all(b"OKAY");
                            let prefix = format!("{}/", dir.trim_end_matches('/'));
                            let names: Vec<String> = seen
                                .lock()
                                .unwrap()
                                .files
                                .keys()
                                .filter_map(|k| k.strip_prefix(&prefix).map(String::from))
                                .collect();
                            let _ = if names.is_empty() {
                                s.write_all(format!("ls: {dir}: No such file or directory\n").as_bytes())
                            } else {
                                s.write_all((names.join("\n") + "\n").as_bytes())
                            };
                            return;
                        } else if let Some(path) = svc.strip_prefix("exec:rm -f ") {
                            let _ = s.write_all(b"OKAY");
                            seen.lock().unwrap().files.remove(path);
                            return;
                        } else if svc.starts_with("exec:am broadcast") {
                            let _ = s.write_all(b"OKAYBroadcasting: Intent\n");
                            return;
                        } else if svc == "exec:test-dribble" {
                            let _ = s.write_all(b"OKAY");
                            for _ in 0..8 {
                                std::thread::sleep(Duration::from_millis(25));
                                if s.write_all(b"x").is_err() {
                                    break;
                                }
                            }
                            return;
                        } else if svc.starts_with("exec:") {
                            let _ = s.write_all(b"OKAY");
                            seen.lock().unwrap().spawned_open += 1;
                            s.set_read_timeout(None).unwrap();
                            let mut buf = [0u8; 16];
                            while let Ok(n) = s.read(&mut buf) {
                                if n == 0 {
                                    break;
                                }
                            }
                            seen.lock().unwrap().spawned_open -= 1;
                            return;
                        } else if svc.contains(":forward:norebind:tcp:0;") {
                            let _ = s.write_all(b"OKAYOKAY000546531");
                            return;
                        } else if svc.contains(":forward:") || svc.contains(":killforward:") {
                            let _ = s.write_all(b"OKAYOKAY");
                            return;
                        } else {
                            let _ = s.write_all(b"OKAY");
                            return;
                        }
                    }
                });
            }
        });
        (addr, seen)
    }

    #[test]
    fn adb_client_lists_and_forwards() {
        let (addr, seen) = fake_adb("ABC123\tdevice\nXYZ\tunauthorized\n");
        let adb = Adb::new(addr);
        assert_eq!(adb.devices().unwrap(), vec!["ABC123"]);
        assert_eq!(adb.device_states().unwrap().len(), 2);
        adb.forward("ABC123", 45631, 47631).unwrap();
        adb.forward_to("ABC123", 45632, "localabstract:pcdock").unwrap();
        adb.kill_forward("ABC123", 45631).unwrap();
        let got = seen.lock().unwrap().services.join("\n");
        assert!(got.contains("host:devices"), "{got}");
        assert!(got.contains("host-serial:ABC123:forward:tcp:45631;tcp:47631"), "{got}");
        assert!(got.contains("host-serial:ABC123:forward:tcp:45632;localabstract:pcdock"), "{got}");
        assert!(got.contains("host-serial:ABC123:killforward:tcp:45631"), "{got}");
    }

    #[test]
    fn adb_text_deadline_does_not_reset_on_each_read() {
        let (addr, _) = fake_adb("");
        let adb = Adb::new(addr);
        assert!(adb
            .exec_text_with_timeout("TEST", "test-dribble", Duration::from_millis(90))
            .unwrap_err()
            .contains("вышло время"));
        assert_eq!(
            adb.exec_text_with_timeout("TEST", "test-dribble", Duration::from_secs(2)).unwrap(),
            "xxxxxxxx"
        );
    }

    #[test]
    fn collects_server_failure_output_without_waiting_for_an_open_process() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut process, _) = listener.accept().unwrap();
        assert_eq!(startup_output(&mut client), None);
        process.write_all(b"  boot failed\n").unwrap();
        process.shutdown(std::net::Shutdown::Write).unwrap();
        client.set_nonblocking(false).unwrap();
        let mut ready = [0u8; 1];
        assert_ne!(client.peek(&mut ready).unwrap(), 0);
        assert_eq!(startup_output(&mut client).as_deref(), Some("boot failed"));
    }

    #[test]
    fn connection_releases_the_port_assigned_by_adb() {
        let (addr, mock) = fake_adb("ABC123\tdevice\n");
        let adb = Adb::new(addr);
        let apk = std::env::temp_dir().join(format!("pcdock-forward-test-{}.apk", std::process::id()));
        std::fs::write(&apk, b"test apk").unwrap();
        let spec = ServerSpec { apk: apk.clone(), socket: "pcdock-test".into() };
        let mut link = AdbLink::new(Config::default(), "ABC123", 0).with_server(adb, spec.clone());
        assert_eq!(link.start_server(&spec).unwrap().1, Some(46531));
        link.shutdown();
        assert_eq!(link.start_server(&spec).unwrap().1, Some(46531));
        drop(link);
        let history = mock.lock().unwrap().services.join("\n");
        let prefix = ":forward:norebind:tcp:0;localabstract:";
        let sockets: Vec<_> =
            history.lines().filter_map(|s| s.split_once(prefix).map(|(_, socket)| socket)).collect();
        assert_eq!(sockets.len(), 2);
        assert_ne!(sockets[0], sockets[1]);
        assert!(sockets
            .iter()
            .all(|s| s.starts_with("pcdock-test-") && history.contains(&format!("{SERVER_MAIN} {s}"))));
        assert_eq!(history.matches(":killforward:tcp:46531").count(), 2);
        std::fs::remove_file(apk).unwrap();
    }

    #[test]
    fn push_sends_the_file_and_rejects_bad_paths() {
        let (addr, seen) = fake_adb("");
        let adb = Adb::new(addr);
        let data = vec![7u8; 100_000];
        adb.push("ABC", "/data/local/tmp/x.apk", &data).unwrap();
        let st = seen.lock().unwrap();
        assert_eq!(st.pushed, vec![100_000]);
        assert!(st.services.contains(&"host:transport:ABC".to_string()));
        assert!(st.services.contains(&"exec:cat > /data/local/tmp/x.apk".to_string()));
        drop(st);
        assert!(adb.push("ABC", "/tmp/a b", &data).is_err());
        assert!(adb.push("ABC", "/tmp/a;rm -rf x", &data).is_err());
    }

    #[test]
    fn files_round_trip_through_push_pull_stat_list_and_remove() {
        let (addr, seen) = fake_adb("");
        let adb = Adb::new(addr);
        let data: Vec<u8> = (0..50_000u32).map(|i| (i % 251) as u8).collect();

        // Запись кусками.
        let mut w = adb.open_push("S", "/sdcard/Pictures/a.bin").unwrap();
        for chunk in data.chunks(7000) {
            w.write(chunk).unwrap();
        }
        assert_eq!(w.finish().unwrap(), "");
        assert_eq!(adb.file_size("S", "/sdcard/Pictures/a.bin").unwrap(), 50_000);

        // Чтение.
        let mut r = adb.open_pull("S", "/sdcard/Pictures/a.bin").unwrap();
        let mut got = Vec::new();
        r.read_to_end(&mut got).unwrap();
        assert_eq!(got, data);

        assert_eq!(adb.list_dir("S", "/sdcard/Pictures").unwrap(), vec!["a.bin"]);
        adb.media_scan("S", "/sdcard/Pictures/a.bin").unwrap();
        adb.remove_file("S", "/sdcard/Pictures/a.bin").unwrap();
        assert!(adb.file_size("S", "/sdcard/Pictures/a.bin").is_err());
        assert!(seen.lock().unwrap().files.is_empty());
    }

    #[test]
    fn remote_paths_are_checked() {
        for ok in ["/sdcard/a.png", "/storage/emulated/0/DCIM/x_1-2.jpg", "/data/local/tmp/pcdock-server.apk"]
        {
            assert!(check_remote_path(ok).is_ok(), "{ok}");
        }
        for bad in [
            "sdcard/a",
            "/sdcard/../data",
            "/sdcard/a b",
            "/sdcard/a;rm",
            "/sdcard/$HOME",
            "/sdcard/`x`",
            "/sdcard/a\nb",
            r"/sdcard/a\b",
            "/sdcard/*",
            "",
        ] {
            assert!(check_remote_path(bad).is_err(), "{bad:?}");
        }
        let adb = Adb::new("127.0.0.1:1");
        assert!(adb.open_push("S", "/sdcard/a b").is_err());
        assert!(adb.file_size("S", "../x").is_err());
    }

    #[test]
    fn spawn_keeps_the_server_alive_until_the_stream_is_dropped() {
        let (addr, seen) = fake_adb("");
        let adb = Adb::new(addr);
        let stream = adb.spawn("ABC", "CLASSPATH=/x app_process / com.device.server.Main pcdock").unwrap();
        let t0 = std::time::Instant::now();
        while seen.lock().unwrap().spawned_open == 0 && t0.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(seen.lock().unwrap().spawned_open, 1, "процесс запущен");
        drop(stream);
        while seen.lock().unwrap().spawned_open != 0 && t0.elapsed() < Duration::from_secs(4) {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(seen.lock().unwrap().spawned_open, 0, "закрытие потока завершает процесс");
    }

    /// Телефон для тестов связи: HELLO с `ADB_INPUT_ACK`, подтверждает пакеты ввода; первые `reject` пакетов Android
    /// отклоняет. Возвращает флаги пакетов ввода по порядку (0 — отчёты, 1 — ReleaseAll).
    fn fake_phone(listener: TcpListener, reject: usize) -> std::thread::JoinHandle<Vec<u8>> {
        use pcdock_core::packet::{CommandResult, PacketReader};
        std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            s.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
            let mut reader = PacketReader::new();
            let mut buf = [0u8; 4096];
            let mut inputs = Vec::new();
            let mut idle = 0;
            loop {
                match s.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        idle = 0;
                        reader.push(&buf[..n]);
                    }
                    Err(_) => {
                        idle += 1;
                        if idle >= 15 {
                            break;
                        }
                    }
                }
                while let Some(p) = reader.next_packet() {
                    match p.ptype {
                        PacketType::Hello => {
                            let hello = Hello {
                                version_max: 2,
                                version_min: 2,
                                capabilities: caps::ADB_INPUT_ACK,
                                role: Role::Device,
                                name: "phone".into(),
                            };
                            s.write_all(&hello.to_packet().encode()).unwrap();
                        }
                        PacketType::AdbInput => {
                            let req = u32::from_be_bytes(p.payload[..4].try_into().unwrap());
                            inputs.push(p.flags);
                            let ok = inputs.len() > reject;
                            let body = if ok { String::new() } else {
                                "injection failed: java.lang.IllegalStateException: Android отклонил событие ввода".into()
                            };
                            s.write_all(&CommandResult { req, ok, body }.to_packet().encode()).unwrap();
                        }
                        _ => {}
                    }
                }
            }
            inputs
        })
    }

    /// Связь с подтверждением ввода (как `AdbLink::new`) поверх `fake_phone`, сессия активна.
    fn active_link(addr: std::net::SocketAddr) -> AdbLink {
        let stream = TcpStream::connect(addr).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut config = Config::default();
        config.capabilities |= caps::ADB_INPUT_ACK;
        let mut link = AdbLink::with_stream(Session::new(config), stream);
        link.session.start(1000);
        for _ in 0..20 {
            link.poll().unwrap();
            if link.session.state() == State::Active {
                break;
            }
        }
        assert_eq!(link.session.state(), State::Active);
        link
    }

    #[test]
    fn adb_link_pumps_session_over_tcp() {
        // Пара сокетов: один конец у связи, другой играет телефон (подтверждает ввод — ADB_INPUT_ACK обязателен
        // для нажатий с 0.1.0-alpha.4; раньше телефон здесь молчал, и тест падал на «обновите APK сервера ADB»).
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let phone = fake_phone(listener, 0);
        let mut link = active_link(addr);
        assert!(link.is_connected());
        // Ввод уходит без ошибок (кнопка мыши при включённой мыши по умолчанию).
        link.input(&InputCmd::MouseButton { button: MouseButton::Left, down: true }).unwrap();
        link.input(&InputCmd::Scroll { ticks: 1.0 }).unwrap();
        link.input(&InputCmd::Touch {
            cid: 0,
            phase: TouchPhase::Down,
            x: 0.5,
            y: 0.5,
            width: None,
            height: None,
            pressure: None,
        })
        .unwrap();
        link.poll().unwrap();
        link.shutdown();
        assert!(!link.is_connected());
        phone.join().unwrap();
    }

    /// ВРЕМЕННО (pynelo, 07.12.2026): отклонённое Android нажатие — ошибка команды `input_rejected:` и явный
    /// ReleaseAll, канал не закрывается, следующий ввод проходит — убрать, когда автор сделает своё; см.
    /// docs/pcdock-requests/input-rejected.md (pynelo).
    #[test]
    fn rejected_input_keeps_the_link_and_releases_all() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let phone = fake_phone(listener, 1);
        let mut link = active_link(addr);
        let tap = |phase| InputCmd::Touch { cid: 0, phase, x: 0.5, y: 0.5, width: None, height: None, pressure: None };
        let err = link.input_confirmed(&tap(TouchPhase::Down)).unwrap_err();
        assert!(matches!(&err, LinkError::Fatal(e) if e.starts_with(INPUT_REJECTED) && e.contains("отклонил событие ввода")), "{err}");
        assert!(link.is_connected(), "отказ нажатия не рвёт связь");
        link.input_confirmed(&tap(TouchPhase::Down)).unwrap();
        link.input_confirmed(&tap(TouchPhase::Up)).unwrap();
        link.shutdown();
        assert_eq!(phone.join().unwrap(), [0, 1, 0, 0], "нажатие, ReleaseAll, затем следующее нажатие и отпускание");
    }

    /// ВРЕМЕННО (pynelo, 15.12.2026): Android отклонил и движение, и ACTION_CANCEL отпускания (ReleaseAll ответил
    /// отказом) — канал жив, поэтому это `input_rejected:` с исходной причиной, а не «устройство пропало»; связь цела,
    /// следующее нажатие проходит — убрать, когда автор сделает своё; см. docs/pcdock-requests/input-rejected.md (pynelo).
    #[test]
    fn rejected_release_all_keeps_the_link() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let phone = fake_phone(listener, 2);
        let mut link = active_link(addr);
        let tap = |phase| InputCmd::Touch { cid: 0, phase, x: 0.5, y: 0.5, width: None, height: None, pressure: None };
        let err = link.input_confirmed(&tap(TouchPhase::Down)).unwrap_err();
        assert!(
            matches!(&err, LinkError::Fatal(e) if e.starts_with(INPUT_REJECTED)
                && e.contains("отклонил событие ввода") && e.contains("; releaseAll: ")),
            "{err}"
        );
        assert!(link.is_connected(), "отказ ReleaseAll при живом канале не рвёт связь");
        link.input_confirmed(&tap(TouchPhase::Down)).unwrap();
        link.input_confirmed(&tap(TouchPhase::Up)).unwrap();
        link.shutdown();
        assert_eq!(phone.join().unwrap(), [0, 1, 0, 0], "нажатие, ReleaseAll, затем следующее нажатие и отпускание");
    }
}
