use std::collections::{HashMap, VecDeque};
use std::sync::{Condvar, Mutex};

/// Сколько событий JSON (штук и байт) может накопиться у клиента, прежде чем он будет отключён как не читающий.
const JSON_QUEUE_LIMIT: usize = 4096;
const JSON_QUEUE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_JSON_PACKET: usize = 7 * 1024 * 1024;
/// Сколько пакетов «с потерями» (звук) держим для клиента; лишние отбрасываются с начала.
const LOSSY_QUEUE_LIMIT: usize = 256;
const LOSSY_QUEUE_BYTES: usize = 2 * 1024 * 1024;
const LATEST_QUEUE_BYTES: usize = 32 * 1024 * 1024;
/// Сколько пакетов «надёжных данных» (файлы) может ждать отправки; производитель ждёт, пока клиент прочитает.
const BULK_QUEUE_LIMIT: usize = 8;

/// Исходящее сообщение клиенту, готовое к отправке носителем.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Out {
    Json(String),
    Binary { kind: u8, payload: Vec<u8> },
}

#[derive(Default)]
struct State {
    json: VecDeque<String>,
    json_bytes: usize,
    json_issued: u64,
    json_sent: u64,
    json_streak: u8,
    bulk: VecDeque<(u64, u8, Vec<u8>)>,
    latest: VecDeque<(u32, u64, u8, Vec<u8>)>,
    latest_bytes: usize,
    frame_sequences: HashMap<u32, u64>,
    lossy: VecDeque<(u64, u8, Vec<u8>)>,
    lossy_bytes: usize,
    media_turn: usize,
    closed: bool,
}

/// Исходящий ящик клиента. Порядок выдачи: события JSON, надёжные данные, последний кадр, пакеты с потерями.
///
/// - JSON не теряется; клиент, у которого он копится без чтения, отключается;
/// - у каждого телефона свой слот кадра, выдаваемый в порядке ожидания;
/// - пакеты «с потерями» (звук) идут очередью ограниченной длины, лишние отбрасываются;
/// - «надёжные данные» (файлы) идут очередью с ожиданием: производитель блокируется, пока клиент не прочитает.
#[derive(Default)]
pub struct Outbox {
    state: Mutex<State>,
    ready: Condvar,
    space: Condvar,
}

impl Outbox {
    pub fn new() -> Self {
        Self::default()
    }

    /// Кладёт событие JSON. `false` — ящик закрыт или переполнен: клиент не читает и будет отключён.
    pub fn json(&self, text: String) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return false;
        }
        if st.json.len() >= JSON_QUEUE_LIMIT || text.len() > MAX_JSON_PACKET
            || st.json_bytes + text.len() > JSON_QUEUE_BYTES {
            st.closed = true;
            self.ready.notify_all();
            self.space.notify_all();
            return false;
        }
        st.json_bytes += text.len();
        st.json_issued += 1;
        st.json.push_back(text);
        self.ready.notify_one();
        true
    }

    pub fn json_wait(&self, text: String, timeout: std::time::Duration) -> bool {
        if text.len() > MAX_JSON_PACKET {
            return false;
        }
        let (mut st, _) = self.space.wait_timeout_while(self.state.lock().unwrap(), timeout, |st| {
            !st.closed && (st.json.len() >= JSON_QUEUE_LIMIT || st.json_bytes + text.len() > JSON_QUEUE_BYTES)
        }).unwrap();
        if st.closed || st.json.len() >= JSON_QUEUE_LIMIT || st.json_bytes + text.len() > JSON_QUEUE_BYTES {
            return false;
        }
        st.json_bytes += text.len();
        st.json_issued += 1;
        st.json.push_back(text);
        self.ready.notify_one();
        true
    }

    /// Заменяет слот «последний кадр».
    pub fn latest(&self, kind: u8, payload: Vec<u8>) {
        self.queue_latest(0, None, kind, payload);
    }

    /// Заменяет кадр телефона, сохраняя его место в очереди.
    pub fn latest_for(&self, phone: u32, seq: u64, kind: u8, payload: Vec<u8>) -> bool {
        self.queue_latest(phone, Some(seq), kind, payload)
    }

    fn queue_latest(&self, phone: u32, seq: Option<u64>, kind: u8, payload: Vec<u8>) -> bool {
        let mut st = self.state.lock().unwrap();
        if st.closed || payload.len() > LATEST_QUEUE_BYTES {
            return false;
        }
        let barrier = st.json_issued;
        if seq.is_some_and(|seq| st.frame_sequences.get(&phone).is_some_and(|high| seq < *high)) {
            return false;
        }
        if let Some(i) = st.latest.iter().position(|(id, ..)| *id == phone) {
            // Не переносим ожидающий кадр за каждое новое сообщение JSON.
            // Клиент повторит публикацию свежего кадра после выдачи предыдущего.
            if barrier > st.latest[i].1 && st.json_sent < barrier {
                return false;
            }
            let old_size = st.latest[i].3.len();
            let bytes = st.latest_bytes - old_size + payload.len();
            if bytes > LATEST_QUEUE_BYTES {
                return false;
            }
            st.latest[i] = (phone, barrier, kind, payload);
            st.latest_bytes = bytes;
        } else {
            if st.latest_bytes + payload.len() > LATEST_QUEUE_BYTES {
                return false;
            }
            st.latest_bytes += payload.len();
            st.latest.push_back((phone, barrier, kind, payload));
        }
        if let Some(seq) = seq {
            st.frame_sequences.insert(phone, seq);
        }
        self.ready.notify_one();
        true
    }

    pub fn discard_latest(&self, phone: u32) {
        let mut st = self.state.lock().unwrap();
        st.frame_sequences.remove(&phone);
        if let Some(i) = st.latest.iter().position(|(id, ..)| *id == phone) {
            let (_, _, _, payload) = st.latest.remove(i).unwrap();
            st.latest_bytes -= payload.len();
        }
    }

    /// Кладёт пакет в очередь с потерями.
    pub fn lossy(&self, kind: u8, payload: Vec<u8>) {
        let mut st = self.state.lock().unwrap();
        if st.closed || payload.len() > LOSSY_QUEUE_BYTES {
            return;
        }
        while st.lossy.len() >= LOSSY_QUEUE_LIMIT || st.lossy_bytes + payload.len() > LOSSY_QUEUE_BYTES {
            let (_, _, old) = st.lossy.pop_front().unwrap();
            st.lossy_bytes -= old.len();
        }
        st.lossy_bytes += payload.len();
        let barrier = st.json_issued;
        st.lossy.push_back((barrier, kind, payload));
        self.ready.notify_one();
    }

    /// Кладёт надёжный пакет и ждёт, если очередь полна. `false` — ящик закрыт.
    pub fn bulk(&self, kind: u8, payload: Vec<u8>) -> bool {
        self.push_bulk(kind, payload, None, || false)
    }

    pub fn bulk_until(
        &self,
        kind: u8,
        payload: Vec<u8>,
        end: std::time::Instant,
        cancelled: impl Fn() -> bool,
    ) -> bool {
        self.push_bulk(kind, payload, Some(end), cancelled)
    }

    fn push_bulk(
        &self,
        kind: u8,
        payload: Vec<u8>,
        end: Option<std::time::Instant>,
        cancelled: impl Fn() -> bool,
    ) -> bool {
        let mut st = self.state.lock().unwrap();
        loop {
            if st.closed || cancelled() {
                return false;
            }
            if st.bulk.len() < BULK_QUEUE_LIMIT {
                let barrier = st.json_issued;
                st.bulk.push_back((barrier, kind, payload));
                self.ready.notify_one();
                return true;
            }
            st = match end {
                None => self.space.wait(st).unwrap(),
                Some(end) => {
                    let left = end.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        return false;
                    }
                    self.space.wait_timeout(st, left.min(std::time::Duration::from_millis(100))).unwrap().0
                }
            };
        }
    }

    /// Ждёт, пока надёжные пакеты будут выданы писателю.
    pub fn wait_bulk_drained(&self, timeout: std::time::Duration) -> bool {
        self.wait_bulk_where(timeout, |_, _| true, || false)
    }

    pub fn wait_bulk_where(
        &self,
        timeout: std::time::Duration,
        matches: impl Fn(u8, &[u8]) -> bool,
        cancelled: impl Fn() -> bool,
    ) -> bool {
        let end = std::time::Instant::now() + timeout;
        let mut st = self.state.lock().unwrap();
        loop {
            if st.closed || cancelled() {
                return false;
            }
            if !st.bulk.iter().any(|(_, kind, payload)| matches(*kind, payload)) {
                return true;
            }
            let left = end.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return false;
            }
            st = self.space.wait_timeout(st, left.min(std::time::Duration::from_millis(100))).unwrap().0;
        }
    }

    pub fn discard_lossy(&self, matches: impl Fn(u8, &[u8]) -> bool) {
        let mut st = self.state.lock().unwrap();
        st.lossy.retain(|(_, kind, payload)| !matches(*kind, payload));
        st.lossy_bytes = st.lossy.iter().map(|(_, _, bytes)| bytes.len()).sum();
    }

    pub fn discard_bulk(&self, matches: impl Fn(u8, &[u8]) -> bool) {
        self.state.lock().unwrap().bulk.retain(|(_, kind, payload)| !matches(*kind, payload));
        self.space.notify_all();
    }

    pub fn close(&self) {
        self.state.lock().unwrap().closed = true;
        self.ready.notify_all();
        self.space.notify_all();
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    fn take(&self, st: &mut State) -> Option<Out> {
        if st.json.is_empty() || st.json_streak >= 8 {
            // Бинарные данные можно выдать, когда отправлены предшествующие им метаданные.
            for _ in 0..3 {
                let turn = st.media_turn;
                st.media_turn = (turn + 1) % 3;
                let packet = match turn {
                    0 if st.bulk.front().is_some_and(|p| p.0 <= st.json_sent) => {
                        self.space.notify_all();
                        st.bulk.pop_front().map(|(_, kind, data)| (kind, data))
                    }
                    1 if st.latest.front().is_some_and(|p| p.1 <= st.json_sent) => {
                        st.latest.pop_front().map(|(_, _, kind, data)| {
                            st.latest_bytes -= data.len();
                            (kind, data)
                        })
                    }
                    2 if st.lossy.front().is_some_and(|p| p.0 <= st.json_sent) => {
                        st.lossy.pop_front().map(|(_, kind, data)| {
                            st.lossy_bytes -= data.len();
                            (kind, data)
                        })
                    }
                    _ => None,
                };
                if let Some((kind, payload)) = packet {
                    st.json_streak = 0;
                    return Some(Out::Binary { kind, payload });
                }
            }
        }
        if let Some(text) = st.json.pop_front() {
            st.json_bytes -= text.len();
            st.json_sent += 1;
            st.json_streak = st.json_streak.saturating_add(1);
            self.space.notify_all();
            return Some(Out::Json(text));
        }
        None
    }

    /// Ждёт сообщение. `None` — ящик закрыт.
    pub fn pop_blocking(&self) -> Option<Out> {
        let mut st = self.state.lock().unwrap();
        loop {
            if st.closed {
                return None;
            }
            if let Some(m) = self.take(&mut st) {
                return Some(m);
            }
            st = self.ready.wait(st).unwrap();
        }
    }

    /// Берёт сообщение, если оно есть (для писателя, который ещё и читает).
    pub fn pop_now(&self) -> Option<Out> {
        let mut st = self.state.lock().unwrap();
        if st.closed {
            return None;
        }
        self.take(&mut st)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_is_json_then_bulk_then_latest_then_lossy() {
        let o = Outbox::new();
        o.lossy(2, vec![2]);
        o.latest(1, vec![1]);
        assert!(o.bulk(3, vec![3]));
        assert!(o.json("{}".into()));
        let kinds: Vec<_> = std::iter::from_fn(|| o.pop_now()).collect();
        assert_eq!(
            kinds,
            vec![
                Out::Json("{}".into()),
                Out::Binary { kind: 3, payload: vec![3] },
                Out::Binary { kind: 1, payload: vec![1] },
                Out::Binary { kind: 2, payload: vec![2] },
            ]
        );
    }

    #[test]
    fn latest_slot_keeps_only_the_newest() {
        let o = Outbox::new();
        o.latest(1, vec![1]);
        o.latest(1, vec![2]);
        assert_eq!(o.pop_now(), Some(Out::Binary { kind: 1, payload: vec![2] }));
        assert_eq!(o.pop_now(), None);
    }

    #[test]
    fn json_overflow_closes_the_outbox() {
        let o = Outbox::new();
        for _ in 0..JSON_QUEUE_LIMIT {
            assert!(o.json("x".into()));
        }
        assert!(!o.json("x".into()), "переполнение отключает клиента");
        assert!(o.is_closed());
        assert_eq!(o.pop_now(), None);
    }

    #[test]
    fn wait_bulk_drained_returns_after_the_queue_is_emptied() {
        let o = std::sync::Arc::new(Outbox::new());
        assert!(o.bulk(3, vec![1]));
        let o2 = o.clone();
        let t = std::thread::spawn(move || o2.wait_bulk_drained(std::time::Duration::from_secs(2)));
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!t.is_finished());
        assert!(o.pop_now().is_some());
        assert!(t.join().unwrap());
    }

    #[test]
    fn bulk_blocks_until_the_reader_catches_up() {
        let o = std::sync::Arc::new(Outbox::new());
        for i in 0..BULK_QUEUE_LIMIT {
            assert!(o.bulk(3, vec![i as u8]));
        }
        let o2 = o.clone();
        let t = std::thread::spawn(move || o2.bulk(3, vec![99]));
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!t.is_finished(), "производитель ждёт, пока очередь полна");
        assert!(o.pop_now().is_some());
        assert!(t.join().unwrap());
    }
}
