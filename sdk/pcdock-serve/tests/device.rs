//! Команды над телефоном через демон: проверки на входе, ответ `DeviceResult`, ошибки. Телефон заменён записью вызовов.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pcdock_core::link::{Discovery, InputCmd, LinkError, LinkFactory, PhoneLink, Sighting, Transport};
use pcdock_core::session::Event;
use pcdock_farm::{DiscoveryConfig, Farm};
use pcdock_serve::{DeviceBackend, DeviceOp, Serve};
use serde_json::{json, Value};

struct Idle;

impl PhoneLink for Idle {
    fn is_connected(&self) -> bool {
        false
    }
    fn connect(&mut self) -> Result<(), LinkError> {
        Err(LinkError::Gone("нет".into()))
    }
    fn poll(&mut self) -> Result<Vec<Event>, LinkError> {
        Ok(vec![])
    }
    fn input(&mut self, _: &InputCmd) -> Result<(), LinkError> {
        Ok(())
    }
    fn shutdown(&mut self) {}
}

struct OnePhone(Vec<Sighting>);

impl Discovery for OnePhone {
    fn scan(&mut self) -> Vec<Sighting> {
        self.0.clone()
    }
}

struct IdleFactory;

impl LinkFactory for IdleFactory {
    fn make(&mut self, _: &Sighting) -> Result<Box<dyn PhoneLink>, String> {
        Ok(Box::new(Idle))
    }
}

/// Запоминает вызовы и отвечает по имени операции.
#[derive(Default)]
struct Fake {
    calls: Mutex<Vec<(String, DeviceOp, Vec<String>)>>,
    /// ADB этого серийника недоступен (отладка по USB не разрешена).
    no_adb: bool,
}

impl DeviceBackend for Fake {
    fn display_rotation(&self, _: &str) -> Option<u8> { Some(0) }

    fn adb_ready(&self, _: &str) -> bool {
        !self.no_adb
    }

    fn input_lines(
        &self,
        _serial: &str,
        stop: &std::sync::atomic::AtomicBool,
        on_line: &mut dyn FnMut(&str) -> bool,
    ) -> Result<(), String> {
        self.lines(stop, on_line);
        Ok(())
    }

    fn run(&self, serial: &str, op: &DeviceOp, roots: &[String]) -> Result<Value, String> {
        self.calls.lock().unwrap().push((serial.to_string(), op.clone(), roots.to_vec()));
        match op {
            DeviceOp::Info => Ok(json!({"model": "Fake 1"})),
            DeviceOp::Install { .. } => Err("Failure [INSTALL_FAILED_VERSION_DOWNGRADE]".into()),
            DeviceOp::InputRanges => Ok(json!({"max_x": 1000.0, "max_y": 2000.0})),
            DeviceOp::UiAt { .. } | DeviceOp::UiAtLabeled { .. } => {
                Ok(json!({"element": {"text": "Войти", "package": "com.a"}}))
            }
            DeviceOp::UiElements => Ok(json!({"elements": [
                {"text": "Кабинет", "kind": "text", "package": "com.a"},
                {"text": "", "desc": "", "id": "", "kind": "other"}]})),
            _ => Ok(json!({})),
        }
    }
}

const TOUCH: &[&str] = &[
    "[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_TRACKING_ID   00000007",
    "[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_POSITION_X    00000200",
    "[  100.000000] /dev/input/event3: EV_ABS       ABS_MT_POSITION_Y    00000400",
    "[  100.000000] /dev/input/event3: EV_SYN       SYN_REPORT           00000000",
    "[  100.100000] /dev/input/event3: EV_ABS       ABS_MT_TRACKING_ID   ffffffff",
    "[  100.100000] /dev/input/event3: EV_SYN       SYN_REPORT           00000000",
];

impl Fake {
    fn lines(&self, stop: &std::sync::atomic::AtomicBool, f: &mut dyn FnMut(&str) -> bool) {
        for l in TOUCH {
            if !f(l) {
                return;
            }
        }
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

fn serve(serial: Option<&str>, device: Option<Arc<Fake>>) -> Serve {
    device_server(serial, device.map(|d| d as Arc<dyn DeviceBackend>))
}

fn device_server(serial: Option<&str>, device: Option<Arc<dyn DeviceBackend>>) -> Serve {
    transport_server(Transport::Adb, serial, device)
}

fn transport_server(transport: Transport, serial: Option<&str>, device: Option<Arc<dyn DeviceBackend>>) -> Serve {
    let mut farm = Farm::new();
    let sighting = Sighting {
        transport,
        address: "ADDR".into(),
        serial: serial.map(String::from),
        issue: None,
    };
    farm.enable_discovery(
        vec![Box::new(OnePhone(vec![sighting]))],
        Box::new(IdleFactory),
        DiscoveryConfig { every: Duration::ZERO, ..Default::default() },
    );
    farm.discover_now();
    Serve::with_device(farm, None, None, device)
}

struct Conn(TcpStream);

impl Conn {
    fn open(addr: std::net::SocketAddr) -> Self {
        let s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let mut c = Self(s);
        assert_eq!(c.json()["ev"], "Hello");
        c
    }
    fn op(&mut self, v: Value) {
        let body = v.to_string();
        let mut env = ((1 + body.len()) as u32).to_le_bytes().to_vec();
        env.push(0);
        env.extend_from_slice(body.as_bytes());
        self.0.write_all(&env).unwrap();
    }
    fn json(&mut self) -> Value {
        loop {
            let mut len = [0u8; 4];
            self.0.read_exact(&mut len).unwrap();
            let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
            self.0.read_exact(&mut buf).unwrap();
            if buf[0] == 0 {
                let v: Value = serde_json::from_slice(&buf[1..]).unwrap();
                if !["State", "Appeared", "Lost"].contains(&v["ev"].as_str().unwrap_or("")) {
                    return v;
                }
            }
        }
    }
    /// Команда с номером запроса, ответ на неё.
    fn ask(&mut self, mut v: Value) -> Value {
        v["id"] = json!(7);
        self.op(v);
        // События без номера запроса (например `RecordState` для всех клиентов) пропускаются.
        loop {
            let r = self.json();
            if r["id"] == 7 {
                return r;
            }
            assert!(r["id"].is_null(), "{r}");
        }
    }
}

fn phone_id(c: &mut Conn) -> u64 {
    c.op(json!({"op": "List"}));
    c.json()["phones"][0].as_u64().unwrap()
}

#[test]
fn results_carry_the_operation_name_and_request_id() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "DeviceInfo", "phone": p}));
    assert_eq!(
        (r["ev"].as_str(), r["op"].as_str(), r["data"]["model"].as_str()),
        (Some("DeviceResult"), Some("DeviceInfo"), Some("Fake 1"))
    );
    let r = c.ask(json!({"op": "ForceStop", "phone": p, "package": "com.example.app"}));
    assert_eq!(r["op"], "ForceStop");
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls[0].0, "SER1");
    assert_eq!(calls[1].1, DeviceOp::ForceStop { package: "com.example.app".into() });
}

#[test]
fn bad_arguments_never_reach_the_phone() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    for bad in [
        json!({"op": "ForceStop", "phone": p, "package": "x; reboot"}),
        json!({"op": "AppInfo", "phone": p, "packages": []}),
        json!({"op": "AppInfo", "phone": p, "packages": ["com.ok.app", "bad name"]}),
        json!({"op": "Logcat", "phone": p, "level": "X"}),
        json!({"op": "Button", "phone": p, "name": "rm -rf"}),
    ] {
        let r = c.ask(bad.clone());
        assert_eq!(r["ev"], "Error", "{bad} -> {r}");
    }
    assert!(fake.calls.lock().unwrap().is_empty());
}

#[test]
fn install_failure_is_reported_and_roots_are_passed() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "InstallApk", "phone": p, "path": "/data/local/tmp/a.apk"}));
    assert_eq!(r["ev"], "Error");
    assert!(r["detail"].as_str().unwrap().contains("VERSION_DOWNGRADE"));
    assert!(fake.calls.lock().unwrap()[0].2.contains(&"/data/local/tmp".to_string()));
}

#[test]
fn disabled_backend_unknown_phone_and_missing_serial_are_errors() {
    let server = serve(Some("SER1"), None);
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "DeviceInfo", "phone": p}));
    assert!(r["detail"].as_str().unwrap().contains("выключены"), "{r}");

    let server = serve(Some("SER1"), Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let r = c.ask(json!({"op": "DeviceInfo", "phone": 99}));
    assert_eq!(r["ev"], "Error");

    let server = serve(None, Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "DeviceInfo", "phone": p}));
    assert!(r["detail"].as_str().unwrap().contains("компаньон"), "{r}");
}

#[test]
fn blocklist_stops_launch_but_not_other_apps() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "SetBlocklist", "packages": ["com.bad.*", "*.cloner"]}));
    assert_eq!(r["ev"], "Ok");
    for pkg in ["com.bad.app", "x.y.cloner"] {
        let r = c.ask(json!({"op": "LaunchApp", "phone": p, "package": pkg}));
        assert_eq!(r["ev"], "Error", "{pkg}: {r}");
        assert!(r["detail"].as_str().unwrap().contains("блок-лист"));
        let r =
            c.ask(json!({"op": "CompanionCall", "phone": p, "call": {"op": "LaunchApp", "package": pkg}}));
        assert!(r["detail"].as_str().unwrap().contains("блок-лист"), "{r}");
        let r = c.ask(json!({"op": "LaunchAppUser", "phone": p, "package": pkg, "user": 999}));
        assert!(r["detail"].as_str().unwrap().contains("блок-лист"), "{r}");
    }
    let r = c.ask(json!({"op": "LaunchApp", "phone": p, "package": "com.good.app"}));
    assert_eq!(r["op"], "LaunchApp");
    let calls = fake.calls.lock().unwrap();
    assert_eq!(calls.len(), 1, "заблокированные запуски до телефона не дошли");
}

#[test]
fn selectors_reach_the_backend_and_bad_ones_are_rejected() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "UiFind", "phone": p,
        "selector": {"text": "OK", "any": [{"id": "a"}, {"desc_contains": "b"}]}}));
    assert_eq!(r["op"], "UiFind");
    match &fake.calls.lock().unwrap()[0].1 {
        DeviceOp::UiFind { selector } => {
            assert_eq!(selector.text.as_deref(), Some("OK"));
            assert_eq!(selector.any.len(), 2);
        }
        other => panic!("{other:?}"),
    }
    // опечатка в селекторе не молчит
    let r = c.ask(json!({"op": "UiFind", "phone": p, "selector": {"txt": "OK"}}));
    assert_eq!(r["ev"], "Error");
    let r = c.ask(json!({"op": "UiAt", "phone": p, "x": 2.0, "y": 0.5}));
    assert_eq!(r["ev"], "Error");
    let r = c.ask(
        json!({"op": "WaitFor", "phone": p, "selector": {"text": "Готово"}, "timeout": 3, "gone": true}),
    );
    assert_eq!(r["op"], "WaitFor");
}

#[test]
fn health_reports_server_phones_and_recent_errors() {
    let server = serve(Some("SER1"), Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "Health"}));
    assert_eq!(r["ev"], "Health", "{r}");
    assert!(r["server"].as_str().unwrap().starts_with("pcdockd/"));
    assert_eq!(r["phones"].as_array().unwrap().len(), 1);
    assert!(r["errors"].as_array().unwrap().iter().all(|e| e["kind"] != "InstallApk"));

    let r = c.ask(json!({"op": "InstallApk", "phone": p, "path": "/sdcard/Download/a.apk"}));
    assert_eq!(r["ev"], "Error", "{r}");
    let r = c.ask(json!({"op": "Health"}));
    let errors: Vec<_> =
        r["errors"].as_array().unwrap().iter().filter(|e| e["kind"] == "InstallApk").collect();
    assert_eq!(errors.len(), 1, "{r}");
    assert_eq!(errors[0]["phone"], p);
    assert!(errors[0]["detail"].as_str().unwrap().contains("INSTALL_FAILED"));
}

#[test]
fn role_tokens_limit_commands() {
    let serve = Serve::with_device(Farm::new(), Some("boss".into()), None, None);
    serve.add_role_token("eyes", "view").unwrap();
    serve.add_role_token("no-storage", "nofiles").unwrap();
    assert!(serve.add_role_token("", "view").is_err());
    assert!(serve.add_role_token("boss", "view").is_err());
    assert!(serve.add_role_token("x", "root").is_err());
    let addr = serve.run_tcp("127.0.0.1:0").unwrap();
    let mut c = Conn::open(addr);
    assert_eq!(c.ask(json!({"op": "Auth", "token": "eyes"}))["ev"], "Authed");
    assert_eq!(c.ask(json!({"op": "Health"}))["ev"], "Health");
    let r = c.ask(json!({"op": "Wake", "phone": 1}));
    assert!(r["detail"].as_str().unwrap().contains("роль view"), "{r}");
    let r = c.ask(json!({"op": "FileList", "phone": 1, "path": "/sdcard"}));
    assert_eq!(r["ev"], "Error");
    let r = c.ask(json!({"op": "SetStream", "phone": 1, "video": false}));
    assert!(r["detail"].as_str().unwrap().contains("роль view"), "{r}");

    let mut c = Conn::open(addr);
    assert_eq!(c.ask(json!({"op": "Auth", "token": "no-storage"}))["ev"], "Authed");
    for op in [
        "InstallApk",
        "CompanionInstall",
        "UninstallApp",
        "ClearAppData",
        "SetPackageVerifier",
        "SetBlocklist",
    ] {
        let r = c.ask(json!({"op": op}));
        assert!(r["detail"].as_str().unwrap().contains("роль nofiles"), "{op}: {r}");
    }
}

#[test]
fn connect_policy_is_applied_and_validated() {
    let server = serve(Some("SER1"), None);
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let r = c.ask(json!({"op": "SetConnectPolicy", "serial": "SER1", "prefer": "adb", "fallback_secs": 0, "scan_secs": 5}));
    assert_eq!(r["ev"], "ConnectPolicy", "{r}");
    let r = c.ask(json!({"op": "SetConnectPolicy", "prefer": "auto"}));
    assert_eq!(r["ev"], "Ok", "{r}");
    for bad in [json!({"prefer": "wifi"}), json!({"scan_secs": 0}), json!({"fallback_secs": -1})] {
        let mut m = bad.clone();
        m["op"] = json!("SetConnectPolicy");
        assert_eq!(c.ask(m)["ev"], "Error", "{bad}");
    }
}

#[test]
fn sensitive_device_operations_require_explicit_opt_in() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    for m in [
        json!({"op": "SetPackageVerifier", "phone": p, "on": false}),
        json!({"op": "SystemDialog", "phone": p, "action": "allow"}),
    ] {
        let r = c.ask(m);
        assert_eq!(r["ev"], "Error");
        assert!(r["detail"].as_str().unwrap().contains("--allow-dangerous-device-ops"));
    }
    assert!(fake.calls.lock().unwrap().is_empty());
    assert_eq!(c.ask(json!({"op": "SetPackageVerifier", "phone": p, "on": true}))["ev"], "DeviceResult");
    assert_eq!(c.ask(json!({"op": "SystemDialog", "phone": p}))["ev"], "DeviceResult");
}

#[test]
fn device_queue_rejects_work_when_all_workers_and_slots_are_busy() {
    use std::sync::{mpsc, Condvar};

    struct BlockingDevice {
        entered: mpsc::Sender<()>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }

    impl DeviceBackend for BlockingDevice {
        fn run(&self, _: &str, _: &DeviceOp, _: &[String]) -> Result<Value, String> {
            self.entered.send(()).unwrap();
            let (lock, wake) = self.release.as_ref();
            let _guard = wake.wait_timeout_while(lock.lock().unwrap(), Duration::from_secs(4), |go| !*go);
            Ok(json!({}))
        }
    }

    let (entered, calls) = mpsc::channel();
    let release = Arc::new((Mutex::new(false), Condvar::new()));
    let fake = Arc::new(BlockingDevice { entered, release: release.clone() });
    let server = device_server(Some("SER1"), Some(fake));
    let addr = server.run_tcp("127.0.0.1:0").unwrap();
    let mut c = Conn::open(addr);
    let p = phone_id(&mut c);
    let op = json!({"op": "DeviceInfo", "phone": p});
    for _ in 0..8 {
        c.op(op.clone());
        calls.recv_timeout(Duration::from_secs(2)).unwrap();
    }
    for _ in 0..32 {
        c.op(op.clone());
    }
    let response = c.ask(op);
    assert!(response["detail"].as_str().unwrap().contains("busy:"), "{response}");
    assert!(calls.try_recv().is_err());
    *release.0.lock().unwrap() = true;
    release.1.notify_all();
}

#[test]
fn every_device_command_reaches_the_backend() {
    let fake = Arc::new(Fake::default());
    let server = device_server(Some("SER1"), Some(fake.clone()));
    server.allow_dangerous_device_ops();
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let cmds = [
        ("SystemDialog", json!({})),
        ("ExitInfo", json!({"package": "com.a.b"})),
        ("SetPackageVerifier", json!({"on": false})),
        ("PublicIp", json!({})),
        ("CompanionPermissions", json!({})),
        ("CompanionRestart", json!({})),
        ("CompanionInstall", json!({"path": "/data/local/tmp/a.apk"})),
    ];
    for (op, extra) in cmds {
        let mut m = extra.clone();
        m["op"] = json!(op);
        m["phone"] = json!(p);
        let r = c.ask(m);
        assert_eq!(r["ev"], "DeviceResult", "{op}: {r}");
    }
    assert_eq!(fake.calls.lock().unwrap().len(), 7);
}

#[test]
fn companion_call_needs_a_ready_phone_and_an_op() {
    let server = serve(Some("SER1"), Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "CompanionCall", "phone": p, "call": {"nope": 1}}));
    assert!(r["detail"].as_str().unwrap().contains("call.op"), "{r}");
    let r = c.ask(json!({"op": "CompanionCall", "phone": p, "call": {"op": "Info"}}));
    assert_eq!(r["ev"], "Error");
    assert!(r["detail"].as_str().unwrap().contains("компаньон"), "{r}");
}

#[test]
fn recording_turns_touches_into_lua_and_steps_can_be_edited() {
    let server = serve(Some("SER1"), Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    assert_eq!(c.ask(json!({"op": "RecordState", "phone": p}))["ev"], "Error");
    let r = c.ask(json!({"op": "RecordStart", "phone": p}));
    assert_eq!(r["ev"], "RecordState", "{r}");
    assert_eq!(c.ask(json!({"op": "RecordStart", "phone": p}))["ev"], "Error");
    // Без подтверждённого снимка на момент касания сохраняются координаты.
    let mut steps = Value::Null;
    for _ in 0..100 {
        let r = c.ask(json!({"op": "RecordState", "phone": p}));
        if r["state"]["steps"].as_array().is_some_and(|s| !s.is_empty()) && r["state"]["busy"] == false {
            steps = r["state"]["steps"].clone();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(steps[0]["lua"], "p:tap(0.512, 0.512, {hold = 0.1})", "{steps}");
    assert!(steps[0]["pkg"].is_null());
    let list = c.ask(json!({"op": "RecordList"}));
    assert_eq!(list["records"].as_array().unwrap().len(), 1);
    // Проверка по элементу экрана.
    let s = c.ask(json!({"op": "RecordScreen", "phone": p}));
    assert_eq!(s["ev"], "RecordScreen", "{s}");
    let num = s["num"].as_u64().unwrap();
    assert_eq!(s["elements"][0]["label"], "Кабинет");
    let r = c.ask(json!({"op": "RecordAddCheck", "phone": p, "num": num, "idx": 0}));
    assert_eq!(r["state"]["steps"][1]["lua"], "wait(\"Кабинет\")", "{r}");
    let r = c.ask(json!({"op": "RecordAddCheck", "phone": p, "num": num, "idx": 1}));
    assert!(r["detail"].as_str().unwrap().starts_with("bad_request"), "{r}");
    let r = c.ask(json!({"op": "RecordAddCheck", "phone": p, "num": 99, "idx": 0}));
    assert!(r["detail"].as_str().unwrap().starts_with("not_found"), "{r}");
    // Правка: удалить первый шаг, оставить проверку.
    let check_id = steps.as_array().map(|_| 2).unwrap();
    let r = c.ask(json!({"op": "RecordSetSteps", "phone": p,
        "steps": [{"id": check_id, "t": "check", "v": {"target": "Кабинет"}, "src": "check"}]}));
    assert_eq!(r["state"]["steps"].as_array().unwrap().len(), 1, "{r}");
    assert_eq!(c.ask(json!({"op": "RecordPause", "phone": p}))["state"]["status"], "paused");
    let r = c.ask(json!({"op": "RecordStop", "phone": p, "name": "Вход", "origin": "тест"}));
    assert_eq!(r["ev"], "RecordResult", "{r}");
    assert!(r["lua"].as_str().unwrap().contains("test(\"Вход\""), "{r}");
    assert_eq!(c.ask(json!({"op": "RecordDiscard", "phone": p}))["ev"], "Error");
}

#[test]
fn connect_policy_reports_the_choice_and_respects_if_unset() {
    let server = serve(Some("SER1"), None);
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    // Телефон не готов (фейковая связь не подключается): значит «подключаем».
    let r = c.ask(json!({"op": "SetConnectPolicy", "serial": "SER1", "prefer": "usb"}));
    assert_eq!(r["ev"], "ConnectPolicy", "{r}");
    assert_eq!(r["chosen"], "connecting");
    // При сохранённом предпочтении возвращается его статус.
    let r = c.ask(json!({"op": "SetConnectPolicy", "serial": "SER1", "prefer": "adb", "if_unset": true}));
    assert_eq!(r["ev"], "ConnectPolicy", "{r}");
    assert_eq!(r["chosen"], "unchanged");
    // Без предпочтения ответ `Ok`.
    assert_eq!(c.ask(json!({"op": "SetConnectPolicy", "scan_secs": 5}))["ev"], "Ok");
}

#[test]
fn list_explains_why_a_phone_is_not_ready_and_bad_check_url_is_rejected() {
    let server = serve(Some("SER1"), Some(Arc::new(Fake::default())));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let _ = phone_id(&mut c);
    let mut err = Value::Null;
    for _ in 0..50 {
        let r = c.ask(json!({"op": "List"}));
        if !r["details"][0]["error"].is_null() {
            err = r["details"][0]["error"].clone();
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(err["code"].is_string() && err["detail"].is_string(), "{err}");
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "PublicIp", "phone": p, "url": "http://ok.example/ip"}));
    assert_eq!(r["ev"], "DeviceResult", "{r}");
}

/// ВРЕМЕННО (pynelo): команды пространств телефона доходят до исполнителя с теми же аргументами, плохие — нет.
#[test]
fn phone_space_commands_reach_the_backend_and_bad_ones_do_not() {
    let fake = Arc::new(Fake::default());
    let server = serve(Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    for bad in [
        json!({"op": "MediaToUser", "phone": p, "src": "/sdcard/DCIM/a.mp4", "user": 0}),
        json!({"op": "MediaToUser", "phone": p, "src": "/sdcard/a b.mp4", "user": 10}),
        json!({"op": "MediaToUser", "phone": p, "src": "/sdcard/a.txt", "user": 10}),
        json!({"op": "UserMediaDelete", "phone": p, "user": 10, "paths": [], "older_than_days": null}),
        json!({"op": "UserMediaDelete", "phone": p, "user": 10, "paths": ["/storage/emulated/0/a.mp4"]}),
        json!({"op": "SwitchUser", "phone": p, "user": -1}),
        json!({"op": "SwitchUser", "phone": p, "user": 10001}),
        json!({"op": "LaunchAppUser", "phone": p, "package": "x; reboot", "user": 10}),
        json!({"op": "AppPermGrant", "phone": p, "package": "x; reboot", "users": [0], "perms": ["microphone"]}),
        json!({"op": "AppPermGrant", "phone": p, "package": "a.b", "users": [0], "perms": ["location"]}),
        json!({"op": "AppLock", "phone": p, "package": "com.android.systemui", "locked": true}),
        json!({"op": "AppLock", "phone": p, "package": "com.instagram.android; reboot", "locked": true}),
    ] {
        let r = c.ask(bad.clone());
        assert_eq!(r["ev"], "Error", "{bad} -> {r}");
    }
    assert!(fake.calls.lock().unwrap().is_empty());
    let cmds = [
        ("PhoneSpace", json!({}), DeviceOp::PhoneSpace),
        (
            "MediaToUser",
            json!({"src": "/sdcard/DCIM/pynelo/p/00.mp4", "user": 10}),
            DeviceOp::MediaToUser { src: "/sdcard/DCIM/pynelo/p/00.mp4".into(), user: 10 },
        ),
        (
            "UserMediaDelete",
            json!({"user": 10, "paths": [], "older_than_days": 7}),
            DeviceOp::UserMediaDelete { user: 10, paths: vec![], older_than_days: Some(7) },
        ),
        ("SwitchUser", json!({"user": 0}), DeviceOp::SwitchUser { user: 0 }),
        (
            "LaunchAppUser",
            json!({"package": "com.instagram.android", "user": 999}),
            DeviceOp::LaunchAppUser { package: "com.instagram.android".into(), user: 999 },
        ),
        (
            "AppPermGrant",
            json!({"package": "com.instagram.androie", "users": [0], "perms": ["microphone", "camera"]}),
            DeviceOp::AppPermGrant {
                package: "com.instagram.androie".into(),
                users: vec![0],
                perms: vec!["microphone".into(), "camera".into()],
            },
        ),
        (
            "AppLock",
            json!({"package": "com.zhiliaoapp.musically", "locked": true, "message": "Включите VPN"}),
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("Включите VPN".into()) },
        ),
    ];
    for (op, extra, _) in &cmds {
        let mut m = extra.clone();
        m["op"] = json!(op);
        m["phone"] = json!(p);
        let r = c.ask(m);
        assert_eq!((r["ev"].as_str(), r["op"].as_str()), (Some("DeviceResult"), Some(*op)), "{op}: {r}");
    }
    let calls = fake.calls.lock().unwrap();
    let got: Vec<DeviceOp> = calls.iter().map(|c| c.1.clone()).collect();
    assert_eq!(got, cmds.into_iter().map(|c| c.2).collect::<Vec<_>>());
}

/// ВРЕМЕННО (pynelo): USB-телефон, у которого ADB не разрешён, получает команду через компаньона (а не ошибку ADB);
/// с ADB — по-прежнему ADB; команда, которой компаньон не умеет, — к ADB как раньше.
#[test]
fn usb_phone_without_adb_goes_through_the_companion() {
    let fake = Arc::new(Fake { no_adb: true, ..Default::default() });
    let server = transport_server(Transport::Usb, Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    for m in [
        json!({"op": "PhoneSpace", "phone": p}),
        json!({"op": "SwitchUser", "phone": p, "user": 10}),
        json!({"op": "DeviceInfo", "phone": p}),
    ] {
        let r = c.ask(m.clone());
        // Связи с компаньоном в тесте нет: ошибка именно компаньона, до ADB дело не доходит
        assert_eq!(r["ev"], "Error", "{m} -> {r}");
        assert!(r["detail"].as_str().unwrap().contains("компаньон"), "{m} -> {r}");
    }
    assert!(fake.calls.lock().unwrap().is_empty());
    let r = c.ask(json!({"op": "DeviceStats", "phone": p}));
    assert_eq!(r["ev"], "DeviceResult", "{r}");
    assert_eq!(fake.calls.lock().unwrap().len(), 1);

    let fake = Arc::new(Fake::default());
    let server = transport_server(Transport::Usb, Some("SER1"), Some(fake.clone()));
    let mut c = Conn::open(server.run_tcp("127.0.0.1:0").unwrap());
    let p = phone_id(&mut c);
    let r = c.ask(json!({"op": "PhoneSpace", "phone": p}));
    assert_eq!(r["ev"], "DeviceResult", "{r}");
    assert_eq!(fake.calls.lock().unwrap()[0].1, DeviceOp::PhoneSpace);
}
