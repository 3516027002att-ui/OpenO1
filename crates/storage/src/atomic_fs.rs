use std::fs;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

use uuid::Uuid;

/// RAII cleanup guard for staging temp files: removes the temp file on drop unless disarmed.
pub struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    pub fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    pub fn path(&self) -> &Path {
        self.path.as_deref().unwrap_or_else(|| Path::new(""))
    }

    pub fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Creates a uniquely named sibling staging path in the same directory as `target`.
pub fn sibling_temp_path(target: &Path) -> PathBuf {
    let base = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("blob");
    let tmp_name = format!(".{base}.tmp-{}", Uuid::new_v4().simple());
    target.with_file_name(tmp_name)
}

/// Atomically writes `bytes` to `target` using a same-directory temp file, `sync_all`,
/// and OS-native atomic replace (`MoveFileExW` on Windows, `rename` on Unix).
pub fn atomic_write_bytes(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp_path = sibling_temp_path(target);
    let mut guard = TempFileGuard::new(tmp_path.clone());
    {
        let mut file = File::create(&tmp_path)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    atomic_replace_file(&tmp_path, target)?;
    guard.disarm();
    Ok(())
}

/// Atomically replaces `dst` with `src` (both must reside on the same volume/filesystem).
///
/// - On Windows: uses `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`
///   to avoid the non-atomic `remove_file` + `rename` race window.
/// - On Unix: uses POSIX atomic `std::fs::rename`.
pub fn atomic_replace_file(src: &Path, dst: &Path) -> std::io::Result<()> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
        use windows_sys::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
        use windows_sys::Win32::Storage::FileSystem::MoveFileExW;

        let src_wide: Vec<u16> = src
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let dst_wide: Vec<u16> = dst
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        // SAFETY: Both pointers are valid null-terminated UTF-16 buffers that outlive the call.
        let ok = unsafe {
            MoveFileExW(
                src_wide.as_ptr(),
                dst_wide.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(windows))]
    {
        fs::rename(src, dst)
    }
}
