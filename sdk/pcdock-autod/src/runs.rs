//! Прогоны: запуск сценария в своём потоке, захват телефонов, остановка, отчёт на диске.
//!
//! Папка прогона: `runs/<id>/` с `events.jsonl` (все события), `report.json` (итог) и вложениями (кадры).

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::backend::Backend;
use crate::events::{RunLog, Sink};
use crate::history::{create_entry, now_ms, History};
use crate::lua::{run_script, Report, RunConfig};
use crate::store::ScriptStore;

const MAX_ACTIVE_RUNS: usize = 16;
const MAX_EXIT_INFO_PACKAGES: usize = 16;
pub const DEFAULT_RUN_TIMEOUT: Duration = Duration::from_secs(30 * 60);
pub const MAX_RUN_TIMEOUT: Duration = Duration::from_secs(24 * 60 * 60);

fn summarize_run(id: &str, v: &Value) -> Value {
    json!({"run": id, "script": v["script"]["id"], "name": v["script"]["name"], "phones": v["phones"],
           "started": v["started"], "finished": v["finished"], "status": v["status"]})
}

/// Обвязка прогона.
#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    /// Не давать экранам гаснуть на время прогона.
    pub stay_awake: bool,
    /// В конце сохранить `logcat` каждого телефона (и `ExitInfo` для пакетов из `exit_info`) в папку прогона.
    pub device_logs: bool,
    pub exit_info: Vec<String>,
    /// Записывать экран каждого телефона с таким числом кадров в секунду (AVI/MJPEG).
    pub record_fps: Option<f64>,
    /// Wi-Fi только на время прогона: включить перед запуском и вернуть прежнее состояние после.
    pub wifi_during_run: WifiRun,
    /// Адрес проверки IP: его берут `public_ip()` и `wait_online` в сценарии.
    pub check_url: Option<String>,
    /// Телефоны по серийным номерам (добавляются к `phones`).
    pub serials: Vec<String>,
}

/// Для каких телефонов прогона включать Wi-Fi на время работы.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum WifiRun {
    #[default]
    Off,
    All,
    /// Только для телефонов с этими серийными номерами.
    Serials(Vec<String>),
}

/// Один прогон.
pub struct Run {
    pub id: String,
    pub script_id: String,
    pub script_name: String,
    pub phones: Vec<u32>,
    pub started_ms: u64,
    pub dir: PathBuf,
    pub log: Arc<RunLog>,
    stop: Arc<AtomicBool>,
    finished: Mutex<Option<(u64, String)>>,
}

impl Run {
    /// Краткие сведения для списка.
    pub fn summary(&self) -> Value {
        let fin = self.finished.lock().unwrap().clone();
        json!({
            "run": self.id, "script": self.script_id, "name": self.script_name, "phones": self.phones,
            "started": self.started_ms,
            "finished": fin.as_ref().map(|f| f.0),
            "status": fin.map(|f| f.1).unwrap_or_else(|| "running".into()),
        })
    }

    pub fn is_finished(&self) -> bool {
        self.finished.lock().unwrap().is_some()
    }
}

type Notify = Box<dyn Fn(&Value) + Send + Sync>;

pub struct Runs {
    data: PathBuf,
    store: Arc<ScriptStore>,
    backend: Arc<dyn Backend>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    /// Телефон → прогон, который им владеет.
    busy: Mutex<HashMap<u32, String>>,
    notify: Mutex<Option<Notify>>,
    lua_memory_limit: usize,
    run_timeout: Duration,
    history: History,
    workers: Mutex<Option<Vec<std::thread::JoinHandle<()>>>>,
}

/// Допустимое имя вложения: без путей.
pub fn valid_artifact(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 120
        && !name.starts_with('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.')
}

impl Runs {
    pub fn new(data: &Path, store: Arc<ScriptStore>, backend: Arc<dyn Backend>) -> Result<Arc<Self>, String> {
        Self::new_with_memory_limit(data, store, backend, crate::lua::DEFAULT_LUA_MEMORY_LIMIT)
    }

    pub fn new_with_memory_limit(
        data: &Path,
        store: Arc<ScriptStore>,
        backend: Arc<dyn Backend>,
        lua_memory_limit: usize,
    ) -> Result<Arc<Self>, String> {
        Self::new_with_limits(data, store, backend, lua_memory_limit, DEFAULT_RUN_TIMEOUT)
    }

    pub fn new_with_limits(
        data: &Path,
        store: Arc<ScriptStore>,
        backend: Arc<dyn Backend>,
        lua_memory_limit: usize,
        run_timeout: Duration,
    ) -> Result<Arc<Self>, String> {
        if lua_memory_limit == 0 {
            return Err("лимит памяти Lua должен быть больше нуля".into());
        }
        if run_timeout.is_zero() || run_timeout > MAX_RUN_TIMEOUT {
            return Err("таймаут прогона должен быть больше нуля и не больше суток".into());
        }
        let dir = data.join("runs");
        let history = History::open(dir.clone(), 'r', "report.json", summarize_run)
            .map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Arc::new(Self {
            data: data.to_path_buf(),
            store,
            backend,
            runs: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            notify: Mutex::new(None),
            lua_memory_limit,
            run_timeout,
            history,
            workers: Mutex::new(Some(Vec::new())),
        }))
    }

    /// Папка данных демона.
    pub fn data_dir(&self) -> &Path {
        &self.data
    }

    /// Обработчик уведомлений `RunStarted` / `RunEnded` (для рассылки клиентам).
    pub fn set_notify(&self, f: Notify) {
        *self.notify.lock().unwrap() = Some(f);
    }

    fn notify(&self, v: Value) {
        if let Some(f) = self.notify.lock().unwrap().as_ref() {
            f(&v);
        }
    }

    pub fn get(&self, id: &str) -> Option<Arc<Run>> {
        self.runs.lock().unwrap().get(id).cloned()
    }

    /// Идущие прогоны и сохранённые на диске, новые первыми.
    pub fn list(&self) -> Vec<Value> {
        let active = self.runs.lock().unwrap();
        let mut out: Vec<Value> = active.values().map(|r| r.summary()).collect();
        out.extend(
            self.history.list().into_iter().filter(|v| !active.contains_key(v["run"].as_str().unwrap_or(""))),
        );
        out.sort_by_key(|v| std::cmp::Reverse(v["started"].as_u64().unwrap_or(0)));
        out
    }

    pub fn summary(&self, id: &str) -> Option<Value> {
        self.get(id).map(|r| r.summary()).or_else(|| self.history.get(id))
    }

    pub(crate) fn saved_status(&self, id: &str) -> Option<Value> {
        self.history.get(id).map(|s| s["status"].clone())
    }

    pub(crate) fn subscribe(
        &self,
        id: &str,
        client: u64,
        from: u64,
        sub: crate::events::Subscriber,
    ) -> Result<bool, String> {
        if let Some(run) = self.get(id) {
            run.log.subscribe_for(Some(client), from, sub);
            return Ok(true);
        }
        if !valid_artifact(id) || self.history.get(id).is_none() {
            return Ok(false);
        }
        crate::events::replay_saved(&self.data.join("runs").join(id), from, sub)
            .map(|()| true)
            .map_err(|e| e.to_string())
    }

    /// Итоговый отчёт прогона с диска.
    pub fn report(&self, id: &str) -> Option<Value> {
        if !valid_artifact(id) {
            return None;
        }
        serde_json::from_str(&fs::read_to_string(self.data.join("runs").join(id).join("report.json")).ok()?)
            .ok()
    }

    /// Файлы-вложения прогона.
    pub fn artifacts(&self, id: &str) -> Vec<String> {
        if !valid_artifact(id) {
            return Vec::new();
        }
        let mut v: Vec<String> = fs::read_dir(self.data.join("runs").join(id))
            .map(|rd| rd.flatten().map(|e| e.file_name().to_string_lossy().to_string()).collect())
            .unwrap_or_default();
        v.retain(|n| n != "events.jsonl" && n != "report.json");
        v.sort();
        v
    }

    pub(crate) fn open_artifact(&self, id: &str, name: &str) -> Result<(fs::File, u64), String> {
        if !valid_artifact(id) || !valid_artifact(name) || name == "events.jsonl" || name == "report.json" {
            return Err("плохое имя вложения".into());
        }
        let path = self.data.join("runs").join(id).join(name);
        let error = |e| format!("вложение {name}: {e}");
        if !fs::symlink_metadata(&path).map_err(error)?.is_file() {
            return Err(format!("вложение {name}: нужен обычный файл"));
        }
        let file = fs::File::open(&path).map_err(error)?;
        let size = file.metadata().map_err(error)?.len();
        Ok((file, size))
    }

    /// Запускает сценарий. `phones` — выделяемые телефоны (по умолчанию все готовые).
    pub fn start(
        self: &Arc<Self>,
        script_id: &str,
        phones: Option<Vec<u32>>,
        args: Value,
        only: Option<Vec<String>>,
        timeout: Option<Duration>,
    ) -> Result<Arc<Run>, String> {
        self.start_with(script_id, phones, args, only, timeout, RunOptions::default())
    }

    /// То же с обвязкой: `stay_awake` держит экраны телефонов включёнными на время прогона и возвращает прежнюю настройку.
    pub fn start_with(
        self: &Arc<Self>,
        script_id: &str,
        phones: Option<Vec<u32>>,
        args: Value,
        only: Option<Vec<String>>,
        timeout: Option<Duration>,
        opts: RunOptions,
    ) -> Result<Arc<Run>, String> {
        let (meta, source) = self.store.get(script_id)?;
        self.start_source(meta, source, phones, args, only, timeout, opts)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_source(
        self: &Arc<Self>,
        meta: crate::store::ScriptMeta,
        source: String,
        phones: Option<Vec<u32>>,
        args: Value,
        only: Option<Vec<String>>,
        timeout: Option<Duration>,
        opts: RunOptions,
    ) -> Result<Arc<Run>, String> {
        if source.len() > crate::store::MAX_SOURCE {
            return Err("сценарий больше 1 МиБ".into());
        }
        if args.to_string().len() > 128 * 1024 {
            return Err("параметры прогона превышают 128 КиБ".into());
        }
        if opts.exit_info.len() > MAX_EXIT_INFO_PACKAGES {
            return Err(format!("exit_info: не больше {MAX_EXIT_INFO_PACKAGES} пакетов"));
        }
        let args = crate::params::apply(&crate::params::parse_schema(&source)?, &args)?;
        let known = self.backend.phones();
        let phones = if opts.serials.is_empty() {
            phones
        } else {
            let mut ids = phones.unwrap_or_default();
            for sn in &opts.serials {
                let p = known
                    .iter()
                    .find(|k| k.serial.as_deref() == Some(sn))
                    .ok_or_else(|| format!("нет телефона с серийным номером {sn}"))?;
                if !ids.contains(&p.id) {
                    ids.push(p.id);
                }
            }
            Some(ids)
        };
        let wanted: Vec<u32> = match phones {
            Some(p) => {
                for id in &p {
                    if !known.iter().any(|k| k.id == *id) {
                        return Err(format!("нет телефона {id}"));
                    }
                }
                p
            }
            None => known.iter().filter(|p| p.state == "ready").map(|p| p.id).collect(),
        };
        let timeout = timeout.unwrap_or(self.run_timeout);
        if timeout.is_zero() || timeout > MAX_RUN_TIMEOUT {
            return Err("таймаут прогона должен быть больше нуля и не больше суток".into());
        }
        let mut lifecycle = self.workers.lock().unwrap();
        let workers = lifecycle.as_mut().ok_or("демон завершает работу")?;
        workers.retain(|worker| !worker.is_finished());
        let mut active = self.runs.lock().unwrap();
        if active.len() >= MAX_ACTIVE_RUNS {
            return Err("busy: достигнут предел одновременных прогонов".into());
        }
        let mut busy = self.busy.lock().unwrap();
        if let Some((p, r)) = wanted.iter().find_map(|p| busy.get(p).map(|r| (*p, r.clone()))) {
            return Err(format!("телефон {p} занят прогоном {r}"));
        }
        let root = self.data.join("runs");
        let (id, dir) = create_entry(&root, 'r').map_err(|e| format!("{}: {e}", root.display()))?;
        for p in &wanted {
            busy.insert(*p, id.clone());
        }
        drop(busy);
        let run = Arc::new(Run {
            id: id.clone(),
            script_id: meta.id.clone(),
            script_name: meta.name.clone(),
            phones: wanted.clone(),
            started_ms: now_ms(),
            dir: dir.clone(),
            log: Arc::new(RunLog::new(&id, Some(&dir))),
            stop: Arc::new(AtomicBool::new(false)),
            finished: Mutex::new(None),
        });
        active.insert(id.clone(), run.clone());
        drop(active);
        let guard = RunGuard { owner: self.clone(), id: id.clone() };
        self.notify(
            json!({"ev": "RunStarted", "run": id, "script": meta.id, "name": meta.name, "phones": wanted}),
        );

        let (me, r) = (self.clone(), run.clone());
        let spawned = std::thread::Builder::new()
            .name(format!("run-{id}"))
            .spawn(move || {
                let guard = guard;
                let started = Instant::now();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    me.execute_run(&r, &source, &args, only, timeout, &opts, started)
                }));
                let report = result.unwrap_or_else(|_| {
                    let report = Report { status: "error".into(), tests: Vec::new(), top_level: None, error: Some("поток прогона аварийно завершился".into()), duration_ms: started.elapsed().as_millis() as u64 };
                    log::error!("поток прогона {} аварийно завершился", r.id);
                    r.log.emit("log", json!({"level": "error", "text": "поток прогона аварийно завершился"}));
                    r.log.emit("run_end", report.to_json());
                    report
                });
                let finished = now_ms();
                let doc = json!({
                    "run": r.id, "script": {"id": r.script_id, "name": r.script_name}, "phones": r.phones, "args": args,
                    "started": r.started_ms, "finished": finished, "status": report.status, "report": report.to_json(),
                });
                me.history.finish(&r.id, &doc);
                drop(guard);
                *r.finished.lock().unwrap() = Some((finished, report.status.clone()));
                me.notify(json!({"ev": "RunEnded", "run": r.id, "status": report.status}));
            });
        match spawned {
            Ok(worker) => workers.push(worker),
            Err(e) => {
                let _ = fs::remove_dir_all(&dir);
                self.notify(json!({"ev": "RunEnded", "run": id, "status": "error"}));
                return Err(format!("не встал поток прогона: {e}"));
            }
        }
        Ok(run)
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_run(
        &self,
        r: &Run,
        source: &str,
        args: &Value,
        only: Option<Vec<String>>,
        timeout: Duration,
        opts: &RunOptions,
        started: Instant,
    ) -> Report {
        let recorders: Vec<_> = match opts.record_fps {
            Some(fps) => {
                r.phones.iter().map(|p| crate::record::start(self.backend.clone(), *p, fps, &r.dir)).collect()
            }
            None => Vec::new(),
        };
        let recorders = Mutex::new(recorders);
        let (fin_backend, fin_dir, fin_phones, fin_opts) =
            (self.backend.clone(), r.dir.clone(), r.phones.clone(), opts.clone());
        let finalizer: crate::lua::Finalizer = Arc::new(move |sink| {
            for rec in recorders.lock().unwrap().drain(..) {
                match rec.finish() {
                    Ok(Some(path)) => sink
                        .emit("log", json!({"level": "info", "text": format!("запись: {}", path.display())})),
                    Ok(None) => {}
                    Err(e) => sink.emit("log", json!({"level": "warn", "text": format!("запись: {e}")})),
                }
            }
            if fin_opts.device_logs {
                for p in &fin_phones {
                    crate::record::save_device_logs(
                        fin_backend.as_ref(),
                        *p,
                        &fin_opts.exit_info,
                        &fin_dir,
                        sink,
                    );
                }
            }
        });
        let mut cfg = RunConfig {
            phones: r.phones.clone(),
            args: args.clone(),
            only,
            timeout: None,
            lua_memory_limit: self.lua_memory_limit,
            artifacts: Some(r.dir.clone()),
            finalizer: Some(finalizer),
            check_url: opts.check_url.clone(),
        };
        let sink: Arc<dyn Sink> = r.log.clone();
        let mut settings =
            TemporarySettings { backend: self.backend.as_ref(), sink: r.log.as_ref(), restore: Vec::new() };
        if opts.stay_awake {
            for &phone in &r.phones {
                settings.set(phone, "StayAwake", "stay_awake");
            }
        }
        for &phone in &r.phones {
            let wanted = match &opts.wifi_during_run {
                WifiRun::Off => false,
                WifiRun::All => true,
                WifiRun::Serials(serials) => self
                    .backend
                    .phone(phone)
                    .and_then(|p| p.serial)
                    .is_some_and(|serial| serials.contains(&serial)),
            };
            if wanted {
                settings.set(phone, "SetWifi", "wifi");
            }
        }
        cfg.timeout = Some(timeout.saturating_sub(started.elapsed()));
        run_script(source, &r.script_name, &cfg, self.backend.clone(), sink, r.stop.clone())
    }

    /// Просит остановить прогон. `false`, если такого нет или он закончился.
    pub fn stop(&self, id: &str) -> bool {
        match self.get(id) {
            Some(r) if !r.is_finished() => {
                r.stop.store(true, Ordering::SeqCst);
                true
            }
            _ => false,
        }
    }

    /// Останавливает все идущие прогоны (при выходе демона).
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
        for r in self.runs.lock().unwrap().values() {
            r.stop.store(true, Ordering::SeqCst);
        }
    }

    /// Ждёт, пока прогон закончится (для тестов и выхода).
    pub fn wait(&self, id: &str, timeout: Duration) -> bool {
        let end = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < end {
            if self.get(id).map_or_else(|| self.history.get(id).is_some(), |r| r.is_finished()) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}

struct TemporarySettings<'a> {
    backend: &'a dyn Backend,
    sink: &'a dyn Sink,
    restore: Vec<(u32, Value)>,
}

impl TemporarySettings<'_> {
    fn set(&mut self, phone: u32, op: &str, setting: &str) {
        match self.backend.device(phone, json!({"op": op, "on": true})) {
            Ok(result) => {
                let request = if let Some(previous) = result.get("previous_setting") {
                    Some(json!({"op": "RestoreRunSetting", "setting": setting, "previous": previous,
                                "enabled": result["previous_enabled"]}))
                } else if result["previous"] == "0" || result["previous"] == false {
                    // Совместимость с фермой v1 без RestoreRunSetting.
                    Some(json!({"op": op, "on": false}))
                } else {
                    None
                };
                if let Some(request) = request {
                    self.restore.push((phone, request));
                }
            }
            Err(e) => self
                .sink
                .emit("log", json!({"level": "warn", "text": format!("телефон {phone}: {setting}: {e}")})),
        }
    }
}

impl Drop for TemporarySettings<'_> {
    fn drop(&mut self) {
        for (phone, request) in self.restore.drain(..).rev() {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.backend.device(phone, request)
            }));
            if let Ok(Err(e)) = result {
                log::warn!("не удалось восстановить настройку телефона {phone}: {e}");
            }
        }
    }
}

struct RunGuard {
    owner: Arc<Runs>,
    id: String,
}

impl Drop for RunGuard {
    fn drop(&mut self) {
        let mut active = self.owner.runs.lock().unwrap_or_else(|e| e.into_inner());
        self.owner.busy.lock().unwrap_or_else(|e| e.into_inner()).retain(|_, id| id != &self.id);
        active.remove(&self.id);
    }
}
