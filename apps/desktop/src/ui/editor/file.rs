//! Local file I/O runs on workers. The model gets UTF-8 text, never a path.
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::features::artifacts::MAX_UPLOAD_BYTES;

pub(super) enum Loaded {
    Text(Source, String),
    Image(Arc<[u8]>, &'static str),
}

#[derive(Clone, Copy)]
enum Encoding {
    Utf8,
    Bom,
    Utf16Le,
    Utf16Be,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DiskStamp {
    pub(super) len: u64,
    pub(super) modified: Option<std::time::SystemTime>,
}

#[derive(Clone)]
pub(super) struct Source {
    path: PathBuf,
    original: Arc<[u8]>,
    encoding: Encoding,
    crlf: bool,
    stamp: Option<DiskStamp>,
}

impl Source {
    pub(super) fn read_disk_stamp(path: &Path) -> Option<DiskStamp> {
        let meta = fs::symlink_metadata(path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(DiskStamp {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }

    pub(super) fn disk_stamp(&self) -> Option<&DiskStamp> {
        self.stamp.as_ref()
    }

    pub(super) fn matches_loaded(&self, other: &Self) -> bool {
        self.original.as_ref() == other.original.as_ref()
    }

    pub(super) fn set_stamp(&mut self, stamp: Option<DiskStamp>) {
        self.stamp = stamp;
    }

    pub(super) fn fingerprint(&self) -> String {
        blake3::hash(&self.original).to_hex().to_string()
    }

    /// Resolved once on the I/O worker. Selection actions must not hit disk.
    pub(super) fn same_file(&self, other: &Self) -> bool {
        !self.path.as_os_str().is_empty() && self.path == other.path
    }

    // A new buffer has no disk target until the user chooses one.
    pub(super) fn scratch() -> Self {
        Self {
            path: PathBuf::new(),
            original: Arc::from([]),
            encoding: Encoding::Utf8,
            crlf: false,
            stamp: None,
        }
    }

    pub(super) fn label(&self) -> &'static str {
        match self.encoding {
            Encoding::Utf8 => "UTF-8",
            Encoding::Bom => "UTF-8 BOM",
            Encoding::Utf16Le => "UTF-16 LE",
            Encoding::Utf16Be => "UTF-16 BE",
        }
    }

    fn encode(&self, text: &str) -> Vec<u8> {
        let restored;
        let text = if self.crlf {
            restored = text.replace("\r\n", "\n").replace('\n', "\r\n");
            restored.as_str()
        } else {
            text
        };
        match self.encoding {
            Encoding::Utf8 => text.as_bytes().to_owned(),
            Encoding::Bom => [b"\xef\xbb\xbf".as_slice(), text.as_bytes()].concat(),
            Encoding::Utf16Le => std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(u16::to_le_bytes)
                .collect(),
            Encoding::Utf16Be => std::iter::once(0xfeff)
                .chain(text.encode_utf16())
                .flat_map(u16::to_be_bytes)
                .collect(),
        }
    }

    // Prepare a sibling temporary file first. Never truncate the destination,
    // and compare its actual bytes immediately before the atomic replacement.
    pub(super) fn save(mut self, path: &Path, text: &str, copy: bool) -> Result<Self, String> {
        let bytes = self.encode(text);
        let dir = path.parent().ok_or("无法确定文件目录")?;
        let tmp = dir.join(format!(
            ".openo1-{}.tmp",
            crate::api::client::idempotency_key()
        ));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("无法创建临时文件。{e}"))?;
        let result = (|| -> Result<(), String> {
            output
                .write_all(&bytes)
                .and_then(|_| output.sync_all())
                .map_err(|e| format!("写入失败。{e}"))?;
            drop(output);
            if copy {
                // An existing file selected in a native Save As dialog may
                // change before the worker starts. Publish new files only.
                return publish(&tmp, path, true).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        "目标文件已存在，请另选一个新文件名。".into()
                    } else {
                        format!("无法另存文件。{e}")
                    }
                });
            }
            let meta =
                fs::symlink_metadata(path).map_err(|e| format!("原文件已移动或无法读取。{e}"))?;
            if !meta.is_file()
                || meta.permissions().readonly()
                || path.canonicalize().ok().as_ref() != Some(&self.path)
                || meta.len() != self.original.len() as u64
                || read(path)?.as_slice() != self.original.as_ref()
            {
                return Err("原文件已变化或只读。未覆盖磁盘，请另存为新文件。".into());
            }
            fs::set_permissions(&tmp, meta.permissions())
                .map_err(|e| format!("无法保留文件权限。{e}"))?;
            publish(&tmp, path, false).map_err(|e| format!("无法替换原文件。{e}"))
        })();
        if result.is_err() || (copy && !cfg!(windows)) {
            let _ = fs::remove_file(&tmp);
        }
        result?;
        self.original = bytes.into();
        if copy {
            self.path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        }
        self.stamp = Self::read_disk_stamp(path);
        Ok(self)
    }
}

#[cfg(windows)]
fn publish(tmp: &Path, path: &Path, new_file: bool) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Storage::FileSystem::{
        MOVEFILE_WRITE_THROUGH, MoveFileExW, ReplaceFileW,
    };
    fn wide(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut path: Vec<u16> = path.as_os_str().encode_wide().collect();
        if path.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        path.push(0);
        Ok(path)
    }
    let (src, dst) = (wide(tmp)?, wide(path)?);
    // SAFETY: both buffers are NUL-terminated UTF-16 and live through the calls.
    // Move without REPLACE_EXISTING also works on volumes without hard links.
    // Replace preserves original Windows ACLs and alternate data streams.
    let ok = unsafe {
        if new_file {
            MoveFileExW(src.as_ptr(), dst.as_ptr(), MOVEFILE_WRITE_THROUGH)
        } else {
            ReplaceFileW(dst.as_ptr(), src.as_ptr(), null(), 0, null(), null())
        }
    };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn publish(tmp: &Path, path: &Path, new_file: bool) -> std::io::Result<()> {
    if new_file {
        fs::hard_link(tmp, path)
    } else {
        fs::rename(tmp, path)
    }
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("无法读取文件。{e}"))?;
    let metadata = file
        .metadata()
        .map_err(|e| format!("无法读取文件信息。{e}"))?;
    if !metadata.is_file() {
        return Err("请拖入普通文件，暂不支持文件夹或设备。".into());
    }
    let too_large = "文件超过本机服务的 64 MiB 单文件限制。";
    if metadata.len() > MAX_UPLOAD_BYTES {
        return Err(too_large.into());
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_UPLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("读取失败。{e}"))?;
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(too_large.into());
    }
    Ok(bytes)
}

pub(super) fn load(path: &Path) -> Result<Loaded, String> {
    load_inner(path, None)
}

pub(super) fn load_checked(path: &Path, request: &super::panels::FileRequest) -> Result<Loaded, String> {
    load_inner(path, Some(request))
}

fn load_inner(path: &Path, request: Option<&super::panels::FileRequest>) -> Result<Loaded, String> {
    let canonical = path
        .canonicalize()
        .map_err(|e| format!("文件不可用。{e}"))?;
    if request.is_some_and(|r| !r.allows(path, &canonical)) {
        return Err("文件位置发生变化，请在工作区中重新选择。".into());
    }
    let bytes = read(&canonical)?;
    let mime = match bytes.as_slice() {
        [137, 80, 78, 71, 13, 10, 26, 10, ..] => Some("image/png"),
        [255, 216, 255, ..] => Some("image/jpeg"),
        [71, 73, 70, 56, 55 | 57, 97, ..] => Some("image/gif"),
        [82, 73, 70, 70, _, _, _, _, 87, 69, 66, 80, ..] => Some("image/webp"),
        [66, 77, _, _, _, _, 0, 0, 0, 0, ..] => Some("image/bmp"),
        _ => None,
    };
    if let Some(mime) = mime {
        return Ok(Loaded::Image(bytes.into(), mime));
    }
    let unsupported = "无法作为文本读取。支持 UTF-8、带 BOM 的 UTF-16，以及 Chat 图片附件。";
    if bytes.starts_with(b"%PDF-") {
        return Err("暂不支持解析 PDF，请转成文本后添加。".into());
    }
    let (encoding, mut text) = match bytes.as_slice() {
        [255, 254, rest @ ..] | [254, 255, rest @ ..] => {
            if rest.len() % 2 != 0 {
                return Err(unsupported.into());
            }
            let le = bytes[0] == 255;
            let units = rest.chunks_exact(2).map(|b| {
                if le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            });
            let text = char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| unsupported)?;
            (
                if le {
                    Encoding::Utf16Le
                } else {
                    Encoding::Utf16Be
                },
                text,
            )
        }
        _ => {
            let raw = std::str::from_utf8(&bytes).map_err(|_| unsupported)?;
            if let Some(text) = raw.strip_prefix('\u{feff}') {
                (Encoding::Bom, text.to_owned())
            } else {
                (Encoding::Utf8, raw.to_owned())
            }
        }
    };
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\r' | '\n' | '\u{c}'))
    {
        return Err(unsupported.into());
    }
    // Preserve mixed line endings untouched. In ordinary CRLF files the
    // editor works with LF so newly entered lines follow the original style.
    let crlf = text.contains("\r\n")
        && text
            .as_bytes()
            .windows(2)
            .all(|p| p[1] != b'\n' || p[0] == b'\r')
        && !text.starts_with('\n');
    if crlf {
        text = text.replace("\r\n", "\n");
    }
    let stamp = Source::read_disk_stamp(&canonical);
    Ok(Loaded::Text(
        Source {
            path: canonical,
            original: bytes.into(),
            encoding,
            crlf,
            stamp,
        },
        text,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn editor_preserves_encodings_and_rejects_concurrent_writes() {
        let scratch = std::env::temp_dir().join(crate::api::client::idempotency_key());
        fs::create_dir(&scratch).unwrap();
        for (name, bytes) in [
            ("utf8", "内容\r\nline\r\n".as_bytes().to_vec()),
            ("bom", "\u{feff}内容\r\nline\r\n".as_bytes().to_vec()),
            (
                "le",
                "\u{feff}内容\r\nline\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_le_bytes)
                    .collect(),
            ),
            (
                "be",
                "\u{feff}内容\r\nline\r\n"
                    .encode_utf16()
                    .flat_map(u16::to_be_bytes)
                    .collect(),
            ),
        ] {
            let path = scratch.join(name);
            fs::write(&path, &bytes).unwrap();
            let Loaded::Text(source, text) = load(&path).unwrap() else {
                panic!()
            };
            assert_eq!(text, "内容\nline\n");
            let source = source.save(&path, &text, false).unwrap();
            assert_eq!(fs::read(&path).unwrap(), bytes);
            let source = source.save(&path, "另存\n脚本🚀\n", false).unwrap();
            let Loaded::Text(_, text) = load(&path).unwrap() else {
                panic!()
            };
            assert_eq!(text, "另存\n脚本🚀\n");
            fs::write(&path, "external").unwrap();
            assert!(source.clone().save(&path, "new", false).is_err());
            assert_eq!(fs::read_to_string(&path).unwrap(), "external");
            let copy = scratch.join(format!("{name}-copy"));
            source.clone().save(&copy, "副本", true).unwrap();
            assert!(source.save(&copy, "覆盖", true).is_err());
            let Loaded::Text(_, copied) = load(&copy).unwrap() else {
                panic!()
            };
            assert_eq!(copied, "副本");
            fs::remove_file(path).unwrap();
            fs::remove_file(copy).unwrap();
        }
        let path = scratch.join("binary");
        fs::write(&path, b"bin\0").unwrap();
        assert!(load(&path).is_err());
        fs::remove_file(path).unwrap();
        fs::remove_dir(scratch).unwrap();
    }
}
