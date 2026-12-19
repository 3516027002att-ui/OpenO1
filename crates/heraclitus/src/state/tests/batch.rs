use super::*;
use crate::types::BlockerSeverity;

fn report(worker: &str) -> ModuleResult {
    let mut result = ModuleResult::worker(WorkerArchetype::Implementer, worker);
    result.state_patches.push(StatePatch::RecordWorkerReport {
        report: WorkerReport {
            worker_id: worker.into(),
            report_id: format!("report-{worker}"),
            route_id: "route_main".into(),
            node_id: format!("node-{worker}"),
            archetype: WorkerArchetype::Implementer,
            summary: "done".into(),
            claims: vec![],
            blockers: vec![],
            artifacts: vec![format!("artifact-{worker}")],
            remaining_gaps: vec![],
            proposed_next_actions: vec![],
            receipt_ids: vec![],
            evidence_ids: vec![],
        },
    });
    result
}

fn body(result: &mut ModuleResult) -> &mut WorkerReport {
    let StatePatch::RecordWorkerReport { report } = &mut result.state_patches[0] else {
        unreachable!()
    };
    report
}

fn evidence(summary: &str) -> EvidenceItem {
    EvidenceItem {
        evidence_id: "e".into(),
        receipt_id: None,
        kind: EvidenceKind::FileLineCitation {
            path: "lib.rs".into(),
            start_line: 1,
            end_line: 2,
            excerpt_sha256: "abc".into(),
        },
        summary: summary.into(),
    }
}

fn claim(statement: &str) -> ClaimRecord {
    ClaimRecord {
        claim_id: "c".into(),
        statement: statement.into(),
        confidence_bps: 9000,
        supporting_evidence_ids: vec!["e".into()],
    }
}

fn rejected(state: &mut SharedState, results: Vec<ModuleResult>) {
    let before = state.clone();
    let error = state.validate_module_results(&results).unwrap_err();
    assert_eq!(state.apply_module_results(results), Err(error));
    assert_eq!(state, &before);
}

#[test]
fn sibling_blocker_redefinition_never_partially_commits() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    let mut first = report("first");
    let mut second = report("second");
    let mut blocker = BlockerRecord {
        blocker_id: "b".into(),
        route_id: "route_main".into(),
        description: "missing tests".into(),
        severity: BlockerSeverity::Critical,
        resolved: false,
        resolution_note: None,
    };
    body(&mut first).blockers.push(blocker.clone());
    blocker.severity = BlockerSeverity::Low;
    body(&mut second).blockers.push(blocker);
    state.validate_module_result(&first).unwrap();
    state.validate_module_result(&second).unwrap();
    rejected(&mut state, vec![first.clone(), second.clone()]);
    rejected(&mut state, vec![second, first]);
}

#[test]
fn evidence_and_claims_are_local_or_committed_and_cannot_be_redefined() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    let mut first = report("first");
    first.evidence.push(evidence("source"));
    body(&mut first).claims.push(claim("statement"));
    let mut second = report("second");
    body(&mut second).claims.push(claim("statement"));
    rejected(&mut state, vec![first.clone(), second.clone()]);
    second.evidence.push(evidence("other"));
    rejected(&mut state, vec![first.clone(), second.clone()]);
    second.evidence[0] = evidence("source");
    body(&mut second).claims[0] = claim("other");
    rejected(&mut state, vec![first.clone(), second.clone()]);
    body(&mut second).claims[0] = claim("statement");
    state.apply_module_results(vec![first, second]).unwrap();
    assert_eq!(state.reports.len(), 2);
    assert_eq!(state.claims.len(), 1);
    assert_eq!(state.evidence.len(), 1);
    let mut third = report("third");
    body(&mut third).evidence_ids.push("e".into());
    state.validate_module_results([&third]).unwrap();
    third.evidence.push(evidence("other"));
    rejected(&mut state, vec![third]);
}

#[test]
fn commit_rechecks_preflight_and_rejects_inconsistent_receipts() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    state.record_runtime_receipt(dummy_receipt("one", 0));
    state.record_runtime_receipt(dummy_receipt("two", 0));
    let mut second = report("second");
    second.evidence.push(EvidenceItem {
        kind: EvidenceKind::CommandReceipt {
            receipt_id: "one".into(),
            command: "cargo test".into(),
            exit_code: 0,
        },
        receipt_id: Some("two".into()),
        ..evidence("command")
    });
    rejected(&mut state, vec![report("first"), second.clone()]);
    second.evidence[0].receipt_id = None;
    let results = vec![report("first"), second];
    state.validate_module_results(&results).unwrap();
    state.runtime_receipts.remove("one");
    let before = state.clone();
    assert!(matches!(
        state.apply_module_results(results),
        Err(StateInvariantError::UnauthenticReceipt { .. })
    ));
    assert_eq!(state, before);
}

#[test]
fn local_workflow_results_cannot_verify_the_route_or_change_the_problem_map() {
    let mut state = sample_state(VerificationMode::CodeAndTests, TaskKind::Coding);
    let planner = ModuleResult::worker(WorkerArchetype::Planner, "planner");
    let mut reviewer = ModuleResult::worker(WorkerArchetype::Verifier, "reviewer");
    let mut patch = super::preflight::passing_verdict("route_main");
    let StatePatch::SubmitVerificationVerdict { verdict } = &mut patch else {
        unreachable!()
    };
    verdict.stale = true;
    verdict.evidence_ids = vec!["e".into()];
    reviewer.state_patches.push(patch);
    rejected(&mut state, vec![planner.clone(), reviewer.clone()]);
    reviewer.evidence.push(evidence("source"));
    let before = state.clone();
    state.apply_module_results(vec![]).unwrap();
    assert_eq!(state, before);
    state
        .apply_module_results(vec![planner, report("first"), reviewer])
        .unwrap();
    assert_eq!(state.verdicts.len(), 1);
    assert!(state.verdicts[0].stale);
    assert!(state.problem_map.is_none());
    assert_eq!(state.active_route().unwrap().status, RouteStatus::Active);
}
