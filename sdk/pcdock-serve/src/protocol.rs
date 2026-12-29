//! Протокол уровня приложения: один набор сообщений на всех носителях.
//!
//! Команды и события — JSON, кадры и звук — бинарные пакеты с шапкой.
//! Различаются по конверту, а не по содержимому: в веб-сокетах текстовый
//! фрейм — JSON, бинарный — кадр; в остальных трубах каждый пакет идёт
//! с заголовком (длина, тип, тело): 0 — JSON, 1 — видео, 2 — звук.

use serde::{Deserialize, Serialize};

use crate::ui::Selector;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WatchRegion {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Команда клиента. `phone` — трубка-получатель.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "op", deny_unknown_fields)]
pub enum ClientMsg {
    /// Пароль. Если демон запущен с токеном, это должно быть первое сообщение клиента.
    Auth {
        token: String,
    },
    /// Список трубок.
    List {},
    /// Подписаться на кадры телефона. `fps` — не чаще стольких кадров в секунду (без него: все кадры),
    /// `on_change` — только кадры, отличающиеся от предыдущего, `audio` — присылать и звук. Повторный
    /// `Watch` меняет условия подписки.
    Watch {
        phone: u32,
        #[serde(default)]
        fps: Option<f32>,
        #[serde(default)]
        on_change: bool,
        #[serde(default)]
        audio: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        region: Option<WatchRegion>,
    },
    /// Один последний кадр телефона, только этому клиенту (подписка не нужна).
    Snapshot {
        phone: u32,
    },
    /// Записать файл на телефон: после `FileReady` клиент шлёт `size` байт пакетами типа 3
    /// (`[номер передачи u32 LE][данные]`). `media` — сообщить галерее о новом файле.
    FilePut {
        phone: u32,
        dest: String,
        size: u64,
        #[serde(default)]
        media: bool,
        #[serde(default)]
        paced: bool,
    },
    /// Прочитать файл с телефона: после `FileInfo` сервер шлёт данные пакетами типа 3, затем `FileDone`.
    FileGet {
        phone: u32,
        src: String,
    },
    /// Имена в папке на телефоне.
    FileList {
        phone: u32,
        path: String,
    },
    /// Удалить файл на телефоне.
    FileDelete {
        phone: u32,
        path: String,
    },
    /// Прервать передачу.
    FileCancel {
        transfer: u32,
    },
    /// Отмена передачи по id исходного запроса, если её номер ещё неизвестен.
    FileCancelRequest { request: u64 },
    /// Сведения о телефоне (модель, Android, ABI, экран). Ответ: `DeviceResult`.
    DeviceInfo {
        phone: u32,
    },
    /// Батарея, температура, процессор, память.
    DeviceStats {
        phone: u32,
    },
    /// Приложения по именам пакетов: установлено ли, версия, включено ли.
    AppInfo {
        phone: u32,
        packages: Vec<String>,
    },
    /// Остановить приложение.
    ForceStop {
        phone: u32,
        package: String,
    },
    /// Стереть данные приложения.
    ClearAppData {
        phone: u32,
        package: String,
    },
    /// Удалить приложение (`keep_data`: оставить данные).
    UninstallApp {
        phone: u32,
        package: String,
        #[serde(default)]
        keep_data: bool,
    },
    /// Установить APK, уже лежащий на телефоне (положите его командой `FilePut`). `sha256` проверяется на телефоне.
    InstallApk {
        phone: u32,
        path: String,
        #[serde(default)]
        allow_downgrade: bool,
        #[serde(default)]
        sha256: Option<String>,
    },
    /// Журнал системы: последние `lines` строк (по умолчанию 500), по приложению и уровню (`V D I W E F`).
    Logcat {
        phone: u32,
        #[serde(default)]
        lines: Option<u32>,
        #[serde(default)]
        package: Option<String>,
        #[serde(default)]
        level: Option<String>,
    },
    /// Запустить приложение (`activity`: `пакет/Активность` не нужна, достаточно имени активности).
    LaunchApp {
        phone: u32,
        package: String,
        #[serde(default)]
        activity: Option<String>,
    },
    /// Пакеты на телефоне: со значком запуска, а с `all` все. Ответ `data.packages`.
    ListApps {
        phone: u32,
        #[serde(default)]
        all: bool,
    },
    /// Приложение на переднем плане: `data.package`, `data.activity` (и `blocked`, если пакет в блок-листе).
    ForegroundApp {
        phone: u32,
    },
    /// Всё дерево экрана: `data.elements` с границами и центром в долях экрана.
    UiDump {
        phone: u32,
    },
    /// Элементы экрана по селектору (поля: `text`, `text_contains`, `id`, `desc`, `desc_contains`, `class`, `package`, `checked`,
    /// `enabled`, `focused`, `clickable`, `scrollable`, `selected`, `ignore_case`, `any`: варианты «или»).
    UiFind {
        phone: u32,
        selector: Selector,
    },
    /// Готовый список элементов для показа: вид (`kind`), подпись, точка нажатия.
    UiElements {
        phone: u32,
    },
    /// Элемент под точкой (доли экрана).
    UiAt {
        phone: u32,
        x: f64,
        y: f64,
    },
    /// Поле ввода в фокусе.
    UiFocused {
        phone: u32,
    },
    /// Ждать появления (`gone`: исчезновения) элемента, `timeout` секунд (по умолчанию 10, до 120). `data.ok`, `data.elements`.
    WaitFor {
        phone: u32,
        selector: Selector,
        #[serde(default)]
        timeout: Option<f64>,
        #[serde(default)]
        gone: bool,
    },
    /// Набрать текст в поле в фокусе (по ADB только печатный ASCII).
    TypeText {
        phone: u32,
        text: String,
    },
    /// Блок-лист пакетов (маска `*` в начале или в конце): запуск таких приложений командой `LaunchApp` отклоняется.
    SetBlocklist {
        packages: Vec<String>,
    },
    /// Системное окно (разрешение, установщик, сбой). `action`: `allow` или `deny` нажимает кнопку. `data.present`, `data.buttons`.
    SystemDialog {
        phone: u32,
        #[serde(default)]
        action: Option<String>,
    },
    /// Причины последних завершений приложения. `data.text`.
    ExitInfo {
        phone: u32,
        package: String,
    },
    /// Проверка приложений при установке по ADB.
    SetPackageVerifier {
        phone: u32,
        on: bool,
    },
    /// Буфер обмена телефона (нужен компаньон).
    GetClipboard {
        phone: u32,
    },
    SetClipboard {
        phone: u32,
        text: String,
    },
    /// Внешний адрес телефона. `data.ip`.
    PublicIp {
        phone: u32,
        #[serde(default)]
        url: Option<String>,
    },
    /// Wi-Fi телефона вкл/выкл. `data.previous`: было ли включено.
    SetWifi {
        phone: u32,
        on: bool,
    },
    SyncRunSettings { phone: u32 },
    GetRunSetting { phone: u32, setting: String },
    /// Восстановить настройку, временно изменённую автоматизацией.
    RestoreRunSetting {
        phone: u32,
        setting: String,
        previous: Option<u8>,
        enabled: Option<bool>,
        #[serde(default)]
        scope: Option<String>,
    },
    /// Правила выбора пути на ходу. `prefer`: `usb`/`adb`/`serial` предпочесть, `auto` сбросить; с `serial` для одного
    /// телефона. `fallback_secs`: через сколько секунд пробовать другой путь (0: не переключаться); `scan_secs`: период поиска.
    SetConnectPolicy {
        #[serde(default)]
        serial: Option<String>,
        #[serde(default)]
        prefer: Option<String>,
        #[serde(default)]
        fallback_secs: Option<f64>,
        #[serde(default)]
        scan_secs: Option<f64>,
        /// Применить, только если для телефона (`serial`) предпочтение ещё не задано.
        #[serde(default)]
        if_unset: bool,
    },
    /// Выдать компаньону права по ADB (статистика использования, уведомления). `data.granted`, `data.failed`.
    CompanionPermissions {
        phone: u32,
    },
    /// Установить APK компаньона (путь на телефоне), выдать права и запустить. Ответ как у `CompanionPermissions`.
    CompanionInstall {
        phone: u32,
        path: String,
        #[serde(default)]
        sha256: Option<String>,
    },
    /// Команда прямо компаньону на телефоне: `call` — JSON `{"op": …}` (PROTOCOL.md §9), в ответ `data` компаньона.
    /// Работает по USB-аксессуару, даже если у телефона есть ADB.
    CompanionCall {
        phone: u32,
        call: serde_json::Value,
    },
    /// Перезапустить приложение-компаньон на телефоне.
    CompanionRestart {
        phone: u32,
    },
    /// ВРЕМЕННО (pynelo): пространства телефона (пользователи Android). `data`: `current_user`, `foreground_user`,
    /// `foreground_package`, `users` (`[{id, full, running}]`).
    PhoneSpace {
        phone: u32,
    },
    /// ВРЕМЕННО (pynelo): файл `/sdcard/…` — в галерею пользователя `user` по тому же пути. `data`: `path`, `duration_ms`.
    MediaToUser {
        phone: u32,
        src: String,
        user: u32,
    },
    /// ВРЕМЕННО (pynelo): убрать из галереи пользователя `user` файлы `paths` или всё в `DCIM/pynelo/` старше N дней.
    UserMediaDelete {
        phone: u32,
        user: u32,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        older_than_days: Option<u32>,
    },
    /// ВРЕМЕННО (pynelo): переключить телефон на пользователя и дождаться. `data.current_user`.
    SwitchUser {
        phone: u32,
        user: u32,
    },
    /// ВРЕМЕННО (pynelo): открыть приложение в пользователе телефона (профиль: клон приложений, рабочий профиль).
    LaunchAppUser {
        phone: u32,
        package: String,
        user: u32,
    },
    /// ВРЕМЕННО (pynelo): выдать приложению разрешения (`microphone`, `camera`, `storage`) у пользователей телефона, только по ADB.
    /// `data`: `granted`, `skipped` (не запрашивает), `failed` — строки `пользователь:разрешение[: причина]`.
    AppPermGrant {
        phone: u32,
        package: String,
        users: Vec<u32>,
        perms: Vec<String>,
    },
    /// ВРЕМЕННО (pynelo): заблокировать приложение соцсети (`am force-stop` + `pm suspend`), разблокировать или спросить
    /// (`locked` нет), пользователь 0, только по ADB. `data`: `package`, `installed`, `locked` — как на телефоне.
    /// `message` — текст окна Android при попытке открыть заблокированное.
    AppLock {
        phone: u32,
        package: String,
        #[serde(default)]
        locked: Option<bool>,
        #[serde(default)]
        message: Option<String>,
    },
    /// Начать запись касаний человека в сценарий (по ADB). Ответ `RecordState`; дальше событие `RecordState` при каждом изменении.
    RecordStart {
        phone: u32,
    },
    /// Пауза записи (`on` по умолчанию `true`; `false`: продолжить).
    RecordPause {
        phone: u32,
        #[serde(default)]
        on: Option<bool>,
    },
    /// Закончить запись: ответ `RecordResult` с готовым Lua. `name`, `origin`: имя и описание сценария.
    RecordStop {
        phone: u32,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        origin: Option<String>,
    },
    /// Снимок записи телефона (`RecordState`).
    RecordState {
        phone: u32,
        #[serde(default)]
        offset: usize,
        #[serde(default)]
        limit: Option<usize>,
    },
    /// Снимки всех идущих записей (`RecordList`).
    RecordList {},
    /// Заменить шаги: порядок как в списке, `id: 0` новый шаг, не названные удалены.
    RecordSetSteps {
        phone: u32,
        steps: Vec<serde_json::Value>,
    },
    /// Свежий список элементов экрана для выбора проверки (`RecordScreen`).
    RecordScreen {
        phone: u32,
    },
    /// Добавить проверку «на экране видно» по элементу `idx` снимка `num`.
    RecordAddCheck {
        phone: u32,
        num: u32,
        idx: u32,
    },
    /// Убрать запись без сохранения.
    RecordDiscard {
        phone: u32,
    },
    /// Состояние демона: версия, протокол, телефоны. Ответ `Health`.
    Health {},
    /// Выход в сеть (`online`), локальный адрес и интерфейс.
    MobileNetworkInfo { phone: u32, subscription: i32, url: Option<String> },
    NetworkInfo {
        phone: u32,
    },
    /// Режим полёта.
    SetAirplaneMode {
        phone: u32,
        on: bool,
    },
    /// Мобильные данные.
    SetMobileData {
        phone: u32,
        on: bool,
    },
    /// Изменение мобильных данных для подписки, сохранённой в начале операции.
    SetMobileDataScoped { phone: u32, subscription: i32, on: bool },
    /// Не давать экрану гаснуть (при выключении вернуть прежнее значение из ответа `previous`).
    StayAwake {
        phone: u32,
        on: bool,
    },
    /// Экран включён ли, заблокирован ли.
    ScreenState {
        phone: u32,
    },
    /// Системная кнопка по имени: `back home recents menu power wakeup sleep volume_up volume_down volume_mute enter delete tab`.
    Button {
        phone: u32,
        name: String,
    },
    Unwatch {
        phone: u32,
    },
    /// Касание с пятном/силой. `None` = default ядра.
    TouchEx {
        phone: u32,
        cid: u8,
        phase: u32,
        x: f32,
        y: f32,
        width: Option<f32>,
        height: Option<f32>,
        pressure: Option<f32>,
    },
    CursorMoveAbs {
        phone: u32,
        x: f32,
        y: f32,
    },
    CursorMoveRel {
        phone: u32,
        dx: i32,
        dy: i32,
    },
    CursorResync {
        phone: u32,
    },
    MouseButton {
        phone: u32,
        button: u32,
        down: bool,
    },
    Scroll {
        phone: u32,
        ticks: f32,
    },
    ScrollH {
        phone: u32,
        ticks: f32,
    },
    Key {
        phone: u32,
        usage: u16,
        down: bool,
    },
    DeviceEnable {
        phone: u32,
        kind: u32,
        on: bool,
    },
    ReleaseAll {
        phone: u32,
    },
    RequestFrame {
        phone: u32,
    },
    Wake {
        phone: u32,
    },
    /// Закрепить телефон (`usb:1-2.3`, `usb:СЕРИЙНИК`, `adb:СЕРИЙНИК`, `serial:ПУТЬ`): ферма его возьмёт при ближайшем
    /// обнаружении (событие `Appeared`). Нужен демон с обнаружением (`--auto`, `--phone` или `--manual`). Добавка pynelo.
    Pin {
        spec: String,
    },
    /// Снять закрепление: телефон отключается (USB-аксессуар возвращается в обычный режим), придёт `Lost`.
    Unpin {
        spec: String,
    },
    /// Перевести телефон на другой путь: `usb`, `adb`, `serial`. Результат: `Appeared` или `Warning`.
    SetTransport {
        phone: u32,
        transport: String,
    },
    SetStream {
        phone: u32,
        video: bool,
        audio: bool,
    },
}

/// Запрос клиента: команда и необязательный номер `id`. Если `id` есть, ответ на эту команду несёт тот же `id`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Request {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    #[serde(flatten)]
    pub msg: ClientMsg,
}

/// Событие сервера в JSON. Видео и звук идут бинарными пакетами, не здесь.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(tag = "ev")]
pub enum ServerMsg {
    /// Первое сообщение после подключения: версия протокола и имя сервера.
    Hello {
        protocol: u32,
        server: String,
    },
    /// Команда выполнена (ответ на команду с `id`, у которой нет своего ответа).
    Ok,
    /// Можно слать данные файла (`FilePut`).
    FileReady {
        transfer: u32,
    },
    /// Размер файла, который сейчас придёт (`FileGet`).
    FileInfo {
        transfer: u32,
        size: u64,
    },
    FileProgress {
        transfer: u32,
        bytes: u64,
    },
    FileDone {
        transfer: u32,
        size: u64,
    },
    FileFailed {
        transfer: u32,
        detail: String,
    },
    /// Имена в папке (у папок на конце `/`).
    Files {
        phone: u32,
        path: String,
        names: Vec<String>,
    },
    /// Результат операции над телефоном (`DeviceInfo`, `AppInfo`, `InstallApk` …): `op` имя команды, `data` объект.
    DeviceResult {
        phone: u32,
        op: String,
        data: serde_json::Value,
    },
    /// Пароль принят.
    Authed,
    /// Снимок записи (ответ на `RecordStart`/`RecordState`/`RecordSetSteps`/`RecordAddCheck`/`RecordPause` и событие при изменении).
    RecordState {
        phone: u32,
        state: serde_json::Value,
    },
    /// Ответ на `SetConnectPolicy` для одного телефона: `same` (уже так), `switching` (переключаем путь), `connecting` (подключаем).
    ConnectPolicy {
        chosen: Option<String>,
        prefer: Option<String>,
        skipped: bool,
    },
    RecordList {
        records: Vec<serde_json::Value>,
    },
    RecordScreen {
        phone: u32,
        num: u32,
        elements: Vec<serde_json::Value>,
    },
    /// Итог записи: Lua-сценарий. `problem`: первый шаг, который не перевёлся (он в сценарий не вошёл).
    RecordResult {
        phone: u32,
        name: String,
        origin: String,
        lua: String,
        problem: Option<String>,
        steps: u32,
    },
    /// Ответ на `Health`: версия сервера, протокол, подробности по телефонам.
    Health {
        server: String,
        protocol: u32,
        phones: Vec<serde_json::Value>,
        /// Последние ошибки (до 100): `{at, phone, kind, detail}`; `at` в секундах Unix.
        errors: Vec<serde_json::Value>,
    },
    /// Список телефонов: номера и подробности (состояние, путь, серийник, имя, экран).
    Phones {
        phones: Vec<u32>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        details: Vec<serde_json::Value>,
    },
    Watched {
        phone: u32,
        on: bool,
    },
    Connected {
        phone: u32,
        version: u16,
        caps: u32,
        name: String,
    },
    Display {
        phone: u32,
        stream_w: u16,
        stream_h: u16,
        screen_w: u16,
        screen_h: u16,
        dpi: u16,
        rotation: u8,
    },
    AudioConfig {
        phone: u32,
        codec: u8,
        rate: u32,
        channels: u8,
    },
    Status {
        phone: u32,
        code: u16,
        detail: String,
    },
    PeerSilent {
        phone: u32,
    },
    Malformed {
        phone: u32,
        detail: String,
    },
    Disconnected {
        phone: u32,
        reason: String,
    },
    LinkDown {
        phone: u32,
        detail: String,
    },
    Warning {
        phone: u32,
        detail: String,
    },
    /// Обнаружен телефон: номер, путь (`usb`/`adb`/`serial`), адрес и серийник, если известен.
    Appeared {
        phone: u32,
        transport: String,
        address: String,
        serial: Option<String>,
    },
    /// Состояние: `appeared`, `connecting`, `ready`, `needs_permission`, `needs_app`, `needs_access`,
    /// `needs_auth`, `lost`; `detail` — подсказка человеку (может быть пустой).
    State {
        phone: u32,
        state: String,
        detail: String,
    },
    Lost {
        phone: u32,
    },
    Error {
        detail: String,
    },
}

/// Типы пакетов в потоковых трубах (TCP, unix-сокет, пайп).
pub const PKG_JSON: u8 = 0;
pub const PKG_VIDEO: u8 = 1;
pub const PKG_AUDIO: u8 = 2;
pub const PKG_FILE: u8 = 3;

/// Шапка видеопакета: phone u32 LE, seq u64 LE, codec u8, key u8, pts u64 LE.
pub const VIDEO_HEADER_LEN: usize = 4 + 8 + 1 + 1 + 8;

/// Шапка аудиопакета: phone u32 LE, pts u64 LE.
pub const AUDIO_HEADER_LEN: usize = 4 + 8;

/// Собирает видеопакет: шапка + JPEG.
pub fn encode_video(phone: u32, seq: u64, codec: u8, key: bool, pts: u64, jpeg: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(VIDEO_HEADER_LEN + jpeg.len());
    out.extend_from_slice(&phone.to_le_bytes());
    out.extend_from_slice(&seq.to_le_bytes());
    out.push(codec);
    out.push(u8::from(key));
    out.extend_from_slice(&pts.to_le_bytes());
    out.extend_from_slice(jpeg);
    out
}

/// Разобранный видеопакет: (phone, seq, codec, key, pts, jpeg).
pub type DecodedVideo<'a> = (u32, u64, u8, bool, u64, &'a [u8]);

/// Разбирает видеопакет. Возвращает (phone, seq, codec, key, pts, jpeg).
pub fn decode_video(buf: &[u8]) -> Option<DecodedVideo<'_>> {
    if buf.len() < VIDEO_HEADER_LEN {
        return None;
    }
    let phone = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let seq = u64::from_le_bytes(buf[4..12].try_into().ok()?);
    let codec = buf[12];
    let key = buf[13] != 0;
    let pts = u64::from_le_bytes(buf[14..22].try_into().ok()?);
    Some((phone, seq, codec, key, pts, &buf[VIDEO_HEADER_LEN..]))
}

/// Собирает аудиопакет: шапка + PCM.
pub fn encode_audio(phone: u32, pts: u64, pcm: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(AUDIO_HEADER_LEN + pcm.len());
    out.extend_from_slice(&phone.to_le_bytes());
    out.extend_from_slice(&pts.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

/// Разбирает аудиопакет. Возвращает (phone, pts, pcm).
pub fn decode_audio(buf: &[u8]) -> Option<(u32, u64, &[u8])> {
    if buf.len() < AUDIO_HEADER_LEN {
        return None;
    }
    let phone = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    let pts = u64::from_le_bytes(buf[4..12].try_into().ok()?);
    Some((phone, pts, &buf[AUDIO_HEADER_LEN..]))
}

/// Конверт потоковой трубы: длина тела (тип + нагрузка) u32 LE, затем тип и тело.
pub fn encode_envelope(kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + 1 + payload.len());
    out.extend_from_slice(&((1 + payload.len()) as u32).to_le_bytes());
    out.push(kind);
    out.extend_from_slice(payload);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_undeclared_command_fields() {
        for command in [
            r#"{"op":"List","typo":true}"#,
            r#"{"op":"Snapshot","phone":1,"typo":true}"#,
            r#"{"op":"Watch","phone":1,"region":{"x":0,"y":0,"width":1,"height":1,"typo":true}}"#,
        ] {
            assert!(serde_json::from_str::<ClientMsg>(command).is_err(), "{command}");
        }
    }

    #[test]
    fn json_commands_roundtrip() {
        let msgs = vec![
            ClientMsg::List {},
            ClientMsg::Health {},
            ClientMsg::Watch { phone: 7, fps: Some(5.0), on_change: true, audio: false, region: None },
            ClientMsg::TouchEx {
                phone: 7,
                cid: 0,
                phase: 0,
                x: 0.5,
                y: 0.5,
                width: None,
                height: Some(0.05),
                pressure: Some(0.9),
            },
            ClientMsg::Scroll { phone: 7, ticks: 2.5 },
            ClientMsg::Key { phone: 7, usage: 0xE1, down: true },
        ];
        for m in msgs {
            let s = serde_json::to_string(&m).unwrap();
            let back: ClientMsg = serde_json::from_str(&s).unwrap();
            assert_eq!(m, back);
        }
    }

    #[test]
    fn server_events_roundtrip() {
        let m = ServerMsg::Display {
            phone: 3,
            stream_w: 360,
            stream_h: 820,
            screen_w: 720,
            screen_h: 1640,
            dpi: 320,
            rotation: 1,
        };
        let s = serde_json::to_string(&m).unwrap();
        assert!(s.contains("\"ev\":\"Display\""));
        let back: ServerMsg = serde_json::from_str(&s).unwrap();
        assert_eq!(m, back);
    }

    #[test]
    fn binary_packets_roundtrip() {
        let v = encode_video(7, 42, 1, true, 1000, &[9, 8, 7]);
        let (phone, seq, codec, key, pts, jpeg) = decode_video(&v).unwrap();
        assert_eq!((phone, seq, codec, key, pts, jpeg), (7, 42, 1, true, 1000, &[9, 8, 7][..]));
        assert!(decode_video(&v[..10]).is_none());
        let a = encode_audio(7, 2000, &[1, 2]);
        let (phone, pts, pcm) = decode_audio(&a).unwrap();
        assert_eq!((phone, pts, pcm), (7, 2000, &[1, 2][..]));
        let e = encode_envelope(PKG_VIDEO, &v);
        assert_eq!(e.len(), 4 + 1 + v.len());
        assert_eq!(u32::from_le_bytes(e[0..4].try_into().unwrap()) as usize, 1 + v.len());
        assert_eq!(e[4], PKG_VIDEO);
    }
}
