//! USB-адаптер PC Dock: соединяет ядро (`pcdock-core`) с телефоном через libusb.
//!
//! Адаптер знает про USB и время, ядро нет. Он:
//! - находит телефон и выводит его в режим аксессуара (AOA handshake);
//! - открывает bulk-канал и запускает сессию ядра;
//! - читает поток, отдаёт его ядру, исполняет то, что ядро просит отправить (байты и control transfer);
//! - при выходе возвращает телефон в обычный режим и сбрасывает USB, если телефон молчит.
//!
//! Телефонов на ПК может быть несколько: `Settings::target` выбирает, какой из них трогать
//! (по порту или серийнику), а `shutdown` сбрасывает только тот телефон, с которым работал этот `Dock`.

mod link;
pub use link::{UsbDiscovery, UsbLink};

use pcdock_core::hid::{self, AoaStrings, ControlRequest};
use pcdock_core::session::{Config, Event, Session, Transmit};
use rusb::{Context, Device, DeviceHandle, Recipient, RequestType, TransferType, UsbContext};
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::thread::sleep;
use std::time::{Duration, Instant};

/// VID производителей, телефоны которых мы пробуем (Google, Samsung, HTC, Huawei, Xiaomi, ...).
/// Производители телефонов (USB VID). Сюда не входят производители чипов, адаптеров и периферии (Intel,
/// Qualcomm, MediaTek, Lenovo…): их устройства чаще не телефоны, и каждое пришлось бы открывать
/// ради серийника. Своего производителя добавляют в настройках (`vendor_ids`, `pcdockd --vid`).
pub const ANDROID_VIDS: [u16; 18] = [
    0x18D1, // Google
    0x04E8, // Samsung
    0x0BB4, // HTC
    0x12D1, // Huawei
    0x339B, // Honor
    0x2717, // Xiaomi
    0x22B8, // Motorola
    0x2A70, // OnePlus
    0x22D9, // Oppo, Realme
    0x2D95, // Vivo
    0x2B0E, // Nothing
    0x2E04, // HMD (Nokia)
    0x0FCE, // Sony Ericsson (телефоны Sony)
    0x1004, // LG
    0x19D2, // ZTE, Nubia / RedMagic
    0x0B05, // ASUS
    0x2A45, // Meizu
    0x2993, // TECNO Mobile
];
/// PID телефона в режиме аксессуара.
pub const ACCESSORY_PIDS: std::ops::RangeInclusive<u16> = 0x2D00..=0x2D05;

#[derive(Debug)]
pub enum Error {
    Usb(rusb::Error),
    /// Телефон не найден за отведённое время.
    NoDevice,
    /// Телефон не перешёл в режим аксессуара за отведённое время.
    HandshakeTimeout,
    /// Версия AOA на телефоне меньше 2: HID недоступен.
    AoaTooOld(u16),
    /// В интерфейсах телефона нет пары bulk IN/OUT.
    NoBulkEndpoints,
    /// Адаптер не подключён к телефону (вызовите `connect`).
    NotConnected,
    /// Bulk-пакет мог уйти частично. Продолжать по этому каналу нельзя.
    IncompleteBulkWrite(rusb::Error),
    HostSerial(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Usb(e) => write!(f, "ошибка USB: {e}"),
            Self::NoDevice => write!(f, "телефон не найден"),
            Self::HandshakeTimeout => write!(f, "телефон не перешёл в режим аксессуара"),
            Self::AoaTooOld(v) => write!(f, "версия AOA {v} не поддерживает HID (нужна 2)"),
            Self::NoBulkEndpoints => write!(f, "не найдены bulk-эндпоинты аксессуара"),
            Self::NotConnected => write!(f, "нет подключения к телефону"),
            Self::IncompleteBulkWrite(e) => write!(f, "USB-пакет отправлен не полностью: {e}"),
            Self::HostSerial(e) => write!(f, "серийник хоста AOA: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<rusb::Error> for Error {
    fn from(e: rusb::Error) -> Self {
        Self::Usb(e)
    }
}

/// Настройки адаптера (не протокола: это про USB и время).
#[derive(Clone, Debug)]
pub struct Settings {
    /// Какие VID считать телефонами.
    pub vendor_ids: Vec<u16>,
    /// Сколько ждать телефон при `connect`.
    pub connect_timeout: Duration,
    /// Сколько ждать перехода в режим аксессуара после handshake, прежде чем повторить его.
    pub handshake_grace: Duration,
    /// Таймаут одного чтения в `poll`: определяет, как часто фронтенд может обрабатывать свои события.
    pub read_timeout: Duration,
    /// Таймаут записи в bulk.
    pub write_timeout: Duration,
    /// Таймаут одного control transfer.
    pub control_timeout: Duration,
    /// Сбрасывать USB, когда телефон молчит (`Event::PeerSilent`): приложение-приёмник запускается
    /// системой только при переходе в режим аксессуара.
    pub reset_on_silence: bool,
    pub reset_min_interval: Duration,
    pub reset_max_tries: u32,
    /// Какой телефон брать, если их несколько. `None` — как раньше: первый телефон в режиме
    /// аксессуара, иначе первый в обычном режиме.
    pub target: Option<PhoneSelector>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            vendor_ids: ANDROID_VIDS.to_vec(),
            connect_timeout: Duration::from_secs(10),
            handshake_grace: Duration::from_secs(5),
            read_timeout: Duration::from_millis(15),
            write_timeout: Duration::from_millis(1000),
            control_timeout: Duration::from_millis(2000),
            reset_on_silence: true,
            reset_min_interval: Duration::from_secs(60),
            reset_max_tries: 3,
            target: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Обычный режим: нужен AOA handshake.
    Normal,
    /// Режим аксессуара: можно открывать канал.
    Accessory,
}

/// Определяет, телефон ли это и в каком он режиме.
pub fn classify(vendor_ids: &[u16], vid: u16, pid: u16) -> Option<Mode> {
    if !vendor_ids.contains(&vid) {
        return None;
    }
    // Режим аксессуара у Google; у других производителей после handshake VID тоже становится Google.
    if vid == 0x18D1 && ACCESSORY_PIDS.contains(&pid) {
        Some(Mode::Accessory)
    } else {
        Some(Mode::Normal)
    }
}

fn is_gone(e: &rusb::Error) -> bool {
    matches!(e, rusb::Error::NoDevice | rusb::Error::Io | rusb::Error::Pipe | rusb::Error::NotFound)
}

fn write_bulk_packet(
    mut bytes: &[u8],
    mut write: impl FnMut(&[u8]) -> Result<usize, rusb::Error>,
) -> Result<(), Error> {
    while !bytes.is_empty() {
        match write(bytes) {
            Ok(0) => return Err(Error::IncompleteBulkWrite(rusb::Error::Io)),
            Ok(n) => bytes = &bytes[n..],
            Err(e) => return Err(Error::IncompleteBulkWrite(e)),
        }
    }
    Ok(())
}

/// Физический адрес устройства: номер шины и цепочка портов от корневого хаба
/// (`Device::bus_number()` + `Device::port_numbers()`). Пишется как в Linux sysfs: `1-2.3`.
///
/// Адрес принадлежит гнезду, а не телефону. После AOA handshake телефон отключается и
/// появляется заново уже с PID аксессуара (0x2D00/0x2D01), но в том же гнезде, поэтому порт
/// обычно сохраняется: это стабильнее адреса устройства, который libusb выдаёт заново при каждом
/// подключении. Исключение — USB, проброшенный по сети (usbip, `usbipd` в WSL2): после
/// переподключения виртуальный порт может смениться. На этот случай `Dock` запоминает ещё и
/// серийник телефона (см. [`PhoneSelector`]).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum UsbPort {
    Topology { bus: u8, ports: Vec<u8> },
    DeviceAddress { bus: u8, address: u8 },
}

impl UsbPort {
    /// Адрес устройства. Открывать устройство для этого не нужно.
    pub fn of<T: UsbContext>(device: &Device<T>) -> Self {
        let bus = device.bus_number();
        match device.port_numbers() {
            Ok(ports) if !ports.is_empty() => Self::Topology { bus, ports },
            _ => Self::DeviceAddress { bus, address: device.address() },
        }
    }
}

impl fmt::Display for UsbPort {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (bus, ports) = match self {
            Self::Topology { bus, ports } => (bus, ports),
            Self::DeviceAddress { bus, address } => return write!(f, "{bus}@{address}"),
        };
        write!(f, "{bus}")?;
        for (i, p) in ports.iter().enumerate() {
            write!(f, "{}{p}", if i == 0 { '-' } else { '.' })?;
        }
        Ok(())
    }
}

impl FromStr for UsbPort {
    type Err = String;

    /// Разбирает `1-2.3` (шина 1, порт 2 корневого хаба, порт 3 следующего хаба).
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let bad = || format!("ожидался порт вида 1-2.3, а не {s:?}");
        if let Some((bus, address)) = s.split_once('@') {
            return Ok(Self::DeviceAddress { bus: bus.parse().map_err(|_| bad())?, address: address.parse().map_err(|_| bad())? });
        }
        let (bus, path) = s.split_once('-').ok_or_else(bad)?;
        let bus = bus.parse().map_err(|_| bad())?;
        let ports = path.split('.').map(|p| p.parse().map_err(|_| bad())).collect::<Result<Vec<u8>, _>>()?;
        Ok(Self::Topology { bus, ports })
    }
}

/// Какой телефон брать. Если известен серийник, порт помогает выбрать порядок поиска.
/// Без серийника селектор выбирает устройство в указанном гнезде. Пустой селектор подходит любому.
///
/// Серийник телефон обычно отдаёт один и тот же в обычном режиме и в режиме аксессуара: это
/// `ro.serialno`, он же серийник для adb.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PhoneSelector {
    pub port: Option<UsbPort>,
    pub serial: Option<String>,
}

impl PhoneSelector {
    pub fn port(port: UsbPort) -> Self {
        Self { port: Some(port), serial: None }
    }

    pub fn serial(serial: impl Into<String>) -> Self {
        Self { port: None, serial: Some(serial.into()) }
    }

    pub fn is_empty(&self) -> bool {
        self.port.is_none() && self.serial.is_none()
    }

    /// Подходит ли устройство на порту `port`. `serial` читает серийник (открывает устройство) и
    /// вызывается, только если без него не решить.
    pub fn matches(&self, port: &UsbPort, serial: impl FnOnce() -> Option<String>) -> bool {
        match &self.serial {
            Some(want) => serial().as_deref() == Some(want.as_str()),
            None => self.port.as_ref().is_none_or(|want| want == port),
        }
    }
}

/// Телефон, видимый на USB (см. [`list_phones`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PhoneInfo {
    pub vid: u16,
    pub pid: u16,
    pub mode: Mode,
    pub port: UsbPort,
    /// Серийник, если его просили прочитать и телефон его отдал.
    pub serial: Option<String>,
}

/// Таймаут чтения серийника в [`list_phones`].
const SERIAL_TIMEOUT: Duration = Duration::from_millis(500);

/// Телефоны на USB — чтобы выбрать `Settings::target`. Без `read_serials` устройства не открываются;
/// с ним каждый телефон открывается ради серийника (на macOS это может мешать adb).
pub fn list_phones(vendor_ids: &[u16], read_serials: bool) -> Result<Vec<PhoneInfo>, Error> {
    let ctx = Context::new()?;
    let mut phones = scan(&ctx, vendor_ids)?;
    if read_serials {
        for (device, info) in &mut phones {
            info.serial = read_serial(device, SERIAL_TIMEOUT);
        }
    }
    Ok(phones.into_iter().map(|(_, info)| info).collect())
}

/// Все телефоны на шине. Устройства не открываются.
fn scan(ctx: &Context, vendor_ids: &[u16]) -> Result<Vec<(Device<Context>, PhoneInfo)>, Error> {
    let mut out = Vec::new();
    for device in ctx.devices()?.iter() {
        let Ok(desc) = device.device_descriptor() else { continue };
        let (vid, pid) = (desc.vendor_id(), desc.product_id());
        let accessory = vid == 0x18D1 && ACCESSORY_PIDS.contains(&pid);
        let mode = if accessory {
            Mode::Accessory
        } else {
            let Ok(config) = device.active_config_descriptor().or_else(|_| device.config_descriptor(0))
            else {
                continue;
            };
            let interfaces = config
                .interfaces()
                .flat_map(|interface| interface.descriptors())
                .map(|desc| (desc.class_code(), desc.sub_class_code(), desc.protocol_code()));
            if !has_android_interface(android_media_device(vendor_ids, vid, pid), interfaces) {
                continue;
            }
            Mode::Normal
        };
        let port = UsbPort::of(&device);
        out.push((device, PhoneInfo { vid, pid, mode, port, serial: None }));
    }
    Ok(out)
}

fn android_media_device(vendor_ids: &[u16], vid: u16, pid: u16) -> bool {
    // Штатная конфигурация MTP у некоторых TECNO и Infinix использует VID платформы MediaTek.
    vendor_ids.contains(&vid) || (vid, pid) == (0x0E8D, 0x2008)
}

fn has_android_interface(known_vendor: bool, mut interfaces: impl Iterator<Item = (u8, u8, u8)>) -> bool {
    interfaces
        .any(|interface| interface == (0xff, 0x42, 0x01) || (known_vendor && interface == (0x06, 0x01, 0x01)))
}

/// Серийник уже открытого устройства; `None`, если его нет или телефон не ответил.
fn serial_of_handle(handle: &DeviceHandle<Context>, timeout: Duration) -> Option<String> {
    let desc = handle.device().device_descriptor().ok()?;
    desc.serial_number_string_index()?;
    let lang = *handle.read_languages(timeout).ok()?.first()?;
    handle.read_serial_number_string(lang, &desc, timeout).ok().filter(|s| !s.is_empty())
}

/// Серийник телефона и, если устройство не удалось открыть из-за прав или драйвера, причина.
/// Linux отвечает `Access` (нужно правило udev), Windows без драйвера WinUSB — `NotSupported`.
fn probe_serial(
    device: &Device<Context>,
    timeout: Duration,
) -> (Option<String>, Option<pcdock_core::link::Issue>) {
    match device.open() {
        Ok(handle) => (serial_of_handle(&handle, timeout), None),
        Err(rusb::Error::Access | rusb::Error::NotSupported) => {
            (None, Some(pcdock_core::link::Issue::NoAccess))
        }
        Err(_) => (None, None),
    }
}

fn read_serial(device: &Device<Context>, timeout: Duration) -> Option<String> {
    serial_of_handle(&device.open().ok()?, timeout)
}

/// Через сколько после handshake `connect` и `shutdown` начинают искать свой телефон по серийнику
/// на других портах. Раньше нет смысла: телефон переподключается 1–3 с, обычно в то же гнездо, а
/// чтение серийника открывает соседние телефоны (на macOS это может мешать их adb).
const SERIAL_FALLBACK_DELAY: Duration = Duration::from_secs(2);

/// Кого можно открыть ради серийника, если на порту из селектора никого нет.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SerialLookup {
    /// Никого: handshake был только что, свой телефон вот-вот появится на своём порту.
    Off,
    /// Только телефоны в режиме аксессуара: после handshake свой телефон вернётся именно в нём.
    AccessoryOnly,
    /// Любые телефоны: handshake не было (или ожидание перехода уже кончилось).
    Any,
}

impl SerialLookup {
    /// `since_handshake` — сколько прошло с handshake этого `Dock` (`None`, если его не было);
    /// `grace` — сколько ждать перехода в режим аксессуара (`Settings::handshake_grace`).
    fn after_handshake(since_handshake: Option<Duration>, grace: Duration) -> Self {
        match since_handshake {
            Some(t) if t < SERIAL_FALLBACK_DELAY => Self::Off,
            Some(t) if t < grace => Self::AccessoryOnly,
            _ => Self::Any,
        }
    }

    fn allows(self, mode: Mode) -> bool {
        match self {
            Self::Off => false,
            Self::AccessoryOnly => mode == Mode::Accessory,
            Self::Any => true,
        }
    }
}

/// Первый подходящий телефон в режиме аксессуара, иначе первый подходящий в обычном. Ничего не открывает.
fn prefer_accessory<D>(cands: &[(D, PhoneInfo)], mut ok: impl FnMut(&PhoneInfo) -> bool) -> Option<usize> {
    let mut normal = None;
    for (i, (_, info)) in cands.iter().enumerate() {
        if !ok(info) {
            continue;
        }
        match info.mode {
            Mode::Accessory => return Some(i),
            Mode::Normal => {
                normal.get_or_insert(i);
            }
        }
    }
    normal
}

/// Выбор телефона для `connect`: сначала режим аксессуара, потом обычный (без селектора — как раньше:
/// первый аксессуар, иначе первый обычный). Возвращает индекс в `cands`.
///
/// На предпочтительном порту проверяем серийник сразу. Поиск на других портах регулирует `lookup`.
fn pick<D>(
    cands: &[(D, PhoneInfo)],
    sel: Option<&PhoneSelector>,
    lookup: SerialLookup,
    mut serial_of: impl FnMut(&D, &PhoneInfo) -> Option<String>,
) -> Option<usize> {
    let Some(sel) = sel.filter(|s| !s.is_empty()) else { return prefer_accessory(cands, |_| true) };
    if let Some(i) = prefer_accessory(cands, |info| sel.port.as_ref() == Some(&info.port)) {
        let (device, info) = &cands[i];
        if sel.matches(&info.port, || serial_of(device, info)) {
            return Some(i);
        }
    }
    let want = sel.serial.as_deref()?;
    for mode in [Mode::Accessory, Mode::Normal] {
        if !lookup.allows(mode) {
            continue;
        }
        let found = cands
            .iter()
            .position(|(device, info)| {
                info.mode == mode && sel.port.as_ref() != Some(&info.port)
                    && serial_of(device, info).as_deref() == Some(want)
            });
        if found.is_some() {
            return found;
        }
    }
    None
}

/// Выбор аксессуара для завершения начатого перехода в AOA.
fn pick_for_reset<D>(
    cands: &[(D, PhoneInfo)],
    sel: Option<&PhoneSelector>,
    lookup: SerialLookup,
    mut serial_of: impl FnMut(&D, &PhoneInfo) -> Option<String>,
) -> Option<usize> {
    let sel = sel?;
    let want = sel.serial.as_deref()?;
    let accessory = |info: &PhoneInfo| info.mode == Mode::Accessory;
    if let Some(port) = &sel.port {
        if let Some((i, (device, info))) = cands.iter().enumerate().find(|(_, (_, info))| &info.port == port) {
            if serial_of(device, info).as_deref() == Some(want) {
                return accessory(info).then_some(i);
            }
        }
    }
    if !lookup.allows(Mode::Accessory) {
        return None;
    }
    cands
        .iter()
        .position(|(device, info)| {
            accessory(info) && sel.port.as_ref() != Some(&info.port)
                && serial_of(device, info).as_deref() == Some(want)
        })
}

fn control_in(
    handle: &DeviceHandle<Context>,
    req: &ControlRequest,
    timeout: Duration,
) -> rusb::Result<Vec<u8>> {
    let rt = rusb::request_type(rusb::Direction::In, RequestType::Vendor, Recipient::Device);
    let mut buf = vec![0u8; req.length as usize];
    let n = handle.read_control(rt, req.request, req.value, req.index, &mut buf, timeout)?;
    buf.truncate(n);
    Ok(buf)
}

fn control_out(handle: &DeviceHandle<Context>, req: &ControlRequest, timeout: Duration) -> rusb::Result<()> {
    let rt = rusb::request_type(rusb::Direction::Out, RequestType::Vendor, Recipient::Device);
    let written = handle.write_control(rt, req.request, req.value, req.index, &req.data, timeout)?;
    if written != req.data.len() {
        return Err(rusb::Error::Io);
    }
    Ok(())
}

/// Выполняет AOA handshake: проверяет версию протокола, отправляет строки и START.
/// Возвращает серийник телефона (если он есть): после START телефон переподключится, и по серийнику
/// его можно узнать, даже если порт сменился (см. [`UsbPort`]). Устройство всё равно открыто, так что
/// это два лишних control transfer.
fn aoa_handshake(
    device: &Device<Context>,
    strings: &AoaStrings,
    timeout: Duration,
    expected_serial: Option<&str>,
) -> Result<Option<String>, Error> {
    let handle = device.open()?;
    let serial = serial_of_handle(&handle, timeout);
    if expected_serial.is_some() && serial.as_deref() != expected_serial {
        return Err(Error::NoDevice);
    }
    let reply = control_in(&handle, &hid::get_protocol_request(), timeout)?;
    let version = hid::parse_protocol(&reply).unwrap_or(0);
    if version < 2 {
        return Err(Error::AoaTooOld(version));
    }
    for req in hid::start_requests(strings) {
        control_out(&handle, &req, timeout)?;
    }
    Ok(serial)
}

/// Открытый канал к телефону в режиме аксессуара.
struct Phone {
    handle: DeviceHandle<Context>,
    iface: u8,
    ep_in: u8,
    ep_out: u8,
}

fn open_accessory(
    device: &Device<Context>,
    timeout: Duration,
    expected_serial: Option<&str>,
) -> Result<(Phone, Option<String>), Error> {
    let config = device.active_config_descriptor()?;
    for interface in config.interfaces() {
        for desc in interface.descriptors() {
            if (desc.class_code(), desc.sub_class_code(), desc.protocol_code()) != (0xff, 0xff, 0) {
                continue;
            }
            let (mut ep_in, mut ep_out) = (None, None);
            for ep in desc.endpoint_descriptors() {
                if ep.transfer_type() != TransferType::Bulk {
                    continue;
                }
                match ep.direction() {
                    rusb::Direction::In => ep_in = ep_in.or(Some(ep.address())),
                    rusb::Direction::Out => ep_out = ep_out.or(Some(ep.address())),
                }
            }
            if let (Some(ep_in), Some(ep_out)) = (ep_in, ep_out) {
                let handle = device.open()?;
                let serial = serial_of_handle(&handle, timeout);
                if expected_serial.is_some() && serial.as_deref() != expected_serial {
                    return Err(Error::NoDevice);
                }
                let _ = handle.set_auto_detach_kernel_driver(true);
                let iface = desc.interface_number();
                handle.claim_interface(iface)?;
                if desc.setting_number() != 0 {
                    handle.set_alternate_setting(iface, desc.setting_number())?;
                }
                return Ok((Phone { handle, iface, ep_in, ep_out }, serial));
            }
        }
    }
    Err(Error::NoBulkEndpoints)
}

/// Хост-адаптер: владеет USB-каналом и сессией ядра.
pub struct Dock {
    ctx: Context,
    settings: Settings,
    session: Session,
    phone: Option<Phone>,
    t0: Instant,
    last_handshake: Option<Instant>,
    last_reset: Option<Instant>,
    resets: u32,
    warnings: Vec<String>,
    shut_down: bool,
    /// Телефон, с которым работал этот `Dock` (handshake или открытый канал): порт и, если удалось
    /// прочитать, серийник. Его и только его сбрасывает `shutdown`.
    identity: Option<PhoneSelector>,
}

impl Dock {
    pub fn new(mut config: Config, settings: Settings) -> Result<Self, Error> {
        if config.aoa.serial.is_empty() {
            config.aoa.serial = host_serial()?.clone();
        }
        Ok(Self {
            ctx: Context::new()?,
            settings,
            session: Session::new(config),
            phone: None,
            t0: Instant::now(),
            last_handshake: None,
            last_reset: None,
            resets: 0,
            warnings: Vec::new(),
            shut_down: true,
            identity: None,
        })
    }

    fn now_ms(&self) -> u64 {
        self.t0.elapsed().as_millis() as u64
    }

    pub fn is_connected(&self) -> bool {
        self.phone.is_some()
    }

    /// Сессия ядра: через неё отправляются команды ввода (`touch`, `key`, `cursor_move_abs`, ...).
    pub fn session(&mut self) -> &mut Session {
        &mut self.session
    }

    pub fn session_ref(&self) -> &Session {
        &self.session
    }

    /// Нефатальные проблемы (например, отказ телефона выполнить запрос), накопленные с прошлого вызова.
    pub fn take_warnings(&mut self) -> Vec<String> {
        std::mem::take(&mut self.warnings)
    }

    /// Находит телефон, при необходимости выводит его в режим аксессуара, открывает канал и запускает сессию.
    pub fn connect(&mut self) -> Result<(), Error> {
        if self.phone.is_some() {
            return Ok(());
        }
        self.shut_down = false;
        // После сброса USB старое устройство исчезает не мгновенно: даём ему пропасть, чтобы не открыть его.
        if let Some(t) = self.last_reset {
            if let Some(left) = Duration::from_millis(1500).checked_sub(t.elapsed()) {
                sleep(left);
            }
        }
        let deadline = Instant::now() + self.settings.connect_timeout;
        let mut saw_phone = false;
        let timeout = self.settings.control_timeout;
        // Серийники чужих телефонов читаем один раз за `connect`, а не каждые 300 мс: чтение открывает
        // устройство. Адрес USB отличает устройство, которое появилось на том же порту.
        let mut serials: HashMap<(UsbPort, u16, u16, u8), String> = HashMap::new();
        loop {
            // Селектор и правило чтения серийников зависят от того, ждём ли мы телефон после handshake.
            let target = self.connect_selector();
            let expected_serial = target.as_ref().and_then(|sel| sel.serial.as_deref());
            let lookup = SerialLookup::after_handshake(
                self.last_handshake.map(|t| t.elapsed()),
                self.settings.handshake_grace,
            );
            let mut cands = scan(&self.ctx, &self.settings.vendor_ids)?;
            let found = pick(&cands, target.as_ref(), lookup, |d, info| {
                let key = (info.port.clone(), info.vid, info.pid, d.address());
                if let Some(serial) = serials.get(&key) {
                    return Some(serial.clone());
                }
                let serial = read_serial(d, timeout)?;
                serials.insert(key, serial.clone());
                Some(serial)
            });
            match found.map(|i| cands.swap_remove(i)) {
                Some((device, info)) if info.mode == Mode::Accessory => match open_accessory(&device, timeout, expected_serial) {
                    Ok((phone, serial)) => {
                        self.identity = Some(PhoneSelector { port: Some(info.port), serial });
                        self.phone = Some(phone);
                        self.session.start(self.now_ms());
                        match self.flush() {
                            Ok(()) => return Ok(()),
                            // Это был ещё не исчезнувший узел старого соединения: откатываемся и ждём дальше.
                            Err(Error::Usb(e)) if is_gone(&e) => self.abandon_phone(),
                            Err(Error::IncompleteBulkWrite(e)) => {
                                self.reset_partial_write();
                                self.abandon_phone();
                                return Err(Error::IncompleteBulkWrite(e));
                            }
                            Err(e) => {
                                self.abandon_phone();
                                return Err(e);
                            }
                        }
                        saw_phone = true;
                    }
                    // Телефон ещё переподключается: подождём и попробуем снова.
                    Err(Error::Usb(e)) if is_gone(&e) || matches!(e, rusb::Error::Busy) => saw_phone = true,
                    Err(e) => return Err(e),
                },
                Some((device, info)) => {
                    saw_phone = true;
                    let transitioning =
                        self.last_handshake.is_some_and(|t| t.elapsed() < self.settings.handshake_grace);
                    if !transitioning {
                        match aoa_handshake(&device, &self.session.config().aoa, timeout, expected_serial) {
                            Ok(serial) => {
                                self.last_handshake = Some(Instant::now());
                                // Узнали серийник: дальше ищем телефон и по нему (см. `connect_selector`).
                                self.identity = Some(PhoneSelector { port: Some(info.port), serial });
                            }
                            Err(Error::Usb(e)) if is_gone(&e) => {}
                            Err(e) => return Err(e),
                        }
                    }
                }
                None => {}
            }
            if Instant::now() >= deadline {
                return Err(if saw_phone { Error::HandshakeTimeout } else { Error::NoDevice });
            }
            sleep(Duration::from_millis(300));
        }
    }

    /// Селектор для `connect`: `Settings::target`, дополненный серийником телефона, которого мы уже
    /// касались (если в `target` серийника нет): после handshake телефон может вернуться на другом
    /// порту (usbip). Пока ждём переход в режим аксессуара, а в `target` нет порта (только серийник),
    /// подставляем порт, на котором был handshake: телефон там и появится, и соседей открывать не
    /// придётся. Без `target` первый поиск выбирает любой телефон, а повторный учитывает известный серийник.
    fn connect_selector(&self) -> Option<PhoneSelector> {
        let mut sel = self.settings.target.clone().filter(|s| !s.is_empty())
            .or_else(|| self.identity.clone().filter(|id| id.serial.is_some()))?;
        let Some(id) = &self.identity else { return Some(sel) };
        if sel.serial.is_none() {
            sel.serial = id.serial.clone();
        }
        let waiting = self.last_handshake.is_some_and(|t| t.elapsed() < self.settings.handshake_grace);
        if sel.port.is_none() && waiting {
            sel.port = id.port.clone();
        }
        Some(sel)
    }

    /// Какой телефон искать для завершения перехода в AOA.
    fn reset_selector(&self) -> Option<PhoneSelector> {
        self.identity.clone().or_else(|| self.settings.target.clone())
    }

    /// Один шаг цикла: отправляет накопленное, читает поток (не дольше `read_timeout`), обрабатывает таймеры.
    /// Возвращает события для фронтенда. При потере USB возвращается `Event::Disconnected`, а `is_connected()` = false.
    pub fn poll(&mut self) -> Result<Vec<Event>, Error> {
        if self.phone.is_none() {
            return Err(Error::NotConnected);
        }
        let mut events = Vec::new();
        if let Err(e) = self.step(&mut events) {
            match e {
                Error::Usb(ref u) if is_gone(u) => self.lost(&mut events),
                Error::IncompleteBulkWrite(_) => {
                    self.reset_partial_write();
                    self.lost(&mut events);
                    return Err(e);
                }
                other => return Err(other),
            }
        }
        Ok(events)
    }

    fn step(&mut self, events: &mut Vec<Event>) -> Result<(), Error> {
        self.flush()?;
        let mut buf = [0u8; 65536];
        let read = match &self.phone {
            Some(p) => p.handle.read_bulk(p.ep_in, &mut buf, self.settings.read_timeout),
            None => return Ok(()),
        };
        let now = self.now_ms();
        match read {
            Ok(n) => self.session.handle_input(now, &buf[..n]),
            Err(rusb::Error::Timeout) => {}
            Err(e) => return Err(e.into()),
        }
        if self.session.next_timeout().is_some_and(|t| now >= t) {
            self.session.handle_timeout(now);
        }
        if self.session.take_rotation_release() {
            let warnings = self.warnings.len();
            if let Err(error) = self.flush_with_control_ack(true) {
                self.reset_partial_write();
                return Err(error);
            }
            if self.warnings.len() != warnings {
                self.reset_partial_write();
                return Err(Error::Usb(rusb::Error::Io));
            }
        } else {
            self.flush()?;
        }
        while let Some(event) = self.session.poll_event() {
            match &event {
                Event::Connected { .. } => self.resets = 0,
                Event::PeerSilent => self.on_silent(),
                _ => {}
            }
            events.push(event);
        }
        if self.session.state() == pcdock_core::session::State::Idle {
            self.lost(events);
        }
        Ok(())
    }

    /// Телефон молчит: возможно, приложение не запущено. Сбрасываем USB, чтобы телефон заново прошёл
    /// через режим аксессуара (в этот момент система запускает приложение).
    fn on_silent(&mut self) {
        if !self.settings.reset_on_silence || self.resets >= self.settings.reset_max_tries {
            return;
        }
        if self.last_reset.is_some_and(|t| t.elapsed() < self.settings.reset_min_interval) {
            return;
        }
        self.resets += 1;
        self.last_reset = Some(Instant::now());
        self.warnings.push(format!(
            "телефон не ответил на HELLO: сбрасываю USB (попытка {}/{})",
            self.resets, self.settings.reset_max_tries
        ));
        if let Some(p) = &self.phone {
            let _ = p.handle.reset();
        }
        // Дальнейшее чтение вернёт «нет устройства», и poll() переведёт адаптер в отключённое состояние.
    }

    /// Откатывает состояние после неудачного открытия: сессия закрывается, накопленное отбрасывается.
    fn abandon_phone(&mut self) {
        self.phone = None;
        self.last_handshake = None;
        self.session.close();
        while self.session.poll_event().is_some() {}
        while self.session.poll_transmit().is_some() {}
    }

    fn reset_partial_write(&mut self) {
        if let Some(phone) = &self.phone {
            let _ = phone.handle.reset();
            self.last_reset = Some(Instant::now());
        }
    }

    fn lost(&mut self, events: &mut Vec<Event>) {
        self.phone = None;
        self.last_handshake = None;
        self.session.close();
        while let Some(e) = self.session.poll_event() {
            events.push(e);
        }
        while self.session.poll_transmit().is_some() {}
    }

    /// Отправляет всё, что накопило ядро. Нефатальные ошибки складываются в предупреждения.
    fn flush(&mut self) -> Result<(), Error> {
        self.flush_with_control_ack(false)
    }

    fn flush_with_control_ack(&mut self, stop_on_rejection: bool) -> Result<(), Error> {
        while let Some(t) = self.session.poll_transmit() {
            let Some(p) = &self.phone else { return Ok(()) };
            match t {
                Transmit::Stream(bytes) => {
                    write_bulk_packet(&bytes, |part| {
                        p.handle.write_bulk(p.ep_out, part, self.settings.write_timeout)
                    })?;
                }
                Transmit::Control(req) => {
                    let result = match req.direction {
                        hid::Direction::Out => control_out(&p.handle, &req, self.settings.control_timeout),
                        hid::Direction::In => {
                            control_in(&p.handle, &req, self.settings.control_timeout).map(|_| ())
                        }
                    };
                    match result {
                        Ok(()) => {}
                        Err(e) if is_gone(&e) && !matches!(e, rusb::Error::Pipe) => return Err(e.into()),
                        Err(e) => {
                            self.warnings.push(format!("запрос AOA {} отклонён: {e}", req.request));
                            if stop_on_rejection {
                                // В частности, не удаляем HID-устройство после неудачного отпускания.
                                while self.session.poll_transmit().is_some() {}
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    /// Аккуратное завершение: отпускает ввод, снимает HID-устройства с телефона и сбрасывает USB,
    /// чтобы телефон вернулся в обычный режим (иначе при следующем запуске приложение не стартует само).
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        if self.phone.is_some() {
            let configured = self.session.input().clone();
            let _ = self.session.release_all();
            for kind in pcdock_core::input::DeviceKind::ALL {
                let _ = self.session.device_enable(kind, false);
            }
            let _ = self.flush();
            self.session.restore_input(configured);
        }
        if let Some(p) = self.phone.take() {
            let _ = p.handle.release_interface(p.iface);
            let _ = p.handle.reset();
            self.session.close();
            return;
        }
        self.session.close();
        // Если выходим сразу после handshake, телефон ещё переходит в режим аксессуара: дождёмся его.
        // Сбрасываем только свой телефон: остальные могут принадлежать другим `Dock` (другим трубкам).
        let Some(wait_until) = self.last_handshake.map(|t| t + Duration::from_secs(8)) else { return };
        let sel = self.reset_selector();
        if sel.as_ref().is_none_or(|sel| sel.serial.is_none()) {
            return;
        }
        let timeout = self.settings.control_timeout;
        loop {
            let lookup = SerialLookup::after_handshake(
                self.last_handshake.map(|t| t.elapsed()),
                self.settings.handshake_grace,
            );
            if let Ok(cands) = scan(&self.ctx, &self.settings.vendor_ids) {
                let found = pick_for_reset(&cands, sel.as_ref(), lookup, |d, _| read_serial(d, timeout));
                if let Some(i) = found {
                    if let Ok(handle) = cands[i].0.open() {
                        if serial_of_handle(&handle, timeout).as_deref()
                            == sel.as_ref().and_then(|sel| sel.serial.as_deref())
                        {
                            let _ = handle.reset();
                        }
                    }
                    return;
                }
            }
            if Instant::now() >= wait_until {
                return;
            }
            sleep(Duration::from_millis(500));
        }
    }
}

fn host_serial() -> Result<&'static String, Error> {
    use std::fmt::Write;
    static SERIAL: std::sync::OnceLock<Result<String, String>> = std::sync::OnceLock::new();
    SERIAL
        .get_or_init(|| {
            let mut bytes = [0; 12];
            getrandom::getrandom(&mut bytes).map_err(|e| e.to_string())?;
            let mut serial = String::from("pcdock-");
            for byte in bytes {
                let _ = write!(serial, "{byte:02x}");
            }
            Ok(serial)
        })
        .as_ref()
        .map_err(|e| Error::HostSerial(e.clone()))
}

impl Drop for Dock {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_transsion_media_devices_without_accepting_all_mediatek_products() {
        let media = [(0x06, 0x01, 0x01)];
        let known = |vid, pid| android_media_device(&ANDROID_VIDS, vid, pid);
        assert!(has_android_interface(known(0x0E8D, 0x2008), media.into_iter()));
        assert!(!has_android_interface(known(0x0E8D, 0x0003), media.into_iter()));
        assert!(!has_android_interface(known(0x2993, 0x0001), [(0x03, 0, 0)].into_iter()));
        assert!(has_android_interface(known(0x19D2, 0xffcf), media.into_iter()));
    }

    #[test]
    fn classifies_phone_modes() {
        let vids = ANDROID_VIDS;
        assert_eq!(classify(&vids, 0x18D1, 0x4EE7), Some(Mode::Normal));
        assert_eq!(classify(&vids, 0x18D1, 0x2D01), Some(Mode::Accessory));
        assert_eq!(classify(&vids, 0x18D1, 0x2D00), Some(Mode::Accessory));
        assert_eq!(classify(&vids, 0x2717, 0xFF48), Some(Mode::Normal));
        assert_eq!(classify(&vids, 0x1D6B, 0x0002), None, "хаб не телефон");
        assert_eq!(classify(&[0x1234], 0x18D1, 0x4EE7), None, "VID можно ограничить");
    }

    #[test]
    fn gone_errors() {
        assert!(is_gone(&rusb::Error::NoDevice));
        assert!(is_gone(&rusb::Error::Io));
        assert!(!is_gone(&rusb::Error::Timeout));
    }

    /// `Dock` создаёт контекст libusb. Где USB недоступен (CI, контейнер, WSL без usbipd), тест
    /// пропускается, а не падает: проверяемая им логика от железа не зависит.
    fn new_dock(settings: Settings) -> Option<Dock> {
        match Dock::new(Config::default(), settings) {
            Ok(dock) => Some(dock),
            Err(e) => {
                eprintln!("пропуск: libusb недоступен ({e})");
                None
            }
        }
    }

    #[test]
    fn dock_reports_not_connected_before_connect() {
        let Some(mut dock) = new_dock(Settings::default()) else { return };
        assert!(!dock.is_connected());
        assert!(matches!(dock.poll(), Err(Error::NotConnected)));
    }

    fn port(s: &str) -> UsbPort {
        s.parse().unwrap()
    }

    /// Фейковое устройство: имя для проверки и серийник, который «прочитается» при открытии.
    struct Fake {
        serial: Option<&'static str>,
    }

    fn phone(pid: u16, at: &str, serial: Option<&'static str>) -> (Fake, PhoneInfo) {
        let vid = if ACCESSORY_PIDS.contains(&pid) { 0x18D1 } else { 0x2717 };
        let mode = classify(&ANDROID_VIDS, vid, pid).unwrap();
        (Fake { serial }, PhoneInfo { vid, pid, mode, port: port(at), serial: None })
    }

    fn serial_of(d: &Fake, _: &PhoneInfo) -> Option<String> {
        d.serial.map(String::from)
    }

    #[test]
    fn usb_port_round_trips() {
        let p = port("1-2.3");
        assert_eq!(p, UsbPort::Topology { bus: 1, ports: vec![2, 3] });
        assert_eq!(p.to_string(), "1-2.3");
        assert_eq!(port("20-1").to_string(), "20-1");
        assert!("1".parse::<UsbPort>().is_err());
        assert!("1-x".parse::<UsbPort>().is_err());
        assert!("abc-1".parse::<UsbPort>().is_err());
    }

    #[test]
    fn without_selector_picks_like_before() {
        // Первый аксессуар важнее первого обычного, даже если он дальше в списке.
        let cands = [phone(0xFF48, "1-1", None), phone(0x2D01, "1-2", None), phone(0x2D00, "1-3", None)];
        assert_eq!(pick(&cands, None, SerialLookup::Any, serial_of), Some(1));
        let normal = [phone(0xFF48, "1-1", None), phone(0xFF40, "1-2", None)];
        assert_eq!(pick(&normal, None, SerialLookup::Any, serial_of), Some(0));
        assert_eq!(pick::<Fake>(&[], None, SerialLookup::Any, serial_of), None);
        // Пустой селектор = без селектора.
        assert_eq!(pick(&cands, Some(&PhoneSelector::default()), SerialLookup::Any, serial_of), Some(1));
    }

    #[test]
    fn selector_by_port_ignores_other_phones() {
        // Второй телефон уже в режиме аксессуара (его держит другой Dock): нас он не интересует.
        let cands = [phone(0x2D01, "1-2", None), phone(0xFF48, "1-4", None)];
        let sel = PhoneSelector::port(port("1-4"));
        let mut opened = 0;
        let found = pick(&cands, Some(&sel), SerialLookup::Any, |d, i| {
            opened += 1;
            serial_of(d, i)
        });
        assert_eq!(found, Some(1));
        assert_eq!(opened, 0, "без серийника в селекторе устройства не открываются");
        assert_eq!(pick(&cands, Some(&PhoneSelector::port(port("2-1"))), SerialLookup::Any, serial_of), None);
    }

    #[test]
    fn selector_survives_switch_to_accessory_on_same_port() {
        let sel = PhoneSelector::port(port("1-4"));
        // До handshake: телефон в обычном режиме.
        let before = [phone(0x2D00, "1-2", None), phone(0xFF48, "1-4", None)];
        assert_eq!(pick(&before, Some(&sel), SerialLookup::Any, serial_of), Some(1));
        // После: тот же порт, PID аксессуара; соседний аксессуар не берём.
        let after = [phone(0x2D00, "1-2", None), phone(0x2D01, "1-4", None)];
        assert_eq!(pick(&after, Some(&sel), SerialLookup::Any, serial_of), Some(1));
    }

    #[test]
    fn serial_finds_phone_that_moved_to_another_port() {
        // usbip: после переподключения телефон получил другой виртуальный порт.
        let sel = PhoneSelector { port: Some(port("3-1")), serial: Some("ABC".into()) };
        let cands = [phone(0x2D01, "3-1", Some("OTHER")), phone(0x2D01, "3-2", Some("ABC"))];
        assert_eq!(
            pick(&cands, Some(&sel), SerialLookup::Any, serial_of),
            Some(1),
            "совпадение порта не заменяет совпадение серийника"
        );
        let moved = [phone(0x2D01, "3-5", Some("OTHER")), phone(0x2D01, "3-2", Some("ABC"))];
        assert_eq!(pick(&moved, Some(&sel), SerialLookup::Any, serial_of), Some(1));
        let only_serial = PhoneSelector::serial("ABC");
        assert_eq!(pick(&moved, Some(&only_serial), SerialLookup::Any, serial_of), Some(1));
        let unknown = PhoneSelector::serial("NOPE");
        assert_eq!(pick(&moved, Some(&unknown), SerialLookup::Any, serial_of), None);
    }

    #[test]
    fn reset_targets_only_own_phone() {
        // Свой телефон ещё в обычном режиме (сброс прошёл), чужой — в режиме аксессуара.
        let own = PhoneSelector { port: Some(port("1-4")), serial: Some("MINE".into()) };
        let cands = [phone(0x2D01, "1-2", Some("THEIRS")), phone(0xFF48, "1-4", Some("MINE"))];
        assert_eq!(
            pick_for_reset(&cands, Some(&own), SerialLookup::Any, serial_of),
            None,
            "чужой не трогаем"
        );
        // Свой дошёл до режима аксессуара.
        let cands = [phone(0x2D01, "1-2", Some("THEIRS")), phone(0x2D01, "1-4", Some("MINE"))];
        assert_eq!(pick_for_reset(&cands, Some(&own), SerialLookup::Any, serial_of), Some(1));
        assert_eq!(pick_for_reset(&cands, None, SerialLookup::Any, serial_of), None);
        let replaced = [phone(0x2D01, "1-4", Some("THEIRS"))];
        assert_eq!(pick_for_reset(&replaced, Some(&own), SerialLookup::Any, serial_of), None);
    }

    /// `serial_of`, который считает «открытия» устройств и запоминает, какие порты открывались.
    fn counting(opened: &mut Vec<String>) -> impl FnMut(&Fake, &PhoneInfo) -> Option<String> + '_ {
        |d, info| {
            opened.push(info.port.to_string());
            serial_of(d, info)
        }
    }

    #[test]
    fn serial_lookup_waits_after_handshake() {
        let grace = Duration::from_secs(5);
        assert_eq!(SerialLookup::after_handshake(None, grace), SerialLookup::Any);
        assert_eq!(SerialLookup::after_handshake(Some(Duration::ZERO), grace), SerialLookup::Off);
        assert_eq!(
            SerialLookup::after_handshake(Some(Duration::from_millis(1900)), grace),
            SerialLookup::Off
        );
        assert_eq!(
            SerialLookup::after_handshake(Some(Duration::from_secs(2)), grace),
            SerialLookup::AccessoryOnly
        );
        assert_eq!(SerialLookup::after_handshake(Some(Duration::from_secs(5)), grace), SerialLookup::Any);
    }

    #[test]
    fn target_port_present_opens_no_neighbours() {
        // Соседи стоят раньше в списке и в обоих режимах; у селектора есть серийник.
        let sel = PhoneSelector { port: Some(port("1-4")), serial: Some("MINE".into()) };
        let cands = [
            phone(0x2D01, "1-1", Some("THEIRS")),
            phone(0xFF48, "1-2", Some("OTHER")),
            phone(0x2D01, "1-4", Some("MINE")),
        ];
        for lookup in [SerialLookup::Off, SerialLookup::AccessoryOnly, SerialLookup::Any] {
            let mut opened = Vec::new();
            assert_eq!(pick(&cands, Some(&sel), lookup, counting(&mut opened)), Some(2));
            assert_eq!(opened, ["1-4"], "{lookup:?}");
            opened.clear();
            assert_eq!(pick_for_reset(&cands, Some(&sel), lookup, counting(&mut opened)), Some(2));
            assert_eq!(opened, ["1-4"], "{lookup:?}");
        }
        // Свой телефон ещё в обычном режиме (не успел переключиться): соседний аксессуар не открываем.
        let switching = [phone(0x2D01, "1-1", Some("THEIRS")), phone(0xFF48, "1-4", Some("MINE"))];
        let mut opened = Vec::new();
        assert_eq!(pick(&switching, Some(&sel), SerialLookup::Any, counting(&mut opened)), Some(1));
        assert_eq!(pick_for_reset(&switching, Some(&sel), SerialLookup::Any, counting(&mut opened)), None);
        assert_eq!(opened, ["1-4", "1-4"]);
    }

    #[test]
    fn serial_fallback_only_after_grace_and_only_accessories() {
        // Порт пуст: телефон переподключается или переехал (usbip).
        let sel = PhoneSelector { port: Some(port("1-4")), serial: Some("MINE".into()) };
        let cands = [
            phone(0xFF48, "1-1", Some("OTHER")),
            phone(0x2D01, "1-2", Some("THEIRS")),
            phone(0x2D01, "1-7", Some("MINE")),
        ];
        // Первые секунды после handshake никого не открываем.
        let mut opened = Vec::new();
        assert_eq!(pick(&cands, Some(&sel), SerialLookup::Off, counting(&mut opened)), None);
        assert_eq!(pick_for_reset(&cands, Some(&sel), SerialLookup::Off, counting(&mut opened)), None);
        assert!(opened.is_empty());
        // Потом — только аксессуары; телефон в обычном режиме не открывается.
        assert_eq!(pick(&cands, Some(&sel), SerialLookup::AccessoryOnly, counting(&mut opened)), Some(2));
        assert_eq!(opened, ["1-2", "1-7"]);
        opened.clear();
        assert_eq!(
            pick_for_reset(&cands, Some(&sel), SerialLookup::AccessoryOnly, counting(&mut opened)),
            Some(2)
        );
        assert_eq!(opened, ["1-2", "1-7"]);
        // Свой телефон в обычном режиме на другом порту: находится только без ожидания handshake.
        let normal = [phone(0x2D01, "1-2", Some("THEIRS")), phone(0xFF48, "1-7", Some("MINE"))];
        assert_eq!(pick(&normal, Some(&sel), SerialLookup::AccessoryOnly, serial_of), None);
        assert_eq!(pick(&normal, Some(&sel), SerialLookup::Any, serial_of), Some(1));
    }

    #[test]
    fn dock_remembers_identity_for_connect_and_reset() {
        let settings = Settings { target: Some(PhoneSelector::port(port("1-4"))), ..Settings::default() };
        let Some(mut dock) = new_dock(settings) else { return };
        assert_eq!(dock.connect_selector(), Some(PhoneSelector::port(port("1-4"))));
        assert_eq!(dock.reset_selector(), Some(PhoneSelector::port(port("1-4"))));
        // Handshake прочитал серийник: им можно найти телефон, если порт сменится.
        dock.identity = Some(PhoneSelector { port: Some(port("1-4")), serial: Some("ABC".into()) });
        let both = PhoneSelector { port: Some(port("1-4")), serial: Some("ABC".into()) };
        assert_eq!(dock.connect_selector(), Some(both.clone()));
        assert_eq!(dock.reset_selector(), Some(both));
        dock.shut_down = true; // Drop не должен трогать настоящий USB

        // Target только по серийнику: пока ждём переход, ищем и на порту handshake; потом — нет.
        let settings = Settings { target: Some(PhoneSelector::serial("ABC")), ..Settings::default() };
        let Some(mut by_serial) = new_dock(settings) else { return };
        by_serial.identity = Some(PhoneSelector { port: Some(port("1-4")), serial: Some("ABC".into()) });
        assert_eq!(by_serial.connect_selector(), Some(PhoneSelector::serial("ABC")));
        by_serial.last_handshake = Some(Instant::now());
        let waiting = PhoneSelector { port: Some(port("1-4")), serial: Some("ABC".into()) };
        assert_eq!(by_serial.connect_selector(), Some(waiting));
        by_serial.shut_down = true;

        // Без target: connect как раньше, а сброс — только своего телефона, если такой был.
        let Some(mut legacy) = new_dock(Settings::default()) else { return };
        assert_eq!(legacy.connect_selector(), None);
        assert_eq!(legacy.reset_selector(), None);
        legacy.identity = Some(PhoneSelector::port(port("1-2")));
        assert_eq!(legacy.connect_selector(), None);
        assert_eq!(legacy.reset_selector(), Some(PhoneSelector::port(port("1-2"))));
        legacy.shut_down = true;
    }
}
#[test]
fn bulk_timeout_after_a_short_write_invalidates_the_packet() {
    let mut calls = 0;
    let error = write_bulk_packet(b"abcd", |pending| {
        calls += 1;
        if calls == 1 {
            assert_eq!(pending, b"abcd");
            Ok(2)
        } else {
            assert_eq!(pending, b"cd");
            Err(rusb::Error::Timeout)
        }
    })
    .unwrap_err();
    assert!(matches!(error, Error::IncompleteBulkWrite(rusb::Error::Timeout)));
}

#[test]
fn usb_candidates_require_adb_or_known_vendor_imaging() {
    assert!(has_android_interface(false, [(0xff, 0x42, 0x01)].into_iter()));
    assert!(has_android_interface(true, [(0x06, 0x01, 0x01)].into_iter()));
    assert!(!has_android_interface(false, [(0x06, 0x01, 0x01)].into_iter()));
    assert!(!has_android_interface(true, [(0x08, 0x06, 0x50), (0xff, 0x42, 0x03)].into_iter()));
}
