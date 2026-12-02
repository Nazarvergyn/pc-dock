//! Передача файлов между клиентом и телефоном (по ADB), потоком через демон: на диск ПК ничего не пишется,
//! путь на ПК от клиента не принимается. Доступны только папки из списка разрешённых.

use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use pcdock_adb::{check_remote_path, Adb, PushWriter};

/// Папки на телефоне, куда можно писать и откуда можно читать по умолчанию.
pub const DEFAULT_ROOTS: [&str; 3] = ["/sdcard", "/storage/emulated/0", "/data/local/tmp"];

/// Предельный размер одного файла.
pub const MAX_FILE: u64 = 8 * 1024 * 1024 * 1024;

const ACTIVE: u8 = 0;
const CANCELLED: u8 = 1;
const FINISHING: u8 = 2;

/// Согласует отмену с переходом к необратимому завершению передачи.
#[derive(Default)]
pub struct FileTransferState(AtomicU8);

impl FileTransferState {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire) == CANCELLED
    }

    pub(crate) fn cancel(&self) -> bool {
        match self.0.compare_exchange(ACTIVE, CANCELLED, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) | Err(CANCELLED) => true,
            Err(_) => false,
        }
    }

    pub fn begin_finish(&self) -> Result<(), String> {
        self.0.compare_exchange(ACTIVE, FINISHING, Ordering::AcqRel, Ordering::Acquire)
            .map(|_| ())
            .map_err(|phase| if phase == CANCELLED {
                "передача отменена".into()
            } else {
                "передача уже завершается".into()
            })
    }
}

/// Запись файла на телефон.
pub trait FileWriter: Send {
    fn write(&mut self, data: &[u8]) -> Result<(), String>;
    /// Завершает запись и проверяет итог: `size` — ожидаемый размер, `media` — сообщить галерее.
    fn finish(self: Box<Self>, size: u64, media: bool) -> Result<(), String>;

    /// Проверяет флаг перед завершением записи. Для синхронизации с отменой служит `finish_transfer`.
    fn finish_if_active(self: Box<Self>, size: u64, media: bool, cancel: &AtomicBool) -> Result<(), String> {
        if cancel.load(Ordering::Acquire) {
            return Err("передача отменена".into());
        }
        self.finish(size, media)
    }

    /// Вызывает `begin_finish` перед необратимым изменением файла назначения.
    fn finish_transfer(self: Box<Self>, size: u64, media: bool, state: &FileTransferState) -> Result<(), String> {
        state.begin_finish()?;
        self.finish_if_active(size, media, &AtomicBool::new(false))
    }
}

/// Что демону нужно от телефона для работы с файлами.
pub trait FileBackend: Send + Sync {
    fn put(&self, serial: &str, dest: &str) -> Result<Box<dyn FileWriter>, String>;
    /// Размер и читатель, который отдаёт ровно столько байт (иначе ошибка).
    fn get(&self, serial: &str, src: &str) -> Result<(u64, Box<dyn Read + Send>), String>;
    fn list(&self, serial: &str, path: &str) -> Result<Vec<String>, String>;
    fn delete(&self, serial: &str, path: &str) -> Result<(), String>;
}

/// Настройки передачи файлов.
pub struct FileOptions {
    pub backend: std::sync::Arc<dyn FileBackend>,
    /// Разрешённые папки на телефоне.
    pub roots: Vec<String>,
}

impl FileOptions {
    /// Файлы по ADB: `adb_server` — адрес сервера ADB (`None`: локальный).
    pub fn adb(adb_server: Option<String>, roots: Option<Vec<String>>) -> Self {
        let adb = match adb_server {
            Some(a) => Adb::new(a),
            None => Adb::local(),
        };
        let roots = roots.unwrap_or_else(|| DEFAULT_ROOTS.iter().map(|s| s.to_string()).collect());
        Self { backend: std::sync::Arc::new(AdbFiles { adb, roots: roots.clone() }), roots }
    }

    /// Проверяет путь: форма и разрешённая папка.
    pub fn check(&self, path: &str) -> Result<(), String> {
        check_path(path, &self.roots)
    }
}

struct AdbFiles {
    adb: Adb,
    roots: Vec<String>,
}

fn check_path(path: &str, roots: &[String]) -> Result<(), String> {
    check_remote_path(path)?;
    if roots.iter().any(|r| path == r || path.starts_with(&format!("{}/", r.trim_end_matches('/')))) {
        Ok(())
    } else {
        Err(format!("путь {path} вне разрешённых папок ({})", roots.join(", ")))
    }
}

fn enter_dir(dir: &str, roots: &[String]) -> Result<String, String> {
    let mut args = Vec::new();
    for root in roots {
        check_remote_path(root)?;
        args.push(format!("'{root}'"));
    }
    Ok(format!(
        "allowed() {{ for base in {}; do \
         root=$(readlink -f -- \"$base\") || continue; \
         case \"$1/\" in \"${{root%/}}/\"*) return 0;; esac; \
         done; return 1; }}; \
         cd -P -- '{dir}' && current=$(pwd -P) && allowed \"$current\" || exit 1; ",
        args.join(" ")
    ))
}

fn parent_and_name(path: &str) -> Result<(&str, &str), String> {
    let (parent, name) = path.rsplit_once('/').ok_or("нужен абсолютный путь")?;
    if matches!(name, "" | "." | "..") {
        return Err("нужно имя файла".into());
    }
    Ok((if parent.is_empty() { "/" } else { parent }, name))
}

/// Открывает обычный файл и проверяет путь открытого дескриптора. Чтение идёт из того же дескриптора.
pub(crate) fn open_checked_file(path: &str, roots: &[String]) -> Result<String, String> {
    check_path(path, roots)?;
    let (parent, name) = parent_and_name(path)?;
    let enter = enter_dir(parent, roots)?;
    Ok(format!(
        "{enter} [ -f './{name}' ] || exit 1; exec 3< './{name}' || exit 1; \
         source=/proc/$$/fd/3; resolved=$(readlink -f -- \"$source\") && \
         allowed \"$resolved\" && [ -f \"$source\" ] || exit 1; "
    ))
}

struct StagedUpload {
    adb: Adb,
    serial: String,
    enter_parent: String,
    stage: String,
}

impl StagedUpload {
    fn enter_stage(&self) -> String {
        format!(
            "{} exec 4< . || exit 1; cd -P -- '{}' && \
             [ \"$(pwd -P)\" = \"${{current%/}}/{}\" ] || exit 1; ",
            self.enter_parent, self.stage, self.stage.trim_start_matches("./"),
        )
    }
}

impl Drop for StagedUpload {
    fn drop(&mut self) {
        let command = format!(
            "{} rm -f -- ./data; cd /; rmdir -- '/proc/'$$'/fd/4/{}'",
            self.enter_stage(), self.stage.trim_start_matches("./"),
        );
        let _ = self.adb.exec_text(&self.serial, &command);
    }
}

struct AdbWriter {
    inner: PushWriter,
    staging: StagedUpload,
    dest: String,
}

impl FileWriter for AdbWriter {
    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.inner.write(data)
    }

    fn finish(self: Box<Self>, size: u64, media: bool) -> Result<(), String> {
        self.finish_transfer(size, media, &FileTransferState::default())
    }

    fn finish_transfer(self: Box<Self>, size: u64, media: bool, state: &FileTransferState) -> Result<(), String> {
        let Self { inner, staging, dest } = *self;
        inner.finish()?;
        let (_, name) = parent_and_name(&dest)?;
        let command = format!(
            "{} [ \"$(stat -c %s ./data)\" = '{size}' ] && \
             mv -fT -- ./data \"/proc/$$/fd/4/{name}\" && printf 'ok\\n'",
            staging.enter_stage()
        );
        state.begin_finish()?;
        let result = staging.adb.exec_text(&staging.serial, &command)?;
        if result.trim() != "ok" {
            return Err(format!("не удалось сохранить {dest}: {}", result.trim()));
        }
        if media {
            let _ = staging.adb.media_scan(&staging.serial, &dest);
        }
        Ok(())
    }
}

/// Читатель файла с проверкой, что отдан весь файл.
struct PullReader {
    inner: BufReader<std::net::TcpStream>,
    size: u64,
    read: u64,
}

impl Read for PullReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.read >= self.size {
            return Ok(0);
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let want = (buf.len() as u64).min(self.size - self.read) as usize;
        let n = self.inner.read(&mut buf[..want])?;
        if n == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "файл прочитан не полностью"));
        }
        self.read += n as u64;
        Ok(n)
    }
}

impl FileBackend for AdbFiles {
    fn put(&self, serial: &str, dest: &str) -> Result<Box<dyn FileWriter>, String> {
        check_path(dest, &self.roots)?;
        let (parent, _) = parent_and_name(dest)?;
        let enter_parent = enter_dir(parent, &self.roots)?;
        let stage = self.adb.exec_text(serial, &format!("{enter_parent} umask 077; mktemp -d './.pcdock-XXXXXXXX'"))?;
        let stage = stage.trim();
        if !stage.strip_prefix("./.pcdock-")
            .is_some_and(|suffix| suffix.len() == 8 && suffix.bytes().all(|b| b.is_ascii_alphanumeric()))
        {
            return Err("не удалось создать временный каталог для загрузки".into());
        }
        let staging = StagedUpload {
            adb: Adb::new(self.adb.addr()),
            serial: serial.to_string(),
            enter_parent,
            stage: stage.to_owned(),
        };
        let command = format!("{} umask 077; set -C; cat > ./data || echo 'ошибка записи'", staging.enter_stage());
        let inner = self.adb.open_push_command(serial, &command, dest)?;
        Ok(Box::new(AdbWriter { inner, staging, dest: dest.to_owned() }))
    }

    fn get(&self, serial: &str, src: &str) -> Result<(u64, Box<dyn Read + Send>), String> {
        let open = open_checked_file(src, &self.roots)?;
        let command = format!("{open} stat -Lc %s \"$source\" && exec cat <&3 2>/dev/null");
        let stream = self.adb.open_service(serial, &format!("exec:{command}"))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(30))).map_err(|e| e.to_string())?;
        let mut inner = BufReader::new(stream);
        let mut header = String::new();
        (&mut inner).take(32).read_line(&mut header).map_err(|e| e.to_string())?;
        let size = header.strip_suffix('\n').and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(|| format!("не удалось открыть {src}"))?;
        inner.get_ref().set_read_timeout(Some(std::time::Duration::from_millis(250))).map_err(|e| e.to_string())?;
        Ok((size, Box::new(PullReader { inner, size, read: 0 })))
    }

    fn list(&self, serial: &str, path: &str) -> Result<Vec<String>, String> {
        check_path(path, &self.roots)?;
        let dir = enter_dir(path, &self.roots)?;
        let out = self.adb.exec_text(serial, &format!("{dir} ls -1p && printf '\\npcdock-ok\\n'"))?;
        let names = out.strip_suffix("\npcdock-ok\n").ok_or_else(|| format!("не удалось прочитать {path}"))?;
        Ok(names.lines().filter(|name| !name.is_empty()).map(String::from).collect())
    }

    fn delete(&self, serial: &str, path: &str) -> Result<(), String> {
        check_path(path, &self.roots)?;
        let (parent, name) = parent_and_name(path)?;
        let enter = enter_dir(parent, &self.roots)?;
        let out = self.adb.exec_text(serial, &format!("{enter} rm -f -- './{name}' && printf 'ok\\n'"))?;
        if out.trim() == "ok" { Ok(()) } else { Err(format!("не удалось удалить {path}")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opts() -> FileOptions {
        FileOptions::adb(None, None)
    }

    #[test]
    fn only_allowed_folders_pass() {
        let o = opts();
        for ok in ["/sdcard/a.png", "/sdcard", "/storage/emulated/0/DCIM/x.jpg", "/data/local/tmp/f"] {
            assert!(o.check(ok).is_ok(), "{ok}");
        }
        for bad in
            ["/data/data/com.app/db", "/system/bin/sh", "/sdcardx/a", "/sdcard/../data", "/", "/etc/hosts"]
        {
            assert!(o.check(bad).is_err(), "{bad}");
        }
    }
}
