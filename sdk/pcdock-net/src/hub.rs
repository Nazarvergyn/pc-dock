use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(not(windows))]
use interprocess::local_socket::traits::Stream as _;
use interprocess::local_socket::{self, traits::Listener as _, ListenerOptions, ToNsName};
use interprocess::TryClone;
use serde_json::{json, Value};
use tungstenite::{
    handshake::server::{ErrorResponse, Request, Response},
    http::{uri::Authority, StatusCode},
    protocol::WebSocketConfig,
    Message,
};

use crate::outbox::{Out, Outbox};
use crate::{envelope, KIND_JSON};

const MAX_CLIENTS: usize = 64;
const AUTH_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const READ_POLL: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_AUTH_PACKET: usize = 8 * 1024;
const MAX_AUTH_FAILURES: u8 = 5;
const AUTH_WINDOW: Duration = Duration::from_secs(60);
const MAX_FAILURE_SOURCES: usize = 4096;

struct Connection {
    stopped: Arc<AtomicBool>,
    slots: Arc<Mutex<usize>>,
    out: Arc<Outbox>,
    peer: Option<IpAddr>,
    authenticated: AtomicBool,
    auth_deadline: Instant,
    activity: Mutex<Instant>,
}

impl Connection {
    fn touch(&self) {
        *self.activity.lock().unwrap() = Instant::now();
    }

    fn limit(&self) -> usize {
        if self.authenticated.load(Ordering::Relaxed) {
            crate::MAX_PACKET_SIZE
        } else {
            MAX_AUTH_PACKET
        }
    }

    fn active(&self) -> bool {
        !self.stopped.load(Ordering::Acquire) && !self.out.is_closed()
            && if self.authenticated.load(Ordering::Relaxed) {
                self.activity.lock().unwrap().elapsed() < IDLE_TIMEOUT
            } else {
                Instant::now() < self.auth_deadline
            }
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        *self.slots.lock().unwrap() -= 1;
    }
}

#[derive(Default)]
struct AuthFailures(HashMap<Option<IpAddr>, (Instant, u8)>);

impl AuthFailures {
    fn check<T>(
        &mut self,
        peer: Option<IpAddr>,
        now: Instant,
        verify: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        self.0.retain(|_, (expires, _)| now < *expires);
        match self.0.get(&peer) {
            Some((_, count)) if *count >= MAX_AUTH_FAILURES => return None,
            None if self.0.len() >= MAX_FAILURE_SOURCES => return None,
            _ => {}
        }
        let role = verify();
        if role.is_none() {
            self.0.entry(peer).or_insert((now + AUTH_WINDOW, 0)).1 += 1;
        }
        role
    }
}

/// Клиент демона: ящик, признак пройденной проверки пароля и данные демона (подписки и т. п.).
pub struct Client<D> {
    pub out: Arc<Outbox>,
    pub authed: bool,
    /// Роль по токену: `full` или та, что назначена токену через `add_role_token`.
    pub role: Arc<str>,
    pub data: D,
}

/// Что демон делает с клиентами. Всё остальное (носители, пароль, приветствие, разбор запросов) делает [`Hub`].
pub trait Handler<D>: Send + Sync + 'static {
    /// Данные нового клиента.
    fn client_data(&self) -> D;
    /// Приветствие: первое сообщение клиенту, до пароля.
    fn hello(&self) -> Value;
    /// Запрос клиента, прошедшего проверку пароля. `msg` — объект с полем `op`.
    fn on_json(&self, hub: &Hub<D>, client: u64, id: Option<u64>, msg: Value);
    /// Бинарный пакет клиента (тип 1 и выше), например данные файла.
    fn on_binary(&self, _hub: &Hub<D>, _client: u64, _kind: u8, _payload: Vec<u8>) {}
    /// Клиент ушёл (закрыл соединение или отключён как не читающий).
    fn on_close(&self, _hub: &Hub<D>, _client: u64, _data: D) {}
}

struct Inner<D> {
    stopped: Arc<AtomicBool>,
    clients: Mutex<HashMap<u64, Client<D>>>,
    next: AtomicU64,
    token: Option<Arc<str>>,
    /// Дополнительные токены с ограниченной ролью: (токен, роль).
    roles: Mutex<Vec<(Arc<str>, Arc<str>)>>,
    slots: Arc<Mutex<usize>>,
    auth_failures: Mutex<AuthFailures>,
    ws_origins: Mutex<Vec<String>>,
    handler: Arc<dyn Handler<D>>,
}

/// Клиенты и носители демона. Дёшево копируется (общее состояние за `Arc`).
pub struct Hub<D>(Arc<Inner<D>>, Option<Arc<ServerLifetime<D>>>);

struct ServerLifetime<D> {
    inner: Arc<Inner<D>>,
    listeners: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl<D> Drop for ServerLifetime<D> {
    fn drop(&mut self) {
        self.inner.stopped.store(true, Ordering::Release);
        for listener in self.listeners.get_mut().unwrap().drain(..) {
            let _ = listener.join();
        }
        for client in self.inner.clients.lock().unwrap().values() {
            client.out.close();
        }
    }
}

pub struct WeakHub<D>(std::sync::Weak<Inner<D>>);

impl<D> WeakHub<D> {
    pub fn upgrade(&self) -> Option<Hub<D>> {
        let inner = self.0.upgrade()?;
        (!inner.stopped.load(Ordering::Acquire)).then(|| Hub(inner, None))
    }
}

impl<D> Clone for Hub<D> {
    fn clone(&self) -> Self {
        Hub(self.0.clone(), self.1.clone())
    }
}

/// Сравнение без раннего выхода: время не зависит от того, сколько байт совпало.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        diff |= usize::from(a.get(i).copied().unwrap_or(0) ^ b.get(i).copied().unwrap_or(0));
    }
    diff == 0
}

fn with_id(mut v: Value, id: Option<u64>) -> String {
    if let (Some(id), Some(obj)) = (id, v.as_object_mut()) {
        obj.insert("id".into(), id.into());
    }
    v.to_string()
}

impl<D: Send + 'static> Hub<D> {
    /// С паролем: клиент первым сообщением шлёт `{"op":"Auth","token":"…"}`, до этого ему не отвечают.
    pub fn new(handler: impl Handler<D>, token: Option<String>) -> Self {
        let inner = Arc::new(Inner {
            stopped: Arc::default(),
            clients: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            token: token.filter(|t| !t.is_empty()).map(Arc::from),
            roles: Mutex::new(Vec::new()),
            slots: Arc::new(Mutex::new(0)),
            auth_failures: Mutex::new(AuthFailures::default()),
            ws_origins: Mutex::new(Vec::new()),
            handler: Arc::new(handler),
        });
        let owner = ServerLifetime { inner: inner.clone(), listeners: Mutex::default() };
        Hub(inner, Some(Arc::new(owner)))
    }

    pub fn downgrade(&self) -> WeakHub<D> {
        WeakHub(Arc::downgrade(&self.0))
    }

    fn listen<T>(&self, name: String, accept: impl Fn() -> io::Result<T> + Send + 'static,
        serve: impl Fn(&Hub<D>, T) + Send + 'static) -> io::Result<()> {
        let owner = self.1.as_ref().ok_or_else(|| io::Error::other("нет владельца слушателя"))?;
        let hub = Hub(self.0.clone(), None);
        let handle = thread::Builder::new().name(name).spawn(move || {
            while !hub.0.stopped.load(Ordering::Acquire) {
                match accept() {
                    Ok(stream) => serve(&hub, stream),
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(20)),
                    Err(_) => break,
                }
            }
        })?;
        owner.listeners.lock().unwrap().push(handle);
        Ok(())
    }

    /// Ещё один токен, дающий ограниченную роль (проверку роли делает обработчик). Пока есть такие токены,
    /// клиенты без авторизации не принимаются, даже если основного токена нет.
    pub fn add_role_token(&self, token: &str, role: &str) -> Result<(), String> {
        if token.is_empty() {
            return Err("пустой токен".into());
        }
        let mut roles = self.0.roles.lock().unwrap();
        if self.0.token.as_deref() == Some(token) || roles.iter().any(|(t, _)| t.as_ref() == token) {
            return Err("токен уже используется".into());
        }
        roles.push((Arc::from(token), Arc::from(role)));
        Ok(())
    }

    fn requires_auth(&self) -> bool {
        self.0.token.is_some() || !self.0.roles.lock().unwrap().is_empty()
    }

    pub fn allow_ws_origin(&self, origin: &str) -> Result<(), String> {
        if origin != "null" && origin_authority(origin).is_none() {
            return Err(format!("неверный Origin: {origin:?}"));
        }
        self.0.ws_origins.lock().unwrap().push(origin.into());
        Ok(())
    }

    /// Роль клиента.
    pub fn role_of(&self, client: u64) -> Arc<str> {
        self.0
            .clients
            .lock()
            .unwrap()
            .get(&client)
            .map(|c| c.role.clone())
            .unwrap_or_else(|| Arc::from("none"))
    }

    /// Работа с клиентами под замком. Внутри не вызывайте методы `Hub`, которые берут тот же замок.
    pub fn with_clients<R>(&self, f: impl FnOnce(&mut HashMap<u64, Client<D>>) -> R) -> R {
        f(&mut self.0.clients.lock().unwrap())
    }

    /// Ответ клиенту; если у запроса был `id`, ответ его повторяет. Не читающий клиент отключается.
    pub fn reply(&self, client: u64, id: Option<u64>, msg: Value) {
        let text = with_id(msg, id);
        let overflow = match self.0.clients.lock().unwrap().get(&client) {
            Some(c) => !c.out.json(text),
            None => false,
        };
        if overflow {
            self.remove_client(client);
        }
    }

    pub fn reply_wait(&self, client: u64, id: Option<u64>, msg: Value, timeout: std::time::Duration) {
        let out = self.with_clients(|clients| clients.get(&client).map(|c| c.out.clone()));
        if out.is_some_and(|out| !out.json_wait(with_id(msg, id), timeout)) {
            self.remove_client(client);
        }
    }

    pub fn error(&self, client: u64, id: Option<u64>, detail: impl Into<String>) {
        self.reply(client, id, json!({"ev": "Error", "detail": detail.into()}));
    }

    /// Рассылка события тем клиентам, прошедшим пароль, для которых `pick` вернул `true`.
    pub fn broadcast(&self, pick: impl Fn(&Client<D>) -> bool, msg: &Value) {
        let text = msg.to_string();
        let mut overflowed = Vec::new();
        {
            let map = self.0.clients.lock().unwrap();
            for (id, c) in map.iter().filter(|(_, c)| c.authed && pick(c)) {
                if !c.out.json(text.clone()) {
                    overflowed.push(*id);
                }
            }
        }
        for id in overflowed {
            self.remove_client(id);
        }
    }

    fn reserve(&self, peer: Option<IpAddr>) -> Option<Arc<Connection>> {
        {
            let mut slots = self.0.slots.lock().unwrap();
            if *slots >= MAX_CLIENTS {
                return None;
            }
            *slots += 1;
        }
        let now = Instant::now();
        Some(Arc::new(Connection {
            stopped: self.0.stopped.clone(),
            slots: self.0.slots.clone(),
            out: Arc::new(Outbox::new()),
            peer: peer.map(|ip| ip.to_canonical()),
            authenticated: AtomicBool::new(!self.requires_auth()),
            auth_deadline: now + AUTH_TIMEOUT,
            activity: Mutex::new(now),
        }))
    }

    fn add_client(&self, connection: &Connection) -> u64 {
        let id = self.0.next.fetch_add(1, Ordering::Relaxed);
        let authed = connection.authenticated.load(Ordering::Relaxed);
        let mut hello = self.0.handler.hello();
        if !authed {
            // Клиенты v1 проверяют версию протокола до Auth.
            if let Some(server) = hello.get_mut("server") {
                let value = server.as_str().unwrap_or("pcdock");
                *server = format!("{}/1", value.split('/').next().unwrap_or("pcdock")).into();
            }
        }
        connection.out.json(hello.to_string());
        let data = self.0.handler.client_data();
        let role = Arc::from(if authed { "full" } else { "none" });
        self.0.clients.lock().unwrap().insert(id, Client { out: connection.out.clone(), authed, role, data });
        id
    }

    /// Убирает клиента: закрывает его ящик и сообщает демону. Повторный вызов ничего не делает.
    pub fn remove_client(&self, id: u64) {
        let removed = self.0.clients.lock().unwrap().remove(&id);
        if let Some(c) = removed {
            c.out.close();
            self.0.handler.on_close(self, id, c.data);
        }
    }

    /// Разбор пакета клиента.
    fn on_packet(&self, connection: &Connection, id: u64, kind: u8, body: &[u8]) {
        if !connection.active() {
            return;
        }
        connection.touch();
        if kind != KIND_JSON {
            let authed = self.0.clients.lock().unwrap().get(&id).is_some_and(|c| c.authed);
            if authed {
                self.0.handler.on_binary(self, id, kind, body.to_vec());
            }
            return;
        }
        let msg: Value = match serde_json::from_slice(body) {
            Ok(v) => v,
            Err(e) => return self.error(id, None, format!("плохая команда: {e}")),
        };
        let req_id = msg.get("id").and_then(Value::as_u64);
        let Some(op) = msg.get("op").and_then(Value::as_str) else {
            return self.error(id, req_id, "плохая команда: нет поля op");
        };
        if op == "Auth" {
            if msg
                .as_object()
                .is_some_and(|fields| fields.keys().any(|key| !matches!(key.as_str(), "op" | "id" | "token")))
                || !msg["token"].is_string()
            {
                return self.error(
                    id,
                    req_id,
                    "плохая команда Auth: ожидаются op, token и необязательный id",
                );
            }
            let given = msg.get("token").and_then(Value::as_str).unwrap_or("");
            let role = self.0.auth_failures.lock().unwrap().check(connection.peer, Instant::now(), || {
                let roles = self.0.roles.lock().unwrap();
                match &self.0.token {
                    Some(want) if constant_time_eq(want.as_bytes(), given.as_bytes()) => {
                        Some(Arc::from("full"))
                    }
                    None if roles.is_empty() => Some(Arc::from("full")),
                    _ => roles
                        .iter()
                        .find(|(t, _)| constant_time_eq(t.as_bytes(), given.as_bytes()))
                        .map(|(_, r)| r.clone()),
                }
            });
            if let Some(role) = role {
                let mut clients = self.0.clients.lock().unwrap();
                if let Some(c) = clients.get_mut(&id) {
                    if c.authed && c.role != role {
                        drop(clients);
                        return self.error(id, req_id, "для изменения роли откройте новое соединение");
                    }
                    c.authed = true;
                    c.role = role;
                    connection.authenticated.store(true, Ordering::Relaxed);
                }
                drop(clients);
                let mut response = json!({"ev": "Authed"});
                if let Some(server) = self.0.handler.hello().get("server") {
                    response["server"] = server.clone();
                }
                return self.reply(id, req_id, response);
            }
            return self.error(id, req_id, "неверный токен");
        }
        let authed = self.0.clients.lock().unwrap().get(&id).is_some_and(|c| c.authed);
        if !authed {
            return self.error(id, req_id, "нужна авторизация: первым пошлите op=Auth");
        }
        self.0.handler.on_json(self, id, req_id, msg);
    }

    fn read_loop(&self, id: u64, connection: &Connection, rd: &mut impl Read) {
        loop {
            let mut len = [0u8; 4];
            if !read_exact_live(rd, connection, &mut len) {
                break;
            }
            let len = u32::from_le_bytes(len) as usize;
            if len == 0 || len > connection.limit() {
                break;
            }
            let mut buf = vec![0u8; len];
            if !read_exact_live(rd, connection, &mut buf) {
                break;
            }
            self.on_packet(connection, id, buf[0], &buf[1..]);
        }
        self.remove_client(id);
    }

    /// TCP-слушатель: свой поток, на клиента два потока (чтение и запись).
    pub fn run_tcp(&self, addr: &str) -> io::Result<std::net::SocketAddr> {
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        if !local.ip().to_canonical().is_loopback() {
            self.check_listener_token()?;
        }
        listener.set_nonblocking(true)?;
        self.listen(format!("tcp-{local}"), move || listener.accept().map(|(s, _)| s), |me, stream| {
            let Ok(peer) = stream.peer_addr() else { return };
            let Some(connection) = me.reserve(Some(peer.ip())) else { return };
            if stream.set_nonblocking(false).is_ok()
                && stream.set_read_timeout(Some(READ_POLL)).is_ok()
                && stream.set_write_timeout(Some(WRITE_TIMEOUT)).is_ok()
                && stream.set_nodelay(true).is_ok()
            {
                if let Ok(reader) = stream.try_clone() {
                    me.serve_stream(connection, reader, stream);
                }
            }
        })?;
        Ok(local)
    }

    fn check_listener_token(&self) -> io::Result<()> {
        if !self.requires_auth() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "нужен токен клиента"));
        }
        Ok(())
    }

    /// Веб-сокеты для браузеров: текст — JSON, бинарные фреймы — `[тип][нагрузка]`.
    pub fn run_ws(&self, addr: &str) -> io::Result<std::net::SocketAddr> {
        self.check_listener_token()?;
        let listener = TcpListener::bind(addr)?;
        let local = listener.local_addr()?;
        listener.set_nonblocking(true)?;
        self.listen(format!("ws-{local}"), move || listener.accept().map(|(s, _)| s), |me, s| {
            let Ok(peer) = s.peer_addr() else { return };
            let Some(connection) = me.reserve(Some(peer.ip())) else { return };
            let me = me.clone();
            let _ =
                thread::Builder::new().name("ws-client".into()).spawn(move || me.serve_ws(connection, s));
        })?;
        Ok(local)
    }

    fn serve_ws(&self, connection: Arc<Connection>, socket: TcpStream) {
        if socket.set_nonblocking(false).is_err()
            || socket.set_write_timeout(Some(WRITE_TIMEOUT)).is_err()
            || socket.set_nodelay(true).is_err()
        {
            return;
        }
        let socket = WsSocket { socket, connection: &connection, handshake: true };
        #[allow(clippy::result_large_err)] // Сигнатуру callback задаёт tungstenite.
        let callback = |request: &Request, response: Response| {
            let allowed = self.0.ws_origins.lock().unwrap();
            if ws_origin_allowed(request, &allowed) {
                Ok(response)
            } else {
                let mut denied = ErrorResponse::new(Some("Origin forbidden".into()));
                *denied.status_mut() = StatusCode::FORBIDDEN;
                Err(denied)
            }
        };
        let config = WebSocketConfig {
            max_message_size: Some(MAX_AUTH_PACKET),
            max_frame_size: Some(MAX_AUTH_PACKET),
            ..Default::default()
        };
        let Ok(mut ws) = tungstenite::accept_hdr_with_config(socket, callback, Some(config)) else { return };
        ws.get_mut().handshake = false;
        if ws.get_ref().socket.set_read_timeout(Some(Duration::from_millis(20))).is_err() {
            return;
        }
        let id = self.add_client(&connection);
        while connection.active() {
            // При постоянном потоке файлов и видео входящие команды тоже должны обслуживаться.
            for _ in 0..8 {
                let Some(msg) = connection.out.pop_now() else { break };
                let frame = match msg {
                    Out::Json(text) => Message::Text(text),
                    Out::Binary { kind, mut payload } => {
                        payload.insert(0, kind);
                        Message::Binary(payload)
                    }
                };
                if ws.send(frame).is_err() {
                    self.remove_client(id);
                    return;
                }
                connection.touch();
            }
            match ws.read() {
                Ok(Message::Text(text)) => self.on_packet(&connection, id, KIND_JSON, text.as_bytes()),
                Ok(Message::Binary(b)) if !b.is_empty() => self.on_packet(&connection, id, b[0], &b[1..]),
                Ok(Message::Close(_)) => break,
                Ok(_) => connection.touch(),
                Err(tungstenite::Error::Io(e)) if transient_read_error(&e) => {}
                Err(_) => break,
            }
            let limit = Some(connection.limit());
            if ws.get_config().max_message_size != limit {
                ws.set_config(|c| {
                    c.max_message_size = limit;
                    c.max_frame_size = limit;
                });
            }
        }
        self.remove_client(id);
    }

    /// Локальная труба: имя в пространстве имён ОС (Linux: абстрактный unix-сокет; Windows: именованный канал).
    pub fn run_local(&self, name: &str) -> io::Result<()> {
        self.check_listener_token()?;
        let ns = name
            .to_owned()
            .to_ns_name::<local_socket::GenericNamespaced>()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("плохое имя трубы: {e:?}")))?;
        let options = ListenerOptions::new().name(ns).nonblocking(local_socket::ListenerNonblockingMode::Accept);
        #[cfg(windows)]
        let options = {
            use interprocess::os::windows::{
                local_socket::ListenerOptionsExt, security_descriptor::SecurityDescriptor,
            };
            let dacl = widestring::u16cstr!("D:P(A;;GA;;;OW)(A;;GA;;;SY)");
            options.security_descriptor(SecurityDescriptor::deserialize(dacl)?)
        };
        let listener = options.create_sync()?;
        self.listen("local".into(), move || listener.accept(), |me, stream| {
            let Some(connection) = me.reserve(None) else { return };
            #[cfg(not(windows))]
            {
                let configured = stream.set_recv_timeout(Some(READ_POLL))
                    .and_then(|_| stream.set_send_timeout(Some(WRITE_TIMEOUT)));
                if configured.is_err() {
                    return;
                }
                if let Ok(reader) = stream.try_clone() {
                    me.serve_stream(connection, reader, stream);
                }
            }
            // Windows: блокирующая труба под затворами (см. `pipe.rs`); живость соединения проверяет сторож.
            #[cfg(windows)]
            if let Ok(reader) = stream.try_clone() {
                let alive = |c: &Arc<Connection>| -> Option<crate::pipe::Alive> {
                    let c = c.clone();
                    Some(Box::new(move || c.active()))
                };
                let rd = crate::pipe::GatedPipe::new(reader, None, alive(&connection));
                let wr = crate::pipe::GatedPipe::new(stream, Some(WRITE_TIMEOUT), alive(&connection));
                me.serve_stream(connection, rd, wr);
            }
        })?;
        Ok(())
    }

    fn serve_stream(
        &self,
        connection: Arc<Connection>,
        mut rd: impl Read + Send + 'static,
        mut wr: impl Write + Send + 'static,
    ) {
        let id = self.add_client(&connection);
        let me = self.clone();
        let read_conn = connection.clone();
        let reader = thread::Builder::new()
            .name(format!("read-{id}"))
            .spawn(move || me.read_loop(id, &read_conn, &mut rd));
        if reader.is_err() {
            self.remove_client(id);
            return;
        }
        let me = self.clone();
        let writer = thread::Builder::new().name(format!("write-{id}")).spawn(move || {
            while let Some(msg) = connection.out.pop_blocking() {
                if let Err(e) = write_all_live(&mut wr, &connection, &encode(&msg)) {
                    if e.kind() == io::ErrorKind::TimedOut {
                        eprintln!("клиент {id}: запись не прошла за {} с — отключаю", WRITE_TIMEOUT.as_secs());
                    }
                    break;
                }
                connection.touch();
            }
            me.remove_client(id);
        });
        if writer.is_err() {
            self.remove_client(id);
        }
    }
}

/// Чтение без ожидания: «данных пока нет» — `WouldBlock`, закрытый канал — `Ok(0)`. Клиент читает так
/// приветствие со сроком 5 с: у блокирующей трубы нет таймаута чтения.
///
/// Сначала спрашиваем `PeekNamedPipe`, сколько байт ждёт, и читаем только когда они есть (в режиме
/// `PIPE_NOWAIT` пустой `ReadFile` давал `ERROR_NO_DATA`, а `interprocess` превращал его в конец потока).
#[cfg(windows)]
pub fn read_nonblocking_pipe(stream: &mut local_socket::Stream, dst: &mut [u8]) -> io::Result<usize> {
    use std::os::windows::io::{AsHandle, AsRawHandle};
    use windows_sys::Win32::Foundation::{ERROR_BROKEN_PIPE, ERROR_PIPE_NOT_CONNECTED};
    use windows_sys::Win32::System::Pipes::PeekNamedPipe;

    if dst.is_empty() {
        return Ok(0);
    }
    let local_socket::Stream::NamedPipe(pipe) = &*stream;
    let mut available = 0u32;
    // SAFETY: дескриптор живой (его держит `stream`), буфер не передаём, счётчик — локальная переменная.
    let ok = unsafe {
        PeekNamedPipe(
            pipe.as_handle().as_raw_handle() as _,
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            &mut available,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        let e = io::Error::last_os_error();
        return match e.raw_os_error() {
            Some(code) if code == ERROR_BROKEN_PIPE as i32 || code == ERROR_PIPE_NOT_CONNECTED as i32 => Ok(0),
            _ => Err(e),
        };
    }
    if available == 0 {
        return Err(io::ErrorKind::WouldBlock.into());
    }
    stream.read(dst)
}

/// Пишет пакет целиком за `WRITE_TIMEOUT`; не успел — `TimedOut`, соединение закрыто — `ConnectionAborted`.
fn write_all_live(wr: &mut impl Write, c: &Connection, mut data: &[u8]) -> io::Result<()> {
    let end = Instant::now() + WRITE_TIMEOUT;
    while !data.is_empty() {
        if !c.active() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if Instant::now() >= end {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match wr.write(data) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => data = &data[n..],
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => thread::sleep(Duration::from_millis(1)),
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn read_exact_live(rd: &mut impl Read, c: &Connection, mut dst: &mut [u8]) -> bool {
    while !dst.is_empty() && c.active() {
        match rd.read(dst) {
            Ok(0) => break,
            Ok(n) => dst = &mut dst[n..],
            Err(e) if transient_read_error(&e) => {}
            Err(_) => break,
        }
    }
    dst.is_empty()
}

fn transient_read_error(e: &io::Error) -> bool {
    matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
}

struct WsSocket<'a> {
    socket: TcpStream,
    connection: &'a Connection,
    handshake: bool,
}

impl Read for WsSocket<'_> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if !self.connection.active() {
            return Err(io::ErrorKind::ConnectionAborted.into());
        }
        if self.handshake {
            let remaining = self.connection.auth_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            self.socket.set_read_timeout(Some(remaining))?;
        }
        self.socket.read(dst)
    }
}

impl Write for WsSocket<'_> {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.socket.write(src)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

fn origin_authority(origin: &str) -> Option<Authority> {
    let (scheme, host) = origin.split_once("://")?;
    if !matches!(scheme, "http" | "https") || host.contains(['/', '?', '#', '@', ',']) {
        return None;
    }
    host.parse().ok()
}

fn ws_origin_allowed(request: &Request, allowed: &[String]) -> bool {
    let mut origins = request.headers().get_all("origin").iter();
    let Some(header) = origins.next() else { return true }; // Клиенты вне браузера.
    if origins.next().is_some() {
        return false;
    }
    let Ok(origin) = header.to_str() else { return false };
    origin == "null"
        || allowed.iter().any(|item| item == origin)
        || origin_authority(origin).is_some_and(|host| {
            let host = host.host().trim_matches(['[', ']']);
            host.eq_ignore_ascii_case("localhost")
                || host.parse::<IpAddr>().is_ok_and(|ip| ip.to_canonical().is_loopback())
        })
}

fn encode(msg: &Out) -> Vec<u8> {
    match msg {
        Out::Json(text) => envelope(KIND_JSON, text.as_bytes()),
        Out::Binary { kind, payload } => envelope(*kind, payload),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tungstenite::client::IntoClientRequest;

    struct Echo;

    impl Handler<()> for Echo {
        fn client_data(&self) {}

        fn hello(&self) -> Value {
            json!({"ev": "Hello", "protocol": 1, "server": "pcdockd/test-build"})
        }

        fn on_json(&self, hub: &Hub<()>, client: u64, id: Option<u64>, _: Value) {
            hub.reply(client, id, json!({"ev": "Ok"}));
        }
    }

    #[test]
    fn websocket_and_local_listeners_require_credentials_on_loopback() {
        let hub = Hub::new(Echo, None);
        assert_eq!(hub.run_ws("127.0.0.1:0").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            hub.run_local("pcdock-test-no-secret").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(hub.run_tcp("0.0.0.0:0").unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn websocket_checks_browser_origins_on_the_handshake() {
        let hub = Hub::new(Echo, Some("secret".into()));
        hub.allow_ws_origin("https://dock.example").unwrap();
        assert!(hub.allow_ws_origin("https://dock.example/path").is_err());
        let address = hub.run_ws("127.0.0.1:0").unwrap();
        for origin in ["null", "http://localhost:3000", "http://[::1]", "https://dock.example"] {
            let mut request = format!("ws://{address}").into_client_request().unwrap();
            request.headers_mut().insert("origin", origin.parse().unwrap());
            let (mut ws, _) = tungstenite::connect(request).unwrap();
            let hello: Value = serde_json::from_str(ws.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(hello["server"], "pcdockd/1");
        }
        for origin in ["https://elsewhere.example", "http://localhost.example", "https://dock.example:444"] {
            let mut request = format!("ws://{address}").into_client_request().unwrap();
            request.headers_mut().insert("origin", origin.parse().unwrap());
            assert!(
                matches!(tungstenite::connect(request), Err(tungstenite::Error::Http(r)) if r.status() == StatusCode::FORBIDDEN)
            );
        }
    }

    #[test]
    fn client_limit_includes_pending_handshakes_and_releases_slots() {
        let hub = Hub::new(Echo, Some("secret".into()));
        let mut accepted: Vec<_> = (0..MAX_CLIENTS).map(|_| hub.reserve(None).unwrap()).collect();
        assert!(hub.reserve(None).is_none());
        accepted.pop();
        assert!(hub.reserve(None).is_some());
    }

    #[test]
    fn build_version_is_sent_only_after_authentication() {
        let hub = Hub::new(Echo, Some("secret".into()));
        let connection = hub.reserve(None).unwrap();
        let id = hub.add_client(&connection);
        let Some(Out::Json(hello)) = connection.out.pop_now() else {
            panic!("нет приветствия")
        };
        assert_eq!(serde_json::from_str::<Value>(&hello).unwrap()["server"], "pcdockd/1");
        hub.on_packet(&connection, id, KIND_JSON, br#"{"op":"Auth","token":"secret"}"#);
        let Some(Out::Json(authed)) = connection.out.pop_now() else { panic!("нет ответа Auth") };
        assert_eq!(serde_json::from_str::<Value>(&authed).unwrap()["server"], "pcdockd/test-build");
    }

    #[test]
    fn expired_auth_and_idle_connections_are_closed() {
        let hub = Hub::new(Echo, Some("secret".into()));
        let mut connection = hub.reserve(None).unwrap();
        Arc::get_mut(&mut connection).unwrap().auth_deadline = Instant::now();
        let id = hub.add_client(&connection);
        let auth = envelope(KIND_JSON, br#"{"op":"Auth","token":"secret"}"#);
        let mut input = auth.as_slice();
        hub.read_loop(id, &connection, &mut input);
        assert!(connection.out.is_closed());
        assert_eq!(input, auth); // Данные не продлевают срок на Auth.

        let connection = hub.reserve(None).unwrap();
        let id = hub.add_client(&connection);
        hub.on_packet(&connection, id, KIND_JSON, br#"{"op":"Auth","token":"secret"}"#);
        assert_eq!(hub.role_of(id).as_ref(), "full");
        *connection.activity.lock().unwrap() -= IDLE_TIMEOUT;
        hub.read_loop(id, &connection, &mut input);
        assert!(connection.out.is_closed());
    }

    #[test]
    fn failed_attempts_are_shared_by_connections_from_one_address() {
        let hub = Hub::new(Echo, Some("secret".into()));
        let peer = Some("127.0.0.1".parse().unwrap());
        for _ in 0..MAX_AUTH_FAILURES {
            let connection = hub.reserve(peer).unwrap();
            let id = hub.add_client(&connection);
            hub.on_packet(&connection, id, KIND_JSON, br#"{"op":"Auth","token":"wrong"}"#);
            hub.remove_client(id);
        }
        let try_auth = |peer| {
            let connection = hub.reserve(peer).unwrap();
            let id = hub.add_client(&connection);
            hub.on_packet(&connection, id, KIND_JSON, br#"{"op":"Auth","token":"secret"}"#);
            let role = hub.role_of(id);
            hub.remove_client(id);
            role
        };
        assert_eq!(try_auth(peer).as_ref(), "none");
        assert_eq!(try_auth(Some("127.0.0.2".parse().unwrap())).as_ref(), "full");
        assert!(hub
            .0
            .auth_failures
            .lock()
            .unwrap()
            .check(peer, Instant::now() + AUTH_WINDOW, || Some(()))
            .is_some());
    }

    #[test]
    fn token_comparison_uses_the_full_length() {
        assert!(!constant_time_eq(b"abc", &[b"abc".as_slice(), &[0; 256]].concat()));
    }
}
