//! Checkpoint net diffs are replayed on resume and can first reach SQLite at rollback.
use openo1_storage::{
    CreateChat, CreateWork, FileChangeKind, RecordWorkFileChange, Storage, StorageError,
    StorageResult, WorkCheckpointUpdate,
};

#[tokio::test]
async fn work_model_override_survives_updates_and_resume_without_changing_defaults()
-> StorageResult<()> {
    use openo1_protocol::WorkModelSelection;
    use openo1_storage::{UpdateWorkState, WorkRecord, WorkStatus};

    let dir = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(dir.path())?;
    let bindings = storage.settings().list_model_bindings().await?;
    let selection = WorkModelSelection {
        provider_id: "p".into(),
        model_id: "custom/model".into(),
    };
    let input: CreateWork = serde_json::from_str(r#"{"prompt":"inspect"}"#)?;
    assert!(
        serde_json::to_value(&input)?
            .get("model_override")
            .is_none()
    );
    let legacy = storage.works().create_work(input.clone()).await?;
    let json = serde_json::to_value(&legacy)?;
    assert!(json.get("model_override").is_none());
    assert_eq!(serde_json::from_value::<WorkRecord>(json)?, legacy);
    let repo = storage.works();
    let work = repo
        .create_work(CreateWork {
            model_override: Some(selection.clone()),
            ..input
        })
        .await?;
    assert_eq!(work.model_override.as_ref(), Some(&selection));
    let running = repo
        .update_work_state(
            &work.id,
            UpdateWorkState {
                status: Some(WorkStatus::Running),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(running.model_override.as_ref(), Some(&selection));
    repo.update_work_checkpoint(&work.id, checkpoint(1)).await?;
    storage.shutdown().await?;
    drop(storage);

    let reopened = Storage::open_in_dir(dir.path())?;
    let repo = reopened.works();
    repo.mark_inflight_works_interrupted_resumable().await?;
    let resumed = repo.get_work(&work.id).await?.unwrap();
    assert_eq!(resumed.status, WorkStatus::InterruptedResumable);
    assert_eq!(resumed.checkpoint_seq, 1);
    assert_eq!(resumed.model_override, Some(selection));
    let listed = repo.list_works(None, None, None, 10).await?;
    assert!(listed.contains(&resumed));
    assert!(
        listed
            .iter()
            .any(|w| w.id == legacy.id && w.model_override.is_none())
    );
    assert_eq!(reopened.settings().list_model_bindings().await?, bindings);
    reopened.shutdown().await
}

#[tokio::test]
async fn work_tiers_are_independent_of_legacy_chat_defaults() -> StorageResult<()> {
    use openo1_protocol::OrchestrationProfileKind::{Boost, Pro, Standard};
    let dir = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(dir.path())?;
    for tier in [Pro, Boost] {
        let chat = storage
            .chats()
            .create_chat(CreateChat {
                execution_tier: tier,
                ..Default::default()
            })
            .await?;
        for (parent, requested, effective) in [
            (None, None, Standard),
            (Some(&chat.id), None, Standard),
            (Some(&chat.id), Some("standard"), Standard),
            (Some(&chat.id), Some("boost"), Boost),
            (Some(&chat.id), Some("pro"), Pro),
            (Some(&chat.id), Some("deep_research"), Pro),
            (Some(&chat.id), Some("deep-research"), Pro),
        ] {
            let mut payload = serde_json::json!({"prompt":"Inspect", "parent_chat_id":parent});
            if let Some(value) = requested {
                payload["execution_tier"] = value.into();
            }
            let work = storage
                .works()
                .create_work(serde_json::from_value(payload)?)
                .await?;
            assert_eq!(work.execution_tier, effective);
            assert_eq!(
                storage
                    .works()
                    .get_work(&work.id)
                    .await?
                    .unwrap()
                    .execution_tier,
                effective
            );
        }
    }
    assert!(
        serde_json::from_str::<CreateWork>(r#"{"prompt":"a","execution_tier":"prof"}"#).is_err()
    );
    storage.shutdown().await
}

async fn fixture() -> StorageResult<(tempfile::TempDir, Storage)> {
    let dir = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(dir.path())?;
    for id in ["w", "other"] {
        let work: CreateWork = serde_json::from_value(serde_json::json!({
            "id": id,
            "prompt": "inspect workspace",
            "workspace_fingerprint": "initial",
        }))?;
        storage.works().create_work(work).await?;
    }
    Ok((dir, storage))
}

fn checkpoint(seq: u64) -> WorkCheckpointUpdate {
    WorkCheckpointUpdate {
        checkpoint_seq: seq,
        checkpoint_artifact_id: None,
        checkpoint_path: Some(format!("checkpoint-{seq:06}.json")),
        checkpoint_sha256: Some(format!("digest-{seq}")),
        workspace_fingerprint: Some(format!("ws-{seq}")),
        phase: None,
        usage: None,
    }
}

fn change(path: &str, hash: &str) -> RecordWorkFileChange {
    RecordWorkFileChange {
        work_id: "w".into(),
        step_seq: 0,
        rel_path: path.into(),
        change_kind: FileChangeKind::Created,
        before_artifact_id: None,
        before_sha256: None,
        after_artifact_id: Some(format!("art-{hash}")),
        after_sha256: Some(hash.into()),
    }
}

#[tokio::test]
async fn replay_preserves_rows_and_new_checkpoints_drop_obsolete_net_changes() -> StorageResult<()>
{
    let (_dir, storage) = fixture().await?;
    let repo = storage.works();
    let a = change("src/a", "a");
    let b = change("b", "b");
    let c = change("c", "c");
    let mut legacy = a.clone();
    let mut older = change("src/a", "older");
    older.step_seq = 105;
    repo.record_work_file_change(older).await?;
    // Older batches numbered each snapshot in path order, so the latest
    // persisted row may have a lower step number than obsolete duplicates.
    legacy.step_seq = 1;
    repo.record_work_file_change(legacy.clone()).await?;
    let newest = repo.record_work_file_change(legacy).await?;
    let other = repo
        .record_work_file_change(RecordWorkFileChange {
            work_id: "other".into(),
            ..a.clone()
        })
        .await?;

    let changes = vec![a.clone(), b.clone(), c.clone()];
    repo.sync_work_checkpoint("w", checkpoint(2), changes.clone(), None)
        .await?;
    let original = repo.list_work_file_changes("w", false).await?;
    assert_eq!(original.len(), 3);
    assert_eq!(original[0], newest);
    assert_eq!(original[1].step_seq, 106);
    assert_eq!(original[2].step_seq, 107);
    repo.sync_work_checkpoint("w", checkpoint(2), changes, None)
        .await?;
    assert_eq!(repo.list_work_file_changes("w", false).await?, original);

    repo.sync_work_checkpoint("w", checkpoint(3), vec![change("b", "new"), a], None)
        .await?;
    let current = repo.list_work_file_changes("w", false).await?;
    assert_eq!(current.len(), 2);
    assert_eq!(current[0], newest);
    assert_ne!(current[1].id, original[1].id);
    assert_eq!(current[1].step_seq, 108);
    assert_eq!(current[1].after_sha256.as_deref(), Some("new"));
    assert!(!current[1].rolled_back);

    repo.sync_work_checkpoint("w", checkpoint(4), vec![], None)
        .await?;
    assert!(repo.list_work_file_changes("w", false).await?.is_empty());
    assert_eq!(repo.list_work_file_changes("other", false).await?, [other]);
    storage.shutdown().await
}

#[tokio::test]
async fn rollback_replay_is_idempotent_and_repeated_writes_get_a_fresh_row() -> StorageResult<()> {
    let (_dir, storage) = fixture().await?;
    let repo = storage.works();
    let a = change("src/a", "a");
    let b = change("b", "b");
    let full = vec![a.clone(), b.clone()];
    let rollback = Some((vec!["src/a".into()], "after-rollback".into()));
    repo.sync_work_checkpoint("w", checkpoint(7), full.clone(), rollback.clone())
        .await?;
    let history = repo.list_work_file_changes("w", false).await?;
    assert_eq!(history.len(), 2);
    assert!(history[0].rolled_back);
    assert!(history[0].rolled_back_at_ms.is_some());
    assert!(!history[1].rolled_back);
    assert_eq!(
        repo.list_work_file_changes("w", true).await?,
        [history[1].clone()]
    );

    repo.sync_work_checkpoint("w", checkpoint(7), full.clone(), rollback)
        .await?;
    repo.sync_work_checkpoint("w", checkpoint(7), full.clone(), None)
        .await?;
    assert_eq!(repo.list_work_file_changes("w", false).await?, history);
    let work = repo.get_work("w").await?.unwrap();
    assert_eq!(work.checkpoint_seq, 7);
    assert_eq!(work.checkpoint_sha256.as_deref(), Some("digest-7"));
    assert_eq!(
        work.checkpoint_path.as_deref(),
        Some("checkpoint-000007.json")
    );
    assert_eq!(
        work.workspace_fingerprint.as_deref(),
        Some("after-rollback")
    );

    assert_eq!(
        repo.checkpoint_rollback_paths("w", 7, "digest-7").await?,
        ["src/a"]
    );
    for (id, seq, digest) in [
        ("w", 8, "digest-7"),
        ("other", 7, "digest-7"),
        ("w", 7, "other"),
    ] {
        assert!(
            repo.checkpoint_rollback_paths(id, seq, digest)
                .await?
                .is_empty()
        );
    }
    // A resumed run removed src/a from its net ledger. Recreating exactly the
    // same bytes is now a fresh write. The previous receipt remains historical.
    repo.sync_work_checkpoint("w", checkpoint(8), full, None)
        .await?;
    let written_again = repo.list_work_file_changes("w", false).await?;
    assert_eq!(written_again.len(), 3);
    assert_eq!(&written_again[..2], history.as_slice());
    assert_eq!(written_again[2].rel_path, "src/a");
    assert!(!written_again[2].rolled_back);
    assert!(
        repo.checkpoint_rollback_paths("w", 7, "digest-7")
            .await?
            .is_empty()
    );
    assert!(
        repo.checkpoint_rollback_paths("w", 8, "digest-8")
            .await?
            .is_empty()
    );
    assert_eq!(
        repo.get_work("w")
            .await?
            .unwrap()
            .workspace_fingerprint
            .as_deref(),
        Some("ws-8")
    );

    repo.sync_work_checkpoint(
        "w",
        checkpoint(9),
        vec![change("src/a", "changed"), b],
        None,
    )
    .await?;
    let current = repo.list_work_file_changes("w", false).await?;
    assert_eq!(current.len(), 3);
    assert_eq!(&current[..2], history.as_slice());
    assert_eq!(current[2].rel_path, "src/a");
    assert!(!current[2].rolled_back);
    storage.shutdown().await
}

#[tokio::test]
async fn stale_conflicting_or_malformed_batches_cannot_change_the_work() -> StorageResult<()> {
    let (_dir, storage) = fixture().await?;
    let repo = storage.works();
    let a = change("a", "a");
    repo.sync_work_checkpoint("w", checkpoint(8), vec![a.clone()], None)
        .await?;
    let before = repo.get_work("w").await?;
    let rows = repo.list_work_file_changes("w", false).await?;
    let mut fork = checkpoint(8);
    fork.checkpoint_sha256 = Some("different".into());
    for stale in [checkpoint(7), fork] {
        assert!(matches!(
            repo.sync_work_checkpoint("w", stale, vec![], None).await,
            Err(StorageError::Conflict { .. })
        ));
    }
    assert!(matches!(
        repo.update_work_checkpoint("w", checkpoint(1)).await,
        Err(StorageError::Conflict { .. })
    ));
    let mut wrong = a.clone();
    wrong.work_id = "other".into();
    for (seq, ledger, rollback) in [
        (9, vec![wrong], None),
        (9, vec![a.clone(), a.clone()], None),
        (9, vec![change("", "empty")], None),
        (9, vec![change("x/../a", "bad")], None),
        (
            9,
            vec![a.clone()],
            Some((vec!["other".into()], "fp".into())),
        ),
        (
            9,
            vec![a.clone()],
            Some((vec!["a".into(), "a".into()], "fp".into())),
        ),
        (u64::MAX, vec![a], None),
    ] {
        assert!(matches!(
            repo.sync_work_checkpoint("w", checkpoint(seq), ledger, rollback)
                .await,
            Err(StorageError::InvalidArgument(_))
        ));
    }
    assert!(matches!(
        repo.sync_work_checkpoint("missing", checkpoint(1), vec![], None)
            .await,
        Err(StorageError::NotFound { .. })
    ));
    assert_eq!(repo.get_work("w").await?, before);
    assert_eq!(repo.list_work_file_changes("w", false).await?, rows);
    assert!(
        repo.list_work_file_changes("other", false)
            .await?
            .is_empty()
    );
    storage.shutdown().await
}

#[tokio::test]
async fn failure_on_last_rollback_path_undoes_all_metadata_and_ledger_writes() -> StorageResult<()>
{
    let (_dir, storage) = fixture().await?;
    let repo = storage.works();
    let a = change("a", "a");
    repo.sync_work_checkpoint("w", checkpoint(3), vec![a.clone(), change("c", "c")], None)
        .await?;
    let before = repo.get_work("w").await?;
    let rows = repo.list_work_file_changes("w", false).await?;
    storage
        .db()
        .write_tx(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER interrupt_rollback BEFORE UPDATE OF rolled_back ON work_file_changes
                 WHEN NEW.rel_path = 'b'
                 BEGIN SELECT RAISE(ABORT, 'injected rollback failure'); END;",
            )?;
            Ok(())
        })
        .await?;
    let result = repo
        .sync_work_checkpoint(
            "w",
            checkpoint(4),
            vec![a, change("b", "b")],
            Some((vec!["a".into(), "b".into()], "after".into())),
        )
        .await;
    assert!(
        matches!(result, Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(_, Some(message))))
        if message == "injected rollback failure")
    );
    assert_eq!(repo.get_work("w").await?, before);
    assert_eq!(repo.list_work_file_changes("w", false).await?, rows);
    storage.shutdown().await
}
