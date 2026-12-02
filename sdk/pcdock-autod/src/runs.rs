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
use crate::lua::{run_script_with_cleanup, try_cleanup, JournalSetting, Report, RestoreSetting, RunConfig};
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
    phone_serials: HashMap<u32, String>,
    pub started_ms: u64,
    pub dir: PathBuf,
    pub log: Arc<RunLog>,
    stop: Arc<AtomicBool>,
    pub(crate) stop_confirmed: AtomicBool,
    pub(crate) finished: Arc<Mutex<Option<(u64, String)>>>,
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

#[derive(PartialEq, Eq, Hash)]
enum PhoneReservation {
    Serial(String),
    Number(u32),
}

pub struct Runs {
    data: PathBuf,
    store: Arc<ScriptStore>,
    backend: Arc<dyn Backend>,
    runs: Mutex<HashMap<String, Arc<Run>>>,
    /// Телефон → прогон, который им владеет.
    busy: Mutex<HashMap<PhoneReservation, String>>,
    restores: Arc<Mutex<HashMap<String, std::collections::VecDeque<Value>>>>,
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

/// Отсутствие поля разрешает автоматический выбор. Явный список проверяется целиком.
pub(crate) fn parse_phones(
    field: Option<&Value>,
    mut serials: Option<&mut Vec<String>>,
) -> Result<Option<Vec<u32>>, String> {
    let Some(field) = field else { return Ok(None) };
    let list = field.as_array().ok_or("phones: нужен список телефонов")?;
    let mut ids = Vec::new();
    let mut seen_ids = std::collections::HashSet::new();
    let mut seen_serials = std::collections::HashSet::new();
    for (index, phone) in list.iter().enumerate() {
        if let Some(id) = phone.as_u64().and_then(|n| u32::try_from(n).ok()) {
            if seen_ids.insert(id) {
                ids.push(id);
            }
        } else if let (Some(serial), Some(out)) = (phone.as_str(), serials.as_deref_mut()) {
            if serial.trim().is_empty() {
                return Err(format!("phones: пустой серийник на позиции {}", index + 1));
            }
            if seen_serials.insert(serial) {
                out.push(serial.to_owned());
            }
        } else {
            return Err(format!("phones: недопустимый телефон на позиции {}", index + 1));
        }
    }
    Ok(Some(ids))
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
        let restore_path = data.join("pending-settings.json");
        let restored = match fs::read(&restore_path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string())?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(error) => return Err(error.to_string()),
        };
        let runs = Arc::new(Self {
            data: data.to_path_buf(),
            store,
            backend,
            runs: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
            restores: Arc::new(Mutex::new(restored)),
            notify: Mutex::new(None),
            lua_memory_limit,
            run_timeout,
            history,
            workers: Mutex::new(Some(Vec::new())),
        });
        let weak = Arc::downgrade(&runs);
        std::thread::Builder::new().name("setting-recovery".into()).spawn(move || {
            loop {
                std::thread::sleep(Duration::from_secs(2));
                let Some(runs) = weak.upgrade() else { break };
                runs.retry_restores();
            }
        }).map_err(|error| error.to_string())?;
        Ok(runs)
    }

    fn retry_restores(&self) {
        let serials: Vec<_> = self.restores.lock().unwrap().keys().cloned().collect();
        if serials.is_empty() {
            return;
        }
        let Ok(pinned) = self.backend.pin_for_run() else { return };
        let backend = pinned.as_deref().unwrap_or(self.backend.as_ref());
        if !backend.is_available() {
            return;
        }
        let phones = backend.phones();
        for serial in serials {
            let mut candidates = phones.iter().filter(|info| info.serial.as_ref() == Some(&serial) && info.state == "ready");
            let (Some(phone), None) = (candidates.next(), candidates.next()) else { continue };
            let key = PhoneReservation::Serial(serial.clone());
            {
                let mut busy = self.busy.lock().unwrap();
                if busy.contains_key(&key) {
                    continue;
                }
                busy.insert(PhoneReservation::Serial(serial.clone()), "восстановление настроек".into());
            }
            let request = self.restores.lock().unwrap().get(&serial).and_then(|queue| queue.front()).cloned();
            if let Some(request) = request {
                if try_cleanup(|| backend.device(phone.id, request).map(|_| ())).is_ok() {
                    if let Err(error) = remove_restore(&self.data.join("pending-settings.json"), &self.restores, &serial) {
                        log::error!("{error}");
                    }
                }
            }
            self.busy.lock().unwrap().remove(&key);
        }
    }

    /// Одноразовый процесс должен дать фоновому восстановлению завершиться до запуска.
    pub fn awaiting_recovery(&self, selected: &[u32]) -> bool {
        let phones = self.backend.phones();
        let busy = self.busy.lock().unwrap();
        let pending = self.restores.lock().unwrap();
        phones.into_iter()
            .filter(|phone| if selected.is_empty() { phone.state == "ready" } else { selected.contains(&phone.id) })
            .filter_map(|phone| phone.serial)
            .any(|serial| {
                pending.contains_key(&serial)
                    || busy.get(&PhoneReservation::Serial(serial)).is_some_and(|owner| owner == "восстановление настроек")
            })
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

    pub(crate) fn subscribe(
        &self,
        id: &str,
        client: u64,
        from: u64,
        sub: crate::events::Subscriber,
    ) -> Result<bool, String> {
        if let Some(run) = self.get(id) {
            run.log.subscribe_for(Some(client), from, sub)?;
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
        self.history.report(id)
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
        let backend = self.backend.pin_for_run()?.unwrap_or_else(|| self.backend.clone());
        let known = backend.phones();
        let phones = if opts.serials.is_empty() {
            phones
        } else {
            let mut ids = phones.unwrap_or_default();
            for sn in &opts.serials {
                let mut candidates = known.iter().filter(|p| p.serial.as_deref() == Some(sn));
                let p = candidates.next().ok_or_else(|| format!("нет телефона с серийным номером {sn}"))?;
                if candidates.next().is_some() {
                    return Err(format!("несколько телефонов с серийным номером {sn}"));
                }
                if !ids.contains(&p.id) {
                    ids.push(p.id);
                }
            }
            Some(ids)
        };
        let mut wanted: Vec<u32> = match phones {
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
        let mut unique = std::collections::HashSet::new();
        wanted.retain(|id| unique.insert(*id));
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
        let phone_serials: HashMap<_, _> = known.iter()
            .filter(|p| unique.contains(&p.id))
            .filter_map(|p| p.serial.clone().map(|serial| (p.id, serial)))
            .collect();
        let reservations: Vec<_> = wanted
            .iter()
            .map(|&phone| {
                let serial = phone_serials.get(&phone).cloned();
                (phone, serial.map_or(PhoneReservation::Number(phone), PhoneReservation::Serial))
            })
            .collect();
        let mut busy = self.busy.lock().unwrap();
        if let Some((p, r)) = reservations.iter().find_map(|(phone, key)| busy.get(key).map(|r| (*phone, r))) {
            return Err(format!("телефон {p} занят прогоном {r}"));
        }
        if reservations.iter().any(|(_, key)| matches!(key, PhoneReservation::Serial(serial)
            if self.restores.lock().unwrap().contains_key(serial)))
        {
            return Err("ожидается восстановление настроек телефона после предыдущего прогона".into());
        }
        let root = self.data.join("runs");
        let (id, dir) = create_entry(&root, 'r').map_err(|e| format!("{}: {e}", root.display()))?;
        for (_, key) in reservations {
            busy.insert(key, id.clone());
        }
        drop(busy);
        let run = Arc::new(Run {
            id: id.clone(),
            script_id: meta.id.clone(),
            script_name: meta.name.clone(),
            phones: wanted.clone(),
            phone_serials,
            started_ms: now_ms(),
            dir: dir.clone(),
            log: Arc::new(RunLog::new(&id, Some(&dir))),
            stop: Arc::new(AtomicBool::new(false)),
            stop_confirmed: AtomicBool::new(false),
            finished: Arc::new(Mutex::new(None)),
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
                    me.execute_run(&r, &source, &args, only, timeout, &opts, started, backend)
                }));
                let report = result.unwrap_or_else(|_| {
                    let report = Report { status: "error".into(), tests: Vec::new(), top_level: None, error: Some("поток прогона аварийно завершился".into()), duration_ms: started.elapsed().as_millis() as u64 };
                    log::error!("поток прогона {} аварийно завершился", r.id);
                    r.log.emit("log", json!({"level": "error", "text": "поток прогона аварийно завершился"}));
                    report
                });
                let finished = now_ms();
                let mut doc = json!({
                    "run": r.id, "script": {"id": r.script_id, "name": r.script_name}, "phones": r.phones, "args": args,
                    "started": r.started_ms, "finished": finished, "status": report.status, "report": report.to_json(),
                });
                me.history.finish(&r.id, &mut doc);
                r.log.emit("run_end", doc["report"].clone());
                let status = doc["status"].as_str().unwrap_or("error").to_owned();
                drop(guard);
                *r.finished.lock().unwrap() = Some((finished, status.clone()));
                me.notify(json!({"ev": "RunEnded", "run": r.id, "status": status}));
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
        backend: Arc<dyn Backend>,
    ) -> Report {
        let readiness = r.phones.iter().try_for_each(|&phone| {
            if r.stop.load(Ordering::SeqCst) || started.elapsed() >= timeout {
                return Err("прогон остановлен до настройки телефона".into());
            }
            backend.prepare_run(phone, r.phone_serials.get(&phone).map(String::as_str))
        });
        let recorders: Vec<_> = match (&readiness, opts.record_fps) {
            (Ok(()), Some(fps)) => {
                r.phones.iter().map(|p| crate::record::start(backend.clone(), *p, fps, &r.dir)).collect()
            }
            _ => Vec::new(),
        };
        let recorders = Mutex::new(recorders);
        let (fin_backend, fin_dir, fin_phones, fin_opts) =
            (backend.clone(), r.dir.clone(), r.phones.clone(), opts.clone());
        let finalizer: crate::lua::Finalizer = Arc::new(move |sink| {
            for rec in recorders.lock().unwrap().drain(..) {
                match rec.finish_segments() {
                    Ok((paths, error)) => {
                        for path in paths {
                            sink.emit("log", json!({"level": "info", "text": format!("запись: {}", path.display())}));
                        }
                        if let Some(error) = error {
                            sink.emit("log", json!({"level": "warn", "text": format!("запись: {error}")}));
                        }
                    }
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
        let recovery = SettingRecovery {
            farm: self.backend.clone(),
            pinned: backend.clone(),
            serials: r.phone_serials.clone(),
            reconnect_until: Mutex::new(None),
        };
        let restores = self.restores.clone();
        let restore_path = self.data.join("pending-settings.json");
        let serials = r.phone_serials.clone();
        let journal: JournalSetting = Arc::new({
            let (restores, restore_path) = (restores.clone(), restore_path.clone());
            move |phone, request| {
                let Some(serial) = serials.get(&phone) else {
                    return Err("для временной настройки нужен серийный номер телефона".into());
                };
                let mut pending = restores.lock().unwrap();
                let mut next = pending.clone();
                next.entry(serial.clone()).or_default().push_front(request.clone());
                publish_restores(&restore_path, &mut pending, next)
            }
        });
        let restore: RestoreSetting = Arc::new(move |phone, request| {
            let serial = recovery.serials.get(&phone).ok_or("нет серийного номера для восстановления")?;
            if restores.lock().unwrap().get(serial).and_then(|queue| queue.front()) != Some(&request) {
                return Err("ожидается восстановление более поздней настройки".into());
            }
            recovery.restore(phone, request)?;
            remove_restore(&restore_path, &restores, serial)
        });
        let mut settings = TemporarySettings { restore: restore.clone(), pending: Vec::new() };
        let check_running = || {
            if r.stop.load(Ordering::SeqCst) {
                Err("прогон остановлен".to_owned())
            } else if started.elapsed() >= timeout {
                Err("вышло время прогона".to_owned())
            } else {
                Ok(())
            }
        };
        let setup = readiness.and_then(|()| {
            for &phone in &r.phones {
                if opts.stay_awake {
                    settings.set(backend.as_ref(), phone, "StayAwake", "stay_awake", &journal, started + timeout, &check_running)?;
                }
                let wanted = match &opts.wifi_during_run {
                    WifiRun::Off => false,
                    WifiRun::All => true,
                    WifiRun::Serials(serials) => backend
                        .phone(phone)
                        .and_then(|p| p.serial)
                        .is_some_and(|serial| serials.contains(&serial)),
                };
                if wanted {
                    settings.set(backend.as_ref(), phone, "SetWifi", "wifi", &journal, started + timeout, &check_running)?;
                }
            }
            Ok(())
        });
        cfg.timeout = Some(timeout.saturating_sub(started.elapsed()));
        let stopped_backend = backend.clone();
        run_script_with_cleanup(source, &r.script_name, &cfg, backend, sink, r.stop.clone(), setup, journal, restore,
            |errors| {
                errors.extend(settings.finish());
                if r.stop.load(Ordering::SeqCst) {
                    for &phone in &r.phones {
                        if let Err(error) = stopped_backend.prepare_run(phone, r.phone_serials.get(&phone).map(String::as_str)) {
                            errors.push(format!("не подтверждена остановка команд телефона {phone}: {error}"));
                        }
                    }
                    r.stop_confirmed.store(errors.is_empty(), Ordering::Release);
                }
            })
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

fn publish_restores(
    path: &Path,
    current: &mut HashMap<String, std::collections::VecDeque<Value>>,
    next: HashMap<String, std::collections::VecDeque<Value>>,
) -> Result<(), String> {
    use std::io::Write;
    let temp = path.with_extension("json.tmp");
    let bytes = serde_json::to_vec(&next).map_err(|error| error.to_string())?;
    (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)?;
        *current = next;
        #[cfg(unix)]
        if let Some(dir) = path.parent() {
            fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    })().map_err(|error| format!("не удалось сохранить очередь восстановления: {error}"))
}

fn remove_restore(
    path: &Path,
    restores: &Mutex<HashMap<String, std::collections::VecDeque<Value>>>,
    serial: &str,
) -> Result<(), String> {
    let mut pending = restores.lock().unwrap();
    let mut next = pending.clone();
    if let Some(queue) = next.get_mut(serial) {
        queue.pop_front();
        if queue.is_empty() {
            next.remove(serial);
        }
    }
    publish_restores(path, &mut pending, next)
}

struct SettingRecovery {
    farm: Arc<dyn Backend>,
    pinned: Arc<dyn Backend>,
    serials: HashMap<u32, String>,
    reconnect_until: Mutex<Option<Instant>>,
}

impl SettingRecovery {
    fn restore(&self, phone: u32, request: Value) -> Result<(), String> {
        let serial = self.serials.get(&phone);
        let same_phone = serial.is_none_or(|serial| {
            self.pinned.phone(phone).and_then(|info| info.serial).as_ref() == Some(serial)
        });
        let mut last_error = "исходное соединение с телефоном недоступно".to_string();
        if self.pinned.is_available() && same_phone {
            match self.pinned.device(phone, request.clone()) {
                Ok(_) => return Ok(()),
                Err(error) => last_error = error,
            }
        }
        let Some(serial) = serial else { return Err(last_error) };
        let end = *self.reconnect_until.lock().unwrap()
            .get_or_insert_with(|| Instant::now() + Duration::from_secs(10));
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(last_error);
            }
            std::thread::sleep(left.min(Duration::from_millis(250)));
            if Instant::now() >= end {
                return Err(last_error);
            }
            if let Ok(connection) = self.farm.pin_for_run() {
                let backend = connection.as_ref().unwrap_or(&self.pinned);
                if !backend.is_available() {
                    continue;
                }
                let phones = backend.phones();
                let mut matching = phones.iter().filter(|info| info.serial.as_ref() == Some(serial));
                if let (Some(info), None) = (matching.next(), matching.next()) {
                    match backend.device(info.id, request.clone()) {
                        Ok(_) => return Ok(()),
                        Err(error) => last_error = error,
                    }
                }
            }
        }
    }
}

struct TemporarySettings {
    restore: RestoreSetting,
    pending: Vec<(u32, &'static str, Value)>,
}

impl TemporarySettings {
    fn set(
        &mut self,
        backend: &dyn Backend,
        phone: u32,
        op: &str,
        setting: &'static str,
        journal: &JournalSetting,
        deadline: Instant,
        check_running: &dyn Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        check_running()?;
        let snapshot = backend.device(phone, json!({"op": "GetRunSetting", "setting": setting}))
            .map_err(|e| format!("телефон {phone}: {setting}: {e}"))?;
        let previous = snapshot.get("previous_setting").ok_or("демон не вернул исходную настройку")?;
        check_running()?;
        let request = json!({
            "op": "RestoreRunSetting", "setting": setting, "previous": previous,
            "enabled": snapshot["previous_enabled"], "scope": snapshot["scope"],
        });
        journal(phone, &request)?;
        self.pending.push((phone, setting, request));
        let remaining = deadline.saturating_duration_since(Instant::now());
        backend.device_until(phone, json!({"op": op, "on": true, "pcdock_timeout_ms": remaining.as_millis() as u64}),
            &|| check_running().is_err())
            .map(|_| ()).map_err(|e| format!("телефон {phone}: {setting}: {e}"))
    }

    fn finish(&mut self) -> Vec<String> {
        let restore = &self.restore;
        self.pending.drain(..).rev().filter_map(|(phone, setting, request)| {
            try_cleanup(|| restore(phone, request)).err()
                .map(|error| format!("не удалось восстановить {setting} на телефоне {phone}: {error}"))
        }).collect()
    }
}

impl Drop for TemporarySettings {
    fn drop(&mut self) {
        for error in self.finish() {
            log::warn!("{error}");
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
