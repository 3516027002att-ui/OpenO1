use std::sync::Arc;
use std::time::Duration;

use openo1_core::{ApprovalBroker, ModelResponse, ScriptedMockModelClient};
use openo1_heraclitus::{
    CheckpointBinding, EffectiveBudget, HeraclitusEngine, HeraclitusEngineConfig,
    HeraclitusRunOutcome, ModelRouter, PreparedWorkResume, ResumeError, ResumeOptions,
    ReviewedCheckpoint, WorkCheckpoint, WorkerArchetype, WorkflowRuntime, WorkflowStatus,
};
use openo1_protocol::{
    ApprovalPolicy, BudgetMode, Event, EventMsg, OrchestrationProfileKind, ResponseItem, Role,
    SandboxPolicy, TokenUsage, TurnAbortReason,
};
use openo1_tools::{SessionApprovals, WorkspaceLockManager};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

const PROMPT: &str = "Implement the requested changes and test the resulting behavior";

fn call(name: &str, arguments: Value, usage: TokenUsage) -> ModelResponse {
    ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: format!("call_{name}"),
            name: name.to_string(),
            arguments: arguments.to_string(),
        }],
        usage,
    }
}

fn planner_map(fanout: bool) -> Value {
    let branches = if fanout {
        json!([
            {"branch_id":"x", "title":"X", "objective":"STEP_X", "archetype":"investigator", "target_paths":[], "depends_on":[]},
            {"branch_id":"y", "title":"Y", "objective":"STEP_Y", "archetype":"investigator", "target_paths":[], "depends_on":[]},
            {"branch_id":"join", "title":"Join", "objective":"STEP_JOIN", "archetype":"investigator", "target_paths":[], "depends_on":["x","y"]}
        ])
    } else {
        json!([])
    };
    json!({
        "objectives":["Execute the selected workflow"],
        "unknowns":[], "hypotheses":["primary", "alternative"],
        "evidence_needs":["Inspect facts.txt"], "dependencies":[],
        "independent_branches":branches, "verification_needs":["Run independent check"],
        "risks":[], "single_branch_justification":"Workflow controls the steps"
    })
}

fn definition(stages: Value, outputs: Value) -> Value {
    json!({
        "entry":{"id":"root","version":1},
        "workflows":[{
            "id":"root","version":1,"inputs":[],"stages":stages,"outputs":outputs
        }]
    })
}

fn nested_definition() -> Value {
    json!({
        "entry":{"id":"root","version":1},
        "workflows":[
            {"id":"root","version":1,"inputs":[],"stages":[
                {"id":"a","role":"Investigator","objective":"STEP_ALPHA"},
                {"id":"private","role":"Investigator","objective":"STEP_PRIVATE","depends_on":["a"]},
                {"id":"skip","role":"Investigator","objective":"STEP_SKIPPED","depends_on":["a"],"when":{"has_gaps":"a"}},
                {"id":"b","invoke":{"id":"child","version":1},"depends_on":["a","private"],
                 "inputs":{"info":{"stage":"a"}},"when":{"no_gaps":"a"}}
            ],"outputs":["a","b"]},
            {"id":"child","version":1,"inputs":["info"],"stages":[
                {"id":"inside","role":"Investigator","objective":"STEP_CHILD","inputs":{"foo":{"input":"info"}}}
            ],"outputs":["inside"]}
        ]
    })
}

struct Fixture {
    workspace: TempDir,
    runtime: TempDir,
    planner: Arc<ScriptedMockModelClient>,
    worker: Arc<ScriptedMockModelClient>,
    verify_command: String,
    synthesize: bool,
}

impl Fixture {
    async fn new(fanout: bool, planner_tokens: u64, worker_delay: Duration) -> Self {
        let workspace = tempfile::tempdir().unwrap();
        let runtime = tempfile::tempdir().unwrap();
        std::fs::write(workspace.path().join("facts.txt"), "observed fact\n").unwrap();
        let planner = Arc::new(ScriptedMockModelClient::new());
        planner
            .push_response(call(
                "submit_problem_map",
                planner_map(fanout),
                TokenUsage {
                    total_tokens: planner_tokens,
                    ..TokenUsage::default()
                },
            ))
            .await;
        let worker = Arc::new(ScriptedMockModelClient::new().with_delay(worker_delay));
        // Responses are selected from the actual dispatched objective, so parallel
        // workers cannot accidentally consume one another's scripted results.
        for _ in 0..40 {
            worker.push_fn(|req| {
                let objective = req.instructions.split_once("Objective: ")
                    .map(|(_, s)| s.lines().next().unwrap_or_default())
                    .unwrap_or_default();
                let (summary, evidence, ids) = if objective.contains("STEP_ALPHA") {
                    ("ALPHA_RESULT", json!([{
                        "evidence_id":"ev_alpha","receipt_id":null,
                        "kind":{"kind":"file_line_citation","path":"facts.txt","start_line":1,"end_line":1,"excerpt_sha256":""},
                        "summary":"The observed fact in facts.txt"
                    }]), json!([]))
                } else if objective.contains("STEP_PRIVATE") {
                    ("PRIVATE_RESULT", json!([]), json!([]))
                } else if objective.contains("STEP_CHILD") {
                    ("CHILD_RESULT", json!([]), json!(["ev_alpha"]))
                } else if objective.contains("STEP_X") {
                    ("X_RESULT", json!([]), json!([]))
                } else if objective.contains("STEP_Y") {
                    ("Y_RESULT", json!([]), json!([]))
                } else if objective.contains("STEP_JOIN") {
                    ("JOIN_RESULT", json!([]), json!([]))
                } else if objective.contains("STEP_SLOW") {
                    ("SLOW_RESULT", json!([]), json!([]))
                } else {
                    panic!("unexpected workflow objective: {objective}; instructions: {}", req.instructions);
                };
                call("submit_worker_report", json!({
                    "summary":summary, "remaining_gaps":[], "evidence":evidence, "evidence_ids":ids
                }), TokenUsage::default())
            }).await;
        }
        Self {
            workspace,
            runtime,
            planner,
            worker,
            verify_command: "echo verification_pass".into(),
            synthesize: false,
        }
    }

    fn config(&self, definition: Option<Value>, budget: EffectiveBudget) -> HeraclitusEngineConfig {
        let mut config = HeraclitusEngineConfig::new(
            self.workspace.path().to_path_buf(),
            self.workspace.path().to_path_buf(),
        );
        config.runtime_dir = Some(self.runtime.path().to_path_buf());
        config.approval_policy = ApprovalPolicy::Never;
        config.code_verification_commands = vec![self.verify_command.clone()];
        config.use_llm_synthesizer = self.synthesize;
        config.budget = budget;
        config.workflow = definition
            .map(|value| Arc::new(WorkflowRuntime::from_json(&value.to_string()).unwrap()));
        config
    }

    fn engine(&self, definition: Option<Value>, budget: EffectiveBudget) -> HeraclitusEngine {
        let router = Arc::new(
            ModelRouter::single_default(self.worker.clone(), "mock").with_client_override(
                WorkerArchetype::Planner,
                None,
                self.planner.clone(),
                None,
                None,
                None,
            ),
        );
        HeraclitusEngine::new(
            self.config(definition, budget),
            router,
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::new()),
            Arc::new(ApprovalBroker::new()),
        )
    }

    async fn resume(&self, definition: Option<Value>) -> Result<HeraclitusRunOutcome, ResumeError> {
        self.resume_checked(definition, ResumeOptions::default())
            .await
    }

    async fn resume_checked(
        &self,
        definition: Option<Value>,
        options: ResumeOptions,
    ) -> Result<HeraclitusRunOutcome, ResumeError> {
        let engine = self.engine(definition, EffectiveBudget::default());
        let (tx, mut events) = mpsc::unbounded_channel();
        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let result = tokio::time::timeout(
            Duration::from_secs(30),
            engine.resume_from_checkpoint(
                "workflow-test".into(),
                options,
                tx,
                control_rx,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("resume timed out");
        if result.is_err() {
            assert!(
                events.try_recv().is_err(),
                "failed preflight emitted events"
            );
        }
        result
    }

    fn start(
        &self,
        definition: Value,
        budget: EffectiveBudget,
    ) -> (
        JoinHandle<HeraclitusRunOutcome>,
        mpsc::UnboundedReceiver<Event>,
        CancellationToken,
    ) {
        let engine = self.engine(Some(definition), budget);
        let (tx, rx) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let (_control_tx, control_rx) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            engine
                .run(
                    "workflow-test".into(),
                    PROMPT.into(),
                    OrchestrationProfileKind::Pro,
                    tx,
                    control_rx,
                    run_cancel,
                )
                .await
        });
        (task, rx, cancel)
    }
}

async fn finish(task: JoinHandle<HeraclitusRunOutcome>) -> HeraclitusRunOutcome {
    tokio::time::timeout(Duration::from_secs(30), task)
        .await
        .expect("workflow timed out")
        .expect("engine task panicked")
}

#[tokio::test]
async fn nested_conditions_return_evidence_without_leaking_sibling_context() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let (task, _events, _) = f.start(nested_definition(), EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(
        outcome.completed,
        "abort: {:?}, state: {:?}",
        outcome.abort_reason, outcome.shared_state
    );
    let state = outcome.shared_state.unwrap();
    assert_eq!(state.workflow_invocations.len(), 2);
    let root = state
        .workflow_invocations
        .values()
        .find(|i| i.workflow.id == "root")
        .unwrap();
    let child = state
        .workflow_invocations
        .values()
        .find(|i| i.workflow.id == "child")
        .unwrap();
    assert_eq!(root.status, WorkflowStatus::Completed);
    assert_eq!(child.status, WorkflowStatus::Completed);
    assert_eq!(child.parent_id.as_deref(), Some(root.id.as_str()));
    assert!(
        root.steps
            .iter()
            .any(|s| s.stage == "skip" && s.output.is_none())
    );
    assert!(
        root.output
            .as_ref()
            .unwrap()
            .evidence_ids
            .iter()
            .any(|id| id == "ev_alpha")
    );
    assert!(state.evidence.contains_key("ev_alpha"));

    let requests = f.worker.recorded_requests().await;
    let child_request = requests
        .iter()
        .find(|r| r.instructions.contains("STEP_CHILD"))
        .expect("child worker dispatched");
    let context = format!("{} {:?}", child_request.instructions, child_request.input);
    assert!(
        context.contains("ALPHA_RESULT"),
        "explicit input missing: {context}"
    );
    assert!(
        !context.contains("PRIVATE_RESULT"),
        "sibling context leaked: {context}"
    );
    assert!(
        !requests
            .iter()
            .any(|r| r.instructions.contains("STEP_SKIPPED"))
    );
    assert!(
        !state.verdicts.is_empty(),
        "independent verification still required"
    );
}

#[tokio::test]
async fn permitted_dag_fans_out_then_joins() {
    let f = Fixture::new(true, 0, Duration::from_millis(30)).await;
    let def = definition(
        json!([
            {"id":"x","role":"Investigator","objective":"STEP_X"},
            {"id":"y","role":"Investigator","objective":"STEP_Y"},
            {"id":"join","role":"Investigator","objective":"STEP_JOIN","depends_on":["x","y"],
             "inputs":{"x":{"stage":"x"},"y":{"stage":"y"}}}
        ]),
        json!(["join"]),
    );
    let (task, mut events, _) = f.start(def, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(
        outcome.completed,
        "abort: {:?}, state: {:?}",
        outcome.abort_reason, outcome.shared_state
    );
    let state = outcome.shared_state.unwrap();
    let root = state
        .workflow_invocations
        .values()
        .find(|i| i.workflow.id == "root")
        .unwrap();
    assert_eq!(root.status, WorkflowStatus::Completed);
    let requests = f.worker.recorded_requests().await;
    let join = requests
        .iter()
        .find(|r| r.instructions.contains("STEP_JOIN"))
        .unwrap();
    let join_context = format!("{} {:?}", join.instructions, join.input);
    assert!(
        join_context.contains("X_RESULT") && join_context.contains("Y_RESULT"),
        "{join_context}"
    );

    let mut starts = Vec::new();
    let mut ends = Vec::new();
    let mut sequence = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let EventMsg::WorkerLifecycle {
            worker_id,
            status,
            summary,
            ..
        } = event.msg
        {
            if status == "running" {
                if let Some(s) = summary {
                    for tag in ["STEP_X", "STEP_Y", "STEP_JOIN"] {
                        if s.contains(tag)
                            && !starts.iter().any(|(t, _): &(&str, String)| *t == tag)
                        {
                            starts.push((tag, worker_id.clone()));
                            sequence.push(tag.to_string());
                        }
                    }
                }
            } else if status == "completed" {
                ends.push(worker_id.clone());
                if let Some((tag, _)) = starts.iter().find(|(_, id)| id == &worker_id) {
                    sequence.push(format!("end:{tag}"));
                }
            }
        }
    }
    assert!(
        sequence.iter().any(|s| s == "STEP_X") && sequence.iter().any(|s| s == "STEP_Y"),
        "{sequence:?}"
    );
    let x_end = sequence.iter().position(|s| s == "end:STEP_X").unwrap();
    let y_end = sequence.iter().position(|s| s == "end:STEP_Y").unwrap();
    let x_start = sequence.iter().position(|s| s == "STEP_X").unwrap();
    let y_start = sequence.iter().position(|s| s == "STEP_Y").unwrap();
    let join_start = sequence.iter().position(|s| s == "STEP_JOIN").unwrap();
    assert!(
        x_start < y_end && y_start < x_end,
        "fan-out not concurrent: {sequence:?}"
    );
    assert!(
        join_start > x_end && join_start > y_end,
        "join ran too soon: {sequence:?}"
    );
    assert!(ends.len() >= 3);
}

#[tokio::test]
async fn missing_report_cannot_complete_workflow() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    // An ordinary assistant message is not a structured worker report.
    let worker = Arc::new(ScriptedMockModelClient::new());
    for _ in 0..12 {
        worker
            .push_response(ModelResponse {
                items: vec![ResponseItem::message(
                    Role::Assistant,
                    "I claim success without a report",
                )],
                usage: TokenUsage::default(),
            })
            .await;
    }
    let f = Fixture { worker, ..f };
    let (task, _, _) = f.start(
        definition(
            json!([
                {"id":"a","role":"Investigator","objective":"STEP_ALPHA"}
            ]),
            json!(["a"]),
        ),
        EffectiveBudget::default(),
    );
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    let state = outcome.shared_state.unwrap();
    assert!(
        state
            .workflow_invocations
            .values()
            .any(|i| i.status == WorkflowStatus::Failed)
    );
    assert!(state.final_candidate.is_none());
}

#[tokio::test]
async fn planner_can_exhaust_non_verifier_budget_before_first_stage() {
    let f = Fixture::new(false, 6000, Duration::ZERO).await;
    let budget = EffectiveBudget::with_mode(BudgetMode::TotalTokens(8000));
    let (task, _, _) = f.start(
        definition(
            json!([
                {"id":"a","role":"Investigator","objective":"STEP_ALPHA"}
            ]),
            json!(["a"]),
        ),
        budget,
    );
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    assert_eq!(outcome.abort_reason, Some(TurnAbortReason::BudgetExhausted));
    let state = outcome.shared_state.unwrap();
    assert!(state.budget.available_tokens_for(WorkerArchetype::Verifier) > 0);
    assert!(f.worker.recorded_requests().await.is_empty());
    assert!(state.final_candidate.is_none());
}

#[tokio::test]
async fn parent_interrupt_cancels_active_child_and_releases_reservations() {
    let f = Fixture::new(false, 0, Duration::from_secs(5)).await;
    let (task, mut events, cancel) = f.start(
        json!({
            "entry":{"id":"root","version":1},
            "workflows":[
                {"id":"root","version":1,"inputs":[],"stages":[
                    {"id":"nested","invoke":{"id":"child","version":1}}
                ],"outputs":["nested"]},
                {"id":"child","version":1,"inputs":[],"stages":[
                    {"id":"slow","role":"Investigator","objective":"STEP_SLOW"}
                ],"outputs":["slow"]}
            ]
        }),
        EffectiveBudget::default(),
    );
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let event = events.recv().await.expect("event stream ended before child started");
            if matches!(event.msg, EventMsg::WorkerLifecycle { ref status, ref summary, .. }
                if status == "running" && summary.as_deref().is_some_and(|s| s.contains("STEP_SLOW"))) {
                cancel.cancel();
                break;
            }
        }
    }).await.expect("child did not start");
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    assert_eq!(outcome.abort_reason, Some(TurnAbortReason::Interrupted));
    let state = outcome.shared_state.unwrap();
    assert_eq!(state.workflow_invocations.len(), 2);
    assert!(
        state
            .workflow_invocations
            .values()
            .all(|i| i.status == WorkflowStatus::Cancelled)
    );
    assert!(state.budget.active_reservations.is_empty());
    assert!(state.final_candidate.is_none());

    let checkpoint = WorkCheckpoint::Orchestrated(Box::new(state.clone()));
    assert!(checkpoint.resume_workflow().unwrap().is_some());
    assert!(matches!(
        checkpoint.check_workflow_sandbox(&SandboxPolicy::ReadOnly),
        Err(ResumeError::InvalidWorkflow { .. })
    ));
    for case in ["parent", "stage", "scope", "iteration", "route", "root"] {
        let mut damaged = state.clone();
        let child = damaged.workflow_invocations.get_mut("wf_2").unwrap();
        match case {
            "parent" => child.parent_id = Some(child.id.clone()),
            "stage" => child.parent_stage = Some("missing".into()),
            "scope" => child.scope.read_only_only = !child.scope.read_only_only,
            "iteration" => child.iteration += 1,
            "route" => child.route_id = "another".into(),
            "root" => damaged.workflow_invocations.get_mut("wf_1").unwrap().depth = 2,
            _ => unreachable!(),
        }
        assert!(
            matches!(
                WorkCheckpoint::Orchestrated(Box::new(damaged)).resume_workflow(),
                Err(ResumeError::InvalidWorkflow { .. })
            ),
            "{case}"
        );
    }
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(report("child after restart", &[]))
        .await;
    let f = Fixture { worker, ..f };
    let resumed = f.resume(None).await.unwrap();
    assert!(resumed.completed, "{:?}", resumed.abort_reason);
    let resumed = resumed.shared_state.unwrap();
    assert_eq!(resumed.workflow_invocations.len(), 2);
    assert!(
        resumed
            .workflow_invocations
            .values()
            .all(|call| call.status == WorkflowStatus::Completed)
    );
    assert_eq!(f.planner.recorded_requests().await.len(), 1);
    let requests = f.worker.recorded_requests().await;
    assert_eq!(requests.len(), 1);
    assert!(requests[0].instructions.contains("STEP_SLOW"));
}

fn report(summary: &str, gaps: &[&str]) -> ModelResponse {
    call(
        "submit_worker_report",
        json!({"summary":summary,"remaining_gaps":gaps}),
        TokenUsage::default(),
    )
}

#[tokio::test]
async fn exhausted_parallel_leaf_keeps_only_the_failed_attempt() {
    check_rejected_parallel_group(false).await;
}

#[tokio::test]
async fn colliding_parallel_evidence_rejects_the_whole_group() {
    check_rejected_parallel_group(true).await;
}

async fn check_rejected_parallel_group(collide: bool) {
    let f = Fixture::new(true, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    for _ in 0..2 {
        worker.push_fn(move |req| {
            let is_second = req.instructions.contains("Objective: STEP_Y");
            assert!(is_second || req.instructions.contains("Objective: STEP_X"));
            let id = if !collide && is_second { "ev_y" } else { "ev_x" };
            let gaps = if !collide && is_second { vec!["still open"] } else { vec![] };
            call("submit_worker_report", json!({
                "summary": if is_second { "second" } else { "first" },
                "remaining_gaps":gaps,
                "evidence":[{
                    "evidence_id":id,"receipt_id":null,
                    "kind":{"kind":"file_line_citation","path":"facts.txt","start_line":1,"end_line":1,"excerpt_sha256":""},
                    "summary":if is_second { "second observation" } else { "first observation" }
                }]
            }), TokenUsage::default())
        }).await;
    }
    let f = Fixture { worker, ..f };
    let workflow = definition(
        json!([
            {"id":"x","role":"Investigator","objective":"STEP_X"},
            {"id":"y","role":"Investigator","objective":"STEP_Y",
             "repeat":{"until":"no_gaps","max_iterations":1}},
            {"id":"join","role":"Investigator","objective":"STEP_JOIN","depends_on":["x","y"]}
        ]),
        json!(["join"]),
    );
    let (task, _, _) = f.start(workflow, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert_eq!(
        outcome.abort_reason,
        Some(TurnAbortReason::VerificationFailed)
    );
    let state = outcome.shared_state.unwrap();
    let root = state.workflow_invocations.values().next().unwrap();
    assert_eq!(root.status, WorkflowStatus::Failed);
    if collide {
        assert!(root.steps.is_empty());
        assert!(root.reason.as_deref().unwrap().contains("ev_x"));
    } else {
        assert!(root.reason.as_deref().unwrap().contains("iteration limit"));
        assert_eq!(root.steps.len(), 1);
        let attempt = &root.steps[0];
        assert_eq!(attempt.stage, "y");
        assert!(!attempt.finished);
        let output = attempt.output.as_ref().unwrap();
        assert_eq!(output.summary, "second");
        assert_eq!(output.remaining_gaps, ["still open"]);
        assert!(output.evidence_ids.is_empty());
    }
    let route = state.active_route().unwrap();
    assert_eq!(route.plan_nodes.len(), 2);
    assert!(
        route
            .plan_nodes
            .iter()
            .all(|node| node.status == openo1_heraclitus::PlanNodeStatus::Failed)
    );
    assert!(route.author_worker_ids.is_empty());
    assert!(state.reports.is_empty());
    assert!(state.evidence.is_empty());
    assert!(state.reasoning_tree().nodes().is_empty());
    assert!(state.budget.active_reservations.is_empty());
    assert!(state.final_candidate.is_none());
    let store = openo1_heraclitus::CheckpointStore::new(outcome.checkpoint_dir).unwrap();
    let (_, restored) = store
        .load_latest::<openo1_heraclitus::SharedState>("workflow-test")
        .unwrap();
    assert_eq!(state, restored);
    assert!(matches!(
        f.resume(None).await,
        Err(ResumeError::InvalidWorkflow { .. })
    ));
    assert_eq!(f.worker.recorded_requests().await.len(), 2);
}

#[tokio::test]
async fn exhausted_writer_does_not_attribute_concurrent_external_edits() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let external = f.workspace.path().join("external.txt");
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_fn(move |_| {
            std::fs::write(&external, "user edit\n").unwrap();
            report("open", &["missing"])
        })
        .await;
    let f = Fixture { worker, ..f };
    let def = definition(
        json!([{"id":"writer","role":"Implementer",
                "repeat":{"until":"no_gaps","max_iterations":1}}]),
        json!(["writer"]),
    );
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    assert!(outcome.workspace_review_required);
    let state = outcome.shared_state.unwrap();
    assert!(state.file_change_ledger.is_empty());
    assert!(state.reports.is_empty());
    assert_eq!(
        std::fs::read_to_string(f.workspace.path().join("external.txt")).unwrap(),
        "user edit\n"
    );
    assert!(matches!(
        f.resume(None).await,
        Err(ResumeError::InvalidWorkflow { .. })
    ));
    assert_eq!(f.worker.recorded_requests().await.len(), 1);
}

#[tokio::test]
async fn bounded_repeat_feeds_back_explicitly_and_persists_all_attempts() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(report("first attempt", &["missing data"]))
        .await;
    worker.push_response(report("resolved", &[])).await;
    let f = Fixture { worker, ..f };
    let mut def = definition(
        json!([{"id":"cycle","role":"Investigator","repeat":{"until":"no_gaps","max_iterations":2},
        "inputs":{"previous":{"feedback":"seed"}}}]),
        json!(["cycle"]),
    );
    def["inputs"] = json!({"seed":"initial question"});
    def["workflows"][0]["inputs"] = json!(["seed"]);
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(outcome.completed);
    assert!(outcome.final_message.unwrap().contains("resolved"));
    let requests = f.worker.recorded_requests().await;
    assert_eq!(requests.len(), 2);
    assert!(requests[0].instructions.contains("initial question"));
    assert!(requests[1].instructions.contains("first attempt"));
    let state = outcome.shared_state.unwrap();
    let root = state.workflow_invocations.values().next().unwrap();
    assert_eq!(root.steps.len(), 2);
    assert_eq!(root.steps[1].iteration, 2);
    let nodes = &state.active_route().unwrap().plan_nodes;
    assert_eq!(nodes[1].depends_on, vec![nodes[0].node_id.clone()]);
    assert_eq!(state.reasoning_tree().nodes().len(), 2);
    let store = openo1_heraclitus::CheckpointStore::new(outcome.checkpoint_dir).unwrap();
    let (_, restored) = store
        .load_latest::<openo1_heraclitus::SharedState>("workflow-test")
        .unwrap();
    assert_eq!(state, restored);
}

#[tokio::test]
async fn unsatisfied_exit_condition_fails_instead_of_accepting_last_output() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    for _ in 0..2 {
        worker.push_response(report("open", &["gap"])).await;
    }
    let f = Fixture { worker, ..f };
    let def = definition(
        json!([{"id":"bounded","role":"Investigator","repeat":{"until":"no_gaps","max_iterations":2}}]),
        json!(["bounded"]),
    );
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    let state = outcome.shared_state.unwrap();
    let root = state.workflow_invocations.values().next().unwrap();
    assert_eq!(root.status, WorkflowStatus::Failed);
    assert_eq!(root.steps.len(), 2);
    assert!(root.reason.as_ref().unwrap().contains("iteration limit"));
    assert!(!state.negative_memory.is_empty());
    assert!(state.budget.active_reservations.is_empty());
    assert!(matches!(
        f.resume(None).await,
        Err(ResumeError::InvalidWorkflow { .. })
    ));
    assert_eq!(f.worker.recorded_requests().await.len(), 2);
}

fn recursive(depth: usize) -> Value {
    let mut def = definition(
        json!([
            {"id":"probe","role":"Investigator","inputs":{"item":{"input":"item"}}},
            {"id":"recurse","depends_on":["probe"],"invoke":{"id":"root","version":1},
             "inputs":{"item":{"stage":"probe"}},"when":{"has_gaps":"probe"}},
            {"id":"join","depends_on":["recurse","probe"],"role":"Investigator",
             "inputs":{"value":{"first_available":["recurse","probe"]}}}
        ]),
        json!(["join"]),
    );
    def["workflows"][0]["inputs"] = json!(["item"]);
    def["inputs"] = json!({"item":"original"});
    def["limits"] = json!({"max_depth":depth});
    def
}

#[tokio::test]
async fn recursive_calls_return_only_selected_outputs_and_obey_host_depth() {
    for depth in [1, 2] {
        let f = Fixture::new(false, 0, Duration::ZERO).await;
        let worker = Arc::new(ScriptedMockModelClient::new());
        for response in [
            report("sub-question", &["investigate"]),
            report("base case", &[]),
            report("child return", &[]),
            report("root return", &[]),
        ] {
            worker.push_response(response).await;
        }
        let f = Fixture { worker, ..f };
        let (task, _, _) = f.start(recursive(depth), EffectiveBudget::default());
        let outcome = finish(task).await;
        let state = outcome.shared_state.unwrap();
        assert_eq!(state.workflow_invocations.len(), depth);
        assert_eq!(outcome.completed, depth == 2);
        let requests = f.worker.recorded_requests().await;
        if depth == 1 {
            assert_eq!(requests.len(), 1);
            assert!(
                state
                    .negative_memory
                    .last()
                    .unwrap()
                    .reason
                    .contains("depth")
            );
        } else {
            assert_eq!(requests.len(), 4);
            assert!(requests[1].instructions.contains("sub-question"));
            assert!(!requests[1].instructions.contains(PROMPT));
            assert!(requests[3].instructions.contains("child return"));
            assert!(!requests[3].instructions.contains("base case"));
            let message = outcome.final_message.unwrap();
            assert!(message.contains("root return") && !message.contains("child return"));
        }
    }
}

#[tokio::test]
async fn local_verifier_routes_the_branch_but_cannot_certify_the_task() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_fn(|req| {
            let fp = req
                .instructions
                .split_once("verified_workspace_fingerprint='")
                .unwrap()
                .1
                .split_once('\'')
                .unwrap()
                .0;
            call(
                "submit_verification_verdict",
                json!({"summary":"local only","passed":true,"score_bps":10000,
            "workspace_remained_clean":true,"verified_workspace_fingerprint":fp}),
                TokenUsage::default(),
            )
        })
        .await;
    worker
        .push_response(report("routed by local check", &[]))
        .await;
    let f = Fixture { worker, ..f };
    let def = definition(
        json!([
            {"id":"check","role":"Verifier"},
            {"id":"yes","role":"Investigator","depends_on":["check"],"when":{"passed":"check"}},
            {"id":"no","role":"Investigator","depends_on":["check"],"when":{"failed":"check"}}
        ]),
        json!(["yes", "no"]),
    );
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(outcome.completed, "{:?}", outcome.abort_reason);
    let state = outcome.shared_state.unwrap();
    assert_eq!(state.verdicts.len(), 2);
    assert!(state.verdicts[0].stale);
    let current = state
        .latest_valid_verdict_for(&state.active_route_id)
        .unwrap();
    assert_ne!(current.verifier_id, state.verdicts[0].verifier_id);
    assert!(current.passed);
    assert_eq!(state.reports.len(), 1);
    assert!(state.reports[0].node_id.contains("_yes_"));
}

#[tokio::test]
async fn rejects_oversized_tool_batch_before_any_calls_and_preserves_reserve() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    let mut response = report("cannot fit", &[]);
    response.items.push(ResponseItem::FunctionCall {
        call_id: "second".into(),
        name: "list_dir".into(),
        arguments: "{}".into(),
    });
    worker.push_response(response).await;
    let f = Fixture { worker, ..f };
    let def = definition(json!([{"id":"a","role":"Investigator"}]), json!(["a"]));
    let budget = EffectiveBudget {
        total_tool_call_limit: 2,
        ..EffectiveBudget::with_mode(BudgetMode::TotalTokens(200_000))
    };
    let (task, _, _) = f.start(def, budget);
    let outcome = finish(task).await;
    assert_eq!(outcome.abort_reason, Some(TurnAbortReason::BudgetExhausted));
    let state = outcome.shared_state.unwrap();
    assert_eq!(state.budget.spent_tool_calls, 1);
    assert!(state.reports.is_empty());
    assert!(state.budget.active_reservations.is_empty());
    assert_eq!(state.runtime_receipts.len(), 1);
}

#[tokio::test]
async fn nested_implementer_obeys_parent_lease_and_uses_registered_prompt_and_model() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    for target in ["forbidden.txt", "allowed.txt"] {
        worker
            .push_response(ModelResponse {
                items: vec![ResponseItem::CustomToolCall {
                    call_id: target.into(),
                    name: "apply_patch".into(),
                    input: format!(
                        "*** Begin Patch\n*** Add File: {target}\n+created\n*** End Patch"
                    ),
                }],
                usage: TokenUsage::default(),
            })
            .await;
    }
    worker
        .push_response(report("wrote allowed path only", &[]))
        .await;
    let f = Fixture { worker, ..f };
    let mut writer =
        openo1_heraclitus::RoleDefinition::new("ScopedWriter", WorkerArchetype::Implementer);
    writer.model = Some("writer-preference".into());
    writer.prompt = "named-writer-prompt".into();
    let def = json!({"entry":{"id":"outer","version":1},
    "roles":[writer],
    "workflows":[
        {"id":"outer","version":1,"stages":[{"id":"call","invoke":{"id":"inner","version":2},
            "scope":openo1_heraclitus::ToolAccessScope::for_implementer(vec!["allowed.txt".into()])}],"outputs":["call"]},
        {"id":"inner","version":2,"stages":[{"id":"edit","role":"ScopedWriter"}],"outputs":["edit"]}
    ]});
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let out = finish(task).await;
    assert!(out.completed, "{:?}", out.abort_reason);
    assert!(!f.workspace.path().join("forbidden.txt").exists());
    assert_eq!(
        std::fs::read_to_string(f.workspace.path().join("allowed.txt"))
            .unwrap()
            .trim(),
        "created"
    );
    let req = &f.worker.recorded_requests().await[0];
    assert_eq!(req.model, "writer-preference");
    assert!(req.instructions.contains("named-writer-prompt"));
    assert!(!req.tools.iter().any(|t| matches!(
        t.name(),
        "shell_command" | "exec_command" | "submit_verification_verdict"
    )));
    let state = out.shared_state.unwrap();
    let receipts = state
        .runtime_receipts
        .values()
        .filter(|r| r.tool_name == "apply_patch")
        .collect::<Vec<_>>();
    assert_eq!(receipts.len(), 2);
    assert!(receipts.iter().any(|r| !r.success));
    assert!(receipts.iter().any(|r| r.success));
    assert!(
        state
            .workflow_invocations
            .values()
            .any(|c| c.workflow.version == 2)
    );
}

#[tokio::test]
async fn forged_reference_cannot_satisfy_a_stage_or_unlock_dependents() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(call(
            "submit_worker_report",
            json!({"summary":"fake","remaining_gaps":[],"receipt_ids":["rcpt_nonexistent"]}),
            TokenUsage::default(),
        ))
        .await;
    let f = Fixture { worker, ..f };
    let def = definition(
        json!([{"id":"a","role":"Investigator"},{"id":"b","role":"Reviewer","depends_on":["a"]}]),
        json!(["b"]),
    );
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let out = finish(task).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::VerificationFailed));
    assert_eq!(f.worker.recorded_requests().await.len(), 1);
    let state = out.shared_state.unwrap();
    assert!(state.reports.is_empty());
    assert!(
        state
            .negative_memory
            .last()
            .unwrap()
            .reason
            .contains("rcpt_nonexistent")
    );
    assert!(state.final_candidate.is_none());
}

#[tokio::test]
async fn workflow_deadline_reclaims_the_child_without_waiting_for_the_model() {
    let f = Fixture::new(false, 0, Duration::from_secs(30)).await;
    let budget = EffectiveBudget {
        total_wall_ms_limit: 750,
        ..EffectiveBudget::with_mode(BudgetMode::TotalTokens(200_000))
    };
    let (task, _, _) = f.start(nested_definition(), budget);
    let out = tokio::time::timeout(Duration::from_secs(8), finish(task))
        .await
        .unwrap();
    assert_eq!(out.abort_reason, Some(TurnAbortReason::BudgetExhausted));
    let state = out.shared_state.unwrap();
    assert!(state.budget.active_reservations.is_empty());
    assert!(!state.budget.exhaustion_events.is_empty());
    assert!(
        state
            .workflow_invocations
            .values()
            .all(|c| c.status == WorkflowStatus::Failed)
    );
}

#[tokio::test]
async fn failed_independent_check_reenters_workflow_with_repair_guidance() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(report("first claim without change", &[]))
        .await;
    worker.push_response(ModelResponse{
        items:vec![ResponseItem::CustomToolCall{call_id:"repair".into(),name:"apply_patch".into(),
            input:"*** Begin Patch\n*** Update File: facts.txt\n@@\n-observed fact\n+CORRECT\n*** End Patch".into()}],
        usage:TokenUsage::default()
    }).await;
    worker.push_response(report("repaired", &[])).await;
    let verify_command = if cfg!(windows) {
        "findstr CORRECT facts.txt"
    } else {
        "grep CORRECT facts.txt"
    }
    .into();
    let f = Fixture {
        worker,
        verify_command,
        ..f
    };
    let workflow = definition(json!([{"id":"fix","role":"Implementer"}]), json!(["fix"]));
    let (task, _, _) = f.start(workflow, EffectiveBudget::default());
    let out = finish(task).await;
    assert!(out.completed, "{:?}", out.abort_reason);
    let state = out.shared_state.unwrap();
    assert_eq!(state.workflow_invocations.len(), 2);
    assert_eq!(state.reorg_rounds, 2);
    assert!(!state.verdicts[0].passed && state.verdicts[1].passed);
    assert!(!state.negative_memory.is_empty());
    assert!(
        f.worker.recorded_requests().await[1]
            .instructions
            .contains("Repair required")
    );
    let answer = out.final_message.unwrap();
    assert!(answer.contains("repaired") && !answer.contains("first claim"));
}

#[tokio::test]
async fn workflow_output_does_not_bypass_post_synthesis_gate() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(report("invented rcpt_not_real", &[]))
        .await;
    let f = Fixture { worker, ..f };
    let (task, _, _) = f.start(
        definition(
            json!([{"id":"step","role":"Investigator"}]),
            json!(["step"]),
        ),
        EffectiveBudget::default(),
    );
    let out = finish(task).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::VerificationFailed));
    let state = out.shared_state.unwrap();
    assert!(state.verdicts.last().unwrap().passed);
    assert_eq!(
        state.workflow_invocations.values().next().unwrap().status,
        WorkflowStatus::Completed
    );
    assert!(!openo1_heraclitus::TerminationGate::evaluate_final(&state).passed);
    let resumed = f.resume(None).await.unwrap();
    assert_eq!(
        resumed.abort_reason,
        Some(TurnAbortReason::VerificationFailed)
    );
    let restored = resumed.shared_state.unwrap();
    assert_eq!(state.workflow_invocations, restored.workflow_invocations);
    assert_eq!(state.verdicts, restored.verdicts);
    assert_eq!(f.worker.recorded_requests().await.len(), 1);
}

#[tokio::test]
async fn workflow_clock_also_bounds_the_initial_planner() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let planner = Arc::new(ScriptedMockModelClient::new().with_delay(Duration::from_secs(30)));
    let f = Fixture { planner, ..f };
    let (task, _, _) = f.start(
        nested_definition(),
        EffectiveBudget {
            total_wall_ms_limit: 350,
            ..EffectiveBudget::with_mode(BudgetMode::TotalTokens(200_000))
        },
    );
    let outcome = tokio::time::timeout(Duration::from_secs(5), finish(task))
        .await
        .unwrap();
    assert_eq!(outcome.abort_reason, Some(TurnAbortReason::BudgetExhausted));
    let state = outcome.shared_state.unwrap();
    assert!(state.workflow_invocations.is_empty() && state.budget.active_reservations.is_empty());
    assert!(!state.budget.exhaustion_events.is_empty());
}

#[tokio::test]
async fn a_change_during_synthesis_invalidates_the_independent_verdict() {
    let f = Fixture::new(false, 0, Duration::ZERO).await;
    let path = f.workspace.path().join("facts.txt");
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker.push_response(report("candidate", &[])).await;
    worker
        .push_fn(move |_| {
            std::fs::write(&path, "external change").unwrap();
            ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "no longer current")],
                usage: TokenUsage::default(),
            }
        })
        .await;
    let f = Fixture {
        worker,
        synthesize: true,
        ..f
    };
    let def = definition(
        json!([{"id":"inspect","role":"Investigator"}]),
        json!(["inspect"]),
    );
    let (task, _, _) = f.start(def, EffectiveBudget::default());
    let out = finish(task).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::VerificationFailed));
    assert!(out.final_message.is_none());
    let state = out.shared_state.unwrap();
    assert!(state.verdicts.last().unwrap().stale);
}

#[tokio::test]
async fn serialized_restart_between_groups_skips_the_completed_writer() {
    let f = Fixture::new(true, 0, Duration::ZERO).await;
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(ModelResponse {
            items: vec![ResponseItem::CustomToolCall {
                call_id: "first_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: facts.txt\n@@\n-observed fact\n+first worker\n*** End Patch".into(),
            }],
            usage: TokenUsage {
                total_tokens: 37,
                ..Default::default()
            },
        })
        .await;
    worker.push_response(report("first succeeded", &[])).await;
    let checkpoint_dir = f.runtime.path().join("checkpoints");
    let observed = Arc::new(std::sync::OnceLock::new());
    let capture = Arc::clone(&observed);
    worker
        .push_fn(move |_| {
            // Snapshot what a new process can actually read as writer two starts.
            let store = openo1_heraclitus::CheckpointStore::new(checkpoint_dir.clone()).unwrap();
            let (_, state) = store
                .load_latest::<openo1_heraclitus::SharedState>("workflow-test")
                .unwrap();
            capture.set(state).unwrap();
            report("second finished", &[])
        })
        .await;
    let f = Fixture { worker, ..f };
    let def = definition(
        json!([
            {"id":"first","role":"Implementer","objective":"STEP_X"},
            {"id":"second","role":"Implementer","objective":"STEP_Y"}
        ]),
        json!(["first", "second"]),
    );
    let (task, _, _) = f.start(def.clone(), EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(outcome.completed, "{:?}", outcome.abort_reason);
    let mut saved = observed.get().unwrap().clone();
    let root = &saved.workflow_invocations["wf_1"];
    assert_eq!(root.status, WorkflowStatus::Running);
    assert_eq!(root.steps.len(), 1);
    assert_eq!(root.steps[0].stage, "first");
    assert!(root.steps[0].output.is_some());
    assert!(saved.file_change_ledger.entries["facts.txt"].rollback_eligible);
    assert_eq!(saved.accumulated_usage.total_tokens, 37);
    assert!(saved.accumulated_tool_calls > 0);
    assert!(saved.active_route().unwrap().plan_nodes.iter().any(|node| {
        node.node_id == "wf_1_first_1"
            && node.status == openo1_heraclitus::PlanNodeStatus::Completed
    }));
    // Discard progress after this checkpoint. The second group did not write.
    saved.checkpoint_seq = outcome.shared_state.unwrap().checkpoint_seq + 1;
    let store = openo1_heraclitus::CheckpointStore::new(outcome.checkpoint_dir).unwrap();
    // This file never contributes to the workspace fingerprint. Rolling it
    // back must nevertheless invalidate the completed writer's output.
    let ignored = "target/first-output";
    std::fs::create_dir_all(f.workspace.path().join("target")).unwrap();
    std::fs::write(f.workspace.path().join(ignored), "after").unwrap();
    let artifacts =
        openo1_heraclitus::ArtifactStore::new(f.runtime.path().join("artifacts")).unwrap();
    saved
        .file_change_ledger
        .record_change(
            f.workspace.path(),
            ignored,
            Some(b"before"),
            Some(b"after"),
            &artifacts,
        )
        .unwrap();
    let meta = store
        .save(&saved.run_id, saved.checkpoint_seq, &saved)
        .unwrap();
    let count = f.worker.recorded_requests().await.len();
    let mut changed = def;
    changed["workflows"][0]["stages"][0]["objective"] = json!("changed in the same version");
    assert!(matches!(
        f.resume(Some(changed)).await,
        Err(ResumeError::InvalidWorkflow { .. })
    ));

    // Exercise a real CAS rollback of the first writer's checkpoint. Bind
    // the returned paths and digest exactly as the runtime would after review.
    let path = f.workspace.path().join("facts.txt");
    let accepted = std::fs::read(&path).unwrap();
    assert_eq!(accepted.as_slice(), b"first worker\n");
    let (rollback, snapshot) = HeraclitusEngine::rollback_with_ledger(
        f.workspace.path(),
        f.runtime.path(),
        &saved.run_id,
        None,
        Some(&["facts.txt".into()]),
        false,
        Some(meta.seq),
        None,
    )
    .unwrap();
    assert_eq!(snapshot.meta, meta);
    assert_eq!(rollback.restored_files, ["facts.txt"]);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "observed fact\n");
    let config = f.config(None, EffectiveBudget::default());
    let prepare = |rolled_back, allow_workspace_drift| {
        PreparedWorkResume::prepare(
            f.runtime.path(),
            &saved.run_id,
            &config,
            CheckpointBinding {
                seq: snapshot.meta.seq,
                sha256: Some(snapshot.meta.payload_sha256.clone()),
                rolled_back,
            },
            ResumeOptions {
                allow_workspace_drift,
                ..Default::default()
            },
        )
    };
    assert!(matches!(
        prepare(Vec::new(), false),
        Err(ResumeError::WorkspaceFingerprintDrift { .. })
    ));
    // A registered rollback explains the drift but cannot recreate the
    // missing stage output, even with explicit permission to accept drift.
    for allow in [false, true] {
        assert!(matches!(
            prepare(rollback.restored_files.clone(), allow),
            Err(ResumeError::InvalidWorkflow { .. })
        ));
    }
    assert_eq!(store.latest_meta(&saved.run_id).unwrap(), meta);
    assert_eq!(f.worker.recorded_requests().await.len(), count);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "observed fact\n");

    // Return to the original checkpoint and its matching workspace. The
    // old rollback receipt must not describe the restored bytes any more.
    std::fs::write(&path, &accepted).unwrap();
    assert!(matches!(
        prepare(rollback.restored_files, true),
        Err(ResumeError::WorkspaceFingerprintDrift { .. })
    ));
    let ignored_rollback = HeraclitusEngine::rollback_with_ledger(
        f.workspace.path(),
        f.runtime.path(),
        &saved.run_id,
        None,
        Some(&[ignored.into()]),
        false,
        Some(meta.seq),
        None,
    )
    .unwrap()
    .0;
    assert_eq!(
        ignored_rollback.new_workspace_fingerprint,
        saved.active_route().unwrap().latest_workspace_fingerprint
    );
    assert!(prepare(Vec::new(), false).is_ok());
    for allow in [false, true] {
        assert!(matches!(
            prepare(ignored_rollback.restored_files.clone(), allow),
            Err(ResumeError::InvalidWorkflow { .. })
        ));
    }
    std::fs::write(f.workspace.path().join(ignored), "after").unwrap();
    f.worker.push_response(report("second resumed", &[])).await;
    let outcome = f.resume(None).await.unwrap();
    assert!(outcome.completed, "{:?}", outcome.abort_reason);
    let state = outcome.shared_state.unwrap();
    assert!(state.budget.active_reservations.is_empty());
    assert_eq!(state.accumulated_usage.total_tokens, 37);
    let steps = &state.workflow_invocations["wf_1"].steps;
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0], saved.workflow_invocations["wf_1"].steps[0]);
    assert_eq!(steps[1].stage, "second");
    assert_eq!(std::fs::read(&path).unwrap(), accepted);
    assert_eq!(f.planner.recorded_requests().await.len(), 1);
    let requests = f.worker.recorded_requests().await;
    assert_eq!(requests.len(), count + 1);
    assert!(requests.last().unwrap().instructions.contains("STEP_Y"));
}

#[tokio::test]
async fn serialized_failure_keeps_prior_writes_and_external_files_for_review() {
    serialized_failure(false).await;
}

#[tokio::test]
async fn serialized_failure_still_requires_review_when_checkpoint_is_unavailable() {
    serialized_failure(true).await;
}

async fn serialized_failure(block_checkpoints: bool) {
    let f = Fixture::new(true, 0, Duration::ZERO).await;
    if block_checkpoints {
        std::fs::write(f.runtime.path().join("checkpoints"), "not a directory").unwrap();
    }
    let worker = Arc::new(ScriptedMockModelClient::new());
    worker
        .push_response(ModelResponse {
            items: vec![ResponseItem::CustomToolCall {
                call_id: "first_patch".into(),
                name: "apply_patch".into(),
                input: "*** Begin Patch\n*** Update File: facts.txt\n@@\n-observed fact\n+first worker\n*** End Patch".into(),
            }],
            usage: TokenUsage::default(),
        })
        .await;
    worker.push_response(report("first succeeded", &[])).await;
    let external = f.workspace.path().join("external.txt");
    worker
        .push_fn(move |_| {
            std::fs::write(&external, "user edit\n").unwrap();
            // Missing the required report makes the second stage fail.
            ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "no report")],
                usage: TokenUsage::default(),
            }
        })
        .await;
    let f = Fixture { worker, ..f };
    // Independent, overlapping writers on a non-Git workspace share one
    // serialized batch. A batch snapshot predates the first worker's patch.
    let workflow = definition(
        json!([
            {"id":"first","role":"Implementer","objective":"STEP_X"},
            {"id":"second","role":"Implementer","objective":"STEP_Y"}
        ]),
        json!(["first", "second"]),
    );
    let (task, mut events, _) = f.start(workflow, EffectiveBudget::default());
    let outcome = finish(task).await;
    assert!(!outcome.completed);
    assert!(outcome.workspace_review_required);
    assert_eq!(outcome.final_checkpoint.is_none(), block_checkpoints);
    let message = outcome.final_message.unwrap();
    assert!(message.contains("人工审阅"));
    assert_eq!(message.contains("检查点写入失败"), block_checkpoints);
    let mut warned = false;
    let mut terminated = false;
    while let Ok(event) = events.try_recv() {
        match event.msg {
            EventMsg::Warning { message: warning } if warning == message => warned = true,
            EventMsg::TurnAborted { .. } => {
                assert!(warned, "review warning must precede TurnAborted");
                terminated = true;
                break;
            }
            _ => {}
        }
    }
    assert!(terminated);
    assert_eq!(
        std::fs::read_to_string(f.workspace.path().join("facts.txt")).unwrap(),
        "first worker\n"
    );
    assert_eq!(
        std::fs::read_to_string(f.workspace.path().join("external.txt")).unwrap(),
        "user edit\n"
    );
    let state = outcome.shared_state.unwrap();
    assert!(state.file_change_ledger.entries.contains_key("facts.txt"));
    assert!(
        !state
            .file_change_ledger
            .entries
            .contains_key("external.txt")
    );
    assert!(state.budget.active_reservations.is_empty());
    let invocation = state.workflow_invocations.values().next().unwrap();
    assert_eq!(invocation.status, WorkflowStatus::Failed);
    assert_eq!(invocation.steps.len(), 1);
    assert_eq!(invocation.steps[0].stage, "first");
    assert!(state.negative_memory.iter().any(|entry| {
        entry.failure_kind == "workspace_review_required" && entry.artifact_id.is_some()
    }));
    assert_eq!(
        state.active_route().unwrap().latest_workspace_fingerprint,
        openo1_tools::WorkspaceCleanlinessSnapshot::capture(f.workspace.path())
            .unwrap()
            .fingerprint
    );
    if !block_checkpoints {
        let store = openo1_heraclitus::CheckpointStore::new(outcome.checkpoint_dir).unwrap();
        let (_, restored) = store
            .load_latest::<openo1_heraclitus::SharedState>("workflow-test")
            .unwrap();
        assert_eq!(state, restored);
        assert!(matches!(
            f.resume(Some(nested_definition())).await,
            Err(ResumeError::InvalidWorkflow { .. })
        ));
        let mut broken = restored.clone();
        broken.workflow_checkpoint = None;
        broken.checkpoint_seq += 1;
        store
            .save(&broken.run_id, broken.checkpoint_seq, &broken)
            .unwrap();
        assert!(matches!(
            f.resume(None).await,
            Err(ResumeError::InvalidWorkflow { .. })
        ));
        let mut damaged = restored.clone();
        damaged
            .workflow_invocations
            .get_mut("wf_1")
            .unwrap()
            .steps
            .clear();
        assert!(matches!(
            WorkCheckpoint::Orchestrated(Box::new(damaged)).resume_workflow(),
            Err(ResumeError::InvalidWorkflow { .. })
        ));
        let mut saved = restored;
        saved.checkpoint_seq += 2;
        store
            .save(&saved.run_id, saved.checkpoint_seq, &saved)
            .unwrap();
        let requests_before = f.worker.recorded_requests().await.len();
        let diff =
            HeraclitusEngine::inspect_work_diff(f.runtime.path(), &saved.run_id, None).unwrap();
        assert!(diff.workspace_review_required);
        assert_eq!(diff.checkpoint_seq, Some(saved.checkpoint_seq));
        let reviewed = ReviewedCheckpoint {
            work_id: diff.work_id,
            seq: diff.checkpoint_seq.unwrap(),
            sha256: diff.checkpoint_sha256.unwrap(),
        };
        let options = |review| ResumeOptions {
            reviewed_checkpoint: Some(review),
            ..Default::default()
        };
        assert!(matches!(
            f.resume(None).await,
            Err(ResumeError::WorkspaceReviewRequired)
        ));
        for invalid in [
            ReviewedCheckpoint {
                seq: reviewed.seq - 1,
                ..reviewed.clone()
            },
            ReviewedCheckpoint {
                sha256: "ab".repeat(32),
                ..reviewed.clone()
            },
            ReviewedCheckpoint {
                work_id: "another-work".into(),
                ..reviewed.clone()
            },
        ] {
            assert!(matches!(
                f.resume_checked(None, options(invalid)).await,
                Err(ResumeError::CheckpointChanged)
            ));
        }
        assert_eq!(f.worker.recorded_requests().await.len(), requests_before);
        f.worker.push_response(report("second restored", &[])).await;
        let resumed = f.resume_checked(None, options(reviewed)).await.unwrap();
        assert!(!resumed.workspace_review_required);
        assert!(
            !resumed
                .shared_state
                .as_ref()
                .unwrap()
                .workspace_review_required
        );
        assert!(resumed.completed, "{:?}", resumed.abort_reason);
        let after = resumed.shared_state.unwrap();
        assert_eq!(after.workflow_invocations.len(), 1);
        let continued = &after.workflow_invocations[&invocation.id];
        assert_eq!(continued.status, WorkflowStatus::Completed);
        assert_eq!(continued.steps.len(), 2);
        assert_eq!(continued.steps[0], invocation.steps[0]);
        assert_eq!(continued.steps[1].stage, "second");
        assert_eq!(f.planner.recorded_requests().await.len(), 1);
        let requests = f.worker.recorded_requests().await;
        assert_eq!(requests.len(), requests_before + 1);
        assert!(requests.last().unwrap().instructions.contains("STEP_Y"));
        assert_eq!(
            std::fs::read_to_string(f.workspace.path().join("facts.txt")).unwrap(),
            "first worker\n"
        );
        assert_eq!(
            std::fs::read_to_string(f.workspace.path().join("external.txt")).unwrap(),
            "user edit\n"
        );
    }
}
