//! События прогона: запись в `events.jsonl`, хранение в памяти и живая рассылка подписчикам с повтором истории.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Куда сценарий и движок пишут события прогона.
pub trait Sink: Send + Sync {
    /// `kind`: `run_start`, `test_start`, `step`, `log`, `assert`, `artifact`, `test_end`, `run_end`; `fields`: объект.
    fn emit(&self, kind: &str, fields: Value);
}

/// Подписчик события; `false` — подписчик ушёл и его нужно убрать.
pub type Subscriber = Box<dyn Fn(&Value) -> bool + Send>;

const RECENT_EVENTS: usize = 256;
const MAX_EVENT_BYTES: usize = 16 * 1024;
const EVENT_LOG_BYTES: usize = 32 * 1024 * 1024;
const MAX_SUBSCRIBERS: usize = 128;

#[derive(Default)]
struct Inner {
    events: VecDeque<Value>,
    next: u64,
    file: Option<File>,
    written: usize,
}

#[derive(Default)]
struct Delivery {
    callback: Option<Subscriber>,
    pending: VecDeque<Value>,
    closed: bool,
}

fn deliver(sub: &Mutex<Delivery>, callback: Subscriber) {
    loop {
        let event = {
            let mut delivery = sub.lock().unwrap();
            if delivery.closed {
                return;
            }
            match delivery.pending.pop_front() {
                Some(event) => event,
                None => {
                    delivery.callback = Some(callback);
                    return;
                }
            }
        };
        if !std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| callback(&event))).unwrap_or(false) {
            let mut delivery = sub.lock().unwrap();
            delivery.closed = true;
            delivery.pending.clear();
            return;
        }
    }
}

/// Журнал событий одного прогона. События получают сквозные номера `seq` с нуля.
pub struct RunLog {
    run: String,
    inner: Mutex<Inner>,
    subscribers: Mutex<Vec<(Option<u64>, u64, Arc<Mutex<Delivery>>)>>,
    path: Option<PathBuf>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

impl RunLog {
    /// `dir` — папка прогона для `events.jsonl` (если `None`, события только в памяти).
    pub fn new(run: &str, dir: Option<&Path>) -> Self {
        let path = dir.map(|d| d.join("events.jsonl"));
        let file = path.as_ref().and_then(|p| match File::create(p) {
            Ok(file) => Some(file),
            Err(e) => {
                log::error!("не удалось открыть журнал {}: {e}", p.display());
                None
            }
        });
        Self { run: run.to_string(), inner: Mutex::new(Inner { file, ..Inner::default() }), subscribers: Mutex::default(), path }
    }

    pub fn run(&self) -> &str {
        &self.run
    }

    /// Номер, который получит следующее событие (то есть сколько событий уже было).
    pub fn next_seq(&self) -> u64 {
        self.inner.lock().unwrap().next
    }

    /// Подписывает на события начиная с номера `from`: сначала приходит история, затем живой поток.
    pub fn subscribe(&self, from: u64, sub: Subscriber) {
        if let Err(error) = self.subscribe_for(None, from, sub) {
            log::warn!("{error}");
        }
    }

    pub(crate) fn subscribe_for(&self, client: Option<u64>, from: u64, sub: Subscriber) -> Result<(), String> {
        let delivery = Arc::new(Mutex::new(Delivery::default()));
        let (first, recent) = {
            let mut subscribers = self.subscribers.lock().unwrap();
            subscribers.retain(|(existing, _, delivery)| {
                let mut delivery = delivery.lock().unwrap();
                if client.is_some() && *existing == client {
                    delivery.closed = true;
                    delivery.pending.clear();
                }
                !delivery.closed
            });
            if subscribers.len() >= MAX_SUBSCRIBERS {
                return Err("достигнут предел подписчиков журнала".into());
            }
            let inner = self.inner.lock().unwrap();
            subscribers.push((client, from.max(inner.next), delivery.clone()));
            (inner.events.front().and_then(sequence).unwrap_or(inner.next), inner.events.clone())
        };
        let replayed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if from < first {
                let path = self.path.as_ref().ok_or_else(|| format!("нет событий с {from} по {}", first - 1))?;
                replay(path, from, Some(first), &sub).map_err(|e| e.to_string())?;
            }
            Ok::<bool, String>(recent.iter().filter(|event| sequence(event).is_some_and(|seq| seq >= from))
                .all(|event| {
                    let active = !delivery.lock().unwrap().closed;
                    active && sub(event)
                }))
        })).unwrap_or_else(|_| Err("сбой выдачи истории".to_string()));
        if matches!(replayed, Ok(true)) {
            deliver(&delivery, sub);
        } else {
            let mut delivery = delivery.lock().unwrap();
            delivery.closed = true;
            delivery.pending.clear();
        }
        replayed?;
        let closed = delivery.lock().unwrap().closed;
        if closed {
            Err("выдача событий журнала прервана".into())
        } else {
            Ok(())
        }
    }

    /// Свежие события в памяти; полный журнал доступен на диске.
    pub fn events(&self) -> Vec<Value> {
        self.inner.lock().unwrap().events.iter().cloned().collect()
    }
}

fn sequence(value: &Value) -> Option<u64> {
    value["seq"].as_u64()
}

fn replay(path: &Path, from: u64, until: Option<u64>, sub: &Subscriber) -> io::Result<()> {
    let mut expected = from;
    let mut ended = false;
    for line in BufReader::new(File::open(path)?).lines() {
        let event: Value = serde_json::from_str(&line?).map_err(io::Error::other)?;
        let seq = sequence(&event).ok_or_else(|| io::Error::other("нет номера события"))?;
        ended = matches!(event["kind"].as_str(), Some("run_end" | "chain_end"));
        if seq < from {
            continue;
        }
        if seq != expected {
            return Err(io::Error::other(format!("ожидалось событие {expected}, получено {seq}")));
        }
        if !sub(&event) {
            return Err(io::Error::other("выдача событий прервана"));
        }
        expected += 1;
        if Some(expected) == until {
            return Ok(());
        }
    }
    if until.is_some() || !ended {
        return Err(io::Error::other(format!("журнал неполон, следующее ожидаемое событие {expected}")));
    }
    Ok(())
}

pub(crate) fn replay_saved(dir: &Path, from: u64, sub: Subscriber) -> io::Result<()> {
    replay(&dir.join("events.jsonl"), from, None, &sub)
}

impl Sink for RunLog {
    fn emit(&self, kind: &str, fields: Value) {
        let mut subscribers = self.subscribers.lock().unwrap();
        let mut inner = self.inner.lock().unwrap();
        let seq = inner.next;
        inner.next += 1;
        let mut ev = json!({"ev": "RunEvent", "run": self.run, "seq": seq, "ts": now_ms(), "kind": kind});
        if let (Some(obj), Some(extra)) = (ev.as_object_mut(), fields.as_object()) {
            for (k, v) in extra {
                if !obj.contains_key(k) {
                    obj.insert(k.clone(), v.clone());
                }
            }
        }
        let mut line = ev.to_string();
        if line.len() > MAX_EVENT_BYTES {
            ev = json!({"ev": "RunEvent", "run": self.run, "seq": seq, "ts": ev["ts"], "kind": kind, "truncated": true});
            line = ev.to_string();
        }
        let final_event = matches!(kind, "run_end" | "chain_end");
        let max_bytes = if final_event { EVENT_LOG_BYTES } else { EVENT_LOG_BYTES - MAX_EVENT_BYTES - 1 };
        if inner.written + line.len() < max_bytes {
            if let Some(file) = inner.file.as_mut() {
                match writeln!(file, "{line}") {
                    Ok(()) => inner.written += line.len() + 1,
                    Err(e) => {
                        log::error!("не удалось записать событие прогона {}: {e}", self.run);
                        inner.file = None;
                    }
                }
            }
        }
        if inner.events.len() == RECENT_EVENTS {
            inner.events.pop_front();
        }
        inner.events.push_back(ev.clone());
        drop(inner);
        let mut ready = Vec::new();
        subscribers.retain(|(_, from, delivery)| {
            let mut state = delivery.lock().unwrap();
            if !state.closed && seq >= *from {
                if state.pending.len() == RECENT_EVENTS {
                    state.closed = true;
                    state.pending.clear();
                } else {
                    state.pending.push_back(ev.clone());
                    if let Some(callback) = state.callback.take() {
                        ready.push((delivery.clone(), callback));
                    }
                }
            }
            !state.closed
        });
        drop(subscribers);
        for (delivery, callback) in ready {
            deliver(&delivery, callback);
        }
    }
}

/// Сборщик событий в памяти (для тестов).
#[derive(Default)]
pub struct Collect(pub Mutex<Vec<(String, Value)>>);

impl Sink for Collect {
    fn emit(&self, kind: &str, fields: Value) {
        self.0.lock().unwrap().push((kind.to_string(), fields));
    }
}

impl Collect {
    pub fn kinds(&self) -> Vec<String> {
        self.0.lock().unwrap().iter().map(|(k, _)| k.clone()).collect()
    }

    pub fn of(&self, kind: &str) -> Vec<Value> {
        self.0.lock().unwrap().iter().filter(|(k, _)| k == kind).map(|(_, v)| v.clone()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn late_subscriber_gets_history_then_live_events() {
        let log = RunLog::new("r1", None);
        log.emit("log", json!({"text": "a"}));
        log.emit("log", json!({"text": "b"}));
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        log.subscribe(
            1,
            Box::new(move |e| {
                g.lock().unwrap().push(e["text"].as_str().unwrap().to_string());
                true
            }),
        );
        log.emit("log", json!({"text": "c"}));
        assert_eq!(*got.lock().unwrap(), vec!["b", "c"], "история с номера 1 и живое событие");
        assert_eq!(log.events()[2]["seq"], 2);
        assert_eq!(log.events()[0]["run"], "r1");
    }

    #[test]
    fn gone_subscriber_is_dropped() {
        let log = RunLog::new("r", None);
        let calls = Arc::new(Mutex::new(0));
        let c = calls.clone();
        log.subscribe(
            0,
            Box::new(move |_| {
                *c.lock().unwrap() += 1;
                false
            }),
        );
        log.emit("log", json!({}));
        log.emit("log", json!({}));
        assert_eq!(*calls.lock().unwrap(), 1, "после отказа больше не вызывается");
    }

    #[test]
    fn long_run_keeps_only_recent_events_and_replays_archived_events() {
        let (_, dir) = crate::history::create_entry(&std::env::temp_dir(), 'l').unwrap();
        let log = RunLog::new("r", Some(&dir));
        for payload in 0..(RECENT_EVENTS + 40) {
            log.emit("log", json!({"number": payload}));
        }
        assert_eq!(log.events().len(), RECENT_EVENTS);
        assert_eq!(log.events()[0]["seq"], 40);
        assert_eq!(log.next_seq(), (RECENT_EVENTS + 40) as u64);
        let events = Arc::new(Mutex::new(Vec::new()));
        let output = events.clone();
        log.subscribe(
            0,
            Box::new(move |value| {
                output.lock().unwrap().push(value["seq"].as_u64().unwrap());
                true
            }),
        );
        log.emit("run_end", json!({}));
        assert_eq!(*events.lock().unwrap(), (0..log.next_seq()).collect::<Vec<_>>());
        drop(log);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn events_are_written_as_json_lines() {
        let dir = std::env::temp_dir().join(format!("pcdock-events-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = RunLog::new("r", Some(&dir));
        log.emit("step", json!({"text": "x"}));
        log.emit("log", json!({"text": "y"}));
        let text = std::fs::read_to_string(dir.join("events.jsonl")).unwrap();
        let lines: Vec<Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 2);
        assert_eq!((lines[0]["kind"].as_str(), lines[1]["seq"].as_u64()), (Some("step"), Some(1)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
