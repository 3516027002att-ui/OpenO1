use std::fs;

use openo1_heraclitus::ArtifactStore;
use openo1_heraclitus::CheckpointStore;
use openo1_heraclitus::ContextSnapshot;
use openo1_heraclitus::HeraclitusEngine;
use openo1_heraclitus::LeaseError;
use openo1_heraclitus::RollbackConflict;
use openo1_heraclitus::RollbackStopReason;
use openo1_heraclitus::StandardRunCheckpoint;
use openo1_heraclitus::StoreError;
use openo1_heraclitus::WorkControlError;
use openo1_heraclitus::WorkFileChangeLedger;
use openo1_heraclitus::WorkRollbackPartial;
use openo1_protocol::OrchestrationProfileKind;
use openo1_tools::{WorkspaceCleanlinessSnapshot, sha256_hex};
use tempfile::tempdir;

#[tokio::test]
async fn excluded_rollback_paths_are_checked_on_preflight_and_again_on_admission() {
    use openo1_core::{ApprovalBroker, ScriptedMockModelClient};
    use openo1_heraclitus::{
        CheckpointBinding, HeraclitusEngineConfig, ModelRouter, PreparedWorkResume, ResumeError,
        ResumeOptions,
    };
    use openo1_tools::{SessionApprovals, WorkspaceLockManager};
    use std::sync::Arc;
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;

    let runtime = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    let rel = "pkg/target/output";
    let path = root.join(rel);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"after").unwrap();
    let store = CheckpointStore::new(runtime.path().join("checkpoints")).unwrap();
    let artifacts = ArtifactStore::new(runtime.path().join("artifacts")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    ledger
        .record_change(root, rel, Some(b"before"), Some(b"after"), &artifacts)
        .unwrap();
    let checkpoint = StandardRunCheckpoint::new(
        "work",
        "fix",
        OrchestrationProfileKind::Standard,
        1,
        1,
        WorkspaceCleanlinessSnapshot::capture_verified(root)
            .unwrap()
            .fingerprint,
        ContextSnapshot::default(),
        Default::default(),
        0,
        vec![],
        ledger,
    );
    let meta = store.save_standard(&checkpoint).unwrap();
    let rollback = checkpoint
        .file_change_ledger
        .rollback_cas(root, &artifacts, None, false)
        .unwrap();
    assert_eq!(rollback.restored_files, [rel]);
    assert_eq!(
        rollback.new_workspace_fingerprint,
        checkpoint.workspace_fingerprint
    );
    let mut config = HeraclitusEngineConfig::new(root.into(), root.into());
    config.runtime_dir = Some(runtime.path().to_owned());
    let prepare = |allow_workspace_drift| {
        PreparedWorkResume::prepare(
            runtime.path(),
            "work",
            &config,
            CheckpointBinding {
                seq: meta.seq,
                sha256: Some(meta.payload_sha256.clone()),
                rolled_back: rollback.restored_files.clone(),
            },
            ResumeOptions {
                allow_workspace_drift,
                ..Default::default()
            },
        )
    };
    assert!(prepare(false).is_ok());
    let prepared = prepare(true).unwrap();
    fs::write(&path, b"editor").unwrap();
    assert!(matches!(
        prepare(true),
        Err(ResumeError::WorkspaceFingerprintDrift { .. })
    ));
    let model = Arc::new(ScriptedMockModelClient::new());
    let engine = HeraclitusEngine::new(
        config,
        Arc::new(ModelRouter::single_default(model.clone(), "mock")),
        Arc::new(WorkspaceLockManager::new()),
        Arc::new(SessionApprovals::new()),
        Arc::new(ApprovalBroker::new()),
    );
    let (tx, mut events) = mpsc::unbounded_channel();
    let (_control_tx, control_rx) = mpsc::unbounded_channel();
    let result = engine
        .resume_prepared(prepared, tx, control_rx, None, CancellationToken::new())
        .await;
    assert!(matches!(
        result,
        Err(ResumeError::WorkspaceFingerprintDrift { .. })
    ));
    assert!(events.try_recv().is_err());
    assert!(model.recorded_requests().await.is_empty());
    assert_eq!(fs::read(path).unwrap(), b"editor");
}

#[test]
fn rollback_rechecks_selection_checkpoint_and_all_reviewed_hashes_before_writing() {
    let runtime = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    let artifacts = ArtifactStore::new(runtime.path().join("artifacts")).unwrap();
    let store = CheckpointStore::new(runtime.path().join("checkpoints")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    for rel in ["a", "b", "unselected"] {
        fs::write(root.join(rel), b"after").unwrap();
        ledger
            .record_change(root, rel, Some(b"before"), Some(b"after"), &artifacts)
            .unwrap();
    }
    let mut checkpoint = StandardRunCheckpoint::new(
        "work",
        "fix",
        OrchestrationProfileKind::Standard,
        1,
        1,
        "fingerprint",
        ContextSnapshot::default(),
        Default::default(),
        0,
        vec![],
        ledger,
    );
    store.save_standard(&checkpoint).unwrap();
    let diff = HeraclitusEngine::inspect_work_diff(runtime.path(), "work", None).unwrap();
    assert_eq!(diff.checkpoint_seq, Some(1));
    checkpoint.seq = 2;
    store.save_standard(&checkpoint).unwrap();

    let rollback = |seq, paths: &[String], reviewed: Option<&[RollbackConflict]>| {
        HeraclitusEngine::rollback_work_at_checkpoint(
            root,
            runtime.path(),
            "work",
            None,
            Some(paths),
            reviewed.is_some(),
            Some(seq),
            reviewed,
        )
    };
    let paths = ["b".to_string(), "a".to_string()];
    let read = |rel: &str| fs::read_to_string(root.join(rel)).unwrap();
    assert!(matches!(
        rollback(1, &paths, None),
        Err(WorkControlError::CheckpointChanged {
            expected: 1,
            actual: 2
        })
    ));
    assert!(rollback(2, &["a".into(), "./a".into()], None).is_err());
    assert!(rollback(2, &["a".into(), "outside".into()], None).is_err());
    assert_eq!(read("a"), "after");
    assert_eq!(read("b"), "after");

    fs::write(root.join("b"), b"reviewed").unwrap();
    let Err(WorkControlError::Lease(LeaseError::RollbackConflict { conflicts })) =
        rollback(2, &paths, None)
    else {
        panic!("expected review")
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(read("a"), "after");
    for (seq, reviewed) in [(None, Some(conflicts.as_slice())), (Some(2), None)] {
        assert!(matches!(
            HeraclitusEngine::rollback_work_at_checkpoint(
                root,
                runtime.path(),
                "work",
                None,
                Some(&paths),
                true,
                seq,
                reviewed
            ),
            Err(WorkControlError::Lease(LeaseError::InvalidRollbackRequest(
                _
            )))
        ));
        assert_eq!(read("a"), "after");
        assert_eq!(read("b"), "reviewed");
    }
    let require_review = || {
        assert!(matches!(
            rollback(2, &paths, Some(&conflicts)),
            Err(WorkControlError::Lease(
                LeaseError::RollbackConflictsChanged
            ))
        ))
    };
    fs::write(root.join("b"), b"changed again").unwrap();
    require_review();
    assert_eq!(read("b"), "changed again");
    assert_eq!(read("a"), "after");
    fs::write(root.join("b"), b"after").unwrap();
    require_review();
    fs::write(root.join("b"), b"reviewed").unwrap();
    fs::write(root.join("a"), b"new conflict").unwrap();
    require_review();
    assert_eq!(read("b"), "reviewed");
    assert_eq!(read("a"), "new conflict");
    fs::write(root.join("a"), b"after").unwrap();
    let result = rollback(2, &paths, Some(&conflicts)).unwrap();
    assert_eq!(result.forced_conflicts, conflicts);
    assert_eq!(result.restored_files, ["a", "b"]);
    assert_eq!(read("a"), "before");
    assert_eq!(read("b"), "before");
    assert_eq!(read("unselected"), "after");
    assert_eq!(
        rollback(2, &paths, None).unwrap().skipped_already_clean,
        ["a", "b"]
    );

    checkpoint.file_change_ledger.work_id = "other".into();
    store.save_standard(&checkpoint).unwrap();
    assert!(matches!(
        rollback(2, &["unselected".into()], None),
        Err(WorkControlError::Store(StoreError::WrongWork(_)))
    ));
    assert_eq!(read("unselected"), "after");
}

#[test]
fn scan_only_changes_and_legacy_entries_are_read_only_even_in_a_mixed_selection() {
    let workspace = tempdir().unwrap();
    let runtime = tempdir().unwrap();
    let root = workspace.path();
    let store = ArtifactStore::new(runtime.path().to_path_buf()).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let snapshot = || WorkspaceCleanlinessSnapshot::capture(root).unwrap().files;
    let empty = snapshot();
    fs::write(root.join("a"), b"ours").unwrap();
    ledger
        .record_change(root, "a", None, Some(b"ours"), &store)
        .unwrap();
    fs::write(root.join("b"), b"other").unwrap();
    ledger
        .record_snapshot_delta(root, &empty, &Default::default(), &store)
        .unwrap();
    assert!(ledger.entries["a"].rollback_eligible);
    assert!(!ledger.entries["b"].rollback_eligible);
    fs::write(root.join("old"), b"untracked").unwrap();
    let baseline = snapshot();
    fs::remove_file(root.join("old")).unwrap();
    ledger
        .record_snapshot_delta(root, &baseline, &Default::default(), &store)
        .unwrap();
    let summary = ledger.compute_structured_diff(&store).unwrap();
    assert_eq!(
        summary
            .files
            .iter()
            .map(|file| file.rollback_eligible)
            .collect::<Vec<_>>(),
        [true, false, false]
    );
    assert_eq!(summary.files[2].deletions, 0);
    assert!(matches!(
        ledger.rollback_cas(root, &store, None, false),
        Err(LeaseError::InvalidRollbackRequest(_))
    ));
    assert_eq!(fs::read(root.join("a")).unwrap(), b"ours");
    assert_eq!(fs::read(root.join("b")).unwrap(), b"other");
    assert!(!root.join("old").exists());

    let mut legacy = serde_json::to_value(&ledger).unwrap();
    legacy["entries"]["a"]
        .as_object_mut()
        .unwrap()
        .remove("rollback_eligible");
    let legacy: WorkFileChangeLedger = serde_json::from_value(legacy).unwrap();
    assert!(!legacy.entries["a"].rollback_eligible);
    let paths = ["a".into()];
    assert!(
        legacy
            .rollback_cas(root, &store, Some(&paths), false)
            .is_err()
    );
    ledger
        .rollback_cas(root, &store, Some(&paths), false)
        .unwrap();
    assert!(!root.join("a").exists());
    assert_eq!(fs::read(root.join("b")).unwrap(), b"other");
}

#[test]
fn repeated_scans_never_rebase_a_receipt_on_external_edits_or_deletions() {
    let workspace = tempdir().unwrap();
    let runtime = tempdir().unwrap();
    let root = workspace.path();
    let store = ArtifactStore::new(runtime.path().to_owned()).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    let file = root.join("a");
    fs::write(&file, b"after").unwrap();
    ledger
        .record_change(root, "a", Some(b"initial"), Some(b"after"), &store)
        .unwrap();
    let original = ledger.clone();
    let snapshot = || WorkspaceCleanlinessSnapshot::capture(root).unwrap().files;
    for next in [Some(b"editor".as_slice()), None] {
        let baseline = snapshot();
        match next {
            Some(bytes) => fs::write(&file, bytes).unwrap(),
            None => fs::remove_file(&file).unwrap(),
        }
        ledger
            .record_snapshot_delta(root, &baseline, &Default::default(), &store)
            .unwrap();
        let unchanged = ledger
            .record_snapshot_delta(root, &snapshot(), &Default::default(), &store)
            .unwrap();
        assert!(unchanged.is_empty());
        assert_eq!(ledger, original);
        assert!(matches!(
            ledger.rollback_cas(root, &store, None, false),
            Err(LeaseError::RollbackConflict { .. })
        ));
    }
    ledger
        .record_change(root, "a", None, Some(b"second"), &store)
        .unwrap();
    assert!(!ledger.entries["a"].rollback_eligible);
    assert_eq!(
        ledger.entries["a"].before_sha256,
        Some(sha256_hex(b"initial"))
    );
    fs::write(&file, b"second").unwrap();
    assert!(ledger.rollback_cas(root, &store, None, false).is_err());
    assert_eq!(fs::read(&file).unwrap(), b"second");
}

#[test]
fn contiguous_writes_fold_net_zero_and_stage_empty_files_before_any_replacement() {
    let workspace = tempdir().unwrap();
    let runtime = tempdir().unwrap();
    let root = workspace.path();
    let store = ArtifactStore::new(runtime.path().to_owned()).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    ledger
        .record_change(root, "zero", None, Some(b""), &store)
        .unwrap();
    ledger
        .record_change(root, "zero", Some(b""), None, &store)
        .unwrap();
    assert!(ledger.is_empty());
    ledger
        .record_change(root, "a", Some(b""), Some(b"once"), &store)
        .unwrap();
    ledger
        .record_change(root, "a", Some(b"once"), Some(b"twice"), &store)
        .unwrap();
    ledger
        .record_change(root, "deleted", Some(b""), None, &store)
        .unwrap();
    let large = vec![b'x'; 3 * 64 * 1024 + 7];
    ledger
        .record_change(root, "last", Some(&large), Some(b"changed"), &store)
        .unwrap();
    fs::write(root.join("a"), b"twice").unwrap();
    fs::write(root.join("last"), b"changed").unwrap();
    let id = ledger.entries["last"].before_artifact_id.as_ref().unwrap();
    let blob = store.root_dir().join(format!("{id}.blob"));
    fs::write(&blob, b"corrupt").unwrap();
    assert!(matches!(
        ledger.rollback_cas(root, &store, None, false),
        Err(LeaseError::RollbackFailed(_))
    ));
    assert_eq!(fs::read(root.join("a")).unwrap(), b"twice");
    assert_eq!(fs::read_dir(root).unwrap().count(), 2);
    fs::write(blob, &large).unwrap();
    let outcome = ledger.rollback_cas(root, &store, None, false).unwrap();
    assert_eq!(outcome.restored_files, ["a", "deleted", "last"]);
    assert!(fs::read(root.join("a")).unwrap().is_empty());
    assert!(fs::read(root.join("deleted")).unwrap().is_empty());
    assert_eq!(fs::read(root.join("last")).unwrap(), large);
}

#[cfg(any(unix, windows))]
#[test]
fn failed_final_scan_returns_the_bound_checkpoint_and_only_completed_writes() {
    let runtime = tempdir().unwrap();
    let workspace = tempdir().unwrap();
    let root = workspace.path();
    let artifacts = ArtifactStore::new(runtime.path().join("artifacts")).unwrap();
    let store = CheckpointStore::new(runtime.path().join("checkpoints")).unwrap();
    let mut ledger = WorkFileChangeLedger::new("work");
    for rel in ["restored", "deleted", "clean"] {
        let before = (rel != "deleted").then_some(b"before".as_slice());
        ledger
            .record_change(root, rel, before, Some(b"after"), &artifacts)
            .unwrap();
        let bytes = if rel == "clean" { "before" } else { "after" };
        fs::write(root.join(rel), bytes).unwrap();
    }
    let checkpoint = StandardRunCheckpoint::new(
        "work",
        "fix",
        OrchestrationProfileKind::Standard,
        1,
        1,
        "fingerprint",
        ContextSnapshot::default(),
        Default::default(),
        0,
        vec![],
        ledger,
    );
    let meta = store.save_standard(&checkpoint).unwrap();
    // Only the workspace-wide fingerprint scan touches this unrelated file.
    #[cfg(windows)]
    let _exclusive = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .share_mode(0)
            .open(root.join("locked"))
            .unwrap()
    };
    #[cfg(unix)]
    {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        fs::write(root.join(OsStr::from_bytes(b"bad-\xff")), b"other").unwrap();
    }
    let Err(WorkControlError::RollbackPartial { partial, snapshot }) =
        HeraclitusEngine::rollback_with_ledger(
            root,
            runtime.path(),
            "work",
            None,
            None,
            false,
            Some(1),
            None,
        )
    else {
        panic!("a failed final scan must preserve filesystem receipts")
    };
    assert_eq!(snapshot.meta.payload_sha256, meta.payload_sha256);
    assert_eq!(snapshot.ledger, checkpoint.file_change_ledger);
    assert_eq!(partial.reason, RollbackStopReason::Fingerprint);
    assert!(partial.failed_path.is_none());
    assert_eq!(partial.restored_files, ["restored"]);
    assert_eq!(partial.deleted_files, ["deleted"]);
    assert!(partial.forced_conflicts.is_empty());
    assert_eq!(fs::read(root.join("restored")).unwrap(), b"before");
    assert!(!root.join("deleted").exists());
    let value = serde_json::to_value(&partial).unwrap();
    assert_eq!(value["reason"], "fingerprint");
    assert!(value["failed_path"].is_null());
    assert!(value.get("skipped_already_clean").is_none());
    assert!(value.get("new_workspace_fingerprint").is_none());
    assert_eq!(
        serde_json::from_value::<WorkRollbackPartial>(value).unwrap(),
        *partial
    );
}
