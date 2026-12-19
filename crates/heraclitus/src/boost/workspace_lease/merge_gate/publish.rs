use super::*;
use tree::{Delta, check_root, copy_plain};

type Evidence = (String, String);

/// Publication holds the primary lock. Reuse one buffer and check cancellation
/// between chunks even when one individual file is very large.
struct Transfer<'a> {
    cancel: &'a CancellationToken,
    buffer: Vec<u8>,
}

impl Transfer<'_> {
    fn digest(&mut self, source: &Path, mut output: impl Write) -> Result<String, LeaseError> {
        let mut input = fs::File::open(source)?;
        let mut hash = Sha256Hasher::new();
        loop {
            check_cancel(self.cancel)?;
            let n = match input.read(&mut self.buffer) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            };
            output.write_all(&self.buffer[..n])?;
            hash.update(&self.buffer[..n]);
        }
        Ok(hash.finalize_hex())
    }

    fn hash(&mut self, source: &Path) -> Result<String, LeaseError> {
        self.digest(source, std::io::sink())
    }
}

struct Edit {
    rel: String,
    before: Option<Evidence>,
    after: Option<Evidence>,
    permissions: Option<fs::Permissions>,
    replacement: Option<TempPath>,
}

/// The plan owns a private on-disk mirror, never a Vec of all changed bytes.
pub(super) struct Prepared {
    mirror: Option<TempDir>,
    edits: Vec<Edit>,
    store: Option<ArtifactStore>,
    diff: Option<Evidence>,
}

/// Drop staged files first, then remove only empty directories we created.
/// Existing directories and any concurrent editor's files are left alone.
#[derive(Default)]
struct CreatedDirs(Vec<PathBuf>);

impl CreatedDirs {
    fn create_parents(&mut self, root: &Path, parent: &Path) -> Result<(), LeaseError> {
        let mut path = root.to_owned();
        for part in parent
            .strip_prefix(root)
            .map_err(|_| conflict("invalid target parent"))?
        {
            path.push(part);
            match fs::create_dir(&path) {
                Ok(()) => self.0.push(path.clone()),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => check_root(&path)?,
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }
}

impl Drop for CreatedDirs {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = fs::remove_dir(path);
        }
    }
}

fn archive(
    store: Option<&ArtifactStore>,
    kind: &str,
    path: &Path,
    expected: &str,
) -> Result<Evidence, LeaseError> {
    let Some(store) = store else {
        return Ok((String::new(), expected.into()));
    };
    let artifact = store.put_file(kind, path)?;
    if artifact.sha256 != expected {
        return Err(conflict(format!("inconsistent {kind} artifact")));
    }
    Ok((artifact.artifact_id, artifact.sha256))
}

fn archive_diff(dir: &Path, store: &ArtifactStore) -> Result<Evidence, LeaseError> {
    let diff = dir.join("worktree.diff");
    let out = git(dir)
        .args([
            "-c",
            "core.autocrlf=false",
            "-c",
            "core.quotePath=false",
            "diff",
            "--no-index",
            "--no-prefix",
            "--binary",
            "--full-index",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--",
            "a",
            "b",
        ])
        .stdout(Stdio::from(fs::File::create_new(&diff)?))
        .output()?;
    // git diff --no-index returns 1 precisely when the inputs differ.
    if out.status.code() != Some(1) || fs::metadata(&diff)?.len() == 0 {
        return Err(git_error("archive actual worktree delta", &out));
    }
    let artifact = store.put_file("worktree_diff", &diff)?;
    Ok((artifact.artifact_id, artifact.sha256))
}

impl Prepared {
    /// Retain the worker's proposed delta for a reviewer. An unsuccessful
    /// merge-file can emit markers or a partial binary output. Neither that
    /// output nor unrelated edits in the primary belong in this artifact.
    fn rejected_plan(
        tree: &RegisteredTree,
        changes: &[Delta],
        store: Option<&ArtifactStore>,
        cancel: &CancellationToken,
        reason: String,
    ) -> Result<Self, LeaseError> {
        check_cancel(cancel)?;
        let Some(store) = store else {
            return Err(conflict(reason));
        };
        let mirror = tempfile::Builder::new().prefix("rejected-").tempdir_in(
            tree.baseline_root()
                .parent()
                .ok_or_else(|| conflict("missing scratch root"))?,
        )?;
        for (side, root, before) in [
            ("a", tree.baseline_root(), true),
            ("b", tree.effective_root(), false),
        ] {
            let destination = mirror.path().join(side);
            fs::create_dir(&destination)?;
            for change in changes {
                check_cancel(cancel)?;
                let expected = if before {
                    &change.base
                } else {
                    &change.desired
                };
                if let Some(digest) = expected
                    && copy_plain(root, &destination, &change.rel)? != *digest
                {
                    return Err(conflict(format!(
                        "proposed change shifted at {:?}",
                        change.rel
                    )));
                }
            }
        }
        let (id, _) = archive_diff(mirror.path(), store)?;
        check_cancel(cancel)?;
        Err(LeaseError::MergeConflict(MergeConflictDetails {
            reason,
            diff_artifact_id: Some(id),
        }))
    }

    pub(super) fn prepare(
        root: &Path,
        tree: Option<&RegisteredTree>,
        store: Option<&ArtifactStore>,
        recording: bool,
        cancel: &CancellationToken,
    ) -> Result<Self, LeaseError> {
        let mut plan = Self {
            mirror: None,
            edits: Vec::new(),
            store: store.cloned(),
            diff: None,
        };
        check_cancel(cancel)?;
        let Some(tree) = tree else { return Ok(plan) };
        let changes = tree.changes(root, cancel)?;
        if changes.is_empty() {
            return Ok(plan);
        }
        if recording && store.is_none() {
            return Err(conflict("cannot publish without a receipt artifact store"));
        }
        let mirror = tempfile::Builder::new().prefix("merge-").tempdir_in(
            tree.baseline_root()
                .parent()
                .ok_or_else(|| conflict("missing scratch root"))?,
        )?;
        let left = mirror.path().join("a");
        let right = mirror.path().join("b");
        fs::create_dir(&left)?;
        fs::create_dir(&right)?;
        let reject = |reason| Self::rejected_plan(tree, &changes, store, cancel, reason);
        for change in &changes {
            let rel = change.rel.as_str();
            let base = &change.base;
            let desired = &change.desired;
            check_cancel(cancel)?;
            let current = current_digest(root, rel)?;
            // Concurrent creation of identical bytes belongs to that writer.
            // Do not overwrite it, change its permissions, or claim a receipt.
            if current == *desired {
                continue;
            }
            let mut permissions = None;
            if let Some(expected) = &current {
                let meta = check_plain_path(root, rel)?
                    .ok_or_else(|| conflict(format!("missing primary file {rel:?}")))?;
                if meta.permissions().readonly() {
                    return reject(format!("read-only primary file {rel:?}"));
                }
                permissions = Some(meta.permissions());
                if copy_plain(root, &left, rel)? != *expected {
                    return Err(conflict(format!(
                        "primary file changed while copying {rel:?}"
                    )));
                }
            }
            let before_path = left.join(rel);
            let after_path = right.join(rel);
            let mut result = desired.clone();
            if current == *base {
                if let Some(expected) = desired {
                    if copy_plain(tree.effective_root(), &right, rel)? != *expected {
                        return Err(conflict(format!(
                            "worker file changed while copying {rel:?}"
                        )));
                    }
                    if permissions.is_none() {
                        permissions = Some(fs::metadata(&after_path)?.permissions());
                    }
                }
            } else if let (Some(base_hash), Some(worker_hash), Some(_)) = (base, desired, &current)
            {
                let baseline = tree.baseline_root().join(rel);
                if current_digest(tree.baseline_root(), rel)?.as_ref() != Some(base_hash) {
                    return Err(conflict(format!("invalid baseline for {rel:?}")));
                }
                let worker = mirror.path().join("worker");
                if copy_plain(tree.effective_root(), &worker, rel)? != *worker_hash {
                    return Err(conflict(format!("worker changed during merge {rel:?}")));
                }
                fs::create_dir_all(after_path.parent().expect("mirror file has parent"))?;
                let out = git(mirror.path())
                    .args(["merge-file", "--stdout", "--"])
                    .arg(&before_path)
                    .arg(baseline)
                    .arg(worker.join(rel))
                    .stdout(Stdio::from(fs::File::create_new(&after_path)?))
                    .output()?;
                if !out.status.success() {
                    return reject(format!("overlapping or binary edits in {rel:?}"));
                }
                result = Some(sha256_file_streaming(&after_path)?);
            } else {
                return reject(format!("independent creation or deletion at {rel:?}"));
            }
            if current == result {
                continue;
            }
            let before = current
                .as_ref()
                .map(|hash| archive(store, "work_file_before", &before_path, hash))
                .transpose()?;
            let after = result
                .as_ref()
                .map(|hash| archive(store, "work_file_after", &after_path, hash))
                .transpose()?;
            plan.edits.push(Edit {
                rel: rel.to_owned(),
                before,
                after,
                permissions,
                replacement: None,
            });
        }
        check_cancel(cancel)?;
        if !plan.edits.is_empty() {
            // Publish additions before deletions so a failed rename destination
            // never removes a source that has no replacement yet.
            plan.edits
                .sort_by_key(|edit| (edit.after.is_none(), edit.before.is_some()));
            plan.diff = store
                .map(|store| archive_diff(mirror.path(), store))
                .transpose()?;
            plan.mirror = Some(mirror);
        }
        Ok(plan)
    }

    pub(super) fn publish(
        self,
        root: &Path,
        mut ledger: Option<&mut WorkFileChangeLedger>,
        cancel: &CancellationToken,
    ) -> Result<MergeOutcome, LeaseError> {
        check_cancel(cancel)?;
        check_root(root)?;
        let mut transfer = Transfer {
            cancel,
            buffer: vec![0_u8; 64 * 1024],
        };
        // Preparation can finish long before lock admission. Never publish
        // against a receipt removed or corrupted while waiting for the lock.
        // After-images are verified while streaming them into staging below.
        if let Some(store) = &self.store {
            let evidence = self
                .edits
                .iter()
                .filter_map(|edit| edit.before.as_ref())
                .chain(self.diff.iter());
            let mut verified = BTreeSet::new();
            for (id, expected) in evidence {
                check_cancel(cancel)?;
                if verified.insert(expected) && transfer.hash(&store.blob_path(id)?)? != *expected {
                    return Err(conflict(format!("invalid merge artifact {id}")));
                }
            }
        }
        let verify_primary = |edit: &Edit, transfer: &mut Transfer<'_>| {
            edit.check_before(root, transfer).map_err(|mut err| {
                if let LeaseError::MergeConflict(details) = &mut err {
                    details.diff_artifact_id = self.diff.as_ref().map(|(id, _)| id.clone());
                }
                err
            })
        };
        let mut created = CreatedDirs::default();
        let mut edits = self.edits;
        if let Some(mirror) = &self.mirror {
            let right = mirror.path().join("b");
            for edit in &mut edits {
                check_cancel(cancel)?;
                if let Some((id, expected)) = &edit.after {
                    check_plain_path(root, &edit.rel)?;
                    let parent = root.join(&edit.rel);
                    let parent = parent
                        .parent()
                        .ok_or_else(|| conflict("missing target parent"))?;
                    if !parent.is_dir() {
                        created.create_parents(root, parent)?;
                    }
                    check_plain_path(root, &edit.rel)?;
                    let mut temp = tempfile::Builder::new()
                        .prefix(".openo1-merge-")
                        .tempfile_in(parent)?;
                    let source = match &self.store {
                        Some(store) => store.blob_path(id)?,
                        None => right.join(&edit.rel),
                    };
                    if transfer.digest(&source, &mut temp)? != *expected {
                        return Err(conflict(format!("invalid staged image for {:?}", edit.rel)));
                    }
                    if let Some(mode) = &edit.permissions {
                        temp.as_file().set_permissions(mode.clone())?;
                    }
                    temp.as_file().sync_all()?;
                    edit.replacement = Some(temp.into_temp_path());
                }
            }
            for edit in &edits {
                check_cancel(cancel)?;
                verify_primary(edit, &mut transfer)?;
            }
        }
        let mut applied = Vec::new();
        let result = (|| -> Result<String, LeaseError> {
            for edit in edits {
                check_cancel(cancel)?;
                edit.check_replacement(&mut transfer)?;
                verify_primary(&edit, &mut transfer)?;
                check_cancel(cancel)?;
                let target = root.join(&edit.rel);
                match edit.replacement {
                    Some(path) if edit.before.is_none() => {
                        path.persist_noclobber(&target).map_err(|err| err.error)?;
                    }
                    Some(path) => path.persist(&target).map_err(|err| err.error)?,
                    None => fs::remove_file(&target)?,
                }
                // Never attribute a later editor save to this Work. The bytes
                // proven above, not a post-write scan, define the receipt.
                if let Some(book) = ledger.as_deref_mut() {
                    book.record_change_pairs(&edit.rel, edit.before, edit.after.clone());
                }
                applied.push(edit.rel.clone());
                let actual = check_plain_path(root, &edit.rel)?
                    .map(|_| transfer.hash(&target))
                    .transpose()?;
                if actual != edit.after.map(|(_, sha)| sha) {
                    return Err(conflict(format!(
                        "external edit after publishing {:?}",
                        edit.rel
                    )));
                }
            }
            check_cancel(cancel)?;
            let fingerprint = WorkspaceCleanlinessSnapshot::capture_verified(root)?.fingerprint;
            check_cancel(cancel)?;
            Ok(fingerprint)
        })();
        match result {
            Ok(new_workspace_fingerprint) => Ok(MergeOutcome {
                merged_files: applied,
                diff_artifact_id: self.diff.map(|(id, _)| id),
                new_workspace_fingerprint,
            }),
            Err(err) if applied.is_empty() => Err(err),
            Err(err) => Err(LeaseError::MergePartial {
                applied,
                reason: err.to_string(),
            }),
        }
    }
}

impl Edit {
    fn check_replacement(&self, transfer: &mut Transfer<'_>) -> Result<(), LeaseError> {
        match (&self.replacement, &self.after) {
            (None, None) => Ok(()),
            (Some(path), Some((_, expected)))
                if fs::symlink_metadata(path)?.is_file() && transfer.hash(path)? == *expected =>
            {
                Ok(())
            }
            _ => Err(conflict(format!(
                "invalid staged replacement for {:?}",
                self.rel
            ))),
        }
    }

    fn check_before(&self, root: &Path, transfer: &mut Transfer<'_>) -> Result<(), LeaseError> {
        check_root(root)?;
        let meta = check_plain_path(root, &self.rel)?;
        let current = meta
            .as_ref()
            .map(|_| transfer.hash(&root.join(&self.rel)))
            .transpose()?;
        if current.as_ref() != self.before.as_ref().map(|(_, sha)| sha)
            || self.before.is_some() && meta.map(|m| m.permissions()) != self.permissions
        {
            return Err(conflict(format!(
                "primary file changed before publishing {:?}",
                self.rel
            )));
        }
        Ok(())
    }
}
