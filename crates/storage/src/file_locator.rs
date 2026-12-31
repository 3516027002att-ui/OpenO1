//! Windows `FileId`-first 4-layer external file locator and state machine.
//!
//! Layers:
//! - Guard: cloud placeholder detection (`FILE_ATTRIBUTE_OFFLINE`,
//!   `FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, `FILE_ATTRIBUTE_RECALL_ON_OPEN`)
//!   combined with `FILE_FLAG_NO_RECALL` so verification never triggers hydration.
//! - L0: `canonical_path` probe comparing 128-bit `file_id_128` first. If the
//!   path now holds a different `file_id_128`, L1 runs before classifying it as
//!   `Modified` so a moved+replaced file is reported accurately as `Relocated`.
//! - L1: `OpenFileById` on `\\?\Volume{GUID}\` (trailing backslash required)
//!   with `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_NO_RECALL`, rejecting
//!   `$Recycle.Bin` paths as `InRecycleBin` and detecting offline volumes.
//! - L2: Bounded priority-ordered size-first scanner (`project_root`, Desktop,
//!   Documents, Downloads) matching `byte_len` -> `partial_hash` -> `content_sha256`.
//! - L3: Terminal status (`Missing`, `InRecycleBin`, `OfflineVolume`) for UI
//!   fallback (`fallback_artifact_id`) or manual relocate.

use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant};

use crate::error::{StorageError, StorageResult};
use crate::models::{ExternalFileRef, ExternalRefStatus};
use crate::sha256::{Sha256, sha256_reader};

const PARTIAL_HASH_EDGE_BYTES: u64 = 64 * 1024;
const PARTIAL_HASH_FULL_THRESHOLD: u64 = PARTIAL_HASH_EDGE_BYTES * 2;
const L2_MAX_DIRS: usize = 2_000;
const L2_MAX_ENTRIES: usize = 50_000;
const L2_MAX_DURATION: Duration = Duration::from_millis(1_500);

#[derive(Debug, Clone, Default)]
pub struct FileIdentity {
    pub volume_guid_path: Option<String>,
    pub file_id_128: Option<String>,
    pub byte_len: u64,
    pub mtime_ns: Option<i64>,
    pub is_cloud_placeholder: bool,
    pub is_offline_volume: bool,
    pub resolved_path: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct LocatorRoots {
    pub project_root: Option<PathBuf>,
    pub extra_roots: Vec<PathBuf>,
}

impl LocatorRoots {
    pub fn default_with_project(project_root: Option<PathBuf>) -> Self {
        let mut extra_roots = Vec::new();
        #[cfg(windows)]
        if let Some(profile) = std::env::var_os("USERPROFILE").map(PathBuf::from) {
            for sub in ["Desktop", "Documents", "Downloads"] {
                let candidate = profile.join(sub);
                if candidate.is_dir() {
                    extra_roots.push(candidate);
                }
            }
        }
        #[cfg(not(windows))]
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            for sub in ["Desktop", "Documents", "Downloads"] {
                let candidate = home.join(sub);
                if candidate.is_dir() {
                    extra_roots.push(candidate);
                }
            }
        }
        Self {
            project_root,
            extra_roots,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LocateOutcome {
    pub status: ExternalRefStatus,
    pub resolved_path: Option<PathBuf>,
    pub identity: Option<FileIdentity>,
    pub partial_hash: Option<String>,
    pub content_sha256: Option<String>,
    pub layer: u8,
    pub note: Option<String>,
}

/// Returns `true` if `path` resides inside a Windows Recycle Bin (`$Recycle.Bin`).
pub fn is_in_recycle_bin(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(s) => s
            .to_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("$Recycle.Bin")),
        _ => false,
    })
}

/// Normalizes a local filesystem path for deterministic SQLite identity matching:
/// trims whitespace, strips Windows verbatim prefixes (`\\?\UNC\` -> `\\`, `\\?\`),
/// converts `/` to `\`, collapses redundant interior separators, and lowercases.
pub fn normalize_local_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let stripped = if let Some(rest) = trimmed.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = trimmed.strip_prefix(r"\\?\") {
        rest.to_owned()
    } else {
        trimmed.to_owned()
    };
    let unified = stripped.replace('/', "\\");
    let is_unc = unified.starts_with(r"\\");
    let mut out = String::with_capacity(unified.len());
    if is_unc {
        out.push_str(r"\\");
    }
    let body = unified.trim_start_matches('\\');
    let mut prev_sep = false;
    for ch in body.chars() {
        if ch == '\\' {
            if !prev_sep {
                out.push('\\');
                prev_sep = true;
            }
        } else {
            prev_sep = false;
            for lower in ch.to_lowercase() {
                out.push(lower);
            }
        }
    }
    if out.len() > 3 && out.ends_with('\\') {
        out.pop();
    }
    out
}

/// Returns `true` when `path` is marked as a cloud placeholder (never hydrate!).
pub fn is_cloud_placeholder(path: &Path) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_OFFLINE, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        };
        const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            return false;
        }
        (attrs
            & (FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_OPEN
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
            != 0
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        false
    }
}

/// Returns `true` when `path` is a reparse point (NTFS symlink/junction) that
/// is NOT a cloud placeholder. Mirrors `project_file::linked()` semantics while
/// preserving cloud-placeholder detection.
pub fn is_non_cloud_reparse_point(path: &Path) -> bool {
    if is_cloud_placeholder(path) {
        return false;
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_REPARSE_POINT, GetFileAttributesW, INVALID_FILE_ATTRIBUTES,
        };
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        wide.push(0);
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        attrs != INVALID_FILE_ATTRIBUTES && (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink())
    }
}

/// Opens a local file read-only with `FILE_FLAG_NO_RECALL` on Windows so reading
/// never silently hydrates an offline OneDrive/iCloud placeholder.
pub fn open_no_recall(path: &Path) -> StorageResult<File> {
    if is_cloud_placeholder(path) {
        return Err(StorageError::InvalidArgument(
            "文件当前为云端占位符（未下载到本地），已跳过读取以免触发自动下载。".into(),
        ));
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_FLAG_NO_RECALL: u32 = 0x0010_0000;
        Ok(fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_NO_RECALL)
            .open(path)?)
    }
    #[cfg(not(windows))]
    {
        Ok(File::open(path)?)
    }
}

/// Computes a fast deterministic fingerprint for local files:
/// - `<= 128 KiB`: full SHA-256 of the file contents.
/// - `> 128 KiB`: SHA-256 of `(byte_len LE || first 64 KiB || last 64 KiB)`.
pub fn compute_partial_hash(path: &Path, byte_len: u64) -> StorageResult<String> {
    let mut file = open_no_recall(path)?;
    if byte_len <= PARTIAL_HASH_FULL_THRESHOLD {
        let (digest, _) = sha256_reader(file)?;
        return Ok(digest);
    }
    let mut hasher = Sha256::new();
    hasher.update(&byte_len.to_le_bytes());
    let mut buf = vec![0u8; PARTIAL_HASH_EDGE_BYTES as usize];
    let head = read_exact_up_to(&mut file, &mut buf)?;
    hasher.update(&buf[..head]);
    file.seek(SeekFrom::End(-(PARTIAL_HASH_EDGE_BYTES as i64)))?;
    let tail = read_exact_up_to(&mut file, &mut buf)?;
    hasher.update(&buf[..tail]);
    Ok(hasher.finalize_hex())
}

pub fn compute_full_sha256(path: &Path) -> StorageResult<(String, u64)> {
    let file = open_no_recall(path)?;
    Ok(sha256_reader(file)?)
}

fn read_exact_up_to(file: &mut File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut total = 0;
    while total < buf.len() {
        let n = file.read(&mut buf[total..])?;
        if n == 0 {
            break;
        }
        total += n;
    }
    Ok(total)
}

/// Strips Windows extended-length prefix (`\\?\`) while converting `\\?\UNC\` to `\\`.
#[cfg(windows)]
fn strip_verbatim_prefix(path: String) -> PathBuf {
    if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{rest}"))
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        PathBuf::from(path)
    }
}

#[cfg(windows)]
fn final_path_from_handle(handle: windows_sys::Win32::Foundation::HANDLE) -> Option<PathBuf> {
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut path_buf = vec![0u16; 1024];
    let final_len = unsafe {
        GetFinalPathNameByHandleW(handle, path_buf.as_mut_ptr(), path_buf.len() as u32, 0)
    };
    if final_len > 0 && (final_len as usize) < path_buf.len() {
        let raw = String::from_utf16_lossy(&path_buf[..final_len as usize]);
        Some(strip_verbatim_prefix(raw))
    } else if final_len as usize >= path_buf.len() {
        path_buf.resize(final_len as usize + 1, 0);
        let final_len2 = unsafe {
            GetFinalPathNameByHandleW(handle, path_buf.as_mut_ptr(), path_buf.len() as u32, 0)
        };
        if final_len2 > 0 && (final_len2 as usize) < path_buf.len() {
            let raw = String::from_utf16_lossy(&path_buf[..final_len2 as usize]);
            Some(strip_verbatim_prefix(raw))
        } else {
            None
        }
    } else {
        None
    }
}

#[cfg(windows)]
fn to_wide_nul(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    let mut out: Vec<u16> = path.as_os_str().encode_wide().collect();
    out.push(0);
    out
}

#[cfg(windows)]
fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[cfg(windows)]
fn decode_hex_16(hex: &str) -> Option<[u8; 16]> {
    if hex.len() != 32 {
        return None;
    }
    let mut out = [0u8; 16];
    let bytes = hex.as_bytes();
    for i in 0..16 {
        let hi = hex_nibble(bytes[i * 2])?;
        let lo = hex_nibble(bytes[i * 2 + 1])?;
        out[i] = (hi << 4) | lo;
    }
    Some(out)
}

#[cfg(windows)]
fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Inspects metadata and Windows 128-bit `FileId` + `\\?\Volume{GUID}\` without
/// hydrating cloud placeholders.
pub fn inspect_file_identity(path: &Path) -> StorageResult<FileIdentity> {
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_OFFLINE, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
            FILE_ID_INFO, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ,
            FILE_SHARE_WRITE, FILE_STANDARD_INFO, FileBasicInfo, FileIdInfo, FileStandardInfo,
            GetFileAttributesW, GetFileInformationByHandleEx,
            GetVolumeNameForVolumeMountPointW, GetVolumePathNameW, INVALID_FILE_ATTRIBUTES,
            OPEN_EXISTING,
        };
        const FILE_FLAG_NO_RECALL: u32 = 0x0010_0000;
        const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
        const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

        let wide = to_wide_nul(path);
        // SAFETY: `wide` is NUL-terminated UTF-16.
        let attrs = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attrs == INVALID_FILE_ATTRIBUTES {
            let err = std::io::Error::last_os_error();
            return Err(StorageError::Io(err));
        }
        let cloud = (attrs
            & (FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_OPEN
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
            != 0;

        // Opening with `FILE_READ_ATTRIBUTES` and `FILE_FLAG_NO_RECALL` inspects metadata only.
        // SAFETY: `wide` is NUL-terminated UTF-16; returned handle is closed before return.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                FILE_READ_ATTRIBUTES,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_NO_RECALL,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(StorageError::Io(std::io::Error::last_os_error()));
        }

        let mut id = FileIdentity {
            is_cloud_placeholder: cloud,
            ..Default::default()
        };

        // 1. Byte length
        let mut std_info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
        let ok_std = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileStandardInfo,
                (&mut std_info as *mut FILE_STANDARD_INFO).cast::<c_void>(),
                std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
            )
        };
        if ok_std != 0 {
            id.byte_len = std_info.EndOfFile.max(0) as u64;
        }

        // 2. Last write time (100ns intervals since 1601-01-01 -> unix epoch ns)
        let mut basic_info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        let ok_basic = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileBasicInfo,
                (&mut basic_info as *mut FILE_BASIC_INFO).cast::<c_void>(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            )
        };
        if ok_basic != 0 {
            const WINDOWS_TO_UNIX_100NS: i64 = 116_444_736_000_000_000;
            let unix_100ns = basic_info.LastWriteTime.saturating_sub(WINDOWS_TO_UNIX_100NS);
            id.mtime_ns = Some(unix_100ns.saturating_mul(100));
        }

        // 3. 128-bit NTFS/ReFS FileId
        let mut id_info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
        let ok_id = unsafe {
            GetFileInformationByHandleEx(
                handle,
                FileIdInfo,
                (&mut id_info as *mut FILE_ID_INFO).cast::<c_void>(),
                std::mem::size_of::<FILE_ID_INFO>() as u32,
            )
        };
        if ok_id != 0 {
            id.file_id_128 = Some(encode_hex_lower(&id_info.FileId.Identifier));
        }

        // 4. Canonical final path
        id.resolved_path = final_path_from_handle(handle);

        // SAFETY: valid handle obtained from `CreateFileW`.
        unsafe {
            CloseHandle(handle);
        }

        // 5. Volume GUID path (`\\?\Volume{GUID}\` with trailing backslash)
        let vol_input = id.resolved_path.as_deref().unwrap_or(path);
        let vol_wide = to_wide_nul(vol_input);
        let mut mount_point = [0u16; 260];
        let mp_ok = unsafe {
            GetVolumePathNameW(
                vol_wide.as_ptr(),
                mount_point.as_mut_ptr(),
                mount_point.len() as u32,
            )
        };
        if mp_ok != 0 {
            let mut guid_buf = [0u16; 128];
            let guid_ok = unsafe {
                GetVolumeNameForVolumeMountPointW(
                    mount_point.as_ptr(),
                    guid_buf.as_mut_ptr(),
                    guid_buf.len() as u32,
                )
            };
            if guid_ok != 0 {
                let len = guid_buf
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(guid_buf.len());
                let mut guid = String::from_utf16_lossy(&guid_buf[..len]);
                if !guid.ends_with('\\') {
                    guid.push('\\');
                }
                id.volume_guid_path = Some(guid);
            }
        }

        if id.resolved_path.is_none() {
            id.resolved_path = fs::canonicalize(path).ok();
        }
        Ok(id)
    }
    #[cfg(not(windows))]
    {
        use std::os::unix::fs::MetadataExt;
        use std::time::UNIX_EPOCH;
        let meta = fs::metadata(path)?;
        let mtime_ns = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .and_then(|d| i64::try_from(d.as_nanos()).ok());
        Ok(FileIdentity {
            volume_guid_path: Some(format!("dev:{}", meta.dev())),
            file_id_128: Some(format!("{:032x}", meta.ino())),
            byte_len: meta.len(),
            mtime_ns,
            is_cloud_placeholder: false,
            is_offline_volume: false,
            resolved_path: fs::canonicalize(path).ok(),
        })
    }
}

/// Resolves the current canonical path of a file by its Windows volume GUID and
/// 128-bit `FileId` without hydrating cloud placeholders.
/// Returns `None` on non-Windows platforms, when absent, or when the volume is offline.
pub fn resolve_file_by_id(volume_guid_path: &str, file_id_128: &str) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        open_by_file_id_windows(volume_guid_path, file_id_128)
            .ok()
            .flatten()
            .and_then(|id| id.resolved_path)
    }
    #[cfg(not(windows))]
    {
        let _ = (volume_guid_path, file_id_128);
        None
    }
}

/// L1 lookup using Windows `OpenFileById` against `\\?\Volume{GUID}\`.
/// Returns `Ok(Some(identity))` when found, `Ok(None)` when absent on an online volume,
/// or `Err` with `is_offline_volume` signaled via `ErrorKind::NotFound` / `NotConnected`.
#[cfg(windows)]
fn open_by_file_id_windows(
    volume_guid_path: &str,
    file_id_128: &str,
) -> Result<Option<FileIdentity>, bool /* offline_volume */> {
    use std::ffi::c_void;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_DEV_NOT_EXIST, ERROR_NOT_READY, ERROR_PATH_NOT_FOUND,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, ExtendedFileIdType, FILE_ATTRIBUTE_OFFLINE, FILE_BASIC_INFO,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_ID_128, FILE_ID_DESCRIPTOR, FILE_ID_DESCRIPTOR_0,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, FileBasicInfo, FileStandardInfo, GetFileInformationByHandleEx,
        OPEN_EXISTING, OpenFileById,
    };
    const FILE_FLAG_NO_RECALL: u32 = 0x0010_0000;
    const FILE_ATTRIBUTE_RECALL_ON_OPEN: u32 = 0x0004_0000;
    const FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;

    let Some(id_bytes) = decode_hex_16(file_id_128) else {
        return Ok(None);
    };
    let mut vol = volume_guid_path.trim().to_string();
    if vol.is_empty() {
        return Ok(None);
    }
    if !vol.ends_with('\\') {
        vol.push('\\');
    }
    let vol_wide: Vec<u16> = vol.encode_utf16().chain(std::iter::once(0)).collect();

    // Opening the volume root requires trailing backslash on `\\?\Volume{GUID}\`.
    let vol_handle = unsafe {
        CreateFileW(
            vol_wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_NO_RECALL,
            std::ptr::null_mut(),
        )
    };
    if vol_handle == INVALID_HANDLE_VALUE {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        let offline = matches!(
            code,
            ERROR_PATH_NOT_FOUND | ERROR_NOT_READY | ERROR_DEV_NOT_EXIST
        );
        return Err(offline);
    }

    let desc = FILE_ID_DESCRIPTOR {
        dwSize: std::mem::size_of::<FILE_ID_DESCRIPTOR>() as u32,
        Type: ExtendedFileIdType,
        Anonymous: FILE_ID_DESCRIPTOR_0 {
            ExtendedFileId: FILE_ID_128 {
                Identifier: id_bytes,
            },
        },
    };
    let file_handle = unsafe {
        OpenFileById(
            vol_handle,
            &desc,
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_NO_RECALL,
        )
    };
    unsafe {
        CloseHandle(vol_handle);
    }
    if file_handle == INVALID_HANDLE_VALUE {
        let code = std::io::Error::last_os_error().raw_os_error().unwrap_or(0) as u32;
        if matches!(
            code,
            ERROR_PATH_NOT_FOUND | ERROR_NOT_READY | ERROR_DEV_NOT_EXIST
        ) {
            return Err(true);
        }
        return Ok(None);
    }

    let mut id = FileIdentity {
        volume_guid_path: Some(vol),
        file_id_128: Some(file_id_128.to_ascii_lowercase()),
        ..Default::default()
    };

    id.resolved_path = final_path_from_handle(file_handle);

    let mut std_info: FILE_STANDARD_INFO = unsafe { std::mem::zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file_handle,
            FileStandardInfo,
            (&mut std_info as *mut FILE_STANDARD_INFO).cast::<c_void>(),
            std::mem::size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } != 0
    {
        id.byte_len = std_info.EndOfFile.max(0) as u64;
    }

    let mut basic_info: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
    if unsafe {
        GetFileInformationByHandleEx(
            file_handle,
            FileBasicInfo,
            (&mut basic_info as *mut FILE_BASIC_INFO).cast::<c_void>(),
            std::mem::size_of::<FILE_BASIC_INFO>() as u32,
        )
    } != 0
    {
        const WINDOWS_TO_UNIX_100NS: i64 = 116_444_736_000_000_000;
        let unix_100ns = basic_info
            .LastWriteTime
            .saturating_sub(WINDOWS_TO_UNIX_100NS);
        id.mtime_ns = Some(unix_100ns.saturating_mul(100));
        id.is_cloud_placeholder = (basic_info.FileAttributes
            & (FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_OPEN
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS))
            != 0;
    }

    unsafe {
        CloseHandle(file_handle);
    }
    Ok(Some(id))
}

fn try_l1_locate(stored: &ExternalFileRef) -> Option<LocateOutcome> {
    #[cfg(windows)]
    {
        let (vol, fid) = (
            stored.volume_guid_path.as_deref()?,
            stored.file_id_128.as_deref()?,
        );
        match open_by_file_id_windows(vol, fid) {
            Err(true) => Some(LocateOutcome {
                status: ExternalRefStatus::OfflineVolume,
                resolved_path: None,
                identity: None,
                partial_hash: None,
                content_sha256: None,
                layer: 1,
                note: Some("文件所在磁盘或卷当前离线。".into()),
            }),
            Err(false) | Ok(None) => None,
            Ok(Some(id)) => {
                let path = id.resolved_path.clone()?;
                if is_in_recycle_bin(&path) {
                    return Some(LocateOutcome {
                        status: ExternalRefStatus::InRecycleBin,
                        resolved_path: Some(path),
                        identity: Some(id),
                        partial_hash: None,
                        content_sha256: None,
                        layer: 1,
                        note: Some("文件已移入回收站。".into()),
                    });
                }
                if id.is_cloud_placeholder {
                    return Some(LocateOutcome {
                        status: ExternalRefStatus::CloudPlaceholder,
                        resolved_path: Some(path),
                        identity: Some(id),
                        partial_hash: None,
                        content_sha256: None,
                        layer: 1,
                        note: Some("文件当前为云端占位符（未下载到本地）。".into()),
                    });
                }
                if is_non_cloud_reparse_point(&path) {
                    return Some(LocateOutcome {
                        status: ExternalRefStatus::Modified,
                        resolved_path: Some(path),
                        identity: Some(id),
                        partial_hash: None,
                        content_sha256: None,
                        layer: 1,
                        note: Some("文件现为符号链接或 NTFS 联接点，已拒绝自动跟随。".into()),
                    });
                }
                let partial = compute_partial_hash(&path, id.byte_len).ok();
                let mut content_sha256 = None;
                let partial_matches = match (stored.partial_hash.as_deref(), partial.as_deref()) {
                    (Some(a), Some(b)) => a == b,
                    (Some(_), None) => false,
                    (None, _) => stored.content_sha256.is_none(),
                };
                let sha_matches = if partial_matches && id.byte_len == stored.byte_len {
                    if let Some(expected_sha) = stored.content_sha256.as_deref() {
                        match compute_full_sha256(&path) {
                            Ok((actual_sha, _)) => {
                                let ok = actual_sha == expected_sha;
                                content_sha256 = Some(actual_sha);
                                ok
                            }
                            Err(_) => false,
                        }
                    } else {
                        true
                    }
                } else {
                    false
                };
                let same_content = id.byte_len == stored.byte_len && partial_matches && sha_matches;
                let status = if same_content {
                    ExternalRefStatus::Relocated
                } else {
                    ExternalRefStatus::Modified
                };
                let note = (!same_content && partial.is_none())
                    .then(|| "已定位到新路径，但未能读取文件内容进行校验。".into());
                Some(LocateOutcome {
                    status,
                    resolved_path: Some(path),
                    identity: Some(id),
                    partial_hash: partial,
                    content_sha256,
                    layer: 1,
                    note,
                })
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = stored;
        None
    }
}

/// Executes the full 4-layer locator state machine without hydrating cloud files.
pub fn locate_external_ref(stored: &ExternalFileRef, roots: &LocatorRoots) -> LocateOutcome {
    let stored_path = PathBuf::from(&stored.canonical_path);

    // L0: probe canonical_path first, comparing 128-bit file_id_128 before content.
    if let Ok(id) = inspect_file_identity(&stored_path) {
        let resolved = id.resolved_path.clone().unwrap_or_else(|| stored_path.clone());
        if is_in_recycle_bin(&resolved) {
            return LocateOutcome {
                status: ExternalRefStatus::InRecycleBin,
                resolved_path: Some(resolved),
                identity: Some(id),
                partial_hash: None,
                content_sha256: None,
                layer: 0,
                note: Some("文件已移入回收站。".into()),
            };
        }
        if id.is_cloud_placeholder {
            return LocateOutcome {
                status: ExternalRefStatus::CloudPlaceholder,
                resolved_path: Some(resolved),
                identity: Some(id),
                partial_hash: None,
                content_sha256: None,
                layer: 0,
                note: Some("文件当前为云端占位符（未下载到本地）。".into()),
            };
        }

        let id_mismatch = stored
            .file_id_128
            .as_deref()
            .zip(id.file_id_128.as_deref())
            .is_some_and(|(a, b)| !a.eq_ignore_ascii_case(b));

        if id_mismatch {
            // File at old path was replaced (e.g. MoveFileExW(REPLACE_EXISTING) or editor atomic save).
            // Check L1 FIRST so a moved+replaced original file is reported as `Relocated`, not `Modified`.
            if let Some(l1) = try_l1_locate(stored) {
                return l1;
            }
            // No old FileId found elsewhere: likely atomic in-place save (`ReplaceFileW` / temp+rename).
            let partial = compute_partial_hash(&resolved, id.byte_len).ok();
            let same_content = id.byte_len == stored.byte_len
                && stored
                    .partial_hash
                    .as_deref()
                    .zip(partial.as_deref())
                    .is_some_and(|(a, b)| a == b);
            let status = if same_content {
                if stored.status == ExternalRefStatus::ModifiedByAgent {
                    ExternalRefStatus::ModifiedByAgent
                } else {
                    ExternalRefStatus::Ok
                }
            } else {
                ExternalRefStatus::Modified
            };
            return LocateOutcome {
                status,
                resolved_path: Some(resolved),
                identity: Some(id),
                partial_hash: partial,
                content_sha256: None,
                layer: 0,
                note: (!same_content).then(|| "原路径的文件已被替换或修改。".into()),
            };
        }

        // Same FileId (or no stored FileId yet).
        if id.byte_len == stored.byte_len && id.mtime_ns == stored.mtime_ns {
            let status = if stored.status == ExternalRefStatus::ModifiedByAgent {
                ExternalRefStatus::ModifiedByAgent
            } else {
                ExternalRefStatus::Ok
            };
            return LocateOutcome {
                status,
                resolved_path: Some(resolved),
                identity: Some(id),
                partial_hash: stored.partial_hash.clone(),
                content_sha256: stored.content_sha256.clone(),
                layer: 0,
                note: None,
            };
        }

        let partial = compute_partial_hash(&resolved, id.byte_len).ok();
        let same_content = id.byte_len == stored.byte_len
            && stored
                .partial_hash
                .as_deref()
                .zip(partial.as_deref())
                .is_some_and(|(a, b)| a == b);
        let status = if same_content {
            if stored.status == ExternalRefStatus::ModifiedByAgent {
                ExternalRefStatus::ModifiedByAgent
            } else {
                ExternalRefStatus::Ok
            }
        } else {
            ExternalRefStatus::Modified
        };
        return LocateOutcome {
            status,
            resolved_path: Some(resolved),
            identity: Some(id),
            partial_hash: partial,
            content_sha256: None,
            layer: 0,
            note: None,
        };
    }

    // L1: path missing — try `OpenFileById` on `\\?\Volume{GUID}\`.
    if let Some(l1) = try_l1_locate(stored) {
        return l1;
    }

    // L2: bounded priority-ordered size-first scanner (project root -> Desktop -> Documents -> Downloads).
    if let Some(l2) = bounded_l2_search(stored, roots) {
        return l2;
    }

    // L3: unresolved.
    LocateOutcome {
        status: ExternalRefStatus::Missing,
        resolved_path: None,
        identity: None,
        partial_hash: None,
        content_sha256: None,
        layer: 3,
        note: Some("未能在原路径、卷索引或常用目录中找到该文件。".into()),
    }
}

/// P2 pure-Rust bounded priority-ordered size-first scanner.
fn bounded_l2_search(stored: &ExternalFileRef, roots: &LocatorRoots) -> Option<LocateOutcome> {
    let expected_partial = stored.partial_hash.as_deref()?;
    if stored.byte_len == 0 {
        return None;
    }
    let started = Instant::now();
    let mut queue: VecDeque<PathBuf> = VecDeque::new();
    if let Some(root) = &roots.project_root
        && root.is_dir()
    {
        queue.push_back(root.clone());
    }
    for root in &roots.extra_roots {
        if root.is_dir() && !queue.contains(root) {
            queue.push_back(root.clone());
        }
    }

    let mut dirs_seen = 0usize;
    let mut entries_seen = 0usize;
    while let Some(dir) = queue.pop_front() {
        if dirs_seen >= L2_MAX_DIRS
            || entries_seen >= L2_MAX_ENTRIES
            || started.elapsed() >= L2_MAX_DURATION
        {
            break;
        }
        dirs_seen += 1;
        let Ok(read_dir) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in read_dir.flatten() {
            entries_seen += 1;
            if entries_seen >= L2_MAX_ENTRIES || started.elapsed() >= L2_MAX_DURATION {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || is_non_cloud_reparse_point(&entry.path()) {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                if let Some(name) = path.file_name().and_then(|s| s.to_str())
                    && !should_skip_l2_dir(name)
                {
                    queue.push_back(path);
                }
                continue;
            }
            if !ft.is_file() || is_in_recycle_bin(&path) || is_cloud_placeholder(&path) {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            // Size-first filter avoids hashing unrelated files.
            if meta.len() != stored.byte_len {
                continue;
            }
            let Ok(candidate_partial) = compute_partial_hash(&path, meta.len()) else {
                continue;
            };
            if candidate_partial != expected_partial {
                continue;
            }
            let content_sha = if let Some(expected_sha) = stored.content_sha256.as_deref() {
                let Ok((actual_sha, _)) = compute_full_sha256(&path) else {
                    continue;
                };
                if actual_sha != expected_sha {
                    continue;
                }
                Some(actual_sha)
            } else {
                None
            };
            let identity = inspect_file_identity(&path).ok();
            let resolved = identity
                .as_ref()
                .and_then(|i| i.resolved_path.clone())
                .unwrap_or(path);
            return Some(LocateOutcome {
                status: ExternalRefStatus::Relocated,
                resolved_path: Some(resolved),
                identity,
                partial_hash: Some(candidate_partial),
                content_sha256: content_sha,
                layer: 2,
                note: Some("已通过有界目录扫描重新定位。".into()),
            });
        }
    }
    None
}

fn should_skip_l2_dir(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        ".git" | "node_modules" | "target" | "$recycle.bin" | "system volume information" | "appdata" | ".openo1"
    )
}
