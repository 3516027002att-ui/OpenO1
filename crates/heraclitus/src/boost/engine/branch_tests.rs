use super::*;
use crate::types::ProblemMap;
use openo1_core::ScriptedMockModelClient;
use serde_json::json;

fn call(id: &str, name: &str, args: serde_json::Value) -> ModelResponse {
    ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: id.into(),
            name: name.into(),
            arguments: args.to_string(),
        }],
        usage: TokenUsage {
            input_tokens: 6,
            output_tokens: 4,
            total_tokens: 10,
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn blocked_goal_preserves_worker_reason_and_checkpoint_before_verification() {
    use openo1_protocol::{PermissionTier, WorkIntent};
    for mode in [
        OrchestrationProfileKind::Pro,
        OrchestrationProfileKind::Boost,
    ] {
        let root = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let mut config = HeraclitusEngineConfig::new(root.path().into(), root.path().into());
        config.work_intent = Some(WorkIntent::Goal);
        config.runtime_dir = Some(runtime.path().into());
        config.budget = EffectiveBudget::with_mode(BudgetMode::Unlimited);
        let model = Arc::new(ScriptedMockModelClient::new());
        if mode == OrchestrationProfileKind::Pro {
            model
                .push_response(call(
                    "plan",
                    "submit_problem_map",
                    json!(pro(&[("inspect", &[])]).problem_map.unwrap()),
                ))
                .await;
        }
        let reason = "缺少基准输入。请提供对应版本的测试数据。";
        let blocked = || {
            call(
                "blocked",
                "update_plan",
                json!({
                    "explanation": reason, "plan": [{"step":"核验输入","status":"blocked"}]
                }),
            )
        };
        model.push_response(blocked()).await;
        let engine = HeraclitusEngine::new(
            config,
            Arc::new(ModelRouter::single_default(model.clone(), "blocked-goal")),
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::for_work(PermissionTier::FullAccess)),
            Arc::new(ApprovalBroker::new()),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_controls, rx) = mpsc::unbounded_channel();
        let result = engine
            .run(
                "blocked-goal".into(),
                "Refactor lock manager across crates/tools and crates/core and add parallel tests"
                    .into(),
                mode,
                tx,
                rx,
                CancellationToken::new(),
            )
            .await;
        assert!(!result.fast_path && !result.completed, "{mode:?}");
        assert_eq!(
            result.abort_reason,
            Some(TurnAbortReason::GoalBlocked),
            "{mode:?}"
        );
        assert!(result.final_message.as_deref().unwrap().contains(reason));
        assert!(!result.workspace_review_required && result.final_checkpoint.is_some());
        let state = result.shared_state.unwrap();
        assert!(state.verdicts.is_empty() && state.budget.active_reservations.is_empty());
        let requests = model.recorded_requests().await;
        assert!(
            requests
                .last()
                .unwrap()
                .tools
                .iter()
                .any(|t| t.name() == "update_plan")
        );

        if mode == OrchestrationProfileKind::Boost {
            let plan = state.boost.as_ref().unwrap().goal_plan.as_ref().unwrap();
            assert_eq!(plan.explanation.as_deref(), Some(reason));
            // A resumed specialist cannot finalize without updating the
            // authoritative plan, even if its latest answer claims success.
            model.push_response(ModelResponse {
                items: vec![ResponseItem::message(openo1_protocol::Role::Assistant, "done")],
                usage: TokenUsage::default(),
            }).await;
        }
        model.push_response(blocked()).await;
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_controls, rx) = mpsc::unbounded_channel();
        let resumed = engine
            .resume_from_checkpoint(
                state.run_id,
                ResumeOptions::default(),
                tx,
                rx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert_eq!(
            resumed.abort_reason,
            Some(TurnAbortReason::GoalBlocked),
            "{mode:?}"
        );
        assert!(resumed.final_message.unwrap().contains(reason));
    }
}

#[tokio::test]
async fn reversed_deep_pro_chain_finishes_before_one_verification_in_one_round() {
    let root = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = HeraclitusEngineConfig::new(root.path().into(), root.path().into());
    cfg.runtime_dir = Some(runtime.path().into());
    cfg.approval_policy = ApprovalPolicy::Never;
    cfg.code_verification_commands = vec!["echo verified".into()];
    cfg.use_llm_synthesizer = false;
    let model = Arc::new(ScriptedMockModelClient::new());
    let mut map = pro(&[("placeholder", &[])]).problem_map.unwrap();
    let depth = OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro).max_reorg_rounds + 3;
    map.independent_branches = (0..depth)
        .rev()
        .map(|id| IndependentBranchSpec {
            branch_id: format!("part_{id}"),
            title: format!("Part {id}"),
            objective: format!("Inspect part {id}"),
            archetype: WorkerArchetype::Investigator,
            target_paths: vec![],
            depends_on: id
                .checked_sub(1)
                .map(|parent| format!("part_{parent}"))
                .into_iter()
                .collect(),
        })
        .collect();
    let mut invalid = map.clone();
    invalid.independent_branches[0].depends_on = vec!["missing".into()];
    model
        .push_response(call("bad_plan", "submit_problem_map", json!(invalid)))
        .await;
    model
        .push_response(call("plan", "submit_problem_map", json!(map)))
        .await;
    for id in 0..depth {
        model
            .push_response(call(
                &format!("report_{id}"),
                "submit_worker_report",
                json!({
                    "summary": format!("Verified input {id}"),
                    "remaining_gaps": [],
                }),
            ))
            .await;
    }
    let engine = HeraclitusEngine::new(
        cfg,
        Arc::new(ModelRouter::single_default(model.clone(), "dag-test")),
        Arc::new(WorkspaceLockManager::new()),
        Arc::new(SessionApprovals::new()),
        Arc::new(ApprovalBroker::new()),
    );
    let (tx, mut events) = mpsc::unbounded_channel();
    let (_controls, rx) = mpsc::unbounded_channel();
    let result = engine
        .run(
            "dag".into(),
            "Refactor the module and verify it".into(),
            OrchestrationProfileKind::Pro,
            tx,
            rx,
            CancellationToken::new(),
        )
        .await;
    let mut errors = Vec::new();
    let mut verification_count = 0;
    while let Ok(event) = events.try_recv() {
        match event.msg {
            EventMsg::Error { message } => errors.push(message),
            EventMsg::VerificationRecorded { .. } => verification_count += 1,
            _ => {}
        }
    }
    assert!(
        result.completed,
        "stop {:?}, errors {errors:?}",
        result.abort_reason
    );
    let state = result.shared_state.unwrap();
    assert_eq!(state.reorg_rounds, 1);
    assert_eq!(verification_count, 1);
    assert_eq!(state.reports.len(), depth);
    assert!(state.budget.active_reservations.is_empty());
    let mut interrupted = state.clone();
    interrupted.phase = OrchestrationPhase::Aborted;
    interrupted.final_candidate = None;
    assert!(can_resume_synthesis(&interrupted));
    interrupted.round_guidance = Some("revisit the result".into());
    assert!(!can_resume_synthesis(&interrupted));
    interrupted.round_guidance = None;
    interrupted.reports.pop();
    assert!(!can_resume_synthesis(&interrupted));
    let mut replay = state.clone();
    begin_execution_round(&mut replay);
    assert!(
        replay
            .latest_valid_verdict_for(&replay.active_route_id)
            .is_none()
    );
    assert_eq!(replay.active_route().unwrap().status, RouteStatus::Active);
    assert!(replay.final_candidate.is_none());
    assert!(!TerminationGate::evaluate_readiness(&replay).passed);
    assert_eq!(replay.verdicts.len(), state.verdicts.len());
    let requests = model.recorded_requests().await;
    assert_eq!(requests.len(), depth + 2);
    assert!(requests[1].instructions.contains("unknown branch"));
    for (id, node) in state.active_route().unwrap().plan_nodes.iter().enumerate() {
        assert_eq!(node.node_id, format!("r0_part_{id}"));
        assert_eq!(node.status, PlanNodeStatus::Completed);
        if id > 0 {
            assert_eq!(node.depends_on, [format!("r0_part_{}", id - 1)]);
            assert!(
                requests[id + 2]
                    .instructions
                    .contains(&format!("Verified input {}", id - 1))
            );
        }
    }
}

fn pro(branches: &[(&str, &[&str])]) -> SharedState {
    let profile = OrchestrationProfile::for_kind(OrchestrationProfileKind::Pro);
    let goal = IntakeTriage::triage("Implement and test the requested change", &profile).goal;
    let mut state = SharedState::new("pro_dag", goal, profile, EffectiveBudget::default(), "base");
    state.problem_map = Some(ProblemMap {
        objectives: vec!["implement".into()],
        unknowns: vec![],
        hypotheses: vec![],
        evidence_needs: vec!["report".into()],
        dependencies: vec!["Free-form text is not a branch ID".into()],
        independent_branches: branches
            .iter()
            .map(|(id, parents)| IndependentBranchSpec {
                branch_id: id.to_string(),
                title: id.to_string(),
                objective: format!("Inspect {id}"),
                archetype: WorkerArchetype::Investigator,
                target_paths: vec![],
                depends_on: parents.iter().map(|id| id.to_string()).collect(),
            })
            .collect(),
        verification_needs: vec!["tests".into()],
        risks: vec![],
        single_branch_justification: Some("one execution unit".into()),
    });
    state
}

fn queue(state: &SharedState) -> BranchQueue {
    BranchQueue::new(state, &DelegationGate::evaluate(state).1)
        .unwrap()
        .unwrap()
}

fn complete(state: &mut SharedState, index: usize) {
    let branch = &state.problem_map.as_ref().unwrap().independent_branches[index];
    let id = node_id(state.current_round, &branch.branch_id);
    state
        .routes
        .get_mut(&state.active_route_id)
        .unwrap()
        .plan_nodes
        .push(PlanNode {
            node_id: id.clone(),
            title: id.clone(),
            description: objective(&branch.objective),
            depends_on: dependencies(state.current_round, branch),
            assigned_archetype: branch.archetype,
            target_paths: vec![],
            status: PlanNodeStatus::Completed,
            artifact_ids: vec![],
        });
    state.reports.push(WorkerReport {
        report_id: format!("report_{id}"),
        worker_id: format!("w_{}_{id}", branch.archetype.as_str()),
        route_id: state.active_route_id.clone(),
        node_id: id,
        archetype: branch.archetype,
        summary: format!("Accepted {}", branch.branch_id),
        claims: vec![],
        evidence_ids: vec![],
        receipt_ids: vec![],
        remaining_gaps: vec![],
        artifacts: vec![],
        blockers: vec![],
        proposed_next_actions: vec![],
    });
}

#[test]
fn invalid_pro_graph_is_rejected_before_any_component_runs() {
    let bad: &[&[(&str, &[&str])]] = &[
        &[(" ", &[])],
        &[("a", &[]), ("a", &[])],
        &[("a", &["unknown"])],
        &[("self", &["self"])],
        &[("root", &[]), ("a", &["b"]), ("b", &["a"])],
    ];
    for branches in bad {
        let state = pro(branches);
        assert!(!DecompositionGate::evaluate(&state).passed);
        assert!(BranchQueue::new(&state, &DelegationGate::evaluate(&state).1).is_err());
    }
    let mut state = pro(&[("a", &[])]);
    state.problem_map.as_mut().unwrap().independent_branches[0].archetype =
        WorkerArchetype::Verifier;
    assert!(!DecompositionGate::evaluate(&state).passed);
    state.profile = OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost);
    assert!(DecompositionGate::evaluate(&state).passed);
    assert!(
        BranchQueue::new(&state, &DelegationGate::evaluate(&state).1)
            .unwrap()
            .is_none()
    );
}

#[test]
fn serial_pro_uses_ready_branch_role_scope_and_report_even_when_declared_last() {
    let mut state = pro(&[("patch", &["audit_part_a"]), ("audit_part_a", &[])]);
    let patch = &mut state.problem_map.as_mut().unwrap().independent_branches[0];
    patch.archetype = WorkerArchetype::Implementer;
    patch.target_paths = vec!["result.txt".into()];
    state.budget.budget = EffectiveBudget::with_mode(BudgetMode::TotalTokens(3_000));
    let plan = DelegationGate::evaluate(&state).1;
    assert!(matches!(plan, DelegationPlan::SingleWorker { .. }));
    let mut work = queue(&state);
    let registry = CapabilityRegistry::default();
    let policy = CapabilityPolicy::default();
    assert_eq!(work.width, 1);
    assert_eq!(work.graph.ready().collect::<Vec<_>>(), [1]);
    let root = packet(&state, &plan, Some(&work), 1, &registry, &policy);
    assert_eq!(root.archetype, WorkerArchetype::Investigator);
    assert!(root.tool_scope.read_only_only);
    complete(&mut state, 1);
    work.accept(&state, &[1], 0, |_| false).unwrap();
    assert_eq!(work.graph.ready().collect::<Vec<_>>(), [0]);
    let child = packet(&state, &plan, Some(&work), 0, &registry, &policy);
    assert_eq!(child.archetype, WorkerArchetype::Implementer);
    assert_eq!(
        child.tool_scope.writable_paths,
        [PathBuf::from("result.txt")]
    );
    assert!(child.context_brief.contains("Accepted audit_part_a"));
    assert_eq!(work.depends_on(&state, &child.node_id), ["r0_audit_part_a"]);
}

#[test]
fn resume_requires_exact_current_report_and_all_completed_ancestors() {
    let mut state = pro(&[("join", &["audit_part_a"]), ("audit_part_a", &[])]);
    complete(&mut state, 1);
    assert_eq!(queue(&state).graph.ready().collect::<Vec<_>>(), [0]);
    apply_resume_guidance(&mut state, "check the remaining result").unwrap();
    assert_eq!(queue(&state).graph.ready().collect::<Vec<_>>(), [0]);
    complete(&mut state, 0);
    assert!(queue(&state).graph.finished());
    let mut guided = state.clone();
    apply_resume_guidance(&mut guided, "recheck the entire answer").unwrap();
    assert_eq!(queue(&guided).graph.ready().collect::<Vec<_>>(), [1]);
    let mut crash = state.clone();
    crash
        .routes
        .get_mut(&crash.active_route_id)
        .unwrap()
        .plan_nodes[0]
        .status = PlanNodeStatus::Failed;
    queue(&crash).invalidate_stale_nodes(&mut crash).unwrap();
    let nodes = &mut crash
        .routes
        .get_mut(&crash.active_route_id)
        .unwrap()
        .plan_nodes;
    assert_eq!(nodes[1].status, PlanNodeStatus::Skipped);
    nodes[0].status = PlanNodeStatus::Completed;
    let restarted: SharedState =
        serde_json::from_slice(&serde_json::to_vec(&crash).unwrap()).unwrap();
    assert_eq!(queue(&restarted).graph.ready().collect::<Vec<_>>(), [0]);
    for status in [
        PlanNodeStatus::Failed,
        PlanNodeStatus::Running,
        PlanNodeStatus::Skipped,
    ] {
        let mut stale = state.clone();
        stale
            .routes
            .get_mut(&stale.active_route_id)
            .unwrap()
            .plan_nodes[0]
            .status = status;
        assert_eq!(queue(&stale).graph.ready().collect::<Vec<_>>(), [1]);
    }
    for case in 0..7 {
        let mut stale = state.clone();
        match case {
            0 => stale.reports[0].route_id = "other".into(),
            1 => stale.reports[0].node_id = "r1_audit_part_a".into(),
            2 => stale.reports[0].worker_id = "impostor".into(),
            3 => stale.reports[0].archetype = WorkerArchetype::Verifier,
            4 => {
                stale.problem_map.as_mut().unwrap().independent_branches[1].objective = "new".into()
            }
            5 => {
                let mut update = ModuleResult::runtime("replan");
                invalidate_current_nodes(&stale, &mut update);
                stale.apply_module_result(update).unwrap();
            }
            _ => stale.current_round += 1,
        }
        let work = queue(&stale);
        assert_eq!(work.graph.ready().collect::<Vec<_>>(), [1]);
        assert!(work.reports.iter().all(Option::is_none));
    }
}

#[test]
fn cancelled_sibling_may_be_omitted_but_never_unlocks_dependents() {
    let mut state = pro(&[("a", &[]), ("b", &[])]);
    let mut work = queue(&state);
    complete(&mut state, 1);
    work.accept(&state, &[0, 1], 0, |id| id == "w_investigator_r0_a")
        .unwrap();
    assert!(work.graph.finished());
    // Only a recorded cancellation may be omitted after a restart. The
    // retained report from an older attempt is not an admitted result.
    complete(&mut state, 0);
    state
        .routes
        .get_mut(&state.active_route_id)
        .unwrap()
        .plan_nodes[1]
        .status = PlanNodeStatus::Cancelled;
    let mut restored: SharedState =
        serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
    assert!(queue(&restored).graph.finished());
    assert_eq!(
        current_reports(&restored, &restored.active_route_id).len(),
        1
    );
    let mut patch = ModuleResult::runtime("replan");
    invalidate_current_nodes(&restored, &mut patch);
    restored.apply_module_result(patch).unwrap();
    assert_eq!(queue(&restored).graph.ready().collect::<Vec<_>>(), [0, 1]);
    let mut state = pro(&[("a", &[]), ("b", &[]), ("join", &["a"])]);
    let mut work = queue(&state);
    complete(&mut state, 1);
    let stop = work.accept(&state, &[0, 1], 0, |_| true).unwrap_err();
    assert_eq!(stop.0, TurnAbortReason::Interrupted);
    assert!(!work.graph.ready().any(|id| id == 2));
    let stop = work.accept(&state, &[0], 1, |_| false).unwrap_err();
    assert_eq!(stop.0, TurnAbortReason::VerificationFailed);
    complete(&mut state, 0);
    complete(&mut state, 2);
    state
        .routes
        .get_mut(&state.active_route_id)
        .unwrap()
        .plan_nodes[1]
        .status = PlanNodeStatus::Cancelled;
    assert_eq!(queue(&state).graph.ready().collect::<Vec<_>>(), [0]);
    assert!(queue(&state).reports[2].is_none());
}

#[tokio::test]
async fn resumed_single_pro_reuses_only_the_verified_round_and_consumes_repair_guidance() {
    let root = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = HeraclitusEngineConfig::new(root.path().into(), root.path().into());
    cfg.runtime_dir = Some(runtime.path().into());
    cfg.approval_policy = ApprovalPolicy::Never;
    cfg.code_verification_commands = vec!["echo verified".into()];
    cfg.use_llm_synthesizer = false;
    let model = Arc::new(ScriptedMockModelClient::new());
    model
        .push_response(call(
            "single_report",
            "submit_worker_report",
            json!({"summary": "single verified result", "remaining_gaps": []}),
        ))
        .await;
    let engine = HeraclitusEngine::new(
        cfg,
        Arc::new(ModelRouter::single_default(model.clone(), "single-test")),
        Arc::new(WorkspaceLockManager::new()),
        Arc::new(SessionApprovals::new()),
        Arc::new(ApprovalBroker::new()),
    );
    let mut state = pro(&[]);
    state.phase = OrchestrationPhase::Reorganization;
    state.current_round = 1;
    state.reorg_rounds = 1;
    state.round_guidance = Some("recheck this input".into());
    let route = state.routes.get_mut(&state.active_route_id).unwrap();
    route.latest_workspace_fingerprint =
        WorkspaceCleanlinessSnapshot::capture_verified(root.path())
            .unwrap()
            .fingerprint;
    route.base_snapshot_id = route.latest_workspace_fingerprint.clone();
    let store = Some(CheckpointStore::new(runtime.path().join("checkpoints")).unwrap());
    save_checkpoint(&store, &mut state).unwrap();
    for attempt in 0..2 {
        let (tx, _events) = mpsc::unbounded_channel();
        let (_controls, rx) = mpsc::unbounded_channel();
        let result = engine
            .resume_from_checkpoint(
                state.run_id.clone(),
                ResumeOptions::default(),
                tx,
                rx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(result.completed, "{:?}", result.abort_reason);
        assert!(
            result
                .final_message
                .unwrap()
                .contains("single verified result")
        );
        state = result.shared_state.unwrap();
        assert_eq!(state.current_round, 2);
        assert_eq!(state.verdicts.len(), 1);
        assert_eq!(state.reports.len(), 1);
        assert!(state.round_guidance.is_none());
        if attempt == 0 {
            state.phase = OrchestrationPhase::Aborted;
            state.final_candidate = None;
            assert!(can_resume_synthesis(&state));
            save_checkpoint(&store, &mut state).unwrap();
        }
    }
    let requests = model.recorded_requests().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].instructions.contains("recheck this input"));
}

#[test]
fn partial_reservation_retries_after_commit_and_preserves_verifier_floor() {
    let mut state = pro(&[("a", &[]), ("b", &[])]);
    state.budget.budget = EffectiveBudget::with_mode(BudgetMode::TotalTokens(8_000));
    let plan = DelegationGate::evaluate(&state).1;
    let work = queue(&state);
    let registry = CapabilityRegistry::default();
    let policy = CapabilityPolicy::default();
    let make = |i| packet(&state, &plan, Some(&work), i, &registry, &policy);
    let (a, b) = (make(0), make(1));
    let reserved = reserve_batch(&mut state, vec![a.clone(), b.clone()]).unwrap();
    assert_eq!(reserved.len(), 1);
    assert!(state.budget.exhaustion_events.is_empty());
    state.budget.commit(&reserved[0].0, 100, 1, 0).unwrap();
    let second = reserve_batch(&mut state, vec![b]).unwrap();
    state
        .budget
        .commit(&second[0].0, second[0].1.budget_slice.max_tokens, 1, 0)
        .unwrap();
    assert_eq!(
        reserve_batch(&mut state, vec![a]).unwrap_err().0,
        TurnAbortReason::BudgetExhausted
    );
    assert!(state.budget.active_reservations.is_empty());
    assert_eq!(
        state.budget.available_tokens_for(WorkerArchetype::Verifier),
        state.budget.budget.verifier_token_floor()
    );
}

#[tokio::test]
async fn investigation_sources_survive_resume_without_borrowing_history_from_the_same_worker() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("notes.txt"), "current\n").unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let mut cfg = HeraclitusEngineConfig::new(root.path().into(), root.path().into());
    cfg.runtime_dir = Some(runtime.path().into());
    cfg.approval_policy = ApprovalPolicy::Never;
    cfg.use_llm_synthesizer = false;
    let model = Arc::new(ScriptedMockModelClient::new());
    model
        .push_response(call(
            "inspect",
            "read_file",
            json!({"file_path":"notes.txt"}),
        ))
        .await;
    model
        .push_response(call(
            "report",
            "submit_worker_report",
            json!({
                "summary":"current notes", "remaining_gaps":[]
            }),
        ))
        .await;
    let engine = HeraclitusEngine::new(
        cfg,
        Arc::new(ModelRouter::single_default(
            model.clone(),
            "investigation-test",
        )),
        Arc::new(WorkspaceLockManager::new()),
        Arc::new(SessionApprovals::new()),
        Arc::new(ApprovalBroker::new()),
    );
    let mut state = pro(&[("read", &[])]);
    state.goal = IntakeTriage::triage("Investigate current notes", &state.profile).goal;
    assert!(requires_citation_sources(&state));
    let route = state.routes.get_mut(&state.active_route_id).unwrap();
    route.latest_workspace_fingerprint =
        WorkspaceCleanlinessSnapshot::capture_verified(root.path())
            .unwrap()
            .fingerprint;
    route.base_snapshot_id = route.latest_workspace_fingerprint.clone();
    let store = Some(CheckpointStore::new(runtime.path().join("checkpoints")).unwrap());
    for attempt in 0..2 {
        state.phase = OrchestrationPhase::Execution;
        state.current_round = 0;
        state.reorg_rounds = 0;
        state.verdicts.clear();
        state.final_candidate = None;
        save_checkpoint(&store, &mut state).unwrap();
        let (tx, _events) = mpsc::unbounded_channel();
        let (_controls, rx) = mpsc::unbounded_channel();
        let result = engine
            .resume_from_checkpoint(
                state.run_id.clone(),
                ResumeOptions::default(),
                tx,
                rx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        assert!(
            result.completed,
            "attempt {attempt}, {:?}",
            result.abort_reason
        );
        state = result.shared_state.unwrap();
        assert_eq!(state.reports.len(), 1);
        assert_eq!(state.verdicts.len(), 1);
        assert_eq!(state.verdicts[0].receipt_ids.len(), 1);
        assert!(state.reports[0].receipt_ids.is_empty());
    }
    assert_eq!(model.recorded_requests().await.len(), 2);
    state.phase = OrchestrationPhase::Verification;
    state.current_round = 0;
    let read_id = state.verdicts[0].receipt_ids[0].clone();
    let report_id = state.reports[0].report_id.clone();
    let verify = |state: &SharedState| {
        let route_id = &state.active_route_id;
        let result = InvestigationCitationVerifier::default()
            .verify(state, route_id, root.path())
            .unwrap();
        let [StatePatch::SubmitVerificationVerdict { verdict }] = result.state_patches.as_slice()
        else {
            panic!("missing verdict")
        };
        verdict.clone()
    };
    let mut legacy = serde_json::to_value(&state).unwrap();
    legacy.as_object_mut().unwrap().remove("pro_report_sources");
    let legacy: SharedState = serde_json::from_value(legacy).unwrap();
    assert!(!queue(&legacy).graph.finished());
    assert!(!verify(&legacy).passed);
    let stale = crate::types::EvidenceItem {
        evidence_id: "old".into(),
        receipt_id: None,
        kind: crate::types::EvidenceKind::FileLineCitation {
            path: "missing.txt".into(),
            start_line: 1,
            end_line: 1,
            excerpt_sha256: String::new(),
        },
        summary: "obsolete".into(),
    };
    state.evidence.insert(stale.evidence_id.clone(), stale);
    assert!(
        verify(&state).passed,
        "obsolete citation leaked into a later review"
    );
    state.reports[0].evidence_ids.push("old".into());
    assert!(!verify(&state).passed, "bare historical ID was accepted");
    state.reports[0].evidence_ids.clear();
    state
        .pro_report_sources
        .get_mut(&report_id)
        .unwrap()
        .receipt_ids
        .clear();
    assert!(
        !verify(&state).passed,
        "old same-worker read certified an empty retry"
    );
    state.reports[0].receipt_ids.push(read_id);
    assert!(
        !verify(&state).passed,
        "model-supplied receipt replaced runtime provenance"
    );
}

#[tokio::test]
async fn persisted_pro_resume_rechecks_drift_and_never_verifies_a_partial_budget_stop() {
    for (drift, exhausted, expected) in [(false, false, 1), (true, false, 2), (false, true, 0)] {
        let root = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        let mut cfg = HeraclitusEngineConfig::new(root.path().into(), root.path().into());
        cfg.runtime_dir = Some(runtime.path().into());
        cfg.approval_policy = ApprovalPolicy::Never;
        cfg.code_verification_commands = vec!["echo verified".into()];
        cfg.use_llm_synthesizer = false;
        let mut state = pro(&[("child", &["parent"]), ("parent", &[])]);
        state.phase = OrchestrationPhase::Execution;
        let fingerprint = WorkspaceCleanlinessSnapshot::capture_verified(root.path())
            .unwrap()
            .fingerprint;
        let route = state.routes.get_mut(&state.active_route_id).unwrap();
        route.latest_workspace_fingerprint = fingerprint.clone();
        route.base_snapshot_id = fingerprint;
        complete(&mut state, 1);
        state.budget.elapsed_wall_ms = 500;
        if exhausted {
            state.budget.budget = EffectiveBudget::with_mode(BudgetMode::TotalTokens(200_000));
            state.budget.spent_tool_calls = state.budget.budget.total_tool_call_limit
                - state.budget.budget.verifier_tool_call_floor();
        }
        let store = CheckpointStore::new(runtime.path().join("checkpoints")).unwrap();
        save_checkpoint(&Some(store), &mut state).unwrap();
        if drift {
            std::fs::write(root.path().join("external.txt"), "new").unwrap();
        }
        let model = Arc::new(ScriptedMockModelClient::new());
        for n in 0..expected {
            model
                .push_response(call(
                    &format!("resume_{n}"),
                    "submit_worker_report",
                    json!({
                        "summary": format!("Fresh input {n}"),
                        "remaining_gaps": [],
                    }),
                ))
                .await;
        }
        let engine = HeraclitusEngine::new(
            cfg,
            Arc::new(ModelRouter::single_default(model.clone(), "resume-test")),
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::new()),
            Arc::new(ApprovalBroker::new()),
        );
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_controls, rx) = mpsc::unbounded_channel();
        let result = engine
            .resume_from_checkpoint(
                state.run_id,
                ResumeOptions {
                    allow_workspace_drift: drift,
                    ..ResumeOptions::default()
                },
                tx,
                rx,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let requests = model.recorded_requests().await;
        assert_eq!(requests.len(), expected);
        let resumed = result.shared_state.unwrap();
        assert!(resumed.budget.active_reservations.is_empty());
        assert!(resumed.budget.elapsed_wall_ms >= 500);
        if exhausted {
            assert!(!result.completed);
            assert_eq!(result.abort_reason, Some(TurnAbortReason::BudgetExhausted));
            assert_eq!(resumed.reports.len(), 1);
            assert!(resumed.verdicts.is_empty());
            assert!(resumed.final_candidate.is_none());
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(event.msg, EventMsg::VerificationRecorded { .. }));
            }
        } else {
            assert!(result.completed);
            assert_eq!(resumed.reports.len(), 1 + expected);
            let child = &requests.last().unwrap().instructions;
            assert!(child.contains("r0_child"));
            assert_eq!(child.contains("Accepted parent"), !drift);
            assert_eq!(child.contains("Fresh input 0"), drift);
            let answer = result.final_message.unwrap();
            assert_eq!(answer.contains("Accepted parent"), !drift);
            assert!(answer.contains("Fresh input 0"));
        }
    }
}
