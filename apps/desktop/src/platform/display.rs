//! Desktop preferences, independent of daemon settings and of Rune.

use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Map, Value};

use crate::app::state::DisplayPreferences;

const MAX_BYTES: u64 = 64 * 1024;

fn path() -> io::Result<PathBuf> {
    let home = crate::api::discovery::home_dir().map_err(|e| io::Error::other(e.to_string()))?;
    Ok(home.join("desktop-display.json"))
}

fn effort_memory_path() -> io::Result<PathBuf> {
    let home = crate::api::discovery::home_dir().map_err(|e| io::Error::other(e.to_string()))?;
    Ok(home.join("desktop-effort-memory.json"))
}

fn load_effort_memory_at(
    path: &Path,
) -> io::Result<std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(e),
    };
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, "思考强度记忆文件过大"));
    }
    let bytes = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data);
    serde_json::from_slice(bytes).map_err(io::Error::from)
}

pub fn load_effort_memory(
) -> io::Result<std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>> {
    load_effort_memory_at(&effort_memory_path()?)
}

fn unique_temp_path(path: &Path) -> PathBuf {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    path.with_extension(format!("{}.{n}.tmp", std::process::id()))
}

fn save_effort_memory_at(
    path: &Path,
    map: &std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>,
) -> io::Result<()> {
    // Preserve unreadable or malformed files (e.g. temp lock or newer build schema)
    // instead of blindly overwriting them.
    let _ = load_effort_memory_at(path)?;
    let bytes = serde_json::to_vec_pretty(map)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, "思考强度记忆文件过大"));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = unique_temp_path(path);
    let mut file = File::create_new(&temp)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

pub fn save_effort_memory(
    map: &std::collections::BTreeMap<String, crate::api::dto::ReasoningEffort>,
) -> io::Result<()> {
    save_effort_memory_at(&effort_memory_path()?, map)
}

fn read(path: &Path) -> io::Result<Map<String, Value>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Map::new()),
        Err(e) => return Err(e),
    };
    let mut data = Vec::new();
    file.take(MAX_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, "桌面偏好文件过大"));
    }
    let bytes = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&data);
    serde_json::from_slice(bytes).map_err(io::Error::from)
}

pub fn load() -> io::Result<DisplayPreferences> {
    let fields = read(&path()?)?;
    serde_json::from_value(Value::Object(fields))
        .map(DisplayPreferences::available_work_modes)
        .map_err(io::Error::from)
}

pub fn save(prefs: DisplayPreferences) -> io::Result<()> {
    let path = path()?;
    // Merge only the allow-listed desktop fields. Keep unrelated keys from
    // another build, and never truncate an unreadable or malformed file.
    let mut document = Value::Object(read(&path)?);
    DisplayPreferences::deserialize(&document)?;
    let (Some(fields), Value::Object(changes)) =
        (document.as_object_mut(), serde_json::to_value(prefs.available_work_modes())?)
    else {
        return Err(io::Error::new(ErrorKind::InvalidData, "桌面偏好格式无效"));
    };
    fields.extend(changes);
    let bytes = serde_json::to_vec_pretty(&fields)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(ErrorKind::InvalidData, "桌面偏好文件过大"));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = unique_temp_path(&path);
    let mut file = File::create_new(&temp)?;
    let result = (|| {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, &path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::ReasoningEffort;
    use std::collections::BTreeMap;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "openo1-display-test-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn effort_memory_roundtrips_clears_and_preserves_malformed_file() {
        let dir = TestDir::new();
        let file = dir.0.join("desktop-effort-memory.json");

        assert!(load_effort_memory_at(&file).unwrap().is_empty());

        let mut map = BTreeMap::new();
        map.insert("prov::model-a".to_owned(), ReasoningEffort::High);
        save_effort_memory_at(&file, &map).unwrap();
        assert_eq!(load_effort_memory_at(&file).unwrap(), map);

        // Clearing the last model persists `{}` cleanly.
        let empty = BTreeMap::new();
        save_effort_memory_at(&file, &empty).unwrap();
        assert!(load_effort_memory_at(&file).unwrap().is_empty());

        // Malformed or newer-schema files must not be silently overwritten.
        fs::write(&file, b"{broken").unwrap();
        assert!(load_effort_memory_at(&file).is_err());
        assert!(save_effort_memory_at(&file, &map).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"{broken");
    }
}
