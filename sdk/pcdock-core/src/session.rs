//! Сессия на стороне хоста (PROTOCOL.md §5): рукопожатие, согласование версии, keep-alive,
//! разбор входящего потока и команды ввода.
//!
//! Модуль не выполняет ввод-вывод и не читает часы. Адаптер:
//! 1. передаёт прочитанные из транспорта байты в [`Session::handle_input`];
//! 2. раз в [`Session::next_timeout`] вызывает [`Session::handle_timeout`];
//! 3. забирает через [`Session::poll_transmit`] то, что нужно отправить (байты потока или USB-запросы);
//! 4. забирает через [`Session::poll_event`] события для фронтенда.
//!
//! Время (`now_ms`) — любые монотонные миллисекунды, их даёт вызывающий.

use crate::hid::{AoaStrings, ControlRequest};
use crate::input::{DeviceKind, HidConfig, Input, InputError, MouseButton, TouchPoint};
use crate::packet::*;
use std::collections::VecDeque;

const MAX_PENDING_TRANSMITS: usize = 2048;
const MAX_PENDING_EVENTS: usize = 256;
const MAX_EVENT_BYTES: usize = 64 * 1024 * 1024;
const MAX_MEDIA_EVENTS: usize = MAX_PENDING_EVENTS / 2;
const MAX_MEDIA_BYTES: usize = MAX_EVENT_BYTES / 2;
pub const MAX_COMMAND_BYTES: usize = 16 * 1024;

/// Настройки SDK. Всё, что здесь есть, пользователь библиотеки может менять.
#[derive(Clone, Debug)]
pub struct Config {
    /// Имя реализации для `Hello` (например, "mygame-tester/1.0").
    pub name: String,
    /// Возможности, которые хост готов принимать (`packet::caps`).
    pub capabilities: u32,
    /// Строки AOA. Должны совпадать с фильтром приложения-приёмника.
    pub aoa: AoaStrings,
    pub hid: HidConfig,
    /// Если задано, отправляется телефону сразу после согласования.
    pub stream: Option<SetStream>,
    /// Как часто слать `PING`.
    pub ping_interval_ms: u64,
    /// Через сколько без пакетов от телефона считать его недоступным.
    pub peer_timeout_ms: u64,
    /// Как часто повторять `HELLO`, пока телефон не ответил.
    pub hello_retry_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            name: format!("pcdock-core/{}", env!("CARGO_PKG_VERSION")),
            capabilities: caps::VIDEO_JPEG | caps::AUDIO_PCM | caps::AUDIO_OPUS | caps::ROTATION,
            aoa: AoaStrings::default(),
            hid: HidConfig::default(),
            stream: None,
            ping_interval_ms: 2000,
            peer_timeout_ms: 6000,
            hello_retry_ms: 1000,
        }
    }
}

/// То, что адаптер должен отправить.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Transmit {
    /// Записать байты в транспорт (bulk OUT / сокет).
    Stream(Vec<u8>),
    /// Выполнить USB control transfer.
    Control(ControlRequest),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisconnectReason {
    /// От телефона давно нет пакетов.
    Timeout,
    /// Версии протокола несовместимы.
    VersionMismatch,
    /// Телефон прислал `ERROR`.
    PeerError(ErrorMsg),
    /// Закрыто вызовом [`Session::close`] (например, пропал USB).
    Closed,
    /// Транспорт не успел забрать накопленные сообщения.
    Overloaded,
}

/// События для фронтенда.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Event {
    Connected {
        version: u16,
        capabilities: u32,
        peer_name: String,
    },
    Display(DisplayInfo),
    Video(VideoFrame),
    AudioConfig(AudioConfig),
    Audio(AudioFrame),
    Status(Status),
    /// Ответ компаньона на команду.
    CommandResult(CommandResult),
    /// Телефон не ответил на `HELLO` за `peer_timeout_ms`. Вероятно, приложение-приёмник не запущено:
    /// адаптер может сбросить USB, чтобы телефон заново прошёл через режим аксессуара.
    PeerSilent,
    /// Пришёл пакет, который не удалось разобрать (он пропущен).
    Malformed(String),
    Disconnected(DisconnectReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Ещё не запущена или остановлена после закрытия.
    Idle,
    /// `HELLO` отправлен, ждём ответ телефона.
    Connecting,
    Active,
}

#[derive(Debug)]
pub struct Session {
    cfg: Config,
    state: State,
    reader: PacketReader,
    tx: VecDeque<Transmit>,
    events: VecDeque<(Event, usize, bool)>,
    event_bytes: usize,
    media_events: usize,
    media_bytes: usize,
    input: Input,
    version: u16,
    negotiated_caps: u32,
    display: Option<DisplayInfo>,
    rotation_release: bool,
    started_ms: u64,
    hello_sent_ms: u64,
    last_rx_ms: u64,
    last_ping_ms: u64,
    nonce: u64,
    silent_reported: bool,
}

impl Session {
    pub fn new(cfg: Config) -> Self {
        let input = Input::new(cfg.hid.clone());
        Self {
            cfg,
            state: State::Idle,
            reader: PacketReader::new(),
            tx: VecDeque::new(),
            events: VecDeque::new(),
            event_bytes: 0,
            media_events: 0,
            media_bytes: 0,
            input,
            version: 0,
            negotiated_caps: 0,
            display: None,
            rotation_release: false,
            started_ms: 0,
            hello_sent_ms: 0,
            last_rx_ms: 0,
            last_ping_ms: 0,
            nonce: 0,
            silent_reported: false,
        }
    }

    pub fn state(&self) -> State {
        self.state
    }

    pub fn config(&self) -> &Config {
        &self.cfg
    }

    pub fn set_name(&mut self, name: &str) {
        self.cfg.name = name.to_owned();
    }

    pub fn input(&self) -> &Input {
        &self.input
    }

    /// Возвращает состояние ввода после неудачной отправки, когда транспорт остаётся открытым.
    pub fn restore_input(&mut self, input: Input) {
        self.input = input;
    }

    /// Последняя полученная информация об экране.
    pub fn display(&self) -> Option<DisplayInfo> {
        self.display
    }

    pub fn negotiated_version(&self) -> u16 {
        self.version
    }

    pub fn negotiated_capabilities(&self) -> u32 {
        self.negotiated_caps
    }

    /// Сообщает, сколько байт отброшено при перестройке потока.
    pub fn dropped_bytes(&self) -> u64 {
        self.reader.dropped_bytes()
    }

    fn local_hello(&self) -> Hello {
        Hello {
            version_max: PROTOCOL_VERSION,
            version_min: PROTOCOL_VERSION,
            capabilities: self.cfg.capabilities,
            role: Role::Host,
            name: self.cfg.name.clone(),
        }
    }

    fn send_packet(&mut self, p: Packet) {
        if self.tx.len() < MAX_PENDING_TRANSMITS {
            self.tx.push_back(Transmit::Stream(p.encode()));
        } else {
            self.finish(DisconnectReason::Overloaded);
        }
    }

    fn queue_controls(&mut self, requests: Vec<ControlRequest>) -> bool {
        if self.tx.len() + requests.len() <= MAX_PENDING_TRANSMITS {
            self.tx.extend(requests.into_iter().map(Transmit::Control));
            true
        } else {
            self.finish(DisconnectReason::Overloaded);
            false
        }
    }

    /// Телефон перешёл в режим аксессуара и транспорт открыт: начинаем сессию.
    /// Отправляет `HELLO` и регистрирует включённые устройства ввода.
    pub fn start(&mut self, now_ms: u64) {
        self.reader.clear();
        self.tx.clear();
        self.clear_events();
        self.display = None;
        self.rotation_release = false;
        self.version = 0;
        self.negotiated_caps = 0;
        self.state = State::Connecting;
        self.started_ms = now_ms;
        self.hello_sent_ms = now_ms;
        self.last_rx_ms = now_ms;
        self.last_ping_ms = now_ms;
        self.silent_reported = false;
        let hello = self.local_hello().to_packet();
        self.send_packet(hello);
        let mut ctrl = Vec::new();
        self.input.start(&mut ctrl);
        self.queue_controls(ctrl);
    }

    /// Транспорт потерян (например, кабель выдернули). Сессия закрывается, ввод сбрасывается.
    pub fn close(&mut self) {
        if self.state != State::Idle {
            self.finish(DisconnectReason::Closed);
        }
    }

    fn finish(&mut self, reason: DisconnectReason) {
        self.state = State::Idle;
        self.tx.clear();
        self.input.stop();
        let bytes = match &reason {
            DisconnectReason::PeerError(error) => error.message.len(),
            _ => 0,
        };
        if self.events.len() >= MAX_PENDING_EVENTS || bytes > MAX_EVENT_BYTES - self.event_bytes {
            self.clear_events();
        }
        self.event_bytes += bytes;
        self.events.push_back((Event::Disconnected(reason), bytes, false));
    }

    fn clear_events(&mut self) {
        self.events.clear();
        self.event_bytes = 0;
        self.media_events = 0;
        self.media_bytes = 0;
    }

    fn push_event(&mut self, event: Event) {
        let (bytes, media) = match &event {
            Event::Video(frame) => (frame.data.len(), true),
            Event::Audio(frame) => (frame.data.len(), true),
            Event::CommandResult(reply) => (reply.body.len(), false),
            Event::Connected { peer_name, .. } => (peer_name.len(), false),
            Event::Status(status) => (status.detail.len(), false),
            Event::Malformed(detail) => (detail.len(), false),
            _ => (0, false),
        };
        let full = self.events.len() >= MAX_PENDING_EVENTS - 1 || bytes > MAX_EVENT_BYTES - self.event_bytes;
        if media && (full || self.media_events >= MAX_MEDIA_EVENTS || bytes > MAX_MEDIA_BYTES - self.media_bytes) {
            return;
        }
        if full {
            self.finish(DisconnectReason::Overloaded);
            return;
        }
        if media {
            self.media_events += 1;
            self.media_bytes += bytes;
        }
        self.event_bytes += bytes;
        self.events.push_back((event, bytes, media));
    }

    /// Байты, прочитанные из транспорта. При отставании потребителя медиа пропускаются,
    /// а переполнение очереди управляющими событиями закрывает сессию с `Overloaded`.
    pub fn handle_input(&mut self, now_ms: u64, data: &[u8]) {
        for chunk in data.chunks(64 * 1024) {
            if self.state == State::Idle {
                break;
            }
            self.reader.push(chunk);
            while self.state != State::Idle {
                let Some(packet) = self.reader.next_packet() else { break };
                self.last_rx_ms = now_ms;
                self.handle_packet(packet);
            }
        }
    }

    fn malformed(&mut self, what: &str, e: DecodeError) {
        self.push_event(Event::Malformed(format!("{what}: {e}")));
    }

    fn handle_packet(&mut self, packet: Packet) {
        match packet.ptype {
            PacketType::Hello => self.handle_hello(&packet),
            PacketType::Error => match ErrorMsg::from_payload(&packet.payload) {
                Ok(e) => {
                    self.push_event(Event::Status(Status { code: e.code, detail: e.message.clone() }));
                    if self.state != State::Idle {
                        self.finish(DisconnectReason::PeerError(e));
                    }
                }
                Err(e) => self.malformed("ERROR", e),
            },
            _ if self.state != State::Active => {} // до согласования принимаем только HELLO/ERROR
            PacketType::Ping => match nonce_from_payload(&packet.payload) {
                Ok(n) => self.send_packet(pong_packet(n)),
                Err(e) => self.malformed("PING", e),
            },
            PacketType::Pong => {}
            PacketType::DisplayInfo => match DisplayInfo::from_payload(&packet.payload) {
                Ok(d) => self.handle_display(d),
                Err(e) => self.malformed("DISPLAY_INFO", e),
            },
            PacketType::VideoFrame => match VideoFrame::from_packet(&packet) {
                Ok(f) => self.push_event(Event::Video(f)),
                Err(e) => self.malformed("VIDEO_FRAME", e),
            },
            PacketType::AudioConfig => match AudioConfig::from_payload(&packet.payload) {
                Ok(c) => self.push_event(Event::AudioConfig(c)),
                Err(e) => self.malformed("AUDIO_CONFIG", e),
            },
            PacketType::AudioFrame => match AudioFrame::from_payload(&packet.payload) {
                Ok(f) => self.push_event(Event::Audio(f)),
                Err(e) => self.malformed("AUDIO_FRAME", e),
            },
            PacketType::CommandResult => match CommandResult::from_payload(&packet.payload) {
                Ok(r) => self.push_event(Event::CommandResult(r)),
                Err(e) => self.malformed("COMMAND_RESULT", e),
            },
            PacketType::Status => match Status::from_payload(&packet.payload) {
                Ok(s) => self.push_event(Event::Status(s)),
                Err(e) => self.malformed("STATUS", e),
            },
            // VideoConfig, RequestFrame, SetStream и неизвестные типы хосту ни к чему: пропускаем.
            _ => {}
        }
    }

    fn handle_hello(&mut self, packet: &Packet) {
        let remote = match Hello::from_payload(&packet.payload) {
            Ok(h) => h,
            Err(e) => return self.malformed("HELLO", e),
        };
        if remote.role != Role::Device {
            return; // эхо собственного HELLO или чужая роль
        }
        match negotiate(&self.local_hello(), &remote) {
            Err(code) => {
                let message =
                    format!("версия {} не поддерживается (нужна {})", remote.version_max, PROTOCOL_VERSION);
                self.finish(DisconnectReason::VersionMismatch);
                self.send_packet(ErrorMsg { code, message }.to_packet());
            }
            Ok((version, capabilities)) => {
                self.version = version;
                self.negotiated_caps = capabilities;
                self.state = State::Active;
                self.last_ping_ms = self.last_rx_ms;
                self.push_event(Event::Connected { version, capabilities, peer_name: remote.name });
                if self.state == State::Idle {
                    return;
                }
                if let Some(stream) = self.cfg.stream {
                    self.send_packet(stream.to_packet());
                }
            }
        }
    }

    fn handle_display(&mut self, d: DisplayInfo) {
        self.display = Some(d);
        self.input.set_screen(u32::from(d.screen_width), u32::from(d.screen_height));
        let mut ctrl = Vec::new();
        // rotation уже проверен при разборе (0..3), ошибки быть не может
        let _ = self.input.set_rotation(d.rotation, &mut ctrl);
        self.rotation_release |= !ctrl.is_empty();
        self.queue_controls(ctrl);
        self.push_event(Event::Display(d));
    }

    /// Вызывается, когда наступило время из [`Session::next_timeout`].
    pub fn handle_timeout(&mut self, now_ms: u64) {
        match self.state {
            State::Idle => {}
            State::Connecting => {
                if now_ms.saturating_sub(self.hello_sent_ms) >= self.cfg.hello_retry_ms {
                    self.hello_sent_ms = now_ms;
                    let hello = self.local_hello().to_packet();
                    self.send_packet(hello);
                }
                if !self.silent_reported && now_ms.saturating_sub(self.started_ms) >= self.cfg.peer_timeout_ms
                {
                    self.silent_reported = true;
                    self.push_event(Event::PeerSilent);
                }
            }
            State::Active => {
                if now_ms.saturating_sub(self.last_rx_ms) >= self.cfg.peer_timeout_ms {
                    return self.finish(DisconnectReason::Timeout);
                }
                if now_ms.saturating_sub(self.last_ping_ms) >= self.cfg.ping_interval_ms {
                    self.last_ping_ms = now_ms;
                    self.nonce += 1;
                    let ping = ping_packet(self.nonce);
                    self.send_packet(ping);
                }
            }
        }
    }

    /// Когда нужно вызвать [`Session::handle_timeout`] в следующий раз (в тех же миллисекундах).
    pub fn next_timeout(&self) -> Option<u64> {
        match self.state {
            State::Idle => None,
            State::Connecting => {
                let retry = self.hello_sent_ms.saturating_add(self.cfg.hello_retry_ms);
                let silent = (!self.silent_reported).then(|| self.started_ms.saturating_add(self.cfg.peer_timeout_ms));
                Some(silent.map_or(retry, |s| s.min(retry)))
            }
            State::Active => {
                let ping = self.last_ping_ms.saturating_add(self.cfg.ping_interval_ms);
                let dead = self.last_rx_ms.saturating_add(self.cfg.peer_timeout_ms);
                Some(ping.min(dead))
            }
        }
    }

    /// Проверяет, создал ли приём DisplayInfo отчёты для отпускания касаний.
    pub fn take_rotation_release(&mut self) -> bool {
        std::mem::take(&mut self.rotation_release)
    }

    pub fn poll_transmit(&mut self) -> Option<Transmit> {
        self.tx.pop_front()
    }

    pub fn poll_event(&mut self) -> Option<Event> {
        let (event, bytes, media) = self.events.pop_front()?;
        self.event_bytes -= bytes;
        if media {
            self.media_events -= 1;
            self.media_bytes -= bytes;
        }
        Some(event)
    }

    /// Забирает ответ транспорта, оставляя остальные события в исходном порядке.
    pub fn take_command_result(&mut self, req: u32) -> Option<CommandResult> {
        let at = self.events.iter().position(|(event, ..)| {
            matches!(event, Event::CommandResult(reply) if reply.req == req)
        })?;
        let (Event::CommandResult(reply), bytes, _) = self.events.remove(at)? else { return None };
        self.event_bytes -= bytes;
        Some(reply)
    }

    // ----- команды управления потоком -----

    /// Запомнить настройки потока: отправятся телефону сразу после согласования.
    /// (Удобно для FFI/фронтендов: вызвать до `start`. Отправка вживую — через `set_stream`.)
    pub fn set_initial_stream(&mut self, settings: SetStream) {
        self.cfg.stream = Some(settings);
    }

    /// Просит телефон изменить параметры потока. Телефон ответит новым `DisplayInfo`.
    pub fn set_stream(&mut self, settings: SetStream) -> Result<(), InputError> {
        self.send_active(settings.to_packet())
    }

    /// Просит телефон прислать текущее содержимое экрана.
    pub fn request_frame(&mut self) -> Result<(), InputError> {
        self.send_active(request_frame_packet())
    }

    /// Просит телефон включить экран на минуту (разблокировка вручную).
    pub fn wake(&mut self) -> Result<(), InputError> {
        self.send_active(wake_packet())
    }

    /// Отправляет команду компаньону. Ответ содержит тот же req.
    pub fn command(&mut self, req: u32, body: &str) -> Result<(), InputError> {
        if body.len() > MAX_COMMAND_BYTES {
            return Err(InputError::CommandTooLarge);
        }
        self.send_active(command_packet(req, body))
    }

    fn send_active(&mut self, packet: Packet) -> Result<(), InputError> {
        if self.state != State::Active {
            return Err(InputError::SessionInactive);
        }
        self.send_packet(packet);
        if self.state == State::Idle { Err(InputError::QueueFull) } else { Ok(()) }
    }

    fn with_input(&mut self, f: impl FnOnce(&mut Input, &mut Vec<ControlRequest>) -> Result<(), InputError>) -> Result<(), InputError> {
        let mut ctrl = Vec::new();
        f(&mut self.input, &mut ctrl)?;
        if self.queue_controls(ctrl) { Ok(()) } else { Err(InputError::QueueFull) }
    }

    /// Включает или отключает устройство ввода (отключение снимает его с телефона).
    pub fn device_enable(&mut self, kind: DeviceKind, enabled: bool) -> Result<(), InputError> {
        self.with_input(|i, out| {
            i.set_enabled(kind, enabled, out);
            Ok(())
        })
    }

    pub fn touch(&mut self, point: TouchPoint) -> Result<(), InputError> {
        self.with_input(|i, out| i.touch(point, out))
    }

    pub fn cursor_move_abs(&mut self, x: f32, y: f32) -> Result<(), InputError> {
        self.with_input(|i, out| i.cursor_move_abs(x, y, out))
    }

    pub fn cursor_move_rel(&mut self, dx: i32, dy: i32) -> Result<(), InputError> {
        self.with_input(|i, out| i.cursor_move_rel(dx, dy, out))
    }

    pub fn cursor_resync(&mut self) {
        self.input.cursor_resync();
    }

    pub fn mouse_button(&mut self, button: MouseButton, down: bool) -> Result<(), InputError> {
        self.with_input(|i, out| i.mouse_button(button, down, out))
    }

    pub fn scroll(&mut self, ticks: f32) -> Result<(), InputError> {
        self.with_input(|i, out| i.scroll(ticks, out))
    }

    /// Горизонтальная прокрутка (Consumer AC Pan → REL_HWHEEL на телефоне).
    pub fn scroll_h(&mut self, ticks: f32) -> Result<(), InputError> {
        self.with_input(|i, out| i.scroll_h(ticks, out))
    }

    pub fn key(&mut self, usage: u16, down: bool) -> Result<(), InputError> {
        self.with_input(|i, out| i.key(usage, down, out))
    }

    /// Отпускает всё нажатое (например, при потере фокуса окна).
    pub fn release_all(&mut self) -> Result<(), InputError> {
        self.with_input(|i, out| {
            i.release_all(out);
            Ok(())
        })
    }
}
