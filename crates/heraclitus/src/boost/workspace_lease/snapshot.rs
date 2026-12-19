//! Scan-only changes never prove ownership. Keep the state lock out of the
//! workspace walk, Git reads and artifact publication, even on large deltas.
use super::*;
use std::cmp::Ordering;

mod head;
#[cfg(test)]
mod tests;

const BATCH_SIZE: usize = 64;

struct Change<T> {
    path: T,
    before: Option<T>,
    after: Option<T>,
}

/// Both maps are sorted. Walk unchanged prefixes once, without allocating
/// path strings or looking each one up again in the opposite map.
fn changes<'a>(
    before: &'a BTreeMap<String, String>,
    after: &'a BTreeMap<String, String>,
) -> impl Iterator<Item = Change<&'a str>> {
    let mut left = before.iter().peekable();
    let mut right = after.iter().peekable();
    std::iter::from_fn(move || {
        loop {
            let order = match (left.peek(), right.peek()) {
                (Some((a, _)), Some((b, _))) => a.cmp(b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => return None,
            };
            let (path, before, after) = match order {
                Ordering::Less => {
                    let (path, hash) = left.next()?;
                    (path, Some(hash), None)
                }
                Ordering::Greater => {
                    let (path, hash) = right.next()?;
                    (path, None, Some(hash))
                }
                Ordering::Equal => {
                    let (path, a) = left.next()?;
                    let (_, b) = right.next()?;
                    if a == b {
                        continue;
                    }
                    (path, Some(a), Some(b))
                }
            };
            return Some(Change {
                path: path.as_str(),
                before: before.map(String::as_str),
                after: after.map(String::as_str),
            });
        }
    })
}

struct Pending<T> {
    change: Change<T>,
    prior: Option<FileChangeEntry>,
    before_art: Option<String>,
    after_art: Option<String>,
}

impl<'a> Pending<&'a str> {
    fn new(change: Change<&'a str>) -> Self {
        Self {
            change,
            prior: None,
            before_art: None,
            after_art: None,
        }
    }

    fn needed(&mut self, ledger: &WorkFileChangeLedger) -> bool {
        if let Some(entry) = ledger.entries.get(self.change.path) {
            if entry.rollback_eligible || entry.after_sha256.as_deref() == self.change.after {
                return false;
            }
            self.prior = Some(entry.clone());
        }
        true
    }

    fn archive(
        &mut self,
        root: &Path,
        before_artifacts: &BTreeMap<String, (String, String)>,
        artifacts: &ArtifactStore,
        head: &mut head::Head,
    ) -> Result<(), LeaseError> {
        let Change {
            path,
            before,
            after,
        } = self.change;
        if self.prior.is_none()
            && let Some(sha) = before
        {
            self.before_art = before_artifacts
                .get(path)
                .filter(|(_, digest)| digest == sha)
                .map(|(id, _)| id.clone())
                .or_else(|| head.archive(root, path, sha, artifacts));
        }
        if let Some(sha) = after
            && check_plain_path(root, path)?.is_some()
            && let Ok(file) = fs::File::open(root.join(path))
        {
            match artifacts.put_reader("work_file_after", file, Some(sha)) {
                Ok(artifact) => self.after_art = Some(artifact.artifact_id),
                // Changed after measurement: retain only the snapshot digest.
                Err(StoreError::IntegrityMismatch { .. }) => {}
                Err(err) => return Err(err.into()),
            }
        }
        Ok(())
    }

    fn into_owned(self) -> Pending<String> {
        Pending {
            change: Change {
                path: self.change.path.to_owned(),
                before: self.change.before.map(str::to_owned),
                after: self.change.after.map(str::to_owned),
            },
            prior: self.prior,
            before_art: self.before_art,
            after_art: self.after_art,
        }
    }
}

impl<T: AsRef<str> + Into<String>> Pending<T> {
    fn apply(self, ledger: &mut WorkFileChangeLedger) {
        let path = self.change.path.as_ref();
        // Also protect interrupted write chains and net-zero removals. A
        // check of rollback_eligible alone would miss both races.
        if ledger.entries.get(path) != self.prior.as_ref() {
            return;
        }
        let (before_art, before_sha) = match self.prior {
            Some(entry) => (entry.before_artifact_id, entry.before_sha256),
            None => (self.before_art, self.change.before.map(Into::into)),
        };
        ledger.set_net_change(
            path,
            before_art,
            before_sha,
            self.after_art,
            self.change.after.map(Into::into),
            false,
        );
    }
}

/// Only scan-derived deltas wait for the workflow's last fallible operation.
/// Real patch and merge receipts go straight to the authoritative ledger.
pub(in crate::boost) struct PreparedSnapshot(Vec<Pending<String>>);

impl PreparedSnapshot {
    pub(in crate::boost) fn commit(self, ledger: &mut WorkFileChangeLedger) {
        for pending in self.0 {
            pending.apply(ledger);
        }
    }
}

impl WorkFileChangeLedger {
    /// Keep the changed paths only, so neither snapshot is pinned across
    /// asynchronous worktree publication. Dropping the proposal is a no-op.
    pub(in crate::boost) fn prepare_snapshot_files(
        &self,
        root: &Path,
        before: &BTreeMap<String, String>,
        current: &BTreeMap<String, String>,
        artifacts: &ArtifactStore,
    ) -> Result<PreparedSnapshot, LeaseError> {
        let mut head = head::Head::default();
        let before_artifacts = BTreeMap::new();
        let mut updates = Vec::new();
        for change in changes(before, current) {
            let mut pending = Pending::new(change);
            if pending.needed(self) {
                pending.archive(root, &before_artifacts, artifacts, &mut head)?;
                updates.push(pending.into_owned());
            }
        }
        Ok(PreparedSnapshot(updates))
    }

    /// with_ledger runs each visitor once, synchronously, under the caller's
    /// lock (or direct exclusive borrow). on_path runs outside that lock.
    pub(in crate::boost) fn reconcile_snapshot_files(
        root: &Path,
        before: &BTreeMap<String, String>,
        current: &BTreeMap<String, String>,
        before_artifacts: &BTreeMap<String, (String, String)>,
        artifacts: &ArtifactStore,
        mut with_ledger: impl FnMut(&mut dyn FnMut(&mut Self)) -> Result<(), LeaseError>,
        mut on_path: impl FnMut(&str, bool),
    ) -> Result<(), LeaseError> {
        let mut head = head::Head::default();
        let mut delta = changes(before, current);
        let mut batch = Vec::new();
        loop {
            for change in delta.by_ref().take(BATCH_SIZE) {
                on_path(change.path, change.after.is_none());
                batch.push(Pending::new(change));
            }
            if batch.is_empty() {
                return Ok(());
            }
            with_ledger(&mut |ledger| {
                batch.retain_mut(|pending| pending.needed(ledger));
            })?;
            if batch.is_empty() {
                continue;
            }
            for pending in &mut batch {
                pending.archive(root, before_artifacts, artifacts, &mut head)?;
            }
            with_ledger(&mut |ledger| {
                for pending in batch.drain(..) {
                    pending.apply(ledger);
                }
            })?;
        }
    }
}

#[cfg(test)]
mod workflow_tests {
    use super::*;

    fn pair(bytes: &[u8]) -> (String, String) {
        let digest = sha256_hex(bytes);
        (format!("art_{}", &digest[..16]), digest)
    }

    #[test]
    fn late_scan_error_and_abandoned_publication_leave_only_actual_writes() {
        let root = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(root.path().join("store")).unwrap();
        let mut ledger = WorkFileChangeLedger::new("test");
        ledger.record_change_pairs("previous", None, Some(pair(b"prior group")));
        let before = BTreeMap::new();
        let mut current: BTreeMap<_, _> = (0..=BATCH_SIZE)
            .map(|i| (format!("path-{i:03}"), sha256_hex(b"external")))
            .collect();
        fs::create_dir(root.path().join("z-directory")).unwrap();
        current.insert("z-directory".to_string(), sha256_hex(b"no longer a file"));
        assert!(
            ledger
                .prepare_snapshot_files(root.path(), &before, &current, &store)
                .is_err()
        );
        assert_eq!(ledger.len(), 1);
        current.remove("z-directory");
        let pending = ledger
            .prepare_snapshot_files(root.path(), &before, &current, &store)
            .unwrap();
        assert_eq!(pending.0.len(), BATCH_SIZE + 1);
        ledger.record_change_pairs("published", None, Some(pair(b"merged")));
        drop(pending);
        assert_eq!(ledger.len(), 2);
        assert!(ledger.entries["previous"].rollback_eligible);
        assert!(ledger.entries["published"].rollback_eligible);
    }

    #[test]
    fn workflow_snapshot_commit_preserves_new_receipts_and_net_zero_changes() {
        let root = tempfile::tempdir().unwrap();
        let store = ArtifactStore::new(root.path().join("store")).unwrap();
        let mut ledger = WorkFileChangeLedger::new("test");
        let mut current = BTreeMap::new();
        for path in ["new", "removed", "scan"] {
            fs::write(root.path().join(path), b"observed").unwrap();
            current.insert(path.to_string(), sha256_hex(b"observed"));
        }
        ledger.record_change_pairs("removed", None, Some(pair(b"prior")));
        ledger.entries.get_mut("removed").unwrap().rollback_eligible = false;
        let pending = ledger
            .prepare_snapshot_files(root.path(), &BTreeMap::new(), &current, &store)
            .unwrap();
        drop(current);
        ledger.record_change_pairs("removed", Some(pair(b"prior")), None);
        ledger.record_change_pairs("new", None, Some(pair(b"actual")));
        pending.commit(&mut ledger);
        assert_eq!(ledger.len(), 2);
        assert!(!ledger.entries.contains_key("removed"));
        assert_eq!(
            ledger.entries["new"].after_sha256,
            Some(sha256_hex(b"actual"))
        );
        assert!(ledger.entries["new"].rollback_eligible);
        assert_eq!(
            ledger.entries["scan"].after_sha256,
            Some(sha256_hex(b"observed"))
        );
        assert!(!ledger.entries["scan"].rollback_eligible);
    }
}
