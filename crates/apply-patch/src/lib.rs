mod file_update;
pub mod parser;
mod seek_sequence;
pub mod streaming_parser;
mod text_file;

use std::fs;
use std::io;
use std::io::Read;
use std::io::Seek;
use std::io::Write;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use similar::TextDiff;
use thiserror::Error;

pub use file_update::ApplyPatchFileUpdate;
pub use file_update::unified_diff_from_chunks;
pub use parser::Hunk;
pub use parser::ParseError;
pub use parser::UpdateFileChunk;
pub use parser::parse_patch;
pub use streaming_parser::StreamingPatchParser;

#[derive(Debug, Error)]
pub enum ApplyPatchError {
    #[error(transparent)]
    ParseError(#[from] ParseError),
    #[error(transparent)]
    IoError(#[from] IoError),
    #[error("{0}")]
    ComputeReplacements(String),
    #[error("path '{path}' is outside allowed roots")]
    PathOutsideAllowedRoots { path: PathBuf },
    #[error("patch target changed after verification, retry with current paths")]
    TargetChanged,
    #[error("patch contains no file operations")]
    EmptyPatch,
}

#[derive(Debug, Error)]
#[error("{context}: {source}")]
pub struct IoError {
    pub context: String,
    #[source]
    pub source: std::io::Error,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ApplyPatchArgs {
    pub patch: String,
    pub hunks: Vec<Hunk>,
    pub environment_id: Option<String>,
}

#[derive(Debug, Default, PartialEq, Eq, Clone)]
pub struct AffectedPaths {
    pub added: Vec<PathBuf>,
    pub modified: Vec<PathBuf>,
    pub deleted: Vec<PathBuf>,
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub struct ApplyPatchSummary {
    pub affected: AffectedPaths,
    pub summary: String,
    pub unified_diff: String,
}

/// A host-only receipt for one filesystem mutation. Runs synchronously on the
/// writer thread, before any later operation or diff generation. The path is
/// absolute. `None` means absent, whereas `Some(&[])` denotes an empty file.
/// An interrupted write reports the committed prefix before returning its error.
/// Implementations must not reenter the same workspace locks.
pub trait PatchObserver: Send + Sync {
    fn on_write(&self, path: &Path, before: Option<&[u8]>, after: Option<&[u8]>);
}

/// Normalize a path lexically without requiring it to exist on disk.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::RootDir => out.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !matches!(
                    out.components().next_back(),
                    Some(Component::RootDir | Component::Prefix(_)) | None
                ) {
                    out.pop();
                }
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Resolve `raw_path` relative to `cwd` and canonicalize the deepest existing ancestor.
pub fn resolve_target_path(cwd: &Path, raw_path: &Path) -> PathBuf {
    let joined = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        cwd.join(raw_path)
    };
    resolve_absolute_ancestor(&joined)
}

fn resolve_absolute_ancestor(path: &Path) -> PathBuf {
    // Anchor a relative cwd (including ".") before reducing "..", even when
    // the target and every directory below cwd still need to be created.
    let absolute;
    let path = if path.is_absolute() {
        path
    } else if let Ok(resolved) = std::path::absolute(path) {
        absolute = resolved;
        &absolute
    } else {
        path
    };
    resolve_existing_ancestor(&normalize_lexical(path))
}

fn resolve_existing_ancestor(path: &Path) -> PathBuf {
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut cursor = path;
    loop {
        if cursor.exists()
            && let Ok(canon) = fs::canonicalize(cursor)
        {
            let mut result = canon;
            for part in tail.into_iter().rev() {
                result.push(part);
            }
            return result;
        }
        match (cursor.parent(), cursor.file_name()) {
            (Some(parent), Some(name)) => {
                tail.push(name);
                cursor = parent;
            }
            _ => return path.to_path_buf(),
        }
    }
}

pub fn is_within_allowed_roots(path: &Path, allowed_roots: &[PathBuf]) -> bool {
    let resolved_path = resolve_absolute_ancestor(path);
    allowed_roots.iter().any(|root| {
        let resolved_root = resolve_absolute_ancestor(root);
        resolved_root.is_absolute() && resolved_path.starts_with(&resolved_root)
    })
}

/// Verify and collect all paths touched by `hunks` before mutating disk.
pub fn verify_patch_paths(
    hunks: &[Hunk],
    cwd: &Path,
    allowed_roots: &[PathBuf],
) -> Result<Vec<PathBuf>, ApplyPatchError> {
    let mut resolved = Vec::new();
    for hunk in hunks {
        let (src, dst) = hunk.paths();
        for p in std::iter::once(src).chain(dst) {
            let abs = resolve_target_path(cwd, p);
            if !allowed_roots.is_empty() && !is_within_allowed_roots(&abs, allowed_roots) {
                return Err(ApplyPatchError::PathOutsideAllowedRoots { path: abs });
            }
            resolved.push(abs);
        }
    }
    Ok(resolved)
}

enum PreparedWrite<'a> {
    Add {
        target: PathBuf,
        display_path: PathBuf,
        contents: &'a str,
    },
    Delete {
        target: PathBuf,
        display_path: PathBuf,
        old_contents: String,
    },
    Update {
        source: PathBuf,
        move_to: Option<PathBuf>,
        display_path: PathBuf,
        old_contents: String,
        new_contents: String,
    },
}

pub fn apply_patch(patch: &str, cwd: &Path) -> Result<ApplyPatchSummary, ApplyPatchError> {
    let parsed = parse_patch(patch)?;
    apply_hunks(&parsed.hunks, cwd)
}

pub fn apply_hunks(hunks: &[Hunk], cwd: &Path) -> Result<ApplyPatchSummary, ApplyPatchError> {
    apply_hunks_with_observer(hunks, cwd, None)
}

/// With an observer, bytes go directly to the host and the public summary's
/// unified diff stays empty. Ordinary callers retain the original diff.
pub fn apply_hunks_with_observer(
    hunks: &[Hunk],
    cwd: &Path,
    observer: Option<&dyn PatchObserver>,
) -> Result<ApplyPatchSummary, ApplyPatchError> {
    apply_hunks_inner(hunks, cwd, None, observer)
}

/// Commit against the exact ordered paths returned by [verify_patch_paths].
/// A sorted lock key set is insufficient: a move's source and destination can
/// switch places without changing that set. Re-resolve under the caller's
/// resource guard, keep the checked paths, and reject drift before any writes.
pub fn apply_hunks_with_verified_paths(
    hunks: &[Hunk],
    cwd: &Path,
    approved_paths: &[PathBuf],
    observer: Option<&dyn PatchObserver>,
) -> Result<ApplyPatchSummary, ApplyPatchError> {
    apply_hunks_inner(hunks, cwd, Some(approved_paths), observer)
}

fn apply_hunks_inner(
    hunks: &[Hunk],
    cwd: &Path,
    approved_paths: Option<&[PathBuf]>,
    observer: Option<&dyn PatchObserver>,
) -> Result<ApplyPatchSummary, ApplyPatchError> {
    if hunks.is_empty() {
        return Err(ApplyPatchError::EmptyPatch);
    }

    let mut approved = approved_paths.map(|paths| paths.iter());
    let mut checked_path = |path: &Path| -> Result<PathBuf, ApplyPatchError> {
        let resolved = resolve_target_path(cwd, path);
        if let Some(expected) = approved.as_mut()
            && (expected.next() != Some(&resolved)
                || !resolved.is_absolute()
                || fs::symlink_metadata(&resolved).is_ok_and(|m| m.is_symlink()))
        {
            return Err(ApplyPatchError::TargetChanged);
        }
        Ok(resolved)
    };

    // Phase 1: compute and validate all file updates before mutating disk.
    let mut prepared = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        match hunk {
            Hunk::AddFile { path, contents } => {
                let target = checked_path(path)?;
                prepared.push(PreparedWrite::Add {
                    target,
                    display_path: path.clone(),
                    contents,
                });
            }
            Hunk::DeleteFile { path } => {
                let target = checked_path(path)?;
                let meta = fs::symlink_metadata(&target).map_err(|err| {
                    ApplyPatchError::IoError(IoError {
                        context: format!("Failed to delete file {}", target.display()),
                        source: err,
                    })
                })?;
                if meta.is_dir() {
                    return Err(ApplyPatchError::IoError(IoError {
                        context: format!("Failed to delete file {}", target.display()),
                        source: io::Error::new(io::ErrorKind::InvalidInput, "path is a directory"),
                    }));
                }
                let old_contents = if observer.is_some() {
                    String::new()
                } else {
                    fs::read_to_string(&target).unwrap_or_default()
                };
                prepared.push(PreparedWrite::Delete {
                    target,
                    display_path: path.clone(),
                    old_contents,
                });
            }
            Hunk::UpdateFile {
                path,
                move_path,
                chunks,
            } => {
                let source = checked_path(path)?;
                let applied = file_update::derive_new_contents_from_chunks(&source, chunks)?;
                // A self-move after path resolution is an in-place update.
                // Writing and then deleting the same file would lose it.
                let move_to = move_path
                    .as_deref()
                    .map(&mut checked_path)
                    .transpose()?
                    .filter(|dest| dest != &source);
                prepared.push(PreparedWrite::Update {
                    source,
                    move_to,
                    display_path: move_path.clone().unwrap_or_else(|| path.clone()),
                    old_contents: if observer.is_some() {
                        String::new()
                    } else {
                        applied.original_contents
                    },
                    new_contents: applied.new_contents,
                });
            }
        }
    }
    if approved.is_some_and(|mut paths| paths.next().is_some()) {
        return Err(ApplyPatchError::TargetChanged);
    }

    // Phase 2: commit prepared changes and collect summary + unified diff.
    let mut affected = AffectedPaths::default();
    let mut unified_diff = String::new();
    let mut append_diff = |path: &Path, old: &str, new: &str| {
        if observer.is_none() {
            let diff = TextDiff::from_lines(old, new)
                .unified_diff()
                .header(
                    &format!("a/{}", path.display()),
                    &format!("b/{}", path.display()),
                )
                .to_string();
            unified_diff.push_str(&diff);
        }
    };
    for op in prepared {
        match op {
            PreparedWrite::Add {
                target,
                display_path,
                contents,
            } => {
                write_file_creating_parents(&target, contents.as_bytes(), observer)?;
                append_diff(&display_path, "", contents);
                affected.added.push(display_path);
            }
            PreparedWrite::Delete {
                target,
                display_path,
                old_contents,
            } => {
                delete_file(&target, observer, "delete file")?;
                append_diff(&display_path, &old_contents, "");
                affected.deleted.push(display_path);
            }
            PreparedWrite::Update {
                source,
                move_to,
                display_path,
                old_contents,
                new_contents,
            } => {
                if let Some(dest) = move_to {
                    write_file_creating_parents(&dest, new_contents.as_bytes(), observer)?;
                    delete_file(&source, observer, "remove original")?;
                } else {
                    write_file_creating_parents(&source, new_contents.as_bytes(), observer)?;
                }
                append_diff(&display_path, &old_contents, &new_contents);
                affected.modified.push(display_path);
            }
        }
    }

    let summary = format_summary(&affected);
    Ok(ApplyPatchSummary {
        affected,
        summary,
        unified_diff,
    })
}

/// Read immediately before each operation, not from the preparation pass:
/// an earlier hunk can already have changed this path. Reject unreadable files
/// and dangling links rather than making a rollback treat them as creations.
fn existing_regular_file(path: &Path) -> io::Result<bool> {
    if !path.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected an absolute path",
        ));
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(true),
        Ok(_) => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        )),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn delete_file(
    path: &Path,
    observer: Option<&dyn PatchObserver>,
    action: &str,
) -> Result<(), ApplyPatchError> {
    let fail = |source| {
        ApplyPatchError::IoError(IoError {
            context: format!("Failed to {action} {}", path.display()),
            source,
        })
    };
    if let Some(observer) = observer {
        if !existing_regular_file(path).map_err(fail)? {
            return Err(fail(io::ErrorKind::NotFound.into()));
        }
        let before = fs::read(path).map_err(fail)?;
        fs::remove_file(path).map_err(fail)?;
        observer.on_write(path, Some(&before), None);
    } else {
        fs::remove_file(path).map_err(fail)?;
    }
    Ok(())
}

fn write_file_creating_parents(
    path: &Path,
    bytes: &[u8],
    observer: Option<&dyn PatchObserver>,
) -> Result<(), ApplyPatchError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|err| {
            ApplyPatchError::IoError(IoError {
                context: format!("Failed to create parent directories for {}", path.display()),
                source: err,
            })
        })?;
    }
    let fail = |source| {
        ApplyPatchError::IoError(IoError {
            context: format!("Failed to write file {}", path.display()),
            source,
        })
    };
    let Some(observer) = observer else {
        return fs::write(path, bytes).map_err(fail);
    };
    // Never truncate before reading. A concurrent creation must fail rather
    // than overwrite a file that would be recorded as previously absent.
    let (file, before) = if existing_regular_file(path).map_err(fail)? {
        let mut file = fs::File::options()
            .read(true)
            .write(true)
            .open(path)
            .map_err(fail)?;
        let mut before = Vec::new();
        file.read_to_end(&mut before).map_err(fail)?;
        file.rewind().map_err(fail)?;
        file.set_len(0).map_err(fail)?;
        (file, Some(before))
    } else {
        (fs::File::create_new(path).map_err(fail)?, None)
    };
    write_observed_contents(file, path, before.as_deref(), bytes, observer).map_err(fail)
}

/// The destination has already been created or truncated. Even an error on the
/// first write leaves an empty file, and a short write may leave a prefix.
fn write_observed_contents(
    mut file: impl Write,
    path: &Path,
    before: Option<&[u8]>,
    bytes: &[u8],
    observer: &dyn PatchObserver,
) -> io::Result<()> {
    let mut committed = 0;
    while committed < bytes.len() {
        let error = match file.write(&bytes[committed..]) {
            Ok(0) => io::ErrorKind::WriteZero.into(),
            Ok(n) => {
                committed += n;
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => error,
        };
        drop(file);
        observer.on_write(path, before, Some(&bytes[..committed]));
        return Err(error);
    }
    drop(file);
    observer.on_write(path, before, Some(bytes));
    Ok(())
}

fn format_summary(affected: &AffectedPaths) -> String {
    let mut lines = vec!["Success. Updated the following files:".to_string()];
    for path in &affected.added {
        lines.push(format!("A {}", path.display()));
    }
    for path in &affected.modified {
        lines.push(format!("M {}", path.display()));
    }
    for path in &affected.deleted {
        lines.push(format!("D {}", path.display()));
    }
    lines.join("\n")
}

#[cfg(test)]
mod observed_tests;

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    use super::*;

    #[test]
    fn apply_patch_add_update_move_and_delete() {
        let dir = tempdir().unwrap();
        let root = dir.path();

        // 1. Add two files
        let add_patch = "\
*** Begin Patch
*** Add File: nested/hello.txt
+hello
+world
*** Add File: obsolete.txt
+temp
*** End Patch";
        let res = apply_patch(add_patch, root).unwrap();
        assert_eq!(
            res.affected.added,
            vec![
                PathBuf::from("nested/hello.txt"),
                PathBuf::from("obsolete.txt")
            ]
        );
        assert!(res.summary.contains("A nested"));
        assert_eq!(
            fs::read_to_string(root.join("nested/hello.txt")).unwrap(),
            "hello\nworld\n"
        );

        // 2. Update with fuzzy context + move + delete
        let update_patch = "\
*** Begin Patch
*** Update File: nested/hello.txt
*** Move to: nested/greet.txt
@@
 hello
-world
+openo1
*** Delete File: obsolete.txt
*** End Patch";
        let res2 = apply_patch(update_patch, root).unwrap();
        assert_eq!(
            res2.affected.modified,
            vec![PathBuf::from("nested/greet.txt")]
        );
        assert_eq!(res2.affected.deleted, vec![PathBuf::from("obsolete.txt")]);
        assert!(!root.join("nested/hello.txt").exists());
        assert!(!root.join("obsolete.txt").exists());
        assert_eq!(
            fs::read_to_string(root.join("nested/greet.txt")).unwrap(),
            "hello\nopeno1\n"
        );
    }

    #[test]
    fn apply_patch_multi_chunk_and_eof() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("sample.rs");
        fs::write(
            &file_path,
            "fn alpha() {\n    old_alpha();\n}\n\nfn beta() {}\n\nfn tail() {}\n",
        )
        .unwrap();

        let patch = "\
*** Begin Patch
*** Update File: sample.rs
@@ fn alpha() {
-    old_alpha();
+    new_alpha();
@@
-fn tail() {}
+fn tail_v2() {}
*** End of File
*** End Patch";
        apply_patch(patch, dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&file_path).unwrap(),
            "fn alpha() {\n    new_alpha();\n}\n\nfn beta() {}\n\nfn tail_v2() {}\n"
        );
    }

    #[test]
    fn apply_patch_preserves_crlf_line_endings() {
        let dir = tempdir().unwrap();
        let file_path = dir.path().join("win.txt");
        fs::write(&file_path, "first\r\nsecond\r\n").unwrap();

        let patch = "\
*** Begin Patch
*** Update File: win.txt
@@
 first
-second
+updated
*** End Patch";
        apply_patch(patch, dir.path()).unwrap();
        assert_eq!(
            fs::read_to_string(&file_path).unwrap(),
            "first\r\nupdated\r\n"
        );
    }

    #[test]
    fn apply_patch_verify_paths_rejects_escape() {
        let dir = tempdir().unwrap();
        let workspace = dir.path().join("ws");
        fs::create_dir_all(&workspace).unwrap();

        let patch = "\
*** Begin Patch
*** Add File: ../escape.txt
+bad
*** End Patch";
        let parsed = parse_patch(patch).unwrap();
        let err = verify_patch_paths(&parsed.hunks, &workspace, std::slice::from_ref(&workspace))
            .unwrap_err();
        assert!(matches!(
            err,
            ApplyPatchError::PathOutsideAllowedRoots { .. }
        ));
    }

    #[test]
    fn apply_patch_does_not_mutate_earlier_file_when_later_hunk_fails() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("good.txt"), "before\n").unwrap();

        let patch = "\
*** Begin Patch
*** Update File: good.txt
@@
-before
+after
*** Update File: missing.txt
@@
-x
+y
*** End Patch";
        let err = apply_patch(patch, dir.path()).unwrap_err();
        assert!(matches!(err, ApplyPatchError::IoError(_)));
        assert_eq!(
            fs::read_to_string(dir.path().join("good.txt")).unwrap(),
            "before\n"
        );
    }
}
