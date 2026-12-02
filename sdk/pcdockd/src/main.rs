//! `pcdockd` — демон док-станции.
//!
//! Режимы: `--auto` находит всё сам (USB, ADB, serial-трубы),
//! без него — явный список `--phone`. С `--auto` работают `--except`
//! и `--no-usb/--no-adb` (serial — только с `--serial`); без `--auto` `--phone` это «только эти».

use clap::Parser;
use pcdock_farm::{Farm, FarmConfig, PhoneSpec};
use pcdock_serve::Serve;

/// Демон PC Dock: трубки на любых транспортах, один протокол наружу.
#[derive(Debug, Parser)]
#[command(name = "pcdockd", version)]
struct Args {
    /// Найти всё сам: USB, ADB, serial-трубы.
    #[arg(long, short = 'a')]
    auto: bool,

    /// Стартовать без телефонов: их закрепляет клиент командой `Pin`.
    #[arg(long)]
    manual: bool,

    /// Закреплённый телефон: принимается всегда. Формат: `usb` (любой USB-телефон),
    /// `usb:1-2.3` (на этом USB-порту), `usb:СЕРИЙНИК`, `adb:СЕРИЙНИК`, `serial:ПУТЬ`.
    /// Без --auto это «только эти». Можно несколько раз.
    #[arg(long = "phone")]
    phones: Vec<String>,

    /// Пропустить при --auto: семейство (`usb`), `usb:1-2.3`, `adb:СЕРИЙНИК` или серийник.
    #[arg(long = "except")]
    except: Vec<String>,

    /// APK серверного процесса для ADB-режима (`server-adb-debug.apk`): без диалога записи экрана.
    #[arg(long = "server-apk")]
    server_apk: Option<std::path::PathBuf>,

    /// Включить передачу файлов на телефоны и с них (по ADB). Без этого файловые команды отключены.
    #[arg(long = "files")]
    files: bool,

    /// Выключить команды над телефоном (сведения, приложения, установка, журнал, питание, сеть, кнопки). Они работают по ADB.
    #[arg(long = "no-device-ops")]
    no_device_ops: bool,

    /// Разрешить full-клиентам отключение проверки APK и подтверждение системных диалогов.
    #[arg(long)]
    allow_dangerous_device_ops: bool,

    /// Папка на телефоне, доступная для файлов (можно несколько раз). По умолчанию: /sdcard,
    /// /storage/emulated/0, /data/local/tmp.
    #[arg(long = "files-root")]
    files_roots: Vec<String>,

    /// Адрес сервера ADB (по умолчанию локальный 127.0.0.1:5037).
    #[arg(long = "adb-server")]
    adb_server: Option<String>,

    /// Дополнительный производитель USB (VID, шестнадцатеричный, например `0x2a70`). Можно несколько раз.
    #[arg(long = "vid", value_parser = parse_vid)]
    vids: Vec<u16>,

    /// Поправка ориентации касания AOA: СЕРИЙНИК=0|90|180|270. Можно повторять.
    #[arg(long, value_parser = parse_touch_rotation)]
    usb_touch_rotation: Vec<(String, u8)>,

    /// Путь для отдельного телефона: `СЕРИЙНИК=usb|adb|serial` (важнее общего порядка). Можно несколько раз.
    #[arg(long = "prefer", value_parser = parse_prefer)]
    prefer: Vec<(String, pcdock_core::link::Transport)>,

    /// Не переходить на другой путь, если выбранный не стал рабочим (приложения нет, нет прав).
    #[arg(long = "no-fallback")]
    no_fallback: bool,

    /// Выключить семейство при --auto.
    #[arg(long = "no-usb")]
    no_usb: bool,
    #[arg(long = "no-adb")]
    no_adb: bool,
    /// Искать serial-трубы (ttyACM, ttyUSB). По умолчанию выключено: порты открываются и получают байты
    /// протокола, а на них могут сидеть чужие устройства.
    #[arg(long = "serial")]
    serial: bool,

    /// Пароль для клиентов (первое сообщение `{"op":"Auth","token":"…"}`). Можно задать переменной
    /// `PCDOCK_TOKEN`. Для любого слушателя нужен токен.
    #[arg(long)]
    token: Option<String>,

    /// Токен с ограниченной ролью: `РОЛЬ=ТОКЕН` (`view`, `input`, `nofiles`).
    /// Можно повторять.
    #[arg(long = "role-token")]
    role_tokens: Vec<String>,

    /// Слушать TCP (протокол с конвертом). Пусто = не слушать.
    #[arg(long, default_value = "127.0.0.1:9001")]
    tcp: Option<String>,
    #[arg(long = "no-tcp")]
    no_tcp: bool,

    /// Слушать веб-сокеты (браузеры). Пусто = не слушать.
    #[arg(long, default_value = "127.0.0.1:9002")]
    ws: Option<String>,
    #[arg(long = "no-ws")]
    no_ws: bool,

    /// Дополнительный Origin для WebSocket, например https://dock.example.com. Можно повторять.
    #[arg(long)]
    ws_origin: Vec<String>,

    /// Локальная труба (unix-сокет / именованный пайп). Пусто = не слушать.
    #[arg(long, default_value = "pcdock")]
    local: Option<String>,
    #[arg(long = "no-local")]
    no_local: bool,

    /// Имя хоста в HELLO.
    #[arg(long, default_value = "pcdockd/1.0")]
    name: String,

    /// Подробные логи (-v debug, -vv trace). Без флага — info.
    #[arg(short = 'v', action = clap::ArgAction::Count)]
    verbose: u8,

    /// Видео/звук по умолчанию для новых трубок.
    #[arg(long, default_value_t = true)]
    video: bool,
    #[arg(long, conflicts_with = "video")]
    no_video: bool,
    #[arg(long, default_value_t = false)]
    audio: bool,
}

fn parse_prefer(s: &str) -> Result<(String, pcdock_core::link::Transport), String> {
    use pcdock_core::link::Transport;
    let (serial, t) = s.split_once('=').ok_or_else(|| format!("{s:?}: нужно СЕРИЙНИК=usb|adb|serial"))?;
    let t = match t {
        "usb" => Transport::Usb,
        "adb" => Transport::Adb,
        "serial" => Transport::Serial,
        _ => return Err(format!("{s:?}: транспорт usb, adb или serial")),
    };
    Ok((serial.to_string(), t))
}

fn parse_vid(s: &str) -> Result<u16, String> {
    u16::from_str_radix(s.trim_start_matches("0x").trim_start_matches("0X"), 16)
        .map_err(|_| format!("{s:?}: нужен VID в шестнадцатеричном виде, например 0x2a70"))
}

fn parse_touch_rotation(s: &str) -> Result<(String, u8), String> {
    let (serial, degrees) = s.split_once('=').ok_or("нужно СЕРИЙНИК=0|90|180|270")?;
    let offset = match degrees {
        "0" => 0,
        "90" => 1,
        "180" => 2,
        "270" => 3,
        _ => return Err("угол должен быть 0, 90, 180 или 270".into()),
    };
    if serial.is_empty() {
        return Err("нужен серийник телефона".into());
    }
    Ok((serial.into(), offset))
}

fn main() {
    let args = Args::parse();
    let level = match args.verbose {
        0 => "info",
        1 => "debug",
        _ => "trace",
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level)).init();
    let token = args.token.clone().or_else(|| std::env::var("PCDOCK_TOKEN").ok()).filter(|t| !t.is_empty());
    if token.is_none()
        && args.role_tokens.is_empty()
        && [(!args.no_tcp, &args.tcp), (!args.no_ws, &args.ws), (!args.no_local, &args.local)]
            .iter()
            .any(|(on, addr)| *on && addr.as_ref().is_some_and(|a| !a.is_empty()))
    {
        log::error!(
            "для TCP, WebSocket и локальной трубы нужен токен (--token, PCDOCK_TOKEN или --role-token)"
        );
        std::process::exit(2);
    }
    let mut pinned = Vec::new();
    for spec in &args.phones {
        match PhoneSpec::parse(spec) {
            Ok(p) => pinned.push(p),
            Err(e) => {
                log::error!("--phone {spec}: {e}");
                std::process::exit(2);
            }
        }
    }
    if !args.auto && pinned.is_empty() && !args.manual {
        log::error!("нужен --auto или хотя бы один --phone (см. --help)");
        std::process::exit(2);
    }
    let mut vendor_ids = FarmConfig::default().vendor_ids;
    for v in &args.vids {
        if !vendor_ids.contains(v) {
            vendor_ids.push(*v);
        }
    }
    let cfg = FarmConfig {
        vendor_ids,
        server_apk: args.server_apk.clone().or(FarmConfig::default().server_apk),
        adb_server: args.adb_server.clone(),
        usb_touch_rotation: args.usb_touch_rotation.iter().cloned().collect(),
        prefer: args.prefer.iter().cloned().collect(),
        fallback_after: if args.no_fallback { None } else { FarmConfig::default().fallback_after },
        name: args.name.clone(),
        video: args.video && !args.no_video,
        audio: args.audio,
        auto: args.auto,
        manual: args.manual,
        except: args.except.clone(),
        pinned,
        usb: !args.no_usb,
        adb: !args.no_adb,
        serial: args.serial,
        ..FarmConfig::default()
    };
    // Ферма стартует пустой: телефоны подхватываются по мере появления (plug&play).
    let device_apk = cfg.server_apk.clone();
    let daemon = match Farm::from_config(cfg) {
        Ok((farm, warnings)) => {
            for w in warnings {
                log::warn!("{w}");
            }
            farm
        }
        Err(e) => {
            log::error!("{e}");
            std::process::exit(2);
        }
    };

    let files = args.files.then(|| {
        pcdock_serve::FileOptions::adb(
            args.adb_server.clone(),
            (!args.files_roots.is_empty()).then(|| args.files_roots.clone()),
        )
    });
    if let Some(f) = &files {
        log::info!("передача файлов включена, папки: {}", f.roots.join(", "));
    }
    let device: Option<std::sync::Arc<dyn pcdock_serve::DeviceBackend>> = (!args.no_device_ops)
        .then(|| std::sync::Arc::new(
            pcdock_serve::AdbDevice::new(args.adb_server.clone()).with_server_apk(device_apk)
        ) as _);
    let serve = Serve::with_device(daemon, token, files, device);
    if args.allow_dangerous_device_ops {
        serve.allow_dangerous_device_ops();
    }
    for origin in &args.ws_origin {
        if let Err(e) = serve.allow_ws_origin(origin) {
            log::error!("--ws-origin: {e}");
            std::process::exit(2);
        }
    }
    for rt in &args.role_tokens {
        let Some((role, tok)) = rt.split_once('=') else {
            log::error!("--role-token: нужен вид РОЛЬ=ТОКЕН");
            std::process::exit(2);
        };
        if let Err(e) = serve.add_role_token(tok, role) {
            log::error!("--role-token: {e}");
            std::process::exit(2);
        }
    }
    let mut listening = false;
    if !args.no_tcp {
        match args.tcp.as_deref().unwrap_or("") {
            "" => {}
            addr => match serve.run_tcp(addr) {
                Ok(bound) => {
                    listening = true;
                    log::info!("TCP: {bound}");
                }
                Err(e) => log::error!("TCP {addr} не встал: {e}"),
            },
        }
    }
    if !args.no_ws {
        match args.ws.as_deref().unwrap_or("") {
            "" => {}
            addr => match serve.run_ws(addr) {
                Ok(bound) => {
                    listening = true;
                    log::info!("WS: {bound}");
                }
                Err(e) => log::error!("WS {addr} не встал: {e}"),
            },
        }
    }
    if !args.no_local {
        match args.local.as_deref().unwrap_or("") {
            "" => {}
            name => match serve.run_local(name) {
                Ok(()) => {
                    listening = true;
                    log::info!("local: {name}");
                }
                Err(e) => log::error!("local {name} не встал: {e}"),
            },
        }
    }

    if !listening {
        log::error!("ни один клиентский интерфейс не запущен");
        std::process::exit(2);
    }

    log::info!("pcdockd работает, трубки: {:?}", serve.daemon().lock().unwrap().phones());
    // Воркеры и слушатели живут в своих потоках; главный ждёт сигнала завершения (Ctrl+C, SIGTERM).
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    if let Err(e) = ctrlc::set_handler(move || {
        let _ = stop_tx.send(());
    }) {
        log::warn!("обработчик завершения не встал ({e}): при остановке телефоны не будут возвращены в обычный режим");
        loop {
            std::thread::sleep(std::time::Duration::from_secs(3600));
        }
    }
    let _ = stop_rx.recv();
    log::info!("завершаюсь: останавливаю телефоны и возвращаю их в обычный режим");
    // Подменяем ферму пустой и выбрасываем прежнюю: потоки телефонов останавливаются, USB сбрасывается.
    let farm = serve.daemon().clone();
    let old = std::mem::replace(&mut *farm.lock().unwrap(), Farm::new());
    old.shutdown();
    log::info!("готово");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_can_be_disabled() {
        let defaults = Args::try_parse_from(["pcdockd"]).unwrap();
        assert!(defaults.video && !defaults.no_video);
        let disabled = Args::try_parse_from(["pcdockd", "--no-video"]).unwrap();
        assert!(!(disabled.video && !disabled.no_video));
    }
}
