use std::sync::{Arc, Mutex};
use std::time::Duration;

use openo1_core::{
    ApprovalBroker, DeltaCallback, ModelClient, ModelError, ModelRequest, ModelResponse,
};
use openo1_heraclitus::{
    CheckpointBinding, HeraclitusEngine, HeraclitusEngineConfig, ModelRouter, ResumeCheckpoint,
    ResumeError, ResumeOptions, SwarmStore, WorkExecutionTier, WorkInjection, WorkerArchetype,
};
use openo1_protocol::{
    ApprovalPolicy, EventMsg, OrchestrationProfileKind, ResponseItem, Role, SwarmBoard,
    SwarmMemberStatus, SwarmPhase, SwarmPost, SwarmPostKind, SwarmState, TurnAbortReason,
};
use openo1_tools::{SessionApprovals, WorkspaceLockManager, sha256_hex};
use serde_json::{Value, json};
use tokio::sync::{Notify, mpsc};
use tokio_util::sync::CancellationToken;

const WORK: &str = "swarm-round-trip";
const INJECTION_ID: &str = "beta-only";
const PRIVATE: &str = "beta-private-check-2841";
const QUESTION: &str = "What is the measured temperature?";
const ALPHA: &str = "limit = 20";
const BETA: &str = "measured = 16";
const VERIFIED: &str = "Both source files independently checked";
const ANSWER: &str = "The measured temperature is 4 degrees below the limit.";

#[derive(Default)]
struct Store {
    current: Mutex<Option<SwarmBoard>>,
    alpha_parked: Notify,
}

#[async_trait::async_trait]
impl SwarmStore for Store {
    async fn publish(&self, state: &SwarmState, posts: &[SwarmPost]) -> Result<(), String> {
        assert_eq!(state.work_id, WORK);
        assert!(
            !serde_json::to_string(&(state, posts))
                .unwrap()
                .contains(PRIVATE)
        );
        let mut current = self.current.lock().unwrap();
        let board = current.get_or_insert_with(|| SwarmBoard {
            state: SwarmState::empty(WORK.into()),
            posts: Vec::new(),
            next_before: None,
        });
        assert_eq!(state.revision, board.state.revision + 1);
        for post in posts {
            assert_eq!(post.seq, board.posts.len() as u64 + 1);
            board.posts.push(post.clone());
        }
        assert_eq!(state.head_seq, board.posts.len() as u64);
        board.state = state.clone();
        if state
            .members
            .iter()
            .any(|m| m.name == "alpha" && m.status == SwarmMemberStatus::Waiting)
        {
            self.alpha_parked.notify_one();
        }
        Ok(())
    }

    async fn load(&self, work_id: &str) -> Result<Option<SwarmBoard>, String> {
        assert_eq!(work_id, WORK);
        Ok(self.current.lock().unwrap().clone())
    }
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

fn output<'a>(req: &'a ModelRequest, id: &str) -> Option<&'a str> {
    req.input.iter().find_map(|item| match item {
        ResponseItem::FunctionCallOutput { call_id, output } if call_id == id => {
            assert_eq!(output.success, Some(true), "{id}: {}", output.content);
            Some(output.content.as_str())
        }
        _ => None,
    })
}

fn user_messages(req: &ModelRequest) -> impl Iterator<Item = String> + '_ {
    req.input
        .iter()
        .filter(|item| {
            matches!(
                item,
                ResponseItem::Message {
                    role: Role::User,
                    ..
                }
            )
        })
        .filter_map(ResponseItem::message_text)
}

fn read(id: &str, source: &str) -> ModelResponse {
    call(
        id,
        "read_file",
        json!({"file_path":format!("{source}.txt")}),
    )
}

fn receipt<'a>(req: &'a ModelRequest, id: &str, excerpt: &str) -> &'a str {
    let result = output(req, id).unwrap();
    assert!(result.contains(excerpt), "{result}");
    result
        .split_once("[runtime_receipt_id: ")
        .unwrap()
        .1
        .split_once(']')
        .unwrap()
        .0
}

fn report(req: &ModelRequest, id: &str, excerpt: &str) -> ModelResponse {
    let source = receipt(req, id, excerpt);
    call(
        &format!("report_{id}"),
        "submit_worker_report",
        json!({
            "summary":excerpt, "remaining_gaps":[], "receipt_ids":[source],
            "evidence":[{
                "evidence_id":format!("source_{id}"), "receipt_id":source, "summary":excerpt,
                "kind":{"kind":"file_line_citation","path":format!("{id}.txt"),
                        "start_line":1,"end_line":1,"excerpt_sha256":sha256_hex(excerpt.as_bytes())}
            }]
        }),
    )
}

fn posts(text: &str) -> Vec<SwarmPost> {
    #[derive(serde::Deserialize)]
    struct Page {
        posts: Vec<SwarmPost>,
    }
    let payload = text
        .split_once("\n[runtime_receipt_id:")
        .map_or(text, |(body, _)| body);
    serde_json::from_str::<Page>(payload).unwrap().posts
}

fn verify(req: &ModelRequest) -> ModelResponse {
    for (id, source) in [("verify_limit", "alpha"), ("verify_measured", "beta")] {
        if output(req, id).is_none() {
            return read(id, source);
        }
    }
    let context = &req.instructions;
    assert!(context.contains(ALPHA) && context.contains(BETA));
    let fp = context
        .split_once("verified_workspace_fingerprint='")
        .unwrap()
        .1
        .split_once('\'')
        .unwrap()
        .0;
    assert!(!fp.is_empty());
    call(
        "verification",
        "submit_verification_verdict",
        json!({
            "passed":true, "score_bps":10000, "workspace_remained_clean":true,
            "verified_workspace_fingerprint":fp, "summary":VERIFIED,
            "checked_criteria":["explicit_primary_goal"], "missing_criteria":[],
            "receipt_ids":[receipt(req, "verify_limit", ALPHA),receipt(req, "verify_measured", BETA)]
        }),
    )
}

struct Team {
    store: Arc<Store>,
    inject: mpsc::UnboundedSender<WorkInjection>,
    beta_started: Notify,
    interrupt: Option<CancellationToken>,
}

impl Team {
    async fn alpha(
        &self,
        req: &ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        if output(req, "ask").is_none() {
            tokio::select! {
                _ = cancel.cancelled() => return Err(ModelError::Cancelled),
                _ = self.beta_started.notified() => {}
            }
            return Ok(call(
                "ask",
                "swarm_post",
                json!({
                    "kind":"question", "recipients":["beta"], "body":QUESTION
                }),
            ));
        }
        let inbox: Vec<_> = user_messages(req)
            .filter(|text| text.starts_with("[Swarm inbox"))
            .flat_map(|text| posts(&text[text.find('{').unwrap()..]))
            .collect();
        assert!(inbox.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        if !inbox
            .iter()
            .any(|p| p.sender == "beta" && p.body == BETA && p.recipients == ["alpha"])
        {
            assert!(output(req, "park").is_none(), "resumed without reply");
            return Ok(call("park", "swarm_wait", json!({})));
        }
        if output(req, "alpha").is_none() {
            return Ok(read("alpha", "alpha"));
        }
        Ok(report(req, "alpha", ALPHA))
    }

    async fn beta(
        &self,
        req: &ModelRequest,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let Some(page) = output(req, "board") else {
            let guidance = WorkInjection {
                injection_id: Some(INJECTION_ID.into()),
                target_worker_id: Some("beta".into()),
                message: PRIVATE.into(),
                artifact_ids: Vec::new(),
                external_ref_ids: Vec::new(),
            };
            self.inject.send(guidance.clone()).unwrap();
            self.inject.send(guidance).unwrap();
            self.beta_started.notify_one();
            // Reply only after the wait has actually reached the durable projection.
            tokio::select! {
                _ = cancel.cancelled() => return Err(ModelError::Cancelled),
                _ = self.store.alpha_parked.notified() => {}
            }
            return Ok(call("board", "swarm_read", json!({"since":0, "limit":20})));
        };
        let question = posts(page)
            .into_iter()
            .find(|p| {
                p.kind == SwarmPostKind::Question && p.sender == "alpha" && p.body == QUESTION
            })
            .expect("missing question in shared history");
        assert_eq!(question.recipients, ["beta"]);
        if output(req, "beta").is_none() {
            assert_eq!(
                user_messages(req)
                    .map(|s| s.matches(PRIVATE).count())
                    .sum::<usize>(),
                1
            );
            return Ok(read("beta", "beta"));
        }
        if output(req, "reply").is_none() {
            receipt(req, "beta", BETA);
            return Ok(call(
                "reply",
                "swarm_post",
                json!({
                    "kind":"message","recipients":["alpha"],"reply_to":question.seq,"body":BETA
                }),
            ));
        }
        Ok(report(req, "beta", BETA))
    }
}

#[async_trait::async_trait]
impl ModelClient for Team {
    async fn generate(
        &self,
        req: ModelRequest,
        _: Option<DeltaCallback>,
        cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let has = |name: &str| req.tools.iter().any(|t| t.name() == name);
        let objective = req
            .instructions
            .split_once("Objective: ")
            .and_then(|(_, s)| s.lines().next());
        if objective != Some("READ_BETA") {
            assert!(!req.instructions.contains(PRIVATE));
            assert!(!serde_json::to_string(&req.input).unwrap().contains(PRIVATE));
        }
        if let Some(stop) = &self.interrupt {
            if stop.is_cancelled() {
                assert!(
                    matches!(req.model.as_str(), "verifier" | "synthesizer"),
                    "resume unnecessarily reran {}",
                    req.model
                );
            } else if req.model == "verifier" && output(&req, "verify_limit").is_some() {
                stop.cancel();
                return Err(ModelError::Cancelled);
            }
        }
        match req.model.as_str() {
            "planner" => {
                assert!(has("submit_problem_map"));
                Ok(call(
                    "map",
                    "submit_problem_map",
                    json!({
                        "objectives":["Compare the temperature and the limit"], "unknowns":["actual temperature"],
                        "hypotheses":["below limit","above limit"], "evidence_needs":["both files"],
                        "independent_branches":[
                            {"branch_id":"alpha","title":"Limit","objective":"READ_ALPHA","archetype":"investigator","target_paths":[]},
                            {"branch_id":"beta","title":"Measured","objective":"READ_BETA","archetype":"investigator","target_paths":[]}
                        ],
                        "verification_needs":["check both readings independently"], "risks":["stale data"]
                    }),
                ))
            }
            "verifier" => {
                assert!(has("submit_verification_verdict") && !has("swarm_post"));
                Ok(verify(&req))
            }
            "synthesizer" => {
                assert!(req.instructions.contains(VERIFIED));
                Ok(ModelResponse {
                    items: vec![ResponseItem::message(Role::Assistant, ANSWER)],
                    ..Default::default()
                })
            }
            _ => {
                for name in [
                    "swarm_post",
                    "swarm_read",
                    "swarm_wait",
                    "submit_worker_report",
                ] {
                    assert!(has(name), "missing {name} for {objective:?}");
                }
                match objective {
                    Some("READ_ALPHA") => self.alpha(&req, cancel).await,
                    Some("READ_BETA") => self.beta(&req, cancel).await,
                    other => panic!("unexpected Swarm worker objective {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn swarm_reads_waits_replies_verifies_and_keeps_targeted_guidance_private() {
    run(false).await;
}

#[tokio::test]
async fn interrupted_review_resumes_without_replaying_briefs_or_accepted_work() {
    run(true).await;
}

async fn run(interrupt_review: bool) {
    let workspace = tempfile::tempdir().unwrap();
    let runtime = tempfile::tempdir().unwrap();
    let root = workspace.path();
    for (name, value) in [("alpha.txt", ALPHA), ("beta.txt", BETA)] {
        std::fs::write(root.join(name), format!("{value}\n")).unwrap();
    }
    let store = Arc::new(Store::default());
    let (inject, injections) = mpsc::unbounded_channel();
    let cancel = CancellationToken::new();
    let team = Arc::new(Team {
        store: store.clone(),
        inject,
        beta_started: Notify::new(),
        interrupt: interrupt_review.then(|| cancel.clone()),
    });
    let mut router = ModelRouter::single_default(team.clone(), "investigator");
    for (role, model) in [
        (WorkerArchetype::Planner, "planner"),
        (WorkerArchetype::Verifier, "verifier"),
        (WorkerArchetype::Synthesizer, "synthesizer"),
    ] {
        router =
            router.with_client_override(role, None, team.clone(), Some(model.into()), None, None);
    }
    let mut config = HeraclitusEngineConfig::new(root.to_owned(), root.to_owned());
    config.runtime_dir = Some(runtime.path().to_owned());
    config.execution_tier = WorkExecutionTier::Swarm;
    config.swarm_store = Some(store.clone());
    config.max_concurrent_agents = Some(2);
    config.approval_policy = ApprovalPolicy::Never;
    let router = Arc::new(router);
    let engine = || {
        HeraclitusEngine::new(
            config.clone(),
            router.clone(),
            Arc::new(WorkspaceLockManager::new()),
            Arc::new(SessionApprovals::new()),
            Arc::new(ApprovalBroker::new()),
        )
    };
    let (tx, mut events) = mpsc::unbounded_channel();
    let (_control, rx) = mpsc::unbounded_channel();
    let mut outcome = tokio::time::timeout(
        Duration::from_secs(20),
        engine().run_with_inject(
            WORK.into(),
            "Compare alpha.txt and beta.txt in parallel and report the margin.".into(),
            OrchestrationProfileKind::Swarm,
            tx.clone(),
            rx,
            Some(injections),
            cancel,
        ),
    )
    .await
    .expect("Swarm handoff stalled");
    if interrupt_review {
        assert_eq!(outcome.abort_reason, Some(TurnAbortReason::Interrupted));
        assert!(outcome.final_checkpoint.as_ref().unwrap().path.is_file());
        let read = |tier| {
            ResumeCheckpoint::load(runtime.path(), WORK, tier, &CheckpointBinding::default())
        };
        assert!(matches!(
            read(WorkExecutionTier::Standard),
            Err(ResumeError::CheckpointChanged)
        ));
        assert_eq!(
            read(WorkExecutionTier::Auto).unwrap().profile(),
            OrchestrationProfileKind::Swarm
        );
        let interrupted = outcome.shared_state.take().unwrap();
        assert_eq!(interrupted.reports.len(), 2);
        assert!(interrupted.verdicts.is_empty());
        let partial_read = interrupted
            .runtime_receipts
            .values()
            .find(|receipt| receipt.call_id == "verify_limit" && receipt.success)
            .unwrap();
        let before = store.load(WORK).await.unwrap().unwrap();
        assert_eq!(before.state.phase, SwarmPhase::Cancelled);
        assert!(before.state.members.iter().all(|m| m.worker_id.is_none()));

        let (_control, rx) = mpsc::unbounded_channel();
        outcome = tokio::time::timeout(
            Duration::from_secs(20),
            engine().resume_from_checkpoint(
                WORK.into(),
                ResumeOptions::default(),
                tx,
                rx,
                CancellationToken::new(),
            ),
        )
        .await
        .expect("Swarm resume stalled")
        .unwrap();
        let resumed = outcome.shared_state.as_ref().unwrap();
        assert_eq!(resumed.reports, interrupted.reports);
        assert!(
            resumed
                .verdicts
                .iter()
                .all(|v| !v.receipt_ids.contains(&partial_read.receipt_id))
        );
        let after = store.load(WORK).await.unwrap().unwrap();
        assert!(after.posts.starts_with(&before.posts));
        assert_eq!(
            after
                .posts
                .iter()
                .filter(|p| p.kind == SwarmPostKind::Brief)
                .count(),
            2
        );
    }
    let warnings: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
        .filter_map(|evt| match evt.msg {
            EventMsg::WorkerLifecycle {
                summary: Some(public),
                ..
            } => {
                for internal in [
                    "submit_problem_map",
                    "submit_worker_report",
                    "submit_verification_verdict",
                    "verified_workspace_fingerprint",
                    PRIVATE,
                ] {
                    assert!(
                        !public.contains(internal),
                        "worker event exposed a private instruction"
                    );
                }
                None
            }
            EventMsg::Warning { message } | EventMsg::Error { message } => Some(message),
            _ => None,
        })
        .collect();
    assert!(
        outcome.completed,
        "{:?} {:?} {:?}",
        outcome.abort_reason, outcome.final_message, warnings
    );
    assert_eq!(outcome.final_message.as_deref(), Some(ANSWER));
    let state = outcome.shared_state.unwrap();
    assert_eq!(state.consumed_injection_ids, [INJECTION_ID]);
    assert_eq!(state.reports.len(), 2);
    let verdict = state
        .latest_valid_verdict_for(&state.active_route_id)
        .unwrap();
    assert!(verdict.passed && verdict.workspace_remained_clean);
    assert_eq!(verdict.summary, VERIFIED);
    for (worker, review_call) in [("alpha", "verify_limit"), ("beta", "verify_measured")] {
        let source = &state.evidence[&format!("source_{worker}")];
        let read_id = source.receipt_id.as_ref().unwrap();
        let read = &state.runtime_receipts[read_id];
        assert!(read.success && read.tool_name == "read_file" && read.call_id == worker);
        assert!(verdict.evidence_ids.contains(&source.evidence_id));
        assert!(verdict.receipt_ids.contains(read_id));
        assert_ne!(read.worker_id, verdict.verifier_id);
        assert!(verdict.receipt_ids.iter().any(|id| {
            let check = &state.runtime_receipts[id];
            check.worker_id == verdict.verifier_id && check.call_id == review_call && check.success
        }));
    }
    let board = store.load(WORK).await.unwrap().unwrap();
    assert_eq!(board.state.phase, SwarmPhase::Completed);
    assert!(board.state.members.iter().all(|m| m.worker_id.is_none()));
    let question = board.posts.iter().find(|p| p.body == QUESTION).unwrap();
    let replies: Vec<_> = board
        .posts
        .iter()
        .filter(|p| p.sender == "beta" && p.reply_to == Some(question.seq))
        .collect();
    assert_eq!(replies.len(), 1);
    assert_eq!(replies[0].body, BETA);
    assert_eq!(replies[0].recipients, ["alpha"]);
    assert!(
        board
            .state
            .members
            .iter()
            .any(|m| m.name == "alpha" && m.last_read_seq >= replies[0].seq)
    );
    for (from, to) in [("alpha", "beta"), ("beta", "alpha")] {
        assert!(
            board
                .state
                .edges
                .iter()
                .any(|edge| edge.from == from && edge.to == to && edge.count == 1)
        );
    }
    use SwarmPostKind::{Final, Report, Review};
    let delivery: Vec<_> = board
        .posts
        .iter()
        .filter(|p| matches!(p.kind, Report | Review | Final))
        .collect();
    assert_eq!(
        delivery.iter().map(|p| p.kind).collect::<Vec<_>>(),
        [Report, Report, Review, Final]
    );
    assert_eq!(delivery[2].sender, "verifier");
    assert!(delivery[2].body.contains(VERIFIED));
    assert_eq!(delivery[3].sender, "coordinator");
    assert_eq!(delivery[3].body, ANSWER);
    if !interrupt_review {
        let (events, _) = mpsc::unbounded_channel();
        let (_, controls) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        stop.cancel();
        let duplicate = engine()
            .run(
                WORK.into(),
                "unrelated task".into(),
                OrchestrationProfileKind::Swarm,
                events,
                controls,
                stop,
            )
            .await;
        assert_eq!(duplicate.abort_reason, Some(TurnAbortReason::Error));
        assert_eq!(store.load(WORK).await.unwrap().unwrap(), board);
        assert!(matches!(
            ResumeCheckpoint::load(
                runtime.path(),
                WORK,
                WorkExecutionTier::Swarm,
                &CheckpointBinding::default()
            ),
            Err(ResumeError::AlreadyCompleted { .. })
        ));
    }
}
