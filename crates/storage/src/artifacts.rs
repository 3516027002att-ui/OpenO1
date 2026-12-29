use std::fs;
use std::fs::File;
use std::io::BufWriter;
use std::io::Read;
use std::io::Seek;
use std::io::SeekFrom;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;
use uuid::Uuid;

use crate::atomic_fs::TempFileGuard;
use crate::atomic_fs::atomic_replace_file;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::sha256::Sha256;
use crate::sha256::sha256_reader;
use crate::time::now_epoch_ms;

const STREAM_BUF_SIZE: usize = 64 * 1024;

/// On-disk receipt returned when a blob is persisted into the global sharded `ArtifactStore`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactBlobRef {
    /// Content-addressed ID in the form `art_<64-hex-sha256>`.
    pub artifact_id: String,
    /// Full lowercase 64-char SHA-256 hex digest.
    pub sha256: String,
    /// Total byte length on disk.
    pub byte_len: u64,
    /// Sharded blob path (`<root>/<xx>/art_<sha256>.blob`).
    pub path: PathBuf,
    /// True if an identical blob was already present (deduplicated across Works/Chats).
    pub deduplicated: bool,
    pub created_at_ms: u64,
}

/// Validates strict content-addressed artifact ID format (`art_` + 64 lowercase hex chars),
/// eliminating any possibility of path traversal.
pub fn validate_artifact_id(artifact_id: &str) -> StorageResult<&str> {
    let hex = artifact_id.strip_prefix("art_").ok_or_else(|| {
        StorageError::InvalidArgument(format!(
            "invalid artifact_id '{artifact_id}': must start with 'art_'"
        ))
    })?;
    if hex.len() != 64
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(StorageError::InvalidArgument(format!(
            "invalid artifact_id '{artifact_id}': expected 64 lowercase hex chars after 'art_'"
        )));
    }
    Ok(hex)
}

/// Global content-addressed sharded SHA-256 artifact store (`~/.openo1/artifacts/xx/art_<sha256>.blob`).
///
/// Features:
/// - Cross-Work & cross-Chat content-addressed deduplication (never rewrites existing blobs).
/// - Constant-memory 64 KiB streaming writes & reads.
/// - Same-volume staging + atomic replacement (`MoveFileExW` on Windows / `rename` on Unix).
#[derive(Debug, Clone)]
pub struct ArtifactStore {
    root_dir: PathBuf,
    staging_dir: PathBuf,
}

impl ArtifactStore {
    pub fn new(root_dir: PathBuf) -> StorageResult<Self> {
        let staging_dir = root_dir.join(".staging");
        fs::create_dir_all(&staging_dir)?;
        Ok(Self {
            root_dir,
            staging_dir,
        })
    }

    pub fn root_dir(&self) -> &Path {
        &self.root_dir
    }

    /// Resolves the sharded on-disk path `<root>/<xx>/art_<sha256>.blob` after strict ID validation.
    pub fn blob_path(&self, artifact_id: &str) -> StorageResult<PathBuf> {
        let hex = validate_artifact_id(artifact_id)?;
        let shard = &hex[..2];
        Ok(self
            .root_dir
            .join(shard)
            .join(format!("{artifact_id}.blob")))
    }

    /// Streams arbitrary bytes from `reader` into a same-volume staging file while computing
    /// SHA-256 in 64 KiB chunks, then atomically commits to `<root>/<xx>/art_<sha256>.blob`.
    pub fn put_reader<R: Read>(&self, mut reader: R) -> StorageResult<ArtifactBlobRef> {
        fs::create_dir_all(&self.staging_dir)?;
        let tmp_path = self
            .staging_dir
            .join(format!(".art.tmp-{}", Uuid::new_v4().simple()));
        let mut guard = TempFileGuard::new(tmp_path.clone());

        let mut hasher = Sha256::new();
        let mut byte_len = 0u64;
        {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::with_capacity(STREAM_BUF_SIZE, file);
            let mut buf = [0u8; STREAM_BUF_SIZE];
            loop {
                let n = reader.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                writer.write_all(&buf[..n])?;
                byte_len = byte_len.saturating_add(n as u64);
            }
            writer.flush()?;
            writer
                .into_inner()
                .map_err(|e| e.into_error())?
                .sync_all()?;
        }

        let sha256 = hasher.finalize_hex();
        let artifact_id = format!("art_{sha256}");
        let target = self.blob_path(&artifact_id)?;

        let deduplicated = if target.is_file() {
            // Identical content already persisted: drop staging file via guard, zero overwrite.
            true
        } else {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            match atomic_replace_file(&tmp_path, &target) {
                Ok(()) => {
                    guard.disarm();
                    false
                }
                Err(err) => {
                    // Concurrent writers saving the exact same immutable SHA-256 blob can collide
                    // on Windows `MoveFileExW` (e.g. ERROR_ACCESS_DENIED / SHARING_VIOLATION).
                    // If the target blob is now present with the exact expected byte length,
                    // treat as deduplicated and let `TempFileGuard` clean up the staging file.
                    if let Ok(meta) = fs::metadata(&target)
                        && meta.is_file()
                        && meta.len() == byte_len
                    {
                        true
                    } else {
                        return Err(StorageError::Io(err));
                    }
                }
            }
        };

        Ok(ArtifactBlobRef {
            artifact_id,
            sha256,
            byte_len,
            path: target,
            deduplicated,
            created_at_ms: now_epoch_ms(),
        })
    }

    pub fn put_bytes(&self, bytes: &[u8]) -> StorageResult<ArtifactBlobRef> {
        self.put_reader(bytes)
    }

    pub fn put_text(&self, text: &str) -> StorageResult<ArtifactBlobRef> {
        self.put_bytes(text.as_bytes())
    }

    pub fn put_file(&self, src_path: &Path) -> StorageResult<ArtifactBlobRef> {
        let file = File::open(src_path)?;
        self.put_reader(file)
    }

    /// Async wrapper for `put_bytes` offloaded to Tokio's blocking pool.
    pub async fn put_bytes_async(&self, bytes: Vec<u8>) -> StorageResult<ArtifactBlobRef> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.put_bytes(&bytes))
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
    }

    /// Async wrapper for `put_file` offloaded to Tokio's blocking pool.
    pub async fn put_file_async(&self, src_path: PathBuf) -> StorageResult<ArtifactBlobRef> {
        let store = self.clone();
        tokio::task::spawn_blocking(move || store.put_file(&src_path))
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
    }

    pub fn exists(&self, artifact_id: &str) -> StorageResult<bool> {
        Ok(self.blob_path(artifact_id)?.is_file())
    }

    /// Opens a streaming read-only file handle for zero-copy / chunked HTTP streaming.
    pub fn open_read(&self, artifact_id: &str) -> StorageResult<File> {
        let path = self.blob_path(artifact_id)?;
        File::open(&path).map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                StorageError::NotFound {
                    entity: "artifact",
                    id: artifact_id.to_string(),
                }
            } else {
                StorageError::Io(err)
            }
        })
    }

    /// Opens an async Tokio file handle for streaming `GET /v1/artifacts/:id`.
    pub async fn open_read_async(&self, artifact_id: &str) -> StorageResult<tokio::fs::File> {
        let path = self.blob_path(artifact_id)?;
        tokio::fs::File::open(&path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                StorageError::NotFound {
                    entity: "artifact",
                    id: artifact_id.to_string(),
                }
            } else {
                StorageError::Io(err)
            }
        })
    }

    pub fn read_bytes(&self, artifact_id: &str) -> StorageResult<Vec<u8>> {
        let mut file = self.open_read(artifact_id)?;
        let mut out = Vec::new();
        file.read_to_end(&mut out)?;
        Ok(out)
    }

    pub async fn read_bytes_async(&self, artifact_id: &str) -> StorageResult<Vec<u8>> {
        let store = self.clone();
        let id = artifact_id.to_string();
        tokio::task::spawn_blocking(move || store.read_bytes(&id))
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
    }

    pub fn read_text(&self, artifact_id: &str) -> StorageResult<String> {
        let bytes = self.read_bytes(artifact_id)?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    /// Re-hashes the stored blob in streaming 64 KiB chunks and verifies it matches its ID.
    pub fn verify_integrity(&self, artifact_id: &str) -> StorageResult<u64> {
        let expected = validate_artifact_id(artifact_id)?;
        let file = self.open_read(artifact_id)?;
        let (actual, len) = sha256_reader(file)?;
        if actual != expected {
            return Err(StorageError::IntegrityMismatch {
                id: artifact_id.to_string(),
                expected: expected.to_string(),
                actual,
            });
        }
        Ok(len)
    }

    /// Reads at most `max_bytes` from the start of a blob without buffering the entire file.
    /// Returns `(prefix_bytes, total_byte_len)`.
    pub fn read_prefix(&self, artifact_id: &str, max_bytes: usize) -> StorageResult<(Vec<u8>, u64)> {
        let file = self.open_read(artifact_id)?;
        let total_len = file.metadata()?.len();
        let cap = usize::try_from(total_len.min(max_bytes as u64)).unwrap_or(max_bytes);
        let mut buf = Vec::with_capacity(cap);
        file.take(max_bytes as u64).read_to_end(&mut buf)?;
        Ok((buf, total_len))
    }

    /// Streams a UTF-8 safe byte slice `[byte_offset, byte_offset + limit)` from a stored blob
    /// without loading the entire file into RAM.
    /// Returns `(text, total_byte_len, next_byte_offset, eof)`.
    pub fn read_slice_utf8(
        &self,
        artifact_id: &str,
        byte_offset: u64,
        limit: usize,
    ) -> StorageResult<(String, u64, Option<u64>, bool)> {
        let mut file = self.open_read(artifact_id)?;
        let total_len = file.metadata()?.len();
        read_file_slice_utf8(&mut file, total_len, byte_offset, limit)
    }

    /// Unlinks the blob file for mark-and-sweep GC after strict ID validation.
    /// Returns `true` if a file was removed, `false` if it was already absent.
    pub fn delete_blob(&self, artifact_id: &str) -> StorageResult<bool> {
        let path = self.blob_path(artifact_id)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(StorageError::Io(err)),
        }
    }
}

/// Validates an external local file reference ID (`xref_` + ASCII alphanumeric/`_`/`-`).
pub fn validate_external_ref_id(ref_id: &str) -> StorageResult<&str> {
    let rest = ref_id.strip_prefix("xref_").ok_or_else(|| {
        StorageError::InvalidArgument(format!(
            "invalid external_ref_id '{ref_id}': must start with 'xref_'"
        ))
    })?;
    if rest.is_empty()
        || rest.len() > 96
        || !rest
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return Err(StorageError::InvalidArgument(format!(
            "invalid external_ref_id '{ref_id}'"
        )));
    }
    Ok(rest)
}

/// Streams a UTF-8 safe byte window from any seekable file.
/// Handles multi-byte UTF-8 boundary alignment cleanly at both start and end.
pub fn read_file_slice_utf8(
    file: &mut File,
    total_len: u64,
    byte_offset: u64,
    limit: usize,
) -> StorageResult<(String, u64, Option<u64>, bool)> {
    // Clamp minimum to 4 bytes so a single UTF-8 codepoint always fits when
    // starting on a character boundary (prevents infinite `next_offset == byte_offset` loops).
    let limit = limit.clamp(4, 64 * 1024);
    if byte_offset >= total_len {
        return Ok((String::new(), total_len, None, true));
    }
    file.seek(SeekFrom::Start(byte_offset))?;
    // Read up to 4 extra trailing bytes so we can distinguish an incomplete
    // UTF-8 sequence split by `limit` from truly invalid UTF-8.
    let read_cap = limit.saturating_add(4);
    let mut raw = Vec::with_capacity(read_cap.min(64 * 1024 + 4));
    file.take(read_cap as u64).read_to_end(&mut raw)?;

    // Reject a mid-character starting offset cleanly.
    if !raw.is_empty() && (raw[0] & 0b1100_0000) == 0b1000_0000 {
        return Err(StorageError::InvalidArgument(format!(
            "byte_offset {byte_offset} lands inside a multi-byte UTF-8 character"
        )));
    }

    let max_window = raw.len().min(limit);
    let slice = match std::str::from_utf8(&raw[..max_window]) {
        Ok(s) => s,
        Err(err) => {
            if err.error_len().is_some() {
                return Err(StorageError::InvalidArgument(
                    "附件不是有效的 UTF-8 文本。".to_string(),
                ));
            }
            // Only validate the single codepoint crossing `max_window`, so an
            // invalid byte further into a later page never breaks this slice.
            let start = err.valid_up_to();
            let lead = raw[start];
            let needed = utf8_char_width(lead).unwrap_or(0);
            if needed == 0 || start + needed > raw.len() {
                if byte_offset + raw.len() as u64 >= total_len {
                    return Err(StorageError::InvalidArgument(
                        "附件末尾存在不完整的 UTF-8 字符。".to_string(),
                    ));
                }
                return Err(StorageError::InvalidArgument(
                    "附件不是有效的 UTF-8 文本。".to_string(),
                ));
            }
            if std::str::from_utf8(&raw[start..start + needed]).is_err() {
                return Err(StorageError::InvalidArgument(
                    "附件不是有效的 UTF-8 文本。".to_string(),
                ));
            }
            std::str::from_utf8(&raw[..start]).map_err(|_| {
                StorageError::InvalidArgument("附件不是有效的 UTF-8 文本。".to_string())
            })?
        }
    };

    let next_offset = byte_offset.saturating_add(slice.len() as u64);
    let eof = next_offset >= total_len;
    Ok((
        slice.to_owned(),
        total_len,
        (!eof).then_some(next_offset),
        eof,
    ))
}

fn utf8_char_width(lead: u8) -> Option<usize> {
    if lead < 0x80 {
        Some(1)
    } else if (0xC2..=0xDF).contains(&lead) {
        Some(2)
    } else if (0xE0..=0xEF).contains(&lead) {
        Some(3)
    } else if (0xF0..=0xF4).contains(&lead) {
        Some(4)
    } else {
        None
    }
}

/// Canonical check for whether a MIME type represents UTF-8 textual content
/// suitable for inline preview or `read_attachment` paging.
pub fn is_text_mime(mime: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if base.is_empty() {
        return false;
    }
    if base.starts_with("text/") {
        return true;
    }
    if base == "application/json"
        || base == "application/xml"
        || base == "application/javascript"
        || base == "application/x-javascript"
        || base == "application/ecmascript"
        || base == "application/typescript"
        || base == "application/x-sh"
        || base == "application/yaml"
        || base == "application/x-yaml"
        || base == "application/toml"
        || base == "application/x-toml"
        || base == "application/sql"
        || base == "application/graphql"
        || base == "application/csv"
        || base == "application/ndjson"
        || base == "application/x-ndjson"
        || base == "application/x-www-form-urlencoded"
        || base == "image/svg+xml"
    {
        return true;
    }
    base.starts_with("application/") && (base.ends_with("+json") || base.ends_with("+xml"))
}

/// Tier 0 CoW reflink fast-path detector.
///
/// Never uses NTFS hardlinks for CAS (hardlinks would allow external mutation
/// to corrupt immutable SHA-256 blobs). On ReFS/CoW volumes, a future block-clone
/// path can activate after cluster-alignment checks; today NTFS/FAT/exFAT volumes
/// honestly return `Ok(false)` so callers fall back to Tier 1 streaming 64 KiB copy
/// or Tier 2 `external_ref`.
pub fn supports_cow_reflink(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            GetVolumeInformationW, GetVolumePathNameW,
        };
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        let mut vol_root = [0u16; 260];
        // SAFETY: `wide` is NUL-terminated UTF-16 and `vol_root` is a valid output buffer.
        let ok = unsafe {
            GetVolumePathNameW(wide.as_ptr(), vol_root.as_mut_ptr(), vol_root.len() as u32)
        };
        if ok == 0 {
            return false;
        }
        let mut fs_name = [0u16; 64];
        // SAFETY: `vol_root` is NUL-terminated from `GetVolumePathNameW`.
        let info_ok = unsafe {
            GetVolumeInformationW(
                vol_root.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                fs_name.as_mut_ptr(),
                fs_name.len() as u32,
            )
        };
        if info_ok == 0 {
            return false;
        }
        let len = fs_name
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(fs_name.len());
        let name = String::from_utf16_lossy(&fs_name[..len]);
        // Only ReFS/Btrfs-like volumes support copy-on-write cloning; NTFS does not.
        // We return false until block-aligned FSCTL_DUPLICATE_EXTENTS_TO_FILE is wired.
        let _ = name;
        false
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Fast magic-byte MIME detector for common image/text/binary artifacts.
/// Tolerates multi-byte UTF-8 sequences truncated at the sniff buffer boundary
/// while rejecting slices containing NUL bytes as binary.
pub fn sniff_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(&[b'B', b'M']) && bytes.len() >= 10 && bytes[6..10] == [0, 0, 0, 0] {
        "image/bmp"
    } else if bytes.starts_with(b"%PDF-") {
        "application/pdf"
    } else if !bytes.contains(&0) && is_valid_utf8_prefix(bytes) {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}

/// Returns `true` when `bytes` is valid UTF-8 or valid UTF-8 whose final
/// multi-byte character was truncated at the end of the sniff buffer.
fn is_valid_utf8_prefix(bytes: &[u8]) -> bool {
    match std::str::from_utf8(bytes) {
        Ok(_) => true,
        Err(err) => err.error_len().is_none(),
    }
}
