//! Check a file under a pinned Work root without following reparse points
//! or modifying another path through a shared file identity.
use std::fs::{self, File};
use std::io;
use std::path::{Component, Path, PathBuf};

/// A plain path component for a managed ID or Windows file name.
/// Validate before joining the component to a trusted directory.
pub fn valid_path_component(id: &str) -> bool {
    if id.trim().is_empty()
        || id.ends_with(['.', ' '])
        || id.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
        || id.chars().any(char::is_control)
        || !matches!(
            Path::new(id).components().next(),
            Some(Component::Normal(_))
        )
    {
        return false;
    }
    // The same check runs on every component of a grep walk. Avoid
    // allocating uppercase copies of every filename and ancestor.
    let stem = id.split('.').next().unwrap_or_default().trim_end();
    if ["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"]
        .iter()
        .any(|name| stem.eq_ignore_ascii_case(name))
    {
        return false;
    }
    !stem.split_at_checked(3).is_some_and(|(prefix, suffix)| {
        (prefix.eq_ignore_ascii_case("COM") || prefix.eq_ignore_ascii_case("LPT"))
            && matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
    })
}

fn denied() -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        "文件不在授权目录内，或文件使用了链接。",
    )
}

/// Check metadata obtained without following a link, including NTFS junctions.
pub fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes()
            & windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT
            != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

pub fn single_link(file: &File) -> io::Result<bool> {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: the borrowed File owns this valid handle for the call and
        // info is a writable, correctly sized output buffer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info.nNumberOfLinks == 1)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(file.metadata()?.nlink() == 1)
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = file;
        Ok(false)
    }
}

fn pinned_root(root: &Path) -> io::Result<PathBuf> {
    let path = root.canonicalize()?;
    if !root.is_absolute() || crate::normalize_lock_key(root) != crate::normalize_lock_key(&path) {
        return Err(denied());
    }
    Ok(path)
}

pub(crate) fn check_write_targets(root: &Path, paths: &[PathBuf]) -> io::Result<()> {
    let pinned = pinned_root(root)?;
    for path in paths {
        let relative = path.strip_prefix(&pinned).map_err(|_| denied())?;
        match open_under(&pinned, relative, true) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

pub fn open_regular(root: &Path, relative: &Path) -> io::Result<File> {
    open_under(&pinned_root(root)?, relative, false)
}

/// Opens an already-verified absolute regular file without following symlinks
/// or NTFS reparse points, and verifies it has exactly one hard link.
pub fn open_absolute_regular_single_link(path: &Path) -> io::Result<File> {
    if !path.is_absolute() {
        return Err(denied());
    }
    let sym_meta = fs::symlink_metadata(path)?;
    if !sym_meta.is_file() || linked(&sym_meta) {
        return Err(denied());
    }
    let mut options = File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        const FILE_FLAG_NO_RECALL: u32 = 0x0010_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_NO_RECALL);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() || linked(&meta) || !single_link(&file)? {
        return Err(denied());
    }
    Ok(file)
}

/// A search resolves its root once. Every file still checks its ancestors,
/// identity and final location against the original canonical root.
pub(crate) struct ReadRoot(PathBuf);

impl ReadRoot {
    pub(crate) fn pin(root: &Path) -> io::Result<Self> {
        pinned_root(root).map(Self)
    }

    pub(crate) fn open(&self, path: &Path) -> io::Result<File> {
        let relative = path.strip_prefix(&self.0).map_err(|_| denied())?;
        open_under(&self.0, relative, false)
    }
}

fn open_under(root: &Path, relative: &Path, writing: bool) -> io::Result<File> {
    let mut path = root.to_owned();
    // Check the entire tail before an absent parent ends the disk walk.
    if relative.components().any(|part| {
        !matches!(part, Component::Normal(_))
            || (cfg!(windows) && !part.as_os_str().to_str().is_some_and(valid_path_component))
            || (writing && part.as_os_str().eq_ignore_ascii_case(".git"))
    }) {
        return Err(denied());
    }
    let mut parts = relative.components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Err(denied());
        };
        path.push(name);
        let meta = fs::symlink_metadata(&path)?;
        if linked(&meta) || (parts.peek().is_some() && !meta.is_dir()) {
            return Err(denied());
        }
        if parts.peek().is_none() {
            if !meta.is_file() {
                return Err(denied());
            }
            let mut options = File::options();
            options.read(true);
            #[cfg(windows)]
            {
                use std::os::windows::fs::OpenOptionsExt;
                use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
                options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
            let file = options.open(&path)?;
            let meta = file.metadata()?;
            if !meta.is_file()
                || linked(&meta)
                || !single_link(&file)?
                || !path.canonicalize()?.starts_with(root)
            {
                return Err(denied());
            }
            return Ok(file);
        }
    }
    Err(denied())
}
