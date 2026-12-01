//! Протокол демона автоматизации поверх общей основы (`pcdock-net`): сценарии, прогоны, прямой эфир событий.
//!
//! Идентификатор сценария во всех сообщениях называется `script` (поле `id` занято номером запроса).
//!
//! Команды (`"op"`): `Phones`, `ScriptList`, `ScriptGet`, `ScriptPut`, `ScriptRename`, `ScriptDelete`, `Run`, `Stop`,
//! `Runs`, `RunInfo`, `Subscribe`, `Artifacts`, `Artifact`, `ScriptParams`, `RunChain`, `Chains`, `ChainInfo`, `StopChain`,
//! `ScheduleList`, `SchedulePut`, `ScheduleDelete`. Всем клиентам приходят `RunStarted` и `RunEnded`;
//! события прогона (`RunEvent`) приходят подписчикам.

use std::collections::HashSet;
use std::io::Read;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pcdock_net::{Handler, Hub, Outbox, MAX_PACKET_SIZE};
use serde_json::{json, Value};

use crate::backend::{Backend, PhoneInfo};
use crate::chains::{parse_spec, Chains};
use crate::params::parse_schema;
use crate::runs::Runs;
use crate::schedule::Scheduler;
use crate::store::ScriptStore;

/// Версия протокола (в `Hello`).
pub const PROTOCOL_VERSION: u32 = 1;

/// Тип бинарного пакета: вложение прогона.
pub const KIND_ARTIFACT: u8 = 4;
const ARTIFACT_CHUNK_BYTES: usize = 128 * 1024;
const MAX_ARTIFACT_TRANSFERS: usize = 8;

pub struct Service {
    store: Arc<ScriptStore>,
    runs: Arc<Runs>,
    chains: Arc<Chains>,
    scheduler: Arc<Scheduler>,
    backend: Arc<dyn Backend>,
    artifact_transfers: Arc<Mutex<HashSet<u64>>>,
    replays: Arc<Mutex<HashSet<u64>>>,
    stop_waiters: Arc<Mutex<HashSet<u64>>>,
}

fn phone_json(p: &PhoneInfo) -> Value {
    json!({"phone": p.id, "state": p.state, "transport": p.transport, "address": p.address, "serial": p.serial,
           "name": p.name, "width": p.screen.map(|s| s.0), "height": p.screen.map(|s| s.1), "rotation": p.rotation})
}

/// Запускает демон: связывает сервис с основой и рассылку уведомлений о прогонах.
pub fn build(
    store: Arc<ScriptStore>,
    runs: Arc<Runs>,
    backend: Arc<dyn Backend>,
    token: Option<String>,
) -> Hub<()> {
    build_with(store, runs, backend, token).expect("не удалось создать цепочки и расписание").0
}

/// Демон целиком: сервер, цепочки, расписание.
pub type Built = (Hub<()>, Arc<Chains>, Arc<Scheduler>);

/// То же, но возвращает ещё цепочки и расписание (демон запускает поток расписания и останавливает цепочки при выходе).
pub fn build_with(
    store: Arc<ScriptStore>,
    runs: Arc<Runs>,
    backend: Arc<dyn Backend>,
    token: Option<String>,
) -> Result<Built, String> {
    let chains = Chains::new(runs.data_dir(), runs.clone())?;
    let scheduler = Scheduler::new(runs.data_dir(), runs.clone(), chains.clone())?;
    let hub = Hub::new(
        Service {
            store,
            runs: runs.clone(),
            chains: chains.clone(),
            scheduler: scheduler.clone(),
            backend,
            artifact_transfers: Arc::default(),
            replays: Arc::default(),
            stop_waiters: Arc::default(),
        },
        token,
    );
    let h = hub.downgrade();
    runs.set_notify(Box::new(move |v| { if let Some(hub) = h.upgrade() { hub.broadcast(|_| true, v); } }));
    let h = hub.downgrade();
    chains.set_notify(Box::new(move |v| { if let Some(hub) = h.upgrade() { hub.broadcast(|_| true, v); } }));
    Ok((hub, chains, scheduler))
}

impl Handler<()> for Service {
    fn client_data(&self) {}

    fn hello(&self) -> Value {
        json!({"ev": "Hello", "protocol": PROTOCOL_VERSION, "server": format!("pcdock-autod/{}", env!("CARGO_PKG_VERSION")), "role": "autod"})
    }

    fn on_json(&self, hub: &Hub<()>, client: u64, id: Option<u64>, msg: Value) {
        let op = msg["op"].as_str().unwrap_or("").to_string();
        let reply = |v: Value| hub.reply(client, id, v);
        let fail = |e: String| hub.error(client, id, e);
        let str_of = |k: &str| msg[k].as_str().map(String::from);
        match op.as_str() {
            "Phones" => {
                let phones = self.backend.phones();
                reply(json!({"ev": "Phones", "phones": phones.iter().map(|p| p.id).collect::<Vec<_>>(),
                             "details": phones.iter().map(phone_json).collect::<Vec<_>>()}))
            }
            "ScriptList" => match self.store.list() {
                Ok(list) => reply(json!({"ev": "Scripts", "scripts": list.iter().map(|m| json!({
                    "script": m.id, "name": m.name, "created": m.created_ms, "updated": m.updated_ms, "size": m.size,
                })).collect::<Vec<_>>()})),
                Err(e) => fail(e),
            },
            "ScriptGet" => match self.store.get(&str_of("script").unwrap_or_default()) {
                Ok((m, source)) => reply(
                    json!({"ev": "Script", "script": m.id, "name": m.name, "source": source, "updated": m.updated_ms}),
                ),
                Err(e) => fail(e),
            },
            "ScriptPut" => {
                let (Some(name), Some(source)) = (str_of("name"), str_of("source")) else {
                    return fail("плохая команда: нужны name и source".into());
                };
                match self.store.put(str_of("script").as_deref(), &name, &source) {
                    Ok(m) => reply(json!({"ev": "ScriptSaved", "script": m.id, "name": m.name})),
                    Err(e) => fail(e),
                }
            }
            "ScriptRename" => match self
                .store
                .rename(&str_of("script").unwrap_or_default(), &str_of("name").unwrap_or_default())
            {
                Ok(()) => reply(json!({"ev": "Ok"})),
                Err(e) => fail(e),
            },
            "ScriptDelete" => match self.store.delete(&str_of("script").unwrap_or_default()) {
                Ok(()) => reply(json!({"ev": "Ok"})),
                Err(e) => fail(e),
            },
            "Run" => {
                let Some(script) = str_of("script") else {
                    return fail("плохая команда: нужен script".into());
                };
                let mut serials = Vec::new();
                let phones = match crate::runs::parse_phones(msg.get("phones"), Some(&mut serials)) {
                    Ok(phones) => phones,
                    Err(error) => return fail(error),
                };
                let only = if let Some(tests) = msg.get("tests").filter(|value| !value.is_null()) {
                    let Some(tests) = tests.as_array().and_then(|tests| {
                        tests.iter().map(|test| test.as_str().map(String::from)).collect::<Option<Vec<_>>>()
                    }) else {
                        return fail("tests должен быть массивом строк".into());
                    };
                    Some(tests)
                } else {
                    None
                };
                let timeout = if msg["timeout"].is_null() {
                    None
                } else {
                    let Some(timeout) =
                        msg["timeout"].as_f64().and_then(|secs| Duration::try_from_secs_f64(secs).ok())
                    else {
                        return fail("неверный таймаут прогона".into());
                    };
                    Some(timeout)
                };
                let args = if msg["args"].is_null() { json!({}) } else { msg["args"].clone() };
                let opts = crate::runs::RunOptions {
                    stay_awake: msg["stay_awake"].as_bool().unwrap_or(false),
                    device_logs: msg["device_logs"].as_bool().unwrap_or(false),
                    exit_info: msg["exit_info"]
                        .as_array()
                        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                        .unwrap_or_default(),
                    record_fps: msg["record"].as_f64().filter(|f| *f > 0.0 && *f <= 30.0),
                    wifi_during_run: match &msg["wifi_during_run"] {
                        Value::Bool(true) => crate::runs::WifiRun::All,
                        Value::Array(a) => crate::runs::WifiRun::Serials(
                            a.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
                        ),
                        _ => crate::runs::WifiRun::Off,
                    },
                    check_url: msg["check_url"].as_str().map(String::from),
                    serials,
                };
                match self.runs.start_with(&script, phones, args, only, timeout, opts) {
                    Ok(run) => {
                        reply(
                            json!({"ev": "RunStarted", "run": run.id, "script": run.script_id, "name": run.script_name, "phones": run.phones}),
                        );
                        // По умолчанию запустивший сразу смотрит прогон с начала.
                        if msg["follow"].as_bool().unwrap_or(true) {
                            let log = run.log.clone();
                            if let Err(error) = self.replay_async(hub, client, None, move |subscriber| {
                                log.subscribe_for(Some(client), 0, subscriber())?;
                                Ok(true)
                            }) {
                                hub.error(client, None, error);
                            }
                        }
                    }
                    Err(e) => fail(e),
                }
            }
            "ScriptParams" => match self.store.get(&str_of("script").unwrap_or_default()) {
                Ok((m, source)) => match parse_schema(&source) {
                    Ok(p) => reply(json!({"ev": "ScriptParams", "script": m.id,
                                          "params": p.iter().map(|x| x.to_json()).collect::<Vec<_>>()})),
                    Err(e) => fail(e),
                },
                Err(e) => fail(e),
            },
            "RunChain" => match parse_spec(&msg) {
                Ok(spec) => match self.chains.start(spec) {
                    Ok(c) => {
                        reply(json!({"ev": "ChainStarted", "chain": c.id, "name": c.name}));
                        if msg["follow"].as_bool().unwrap_or(true) {
                            let log = c.log.clone();
                            if let Err(error) = self.replay_async(hub, client, None, move |subscriber| {
                                log.subscribe_for(Some(client), 0, subscriber())?;
                                Ok(true)
                            }) {
                                hub.error(client, None, error);
                            }
                        }
                    }
                    Err(e) => fail(e),
                },
                Err(e) => fail(e),
            },
            "Chains" => reply(json!({"ev": "Chains", "chains": self.chains.list()})),
            "ChainInfo" => {
                let chain = str_of("chain").unwrap_or_default();
                match (self.chains.summary(&chain), self.chains.report(&chain)) {
                    (summary, report) if summary.is_some() || report.is_some() => {
                        reply(json!({"ev": "Chain", "chain": chain, "summary": summary, "report": report}))
                    }
                    _ => fail(format!("нет цепочки {chain}")),
                }
            }
            "StopChain" => {
                if self.chains.stop(&str_of("chain").unwrap_or_default()) {
                    reply(json!({"ev": "Ok"}))
                } else {
                    fail("нет идущей цепочки".into())
                }
            }
            "ScheduleList" => {
                let offset = msg["offset"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0);
                let limit = msg["limit"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(usize::MAX);
                match self.scheduler.page(offset, limit.max(1)) {
                    Ok(page) => reply(page),
                    Err(error) => fail(error),
                }
            }
            "SchedulePut" => match self.scheduler.put(str_of("schedule").as_deref(), &msg) {
                Ok(id) => reply(json!({"ev": "ScheduleSaved", "schedule": id})),
                Err(e) => fail(e),
            },
            "ScheduleDelete" => match self.scheduler.delete(&str_of("schedule").unwrap_or_default()) {
                Ok(()) => reply(json!({"ev": "Ok"})),
                Err(e) => fail(e),
            },
            "Stop" => {
                let name = str_of("run").unwrap_or_default();
                let Some(run) = self.runs.get(&name).filter(|run| !run.is_finished()) else {
                    return fail("нет идущего прогона".into());
                };
                let slot = {
                    let mut waiters = self.stop_waiters.lock().unwrap();
                    if !waiters.insert(client) {
                        return fail("уже ожидается остановка прогона".into());
                    }
                    ArtifactSlot(self.stop_waiters.clone(), client)
                };
                if !self.runs.stop(&name) {
                    return fail("прогон уже завершён".into());
                }
                let hub = hub.clone();
                let result = std::thread::Builder::new().name(format!("stop-{client}")).spawn(move || {
                    let _slot = slot;
                    while !run.is_finished() && hub.role_of(client).as_ref() != "none" {
                        std::thread::sleep(Duration::from_millis(25));
                    }
                    if run.stop_confirmed.load(std::sync::atomic::Ordering::Acquire) {
                        hub.reply(client, id, json!({"ev": "Ok"}));
                    } else {
                        hub.error(client, id, "остановка запрошена, завершение команд телефона не подтверждено");
                    }
                });
                if let Err(error) = result {
                    fail(format!("остановка запрошена, не удалось дождаться ответа: {error}"));
                }
            }
            "Runs" => reply(json!({"ev": "Runs", "runs": self.runs.list()})),
            "RunInfo" => {
                let run = str_of("run").unwrap_or_default();
                match (self.runs.summary(&run), self.runs.report(&run)) {
                    (summary, report) if summary.is_some() || report.is_some() => reply(
                        json!({"ev": "Run", "run": run, "summary": summary, "report": report, "artifacts": self.runs.artifacts(&run)}),
                    ),
                    _ => fail(format!("нет прогона {run}")),
                }
            }
            "Subscribe" => {
                let run = str_of("run").unwrap_or_default();
                let from = msg["from"].as_u64().unwrap_or(0);
                let (chains, runs) = (self.chains.clone(), self.runs.clone());
                if let Err(error) = self.replay_async(hub, client, id, move |subscriber| {
                    if chains.subscribe(&run, client, from, subscriber())?
                        || runs.subscribe(&run, client, from, subscriber())?
                    {
                        Ok(true)
                    } else {
                        Err(format!("нет прогона {run}"))
                    }
                }) {
                    fail(error);
                }
            }
            "Artifacts" => reply(
                json!({"ev": "Artifacts", "run": str_of("run"), "names": self.runs.artifacts(&str_of("run").unwrap_or_default())}),
            ),
            "Artifact" => {
                let (run, name) = (str_of("run").unwrap_or_default(), str_of("name").unwrap_or_default());
                let chunked = msg["chunked"].as_bool().unwrap_or(false);
                if let Err(e) = self.send_artifact(hub, client, id, run, name, chunked) {
                    fail(e);
                }
            }
            other => fail(format!("неизвестная команда {other:?}")),
        }
    }
}

struct ArtifactSlot(Arc<Mutex<HashSet<u64>>>, u64);

impl Drop for ArtifactSlot {
    fn drop(&mut self) {
        self.0.lock().unwrap().remove(&self.1);
    }
}

impl Service {
    fn send_artifact(
        &self,
        hub: &Hub<()>,
        client: u64,
        id: Option<u64>,
        run: String,
        name: String,
        chunked: bool,
    ) -> Result<(), String> {
        let (file, size) = self.runs.open_artifact(&run, &name)?;
        if !chunked && size > (MAX_PACKET_SIZE - name.len() - 2) as u64 {
            return Err("вложение не вмещается в пакет: запросите Artifact с chunked: true".into());
        }
        let out = hub.with_clients(|clients| clients.get(&client).map(|c| c.out.clone()));
        let Some(out) = out else { return Ok(()) };
        let slot = {
            let mut active = self.artifact_transfers.lock().unwrap();
            if active.len() >= MAX_ARTIFACT_TRANSFERS || !active.insert(client) {
                return Err("busy: достигнут предел скачивания вложений".into());
            }
            ArtifactSlot(self.artifact_transfers.clone(), client)
        };
        let hub = hub.clone();
        std::thread::Builder::new()
            .name(format!("artifact-{client}"))
            .spawn(move || {
                let _slot = slot;
                let mut meta = json!({"ev": "Artifact", "run": run, "name": name, "size": size});
                if chunked {
                    meta["chunked"] = json!(true);
                }
                hub.reply(client, id, meta);
                match stream_artifact(&out, file, size, &name, chunked) {
                    Ok(()) if chunked => hub.reply(
                        client,
                        None,
                        json!({"ev": "ArtifactDone", "run": run, "name": name, "size": size}),
                    ),
                    Ok(()) => {}
                    Err(e) => hub.reply(
                        client,
                        None,
                        json!({"ev": "ArtifactFailed", "run": run, "name": name, "detail": e}),
                    ),
                }
            })
            .map(|_| ())
            .map_err(|e| format!("не удалось начать скачивание: {e}"))
    }
}

fn stream_artifact(
    out: &Outbox,
    mut file: impl Read,
    size: u64,
    name: &str,
    chunked: bool,
) -> Result<(), String> {
    let mut prefix = vec![name.len() as u8];
    prefix.extend_from_slice(name.as_bytes());
    let mut offset = 0u64;
    loop {
        let length = if chunked { (size - offset).min(ARTIFACT_CHUNK_BYTES as u64) } else { size } as usize;
        let mut payload = prefix.clone();
        if chunked {
            payload.extend_from_slice(&offset.to_le_bytes());
        }
        let header = payload.len();
        payload.resize(header + length, 0);
        file.read_exact(&mut payload[header..]).map_err(|e| e.to_string())?;
        if !out.bulk(KIND_ARTIFACT, payload) {
            return Err("соединение закрыто".into());
        }
        offset += length as u64;
        if offset == size {
            break;
        }
    }
    if chunked && !out.wait_bulk_drained(Duration::from_secs(30)) {
        return Err("клиент не прочитал вложение".into());
    }
    Ok(())
}

impl Service {
    fn replay_async(
        &self,
        hub: &Hub<()>,
        client: u64,
        id: Option<u64>,
        replay: impl FnOnce(&dyn Fn() -> crate::events::Subscriber) -> Result<bool, String> + Send + 'static,
    ) -> Result<(), String> {
        let out = hub.with_clients(|clients| clients.get(&client).map(|c| c.out.clone()))
            .ok_or("клиент отключился")?;
        let slot = {
            let mut active = self.replays.lock().unwrap();
            if active.len() >= MAX_ARTIFACT_TRANSFERS || !active.insert(client) {
                return Err("busy: выдача истории уже выполняется".into());
            }
            ArtifactSlot(self.replays.clone(), client)
        };
        let hub = hub.clone();
        std::thread::Builder::new().name(format!("replay-{client}")).spawn(move || {
            use std::sync::atomic::{AtomicBool, Ordering};
            let _slot = slot;
            let replaying = Arc::new(AtomicBool::new(true));
            let failed = Arc::new(AtomicBool::new(false));
            let subscriber = || {
                let (out, replaying, failed) = (out.clone(), replaying.clone(), failed.clone());
                Box::new(move |event: &Value| {
                    if !replaying.load(Ordering::Acquire) {
                        return out.json(event.to_string());
                    }
                    let sent = out.json_wait(event.to_string(), Duration::from_secs(5));
                    if !sent {
                        failed.store(true, Ordering::Release);
                    }
                    sent
                }) as crate::events::Subscriber
            };
            let result = replay(&subscriber);
            let reply = match result {
                Ok(true) if failed.load(Ordering::Acquire) => Some(json!({"ev":"Error","detail":"клиент не успел получить историю"})),
                Ok(true) => id.map(|_| json!({"ev":"Ok"})),
                Ok(false) => Some(json!({"ev":"Error","detail":"история недоступна"})),
                Err(error) => Some(json!({"ev":"Error","detail":error})),
            };
            if let Some(reply) = reply {
                hub.reply_wait(client, id, reply, Duration::from_secs(5));
            }
            replaying.store(false, Ordering::Release);
        }).map(|_| ()).map_err(|error| format!("не удалось запустить выдачу истории: {error}"))
    }
}
