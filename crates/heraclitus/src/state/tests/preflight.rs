use super::*;

pub(super) fn passing_verdict(route_id: &str) -> StatePatch {
    StatePatch::SubmitVerificationVerdict {
        verdict: VerificationVerdict {
            verdict_id: "v1".into(),
            verifier_id: "reviewer".into(),
            route_id: route_id.into(),
            passed: true,
            score_bps: 10_000,
            verified_workspace_fingerprint: "fp_initial".into(),
            workspace_remained_clean: true,
            checked_criteria: vec!["c1".into()],
            missing_criteria: vec![],
            evidence_ids: vec!["proof".into()],
            receipt_ids: vec![],
            summary: "checked".into(),
            blocking_issues: vec![],
            stale: false,
            stale_reason: None,
        },
    }
}

fn assert_rejected(state: &mut SharedState, result: ModuleResult) -> StateInvariantError {
    let before = state.clone();
    let error = state.validate_module_result(&result).unwrap_err();
    assert_eq!(state.apply_module_result(result).unwrap_err(), error);
    assert_eq!(*state, before);
    error
}

#[test]
fn preflight_does_not_publish_a_report_or_authorize_a_later_commit() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    let mut result = ModuleResult::worker(WorkerArchetype::Verifier, "reviewer");
    result.state_patches.push(StatePatch::RecordWorkerReport {
        report: WorkerReport {
            report_id: "report".into(),
            worker_id: "reviewer".into(),
            route_id: "route_main".into(),
            node_id: "node".into(),
            archetype: WorkerArchetype::Verifier,
            summary: "review".into(),
            claims: vec![],
            evidence_ids: vec![],
            receipt_ids: vec!["runtime".into()],
            remaining_gaps: vec![],
            artifacts: vec!["review-notes".into()],
            blockers: vec![],
            proposed_next_actions: vec![],
        },
    });
    assert!(matches!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::UnauthenticReceipt { .. }
    ));
    state.record_runtime_receipt(dummy_receipt("runtime", 0));
    let before = state.clone();
    state.validate_module_result(&result).unwrap();
    assert_eq!(state, before);

    // The report adds a route author before a later verdict in the same batch.
    let mut mixed = result.clone();
    mixed.state_patches.push(passing_verdict("route_main"));
    assert!(matches!(
        assert_rejected(&mut state, mixed),
        StateInvariantError::SelfApprovalForbidden { .. }
    ));

    // Another merge can change the state between validation and application.
    let mut pending = ModuleResult::worker(WorkerArchetype::Verifier, "reviewer");
    pending.state_patches.push(passing_verdict("route_main"));
    state.validate_module_result(&pending).unwrap();
    state.apply_module_result(result).unwrap();
    let committed = state.clone();
    assert!(matches!(
        state.apply_module_result(pending),
        Err(StateInvariantError::SelfApprovalForbidden { .. })
    ));
    assert_eq!(state, committed);
    assert_eq!(state.reports.len(), 1);
    assert!(state.artifacts.contains("review-notes"));
}

#[test]
fn planned_routes_respect_patch_order_and_author_scope() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    let mut route = state.active_route().unwrap().clone();
    route.route_id = "other".into();
    route.author_worker_ids.insert("reviewer".into());
    let create = StatePatch::CreateRoute { route };
    let mut result = ModuleResult::runtime("rt");
    result.state_patches = vec![passing_verdict("other"), create.clone()];
    assert_eq!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::UnknownRoute("other".into())
    );
    result.state_patches.swap(0, 1);
    assert!(matches!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::SelfApprovalForbidden { .. }
    ));
    result.state_patches[1] = create;
    assert_eq!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::DuplicateRoute("other".into())
    );

    let author = StatePatch::RecordRouteAuthor {
        route_id: "route_main".into(),
        worker_id: "reviewer".into(),
    };
    result.state_patches.truncate(1);
    result.state_patches.push(author);
    result.state_patches.push(passing_verdict("route_main"));
    assert!(matches!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::SelfApprovalForbidden { .. }
    ));
    // An author on "other" or in a later patch is not yet an author here.
    result.state_patches.swap(1, 2);
    state.validate_module_result(&result).unwrap();
    let summary = state.apply_module_result(result).unwrap();
    assert_eq!(summary.patches_applied, 3);
    assert_eq!(state.routes["route_main"].status, RouteStatus::Verified);
}

#[test]
fn rejected_and_rolled_back_routes_stay_blocked_in_and_across_batches() {
    for patch in [
        StatePatch::RejectRoute {
            route_id: "route_main".into(),
            reason: "rejected".into(),
            diff_artifact_id: None,
        },
        StatePatch::MarkRouteRolledBack {
            route_id: "route_main".into(),
            reason: "rollback".into(),
            restored_fingerprint: "fp_initial".into(),
        },
    ] {
        let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
        let mut batch = ModuleResult::runtime("rt");
        batch.state_patches = vec![patch, passing_verdict("route_main")];
        assert!(matches!(
            assert_rejected(&mut state, batch.clone()),
            StateInvariantError::FailurePreservationViolation(_)
        ));
        let mut later = ModuleResult::runtime("rt");
        later.state_patches = batch.state_patches.split_off(1);
        state.apply_module_result(batch).unwrap();
        assert!(matches!(
            assert_rejected(&mut state, later),
            StateInvariantError::FailurePreservationViolation(_)
        ));
    }
}

#[test]
fn last_evidence_wins_but_every_receipt_is_checked() {
    let mut state = sample_state(VerificationMode::Hybrid, TaskKind::MathProof);
    let proof = |level| EvidenceItem {
        evidence_id: "proof".into(),
        receipt_id: None,
        kind: EvidenceKind::MathVerification {
            level,
            tool: "checker".into(),
            statement: "identity".into(),
            artifact_id: None,
        },
        summary: "checked".into(),
    };
    let symbolic = proof(MathProofLevel::SymbolicIdentity);
    let numeric = proof(MathProofLevel::NumericSample);
    state.evidence.insert("proof".into(), symbolic.clone());
    let mut result = ModuleResult::worker(WorkerArchetype::Verifier, "reviewer");
    result.state_patches.push(passing_verdict("route_main"));
    state.validate_module_result(&result).unwrap();
    result.evidence = vec![symbolic.clone(), numeric];
    assert!(matches!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::NumericSampleCannotProve(_)
    ));
    result.evidence.swap(0, 1);
    result.evidence[0].receipt_id = Some("missing".into());
    assert!(matches!(
        assert_rejected(&mut state, result.clone()),
        StateInvariantError::UnauthenticReceipt { .. }
    ));
    result.evidence[0].receipt_id = None;
    state.evidence.clear();
    state.validate_module_result(&result).unwrap();
    let summary = state.apply_module_result(result).unwrap();
    assert_eq!(summary.new_evidence_count, 2);
    assert_eq!(state.evidence.len(), 1);
    assert_eq!(state.evidence["proof"], symbolic);
}
