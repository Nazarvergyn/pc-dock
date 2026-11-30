//! Хранилище сценариев: файлы `<id>.lua` в папке `scripts/` и `index.json` рядом с ними, где каждому id
//! соответствует читаемое имя. Имена файлов выдаёт хранилище; путь от клиента никогда не используется.

use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

/// Предельный размер сценария.
pub const MAX_SOURCE: usize = 1024 * 1024;
const MAX_SCRIPTS: usize = 512;

/// Запись индекса сценария.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScriptMeta {
    pub id: String,
    pub name: String,
    pub created_ms: u64,
    pub updated_ms: u64,
    pub size: usize,
}

impl ScriptMeta {
    pub fn to_json(&self) -> Value {
        json!({"id": self.id, "name": self.name, "created": self.created_ms, "updated": self.updated_ms, "size": self.size})
    }
}

pub struct ScriptStore {
    dir: PathBuf,
    lock: Mutex<()>,
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0)
}

/// Допустимый id: латиница, цифры, `_` и `-`, до 64 символов.
pub fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

impl ScriptStore {
    /// Открывает хранилище в папке `data/scripts` (создаёт при необходимости).
    pub fn open(data: &std::path::Path) -> Result<Self, String> {
        let dir = data.join("scripts");
        fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        Ok(Self { dir, lock: Mutex::new(()) })
    }

    fn index_path(&self) -> PathBuf {
        self.dir.join("index.json")
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.lua"))
    }

    fn read_index(&self) -> Result<Vec<ScriptMeta>, String> {
        let text = match fs::read_to_string(self.index_path()) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(format!("index.json: {e}")),
        };
        let v: Value = serde_json::from_str(&text).map_err(|e| format!("index.json повреждён: {e}"))?;
        let arr = v["scripts"].as_array().ok_or("index.json: нет списка scripts")?;
        let mut seen = std::collections::HashSet::new();
        arr.iter()
            .enumerate()
            .map(|(i, s)| {
                let bad = || format!("index.json: повреждена запись сценария {}", i + 1);
                let id = s["id"].as_str().filter(|id| valid_id(id)).ok_or_else(bad)?;
                let name = s["name"].as_str().ok_or_else(bad)?;
                if !seen.insert(id) {
                    return Err(format!("index.json: повторный идентификатор сценария {id}"));
                }
                Ok(ScriptMeta {
                    id: id.to_string(),
                    name: name.to_string(),
                    created_ms: s["created"].as_u64().unwrap_or(0),
                    updated_ms: s["updated"].as_u64().unwrap_or(0),
                    size: s["size"].as_u64().and_then(|n| usize::try_from(n).ok()).unwrap_or(0),
                })
            })
            .collect()
    }

    /// Пишет индекс атомарно: во временный файл, затем переименование.
    fn write_index(&self, list: &[ScriptMeta]) -> Result<(), String> {
        let v = json!({"scripts": list.iter().map(ScriptMeta::to_json).collect::<Vec<_>>()});
        let tmp = self.dir.join("index.json.tmp");
        fs::write(&tmp, serde_json::to_string_pretty(&v).unwrap())
            .map_err(|e| format!("запись индекса: {e}"))?;
        fs::rename(&tmp, self.index_path()).map_err(|e| format!("запись индекса: {e}"))
    }

    pub fn list(&self) -> Result<Vec<ScriptMeta>, String> {
        let _g = self.lock.lock().unwrap();
        self.read_index()
    }

    pub fn get(&self, id: &str) -> Result<(ScriptMeta, String), String> {
        let _g = self.lock.lock().unwrap();
        if !valid_id(id) {
            return Err(format!("плохой id сценария: {id:?}"));
        }
        let meta = self
            .read_index()?
            .into_iter()
            .find(|m| m.id == id)
            .ok_or_else(|| format!("нет сценария {id}"))?;
        let source = fs::read_to_string(self.file(id)).map_err(|e| format!("сценарий {id}: {e}"))?;
        Ok((meta, source))
    }

    /// Сохраняет сценарий: новый (без `id`; id выдаёт хранилище) или обновляет существующий.
    pub fn put(&self, id: Option<&str>, name: &str, source: &str) -> Result<ScriptMeta, String> {
        if source.len() > MAX_SOURCE {
            return Err(format!("сценарий больше {} байт", MAX_SOURCE));
        }
        let name = name.trim();
        if name.is_empty() || name.len() > 200 {
            return Err("нужно имя сценария (до 200 символов)".into());
        }
        let _g = self.lock.lock().unwrap();
        let mut list = self.read_index()?;
        let now = now_ms();
        let meta = match id {
            Some(id) => {
                if !valid_id(id) {
                    return Err(format!("плохой id сценария: {id:?}"));
                }
                let m = list.iter_mut().find(|m| m.id == id).ok_or_else(|| format!("нет сценария {id}"))?;
                m.name = name.to_string();
                m.updated_ms = now;
                m.size = source.len();
                m.clone()
            }
            None => {
                if list.len() >= MAX_SCRIPTS {
                    return Err(format!("достигнут предел числа сценариев: {MAX_SCRIPTS}"));
                }
                let new_id = loop {
                    let candidate =
                        crate::history::random_id('s').map_err(|e| format!("id сценария: {e}"))?;
                    if !list.iter().any(|m| m.id == candidate) && !self.file(&candidate).exists() {
                        break candidate;
                    }
                };
                let m = ScriptMeta {
                    id: new_id,
                    name: name.to_string(),
                    created_ms: now,
                    updated_ms: now,
                    size: source.len(),
                };
                list.push(m.clone());
                m
            }
        };
        // Сначала файл, потом индекс: оборванная запись не оставляет в индексе несуществующий сценарий.
        fs::write(self.file(&meta.id), source).map_err(|e| format!("запись сценария: {e}"))?;
        self.write_index(&list)?;
        Ok(meta)
    }

    pub fn rename(&self, id: &str, name: &str) -> Result<(), String> {
        let name = name.trim();
        if name.is_empty() || name.len() > 200 {
            return Err("нужно имя сценария (до 200 символов)".into());
        }
        let _g = self.lock.lock().unwrap();
        if !valid_id(id) {
            return Err(format!("плохой id сценария: {id:?}"));
        }
        let mut list = self.read_index()?;
        let m = list.iter_mut().find(|m| m.id == id).ok_or_else(|| format!("нет сценария {id}"))?;
        m.name = name.to_string();
        m.updated_ms = now_ms();
        self.write_index(&list)
    }

    pub fn delete(&self, id: &str) -> Result<(), String> {
        let _g = self.lock.lock().unwrap();
        if !valid_id(id) {
            return Err(format!("плохой id сценария: {id:?}"));
        }
        let mut list = self.read_index()?;
        let before = list.len();
        list.retain(|m| m.id != id);
        if list.len() == before {
            return Err(format!("нет сценария {id}"));
        }
        self.write_index(&list)?;
        let _ = fs::remove_file(self.file(id));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("pcdock-autod-{name}-{}-{}", std::process::id(), now_ms()));
        let _ = fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn put_get_rename_delete_and_index_json() {
        let dir = tmp("store");
        let st = ScriptStore::open(&dir).unwrap();
        assert!(st.list().unwrap().is_empty());
        let m = st.put(None, "Главный экран", "log.info('hi')").unwrap();
        assert!(valid_id(&m.id));
        // Файл `<id>.lua` и соответствие имени в index.json лежат рядом.
        assert!(dir.join("scripts").join(format!("{}.lua", m.id)).exists());
        let index = fs::read_to_string(dir.join("scripts/index.json")).unwrap();
        assert!(index.contains("Главный экран") && index.contains(&m.id), "{index}");

        let (meta, src) = st.get(&m.id).unwrap();
        assert_eq!((meta.name.as_str(), src.as_str()), ("Главный экран", "log.info('hi')"));

        let m2 = st.put(Some(&m.id), "Главный экран v2", "log.info('v2')").unwrap();
        assert_eq!(m2.id, m.id);
        assert_eq!(st.get(&m.id).unwrap().1, "log.info('v2')");
        st.rename(&m.id, "Новое имя").unwrap();
        assert_eq!(st.list().unwrap()[0].name, "Новое имя");

        st.delete(&m.id).unwrap();
        assert!(st.list().unwrap().is_empty());
        assert!(!dir.join("scripts").join(format!("{}.lua", m.id)).exists());
        assert!(st.get(&m.id).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ids_cannot_escape_the_scripts_folder() {
        let dir = tmp("escape");
        let st = ScriptStore::open(&dir).unwrap();
        for bad in ["../x", "a/b", "", "a b", "..", &"x".repeat(65)] {
            assert!(st.get(bad).is_err(), "{bad:?}");
            assert!(st.put(Some(bad), "n", "s").is_err(), "{bad:?}");
            assert!(st.delete(bad).is_err(), "{bad:?}");
        }
        assert!(st.put(None, "", "s").is_err(), "имя обязательно");
        assert!(st.put(None, "n", &"x".repeat(MAX_SOURCE + 1)).is_err(), "размер ограничен");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_new_scripts_get_different_ids() {
        let dir = tmp("ids");
        let st = ScriptStore::open(&dir).unwrap();
        let a = st.put(None, "a", "1").unwrap();
        let b = st.put(None, "b", "2").unwrap();
        assert_ne!(a.id, b.id);
        assert_eq!(st.list().unwrap().len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_corrupt_index_entries_and_allows_edits_at_the_script_limit() {
        let dir = tmp("index-limit");
        let store = ScriptStore::open(&dir).unwrap();
        fs::write(store.index_path(), r#"{"scripts":[{"id":"first","name":"First"},{}]}"#).unwrap();
        assert!(store.list().unwrap_err().contains("запись сценария 2"));

        let entries: Vec<_> = (0..MAX_SCRIPTS)
            .map(|i| ScriptMeta {
                id: format!("s{i}"),
                name: String::from("script"),
                created_ms: 0,
                updated_ms: 0,
                size: 0,
            })
            .collect();
        store.write_index(&entries).unwrap();
        assert!(store.put(None, "New", "return").unwrap_err().contains("предел"));
        assert_eq!(store.put(Some("s0"), "Updated", "return").unwrap().name, "Updated");
        fs::remove_dir_all(dir).unwrap();
    }
}
