//! Движок сценариев: Lua 5.4 в песочнице, сценарий как набор тестов с проверками, логами и шагами.
//!
//! Песочница: доступны только `table`, `string`, `math`, `utf8`, `coroutine` и функции ниже; нет `io`, `os`,
//! `package`, `debug`, `load*`, `require`. Выполнение прерывается по запросу остановки и по сроку
//! (проверка идёт каждые 1000 инструкций и в каждом ожидании).
//!
//! Что видит сценарий:
//! - `test(name, fn)`, `before_each(fn)`, `after_each(fn)`: тесты; обычный сценарий выполняется на верхнем уровне;
//! - `assert(v, msg)`, `assert.eq/ne/truthy/falsy/near/contains/matches(...)`: проверка; провал прерывает тест;
//! - `expect.*`: те же проверки, но провал только отмечается, тест продолжается; `fail(msg)`: сразу провал;
//! - `step(text)`, `log.debug/info/warn/error(...)`, `sleep(sec)`, `now()`, `wait_until(fn, timeout, interval)`;
//! - `args`: параметры запуска; `phones()`, `phone(id)`: телефоны, выделенные прогону.
//!
//! Телефон (`phone`): `id`, `state()`, `info()`, `wait_ready(timeout)`, `tap(x, y, opts)`, `swipe(x1, y1, x2, y2, opts)`,
//! `touch(phase, x, y, opts)`, `key(name|usage, opts)`, `type(text)`, `scroll(ticks)`, `scroll_h(ticks)`, `wake()`,
//! `enable(kind, on)`, `frame(opts)`, `wait_frame(opts)`, `wait_change(timeout)`. Координаты: доли экрана 0..1.
//! Команды над телефоном (работают по ADB): `device_info()`, `stats()`, `app_info(pkg|{pkgs})`, `installed(pkg)`, `force_stop(pkg)`,
//! `clear_data(pkg)`, `uninstall(pkg, opts)`, `install_apk(path, opts)`, `logcat(opts)`, `mobile_data(on)`, `stay_awake(on)`,
//! `screen()`, `button(name)`, `system_dialog("allow"|"deny")`, `exit_info(pkg)`, `package_verifier(on)`, `get_clipboard()`,
//! `set_clipboard(текст)`, `public_ip()`.
//! Экран: `launch(пакет, {activity})`, `apps({all})`, `foreground()`, `ui()`, `find(цель)`, `find_one(цель)`, `wait_for(цель, сек)`,
//! `wait_gone(цель, сек)`, `tap_on(цель, {timeout})`, `type_text(текст)`, `type_into(цель, текст)`, `focused()`, `element_at(x, y)`,
//! `network()`, `airplane(on)`, `ui_tiles()` (готовый список элементов для показа), `human(on)` (касания «как человек» на весь прогон). Цель: строка (`"Текст"`, `"~часть"`, `"id:имя"`, `"desc:подпись"`, варианты через `|`) или таблица-селектор.
//! Кадр (`frame`): `seq`, `pts`, `bytes`, `width`, `height`, `save(name)`.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mlua::{
    Function, HookTriggers, Lua, LuaOptions, MultiValue, RegistryKey, StdLib, Table, UserData,
    UserDataFields, UserDataMethods, Value, VmState,
};
use pcdock_core::vision::{Fingerprint, Region};
use serde_json::{json, Value as Json};

use crate::backend::{Backend, Frame, PhoneInfo};
use crate::events::Sink;
use crate::jpeg::jpeg_size;

/// Действие в конце прогона (до `run_end`).
pub type Finalizer = Arc<dyn Fn(&Arc<dyn Sink>) + Send + Sync>;
pub(crate) type RestoreSetting = Arc<dyn Fn(u32, Json) -> Result<(), String> + Send + Sync>;
pub(crate) type JournalSetting = Arc<dyn Fn(u32, &Json) -> Result<(), String> + Send + Sync>;
pub const DEFAULT_LUA_MEMORY_LIMIT: usize = 256 * 1024 * 1024;

/// Параметры прогона.
pub struct RunConfig {
    /// Телефоны, выделенные прогону.
    pub phones: Vec<u32>,
    /// Параметры запуска (доступны сценарию как `args`).
    pub args: Json,
    /// Выполнить только эти тесты (по именам); `None` — все.
    pub only: Option<Vec<String>>,
    /// Срок на весь прогон.
    pub timeout: Option<Duration>,
    /// Лимит памяти аллокатора Lua для одного прогона, в байтах.
    pub lua_memory_limit: usize,
    /// Куда складывать вложения (кадры); `None` — не сохранять.
    pub artifacts: Option<PathBuf>,
    /// Адрес проверки IP для `public_ip()` и `wait_online`.
    pub check_url: Option<String>,
    /// Вызывается после тестов, до события `run_end` (запись экрана, журналы телефона).
    pub finalizer: Option<Finalizer>,
}

/// Итог одного теста.
#[derive(Clone, Debug, PartialEq)]
pub struct TestResult {
    pub name: String,
    /// `passed`, `failed` (проверка не прошла), `error` (ошибка в сценарии), `stopped`.
    pub status: String,
    pub duration_ms: u64,
    pub asserts_passed: u32,
    pub asserts_failed: u32,
    pub error: Option<String>,
}

/// Итог прогона.
#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    /// `ok`, `passed`, `failed`, `error`, `stopped`.
    pub status: String,
    pub tests: Vec<TestResult>,
    pub top_level: Option<TestResult>,
    pub error: Option<String>,
    pub duration_ms: u64,
}

impl Report {
    pub fn to_json(&self) -> Json {
        let all: Vec<_> = self.top_level.iter().chain(self.tests.iter()).collect();
        let fields = |t: &TestResult| {
            json!({
                "name": t.name, "status": t.status, "duration_ms": t.duration_ms,
                "asserts_passed": t.asserts_passed, "asserts_failed": t.asserts_failed, "error": t.error,
            })
        };
        json!({
            "status": self.status,
            "duration_ms": self.duration_ms,
            "passed": all.iter().filter(|t| t.status == "passed").count(),
            "failed": all.iter().filter(|t| t.status == "failed").count(),
            "errors": all.iter().filter(|t| t.status == "error").count() + usize::from(self.error.is_some() && self.status == "error"),
            "asserts_passed": all.iter().map(|t| u64::from(t.asserts_passed)).sum::<u64>(),
            "asserts_failed": all.iter().map(|t| u64::from(t.asserts_failed)).sum::<u64>(),
            "tests": self.tests.iter().map(fields).collect::<Vec<_>>(),
            "top_level": self.top_level.as_ref().map(fields),
            "error": self.error,
        })
    }
}

#[derive(Default)]
struct HeldInput {
    fingers: BTreeMap<(u32, u8), (f32, f32)>,
    keys: BTreeSet<(u32, u16)>,
}

struct State {
    sink: Arc<dyn Sink>,
    backend: Arc<dyn Backend>,
    stop: Arc<AtomicBool>,
    phones: Vec<u32>,
    artifacts: Option<PathBuf>,
    started: Instant,
    deadline: Option<Instant>,
    current: Mutex<String>,
    passed: Mutex<u32>,
    failed: Mutex<u32>,
    /// Провал `assert`/`fail` в текущем тесте: тест считается проваленным, а не сломанным.
    fatal: AtomicBool,
    failure_shots: Mutex<u32>,
    artifact_budget: Mutex<(usize, usize)>,
    frame_budget: Mutex<FrameBudget>,
    frame_limit: usize,
    uncertain_device_operation: Mutex<Option<String>>,
    acquired: Mutex<Vec<u32>>,
    held_input: Mutex<HeldInput>,
    network_restore: Mutex<BTreeMap<(u32, String), Json>>,
    journal_setting: JournalSetting,
    restore_setting: RestoreSetting,
    /// Адрес проверки IP (`check_url` прогона): его берёт `public_ip()` и `wait_online`.
    check_url: Option<String>,
    /// Режим «как человек»: касания с разбросом точки, силы и времени (`p:human(true)`).
    human: AtomicBool,
}

impl State {
    fn emit(&self, kind: &str, fields: Json) {
        self.sink.emit(kind, fields);
    }

    fn check_alive(&self) -> mlua::Result<()> {
        if self.stop.load(Ordering::SeqCst) {
            return Err(mlua::Error::runtime("прогон остановлен"));
        }
        if self.deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(mlua::Error::runtime("вышло время прогона"));
        }
        if !self.backend.is_available() {
            return Err(mlua::Error::runtime("потеряно соединение прогона с pcdockd"));
        }
        Ok(())
    }

    fn claimed(&self, id: u32) -> mlua::Result<()> {
        if self.phones.contains(&id) {
            Ok(())
        } else {
            Err(mlua::Error::runtime(format!("телефон {id} не выделен для этого прогона")))
        }
    }

    /// Ожидание с проверкой остановки каждые 20 мс.
    fn sleep(&self, d: Duration) -> mlua::Result<()> {
        let end = Instant::now() + d;
        loop {
            self.check_alive()?;
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(20)));
        }
    }

    /// Результат проверки: событие `assert`, счётчики и, для `assert`, прерывание теста.
    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        mode: &str,
        op: &str,
        ok: bool,
        message: &str,
        expected: Option<String>,
        actual: Option<String>,
    ) -> mlua::Result<()> {
        if ok {
            *self.passed.lock().unwrap() += 1;
        } else {
            *self.failed.lock().unwrap() += 1;
        }
        self.emit(
            "assert",
            json!({"test": *self.current.lock().unwrap(), "mode": mode, "op": op, "ok": ok, "message": message,
                   "expected": expected, "actual": actual}),
        );
        if !ok {
            self.shoot_failure();
            if mode == "assert" {
                self.fatal.store(true, Ordering::SeqCst);
                return Err(mlua::Error::runtime(format!("проверка не прошла: {message}")));
            }
        }
        Ok(())
    }

    /// При провале сохраняет последние кадры телефонов прогона (не больше трёх раз на прогон).
    fn shoot_failure(&self) {
        self.capture_failure(&self.phones, "assert", false);
    }

    fn capture_failure(&self, phones: &[u32], reason: &str, request_frame: bool) {
        if self.artifacts.is_none() {
            return;
        }
        {
            let mut n = self.failure_shots.lock().unwrap();
            if *n >= 3 {
                return;
            }
            *n += 1;
        }
        let test = self.current.lock().unwrap().clone();
        for id in phones {
            let frame = self.backend.latest_frame(*id).or_else(|| {
                if request_frame && self.check_alive().is_ok() && self.acquire(*id).is_ok() {
                    self.backend.wait_frame(*id, None, Duration::from_secs(1))
                } else {
                    None
                }
            });
            if let Some(f) = frame {
                let name = format!("fail_{}_{}_{}.jpg", sanitize(&test), id, f.seq);
                if self.save_frame(&name, &f.jpeg).is_ok() {
                    self.emit(
                        "artifact",
                        json!({"name": name, "kind": "frame", "phone": id, "seq": f.seq, "reason": reason}),
                    );
                }
            }
        }
    }

    fn save_frame(&self, name: &str, data: &[u8]) -> mlua::Result<()> {
        const MAX_FRAME_WRITES: usize = 256;
        const MAX_FRAMES_BYTES: usize = 128 * 1024 * 1024;
        let dir = self.artifacts.as_ref().ok_or_else(|| mlua::Error::runtime("вложения выключены"))?;
        let mut usage = self.artifact_budget.lock().unwrap();
        if usage.0 >= MAX_FRAME_WRITES || data.len() > MAX_FRAMES_BYTES - usage.1 {
            return Err(mlua::Error::runtime("исчерпан лимит снимков прогона"));
        }
        std::fs::write(dir.join(name), data).map_err(|e| mlua::Error::runtime(format!("запись кадра: {e}")))?;
        usage.0 += 1;
        usage.1 += data.len();
        Ok(())
    }

    fn restore_network(&self, phone: u32, setting: &str) -> Result<(), String> {
        let key = (phone, setting.to_owned());
        let restore = self.network_restore.lock().unwrap().get(&key).cloned();
        if let Some(request) = restore {
            (self.restore_setting)(phone, request)?;
            self.network_restore.lock().unwrap().remove(&key);
        }
        Ok(())
    }

    fn release_input(&self, held: HeldInput, errors: &mut Vec<String>) {
        for ((phone, finger), (x, y)) in held.fingers {
            let release = || self.backend.touch(phone, 2, x, y, None, None, finger);
            if let Err(error) = try_cleanup(release) {
                errors.push(format!("не удалось отпустить касание телефона {phone}: {error}"));
            }
        }
        for (phone, usage) in held.keys {
            let release = || self.backend.key(phone, usage, false);
            if let Err(error) = try_cleanup(release) {
                errors.push(format!("не удалось отпустить клавишу телефона {phone}: {error}"));
            }
        }
    }

    fn acquire(&self, id: u32) -> mlua::Result<()> {
        let mut held = self.acquired.lock().unwrap();
        if !held.contains(&id) {
            self.backend.acquire(id).map_err(mlua::Error::runtime)?;
            held.push(id);
        }
        Ok(())
    }
}

pub(crate) fn try_cleanup(f: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err("аварийное завершение очистки".into()))
}

impl State {
    fn cleanup(&self) -> Vec<String> {
        let mut errors = Vec::new();
        let held = std::mem::take(&mut *self.held_input.lock().unwrap_or_else(|e| e.into_inner()));
        errors.extend(self.uncertain_device_operation.lock().unwrap().take());
        self.release_input(held, &mut errors);
        let network = std::mem::take(&mut *self.network_restore.lock().unwrap_or_else(|e| e.into_inner()));
        for ((phone, setting), request) in network {
            if let Err(error) = try_cleanup(|| (self.restore_setting)(phone, request)) {
                errors.push(format!("не удалось восстановить {setting} на телефоне {phone}: {error}"));
            }
        }
        let acquired = std::mem::take(&mut *self.acquired.lock().unwrap_or_else(|e| e.into_inner()));
        for id in acquired {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.backend.release(id)));
        }
        errors
    }
}

impl Drop for State {
    fn drop(&mut self) {
        for error in self.cleanup() {
            log::warn!("{error}");
        }
    }
}

fn sanitize(s: &str) -> String {
    s.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).take(40).collect()
}

// ---------------------------------------------------------------------------------------------
// Значения

fn show(v: &Value) -> String {
    show_value(v, 0)
}

fn show_value(v: &Value, depth: u8) -> String {
    match v {
        Value::Nil => "nil".into(),
        Value::Boolean(b) => b.to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => {
            let bytes = s.as_bytes();
            let text = String::from_utf8_lossy(&bytes[..bytes.len().min(512)]);
            if bytes.len() > 512 {
                format!("{text:?}…")
            } else {
                format!("{text:?}")
            }
        }
        Value::Table(t) if depth < 3 => {
            let mut parts = Vec::new();
            for (n, pair) in t.clone().pairs::<Value, Value>().flatten().enumerate() {
                if n >= 8 {
                    parts.push("…".to_string());
                    break;
                }
                parts.push(format!(
                    "{} = {}",
                    show_value(&pair.0, depth + 1),
                    show_value(&pair.1, depth + 1)
                ));
            }
            format!("{{{}}}", parts.join(", "))
        }
        Value::Table(_) => "{…}".into(),
        Value::UserData(_) => "<userdata>".into(),
        Value::Function(_) => "<function>".into(),
        _ => "<?>".into(),
    }
}

fn num(v: &Value) -> Option<f64> {
    match v {
        Value::Integer(i) => Some(*i as f64),
        Value::Number(n) => Some(*n),
        _ => None,
    }
}

fn equal(a: &Value, b: &Value, seen: &mut BTreeSet<(usize, usize)>, depth: usize) -> mlua::Result<bool> {
    Ok(match (a, b) {
        (Value::Integer(x), Value::Integer(y)) => x == y,
        (Value::Number(x), Value::Number(y)) => x == y,
        (Value::Integer(i), Value::Number(n)) | (Value::Number(n), Value::Integer(i)) => {
            n.fract() == 0.0 && *n < -(i64::MIN as f64) && *n >= i64::MIN as f64 && *n as i64 == *i
        }
        (Value::Nil, Value::Nil) => true,
        (Value::Boolean(x), Value::Boolean(y)) => x == y,
        (Value::String(x), Value::String(y)) => x.as_bytes() == y.as_bytes(),
        (Value::Table(x), Value::Table(y)) => {
            let pair = (x.to_pointer() as usize, y.to_pointer() as usize);
            if pair.0 == pair.1 || seen.contains(&pair) {
                return Ok(true);
            }
            if depth >= 128 || seen.len() >= 16_384 {
                return Err(mlua::Error::runtime("превышен предел сравнения таблиц"));
            }
            seen.insert(pair);
            let mut left = 0;
            for item in x.clone().pairs::<Value, Value>() {
                let (key, value) = item?;
                if !equal(&value, &y.raw_get::<Value>(key)?, seen, depth + 1)? {
                    return Ok(false);
                }
                left += 1;
            }
            let mut right = 0;
            for item in y.clone().pairs::<Value, Value>() {
                item?;
                right += 1;
            }
            left == right
        }
        _ => a == b,
    })
}

fn truthy(v: &Value) -> bool {
    !matches!(v, Value::Nil | Value::Boolean(false))
}

fn opt_f32(t: &Option<Table>, key: &str) -> Option<f32> {
    t.as_ref().and_then(|t| t.get::<Option<f64>>(key).ok().flatten()).map(|x| x as f32)
}

fn opt_str(t: &Option<Table>, key: &str) -> Option<String> {
    t.as_ref().and_then(|t| t.get::<Option<String>>(key).ok().flatten())
}

fn opt_bool(t: &Option<Table>, key: &str) -> bool {
    t.as_ref().and_then(|t| t.get::<Option<bool>>(key).ok().flatten()).unwrap_or(false)
}

fn duration(secs: f64) -> mlua::Result<Duration> {
    if !secs.is_finite() || !(0.0..=86400.0).contains(&secs) {
        return Err(mlua::Error::runtime("длительность должна быть от 0 до 86400 секунд"));
    }
    Ok(Duration::from_secs_f64(secs))
}

fn opt_secs(t: &Option<Table>, key: &str, default: f64) -> mlua::Result<Duration> {
    let secs = match t {
        Some(table) => table.get::<Option<f64>>(key)?.unwrap_or(default),
        None => default,
    };
    duration(secs)
}

// ---------------------------------------------------------------------------------------------
// Клавиши

/// Код USB HID по имени клавиши или числу.
fn key_usage(v: &Value) -> Option<u16> {
    if let Some(n) = num(v) {
        return (n.fract() == 0.0 && (0.0..=f64::from(u16::MAX)).contains(&n)).then_some(n as u16);
    }
    let Value::String(s) = v else { return None };
    usage_for(&s.to_string_lossy())
}

fn usage_for(name: &str) -> Option<u16> {
    let name = name.to_lowercase();
    let n = name.as_str();
    if n.len() == 1 {
        let c = n.as_bytes()[0];
        return match c {
            b'a'..=b'z' => Some(0x04 + u16::from(c - b'a')),
            b'1'..=b'9' => Some(0x1E + u16::from(c - b'1')),
            b'0' => Some(0x27),
            b' ' => Some(0x2C),
            b'-' => Some(0x2D),
            b'=' => Some(0x2E),
            b'.' => Some(0x37),
            b',' => Some(0x36),
            b'/' => Some(0x38),
            _ => None,
        };
    }
    Some(match n {
        "enter" | "return" => 0x28,
        "esc" | "escape" | "back" => 0x29,
        "backspace" => 0x2A,
        "tab" => 0x2B,
        "space" => 0x2C,
        "right" => 0x4F,
        "left" => 0x50,
        "down" => 0x51,
        "up" => 0x52,
        "home" => 0x4A,
        "end" => 0x4D,
        "pageup" => 0x4B,
        "pagedown" => 0x4E,
        "delete" => 0x4C,
        "ctrl" | "lctrl" => 0xE0,
        "shift" | "lshift" => 0xE1,
        "alt" | "lalt" => 0xE2,
        "gui" | "meta" | "win" => 0xE3,
        _ if n.starts_with('f') && n.len() <= 3 => {
            let k: u16 = n[1..].parse().ok()?;
            if (1..=12).contains(&k) {
                0x3A + k - 1
            } else {
                return None;
            }
        }
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Телефон и кадр

struct PhoneHandle {
    id: u32,
    st: Arc<State>,
}

struct FrameHandle {
    f: Frame,
    lua: mlua::WeakLua,
    phone: u32,
    st: Arc<State>,
}

#[derive(Default)]
struct FrameBudget {
    bytes: usize,
    holders: BTreeMap<usize, usize>,
}

impl FrameHandle {
    fn new(lua: &Lua, f: Frame, phone: &PhoneHandle) -> mlua::Result<Self> {
        let mut budget = phone.st.frame_budget.lock().unwrap();
        let key = Arc::as_ptr(&f.jpeg) as usize;
        if let Some(refs) = budget.holders.get_mut(&key) {
            *refs += 1;
        } else {
            let size = f.jpeg.capacity();
            let remaining = phone.st.frame_limit.saturating_sub(budget.bytes).saturating_sub(size);
            if remaining == 0 || lua.used_memory() >= remaining {
                return Err(mlua::Error::runtime("превышен лимит памяти кадров"));
            }
            lua.set_memory_limit(remaining)?;
            budget.bytes += size;
            budget.holders.insert(key, 1);
        }
        Ok(Self { f, lua: lua.weak(), phone: phone.id, st: phone.st.clone() })
    }
}

impl Drop for FrameHandle {
    fn drop(&mut self) {
        let mut budget = self.st.frame_budget.lock().unwrap();
        let key = Arc::as_ptr(&self.f.jpeg) as usize;
        if let Some(refs) = budget.holders.get_mut(&key) {
            *refs -= 1;
            if *refs == 0 {
                budget.holders.remove(&key);
                budget.bytes -= self.f.jpeg.capacity();
                if let Some(lua) = self.lua.try_upgrade() {
                    let _ = lua.set_memory_limit(self.st.frame_limit - budget.bytes);
                }
            }
        }
    }
}

const MAX_JSON_NODES: usize = 4096;
const MAX_JSON_STRINGS: usize = 256 * 1024;

fn json_limit() -> mlua::Error {
    mlua::Error::runtime("значение Lua превышает лимит JSON")
}

fn consume_json_budget(remaining: &mut usize, amount: usize) -> mlua::Result<()> {
    *remaining = remaining.checked_sub(amount).ok_or_else(json_limit)?;
    Ok(())
}

/// Таблица-последовательность становится массивом, остальные таблицы — объектами.
fn lua_to_json(v: &Value, depth: usize, nodes: &mut usize, strings: &mut usize) -> mlua::Result<Json> {
    consume_json_budget(nodes, 1)?;
    if depth > 16 {
        return Err(mlua::Error::runtime("таблица слишком глубокая"));
    }
    Ok(match v {
        Value::Nil => Json::Null,
        Value::Boolean(b) => json!(b),
        Value::Integer(i) => json!(i),
        Value::Number(n) => json!(n),
        Value::String(s) => {
            let value = s.to_str()?;
            consume_json_budget(strings, value.len())?;
            json!(&*value)
        }
        Value::Table(t) => {
            let len = t.raw_len();
            if len > 0 {
                if len > *nodes {
                    return Err(json_limit());
                }
                for entry in t.pairs::<Value, Value>() {
                    let (key, _) = entry?;
                    if !matches!(key, Value::Integer(i) if i > 0 && i as u64 <= len as u64) {
                        return Err(mlua::Error::runtime("смешанную таблицу нельзя передать как JSON-массив"));
                    }
                }
                Json::Array(
                    (1..=len)
                        .map(|i| lua_to_json(&t.raw_get::<Value>(i)?, depth + 1, nodes, strings))
                        .collect::<mlua::Result<_>>()?,
                )
            } else {
                let mut m = serde_json::Map::new();
                for pair in t.pairs::<mlua::String, Value>() {
                    let (key, val) = pair?;
                    let key = key.to_str()?;
                    consume_json_budget(strings, key.len())?;
                    m.insert(key.to_string(), lua_to_json(&val, depth + 1, nodes, strings)?);
                }
                Json::Object(m)
            }
        }
        _ => return Err(mlua::Error::runtime("значение нельзя передать телефону")),
    })
}

/// Цель поиска: строка (`Текст`, `~часть текста`, `id:имя`, `desc:подпись`, `desc~часть`, варианты через `|`) или готовый селектор.
fn target_json(v: &Value) -> mlua::Result<Json> {
    fn one(s: &str) -> Json {
        let s = s.trim();
        if let Some(v) = s.strip_prefix("id:") {
            json!({"id": v.trim()})
        } else if let Some(v) = s.strip_prefix("desc~") {
            json!({"desc_contains": v.trim()})
        } else if let Some(v) = s.strip_prefix("desc:") {
            json!({"desc": v.trim()})
        } else if let Some(v) = s.strip_prefix('~') {
            json!({"text_contains": v.trim()})
        } else {
            json!({"text": s})
        }
    }
    match v {
        Value::String(s) => {
            let s = s.to_str()?;
            if s.len() > MAX_JSON_STRINGS || s.bytes().filter(|&c| c == b'|').take(MAX_JSON_NODES).count() == MAX_JSON_NODES {
                return Err(json_limit());
            }
            if let Some(text) = s.strip_prefix("text:") {
                return Ok(json!({"text": text}));
            }
            let alts: Vec<Json> = s.split('|').filter(|a| !a.trim().is_empty()).map(one).collect();
            match alts.len() {
                0 => Err(mlua::Error::runtime("цель поиска пустая")),
                1 => Ok(alts.into_iter().next().unwrap()),
                _ => Ok(json!({ "any": alts })),
            }
        }
        Value::Table(t) => {
            let (mut nodes, mut strings) = (MAX_JSON_NODES, MAX_JSON_STRINGS);
            lua_to_json(&Value::Table(t.clone()), 0, &mut nodes, &mut strings)
        }
        _ => Err(mlua::Error::runtime("цель поиска: строка или таблица")),
    }
}

/// Ждёт появления или исчезновения элемента кусками по 2 с, чтобы остановка прогона срабатывала вовремя.
fn wait_target(t: &PhoneHandle, target: &Value, timeout: f64, gone: bool) -> mlua::Result<(bool, Json)> {
    let sel = target_json(target)?;
    let end = Instant::now() + duration(if timeout.is_finite() { timeout.min(600.0) } else { timeout })?;
    loop {
        let left = end.saturating_duration_since(Instant::now()).as_secs_f64();
        let r = device_json(
            t,
            json!({"op": "WaitFor", "selector": sel, "timeout": left.min(2.0), "gone": gone}),
        )?;
        if r["ok"].as_bool() == Some(true) {
            return Ok((true, r["elements"].clone()));
        }
        if left <= 2.0 {
            return Ok((false, r["elements"].clone()));
        }
    }
}

/// Операция над телефоном; ошибка телефона или демона становится ошибкой Lua.
fn device_json(t: &PhoneHandle, mut msg: Json) -> mlua::Result<Json> {
    t.st.check_alive()?;
    let now = Instant::now();
    let limit = msg["pcdock_timeout_ms"].as_u64().map(|ms| now + Duration::from_millis(ms.min(86_400_000)));
    let deadline = match (limit, t.st.deadline) {
        (Some(limit), Some(run)) => Some(limit.min(run)),
        (limit, run) => limit.or(run),
    };
    if let Some(end) = deadline {
        msg["pcdock_timeout_ms"] = json!(end.saturating_duration_since(now).as_millis() as u64);
    }
    let result = t.st.backend.device_until(t.id, msg, &|| {
        t.st.check_alive().is_err() || deadline.is_some_and(|end| Instant::now() >= end)
    });
    if let Err(detail) = &result {
        if detail.contains("результат не подтверждён") {
            *t.st.uncertain_device_operation.lock().unwrap() = Some(format!("телефон {}: {detail}", t.id));
        }
    }
    result.map_err(mlua::Error::runtime)
}

fn device_call(lua: &Lua, t: &PhoneHandle, msg: Json) -> mlua::Result<Value> {
    json_to_lua(lua, &device_json(t, msg)?)
}

fn info_table(lua: &Lua, i: &PhoneInfo) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    t.set("id", i.id)?;
    t.set("state", i.state.clone())?;
    t.set("transport", i.transport.clone())?;
    t.set("address", i.address.clone())?;
    t.set("serial", i.serial.clone())?;
    t.set("name", i.name.clone())?;
    if let Some((w, h)) = i.screen {
        t.set("width", w)?;
        t.set("height", h)?;
    }
    t.set("rotation", i.rotation)?;
    Ok(t)
}

impl UserData for FrameHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("seq", |_, t| Ok(t.f.seq));
        fields.add_field_method_get("pts", |_, t| Ok(t.f.pts_us as f64 / 1e6));
        fields.add_field_method_get("bytes", |_, t| Ok(t.f.jpeg.len()));
        fields.add_field_method_get("width", |_, t| Ok(jpeg_size(&t.f.jpeg).map(|s| s.0)));
        fields.add_field_method_get("height", |_, t| Ok(jpeg_size(&t.f.jpeg).map(|s| s.1)));
        fields.add_field_method_get("phone", |_, t| Ok(t.phone));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // Сохраняет кадр во вложения прогона; возвращает имя файла.
        methods.add_method("save", |_, t, name: Option<String>| {
            let base = sanitize(&name.unwrap_or_else(|| format!("frame_{}_{}", t.phone, t.f.seq)));
            let file = format!("{base}.jpg");
            t.st.save_frame(&file, &t.f.jpeg)?;
            t.st.emit(
                "artifact",
                json!({"name": file, "kind": "frame", "phone": t.phone, "seq": t.f.seq, "reason": "script"}),
            );
            Ok(file)
        });
    }
}

/// Случайное число 0..1 (xorshift, зерно из часов): криптостойкость не нужна.
fn rand01() -> f32 {
    use std::cell::Cell;
    thread_local!(static S: Cell<u64> = Cell::new(
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(1) | 1
    ));
    S.with(|s| {
        let mut x = s.get();
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        s.set(x);
        (x >> 40) as f32 / (1u64 << 24) as f32
    })
}

impl PhoneHandle {
    /// Касание (нажатие и отпускание в одной точке). В режиме «как человек» точка, сила, пятно и время удержания
    /// получают разброс, если не заданы в `o`.
    fn tap_at(&self, x: f32, y: f32, o: &Option<Table>) -> mlua::Result<()> {
        if !self.st.human.load(Ordering::SeqCst) {
            let hold = opt_secs(o, "hold", 0.05)?;
            self.touch(0, x, y, o)?;
            self.st.sleep(hold)?;
            return self.touch(2, x, y, o);
        }
        let j = opt_f32(o, "jitter").unwrap_or(0.01);
        let nx = (x + (rand01() * 2.0 - 1.0) * j).clamp(0.0, 1.0);
        let ny = (y + (rand01() * 2.0 - 1.0) * j).clamp(0.0, 1.0);
        let pressure = opt_f32(o, "pressure").unwrap_or(0.5 + rand01() * 0.3);
        let size = opt_f32(o, "size").unwrap_or(0.04 + rand01() * 0.03);
        let hold = opt_secs(o, "hold", 0.04 + rand01() as f64 * 0.08)?;
        self.send_touch(0, nx, ny, Some(pressure), Some(size), 0)?;
        self.st.sleep(hold)?;
        self.send_touch(2, nx, ny, Some(pressure), Some(size), 0)?;
        self.st.sleep(Duration::from_secs_f64(0.05 + rand01() as f64 * 0.15))
    }

    fn touch(&self, phase: u32, x: f32, y: f32, o: &Option<Table>) -> mlua::Result<()> {
        let finger = o.as_ref().and_then(|t| t.get::<Option<u8>>("finger").ok().flatten()).unwrap_or(0);
        self.send_touch(phase, x, y, opt_f32(o, "pressure"), opt_f32(o, "size"), finger)
    }

    fn send_touch(&self, phase: u32, x: f32, y: f32, pressure: Option<f32>, size: Option<f32>, finger: u8) -> mlua::Result<()> {
        self.st.check_alive()?;
        let key = (self.id, finger);
        {
            let mut held = self.st.held_input.lock().unwrap();
            if phase == 0 || held.fingers.contains_key(&key) {
                held.fingers.insert(key, (x, y));
            }
        }
        self.st.backend.touch(self.id, phase, x, y, pressure, size, finger).map_err(mlua::Error::runtime)?;
        if matches!(phase, 2 | 3) {
            self.st.held_input.lock().unwrap().fingers.remove(&key);
        }
        Ok(())
    }

    fn send_key(&self, usage: u16, down: bool) -> mlua::Result<()> {
        self.st.check_alive()?;
        let key = (self.id, usage);
        if down {
            self.st.held_input.lock().unwrap().keys.insert(key);
        }
        self.st.backend.key(self.id, usage, down).map_err(mlua::Error::runtime)?;
        if !down {
            self.st.held_input.lock().unwrap().keys.remove(&key);
        }
        Ok(())
    }
}

impl UserData for PhoneHandle {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("id", |_, t| Ok(t.id));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("state", |_, t, ()| {
            Ok(t.st.backend.phone(t.id).map(|p| p.state).unwrap_or_else(|| "lost".into()))
        });
        methods.add_method("info", |lua, t, ()| match t.st.backend.phone(t.id) {
            Some(i) => Ok(Some(info_table(lua, &i)?)),
            None => Ok(None),
        });
        // Ждёт состояния `ready`; возвращает true или false по сроку.
        methods.add_method("wait_ready", |_, t, timeout: Option<f64>| {
            let end = Instant::now() + duration(timeout.unwrap_or(30.0))?;
            loop {
                t.st.check_alive()?;
                if t.st.backend.phone(t.id).is_some_and(|p| p.state == "ready") {
                    return Ok(true);
                }
                if Instant::now() >= end {
                    return Ok(false);
                }
                t.st.sleep(Duration::from_millis(100))?;
            }
        });
        methods.add_method("tap", |_, t, (x, y, o): (f32, f32, Option<Table>)| t.tap_at(x, y, &o));
        methods.add_method("human", |_, t, on: bool| {
            t.st.human.store(on, Ordering::SeqCst);
            Ok(())
        });
        methods.add_method("touch", |_, t, (phase, x, y, o): (Value, f32, f32, Option<Table>)| {
            let phase = match &phase {
                Value::String(s) => match s.to_string_lossy().as_str() {
                    "down" => 0,
                    "move" => 1,
                    "up" => 2,
                    "cancel" => 3,
                    other => {
                        return Err(mlua::Error::runtime(format!(
                            "неизвестная фаза касания {other:?} (down, move, up, cancel)"
                        )))
                    }
                },
                other => num(other)
                    .filter(|n| n.fract() == 0.0 && (0.0..=3.0).contains(n))
                    .map(|n| n as u32)
                    .ok_or_else(|| mlua::Error::runtime("фаза касания: строка или число"))?,
            };
            t.touch(phase, x, y, &o)
        });
        methods.add_method("swipe", |_, t, (x1, y1, x2, y2, o): (f32, f32, f32, f32, Option<Table>)| {
            let total = opt_secs(&o, "duration", 0.3)?;
            let steps =
                o.as_ref().and_then(|t| t.get::<Option<u32>>("steps").ok().flatten()).unwrap_or(10).max(1);
            t.touch(0, x1, y1, &o)?;
            for i in 1..=steps {
                t.st.sleep(total / steps)?;
                let k = i as f32 / steps as f32;
                t.touch(1, x1 + (x2 - x1) * k, y1 + (y2 - y1) * k, &o)?;
            }
            t.touch(2, x2, y2, &o)
        });
        methods.add_method("key", |_, t, (k, o): (Value, Option<Table>)| {
            t.st.check_alive()?;
            let usage = key_usage(&k)
                .ok_or_else(|| mlua::Error::runtime(format!("неизвестная клавиша {}", show(&k))))?;
            let hold = opt_secs(&o, "hold", 0.03)?;
            t.send_key(usage, true)?;
            t.st.sleep(hold)?;
            t.send_key(usage, false)
        });
        // Набор текста из латиницы, цифр и пробела (заглавные через Shift).
        methods.add_method("type", |_, t, text: String| {
            for c in text.chars() {
                t.st.check_alive()?;
                let usage = usage_for(&c.to_ascii_lowercase().to_string())
                    .ok_or_else(|| mlua::Error::runtime(format!("символ {c:?} набрать нельзя")))?;
                let shift = c.is_ascii_uppercase();
                if shift {
                    t.send_key(0xE1, true)?;
                }
                t.send_key(usage, true)?;
                t.send_key(usage, false)?;
                if shift {
                    t.send_key(0xE1, false)?;
                }
            }
            Ok(())
        });
        methods.add_method("scroll", |_, t, ticks: f32| {
            t.st.check_alive()?;
            t.st.backend.scroll(t.id, ticks, false).map_err(mlua::Error::runtime)
        });
        methods.add_method("scroll_h", |_, t, ticks: f32| {
            t.st.check_alive()?;
            t.st.backend.scroll(t.id, ticks, true).map_err(mlua::Error::runtime)
        });
        methods.add_method("wake", |_, t, ()| {
            t.st.check_alive()?;
            t.st.backend.wake(t.id).map_err(mlua::Error::runtime)
        });
        methods.add_method("launch", |_, t, (pkg, o): (String, Option<Table>)| {
            device_json(t, json!({"op": "LaunchApp", "package": pkg, "activity": opt_str(&o, "activity")}))
                .map(|_| ())
        });
        methods.add_method("apps", |lua, t, o: Option<Table>| {
            let r = device_json(t, json!({"op": "ListApps", "all": opt_bool(&o, "all")}))?;
            json_to_lua(lua, &r["packages"])
        });
        methods.add_method("foreground", |lua, t, ()| device_call(lua, t, json!({"op": "ForegroundApp"})));
        methods.add_method("ui_tiles", |lua, t, ()| {
            let r = device_json(t, json!({"op": "UiElements"}))?;
            json_to_lua(lua, &r["elements"])
        });
        methods.add_method("ui", |lua, t, ()| {
            let r = device_json(t, json!({"op": "UiElements"}))?;
            json_to_lua(lua, &r["elements"])
        });
        methods.add_method("find", |lua, t, target: Value| {
            let r = device_json(t, json!({"op": "UiFind", "selector": target_json(&target)?}))?;
            json_to_lua(lua, &r["elements"])
        });
        methods.add_method("find_one", |lua, t, target: Value| {
            let r = device_json(t, json!({"op": "UiFind", "selector": target_json(&target)?}))?;
            json_to_lua(lua, &r["elements"][0])
        });
        methods.add_method("wait_for", |lua, t, (target, timeout): (Value, Option<f64>)| {
            let (ok, els) = wait_target(t, &target, timeout.unwrap_or(10.0), false)?;
            if ok {
                json_to_lua(lua, &els[0])
            } else {
                Ok(Value::Nil)
            }
        });
        methods.add_method("wait_gone", |_, t, (target, timeout): (Value, Option<f64>)| {
            wait_target(t, &target, timeout.unwrap_or(10.0), true).map(|(ok, _)| ok)
        });
        methods.add_method("tap_on", |lua, t, (target, o): (Value, Option<Table>)| {
            let timeout = opt_secs(&o, "timeout", 0.0)?.as_secs_f64();
            let (ok, els) = wait_target(t, &target, timeout, false)?;
            if !ok {
                return Ok(Value::Nil);
            }
            let (x, y) =
                (els[0]["x"].as_f64().unwrap_or(0.5) as f32, els[0]["y"].as_f64().unwrap_or(0.5) as f32);
            t.tap_at(x, y, &o)?;
            json_to_lua(lua, &els[0])
        });
        methods.add_method("type_text", |_, t, text: String| {
            device_json(t, json!({"op": "TypeText", "text": text})).map(|_| ())
        });
        methods.add_method("focused", |lua, t, ()| {
            let r = device_json(t, json!({"op": "UiFocused"}))?;
            json_to_lua(lua, &r["element"])
        });
        methods.add_method("element_at", |lua, t, (x, y): (f64, f64)| {
            let r = device_json(t, json!({"op": "UiAt", "x": x, "y": y}))?;
            json_to_lua(lua, &r["element"])
        });
        methods.add_method("network", |lua, t, timeout: Option<f64>| {
            let mut request = json!({"op": "NetworkInfo"});
            if let Some(secs) = timeout {
                request["pcdock_timeout_ms"] = json!(duration(secs)?.as_millis() as u64);
            }
            device_call(lua, t, request)
        });
        methods.add_method("mobile_network", |lua, t, timeout: Option<f64>| {
            let saved = t.st.network_restore.lock().unwrap().get(&(t.id, "mobile_data".into())).cloned();
            let subscription = saved.as_ref().and_then(|saved| saved["scope"].as_str())
                .and_then(|id| id.parse::<i32>().ok())
                .ok_or_else(|| mlua::Error::runtime("не известна исходная SIM-карта"))?;
            let timeout = duration(timeout.unwrap_or(60.0))?.min(Duration::from_secs(60));
            device_call(lua, t, json!({"op": "MobileNetworkInfo", "subscription": subscription,
                "url": t.st.check_url, "pcdock_timeout_ms": timeout.as_millis() as u64}))
        });
        methods.add_method("with_network_setting", |_, t, (setting, body): (String, Function)| {
            let key = (t.id, setting.clone());
            if t.st.network_restore.lock().unwrap().contains_key(&key) {
                return Err(mlua::Error::runtime("сетевая настройка уже меняется"));
            }
            let snapshot = device_json(t, json!({"op": "GetRunSetting", "setting": setting}))?;
            let enabled = snapshot["previous_enabled"].as_bool().ok_or_else(|| {
                mlua::Error::runtime("исходное состояние сети неизвестно")
            })?;
            let request = json!({"op": "RestoreRunSetting", "setting": setting,
                                 "previous": snapshot["previous_setting"], "enabled": enabled, "scope": snapshot["scope"]});
            (t.st.journal_setting)(t.id, &request).map_err(mlua::Error::runtime)?;
            t.st.network_restore.lock().unwrap().insert(key, request);
            let result = body.call::<mlua::MultiValue>(());
            let restored = t.st.restore_network(t.id, &setting).map_err(mlua::Error::runtime);
            result.and_then(|values| restored.map(|()| values))
        });
        methods.add_method("airplane", |_, t, on: bool| {
            device_json(t, json!({"op": "SetAirplaneMode", "on": on})).map(|_| ())
        });
        methods.add_method("device_info", |lua, t, ()| device_call(lua, t, json!({"op": "DeviceInfo"})));
        methods.add_method("stats", |lua, t, ()| device_call(lua, t, json!({"op": "DeviceStats"})));
        methods.add_method("app_info", |lua, t, pkgs: Value| {
            // Одно имя: таблица с полями приложения; список имён: список таблиц.
            let (list, single) = match pkgs {
                Value::String(s) => (vec![s.to_str()?.to_string()], true),
                Value::Table(tb) => {
                    (tb.sequence_values::<String>().collect::<mlua::Result<Vec<_>>>()?, false)
                }
                _ => return Err(mlua::Error::runtime("app_info: имя пакета или список имён")),
            };
            let r = device_json(t, json!({"op": "AppInfo", "packages": list}))?;
            let apps = r["apps"].clone();
            if single {
                json_to_lua(lua, &apps[0])
            } else {
                json_to_lua(lua, &apps)
            }
        });
        methods.add_method("installed", |_, t, pkg: String| {
            let r = device_json(t, json!({"op": "AppInfo", "packages": [pkg]}))?;
            Ok(r["apps"][0]["installed"].as_bool().unwrap_or(false))
        });
        methods.add_method("force_stop", |_, t, pkg: String| {
            device_json(t, json!({"op": "ForceStop", "package": pkg})).map(|_| ())
        });
        methods.add_method("clear_data", |_, t, pkg: String| {
            device_json(t, json!({"op": "ClearAppData", "package": pkg})).map(|_| ())
        });
        methods.add_method("uninstall", |_, t, (pkg, o): (String, Option<Table>)| {
            device_json(
                t,
                json!({"op": "UninstallApp", "package": pkg, "keep_data": opt_bool(&o, "keep_data")}),
            )
            .map(|_| ())
        });
        methods.add_method("install_apk", |_, t, (path, o): (String, Option<Table>)| {
            device_json(
                t,
                json!({"op": "InstallApk", "path": path, "allow_downgrade": opt_bool(&o, "allow_downgrade"),
                       "sha256": opt_str(&o, "sha256")}),
            )
            .map(|_| ())
        });
        methods.add_method("logcat", |_, t, o: Option<Table>| {
            let lines = o.as_ref().and_then(|t| t.get::<Option<u32>>("lines").ok().flatten());
            let r = device_json(
                t,
                json!({"op": "Logcat", "lines": lines, "package": opt_str(&o, "package"), "level": opt_str(&o, "level")}),
            )?;
            Ok(r["text"].as_str().unwrap_or("").to_string())
        });
        methods.add_method("mobile_data", |_, t, on: bool| {
            let saved = t.st.network_restore.lock().unwrap().get(&(t.id, "mobile_data".into())).cloned();
            let request = if let Some(saved) = saved {
                let subscription = saved["scope"].as_str().and_then(|id| id.parse::<i32>().ok())
                    .filter(|id| (0..i32::MAX).contains(id))
                    .ok_or_else(|| mlua::Error::runtime("демон не вернул идентификатор исходной SIM-карты"))?;
                json!({"op": "SetMobileDataScoped", "subscription": subscription, "on": on})
            } else {
                json!({"op": "SetMobileData", "on": on})
            };
            device_json(t, request).map(|_| ())
        });
        methods.add_method("stay_awake", |lua, t, on: bool| {
            device_call(lua, t, json!({"op": "StayAwake", "on": on}))
        });
        methods.add_method("system_dialog", |lua, t, action: Option<String>| {
            device_call(lua, t, json!({"op": "SystemDialog", "action": action}))
        });
        methods.add_method("exit_info", |_, t, pkg: String| {
            let r = device_json(t, json!({"op": "ExitInfo", "package": pkg}))?;
            Ok(r["text"].as_str().unwrap_or("").to_string())
        });
        methods.add_method("package_verifier", |_, t, on: bool| {
            device_json(t, json!({"op": "SetPackageVerifier", "on": on})).map(|_| ())
        });
        methods.add_method("get_clipboard", |_, t, ()| {
            let r = device_json(t, json!({"op": "GetClipboard"}))?;
            Ok(r["text"].as_str().unwrap_or("").to_string())
        });
        methods.add_method("set_clipboard", |_, t, text: String| {
            device_json(t, json!({"op": "SetClipboard", "text": text})).map(|_| ())
        });
        methods.add_method("companion_permissions", |lua, t, ()| {
            device_call(lua, t, json!({"op": "CompanionPermissions"}))
        });
        methods.add_method("companion_install", |lua, t, (path, o): (String, Option<Table>)| {
            device_call(
                lua,
                t,
                json!({"op": "CompanionInstall", "path": path, "sha256": opt_str(&o, "sha256")}),
            )
        });
        methods.add_method("companion_restart", |_, t, ()| {
            device_json(t, json!({"op": "CompanionRestart"})).map(|_| ())
        });
        // Команда прямо компаньону (`CompanionCall`, PROTOCOL.md §9): `p:companion{op = "PublicIp"}` → таблица ответа.
        // Работает по USB-аксессуару без ADB. Добавка pynelo.
        methods.add_method("companion", |lua, t, call: Table| {
            let (mut nodes, mut strings) = (MAX_JSON_NODES, MAX_JSON_STRINGS);
            let call = lua_to_json(&Value::Table(call), 0, &mut nodes, &mut strings)?;
            device_call(lua, t, json!({"op": "CompanionCall", "call": call}))
        });
        methods
            .add_method("wifi", |lua, t, on: bool| device_call(lua, t, json!({"op": "SetWifi", "on": on})));
        methods.add_method("public_ip", |_, t, (url, timeout): (Option<String>, Option<f64>)| {
            let url = url.or_else(|| t.st.check_url.clone());
            let mut request = json!({"op": "PublicIp", "url": url});
            if let Some(secs) = timeout {
                request["pcdock_timeout_ms"] = json!(duration(secs)?.as_millis() as u64);
            }
            let r = device_json(t, request)?;
            Ok(r["ip"].as_str().unwrap_or("").to_string())
        });
        methods.add_method("screen", |lua, t, ()| device_call(lua, t, json!({"op": "ScreenState"})));
        methods.add_method("button", |_, t, name: String| {
            device_json(t, json!({"op": "Button", "name": name})).map(|_| ())
        });
        methods.add_method("enable", |_, t, (kind, on): (String, bool)| {
            t.st.check_alive()?;
            let k = match kind.as_str() {
                "touch" => 0,
                "mouse" => 1,
                "keyboard" => 2,
                other => {
                    return Err(mlua::Error::runtime(format!(
                        "неизвестное устройство {other:?} (touch, mouse, keyboard)"
                    )))
                }
            };
            t.st.backend.enable(t.id, k, on).map_err(mlua::Error::runtime)
        });
        // Файлы на телефоне (нужен `pcdockd --files`): запись строки байт, чтение, список, удаление.
        methods.add_method("push", |lua, t, (dest, data, o): (String, mlua::String, Option<Table>)| {
            t.st.check_alive()?;
            let media = o.as_ref().and_then(|t| t.get::<Option<bool>>("media").ok().flatten()).unwrap_or(false);
            t.st.backend.file_put_until(t.id, &dest, &data.as_bytes(), media, &|| t.st.check_alive().is_err()).map_err(mlua::Error::runtime)?;
            t.st.emit("log", json!({"test": *t.st.current.lock().unwrap(), "level": "debug", "text": format!("файл записан: {dest} ({} байт)", data.as_bytes().len())}));
            let _ = lua;
            Ok(())
        });
        methods.add_method("pull", |lua, t, (src, max): (String, Option<usize>)| {
            t.st.check_alive()?;
            let data =
                t.st.backend
                    .file_get_until(t.id, &src, max.unwrap_or(16 * 1024 * 1024), &|| t.st.check_alive().is_err())
                    .map_err(mlua::Error::runtime)?;
            lua.create_string(&data)
        });
        methods.add_method("ls", |lua, t, path: String| {
            t.st.check_alive()?;
            let names = t.st.backend.file_list(t.id, &path).map_err(mlua::Error::runtime)?;
            let out = lua.create_table()?;
            for (i, n) in names.iter().enumerate() {
                out.set(i + 1, n.as_str())?;
            }
            Ok(out)
        });
        methods.add_method("rm", |_, t, path: String| {
            t.st.check_alive()?;
            t.st.backend.file_delete(t.id, &path).map_err(mlua::Error::runtime)
        });
        // Последний кадр экрана; `{fresh = true}` — дождаться нового, `{timeout = N}` — срок ожидания.
        methods.add_method("frame", |lua, t, o: Option<Table>| {
            t.st.acquire(t.id)?;
            let timeout = opt_secs(&o, "timeout", 5.0)?;
            let fresh =
                o.as_ref().and_then(|t| t.get::<Option<bool>>("fresh").ok().flatten()).unwrap_or(false);
            let after = if fresh { t.st.backend.latest_frame(t.id).map(|f| f.seq) } else { None };
            let end = Instant::now() + timeout;
            loop {
                t.st.check_alive()?;
                let slice = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(200));
                if let Some(f) = t.st.backend.wait_frame(t.id, after, slice) {
                    return FrameHandle::new(lua, f, t).map(Some);
                }
                if Instant::now() >= end {
                    return Ok(None);
                }
            }
        });
        // Ждёт, пока картинка не изменится относительно текущей; возвращает новый кадр или nil по сроку.
        methods.add_method("wait_change", |lua, t, (timeout, region): (Option<f64>, Option<Table>)| {
            let region = match region {
                Some(region) => Region::new(
                    region.get("x")?,
                    region.get("y")?,
                    region.get("width")?,
                    region.get("height")?,
                )
                .ok_or_else(|| {
                    mlua::Error::runtime("region: x, y, width, height должны задавать область в долях экрана")
                })?,
                None => Region::default(),
            };
            t.st.acquire(t.id)?;
            let timeout =
                Duration::try_from_secs_f64(timeout.unwrap_or(5.0)).map_err(mlua::Error::external)?;
            let end = Instant::now()
                .checked_add(timeout)
                .ok_or_else(|| mlua::Error::runtime("слишком большой таймаут"))?;
            let Some(first) = t.st.backend.wait_frame(t.id, None, timeout.min(Duration::from_secs(5))) else {
                return Ok(None);
            };
            let mut seq = first.seq;
            let fingerprint = Fingerprint::from_jpeg(&first.jpeg, region);
            loop {
                t.st.check_alive()?;
                let slice = end.saturating_duration_since(Instant::now()).min(Duration::from_millis(200));
                if let Some(f) = t.st.backend.wait_frame(t.id, Some(seq), slice) {
                    seq = f.seq;
                    if Fingerprint::from_jpeg(&f.jpeg, region).changed(&fingerprint) {
                        return FrameHandle::new(lua, f, t).map(Some);
                    }
                }
                if Instant::now() >= end {
                    return Ok(None);
                }
            }
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Запуск

struct Hooks {
    tests: Vec<(String, RegistryKey)>,
    before: Vec<RegistryKey>,
    after: Vec<RegistryKey>,
}

const MAX_TESTS: usize = 512;
const MAX_TEST_NAME_BYTES: usize = 256;
const MAX_HOOKS: usize = 64;

fn args_to_string(lua: &Lua, args: MultiValue) -> mlua::Result<String> {
    let tostring: Function = lua.globals().get("tostring")?;
    let mut text = String::new();
    for (i, a) in args.into_iter().enumerate() {
        let part = tostring.call::<mlua::String>(a)?;
        let bytes = part.as_bytes();
        if i != 0 {
            text.push(' ');
        }
        let remaining = (8_usize * 1024).saturating_sub(text.len());
        text.push_str(&String::from_utf8_lossy(&bytes[..bytes.len().min(remaining)]));
        if bytes.len() > remaining {
            text.push('…');
            break;
        }
    }
    Ok(text)
}

fn json_to_lua(lua: &Lua, v: &Json) -> mlua::Result<Value> {
    Ok(match v {
        Json::Null => Value::Nil,
        Json::Bool(b) => Value::Boolean(*b),
        Json::Number(n) => match n.as_i64() {
            Some(i) => Value::Integer(i),
            None => Value::Number(n.as_f64().unwrap_or(0.0)),
        },
        Json::String(s) => Value::String(lua.create_string(s)?),
        Json::Array(a) => {
            let t = lua.create_table()?;
            for (i, x) in a.iter().enumerate() {
                t.set(i + 1, json_to_lua(lua, x)?)?;
            }
            Value::Table(t)
        }
        Json::Object(o) => {
            let t = lua.create_table()?;
            for (k, x) in o {
                t.set(k.as_str(), json_to_lua(lua, x)?)?;
            }
            Value::Table(t)
        }
    })
}

/// Таблица проверок `assert` или `expect`.
fn checks(lua: &Lua, st: &Arc<State>, mode: &'static str) -> mlua::Result<Table> {
    let t = lua.create_table()?;
    let msg = |m: Option<String>, d: String| m.unwrap_or(d);

    let s = st.clone();
    t.set(
        "eq",
        lua.create_function(move |_, (a, b, m): (Value, Value, Option<String>)| {
            let ok = equal(&a, &b, &mut BTreeSet::new(), 0)?;
            s.record(
                mode,
                "eq",
                ok,
                &msg(m, format!("{} == {}", show(&a), show(&b))),
                Some(show(&b)),
                Some(show(&a)),
            )
        })?,
    )?;
    let s = st.clone();
    t.set(
        "ne",
        lua.create_function(move |_, (a, b, m): (Value, Value, Option<String>)| {
            let ok = !equal(&a, &b, &mut BTreeSet::new(), 0)?;
            s.record(
                mode,
                "ne",
                ok,
                &msg(m, format!("{} != {}", show(&a), show(&b))),
                Some(format!("не {}", show(&b))),
                Some(show(&a)),
            )
        })?,
    )?;
    let s = st.clone();
    t.set(
        "truthy",
        lua.create_function(move |_, (v, m): (Value, Option<String>)| {
            s.record(
                mode,
                "truthy",
                truthy(&v),
                &msg(m, format!("{} истинно", show(&v))),
                Some("истина".into()),
                Some(show(&v)),
            )
        })?,
    )?;
    let s = st.clone();
    t.set(
        "falsy",
        lua.create_function(move |_, (v, m): (Value, Option<String>)| {
            s.record(
                mode,
                "falsy",
                !truthy(&v),
                &msg(m, format!("{} ложно", show(&v))),
                Some("ложь".into()),
                Some(show(&v)),
            )
        })?,
    )?;
    let s = st.clone();
    t.set(
        "near",
        lua.create_function(move |_, (a, b, eps, m): (f64, f64, Option<f64>, Option<String>)| {
            let eps = eps.unwrap_or(1e-6);
            s.record(
                mode,
                "near",
                (a - b).abs() <= eps,
                &msg(m, format!("{a} ≈ {b} (±{eps})")),
                Some(format!("{b} ± {eps}")),
                Some(a.to_string()),
            )
        })?,
    )?;
    let s = st.clone();
    t.set(
        "contains",
        lua.create_function(move |_, (text, sub, m): (String, String, Option<String>)| {
            s.record(
                mode,
                "contains",
                text.contains(&sub),
                &msg(m, format!("{text:?} содержит {sub:?}")),
                Some(format!("содержит {sub:?}")),
                Some(format!("{text:?}")),
            )
        })?,
    )?;
    // Проверка по шаблону Lua (`string.find`).
    let s = st.clone();
    t.set(
        "matches",
        lua.create_function(move |lua, (text, pattern, m): (String, String, Option<String>)| {
            let find: Function = lua.globals().get::<Table>("string")?.get("find")?;
            let found: Value = find.call((text.clone(), pattern.clone()))?;
            s.record(
                mode,
                "matches",
                truthy(&found),
                &msg(m, format!("{text:?} подходит под {pattern:?}")),
                Some(format!("шаблон {pattern:?}")),
                Some(format!("{text:?}")),
            )
        })?,
    )?;
    Ok(t)
}

/// Выполняет сценарий. Блокирует поток до конца прогона.
pub fn run_script(
    source: &str,
    script_name: &str,
    cfg: &RunConfig,
    backend: Arc<dyn Backend>,
    sink: Arc<dyn Sink>,
    stop: Arc<AtomicBool>,
) -> Report {
    let pinned = backend.clone();
    let restore = Arc::new(move |phone, request| pinned.device(phone, request).map(|_| ()));
    let report = run_script_with_cleanup(source, script_name, cfg, backend, sink.clone(), stop, Ok(()), Arc::new(|_, _| Ok(())), restore, |_| {});
    sink.emit("run_end", report.to_json());
    report
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn run_script_with_cleanup(
    source: &str,
    script_name: &str,
    cfg: &RunConfig,
    backend: Arc<dyn Backend>,
    sink: Arc<dyn Sink>,
    stop: Arc<AtomicBool>,
    setup: Result<(), String>,
    journal_setting: JournalSetting,
    restore_setting: RestoreSetting,
    cleanup: impl FnOnce(&mut Vec<String>),
) -> Report {
    let started = Instant::now();
    let st = Arc::new(State {
        sink: sink.clone(),
        backend,
        stop: stop.clone(),
        phones: cfg.phones.clone(),
        artifacts: cfg.artifacts.clone(),
        started,
        deadline: cfg.timeout.map(|d| started + d),
        current: Mutex::new(script_name.to_string()),
        passed: Mutex::new(0),
        failed: Mutex::new(0),
        fatal: AtomicBool::new(false),
        failure_shots: Mutex::new(0),
        frame_limit: cfg.lua_memory_limit,
        uncertain_device_operation: Mutex::default(),
        frame_budget: Mutex::default(),
        artifact_budget: Mutex::new((0, 0)),
        acquired: Mutex::new(Vec::new()),
        held_input: Mutex::new(HeldInput::default()),
        network_restore: Mutex::new(BTreeMap::new()),
        journal_setting,
        restore_setting,
        human: AtomicBool::new(false),
        check_url: cfg.check_url.clone(),
    });
    sink.emit("run_start", json!({"script": script_name, "phones": cfg.phones, "args": cfg.args}));

    let mut results: Vec<TestResult> = Vec::new();
    let mut top_level = None;
    let outcome: Result<bool, String> = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        setup?;
        st.check_alive().map_err(|e| e.to_string())?;
        let registered = execute(source, script_name, cfg, &st, &mut top_level, &mut results)?;
        st.check_alive().map_err(|e| e.to_string())?;
        Ok(registered)
    })).unwrap_or_else(|_| Err("поток прогона аварийно завершился".into()));
    let mut cleanup_errors = st.cleanup();
    cleanup(&mut cleanup_errors);
    for error in &cleanup_errors {
        sink.emit("log", json!({"level": "error", "text": error}));
    }
    let includes = |status: &str| top_level.iter().chain(results.iter()).any(|t| t.status == status);
    let status = if st.stop.load(Ordering::SeqCst) || includes("stopped") {
        "stopped"
    } else if outcome.is_err() || !cleanup_errors.is_empty() || includes("error") {
        "error"
    } else if includes("failed") {
        "failed"
    } else if outcome == Ok(true) {
        "passed"
    } else {
        "ok"
    };
    let mut errors: Vec<_> = outcome.err().into_iter().collect();
    errors.extend(cleanup_errors);
    let report = Report {
        status: status.to_string(),
        tests: results,
        top_level,
        error: (!errors.is_empty()).then(|| errors.join("\n")),
        duration_ms: started.elapsed().as_millis() as u64,
    };
    if let Some(f) = &cfg.finalizer {
        f(&sink);
    }
    report
}

fn execute(
    source: &str,
    script_name: &str,
    cfg: &RunConfig,
    st: &Arc<State>,
    top_level: &mut Option<TestResult>,
    results: &mut Vec<TestResult>,
) -> Result<bool, String> {
    let lua = Lua::new_with(
        StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8 | StdLib::COROUTINE,
        LuaOptions::new(),
    )
    .map_err(|e| e.to_string())?;
    lua.set_memory_limit(cfg.lua_memory_limit).map_err(|e| e.to_string())?;
    {
        let state = st.clone();
        lua.set_global_hook(HookTriggers::new().every_nth_instruction(1000), move |_lua, _dbg| {
            state.check_alive()?;
            Ok(VmState::Continue)
        })
        .map_err(|e| e.to_string())?;
    }
    let hooks = Rc::new(RefCell::new(Hooks { tests: Vec::new(), before: Vec::new(), after: Vec::new() }));
    install(&lua, st, cfg, &hooks).map_err(|e| e.to_string())?;

    *st.current.lock().unwrap() = script_name.to_string();
    let t0 = Instant::now();
    let top = lua.load(source).set_name(format!("={script_name}")).exec();
    let registered = !hooks.borrow().tests.is_empty();
    let fatal = top.is_err();
    let mut result = finish_test(st, script_name, t0, top.map_err(|e| e.to_string()));
    if result.status == "passed" {
        result.status = "ok".into();
    }
    *top_level = Some(result);
    if let Some(only) = &cfg.only {
        if only.is_empty() || only.iter().any(|name| !hooks.borrow().tests.iter().any(|(test, _)| test == name)) {
            return Err("фильтр tests пуст или содержит неизвестный тест".into());
        }
    }
    if fatal || !registered {
        return Ok(registered);
    }

    let tests: Vec<String> = hooks.borrow().tests.iter().map(|(n, _)| n.clone()).collect();
    for (index, name) in tests.iter().enumerate() {
        if cfg.only.as_ref().is_some_and(|only| !only.contains(name)) {
            continue;
        }
        if st.stop.load(Ordering::SeqCst) {
            return Err("прогон остановлен".into());
        }
        *st.current.lock().unwrap() = name.clone();
        *st.passed.lock().unwrap() = 0;
        *st.failed.lock().unwrap() = 0;
        st.fatal.store(false, Ordering::SeqCst);
        st.sink.emit("test_start", json!({"test": name}));
        let t0 = Instant::now();
        let outcome = run_test(&lua, &hooks, index);
        let r = finish_test(st, name, t0, outcome.map_err(|e| e.to_string()));
        emit_end(st, &r);
        let halted = r.status == "stopped";
        results.push(r);
        if halted {
            return Err("прогон остановлен".into());
        }
    }
    Ok(registered)
}

fn run_test(lua: &Lua, hooks: &Rc<RefCell<Hooks>>, index: usize) -> mlua::Result<()> {
    let (befores, test, afters) = {
        let h = hooks.borrow();
        let get = |k: &RegistryKey| lua.registry_value::<Function>(k);
        (
            h.before.iter().map(get).collect::<mlua::Result<Vec<_>>>()?,
            get(&h.tests[index].1)?,
            h.after.iter().map(get).collect::<mlua::Result<Vec<_>>>()?,
        )
    };
    let mut result = Ok(());
    for b in &befores {
        result = b.call::<()>(());
        if result.is_err() {
            break;
        }
    }
    if result.is_ok() {
        result = test.call::<()>(());
    }
    // `after_each` выполняется всегда; ошибка теста важнее ошибки уборки.
    for a in &afters {
        let r = a.call::<()>(());
        if result.is_ok() {
            result = r;
        }
    }
    result
}

fn finish_test(st: &Arc<State>, name: &str, t0: Instant, outcome: Result<(), String>) -> TestResult {
    let passed = *st.passed.lock().unwrap();
    let failed = *st.failed.lock().unwrap();
    let (status, error) = match outcome {
        Ok(()) if failed > 0 => ("failed", None),
        Ok(()) => ("passed", None),
        Err(e) if st.fatal.load(Ordering::SeqCst) => ("failed", Some(e)),
        Err(e) if e.contains("прогон остановлен") || e.contains("вышло время") => {
            (if e.contains("остановлен") { "stopped" } else { "error" }, Some(e))
        }
        Err(e) => ("error", Some(e)),
    };
    TestResult {
        name: name.to_string(),
        status: status.to_string(),
        duration_ms: t0.elapsed().as_millis() as u64,
        asserts_passed: passed,
        asserts_failed: failed,
        error,
    }
}

fn emit_end(st: &Arc<State>, r: &TestResult) {
    st.sink.emit(
        "test_end",
        json!({"test": r.name, "status": r.status, "duration_ms": r.duration_ms, "asserts_passed": r.asserts_passed,
               "asserts_failed": r.asserts_failed, "error": r.error}),
    );
}

/// Регистрирует в Lua всё, что видит сценарий.
fn install(lua: &Lua, st: &Arc<State>, cfg: &RunConfig, hooks: &Rc<RefCell<Hooks>>) -> mlua::Result<()> {
    let g = lua.globals();
    // Из стандартных библиотек убираем то, что вернёт загрузку кода.
    for name in ["dofile", "loadfile", "load", "require", "collectgarbage"] {
        g.set(name, Value::Nil)?;
    }
    g.set("args", json_to_lua(lua, &cfg.args)?)?;
    g.set("check_url", cfg.check_url.clone())?;

    // Тесты.
    let h = hooks.clone();
    g.set(
        "test",
        lua.create_function(move |lua, (name, f): (String, Function)| {
            let mut h = h.borrow_mut();
            if h.tests.len() >= MAX_TESTS || name.len() > MAX_TEST_NAME_BYTES {
                return Err(mlua::Error::runtime("превышен предел числа тестов или длины имени"));
            }
            h.tests.push((name, lua.create_registry_value(f)?));
            Ok(())
        })?,
    )?;
    let h = hooks.clone();
    g.set(
        "before_each",
        lua.create_function(move |lua, f: Function| {
            let mut h = h.borrow_mut();
            if h.before.len() >= MAX_HOOKS {
                return Err(mlua::Error::runtime("превышен предел обработчиков before_each"));
            }
            h.before.push(lua.create_registry_value(f)?);
            Ok(())
        })?,
    )?;
    let h = hooks.clone();
    g.set(
        "after_each",
        lua.create_function(move |lua, f: Function| {
            let mut h = h.borrow_mut();
            if h.after.len() >= MAX_HOOKS {
                return Err(mlua::Error::runtime("превышен предел обработчиков after_each"));
            }
            h.after.push(lua.create_registry_value(f)?);
            Ok(())
        })?,
    )?;

    // Проверки: `assert` вызывается как функция и как таблица.
    let assert_t = checks(lua, st, "assert")?;
    let meta = lua.create_table()?;
    let s = st.clone();
    meta.set(
        "__call",
        lua.create_function(move |_, (_this, v, m): (Value, Value, Option<String>)| {
            s.record(
                "assert",
                "truthy",
                truthy(&v),
                &m.unwrap_or_else(|| "assert".into()),
                Some("истина".into()),
                Some(show(&v)),
            )
        })?,
    )?;
    assert_t.set_metatable(Some(meta))?;
    g.set("assert", assert_t)?;
    g.set("expect", checks(lua, st, "expect")?)?;
    let s = st.clone();
    g.set(
        "fail",
        lua.create_function(move |_, m: Option<String>| {
            s.record("assert", "fail", false, &m.unwrap_or_else(|| "fail".into()), None, None)
        })?,
    )?;

    // Шаги, логи, время.
    let s = st.clone();
    g.set(
        "step",
        lua.create_function(move |lua, args: MultiValue| {
            s.emit("step", json!({"test": *s.current.lock().unwrap(), "text": args_to_string(lua, args)?}));
            Ok(())
        })?,
    )?;
    let log = lua.create_table()?;
    for level in ["debug", "info", "warn", "error"] {
        let s = st.clone();
        log.set(
            level,
            lua.create_function(move |lua, args: MultiValue| {
                s.emit("log", json!({"test": *s.current.lock().unwrap(), "level": level, "text": args_to_string(lua, args)?}));
                Ok(())
            })?,
        )?;
    }
    g.set("log", log)?;
    let s = st.clone();
    g.set(
        "sleep",
        lua.create_function(move |_, secs: f64| s.sleep(duration(secs)?))?,
    )?;
    let s = st.clone();
    g.set("now", lua.create_function(move |_, ()| Ok(s.started.elapsed().as_secs_f64()))?)?;
    let s = st.clone();
    g.set(
        "wait_until",
        lua.create_function(move |_, (f, timeout, interval): (Function, Option<f64>, Option<f64>)| {
            let end = Instant::now() + duration(timeout.unwrap_or(5.0))?;
            let every = duration(interval.unwrap_or(0.1))?.max(Duration::from_millis(10));
            loop {
                s.check_alive()?;
                let v: Value = f.call(())?;
                if truthy(&v) {
                    return Ok(Instant::now() <= end);
                }
                if Instant::now() >= end {
                    return Ok(false);
                }
                s.sleep(every.min(end.saturating_duration_since(Instant::now())))?;
                if Instant::now() >= end {
                    return Ok(false);
                }
            }
        })?,
    )?;

    // Телефоны.
    let s = st.clone();
    g.set(
        "phones",
        lua.create_function(move |lua, ()| {
            let t = lua.create_table()?;
            for (i, id) in s.phones.iter().enumerate() {
                t.set(i + 1, PhoneHandle { id: *id, st: s.clone() })?;
            }
            Ok(t)
        })?,
    )?;
    let s = st.clone();
    g.set(
        "phone",
        lua.create_function(move |_, id: u32| {
            s.claimed(id)?;
            Ok(PhoneHandle { id, st: s.clone() })
        })?,
    )?;
    // Стандартная библиотека сценариев (retry, find_any, tap_any, human_tap, net_restart, ...).
    lua.load(include_str!("std.lua")).set_name("std.lua").exec()?;
    let state = st.clone();
    let on_failure = lua.create_function(move |_, id: Option<u32>| {
        if let Some(id) = id.filter(|id| state.phones.contains(id)) {
            state.capture_failure(&[id], "verb", true);
        }
        Ok(())
    })?;
    lua.load(include_str!("verbs.lua")).set_name("verbs.lua").call::<()>(on_failure)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{frame_hash, Phase};
    use crate::events::Collect;
    use std::sync::atomic::AtomicU64;

    /// Фейковая ферма: один телефон, журнал действий, кадры по запросу.
    #[derive(Default)]
    struct Fake {
        log: Mutex<Vec<String>>,
        frames: Mutex<Vec<Frame>>,
        seq: AtomicU64,
        state: Mutex<String>,
        files: Mutex<std::collections::BTreeMap<String, Vec<u8>>>,
        panic_on_device: AtomicBool,
    }

    impl Fake {
        fn new() -> Arc<Self> {
            let f = Arc::new(Self::default());
            *f.state.lock().unwrap() = "ready".into();
            f
        }

        fn push_frame(&self, data: Vec<u8>) {
            let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
            let hash = frame_hash(&data);
            self.frames.lock().unwrap().push(Frame { seq, pts_us: seq * 1000, jpeg: Arc::new(data), hash });
        }

        fn log(&self) -> Vec<String> {
            self.log.lock().unwrap().clone()
        }
    }

    impl Backend for Fake {
        fn phones(&self) -> Vec<PhoneInfo> {
            vec![PhoneInfo {
                id: 1,
                state: self.state.lock().unwrap().clone(),
                serial: Some("SER1".into()),
                screen: Some((720, 1640)),
                ..Default::default()
            }]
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
            self.log
                .lock()
                .unwrap()
                .push(format!("touch {phone} {phase} {x:.2} {y:.2} p={pressure:?} s={size:?} f={finger}"));
            Ok(())
        }
        fn key(&self, phone: u32, usage: u16, down: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("key {phone} {usage:#x} {down}"));
            Ok(())
        }
        fn scroll(&self, phone: u32, ticks: f32, horizontal: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("scroll {phone} {ticks} {horizontal}"));
            Ok(())
        }
        fn wake(&self, phone: u32) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("wake {phone}"));
            Ok(())
        }
        fn enable(&self, phone: u32, kind: u32, on: bool) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("enable {phone} {kind} {on}"));
            Ok(())
        }
        fn acquire(&self, phone: u32) -> Result<(), String> {
            self.log.lock().unwrap().push(format!("acquire {phone}"));
            Ok(())
        }
        fn release(&self, phone: u32) {
            self.log.lock().unwrap().push(format!("release {phone}"));
        }
        fn file_put(&self, _phone: u32, dest: &str, data: &[u8], _media: bool) -> Result<(), String> {
            self.files.lock().unwrap().insert(dest.to_string(), data.to_vec());
            Ok(())
        }
        fn file_get(&self, _phone: u32, src: &str, _max: usize) -> Result<Vec<u8>, String> {
            self.files.lock().unwrap().get(src).cloned().ok_or_else(|| format!("нет файла {src}"))
        }
        fn file_list(&self, _phone: u32, path: &str) -> Result<Vec<String>, String> {
            let prefix = format!("{path}/");
            Ok(self
                .files
                .lock()
                .unwrap()
                .keys()
                .filter_map(|k| k.strip_prefix(&prefix).map(String::from))
                .collect())
        }
        fn file_delete(&self, _phone: u32, path: &str) -> Result<(), String> {
            self.files.lock().unwrap().remove(path);
            Ok(())
        }
        fn device(&self, phone: u32, msg: Json) -> Result<Json, String> {
            assert!(!self.panic_on_device.load(Ordering::Relaxed), "test backend panic");
            self.log.lock().unwrap().push(format!("device {phone} {msg}"));
            match msg["op"].as_str().unwrap_or("") {
                "AppInfo" => Ok(json!({"apps": msg["packages"].as_array().unwrap().iter()
                    .map(|p| json!({"package": p, "installed": p == "com.have.app", "version_code": 7}))
                    .collect::<Vec<_>>()})),
                "Logcat" => Ok(json!({"text": "line1\nline2"})),
                "UiFind" => {
                    let sel = msg["selector"].to_string();
                    if sel.contains("Войти") {
                        Ok(json!({"elements": [{"text": "Войти", "x": 0.5, "y": 0.6}]}))
                    } else {
                        Ok(json!({"elements": []}))
                    }
                }
                "WaitFor" => {
                    let found = msg["selector"].to_string().contains("Войти");
                    let gone = msg["gone"].as_bool() == Some(true);
                    Ok(json!({"ok": found != gone,
                              "elements": if found { json!([{"text": "Войти", "x": 0.5, "y": 0.6}]) } else { json!([]) }}))
                }
                "GetRunSetting" => Ok(json!({"previous_setting": 1, "previous_enabled": true, "scope": "1"})),
                "NetworkInfo" => Ok(json!({"online": true, "local_ip": "10.0.0.5"})),
                "StayAwake" => Ok(json!({"previous": "0"})),
                "InstallApk" => Err("Failure [INSTALL_FAILED_VERSION_DOWNGRADE]".into()),
                _ => Ok(json!({})),
            }
        }
        fn latest_frame(&self, _phone: u32) -> Option<Frame> {
            self.frames.lock().unwrap().last().cloned()
        }
        fn wait_frame(&self, phone: u32, after: Option<u64>, timeout: Duration) -> Option<Frame> {
            let end = Instant::now() + timeout;
            loop {
                if let Some(f) = self.latest_frame(phone) {
                    if after.is_none_or(|a| f.seq > a) {
                        return Some(f);
                    }
                }
                if Instant::now() >= end {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }

    fn cfg() -> RunConfig {
        RunConfig {
            phones: vec![1],
            args: json!({"level": 3, "name": "x"}),
            only: None,
            timeout: Some(Duration::from_secs(20)),
            lua_memory_limit: DEFAULT_LUA_MEMORY_LIMIT,
            artifacts: None,
            finalizer: None,
            check_url: None,
        }
    }

    fn run(src: &str, fake: &Arc<Fake>) -> (Report, Arc<Collect>) {
        run_with(src, fake, cfg())
    }

    fn run_with(src: &str, fake: &Arc<Fake>, cfg: RunConfig) -> (Report, Arc<Collect>) {
        let sink = Arc::new(Collect::default());
        let r = run_script(src, "demo", &cfg, fake.clone(), sink.clone(), Arc::new(AtomicBool::new(false)));
        (r, sink)
    }

    #[test]
    fn verbs_report_top_level_errors_and_capture_the_screen() {
        let fake = Fake::new();
        fake.push_frame(vec![1, 2, 3]);
        let (_, dir) = crate::history::create_entry(&std::env::temp_dir(), 'v').unwrap();
        let mut config = cfg();
        config.artifacts = Some(dir.clone());
        let (report, events) = run_with(
            r#"
            use(1)
            assert.eq(find("Войти").text, "Войти")
            assert.truthy(exists("Войти"))
            click("Войти")
            type("hello")
            open("com.have.app")
            back()
            home()
            screenshot("demo")
            wait("missing", 0)
        "#,
            &fake,
            config,
        );
        let top = report.top_level.unwrap();
        assert_eq!(report.status, "error");
        assert!(report.tests.is_empty());
        assert_eq!(top.asserts_passed, 2);
        assert!(top.error.unwrap().contains("элемент missing не найден"));
        assert!(events.of("artifact").iter().any(|event| event["reason"] == "verb"));
        assert!(dir.join("demo.jpg").exists());
        assert!(fake.log().iter().any(|line| line == "release 1"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn limits_registered_tests_and_log_messages_outside_the_lua_allocator() {
        let fake = Fake::new();
        let (report, events) = run(
            &format!(
                "log.info(string.rep('x', 128 * 1024)); for i=1,{} do test('t', function() end) end",
                MAX_TESTS + 1
            ),
            &fake,
        );
        assert_eq!(report.status, "error");
        let log = events.of("log");
        let text = log[0]["text"].as_str().unwrap();
        assert!(text.ends_with('…') && text.len() < 9 * 1024);
        assert!(report.top_level.unwrap().error.unwrap().contains("предел числа тестов"));
    }

    #[test]
    fn assertions_can_report_cyclic_lua_tables() {
        let fake = Fake::new();
        let (report, events) = run("local t = {}; t.self = t; expect.eq(t, 0)", &fake);
        assert_eq!(report.status, "failed");
        assert!(events.of("assert")[0]["actual"].as_str().unwrap().contains("{…}"));
    }

    #[test]
    fn a_run_exceeding_its_memory_limit_leaves_the_engine_usable() {
        let fake = Fake::new();
        let mut limits = cfg();
        limits.lua_memory_limit = 512 * 1024;
        let (report, _) = run_with("local value = string.rep('x', 1024 * 1024)", &fake, limits);
        assert_eq!(report.status, "error");
        assert!(report.top_level.as_ref().unwrap().error.as_deref().unwrap().contains("memory"));
        let (report, _) = run("assert.eq(1 + 1, 2)", &fake);
        assert_eq!(report.status, "ok");
    }

    #[test]
    fn panicking_run_releases_its_phone_and_a_run_without_timeout_uses_the_default() {
        use crate::runs::{RunOptions, Runs};
        use crate::store::ScriptStore;

        let (_, root) = crate::history::create_entry(&std::env::temp_dir(), 'p').unwrap();
        let fake = Fake::new();
        let store = Arc::new(ScriptStore::open(&root).unwrap());
        let runs = Runs::new_with_limits(
            &root,
            store.clone(),
            fake.clone(),
            DEFAULT_LUA_MEMORY_LIMIT,
            Duration::from_millis(40),
        )
        .unwrap();
        let script = store.put(None, "loop", "while true do end").unwrap();
        fake.panic_on_device.store(true, Ordering::Relaxed);
        let opts = RunOptions { stay_awake: true, ..Default::default() };
        let first = runs.start_with(&script.id, Some(vec![1]), json!({}), None, None, opts).unwrap();
        assert!(runs.wait(&first.id, Duration::from_secs(2)));
        assert_eq!(runs.report(&first.id).unwrap()["status"], "error");
        assert!(runs.get(&first.id).is_none());

        fake.panic_on_device.store(false, Ordering::Relaxed);
        let second = runs.start(&script.id, Some(vec![1]), json!({}), None, None).unwrap();
        assert!(runs.wait(&second.id, Duration::from_secs(2)));
        let report = runs.report(&second.id).unwrap();
        assert_eq!(report["status"], "error");
        assert!(report["report"]["top_level"]["error"].as_str().unwrap().contains("вышло время"));
        assert_eq!(runs.list().len(), 2);
        drop(runs);
        let opened = Runs::new(&root, store, fake).unwrap();
        assert_eq!(opened.summary(&second.id).unwrap()["status"], "error");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn passing_and_failing_tests_are_reported_with_asserts() {
        let fake = Fake::new();
        let (r, sink) = run(
            r#"
            test("ok", function()
              assert.eq(1 + 1, 2)
              assert(true, "истина")
              expect.eq("a", "a")
            end)
            test("bad", function()
              assert.eq(1, 2, "один не два")
              log.info("до сюда не дойдёт")
            end)
            "#,
            &fake,
        );
        assert_eq!(r.status, "failed");
        assert_eq!(
            r.tests.iter().map(|t| (t.name.as_str(), t.status.as_str())).collect::<Vec<_>>(),
            vec![("ok", "passed"), ("bad", "failed")]
        );
        assert_eq!((r.tests[0].asserts_passed, r.tests[1].asserts_failed), (3, 1));
        let asserts = sink.of("assert");
        let bad = asserts.iter().find(|a| a["ok"] == false).unwrap();
        assert_eq!(
            (bad["op"].as_str(), bad["message"].as_str(), bad["expected"].as_str(), bad["actual"].as_str()),
            (Some("eq"), Some("один не два"), Some("2"), Some("1"))
        );
        assert!(sink.of("log").is_empty(), "после провала assert тест не продолжается");
        let kinds = sink.kinds();
        assert_eq!(kinds.first().map(String::as_str), Some("run_start"));
        assert_eq!(kinds.last().map(String::as_str), Some("run_end"));
    }

    #[test]
    fn expect_records_failure_and_continues() {
        let fake = Fake::new();
        let (r, sink) = run(
            r#"
            test("soft", function()
              expect.eq(1, 2)
              log.info("продолжаем")
              expect.truthy(true)
            end)
            "#,
            &fake,
        );
        assert_eq!(r.tests[0].status, "failed");
        assert_eq!((r.tests[0].asserts_passed, r.tests[0].asserts_failed), (1, 1));
        assert_eq!(sink.of("log")[0]["text"], "продолжаем");
    }

    #[test]
    fn routine_has_no_synthetic_test_and_top_level_assertions_are_counted() {
        let fake = Fake::new();
        let (r, events) = run("assert.eq(args.level, 3)\nassert.eq(args.name, 'x')", &fake);
        assert_eq!(r.status, "ok");
        assert!(r.tests.is_empty());
        assert_eq!(r.to_json()["top_level"]["asserts_passed"], 2);
        assert!(events.of("test_start").is_empty());
        let (r, _) = run("assert.eq(args.level, 4)", &fake);
        assert_eq!(r.status, "failed");
        let (r, _) = run("expect.eq(1, 2); test('check', function() assert(true) end)", &fake);
        assert_eq!(r.status, "failed");
        assert_eq!(r.tests[0].status, "passed");
        let report = r.to_json();
        assert_eq!(report["asserts_passed"], 1);
        assert_eq!(report["asserts_failed"], 1);
    }

    #[test]
    fn runtime_errors_are_errors_not_failures() {
        let fake = Fake::new();
        let (r, _) = run("test('boom', function() local x = nil; return x.y end)", &fake);
        assert_eq!((r.status.as_str(), r.tests[0].status.as_str()), ("error", "error"));
        assert!(r.tests[0].error.as_ref().unwrap().contains("nil"), "{:?}", r.tests[0].error);
        let (r, _) = run("this is not lua", &fake);
        assert_eq!(r.status, "error", "синтаксическая ошибка сценария");
    }

    #[test]
    fn sandbox_has_no_io_os_or_loaders() {
        let fake = Fake::new();
        let (r, _) = run(
            "assert.eq(io, nil); assert.eq(os, nil); assert.eq(package, nil); assert.eq(debug, nil)\n\
             assert.eq(require, nil); assert.eq(load, nil); assert.eq(dofile, nil); assert.eq(loadfile, nil)\n\
             assert.truthy(string.format('%d', 3) == '3')",
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
    }

    #[test]
    fn before_and_after_each_wrap_every_test_even_on_failure() {
        let fake = Fake::new();
        let (r, sink) = run(
            r#"
            before_each(function() step("before") end)
            after_each(function() step("after") end)
            test("a", function() assert.eq(1, 2) end)
            test("b", function() end)
            "#,
            &fake,
        );
        assert_eq!(r.status, "failed");
        let steps: Vec<String> =
            sink.of("step").iter().map(|s| s["text"].as_str().unwrap().to_string()).collect();
        assert_eq!(steps, vec!["before", "after", "before", "after"]);
    }

    #[test]
    fn only_filters_tests_by_name() {
        let fake = Fake::new();
        let mut c = cfg();
        c.only = Some(vec!["two".into()]);
        let (r, _) =
            run_with("test('one', function() fail('нет') end)\ntest('two', function() end)", &fake, c);
        assert_eq!((r.status.as_str(), r.tests.len()), ("passed", 1));
    }

    #[test]
    fn stop_flag_interrupts_even_a_busy_loop() {
        let fake = Fake::new();
        let stop = Arc::new(AtomicBool::new(false));
        let s = stop.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            s.store(true, Ordering::SeqCst);
        });
        let sink = Arc::new(Collect::default());
        let t0 = Instant::now();
        let r =
            run_script("test('loop', function() while true do end end)", "demo", &cfg(), fake, sink, stop);
        t.join().unwrap();
        assert_eq!(r.status, "stopped");
        assert!(t0.elapsed() < Duration::from_secs(5), "бесконечный цикл остановлен");
    }

    #[test]
    fn run_timeout_ends_a_long_sleep() {
        let fake = Fake::new();
        let mut c = cfg();
        c.timeout = Some(Duration::from_millis(200));
        let t0 = Instant::now();
        let (r, _) = run_with("test('slow', function() sleep(30) end)", &fake, c);
        assert_eq!(r.status, "error");
        assert!(r.tests[0].error.as_ref().unwrap().contains("вышло время"), "{:?}", r.tests[0].error);
        assert!(t0.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn deadline_applies_inside_a_coroutine() {
        let mut options = cfg();
        options.timeout = Some(Duration::from_millis(20));
        let (report, _) = run_with(
            "local task = coroutine.wrap(function() local n = 0; for i = 1, 100000000 do n = n + i end end); task()",
            &Fake::new(), options,
        );
        assert_eq!(report.status, "error");
        assert!(report.top_level.as_ref().and_then(|r| r.error.as_deref()).unwrap().contains("вышло время"));
    }

    #[test]
    fn targets_and_standard_library_work() {
        assert!(target_json(&Value::Nil).is_err());
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            local p = phones()[1]
            -- цели: строка с вариантами и таблица
            local el = p:find_one("Нет такого|Войти")
            assert.eq(el.text, "Войти")
            assert.eq(p:find_one({text = "Войти"}).y, 0.6)
            assert.eq(#p:find("Пусто"), 0)
            -- ожидание и нажатие по цели
            assert.truthy(p:wait_for("Войти", 1))
            assert.falsy(p:wait_for("Пусто", 0))
            assert.truthy(p:wait_gone("Пусто", 1))
            assert.truthy(p:tap_on("Войти"))
            assert.falsy(p:tap_on("Пусто"))
            -- стандартная библиотека
            local found, idx = find_any(p, {"Пусто", "Войти"})
            assert.eq(idx, 2)
            assert.truthy(tap_any(p, {"Войти"}))
            assert.eq(first_url("смотри https://example.com/a/b. вот"), "https://example.com/a/b")
            local n = 0
            assert.eq(retry(3, 0, function() n = n + 1; return n == 2 and "ok" end), "ok")
            assert.truthy(wait_online(p, 1))
            human_tap(p, 0.5, 0.5)
            local res = net_restart(p, {attempts = 1, off_time = 0})
            assert.eq(res.attempts, 1)
            assert.eq(res.old_ip, "10.0.0.5")
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
        let log = fake.log();
        assert!(log.iter().any(|l| l.contains(r#""any""#) && l.contains("Нет такого")));
        assert!(log.iter().any(|l| l.contains(r#""op":"SetMobileDataScoped""#)
            && l.contains(r#""subscription":1"#) && l.contains(r#""on":false"#)));
        assert!(log.iter().any(|l| l.starts_with("touch 1 0 0.50 0.60")), "касание по центру найденного");
    }

    #[test]
    fn human_mode_jitters_taps_and_new_device_methods_reach_the_backend() {
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            local p = phones()[1]
            p:tap(0.5, 0.5)
            p:human(true)
            p:tap(0.5, 0.5)
            p:system_dialog("allow")
            p:exit_info("com.have.app")
            p:package_verifier(false)
            p:public_ip()
            p:wifi(true)
            assert.eq(check_url, nil)
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
        let log = fake.log();
        let touches: Vec<_> = log.iter().filter(|l| l.starts_with("touch")).collect();
        assert_eq!(touches.len(), 4, "{log:?}");
        assert!(touches[0].contains("p=None"), "{touches:?}");
        assert!(touches[2].contains("p=Some"), "{touches:?}");
        for op in ["SystemDialog", "ExitInfo", "SetPackageVerifier", "PublicIp", "SetWifi"] {
            assert!(log.iter().any(|l| l.contains(op)), "{op}: {log:?}");
        }
    }

    #[test]
    fn device_commands_return_data_and_errors() {
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            local p = phones()[1]
            assert.truthy(p:installed("com.have.app"))
            assert.falsy(p:installed("com.not.here"))
            assert.eq(p:app_info("com.have.app").version_code, 7)
            local list = p:app_info({"com.have.app", "com.not.here"})
            assert.eq(#list, 2)
            assert.eq(p:logcat({lines = 10, level = "E"}), "line1\nline2")
            assert.eq(p:stay_awake(true).previous, "0")
            p:force_stop("com.have.app")
            p:uninstall("com.have.app", {keep_data = true})
            p:button("back")
            local ok, err = pcall(function() p:install_apk("/sdcard/a.apk", {allow_downgrade = false}) end)
            assert.falsy(ok)
            assert.contains(tostring(err), "VERSION_DOWNGRADE")
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
        let log = fake.log();
        assert!(log.iter().any(|l| l.contains(r#""op":"ForceStop""#) && l.contains("com.have.app")));
        assert!(log.iter().any(|l| l.contains(r#""keep_data":true"#)));
        assert!(log.iter().any(|l| l.contains(r#""lines":10"#) && l.contains(r#""level":"E""#)));
    }

    #[test]
    fn phone_commands_reach_the_backend() {
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            local p = phones()[1]
            assert.eq(p.id, 1)
            assert.eq(p:state(), "ready")
            assert.eq(p:info().serial, "SER1")
            assert.eq(p:info().width, 720)
            p:tap(0.5, 0.25, {pressure = 0.7, size = 0.05, hold = 0})
            p:swipe(0.5, 0.9, 0.5, 0.1, {duration = 0, steps = 2})
            p:key("esc")
            p:type("Hi 1")
            p:scroll(-2)
            p:wake()
            p:enable("mouse", false)
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
        let log = fake.log();
        assert_eq!(log[0], "touch 1 0 0.50 0.25 p=Some(0.7) s=Some(0.05) f=0");
        assert_eq!(log[1], "touch 1 2 0.50 0.25 p=Some(0.7) s=Some(0.05) f=0");
        // Свайп: нажатие, два промежуточных шага, отпускание.
        assert_eq!(
            log[2..6].iter().map(|l| l.split(' ').nth(2).unwrap()).collect::<Vec<_>>(),
            vec!["0", "1", "1", "2"]
        );
        assert!(
            log.contains(&"key 1 0x29 true".to_string()) && log.contains(&"key 1 0x29 false".to_string()),
            "Esc"
        );
        // Заглавная H набирается через Shift (0xE1), потом h (0x0B).
        let typed: Vec<&String> =
            log.iter().filter(|l| l.starts_with("key") && l.ends_with("true")).collect();
        assert!(
            typed.iter().any(|l| l.contains("0xe1")) && typed.iter().any(|l| l.contains("0xb")),
            "{typed:?}"
        );
        assert!(log.contains(&"scroll 1 -2 false".to_string()));
        assert!(log.contains(&"wake 1".to_string()));
        assert!(log.contains(&"enable 1 1 false".to_string()));
    }

    #[test]
    fn unknown_phone_and_bad_arguments_are_clear_errors() {
        let fake = Fake::new();
        let (r, _) = run("phone(7)", &fake);
        assert!(r.top_level.as_ref().unwrap().error.as_ref().unwrap().contains("не выделен"), "{r:?}");
        let (r, _) = run("phones()[1]:key('нет такой')", &fake);
        assert!(
            r.top_level.as_ref().unwrap().error.as_ref().unwrap().contains("неизвестная клавиша"),
            "{r:?}"
        );
        let (r, _) = run("phones()[1]:touch('sideways', 0, 0)", &fake);
        assert!(r.top_level.as_ref().unwrap().error.as_ref().unwrap().contains("фаза касания"), "{r:?}");
    }

    #[test]
    fn frames_are_acquired_once_released_at_the_end_and_saved_as_artifacts() {
        let fake = Fake::new();
        // Минимальный JPEG с размером 560x1280 в заголовке.
        let jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x04, 0x00, 0x00, 0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x05, 0x00, 0x02,
            0x30, 0x01, 0x01, 0x11, 0x00,
        ];
        fake.push_frame(jpeg);
        let dir = std::env::temp_dir().join(format!("pcdock-lua-art-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = cfg();
        c.artifacts = Some(dir.clone());
        let (r, sink) = run_with(
            r#"
            local p = phones()[1]
            local f = p:frame()
            assert.eq(f.width, 560)
            assert.eq(f.height, 1280)
            assert.truthy(f.bytes > 10)
            local again = p:frame()
            assert.eq(again.seq, f.seq)
            f:save("home")
            "#,
            &fake,
            c,
        );
        assert_eq!(r.status, "ok", "{r:?}");
        let log = fake.log();
        assert_eq!(log.iter().filter(|l| l.starts_with("acquire")).count(), 1, "подписка берётся один раз");
        assert_eq!(log.last().map(String::as_str), Some("release 1"), "и снимается в конце прогона");
        assert!(dir.join("home.jpg").exists());
        assert_eq!(sink.of("artifact")[0]["name"], "home.jpg");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn snapshot_writes_are_bounded_per_run() {
        let fake = Fake::new();
        fake.push_frame(vec![0xff, 0xd8, 0xff, 0xd9]);
        let (_, dir) = crate::history::create_entry(&std::env::temp_dir(), 't').unwrap();
        let mut config = cfg();
        config.artifacts = Some(dir.clone());
        let (report, _) = run_with(
            "local f = phones()[1]:frame(); for i = 1, 257 do f:save(tostring(i)) end",
            &fake,
            config,
        );
        assert_eq!(report.status, "error");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 256);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn failed_assert_saves_the_latest_frame_as_artifact() {
        let fake = Fake::new();
        fake.push_frame(vec![1, 2, 3]);
        let dir = std::env::temp_dir().join(format!("pcdock-lua-fail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut c = cfg();
        c.artifacts = Some(dir.clone());
        let (r, sink) = run_with("test('t1', function() assert.eq(1, 2) end)", &fake, c);
        assert_eq!(r.status, "failed");
        let art = sink.of("artifact");
        assert_eq!(art.len(), 1);
        assert_eq!(art[0]["reason"], "assert");
        assert!(dir.join(art[0]["name"].as_str().unwrap()).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_change_returns_when_the_picture_changes() {
        let fake = Fake::new();
        fake.push_frame(vec![1]);
        let f2 = fake.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            f2.push_frame(vec![1]); // тот же кадр: изменения нет
            std::thread::sleep(Duration::from_millis(100));
            f2.push_frame(vec![2]); // другой
        });
        let (r, _) =
            run("local f = phones()[1]:wait_change(5)\nassert.truthy(f ~= nil)\nassert.eq(f.seq, 3)", &fake);
        t.join().unwrap();
        assert_eq!(r.status, "ok", "{r:?}");
    }

    #[test]
    fn wait_ready_and_wait_until() {
        let fake = Fake::new();
        *fake.state.lock().unwrap() = "connecting".into();
        let f2 = fake.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            *f2.state.lock().unwrap() = "ready".into();
        });
        let (r, _) = run(
            "assert.truthy(phones()[1]:wait_ready(5))\nlocal n = 0\nassert.truthy(wait_until(function() n = n + 1; return n >= 3 end, 2, 0.01))\nassert.falsy(wait_until(function() return false end, 0.1, 0.02))",
            &fake,
        );
        t.join().unwrap();
        assert_eq!(r.status, "ok", "{r:?}");
    }

    #[test]
    fn checks_compare_tables_numbers_and_strings() {
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            assert.eq({1, 2, {a = 1}}, {1, 2, {a = 1}})
            assert.ne({1}, {2})
            assert.eq(1, 1.0)
            assert.near(0.1 + 0.2, 0.3, 1e-9)
            assert.contains("hello world", "lo wo")
            assert.matches("abc123", "%d+")
            assert.falsy(nil)
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
    }

    #[test]
    fn files_can_be_pushed_pulled_listed_and_removed() {
        let fake = Fake::new();
        let (r, _) = run(
            r#"
            local p = phones()[1]
            p:push("/sdcard/Download/a.txt", "привет\0мир", {media = true})
            assert.eq(p:pull("/sdcard/Download/a.txt"), "привет\0мир")
            assert.eq(p:ls("/sdcard/Download"), {"a.txt"})
            p:rm("/sdcard/Download/a.txt")
            assert.eq(#p:ls("/sdcard/Download"), 0)
            local ok, err = pcall(function() return p:pull("/sdcard/none") end)
            assert.falsy(ok)
            assert.contains(tostring(err), "нет файла")
            "#,
            &fake,
        );
        assert_eq!(r.status, "ok", "{r:?}");
    }

    #[test]
    fn report_json_has_counts_and_tests() {
        let fake = Fake::new();
        let (r, sink) = run("test('a', function() end)\ntest('b', function() assert.eq(1,2) end)", &fake);
        let j = r.to_json();
        assert_eq!(
            (j["passed"].as_u64(), j["failed"].as_u64(), j["errors"].as_u64()),
            (Some(1), Some(1), Some(0))
        );
        assert_eq!(j["tests"][1]["name"], "b");
        assert_eq!(sink.of("run_end")[0]["status"], "failed");
    }
}
