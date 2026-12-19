//! Check every selected path after staging, again at its turn, and once the
//! workspace scan completes. The workspace lock excludes cooperating writers.
//! External editors can still save between filesystem calls, so record each
//! successful operation before doing any more fallible work.
use super::*;
use std::io::{self, ErrorKind};
use tempfile::TempPath;

#[cfg(test)]
mod tests;

struct Target<'a> {
    entry: &'a FileChangeEntry,
    observed: Option<String>,
    permissions: Option<fs::Permissions>,
    replacement: Option<TempPath>,
}

#[derive(Default)]
struct Receipts {
    restored: Vec<String>,
    deleted: Vec<String>,
    forced: Vec<RollbackConflict>,
}

pub(super) struct Plan<'a> {
    root: &'a Path,
    work_id: &'a str,
    targets: Vec<Target<'a>>,
    // Drop staged files before removing any still-empty directories we made.
    created: CreatedDirs,
    receipts: Receipts,
    buffer: Vec<u8>,
}

impl<'a> Plan<'a> {
    pub(super) fn prepare(
        root: &'a Path,
        artifacts: &ArtifactStore,
        work_id: &'a str,
        selected: Vec<&'a FileChangeEntry>,
        expected: Option<&[RollbackConflict]>,
    ) -> Result<Self, LeaseError> {
        let mut plan = Self {
            root,
            work_id,
            targets: Vec::with_capacity(selected.len()),
            created: CreatedDirs::default(),
            receipts: Receipts::default(),
            buffer: vec![0; 64 * 1024],
        };
        let mut conflicts = Vec::new();
        for entry in selected {
            let rel = &entry.rel_path;
            let meta = check_plain_path(root, rel)?;
            let observed = meta
                .as_ref()
                .map(|_| digest(&root.join(rel), &mut plan.buffer, io::sink()))
                .transpose()?;
            let target = Target {
                entry,
                observed,
                permissions: meta.map(|m| m.permissions()),
                replacement: None,
            };
            if target.conflicts() {
                conflicts.push(target.conflict());
            }
            // A clean file may change while the others are staged or published.
            plan.targets.push(target);
        }
        if let Some(expected) = expected {
            // Both selection modes iterate a sorted set. Compare every hash,
            // including absence, before the first workspace write.
            let mut reviewed: Vec<_> = expected.iter().collect();
            reviewed.sort_unstable_by(|a, b| a.rel_path.cmp(&b.rel_path));
            if reviewed.is_empty() || !reviewed.into_iter().eq(conflicts.iter()) {
                return Err(LeaseError::RollbackConflictsChanged);
            }
        } else if !conflicts.is_empty() {
            return Err(LeaseError::RollbackConflict { conflicts });
        }
        for target in &mut plan.targets {
            target.stage(root, artifacts, &mut plan.created, &mut plan.buffer)?;
        }
        Ok(plan)
    }

    pub(super) fn verify_all(&mut self) -> Result<(), LeaseError> {
        for target in &self.targets {
            target.verify_observed(self.root, &mut self.buffer)?;
        }
        Ok(())
    }

    pub(super) fn apply(mut self) -> Result<Self, LeaseError> {
        for target in &mut self.targets {
            if let Err(error) = target.publish(self.root, &mut self.buffer, &mut self.receipts) {
                return Err(self
                    .receipts
                    .stop(self.work_id, Some(&target.entry.rel_path), error));
            }
        }
        Ok(self)
    }

    pub(super) fn finish(
        mut self,
        snapshot: io::Result<WorkspaceCleanlinessSnapshot>,
    ) -> Result<WorkRollbackOutcome, LeaseError> {
        let snapshot = match snapshot {
            Ok(snapshot) => snapshot,
            Err(err) => return Err(self.receipts.stop(self.work_id, None, err.into())),
        };
        let mut skipped_already_clean = Vec::new();
        for target in &self.targets {
            let rel = &target.entry.rel_path;
            // The scanner skips links and some directories, and may have
            // visited this file long ago. Verify the live path independently.
            let expected = target
                .entry
                .before_sha256
                .as_ref()
                .filter(|_| WorkspaceCleanlinessSnapshot::includes_path(rel));
            if snapshot.files.get(rel) != expected {
                return Err(self.receipts.stop(
                    self.work_id,
                    Some(rel),
                    LeaseError::RollbackConflictsChanged,
                ));
            }
            if let Err(err) = target.verify_result(self.root, &mut self.buffer) {
                return Err(self.receipts.stop(self.work_id, Some(rel), err));
            }
            if target.clean() {
                skipped_already_clean.push(rel.clone());
            }
        }
        let receipts = std::mem::take(&mut self.receipts);
        Ok(WorkRollbackOutcome {
            work_id: self.work_id.to_owned(),
            restored_files: receipts.restored,
            deleted_files: receipts.deleted,
            skipped_already_clean,
            forced_conflicts: receipts.forced,
            new_workspace_fingerprint: snapshot.fingerprint,
        })
    }
}

impl Receipts {
    fn stop(&mut self, work_id: &str, path: Option<&str>, error: LeaseError) -> LeaseError {
        if self.restored.is_empty() && self.deleted.is_empty() {
            return error;
        }
        let reason = match (&error, path) {
            (_, None) => RollbackStopReason::Fingerprint,
            (LeaseError::RollbackConflictsChanged, _) => RollbackStopReason::Conflict,
            _ => RollbackStopReason::Io,
        };
        tracing::warn!(%work_id, ?path, %error, "rollback interrupted after filesystem writes");
        let receipts = std::mem::take(self);
        LeaseError::RollbackPartial(Box::new(WorkRollbackPartial {
            work_id: work_id.to_owned(),
            restored_files: receipts.restored,
            deleted_files: receipts.deleted,
            forced_conflicts: receipts.forced,
            failed_path: path.map(str::to_owned),
            reason,
        }))
    }
}

impl Target<'_> {
    fn clean(&self) -> bool {
        self.observed == self.entry.before_sha256
    }

    fn conflicts(&self) -> bool {
        !self.clean() && self.observed != self.entry.after_sha256
    }

    fn conflict(&self) -> RollbackConflict {
        RollbackConflict {
            rel_path: self.entry.rel_path.clone(),
            expected_after_sha256: self.entry.after_sha256.clone(),
            actual_current_sha256: self.observed.clone(),
            before_sha256: self.entry.before_sha256.clone(),
        }
    }

    fn stage(
        &mut self,
        root: &Path,
        artifacts: &ArtifactStore,
        created: &mut CreatedDirs,
        buffer: &mut [u8],
    ) -> Result<(), LeaseError> {
        if self.clean() || self.entry.kind == FileChangeKind::Created {
            return Ok(());
        }
        let (Some(id), Some(sha)) = (&self.entry.before_artifact_id, &self.entry.before_sha256)
        else {
            return Err(LeaseError::RollbackFailed(
                "incomplete before-artifact".into(),
            ));
        };
        let rel = &self.entry.rel_path;
        let abs = root.join(rel);
        let parent = abs
            .parent()
            .ok_or_else(|| LeaseError::RollbackFailed("missing target directory".into()))?;
        checked_path(root, rel)?;
        created.ensure(root, parent)?;
        checked_path(root, rel)?;
        let (mut temp, path) = tempfile::Builder::new()
            .prefix(".openo1-rollback-")
            .tempfile_in(parent)?
            .into_parts();
        // The plan owns cleanup even on a short copy or failed sync.
        self.replacement = Some(path);
        if digest(&artifacts.blob_path(id)?, buffer, &mut temp)? != *sha {
            return Err(LeaseError::RollbackFailed(format!(
                "before-artifact '{id}' for '{rel}' failed integrity check"
            )));
        }
        if let Some(permissions) = &self.permissions {
            temp.set_permissions(permissions.clone())?;
        }
        temp.sync_all()?;
        Ok(())
    }

    fn verify_observed(&self, root: &Path, buffer: &mut [u8]) -> Result<(), LeaseError> {
        let rel = &self.entry.rel_path;
        let meta = checked_path(root, rel)?;
        if meta.as_ref().map(fs::Metadata::permissions) != self.permissions {
            return Err(LeaseError::RollbackConflictsChanged);
        }
        verify(root, rel, meta, self.observed.as_deref(), buffer)
    }

    fn verify_result(&self, root: &Path, buffer: &mut [u8]) -> Result<(), LeaseError> {
        let rel = &self.entry.rel_path;
        verify(
            root,
            rel,
            checked_path(root, rel)?,
            self.entry.before_sha256.as_deref(),
            buffer,
        )
    }

    fn publish(
        &mut self,
        root: &Path,
        buffer: &mut [u8],
        receipts: &mut Receipts,
    ) -> Result<(), LeaseError> {
        let rel = &self.entry.rel_path;
        let abs = root.join(rel);
        // The staged path was closed to bound descriptors. Check it again
        // before the final target check, never after the last target hash.
        if let Some(temp) = &self.replacement {
            checked_path(root, rel)?;
            let meta = fs::symlink_metadata(temp)?;
            if !meta.is_file()
                || is_link(&meta)
                || Some(digest(temp, buffer, io::sink())?) != self.entry.before_sha256
            {
                return Err(LeaseError::RollbackConflictsChanged);
            }
        }
        self.verify_observed(root, buffer)?;
        if self.clean() {
            return Ok(());
        }
        match self.replacement.take() {
            Some(temp) => {
                let result = if self.observed.is_some() {
                    temp.persist(&abs)
                } else {
                    temp.persist_noclobber(&abs)
                };
                if let Err(err) = result {
                    self.replacement = Some(err.path);
                    return Err(changed_or_io(err.error));
                }
                receipts.restored.push(rel.clone());
            }
            None if self.entry.kind == FileChangeKind::Created => {
                fs::remove_file(&abs).map_err(changed_or_io)?;
                receipts.deleted.push(rel.clone());
            }
            None => return Err(LeaseError::RollbackFailed("missing replacement".into())),
        }
        if self.conflicts() {
            receipts.forced.push(self.conflict());
        }
        self.verify_result(root, buffer)
    }
}

fn changed_or_io(err: io::Error) -> LeaseError {
    match err.kind() {
        ErrorKind::NotFound
        | ErrorKind::AlreadyExists
        | ErrorKind::NotADirectory
        | ErrorKind::IsADirectory => LeaseError::RollbackConflictsChanged,
        _ => err.into(),
    }
}

fn checked_path(root: &Path, rel: &str) -> Result<Option<fs::Metadata>, LeaseError> {
    check_plain_path(root, rel).map_err(|err| match err {
        LeaseError::Io(err) => changed_or_io(err),
        LeaseError::RollbackFailed(_) => LeaseError::RollbackConflictsChanged,
        other => other,
    })
}

fn verify(
    root: &Path,
    rel: &str,
    meta: Option<fs::Metadata>,
    expected: Option<&str>,
    buffer: &mut [u8],
) -> Result<(), LeaseError> {
    match (meta, expected) {
        (None, None) => Ok(()),
        (Some(before), Some(expected)) => {
            if digest(&root.join(rel), buffer, io::sink()).map_err(changed_or_io)? != expected {
                return Err(LeaseError::RollbackConflictsChanged);
            }
            // An editor may rename over an open file while its old bytes
            // are being hashed. Recheck the path and its ancestors too.
            let after = checked_path(root, rel)?.ok_or(LeaseError::RollbackConflictsChanged)?;
            if before.len() != after.len()
                || before.modified().ok() != after.modified().ok()
                || before.permissions() != after.permissions()
            {
                return Err(LeaseError::RollbackConflictsChanged);
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::MetadataExt;
                if before.dev() != after.dev()
                    || before.ino() != after.ino()
                    || before.ctime() != after.ctime()
                    || before.ctime_nsec() != after.ctime_nsec()
                {
                    return Err(LeaseError::RollbackConflictsChanged);
                }
            }
            Ok(())
        }
        _ => Err(LeaseError::RollbackConflictsChanged),
    }
}

fn digest(path: &Path, buffer: &mut [u8], mut output: impl Write) -> io::Result<String> {
    let mut input = fs::File::open(path)?;
    let mut hash = Sha256Hasher::new();
    loop {
        let n = match input.read(buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        };
        hash.update(&buffer[..n]);
        output.write_all(&buffer[..n])?;
    }
    Ok(hash.finalize_hex())
}

#[derive(Default)]
struct CreatedDirs(Vec<PathBuf>);

impl CreatedDirs {
    fn ensure(&mut self, root: &Path, parent: &Path) -> Result<(), LeaseError> {
        if parent.is_dir() {
            return Ok(());
        }
        let mut path = root.to_owned();
        for part in parent
            .strip_prefix(root)
            .map_err(|_| LeaseError::RollbackConflictsChanged)?
        {
            path.push(part);
            match fs::create_dir(&path) {
                Ok(()) => self.0.push(path.clone()),
                Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&path)?;
                    if !meta.is_dir() || is_link(&meta) {
                        return Err(LeaseError::RollbackConflictsChanged);
                    }
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }
}

fn plain_directory(root: &Path, dir: &Path) -> bool {
    let Ok(parts) = dir.strip_prefix(root) else {
        return false;
    };
    let plain =
        |path: &Path| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_link(&meta));
    let mut cursor = root.to_owned();
    plain(root)
        && parts.iter().all(|part| {
            cursor.push(part);
            plain(&cursor)
        })
}

impl Drop for Plan<'_> {
    fn drop(&mut self) {
        // TempPath normally unlinks by name. An editor can move its parent
        // and leave a link in its place before a failed batch unwinds.
        for target in &mut self.targets {
            if let Some(mut temp) = target.replacement.take() {
                let abs = self.root.join(&target.entry.rel_path);
                if !abs
                    .parent()
                    .is_some_and(|dir| plain_directory(self.root, dir))
                {
                    temp.disable_cleanup(true);
                }
            }
        }
        for path in self.created.0.iter().rev() {
            if plain_directory(self.root, path) {
                let _ = fs::remove_dir(path);
            }
        }
    }
}
