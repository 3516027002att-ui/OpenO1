use std::fs;
use std::fs::File;
use std::io::BufWriter;
use std::io::Read;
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
}

/// Fast magic-byte MIME detector for common image/text/binary artifacts (zero I/O, useful for
/// synchronous `ArtifactLoader` bridges).
pub fn sniff_mime_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        "image/png"
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        "image/jpeg"
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        "image/webp"
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        "image/gif"
    } else if bytes.starts_with(b"%PDF-") {
        "application/pdf"
    } else if std::str::from_utf8(bytes).is_ok() {
        "text/plain; charset=utf-8"
    } else {
        "application/octet-stream"
    }
}
