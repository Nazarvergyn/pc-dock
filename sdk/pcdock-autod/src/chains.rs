//! Цепочки: несколько сценариев подряд как одно задание. Шаг это обычный прогон; у цепочки свой журнал событий
//! (`chain_start`, `chain_round`, `chain_step`, `chain_end`) и итоговый `chain.json` в `chains/<id>/`.
//!
//! Описание цепочки (`RunChain`): `steps` — список шагов `{script, args?, phones?, on_fail?, retries?, pause?, timeout?}`,
//! `rounds` — сколько кругов (по умолчанию 1), `round_pause` — пауза между кругами в секундах, `name`.
//! `on_fail`: `stop` (по умолчанию), `continue` (идти дальше) или `retry` (повторить `retries` раз, потом остановить).

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::events::{RunLog, Sink};
use crate::history::{create_entry, now_ms, History};
use crate::runs::Runs;

const MAX_ACTIVE_CHAINS: usize = 16;

fn summarize_chain(id: &str, v: &Value) -> Value {
    json!({"chain": id, "name": v["name"], "started": v["started"], "finished": v["finished"], "status": v["status"]})
}

#[derive(Clone, Debug, PartialEq)]
pub enum OnFail {
    Stop,
    Continue,
    Retry,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Step {
    pub script: String,
    pub args: Value,
    pub phones: Option<Vec<u32>>,
    pub serials: Vec<String>,
    pub on_fail: OnFail,
    pub retries: u32,
    pub pause: f64,
    pub timeout: Option<f64>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChainSpec {
    pub name: String,
    pub steps: Vec<Step>,
    pub rounds: u32,
    pub round_pause: f64,
}

/// Разбирает и проверяет описание цепочки.
pub fn parse_spec(v: &Value) -> Result<ChainSpec, String> {
    if v.to_string().len() > 256 * 1024 {
        return Err("описание цепочки превышает 256 КиБ".into());
    }
    let steps_json =
        v["steps"].as_array().filter(|a| !a.is_empty()).ok_or("steps: нужен непустой список шагов")?;
    if steps_json.len() > 200 {
        return Err("steps: не больше 200 шагов".into());
    }
    let mut steps = Vec::new();
    for (i, s) in steps_json.iter().enumerate() {
        let at = |m: &str| format!("шаг {}: {m}", i + 1);
        let script = s["script"].as_str().ok_or_else(|| at("нужен script"))?.to_string();
        let on_fail = match s["on_fail"].as_str().unwrap_or("stop") {
            "stop" => OnFail::Stop,
            "continue" => OnFail::Continue,
            "retry" => OnFail::Retry,
            other => return Err(at(&format!("on_fail {other:?}: stop, continue или retry"))),
        };
        let retries = s["retries"].as_u64().unwrap_or(if on_fail == OnFail::Retry { 1 } else { 0 });
        if retries > 20 {
            return Err(at("retries: не больше 20"));
        }
        let mut serials = Vec::new();
        let phones = crate::runs::parse_phones(s.get("phones"), Some(&mut serials)).map_err(|error| at(&error))?;
        steps.push(Step {
            script,
            args: if s["args"].is_null() { json!({}) } else { s["args"].clone() },
            phones,
            serials,
            on_fail,
            retries: retries as u32,
            pause: s["pause"].as_f64().unwrap_or(0.0).clamp(0.0, 86_400.0),
            timeout: if s["timeout"].is_null() {
                None
            } else {
                Some(s["timeout"].as_f64()
                    .filter(|t| *t > 0.0 && *t <= crate::runs::MAX_RUN_TIMEOUT.as_secs_f64())
                    .ok_or_else(|| at("timeout должен быть больше нуля и не больше суток"))?)
            },
        });
    }
    let rounds = v["rounds"].as_u64().unwrap_or(1);
    if !(1..=10_000).contains(&rounds) {
        return Err("rounds: от 1 до 10000".into());
    }
    if rounds * steps.iter().map(|step| u64::from(step.retries) + 1).sum::<u64>() > 10_000 {
        return Err("цепочка превышает 10000 попыток запуска".into());
    }
    Ok(ChainSpec {
        name: v["name"].as_str().unwrap_or("цепочка").to_string(),
        steps,
        rounds: rounds as u32,
        round_pause: v["round_pause"].as_f64().unwrap_or(0.0).clamp(0.0, 86_400.0),
    })
}

pub struct Chain {
    pub id: String,
    pub name: String,
    pub started_ms: u64,
    pub log: Arc<RunLog>,
    stop: AtomicBool,
    pub(crate) finished: Arc<Mutex<Option<(u64, String)>>>,
    current_run: Mutex<Option<String>>,
}

impl Chain {
    pub fn summary(&self) -> Value {
        let fin = self.finished.lock().unwrap().clone();
        json!({"chain": self.id, "name": self.name, "started": self.started_ms,
               "finished": fin.as_ref().map(|f| f.0), "status": fin.map(|f| f.1).unwrap_or_else(|| "running".into())})
    }

    pub fn is_finished(&self) -> bool {
        self.finished.lock().unwrap().is_some()
    }
}

type Notify = Box<dyn Fn(&Value) + Send + Sync>;

pub struct Chains {
    dir: PathBuf,
    runs: Arc<Runs>,
    chains: Mutex<HashMap<String, Arc<Chain>>>,
    notify: Mutex<Option<Notify>>,
    history: History,
    workers: Mutex<Option<Vec<std::thread::JoinHandle<()>>>>,
}

impl Chains {
    pub fn new(data: &std::path::Path, runs: Arc<Runs>) -> Result<Arc<Self>, String> {
        let dir = data.join("chains");
        let history = History::open(dir.clone(), 'c', "chain.json", summarize_chain)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Arc::new(Self {
            dir,
            runs,
            chains: Mutex::new(HashMap::new()),
            notify: Mutex::new(None),
            history,
            workers: Mutex::new(Some(Vec::new())),
        }))
    }

    pub fn set_notify(&self, f: Notify) {
        *self.notify.lock().unwrap() = Some(f);
    }

    fn notify(&self, v: Value) {
        if let Some(f) = self.notify.lock().unwrap().as_ref() {
            f(&v);
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Chain>> {
        self.chains.lock().unwrap().get(id).cloned()
    }

    pub fn list(&self) -> Vec<Value> {
        let active = self.chains.lock().unwrap();
        let mut v: Vec<Value> = active.values().map(|c| c.summary()).collect();
        v.extend(
            self.history
                .list()
                .into_iter()
                .filter(|v| !active.contains_key(v["chain"].as_str().unwrap_or(""))),
        );
        v.sort_by_key(|x| std::cmp::Reverse(x["started"].as_u64().unwrap_or(0)));
        v
    }

    pub fn summary(&self, id: &str) -> Option<Value> {
        self.get(id).map(|c| c.summary()).or_else(|| self.history.get(id))
    }

    pub(crate) fn subscribe(
        &self,
        id: &str,
        client: u64,
        from: u64,
        sub: crate::events::Subscriber,
    ) -> Result<bool, String> {
        if let Some(chain) = self.get(id) {
            chain.log.subscribe_for(Some(client), from, sub)?;
            return Ok(true);
        }
        if !crate::runs::valid_artifact(id) || self.history.get(id).is_none() {
            return Ok(false);
        }
        crate::events::replay_saved(&self.dir.join(id), from, sub).map(|()| true).map_err(|e| e.to_string())
    }

    /// Итог цепочки с диска.
    pub fn report(&self, id: &str) -> Option<Value> {
        if !crate::runs::valid_artifact(id) {
            return None;
        }
        self.history.report(id)
    }

    pub fn stop(&self, id: &str) -> bool {
        match self.get(id) {
            Some(c) if !c.is_finished() => {
                c.stop.store(true, Ordering::SeqCst);
                if let Some(run) = c.current_run.lock().unwrap().clone() {
                    self.runs.stop(&run);
                }
                true
            }
            _ => false,
        }
    }

    /// Запрещает новые запуски и ждёт записи отчётов и освобождения ресурсов.
    pub fn shutdown(&self) {
        let workers = self.workers.lock().unwrap().take();
        self.stop_all();
        for worker in workers.into_iter().flatten() {
            if worker.join().is_err() {
                log::error!("аварийное завершение рабочего потока");
            }
        }
    }

    pub fn stop_all(&self) {
        let ids: Vec<String> = self.chains.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.stop(&id);
        }
    }

    pub fn wait(&self, id: &str, timeout: Duration) -> bool {
        let end = Instant::now() + timeout;
        while Instant::now() < end {
            if self.get(id).map_or_else(|| self.history.get(id).is_some(), |c| c.is_finished()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }

    pub fn start(self: &Arc<Self>, spec: ChainSpec) -> Result<Arc<Chain>, String> {
        let mut lifecycle = self.workers.lock().unwrap();
        let workers = lifecycle.as_mut().ok_or("демон завершает работу")?;
        workers.retain(|worker| !worker.is_finished());
        let mut active = self.chains.lock().unwrap();
        if active.len() >= MAX_ACTIVE_CHAINS {
            return Err("busy: достигнут предел одновременных цепочек".into());
        }
        let (id, dir) = create_entry(&self.dir, 'c').map_err(|e| format!("{}: {e}", self.dir.display()))?;
        let chain = Arc::new(Chain {
            id: id.clone(),
            name: spec.name.clone(),
            started_ms: now_ms(),
            log: Arc::new(RunLog::new(&id, Some(&dir))),
            stop: AtomicBool::new(false),
            finished: Arc::new(Mutex::new(None)),
            current_run: Mutex::new(None),
        });
        active.insert(id.clone(), chain.clone());
        drop(active);
        self.notify(json!({"ev": "ChainStarted", "chain": id, "name": spec.name}));
        let (me, c) = (self.clone(), chain.clone());
        let guard = ChainGuard { owner: me.clone(), chain: c.clone() };
        let spawned = std::thread::Builder::new().name(format!("chain-{id}")).spawn(move || {
            let guard = guard;
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| me.execute(&c, &spec)));
            let (status, steps) = result.unwrap_or_else(|_| {
                c.log.emit("log", json!({"level": "error", "text": "поток цепочки аварийно завершился"}));
                ("error".into(), Vec::new())
            });
            let finished = now_ms();
            let mut doc = json!({"chain": c.id, "name": c.name, "started": c.started_ms, "finished": finished,
                                 "status": status, "rounds": spec.rounds, "steps": steps});
            me.history.finish(&c.id, &mut doc);
            let status = doc["status"].as_str().unwrap_or("error").to_owned();
            c.log.emit("chain_end", json!({"status": status, "storage_error": doc["storage_error"]}));
            drop(guard);
            *c.finished.lock().unwrap() = Some((finished, status.clone()));
            me.notify(json!({"ev": "ChainEnded", "chain": c.id, "status": status}));
        });
        match spawned {
            Ok(worker) => workers.push(worker),
            Err(e) => {
                let _ = fs::remove_dir_all(&dir);
                self.notify(json!({"ev": "ChainEnded", "chain": id, "status": "error"}));
                return Err(format!("не встал поток цепочки: {e}"));
            }
        }
        Ok(chain)
    }

    /// Ждёт паузу, не пропуская остановку.
    fn pause(&self, c: &Chain, secs: f64) {
        let end = Instant::now() + Duration::from_secs_f64(secs);
        while Instant::now() < end && !c.stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// Один прогон шага: статус (`passed`, `failed`, `error`, `stopped`) и номер прогона.
    fn run_step(&self, c: &Chain, step: &Step) -> (String, Option<String>) {
        let timeout = match step.timeout.map(Duration::try_from_secs_f64).transpose() {
            Ok(timeout) => timeout,
            Err(error) => {
                c.log.emit("log", json!({"level": "error", "text": error.to_string()}));
                return ("error".into(), None);
            }
        };
        let run = match self.runs.start_with(&step.script, step.phones.clone(), step.args.clone(), None, timeout,
            crate::runs::RunOptions { serials: step.serials.clone(), ..Default::default() }) {
            Ok(r) => r,
            Err(e) => {
                c.log.emit("log", json!({"level": "error", "text": e}));
                return ("error".into(), None);
            }
        };
        *c.current_run.lock().unwrap() = Some(run.id.clone());
        if c.stop.load(Ordering::SeqCst) {
            self.runs.stop(&run.id);
        }
        while !run.is_finished() {
            std::thread::sleep(Duration::from_millis(20));
        }
        *c.current_run.lock().unwrap() = None;
        let status = run.summary()["status"].as_str().unwrap_or("error").to_string();
        (status, Some(run.id.clone()))
    }

    fn execute(&self, c: &Chain, spec: &ChainSpec) -> (String, Vec<Value>) {
        c.log.emit(
            "chain_start",
            json!({"name": spec.name, "rounds": spec.rounds, "steps": spec.steps.len()}),
        );
        let mut report = Vec::new();
        let mut any_failed = false;
        'rounds: for round in 1..=spec.rounds {
            c.log.emit("chain_round", json!({"round": round}));
            for (i, step) in spec.steps.iter().enumerate() {
                let mut attempt = 0;
                loop {
                    if c.stop.load(Ordering::SeqCst) {
                        return ("stopped".into(), report);
                    }
                    attempt += 1;
                    let (status, run) = self.run_step(c, step);
                    c.log.emit(
                        "chain_step",
                        json!({"round": round, "step": i + 1, "script": step.script, "attempt": attempt,
                               "step_run": run, "status": status}),
                    );
                    report.push(
                        json!({"round": round, "step": i + 1, "script": step.script, "attempt": attempt,
                                       "step_run": run, "status": status}),
                    );
                    if matches!(status.as_str(), "passed" | "ok") {
                        break;
                    }
                    if status == "stopped" || c.stop.load(Ordering::SeqCst) {
                        return ("stopped".into(), report);
                    }
                    if step.on_fail == OnFail::Retry && attempt <= step.retries {
                        continue;
                    }
                    any_failed = true;
                    if step.on_fail != OnFail::Continue {
                        return ("failed".into(), report);
                    }
                    break;
                }
                if step.pause > 0.0 {
                    self.pause(c, step.pause);
                }
            }
            if round < spec.rounds && spec.round_pause > 0.0 {
                self.pause(c, spec.round_pause);
                if c.stop.load(Ordering::SeqCst) {
                    break 'rounds;
                }
            }
        }
        if c.stop.load(Ordering::SeqCst) {
            return ("stopped".into(), report);
        }
        (if any_failed { "failed" } else { "passed" }.into(), report)
    }
}

struct ChainGuard {
    owner: Arc<Chains>,
    chain: Arc<Chain>,
}

impl Drop for ChainGuard {
    fn drop(&mut self) {
        let run = self.chain.current_run.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(run) = run {
            self.owner.runs.stop(&run);
        }
        self.owner.chains.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.chain.id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_is_parsed_and_checked() {
        let s = parse_spec(&json!({"name": "ночь", "rounds": 2, "round_pause": 5,
            "steps": [{"script": "a"}, {"script": "b", "on_fail": "retry", "retries": 2, "pause": 1.5, "args": {"x": 1}}]}))
        .unwrap();
        assert_eq!((s.rounds, s.steps.len(), s.round_pause), (2, 2, 5.0));
        assert_eq!(
            (s.steps[1].on_fail.clone(), s.steps[1].retries, s.steps[1].pause),
            (OnFail::Retry, 2, 1.5)
        );
        assert_eq!(s.steps[0].on_fail, OnFail::Stop);
        assert!(parse_spec(&json!({"steps": []})).is_err());
        assert!(parse_spec(&json!({"steps": [{"script": "a", "on_fail": "x"}]})).is_err());
        assert!(parse_spec(&json!({"steps": [{"script": "a"}], "rounds": 0})).is_err());
        assert!(parse_spec(&json!({"steps": [{}]})).is_err());
    }
}
