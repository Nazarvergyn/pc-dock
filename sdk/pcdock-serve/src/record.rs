//! Запись сценария с телефона: касания человека превращаются в шаги и готовый Lua.
//!
//! Касания читаются из `getevent` (см. `AdbDevice::input_lines`), шаги можно править, удалять и дополнять проверками
//! «на экране видно X». Всё это команды протокола, интерфейс не нужен: клиентом может быть и скрипт.

use std::collections::{BTreeMap, HashMap};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Пределы координат сенсора (`ABS_MT_POSITION_X/Y`): из них получаются доли экрана.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Ranges {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

/// `getevent -pl`: строки `ABS_MT_POSITION_X : value 0, min 0, max 1079, …`.
pub fn parse_ranges(out: &str) -> Option<Ranges> {
    let field = |name: &str, key: &str| {
        out.lines().filter(|l| l.contains(name)).find_map(|l| {
            let rest = l.split(key).nth(1)?;
            rest.split(|c: char| c == ',' || c.is_whitespace()).next()?.parse::<f64>().ok()
        })
    };
    let ranges = Ranges {
        min_x: field("ABS_MT_POSITION_X", "min ").unwrap_or(0.0),
        min_y: field("ABS_MT_POSITION_Y", "min ").unwrap_or(0.0),
        max_x: field("ABS_MT_POSITION_X", "max ")?,
        max_y: field("ABS_MT_POSITION_Y", "max ")?,
    };
    (ranges.max_x > ranges.min_x && ranges.max_y > ranges.min_y).then_some(ranges)
}

/// Сенсор из `getevent -pl`. Для записи требуются слоты Linux MT Protocol B.
pub fn touchscreen(out: &str) -> Result<(Ranges, Option<&str>), String> {
    let mut selected = None;
    for block in out.split("add device ").filter(|part| part.contains("ABS_MT_POSITION_X")) {
        let Some(ranges) = parse_ranges(block) else { continue };
        let path = block
            .lines()
            .next()
            .and_then(|line| line.split_once(": "))
            .map(|(_, path)| path.trim())
            .filter(|path| path.starts_with("/dev/input/event"));
        if selected.is_none() || block.contains("INPUT_PROP_DIRECT") {
            selected = Some((ranges, path, block));
        }
        if block.contains("INPUT_PROP_DIRECT") {
            break;
        }
    }
    let (ranges, path, block) =
        selected.ok_or("в getevent нет ABS_MT_POSITION_X/Y (нет сенсорного экрана?)")?;
    if !block.contains("ABS_MT_SLOT") || !block.contains("ABS_MT_TRACKING_ID") {
        return Err("запись требует сенсор с MT Protocol B (ABS_MT_SLOT и ABS_MT_TRACKING_ID)".into());
    }
    Ok((ranges, path))
}

/// Законченное касание: начало, конец, время в секундах по часам телефона.
#[derive(Clone, Debug, PartialEq)]
pub struct Gesture {
    pub t0: f64,
    pub t1: f64,
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

/// Что вышло из потока `getevent -lt`.
#[derive(Clone, Debug, PartialEq)]
pub enum Input {
    Dropped,
    UnknownRotation,
    /// Палец лёг (первая точка нового касания): по ней успевают прочитать экран.
    Down {
        slot: u32,
        rotation: u8,
        t: f64,
        x: f64,
        y: f64,
    },
    Gesture {
        slot: u32,
        gesture: Gesture,
    },
    /// Системная кнопка: `back`, `home`, `recents`.
    Key {
        t: f64,
        name: &'static str,
    },
}

#[derive(Default)]
struct Finger {
    started: Option<f64>,
    origin: Option<(f64, f64)>,
    last: (Option<f64>, Option<f64>),
    ended: Option<f64>,
    rotation: u8,
}

/// Разбирает `getevent -lt` с отдельным состоянием для каждого слота Protocol B.
pub struct Tracker {
    ranges: Ranges,
    device: Option<String>,
    slot: u32,
    fingers: BTreeMap<u32, Finger>,
    syncing: bool,
    rotation: u8,
}

impl Tracker {
    pub fn new(ranges: Ranges) -> Self {
        Self::for_device(ranges, None)
    }

    pub fn for_device(ranges: Ranges, device: Option<String>) -> Self {
        Self { ranges, device, slot: 0, fingers: BTreeMap::new(), syncing: false, rotation: 0 }
    }

    pub fn reset(&mut self) {
        for finger in self.fingers.values_mut() {
            finger.started = None;
            finger.origin = None;
            finger.ended = None;
        }
    }

    pub fn set_rotation(&mut self, rotation: u8) {
        self.rotation = rotation;
    }

    /// Строка вида `[  123.456789] /dev/input/event3: EV_ABS ABS_MT_POSITION_X 000001f4`.
    pub fn feed(&mut self, line: &str) -> Vec<Input> {
        let rotation = self.rotation;
        self.feed_with_rotation(line, || Some(rotation))
    }

    pub fn feed_with_rotation(&mut self, line: &str, rotation: impl Fn() -> Option<u8>) -> Vec<Input> {
        let mut out = Vec::new();
        let Some(close) = line.find(']') else { return out };
        let Ok(t) = line[..close].trim_start_matches('[').trim().parse::<f64>() else { return out };
        let mut w = line[close + 1..].split_whitespace();
        let (Some(dev), Some(ev), Some(code), Some(val)) = (w.next(), w.next(), w.next(), w.next()) else {
            return out;
        };
        if ev != "EV_KEY" && self.device.as_ref().is_some_and(|name| dev.trim_end_matches(':') != name) {
            return out;
        }
        if code == "SYN_DROPPED" {
            self.fingers.clear();
            self.syncing = true;
            self.slot = u32::MAX;
            return vec![Input::Dropped];
        }
        if self.syncing {
            if code == "SYN_REPORT" { self.syncing = false; }
            return out;
        }
        let hex = || u32::from_str_radix(val, 16).ok();
        match (ev, code) {
            ("EV_ABS", "ABS_MT_SLOT") => {
                if let Some(slot) = hex() {
                    // После потери событий номер текущего слота неизвестен. До первого явного
                    // переключения новые полные касания всё ещё относятся к одному слоту.
                    if self.slot == u32::MAX {
                        if self.fingers.remove(&self.slot).is_some_and(|finger| finger.started.is_some()) {
                            out.push(Input::Dropped);
                        }
                    }
                    self.slot = slot.min(63);
                }
            }
            ("EV_ABS", "ABS_MT_POSITION_X") => {
                self.fingers.entry(self.slot).or_default().last.0 = hex().map(|value| f64::from(value as i32))
            }
            ("EV_ABS", "ABS_MT_POSITION_Y") => {
                self.fingers.entry(self.slot).or_default().last.1 = hex().map(|value| f64::from(value as i32))
            }
            ("EV_ABS", "ABS_MT_TRACKING_ID") => {
                if let Some(id) = hex() {
                    let finger = self.fingers.entry(self.slot).or_default();
                    if id == u32::MAX {
                        if finger.started.is_some() {
                            finger.ended = Some(t);
                        }
                    } else {
                        let Some(rotation) = rotation().filter(|r| *r < 4) else {
                            finger.started = None;
                            finger.ended = None;
                            return vec![Input::UnknownRotation];
                        };
                        finger.rotation = rotation;
                        finger.started = Some(t);
                        finger.origin = None;
                        finger.ended = None;
                    }
                }
            }
            ("EV_KEY", "KEY_BACK" | "KEY_HOMEPAGE" | "KEY_HOME" | "KEY_APPSELECT" | "KEY_MENU")
                if val == "DOWN" =>
            {
                let name = match code {
                    "KEY_BACK" => "back",
                    "KEY_HOMEPAGE" | "KEY_HOME" => "home",
                    "KEY_MENU" => "menu",
                    _ => "recents",
                };
                out.push(Input::Key { t, name });
            }
            ("EV_SYN", "SYN_REPORT") => {
                for (&slot, finger) in &mut self.fingers {
                    if let (Some(t0), (Some(x), Some(y))) = (finger.started, finger.last) {
                        let x = ((x - self.ranges.min_x) / (self.ranges.max_x - self.ranges.min_x)).clamp(0.0, 1.0);
                        let y = ((y - self.ranges.min_y) / (self.ranges.max_y - self.ranges.min_y)).clamp(0.0, 1.0);
                        let (x, y) = match finger.rotation {
                            1 => (y, 1.0 - x), 2 => (1.0 - x, 1.0 - y), 3 => (1.0 - y, x), _ => (x, y),
                        };
                        if finger.origin.is_none() {
                            finger.origin = Some((x, y));
                            out.push(Input::Down { slot, t: t0, x, y, rotation: finger.rotation });
                        }
                        if let Some(t1) = finger.ended.take() {
                            let (x0, y0) = finger.origin.take().unwrap();
                            finger.started = None;
                            out.push(Input::Gesture {
                                slot,
                                gesture: Gesture { t0, t1, x0, y0, x1: x, y1: y },
                            });
                        }
                    } else if finger.ended.is_some() {
                        finger.started = None;
                        finger.ended = None;
                    }
                }
            }
            _ => {}
        }
        out
    }
}

/// Шаг записи.
#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub id: u32,
    /// Секунды от начала записи.
    pub t: f64,
    /// Вид: `tap`, `long`, `swipe`, `button`, `text`, `check`, `wait`.
    pub kind: String,
    pub v: Value,
    pub warn: Option<String>,
    /// `gesture`, `edit` или `check`.
    pub src: String,
    pub pkg: Option<String>,
    pub lua: String,
    pub problem: Option<String>,
}

impl Step {
    fn duration(&self) -> f64 {
        match self.kind.as_str() {
            "swipe" => num(&self.v, "duration").unwrap_or(0.3),
            "long" => num(&self.v, "hold").unwrap_or(0.8),
            "tap" => num(&self.v, "contact_duration").unwrap_or(0.05),
            "wait" => num(&self.v, "seconds").unwrap_or(0.0),
            _ => 0.0,
        }.max(0.0)
    }

    fn captured_touch(&self) -> bool {
        self.src == "gesture" && self.v["slot"].is_u64() && self.problem.is_none()
            && matches!(self.kind.as_str(), "tap" | "long" | "swipe")
    }

    fn json(&self) -> Value {
        json!({"id": self.id, "t": self.kind, "time": self.t, "v": self.v, "warn": self.warn,
            "src": self.src, "pkg": self.pkg, "lua": self.lua, "problem": self.problem})
    }
}

fn write_contacts(lua: &mut String, group: &[&Step], previous: &mut f64) -> Result<(), String> {
    let mut events = Vec::new();
    let mut slots = [f64::NEG_INFINITY; 10];
    for step in group {
        if step.kind == "button" {
            events.push((step.t, step.lua.as_str(), usize::MAX, 0.0, 0.0));
            continue;
        }
        let (finger, free_at) = slots.iter_mut().enumerate().find(|(_, until)| **until <= step.t)
            .ok_or("одновременно записано больше десяти касаний")?;
        let duration = step.duration();
        let end = step.t + duration;
        *free_at = end;
        let xy = |key| num(&step.v, key).ok_or_else(|| format!("нет координаты {key} у шага {}", step.id));
        let (x, y, ex, ey) = if step.kind == "swipe" {
            (xy("x1")?, xy("y1")?, xy("x2")?, xy("y2")?)
        } else {
            (xy("x")?, xy("y")?, xy("x")?, xy("y")?)
        };
        events.push((step.t, "down", finger, x, y));
        if step.kind == "swipe" {
            for i in 1..=8 {
                let k = f64::from(i) / 8.0;
                events.push((step.t + duration * k, "move", finger, x + (ex - x) * k, y + (ey - y) * k));
            }
        }
        events.push((end, "up", finger, ex, ey));
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));
    let delay = (*previous - group[0].t).max(0.0);
    for (time, phase, finger, x, y) in events {
        let time = time + delay;
        if time > *previous {
            lua.push_str(&format!("  sleep({})\n", n4(time - *previous)));
        }
        if finger == usize::MAX {
            lua.push_str(&format!("  {phase}\n"));
        } else {
            lua.push_str(&format!("  p:touch(\"{phase}\", {}, {}, {{finger = {finger}}})\n", n4(x), n4(y)));
        }
        *previous = time.max(*previous);
    }
    Ok(())
}

/// Строка Lua в двойных кавычках.
pub fn lua_str(s: &str) -> String {
    let mut o = String::from("\"");
    for c in s.chars() {
        match c {
            '\\' => o.push_str("\\\\"),
            '"' => o.push_str("\\\""),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            c if c.is_ascii_control() => o.push_str(&format!("\\{:03}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64)
}

fn n4(x: f64) -> String {
    let s = format!("{x:.4}");
    s.trim_end_matches('0').trim_end_matches('.').to_string()
}

/// Lua для шага: `Err` с причиной, если шаг не перевести.
pub fn step_lua(kind: &str, v: &Value) -> Result<String, String> {
    let need = |k: &str| num(v, k).ok_or_else(|| format!("нет поля {k}"));
    let target = v.get("target").filter(|target| !target.is_null());
    match kind {
        "tap" => match target {
            Some(t) => Ok(format!("click({})", target_lua(t)?)),
            None => {
                let hold = num(v, "contact_duration").map(|d| format!(", {{hold = {}}}", n4(d))).unwrap_or_default();
                Ok(format!("p:tap({}, {}{hold})", n4(need("x")?), n4(need("y")?)))
            }
        },
        "long" => Ok(format!(
            "p:tap({}, {}, {{hold = {}}})",
            n4(need("x")?),
            n4(need("y")?),
            n4(num(v, "hold").unwrap_or(0.8))
        )),
        "swipe" => Ok(format!(
            "p:swipe({}, {}, {}, {}, {{duration = {}}})",
            n4(need("x1")?),
            n4(need("y1")?),
            n4(need("x2")?),
            n4(need("y2")?),
            n4(num(v, "duration").unwrap_or(0.3))
        )),
        "button" => {
            let n = v.get("name").and_then(Value::as_str).ok_or("нет поля name")?;
            if crate::device::button_keycode(n).is_none() {
                return Err(format!("неизвестная кнопка {n}"));
            }
            Ok(format!("press({})", lua_str(n)))
        }
        "text" => {
            Ok(format!("type({})", lua_str(v.get("text").and_then(Value::as_str).ok_or("нет поля text")?)))
        }
        "check" => {
            let t = target.ok_or("нет поля target")?;
            Ok(format!("wait({})", target_lua(t)?))
        }
        "wait" => Ok(format!("sleep({})", n4(need("seconds")?))),
        other => Err(format!("этот шаг не перевести в Lua: вид {other}")),
    }
}

/// Цель поиска элемента: сначала resource-id, затем подпись и видимый текст.
pub fn element_target(e: &Value) -> Option<String> {
    let s = |k: &str| e.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    s("id").map(|i| format!("id:{i}")).or_else(|| s("desc").map(|d| format!("desc:{d}"))).or_else(|| {
        s("text").map(|text| {
            if text.contains('|')
                || text.trim() != text
                || ["id:", "desc:", "desc~", "text:", "~"].iter().any(|prefix| text.starts_with(prefix))
            {
                format!("text:{text}")
            } else {
                text.to_string()
            }
        })
    })
}

pub fn exact_target(element: &Value) -> Option<Value> {
    for key in ["id", "desc", "text"] {
        if let Some(value) = element[key].as_str().filter(|v| !v.is_empty()) {
            if value.contains('|') || value != value.trim() {
                return Some(json!({(key): value}));
            }
            break;
        }
    }
    element_target(element).map(Value::String)
}

fn target_lua(target: &Value) -> Result<String, String> {
    if let Some(text) = target.as_str().filter(|s| !s.is_empty()) {
        return Ok(lua_str(text));
    }
    if let Some(object) = target.as_object().filter(|o| o.len() == 1) {
        for key in ["text", "id", "desc"] {
            if let Some(value) = object.get(key).and_then(Value::as_str) {
                return Ok(format!("{{ {key} = {} }}", lua_str(value)));
            }
        }
    }
    Err("некорректная цель шага".into())
}

fn now_s() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

const MAX_RECORD_STEPS: usize = 4096;
const MAX_RECORD_BYTES: usize = 2 * 1024 * 1024;
const MAX_STEP_BYTES: usize = 32 * 1024;

/// Запись одного телефона.
pub struct Recording {
    pub status: &'static str,
    pub steps: Vec<Step>,
    next_id: u32,
    step_bytes: usize,
    edited_prefix: usize,
    pub busy: u32,
    pub notice: Option<String>,
    pub foreground: Option<String>,
    pub started_at: u64,
    pub app: Option<String>,
    screens: HashMap<u32, Vec<Value>>,
    next_screen: u32,
}

impl Recording {
    pub fn new() -> Self {
        Self {
            status: "recording",
            steps: Vec::new(),
            next_id: 1,
            step_bytes: 0,
            edited_prefix: 0,
            busy: 0,
            notice: None,
            foreground: None,
            started_at: now_s(),
            app: None,
            screens: HashMap::new(),
            next_screen: 1,
        }
    }

    pub fn add(
        &mut self,
        t: f64,
        kind: &str,
        v: Value,
        src: &str,
        pkg: Option<String>,
        warn: Option<String>,
    ) -> Result<u32, String> {
        let id = self.next_id;
        let next = id.checked_add(1).ok_or("закончились идентификаторы шагов")?;
        let (lua, problem) = match step_lua(kind, &v) {
            Ok(l) => (l, None),
            Err(e) => (String::new(), Some(e)),
        };
        let step = Step { id, t, kind: kind.into(), v, warn, src: src.into(), pkg, lua, problem };
        let bytes = step.json().to_string().len();
        if bytes > MAX_STEP_BYTES || self.step_bytes + bytes > MAX_RECORD_BYTES || self.steps.len() >= MAX_RECORD_STEPS {
            return Err("достигнут предел размера записи".into());
        }
        if self.app.is_none() { self.app = step.pkg.clone(); }
        self.next_id = next;
        self.step_bytes += bytes;
        self.steps.push(step);
        Ok(id)
    }

    /// Правка: шаги из `list` заменяют текущие; `id: 0` новый шаг, не названный `id` удалён,
    /// у шага с новыми `t`/`v` Lua строится заново.
    pub fn set_steps(&mut self, list: &[Value]) -> Result<(), String> {
        if list.len() > MAX_RECORD_STEPS { return Err("слишком много шагов записи".into()); }
        let mut bytes = 0;
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut next_id = self.next_id;
        for s in list {
            let id = s.get("id").and_then(Value::as_u64).and_then(|id| u32::try_from(id).ok()).ok_or("недопустимый id шага")?;
            let kind = s.get("t").and_then(Value::as_str).ok_or("шаг без t (вид)")?.to_string();
            let v = s.get("v").cloned().unwrap_or(Value::Null);
            let warn = s.get("warn").and_then(Value::as_str).map(str::to_string);
            let src = s.get("src").and_then(Value::as_str).unwrap_or("edit").to_string();
            let pkg = s.get("pkg").and_then(Value::as_str).map(str::to_string);
            let time = s.get("time").and_then(Value::as_f64);
            let old = self.steps.iter().find(|o| o.id == id && id != 0);
            let new_id = if id == 0 {
                let n = next_id;
                next_id = next_id.checked_add(1).ok_or("закончились идентификаторы шагов")?;
                n
            } else if old.is_some() {
                id
            } else {
                return Err(format!("нет шага {id}"));
            };
            if !seen.insert(new_id) {
                return Err(format!("повторный id шага {new_id}"));
            }
            let (lua, problem) = match old {
                Some(o) if o.kind == kind && o.v == v => (o.lua.clone(), o.problem.clone()),
                _ => match step_lua(&kind, &v) {
                    Ok(l) => (l, None),
                    Err(e) => (String::new(), Some(e)),
                },
            };
            let t =
                time.or(old.map(|o| o.t)).unwrap_or_else(|| out.last().map(|s: &Step| s.t).unwrap_or(0.0));
            let step = Step { id: new_id, t, kind, v, warn, src, pkg, lua, problem };
            let size = step.json().to_string().len();
            bytes += size;
            if size > MAX_STEP_BYTES || bytes > MAX_RECORD_BYTES {
                return Err("достигнут предел размера записи".into());
            }
            out.push(step);
        }
        self.next_id = next_id;
        self.step_bytes = bytes;
        self.edited_prefix = out.len();
        self.steps = out;
        Ok(())
    }

    /// Запомнить снимок экрана для выбора проверки; возвращает номер снимка.
    pub fn remember_screen(&mut self, elements: Vec<Value>) -> u32 {
        let n = self.next_screen;
        self.next_screen += 1;
        self.screens.insert(n, elements);
        self.screens.retain(|k, _| *k + 5 > n);
        n
    }

    pub fn screen_element(&self, num: u32, idx: usize) -> Result<&Value, String> {
        self.screens
            .get(&num)
            .ok_or_else(|| format!("нет снимка экрана {num}"))?
            .get(idx)
            .ok_or_else(|| format!("в снимке {num} нет элемента {idx}"))
    }

    pub fn snapshot(&self, phone: u32) -> Value {
        self.page(phone, 0, self.steps.len())
    }

    pub fn page(&self, phone: u32, offset: usize, limit: usize) -> Value {
        let offset = offset.min(self.steps.len());
        let end = offset.saturating_add(limit).min(self.steps.len());
        let app = self.app.clone();
        json!({
            "phone": phone,
            "status": self.status,
            "steps": self.steps[offset..end].iter().map(Step::json).collect::<Vec<_>>(),
            "offset": offset, "total": self.steps.len(), "next": (end < self.steps.len()).then_some(end),
            "busy": self.busy > 0,
            "notice": self.notice,
            "foreground": self.foreground,
            "started_at": self.started_at,
            "app": app,
            "default_name": format!("Запись {}", app.as_deref().unwrap_or("сценарий")),
        })
    }

    /// Готовый сценарий. `problem`: первый шаг, который не перевёлся (такие шаги в Lua пропускаются).
    pub fn script(&self, name: &str, origin: &str) -> (String, Option<String>) {
        let mut lua = String::new();
        for l in origin.lines() {
            lua.push_str(&format!("-- {l}\n"));
        }
        lua.push_str(&format!(
            "test({}, function()\n  local p = phones()[1]\n  use(p and p.id)\n",
            lua_str(name)
        ));
        let mut problem = None;
        let mut prev = 0.0;
        let mut steps: Vec<_> = self.steps.iter().collect();
        // Контакты поступают в момент отпускания. Внутри участка записи восстанавливаем порядок нажатий.
        let mut start = self.edited_prefix;
        while start < steps.len() {
            let end = start + steps[start..].iter().take_while(|s| s.src == "gesture").count();
            steps[start..end].sort_by(|a, b| a.t.total_cmp(&b.t));
            start = end.saturating_add(1);
        }
        let mut index = 0;
        while index < steps.len() {
            let s = steps[index];
            index += 1;
            if s.captured_touch() {
                let mut end = s.t + s.duration();
                let first = index - 1;
                while index < steps.len() && index != self.edited_prefix
                    && steps[index - 1].t <= steps[index].t && steps[index].t < end
                    && (steps[index].captured_touch() || (steps[index].src == "gesture" && steps[index].kind == "button" && steps[index].problem.is_none())) {
                    end = end.max(steps[index].t + steps[index].duration());
                    index += 1;
                }
                if index > first + 1 {
                    if let Err(error) = write_contacts(&mut lua, &steps[first..index], &mut prev) {
                        problem.get_or_insert(error);
                    }
                    continue;
                }
            }
            if let Some(pr) = &s.problem {
                problem.get_or_insert_with(|| format!("шаг {}: {pr}", s.id));
                continue;
            }
            let gap = s.t - prev;
            let target = (s.kind == "tap").then(|| s.v.get("target").and_then(|v| target_lua(v).ok())).flatten();
            if s.kind != "wait" && s.src == "gesture" && gap >= 0.6 {
                if let Some(target) = target {
                    lua.push_str(&format!("  click({}, {})\n", target, n4(gap.clamp(5.0, 600.0))));
                    prev = prev.max(s.t) + s.duration();
                    continue;
                }
                lua.push_str(&format!("  sleep({})\n", n4(gap)));
            }
            prev = prev.max(s.t) + s.duration();
            lua.push_str(&format!("  {}\n", s.lua));
        }
        lua.push_str("end)\n");
        (lua, problem)
    }
}

impl Default for Recording {
    fn default() -> Self {
        Self::new()
    }
}

/// Касание → вид и параметры шага.
pub fn gesture_step(g: &Gesture) -> (&'static str, Value) {
    let dist = ((g.x1 - g.x0).powi(2) + (g.y1 - g.y0).powi(2)).sqrt();
    let dur = (g.t1 - g.t0).max(0.0);
    if dist < 0.02 {
        if dur >= 0.5 {
            ("long", json!({"x": g.x0, "y": g.y0, "hold": (dur * 100.0).round() / 100.0}))
        } else {
            ("tap", json!({"x": g.x0, "y": g.y0}))
        }
    } else {
        (
            "swipe",
            json!({"x1": g.x0, "y1": g.y0, "x2": g.x1, "y2": g.y1, "duration": ((dur.max(0.05)) * 100.0).round() / 100.0}),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_TRACKING_ID   00000007
[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_POSITION_X    00000200
[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_POSITION_Y    00000400
[  100.000000] /dev/input/event3: EV_SYN       SYN_REPORT           00000000
[  100.080000] /dev/input/event3: EV_ABS       ABS_MT_POSITION_Y    00000402
[  100.080000] /dev/input/event3: EV_SYN       SYN_REPORT           00000000
[  100.100000] /dev/input/event3: EV_ABS       ABS_MT_TRACKING_ID   ffffffff
[  100.100000] /dev/input/event3: EV_SYN       SYN_REPORT           00000000
[  102.000000] /dev/input/event2: EV_KEY       KEY_BACK             DOWN
";

    fn tracker() -> Tracker {
        Tracker::new(Ranges { min_x: 0.0, min_y: 0.0, max_x: 1000.0, max_y: 2000.0 })
    }

    #[test]
    fn ranges_come_from_getevent_pl() {
        let out = "  ABS (0003):\n    ABS_MT_POSITION_X     : value 0, min 0, max 1079, fuzz 0, flat 0, resolution 0\n    ABS_MT_POSITION_Y     : value 0, min 0, max 2411, fuzz 0, flat 0, resolution 0\n";
        assert_eq!(parse_ranges(out), Some(Ranges { min_x: 0.0, min_y: 0.0, max_x: 1079.0, max_y: 2411.0 }));
        assert_eq!(parse_ranges("нет"), None);
    }

    #[test]
    fn getevent_lines_become_down_gesture_and_key() {
        let mut t = tracker();
        let all: Vec<Input> = SAMPLE.lines().flat_map(|l| t.feed(l)).collect();
        assert!(
            matches!(all[0], Input::Down { x, y, .. } if (x - 0.512).abs() < 1e-9 && (y - 0.512).abs() < 1e-9),
            "{all:?}"
        );
        let Input::Gesture { gesture: g, .. } = &all[1] else { panic!("{all:?}") };
        assert!((g.t1 - g.t0 - 0.1).abs() < 1e-9);
        let (kind, v) = gesture_step(g);
        assert_eq!(kind, "tap");
        assert_eq!(step_lua(kind, &v).unwrap(), "p:tap(0.512, 0.512)");
        assert_eq!(all[2], Input::Key { t: 102.0, name: "back" });
    }

    #[test]
    fn different_touch_slots_keep_their_own_coordinates() {
        let mut tracker = tracker();
        let steps = [
            ("ABS_MT_SLOT", "00000000"),
            ("ABS_MT_TRACKING_ID", "000000aa"),
            ("ABS_MT_POSITION_X", "00000064"),
            ("ABS_MT_POSITION_Y", "000000c8"),
            ("ABS_MT_SLOT", "00000001"),
            ("ABS_MT_TRACKING_ID", "000000bb"),
            ("ABS_MT_POSITION_X", "00000384"),
            ("ABS_MT_POSITION_Y", "00000708"),
            ("SYN_REPORT", "00000000"),
            ("ABS_MT_TRACKING_ID", "ffffffff"),
            ("SYN_REPORT", "00000000"),
            ("ABS_MT_SLOT", "00000000"),
            ("ABS_MT_TRACKING_ID", "ffffffff"),
            ("SYN_REPORT", "00000000"),
        ];
        let mut gestures = Vec::new();
        for (index, (code, value)) in steps.into_iter().enumerate() {
            let event = if code == "SYN_REPORT" { "EV_SYN" } else { "EV_ABS" };
            for input in tracker.feed(&format!("[{index}.0] /dev/input/event3: {event} {code} {value}")) {
                if let Input::Gesture { slot, gesture } = input {
                    gestures.push((slot, gesture.x0, gesture.y0));
                }
            }
        }
        assert_eq!(gestures, vec![(1, 0.9, 0.9), (0, 0.1, 0.1)]);
        assert!(touchscreen(
            "add device 1: /dev/input/event0\nABS_MT_POSITION_X : max 1000,\nABS_MT_POSITION_Y : max 2000,"
        )
        .unwrap_err()
        .contains("Protocol B"));
    }

    #[test]
    fn recorded_target_uses_id_and_waits_for_the_element() {
        let target =
            element_target(&json!({"id": "com.a:id/ok", "text": "обновляемый текст", "desc": "Подпись"}))
                .unwrap();
        assert_eq!(target, "id:com.a:id/ok");
        let mut record = Recording::new();
        record.add(18.0, "tap", json!({"target": target}), "gesture", None, None).unwrap();
        let (lua, problem) = record.script("demo", "");
        assert!(problem.is_none());
        assert!(lua.contains("click(\"id:com.a:id/ok\", 18)"));
        assert!(!lua.contains("sleep(5)"));
    }

    #[test]
    fn gestures_classify_as_tap_long_swipe() {
        let g = |t1: f64, x1: f64| Gesture { t0: 0.0, t1, x0: 0.5, y0: 0.5, x1, y1: 0.5 };
        assert_eq!(gesture_step(&g(0.1, 0.5)).0, "tap");
        assert_eq!(gesture_step(&g(0.9, 0.5)).0, "long");
        assert_eq!(gesture_step(&g(0.3, 0.9)).0, "swipe");
    }

    #[test]
    fn lua_is_built_quoted_and_problems_are_reported() {
        assert_eq!(
            step_lua("tap", &json!({"x": 0.1, "y": 0.2, "target": "Войти \"в\" кабинет"})).unwrap(),
            "click(\"Войти \\\"в\\\" кабинет\")"
        );
        assert_eq!(step_lua("button", &json!({"name": "back"})).unwrap(), "press(\"back\")");
        assert_eq!(step_lua("check", &json!({"target": "id:ok"})).unwrap(), "wait(\"id:ok\")");
        assert!(step_lua("swipe", &json!({"x1": 0.1})).is_err());
        assert!(step_lua("mouse", &json!({})).unwrap_err().contains("не перевести"));
        assert_eq!(element_target(&json!({"text": "", "desc": "Ring", "id": ""})), Some("desc:Ring".into()));
        assert_eq!(
            element_target(&json!({"text": "", "desc": "", "id": "com.a:id/go"})),
            Some("id:com.a:id/go".into())
        );
    }

    #[test]
    fn steps_are_edited_removed_added_and_the_script_is_assembled() {
        let mut r = Recording::new();
        let a = r.add(1.0, "tap", json!({"x": 0.5, "y": 0.5}), "gesture", Some("com.a".into()), None).unwrap();
        let b = r.add(3.0, "button", json!({"name": "back"}), "gesture", None, None).unwrap();
        let c = r.add(4.0, "swipe", json!({"x1": 0.5}), "gesture", None, None).unwrap();
        assert!(r.steps[2].problem.is_some());
        r.set_steps(&[
            json!({"id": a, "t": "tap", "v": {"x": 0.5, "y": 0.5, "target": "Войти"}, "src": "gesture", "pkg": "com.a"}),
            json!({"id": 0, "t": "check", "v": {"target": "Кабинет"}, "src": "check"}),
            json!({"id": b, "t": "button", "v": {"name": "back"}, "src": "gesture"}),
        ])
        .unwrap();
        assert_eq!(r.steps.len(), 3, "шаг {c} удалён");
        assert_eq!(r.steps[0].lua, "click(\"Войти\")");
        assert_eq!(r.steps[1].id, 4);
        assert!(r.set_steps(&[json!({"id": 99, "t": "tap", "v": {}})]).is_err());
        let (lua, problem) = r.script("Вход", "из теста");
        assert!(problem.is_none());
        assert!(lua.starts_with("-- из теста\ntest(\"Вход\", function()"), "{lua}");
        assert!(lua.contains("  click(\"Войти\", 5)\n") && lua.contains("  wait(\"Кабинет\")\n"), "{lua}");
        assert!(lua.ends_with("end)\n"));
        let snap = r.snapshot(1);
        assert_eq!(snap["status"], "recording");
        assert_eq!(snap["steps"][0]["lua"], "click(\"Войти\")");
        assert_eq!(snap["app"], "com.a");
    }

    #[test]
    fn screens_are_remembered_for_checks() {
        let mut r = Recording::new();
        let n = r.remember_screen(vec![json!({"text": "A"}), json!({"text": "B"})]);
        assert_eq!(r.screen_element(n, 1).unwrap()["text"], "B");
        assert!(r.screen_element(n, 5).is_err());
        assert!(r.screen_element(99, 0).is_err());
    }
}
