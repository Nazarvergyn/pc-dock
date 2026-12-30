//! Команды над телефоном: сведения, состояние, приложения, журнал, питание, сеть, кнопки.
//!
//! Клиент называет действие («установи APK», «закрой приложение»), а как оно сделано, решает реализация
//! `DeviceBackend`. Реализация по умолчанию (`AdbDevice`) выполняет shell-команды через сервер ADB; телефон,
//! у которого ADB недоступен, получает понятную ошибку.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use base64::Engine;
use pcdock_adb::Adb;
use serde_json::{json, Value};

use crate::ui::Selector;

/// Что можно сделать с телефоном. Результат это JSON (форма у каждой операции описана в `protocol.md`).
#[derive(Clone, Debug, PartialEq)]
pub enum DeviceOp {
    Info,
    Stats,
    AppInfo {
        packages: Vec<String>,
    },
    ForceStop {
        package: String,
    },
    ClearAppData {
        package: String,
    },
    Uninstall {
        package: String,
        keep_data: bool,
    },
    Install {
        path: String,
        allow_downgrade: bool,
        sha256: Option<String>,
    },
    Logcat {
        lines: u32,
        package: Option<String>,
        level: Option<char>,
    },
    SetMobileData {
        on: bool,
    },
    SetMobileDataScoped { subscription: i32, on: bool },
    StayAwake {
        on: bool,
    },
    ScreenState,
    Button {
        name: String,
    },
    LaunchApp {
        package: String,
        activity: Option<String>,
    },
    /// `all`: все пакеты; иначе только те, у которых есть значок запуска.
    ListApps {
        all: bool,
    },
    /// Какое приложение сейчас на переднем плане.
    ForegroundApp,
    UiDump,
    UiFind {
        selector: Selector,
    },
    UiElements,
    UiAt {
        x: f64,
        y: f64,
    },
    UiFocused,
    /// Как `UiAt`, но берётся самый маленький элемент с текстом, подписью или id (для записи касаний).
    UiAtLabeled {
        x: f64,
        y: f64,
    },
    /// Ждать появления (`gone`: исчезновения) элемента, не дольше `timeout` секунд.
    WaitFor {
        selector: Selector,
        timeout: f64,
        gone: bool,
    },
    TypeText {
        text: String,
    },
    /// Есть ли выход в сеть и какой локальный адрес.
    NetworkInfo,
    MobileNetworkInfo { subscription: i32, url: Option<String> },
    SetAirplane {
        on: bool,
    },
    /// Системное окно (разрешение, установщик, сбой): есть ли оно и какие кнопки; `action`: `allow` или `deny` нажимает кнопку.
    SystemDialog {
        action: Option<String>,
    },
    /// Причины последних завершений приложения (`dumpsys activity exit-info`).
    ExitInfo {
        package: String,
    },
    /// Проверка приложений при установке по ADB (включена или нет).
    SetPackageVerifier {
        on: bool,
    },
    GetClipboard,
    SetClipboard {
        text: String,
    },
    /// Внешний адрес телефона; `url` свой адрес проверки (http/https, ответ — адрес в тексте).
    PublicIp {
        url: Option<String>,
    },
    /// Wi-Fi вкл/выкл; в ответе `previous`: было ли включено.
    SetWifi {
        on: bool,
    },
    SyncRunSettings,
    GetRunSetting { setting: String },
    RestoreRunSetting {
        setting: String,
        previous: Option<u8>,
        enabled: Option<bool>,
        scope: Option<String>,
    },
    /// Выдать компаньону права, которые выдаются по ADB (статистика использования, уведомления).
    CompanionPermissions,
    /// Перезапустить приложение-компаньон (остановка и запуск главного окна).
    CompanionRestart,
    /// Команда напрямую компаньону на телефоне (без ADB): `body` — JSON `{"op": …}` из PROTOCOL.md §9.
    CompanionCall {
        body: Value,
    },
    /// Пределы координат сенсора (`getevent -pl`): для записи касаний.
    InputRanges,
    /// Установить APK компаньона, выдать права и запустить.
    CompanionInstall {
        path: String,
        sha256: Option<String>,
    },
    // ВРЕМЕННО (pynelo): пространства телефона (пользователи Android) и файлы постов в галерее другого пользователя.
    /// Текущий пользователь, пользователь и пакет окна на экране, список пользователей.
    PhoneSpace,
    /// Файл `/sdcard/…` основного пользователя — в галерею пользователя `user` по тому же пути.
    MediaToUser {
        src: String,
        user: u32,
    },
    /// Убрать из галереи пользователя `user` файлы `paths` или всё в `DCIM/pynelo/` старше `older_than_days`.
    UserMediaDelete {
        user: u32,
        paths: Vec<String>,
        older_than_days: Option<u32>,
    },
    /// Переключить телефон на пользователя (`am switch-user`) и дождаться.
    SwitchUser {
        user: u32,
    },
    /// Открыть приложение в пользователе телефона (профиль: клон приложений, рабочий профиль).
    LaunchAppUser {
        package: String,
        user: u32,
    },
    /// ВРЕМЕННО (pynelo): выдать приложению `package` разрешения `perms` (`microphone`, `camera`) у пользователей `users`.
    AppPermGrant {
        package: String,
        users: Vec<u32>,
        perms: Vec<String>,
    },
    /// ВРЕМЕННО (pynelo): заблокировать (`pm suspend`) или разблокировать приложение соцсети у пользователя 0; `None` —
    /// только состояние.
    AppLock {
        package: String,
        locked: Option<bool>,
        /// Что показать в окне Android при попытке открыть заблокированное.
        message: Option<String>,
    },
}

/// Пакет приложения-компаньона на телефоне.
pub const COMPANION_PACKAGE: &str = "com.device.media";

impl DeviceOp {
    pub(crate) fn reads_tree(&self) -> bool {
        matches!(
            self,
            Self::UiDump
                | Self::UiFind { .. }
                | Self::UiElements
                | Self::UiAt { .. }
                | Self::UiAtLabeled { .. }
                | Self::UiFocused
                | Self::WaitFor { .. }
        )
    }

    /// Имя операции в ответе.
    pub fn name(&self) -> &'static str {
        match self {
            Self::Info => "DeviceInfo",
            Self::Stats => "DeviceStats",
            Self::AppInfo { .. } => "AppInfo",
            Self::ForceStop { .. } => "ForceStop",
            Self::ClearAppData { .. } => "ClearAppData",
            Self::Uninstall { .. } => "UninstallApp",
            Self::Install { .. } => "InstallApk",
            Self::Logcat { .. } => "Logcat",
            Self::SetMobileData { .. } => "SetMobileData",
            Self::SetMobileDataScoped { .. } => "SetMobileDataScoped",
            Self::StayAwake { .. } => "StayAwake",
            Self::ScreenState => "ScreenState",
            Self::Button { .. } => "Button",
            Self::LaunchApp { .. } => "LaunchApp",
            Self::ListApps { .. } => "ListApps",
            Self::ForegroundApp => "ForegroundApp",
            Self::UiDump => "UiDump",
            Self::UiFind { .. } => "UiFind",
            Self::UiElements => "UiElements",
            Self::UiAt { .. } => "UiAt",
            Self::UiFocused => "UiFocused",
            Self::UiAtLabeled { .. } => "UiAtLabeled",
            Self::WaitFor { .. } => "WaitFor",
            Self::TypeText { .. } => "TypeText",
            Self::NetworkInfo => "NetworkInfo",
            Self::MobileNetworkInfo { .. } => "MobileNetworkInfo",
            Self::SetAirplane { .. } => "SetAirplaneMode",
            Self::SystemDialog { .. } => "SystemDialog",
            Self::ExitInfo { .. } => "ExitInfo",
            Self::SetPackageVerifier { .. } => "SetPackageVerifier",
            Self::GetClipboard => "GetClipboard",
            Self::SetClipboard { .. } => "SetClipboard",
            Self::PublicIp { .. } => "PublicIp",
            Self::SetWifi { .. } => "SetWifi",
            Self::SyncRunSettings => "SyncRunSettings",
            Self::GetRunSetting { .. } => "GetRunSetting",
            Self::RestoreRunSetting { .. } => "RestoreRunSetting",
            Self::CompanionPermissions => "CompanionPermissions",
            Self::CompanionRestart => "CompanionRestart",
            Self::InputRanges => "InputRanges",
            Self::CompanionCall { .. } => "CompanionCall",
            Self::CompanionInstall { .. } => "CompanionInstall",
            Self::PhoneSpace => "PhoneSpace",
            Self::MediaToUser { .. } => "MediaToUser",
            Self::UserMediaDelete { .. } => "UserMediaDelete",
            Self::SwitchUser { .. } => "SwitchUser",
            Self::LaunchAppUser { .. } => "LaunchAppUser",
            Self::AppPermGrant { .. } => "AppPermGrant",
            Self::AppLock { .. } => "AppLock",
        }
    }
}

/// Исполнитель операций над телефоном.
pub trait DeviceBackend: Send + Sync {
    /// `serial` — серийник телефона; `roots` — папки, из которых можно ставить APK.
    fn run(&self, serial: &str, op: &DeviceOp, roots: &[String]) -> Result<Value, String>;

    fn run_with_screen(
        &self,
        serial: &str,
        op: &DeviceOp,
        roots: &[String],
        _screen: Option<(i32, i32)>,
    ) -> Result<Value, String> {
        self.run(serial, op, roots)
    }

    fn run_until(&self, serial: &str, op: &DeviceOp, roots: &[String], screen: Option<(i32, i32)>, _deadline: Option<Instant>) -> Result<Value, String> {
        self.run_with_screen(serial, op, roots, screen)
    }

    fn display_rotation(&self, _serial: &str) -> Option<u8> {
        None
    }

    fn element_at_touch(&self, _serial: &str, _x: f64, _y: f64, _time: f64, _rotation: u8, _screen: Option<(i32, i32)>) -> Option<Value> {
        None
    }

    /// Строки потока касаний (`getevent -lt`) до `stop` или обрыва; `on_line` вернула `false`: хватит.
    fn input_lines(
        &self,
        _serial: &str,
        _stop: &std::sync::atomic::AtomicBool,
        _on_line: &mut dyn FnMut(&str) -> bool,
    ) -> Result<(), String> {
        Err("запись касаний по этому пути не поддерживается".into())
    }

    /// ВРЕМЕННО (pynelo): можно ли сейчас выполнить команду по ADB этого серийника (`device`, а не `unauthorized`,
    /// `offline` или нет сервера ADB). Нет — USB-телефон получает команду через компаньона (`via_companion`).
    fn adb_ready(&self, _serial: &str) -> bool {
        true
    }
}

/// Исполнитель по ADB.
pub struct AdbDevice {
    adb: Adb,
    server_apk: Option<std::path::PathBuf>,
    screen_tree_retry: Mutex<HashMap<String, Instant>>,
    adb_ready_cache: Mutex<HashMap<String, (Instant, bool)>>,
}

impl AdbDevice {
    /// `adb_server`: адрес сервера ADB (`None`: локальный).
    pub fn new(adb_server: Option<String>) -> Self {
        Self {
            adb: adb_server.map(Adb::new).unwrap_or_else(Adb::local),
            server_apk: None,
            screen_tree_retry: Mutex::default(),
            adb_ready_cache: Mutex::default(),
        }
    }

    pub fn with_server_apk(mut self, apk: Option<std::path::PathBuf>) -> Self {
        self.server_apk = apk;
        self
    }
}

/// Имя пакета Android: буквы, цифры, `_` и `.`; без него в shell ничего не подставляем.
pub fn check_package(name: &str) -> Result<(), String> {
    let ok = !name.is_empty()
        && name.len() <= 255
        && name.contains('.')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        && !name.starts_with('.');
    if ok {
        Ok(())
    } else {
        Err(format!("плохое имя пакета: {name:?}"))
    }
}

/// Пакет попадает в блок-лист: точное имя или маска `*` в начале/конце (`com.bad.*`, `*.cloner`).
pub fn is_blocked(list: &[String], package: &str) -> bool {
    list.iter().any(|p| match (p.strip_prefix('*'), p.strip_suffix('*')) {
        (Some(suffix), _) if !suffix.contains('*') => package.ends_with(suffix),
        (_, Some(prefix)) if !prefix.contains('*') => package.starts_with(prefix),
        _ => p == package,
    })
}

/// Кнопка по имени → код клавиши Android.
pub fn button_keycode(name: &str) -> Option<&'static str> {
    Some(match name {
        "back" => "KEYCODE_BACK",
        "home" => "KEYCODE_HOME",
        "recents" => "KEYCODE_APP_SWITCH",
        "menu" => "KEYCODE_MENU",
        "power" => "KEYCODE_POWER",
        "wakeup" => "KEYCODE_WAKEUP",
        "sleep" => "KEYCODE_SLEEP",
        "volume_up" => "KEYCODE_VOLUME_UP",
        "volume_down" => "KEYCODE_VOLUME_DOWN",
        "volume_mute" => "KEYCODE_VOLUME_MUTE",
        "enter" => "KEYCODE_ENTER",
        "delete" => "KEYCODE_DEL",
        "tab" => "KEYCODE_TAB",
        _ => return None,
    })
}

/// Команда для компаньона на телефоне (работает без ADB): JSON `{"op": …}`. `None`: компаньон эту операцию не умеет.
pub fn companion_body(op: &DeviceOp) -> Option<Value> {
    Some(match op {
        DeviceOp::CompanionCall { body } => body.clone(),
        DeviceOp::Info => json!({"op": "Info"}),
        DeviceOp::LaunchApp { package, activity } => {
            json!({"op": "LaunchApp", "package": package, "activity": activity})
        }
        DeviceOp::ForceStop { package } => json!({"op": "ForceStop", "package": package}),
        DeviceOp::ListApps { all } => json!({"op": "ListApps", "all": all}),
        DeviceOp::AppInfo { packages } => json!({"op": "AppInfo", "packages": packages}),
        DeviceOp::ForegroundApp => json!({"op": "ForegroundApp"}),
        DeviceOp::GetClipboard => json!({"op": "GetClipboard"}),
        DeviceOp::SetClipboard { text } => json!({"op": "SetClipboard", "text": text}),
        DeviceOp::Button { name } => json!({"op": "Button", "name": name}),
        DeviceOp::ScreenState => json!({"op": "ScreenState"}),
        DeviceOp::NetworkInfo => json!({"op": "NetworkInfo"}),
        DeviceOp::PhoneSpace => json!({"op": "PhoneSpace"}),
        DeviceOp::MediaToUser { src, user } => json!({"op": "MediaToUser", "src": src, "user": user}),
        DeviceOp::UserMediaDelete { user, paths, older_than_days } => {
            json!({"op": "UserMediaDelete", "user": user, "paths": paths, "older_than_days": older_than_days})
        }
        DeviceOp::SwitchUser { user } => json!({"op": "SwitchUser", "user": user}),
        DeviceOp::LaunchAppUser { package, user } => {
            json!({"op": "LaunchAppUser", "package": package, "user": user})
        }
        _ => return None,
    })
}

/// ВРЕМЕННО (pynelo): идти ли через компаньона. Как у автора: буфер обмена и `CompanionCall` — всегда, без
/// серийника (AOA) — всегда. Добавка: телефон по USB, компаньон команду умеет, а ADB этого серийника сейчас нет
/// (отладка не разрешена, `offline`, нет сервера ADB) — тоже компаньон, а не ошибка ADB. `adb_ready` спрашивается
/// только в этом случае.
pub fn route_via_companion(forced: bool, serial_known: bool, usb: bool, has_body: bool, adb_ready: impl FnOnce() -> bool) -> bool {
    forced || !serial_known || (usb && has_body && !adb_ready())
}

// ---------- ВРЕМЕННО (pynelo): пространства телефона и галерея другого пользователя ----------
//
// Перенесено из моста pynelo (app/src-tauri/src/dock/bridge/files.rs, docs/pcdock-requests/second-space-media.md):
// те же команды, разбор и ответы. «Второе пространство» — другой пользователь Android: FilePut кладёт файлы
// основному пользователю (`/sdcard` оболочки ADB — всегда пользователь 0), Instagram в пространстве 10 их не видит.
// Хранилище другого пользователя оболочке недоступно (`/storage/emulated/10`: Permission denied, Redmi 15.12.2026),
// а галерея — доступна: `content insert --user N` создаёт запись (файл MediaStore выбирает сам:
// `/storage/emulated/N/<relative_path>/<имя>`), `content write --user N` пишет в неё байты, после записи галерея
// сама сканирует файл (длительность видео есть).

/// Сколько ждать запись файла в галерею другого пользователя (видео поста — до сотен МБ).
const SPACE_WRITE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Уборка галереи пользователя.
const SPACE_CLEAN_TIMEOUT: Duration = Duration::from_secs(180);
/// Сколько ждать длительность видео в галерее после записи (Redmi 10.12.2026: ~3 с).
const SPACE_MEDIA_WAIT: Duration = Duration::from_secs(10);
/// Сколько ждать переключения телефона на другого пользователя (экран блокировки, загрузка пространства).
const SPACE_SWITCH_WAIT: Duration = Duration::from_secs(30);
/// Сколько ждать очередь PackageManager перед тем, как отдать разблокированное приложение.
const LOCK_SETTLE: Duration = Duration::from_secs(120);
const SETTLE_CMD: &str = "pm trim-caches 1 2>&1";
const SPACE_POLL: Duration = Duration::from_millis(500);

fn safe_path_chars(p: &str) -> bool {
    p.len() <= 512
        && !p.split('/').any(|s| s == "..")
        && p.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
}

/// Путь на телефоне: только `/sdcard/…`, без `..`, кавычек и пробелов (уходит в shell).
pub fn check_sdcard_path(p: &str) -> Result<(), String> {
    if p.starts_with("/sdcard/") && safe_path_chars(p) {
        Ok(())
    } else {
        Err(format!("недопустимый путь на телефоне: {p:?}"))
    }
}

/// Путь в хранилище пользователя `user`: `/storage/emulated/<user>/…` с теми же ограничениями.
pub fn check_user_path(p: &str, user: u32) -> Result<(), String> {
    if p.starts_with(&format!("/storage/emulated/{user}/")) && safe_path_chars(p) {
        Ok(())
    } else {
        Err(format!("недопустимый путь на телефоне: {p:?}"))
    }
}

/// Какие разрешения чужого приложения выдаёт `AppPermGrant`. Список закрытый: геолокации, контактов, SMS тут нет и быть
/// не должно.
pub fn android_permission(name: &str) -> Option<&'static str> {
    match name {
        "microphone" => Some("android.permission.RECORD_AUDIO"),
        "camera" => Some("android.permission.CAMERA"),
        // Старый доступ к файлам: клоны Instagram собраны под Android 8 (targetSdk 27) и READ_MEDIA_* не пользуются
        "storage" => Some("android.permission.READ_EXTERNAL_STORAGE"),
        _ => None,
    }
}

/// Ответ `pm grant`: Ok(true) — выдано, Ok(false) — приложение это разрешение не запрашивает (не ошибка), Err — причина.
pub fn grant_reply(out: &str) -> Result<bool, String> {
    let low = out.to_lowercase();
    if low.contains("has not requested permission") || low.contains("unknown permission") {
        return Ok(false);
    }
    if failed_text(out) || low.contains("not found") || low.contains("not allowed") {
        return Err(main_line(out).to_string());
    }
    Ok(true)
}

/// Приложения, которые разрешено блокировать: соцсети и клоны Instagram из App Cloner (`com.instagram.andro<буквы>`).
/// Список закрытый: системное приложение, оболочку или VPN эта команда не тронет.
pub fn lockable(package: &str) -> bool {
    const APPS: &[&str] = &[
        "com.zhiliaoapp.musically",
        "com.ss.android.ugc.trill",
        "com.instagram.android",
        "com.instagram.barcelona",
        "com.facebook.katana",
        "com.facebook.lite",
        "com.twitter.android",
        "com.google.android.youtube",
    ];
    // App Cloner меняет последние буквы пакета: com.instagram.androie, com.zhiliaoapp.musicalla
    const CLONES: &[(&str, usize)] = &[("com.instagram.andro", 2), ("com.zhiliaoapp.musical", 2), ("com.ss.android.ugc.tri", 2)];
    APPS.contains(&package)
        || CLONES.iter().any(|(head, n)| {
            package.strip_prefix(head).is_some_and(|t| t.len() == *n && t.bytes().all(|b| b.is_ascii_lowercase()))
        })
}

/// Итог `settle_packages`: вышло время — телефон занят, приложение отдавать рано. Что ответила команда, не важно: очередь пройдена.
fn settled(out: Result<&str, &str>, took: Duration) -> Result<(), String> {
    match out {
        Err(_) if took + Duration::from_secs(1) >= LOCK_SETTLE => Err("timeout: телефон занят установкой или обновлением приложений".into()),
        Err(e) => Err(e.into()),
        Ok(_) => Ok(()),
    }
}

/// Состояние пользователя 0 из `dumpsys package <пакет>`: `Some(true)` — приостановлен, `None` — не установлен.
/// Строки с `suspended=` нет — `Err`: угадывать нельзя.
pub fn suspended_of(dump: &str, package: &str) -> Result<Option<bool>, String> {
    let head = format!("Package [{package}]");
    let Some(at) = dump.find(&head) else {
        return if dump.contains("Unable to find package") || dump.contains("Packages:") || dump.trim().is_empty() {
            Ok(None)
        } else {
            Err(format!("dumpsys package: {}", main_line(dump)))
        };
    };
    let rest = &dump[at + head.len()..];
    let own = &rest[..rest.find("Package [").unwrap_or(rest.len())];
    let user = own.lines().map(str::trim).find(|l| l.starts_with("User 0:")).ok_or("dumpsys package: нет строки «User 0»")?;
    let word = |k: &str| user.split_whitespace().find_map(|w| w.strip_prefix(k)).and_then(|v| v.parse::<bool>().ok());
    match (word("installed="), word("suspended=")) {
        (Some(false), _) => Ok(None),
        (_, Some(s)) => Ok(Some(s)),
        _ => Err("dumpsys package: нет «suspended=»".into()),
    }
}

/// Проверка аргументов команд пространств до телефона. Пользователь Android: 0…10 000 (обычные — 0, 10, 11…;
/// клоны прошивок — 95, 150, 999); галерея другого пользователя — не 0.
pub fn check_space_op(op: &DeviceOp) -> Result<(), String> {
    let other = |user: u32| if (1..=10_000).contains(&user) { Ok(()) } else { Err("user — 1…10000".to_string()) };
    let any = |user: u32| if user <= 10_000 { Ok(()) } else { Err("user — 0…10000".to_string()) };
    match op {
        DeviceOp::MediaToUser { src, user } => {
            other(*user)?;
            check_sdcard_path(src)?;
            media_kind(src).map(|_| ()).ok_or_else(|| format!("не фото и не видео в /sdcard: {src:?}"))
        }
        DeviceOp::UserMediaDelete { user, paths, older_than_days } => {
            other(*user)?;
            if paths.is_empty() && older_than_days.is_none() {
                return Err("paths | older_than_days".into());
            }
            if paths.len() > 256 {
                return Err("paths — до 256".into());
            }
            if older_than_days.is_some_and(|d| !(1..=3650).contains(&d)) {
                return Err("older_than_days — 1…3650".into());
            }
            paths.iter().try_for_each(|p| check_user_path(p, *user))
        }
        DeviceOp::SwitchUser { user } => any(*user),
        DeviceOp::LaunchAppUser { package, user } => {
            any(*user)?;
            check_package(package)
        }
        DeviceOp::AppPermGrant { package, users, perms } => {
            check_package(package)?;
            if users.is_empty() || users.len() > 32 || perms.is_empty() {
                return Err("users (1…32), perms".into());
            }
            users.iter().try_for_each(|u| any(*u))?;
            perms.iter().try_for_each(|p| {
                android_permission(p).map(|_| ()).ok_or_else(|| format!("perms — microphone | camera | storage, не {p:?}"))
            })
        }
        DeviceOp::AppLock { package, message, .. } => {
            check_package(package)?;
            message.as_deref().map_or(Ok(()), check_lock_message)?;
            if lockable(package) { Ok(()) } else { Err(format!("{package}: блокируются только приложения соцсетей")) }
        }
        _ => Ok(()),
    }
}

/// Текст окна блокировки идёт в shell в одинарных кавычках, а Android подставляет в него имя приложения вместо `%`.
fn check_lock_message(m: &str) -> Result<(), String> {
    let bad = m.trim().is_empty() || m.chars().count() > 400 || m.chars().any(|c| c == '\'' || c == '%' || c.is_control());
    if bad { Err("message — 1–400 знаков, одной строкой, без ' и %".into()) } else { Ok(()) }
}

/// `am get-current-user` + первая строка `…ResumedActivity…` из `dumpsys activity activities` → (текущий пользователь,
/// пользователь и пакет окна на экране). Строка окна: `mResumedActivity: ActivityRecord{129a24f u0 com.miui.home/.Launcher t2}`
/// (Android 11), `ResumedActivity: ActivityRecord{21581044 u10 com.instagram.android/… t8}` (Android 16).
pub fn parse_phone_space(out: &str) -> (Option<u64>, Option<u64>, Option<String>) {
    let current = out
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|l| l.parse().ok());
    let fg = out.lines().filter(|l| l.contains("ResumedActivity") && l.contains("ActivityRecord{")).find_map(|l| {
        let rec = l.split("ActivityRecord{").nth(1)?;
        let mut it = rec.split_whitespace();
        let _hash = it.next()?;
        let user = it.next()?.strip_prefix('u')?.parse::<u64>().ok()?;
        let pkg = it.next()?.split('/').next()?.to_string();
        Some((user, pkg))
    });
    (current, fg.as_ref().map(|x| x.0), fg.map(|x| x.1))
}

/// `pm list users` → `[{id, full, running}]`: `UserInfo{10:Second space:400} running` → полный ли (флаг FULL 0x400),
/// запущен ли. Профили (клон приложений, рабочий профиль) — не полные: их приложения открываются поверх текущего
/// пользователя (`am start --user N`), в полного — только переключением телефона.
pub fn parse_users(out: &str) -> Vec<Value> {
    out.lines()
        .filter_map(|l| {
            let rest = l.split("UserInfo{").nth(1)?;
            let (inner, tail) = rest.split_once('}')?;
            let id = inner.split(':').next()?.trim().parse::<u64>().ok()?;
            let flags = inner.rsplit(':').next().and_then(|f| u64::from_str_radix(f.trim(), 16).ok()).unwrap_or(0);
            Some(json!({ "id": id, "full": flags & 0x400 != 0, "running": tail.contains("running") }))
        })
        .collect()
}

/// Строка `cmd package resolve-activity --brief` → компонент (`пакет/активность`), последняя строка с `/`.
pub fn parse_component(out: &str) -> Option<String> {
    out.lines().map(str::trim).rfind(|l| l.contains('/') && !l.contains(' ')).map(String::from)
}

/// Таблица галереи и тип файла по расширению (`None` — не фото и не видео).
pub fn media_kind(p: &str) -> Option<(&'static str, &'static str)> {
    let ext = p.rsplit_once('.').map(|x| x.1.to_ascii_lowercase()).unwrap_or_default();
    Some(match ext.as_str() {
        "mp4" => ("video", "video/mp4"),
        "mov" => ("video", "video/quicktime"),
        "m4v" => ("video", "video/x-m4v"),
        "3gp" => ("video", "video/3gpp"),
        "webm" => ("video", "video/webm"),
        "mkv" => ("video", "video/x-matroska"),
        "jpg" | "jpeg" => ("images", "image/jpeg"),
        "png" => ("images", "image/png"),
        "webp" => ("images", "image/webp"),
        "heic" => ("images", "image/heic"),
        "gif" => ("images", "image/gif"),
        _ => return None,
    })
}

/// `/sdcard/…` → `/storage/emulated/0/…`: так путь лежит в `_data` галереи.
pub fn storage_path(p: &str) -> String {
    match p.strip_prefix("/sdcard") {
        Some(rest) => format!("/storage/emulated/0{rest}"),
        None => p.to_string(),
    }
}

/// Команды переноса `/sdcard/<rel>` в галерею пользователя `user`: (путь там, убрать прежнюю запись, создать запись,
/// узнать её id и размер). Пути проверены `check_sdcard_path` — без кавычек и пробелов.
pub fn to_user_cmds(src: &str, user: u32) -> Option<(String, String, String, String)> {
    let rel = src.strip_prefix("/sdcard/")?;
    let (dir, name) = rel.rsplit_once('/')?;
    let (table, mime) = media_kind(name)?;
    let dest = format!("/storage/emulated/{user}/{rel}");
    let del = format!("content delete --user {user} --uri content://media/external/file --where \"_data='{dest}'\"");
    let ins = format!(
        "content insert --user {user} --uri content://media/external/{table}/media --bind _display_name:s:{name} --bind relative_path:s:{dir}/ --bind mime_type:s:{mime}"
    );
    let id = format!(
        "content query --user {user} --uri content://media/external/{table}/media --projection _id:_size --where \"_data='{dest}'\""
    );
    Some((dest, del, ins, id))
}

/// `_id=…` и `_size=…` из первой строки `content query`.
pub fn parse_id_size(out: &str) -> (Option<u64>, Option<u64>) {
    let row = out.lines().find(|l| l.trim_start().starts_with("Row:")).unwrap_or("");
    let num = |k: &str| {
        row.split(k)
            .nth(1)
            .and_then(|v| v.split(|c: char| c == ',' || c.is_whitespace()).next())
            .and_then(|v| v.parse::<u64>().ok())
    };
    (num("_id="), num("_size="))
}

/// Ответ `content query … --projection _data:duration` → длительность, мс; `duration=NULL`, 0, «No result found.» — `None`.
pub fn parse_duration(out: &str) -> Option<u64> {
    out.lines()
        .filter(|l| l.trim_start().starts_with("Row:"))
        .filter_map(|l| {
            let v = l.split("duration=").nth(1)?;
            v.split(|c: char| c == ',' || c.is_whitespace()).next()?.parse::<u64>().ok()
        })
        .find(|d| *d > 0)
}

/// Уборка папки постов в галерее пользователя: файлы, добавленные раньше `before` (UTC, с).
pub fn clean_user_cmd(user: u32, before: i64) -> String {
    format!(
        "content delete --user {user} --uri content://media/external/file --where \"relative_path LIKE 'DCIM/pynelo/%' AND date_added < {before}\""
    )
}

/// Главная строка ошибки команды Android: с `Error`/`Exception`, иначе первая непустая.
fn main_line(text: &str) -> &str {
    let mut lines = text.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.clone().next().unwrap_or("");
    lines.find(|l| l.contains("Error") || l.contains("Exception")).unwrap_or(first)
}

fn failed_text(text: &str) -> bool {
    text.contains("Error") || text.contains("Exception")
}

// ---------- разбор вывода команд (без телефона, проверяется тестами) ----------

/// Вывод `getprop`: строки `[ключ]: [значение]`.
pub fn parse_getprop(out: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for line in out.lines() {
        let Some((k, v)) = line.split_once("]: [") else { continue };
        let Some(k) = k.strip_prefix('[') else { continue };
        let Some(v) = v.strip_suffix(']') else { continue };
        map.insert(k.to_string(), v.to_string());
    }
    map
}

/// `wm size` / `wm density`: `Physical size: 720x1600`, `Override size: …`; побеждает `Override`.
pub fn parse_wm(out: &str, key: &str) -> Option<String> {
    let mut physical = None;
    let mut over = None;
    for line in out.lines() {
        if let Some(v) = line.trim().strip_prefix(&format!("Physical {key}:")) {
            physical = Some(v.trim().to_string());
        } else if let Some(v) = line.trim().strip_prefix(&format!("Override {key}:")) {
            over = Some(v.trim().to_string());
        }
    }
    over.or(physical)
}

/// Сведения о телефоне из `getprop`, `wm size`, `wm density`.
pub fn device_info(props: &str, size: &str, density: &str) -> Value {
    let p = parse_getprop(props);
    let get = |k: &str| p.get(k).cloned().unwrap_or_default();
    let (mut w, mut h) = (Value::Null, Value::Null);
    if let Some(s) = parse_wm(size, "size") {
        if let Some((a, b)) = s.split_once('x') {
            if let (Ok(a), Ok(b)) = (a.trim().parse::<u32>(), b.trim().parse::<u32>()) {
                (w, h) = (json!(a), json!(b));
            }
        }
    }
    let dpi = parse_wm(density, "density").and_then(|s| s.trim().parse::<u32>().ok());
    let abis: Vec<&str> =
        get_str(&p, "ro.product.cpu.abilist").split(',').filter(|s| !s.is_empty()).collect();
    json!({
        "manufacturer": get("ro.product.manufacturer"),
        "brand": get("ro.product.brand"),
        "model": get("ro.product.model"),
        "device": get("ro.product.device"),
        "android": get("ro.build.version.release"),
        "sdk": get("ro.build.version.sdk").parse::<u32>().ok(),
        "abis": abis,
        "serial": get("ro.serialno"),
        "build": get("ro.build.display.id"),
        "screen_w": w,
        "screen_h": h,
        "dpi": dpi,
    })
}

fn get_str<'a>(p: &'a std::collections::HashMap<String, String>, k: &str) -> &'a str {
    p.get(k).map(String::as_str).unwrap_or("")
}

/// `dumpsys battery`.
pub fn parse_battery(out: &str) -> Value {
    let field = |name: &str| -> Option<String> {
        out.lines().find_map(|l| l.trim().strip_prefix(&format!("{name}:")).map(|v| v.trim().to_string()))
    };
    let num = |name: &str| field(name).and_then(|v| v.parse::<i64>().ok());
    let flag = |name: &str| field(name).map(|v| v == "true");
    let powered = flag("AC powered").unwrap_or(false)
        || flag("USB powered").unwrap_or(false)
        || flag("Wireless powered").unwrap_or(false);
    json!({
        "level": num("level"),
        // `temperature` в десятых долях градуса
        "temperature_c": num("temperature").map(|t| t as f64 / 10.0),
        "charging": powered,
        "status": num("status"),
    })
}

/// `/proc/meminfo` → килобайты.
pub fn parse_meminfo(out: &str) -> (Option<u64>, Option<u64>) {
    let kb = |name: &str| {
        out.lines().find_map(|l| {
            l.strip_prefix(name)
                .and_then(|r| r.trim_start_matches(':').split_whitespace().next())
                .and_then(|n| n.parse::<u64>().ok())
        })
    };
    (kb("MemTotal"), kb("MemAvailable"))
}

/// Загрузка процессора в процентах по двум снимкам `/proc/stat` (первая строка `cpu …`).
pub fn cpu_percent(a: &str, b: &str) -> Option<f64> {
    fn times(s: &str) -> Option<(u64, u64)> {
        let line = s.lines().find(|l| l.starts_with("cpu "))?;
        let n: Vec<u64> = line.split_whitespace().skip(1).filter_map(|x| x.parse().ok()).collect();
        if n.len() < 4 {
            return None;
        }
        let idle = n[3] + n.get(4).copied().unwrap_or(0);
        Some((n.iter().sum(), idle))
    }
    let (t1, i1) = times(a)?;
    let (t2, i2) = times(b)?;
    let total = t2.checked_sub(t1)?;
    if total == 0 {
        return None;
    }
    let idle = i2.saturating_sub(i1);
    Some(((total - idle.min(total)) as f64 / total as f64 * 1000.0).round() / 10.0)
}

/// `dumpsys package <имя>` → установлено ли, версия, включено ли.
pub fn parse_package(name: &str, out: &str) -> Value {
    parse_user_package(name, out, Some(0))
}

fn parse_user_package(name: &str, out: &str, user: Option<u32>) -> Value {
    if !out.contains(&format!("Package [{name}]")) {
        return json!({"package": name, "installed": false});
    }
    let field = |key: &str| -> Option<String> {
        out.lines()
            .find_map(|l| l.split_whitespace().find_map(|w| w.strip_prefix(key).map(|v| v.to_string())))
    };
    let version_code = field("versionCode=").and_then(|v| v.parse::<u64>().ok());
    // `enabled=` у пользователя: 0 по умолчанию, 1 включено; 2, 3, 4 выключено.
    let state = user.and_then(|id| {
        let label = format!("User {id}:");
        out.lines().find_map(|line| line.trim_start().strip_prefix(&label))
    });
    let property = |key: &str| state.and_then(|line| line.split_whitespace().find_map(|w| w.strip_prefix(key)));
    let enabled = match property("enabled=") {
        Some("0" | "1") => Some(true),
        Some("2" | "3" | "4") => Some(false),
        _ => None,
    };
    json!({
        "package": name,
        "installed": property("installed=") != Some("false"),
        "version_code": version_code,
        "version_name": field("versionName="),
        "enabled": enabled,
        "first_install": line_value(out, "firstInstallTime="),
        "last_update": line_value(out, "lastUpdateTime="),
        "signatures": parse_signatures(out),
    })
}

/// Подпись пакета: `signatures=PackageSignatures{… version:3, signatures:[abcd1234], past signatures:[]}`.
pub fn parse_signatures(out: &str) -> Vec<String> {
    let Some(line) = out.lines().find(|l| l.contains("signatures:[")) else { return Vec::new() };
    let inner = line.split("signatures:[").nth(1).and_then(|s| s.split(']').next()).unwrap_or("");
    inner.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

/// Адрес проверки IP: http или https, только безопасные для shell символы.
pub fn check_url(u: &str) -> Result<String, String> {
    let ok = (u.starts_with("http://") || u.starts_with("https://"))
        && u.len() <= 300
        && u.chars().all(|c| c.is_ascii_alphanumeric() || ":/._?=&%-~+".contains(c));
    if ok {
        Ok(u.to_string())
    } else {
        Err(format!("check_url: нужен http(s)-адрес без пробелов и кавычек, не {u:?}"))
    }
}

/// Пакеты, чьи окна считаются системными диалогами.
const DIALOG_PACKAGES: &[&str] = &[
    "android",
    "com.android.permissioncontroller",
    "com.google.android.permissioncontroller",
    "com.android.packageinstaller",
    "com.google.android.packageinstaller",
    "com.miui.securitycenter",
    "com.miui.packageinstaller",
    "com.coloros.safecenter",
    "com.oplus.securitypermission",
];

const ALLOW_TEXTS: &[&str] = &[
    "allow",
    "while using the app",
    "only this time",
    "ok",
    "install",
    "разрешить",
    "при использовании приложения",
    "только в этот раз",
    "ок",
    "установить",
];
const DENY_TEXTS: &[&str] = &["deny", "don't allow", "cancel", "запретить", "не разрешать", "отмена"];

/// Системный диалог на экране: `present`, пакет, кнопки и (для `action`) выбранная кнопка.
pub fn system_dialog(tree: &crate::ui::UiTree, action: Option<&str>) -> Result<Value, String> {
    let nodes: Vec<_> = tree
        .nodes
        .iter()
        .filter(|n| n.visible(tree) && DIALOG_PACKAGES.contains(&n.package.as_str()))
        .collect();
    if nodes.is_empty() {
        return Ok(json!({ "present": false, "buttons": [] }));
    }
    let buttons: Vec<_> = nodes.iter().filter(|n| n.clickable && !n.text.is_empty()).collect();
    let words = match action {
        None => None,
        Some("allow") => Some(ALLOW_TEXTS),
        Some("deny") => Some(DENY_TEXTS),
        Some(a) => return Err(format!("action: allow или deny, не {a:?}")),
    };
    let pressed = words.and_then(|w| buttons.iter().find(|b| w.contains(&b.text.to_lowercase().as_str())));
    Ok(json!({
        "present": true,
        "package": nodes[0].package,
        "texts": nodes.iter().filter(|n| !n.text.is_empty() && !n.clickable).map(|n| n.text.clone()).collect::<Vec<_>>(),
        "buttons": buttons.iter().map(|n| n.to_json(tree)).collect::<Vec<_>>(),
        "target": pressed.map(|n| n.to_json(tree)),
    }))
}

/// Строка похожа на IPv4 или IPv6.
pub fn parse_ip(out: &str) -> Option<String> {
    let s = out.trim();
    s.parse::<std::net::IpAddr>().ok().map(|_| s.to_string())
}

// ВРЕМЕННО (pynelo): PublicIp по ADB на телефонах без curl и wget (Redmi Android 11: `curl: not found`,
// `toybox: Unknown command wget`; OPPO Android 15 — «внешний адрес не получен», публикация стояла). `toybox nc`
// есть везде: запрос HTTP/1.0 пишем сами. Только http:// — TLS через nc не сделать.

/// `http://хост[:порт][/путь]` (уже прошёл `check_url`) → (хост, порт, путь); https и прочее — `None`.
pub fn http_parts(url: &str) -> Option<(String, u16, String)> {
    let rest = url.strip_prefix("http://")?;
    let split = rest.find(['/', '?']).unwrap_or(rest.len());
    let (authority, path) = rest.split_at(split);
    let (host, port) = match authority.split_once(':') {
        Some((host, port)) => (host, port.parse::<u16>().ok().filter(|p| *p > 0)?),
        None => (authority, 80),
    };
    let host_ok = !host.is_empty()
        && host.len() <= 253
        && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        && !host.starts_with(['-', '.']);
    let path_ok = path.chars().all(|c| c.is_ascii_alphanumeric() || "/._?=&%-~+".contains(c));
    if !host_ok || !path_ok {
        return None;
    }
    let path = if path.is_empty() {
        "/".to_string()
    } else if path.starts_with('?') {
        format!("/{path}")
    } else {
        path.to_string()
    };
    Some((host.to_string(), port, path))
}

/// Запрос HTTP/1.0 через `toybox nc`. Вход nc держим открытым (`sleep 3`), иначе nc выходит до ответа (Redmi
/// 15.12.2026). Хост и путь — из `http_parts` (без кавычек и пробелов); `%` в пути удваивается для printf.
pub fn nc_http_command(url: &str) -> Option<String> {
    let (host, port, path) = http_parts(url)?;
    let path = path.replace('%', "%%");
    let host_header = if port == 80 { host.clone() } else { format!("{host}:{port}") };
    Some(format!(
        "(printf 'GET {path} HTTP/1.0\\r\\nHost: {host_header}\\r\\nConnection: close\\r\\n\\r\\n'; sleep 3) | toybox nc -w 5 {host} {port}"
    ))
}

/// Куда идёт запрос через nc: сам адрес, если он http://; https через nc не сделать — тогда эхо адреса по http
/// (`http://api.ipify.org/`, только адрес текстом, без секретов).
pub const NC_FALLBACK_URL: &str = "http://api.ipify.org/";

const VIA_MARK: &str = "pcdock-via:";

/// Команда PublicIp по ADB: curl → toybox wget → nc (HTTP/1.0). Удачная попытка дописывает строку
/// `pcdock-via:curl|wget|nc` — по ней ответ говорит, чем получен адрес. `url` прошёл `check_url`.
pub fn public_ip_command(url: &str) -> String {
    let nc = nc_http_command(url)
        .or_else(|| nc_http_command(NC_FALLBACK_URL))
        .expect("NC_FALLBACK_URL — http://");
    format!(
        "{{ curl -s -m 5 '{url}' && echo && echo {VIA_MARK}curl; }} || \
         {{ toybox wget -q -T 5 -O - '{url}' && echo && echo {VIA_MARK}wget; }} || \
         {{ {nc}; echo; echo {VIA_MARK}nc; }}"
    )
}

/// Вывод PublicIp → (вывод без строки-метки, чем получен: `curl`, `wget`, `nc` или `None`).
pub fn split_via(out: &str) -> (String, Option<String>) {
    let via = out.lines().rev().find_map(|l| l.trim().strip_prefix(VIA_MARK)).map(str::to_string);
    let rest = out.lines().filter(|l| !l.trim().starts_with(VIA_MARK)).collect::<Vec<_>>().join("\n");
    (rest, via)
}

/// Адрес из вывода PublicIp: весь вывод — адрес (curl, wget), иначе тело ответа HTTP после пустой строки (nc) или
/// строки вывода с конца; строка — адрес текстом или JSON `{"ip": "…"}`. Ошибки оболочки (`curl: not found`) и
/// заголовки адресом не считаются.
pub fn parse_ip_reply(out: &str) -> Option<String> {
    if let Some(ip) = parse_ip(out) {
        return Some(ip);
    }
    let body = out
        .find("HTTP/1.")
        .map(|start| &out[start..])
        .and_then(|reply| {
            reply.find("\r\n\r\n").map(|end| &reply[end + 4..]).or_else(|| reply.find("\n\n").map(|end| &reply[end + 2..]))
        })
        .unwrap_or(out);
    body.lines().rev().map(str::trim).find_map(|line| {
        parse_ip(line).or_else(|| {
            let v: Value = serde_json::from_str(line).ok()?;
            parse_ip(v["ip"].as_str()?)
        })
    })
}

/// Строка состояния ответа HTTP (`HTTP/1.1 301 Moved Permanently`), если она есть в выводе.
pub fn http_status(out: &str) -> Option<&str> {
    out.lines().map(str::trim).find(|l| l.starts_with("HTTP/1."))
}

fn line_value(out: &str, key: &str) -> Option<String> {
    out.lines().find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string()))
}

fn optional_setting(value: &str) -> Result<Option<u8>, String> {
    match value.trim() {
        "null" | "" => Ok(None),
        value => value.parse().map(Some).map_err(|_| format!("неизвестное значение настройки: {value:?}")),
    }
}

fn write_setting(key: &str, previous: Option<u8>) -> String {
    match previous {
        Some(value) => format!("settings put global {key} {value}"),
        None => format!("settings delete global {key}"),
    }
}

/// Итог `pm install` / `pm uninstall`: `Success` или `Failure [ПРИЧИНА]`.
pub fn pm_result(out: &str) -> Result<(), String> {
    let text = out.trim();
    if text.lines().any(|l| l.trim() == "Success") {
        Ok(())
    } else {
        Err(text.lines().last().unwrap_or("нет ответа от pm").trim().to_string())
    }
}

/// Состояние экрана по `dumpsys power` и `dumpsys window`.
pub fn parse_screen_state(power: &str, window: &str) -> Value {
    let wake = power.lines().find_map(|l| l.trim().strip_prefix("mWakefulness=")).map(str::trim);
    let locked = window.lines().any(|l| {
        let l = l.trim();
        [
            "isKeyguardShowing=true",
            "mKeyguardShowing=true",
            "mShowingLockscreen=true",
            "mDreamingLockscreen=true",
        ]
        .iter()
        .any(|k| l.contains(k))
    });
    json!({
        "wakefulness": wake,
        "on": wake.map(|w| w == "Awake"),
        "locked": locked,
    })
}

/// Текст для `input text`: пробел это `%s`, остальное экранируется для shell. Только ASCII.
pub fn input_text_arg(text: &str) -> Result<String, String> {
    if !text.is_ascii() || text.chars().any(|c| c.is_control()) {
        return Err("TypeText по ADB: только печатный ASCII (для остального нужен компаньон)".into());
    }
    let mut out = String::from("'");
    for c in text.chars() {
        match c {
            ' ' => out.push_str("%s"),
            '\'' => out.push_str("'\\''"),
            c => out.push(c),
        }
    }
    out.push('\'');
    Ok(out)
}

fn input_text_command(text: &str) -> Result<String, String> {
    // Android заменяет %s пробелом в пределах одного аргумента. Литеральную пару делим между вызовами.
    let mut commands = Vec::new();
    let mut start = 0;
    for (percent, _) in text.match_indices("%s") {
        commands.push(format!("input text {}", input_text_arg(&text[start..percent + 1])?));
        start = percent + 1;
    }
    commands.push(format!("input text {}", input_text_arg(&text[start..])?));
    Ok(commands.join(" && "))
}

fn start_activity_command(package: &str, activity: &str) -> Result<String, String> {
    check_package(package)?;
    if activity.is_empty() || !activity.chars().all(|c| c.is_ascii_alphanumeric() || "._$".contains(c)) {
        return Err(format!("плохое имя активности: {activity:?}"));
    }
    Ok(format!("am start -n '{package}/{activity}'"))
}

/// Пакеты из `pm list packages`: строки `package:имя`.
pub fn parse_package_list(out: &str) -> Vec<String> {
    let mut v: Vec<String> =
        out.lines().filter_map(|l| l.trim().strip_prefix("package:")).map(|p| p.trim().to_string()).collect();
    v.sort();
    v.dedup();
    v
}

/// Пакеты со значком запуска из `cmd package query-activities`: строки `packageName=имя`.
pub fn parse_launchable(out: &str) -> Vec<String> {
    let mut v: Vec<String> = out
        .lines()
        .filter_map(|l| l.trim().strip_prefix("packageName="))
        .map(|p| p.trim().to_string())
        .collect();
    v.sort();
    v.dedup();
    v
}

/// Окно в фокусе из `dumpsys window`: `mCurrentFocus=Window{… u0 пакет/Активность}`.
pub fn parse_foreground(out: &str) -> Value {
    // Окно в фокусе без `пакет/активность` (шторка `NotificationShade`, экран блокировки) не годится:
    // тогда берём приложение, которое система считает сфокусированным.
    let component = |key: &str| -> Option<String> {
        out.lines()
            .filter(|l| l.contains(key))
            .find_map(|l| l.split_whitespace().map(|w| w.trim_end_matches('}')).find(|w| w.contains('/')))
            .map(str::to_string)
    };
    match component("mCurrentFocus=").or_else(|| component("mFocusedApp=")) {
        Some(c) => {
            let (pkg, act) = c.split_once('/').unwrap_or((&c, ""));
            json!({"package": pkg, "activity": act})
        }
        None => json!({"package": null, "activity": null}),
    }
}

/// `ip route get 1.1.1.1`: `… dev rmnet0 src 10.1.2.3 …`.
pub fn parse_route(out: &str) -> (Option<String>, Option<String>) {
    let word = |key: &str| {
        let mut it = out.split_whitespace();
        it.find(|w| *w == key).and_then(|_| it.next()).map(str::to_string)
    };
    (word("src"), word("dev"))
}

// ---------- исполнение по ADB ----------

impl AdbDevice {
    fn sh_until(&self, serial: &str, cmd: &str, deadline: Option<Instant>) -> Result<String, String> {
        let limit = Duration::from_secs(30);
        let timeout = deadline.map_or(limit, |end| limit.min(end.saturating_duration_since(Instant::now())));
        if timeout.is_zero() {
            return Err("вышло время команды ADB".into());
        }
        self.adb.exec_text_with_timeout(serial, cmd, timeout)
    }

    fn sh(&self, serial: &str, cmd: &str) -> Result<String, String> {
        self.adb.exec_text(serial, cmd)
    }

    fn wifi_state(&self, serial: &str) -> Result<(Option<u8>, Option<bool>), String> {
        let raw = optional_setting(&self.sh(serial, "settings get global wifi_on")?)?;
        let enabled = raw.map(|value| matches!(value, 1 | 2)).or_else(|| {
            let status = self.sh(serial, "cmd wifi status").ok()?;
            match status.lines().next()?.trim() {
                "Wifi is enabled" => Some(true),
                "Wifi is disabled" => Some(false),
                _ => None,
            }
        });
        Ok((raw, enabled))
    }

    fn mobile_data_subscription(
        &self,
        serial: &str,
        change: Option<(i32, bool)>,
    ) -> Result<(i32, bool), String> {
        let args = match change {
            Some((subscription, on)) if (0..i32::MAX).contains(&subscription) => {
                format!("set {subscription} {}", u8::from(on))
            }
            Some(_) => return Err("недопустимый идентификатор подписки".into()),
            None => "get".into(),
        };
        let output = self.run_mobile_helper(serial, &args, None)?;
        let line = output.lines().find_map(|line| line.strip_prefix("pcdock-mobile-data "))
            .ok_or_else(|| format!("команда мобильных данных для SIM не удалась: {}", output.trim()))?;
        let (subscription, enabled) = line.split_once(' ').ok_or("неверный ответ команды мобильных данных")?;
        let subscription = subscription.parse::<i32>().ok().filter(|id| (0..i32::MAX).contains(id))
            .ok_or("команда мобильных данных вернула неверный идентификатор подписки")?;
        let enabled = match enabled {
            "0" => false,
            "1" => true,
            _ => return Err("команда мобильных данных вернула неверное состояние".into()),
        };
        if change.is_some_and(|expected| expected != (subscription, enabled)) {
            return Err("состояние мобильных данных подписки не подтверждено".into());
        }
        Ok((subscription, enabled))
    }

    fn run_mobile_helper(&self, serial: &str, args: &str, deadline: Option<Instant>) -> Result<String, String> {
        let apk = self.server_apk.as_ref()
            .ok_or("для переключения данных конкретной SIM нужен --server-apk или PCDOCK_SERVER_APK")?;
        let apk = std::fs::read(apk).map_err(|e| format!("APK сервера: {e}"))?;
        let remaining = || deadline.map_or(Duration::from_secs(30), |end| end.saturating_duration_since(Instant::now()));
        let stage = self.adb.exec_text_with_timeout(serial, "umask 077; mktemp -d /data/local/tmp/.pcdock-sim-XXXXXXXX", remaining())?;
        let stage = stage.trim();
        if !stage.strip_prefix("/data/local/tmp/.pcdock-sim-")
            .is_some_and(|suffix| suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err("не удалось создать временный каталог для APK сервера".into());
        }
        let remote = format!("{stage}/server.apk");
        let result = (|| {
            if let Some(deadline) = deadline {
                self.adb.push_until(serial, &remote, &apk, deadline)?;
            } else {
                self.adb.push(serial, &remote, &apk)?;
            }
            let left = remaining();
            if left.is_zero() {
                return Err("вышло время проверки мобильной сети".into());
            }
            self.adb.exec_text_with_timeout(serial,
                &format!("CLASSPATH={remote} app_process / com.device.server.MobileData {args}"), left)
        })();
        let _ = self.adb.exec_text_with_timeout(serial,
            &format!("rm -f -- {remote}; rmdir -- {stage}"), Duration::from_secs(2));
        result
    }

    fn run_checked(&self, serial: &str, command: &str) -> Result<(), String> {
        let output = self.sh(serial, &format!("{command} && printf '\npcdock-ok\n'"))?;
        if output.ends_with("
pcdock-ok
") {
            Ok(())
        } else if output.trim().is_empty() {
            Err("команда Android завершилась ошибкой".into())
        } else {
            Err(output.trim().to_string())
        }
    }

    fn info(&self, serial: &str) -> Result<Value, String> {
        let props = self.sh(serial, "getprop")?;
        let size = self.sh(serial, "wm size").unwrap_or_default();
        let density = self.sh(serial, "wm density").unwrap_or_default();
        Ok(device_info(&props, &size, &density))
    }

    fn stats(&self, serial: &str) -> Result<Value, String> {
        let battery = parse_battery(&self.sh(serial, "dumpsys battery")?);
        let cpu = self.sh(serial, "cat /proc/stat; sleep 0.3; echo ====; cat /proc/stat")?;
        let (a, b) = cpu.split_once("====").unwrap_or((&cpu, ""));
        let (total, available) = parse_meminfo(&self.sh(serial, "cat /proc/meminfo")?);
        Ok(json!({
            "battery": battery,
            "cpu_percent": cpu_percent(a, b),
            "mem_total_kb": total,
            "mem_available_kb": available,
        }))
    }
}

impl AdbDevice {
    fn tree(&self, serial: &str, screen: Option<(i32, i32)>, deadline: Option<Instant>) -> Result<crate::ui::UiTree, String> {
        if let Some(snapshot) = self.cached_tree(serial, None, Duration::ZERO, deadline) {
            let xml = snapshot.xml.ok_or("служба PC Dock не видит элементов экрана")?;
            return crate::ui::parse_dump_with_screen(&xml, screen);
        }
        let xml = self.sh_until(serial, "uiautomator dump /dev/tty", deadline)?;
        let mut tree = crate::ui::parse_dump_with_screen(&xml, screen)?;
        if screen.is_none() {
            let data = device_info("", &self.sh_until(serial, "wm size", deadline)?, "");
            let width = data["screen_w"].as_u64().and_then(|w| i32::try_from(w).ok()).filter(|&w| w > 0);
            let height = data["screen_h"].as_u64().and_then(|h| i32::try_from(h).ok()).filter(|&h| h > 0);
            if let (Some(width), Some(height)) = (width, height) {
                (tree.width, tree.height) =
                    if tree.rotation % 2 == 1 { (height, width) } else { (width, height) };
            }
        }
        Ok(tree)
    }

    fn cached_tree(&self, serial: &str, after: Option<u64>, wait: Duration, deadline: Option<Instant>) -> Option<CachedScreen> {
        let now = Instant::now();
        {
            let mut retry = self.screen_tree_retry.lock().unwrap();
            retry.retain(|_, deadline| now < *deadline);
            if retry.contains_key(serial) {
                return None;
            }
        }
        let revision = after.map_or_else(|| "-1".into(), |after| after.to_string());
        let wait_ms = wait.as_millis().min(1500);
        let command = format!("content call --uri content://com.device.media.screen-tree --method read --arg '{revision},{wait_ms}'");
        let timeout = deadline.map_or(Duration::from_secs(4), |end| Duration::from_secs(4).min(end.saturating_duration_since(now)));
        if timeout.is_zero() { return None; }
        let snapshot = self
            .adb
            .exec_text_with_timeout(serial, &command, timeout)
            .ok()
            .and_then(|reply| parse_cached_screen(&reply));
        if snapshot.is_none() && deadline.is_none_or(|end| Instant::now() < end) {
            self.screen_tree_retry.lock().unwrap().insert(serial.to_string(), now + Duration::from_secs(10));
        }
        snapshot
    }

    fn wait_for(
        &self,
        serial: &str,
        sel: &Selector,
        timeout: f64,
        gone: bool,
        screen: Option<(i32, i32)>,
        deadline: Option<Instant>,
    ) -> Result<Value, String> {
        if timeout == 0.0 {
            let tree = self.tree(serial, screen, deadline)?;
            let elements: Vec<_> = tree.find(sel).iter().map(|node| node.to_json(&tree)).collect();
            return Ok(json!({"ok": elements.is_empty() == gone && (!gone || !tree.truncated), "elements": elements}));
        }
        let end = Instant::now() + Duration::from_secs_f64(timeout.clamp(0.0, 120.0));
        let end = deadline.map_or(end, |outer| end.min(outer));
        let locate = |tree: &crate::ui::UiTree| -> Vec<Value> {
            tree.find(sel).iter().map(|n| n.to_json(tree)).collect()
        };
        if let Some(mut snapshot) = self.cached_tree(serial, None, Duration::ZERO, Some(end)) {
            let mut found = None;
            loop {
                if let Some(xml) = &snapshot.xml {
                    found = crate::ui::parse_dump_with_screen(xml, screen).ok().as_ref().filter(|tree| !gone || !tree.truncated).map(locate);
                }
                if found.as_ref().is_some_and(|items| items.is_empty() == gone) {
                    return Ok(json!({"ok": true, "elements": found}));
                }
                let remaining = end.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Ok(json!({"ok": false, "elements": found.unwrap_or_default()}));
                }
                let Some(next) = self.cached_tree(serial, Some(snapshot.revision), remaining, Some(end)) else { break };
                if next.revision != snapshot.revision {
                    found = None;
                }
                snapshot = next;
            }
        }
        loop {
            let found = self.tree(serial, screen, Some(end)).ok().as_ref().filter(|tree| !gone || !tree.truncated).map(locate);
            if found.as_ref().is_some_and(|items| items.is_empty() == gone) {
                return Ok(json!({"ok": true, "elements": found}));
            }
            let remaining = end.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Ok(json!({"ok": false, "elements": found.unwrap_or_default()}));
            }
            std::thread::sleep(remaining.min(Duration::from_millis(300)));
        }
    }
}

// ВРЕМЕННО (pynelo): пространства телефона по ADB (см. выше, перенос из моста pynelo).
impl AdbDevice {
    fn phone_space(&self, serial: &str) -> Result<Value, String> {
        let out = self.sh(serial, "am get-current-user; dumpsys activity activities | grep -m 3 ResumedActivity")?;
        let (current, user, package) = parse_phone_space(&out);
        let current = current.ok_or("failed: телефон не сказал текущего пользователя")?;
        let users = self.sh(serial, "pm list users").map(|o| parse_users(&o)).unwrap_or_default();
        Ok(json!({ "current_user": current, "foreground_user": user, "foreground_package": package, "users": users }))
    }

    fn current_user(&self, serial: &str) -> Option<u32> {
        self.sh(serial, "am get-current-user").ok()?.trim().parse().ok()
    }

    /// `pm grant` на каждое разрешение: уже выданное — без изменений; «Только в этот раз» после перезагрузки или долгого
    /// простоя Android снимает сам, поэтому хост зовёт команду перед каждым прогоном.
    fn app_perm_grant(&self, serial: &str, package: &str, users: &[u32], perms: &[String]) -> Result<Value, String> {
        let (mut granted, mut skipped, mut failed) = (Vec::new(), Vec::new(), Vec::new());
        for user in users {
            for name in perms {
                let Some(perm) = android_permission(name) else { continue };
                let key = format!("{user}:{name}");
                match grant_reply(&self.sh(serial, &format!("pm grant --user {user} {package} {perm} 2>&1"))?) {
                    Ok(true) => granted.push(key),
                    Ok(false) => skipped.push(key),
                    Err(why) => failed.push(format!("{key}: {why}")),
                }
            }
        }
        Ok(json!({ "granted": granted, "skipped": skipped, "failed": failed }))
    }

    /// Заблокировать или разблокировать приложение и прочитать состояние с телефона: ответу `pm` не верим.
    /// Блокировка — после принудительной остановки: приостановка сама фоновую работу не прекращает.
    fn app_lock(&self, serial: &str, package: &str, locked: Option<bool>, message: Option<&str>) -> Result<Value, String> {
        let state = || suspended_of(&self.sh(serial, &format!("dumpsys package {package} 2>&1"))?, package);
        let Some(now) = state()? else {
            return Ok(json!({ "package": package, "installed": false, "locked": false }));
        };
        let mut said = String::new();
        if let Some(want) = locked {
            if want {
                self.sh(serial, &format!("am force-stop --user 0 {package}"))?;
            }
            // Уже заблокировано, а текст новый — повторная блокировка его меняет
            if want && (!now || message.is_some()) {
                let text = message.map(|m| format!("--dialogMessage '{m}' ")).unwrap_or_default();
                said = self.sh(serial, &format!("pm suspend {text}--user 0 {package} 2>&1"))?;
            } else if want != now {
                said = self.sh(serial, &format!("pm unsuspend --user 0 {package} 2>&1"))?;
            }
            if !want {
                self.settle_packages(serial)?;
            }
        }
        let now = state()?.ok_or_else(|| format!("{package}: приложение пропало"))?;
        match locked {
            Some(want) if want != now => Err(format!("{package}: блокировка не изменилась: {}", main_line(&said))),
            _ => Ok(json!({ "package": package, "installed": true, "locked": now })),
        }
    }

    /// Дождаться, пока Android выполнит уже принятые блокировки. `pm suspend` отвечает сразу, а окна приложения закрывает
    /// позже, из очереди PackageManager: пока телефон ставит обновление, она стоит (Redmi 10A, 30.12.2026 — 73 с), и
    /// старая блокировка закрывает уже разблокированное приложение посреди работы. `pm trim-caches` идёт через ту же
    /// очередь и ждёт своей очереди; просим 1 байт — он свободен, ничего не удаляется. Не дождались — ошибка.
    fn settle_packages(&self, serial: &str) -> Result<(), String> {
        let start = Instant::now();
        let out = self.adb.exec_text_with_timeout(serial, SETTLE_CMD, LOCK_SETTLE);
        settled(out.as_deref().map_err(String::as_str), start.elapsed())
    }

    fn switch_user(&self, serial: &str, user: u32) -> Result<Value, String> {
        let out = self.sh(serial, &format!("am switch-user {user}"))?;
        if failed_text(&out) {
            return Err(format!("failed: {}", main_line(&out)));
        }
        let start = Instant::now();
        loop {
            if self.current_user(serial) == Some(user) {
                return Ok(json!({ "current_user": user }));
            }
            if start.elapsed() >= SPACE_SWITCH_WAIT {
                return Err(format!("timeout: телефон не переключился в пространство {user}"));
            }
            std::thread::sleep(SPACE_POLL);
        }
    }

    fn launch_app_user(&self, serial: &str, package: &str, user: u32) -> Result<Value, String> {
        let out = self.sh(
            serial,
            &format!(
                "cmd package resolve-activity --brief --user {user} -a android.intent.action.MAIN -c android.intent.category.LAUNCHER {package}"
            ),
        )?;
        let component = parse_component(&out)
            .ok_or_else(|| format!("not_found: {package} не стоит в пространстве телефона {user}"))?;
        // Компонент пришёл с телефона: в shell — только в одинарных кавычках и без них внутри
        if !component.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '/' | '$')) {
            return Err(format!("failed: странный компонент запуска: {component:?}"));
        }
        let out = self.sh(serial, &format!("am start --user {user} -n '{component}'"))?;
        if failed_text(&out) {
            return Err(format!("failed: {}", main_line(&out)));
        }
        Ok(json!({}))
    }

    /// Файл основного пользователя — в галерею пользователя `user` (запись галереи + байты), видео — с ожиданием
    /// длительности. Сбой — с шагом (size → insert → id → write → verify) в тексте ошибки.
    fn media_to_user(&self, serial: &str, src: &str, user: u32) -> Result<Value, String> {
        let mut step = "size";
        self.media_to_user_steps(serial, src, user, &mut step).map_err(|e| {
            let (code, text) = e.split_once(": ").filter(|(code, _)| *code == "not_found").unwrap_or(("failed", &e));
            format!("{code}: MediaToUser {src} → пространство {user}, шаг {step}: {text}")
        })
    }

    fn media_to_user_steps(&self, serial: &str, src: &str, user: u32, step: &mut &'static str) -> Result<Value, String> {
        let (dest, del, ins, idq) =
            to_user_cmds(src, user).ok_or_else(|| format!("не фото и не видео в /sdcard: {src:?}"))?;
        let size = self.sh(serial, &format!("stat -c %s {src}"))?.trim().parse::<u64>().ok().filter(|s| *s > 0);
        let Some(size) = size else { return Err(format!("not_found: на телефоне нет файла {src}")) };
        // Повтор: прежняя копия убирается, иначе галерея назовёт новую «00 (1).mp4»
        let _ = self.sh(serial, &del);
        *step = "insert";
        let out = self.sh(serial, &ins)?;
        if failed_text(&out) {
            return Err(format!("галерея пользователя телефона {user} не приняла файл: {}", main_line(&out)));
        }
        *step = "id";
        let (id, _) = parse_id_size(&self.sh(serial, &idq)?);
        let id = id.ok_or_else(|| format!("в галерее пользователя телефона {user} нет записи {dest}"))?;
        let (table, _) = media_kind(src).unwrap_or(("images", ""));
        *step = "write";
        let write = format!("content write --user {user} --uri content://media/external/{table}/media/{id} < {}", storage_path(src));
        let out = self.adb.exec_text_with_timeout(serial, &write, SPACE_WRITE_TIMEOUT)?;
        if failed_text(&out) {
            return Err(format!("файл не записан пользователю телефона {user}: {}", main_line(&out)));
        }
        *step = "verify";
        let (_, got) = parse_id_size(&self.sh(serial, &idq)?);
        if got != Some(size) {
            let got = got.map_or_else(|| "?".to_string(), |g| g.to_string());
            return Err(format!("у пользователя телефона {user} {got} байт вместо {size}"));
        }
        let mut duration = None;
        if table == "video" {
            let q = format!(
                "content query --user {user} --uri content://media/external/video/media --projection _data:duration --where \"_data='{dest}'\""
            );
            let start = Instant::now();
            loop {
                duration = self.sh(serial, &q).ok().and_then(|o| parse_duration(&o));
                if duration.is_some() || start.elapsed() >= SPACE_MEDIA_WAIT {
                    break;
                }
                std::thread::sleep(SPACE_POLL);
            }
        }
        Ok(json!({ "path": dest, "duration_ms": duration }))
    }

    fn user_media_delete(&self, serial: &str, user: u32, paths: &[String], days: Option<u32>) -> Result<Value, String> {
        let mut cmds: Vec<String> = paths
            .iter()
            .map(|p| format!("content delete --user {user} --uri content://media/external/file --where \"_data='{p}'\""))
            .collect();
        if let Some(days) = days {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64);
            cmds.push(clean_user_cmd(user, now - i64::from(days) * 86_400));
        }
        self.adb.exec_text_with_timeout(serial, &cmds.join("; "), SPACE_CLEAN_TIMEOUT)?;
        Ok(json!({}))
    }
}

pub(crate) fn tree_result(tree: &crate::ui::UiTree, op: &DeviceOp) -> Result<Value, String> {
    match op {
        DeviceOp::UiDump => Ok(json!({ "width": tree.width, "height": tree.height,
                       "elements": tree.nodes.iter().map(|n| n.to_json(tree)).collect::<Vec<_>>() })),
        DeviceOp::UiFind { selector } => {
            Ok(json!({ "elements": tree.find(selector).iter().map(|n| n.to_json(tree)).collect::<Vec<_>>() }))
        }
        DeviceOp::UiElements => Ok(json!({ "width": tree.width, "height": tree.height,
                       "elements": tree.elements().iter().map(|n| n.to_json(tree)).collect::<Vec<_>>() })),
        DeviceOp::UiAt { x, y } => Ok(json!({ "element": tree.at(*x, *y).map(|n| n.to_json(tree)) })),
        DeviceOp::UiAtLabeled { x, y } => {
            let el = tree.labeled_at(*x, *y).or_else(|| tree.at(*x, *y));
            let element = el.map(|n| {
                let mut value = n.to_json(tree);
                let same_target = |other: &&crate::ui::UiNode| {
                    other.visible(tree) && if !n.id.is_empty() {
                        n.id == other.id
                    } else if !n.desc.is_empty() {
                        n.desc == other.desc
                    } else {
                        n.text == other.text
                    }
                };
                value["ambiguous"] = json!(tree.nodes.iter().filter(same_target).take(2).count() > 1);
                value
            });
            Ok(json!({ "element": element }))
        }
        DeviceOp::UiFocused => {
            let sel = Selector { focused: Some(true), class: Some("EditText".into()), ..Default::default() };
            Ok(json!({ "element": tree.find(&sel).first().map(|n| n.to_json(tree)) }))
        }
        _ => Err("команда не читает дерево экрана".into()),
    }
}

struct CachedScreen {
    revision: u64,
    captured_us: Option<u64>,
    xml: Option<String>,
}

fn parse_cached_screen(reply: &str) -> Option<CachedScreen> {
    let bundle = reply.trim().strip_prefix("Result: Bundle[{")?.strip_suffix("}]")?;
    let field = |key| {
        bundle
            .split(", ")
            .filter_map(|entry| entry.split_once('='))
            .find_map(|(k, v)| (k == key).then_some(v))
    };
    if field("pcdock_active") != Some("true") {
        return None;
    }
    let revision = field("pcdock_revision")?.parse().ok()?;
    let xml = field("pcdock_tree")
        .and_then(|data| base64::engine::general_purpose::STANDARD.decode(data).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    Some(CachedScreen { revision, captured_us: field("pcdock_capture_us").and_then(|v| v.parse().ok()), xml })
}

impl DeviceBackend for AdbDevice {
    fn display_rotation(&self, serial: &str) -> Option<u8> {
        let deadline = Instant::now() + Duration::from_secs(2);
        let input = self.sh_until(serial, "dumpsys input", Some(deadline)).ok()?;
        for line in input.lines().map(str::trim) {
            if line.starts_with("Viewport INTERNAL:") || line.starts_with("Viewport:") {
                let mut fields = line.split(|c: char| c == ',' || c.is_whitespace());
                if fields.clone().any(|f| f == "displayId=0") {
                    if let Some(rotation) = fields.find_map(|f| f.strip_prefix("orientation=")) {
                        return rotation.parse::<u8>().ok().filter(|r| *r < 4);
                    }
                }
            }
        }
        let mut orientations = input.lines().filter_map(|line| line.trim().strip_prefix("SurfaceOrientation:"))
            .map(str::trim);
        let first = orientations.next()?;
        if orientations.any(|other| other != first) { return None; }
        first.parse::<u8>().ok().filter(|r| *r < 4)
    }

    fn element_at_touch(&self, serial: &str, x: f64, y: f64, time: f64, rotation: u8, screen: Option<(i32, i32)>) -> Option<Value> {
        let snapshot = self.cached_tree(serial, None, Duration::ZERO, None)?;
        if snapshot.captured_us? as f64 > time * 1_000_000.0 { return None; }
        let tree = crate::ui::parse_dump_with_screen(snapshot.xml.as_deref()?, screen).ok()?;
        if tree.rotation != rotation || tree.truncated { return None; }
        tree_result(&tree, &DeviceOp::UiAtLabeled { x, y }).ok()?.get("element").filter(|v| !v.is_null()).cloned()
    }

    fn input_lines(
        &self,
        serial: &str,
        stop: &std::sync::atomic::AtomicBool,
        on_line: &mut dyn FnMut(&str) -> bool,
    ) -> Result<(), String> {
        use std::io::BufRead;
        use std::sync::atomic::Ordering;
        let stream = self.adb.spawn(serial, "getevent -lt")?;
        stream.set_read_timeout(Some(std::time::Duration::from_millis(300))).map_err(|e| e.to_string())?;
        let mut rd = std::io::BufReader::new(stream);
        let mut line = String::new();
        while !stop.load(Ordering::SeqCst) {
            match rd.read_line(&mut line) {
                Ok(0) => return Err("getevent завершился".into()),
                Ok(_) => {
                    if line.ends_with('\n') {
                        if !on_line(line.trim_end()) {
                            return Ok(());
                        }
                        line.clear();
                    }
                }
                Err(e)
                    if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(e) => return Err(e.to_string()),
            }
        }
        Ok(())
    }

    fn run(&self, serial: &str, op: &DeviceOp, roots: &[String]) -> Result<Value, String> {
        self.run_with_screen(serial, op, roots, None)
    }

    fn run_with_screen(
        &self,
        serial: &str,
        op: &DeviceOp,
        roots: &[String],
        screen: Option<(i32, i32)>,
    ) -> Result<Value, String> {
        self.run_until(serial, op, roots, screen, None)
    }

    fn run_until(&self, serial: &str, op: &DeviceOp, roots: &[String], screen: Option<(i32, i32)>, deadline: Option<Instant>) -> Result<Value, String> {
        match op {
            DeviceOp::Info => self.info(serial),
            DeviceOp::Stats => self.stats(serial),
            DeviceOp::AppInfo { packages } => {
                let user = self.sh(serial, "am get-current-user")?.trim().parse::<u32>().ok();
                let mut apps = Vec::new();
                for p in packages {
                    check_package(p)?;
                    apps.push(parse_user_package(p, &self.sh(serial, &format!("dumpsys package {p}"))?, user));
                }
                Ok(json!({ "apps": apps }))
            }
            DeviceOp::ForceStop { package } => {
                check_package(package)?;
                self.run_checked(serial, &format!("am force-stop {package}"))?;
                Ok(json!({}))
            }
            DeviceOp::ClearAppData { package } => {
                check_package(package)?;
                pm_result(&self.sh(serial, &format!("pm clear {package}"))?)?;
                Ok(json!({}))
            }
            DeviceOp::Uninstall { package, keep_data } => {
                check_package(package)?;
                let k = if *keep_data { " -k" } else { "" };
                pm_result(&self.sh(serial, &format!("pm uninstall{k} {package}"))?)?;
                Ok(json!({}))
            }
            DeviceOp::Install { path, allow_downgrade, sha256 } => {
                let open = crate::files::open_checked_file(path, roots)?;
                let verify = if let Some(want) = sha256 {
                    if want.len() != 64 || !want.chars().all(|c| c.is_ascii_hexdigit()) {
                        return Err("sha256: нужно 64 шестнадцатеричных символа".into());
                    }
                    let want = want.to_ascii_lowercase();
                    format!(
                        "sum=$(sha256sum \"$stage/app.apk\") || exit 1; \
                         [ \"${{sum%% *}}\" = '{want}' ] || {{ echo 'контрольная сумма APK не совпала'; exit 1; }}; "
                    )
                } else {
                    String::new()
                };
                let d = if *allow_downgrade { " -d" } else { "" };
                let command = format!(
                    "{open} umask 077; stage=$(mktemp -d /data/local/tmp/.pcdock-install-XXXXXXXX) || exit 1; \
                     trap 'rm -f -- \"$stage/app.apk\"; rmdir -- \"$stage\"' EXIT; \
                     cat <&3 > \"$stage/app.apk\" || exit 1; {verify} size=$(stat -c %s -- \"$stage/app.apk\") || exit 1; pm install -r{d} -S \"$size\" < \"$stage/app.apk\""
                );
                let output = self.adb.exec_text_with_timeout(
                    serial,
                    &command,
                    std::time::Duration::from_secs(5 * 60),
                )?;
                pm_result(&output)?;
                Ok(json!({}))
            }
            DeviceOp::Logcat { lines, package, level } => {
                let lines = (*lines).clamp(1, 5000);
                let mut cmd = format!("logcat -d -v time -t {lines}");
                if let Some(pkg) = package {
                    check_package(pkg)?;
                    let pid = self.sh(serial, &format!("pidof {pkg}"))?;
                    let pid = pid.split_whitespace().next().unwrap_or("");
                    if pid.is_empty() {
                        return Ok(json!({ "text": "" }));
                    }
                    cmd.push_str(&format!(" --pid={pid}"));
                }
                if let Some(l) = level {
                    if !"VDIWEF".contains(*l) {
                        return Err("level: одна из V D I W E F".into());
                    }
                    cmd.push_str(&format!(" '*:{l}'"));
                }
                Ok(json!({ "text": self.sh(serial, &cmd)? }))
            }
            DeviceOp::SetMobileData { on } => {
                self.run_checked(serial, if *on { "svc data enable" } else { "svc data disable" })?;
                Ok(json!({}))
            }
            DeviceOp::SetMobileDataScoped { subscription, on } => {
                self.mobile_data_subscription(serial, Some((*subscription, *on)))?;
                Ok(json!({}))
            }
            DeviceOp::StayAwake { on } => {
                let previous =
                    self.sh(serial, "settings get global stay_on_while_plugged_in")?.trim().to_string();
                let previous_setting = optional_setting(&previous)?;
                self.run_checked(serial, if *on { "svc power stayon true" } else { "svc power stayon false" })?;
                if *on {
                    let _ = self.sh(serial, "input keyevent KEYCODE_WAKEUP");
                }
                Ok(json!({ "previous": previous, "previous_setting": previous_setting }))
            }
            DeviceOp::ScreenState => {
                let power = self.sh(serial, "dumpsys power")?;
                let window = self.sh(serial, "dumpsys window").unwrap_or_default();
                Ok(parse_screen_state(&power, &window))
            }
            DeviceOp::LaunchApp { package, activity } => {
                check_package(package)?;
                if let Some(a) = activity {
                    let out = self.sh(serial, &start_activity_command(package, a)?)?;
                    if out.contains("Error") {
                        return Err(out.trim().to_string());
                    }
                } else {
                    let out = self
                        .sh(serial, &format!("monkey -p {package} -c android.intent.category.LAUNCHER 1"))?;
                    if out.contains("No activities found") || out.contains("monkey aborted") {
                        return Err(format!("{package}: нет значка запуска или приложение не установлено"));
                    }
                }
                Ok(json!({}))
            }
            DeviceOp::ListApps { all } => {
                let out = if *all {
                    parse_package_list(&self.sh(serial, "pm list packages")?)
                } else {
                    parse_launchable(&self.sh(
                        serial,
                        "cmd package query-activities -a android.intent.action.MAIN -c android.intent.category.LAUNCHER",
                    )?)
                };
                Ok(json!({ "packages": out }))
            }
            DeviceOp::ForegroundApp => Ok(parse_foreground(
                &self.sh(serial, "dumpsys window | grep -E 'mCurrentFocus|mFocusedApp'")?,
            )),
            DeviceOp::UiDump
            | DeviceOp::UiFind { .. }
            | DeviceOp::UiElements
            | DeviceOp::UiAt { .. }
            | DeviceOp::UiAtLabeled { .. }
            | DeviceOp::UiFocused => {
                let tree = self.tree(serial, screen, deadline)?;
                tree_result(&tree, op)
            }
            DeviceOp::WaitFor { selector, timeout, gone } => {
                self.wait_for(serial, selector, *timeout, *gone, screen, deadline)
            }
            DeviceOp::TypeText { text } => {
                self.run_checked(serial, &input_text_command(text)?)?;
                Ok(json!({}))
            }
            DeviceOp::NetworkInfo => {
                let ping = self.sh_until(serial, "ping -c 1 -W 2 1.1.1.1", deadline)?;
                let route = self.sh_until(serial, "ip route get 1.1.1.1", deadline).unwrap_or_default();
                let (ip, iface) = parse_route(&route);
                Ok(json!({ "online": ping.contains(" 1 received") || ping.contains("1 packets received"),
                           "local_ip": ip, "interface": iface }))
            }
            DeviceOp::MobileNetworkInfo { subscription, url } => {
                if !(0..i32::MAX).contains(subscription) {
                    return Err("недопустимый идентификатор подписки".into());
                }
                let url = url.as_deref().map(check_url).transpose()?;
                let mut args = format!("network {subscription}");
                if let Some(url) = &url {
                    args.push_str(&format!(" '{url}'"));
                }
                let output = self.run_mobile_helper(serial, &args, deadline)?;
                let json = output.lines().find_map(|line| line.strip_prefix("pcdock-mobile-network "))
                    .ok_or_else(|| format!("не удалось проверить мобильную сеть: {}", output.trim()))?;
                let mut result: Value = serde_json::from_str(json).map_err(|e| e.to_string())?;
                if url.is_some() && result["online"] == true {
                    let ip = result["public_ip"].as_str().and_then(parse_ip);
                    result["online"] = json!(ip.is_some());
                }
                Ok(result)
            }
            DeviceOp::SetAirplane { on } => {
                let command = if *on {
                    "cmd connectivity airplane-mode enable"
                } else {
                    "cmd connectivity airplane-mode disable"
                };
                self.run_checked(serial, command)?;
                Ok(json!({}))
            }
            DeviceOp::SystemDialog { action } => {
                let tree = self.tree(serial, screen, deadline)?;
                let r = system_dialog(&tree, action.as_deref())?;
                if let Some(t) = r.get("target").filter(|t| !t.is_null()) {
                    let (x, y) = (t["x"].as_f64().unwrap_or(0.5), t["y"].as_f64().unwrap_or(0.5));
                    let (px, py) = ((x * tree.width as f64) as i32, (y * tree.height as f64) as i32);
                    self.run_checked(serial, &format!("input tap {px} {py}"))?;
                }
                Ok(r)
            }
            DeviceOp::ExitInfo { package } => {
                check_package(package)?;
                Ok(json!({ "text": self.sh(serial, &format!("dumpsys activity exit-info {package}"))? }))
            }
            DeviceOp::SetPackageVerifier { on } => {
                let v = if *on { "1" } else { "0" };
                let keys = ["verifier_verify_adb_installs", "package_verifier_enable"];
                for key in keys {
                    self.run_checked(serial, &format!("settings put global {key} {v}"))
                        .map_err(|error| format!("{key}: {error}"))?;
                }
                for key in keys {
                    let current = self.sh(serial, &format!("settings get global {key}"))?;
                    if current.trim() != v {
                        return Err(format!("{key}: ожидалось {v}, получено {current:?}"));
                    }
                }
                Ok(json!({}))
            }
            DeviceOp::GetClipboard | DeviceOp::SetClipboard { .. } => Err(
                "буфер обмена по ADB недоступен (Android закрывает его фоновым процессам); нужен компаньон"
                    .into(),
            ),
            DeviceOp::CompanionPermissions => {
                let mut done = Vec::new();
                let mut failed = Vec::new();
                for cmd in [
                    format!("appops set {COMPANION_PACKAGE} GET_USAGE_STATS allow"),
                    format!("pm grant {COMPANION_PACKAGE} android.permission.POST_NOTIFICATIONS"),
                ] {
                    match self.sh(serial, &cmd) {
                        Ok(out) if !out.contains("Exception") && !out.contains("Unknown permission") => {
                            done.push(cmd)
                        }
                        Ok(out) => failed.push(format!("{cmd}: {}", out.trim())),
                        Err(e) => failed.push(format!("{cmd}: {e}")),
                    }
                }
                Ok(json!({ "granted": done, "failed": failed }))
            }
            DeviceOp::CompanionInstall { path, sha256 } => {
                let install =
                    DeviceOp::Install { path: path.clone(), allow_downgrade: true, sha256: sha256.clone() };
                self.run(serial, &install, roots)?;
                let perms = self.run(serial, &DeviceOp::CompanionPermissions, roots)?;
                self.run(serial, &DeviceOp::CompanionRestart, roots)?;
                Ok(perms)
            }
            DeviceOp::InputRanges => {
                let out = self.sh(serial, "getevent -pl")?;
                let (r, device) = crate::record::touchscreen(&out)?;
                Ok(json!({ "min_x": r.min_x, "min_y": r.min_y, "max_x": r.max_x, "max_y": r.max_y, "device": device }))
            }
            DeviceOp::CompanionCall { .. } => Err("CompanionCall идёт только через компаньона".into()),
            DeviceOp::CompanionRestart => {
                let services =
                    self.sh(serial, "settings get secure enabled_accessibility_services").unwrap_or_default();
                let accessibility_was_on = services.contains(COMPANION_PACKAGE);
                self.sh(serial, &format!("am force-stop {COMPANION_PACKAGE}"))?;
                let out = self
                    .sh(serial, &format!("am start -n {COMPANION_PACKAGE}/com.device.media.MainActivity"))?;
                if out.contains("Error") || out.contains("Exception") {
                    return Err(out.trim().to_string());
                }
                Ok(json!({ "accessibility_was_on": accessibility_was_on }))
            }
            DeviceOp::SetWifi { on } => {
                let (raw, enabled) = self.wifi_state(serial)?;
                self.run_checked(serial, if *on { "svc wifi enable" } else { "svc wifi disable" })?;
                Ok(json!({"previous": raw.map(|value| matches!(value, 1 | 2)),
                          "previous_setting": raw, "previous_enabled": enabled}))
            }
            DeviceOp::SyncRunSettings => Ok(json!({})),
            DeviceOp::GetRunSetting { setting } => {
                if setting == "wifi" {
                    let (raw, enabled) = self.wifi_state(serial)?;
                    let enabled = enabled.ok_or("неизвестно исходное состояние Wi-Fi")?;
                    return Ok(json!({"previous_setting": raw, "previous_enabled": enabled}));
                }
                if setting == "stay_awake" {
                    let raw = optional_setting(&self.sh(serial, "settings get global stay_on_while_plugged_in")?)?;
                    return Ok(json!({"previous_setting": raw}));
                }
                if setting == "mobile_data" {
                    let (subscription, enabled) = self.mobile_data_subscription(serial, None)?;
                    return Ok(json!({"previous_setting": u8::from(enabled), "previous_enabled": enabled,
                                     "scope": subscription.to_string()}));
                }
                if setting != "airplane" {
                    return Err("неизвестная сетевая настройка".into());
                }
                let raw = optional_setting(&self.sh(serial, "settings get global airplane_mode_on")?)?;
                let enabled = match raw {
                    Some(0) => false,
                    Some(1) => true,
                    _ => return Err("неизвестно исходное состояние режима полёта".into()),
                };
                Ok(json!({"previous_setting": raw, "previous_enabled": enabled}))
            }
            DeviceOp::RestoreRunSetting { setting, previous, enabled, scope } => {
                let key = match setting.as_str() {
                    "stay_awake" => "stay_on_while_plugged_in".to_owned(),
                    "wifi" => {
                        if let Some(enabled) = enabled {
                            self.run_checked(serial, if *enabled { "svc wifi enable" } else { "svc wifi disable" })?;
                        }
                        "wifi_on".into()
                    }
                    "mobile_data" => {
                        let subscription = scope.as_deref().and_then(|id| id.parse::<i32>().ok())
                            .ok_or("не задана исходная SIM-карта для мобильных данных")?;
                        let on = enabled.ok_or("не задано исходное состояние мобильных данных")?;
                        self.mobile_data_subscription(serial, Some((subscription, on)))?;
                        return Ok(json!({}));
                    }
                    "airplane" => {
                        let on = enabled.ok_or("не задано исходное состояние режима полёта")?;
                        self.run(serial, &DeviceOp::SetAirplane { on }, roots)?;
                        "airplane_mode_on".into()
                    }
                    _ => return Err("неизвестная настройка прогона".into()),
                };
                self.run_checked(serial, &write_setting(&key, *previous))?;
                Ok(json!({}))
            }
            DeviceOp::PublicIp { url } => {
                let url = match url {
                    Some(u) => check_url(u)?,
                    None => "http://api.ipify.org".to_string(),
                };
                // ВРЕМЕННО (pynelo): в shell Android нет curl, а в toybox нет wget — третья попытка через toybox nc
                let out = self.sh_until(serial, &public_ip_command(&url), deadline)?;
                let (out, via) = split_via(&out);
                let ip = parse_ip_reply(&out).ok_or_else(|| match http_status(&out) {
                    Some(status) => format!("внешний адрес не получен: {status}"),
                    None => "внешний адрес не получен".to_string(),
                })?;
                Ok(json!({ "ip": ip, "via": via }))
            }
            DeviceOp::Button { name } => {
                let code = button_keycode(name).ok_or_else(|| format!("неизвестная кнопка: {name}"))?;
                self.run_checked(serial, &format!("input keyevent {code}"))?;
                Ok(json!({}))
            }
            DeviceOp::PhoneSpace
            | DeviceOp::MediaToUser { .. }
            | DeviceOp::UserMediaDelete { .. }
            | DeviceOp::SwitchUser { .. }
            | DeviceOp::LaunchAppUser { .. }
            | DeviceOp::AppPermGrant { .. }
            | DeviceOp::AppLock { .. } => {
                check_space_op(op).map_err(|e| format!("bad_request: {e}"))?;
                match op {
                    DeviceOp::MediaToUser { src, user } => self.media_to_user(serial, src, *user),
                    DeviceOp::UserMediaDelete { user, paths, older_than_days } => {
                        self.user_media_delete(serial, *user, paths, *older_than_days)
                    }
                    DeviceOp::SwitchUser { user } => self.switch_user(serial, *user),
                    DeviceOp::AppPermGrant { package, users, perms } => self.app_perm_grant(serial, package, users, perms),
                    DeviceOp::AppLock { package, locked, message } => self.app_lock(serial, package, *locked, message.as_deref()),
                    DeviceOp::LaunchAppUser { package, user } => self.launch_app_user(serial, package, *user),
                    _ => self.phone_space(serial),
                }
            }
        }
    }

    fn adb_ready(&self, serial: &str) -> bool {
        let now = Instant::now();
        if let Some(&(at, ready)) = self.adb_ready_cache.lock().unwrap().get(serial) {
            if now.duration_since(at) < Duration::from_secs(2) {
                return ready;
            }
        }
        let ready = self
            .adb
            .device_states()
            .map(|states| states.iter().any(|(s, state)| s == serial && state == "device"))
            .unwrap_or(false);
        self.adb_ready_cache.lock().unwrap().insert(serial.to_string(), (now, ready));
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::parse_dump;

    #[test]
    fn cached_tree_response_handles_current_and_unchanged_revisions() {
        let xml = "<hierarchy><node text='value'/></hierarchy>";
        let encoded = base64::engine::general_purpose::STANDARD.encode(xml);
        let message =
            format!("Result: Bundle[{{pcdock_revision=17, pcdock_tree={encoded}, pcdock_active=true}}]\n");
        let snapshot = parse_cached_screen(&message).unwrap();
        assert_eq!(snapshot.revision, 17);
        assert_eq!(snapshot.xml.as_deref(), Some(xml));
        assert!(parse_cached_screen("Result: Bundle[{pcdock_active=true, pcdock_revision=17}]")
            .unwrap()
            .xml
            .is_none());
        assert!(parse_cached_screen("Result: Bundle[{pcdock_active=false, pcdock_revision=17}]").is_none());
    }

    #[test]
    fn absent_setting_is_deleted_and_nonzero_state_is_restored_exactly() {
        assert_eq!(optional_setting("null\n").unwrap(), None);
        assert_eq!(write_setting("wifi_on", None), "settings delete global wifi_on");
        assert_eq!(
            write_setting("stay_on_while_plugged_in", optional_setting("3").unwrap()),
            "settings put global stay_on_while_plugged_in 3"
        );
    }

    #[test]
    fn adb_text_preserves_literal_percent_s_and_quotes() {
        assert_eq!(
            input_text_command("it's %s work").unwrap(),
            "input text 'it'\\''s%s%' && input text 's%swork'"
        );
    }

    #[test]
    fn activity_components_with_inner_classes_are_single_shell_arguments() {
        assert_eq!(
            start_activity_command("com.example.app", ".Outer$Inner").unwrap(),
            "am start -n 'com.example.app/.Outer$Inner'"
        );
    }

    #[test]
    fn dialogs_ips_and_signatures() {
        let xml = r#"<hierarchy rotation="0"><node index="0" text="" resource-id="" class="android.widget.FrameLayout" package="com.google.android.permissioncontroller" bounds="[0,0][1000,2000]"><node text="Allow app to use camera?" class="android.widget.TextView" package="com.google.android.permissioncontroller" clickable="false" bounds="[100,600][900,700]"/><node text="Allow" class="android.widget.Button" package="com.google.android.permissioncontroller" clickable="true" bounds="[100,800][900,900]"/><node text="Deny" class="android.widget.Button" package="com.google.android.permissioncontroller" clickable="true" bounds="[100,1000][900,1100]"/></node></hierarchy>"#;
        let tree = parse_dump(xml).unwrap();
        let r = system_dialog(&tree, Some("deny")).unwrap();
        assert_eq!(r["present"], true);
        assert_eq!(r["target"]["text"], "Deny");
        assert_eq!(r["buttons"].as_array().unwrap().len(), 2);
        assert!(system_dialog(&tree, Some("x")).is_err());
        let none = parse_dump(
            r#"<hierarchy rotation="0"><node text="a" package="com.app" bounds="[0,0][10,10]"/></hierarchy>"#,
        )
        .unwrap();
        assert_eq!(system_dialog(&none, None).unwrap()["present"], false);
        assert_eq!(parse_ip(" 1.2.3.4\n"), Some("1.2.3.4".into()));
        assert_eq!(parse_ip("<html>"), None);
        assert_eq!(
            parse_signatures("    signatures=PackageSignatures{1a2b version:3, signatures:[abcd, ef01], past signatures:[]}"),
            vec!["abcd", "ef01"]
        );
    }

    #[test]
    fn package_names_are_checked() {
        assert!(check_package("com.android.chrome").is_ok());
        assert!(check_package("a.b_c1").is_ok());
        for bad in ["", "nodots", "com.x; rm -rf /", "com.x y", ".com.x", "com.x$(id)"] {
            assert!(check_package(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn getprop_and_wm_are_parsed() {
        let props = "[ro.product.model]: [Redmi A5]\n[ro.build.version.release]: [15]\n[ro.build.version.sdk]: [35]\n\
                     [ro.product.cpu.abilist]: [arm64-v8a,armeabi-v7a]\n[ro.serialno]: [ABC]\nмусор\n";
        let v = device_info(
            props,
            "Physical size: 720x1600\nOverride size: 540x1200\n",
            "Physical density: 320\n",
        );
        assert_eq!(v["model"], "Redmi A5");
        assert_eq!(v["sdk"], 35);
        assert_eq!(v["abis"], json!(["arm64-v8a", "armeabi-v7a"]));
        assert_eq!((v["screen_w"].as_u64(), v["screen_h"].as_u64()), (Some(540), Some(1200)));
        assert_eq!(v["dpi"], 320);
        let empty = device_info("", "", "");
        assert!(empty["screen_w"].is_null() && empty["sdk"].is_null());
    }

    #[test]
    fn battery_memory_and_cpu_are_parsed() {
        let b = parse_battery("Current Battery Service state:\n  AC powered: false\n  USB powered: true\n  status: 2\n  level: 87\n  temperature: 291\n");
        assert_eq!(b["level"], 87);
        assert_eq!(b["temperature_c"], 29.1);
        assert_eq!(b["charging"], true);
        assert_eq!(
            parse_meminfo("MemTotal:        3800000 kB\nMemFree: 1 kB\nMemAvailable:    1900000 kB\n"),
            (Some(3_800_000), Some(1_900_000))
        );
        let a = "cpu  100 0 100 800 0 0 0 0 0 0\ncpu0 1 1 1 1\n";
        let b2 = "cpu  150 0 150 900 0 0 0 0 0 0\n";
        assert_eq!(cpu_percent(a, b2), Some(50.0));
        assert_eq!(cpu_percent(a, a), None);
    }

    #[test]
    fn package_dump_is_parsed() {
        let dump = "Packages:\n  Package [com.example.app] (abc):\n    versionCode=42 minSdk=24 targetSdk=35\n    versionName=1.2.3\n    firstInstallTime=2026-11-01 10:00:00\n    lastUpdateTime=2026-11-10 11:00:00\n";
        let v = parse_package("com.example.app", dump);
        assert_eq!((v["installed"].clone(), v["version_code"].clone()), (json!(true), json!(42)));
        assert_eq!(v["version_name"], "1.2.3");
        assert_eq!(v["last_update"], "2026-11-10 11:00:00");
        assert_eq!(parse_package("com.none.app", "Unable to find package: com.none.app")["installed"], false);
    }

    #[test]
    fn pm_results_and_screen_state() {
        assert!(pm_result("Performing Streamed Install\nSuccess\n").is_ok());
        assert_eq!(
            pm_result("Failure [INSTALL_FAILED_VERSION_DOWNGRADE]\n").unwrap_err(),
            "Failure [INSTALL_FAILED_VERSION_DOWNGRADE]"
        );
        let s = parse_screen_state("  mWakefulness=Awake\n", "  mShowingLockscreen=true\n");
        assert_eq!((s["on"].clone(), s["locked"].clone()), (json!(true), json!(true)));
        let s = parse_screen_state("  mWakefulness=Asleep\n", "");
        assert_eq!((s["on"].clone(), s["locked"].clone()), (json!(false), json!(false)));
    }

    #[test]
    fn text_for_input_is_quoted_and_lists_are_parsed() {
        assert_eq!(input_text_arg("a b").unwrap(), "'a%sb'");
        assert_eq!(input_text_arg("it's").unwrap(), "'it'\\''s'");
        assert!(input_text_arg("привет").is_err());
        assert_eq!(parse_package_list("package:b.b\npackage:a.a\n"), vec!["a.a", "b.b"]);
        assert_eq!(parse_launchable("  packageName=x.y\n  name=z\n  packageName=x.y\n"), vec!["x.y"]);
        let f = parse_foreground("  mCurrentFocus=Window{a1b2 u0 com.app/com.app.Main}\n");
        assert_eq!((f["package"].clone(), f["activity"].clone()), (json!("com.app"), json!("com.app.Main")));
        assert!(parse_foreground("  mCurrentFocus=null\n")["package"].is_null());
        let shade = parse_foreground(
            "  mCurrentFocus=Window{a133aa7 u0 NotificationShade}\n  mFocusedApp=ActivityRecord{f37 u10 org.telegram.messenger/.DefaultIcon t1000049}\n",
        );
        assert_eq!(shade["package"], "org.telegram.messenger");
        assert_eq!(shade["activity"], ".DefaultIcon");
    }

    #[test]
    fn route_is_parsed() {
        assert_eq!(
            parse_route("1.1.1.1 via 10.0.0.1 dev rmnet0 src 10.1.2.3 uid 2000"),
            (Some("10.1.2.3".into()), Some("rmnet0".into()))
        );
        assert_eq!(parse_route(""), (None, None));
    }

    #[test]
    fn blocklist_matches_names_and_masks() {
        let l = vec!["com.bad.app".to_string(), "org.evil.*".to_string(), "*.cloner".to_string()];
        assert!(
            is_blocked(&l, "com.bad.app") && is_blocked(&l, "org.evil.x") && is_blocked(&l, "a.b.cloner")
        );
        assert!(!is_blocked(&l, "com.bad.app2") && !is_blocked(&l, "org.good") && !is_blocked(&[], "x.y"));
    }

    /// Второе пространство (pynelo, 15.12.2026): разбор ответов телефона и команды галереи другого пользователя —
    /// те же случаи, что в тестах моста pynelo (Redmi Android 11, Galaxy Android 16).
    #[test]
    fn second_space_parsing() {
        let a11 = "0\n    mResumedActivity: ActivityRecord{129a24f u0 com.miui.home/.launcher.Launcher t2}\n";
        assert_eq!(parse_phone_space(a11), (Some(0), Some(0), Some("com.miui.home".into())));
        let a16 = "10\n  ResumedActivity: ActivityRecord{21581044 u10 com.instagram.android/com.instagram.mainactivity.MainActivity t8}\n";
        assert_eq!(parse_phone_space(a16), (Some(10), Some(10), Some("com.instagram.android".into())));
        assert_eq!(parse_phone_space("0\n"), (Some(0), None, None));
        let users = parse_users("Users:\n\tUserInfo{0:Owner:c13} running\n\tUserInfo{10:Second space:400}\n\tUserInfo{999:XSpace:801010}\n");
        assert_eq!(
            users,
            vec![
                json!({"id": 0, "full": true, "running": true}),
                json!({"id": 10, "full": true, "running": false}),
                json!({"id": 999, "full": false, "running": false})
            ]
        );
        let (dest, del, ins, id) = to_user_cmds("/sdcard/DCIM/pynelo/p1/00.mp4", 10).unwrap();
        assert_eq!(dest, "/storage/emulated/10/DCIM/pynelo/p1/00.mp4");
        assert_eq!(
            del,
            "content delete --user 10 --uri content://media/external/file --where \"_data='/storage/emulated/10/DCIM/pynelo/p1/00.mp4'\""
        );
        assert_eq!(
            ins,
            "content insert --user 10 --uri content://media/external/video/media --bind _display_name:s:00.mp4 --bind relative_path:s:DCIM/pynelo/p1/ --bind mime_type:s:video/mp4"
        );
        assert!(id.starts_with("content query --user 10 --uri content://media/external/video/media --projection _id:_size"));
        assert!(to_user_cmds("/sdcard/DCIM/pynelo/p1/cover.jpg", 10).unwrap().2.contains("external/images/media"));
        assert_eq!(to_user_cmds("/sdcard/DCIM/pynelo/p1/x.txt", 10), None, "не фото и не видео");
        assert_eq!(to_user_cmds("/storage/emulated/0/x.mp4", 10), None, "только /sdcard/…");
        assert_eq!(parse_id_size("Row: 0 _id=1000000018, _size=3999934\n"), (Some(1000000018), Some(3999934)));
        assert_eq!(parse_id_size("No result found.\n"), (None, None));
        assert_eq!(parse_duration("Row: 0 _data=/storage/emulated/10/a.mp4, duration=15033\n"), Some(15033));
        assert_eq!(parse_duration("Row: 0 _data=/storage/emulated/10/a.mp4, duration=NULL\n"), None);
        assert_eq!(
            parse_component("com.instagram.android/com.instagram.mainactivity.LauncherActivity\n"),
            Some("com.instagram.android/com.instagram.mainactivity.LauncherActivity".into())
        );
        assert_eq!(parse_component("priority=0 preferredOrder=0\nNo activity found\n"), None);
        assert!(check_user_path("/storage/emulated/10/DCIM/pynelo/p/00.mp4", 10).is_ok());
        for bad in ["/storage/emulated/0/DCIM/a.mp4", "/storage/emulated/10/../0/a", "/storage/emulated/10/a b", "/sdcard/a.mp4"] {
            assert!(check_user_path(bad, 10).is_err(), "{bad}");
        }
        assert_eq!(
            clean_user_cmd(10, 1700000000),
            "content delete --user 10 --uri content://media/external/file --where \"relative_path LIKE 'DCIM/pynelo/%' AND date_added < 1700000000\""
        );
        assert_eq!(main_line("\nStarting: Intent\nError: Activity not started\n"), "Error: Activity not started");
    }

    #[test]
    fn space_arguments_are_checked() {
        let ok = [
            DeviceOp::MediaToUser { src: "/sdcard/DCIM/pynelo/p/00.mp4".into(), user: 10 },
            DeviceOp::UserMediaDelete { user: 10, paths: vec!["/storage/emulated/10/DCIM/pynelo/p/00.mp4".into()], older_than_days: None },
            DeviceOp::UserMediaDelete { user: 999, paths: vec![], older_than_days: Some(7) },
            DeviceOp::SwitchUser { user: 0 },
            DeviceOp::LaunchAppUser { package: "com.instagram.android".into(), user: 999 },
            DeviceOp::AppPermGrant { package: "com.instagram.androie".into(), users: vec![0, 999], perms: vec!["microphone".into(), "camera".into()] },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("pynelo: включите VPN (США) — «TikTok» откроется сам".into()) },
            DeviceOp::AppLock { package: "com.instagram.androie".into(), locked: None, message: None },
        ];
        for op in ok {
            assert!(check_space_op(&op).is_ok(), "{op:?}");
        }
        let bad = [
            DeviceOp::MediaToUser { src: "/sdcard/DCIM/a.mp4".into(), user: 0 },
            DeviceOp::MediaToUser { src: "/sdcard/DCIM/a.mp4".into(), user: 10_001 },
            DeviceOp::MediaToUser { src: "/data/x.mp4".into(), user: 10 },
            DeviceOp::MediaToUser { src: "/sdcard/a b.mp4".into(), user: 10 },
            DeviceOp::MediaToUser { src: "/sdcard/a.mp4;reboot".into(), user: 10 },
            DeviceOp::MediaToUser { src: "/sdcard/DCIM/x.txt".into(), user: 10 },
            DeviceOp::UserMediaDelete { user: 10, paths: vec![], older_than_days: None },
            DeviceOp::UserMediaDelete { user: 10, paths: vec![], older_than_days: Some(0) },
            DeviceOp::UserMediaDelete { user: 10, paths: vec!["/storage/emulated/0/a.mp4".into()], older_than_days: None },
            DeviceOp::UserMediaDelete { user: 10, paths: vec!["/storage/emulated/10/a'.mp4".into()], older_than_days: None },
            DeviceOp::SwitchUser { user: 10_001 },
            DeviceOp::LaunchAppUser { package: "com.x; reboot".into(), user: 10 },
            DeviceOp::AppPermGrant { package: "com.x; reboot".into(), users: vec![0], perms: vec!["camera".into()] },
            DeviceOp::AppPermGrant { package: "com.x.y".into(), users: vec![], perms: vec!["camera".into()] },
            DeviceOp::AppPermGrant { package: "com.x.y".into(), users: vec![0], perms: vec![] },
            DeviceOp::AppPermGrant { package: "com.x.y".into(), users: vec![0], perms: vec!["location".into()] },
            DeviceOp::AppLock { package: "com.android.systemui".into(), locked: Some(true), message: None },
            DeviceOp::AppLock { package: "ch.protonvpn.android".into(), locked: Some(true), message: None },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically; reboot".into(), locked: Some(true), message: None },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("x'; reboot; '".into()) },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("100% x".into()) },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("a\nb".into()) },
            DeviceOp::AppLock { package: "com.zhiliaoapp.musically".into(), locked: Some(true), message: Some("я".repeat(401)) },
        ];
        for op in bad {
            assert!(check_space_op(&op).is_err(), "{op:?}");
        }
    }

    #[test]
    fn only_social_apps_can_be_locked() {
        for ok in ["com.zhiliaoapp.musically", "com.ss.android.ugc.trill", "com.instagram.android", "com.instagram.androie", "com.zhiliaoapp.musicalla"] {
            assert!(lockable(ok), "{ok}");
        }
        for never in ["android", "com.android.settings", "com.android.shell", "com.google.android.gms", "com.samsung.android.dialer", "com.pcdock.companion", "ch.protonvpn.android", "com.instagram.android.evil", "com.instagram.andro1d", "com.instagram.andro", ""] {
            assert!(!lockable(never), "{never}");
        }
    }

    #[test]
    fn suspended_state_is_read_not_guessed() {
        let p = "com.zhiliaoapp.musically";
        let d = |user: &str| format!("Packages:\n  Package [{p}] (a1b2):\n    userId=10321\n    {user}\n    User 10: installed=true suspended=false\n");
        let line = "User 0: ceDataInode=1 installed=true hidden=false suspended=true distractionFlags=0 stopped=true";
        assert_eq!(suspended_of(&d(line), p), Ok(Some(true)));
        assert_eq!(suspended_of(&d(&line.replace("suspended=true", "suspended=false")), p), Ok(Some(false)));
        assert_eq!(suspended_of(&d(&line.replace("installed=true", "installed=false")), p), Ok(None));
        assert_eq!(suspended_of("Dexopt state:\n  Unable to find package: com.zhiliaoapp.musically", p), Ok(None));
        assert!(suspended_of(&d("User 0: installed=true stopped=true"), p).is_err(), "нет признака — не «не заблокирован»");
        assert!(suspended_of("Can't find service: package", p).is_err());
        // Данные чужого пакета своими не считаются
        assert_eq!(suspended_of(&d(line), "com.zhiliaoapp.musical"), Ok(None));
        assert!(companion_body(&DeviceOp::AppLock { package: p.into(), locked: Some(true), message: None }).is_none(), "только по ADB");
        // Очередь PackageManager стоит — приложение не отдаём; ответила чем угодно — очередь пройдена
        assert!(settled(Err("вышло время команды ADB"), LOCK_SETTLE).unwrap_err().starts_with("timeout: "));
        assert_eq!(settled(Err("нет связи"), Duration::from_secs(1)), Err("нет связи".to_string()));
        assert_eq!(settled(Ok("Error"), Duration::from_secs(73)), Ok(()));
    }

    #[test]
    fn permission_grant_replies() {
        assert_eq!(android_permission("microphone"), Some("android.permission.RECORD_AUDIO"));
        assert_eq!(android_permission("storage"), Some("android.permission.READ_EXTERNAL_STORAGE"));
        for never in ["location", "android.permission.ACCESS_FINE_LOCATION", "contacts", ""] {
            assert_eq!(android_permission(never), None, "{never}");
        }
        assert_eq!(grant_reply(""), Ok(true));
        assert_eq!(
            grant_reply("java.lang.SecurityException: Package a.b has not requested permission android.permission.CAMERA"),
            Ok(false)
        );
        assert!(grant_reply("Exception occurred while executing 'grant':\njava.lang.SecurityException: grantRuntimePermission: Neither user 2000 …").is_err());
        assert!(grant_reply("java.lang.IllegalArgumentException: Unknown package: a.b").is_err());
        // Компаньон выдать чужое разрешение не может — команда только по ADB
        assert!(companion_body(&DeviceOp::AppPermGrant { package: "a.b".into(), users: vec![0], perms: vec!["camera".into()] }).is_none());
    }

    #[test]
    fn companion_route_is_chosen_only_without_adb_on_usb() {
        let never = || -> bool { panic!("ADB спрашивать незачем") };
        // Как у автора: буфер обмена/CompanionCall и телефон без серийника — компаньон, ADB не спрашиваем
        assert!(route_via_companion(true, true, false, true, never));
        assert!(route_via_companion(false, false, false, false, never));
        // ADB-телефон и команда без тела компаньона — ADB, не спрашиваем
        assert!(!route_via_companion(false, true, false, true, never));
        assert!(!route_via_companion(false, true, true, false, never));
        // USB-телефон с серийником: ADB есть — ADB, нет (unauthorized) — компаньон
        assert!(!route_via_companion(false, true, true, true, || true));
        assert!(route_via_companion(false, true, true, true, || false));
        for op in [
            DeviceOp::PhoneSpace,
            DeviceOp::MediaToUser { src: "/sdcard/a.mp4".into(), user: 10 },
            DeviceOp::UserMediaDelete { user: 10, paths: vec![], older_than_days: Some(1) },
            DeviceOp::SwitchUser { user: 10 },
            DeviceOp::LaunchAppUser { package: "a.b".into(), user: 10 },
        ] {
            let body = companion_body(&op).unwrap();
            assert_eq!(body["op"], op.name(), "{op:?}");
        }
        assert_eq!(
            companion_body(&DeviceOp::UserMediaDelete { user: 10, paths: vec![], older_than_days: None }).unwrap(),
            json!({"op": "UserMediaDelete", "user": 10, "paths": [], "older_than_days": null})
        );
    }

    #[test]
    fn public_ip_over_toybox_nc() {
        assert_eq!(http_parts("http://api.ipify.org"), Some(("api.ipify.org".into(), 80, "/".into())));
        assert_eq!(http_parts("http://api.ipify.org?format=json"), Some(("api.ipify.org".into(), 80, "/?format=json".into())));
        assert_eq!(http_parts("http://10.0.0.1:8080/ip/v4"), Some(("10.0.0.1".into(), 8080, "/ip/v4".into())));
        for bad in ["https://api.ipify.org", "http://", "http://a.b:0/", "http://a.b:x/", "http://-a.b/", "http://a b/", "http://a.b/'x", "ftp://a.b"] {
            assert_eq!(http_parts(bad), None, "{bad}");
        }
        assert_eq!(
            nc_http_command("http://api.ipify.org").unwrap(),
            "(printf 'GET / HTTP/1.0\\r\\nHost: api.ipify.org\\r\\nConnection: close\\r\\n\\r\\n'; sleep 3) | toybox nc -w 5 api.ipify.org 80"
        );
        let nc = nc_http_command("http://h.example:8080/a%20b").unwrap();
        assert!(nc.contains("GET /a%%20b HTTP/1.0") && nc.contains("Host: h.example:8080") && nc.ends_with("nc -w 5 h.example 8080"), "{nc}");
        assert_eq!(nc_http_command("https://app.pynelo.com/api/v1/ip"), None);
        // curl и wget нет (Redmi Android 11), ответ nc — заголовки, пустая строка, адрес
        let out = "/system/bin/sh: curl: not found\ntoybox: Unknown command wget\nHTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 11\r\n\r\n89.232.6.15";
        assert_eq!(parse_ip_reply(out), Some("89.232.6.15".into()));
        assert_eq!(parse_ip_reply("HTTP/1.0 200 OK\r\n\r\n{\"ip\":\"2001:db8::1\"}\n"), Some("2001:db8::1".into()));
        assert_eq!(parse_ip_reply(" 1.2.3.4\n"), Some("1.2.3.4".into()));
        let moved = "curl: not found\nHTTP/1.1 301 Moved Permanently\r\nLocation: https://x/\r\n\r\nMoved Permanently";
        assert_eq!(parse_ip_reply(moved), None);
        assert_eq!(http_status(moved), Some("HTTP/1.1 301 Moved Permanently"));
        assert_eq!(parse_ip_reply("curl: not found\ntoybox: Unknown command wget\n"), None);
        // https (адрес pynelo) — nc идёт к эху адреса по http, http — к самому адресу
        let https = public_ip_command("https://app.pynelo.com/api/v1/ip");
        assert!(https.starts_with("{ curl -s -m 5 'https://app.pynelo.com/api/v1/ip' && echo && echo pcdock-via:curl; } || "), "{https}");
        assert!(https.contains("{ toybox wget -q -T 5 -O - 'https://app.pynelo.com/api/v1/ip' && echo && echo pcdock-via:wget; } || "), "{https}");
        assert!(https.contains(&format!("{{ {}; echo; echo pcdock-via:nc; }}", nc_http_command("http://api.ipify.org/").unwrap())), "{https}");
        // Ровно эта строка проверена на Redmi Android 11 (15.12.2026): curl и wget нет, адрес — через nc
        assert_eq!(
            https,
            "{ curl -s -m 5 'https://app.pynelo.com/api/v1/ip' && echo && echo pcdock-via:curl; } || { toybox wget -q -T 5 -O - 'https://app.pynelo.com/api/v1/ip' && echo && echo pcdock-via:wget; } || { (printf 'GET / HTTP/1.0\\r\\nHost: api.ipify.org\\r\\nConnection: close\\r\\n\\r\\n'; sleep 3) | toybox nc -w 5 api.ipify.org 80; echo; echo pcdock-via:nc; }"
        );
        let http = public_ip_command("http://10.0.0.1:8080/ip");
        assert!(http.contains("Host: 10.0.0.1:8080") && http.contains("toybox nc -w 5 10.0.0.1 8080") && !http.contains("ipify"), "{http}");
        let (rest, via) = split_via(&format!("{out}\npcdock-via:nc\n"));
        assert_eq!((parse_ip_reply(&rest), via.as_deref()), (Some("89.232.6.15".into()), Some("nc")));
        let (rest, via) = split_via("1.2.3.4\npcdock-via:curl\n");
        assert_eq!((parse_ip_reply(&rest), via.as_deref()), (Some("1.2.3.4".into()), Some("curl")));
        assert_eq!(split_via("x").1, None);
    }

    #[test]
    fn buttons_have_codes() {
        assert_eq!(button_keycode("back"), Some("KEYCODE_BACK"));
        assert_eq!(button_keycode("rm -rf"), None);
    }
}
