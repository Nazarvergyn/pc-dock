use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;

const KEEP_LATEST: usize = 128;
const KEEP_FOR_MS: u64 = 14 * 24 * 60 * 60 * 1000;

fn managed_entry(id: &str, prefix: char) -> bool {
    id.strip_prefix(prefix).is_some_and(|suffix| {
        !suffix.is_empty() && suffix.len() <= 24 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

pub(crate) fn create_entry(dir: &Path, prefix: char) -> io::Result<(String, PathBuf)> {
    loop {
        let id = random_id(prefix)?;
        let path = dir.join(&id);
        match fs::create_dir(&path) {
            Ok(()) => return Ok((id, path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

pub(crate) fn random_id(prefix: char) -> io::Result<String> {
    use std::fmt::Write;
    let mut bytes = [0; 12];
    getrandom::getrandom(&mut bytes).map_err(|e| io::Error::other(e.to_string()))?;
    let mut id = String::with_capacity(25);
    id.push(prefix);
    for byte in bytes {
        let _ = write!(id, "{byte:02x}");
    }
    Ok(id)
}

type Summarize = fn(&str, &Value) -> Value;

pub(crate) struct History {
    dir: PathBuf,
    filename: &'static str,
    summarize: Summarize,
    entries: Mutex<HashMap<String, Value>>,
    unsaved: Mutex<HashMap<String, Value>>,
}

impl History {
    pub(crate) fn open(
        dir: PathBuf,
        prefix: char,
        filename: &'static str,
        summarize: Summarize,
    ) -> io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let mut entries = HashMap::new();
        let mut incomplete = Vec::new();
        let now = now_ms();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(id) = entry.file_name().into_string() else { continue };
            if !managed_entry(&id, prefix) {
                continue;
            }
            if let Ok(text) = fs::read_to_string(entry.path().join(filename)) {
                match serde_json::from_str::<Value>(&text) {
                    Ok(report) if report["finished"].is_u64() => {
                        let summary = summarize(&id, &report);
                        entries.insert(id, summary);
                        continue;
                    }
                    _ => log::warn!("повреждённый отчёт: {}", entry.path().display()),
                }
            }
            if let Ok(modified) = entry.metadata().and_then(|meta| meta.modified()) {
                let finished = modified.duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
                incomplete.push((finished, entry.path()));
            }
        }
        incomplete.sort_unstable_by(|a, b| b.cmp(a));
        for (index, (finished, path)) in incomplete.into_iter().enumerate() {
            if index >= KEEP_LATEST || now.saturating_sub(finished) > KEEP_FOR_MS {
                remove_entry(&path);
            }
        }
        let index = Self { dir, filename, summarize, entries: Mutex::new(entries), unsaved: Mutex::default() };
        index.prune(now, KEEP_LATEST);
        Ok(index)
    }

    pub(crate) fn get(&self, id: &str) -> Option<Value> {
        self.entries.lock().unwrap().get(id).cloned()
    }

    pub(crate) fn list(&self) -> Vec<Value> {
        self.entries.lock().unwrap().values().cloned().collect()
    }

    fn write_report(&self, id: &str, report: &Value) -> io::Result<()> {
        let dir = self.dir.join(id);
        let temporary = dir.join("report.tmp");
        let bytes = serde_json::to_vec_pretty(report).map_err(io::Error::other)?;
        fs::write(&temporary, bytes)?;
        fs::rename(temporary, dir.join(self.filename))
    }

    pub(crate) fn report(&self, id: &str) -> Option<Value> {
        let mut unsaved = self.unsaved.lock().unwrap();
        if let Some(report) = unsaved.get(id) {
            let report = report.clone();
            if self.write_report(id, &report).is_ok() {
                unsaved.remove(id);
            }
            return Some(report);
        }
        drop(unsaved);
        serde_json::from_slice(&fs::read(self.dir.join(id).join(self.filename)).ok()?).ok()
    }

    pub(crate) fn finish(&self, id: &str, report: &mut Value) {
        if let Err(error) = self.write_report(id, report) {
            let message = format!("не удалось сохранить отчёт {id}: {error}");
            log::error!("{message}");
            report["storage_error"] = Value::String(message.clone());
            report["status"] = Value::from("error");
            if let Some(inner) = report.get_mut("report") {
                let detail = match inner["error"].as_str() {
                    Some(detail) => format!("{detail}\n{message}"),
                    None => message,
                };
                inner["error"] = Value::String(detail);
                inner["status"] = Value::from("error");
                inner["errors"] = Value::from(inner["errors"].as_u64().unwrap_or(0) + 1);
            }
            self.unsaved.lock().unwrap().insert(id.into(), report.clone());
        }
        let summary = (self.summarize)(id, report);
        self.entries.lock().unwrap().insert(id.into(), summary);
        self.prune(now_ms(), KEEP_LATEST);
    }

    fn prune(&self, now: u64, keep: usize) {
        let stale = {
            let mut entries = self.entries.lock().unwrap();
            let mut recent: Vec<_> =
                entries.iter().map(|(id, v)| (v["finished"].as_u64().unwrap_or(0), id.clone())).collect();
            recent.sort_unstable_by(|a, b| b.cmp(a));
            let mut stale = Vec::new();
            for (index, (finished, id)) in recent.into_iter().enumerate() {
                if index >= keep || now.saturating_sub(finished) > KEEP_FOR_MS {
                    entries.remove(&id);
                    stale.push(id);
                }
            }
            stale
        };
        for id in stale {
            self.unsaved.lock().unwrap().remove(&id);
            remove_entry(&self.dir.join(id));
        }
    }
}

fn remove_entry(path: &Path) {
    if let Err(e) = fs::remove_dir_all(path) {
        if e.kind() != io::ErrorKind::NotFound {
            log::warn!("не удалось удалить старый прогон {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn history_loads_existing_reports_and_removes_entries_beyond_retention() {
        let (.., root) = create_entry(&std::env::temp_dir(), 'h').unwrap();
        let (first, path) = create_entry(&root, 'r').unwrap();
        let (second, _) = create_entry(&root, 'r').unwrap();
        assert_ne!(first, second);
        let now = now_ms();
        fs::write(path.join("run.json"), json!({"finished": now - 1}).to_string()).unwrap();
        let index = History::open(root.clone(), 'r', "run.json", |_, report| report.clone()).unwrap();
        assert_eq!(index.list().len(), 1);
        index.finish(&second, &mut json!({"finished": now}));
        index.prune(now, 1);
        assert_eq!(index.list(), vec![json!({"finished": now})]);
        assert!(!path.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn startup_cleans_abandoned_generated_directories_without_touching_other_folders() {
        let (_, root) = create_entry(&std::env::temp_dir(), 'h').unwrap();
        for index in 0..KEEP_LATEST + 2 {
            fs::create_dir(root.join(format!("r{index:x}"))).unwrap();
        }
        fs::create_dir(root.join("readme")).unwrap();
        History::open(root.clone(), 'r', "run.json", |_, report| report.clone()).unwrap();
        assert_eq!(fs::read_dir(&root).unwrap().count(), KEEP_LATEST + 1);
        assert!(root.join("readme").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
