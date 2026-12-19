use super::*;

fn leases(root: &Path) -> WorkspaceLeaseManager {
    WorkspaceLeaseManager::new(
        root.into(),
        root.join(".openo1"),
        Arc::new(WorkspaceLockManager::new()),
    )
}

fn initial_state(baseline: &str) -> SharedState {
    let profile = OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro);
    let goal = IntakeTriage::triage("Implement the requested changes and test them", &profile).goal;
    SharedState::new(
        "review",
        goal,
        profile,
        EffectiveBudget::default(),
        baseline,
    )
}

#[test]
fn external_changes_without_ledger_cannot_trigger_a_route_fork() {
    let root = tempfile::tempdir().unwrap();
    let leases = leases(root.path());
    let baseline = observe_workspace(&leases).unwrap();
    let state = initial_state(&baseline);
    let can_fork = || {
        can_fork_route(
            &state,
            "route_main",
            &baseline,
            observe_workspace(&leases).as_deref(),
        )
    };
    assert!(can_fork());
    std::fs::write(root.path().join("external.txt"), "user data").unwrap();
    assert!(!can_fork());
    assert!(state.file_change_ledger.is_empty());
    drop(root);
    assert!(!can_fork(), "a missing workspace is not an empty workspace");
}

#[test]
fn resume_cannot_rebase_an_unavailable_route_snapshot() {
    let root = tempfile::tempdir().unwrap();
    let current = observe_workspace(&leases(root.path())).unwrap();
    for baseline in ["snap_process_local", "fp_unavailable", ""] {
        let mut state = initial_state(baseline);
        workflow::refresh_workspace(&mut state, root.path(), None).unwrap();
        assert!(!can_fork_route(
            &state,
            "route_main",
            baseline,
            Some(&current),
        ));
        assert!(!can_fork_route(
            &state,
            "route_main",
            &current,
            Some(&current),
        ));
        assert_eq!(state.active_route().unwrap().base_snapshot_id, baseline);
    }
}

#[test]
fn archive_failure_preserves_the_ledger_and_blocks_a_clean_looking_fork() {
    let root = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let artifacts = ArtifactStore::new(runtime.path().into()).unwrap();
    let baseline = observe_workspace(&leases(root.path())).unwrap();
    let mut state = initial_state(&baseline);
    state
        .file_change_ledger
        .record_change(root.path(), "old.txt", Some(b"before"), None, &artifacts)
        .unwrap();
    let ledger = state.file_change_ledger.clone();
    assert!(!can_fork_route(
        &state,
        "route_main",
        &baseline,
        Some(&baseline),
    ));
    let stop = record_workspace_review(
        &mut state,
        None,
        Some(baseline),
        None,
        TurnAbortReason::VerificationFailed,
        "停止换路。".into(),
        &|event| panic!("unexpected event {event:?}"),
    );
    assert!(stop.review.unwrap().contains("归档失败"));
    assert_eq!(state.file_change_ledger, ledger);
    assert_eq!(state.routes.len(), 1);
    assert_eq!(state.active_route().unwrap().status, RouteStatus::Active);
    let record = state.negative_memory.last().unwrap();
    assert_eq!(record.failure_kind, "workspace_review_required");
    assert!(record.artifact_id.is_none());
}

#[test]
fn conflicting_reasoning_branch_never_partially_rejects_a_route() {
    let mut state = initial_state("baseline");
    state.current_round = 2;
    state
        .reasoning_tree_mut()
        .fork_from(None, "branch_fork_2", "existing")
        .unwrap();
    let original = state.clone();
    assert!(fork_route(&mut state, "next".into(), "signature".into()).is_err());
    assert_eq!(state, original);
}

#[tokio::test]
async fn cancellation_interrupts_a_route_fork_waiting_for_the_shared_lock() {
    let root = tempfile::tempdir().unwrap();
    let leases = leases(root.path());
    let held = leases
        .coordinator()
        .acquire(
            ConcurrencyDomain::WorkspaceGlobal {
                workdir: root.path().into(),
            },
            ResourcePriority::Background,
        )
        .await;
    let cancel = CancellationToken::new();
    let waiting = lock_workspace(&leases, &cancel);
    tokio::pin!(waiting);
    assert!(futures::poll!(&mut waiting).is_pending());
    cancel.cancel();
    assert!(matches!(
        futures::poll!(&mut waiting),
        std::task::Poll::Ready(None)
    ));
    assert_eq!(observe_for_review(&leases, &cancel).await, None);
    drop(held);
    assert_eq!(
        observe_for_review(&leases, &cancel).await,
        observe_workspace(&leases)
    );
}
