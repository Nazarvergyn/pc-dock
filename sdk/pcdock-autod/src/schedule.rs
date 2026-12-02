//! Расписание: сценарии и цепочки по времени. Хранится в `schedules.json` в папке данных и переживает перезапуск демона.
//!
//! Правило (`rule`): `{"every": секунды}`; `{"daily": "ЧЧ:ММ", "days": [1..7], "utc_offset_min": смещение}` (дни: 1 понедельник, …, 7 воскресенье,
//! по умолчанию все; время в поясе со смещением от UTC); `{"at": время_в_мс}` один раз.
//! Цель (`target`): `{"script": id, "args"?, "phones"?}` или `{"chain": описание_цепочки}`.
//! `skip_if_running` (по умолчанию да): не запускать, пока предыдущий запуск того же расписания не закончился.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fs, io};

use jiff::civil::Time;
use jiff::tz::{AmbiguousOffset, TimeZone};
use jiff::{Span, Timestamp};
use serde_json::{json, Value};

use crate::chains::{parse_spec, Chains};
use crate::runs::Runs;

const DAY_MS: i64 = 86_400_000;
const MAX_SCHEDULES: usize = 256;

pub fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

#[derive(Clone, Debug, PartialEq)]
pub enum Rule {
    Every { secs: u64 },
    Daily { minute: u32, days: Vec<u8>, utc_offset_min: i32 },
    Zoned { minute: u32, days: Vec<u8>, time_zone: TimeZone },
    At { ms: u64 },
}

pub fn parse_rule(v: &Value) -> Result<Rule, String> {
    if let Some(secs) = v["every"].as_u64() {
        if secs.checked_mul(1000).is_none() {
            return Err("every: интервал слишком велик".into());
        }
        if secs < 10 {
            return Err("every: не меньше 10 секунд".into());
        }
        return Ok(Rule::Every { secs });
    }
    if let Some(at) = v["daily"].as_str() {
        let (h, m) = at.split_once(':').ok_or("daily: формат ЧЧ:ММ")?;
        let (h, m): (u32, u32) =
            (h.parse().map_err(|_| "daily: формат ЧЧ:ММ")?, m.parse().map_err(|_| "daily: формат ЧЧ:ММ")?);
        if h > 23 || m > 59 {
            return Err("daily: время вне суток".into());
        }
        let days: Vec<u8> = match v["days"].as_array() {
            Some(a) => a.iter().map(|x| x.as_u64().and_then(|n| u8::try_from(n).ok()).unwrap_or(0)).collect(),
            None => (1..=7).collect(),
        };
        if days.is_empty() || days.iter().any(|d| !(1..=7).contains(d)) {
            return Err("days: числа от 1 (понедельник) до 7 (воскресенье)".into());
        }
        if !v["time_zone"].is_null() {
            if !v["utc_offset_min"].is_null() {
                return Err("выберите time_zone или utc_offset_min".into());
            }
            let time_zone = v["time_zone"]
                .as_str()
                .and_then(|name| TimeZone::get(name).ok())
                .ok_or("time_zone: нужен часовой пояс IANA")?;
            return Ok(Rule::Zoned { minute: h * 60 + m, days, time_zone });
        }
        let off = v["utc_offset_min"].as_i64().unwrap_or(0);
        if !(-14 * 60..=14 * 60).contains(&off) {
            return Err("utc_offset_min: от -840 до 840".into());
        }
        return Ok(Rule::Daily { minute: h * 60 + m, days, utc_offset_min: off as i32 });
    }
    if let Some(ms) = v["at"].as_u64() {
        return Ok(Rule::At { ms });
    }
    Err("rule: every, daily или at".into())
}

/// Ближайший запуск строго после `after_ms` (для `every` от `after_ms`).
pub fn next_after(rule: &Rule, after_ms: u64) -> Option<u64> {
    match rule {
        Rule::Every { secs } => after_ms.checked_add(secs.checked_mul(1000)?),
        Rule::At { ms } => (*ms > after_ms).then_some(*ms),
        Rule::Daily { minute, days, utc_offset_min } => {
            let off = *utc_offset_min as i64 * 60_000;
            let after = i64::try_from(after_ms).ok()?.checked_add(off)?;
            let local = after;
            let day0 = local.div_euclid(DAY_MS);
            for d in day0..=day0 + 7 {
                // 1970-01-01 был четвергом: понедельник = 1
                let weekday = ((d + 3).rem_euclid(7) + 1) as u8;
                if !days.contains(&weekday) {
                    continue;
                }
                let cand = d.checked_mul(DAY_MS)?.checked_add(*minute as i64 * 60_000)?;
                if cand > local {
                    return u64::try_from(cand.checked_sub(off)?).ok();
                }
            }
            None
        }
        Rule::Zoned { minute, days, time_zone } => {
            let after = Timestamp::from_millisecond(i64::try_from(after_ms).ok()?).ok()?;
            let day = time_zone.to_datetime(after).date();
            let time = Time::new(i8::try_from(minute / 60).ok()?, (minute % 60) as i8, 0, 0).ok()?;
            // Следующая неделя тоже может попасть в пропущенный местный час.
            for offset in 0..=14 {
                let date = day.checked_add(Span::new().days(offset)).ok()?;
                if !days.contains(&(date.weekday().to_monday_one_offset() as u8)) {
                    continue;
                }
                let local = time_zone.to_ambiguous_timestamp(date.to_datetime(time));
                if matches!(local.offset(), AmbiguousOffset::Gap { .. }) {
                    continue; // В день перевода часов этого местного времени нет.
                }
                let candidate = local.earlier().ok()?;
                if candidate > after {
                    return u64::try_from(candidate.as_millisecond()).ok();
                }
            }
            None
        }
    }
}

fn advance_due(rule: &Rule, due: u64, now: u64) -> Option<u64> {
    if due > now {
        return Some(due);
    }
    if let Rule::Every { secs } = rule {
        let step = secs.checked_mul(1000)?;
        let missed = (now - due) / step;
        return due.checked_add(missed.checked_add(1)?.checked_mul(step)?);
    }
    next_after(rule, now)
}

#[derive(Clone, Debug)]
pub struct Schedule {
    pub id: String,
    pub name: String,
    pub rule_json: Value,
    pub rule: Rule,
    pub target: Value,
    pub enabled: bool,
    pub skip_if_running: bool,
    pub next_ms: Option<u64>,
    pub last_ms: Option<u64>,
    pub last_status: Option<String>,
    running: Vec<Arc<Mutex<Option<(u64, String)>>>>,
}

impl Schedule {
    pub fn to_json(&self) -> Value {
        json!({"schedule": self.id, "name": self.name, "rule": self.rule_json, "target": self.target,
               "enabled": self.enabled, "skip_if_running": self.skip_if_running,
               "next": self.next_ms, "last": self.last_ms, "last_status": self.last_status})
    }

    fn stored(&self) -> Value {
        json!({"id": self.id, "name": self.name, "rule": self.rule_json, "target": self.target,
               "enabled": self.enabled, "skip_if_running": self.skip_if_running, "last": self.last_ms, "next": self.next_ms, "last_status": self.last_status})
    }
}

pub struct Scheduler {
    file: PathBuf,
    runs: Arc<Runs>,
    chains: Arc<Chains>,
    items: Mutex<Vec<Schedule>>,
}

fn check_target(t: &Value) -> Result<(), String> {
    if t.to_string().len() > 256 * 1024 {
        return Err("цель расписания превышает 256 КиБ".into());
    }
    if t["script"].is_string() && t["chain"].is_object() {
        return Err("задайте одну цель расписания".into());
    }
    if t["script"].is_string() {
        return crate::runs::parse_phones(t.get("phones"), Some(&mut Vec::new())).map(|_| ());
    }
    if t["chain"].is_object() {
        return parse_spec(&t["chain"]).map(|_| ());
    }
    Err("target: {script} или {chain}".into())
}

impl Scheduler {
    pub fn new(data: &std::path::Path, runs: Arc<Runs>, chains: Arc<Chains>) -> Result<Arc<Self>, String> {
        let file = data.join("schedules.json");
        let items = load_items(&file, now_ms())?;
        Ok(Arc::new(Self { file, runs, chains, items: Mutex::new(items) }))
    }

    fn save(&self, items: &[Schedule]) -> Result<(), String> {
        let list: Vec<Value> = items.iter().map(Schedule::stored).collect();
        let temp = self.file.with_extension("json.tmp");
        fs::write(&temp, serde_json::to_vec_pretty(&list).map_err(|e| e.to_string())?)
            .and_then(|()| fs::rename(temp, &self.file))
            .map_err(|e| format!("{}: {e}", self.file.display()))
    }

    pub fn list(&self) -> Vec<Value> {
        self.items.lock().unwrap().iter().map(Schedule::to_json).collect()
    }

    pub fn page(&self, offset: usize, limit: usize) -> Result<Value, String> {
        let items = self.items.lock().unwrap();
        let mut page = Vec::new();
        let mut bytes = 0;
        let start = offset.min(items.len());
        for item in items.iter().skip(start).take(limit) {
            let value = item.to_json();
            let size = value.to_string().len() + 1;
            if bytes + size > pcdock_net::MAX_JSON_PACKET - 1024 {
                if page.is_empty() { return Err(format!("расписание {} слишком велико для выдачи", item.id)); }
                break;
            }
            bytes += size;
            page.push(value);
        }
        let end = start + page.len();
        Ok(json!({"ev":"Schedules","schedules":page,"total":items.len(),"next":(end < items.len()).then_some(end)}))
    }

    fn check_stable_phones(target: &Value) -> Result<(), String> {
        let entries: Vec<&Value> = if let Some(steps) = target["chain"]["steps"].as_array() {
            steps.iter().collect()
        } else {
            vec![target]
        };
        if entries.iter().any(|entry| entry["phones"].as_array()
            .is_some_and(|phones| phones.iter().any(|phone| !phone.is_string())))
        {
            return Err("для расписания задайте телефоны серийными номерами".into());
        }
        Ok(())
    }

    /// Создаёт расписание (`id` пуст) или заменяет существующее.
    pub fn put(&self, id: Option<&str>, msg: &Value) -> Result<String, String> {
        let rule = parse_rule(&msg["rule"])?;
        check_target(&msg["target"])?;
        Self::check_stable_phones(&msg["target"])?;
        let mut items = self.items.lock().unwrap();
        let id = match id {
            Some(i) if items.iter().any(|s| s.id == i) => i.to_string(),
            Some(i) => return Err(format!("нет расписания {i}")),
            None => {
                if items.len() >= MAX_SCHEDULES {
                    return Err("достигнут предел числа расписаний".into());
                }
                let now = now_ms();
                (0..).map(|n| format!("s{now:x}-{n:x}")).find(|id| items.iter().all(|s| s.id != *id)).unwrap()
            }
        };
        let previous = items.iter().find(|s| s.id == id);
        let item = Schedule {
            id: id.clone(),
            name: msg["name"].as_str().unwrap_or("расписание").to_string(),
            next_ms: next_after(&rule, now_ms()),
            rule_json: msg["rule"].clone(),
            rule,
            target: msg["target"].clone(),
            enabled: msg["enabled"].as_bool().unwrap_or(true),
            skip_if_running: msg["skip_if_running"].as_bool().unwrap_or(true),
            last_ms: previous.and_then(|s| s.last_ms),
            last_status: previous.and_then(|s| s.last_status.clone()),
            running: previous.map(|s| s.running.clone()).unwrap_or_default(),
        };
        if item.to_json().to_string().len() > pcdock_net::MAX_JSON_PACKET - 2048 {
            return Err("расписание превышает предел размера ответа".into());
        }
        let mut updated = items.clone();
        updated.retain(|s| s.id != id);
        updated.push(item);
        self.save(&updated)?;
        *items = updated;
        Ok(id)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let mut items = self.items.lock().unwrap();
        let mut updated = items.clone();
        updated.retain(|s| s.id != id);
        if items.len() == updated.len() {
            return Err(format!("нет расписания {id}"));
        }
        self.save(&updated)?;
        *items = updated;
        Ok(())
    }

    /// Запускает то, что подошло ко времени `now`. Возвращает номера запущенных прогонов и цепочек.
    pub fn tick(&self, now: u64) -> Vec<String> {
        let mut started = Vec::new();
        let mut changed = false;
        let mut items = self.items.lock().unwrap();
        for s in items.iter_mut() {
            // Закончившийся запуск запоминаем как последний итог.
            let mut last_status = None;
            s.running.retain(|finished| {
                if let Some((_, status)) = finished.lock().unwrap().as_ref() {
                    last_status = Some(status.clone());
                    changed = true;
                    false
                } else {
                    true
                }
            });
            if let Some(status) = last_status {
                if s.running.is_empty() {
                    s.last_status = Some(status);
                }
            }
            let Some(due) = s.next_ms else { continue };
            if !s.enabled || due > now {
                continue;
            }
            // Пропущенные интервалы не наверстываем, но сохраняем исходное плановое время.
            s.next_ms = advance_due(&s.rule, due, now);
            changed = true;
            if s.skip_if_running && !s.running.is_empty() {
                continue;
            }
            let launched = if let Err(error) = Self::check_stable_phones(&s.target) {
                Err(error)
            } else if let Some(script) = s.target["script"].as_str() {
                let args = if s.target["args"].is_null() { json!({}) } else { s.target["args"].clone() };
                let mut serials = Vec::new();
                crate::runs::parse_phones(s.target.get("phones"), Some(&mut serials))
                    .and_then(|phones| self.runs.start_with(script, phones, args, None, None,
                        crate::runs::RunOptions { serials, ..Default::default() }))
                    .map(|r| (r.id.clone(), r.finished.clone()))
            } else {
                parse_spec(&s.target["chain"])
                    .and_then(|spec| self.chains.start(spec))
                    .map(|c| (c.id.clone(), c.finished.clone()))
            };
            s.last_ms = Some(now);
            match launched {
                Ok((id, finished)) => {
                    started.push(id);
                    s.running.push(finished);
                    s.last_status = Some("running".into());
                }
                Err(e) => s.last_status = Some(format!("не запущено: {e}")),
            }
        }
        if changed {
            if let Err(e) = self.save(&items) {
                log::warn!("не удалось сохранить расписания: {e}");
            }
        }
        started
    }

    /// Поток, который раз в `every` секунд вызывает `tick`.
    pub fn spawn(
        self: &Arc<Self>,
        every: std::time::Duration,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let me = self.clone();
        let (stop, stopped) = std::sync::mpsc::channel();
        let worker = std::thread::Builder::new()
            .name("scheduler".into())
            .spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = stopped.recv_timeout(every) {
                    me.tick(now_ms());
                }
            })
            .expect("не встал поток расписания");
        (stop, worker)
    }
}

fn load_items(file: &std::path::Path, now: u64) -> Result<Vec<Schedule>, String> {
    let error = |e: io::Error| format!("{}: {e}", file.display());
    let text = match fs::read(file) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(error(e)),
    };
    let list: Vec<Value> = match serde_json::from_slice(&text) {
        Ok(list) => list,
        Err(e) => {
            let mut bad = file.with_extension("json.bad");
            if bad.exists() {
                bad = file.with_extension(format!("json.{}.bad", now_ms()));
            }
            if let Err(rename_error) = fs::rename(file, &bad) {
                log::warn!("{}: {e}; не удалось сохранить повреждённый файл: {rename_error}", file.display());
            } else {
                log::warn!("{}: {e}; повреждённый файл сохранён как {}", file.display(), bad.display());
            }
            return Ok(Vec::new());
        }
    };
    let mut items: Vec<Schedule> = Vec::new();
    for (index, v) in list.iter().enumerate() {
        let result = (|| -> Result<Schedule, String> {
            let rule = parse_rule(&v["rule"])?;
            check_target(&v["target"])?;
            let id = v["id"].as_str().filter(|id| !id.is_empty()).ok_or("нет идентификатора")?;
            if items.iter().any(|item| item.id == id) {
                return Err("повторный идентификатор".into());
            }
            let last = v["last"].as_u64();
            let next = v["next"]
                .as_u64()
                .or_else(|| {
                    if let (Rule::Every { .. }, Some(last)) = (&rule, last) {
                        next_after(&rule, last)
                    } else {
                        next_after(&rule, now)
                    }
                })
                .and_then(|due| advance_due(&rule, due, now));
            Ok(Schedule {
                id: id.to_string(),
                name: v["name"].as_str().unwrap_or("расписание").to_string(),
                next_ms: next,
                rule_json: v["rule"].clone(),
                rule,
                target: v["target"].clone(),
                enabled: v["enabled"].as_bool().unwrap_or(true),
                skip_if_running: v["skip_if_running"].as_bool().unwrap_or(true),
                last_ms: last,
                last_status: v["last_status"].as_str().map(|status| {
                    if status == "running" { "interrupted".into() } else { status.to_owned() }
                }),
                running: Vec::new(),
            })
        })();
        match result {
            Ok(item) if items.len() < MAX_SCHEDULES => items.push(item),
            Ok(_) => {
                log::warn!("{}: достигнут предел числа расписаний", file.display());
                break;
            }
            Err(e) => log::warn!("{}: расписание {} пропущено: {e}", file.display(), index + 1),
        }
    }
    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;

    // 2026-11-12 (четверг) 00:00:00 UTC
    const THU: u64 = 1_794_441_600_000;

    #[test]
    fn corrupt_schedule_file_is_preserved_and_bad_rows_do_not_hide_good_ones() {
        let (_, dir) = crate::history::create_entry(&std::env::temp_dir(), 's').unwrap();
        let path = dir.join("schedules.json");
        fs::write(&path, b"[incomplete").unwrap();
        assert!(load_items(&path, THU).unwrap().is_empty());
        assert_eq!(fs::read(path.with_extension("json.bad")).unwrap(), b"[incomplete");
        let list = json!([
            {"id": "bad", "rule": {"every": 1}, "target": {"script": "a"}},
            {"id": "good", "rule": {"every": 10}, "target": {"script": "a"}, "next": THU + 2000}
        ]);
        fs::write(&path, list.to_string()).unwrap();
        let survived = load_items(&path, THU + 3000).unwrap();
        assert_eq!(survived.len(), 1);
        assert_eq!(survived[0].id, "good");
        assert_eq!(survived[0].next_ms, Some(THU + 12_000));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interval_keeps_its_phase_and_daily_rule_observes_dst() {
        let interval = Rule::Every { secs: 10 };
        assert_eq!(advance_due(&interval, THU, THU + 23_000), Some(THU + 30_000));
        let utc = |s: &str| s.parse::<Timestamp>().unwrap().as_millisecond() as u64;
        let daily = parse_rule(&json!({"daily": "09:00", "time_zone": "Europe/Berlin"})).unwrap();
        assert_eq!(next_after(&daily, utc("2026-03-28T10:00:00Z")), Some(utc("2026-03-29T07:00:00Z")));
        let repeated = parse_rule(&json!({"daily": "02:30", "time_zone": "Europe/Berlin"})).unwrap();
        assert_eq!(next_after(&repeated, utc("2026-03-29T00:00:00Z")), Some(utc("2026-03-30T00:30:00Z")));
        assert_eq!(next_after(&repeated, utc("2026-10-25T00:00:00Z")), Some(utc("2026-10-25T00:30:00Z")));
        assert_eq!(next_after(&repeated, utc("2026-10-25T00:31:00Z")), Some(utc("2026-10-26T01:30:00Z")));
    }

    #[test]
    fn rules_are_parsed() {
        assert_eq!(parse_rule(&json!({"every": 60})).unwrap(), Rule::Every { secs: 60 });
        assert!(parse_rule(&json!({"every": 1})).is_err());
        assert!(parse_rule(&json!({"daily": "25:00"})).is_err());
        assert!(parse_rule(&json!({"daily": "09:00", "days": [8]})).is_err());
        assert!(parse_rule(&json!({})).is_err());
    }

    #[test]
    fn daily_rule_respects_days_and_offset() {
        // каждый день в 09:30 UTC: от полуночи четверга это тот же день
        let r = parse_rule(&json!({"daily": "09:30"})).unwrap();
        assert_eq!(next_after(&r, THU), Some(THU + (9 * 60 + 30) * 60_000));
        // после 09:30 следующий запуск завтра
        assert_eq!(
            next_after(&r, THU + (10 * 60) * 60_000),
            Some(THU + DAY_MS as u64 + (9 * 60 + 30) * 60_000)
        );
        // только по понедельникам (1): от четверга через 4 дня
        let r = parse_rule(&json!({"daily": "00:00", "days": [1]})).unwrap();
        assert_eq!(next_after(&r, THU), Some(THU + 4 * DAY_MS as u64));
        // смещение +180 минут: 09:30 по местному это 06:30 UTC
        let r = parse_rule(&json!({"daily": "09:30", "utc_offset_min": 180})).unwrap();
        assert_eq!(next_after(&r, THU), Some(THU + (6 * 60 + 30) * 60_000));
        // один раз: в прошлом нет следующего
        assert_eq!(next_after(&Rule::At { ms: THU }, THU), None);
    }
}
