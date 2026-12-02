//! Что движку нужно от фермы: сведения о телефонах, ввод и кадры. Настоящая реализация (`FarmBackend`) говорит
//! с `pcdockd` по протоколу; в тестах подставляется фейк.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use pcdock_client::{Client, Error as ClientError, Received, VideoFrame, KIND_FILE, KIND_VIDEO};
use serde_json::{json, Value};

/// Сведения о телефоне.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PhoneInfo {
    pub id: u32,
    pub state: String,
    pub transport: Option<String>,
    pub address: Option<String>,
    pub serial: Option<String>,
    pub name: Option<String>,
    /// Ширина и высота экрана (по картинке), поворот.
    pub screen: Option<(u32, u32)>,
    pub rotation: u32,
}

/// Кадр экрана.
#[derive(Clone, Debug)]
pub struct Frame {
    pub seq: u64,
    pub pts_us: u64,
    pub jpeg: Arc<Vec<u8>>,
    /// Хэш содержимого для «картинка изменилась».
    pub hash: u64,
}

pub fn frame_hash(data: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in data {
        h = (h ^ u64::from(*b)).wrapping_mul(0x100000001b3);
    }
    h
}

/// Фаза касания: 0 down, 1 move, 2 up, 3 cancel (как в протоколе демона).
pub type Phase = u32;

pub trait Backend: Send + Sync {
    /// Закрепляет соединение на время прогона. Постоянный backend может вернуть `None`.
    fn pin_for_run(&self) -> Result<Option<Arc<dyn Backend>>, String> {
        Ok(None)
    }

    fn is_available(&self) -> bool {
        true
    }

    /// Дожидается завершения предыдущих команд с неизвестным результатом перед новым прогоном.
    fn prepare_run(&self, _phone: u32, _serial: Option<&str>) -> Result<(), String> {
        Ok(())
    }

    /// Все телефоны фермы.
    fn phones(&self) -> Vec<PhoneInfo>;
    fn phone(&self, id: u32) -> Option<PhoneInfo> {
        self.phones().into_iter().find(|p| p.id == id)
    }
    #[allow(clippy::too_many_arguments)]
    fn touch(
        &self,
        phone: u32,
        phase: Phase,
        x: f32,
        y: f32,
        pressure: Option<f32>,
        size: Option<f32>,
        finger: u8,
    ) -> Result<(), String>;
    fn key(&self, phone: u32, usage: u16, down: bool) -> Result<(), String>;
    fn scroll(&self, phone: u32, ticks: f32, horizontal: bool) -> Result<(), String>;
    fn wake(&self, phone: u32) -> Result<(), String>;
    fn enable(&self, phone: u32, kind: u32, on: bool) -> Result<(), String>;
    /// Занимает телефон под кадры: до `release` ферма присылает кадры (подписка с условиями).
    fn acquire(&self, phone: u32) -> Result<(), String>;
    fn release(&self, phone: u32);
    /// Последний полученный кадр, без ожидания.
    fn latest_frame(&self, phone: u32) -> Option<Frame>;
    /// Ждёт кадр: самый свежий, но не старше номера `after` (если задан), не дольше `timeout`.
    fn wait_frame(&self, phone: u32, after: Option<u64>, timeout: Duration) -> Option<Frame>;

    /// Записывает файл на телефон. `media` — сообщить галерее.
    fn file_put(&self, _phone: u32, _dest: &str, _data: &[u8], _media: bool) -> Result<(), String> {
        Err("передача файлов не поддерживается".into())
    }
    /// Читает файл с телефона целиком, не больше `max` байт.
    fn file_get(&self, _phone: u32, _src: &str, _max: usize) -> Result<Vec<u8>, String> {
        Err("передача файлов не поддерживается".into())
    }
    fn file_put_until(&self, phone: u32, dest: &str, data: &[u8], media: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        if cancelled() {
            return Err("передача отменена".into());
        }
        self.file_put(phone, dest, data, media)
    }
    fn file_get_until(&self, phone: u32, src: &str, max: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
        if cancelled() {
            return Err("передача отменена".into());
        }
        self.file_get(phone, src, max)
    }
    fn file_list(&self, _phone: u32, _path: &str) -> Result<Vec<String>, String> {
        Err("передача файлов не поддерживается".into())
    }
    fn file_delete(&self, _phone: u32, _path: &str) -> Result<(), String> {
        Err("передача файлов не поддерживается".into())
    }
    fn device_until(&self, phone: u32, msg: Value, cancelled: &dyn Fn() -> bool) -> Result<Value, String> {
        if cancelled() {
            return Err("операция отменена".into());
        }
        self.device(phone, msg)
    }
    /// Операция над телефоном (`DeviceInfo`, `AppInfo`, `InstallApk`, …): `msg` это команда протокола `pcdockd`
    /// без номера телефона, ответ это поле `data` результата.
    fn device(&self, _phone: u32, _msg: Value) -> Result<Value, String> {
        Err("команды над телефоном не поддерживаются".into())
    }
}

/// Приёмник данных и итога передачи файла: данные и событие `FileDone`/`FileFailed` могут прийти в любом порядке.
#[derive(Default)]
struct Route {
    expected: usize,
    uploaded: usize,
    data: Vec<u8>,
    done: Option<Result<(), String>>,
}

const MAX_PULL_BYTES: usize = 32 * 1024 * 1024;
const MAX_FILE_ROUTES: usize = 4;

#[derive(Default)]
struct Routes {
    map: Mutex<HashMap<u32, Route>>,
    changed: Condvar,
}

// ---------------------------------------------------------------------------------------------

struct FrameStore {
    frames: Mutex<HashMap<u32, Frame>>,
    changed: Condvar,
}

/// Реализация поверх клиента `pcdockd`.
pub struct FarmBackend {
    client: Client,
    phones: Arc<Mutex<HashMap<u32, PhoneInfo>>>,
    frames: Arc<FrameStore>,
    watches: Mutex<HashMap<u32, usize>>,
    /// Частота кадров, которую автоматизация просит у телефона.
    fps: f32,
    alive: Arc<AtomicBool>,
    routes: Arc<Routes>,
    setting_fences: Arc<Mutex<HashSet<String>>>,
}

fn info_from(v: &Value) -> Option<PhoneInfo> {
    let d = &v["display"];
    Some(PhoneInfo {
        id: v["phone"].as_u64()? as u32,
        state: v["state"].as_str().unwrap_or("").to_string(),
        transport: v["transport"].as_str().map(String::from),
        address: v["address"].as_str().map(String::from),
        serial: v["serial"].as_str().map(String::from),
        name: v["name"].as_str().map(String::from),
        screen: match (d["screen_w"].as_u64(), d["screen_h"].as_u64()) {
            (Some(w), Some(h)) => Some((w as u32, h as u32)),
            _ => None,
        },
        rotation: d["rotation"].as_u64().unwrap_or(0) as u32,
    })
}

impl FarmBackend {
    /// Подключается к `pcdockd` и начинает следить за телефонами. `fps` — частота кадров, которую просит автоматизация.
    pub fn new(client: Client, fps: f32) -> Result<Arc<Self>, String> {
        Self::with_setting_fences(client, fps, Arc::default())
    }

    fn with_setting_fences(
        client: Client,
        fps: f32,
        setting_fences: Arc<Mutex<HashSet<String>>>,
    ) -> Result<Arc<Self>, String> {
        let phones: Arc<Mutex<HashMap<u32, PhoneInfo>>> = Arc::new(Mutex::new(HashMap::new()));
        let frames = Arc::new(FrameStore { frames: Mutex::new(HashMap::new()), changed: Condvar::new() });
        let alive = Arc::new(AtomicBool::new(true));
        let routes = Arc::new(Routes::default());
        let me = Arc::new(Self {
            client: client.clone(),
            phones: phones.clone(),
            frames: frames.clone(),
            watches: Mutex::new(HashMap::new()),
            fps,
            alive: alive.clone(),
            routes: routes.clone(),
            setting_fences,
        });
        client.receive_in_order(move |message| match message {
            Received::Event(event) => Self::phone_event(&phones, &frames, &routes, event),
            Received::Binary(KIND_FILE, payload) if payload.len() >= 4 => {
                let id = u32::from_le_bytes([payload[0], payload[1], payload[2], payload[3]]);
                if let Some(route) = routes.map.lock().unwrap().get_mut(&id) {
                    let chunk = &payload[4..];
                    if chunk.len() > route.expected.saturating_sub(route.data.len()) {
                        route.done = Some(Err("получено больше заявленного размера".into()));
                    } else if !matches!(&route.done, Some(Err(_))) {
                        route.data.extend_from_slice(chunk);
                    }
                    routes.changed.notify_all();
                }
            }
            Received::Binary(KIND_VIDEO, payload) => {
                let Some(frame) = VideoFrame::parse(&payload) else { return };
                if !phones.lock().unwrap().get(&frame.phone).is_some_and(|p| p.state == "ready") {
                    return;
                }
                let mut map = frames.frames.lock().unwrap();
                if map.get(&frame.phone).is_none_or(|old| old.seq <= frame.seq) {
                    let hash = frame_hash(&frame.jpeg);
                    map.insert(frame.phone, Frame {
                        seq: frame.seq, pts_us: frame.pts_us, jpeg: Arc::new(frame.jpeg), hash,
                    });
                    frames.changed.notify_all();
                }
            }
            Received::Closed => {
                alive.store(false, Ordering::SeqCst);
                frames.frames.lock().unwrap().clear();
                frames.changed.notify_all();
                routes.changed.notify_all();
            }
            Received::Binary(..) => {}
        });
        me.refresh()?;
        Ok(me)
    }

    fn phone_event(
        phones: &Mutex<HashMap<u32, PhoneInfo>>,
        frames: &FrameStore,
        routes: &Routes,
        event: Value,
    ) {
        let kind = event["ev"].as_str().unwrap_or("");
        if let Some(id) = event["transfer"].as_u64().and_then(|n| u32::try_from(n).ok()) {
            if kind == "FileProgress" {
                if let Some(route) = routes.map.lock().unwrap().get_mut(&id) {
                    if let Some(bytes) = event["bytes"].as_u64().and_then(|n| usize::try_from(n).ok()) {
                        route.uploaded = bytes;
                    }
                    routes.changed.notify_all();
                }
                return;
            }
            let result = match kind {
                "FileDone" => Some(Ok(())),
                "FileFailed" => Some(Err(event["detail"].as_str().unwrap_or("").to_string())),
                _ => None,
            };
            if let Some(result) = result {
                if let Some(route) = routes.map.lock().unwrap().get_mut(&id) {
                    if !matches!(&route.done, Some(Err(_))) {
                        route.done = Some(result);
                    }
                    routes.changed.notify_all();
                }
            }
            return;
        }
        let Some(id) = event["phone"].as_u64().and_then(|n| u32::try_from(n).ok()) else { return };
        let mut map = phones.lock().unwrap();
        let invalidate = match kind {
            "Appeared" => {
                let entry = map.entry(id).or_insert_with(|| PhoneInfo { id, ..Default::default() });
                let same_port = entry.serial.is_none() && event["serial"].is_string()
                    && entry.address.as_deref().is_some_and(|address| Some(address) == event["address"].as_str())
                    && entry.transport.as_deref() == event["transport"].as_str();
                if same_port {
                    entry.serial = event["serial"].as_str().map(String::from);
                    return;
                }
                entry.state = "connecting".into();
                entry.screen = None;
                entry.transport = event["transport"].as_str().map(String::from);
                entry.address = event["address"].as_str().map(String::from);
                entry.serial = event["serial"].as_str().map(String::from);
                true
            }
            "Connected" => {
                let entry = map.entry(id).or_insert_with(|| PhoneInfo { id, ..Default::default() });
                entry.name = event["name"].as_str().map(String::from);
                false
            }
            "State" => {
                let entry = map.entry(id).or_insert_with(|| PhoneInfo { id, ..Default::default() });
                entry.state = event["state"].as_str().unwrap_or("").to_string();
                entry.state != "ready"
            }
            "Lost" => {
                map.remove(&id);
                true
            }
            "LinkDown" | "Disconnected" => true,
            "Display" => {
                let entry = map.entry(id).or_insert_with(|| PhoneInfo { id, ..Default::default() });
                if let (Some(w), Some(h)) = (event["screen_w"].as_u64(), event["screen_h"].as_u64()) {
                    entry.screen = Some((w as u32, h as u32));
                }
                entry.rotation = event["rotation"].as_u64().unwrap_or(0) as u32;
                false
            }
            _ => false,
        };
        if invalidate {
            if matches!(kind, "Appeared" | "LinkDown" | "Disconnected") {
                if let Some(info) = map.get_mut(&id) {
                    info.screen = None;
                    info.rotation = 0;
                    info.name = None;
                }
            }
            frames.frames.lock().unwrap().remove(&id);
            frames.changed.notify_all();
        }
    }

    /// Жива ли связь с `pcdockd`.
    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.client.is_closed()
    }

    /// Перечитывает список телефонов со всеми подробностями.
    pub fn refresh(&self) -> Result<(), String> {
        let (phones, frames) = (self.phones.clone(), self.frames.clone());
        self.client.request_with_reply(json!({"op": "List"}), move |reply| {
            let Some(details) = reply["details"].as_array() else { return };
            let mut map = phones.lock().unwrap();
            *map = details.iter().filter_map(info_from).map(|info| (info.id, info)).collect();
            frames.frames.lock().unwrap().retain(|id, _| map.get(id).is_some_and(|p| p.state == "ready"));
        }).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Ждёт итога передачи `t`.
    fn wait_route(&self, t: u32, timeout: Duration, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        let end = Instant::now() + timeout;
        let mut map = self.routes.map.lock().unwrap();
        loop {
            if let Some(route) = map.get(&t) {
                if let Some(done) = &route.done {
                    if done.is_err() || route.data.len() == route.expected {
                        return done.clone();
                    }
                }
            }
            if cancelled() {
                return Err("передача отменена".into());
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err("передача файла не завершилась вовремя".into());
            }
            if !self.alive.load(Ordering::SeqCst) {
                return Err("связь с pcdockd потеряна".into());
            }
            map = self.routes.changed.wait_timeout(map, left.min(Duration::from_millis(200))).unwrap().0;
        }
    }

    fn wait_upload_progress(&self, id: u32, sent: usize, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        let end = Instant::now() + Duration::from_secs(35);
        let mut routes = self.routes.map.lock().unwrap();
        loop {
            let route = routes.get(&id).ok_or("передача закрыта")?;
            if let Some(Err(error)) = &route.done {
                return Err(error.clone());
            }
            if route.uploaded >= sent {
                return Ok(());
            }
            if cancelled() || !self.is_alive() || Instant::now() >= end {
                return Err("не получено подтверждение загрузки блока".into());
            }
            routes = self.routes.changed.wait_timeout(routes, Duration::from_millis(100)).unwrap().0;
        }
    }

    fn open_transfer(&self, request: Value, download_limit: Option<usize>, cancelled: &dyn Fn() -> bool) -> Result<u32, String> {
        let routes = self.routes.clone();
        let reply = self.client.request_with_reply_until(request, move |reply| {
            let Some(id) = reply["transfer"].as_u64().and_then(|n| u32::try_from(n).ok()) else { return };
            let expected = match download_limit {
                Some(limit) if reply["ev"] == "FileInfo" => reply["size"].as_u64()
                    .and_then(|n| usize::try_from(n).ok()).filter(|n| *n <= limit),
                None if reply["ev"] == "FileReady" => Some(0),
                _ => None,
            };
            if let Some(expected) = expected {
                let mut map = routes.map.lock().unwrap();
                if map.len() < MAX_FILE_ROUTES {
                    map.entry(id).or_insert_with(|| Route { expected, ..Route::default() });
                }
            }
        }, cancelled, &|request| {
            let _ = self.client.send(json!({"op": "FileCancelRequest", "request": request}));
        }).map_err(|e| if cancelled() { "передача отменена".into() } else { e.to_string() })?;
        let id = reply["transfer"].as_u64().and_then(|n| u32::try_from(n).ok()).ok_or("нет номера передачи")?;
        if !self.routes.map.lock().unwrap().contains_key(&id) {
            let _ = self.client.send(json!({"op": "FileCancel", "transfer": id}));
            return Err("размер файла или количество передач превышает лимит".into());
        }
        Ok(id)
    }

    fn settle_upload(&self, transfer: u32, reason: String) -> Result<(), String> {
        let cancellation = self.client.request(json!({"op": "FileCancel", "transfer": transfer}));
        match cancellation {
            Ok(_) => Err(reason),
            Err(error) => match self.wait_route(transfer, Duration::from_secs(45), &|| false) {
                Ok(()) => Ok(()),
                Err(detail) => {
                    let routes = self.routes.map.lock().unwrap();
                    match routes.get(&transfer).and_then(|route| route.done.as_ref()) {
                        Some(result) => result.clone(),
                        None => Err(format!("результат загрузки не подтверждён ({error}): {detail}")),
                    }
                }
            },
        }
    }

    fn close_transfer(&self, id: u32, cancelled: bool) -> Vec<u8> {
        let route = self.routes.map.lock().unwrap().remove(&id);
        if cancelled {
            let _ = self.client.send(json!({"op": "FileCancel", "transfer": id}));
        }
        route.map(|route| route.data).unwrap_or_default()
    }

    fn op(&self, msg: Value) -> Result<(), String> {
        self.client.request(msg).map(|_| ()).map_err(|e| e.to_string())
    }
}

impl Backend for FarmBackend {
    fn is_available(&self) -> bool {
        self.is_alive()
    }

    fn phones(&self) -> Vec<PhoneInfo> {
        let mut v: Vec<PhoneInfo> = self.phones.lock().unwrap().values().cloned().collect();
        v.sort_by_key(|p| p.id);
        v
    }

    fn touch(
        &self,
        phone: u32,
        phase: Phase,
        x: f32,
        y: f32,
        pressure: Option<f32>,
        size: Option<f32>,
        finger: u8,
    ) -> Result<(), String> {
        self.op(json!({"op": "TouchEx", "phone": phone, "cid": finger, "phase": phase, "x": x, "y": y,
                       "width": size, "height": size, "pressure": pressure}))
    }

    fn key(&self, phone: u32, usage: u16, down: bool) -> Result<(), String> {
        self.op(json!({"op": "Key", "phone": phone, "usage": usage, "down": down}))
    }

    fn scroll(&self, phone: u32, ticks: f32, horizontal: bool) -> Result<(), String> {
        self.op(json!({"op": if horizontal { "ScrollH" } else { "Scroll" }, "phone": phone, "ticks": ticks}))
    }

    fn wake(&self, phone: u32) -> Result<(), String> {
        self.op(json!({"op": "Wake", "phone": phone}))
    }

    fn enable(&self, phone: u32, kind: u32, on: bool) -> Result<(), String> {
        self.op(json!({"op": "DeviceEnable", "phone": phone, "kind": kind, "on": on}))
    }

    fn acquire(&self, phone: u32) -> Result<(), String> {
        let mut w = self.watches.lock().unwrap();
        let n = w.entry(phone).or_insert(0);
        if *n == 0 {
            // Подписка с умеренной частотой: автоматизация не требует плавного видео и не заставляет телефон его давать.
            self.op(json!({"op": "Watch", "phone": phone, "fps": self.fps}))?;
        }
        *n += 1;
        Ok(())
    }

    fn release(&self, phone: u32) {
        let mut w = self.watches.lock().unwrap();
        if let Some(n) = w.get_mut(&phone) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                w.remove(&phone);
                let _ = self.op(json!({"op": "Unwatch", "phone": phone}));
                self.frames.frames.lock().unwrap().remove(&phone);
            }
        }
    }

    fn latest_frame(&self, phone: u32) -> Option<Frame> {
        self.frames.frames.lock().unwrap().get(&phone).cloned()
    }

    fn file_put(&self, phone: u32, dest: &str, data: &[u8], media: bool) -> Result<(), String> {
        self.file_put_until(phone, dest, data, media, &|| false)
    }

    fn file_put_until(&self, phone: u32, dest: &str, data: &[u8], media: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        if cancelled() {
            return Err("передача отменена".into());
        }
        // Пустой файл может начать публиковаться сразу после FileReady.
        let cancel_before_ready = || !data.is_empty() && cancelled();
        let transfer = self.open_transfer(
            json!({"op": "FilePut", "phone": phone, "dest": dest, "size": data.len(), "media": media, "paced": true}),
            None,
            &cancel_before_ready,
        ).map_err(|error| {
            if data.is_empty() { format!("не удалось подтвердить итог загрузки: {error}") } else { error }
        })?;
        let result = (|| {
            let mut sent = 0;
            for (index, part) in data.chunks(60_000).enumerate() {
                if cancelled() {
                    return Err("передача отменена".into());
                }
                let mut packet = transfer.to_le_bytes().to_vec();
                packet.extend_from_slice(part);
                self.client.send_binary(KIND_FILE, &packet).map_err(|e| e.to_string())?;
                sent += part.len();
                if (index + 1) % 8 == 0 && sent < data.len() {
                    self.wait_upload_progress(transfer, sent, cancelled)?;
                }
            }
            self.wait_route(transfer, Duration::from_secs(120), cancelled)
        })();
        let result = match result {
            Ok(()) => Ok(()),
            Err(reason) => {
                let terminal = self.routes.map.lock().unwrap().get(&transfer).and_then(|route| route.done.clone());
                match terminal {
                    Some(outcome) => outcome,
                    None => self.settle_upload(transfer, reason),
                }
            }
        };
        self.close_transfer(transfer, false);
        result
    }

    fn file_get(&self, phone: u32, src: &str, max: usize) -> Result<Vec<u8>, String> {
        self.file_get_until(phone, src, max, &|| false)
    }

    fn file_get_until(&self, phone: u32, src: &str, max: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
        let transfer = self.open_transfer(
            json!({"op": "FileGet", "phone": phone, "src": src}),
            Some(max.min(MAX_PULL_BYTES)),
            cancelled,
        )?;
        let result = self.wait_route(transfer, Duration::from_secs(120), cancelled);
        let data = self.close_transfer(transfer, result.is_err());
        result?;
        Ok(data)
    }

    fn file_list(&self, phone: u32, path: &str) -> Result<Vec<String>, String> {
        let r = self
            .client
            .request(json!({"op": "FileList", "phone": phone, "path": path}))
            .map_err(|e| e.to_string())?;
        Ok(r["names"].as_array().into_iter().flatten().filter_map(|n| n.as_str().map(String::from)).collect())
    }

    fn file_delete(&self, phone: u32, path: &str) -> Result<(), String> {
        self.op(json!({"op": "FileDelete", "phone": phone, "path": path}))
    }

    fn device(&self, phone: u32, msg: Value) -> Result<Value, String> {
        self.device_until(phone, msg, &|| false)
    }

    fn device_until(&self, phone: u32, mut msg: Value, cancelled: &dyn Fn() -> bool) -> Result<Value, String> {
        let setting_write = matches!(msg["op"].as_str(), Some("RestoreRunSetting" | "SetWifi" | "StayAwake"
            | "SetMobileData" | "SetMobileDataScoped" | "SetAirplaneMode"));
        let serial = if setting_write { self.phone(phone).and_then(|info| info.serial) } else { None };
        msg["phone"] = json!(phone);
        let bounded_read = msg["pcdock_timeout_ms"].is_u64() && matches!(msg["op"].as_str(),
            Some("NetworkInfo" | "MobileNetworkInfo" | "PublicIp" | "WaitFor"));
        let cancellation = std::cell::RefCell::new(None);
        let result = self.client.request_until(msg, cancelled, &|request| {
            if bounded_read {
                let client = self.client.clone();
                let _ = thread::Builder::new().name("cancel-device-read".into()).spawn(move || {
                    let _ = client.send(json!({"op":"CancelDeviceRequest","request":request}));
                });
                return;
            }
            let reply = self.client.request_timeout(json!({"op": "CancelDeviceRequest", "request": request}), Duration::from_secs(2));
            *cancellation.borrow_mut() = Some(match reply {
                Ok(reply) if reply["cancelled"] == true => "команда снята с очереди",
                _ => "команда могла начаться, её результат не подтверждён",
            });
        });
        match result {
            Ok(reply) => Ok(reply.get("data").cloned().unwrap_or(Value::Null)),
            Err(error) => {
                if matches!(&error, ClientError::Timeout | ClientError::Io(_) | ClientError::Closed) {
                    if let Some(serial) = serial {
                        self.setting_fences.lock().unwrap().insert(serial);
                    }
                }
                match cancellation.into_inner() {
                    Some(detail) => Err(format!("{error}: {detail}")),
                    None => Err(error.to_string()),
                }
            }
        }
    }

    fn prepare_run(&self, phone: u32, serial: Option<&str>) -> Result<(), String> {
        let Some(serial) = serial else { return Ok(()) };
        if self.setting_fences.lock().unwrap().contains(serial) {
            if self.phone(phone).and_then(|info| info.serial).as_deref() != Some(serial) {
                return Err(format!("исходный телефон {serial} недоступен"));
            }
            self.device(phone, json!({"op": "SyncRunSettings"}))
                .map_err(|error| format!("предыдущие операции настроек {serial} не подтверждены: {error}"))?;
            self.setting_fences.lock().unwrap().remove(serial);
        }
        Ok(())
    }

    fn wait_frame(&self, phone: u32, after: Option<u64>, timeout: Duration) -> Option<Frame> {
        let deadline = Instant::now() + timeout;
        let mut map = self.frames.frames.lock().unwrap();
        loop {
            if let Some(f) = map.get(&phone) {
                if after.is_none_or(|a| f.seq > a) {
                    return Some(f.clone());
                }
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || !self.alive.load(Ordering::SeqCst) {
                return None;
            }
            map = self.frames.changed.wait_timeout(map, left.min(Duration::from_millis(200))).unwrap().0;
        }
    }
}

// ---------------------------------------------------------------------------------------------

/// Куда подключаться: `pcdockd` по TCP или по локальной трубе.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FarmTarget {
    Tcp(String),
    Local(String),
}

impl FarmTarget {
    /// `host:port`, `tcp://host:port`, `local:имя` или `pipe:имя`.
    pub fn parse(s: &str) -> Result<Self, String> {
        if let Some(a) = s.strip_prefix("tcp://") {
            return Ok(Self::Tcp(a.to_string()));
        }
        if let Some(n) = s.strip_prefix("local:").or_else(|| s.strip_prefix("pipe:")) {
            return if n.is_empty() {
                Err("пустое имя трубы".into())
            } else {
                Ok(Self::Local(n.to_string()))
            };
        }
        if s.contains(':') {
            return Ok(Self::Tcp(s.to_string()));
        }
        Err(format!("{s:?}: нужно host:port, tcp://host:port или local:имя"))
    }

    fn connect(&self, token: Option<&str>) -> Result<Client, String> {
        match self {
            Self::Tcp(a) => Client::connect_tcp(a, token),
            Self::Local(n) => Client::connect_local(n, token),
        }
        .map_err(|e| e.to_string())
    }
}

struct HeldWatch {
    refs: usize,
    serial: Option<String>,
    remote: Option<u32>,
}

type FarmConnection = (Arc<FarmBackend>, u64);

/// Связь с `pcdockd`, которая переподключается сама.
pub struct ReconnectBackend {
    inner: std::sync::RwLock<Option<FarmConnection>>,
    watches: Mutex<HashMap<u32, HeldWatch>>,
    setting_fences: Arc<Mutex<HashSet<String>>>,
}

impl ReconnectBackend {
    /// Запускает поток подключения и переподключения.
    pub fn start(target: FarmTarget, token: Option<String>, fps: f32) -> Arc<Self> {
        let me = Arc::new(Self {
            inner: std::sync::RwLock::new(None),
            watches: Mutex::new(HashMap::new()),
            setting_fences: Arc::default(),
        });
        let weak = Arc::downgrade(&me);
        thread::Builder::new()
            .name("autod-farm-link".into())
            .spawn(move || {
                let mut warned = false;
                let mut sequence_base = 0;
                loop {
                    let Some(me) = weak.upgrade() else { return };
                    if !me.is_connected() {
                        match target.connect(token.as_deref())
                            .and_then(|c| FarmBackend::with_setting_fences(c, fps, me.setting_fences.clone())) {
                            Ok(backend) => {
                                me.replace(backend, sequence_base);
                                sequence_base += 1u64 << 32;
                                log::info!("подключён к pcdockd ({target:?})");
                                warned = false;
                            }
                            Err(e) => {
                                if !warned {
                                    log::warn!("pcdockd недоступен ({e}); повторяю");
                                    warned = true;
                                }
                            }
                        }
                    } else if let Ok(backend) = me.get() {
                        let mut watches = me.watches.lock().unwrap();
                        if watches.values().any(|watch| watch.remote.is_none()) {
                            Self::restore(&backend, &mut watches);
                        }
                    }
                    drop(me);
                    thread::sleep(Duration::from_secs(2));
                }
            })
            .expect("не встал поток связи с pcdockd");
        me
    }

    fn replace(&self, backend: Arc<FarmBackend>, sequence_base: u64) {
        let mut watches = self.watches.lock().unwrap();
        for watch in watches.values_mut() {
            watch.remote = None;
        }
        Self::restore(&backend, &mut watches);
        *self.inner.write().unwrap() = Some((backend, sequence_base));
    }

    fn restore(backend: &FarmBackend, watches: &mut HashMap<u32, HeldWatch>) {
        let phones = backend.phones();
        for watch in watches.values_mut() {
            if watch.remote.is_some() {
                continue;
            }
            let phone = phones.iter().find(|phone| match &watch.serial {
                Some(serial) => phone.serial.as_ref() == Some(serial),
                None => false,
            });
            if let Some(phone) = phone {
                if backend.acquire(phone.id).is_ok() {
                    watch.remote = Some(phone.id);
                }
            }
        }
    }

    pub fn is_connected(&self) -> bool {
        self.get().is_ok()
    }

    fn connection(&self) -> Option<FarmConnection> {
        self.inner.read().unwrap().as_ref().filter(|(b, _)| b.is_alive()).cloned()
    }

    fn get(&self) -> Result<Arc<FarmBackend>, String> {
        self.connection().map(|(b, _)| b).ok_or_else(|| "нет связи с pcdockd".to_string())
    }

    fn frame_source(&self, phone: u32) -> Option<(Arc<FarmBackend>, u32, u64)> {
        let watches = self.watches.lock().unwrap();
        let (backend, base) = self.connection()?;
        let id = match watches.get(&phone) {
            Some(watch) => watch.remote?,
            None => phone,
        };
        Some((backend, id, base))
    }
}

impl Backend for ReconnectBackend {
    fn pin_for_run(&self) -> Result<Option<Arc<dyn Backend>>, String> {
        Ok(Some(self.get()?))
    }

    fn prepare_run(&self, phone: u32, serial: Option<&str>) -> Result<(), String> {
        self.get()?.prepare_run(phone, serial)
    }

    fn phones(&self) -> Vec<PhoneInfo> {
        self.get().map(|b| b.phones()).unwrap_or_default()
    }
    fn touch(
        &self,
        phone: u32,
        phase: Phase,
        x: f32,
        y: f32,
        pressure: Option<f32>,
        size: Option<f32>,
        finger: u8,
    ) -> Result<(), String> {
        self.get()?.touch(phone, phase, x, y, pressure, size, finger)
    }
    fn key(&self, phone: u32, usage: u16, down: bool) -> Result<(), String> {
        self.get()?.key(phone, usage, down)
    }
    fn scroll(&self, phone: u32, ticks: f32, horizontal: bool) -> Result<(), String> {
        self.get()?.scroll(phone, ticks, horizontal)
    }
    fn wake(&self, phone: u32) -> Result<(), String> {
        self.get()?.wake(phone)
    }
    fn enable(&self, phone: u32, kind: u32, on: bool) -> Result<(), String> {
        self.get()?.enable(phone, kind, on)
    }
    fn acquire(&self, phone: u32) -> Result<(), String> {
        let mut watches = self.watches.lock().unwrap();
        let backend = self.get()?;
        if let Some(watch) = watches.get_mut(&phone) {
            let current = backend.phone(phone).ok_or_else(|| format!("нет телефона {phone}"))?;
            if watch.remote != Some(phone) || watch.serial != current.serial {
                return Err(format!("номер {phone} занят подпиской предыдущего подключения"));
            }
            watch.refs += 1;
            return Ok(());
        }
        backend.acquire(phone)?;
        let serial = backend.phone(phone).and_then(|info| info.serial);
        watches.insert(phone, HeldWatch { refs: 1, serial, remote: Some(phone) });
        Ok(())
    }
    fn release(&self, phone: u32) {
        let mut watches = self.watches.lock().unwrap();
        let Some(watch) = watches.get_mut(&phone) else { return };
        watch.refs -= 1;
        if watch.refs == 0 {
            let remote = watch.remote;
            watches.remove(&phone);
            if let (Ok(backend), Some(remote)) = (self.get(), remote) {
                backend.release(remote);
            }
        }
    }
    fn latest_frame(&self, phone: u32) -> Option<Frame> {
        let (backend, id, base) = self.frame_source(phone)?;
        let mut frame = backend.latest_frame(id)?;
        frame.seq += base;
        Some(frame)
    }
    fn wait_frame(&self, phone: u32, after: Option<u64>, timeout: Duration) -> Option<Frame> {
        let started = Instant::now();
        loop {
            let remaining = timeout.saturating_sub(started.elapsed());
            if let Some((backend, id, base)) = self.frame_source(phone) {
                let remote_after = after.and_then(|seq| seq.checked_sub(base));
                if let Some(mut frame) =
                    backend.wait_frame(id, remote_after, remaining.min(Duration::from_millis(200)))
                {
                    frame.seq += base;
                    return Some(frame);
                }
            } else if !remaining.is_zero() {
                thread::sleep(remaining.min(Duration::from_millis(25)));
            }
            if remaining.is_zero() {
                return None;
            }
        }
    }
    fn file_put(&self, phone: u32, dest: &str, data: &[u8], media: bool) -> Result<(), String> {
        self.get()?.file_put(phone, dest, data, media)
    }
    fn file_get(&self, phone: u32, src: &str, max: usize) -> Result<Vec<u8>, String> {
        self.get()?.file_get(phone, src, max)
    }
    fn file_put_until(&self, phone: u32, dest: &str, data: &[u8], media: bool, cancelled: &dyn Fn() -> bool) -> Result<(), String> {
        self.get()?.file_put_until(phone, dest, data, media, cancelled)
    }
    fn file_get_until(&self, phone: u32, src: &str, max: usize, cancelled: &dyn Fn() -> bool) -> Result<Vec<u8>, String> {
        self.get()?.file_get_until(phone, src, max, cancelled)
    }
    fn file_list(&self, phone: u32, path: &str) -> Result<Vec<String>, String> {
        self.get()?.file_list(phone, path)
    }
    fn file_delete(&self, phone: u32, path: &str) -> Result<(), String> {
        self.get()?.file_delete(phone, path)
    }
    fn device(&self, phone: u32, msg: Value) -> Result<Value, String> {
        self.get()?.device(phone, msg)
    }
    fn device_until(&self, phone: u32, msg: Value, cancelled: &dyn Fn() -> bool) -> Result<Value, String> {
        self.get()?.device_until(phone, msg, cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pcdock_net::{Handler, Hub};

    struct TestFarm(u32);

    impl Handler<()> for TestFarm {
        fn client_data(&self) {}

        fn hello(&self) -> Value {
            json!({"ev": "Hello", "protocol": 1})
        }

        fn on_json(&self, hub: &Hub<()>, client: u64, id: Option<u64>, msg: Value) {
            if msg["op"] == "List" {
                hub.reply(client, id, json!({"ev": "Phones", "details": [{"phone": self.0, "serial": "PHONE", "state": "ready"}]}));
            } else {
                hub.reply(client, id, json!({"ev": "Watched", "phone": self.0}));
            }
        }
    }

    fn backend(id: u32) -> (Hub<()>, Arc<FarmBackend>) {
        let hub = Hub::new(TestFarm(id), None);
        let addr = hub.run_tcp("127.0.0.1:0").unwrap();
        let backend = FarmBackend::new(Client::connect_tcp(&addr.to_string(), None).unwrap(), 5.0).unwrap();
        (hub, backend)
    }

    #[test]
    fn run_keeps_the_connection_that_assigned_its_phone_numbers() {
        let link = ReconnectBackend {
            inner: std::sync::RwLock::new(None),
            watches: Mutex::default(),
            setting_fences: Arc::default(),
        };
        let (_first, initial) = backend(1);
        link.replace(initial, 0);
        let run = link.pin_for_run().unwrap().unwrap();

        let (_next, next) = backend(42);
        link.replace(next, 1u64 << 32);

        assert_eq!(run.phones()[0].id, 1);
        assert_eq!(link.phones()[0].id, 42);
    }

    #[test]
    fn reconnect_restores_watches_by_serial_and_keeps_frame_sequence_increasing() {
        let link = ReconnectBackend {
            inner: std::sync::RwLock::new(None),
            watches: Mutex::default(),
            setting_fences: Arc::default(),
        };
        let (_first, first) = backend(1);
        link.replace(first, 0);
        link.acquire(1).unwrap();
        link.acquire(1).unwrap();
        let (_next, next) = backend(42);
        link.replace(next.clone(), 1u64 << 32);
        assert_eq!(next.watches.lock().unwrap().get(&42), Some(&1));
        next.frames
            .frames
            .lock()
            .unwrap()
            .insert(42, Frame { seq: 1, pts_us: 0, jpeg: Arc::new(vec![1]), hash: 0 });
        assert_eq!(link.wait_frame(1, Some(200), Duration::ZERO).unwrap().seq, (1u64 << 32) + 1);
        link.release(1);
        assert!(next.watches.lock().unwrap().contains_key(&42));
        link.release(1);
        assert!(!next.watches.lock().unwrap().contains_key(&42));
    }
}
