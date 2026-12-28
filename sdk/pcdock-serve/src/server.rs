//! Сервер фермы: протокол приложения поверх общей основы демонов (`pcdock-net`).
//!
//! Один протокол везде (см. `protocol`): JSON-команды туда, JSON-события и бинарные кадры оттуда.
//!
//! Устройство раздачи:
//! - подписка на телефон несёт условия (частота, только при изменении, звук); кадры отбираются для каждого клиента
//!   отдельно, видео на телефоне идёт по спросу: нет подписчиков — выключено, иначе с частотой самого
//!   требовательного;
//! - у каждого клиента свой ящик (см. `pcdock_net::Outbox`): события не теряются, видео хранится одним слотом
//!   «последний кадр», звук идёт очередью с потерями; клиент, не читающий события, отключается и не может
//!   задержать остальных.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pcdock_core::input::{DeviceKind, MouseButton, TouchPhase};
use pcdock_core::link::{InputCmd, PhoneId, PhoneState};
use pcdock_core::vision::{Fingerprint, Preview, Region};
use pcdock_farm::{Farm, FarmEvent};
use pcdock_net::{Handler, Hub, MAX_PACKET_SIZE};
use serde_json::{json, Value};

use super::device::{
    check_package, check_space_op, companion_body, is_blocked, route_via_companion, DeviceBackend, DeviceOp,
};
use super::files::{FileOptions, FileTransferState, DEFAULT_ROOTS, MAX_FILE};
use super::protocol::{encode_audio, encode_video, ClientMsg, ServerMsg, PKG_AUDIO, PKG_FILE, PKG_VIDEO};
use super::record::{element_target, exact_target, gesture_step, Input, Ranges, Recording, Tracker};

/// Версия протокола приложения (приходит клиенту в `Hello`).
pub const PROTOCOL_VERSION: u32 = 1;

/// Условия подписки клиента на телефон.
struct Watch {
    /// Не чаще стольких кадров в секунду; `None` — все кадры.
    max_fps: Option<f32>,
    on_change: bool,
    audio: bool,
    last_sent: Option<Instant>,
    region: Region,
    last_fingerprint: Option<Fingerprint>,
    retry_frame: bool,
}

/// Передача файла клиента.
struct Transfer {
    /// Куда клиент шлёт данные (для записи на телефон).
    tx: Option<SyncSender<(Vec<u8>, UploadPermit)>>,
    cancel: Arc<FileTransferState>,
    request: Option<u64>,
}

const STATUS_INPUT_UNSUPPORTED: u16 = 3;
const MAX_CLIENT_TRANSFERS: usize = 4;
const MAX_TRANSFERS: usize = 24;

#[derive(Default)]
struct UploadBudget {
    bytes: Mutex<usize>,
}

struct UploadPermit(Arc<UploadBudget>, usize);

impl Drop for UploadPermit {
    fn drop(&mut self) {
        *self.0.bytes.lock().unwrap() -= self.1;
    }
}

impl UploadBudget {
    fn acquire(self: &Arc<Self>, size: usize, _timeout: Duration) -> Option<UploadPermit> {
        let mut bytes = self.bytes.lock().unwrap();
        if size > MAX_PACKET_SIZE - *bytes {
            return None;
        }
        *bytes += size;
        Some(UploadPermit(self.clone(), size))
    }
}

struct FileTransferGuard {
    hub: Hub<ClientState>,
    client: u64,
    transfer: u32,
}

impl Drop for FileTransferGuard {
    fn drop(&mut self) {
        self.hub.with_clients(|clients| {
            if let Some(client) = clients.get_mut(&self.client) {
                client.data.transfers.remove(&self.transfer);
            }
        });
    }
}

struct FileSlot(Arc<Mutex<usize>>);

impl Drop for FileSlot {
    fn drop(&mut self) {
        *self.0.lock().unwrap() -= 1;
    }
}

/// Данные клиента фермы: его подписки и передачи файлов.
#[derive(Default)]
pub struct ClientState {
    watches: HashMap<PhoneId, Watch>,
    transfers: HashMap<u32, Transfer>,
    upload: Arc<UploadBudget>,
    queued_requests: HashMap<u64, Arc<()>>,
}

impl ClientState {
    fn queue_request(&mut self, id: u64) -> Option<Arc<()>> {
        let std::collections::hash_map::Entry::Vacant(slot) = self.queued_requests.entry(id) else {
            return None;
        };
        Some(slot.insert(Arc::new(())).clone())
    }

    fn claim_request(&mut self, id: u64, token: &Arc<()>) -> bool {
        if self.queued_requests.get(&id).is_some_and(|entry| Arc::ptr_eq(entry, token)) {
            self.queued_requests.remove(&id);
            return true;
        }
        false
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum HeldControl {
    Finger(u8),
    Key(u16),
    Button(u8),
}

impl HeldControl {
    fn kind(self) -> DeviceKind {
        match self {
            Self::Finger(_) => DeviceKind::Touch,
            Self::Key(_) => DeviceKind::Keyboard,
            Self::Button(_) => DeviceKind::Mouse,
        }
    }
}

enum InputEffect {
    Press(HeldControl),
    Lift(HeldControl),
    Clear(Option<DeviceKind>),
    Guard,
    None,
}

fn input_effect(cmd: &InputCmd) -> InputEffect {
    match *cmd {
        InputCmd::Touch { cid, phase: TouchPhase::Down, .. } => InputEffect::Press(HeldControl::Finger(cid)),
        InputCmd::Touch { cid, phase: TouchPhase::Up | TouchPhase::Cancel, .. } => {
            InputEffect::Lift(HeldControl::Finger(cid))
        }
        InputCmd::Key { usage, down: true } => InputEffect::Press(HeldControl::Key(usage)),
        InputCmd::Key { usage, down: false } => InputEffect::Lift(HeldControl::Key(usage)),
        InputCmd::MouseButton { button, down: true } => InputEffect::Press(HeldControl::Button(button as u8)),
        InputCmd::MouseButton { button, down: false } => InputEffect::Lift(HeldControl::Button(button as u8)),
        InputCmd::DeviceEnable { kind, on: false } => InputEffect::Clear(Some(kind)),
        InputCmd::ReleaseAll => InputEffect::Clear(None),
        InputCmd::RequestFrame | InputCmd::Wake | InputCmd::Command { .. } | InputCmd::SetStream { .. } => {
            InputEffect::None
        }
        _ => InputEffect::Guard,
    }
}

struct InputOwner {
    client: u64,
    held: HashSet<HeldControl>,
    cleanup: Option<CleanupInput>,
}

struct CleanupInput {
    next_attempt: Instant,
    pending: Option<Receiver<Result<(), String>>>,
}

impl InputOwner {
    fn begin_cleanup(&mut self) {
        self.cleanup.get_or_insert_with(|| CleanupInput { next_attempt: Instant::now(), pending: None });
    }
}

/// Что сейчас запрошено у телефона: видео, звук и частота (0 — без ограничения).
type Demand = (bool, bool, u8);
enum StreamDemand {
    Applied(Demand),
    Pending(Demand, Receiver<Result<(), String>>),
    Retry,
}
type DeviceJob = Box<dyn FnOnce() + Send>;

const DEVICE_WORKERS: usize = 8;
const DEVICE_QUEUE_SIZE: usize = 32;
const MAX_RECORD_WORKERS: usize = 16;

struct RecordWorker(Arc<Mutex<HashSet<PhoneId>>>, PhoneId);

impl RecordWorker {
    fn reserve(workers: &Arc<Mutex<HashSet<PhoneId>>>, phone: PhoneId) -> Option<Self> {
        let mut active = workers.lock().unwrap();
        (active.len() < MAX_RECORD_WORKERS && active.insert(phone)).then(|| Self(workers.clone(), phone))
    }
}

impl Drop for RecordWorker {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

fn device_workers(name: &str, workers: usize) -> SyncSender<DeviceJob> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<DeviceJob>(DEVICE_QUEUE_SIZE);
    let rx = Arc::new(Mutex::new(rx));
    for i in 0..workers {
        let rx = rx.clone();
        thread::Builder::new()
            .name(format!("{name}-{i}"))
            .spawn(move || loop {
                let job = rx.lock().unwrap().recv();
                let Ok(job) = job else { break };
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            })
            .expect("не встал поток операций над телефоном");
    }
    tx
}

struct SettingJobs {
    workers: SyncSender<DeviceJob>,
    queues: Mutex<HashMap<String, std::collections::VecDeque<DeviceJob>>>,
}

impl SettingJobs {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            workers: device_workers("device-settings", 4),
            queues: Mutex::new(HashMap::new()),
        })
    }

    fn push(self: &Arc<Self>, serial: String, job: DeviceJob) -> Result<(), String> {
        let mut queues = self.queues.lock().unwrap();
        if queues.values().map(|queue| queue.len()).sum::<usize>() >= DEVICE_QUEUE_SIZE {
            return Err("busy: очередь настроек телефонов заполнена".into());
        }
        if let Some(queue) = queues.get_mut(&serial) {
            queue.push_back(job);
            return Ok(());
        }
        let owner = self.clone();
        let key = serial.clone();
        self.workers.try_send(Box::new(move || owner.run(&key))).map_err(|error| match error {
            TrySendError::Full(_) => "busy: очередь настроек телефонов заполнена",
            TrySendError::Disconnected(_) => "очередь настроек телефонов недоступна",
        })?;
        queues.insert(serial, std::collections::VecDeque::from([job]));
        Ok(())
    }

    fn run(&self, serial: &str) {
        loop {
            let job = {
                let mut queues = self.queues.lock().unwrap();
                let job = queues.get_mut(serial).and_then(|queue| queue.pop_front());
                if job.is_none() {
                    queues.remove(serial);
                }
                job
            };
            let Some(job) = job else { return };
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        }
    }
}

/// Общее состояние сервера: ферма и то, что от неё запрошено.
struct Shared {
    daemon: Arc<Mutex<Farm>>,
    demand: Mutex<HashMap<PhoneId, StreamDemand>>,
    input_owners: Mutex<HashMap<PhoneId, InputOwner>>,
    files: Option<FileOptions>,
    device: Option<Arc<dyn DeviceBackend>>,
    device_jobs: Option<SyncSender<DeviceJob>>,
    setting_jobs: Option<Arc<SettingJobs>>,
    stopping: AtomicBool,
    allow_dangerous_device_ops: AtomicBool,
    blocklist: Mutex<Vec<String>>,
    /// Последние ошибки (не больше `MAX_ERRORS`): для `Health`.
    errors: Mutex<std::collections::VecDeque<Value>>,
    /// Идущие записи сценариев по телефонам.
    records: Mutex<HashMap<PhoneId, ActiveRecord>>,
    record_workers: Arc<Mutex<HashSet<PhoneId>>>,
    /// Команды компаньону, ждущие ответа: номер запроса → кому отдать `(ok, тело)`.
    pending: Mutex<HashMap<u32, SyncSender<(bool, String)>>>,
    next_req: AtomicU32,
    next_transfer: AtomicU32,
    active_transfers: Arc<Mutex<usize>>,
}

/// Сервер поверх фермы. Потокобезопасен через `Arc`: слушатели и клиенты живут в своих потоках,
/// ферма дёргается под мьютексом.
#[derive(Clone)]
pub struct Serve {
    pump: Arc<Pump>,
    shared: Arc<Shared>,
    hub: Hub<ClientState>,
}

struct Pump {
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<thread::JoinHandle<()>>>,
}

impl Drop for Pump {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.thread.get_mut().unwrap().take() {
            let _ = worker.join();
        }
    }
}

fn to_value(msg: &ServerMsg) -> Value {
    serde_json::to_value(msg).unwrap_or_else(|_| json!({"ev": "Error", "detail": "encode"}))
}

impl Serve {
    pub fn new(daemon: Farm) -> Self {
        Self::with_token(daemon, None)
    }

    /// С токеном: клиент первым сообщением шлёт `{"op":"Auth","token":"…"}`, до этого ему не отвечают
    /// и событий не присылают.
    pub fn with_token(daemon: Farm, token: Option<String>) -> Self {
        Self::with_options(daemon, token, None)
    }

    /// С паролем и передачей файлов (`files`: `None` — файлы выключены).
    pub fn with_options(daemon: Farm, token: Option<String>, files: Option<FileOptions>) -> Self {
        Self::with_device(daemon, token, files, None)
    }

    /// С паролем, файлами и командами над телефоном (`device`: `None` — такие команды выключены).
    pub fn with_device(
        daemon: Farm,
        token: Option<String>,
        files: Option<FileOptions>,
        device: Option<Arc<dyn DeviceBackend>>,
    ) -> Self {
        let device_jobs = (device.is_some() || files.is_some()).then(|| device_workers("device", DEVICE_WORKERS));
        // Изменение и восстановление настроек исполняются в порядке постановки.
        let setting_jobs = device.as_ref().map(|_| SettingJobs::new());
        let shared = Arc::new(Shared {
            daemon: Arc::new(Mutex::new(daemon)),
            demand: Mutex::new(HashMap::new()),
            input_owners: Mutex::new(HashMap::new()),
            files,
            device,
            device_jobs,
            setting_jobs,
            stopping: AtomicBool::new(false),
            allow_dangerous_device_ops: AtomicBool::new(false),
            blocklist: Mutex::new(Vec::new()),
            errors: Mutex::new(Default::default()),
            records: Mutex::new(HashMap::new()),
            record_workers: Arc::default(),
            pending: Mutex::new(HashMap::new()),
            next_req: AtomicU32::new(1),
            next_transfer: AtomicU32::new(1),
            active_transfers: Arc::default(),
        });
        let hub = Hub::new(Handle { shared: shared.clone() }, token);
        let serve = Self { pump: Arc::new(Pump { stop: Arc::default(), thread: Mutex::default() }), shared, hub };
        serve.spawn_pump();
        serve
    }

    /// Токен с ограниченной ролью (`view`, `input`, `nofiles`); см. `role_allows`.
    pub fn add_role_token(&self, token: &str, role: &str) -> Result<(), String> {
        if !["view", "input", "nofiles"].contains(&role) {
            return Err(format!("роль {role}: нужна view, input или nofiles"));
        }
        self.hub.add_role_token(token, role)
    }

    /// Доступ к ферме (добавить трубку, положить команду напрямую).
    pub fn daemon(&self) -> &Arc<Mutex<Farm>> {
        &self.shared.daemon
    }

    pub fn run_tcp(&self, addr: &str) -> std::io::Result<std::net::SocketAddr> {
        self.hub.run_tcp(addr)
    }

    pub fn run_ws(&self, addr: &str) -> std::io::Result<std::net::SocketAddr> {
        self.hub.run_ws(addr)
    }

    pub fn allow_ws_origin(&self, origin: &str) -> Result<(), String> {
        self.hub.allow_ws_origin(origin)
    }

    pub fn allow_dangerous_device_ops(&self) {
        self.shared.allow_dangerous_device_ops.store(true, Ordering::Relaxed);
    }

    pub fn run_local(&self, name: &str) -> std::io::Result<()> {
        self.hub.run_local(name)
    }

    /// Поток раздачи: забирает события фермы и рассылает их по подпискам.
    fn spawn_pump(&self) {
        let (shared, hub) = (self.shared.clone(), self.hub.downgrade());
        let stop = self.pump.stop.clone();
        let worker = thread::Builder::new()
            .name("serve-pump".into())
            .spawn(move || {
                let mut last_retry = Instant::now();
                while !stop.load(Ordering::Acquire) {
                    let Some(hub) = hub.upgrade() else { break };
                    let events = shared.daemon.lock().unwrap().drain();
                    for ev in events {
                        if let FarmEvent::Connected { phone, .. } = &ev {
                            // Телефон (пере)подключился и снова не знает, что от него нужно.
                            shared.refresh_demand(&hub, *phone, true);
                        }
                        if let FarmEvent::CommandResult { req, ok, body, .. } = ev {
                            if let Some(tx) = shared.pending.lock().unwrap().remove(&req) {
                                let _ = tx.send((ok, body));
                            }
                            continue;
                        }
                        match &ev {
                            FarmEvent::LinkDown { phone, detail } => {
                                shared.input_owners.lock().unwrap().remove(phone);
                                shared.note_error(*phone, "link_down", detail)
                            }
                            FarmEvent::Status { phone, code: STATUS_INPUT_UNSUPPORTED, detail } => {
                                shared.note_error(*phone, "input_rejected", detail);
                            }
                            FarmEvent::Warning { phone, detail } => shared.note_error(*phone, "warning", detail),
                            FarmEvent::Malformed { phone, detail } => {
                                shared.note_error(*phone, "malformed", detail)
                            }
                            FarmEvent::Disconnected { phone, reason } => {
                                shared.input_owners.lock().unwrap().remove(phone);
                                shared.note_error(*phone, "disconnected", reason)
                            }
                            FarmEvent::Lost { phone } | FarmEvent::Appeared { phone, .. } => {
                                shared.input_owners.lock().unwrap().remove(phone);
                            }
                            FarmEvent::PeerSilent { phone } => {
                                shared.note_error(*phone, "peer_silent", "телефон не ответил на HELLO")
                            }
                            _ => {}
                        }
                        route(&hub, ev, false);
                    }
                    shared.cleanup_client_input();
                    if last_retry.elapsed() >= Duration::from_millis(100) {
                        last_retry = Instant::now();
                        shared.retry_video(&hub);
                    }
                    thread::sleep(Duration::from_millis(5));
                }
                shared.stopping.store(true, Ordering::Release);
                for active in shared.records.lock().unwrap().values() {
                    active.stop.store(true, Ordering::Release);
                }
            })
            .expect("не встал поток раздач");
        *self.pump.thread.lock().unwrap() = Some(worker);
    }
}

const VIEW_OPS: &[&str] = &[
    "Auth",
    "List",
    "Health",
    "Watch",
    "Unwatch",
    "Snapshot",
    "RequestFrame",
    "DeviceInfo",
    "DeviceStats",
    "AppInfo",
    "ListApps",
    "ForegroundApp",
    "UiDump",
    "UiFind",
    "UiElements",
    "UiAt",
    "UiFocused",
    "WaitFor",
    "ScreenState",
    "NetworkInfo",
    "MobileNetworkInfo",
    "PhoneSpace",
];
const INPUT_OPS: &[&str] = &[
    "TouchEx",
    "CursorMoveAbs",
    "CursorMoveRel",
    "CursorResync",
    "MouseButton",
    "Scroll",
    "ScrollH",
    "Key",
    "DeviceEnable",
    "ReleaseAll",
    "Wake",
    "Button",
    "TypeText",
];
const FILE_OPS: &[&str] = &[
    "FilePut",
    "FileGet",
    "FileList",
    "FileDelete",
    "FileCancel",
    "FileCancelRequest",
    // ВРЕМЕННО (pynelo): файлы постов в галерее другого пользователя
    "MediaToUser",
    "UserMediaDelete",
];
const ADMIN_OPS: &[&str] =
    &["InstallApk", "CompanionInstall", "UninstallApp", "ClearAppData", "SetPackageVerifier", "SetBlocklist", "AppPermGrant", "AppLock", "Pin", "Unpin"];

/// Роли токенов: `full` включает административные команды; `nofiles` исключает их и файловые операции.
pub fn role_allows(role: &str, op: &str) -> bool {
    match role {
        "full" => true,
        "view" => VIEW_OPS.contains(&op),
        "input" => VIEW_OPS.contains(&op) || INPUT_OPS.contains(&op),
        "nofiles" => !FILE_OPS.contains(&op) && !ADMIN_OPS.contains(&op),
        _ => false,
    }
}

/// Идущая запись: данные, флаги потока захвата.
struct ActiveRecord {
    rec: Recording,
    stop: Arc<AtomicBool>,
    pause_epoch: Arc<std::sync::atomic::AtomicU64>,
    paused: Arc<AtomicBool>,
}

/// Сколько последних ошибок помнит демон.
const MAX_ERRORS: usize = 100;

impl Shared {
    fn client_input(
        &self,
        hub: &Hub<ClientState>,
        client: u64,
        phone: PhoneId,
        cmd: InputCmd,
        confirm: bool,
    ) -> Result<(), String> {
        let effect = input_effect(&cmd);
        let changes_hold = matches!(&effect, InputEffect::Press(_) | InputEffect::Lift(_) | InputEffect::Clear(_));
        let clears_all = matches!(&effect, InputEffect::Clear(None));
        let end = Instant::now() + Duration::from_secs(5);
        let mut owners = self.input_owners.lock().unwrap();
        if !matches!(&effect, InputEffect::None) {
            if hub.role_of(client).as_ref() == "none" {
                return Err("клиент отключился".into());
            }
            if let Some(owner) = owners.get(&phone) {
                // ВРЕМЕННО (pynelo, 15.12.2026): во время уборки владелец может отпускать (Lift/ReleaseAll) — это
                // и есть уборка; иначе отпускание после сбоя получало `busy` — убрать, когда автор сделает своё; см.
                // docs/pcdock-requests/input-rejected.md (pynelo).
                let releasing = matches!(&effect, InputEffect::Lift(_) | InputEffect::Clear(_));
                if owner.client != client || (owner.cleanup.is_some() && !releasing) {
                    return Err(format!("busy: ввод телефона {phone} занят"));
                }
            }
        }
        if !confirm && !changes_hold {
            return self.daemon.lock().unwrap().command(phone, cmd);
        }
        let reply = self.daemon.lock().unwrap().command_confirmed(phone, cmd, end)?;
        if let InputEffect::Press(control) = &effect {
            owners.entry(phone).or_insert_with(|| InputOwner {
                client,
                held: HashSet::new(),
                cleanup: None,
            }).held.insert(*control);
        }
        drop(owners);

        let result = reply.recv_timeout(end.saturating_duration_since(Instant::now()))
            .map_err(|error| match error {
                RecvTimeoutError::Timeout => "не получено подтверждение отправки ввода".to_string(),
                RecvTimeoutError::Disconnected => "канал телефона закрылся до отправки ввода".to_string(),
            }).and_then(|response| response);

        if changes_hold {
            let mut owners = self.input_owners.lock().unwrap();
            if let Some(owner) = owners.get_mut(&phone).filter(|owner| owner.client == client) {
                if result.is_ok() {
                    match effect {
                        InputEffect::Lift(control) => { owner.held.remove(&control); }
                        InputEffect::Clear(Some(kind)) => owner.held.retain(|control| control.kind() != kind),
                        InputEffect::Clear(None) => owner.held.clear(),
                        _ => {}
                    }
                    // Принятый ReleaseAll владельца — та же уборка, что идёт в фоне (pynelo, 15.12.2026).
                    if owner.held.is_empty() && (owner.cleanup.is_none() || clears_all) {
                        owners.remove(&phone);
                    }
                } else if result.as_ref().is_err_and(|e| e.starts_with(pcdock_adb::INPUT_REJECTED)) {
                    // ВРЕМЕННО (pynelo, 07.12.2026): Android отклонил ввод, связь уже отпустила всё (ReleaseAll) —
                    // владельца снимаем сразу, иначе следующий ввод получает `busy` — убрать, когда автор сделает
                    // своё; см. docs/pcdock-requests/input-rejected.md (pynelo).
                    owners.remove(&phone);
                } else {
                    // Команда могла примениться частично. Сначала освобождаем состояние.
                    owner.begin_cleanup();
                }
            }
        }
        result
    }

    fn cleanup_client_input(&self) {
        let mut owners = self.input_owners.lock().unwrap();
        let now = Instant::now();
        owners.retain(|&phone, owner| {
            let Some(cleanup) = owner.cleanup.as_mut() else { return true };
            if let Some(pending) = &cleanup.pending {
                match pending.try_recv() {
                    Ok(Ok(())) => return false,
                    Err(std::sync::mpsc::TryRecvError::Empty) => return true,
                    Ok(Err(_)) | Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                        cleanup.pending = None;
                        cleanup.next_attempt = now + Duration::from_millis(250);
                    }
                }
            }
            if now >= cleanup.next_attempt {
                let daemon = self.daemon.lock().unwrap();
                if daemon.state(phone).is_err() {
                    return false;
                }
                cleanup.next_attempt = now + Duration::from_millis(250);
                cleanup.pending = daemon.command_confirmed(phone, InputCmd::ReleaseAll, now + Duration::from_secs(5)).ok();
            }
            true
        });
    }

    /// Работа с записью телефона под замком; нет записи: `not_found`.
    fn with_record<R>(&self, phone: PhoneId, f: impl FnOnce(&mut ActiveRecord) -> R) -> Result<R, String> {
        let mut m = self.records.lock().unwrap();
        m.get_mut(&phone).map(f).ok_or_else(|| format!("not_found: нет записи телефона {phone}"))
    }

    /// Снимок записи: ответ автору запроса и событие всем остальным.
    fn record_reply(&self, hub: &Hub<ClientState>, client: u64, id: Option<u64>, phone: PhoneId) {
        let Ok(state) = self.with_record(phone, |a| a.rec.snapshot(phone)) else { return };
        let msg = to_value(&ServerMsg::RecordState { phone, state });
        hub.reply(client, id, msg.clone());
        hub.broadcast(|c| role_allows(&c.role, "RecordState"), &msg);
    }

    /// Читает касания, пока запись идёт, и превращает их в шаги.
    #[allow(clippy::too_many_arguments)]
    fn capture(
        self: &Arc<Self>,
        hub: &Hub<ClientState>,
        backend: Arc<dyn DeviceBackend>,
        serial: String,
        phone: PhoneId,
        mut tracker: Tracker,
        stop: Arc<AtomicBool>,
        paused: Arc<AtomicBool>,
        pause_epoch: Arc<std::sync::atomic::AtomicU64>,
    ) {
        let started = Instant::now();
        let mut pending: HashMap<u32, Receiver<Option<Value>>> = HashMap::new();
        let mut first_event: Option<(f64, f64)> = None;
        let mut epoch = 0;
        let result = backend.clone().input_lines(&serial, &stop, &mut |line| {
            let current_epoch = pause_epoch.load(Ordering::SeqCst);
            if current_epoch != epoch {
                tracker.reset();
                pending.clear();
                epoch = current_epoch;
                let _ = self.with_record(phone, |a| a.rec.busy = 0);
            }
            let display = self.daemon.lock().unwrap().display(phone);
            let rotation = || display.as_ref().map(|d| d.rotation)
                .or_else(|| backend.display_rotation(&serial));
            for input in tracker.feed_with_rotation(line, rotation) {
                if paused.load(Ordering::SeqCst) {
                    pending.clear();
                    let _ = self.with_record(phone, |a| a.rec.busy = 0);
                    continue;
                }
                match input {
                    Input::Dropped => {
                        pending.clear();
                        let _ = self.with_record(phone, |a| {
                            a.rec.busy = 0;
                            a.rec.notice = Some("потеря событий сенсора, незавершённые жесты отброшены".into());
                        });
                        self.record_event(hub, phone);
                    }
                    Input::UnknownRotation => {
                        let _ = self.with_record(phone, |a| {
                            a.rec.notice = Some("касание пропущено: поворот дисплея неизвестен".into());
                        });
                        self.record_event(hub, phone);
                    }
                    Input::Down { slot, t, x, y, rotation } => {
                        first_event.get_or_insert((t, started.elapsed().as_secs_f64()));
                        // Пробуем снять дерево до реакции приложения, в пределах общего пула.
                        let (tx, rx) = std::sync::mpsc::channel();
                        let (b, serial) = (backend.clone(), serial.clone());
                        let screen = display.as_ref().filter(|d| d.rotation == rotation)
                            .map(|d| (i32::from(d.screen_w), i32::from(d.screen_h)));
                        let queued = self.device_jobs.as_ref().is_some_and(|jobs| {
                            jobs.try_send(Box::new(move || {
                                let element = screen.and_then(|_| b.element_at_touch(&serial, x, y, t, rotation, screen));
                                let _ = tx.send(element);
                            }))
                            .is_ok()
                        });
                        if queued {
                            pending.insert(slot, rx);
                            let _ = self.with_record(phone, |a| a.rec.busy += 1);
                        }
                    }
                    Input::Gesture { slot, gesture: g } => {
                        let (kind, mut v) = gesture_step(&g);
                        v["slot"] = json!(slot);
                        v["contact_duration"] = json!((g.t1 - g.t0).max(0.0));
                        let el = pending
                            .remove(&slot)
                            .and_then(|rx| rx.recv_timeout(Duration::from_secs(8)).ok().flatten());
                        let mut warn = None;
                        if kind == "tap" {
                            match el.as_ref().and_then(exact_target) {
                                Some(t) if !el.as_ref().is_some_and(|e| e["ambiguous"].as_bool() == Some(true)) => {
                                v["target"] = json!(t);
                            }
                                _ => warn = Some("цель отсутствует или неоднозначна: шаг по координатам".to_string()),
                            }
                        }
                        let pkg = el.as_ref().and_then(|e| e["package"].as_str().map(String::from));
                        let (first, elapsed) =
                            *first_event.get_or_insert((g.t0, started.elapsed().as_secs_f64()));
                        let t = (elapsed + g.t0 - first).max(0.0);
                        let r = self.with_record(phone, |a| {
                            if a.paused.load(Ordering::SeqCst) || a.pause_epoch.load(Ordering::SeqCst) != epoch {
                                return Ok(0);
                            }
                            a.rec.busy = a.rec.busy.saturating_sub(1);
                            if pkg.is_some() {
                                a.rec.foreground = pkg.clone();
                            }
                            a.rec.add(t, kind, v, "gesture", pkg, warn)
                        });
                        match r {
                            Ok(Ok(0)) => continue,
                            Ok(Ok(_)) => self.record_event(hub, phone),
                            Ok(Err(error)) => { self.record_limit(hub, phone, error); return false; }
                            Err(_) => return false,
                        }
                    }
                    Input::Key { name, t } => {
                        let (first, elapsed) =
                            *first_event.get_or_insert((t, started.elapsed().as_secs_f64()));
                        let t = (elapsed + t - first).max(0.0);
                        match self.with_record(phone, |a| {
                            if a.paused.load(Ordering::SeqCst) || a.pause_epoch.load(Ordering::SeqCst) != epoch {
                                return Ok(0);
                            }
                            a.rec.add(t, "button", json!({"name": name}), "gesture", None, None)
                        }) {
                            Ok(Ok(0)) => continue,
                            Ok(Ok(_)) => self.record_event(hub, phone),
                            Ok(Err(error)) => { self.record_limit(hub, phone, error); return false; }
                            Err(_) => return false,
                        }
                    }
                }
            }
            !stop.load(Ordering::SeqCst)
        });
        if !stop.load(Ordering::SeqCst) {
            let e = result.err().unwrap_or_else(|| "поток касаний завершился".to_string());
            self.note_error(phone, "record", &e);
            let _ = self.with_record(phone, |a| {
                if a.rec.status != "error" { a.rec.notice = Some(format!("запись остановилась: {e}")); }
                a.rec.status = "error";
                a.rec.busy = 0;
            });
            self.record_event(hub, phone);
        }
    }

    fn record_limit(&self, hub: &Hub<ClientState>, phone: PhoneId, error: String) {
        let _ = self.with_record(phone, |a| {
            a.rec.status = "error";
            a.rec.notice = Some(error);
        });
        self.record_event(hub, phone);
    }

    /// Обновление последнего шага с его смещением.
    fn record_event(&self, hub: &Hub<ClientState>, phone: PhoneId) {
        if let Ok(state) = self.with_record(phone, |a| a.rec.page(phone, a.rec.steps.len().saturating_sub(1), 1)) {
            hub.broadcast(
                |c| role_allows(&c.role, "RecordState"),
                &to_value(&ServerMsg::RecordState { phone, state }),
            );
        }
    }

    /// Команда компаньону на телефоне и ожидание ответа (до 15 с).
    fn companion_call(&self, phone: PhoneId, body: Value, deadline: Option<Instant>) -> Result<Value, String> {
        let max_end = Instant::now() + Duration::from_secs(15);
        let end = deadline.map_or(max_end, |d| d.min(max_end));
        if Instant::now() >= end {
            return Err("вышло время команды компаньону".into());
        }
        let req = self.next_req.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        self.pending.lock().unwrap().insert(req, tx);
        let command = InputCmd::Command { req, body: body.to_string() };
        let sent = self.daemon.lock().unwrap().command_confirmed(phone, command, end);
        let sent = sent.and_then(|confirmation| {
            confirmation.recv_timeout(end.saturating_duration_since(Instant::now()))
                .map_err(|_| "нет подтверждения отправки команды компаньону".to_owned())?
        });
        if let Err(error) = sent {
            self.pending.lock().unwrap().remove(&req);
            return Err(error);
        }
        match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
            Ok((true, text)) => serde_json::from_str(&text).map_err(|e| format!("ответ компаньона: {e}")),
            Ok((false, text)) => Err(text),
            Err(_) => {
                self.pending.lock().unwrap().remove(&req);
                Err("компаньон на телефоне не ответил (приложение не запущено или старая версия)".into())
            }
        }
    }

    fn companion_tree(
        &self,
        phone: PhoneId,
        screen: Option<(i32, i32)>,
        op: &DeviceOp,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        let read = |after: Option<u64>, wait: Duration| -> Result<(u64, Option<crate::ui::UiTree>), String> {
            let body = json!({"op": "ScreenTree", "after": after, "wait_ms": wait.as_millis().min(1500)});
            let reply = self.companion_call(phone, body, deadline)?;
            let revision = reply["revision"].as_u64().ok_or("нет номера версии дерева экрана")?;
            let tree = reply["xml"].as_str().map(|xml| crate::ui::parse_dump_with_screen(xml, screen));
            Ok((revision, tree.and_then(Result::ok)))
        };
        let (mut revision, tree) = read(None, Duration::ZERO)?;
        if let DeviceOp::WaitFor { selector, timeout, gone } = op {
            let end = if *timeout == 0.0 { Instant::now() } else { deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs_f64(timeout.clamp(0.0, 120.0))) };
            let locate = |tree: &crate::ui::UiTree| {
                tree.find(selector).iter().map(|n| n.to_json(tree)).collect::<Vec<_>>()
            };
            let mut found = tree.as_ref().filter(|tree| !*gone || !tree.truncated).map(locate);
            loop {
                let remaining = end.saturating_duration_since(Instant::now());
                if found.as_ref().is_some_and(|items| items.is_empty() == *gone) {
                    return Ok(json!({"ok": true, "elements": found}));
                }
                if remaining.is_zero() {
                    return Ok(json!({"ok": false, "elements": found.unwrap_or_default()}));
                }
                let (next, tree) = read(Some(revision), remaining)?;
                if next != revision {
                    found = tree.as_ref().filter(|tree| !*gone || !tree.truncated).map(locate);
                }
                revision = next;
            }
        }
        super::device::tree_result(&tree.ok_or("служба PC Dock не видит элементов экрана")?, op)
    }

    /// Сведения о телефоне с причиной, почему он не готов (`error: {code, detail}`): подсказка по состоянию
    /// и последняя ошибка демона про этот телефон.
    fn phone_with_error(&self, i: &pcdock_farm::PhoneInfo) -> Value {
        let mut v = phone_json(i);
        if i.state != PhoneState::Ready {
            let hint = i.state.hint_for_transport(i.transport);
            let last = self
                .errors
                .lock()
                .unwrap()
                .iter()
                .rev()
                .find(|e| e["phone"] == json!(i.id))
                .and_then(|e| e["detail"].as_str().map(String::from));
            let detail = match (hint.is_empty(), last) {
                (false, _) => Some(hint.to_string()),
                (true, Some(l)) => Some(l),
                (true, None) => None,
            };
            if let Some(d) = detail {
                v["error"] = json!({ "code": state_name(i.state), "detail": d });
            }
        }
        v
    }

    /// Запоминает ошибку для `Health`.
    fn note_error(&self, phone: PhoneId, kind: &str, detail: &str) {
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let mut e = self.errors.lock().unwrap();
        if e.len() >= MAX_ERRORS {
            e.pop_front();
        }
        e.push_back(json!({ "at": at, "phone": phone, "kind": kind, "detail": detail }));
    }

    /// Пересчитывает, что нужно телефону, по подпискам всех клиентов и сообщает ему, если изменилось
    /// (или если `force`: телефон только что подключился и ничего не знает).
    fn refresh_demand(&self, hub: &Hub<ClientState>, phone: PhoneId, force: bool) {
        let mut demand = self.demand.lock().unwrap();
        let now @ (video, audio, fps) = hub.with_clients(|clients| {
            let mut video = false;
            let mut audio = false;
            let mut unlimited = false;
            let mut max_fps = 0.0f32;
            for c in clients.values() {
                if let Some(w) = c.data.watches.get(&phone) {
                    video = true;
                    audio |= w.audio;
                    match w.max_fps {
                        Some(f) => max_fps = max_fps.max(f),
                        None => unlimited = true,
                    }
                }
            }
            let fps = if !video || unlimited { 0 } else { max_fps.ceil().clamp(1.0, 255.0) as u8 };
            (video, audio, fps)
        });
        if !force {
            match demand.get(&phone) {
                Some(StreamDemand::Applied(value)) if *value == now => return,
                Some(StreamDemand::Pending(value, rx)) if *value == now => match rx.try_recv() {
                    Ok(Ok(())) => { demand.insert(phone, StreamDemand::Applied(now)); return; }
                    Err(std::sync::mpsc::TryRecvError::Empty) => return,
                    _ => {}
                },
                _ => {}
            }
        }
        let mut daemon = self.daemon.lock().unwrap();
        if daemon.set_watching(phone, video).is_err() {
            demand.remove(&phone);
            return;
        }
        let end = Instant::now() + Duration::from_secs(3);
        let cmd = InputCmd::SetStream { video, audio, max_fps: fps };
        let state = match daemon.command_confirmed(phone, cmd, end) {
            Ok(rx) => StreamDemand::Pending(now, rx),
            Err(_) => StreamDemand::Retry,
        };
        demand.insert(phone, state);
    }

    /// Последний кадр телефона из кэша — одному клиенту. `false`, если кадра нет.
    fn retry_video(&self, hub: &Hub<ClientState>) {
        let pending: Vec<_> = self.demand.lock().unwrap().iter()
            .filter_map(|(&phone, current)| (!matches!(current, StreamDemand::Applied(_))).then_some(phone)).collect();
        for phone in pending {
            self.refresh_demand(hub, phone, false);
        }
        let phones: HashSet<_> = hub.with_clients(|clients| {
            clients.values().filter(|client| client.authed)
                .flat_map(|client| client.data.watches.iter())
                .filter_map(|(&phone, watch)| watch.retry_frame.then_some(phone))
                .collect()
        });
        for phone in phones {
            let frame = self.daemon.lock().unwrap().last_frame(phone).ok().flatten();
            if let Some(frame) = frame {
                route(hub, FarmEvent::Video { phone, frame }, true);
            }
        }
    }

    fn send_snapshot(&self, hub: &Hub<ClientState>, client: u64, phone: PhoneId) -> bool {
        let daemon = self.daemon.lock().unwrap();
        let frame = daemon.last_frame(phone).ok().flatten();
        let Some(f) = frame else { return false };
        let payload = encode_video(phone, f.seq, f.codec, f.key_frame, f.pts_us, &f.data);
        hub.with_clients(|clients| clients.get(&client)
            .is_some_and(|c| c.out.latest_for(phone, f.seq, PKG_VIDEO, payload)))
    }
}

struct Handle {
    shared: Arc<Shared>,
}

impl Handler<ClientState> for Handle {
    fn client_data(&self) -> ClientState {
        ClientState::default()
    }

    fn hello(&self) -> Value {
        to_value(&ServerMsg::Hello {
            protocol: PROTOCOL_VERSION,
            server: format!("pcdockd/{}", env!("CARGO_PKG_VERSION")),
        })
    }

    fn on_binary(&self, hub: &Hub<ClientState>, client: u64, kind: u8, payload: Vec<u8>) {
        if kind != PKG_FILE || payload.len() <= 4 {
            return;
        }
        let id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let transfer = hub.with_clients(|m| {
            let c = m.get(&client)?;
            let transfer = c.data.transfers.get(&id)?;
            Some((transfer.tx.clone()?, transfer.cancel.clone(), c.data.upload.clone()))
        });
        if let Some((tx, cancel, budget)) = transfer {
            if let Some(permit) = budget.acquire(payload.len(), Duration::ZERO) {
                if !cancel.is_cancelled()
                    && matches!(tx.try_send((payload, permit)), Err(TrySendError::Full(_)))
                {
                    cancel.cancel();
                    hub.error(client, None, "busy: очередь загрузки файла заполнена");
                }
            } else {
                cancel.cancel();
                hub.error(client, None, "busy: буфер входящих файлов заполнен");
            }
        }
    }

    fn on_close(&self, hub: &Hub<ClientState>, client: u64, data: ClientState) {
        for owner in self.shared.input_owners.lock().unwrap().values_mut().filter(|owner| owner.client == client) {
            owner.begin_cleanup();
        }
        for t in data.transfers.values() {
            t.cancel.cancel();
        }
        // Подписки ушедшего клиента снимаются: если смотреть больше некому, видео на телефоне выключается.
        for phone in data.watches.keys() {
            self.shared.refresh_demand(hub, *phone, false);
        }
    }

    fn on_json(&self, hub: &Hub<ClientState>, client: u64, id: Option<u64>, msg: Value) {
        let role = hub.role_of(client);
        let op = msg.get("op").and_then(Value::as_str).unwrap_or("");
        if matches!(op, "CancelDeviceRequest" | "CancelSettingRequest") {
            let Some(request) = msg["request"].as_u64() else {
                return hub.error(client, id, "нужен номер запроса");
            };
            let cancelled = hub.with_clients(|clients| clients.get_mut(&client)
                .is_some_and(|c| c.data.queued_requests.remove(&request).is_some()));
            if id.is_some() {
                hub.reply(client, id, json!({"ev":"Ok","cancelled":cancelled}));
            }
            return;
        }
        if !role_allows(&role, op) {
            return hub.error(client, id, format!("роль {role} не разрешает команду {op}"));
        }
        if op == "MobileNetworkInfo" && !msg["url"].is_null() && !role_allows(&role, "PublicIp") {
            return hub.error(client, id, "роль не разрешает запрос к внешнему адресу");
        }
        let mut msg = msg;
        let mut deadline = None;
        if let Some(object) = msg.as_object_mut() {
            object.remove("id");
            if let Some(value) = object.remove("pcdock_timeout_ms") {
                let Some(ms) = value.as_u64().filter(|&ms| ms <= 86_400_000) else {
                    return hub.error(client, id, "неверный срок выполнения команды");
                };
                deadline = Some(Instant::now() + Duration::from_millis(ms));
            }
        }
        let msg: ClientMsg = match serde_json::from_value(msg) {
            Ok(m) => m,
            Err(e) => return hub.error(client, id, format!("плохая команда: {e}")),
        };
        let reply = |m: ServerMsg| hub.reply(client, id, to_value(&m));
        let fail = |detail: String| hub.error(client, id, detail);
        let device_call = |phone, op| self.device_call(hub, client, id, phone, op, deadline);
        match msg {
            ClientMsg::Auth { .. } => reply(ServerMsg::Authed),
            ClientMsg::List {} => {
                let info = self.shared.daemon.lock().unwrap().phones_info();
                let phones = info.iter().map(|i| i.id).collect();
                let details = info.iter().map(|i| self.shared.phone_with_error(i)).collect();
                reply(ServerMsg::Phones { phones, details })
            }
            ClientMsg::RecordStart { phone } => self.record_start(hub, client, id, phone),
            ClientMsg::RecordPause { phone, on } => {
                let on = on.unwrap_or(true);
                let r = self.shared.with_record(phone, |a| {
                    if a.rec.status == "error" || a.stop.load(Ordering::SeqCst) {
                        return Err("поток записи уже завершён".to_string());
                    }
                    if a.paused.swap(on, Ordering::SeqCst) != on {
                        a.pause_epoch.fetch_add(1, Ordering::SeqCst);
                    }
                    a.rec.status = if on { "paused" } else { "recording" };
                    Ok(())
                });
                match r {
                    Ok(Ok(())) => self.shared.record_reply(hub, client, id, phone),
                    Ok(Err(e)) | Err(e) => fail(e),
                }
            }
            ClientMsg::RecordStop { phone, name, origin } => {
                let stopped = self.shared.with_record(phone, |a| !a.stop.swap(true, Ordering::SeqCst));
                match stopped {
                    Ok(true) => {}
                    Ok(false) => return fail("запись уже останавливается".into()),
                    Err(error) => return fail(error),
                }
                let (shared, hub) = (self.shared.clone(), hub.clone());
                let started = thread::Builder::new().name(format!("record-stop-{phone}")).spawn(move || {
                    while shared.record_workers.lock().unwrap().contains(&phone) {
                        thread::sleep(Duration::from_millis(20));
                    }
                    let result = {
                        let mut records = shared.records.lock().unwrap();
                        let Some(a) = records.get_mut(&phone) else {
                            drop(records);
                            return hub.error(client, id, format!("нет записи телефона {phone}"));
                        };
                        let name = name.filter(|n| !n.trim().is_empty()).unwrap_or_else(|| {
                            format!("Запись {}", a.rec.app.as_deref().unwrap_or("сценарий"))
                        });
                        let origin = origin.unwrap_or_default();
                        let (lua, problem) = a.rec.script(&name, &origin);
                        let steps = a.rec.steps.len() as u32;
                        let result = to_value(&ServerMsg::RecordResult { phone, name, origin, lua, problem, steps });
                        // Оставляем место для идентификатора, который добавляет Hub.
                        if result.to_string().len() > pcdock_net::MAX_JSON_PACKET - 32 {
                            a.rec.status = "error";
                            a.rec.notice = Some("результат слишком велик, сократите запись".into());
                            a.stop.store(false, Ordering::SeqCst);
                            drop(records);
                            shared.record_event(&hub, phone);
                            return hub.error(client, id, "результат слишком велик, сократите запись");
                        }
                        records.remove(&phone);
                        result
                    };
                    hub.broadcast(
                        |c| role_allows(&c.role, "RecordState"),
                        &to_value(&ServerMsg::RecordState {
                            phone,
                            state: json!({"phone": phone, "status": "stopped", "steps": []}),
                        }),
                    );
                    hub.reply(client, id, result);
                });
                if let Err(error) = started {
                    let _ = self.shared.with_record(phone, |a| a.stop.store(false, Ordering::SeqCst));
                    fail(format!("не удалось завершить запись: {error}"));
                }
            }
            ClientMsg::RecordState { phone, offset, limit } => match self.shared.with_record(phone, |a| a.rec.page(phone, offset, limit.unwrap_or(usize::MAX))) {
                Ok(state) => reply(ServerMsg::RecordState { phone, state }),
                Err(e) => fail(e),
            },
            ClientMsg::RecordList {} => {
                let records =
                    self.shared.records.lock().unwrap().iter().map(|(p, a)| a.rec.page(*p, 0, 0)).collect();
                reply(ServerMsg::RecordList { records })
            }
            ClientMsg::RecordSetSteps { phone, steps } => {
                let r = self
                    .shared
                    .with_record(phone, |a| a.rec.set_steps(&steps).map_err(|e| format!("bad_request: {e}")));
                match r {
                    Ok(Ok(())) => self.shared.record_reply(hub, client, id, phone),
                    Ok(Err(e)) | Err(e) => fail(e),
                }
            }
            ClientMsg::RecordScreen { phone } => {
                let recording = match self.shared.with_record(phone, |a| a.stop.clone()) {
                    Ok(token) => token,
                    Err(error) => return fail(error),
                };
                let serial = match self.serial_of(phone)
                {
                    Ok(s) => s,
                    Err(e) => return fail(e),
                };
                let (Some(backend), Some(jobs)) = (self.shared.device.clone(), &self.shared.device_jobs) else {
                    return fail("failed: команды над телефоном выключены".into());
                };
                let (shared, hub) = (self.shared.clone(), hub.clone());
                let job = Box::new(move || match backend.run(&serial, &DeviceOp::UiElements, &[]) {
                    Ok(v) => {
                        let els: Vec<Value> = v["elements"].as_array().cloned().unwrap_or_default();
                        let num = shared.with_record(phone, |a| {
                            if !Arc::ptr_eq(&a.stop, &recording) || a.stop.load(Ordering::SeqCst) {
                                return Err("запись сменилась".to_string());
                            }
                            Ok(a.rec.remember_screen(els.clone()))
                        }).and_then(|n| n);
                        match num {
                            Ok(num) => {
                                let elements = els
                                    .iter()
                                    .enumerate()
                                    .map(|(i, e)| {
                                        json!({"idx": i, "kind": e["kind"],
                                        "label": element_target(e).unwrap_or_default()})
                                    })
                                    .collect();
                                hub.reply(
                                    client,
                                    id,
                                    to_value(&ServerMsg::RecordScreen { phone, num, elements }),
                                );
                            }
                            Err(e) => hub.error(client, id, e),
                        }
                    }
                    Err(e) => hub.error(client, id, format!("failed: {e}")),
                });
                if jobs.try_send(job).is_err() {
                    fail("busy: очередь команд над телефоном заполнена".into());
                }
            }
            ClientMsg::RecordAddCheck { phone, num, idx } => {
                let r = self.shared.with_record(phone, |a| {
                    let e = a
                        .rec
                        .screen_element(num, idx as usize)
                        .map_err(|e| format!("not_found: {e}"))?
                        .clone();
                    let target = exact_target(&e).ok_or_else(|| {
                        "bad_request: у элемента нет текста, подписи и id: проверку не построить".to_string()
                    })?;
                    let t = a.rec.steps.last().map(|s| s.t).unwrap_or(0.0);
                    a.rec.add(
                        t,
                        "check",
                        json!({"target": target}),
                        "check",
                        e["package"].as_str().map(String::from),
                        None,
                    )?;
                    Ok::<(), String>(())
                });
                match r {
                    Ok(Ok(())) => self.shared.record_reply(hub, client, id, phone),
                    Ok(Err(e)) | Err(e) => fail(e),
                }
            }
            ClientMsg::RecordDiscard { phone } => match {
                let mut records = self.shared.records.lock().unwrap();
                if records.get(&phone).is_some_and(|a| a.stop.load(Ordering::SeqCst)) {
                    drop(records);
                    return fail("запись уже останавливается".into());
                }
                records.remove(&phone)
            } {
                Some(a) => {
                    a.stop.store(true, Ordering::SeqCst);
                    hub.broadcast(
                        |c| role_allows(&c.role, "RecordState"),
                        &to_value(&ServerMsg::RecordState {
                            phone,
                            state: json!({"phone": phone, "status": "stopped", "steps": []}),
                        }),
                    );
                    if id.is_some() {
                        reply(ServerMsg::Ok);
                    }
                }
                None => fail(format!("not_found: нет записи телефона {phone}")),
            },
            ClientMsg::Health {} => {
                let info = self.shared.daemon.lock().unwrap().phones_info();
                reply(ServerMsg::Health {
                    server: format!("pcdockd/{}", env!("CARGO_PKG_VERSION")),
                    protocol: PROTOCOL_VERSION,
                    phones: info.iter().map(|i| self.shared.phone_with_error(i)).collect(),
                    errors: self.shared.errors.lock().unwrap().iter().cloned().collect(),
                })
            }
            ClientMsg::Watch { phone, fps, on_change, audio, region } => {
                let region = region.map_or(Ok(Region::default()), |r| {
                    Region::new(r.x, r.y, r.width, r.height).ok_or_else(|| {
                        "region: x, y, width, height должны задавать область в долях экрана".to_string()
                    })
                });
                let region = match region {
                    Ok(region) => region,
                    Err(e) => return fail(e),
                };
                if !self.shared.daemon.lock().unwrap().phones().contains(&phone) {
                    return fail(format!("нет трубки {phone}"));
                }
                if fps.is_some_and(|f| !(f > 0.0 && f.is_finite())) {
                    return fail("плохая команда: fps должен быть больше 0".into());
                }
                hub.with_clients(|clients| {
                    if let Some(c) = clients.get_mut(&client) {
                        if !audio {
                            c.out.discard_lossy(|kind, data| kind == PKG_AUDIO && data.starts_with(&phone.to_le_bytes()));
                        }
                        c.data.watches.insert(
                            phone,
                            Watch {
                                max_fps: fps,
                                on_change,
                                audio,
                                region,
                                last_sent: None,
                                last_fingerprint: None,
                                retry_frame: false,
                            },
                        );
                    }
                });
                self.shared.refresh_demand(hub, phone, false);
                reply(ServerMsg::Watched { phone, on: true });
                // Новый подписчик сразу получает последний кадр, чтобы не ждать изменения экрана.
                self.shared.send_snapshot(hub, client, phone);
            }
            ClientMsg::Unwatch { phone } => {
                hub.with_clients(|clients| {
                    if let Some(c) = clients.get_mut(&client) {
                        c.data.watches.remove(&phone);
                        c.out.discard_latest(phone);
                        c.out.discard_lossy(|kind, data| kind == PKG_AUDIO && data.starts_with(&phone.to_le_bytes()));
                    }
                });
                self.shared.refresh_demand(hub, phone, false);
                reply(ServerMsg::Watched { phone, on: false });
            }
            ClientMsg::Snapshot { phone } => {
                if !self.shared.send_snapshot(hub, client, phone) {
                    fail(format!("нет кадра у трубки {phone}"));
                } else if id.is_some() {
                    reply(ServerMsg::Ok);
                }
            }
            ClientMsg::FilePut { phone, dest, size, media, paced } => {
                self.file_put(hub, client, id, phone, dest, size, media, paced)
            }
            ClientMsg::FileGet { phone, src } => self.file_get(hub, client, id, phone, src),
            ClientMsg::FileList { phone, path } => self.file_metadata(hub, client, id, phone, path, false),
            ClientMsg::FileDelete { phone, path } => self.file_metadata(hub, client, id, phone, path, true),
            ClientMsg::FileCancel { transfer } => {
                match cancel_transfers(hub, client, |number, _| number == transfer) {
                    Ok(()) => reply(ServerMsg::Ok),
                    Err(error) => fail(error),
                }
            }
            ClientMsg::FileCancelRequest { request } => {
                let result = cancel_transfers(hub, client, |_, t| t.request == Some(request));
                if id.is_some() {
                    match result {
                        Ok(()) => reply(ServerMsg::Ok),
                        Err(error) => fail(error),
                    }
                }
            }
            ClientMsg::DeviceInfo { phone } => device_call(phone, Ok(DeviceOp::Info)),
            ClientMsg::DeviceStats { phone } => device_call(phone, Ok(DeviceOp::Stats)),
            ClientMsg::AppInfo { phone, packages } => {
                let op = if packages.is_empty() || packages.len() > 200 {
                    Err("packages: от 1 до 200 имён".to_string())
                } else {
                    packages.iter().try_for_each(|p| check_package(p)).map(|_| DeviceOp::AppInfo { packages })
                };
                device_call(phone, op)
            }
            ClientMsg::ForceStop { phone, package } => {
                let op = check_package(&package).map(|_| DeviceOp::ForceStop { package });
                device_call(phone, op)
            }
            ClientMsg::ClearAppData { phone, package } => {
                let op = check_package(&package).map(|_| DeviceOp::ClearAppData { package });
                device_call(phone, op)
            }
            ClientMsg::UninstallApp { phone, package, keep_data } => {
                let op = check_package(&package).map(|_| DeviceOp::Uninstall { package, keep_data });
                device_call(phone, op)
            }
            ClientMsg::InstallApk { phone, path, allow_downgrade, sha256 } => {
                let op = Ok(DeviceOp::Install { path, allow_downgrade, sha256 });
                device_call(phone, op)
            }
            ClientMsg::Logcat { phone, lines, package, level } => {
                let level = match level.as_deref() {
                    None => Ok(None),
                    Some(l) if l.len() == 1 && "VDIWEF".contains(l) => Ok(l.chars().next()),
                    Some(_) => Err("level: одна из V D I W E F".to_string()),
                };
                let op = level.map(|level| DeviceOp::Logcat { lines: lines.unwrap_or(500), package, level });
                device_call(phone, op)
            }
            ClientMsg::SetMobileData { phone, on } => {
                device_call(phone, Ok(DeviceOp::SetMobileData { on }))
            }
            ClientMsg::SetMobileDataScoped { phone, subscription, on } => {
                device_call(phone, Ok(DeviceOp::SetMobileDataScoped { subscription, on }))
            }
            ClientMsg::StayAwake { phone, on } => {
                device_call(phone, Ok(DeviceOp::StayAwake { on }))
            }
            ClientMsg::ScreenState { phone } => {
                device_call(phone, Ok(DeviceOp::ScreenState))
            }
            ClientMsg::LaunchApp { phone, package, activity } => {
                let op = check_package(&package).map(|_| DeviceOp::LaunchApp { package, activity });
                device_call(phone, op)
            }
            ClientMsg::ListApps { phone, all } => {
                device_call(phone, Ok(DeviceOp::ListApps { all }))
            }
            ClientMsg::ForegroundApp { phone } => {
                device_call(phone, Ok(DeviceOp::ForegroundApp))
            }
            ClientMsg::UiDump { phone } => device_call(phone, Ok(DeviceOp::UiDump)),
            ClientMsg::UiFind { phone, selector } => {
                device_call(phone, Ok(DeviceOp::UiFind { selector }))
            }
            ClientMsg::UiElements { phone } => {
                device_call(phone, Ok(DeviceOp::UiElements))
            }
            ClientMsg::UiAt { phone, x, y } => {
                let op = if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
                    Ok(DeviceOp::UiAt { x, y })
                } else {
                    Err("x и y: доли экрана от 0 до 1".to_string())
                };
                device_call(phone, op)
            }
            ClientMsg::UiFocused { phone } => {
                device_call(phone, Ok(DeviceOp::UiFocused))
            }
            ClientMsg::WaitFor { phone, selector, timeout, gone } => {
                let op = Ok(DeviceOp::WaitFor { selector, timeout: timeout.unwrap_or(10.0), gone });
                device_call(phone, op)
            }
            ClientMsg::TypeText { phone, text } => {
                device_call(phone, Ok(DeviceOp::TypeText { text }))
            }
            ClientMsg::SetBlocklist { packages } => {
                if packages.len() > 10_000 || packages.iter().any(|p| p.len() > 255) {
                    return fail("плохая команда: блок-лист слишком большой".into());
                }
                *self.shared.blocklist.lock().unwrap() = packages;
                if id.is_some() {
                    reply(ServerMsg::Ok);
                }
            }
            ClientMsg::SystemDialog { phone, action } => {
                device_call(phone, Ok(DeviceOp::SystemDialog { action }))
            }
            ClientMsg::ExitInfo { phone, package } => {
                device_call(phone, Ok(DeviceOp::ExitInfo { package }))
            }
            ClientMsg::SetPackageVerifier { phone, on } => {
                device_call(phone, Ok(DeviceOp::SetPackageVerifier { on }))
            }
            ClientMsg::GetClipboard { phone } => {
                device_call(phone, Ok(DeviceOp::GetClipboard))
            }
            ClientMsg::SetClipboard { phone, text } => {
                device_call(phone, Ok(DeviceOp::SetClipboard { text }))
            }
            ClientMsg::PublicIp { phone, url } => {
                device_call(phone, Ok(DeviceOp::PublicIp { url }))
            }
            ClientMsg::SetWifi { phone, on } => {
                device_call(phone, Ok(DeviceOp::SetWifi { on }))
            }
            ClientMsg::SyncRunSettings { phone } => {
                device_call(phone, Ok(DeviceOp::SyncRunSettings))
            }
            ClientMsg::GetRunSetting { phone, setting } => {
                device_call(phone, Ok(DeviceOp::GetRunSetting { setting }))
            }
            ClientMsg::RestoreRunSetting { phone, setting, previous, enabled, scope } => device_call(
                phone,
                Ok(DeviceOp::RestoreRunSetting { setting, previous, enabled, scope }),
            ),
            ClientMsg::CompanionPermissions { phone } => {
                device_call(phone, Ok(DeviceOp::CompanionPermissions))
            }
            ClientMsg::CompanionCall { phone, call } => {
                if !call.get("op").is_some_and(Value::is_string) {
                    return fail("плохая команда: call.op".into());
                }
                device_call(phone, Ok(DeviceOp::CompanionCall { body: call }))
            }
            ClientMsg::CompanionRestart { phone } => {
                device_call(phone, Ok(DeviceOp::CompanionRestart))
            }
            ClientMsg::CompanionInstall { phone, path, sha256 } => {
                device_call(phone, Ok(DeviceOp::CompanionInstall { path, sha256 }))
            }
            ClientMsg::MobileNetworkInfo { phone, subscription, url } => {
                device_call(phone, Ok(DeviceOp::MobileNetworkInfo { subscription, url }))
            }
            ClientMsg::NetworkInfo { phone } => {
                device_call(phone, Ok(DeviceOp::NetworkInfo))
            }
            ClientMsg::SetAirplaneMode { phone, on } => {
                device_call(phone, Ok(DeviceOp::SetAirplane { on }))
            }
            ClientMsg::PhoneSpace { phone } => device_call(phone, Ok(DeviceOp::PhoneSpace)),
            ClientMsg::MediaToUser { phone, src, user } => {
                let op = DeviceOp::MediaToUser { src, user };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::UserMediaDelete { phone, user, paths, older_than_days } => {
                let op = DeviceOp::UserMediaDelete { user, paths, older_than_days };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::SwitchUser { phone, user } => {
                let op = DeviceOp::SwitchUser { user };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::LaunchAppUser { phone, package, user } => {
                let op = DeviceOp::LaunchAppUser { package, user };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::AppPermGrant { phone, package, users, perms } => {
                let op = DeviceOp::AppPermGrant { package, users, perms };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::AppLock { phone, package, locked, message } => {
                let op = DeviceOp::AppLock { package, locked, message };
                device_call(phone, check_space_op(&op).map(|_| op))
            }
            ClientMsg::Button { phone, name } => {
                let op = if super::device::button_keycode(&name).is_some() {
                    Ok(DeviceOp::Button { name })
                } else {
                    Err(format!("неизвестная кнопка: {name}"))
                };
                device_call(phone, op)
            }
            ClientMsg::SetConnectPolicy { serial, prefer, fallback_secs, scan_secs, if_unset } => {
                let prefer = match prefer.as_deref() {
                    None => None,
                    Some("auto") => Some(None),
                    Some("usb") => Some(Some(pcdock_core::link::Transport::Usb)),
                    Some("adb") => Some(Some(pcdock_core::link::Transport::Adb)),
                    Some("serial") => Some(Some(pcdock_core::link::Transport::Serial)),
                    Some(_) => return fail("prefer: usb, adb, serial или auto".into()),
                };
                let result = {
                    let mut farm = self.shared.daemon.lock().unwrap();
                    farm.set_connect_policy(serial.as_deref(), prefer, fallback_secs, scan_secs, if_unset)
                        .map(|chosen| {
                            let saved = serial.as_deref().and_then(|s| farm.preferred_transport(s));
                            (chosen, saved)
                        })
                };
                match result {
                    Ok((Some(chosen), saved)) if id.is_some() => reply(ServerMsg::ConnectPolicy {
                        chosen: Some(chosen.to_string()),
                        prefer: saved.map(|transport| transport.to_string()),
                        skipped: chosen == "unchanged",
                    }),
                    Ok(_) if id.is_some() => reply(ServerMsg::Ok),
                    Ok(_) => {}
                    Err(e) => fail(e),
                }
            }
            ClientMsg::Pin { spec } => {
                let r = pcdock_farm::PhoneSpec::parse(&spec).and_then(|s| self.shared.daemon.lock().unwrap().pin(s));
                match r {
                    Ok(()) if id.is_some() => reply(ServerMsg::Ok),
                    Ok(()) => {}
                    Err(e) => fail(e),
                }
            }
            ClientMsg::Unpin { spec } => {
                let r =
                    pcdock_farm::PhoneSpec::parse(&spec).and_then(|s| self.shared.daemon.lock().unwrap().unpin(&s));
                match r {
                    Ok(_) if id.is_some() => reply(ServerMsg::Ok),
                    Ok(_) => {}
                    Err(e) => fail(e),
                }
            }
            ClientMsg::SetTransport { phone, transport } => {
                let t = match transport.as_str() {
                    "usb" => pcdock_core::link::Transport::Usb,
                    "adb" => pcdock_core::link::Transport::Adb,
                    "serial" => pcdock_core::link::Transport::Serial,
                    _ => return fail("transport: usb, adb или serial".into()),
                };
                let result = self.shared.daemon.lock().unwrap().set_transport(phone, t);
                match result {
                    Ok(()) => {
                        if id.is_some() {
                            reply(ServerMsg::Ok);
                        }
                    }
                    Err(e) => fail(e),
                }
            }
            other => {
                let (phone, cmd) = match map_input(other) {
                    Ok(v) => v,
                    Err(detail) => return fail(detail),
                };
                match self.shared.client_input(hub, client, phone, cmd, id.is_some()) {
                    Ok(()) if id.is_some() => reply(ServerMsg::Ok),
                    Ok(()) => {}
                    Err(error) => fail(error),
                }
            }
        }
    }
}

impl Handle {
    /// Операция над телефоном: проверки, потом выполнение в своём потоке (установка идёт долго, чтение клиента не ждёт).
    fn device_call(
        &self,
        hub: &Hub<ClientState>,
        client: u64,
        id: Option<u64>,
        phone: PhoneId,
        op: Result<DeviceOp, String>,
        deadline: Option<Instant>,
    ) {
        let fail = |detail: String| hub.error(client, id, detail);
        let op = match op {
            Ok(op) => op,
            Err(e) => return fail(format!("плохая команда: {e}")),
        };
        let protected = matches!(op, DeviceOp::SetPackageVerifier { on: false })
            || matches!(&op, DeviceOp::SystemDialog { action } if action.as_deref() == Some("allow"));
        if protected {
            if hub.role_of(client).as_ref() != "full" {
                return fail(format!("команда {} требует роль full", op.name()));
            }
            if !self.shared.allow_dangerous_device_ops.load(Ordering::Relaxed) {
                return fail(format!("команда {} требует --allow-dangerous-device-ops", op.name()));
            }
        }
        let package = match &op {
            DeviceOp::LaunchApp { package, .. } => Some(package.as_str()),
            DeviceOp::LaunchAppUser { package, .. } => Some(package.as_str()),
            DeviceOp::CompanionCall { body } if body["op"] == "LaunchApp" || body["op"] == "LaunchAppUser" => {
                body["package"].as_str()
            }
            _ => None,
        };
        if let Some(package) = package {
            if is_blocked(&self.shared.blocklist.lock().unwrap(), package) {
                return fail(format!("{package} в блок-листе запуска"));
            }
        }
        let shared = self.shared.clone();
        let setting = matches!(&op, DeviceOp::SyncRunSettings | DeviceOp::GetRunSetting { .. }
            | DeviceOp::RestoreRunSetting { .. } | DeviceOp::SetWifi { .. } | DeviceOp::StayAwake { .. }
            | DeviceOp::SetMobileData { .. } | DeviceOp::SetMobileDataScoped { .. } | DeviceOp::SetAirplane { .. });
        let Some(backend) = self.shared.device.clone() else {
            return fail("команды над телефоном выключены (pcdockd --no-device-ops)".into());
        };
        let info = match self
            .shared
            .daemon
            .lock()
            .unwrap()
            .phones_info()
            .into_iter()
            .find(|i| i.id == phone)
            .ok_or_else(|| format!("нет трубки {phone}"))
        {
            Ok(i) => i,
            Err(e) => return fail(e),
        };
        // Буфер обмена по ADB недоступен; без серийника (AOA) ADB тоже нет: идём через компаньона на телефоне.
        let aoa_tree = info.transport == Some(pcdock_core::link::Transport::Usb) && op.reads_tree();
        // ВРЕМЕННО (pynelo): USB-телефон, у которого ADB этого серийника сейчас нет (отладка не разрешена), — тоже
        // через компаньона, если он команду умеет (`route_via_companion`).
        let via_companion = route_via_companion(
            matches!(op, DeviceOp::GetClipboard | DeviceOp::SetClipboard { .. } | DeviceOp::CompanionCall { .. }),
            info.serial.is_some(),
            info.transport == Some(pcdock_core::link::Transport::Usb) && !aoa_tree,
            companion_body(&op).is_some(),
            || info.serial.as_deref().is_some_and(|serial| backend.adb_ready(serial)),
        );
        let companion = if via_companion { companion_body(&op) } else { None };
        if via_companion && companion.is_none() && info.serial.is_none() && !aoa_tree {
            return fail("у телефона неизвестен серийник: нужен ADB (компаньон эту команду не умеет)".into());
        }
        if companion.is_some() && info.transport == Some(pcdock_core::link::Transport::Adb) {
            return fail("компаньон работает по USB-аксессуару (AOA); по ADB эта команда недоступна".into());
        }
        if companion.is_some() && info.state != PhoneState::Ready {
            let hint = info.state.hint_for_transport(info.transport);
            return fail(format!(
                "компаньон недоступен: телефон в состоянии {}{}{}",
                state_name(info.state),
                if hint.is_empty() { "" } else { ". " },
                hint
            ));
        }
        let deadline = match &op {
            DeviceOp::WaitFor { timeout, .. } if *timeout > 0.0 => {
                let end = Instant::now() + Duration::from_secs_f64(timeout.clamp(0.0, 120.0));
                Some(deadline.map_or(end, |outer| end.min(outer)))
            }
            _ => deadline,
        };
        let serial = info.serial.clone().unwrap_or_default();
        let screen = info.display.as_ref().map(|d| (i32::from(d.screen_w), i32::from(d.screen_h)));
        let roots = match &self.shared.files {
            Some(f) => f.roots.clone(),
            None => DEFAULT_ROOTS.iter().map(|s| s.to_string()).collect(),
        };
        let ticket = if let Some(request) = id {
            let token = hub.with_clients(|clients| clients.get_mut(&client)?.data.queue_request(request));
            let Some(token) = token else { return fail("запрос уже в очереди".into()); };
            Some((request, token))
        } else {
            None
        };
        let job_ticket = ticket.clone();
        let job_hub = hub.clone();
        let queue_serial = setting.then(|| serial.clone());
        let start_by = if setting {
            let maximum = Instant::now() + Duration::from_secs(if matches!(op, DeviceOp::SyncRunSettings) { 145 } else { 5 });
            Some(deadline.map_or(maximum, |end| end.min(maximum)))
        } else {
            deadline
        };
        let job: DeviceJob = Box::new(move || {
            if job_hub.role_of(client).as_ref() == "none" {
                return;
            }
            if let Some((request, token)) = job_ticket {
                let active = job_hub.with_clients(|clients| clients.get_mut(&client)
                    .is_some_and(|client| client.data.claim_request(request, &token)));
                if !active {
                    return;
                }
            }
            if start_by.is_some_and(|deadline| Instant::now() >= deadline) {
                return job_hub.error(client, id, "команда просрочена в очереди и не запускалась");
            }
            let result = if matches!(op, DeviceOp::SyncRunSettings) {
                Ok(json!({}))
            } else if aoa_tree {
                shared.companion_tree(phone, screen, &op, deadline).or_else(|err| {
                    if serial.is_empty() {
                        Err(err)
                    } else {
                        backend.run_until(&serial, &op, &roots, screen, deadline).map_err(|_| err)
                    }
                })
            } else {
                match companion {
                    Some(body) => shared.companion_call(phone, body, deadline),
                    None => backend.run_until(&serial, &op, &roots, screen, deadline),
                }
            };
            match result {
                Ok(mut data) => {
                    if matches!(op, DeviceOp::ForegroundApp) {
                        let blocked = data["package"]
                            .as_str()
                            .is_some_and(|p| is_blocked(&shared.blocklist.lock().unwrap(), p));
                        data["blocked"] = json!(blocked);
                    }
                    let msg = ServerMsg::DeviceResult { phone, op: op.name().to_string(), data };
                    job_hub.reply(client, id, to_value(&msg));
                }
                Err(e) => {
                    shared.note_error(phone, op.name(), &e);
                    job_hub.error(client, id, e);
                }
            }
        });
        let queued = if let Some(serial) = queue_serial {
            self.shared.setting_jobs.as_ref().unwrap().push(serial, job)
        } else {
            self.shared.device_jobs.as_ref().unwrap().try_send(job).map_err(|error| match error {
                TrySendError::Full(_) => "busy: очередь операций над телефонами заполнена".to_string(),
                TrySendError::Disconnected(_) => "очередь операций над телефонами недоступна".to_string(),
            })
        };
        if let Err(error) = queued {
            if let Some((request, token)) = ticket {
                hub.with_clients(|clients| {
                    if let Some(c) = clients.get_mut(&client) {
                        c.data.claim_request(request, &token);
                    }
                });
            }
            fail(error);
        }

    }

    /// Серийник телефона (запись и чтение экрана идут по ADB).
    fn serial_of(&self, phone: PhoneId) -> Result<String, String> {
        self.shared
            .daemon
            .lock()
            .unwrap()
            .phones_info()
            .into_iter()
            .find(|i| i.id == phone)
            .ok_or_else(|| format!("not_found: нет трубки {phone}"))
            .and_then(|i| {
                i.serial.ok_or("failed: у телефона неизвестен серийник: запись идёт по ADB".to_string())
            })
    }

    /// Начало записи: пределы сенсора, запись в таблицу, поток чтения касаний.
    fn record_start(&self, hub: &Hub<ClientState>, client: u64, id: Option<u64>, phone: PhoneId) {
        let fail = |detail: String| hub.error(client, id, detail);
        if self.shared.records.lock().unwrap().contains_key(&phone) {
            return fail(format!("bad_request: запись телефона {phone} уже идёт"));
        }
        let serial = match self.serial_of(phone) {
            Ok(s) => s,
            Err(e) => return fail(e),
        };
        let Some(backend) = self.shared.device.clone() else {
            return fail("failed: команды над телефоном выключены (pcdockd --no-device-ops)".into());
        };
        let worker = match RecordWorker::reserve(&self.shared.record_workers, phone) {
            Some(worker) => worker,
            None => return fail("busy: запись телефона уже запускается или достигнут предел записей".into()),
        };
        let (shared, worker_hub) = (self.shared.clone(), hub.clone());
        let result = thread::Builder::new().name(format!("record-{phone}")).spawn(move || {
            let _worker = worker;
            let hub = worker_hub;
            let tracker = backend.run(&serial, &DeviceOp::InputRanges, &[]).and_then(|v| {
                let ranges = Ranges {
                    min_x: v["min_x"].as_f64().unwrap_or(0.0),
                    min_y: v["min_y"].as_f64().unwrap_or(0.0),
                    max_x: v["max_x"].as_f64().ok_or("нет max_x")?,
                    max_y: v["max_y"].as_f64().ok_or("нет max_y")?,
                };
                Ok(Tracker::for_device(ranges, v["device"].as_str().map(String::from)))
            });
            let tracker = match tracker {
                Ok(r) => r,
                Err(e) => return hub.error(client, id, format!("failed: {e}")),
            };
            let pause_epoch = Arc::new(std::sync::atomic::AtomicU64::new(0));
            let (stop, paused) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
            {
                let mut m = shared.records.lock().unwrap();
                if shared.stopping.load(Ordering::Acquire) { return; }
                if m.contains_key(&phone) {
                    return hub.error(client, id, format!("bad_request: запись телефона {phone} уже идёт"));
                }
                m.insert(
                    phone,
                    ActiveRecord { rec: Recording::new(), stop: stop.clone(), paused: paused.clone(), pause_epoch: pause_epoch.clone() },
                );
            }
            shared.record_reply(&hub, client, id, phone);
            shared.capture(&hub, backend, serial, phone, tracker, stop, paused, pause_epoch);
        });
        if let Err(e) = result {
            fail(format!("не удалось запустить запись: {e}"));
        }
    }

    /// Передача файлов включена, путь разрешён, у телефона известен серийник.
    fn file_metadata(&self, hub: &Hub<ClientState>, client: u64, id: Option<u64>, phone: PhoneId, path: String, delete: bool) {
        let (files, serial) = match self.file_target(phone, &path) {
            Ok(target) => target,
            Err(error) => return hub.error(client, id, error),
        };
        let backend = files.backend.clone();
        let reply = hub.clone();
        let job = Box::new(move || {
            if reply.role_of(client).as_ref() == "none" { return; }
            let result = if delete {
                backend.delete(&serial, &path).map(|()| ServerMsg::Ok)
            } else {
                backend.list(&serial, &path).map(|names| ServerMsg::Files { phone, path, names })
            };
            match result {
                Ok(msg) => reply.reply(client, id, to_value(&msg)),
                Err(error) => reply.error(client, id, error),
            }
        });
        if self.shared.device_jobs.as_ref().unwrap().try_send(job).is_err() {
            hub.error(client, id, "busy: очередь файловых операций недоступна");
        }
    }

    fn file_target(&self, phone: PhoneId, path: &str) -> Result<(&FileOptions, String), String> {
        let files = self.shared.files.as_ref().ok_or("передача файлов выключена (pcdockd --files)")?;
        files.check(path)?;
        let serial = self
            .shared
            .daemon
            .lock()
            .unwrap()
            .phones_info()
            .into_iter()
            .find(|i| i.id == phone)
            .ok_or_else(|| format!("нет трубки {phone}"))?
            .serial
            .ok_or("у телефона неизвестен серийник: файлы недоступны")?;
        Ok((files, serial))
    }

    #[allow(clippy::too_many_arguments)]
    fn file_put(
        &self,
        hub: &Hub<ClientState>,
        client: u64,
        id: Option<u64>,
        phone: PhoneId,
        dest: String,
        size: u64,
        media: bool,
        paced: bool,
    ) {
        let fail = |detail: String| hub.error(client, id, detail);
        if size > MAX_FILE {
            return fail(format!("файл больше {MAX_FILE} байт"));
        }
        let slot = match self.file_slot(hub, client) {
            Ok(slot) => slot,
            Err(e) => return fail(e),
        };
        let (files, serial) = match self.file_target(phone, &dest) {
            Ok(v) => v,
            Err(e) => return fail(e),
        };
        let backend = files.backend.clone();
        let (tx, rx) = std::sync::mpsc::sync_channel(16);
        self.start_file_worker(hub, client, id, slot, Some(tx), move |hub, transfer, cancel| {
            let writer = backend.put(&serial, &dest)?;
            if cancel.is_cancelled() {
                return Err("передача отменена".into());
            }
            hub.reply(client, id, to_value(&ServerMsg::FileReady { transfer }));
            Ok((size, pump_put(hub, client, transfer, size, media, paced, writer, rx, cancel)))
        });
    }

    fn file_get(&self, hub: &Hub<ClientState>, client: u64, id: Option<u64>, phone: PhoneId, src: String) {
        let fail = |detail: String| hub.error(client, id, detail);
        let slot = match self.file_slot(hub, client) {
            Ok(slot) => slot,
            Err(e) => return fail(e),
        };
        let (files, serial) = match self.file_target(phone, &src) {
            Ok(v) => v,
            Err(e) => return fail(e),
        };
        let backend = files.backend.clone();
        self.start_file_worker(hub, client, id, slot, None, move |hub, transfer, cancel| {
            let (size, reader) = backend.get(&serial, &src)?;
            if cancel.is_cancelled() {
                return Err("передача отменена".into());
            }
            if size > MAX_FILE {
                return Err(format!("файл больше {MAX_FILE} байт"));
            }
            hub.reply(client, id, to_value(&ServerMsg::FileInfo { transfer, size }));
            Ok((size, pump_get(hub, client, transfer, size, reader, cancel)))
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn start_file_worker(
        &self,
        hub: &Hub<ClientState>,
        client: u64,
        id: Option<u64>,
        slot: FileSlot,
        tx: Option<SyncSender<(Vec<u8>, UploadPermit)>>,
        work: impl FnOnce(&Hub<ClientState>, u32, &FileTransferState) -> Result<(u64, Result<(), String>), String>
            + Send + 'static,
    ) {
        let transfer = self.shared.next_transfer.fetch_add(1, Ordering::SeqCst);
        let cancel = Arc::new(FileTransferState::default());
        let out = hub.with_clients(|clients| {
            let client = clients.get_mut(&client)?;
            client.data.transfers.insert(transfer, Transfer { tx, cancel: cancel.clone(), request: id });
            Some(client.out.clone())
        });
        let Some(out) = out else { return };
        let guard = FileTransferGuard { hub: hub.clone(), client, transfer };
        let worker_hub = hub.clone();
        let result = thread::Builder::new().name(format!("file-{transfer}")).spawn(move || {
            let _slot = slot;
            let result = if cancel.is_cancelled() {
                Err("передача отменена".into())
            } else {
                work(&worker_hub, transfer, &cancel)
            };
            if !matches!(&result, Ok((_, Ok(())))) {
                out.discard_bulk(|kind, payload| is_file_packet(kind, payload, transfer));
            }
            drop(guard);
            match result {
                Ok((size, Ok(()))) => worker_hub.reply(
                    client, None, to_value(&ServerMsg::FileDone { transfer, size })
                ),
                Ok((_, Err(detail))) => worker_hub.reply(
                    client, None, to_value(&ServerMsg::FileFailed { transfer, detail })
                ),
                Err(detail) => worker_hub.error(client, id, detail),
            };
        });
        if let Err(error) = result {
            hub.error(client, id, format!("не удалось начать передачу файла: {error}"));
        }
    }

    fn file_slot(&self, hub: &Hub<ClientState>, client: u64) -> Result<FileSlot, String> {
        if !hub
            .with_clients(|m| m.get(&client).is_some_and(|c| c.data.transfers.len() < MAX_CLIENT_TRANSFERS))
        {
            return Err("busy: достигнут предел передач для клиента".into());
        }
        let mut active = self.shared.active_transfers.lock().unwrap();
        if *active == MAX_TRANSFERS {
            return Err("busy: достигнут предел передач для демона".into());
        }
        *active += 1;
        Ok(FileSlot(self.shared.active_transfers.clone()))
    }
}

/// Принимает данные от клиента и пишет их на телефон до заявленного размера.
#[allow(clippy::too_many_arguments)]
fn pump_put(
    hub: &Hub<ClientState>,
    client: u64,
    transfer: u32,
    size: u64,
    media: bool,
    paced: bool,
    mut writer: Box<dyn super::files::FileWriter>,
    rx: Receiver<(Vec<u8>, UploadPermit)>,
    cancel: &FileTransferState,
) -> Result<(), String> {
    let mut received = 0u64;
    let mut next_report = 1024 * 1024;
    let mut last = Instant::now();
    while received < size {
        if cancel.is_cancelled() {
            return Err("передача отменена".into());
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok((packet, _permit)) => {
                last = Instant::now();
                let chunk = &packet[4..];
                received += chunk.len() as u64;
                if received > size {
                    return Err("получено больше заявленного размера".into());
                }
                writer.write(chunk)?;
                if paced || received >= next_report {
                    next_report = received + 1024 * 1024;
                    hub.reply(client, None, to_value(&ServerMsg::FileProgress { transfer, bytes: received }));
                }
            }
            Err(RecvTimeoutError::Timeout) if last.elapsed() < Duration::from_secs(30) => continue,
            Err(RecvTimeoutError::Timeout) => return Err("клиент перестал присылать данные".into()),
            Err(RecvTimeoutError::Disconnected) => return Err("соединение с клиентом закрыто".into()),
        }
    }
    writer.finish_transfer(size, media, cancel)
}

fn is_file_packet(kind: u8, payload: &[u8], transfer: u32) -> bool {
    kind == PKG_FILE && payload.starts_with(&transfer.to_le_bytes())
}

fn cancel_transfers(
    hub: &Hub<ClientState>,
    client: u64,
    matches: impl Fn(u32, &Transfer) -> bool,
) -> Result<(), String> {
    hub.with_clients(|clients| {
        let client = clients.get_mut(&client).ok_or("клиент отключился")?;
        let mut found = false;
        let mut finishing = false;
        for (&number, transfer) in &mut client.data.transfers {
            if matches(number, transfer) {
                found = true;
                if transfer.cancel.cancel() {
                    transfer.tx = None;
                    client.out.discard_bulk(|kind, payload| is_file_packet(kind, payload, number));
                } else {
                    finishing = true;
                }
            }
        }
        if finishing {
            Err("передача уже завершается".into())
        } else if !found {
            Err("передача не найдена".into())
        } else {
            Ok(())
        }
    })
}

/// Читает файл с телефона и отдаёт клиенту пакетами; медленный клиент притормаживает чтение.
fn pump_get(
    hub: &Hub<ClientState>,
    client: u64,
    transfer: u32,
    size: u64,
    mut reader: Box<dyn Read + Send>,
    cancel: &FileTransferState,
) -> Result<(), String> {
    let out = hub.with_clients(|m| m.get(&client).map(|c| c.out.clone())).ok_or("клиент ушёл")?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut sent = 0u64;
    let mut next_report = 1024 * 1024;
    let mut last_read = Instant::now();
    let cancelled = || cancel.is_cancelled();
    while sent < size {
        if cancelled() {
            return Err("передача отменена".into());
        }
        let n = match reader.read(&mut buf) {
            Ok(0) => return Err("файл прочитан не полностью".into()),
            Ok(n) => n,
            Err(e) if matches!(e.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock)
                && last_read.elapsed() < Duration::from_secs(30) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("чтение файла: {e}")),
        };
        let mut payload = Vec::with_capacity(4 + n);
        payload.extend_from_slice(&transfer.to_le_bytes());
        payload.extend_from_slice(&buf[..n]);
        if !out.bulk_until(PKG_FILE, payload, Instant::now() + Duration::from_secs(60), cancelled) {
            return Err(if cancelled() { "передача отменена" } else { "клиент не забрал данные" }.into());
        }
        last_read = Instant::now();
        sent += n as u64;
        if sent >= next_report {
            next_report = sent + 1024 * 1024;
            hub.reply(client, None, to_value(&ServerMsg::FileProgress { transfer, bytes: sent }));
        }
    }
    if !out.wait_bulk_where(Duration::from_secs(60), |kind, payload| is_file_packet(kind, payload, transfer), cancelled) {
        out.discard_bulk(|kind, payload| is_file_packet(kind, payload, transfer));
        return Err(if cancelled() { "передача отменена" } else { "клиент не забрал данные" }.into());
    }
    cancel.begin_finish()
}

/// Маршрутизация события фермы по подпискам.
fn route(hub: &Hub<ClientState>, ev: FarmEvent, retry: bool) {
    match ev {
        FarmEvent::Video { phone, frame } => {
            let payload =
                encode_video(phone, frame.seq, frame.codec, frame.key_frame, frame.pts_us, &frame.data);
            let now = Instant::now();
            let wants_fingerprint = hub.with_clients(|map| {
                map.values().any(|c| c.authed && c.data.watches.get(&phone).is_some_and(|w| w.on_change))
            });
            let preview = wants_fingerprint.then(|| Preview::decode(&frame.data)).flatten();
            let raw_fingerprint =
                (wants_fingerprint && preview.is_none()).then(|| Fingerprint::bytes(&frame.data));
            hub.with_clients(|map| {
                for c in map.values_mut().filter(|c| c.authed) {
                    let Some(w) = c.data.watches.get_mut(&phone) else { continue };
                    if retry && !w.retry_frame {
                        continue;
                    }
                    if let (Some(fps), Some(t)) = (w.max_fps, w.last_sent) {
                        // Небольшой допуск, чтобы 30 к/с из 30 к/с не терялись на дрожании времени.
                        if now.duration_since(t).as_secs_f32() < 0.9 / fps {
                            w.retry_frame = true;
                            continue;
                        }
                    }
                    let fingerprint = if w.on_change {
                        let fingerprint = match (&preview, &raw_fingerprint) {
                            (Some(preview), _) => preview.fingerprint(w.region),
                            (_, Some(Fingerprint::Bytes(hash))) => Fingerprint::Bytes(*hash),
                            _ => continue, // Подписка появилась уже после подсчёта текущего кадра.
                        };
                        if w.last_fingerprint.as_ref().is_some_and(|old| !fingerprint.changed(old)) {
                            w.retry_frame = false;
                            continue;
                        }
                        Some(fingerprint)
                    } else {
                        None
                    };
                    w.retry_frame = !c.out.latest_for(phone, frame.seq, PKG_VIDEO, payload.clone());
                    if !w.retry_frame {
                        w.last_fingerprint = fingerprint;
                        w.last_sent = Some(now);
                    }
                }
            });
        }
        FarmEvent::Audio { phone, pts_us, data } => {
            let payload = encode_audio(phone, pts_us, &data);
            hub.with_clients(|map| {
                for c in map.values().filter(|c| c.authed) {
                    if c.data.watches.get(&phone).is_some_and(|w| w.audio) {
                        c.out.lossy(PKG_AUDIO, payload.clone());
                    }
                }
            });
        }
        ev @ (FarmEvent::Appeared { .. } | FarmEvent::State { .. } | FarmEvent::Lost { .. }
              | FarmEvent::LinkDown { .. } | FarmEvent::Disconnected { .. }) => {
            let invalidate = !matches!(&ev, FarmEvent::State { state: PhoneState::Ready, .. });
            let broadcast = matches!(&ev, FarmEvent::Appeared { .. } | FarmEvent::State { .. } | FarmEvent::Lost { .. });
            let (phone, msg) = map_daemon_event(ev);
            if invalidate {
                hub.with_clients(|map| {
                    for c in map.values_mut() {
                        c.out.discard_latest(phone);
                        c.out.discard_lossy(|kind, data| kind == PKG_AUDIO && data.starts_with(&phone.to_le_bytes()));
                        if let Some(w) = c.data.watches.get_mut(&phone) {
                            w.last_fingerprint = None;
                            w.last_sent = None;
                            w.retry_frame = false;
                        }
                    }
                });
            }
            hub.broadcast(|c| broadcast || c.data.watches.contains_key(&phone), &to_value(&msg));
        }
        ev @ FarmEvent::Status { code: STATUS_INPUT_UNSUPPORTED, .. } => {
            let (_, msg) = map_daemon_event(ev);
            hub.broadcast(|client| role_allows(&client.role, "TouchEx"), &to_value(&msg));
        }
        ev @ FarmEvent::Warning { phone: 0, .. } => {
            let (_, msg) = map_daemon_event(ev);
            hub.broadcast(|_| true, &to_value(&msg));
        }
        metadata @ (FarmEvent::Connected { .. } | FarmEvent::Display { .. }) => {
            let (_, msg) = map_daemon_event(metadata);
            hub.broadcast(|_| true, &to_value(&msg));
        }
        other => {
            let (phone, msg) = map_daemon_event(other);
            hub.broadcast(|c| c.data.watches.contains_key(&phone), &to_value(&msg));
        }
    }
}

/// Сведения о телефоне для списка.
fn phone_json(i: &pcdock_farm::PhoneInfo) -> Value {
    json!({
        "phone": i.id,
        "state": state_name(i.state),
        "transport": i.transport.map(|t| t.to_string()),
        "address": i.address,
        "serial": i.serial,
        "name": i.name,
        "display": i.display.as_ref().map(|d| json!({
            "stream_w": d.stream_w, "stream_h": d.stream_h, "screen_w": d.screen_w,
            "screen_h": d.screen_h, "dpi": d.dpi, "rotation": d.rotation,
        })),
    })
}

fn state_name(s: PhoneState) -> &'static str {
    match s {
        PhoneState::Appeared => "appeared",
        PhoneState::Connecting => "connecting",
        PhoneState::Ready => "ready",
        PhoneState::NeedsPermission => "needs_permission",
        PhoneState::NeedsApp => "needs_app",
        PhoneState::NeedsAccess => "needs_access",
        PhoneState::NeedsAuth => "needs_auth",
        PhoneState::Lost => "lost",
    }
}

fn map_daemon_event(ev: FarmEvent) -> (PhoneId, ServerMsg) {
    match ev {
        FarmEvent::Connected { phone, version, capabilities, name } => {
            (phone, ServerMsg::Connected { phone, version, caps: capabilities, name })
        }
        FarmEvent::Display { phone, stream_w, stream_h, screen_w, screen_h, dpi, rotation } => {
            (phone, ServerMsg::Display { phone, stream_w, stream_h, screen_w, screen_h, dpi, rotation })
        }
        FarmEvent::AudioConfig { phone, codec, rate, channels } => {
            (phone, ServerMsg::AudioConfig { phone, codec, rate, channels })
        }
        FarmEvent::Status { phone, code, detail } => (phone, ServerMsg::Status { phone, code, detail }),
        FarmEvent::PeerSilent { phone } => (phone, ServerMsg::PeerSilent { phone }),
        FarmEvent::Malformed { phone, detail } => (phone, ServerMsg::Malformed { phone, detail }),
        FarmEvent::Disconnected { phone, reason } => (phone, ServerMsg::Disconnected { phone, reason }),
        FarmEvent::LinkDown { phone, detail } => (phone, ServerMsg::LinkDown { phone, detail }),
        FarmEvent::Warning { phone, detail } => (phone, ServerMsg::Warning { phone, detail }),
        FarmEvent::Appeared { phone, transport, address, serial } => {
            (phone, ServerMsg::Appeared { phone, transport: transport.to_string(), address, serial })
        }
        FarmEvent::State { phone, state, detail } => {
            (phone, ServerMsg::State { phone, state: state_name(state).into(), detail })
        }
        FarmEvent::Lost { phone } => (phone, ServerMsg::Lost { phone }),
        FarmEvent::Video { .. } | FarmEvent::Audio { .. } | FarmEvent::CommandResult { .. } => {
            unreachable!("видео, звук и ответы компаньона идут не через эту функцию")
        }
    }
}

/// Команда протокола в команду демона. Коды: kind 0 тач, 1 мышь, 2 клавиатура;
/// phase 0/1/2/3 down/move/up/cancel; button 0/1/2 левая/правая/средняя.
fn map_input(msg: ClientMsg) -> Result<(PhoneId, InputCmd), String> {
    let bad = |what: &str| format!("плохая команда: {what}");
    let parse_kind = |k: u32| match k {
        0 => Ok(DeviceKind::Touch),
        1 => Ok(DeviceKind::Mouse),
        2 => Ok(DeviceKind::Keyboard),
        _ => Err(bad("kind")),
    };
    let parse_phase = |p: u32| match p {
        0 => Ok(TouchPhase::Down),
        1 => Ok(TouchPhase::Move),
        2 => Ok(TouchPhase::Up),
        3 => Ok(TouchPhase::Cancel),
        _ => Err(bad("phase")),
    };
    let parse_button = |b: u32| match b {
        0 => Ok(MouseButton::Left),
        1 => Ok(MouseButton::Right),
        2 => Ok(MouseButton::Middle),
        _ => Err(bad("button")),
    };
    Ok(match msg {
        ClientMsg::TouchEx { phone, cid, phase, x, y, width, height, pressure } => {
            (phone, InputCmd::touch_ex(cid, parse_phase(phase)?, x, y, width, height, pressure))
        }
        ClientMsg::CursorMoveAbs { phone, x, y } => (phone, InputCmd::CursorMoveAbs { x, y }),
        ClientMsg::CursorMoveRel { phone, dx, dy } => (phone, InputCmd::CursorMoveRel { dx, dy }),
        ClientMsg::CursorResync { phone } => (phone, InputCmd::CursorResync),
        ClientMsg::MouseButton { phone, button, down } => {
            (phone, InputCmd::MouseButton { button: parse_button(button)?, down })
        }
        ClientMsg::Scroll { phone, ticks } => (phone, InputCmd::Scroll { ticks }),
        ClientMsg::ScrollH { phone, ticks } => (phone, InputCmd::ScrollH { ticks }),
        ClientMsg::Key { phone, usage, down } => (phone, InputCmd::Key { usage, down }),
        ClientMsg::DeviceEnable { phone, kind, on } => {
            (phone, InputCmd::DeviceEnable { kind: parse_kind(kind)?, on })
        }
        ClientMsg::ReleaseAll { phone } => (phone, InputCmd::ReleaseAll),
        ClientMsg::RequestFrame { phone } => (phone, InputCmd::RequestFrame),
        ClientMsg::Wake { phone } => (phone, InputCmd::Wake),
        ClientMsg::SetStream { phone, video, audio } => {
            (phone, InputCmd::SetStream { video, audio, max_fps: 0 })
        }
        ClientMsg::Auth { .. }
        | ClientMsg::List {}
        | ClientMsg::Watch { .. }
        | ClientMsg::Unwatch { .. }
        | ClientMsg::Snapshot { .. }
        | ClientMsg::FilePut { .. }
        | ClientMsg::FileGet { .. }
        | ClientMsg::FileList { .. }
        | ClientMsg::FileDelete { .. }
        | ClientMsg::FileCancel { .. }
        | ClientMsg::FileCancelRequest { .. }
        | ClientMsg::DeviceInfo { .. }
        | ClientMsg::DeviceStats { .. }
        | ClientMsg::AppInfo { .. }
        | ClientMsg::ForceStop { .. }
        | ClientMsg::ClearAppData { .. }
        | ClientMsg::UninstallApp { .. }
        | ClientMsg::InstallApk { .. }
        | ClientMsg::Logcat { .. }
        | ClientMsg::SetMobileData { .. }
        | ClientMsg::SetMobileDataScoped { .. }
        | ClientMsg::StayAwake { .. }
        | ClientMsg::ScreenState { .. }
        | ClientMsg::Button { .. }
        | ClientMsg::MobileNetworkInfo { .. }
        | ClientMsg::NetworkInfo { .. }
        | ClientMsg::Health {}
        | ClientMsg::RecordStart { .. }
        | ClientMsg::RecordPause { .. }
        | ClientMsg::RecordStop { .. }
        | ClientMsg::RecordState { .. }
        | ClientMsg::RecordList {}
        | ClientMsg::RecordSetSteps { .. }
        | ClientMsg::RecordScreen { .. }
        | ClientMsg::RecordAddCheck { .. }
        | ClientMsg::RecordDiscard { .. }
        | ClientMsg::SystemDialog { .. }
        | ClientMsg::ExitInfo { .. }
        | ClientMsg::SetPackageVerifier { .. }
        | ClientMsg::GetClipboard { .. }
        | ClientMsg::SetClipboard { .. }
        | ClientMsg::PublicIp { .. }
        | ClientMsg::SetWifi { .. }
        | ClientMsg::SyncRunSettings { .. }
        | ClientMsg::GetRunSetting { .. }
        | ClientMsg::RestoreRunSetting { .. }
        | ClientMsg::CompanionPermissions { .. }
        | ClientMsg::CompanionRestart { .. }
        | ClientMsg::CompanionCall { .. }
        | ClientMsg::CompanionInstall { .. }
        | ClientMsg::PhoneSpace { .. }
        | ClientMsg::MediaToUser { .. }
        | ClientMsg::UserMediaDelete { .. }
        | ClientMsg::SwitchUser { .. }
        | ClientMsg::LaunchAppUser { .. }
        | ClientMsg::AppPermGrant { .. }
        | ClientMsg::AppLock { .. }
        | ClientMsg::SetAirplaneMode { .. }
        | ClientMsg::LaunchApp { .. }
        | ClientMsg::ListApps { .. }
        | ClientMsg::ForegroundApp { .. }
        | ClientMsg::UiDump { .. }
        | ClientMsg::UiFind { .. }
        | ClientMsg::UiElements { .. }
        | ClientMsg::UiAt { .. }
        | ClientMsg::UiFocused { .. }
        | ClientMsg::WaitFor { .. }
        | ClientMsg::TypeText { .. }
        | ClientMsg::SetBlocklist { .. }
        | ClientMsg::SetConnectPolicy { .. }
        | ClientMsg::Pin { .. }
        | ClientMsg::Unpin { .. }
        | ClientMsg::SetTransport { .. } => return Err(bad("не команда ввода")),
    })
}

#[cfg(test)]
mod limit_tests {
    use super::*;

    #[test]
    fn pending_recordings_are_limited_and_cannot_double_start() {
        let active = Arc::default();
        let mut reservations: Vec<_> = (0..MAX_RECORD_WORKERS)
            .map(|phone| RecordWorker::reserve(&active, phone as PhoneId).unwrap())
            .collect();
        assert!(RecordWorker::reserve(&active, 0).is_none());
        assert!(RecordWorker::reserve(&active, MAX_RECORD_WORKERS as PhoneId).is_none());
        drop(reservations.pop());
        assert!(RecordWorker::reserve(&active, 0).is_none());
        assert!(RecordWorker::reserve(&active, MAX_RECORD_WORKERS as PhoneId).is_some());
    }

    #[test]
    fn upload_budget_is_shared_by_transfers_and_returned_when_a_chunk_is_dropped() {
        let budget = Arc::new(UploadBudget::default());
        let first = budget.acquire(MAX_PACKET_SIZE - 1, Duration::ZERO).unwrap();
        assert!(budget.acquire(2, Duration::ZERO).is_none());
        drop(first);
        assert!(budget.acquire(MAX_PACKET_SIZE, Duration::ZERO).is_some());
    }
}
