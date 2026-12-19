//! Exercise the public MergeGate API using throwaway repositories only.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use openo1_heraclitus::{
    ArtifactStore, FileChangeKind, LeaseError, LeaseRequest, WorkFileChangeLedger,
    WorkspaceIsolationMode, WorkspaceLease, WorkspaceLeaseManager,
};
use openo1_tools::{
    ConcurrencyDomain, ResourcePriority, WorkspaceCleanlinessSnapshot, WorkspaceLockManager,
    sha256_hex,
};
use tempfile::{TempDir, tempdir};
use tokio_util::sync::CancellationToken;

fn git(dir: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .args(["-c", "core.hooksPath=", "-c", "core.fsmonitor=false"])
        .args([
            "-c",
            "user.name=OpenO1 Tests",
            "-c",
            "user.email=test@example.com",
        ])
        .args(["-c", "commit.gpgSign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

struct Project {
    mgr: WorkspaceLeaseManager,
    store: ArtifactStore,
    repo: TempDir,
    _scratch: TempDir,
}

impl Project {
    fn new(subdir: &str) -> Self {
        let repo = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let root = repo.path().join(subdir);
        fs::create_dir_all(&root).unwrap();
        git(repo.path(), &["init"]);
        git(repo.path(), &["config", "core.autocrlf", "false"]);
        fs::write(root.join("a.txt"), b"a\nb\nc\nd\ne\nf\ng\nh\n").unwrap();
        fs::write(root.join("b.txt"), b"old\n").unwrap();
        fs::write(repo.path().join("sibling.txt"), b"unchanged\n").unwrap();
        fs::write(repo.path().join(".gitignore"), b"*.ignored\n").unwrap();
        git(repo.path(), &["add", "."]);
        git(repo.path(), &["commit", "-m", "baseline"]);
        Self {
            mgr: WorkspaceLeaseManager::new(
                root,
                scratch.path().to_owned(),
                Arc::new(WorkspaceLockManager::new()),
            ),
            store: ArtifactStore::new(scratch.path().join("artifacts")).unwrap(),
            repo,
            _scratch: scratch,
        }
    }

    fn root(&self) -> &Path {
        self.mgr.workspace_root()
    }

    fn leases(&self, paths: &[&str]) -> Vec<WorkspaceLease> {
        let requests = ["one", "two"].map(|id| LeaseRequest {
            worker_id: id.into(),
            route_id: format!("route-{id}"),
            writable_paths: paths.iter().map(PathBuf::from).collect(),
            read_only: false,
        });
        let leases = self.mgr.acquire_batch_leases(&requests).unwrap();
        assert_eq!(leases.len(), 2);
        assert!(
            leases
                .iter()
                .all(|l| matches!(l.isolation_mode, WorkspaceIsolationMode::GitWorktree { .. }))
        );
        leases
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn committed_rename_binary_empty_and_dirty_files_round_trip_in_bound_subtree() {
    let p = Project::new("apps/子项目");
    let root = p.root();
    fs::write(root.join("a.txt"), b"staged\n").unwrap();
    git(root, &["add", "a.txt"]);
    fs::write(root.join("a.txt"), b"dirty\r\n").unwrap();
    fs::write(root.join(" draft.txt"), b"draft\r\n").unwrap();
    fs::remove_file(root.join("b.txt")).unwrap();
    fs::write(root.join("user.ignored"), b"private").unwrap();
    let index = git(root, &["ls-files", "--stage", "-z"]);
    let head = git(root, &["rev-parse", "HEAD"]);
    let leases = p.leases(&[]);
    let wt = &leases[0].effective_workdir;
    assert_eq!(fs::read(wt.join("a.txt")).unwrap(), b"dirty\r\n");
    assert_eq!(fs::read(wt.join(" draft.txt")).unwrap(), b"draft\r\n");
    assert!(!wt.join("b.txt").exists());
    assert!(!wt.join("user.ignored").exists());
    let status = git(wt, &["status", "--porcelain"]);
    assert!(!String::from_utf8_lossy(&status).contains("sibling.txt"));
    fs::write(wt.join("worker.ignored"), b"private worker temp").unwrap();
    fs::create_dir(wt.join("新目录")).unwrap();
    let destination = "新目录/ 新名称.txt";
    fs::rename(wt.join("a.txt"), wt.join(destination)).unwrap();
    fs::write(wt.join("空白.txt"), []).unwrap();
    let binary = [0_u8, 0xff, 3, 10, 0, 1];
    fs::write(wt.join("二进制.bin"), binary).unwrap();
    fs::write(wt.join(" draft.txt"), b"edited\r\n").unwrap();
    #[cfg(unix)]
    fs::write(wt.join("line\nbreak.txt"), b"literal").unwrap();
    git(wt, &["add", "--all"]);
    git(wt, &["commit", "-m", "worker committed before returning"]);
    let mut ledger = WorkFileChangeLedger::new("work");
    let outcome = p
        .mgr
        .merge_worktree_via_gate_locked(&leases[0], Some(&p.store), Some(&mut ledger))
        .await
        .unwrap();
    assert_eq!(outcome.merged_files.len(), 5 + usize::from(cfg!(unix)));
    assert_eq!(
        outcome.new_workspace_fingerprint,
        WorkspaceCleanlinessSnapshot::capture_verified(root)
            .unwrap()
            .fingerprint
    );
    assert_eq!(ledger.len(), outcome.merged_files.len());
    assert!(ledger.entries.values().all(|e| e.rollback_eligible));
    assert_eq!(ledger.entries["a.txt"].kind, FileChangeKind::Deleted);
    assert_eq!(ledger.entries[destination].kind, FileChangeKind::Created);
    assert_eq!(ledger.entries[" draft.txt"].kind, FileChangeKind::Modified);
    assert_eq!(
        ledger.entries["空白.txt"].after_sha256,
        Some(sha256_hex(b""))
    );
    assert_eq!(
        ledger.entries["二进制.bin"].after_sha256,
        Some(sha256_hex(&binary))
    );
    assert!(!ledger.entries.contains_key("b.txt"));
    assert_eq!(fs::read(root.join(destination)).unwrap(), b"dirty\r\n");
    assert_eq!(fs::read(root.join("二进制.bin")).unwrap(), binary);
    assert_eq!(fs::read(root.join(" draft.txt")).unwrap(), b"edited\r\n");
    assert!(!root.join("a.txt").exists());
    assert!(!root.join("worker.ignored").exists());
    assert_eq!(git(root, &["ls-files", "--stage", "-z"]), index);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        fs::read(p.repo.path().join("sibling.txt")).unwrap(),
        b"unchanged\n"
    );
    let diff = p
        .store
        .read_text(outcome.diff_artifact_id.as_deref().unwrap())
        .unwrap();
    assert!(diff.contains("GIT binary patch"));
    assert!(diff.contains("新目录/ 新名称.txt"));
    assert!(!diff.contains("sibling.txt"));
    p.mgr
        .rollback_work_cas(&ledger, &p.store, None, false)
        .unwrap();
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"dirty\r\n");
    assert_eq!(fs::read(root.join(" draft.txt")).unwrap(), b"draft\r\n");
    assert_eq!(fs::read(root.join("user.ignored")).unwrap(), b"private");
    for name in ["b.txt", destination, "空白.txt", "二进制.bin"] {
        assert!(!root.join(name).exists());
    }
    #[cfg(unix)]
    assert!(!root.join("line\nbreak.txt").exists());
}

#[test]
fn three_way_receipts_preserve_external_changes_and_refuse_later_edits() {
    let p = Project::new("");
    let leases = p.leases(&["a.txt"]);
    let root = p.root();
    let current = b"user\nb\nc\nd\ne\nf\ng\nh\n";
    let merged = b"user\nb\nc\nd\ne\nf\ng\nworker\n";
    fs::write(root.join("a.txt"), current).unwrap();
    fs::write(
        leases[0].effective_workdir.join("a.txt"),
        b"a\nb\nc\nd\ne\nf\ng\nworker\n",
    )
    .unwrap();
    fs::write(
        leases[1].effective_workdir.join("a.txt"),
        b"a\nb\nc\nd\ne\nf\ng\nother\n",
    )
    .unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let outcome = p
        .mgr
        .merge_worktree_via_gate_with_ledger(&leases[0], Some(&p.store), Some(&mut ledger))
        .unwrap();
    assert_eq!(outcome.merged_files, ["a.txt"]);
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), merged);
    let entry = &ledger.entries["a.txt"];
    assert_eq!(entry.before_sha256, Some(sha256_hex(current)));
    assert_eq!(entry.after_sha256, Some(sha256_hex(merged)));
    let saved = ledger.clone();
    let conflict = p
        .mgr
        .merge_worktree_via_gate_with_ledger(&leases[1], Some(&p.store), Some(&mut ledger))
        .unwrap_err();
    assert!(matches!(conflict, LeaseError::MergeConflict(_)));
    let proposed = p
        .store
        .read_text(conflict.diff_artifact_id().unwrap())
        .unwrap();
    assert!(proposed.contains("+other"));
    assert!(!proposed.contains("worker"));
    assert!(!proposed.contains("<<<<<<<"));
    assert_eq!(ledger, saved);
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), merged);
    fs::write(root.join("a.txt"), b"later edit").unwrap();
    assert!(matches!(
        p.mgr.rollback_work_cas(&ledger, &p.store, None, false),
        Err(LeaseError::RollbackConflict { .. })
    ));
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"later edit");
    fs::write(root.join("a.txt"), merged).unwrap();
    p.mgr
        .rollback_work_cas(&ledger, &p.store, None, false)
        .unwrap();
    assert_eq!(fs::read(root.join("a.txt")).unwrap(), current);
}

#[test]
fn out_of_scope_or_forged_and_released_leases_never_publish() {
    let p = Project::new("");
    let leases = p.leases(&["a.txt"]);
    let first = &leases[0];
    let original = fs::read(p.root().join("a.txt")).unwrap();
    fs::write(first.effective_workdir.join("a.txt"), b"worker").unwrap();
    fs::write(first.effective_workdir.join("a.txt.more"), b"outside").unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let mut reject = |lease: &WorkspaceLease| {
        assert!(matches!(
            p.mgr
                .merge_worktree_via_gate_with_ledger(lease, Some(&p.store), Some(&mut ledger)),
            Err(LeaseError::MergeConflict(_))
        ));
        assert!(ledger.is_empty());
        assert_eq!(fs::read(p.root().join("a.txt")).unwrap(), original);
        assert!(!p.root().join("a.txt.more").exists());
    };
    reject(first);
    fs::remove_file(first.effective_workdir.join("a.txt.more")).unwrap();
    let mut fake = first.clone();
    fake.route_id = leases[1].route_id.clone();
    reject(&fake);
    fake = first.clone();
    fake.effective_workdir = leases[1].effective_workdir.clone();
    reject(&fake);
    p.mgr.release_lease(&fake);
    assert!(first.effective_workdir.is_dir());
    let metadata = first.effective_workdir.join(".git");
    let link = fs::read(&metadata).unwrap();
    fs::write(
        &metadata,
        fs::read(leases[1].effective_workdir.join(".git")).unwrap(),
    )
    .unwrap();
    reject(first);
    fs::write(&metadata, link).unwrap();
    p.mgr.release_lease(first);
    reject(first);
    assert!(!first.effective_workdir.exists());
    assert!(leases[1].effective_workdir.is_dir());
}

#[test]
fn identical_external_writes_and_deletions_are_never_claimed() {
    let p = Project::new("");
    let leases = p.leases(&[]);
    for root in [p.root(), leases[0].effective_workdir.as_path()] {
        fs::write(root.join("a.txt"), b"same\n").unwrap();
        fs::write(root.join("new.txt"), []).unwrap();
        fs::remove_file(root.join("b.txt")).unwrap();
    }
    let mut ledger = WorkFileChangeLedger::new("work");
    let outcome = p
        .mgr
        .merge_worktree_via_gate_with_ledger(&leases[0], Some(&p.store), Some(&mut ledger))
        .unwrap();
    assert!(outcome.merged_files.is_empty());
    assert!(outcome.diff_artifact_id.is_none());
    assert!(ledger.is_empty());
    assert_eq!(fs::read_dir(p.store.root_dir()).unwrap().count(), 0);
}

#[test]
fn failed_batch_releases_only_its_own_private_checkouts() {
    let p = Project::new("");
    let active = p.leases(&["a.txt"]);
    let before = git(p.root(), &["worktree", "list", "--porcelain"]);
    let first = LeaseRequest {
        worker_id: "valid".into(),
        route_id: "route".into(),
        read_only: false,
        writable_paths: vec![],
    };
    let second = LeaseRequest {
        worker_id: "invalid".into(),
        writable_paths: vec![PathBuf::from("../outside")],
        ..first.clone()
    };
    assert!(p.mgr.acquire_batch_leases(&[first, second]).is_err());
    assert_eq!(git(p.root(), &["worktree", "list", "--porcelain"]), before);
    assert!(active.iter().all(|lease| lease.effective_workdir.is_dir()));
}

#[cfg(windows)]
#[test]
fn case_only_renames_are_not_reported_as_an_empty_success() {
    let p = Project::new("");
    let leases = p.leases(&[]);
    let wt = &leases[0].effective_workdir;
    fs::rename(wt.join("a.txt"), wt.join("A.txt")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    assert!(matches!(
        p.mgr
            .merge_worktree_via_gate_with_ledger(&leases[0], Some(&p.store), Some(&mut ledger)),
        Err(LeaseError::MergeConflict(_))
    ));
    assert!(ledger.is_empty());
    assert_eq!(
        fs::read(p.root().join("a.txt")).unwrap(),
        b"a\nb\nc\nd\ne\nf\ng\nh\n"
    );
}

#[test]
fn missing_or_corrupted_receipts_and_readonly_destinations_fail_before_any_write() {
    let p = Project::new("");
    let leases = p.leases(&[]);
    let first = &leases[0];
    fs::write(first.effective_workdir.join("a.txt"), b"new").unwrap();
    fs::write(first.effective_workdir.join("b.txt"), b"new B").unwrap();
    fs::write(first.effective_workdir.join("added"), b"added").unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let mut reject = |store: Option<&ArtifactStore>| {
        assert!(
            p.mgr
                .merge_worktree_via_gate_with_ledger(first, store, Some(&mut ledger))
                .is_err()
        );
        assert!(ledger.is_empty());
        assert_eq!(
            fs::read(p.root().join("a.txt")).unwrap(),
            b"a\nb\nc\nd\ne\nf\ng\nh\n"
        );
        assert_eq!(fs::read(p.root().join("b.txt")).unwrap(), b"old\n");
        assert!(!p.root().join("added").exists());
    };
    reject(None);
    let target = p.root().join("b.txt");
    let previous = fs::metadata(&target).unwrap().permissions();
    let mut readonly = previous.clone();
    readonly.set_readonly(true);
    fs::set_permissions(&target, readonly).unwrap();
    reject(Some(&p.store));
    fs::set_permissions(&target, previous).unwrap();
    let corrupted = p.store.put_bytes("work_file_after", b"new B").unwrap();
    fs::write(&corrupted.path, b"xxxxx").unwrap();
    reject(Some(&p.store));
}

/// Let planning finish while the primary lock is held. Waiting for the third
/// immutable object (before, after, diff) avoids relying on Git process timing.
async fn wait_for_preparation(store: &ArtifactStore) {
    loop {
        let archived = fs::read_dir(store.root_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.path().extension().is_some_and(|ext| ext == "blob"))
            .count();
        if archived >= 3 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn cancellation_while_primary_is_busy_never_defers_a_write() {
    let p = Project::new("");
    let leases = p.leases(&["b.txt"]);
    fs::write(leases[0].effective_workdir.join("b.txt"), b"worker").unwrap();
    let cancel = CancellationToken::new();
    let mut ledger = WorkFileChangeLedger::new("work");
    let guard = p
        .mgr
        .coordinator()
        .acquire(
            ConcurrencyDomain::WorkspaceGlobal {
                workdir: p.root().to_owned(),
            },
            ResourcePriority::Background,
        )
        .await;
    let merge = p.mgr.merge_worktree_via_gate_cancellable(
        &leases[0],
        Some(&p.store),
        Some(&mut ledger),
        &cancel,
    );
    let cancel_pending = async {
        wait_for_preparation(&p.store).await;
        cancel.cancel();
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(merge, cancel_pending)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(LeaseError::MergeCancelled)));
    drop(guard);
    assert!(ledger.is_empty());
    assert_eq!(fs::read(p.root().join("b.txt")).unwrap(), b"old\n");
    assert!(matches!(
        p.mgr
            .merge_worktree_via_gate_cancellable(
                &leases[0],
                Some(&p.store),
                Some(&mut ledger),
                &cancel
            )
            .await,
        Err(LeaseError::MergeCancelled)
    ));
}

#[tokio::test]
async fn primary_edit_during_admission_invalidates_the_entire_plan() {
    let p = Project::new("");
    let leases = p.leases(&[]);
    let wt = &leases[0].effective_workdir;
    fs::create_dir_all(wt.join("a/nested")).unwrap();
    fs::write(wt.join("a/nested/new.txt"), b"worker new").unwrap();
    fs::write(wt.join("b.txt"), b"worker").unwrap();
    let guard = p
        .mgr
        .coordinator()
        .acquire(
            ConcurrencyDomain::WorkspaceGlobal {
                workdir: p.root().to_owned(),
            },
            ResourcePriority::Background,
        )
        .await;
    let mut ledger = WorkFileChangeLedger::new("work");
    let merge = p
        .mgr
        .merge_worktree_via_gate_locked(&leases[0], Some(&p.store), Some(&mut ledger));
    let external = async {
        wait_for_preparation(&p.store).await;
        fs::write(p.root().join("b.txt"), b"user").unwrap();
        drop(guard);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(merge, external)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(LeaseError::MergeConflict(_))));
    assert!(result.unwrap_err().diff_artifact_id().is_some());
    assert!(ledger.is_empty());
    assert_eq!(fs::read(p.root().join("b.txt")).unwrap(), b"user");
    assert!(!p.root().join("a").exists());
}

#[tokio::test]
async fn missing_before_blob_after_planning_blocks_publication() {
    let p = Project::new("");
    let leases = p.leases(&["b.txt"]);
    fs::write(leases[0].effective_workdir.join("b.txt"), b"worker").unwrap();
    let before = p.store.put_bytes("before", b"old\n").unwrap();
    let guard = p
        .mgr
        .coordinator()
        .acquire(
            ConcurrencyDomain::WorkspaceGlobal {
                workdir: p.root().to_owned(),
            },
            ResourcePriority::Background,
        )
        .await;
    let mut ledger = WorkFileChangeLedger::new("work");
    let merge = p
        .mgr
        .merge_worktree_via_gate_locked(&leases[0], Some(&p.store), Some(&mut ledger));
    let external = async {
        wait_for_preparation(&p.store).await;
        fs::remove_file(before.path).unwrap();
        drop(guard);
    };
    let (result, ()) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(merge, external)
    })
    .await
    .unwrap();
    assert!(matches!(result, Err(LeaseError::ArtifactStore(_))));
    assert!(ledger.is_empty());
    assert_eq!(fs::read(p.root().join("b.txt")).unwrap(), b"old\n");
}

#[cfg(windows)]
#[test]
fn sharing_violation_on_second_file_retains_only_first_receipt() {
    use std::os::windows::fs::OpenOptionsExt;

    let p = Project::new("");
    let leases = p.leases(&[]);
    let wt = &leases[0].effective_workdir;
    fs::write(wt.join("a.txt"), b"worker A").unwrap();
    fs::write(wt.join("b.txt"), b"worker B").unwrap();
    let before = fs::read(p.root().join("a.txt")).unwrap();
    // Permit reads and writes but deny FILE_SHARE_DELETE so staging succeeds
    // and the second atomic rename fails.
    let handle = fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(p.root().join("b.txt"))
        .unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let result =
        p.mgr
            .merge_worktree_via_gate_with_ledger(&leases[0], Some(&p.store), Some(&mut ledger));
    drop(handle);
    assert!(
        matches!(result, Err(LeaseError::MergePartial { applied, .. }) if applied == ["a.txt"])
    );
    assert_eq!(ledger.touched_paths(), ["a.txt"]);
    assert_eq!(fs::read(p.root().join("a.txt")).unwrap(), b"worker A");
    assert_eq!(fs::read(p.root().join("b.txt")).unwrap(), b"old\n");
    p.mgr
        .rollback_work_cas(&ledger, &p.store, None, false)
        .unwrap();
    assert_eq!(fs::read(p.root().join("a.txt")).unwrap(), before);
}

#[cfg(unix)]
#[test]
fn redirected_worker_or_primary_paths_are_rejected_before_publication() {
    use std::os::unix::fs::symlink;

    let p = Project::new("");
    let outside = tempdir().unwrap();
    fs::write(outside.path().join("file"), b"outside").unwrap();
    let leases = p.leases(&[]);
    let wt = &leases[0].effective_workdir;
    fs::write(wt.join("a.txt"), b"worker A").unwrap();
    symlink(outside.path().join("file"), wt.join("alias")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let mut reject = || {
        assert!(
            p.mgr
                .merge_worktree_via_gate_with_ledger(&leases[0], Some(&p.store), Some(&mut ledger))
                .is_err()
        );
        assert!(ledger.is_empty());
        assert_eq!(fs::read(outside.path().join("file")).unwrap(), b"outside");
        assert_eq!(
            fs::read(p.root().join("a.txt")).unwrap(),
            b"a\nb\nc\nd\ne\nf\ng\nh\n"
        );
    };
    reject();
    fs::remove_file(wt.join("alias")).unwrap();
    fs::create_dir(wt.join("nested")).unwrap();
    fs::write(wt.join("nested/file"), b"worker").unwrap();
    symlink(outside.path(), p.root().join("nested")).unwrap();
    reject();
}
