//! Большие пакеты через локальную трубу в обе стороны и простой без разрыва.
//!
//! На Windows труба раньше пропускала 30–100 КБ/с (буфер 512 байт и `PIPE_NOWAIT` с опросом), и пакет
//! больше ~300 КБ не успевал за 5 с записи — соединение рвалось сразу после `Watch` или крупного ответа.

use std::time::{Duration, Instant};

use pcdock_client::{Client, KIND_FILE};
use pcdock_net::{Handler, Hub};
use serde_json::{json, Value};

const BIG: usize = 2 * 1024 * 1024;

struct Big;

impl Handler<()> for Big {
    fn client_data(&self) {}

    fn hello(&self) -> Value {
        json!({"ev": "Hello", "protocol": 1, "server": "pcdockd/test-build"})
    }

    fn on_json(&self, hub: &Hub<()>, client: u64, id: Option<u64>, msg: Value) {
        match msg["op"].as_str() {
            Some("BigJson") => hub.reply(client, id, json!({"ev": "Big", "data": "x".repeat(BIG)})),
            Some("BigBinary") => {
                let payload: Vec<u8> = (0..BIG).map(|i| i as u8).collect();
                hub.with_clients(|clients| clients.get(&client).map(|c| c.out.bulk(KIND_FILE, payload)));
                hub.reply(client, id, json!({"ev": "Queued"}));
            }
            _ => hub.reply(client, id, json!({"ev": "Ok"})),
        }
    }

    fn on_binary(&self, hub: &Hub<()>, client: u64, kind: u8, payload: Vec<u8>) {
        let intact = payload.iter().enumerate().all(|(i, b)| *b == (i % 251) as u8);
        hub.reply(client, None, json!({"ev": "Got", "kind": kind, "len": payload.len(), "intact": intact}));
    }
}

#[test]
fn big_packets_both_ways_and_idle() {
    let hub = Hub::new(Big, Some("test-token".into()));
    let name = format!("pcdock-big-{}", std::process::id());
    hub.run_local(&name).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    let client = Client::connect_local(&name, Some("test-token")).unwrap();
    let events = client.take_events().unwrap();
    let binary = client.take_binary().unwrap();

    // Сервер → клиент: ответ JSON на 2 МБ.
    let started = Instant::now();
    let reply = client.request_timeout(json!({"op": "BigJson"}), Duration::from_secs(10)).unwrap();
    assert_eq!(reply["data"].as_str().map(str::len), Some(BIG));
    assert!(started.elapsed() < Duration::from_secs(2), "JSON 2 МБ шёл {:?}", started.elapsed());

    // Сервер → клиент: бинарный пакет на 2 МБ.
    let started = Instant::now();
    client.request_timeout(json!({"op": "BigBinary"}), Duration::from_secs(10)).unwrap();
    let (kind, payload) = binary.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!((kind, payload.len()), (KIND_FILE, BIG));
    assert!(payload.iter().enumerate().all(|(i, b)| *b == i as u8));
    assert!(started.elapsed() < Duration::from_secs(2), "бинарный 2 МБ шёл {:?}", started.elapsed());

    // Клиент → сервер: бинарный пакет на 2 МБ.
    let started = Instant::now();
    let data: Vec<u8> = (0..BIG).map(|i| (i % 251) as u8).collect();
    client.send_binary(KIND_FILE, &data).unwrap();
    let got = events.recv_timeout(Duration::from_secs(10)).unwrap();
    assert_eq!(got["ev"], "Got");
    assert_eq!(got["len"].as_u64(), Some(BIG as u64));
    assert_eq!(got["intact"], true);
    assert!(started.elapsed() < Duration::from_secs(2), "клиент → сервер 2 МБ шёл {:?}", started.elapsed());
    assert!(!client.is_closed());

    // Простой 10 с: соединение живо и отвечает.
    std::thread::sleep(Duration::from_secs(10));
    assert!(!client.is_closed());
    let reply = client.request_timeout(json!({"op": "Ping"}), Duration::from_secs(5)).unwrap();
    assert_eq!(reply["ev"], "Ok");

    // Клиент ушёл — сервер убирает его.
    drop(events);
    drop(binary);
    drop(client);
    let end = Instant::now() + Duration::from_secs(5);
    while hub.with_clients(|c| !c.is_empty()) {
        assert!(Instant::now() < end, "сервер не заметил ухода клиента");
        std::thread::sleep(Duration::from_millis(50));
    }
}
