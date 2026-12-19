//! Rollback receipts must survive a restart and explain only their own checkpoint.
use std::fs;
use std::sync::Arc;
use std::time::Duration;

use openo1_core::{ModelResponse, ScriptedMockModelClient};
use openo1_heraclitus::{
    ArtifactStore, CheckpointMeta, CheckpointStore, ContextSnapshot, ReviewedCheckpoint,
    StandardRunCheckpoint, WorkFileChangeLedger, WorkRollbackOutcome,
};
use openo1_protocol::{OrchestrationProfileKind, ResponseItem, Role};
use openo1_runtime::{OpenO1Runtime, ResumeWorkRequest, RollbackWorkRequest};
use openo1_storage::{CreateWork, FileChangeKind, UpdateWorkState, WorkStatus};
use openo1_tools::WorkspaceCleanlinessSnapshot;
use serde_json::json;
use tempfile::TempDir;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Fixture {
    runtime: Arc<OpenO1Runtime>,
    workspace: TempDir,
    checkpoint: CheckpointMeta,
    store: CheckpointStore,
    state: StandardRunCheckpoint,
    home: TempDir,
}

async fn interrupted_work() -> TestResult<Fixture> {
    let home = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let root = workspace.path();
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let repo = runtime.storage().works();
    let work: CreateWork = serde_json::from_value(json!({
        "id": "work",
        "prompt": "fix",
        "execution_tier": OrchestrationProfileKind::Standard,
        "workdir": root,
        "workspace_fingerprint": "initial",
    }))?;
    repo.create_work(work).await?;

    let dir = runtime.work_manager().work_runtime_dir("work");
    let artifacts = ArtifactStore::new(dir.join("artifacts"))?;
    let store = CheckpointStore::new(dir.join("checkpoints"))?;
    let mut ledger = WorkFileChangeLedger::new("work");
    fs::create_dir(root.join("src"))?;
    fs::write(root.join("unrelated"), b"original")?;
    ledger.record_change(root, "deleted", Some(b"restore me"), None, &artifacts)?;
    for path in ["src/a", "generated", "unselected"] {
        fs::write(root.join(path), b"after")?;
        let before = (path != "generated").then_some(b"before".as_slice());
        ledger.record_change(root, path, before, Some(b"after"), &artifacts)?;
    }
    let state = StandardRunCheckpoint::new(
        "work",
        "fix",
        OrchestrationProfileKind::Standard,
        1,
        7,
        WorkspaceCleanlinessSnapshot::capture_verified(root)?.fingerprint,
        ContextSnapshot::default(),
        Default::default(),
        0,
        vec![],
        ledger,
    );
    let checkpoint = store.save_standard(&state)?;

    runtime.work_manager().recover_on_startup().await?;
    let interrupted = runtime.get_work("work").await?;
    assert_eq!(interrupted.status, WorkStatus::InterruptedResumable);
    assert_eq!(interrupted.checkpoint_seq, 0);
    assert!(repo.list_work_file_changes("work", false).await?.is_empty());
    Ok(Fixture {
        runtime,
        workspace,
        checkpoint,
        store,
        state,
        home,
    })
}

fn selection() -> RollbackWorkRequest {
    selected(7, &["./generated", "./src/./a"])
}

fn selected(seq: u64, paths: &[&str]) -> RollbackWorkRequest {
    RollbackWorkRequest {
        expected_checkpoint_seq: Some(seq),
        paths: Some(paths.iter().map(|path| (*path).to_owned()).collect()),
        ..Default::default()
    }
}

impl Fixture {
    fn expected_outcome(&self) -> TestResult<WorkRollbackOutcome> {
        let root = self.workspace.path();
        assert_eq!(fs::read(root.join("src/a"))?, b"before");
        assert!(!root.join("generated").try_exists()?);
        assert!(!root.join("deleted").try_exists()?);
        assert_eq!(fs::read(root.join("unselected"))?, b"after");
        Ok(WorkRollbackOutcome {
            work_id: "work".into(),
            restored_files: vec!["src/a".into()],
            deleted_files: vec!["generated".into()],
            skipped_already_clean: vec![],
            forced_conflicts: vec![],
            new_workspace_fingerprint: WorkspaceCleanlinessSnapshot::capture_verified(root)?
                .fingerprint,
        })
    }

    async fn assert_synced(&self, fingerprint: &str) -> TestResult {
        let work = self.runtime.get_work("work").await?;
        assert_eq!(work.status, WorkStatus::InterruptedResumable);
        assert_eq!(work.checkpoint_seq, self.checkpoint.seq);
        assert_eq!(
            work.checkpoint_path.as_deref(),
            self.checkpoint.path.to_str()
        );
        assert_eq!(
            work.checkpoint_sha256.as_ref(),
            Some(&self.checkpoint.payload_sha256)
        );
        assert_eq!(work.workspace_fingerprint.as_deref(), Some(fingerprint));

        let repo = self.runtime.storage().works();
        let rows = repo.list_work_file_changes("work", false).await?;
        assert_eq!(rows.len(), 4);
        for (path, kind, rolled_back) in [
            ("src/a", FileChangeKind::Modified, true),
            ("generated", FileChangeKind::Created, true),
            ("deleted", FileChangeKind::Deleted, false),
            ("unselected", FileChangeKind::Modified, false),
        ] {
            let row = rows.iter().find(|r| r.rel_path == path).unwrap();
            let entry = &self.state.file_change_ledger.entries[path];
            assert_eq!(row.before_artifact_id, entry.before_artifact_id);
            assert_eq!(row.after_artifact_id, entry.after_artifact_id);
            assert_eq!(row.before_sha256, entry.before_sha256);
            assert_eq!(row.after_sha256, entry.after_sha256);
            assert_eq!(row.change_kind, kind);
            assert_eq!(row.rolled_back, rolled_back);
            assert_eq!(row.rolled_back_at_ms.is_some(), rolled_back);
        }
        let active = repo.list_work_file_changes("work", true).await?;
        assert_eq!(active.len(), 2);
        assert!(active.iter().all(|row| !row.rolled_back));
        assert_eq!(
            repo.checkpoint_rollback_paths(
                "work",
                self.checkpoint.seq,
                &self.checkpoint.payload_sha256
            )
            .await?,
            ["generated", "src/a"]
        );
        Ok(())
    }

    async fn assert_resume_rejected(&self, allow_workspace_drift: bool, code: &str) -> TestResult {
        let runtime = &self.runtime;
        let work = runtime.get_work("work").await?;
        let repo = runtime.storage().works();
        let rows = repo.list_work_file_changes("work", false).await?;
        let snapshot = WorkspaceCleanlinessSnapshot::capture_verified(self.workspace.path())?;
        let error = runtime
            .resume_work(
                "work",
                ResumeWorkRequest {
                    allow_workspace_drift,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(error.http_status(), 409, "{error}");
        assert_eq!(error.error_code(), code, "{error}");
        if code == "workspace_fingerprint_drift" {
            assert_eq!(
                error.details(),
                json!({
                    "work_id": "work",
                    "checkpoint_fingerprint": self.state.workspace_fingerprint,
                    "current_fingerprint": snapshot.fingerprint,
                })
            );
        }
        assert_eq!(runtime.work_manager().active_work_count(), 0);
        assert_eq!(runtime.get_work("work").await?, work);
        assert_eq!(repo.list_work_file_changes("work", false).await?, rows);
        assert_eq!(
            WorkspaceCleanlinessSnapshot::capture_verified(self.workspace.path())?.fingerprint,
            snapshot.fingerprint
        );
        Ok(())
    }
}

#[tokio::test]
async fn legacy_review_survives_restart_and_binds_both_operations_to_the_diff() -> TestResult {
    let fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    let repo = runtime.storage().works();
    // This checkpoint predates the on-disk flag, and SQLite is behind disk.
    repo.update_work_state(
        "work",
        UpdateWorkState {
            status: Some(WorkStatus::Paused),
            phase: Some("workspace_review_required".into()),
            ..Default::default()
        },
    )
    .await?;
    runtime.work_manager().recover_on_startup().await?;
    let work = runtime.get_work("work").await?;
    assert_eq!(work.status, WorkStatus::InterruptedResumable);
    assert_eq!(runtime.cancel_work("work").await?, work);
    let diff = runtime.get_work_diff("work").await?;
    assert!(diff.workspace_review_required);
    let review = ReviewedCheckpoint {
        work_id: diff.work_id,
        seq: diff.checkpoint_seq.unwrap(),
        sha256: diff.checkpoint_sha256.unwrap(),
    };
    assert_eq!(review.sha256, fixture.checkpoint.payload_sha256);
    assert_ne!(review.seq, work.checkpoint_seq);
    let missing = "work_workspace_review_required";
    fixture.assert_resume_rejected(true, missing).await?;
    let rollback = RollbackWorkRequest {
        reviewed_checkpoint: Some(review.clone()),
        ..selection()
    };
    for req in [
        selection(),
        RollbackWorkRequest {
            paths: None,
            ..rollback.clone()
        },
        RollbackWorkRequest {
            expected_checkpoint_seq: None,
            ..rollback.clone()
        },
    ] {
        let err = runtime.rollback_work("work", req).await.unwrap_err();
        assert_eq!((err.http_status(), err.error_code()), (409, missing));
    }
    for case in 0..3 {
        let mut stale = review.clone();
        match case {
            0 => stale.work_id.push('x'),
            1 => stale.seq -= 1,
            _ => stale.sha256 = "0".repeat(64),
        }
        let resume = ResumeWorkRequest {
            reviewed_checkpoint: Some(stale.clone()),
            ..Default::default()
        };
        let rollback = RollbackWorkRequest {
            reviewed_checkpoint: Some(stale),
            ..rollback.clone()
        };
        for err in [
            runtime.resume_work("work", resume).await.unwrap_err(),
            runtime.rollback_work("work", rollback).await.unwrap_err(),
        ] {
            assert_eq!(
                (err.http_status(), err.error_code()),
                (409, "work_checkpoint_changed")
            );
        }
    }
    assert_eq!(runtime.get_work("work").await?, work);
    assert_eq!(fs::read(fixture.workspace.path().join("src/a"))?, b"after");
    let outcome = runtime.rollback_work("work", rollback).await?;
    assert_eq!(outcome, fixture.expected_outcome()?);
    fixture.assert_resume_rejected(false, missing).await?;

    // Legacy cancellation could clear the phase while retaining the result.
    let old = repo
        .update_work_state(
            "work",
            UpdateWorkState {
                phase: Some("aborted".into()),
                result: Some(Some(json!({"workspace_review_required": true}))),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(runtime.cancel_work("work").await?, old);
    fixture.assert_resume_rejected(false, missing).await?;
    let model = Arc::new(ScriptedMockModelClient::new());
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "done")],
            usage: Default::default(),
        })
        .await;
    runtime
        .model_pool()
        .set_override_client(model, "mock", false);
    let running = runtime
        .resume_work(
            "work",
            ResumeWorkRequest {
                reviewed_checkpoint: Some(review),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(running.status, WorkStatus::Running);
    assert!(!running.workspace_review_required());
    let done =
        tokio::time::timeout(Duration::from_secs(10), runtime.wait_for_work("work")).await??;
    assert_eq!(done.status, WorkStatus::Completed);
    assert_eq!(runtime.cancel_work("work").await?, done);
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn inactive_cancel_recovers_review_ahead_of_sqlite_and_rejects_corruption() -> TestResult {
    use openo1_heraclitus::{
        ImmutableGoal, OrchestrationPhase, OrchestrationProfile, SharedState, TaskKind,
        VerificationMode,
    };

    let fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    let before = runtime.get_work("work").await?;
    let mut state = SharedState::new(
        "work",
        ImmutableGoal::new(
            "goal",
            "fix",
            TaskKind::Coding,
            VerificationMode::CodeAndTests,
            vec![],
        ),
        OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro),
        Default::default(),
        fixture.state.workspace_fingerprint.clone(),
    );
    state.phase = OrchestrationPhase::Aborted;
    state.workspace_review_required = true;
    state.checkpoint_seq = 8;
    state.file_change_ledger = fixture.state.file_change_ledger.clone();
    let meta = fixture.store.save("work", state.checkpoint_seq, &state)?;
    let bytes = fs::read(&meta.path)?;
    fs::write(&meta.path, b"broken")?;
    assert!(runtime.cancel_work("work").await.is_err());
    assert_eq!(runtime.get_work("work").await?, before);
    assert_eq!(runtime.work_manager().active_work_count(), 0);

    fs::write(&meta.path, bytes)?;
    let diff = runtime.get_work_diff("work").await?;
    assert!(diff.workspace_review_required);
    assert_eq!(diff.checkpoint_sha256, Some(meta.payload_sha256));
    let restored = runtime.cancel_work("work").await?;
    assert_eq!(restored.status, WorkStatus::Paused);
    assert!(restored.workspace_review_required());
    assert_eq!(runtime.work_manager().active_work_count(), 0);
    assert_eq!(runtime.cancel_work("work").await?, restored);
    fixture
        .assert_resume_rejected(true, "work_workspace_review_required")
        .await?;
    let err = runtime
        .rollback_work("work", selected(8, &["src/a"]))
        .await
        .unwrap_err();
    assert_eq!(err.error_code(), "work_workspace_review_required");
    assert_eq!(fs::read(fixture.workspace.path().join("src/a"))?, b"after");
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_valid_checkpoint_cannot_override_a_non_resumable_status() -> TestResult {
    let fixture = interrupted_work().await?;
    let repo = fixture.runtime.storage().works();
    for status in [
        WorkStatus::Queued,
        WorkStatus::Running,
        WorkStatus::WaitingApproval,
        WorkStatus::Failed,
        WorkStatus::Completed,
    ] {
        repo.update_work_state(
            "work",
            UpdateWorkState {
                status: Some(status),
                ..Default::default()
            },
        )
        .await?;
        let code = if status == WorkStatus::Completed {
            "work_already_completed"
        } else {
            "work_not_resumable"
        };
        fixture.assert_resume_rejected(true, code).await?;
    }
    fixture.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_failed_review_cannot_authorize_changes_from_an_older_diff() -> TestResult {
    let fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    let failed = runtime
        .storage()
        .works()
        .update_work_state(
            "work",
            UpdateWorkState {
                status: Some(WorkStatus::Failed),
                phase: Some("workspace_review_required".into()),
                ..Default::default()
            },
        )
        .await?;
    let diff = runtime.get_work_diff("work").await?;
    assert!(diff.workspace_review_required);
    let review = ReviewedCheckpoint {
        work_id: diff.work_id,
        seq: diff.checkpoint_seq.unwrap(),
        sha256: diff.checkpoint_sha256.unwrap(),
    };
    let resume = ResumeWorkRequest {
        reviewed_checkpoint: Some(review.clone()),
        allow_workspace_drift: true,
        ..Default::default()
    };
    let rollback = RollbackWorkRequest {
        reviewed_checkpoint: Some(review),
        ..selection()
    };
    for err in [
        runtime.resume_work("work", resume).await.unwrap_err(),
        runtime.rollback_work("work", rollback).await.unwrap_err(),
    ] {
        assert_eq!(
            (err.http_status(), err.error_code()),
            (409, "work_checkpoint_changed")
        );
        assert_eq!(err.details()["final_checkpoint_saved"], false);
    }
    assert_eq!(runtime.get_work("work").await?, failed);
    assert_eq!(fs::read(fixture.workspace.path().join("src/a"))?, b"after");
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn interrupted_rollback_syncs_only_normalized_selection() -> TestResult {
    let fixture = interrupted_work().await?;
    let outcome = fixture.runtime.rollback_work("work", selection()).await?;
    assert_eq!(outcome, fixture.expected_outcome()?);
    fixture
        .assert_synced(&outcome.new_workspace_fingerprint)
        .await?;
    fixture.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn two_partial_rollbacks_survive_restart_and_resume_only_the_remaining_diff() -> TestResult {
    let mut fixture = interrupted_work().await?;
    let first = fixture.runtime.rollback_work("work", selection()).await?;
    fixture
        .assert_synced(&first.new_workspace_fingerprint)
        .await?;
    fixture.runtime.shutdown().await?;
    fixture.runtime = OpenO1Runtime::open_in_dir(fixture.home.path()).await?;
    let runtime = &fixture.runtime;
    let second = runtime
        .rollback_work("work", selected(7, &["deleted"]))
        .await?;
    assert_eq!(second.restored_files, ["deleted"]);
    assert_ne!(
        first.new_workspace_fingerprint,
        second.new_workspace_fingerprint
    );
    let repo = runtime.storage().works();
    assert_eq!(
        repo.checkpoint_rollback_paths("work", 7, &fixture.checkpoint.payload_sha256)
            .await?,
        ["deleted", "generated", "src/a"]
    );
    let model = Arc::new(ScriptedMockModelClient::new());
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "done")],
            usage: Default::default(),
        })
        .await;
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    let running = runtime
        .resume_work("work", ResumeWorkRequest::default())
        .await?;
    assert_eq!(running.status, WorkStatus::Running);
    let done = tokio::time::timeout(
        Duration::from_secs(10),
        runtime.work_manager().wait_for_work("work"),
    )
    .await??;
    assert_eq!(
        done.status,
        WorkStatus::Completed,
        "{:?}",
        done.error_message
    );
    assert!(done.error_message.is_none());
    assert!(done.checkpoint_seq > 7);
    assert_eq!(
        done.workspace_fingerprint.as_ref(),
        Some(&second.new_workspace_fingerprint)
    );
    let requests = model.recorded_requests().await;
    assert_eq!(requests.len(), 1);
    let guidance = requests[0]
        .input
        .iter()
        .filter_map(ResponseItem::message_text)
        .find(|text| text.contains("回滚"))
        .expect("missing rollback guidance");
    assert!(guidance.contains('3'));
    assert!(!guidance.contains("src/a"));

    // The new active ledger must agree on disk and in SQLite. Keep the old
    // rollback rows as history without attaching them to the new checkpoint.
    let (seq, saved) = fixture.store.load_latest::<StandardRunCheckpoint>("work")?;
    assert_eq!(seq, done.checkpoint_seq);
    assert!(saved.completed);
    assert_eq!(saved.file_change_ledger.touched_paths(), ["unselected"]);
    assert_eq!(
        saved.workspace_fingerprint,
        second.new_workspace_fingerprint
    );
    let active = repo.list_work_file_changes("work", true).await?;
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].rel_path, "unselected");
    let diff = runtime.get_work_diff("work").await?;
    assert_eq!(diff.checkpoint_seq, Some(seq));
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].rel_path, active[0].rel_path);
    assert_eq!(repo.list_work_file_changes("work", false).await?.len(), 4);
    assert!(
        repo.checkpoint_rollback_paths("work", seq, done.checkpoint_sha256.as_deref().unwrap())
            .await?
            .is_empty()
    );
    let root = fixture.workspace.path();
    assert_eq!(fs::read(root.join("deleted"))?, b"restore me");
    assert_eq!(fs::read(root.join("src/a"))?, b"before");
    assert!(!root.join("generated").try_exists()?);
    assert_eq!(fs::read(root.join("unselected"))?, b"after");
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn rollback_fingerprint_cannot_mask_an_earlier_unrelated_edit() -> TestResult {
    let fixture = interrupted_work().await?;
    let unrelated = fixture.workspace.path().join("unrelated");
    fs::write(&unrelated, b"external")?;
    let outcome = fixture.runtime.rollback_work("work", selection()).await?;
    fixture
        .assert_synced(&outcome.new_workspace_fingerprint)
        .await?;
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;
    assert_eq!(fs::read(unrelated)?, b"external");
    fixture.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn a_rolled_back_file_must_still_match_even_after_accepting_general_drift() -> TestResult {
    let fixture = interrupted_work().await?;
    fixture.runtime.rollback_work("work", selection()).await?;
    let root = fixture.workspace.path();
    fs::write(root.join("src/a"), b"edited")?;
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;
    fixture
        .assert_resume_rejected(true, "workspace_fingerprint_drift")
        .await?;
    // Recreating all original after-images makes the whole workspace match
    // the checkpoint again. A fast path must still reject stale receipts.
    fs::write(root.join("src/a"), b"after")?;
    fs::write(root.join("generated"), b"after")?;
    assert_eq!(
        WorkspaceCleanlinessSnapshot::capture_verified(root)?.fingerprint,
        fixture.state.workspace_fingerprint
    );
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;
    fixture.runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn same_sequence_replacement_blocks_resume_and_rollback_before_disk_writes() -> TestResult {
    let mut fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    runtime.rollback_work("work", selection()).await?;
    fixture.state.step += 1;
    let replacement = fixture.store.save_standard(&fixture.state)?;
    assert_eq!(replacement.seq, fixture.checkpoint.seq);
    assert_ne!(
        replacement.payload_sha256,
        fixture.checkpoint.payload_sha256
    );
    fixture
        .assert_resume_rejected(true, "work_checkpoint_changed")
        .await?;
    let diff_error = runtime.get_work_diff("work").await.unwrap_err();
    assert_eq!(diff_error.http_status(), 409);
    assert_eq!(diff_error.error_code(), "work_checkpoint_changed");
    let error = runtime
        .rollback_work("work", selected(7, &["unselected", "deleted"]))
        .await
        .unwrap_err();
    assert_eq!(error.http_status(), 409, "{error}");
    assert_eq!(error.error_code(), "work_checkpoint_changed");
    let unchanged = fixture.expected_outcome()?;
    fixture
        .assert_synced(&unchanged.new_workspace_fingerprint)
        .await?;
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn old_rollback_cannot_explain_a_new_checkpoint_with_identical_file_changes() -> TestResult {
    let mut fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    runtime.rollback_work("work", selection()).await?;
    fixture.state.seq += 1;
    let newer = fixture.store.save_standard(&fixture.state)?;
    // A crash left SQLite at seq 7. Its verified paths still cannot explain seq 8.
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;
    // Advance SQLite by rolling back a different file under seq 8. The
    // matching old path names and hashes must not suppress the new changes.
    runtime
        .rollback_work("work", selected(8, &["deleted"]))
        .await?;
    let repo = runtime.storage().works();
    assert_eq!(
        repo.checkpoint_rollback_paths("work", 8, &newer.payload_sha256)
            .await?,
        ["deleted"]
    );
    let mut active = repo
        .list_work_file_changes("work", true)
        .await?
        .into_iter()
        .map(|row| row.rel_path)
        .collect::<Vec<_>>();
    active.sort();
    assert_eq!(active, ["generated", "src/a", "unselected"]);
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;
    runtime.shutdown().await?;
    Ok(())
}

#[cfg(any(windows, unix))]
#[tokio::test]
async fn interrupted_rollback_preserves_receipts_across_restart_and_writer_failure() -> TestResult {
    use openo1_protocol::EventMsg;
    use openo1_runtime::EventFilter;
    for reject_write in [false, true] {
        let mut fixture = interrupted_work().await?;
        let runtime = &fixture.runtime;
        let repo = runtime.storage().works();
        // Keep the writer-failure case resumable to exercise genuine disk drift.
        // A failed Work can still have a verified checkpoint for rollback.
        let old = if reject_write {
            runtime.get_work("work").await?
        } else {
            repo.update_work_state(
                "work",
                UpdateWorkState {
                    status: Some(WorkStatus::Failed),
                    phase: Some("aborted".into()),
                    ..Default::default()
                },
            )
            .await?
        };
        let mut live = runtime.event_bus().subscribe(EventFilter {
            work_id: Some("work".into()),
            ..Default::default()
        });
        if reject_write {
            runtime.storage().db().write_tx(|tx| {
                tx.execute_batch(
                    "CREATE TEMP TRIGGER reject_mark BEFORE UPDATE OF rolled_back ON work_file_changes
                     WHEN NEW.rel_path='generated'
                     BEGIN SELECT RAISE(ABORT, 'failed to record actual writes'); END;",
                )?;
                Ok(())
            }).await?;
        }
        let root = fixture.workspace.path();
        // Include an already clean target. It must never enter the partial receipt.
        fs::write(root.join("deleted"), b"restore me")?;
        #[cfg(windows)]
        let lock = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .read(true)
                .share_mode(0)
                .open(root.join("unrelated"))?
        };
        #[cfg(unix)]
        let bad = {
            use std::ffi::OsStr;
            use std::os::unix::ffi::OsStrExt;
            let bad = root.join(OsStr::from_bytes(b"bad-\xff"));
            fs::write(&bad, b"test")?;
            bad
        };
        let error = runtime
            .rollback_work("work", selected(7, &["deleted", "generated", "src/a"]))
            .await
            .unwrap_err();
        #[cfg(windows)]
        drop(lock);
        #[cfg(unix)]
        fs::remove_file(bad)?;
        assert_eq!(
            (error.http_status(), error.error_code()),
            (500, "work_rollback_partial")
        );
        assert_eq!(
            error.details(),
            json!({
                "work_id":"work",
                "bookkeeping_saved":!reject_write,
                "partial": {
                    "work_id":"work", "restored_files":["src/a"], "deleted_files":["generated"],
                    "forced_conflicts":[], "failed_path":null, "reason":"fingerprint"
                }
            })
        );
        assert_eq!(fs::read(root.join("src/a"))?, b"before");
        assert!(!root.join("generated").try_exists()?);
        assert_eq!(fs::read(root.join("deleted"))?, b"restore me");
        assert_eq!(fs::read(root.join("unselected"))?, b"after");
        if reject_write {
            assert_eq!(runtime.get_work("work").await?, old);
            assert!(repo.list_work_file_changes("work", false).await?.is_empty());
            fixture
                .assert_resume_rejected(false, "workspace_fingerprint_drift")
                .await?;
            runtime.shutdown().await?;
            continue;
        }
        let notice = tokio::time::timeout(Duration::from_secs(5), live.recv())
            .await?
            .unwrap();
        assert!(
            matches!(notice.event, EventMsg::WorkStateChanged { work_id, status }
            if work_id == "work" && status == "failed")
        );
        assert_eq!(repo.list_work_file_changes("work", false).await?.len(), 4);
        assert_eq!(
            repo.checkpoint_rollback_paths("work", 7, &fixture.checkpoint.payload_sha256)
                .await?,
            ["generated", "src/a"]
        );
        runtime.shutdown().await?;
        fixture.runtime = OpenO1Runtime::open_in_dir(fixture.home.path()).await?;
        let runtime = &fixture.runtime;
        let row = runtime.get_work("work").await?;
        assert_eq!(row.status, WorkStatus::Failed);
        assert_eq!(row.phase, "rollback_review_required");
        assert_eq!(row.workspace_fingerprint, None);
        assert!(row.workspace_review_required());
        assert!(
            runtime
                .get_work_diff("work")
                .await?
                .workspace_review_required
        );
        fixture
            .assert_resume_rejected(true, "work_workspace_review_required")
            .await?;
        let request = selected(7, &["unselected"]);
        assert_eq!(
            runtime
                .rollback_work("work", request.clone())
                .await
                .unwrap_err()
                .error_code(),
            "work_workspace_review_required"
        );
        let fresh = RollbackWorkRequest {
            reviewed_checkpoint: Some(ReviewedCheckpoint {
                work_id: "work".into(),
                seq: 7,
                sha256: fixture.checkpoint.payload_sha256.clone(),
            }),
            ..request
        };
        let error = runtime
            .resume_work(
                "work",
                ResumeWorkRequest {
                    reviewed_checkpoint: fresh.reviewed_checkpoint.clone(),
                    allow_workspace_drift: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(
            (error.http_status(), error.error_code()),
            (409, "work_not_resumable")
        );
        assert_eq!(
            error.details(),
            json!({"work_id": "work", "status": "failed"})
        );
        assert_eq!(runtime.work_manager().active_work_count(), 0);
        assert_eq!(runtime.get_work("work").await?, row);
        let result = runtime.rollback_work("work", fresh).await?;
        assert_eq!(result.restored_files, ["unselected"]);
        let after = runtime.get_work("work").await?;
        assert_eq!(after.status, WorkStatus::Failed);
        assert_eq!(
            after.workspace_fingerprint,
            Some(result.new_workspace_fingerprint)
        );
        runtime.shutdown().await?;
    }
    Ok(())
}

#[tokio::test]
async fn failed_bookkeeping_reports_disk_outcome_and_allows_clean_retry() -> TestResult {
    let fixture = interrupted_work().await?;
    let runtime = &fixture.runtime;
    let before = runtime.get_work("work").await?;
    let db = runtime.storage().db();
    db.write_tx(|tx| {
        tx.execute_batch(
            "CREATE TRIGGER interrupt_rollback BEFORE UPDATE OF rolled_back ON work_file_changes
             WHEN NEW.rel_path = 'generated'
             BEGIN SELECT RAISE(ABORT, 'injected rollback failure'); END;",
        )?;
        Ok(())
    })
    .await?;

    let error = runtime
        .rollback_work("work", selection())
        .await
        .unwrap_err();
    let outcome = fixture.expected_outcome()?;
    assert_eq!(error.http_status(), 500);
    assert_eq!(error.error_code(), "work_rollback_bookkeeping_failed");
    assert_eq!(
        error.details(),
        json!({ "work_id": "work", "outcome": outcome })
    );
    assert_eq!(runtime.get_work("work").await?, before);
    assert!(
        runtime
            .storage()
            .works()
            .list_work_file_changes("work", false)
            .await?
            .is_empty()
    );
    fixture
        .assert_resume_rejected(false, "workspace_fingerprint_drift")
        .await?;

    db.write_tx(|tx| {
        tx.execute_batch("DROP TRIGGER interrupt_rollback")?;
        Ok(())
    })
    .await?;
    let retry = runtime.rollback_work("work", selection()).await?;
    assert!(retry.restored_files.is_empty());
    assert!(retry.deleted_files.is_empty());
    assert_eq!(retry.skipped_already_clean, ["generated", "src/a"]);
    assert_eq!(
        retry.new_workspace_fingerprint,
        outcome.new_workspace_fingerprint
    );
    fixture
        .assert_synced(&retry.new_workspace_fingerprint)
        .await?;
    runtime.shutdown().await?;
    Ok(())
}
