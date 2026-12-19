//! Test the scheduler above the merge gate, using only disposable Git repositories.
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use openo1_core::{
    ApprovalBroker, DeltaCallback, ModelClient, ModelError, ModelRequest, ModelResponse,
    ScriptedMockModelClient,
};
use openo1_heraclitus::{
    ArtifactStore, CheckpointStore, HeraclitusEngine, HeraclitusEngineConfig, ModelRouter,
    OrchestrationPhase, PlanNodeStatus, SharedState, WorkExecutionTier, WorkerArchetype,
    WorkflowRuntime, WorkflowStatus,
};
use openo1_protocol::{ApprovalPolicy, EventMsg, OrchestrationProfileKind, ResponseItem, Role};
use openo1_tools::{
    SessionApprovals, WorkspaceCleanlinessSnapshot, WorkspaceLockManager, sha256_hex,
};
use serde_json::{Value, json};
use tokio::sync::{Barrier, mpsc};
use tokio_util::sync::CancellationToken;

fn git(root: &Path, args: &[&str]) -> Vec<u8> {
    let out = Command::new("git")
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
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

fn call(id: &str, name: &str, args: Value) -> ModelResponse {
    ModelResponse {
        items: vec![ResponseItem::FunctionCall {
            call_id: id.into(),
            name: name.into(),
            arguments: args.to_string(),
        }],
        ..Default::default()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Case {
    WorkflowConflict,
    WorkflowMissingSecondReport,
    WorkflowConflictingEvidence,
    ProConflict,
    ProMissingReports,
    ProConflictingBlockers,
}

impl Case {
    fn workflow(self) -> bool {
        matches!(
            self,
            Self::WorkflowConflict
                | Self::WorkflowMissingSecondReport
                | Self::WorkflowConflictingEvidence
        )
    }
}

struct Writers {
    case: Case,
    primary: PathBuf,
    patched: Barrier,
}

#[async_trait::async_trait]
impl ModelClient for Writers {
    async fn generate(
        &self,
        req: ModelRequest,
        _: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        // Route by objective, never by which concurrent task won a race.
        let writer = match req
            .instructions
            .split_once("Objective: ")
            .and_then(|(_, s)| s.lines().next())
        {
            Some("WRITE_FIRST") => "first",
            Some("WRITE_SECOND") => "second",
            _ => return Err(ModelError::Parse("unexpected worker objective".into())),
        };
        let patch_id = format!("patch_{writer}");
        let patched = req.input.iter().any(|item| {
            matches!(item,
                ResponseItem::CustomToolCallOutput { call_id, .. }
                | ResponseItem::FunctionCallOutput { call_id, .. } if call_id == &patch_id
            )
        });
        if !patched {
            return Ok(ModelResponse {
                items: vec![ResponseItem::CustomToolCall {
                    call_id: patch_id,
                    name: "apply_patch".into(),
                    input: format!(
                        "*** Begin Patch\n*** Update File: shared.txt\n@@\n-base\n+{writer}\n*** End Patch"
                    ),
                }],
                ..Default::default()
            });
        }

        // Both real tool calls must finish in isolation before either worker
        // can submit a report. A serialized fallback cannot pass this barrier.
        assert_eq!(fs::read(&self.primary).unwrap(), b"base\n");
        tokio::select! {
            _ = cancel.cancelled() => return Err(ModelError::Cancelled),
            _ = self.patched.wait() => {}
        }
        if self.case == Case::ProMissingReports
            || (self.case == Case::WorkflowMissingSecondReport && writer == "second")
        {
            return Ok(ModelResponse {
                items: vec![ResponseItem::message(
                    Role::Assistant,
                    "Done without a report",
                )],
                ..Default::default()
            });
        }
        let mut args = json!({"summary":writer, "remaining_gaps":[]});
        if self.case == Case::ProConflictingBlockers {
            args["blockers"] = json!([{
                "blocker_id": "conflict", "route_id": "route_main", "description": "missing tests",
                "severity": if writer == "first" { "critical" } else { "low" },
                "resolved": false
            }]);
        }
        if self.case == Case::WorkflowConflictingEvidence {
            args["evidence"] = json!([{
                "evidence_id": "conflict", "summary": writer,
                "kind": {"kind":"file_line_citation", "path":"shared.txt",
                         "start_line":1, "end_line":1, "excerpt_sha256":sha256_hex(writer.as_bytes())}
            }]);
        }
        Ok(call(
            &format!("report_{writer}"),
            "submit_worker_report",
            args,
        ))
    }
}

async fn run(case: Case) {
    let repo = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let root = repo.path();
    let primary = root.join("shared.txt");
    git(root, &["init"]);
    git(root, &["config", "core.autocrlf", "false"]);
    fs::write(&primary, b"base\n").unwrap();
    git(root, &["add", "shared.txt"]);
    git(root, &["commit", "-m", "baseline"]);
    let trees = git(root, &["worktree", "list", "--porcelain"]);
    let index = git(root, &["ls-files", "--stage"]);

    let planner = Arc::new(ScriptedMockModelClient::new());
    planner.push_response(call("map", "submit_problem_map", json!({
        "objectives":["Implement two alternatives"], "unknowns":[],
        "hypotheses":["first", "second"], "evidence_needs":["patches"],
        "independent_branches":[
            {"branch_id":"first","title":"First","objective":"WRITE_FIRST","archetype":"implementer","target_paths":["shared.txt"]},
            {"branch_id":"second","title":"Second","objective":"WRITE_SECOND","archetype":"implementer","target_paths":["shared.txt"]}
        ],
        "verification_needs":["test the result"], "risks":["overlapping writes"]
    }))).await;
    let writers = Arc::new(Writers {
        case,
        primary: primary.clone(),
        patched: Barrier::new(2),
    });
    let router = ModelRouter::single_default(writers, "mock").with_client_override(
        WorkerArchetype::Planner,
        None,
        planner,
        None,
        None,
        None,
    );
    let mut config = HeraclitusEngineConfig::new(root.to_owned(), root.to_owned());
    config.runtime_dir = Some(runtime.path().to_owned());
    config.execution_tier = WorkExecutionTier::Pro;
    config.approval_policy = ApprovalPolicy::Never;
    config.use_llm_synthesizer = false;
    if case.workflow() {
        let definition = json!({
            "entry":{"id":"root","version":1},
            "workflows":[{"id":"root","version":1,"stages":[
                {"id":"first","role":"Implementer","objective":"WRITE_FIRST"},
                {"id":"second","role":"Implementer","objective":"WRITE_SECOND"}
            ], "outputs":["first","second"]}]
        });
        config.workflow = Some(Arc::new(
            WorkflowRuntime::from_json(&definition.to_string()).unwrap(),
        ));
    }
    let engine = HeraclitusEngine::new(
        config,
        Arc::new(router),
        Arc::new(WorkspaceLockManager::new()),
        Arc::new(SessionApprovals::new()),
        Arc::new(ApprovalBroker::new()),
    );
    let (tx, mut events) = mpsc::unbounded_channel();
    let (_control, rx) = mpsc::unbounded_channel();
    let outcome = tokio::time::timeout(
        Duration::from_secs(30),
        engine.run(
            "merge-test".into(),
            "Implement and test parallel changes to shared.txt".into(),
            OrchestrationProfileKind::Pro,
            tx,
            rx,
            CancellationToken::new(),
        ),
    )
    .await
    .expect("parallel Git workers failed to finish");

    let review = matches!(case, Case::WorkflowConflict | Case::ProConflict);
    assert!(!outcome.completed);
    assert_eq!(
        outcome.workspace_review_required, review,
        "{:?}",
        outcome.final_message
    );
    let state = outcome.shared_state.as_ref().unwrap();
    assert_eq!(state.phase, OrchestrationPhase::Aborted);
    assert!(state.final_candidate.is_none());
    assert!(state.verdicts.is_empty());
    assert!(state.budget.active_reservations.is_empty());
    let route = state.active_route().unwrap();
    assert_eq!(route.plan_nodes.len(), 2);
    assert!(
        route
            .plan_nodes
            .iter()
            .all(|n| n.status == PlanNodeStatus::Failed)
    );
    for id in ["patch_first", "patch_second"] {
        assert!(
            state
                .runtime_receipts
                .values()
                .any(|r| r.tool_name == "apply_patch" && r.call_id == id && r.success),
            "missing successful {id}: {:?}",
            state.runtime_receipts
        );
    }
    assert!(
        state.reports.is_empty(),
        "a partial group contaminated the next round"
    );
    assert!(!state.blockers.contains_key("conflict"));
    assert!(!state.evidence.contains_key("conflict"));
    if case.workflow() {
        let invocation = state.workflow_invocations.values().next().unwrap();
        assert_eq!(invocation.status, WorkflowStatus::Failed);
        assert!(invocation.steps.is_empty(), "failed group accepted a stage");
        assert!(invocation.output.is_none());
    }

    let mut warned = false;
    let mut rejected_conflict = false;
    let mut aborted = 0;
    while let Ok(event) = events.try_recv() {
        match event.msg {
            EventMsg::Error { message } if message.contains("ID 'conflict'") => {
                rejected_conflict = true;
            }
            EventMsg::Warning { message } if Some(&message) == outcome.final_message.as_ref() => {
                warned = true;
            }
            EventMsg::TurnAborted { turn_id, reason } if turn_id == "merge-test" => {
                assert_eq!(warned, review);
                assert_eq!(Some(reason), outcome.abort_reason);
                aborted += 1;
            }
            EventMsg::TurnComplete { turn_id, .. } if turn_id == "merge-test" => {
                panic!("false success")
            }
            _ => {}
        }
    }
    assert_eq!(aborted, 1);
    if matches!(
        case,
        Case::ProConflictingBlockers | Case::WorkflowConflictingEvidence
    ) {
        assert!(
            rejected_conflict,
            "did not observe the intended record conflict: {:?}",
            outcome.final_message
        );
    }
    assert_eq!(git(root, &["worktree", "list", "--porcelain"]), trees);
    assert_eq!(git(root, &["ls-files", "--stage"]), index);
    let actual = WorkspaceCleanlinessSnapshot::capture_verified(root).unwrap();
    assert_eq!(route.latest_workspace_fingerprint, actual.fingerprint);
    assert_eq!(outcome.file_change_ledger, state.file_change_ledger);
    let store = CheckpointStore::new(outcome.checkpoint_dir).unwrap();
    let (seq, persisted) = store.load_latest::<SharedState>("merge-test").unwrap();
    assert_eq!(seq, outcome.final_checkpoint.unwrap().seq);
    assert_eq!(&persisted, state);

    if review {
        assert_eq!(fs::read(&primary).unwrap(), b"first\n");
        let ledger = &state.file_change_ledger;
        assert_eq!(ledger.touched_paths(), ["shared.txt"]);
        let change = &ledger.entries["shared.txt"];
        assert!(change.rollback_eligible);
        assert_eq!(change.before_sha256, Some(sha256_hex(b"base\n")));
        assert_eq!(change.after_sha256, Some(sha256_hex(b"first\n")));
        let artifacts = ArtifactStore::new(outcome.artifact_dir).unwrap();
        let diff = |kind: &str| {
            let item = state
                .negative_memory
                .iter()
                .find(|m| m.failure_kind == kind)
                .unwrap();
            artifacts
                .read_text(item.artifact_id.as_deref().unwrap())
                .unwrap()
        };
        let applied = diff("workspace_review_required");
        let rejected = diff("merge_conflict");
        assert!(
            applied.contains("+first") && !applied.contains("+second"),
            "{applied}"
        );
        assert!(
            rejected.contains("+second") && !rejected.contains("+first"),
            "{rejected}"
        );
        assert!(!rejected.contains("<<<<<<<"));
    } else {
        assert_eq!(fs::read(&primary).unwrap(), b"base\n");
        assert!(state.file_change_ledger.is_empty());
        assert!(route.diff_artifact_ids.is_empty());
    }
}

#[tokio::test]
async fn workflow_second_merge_conflict_keeps_first_edit_for_review() {
    run(Case::WorkflowConflict).await;
}

#[tokio::test]
async fn workflow_missing_report_prevents_publishing_either_worktree() {
    run(Case::WorkflowMissingSecondReport).await;
}

#[tokio::test]
async fn pro_second_conflict_keeps_first_edit_without_accepting_either_report() {
    run(Case::ProConflict).await;
}

#[tokio::test]
async fn pro_unreported_writers_do_not_publish_or_complete_their_nodes() {
    run(Case::ProMissingReports).await;
}

#[tokio::test]
async fn pro_conflicting_blockers_reject_both_reports_before_any_merge() {
    run(Case::ProConflictingBlockers).await;
}

#[tokio::test]
async fn workflow_conflicting_evidence_rejects_both_stages_before_any_merge() {
    run(Case::WorkflowConflictingEvidence).await;
}
