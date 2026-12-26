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
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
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
