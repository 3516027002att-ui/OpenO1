use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use openo1_core::{
    DeltaCallback, ModelClient, ModelError, ModelRequest, ModelResponse, ScriptedMockModelClient,
};
use openo1_heraclitus::{
    HeraclitusEngine, HeraclitusEngineConfig, ModelRouter, WorkExecutionTier, WorkInjection,
};
use openo1_protocol::{
    CapabilityPolicy, EventMsg, OrchestrationProfileKind, ResponseItem, Role, TimelineTextRole,
    TokenUsage,
};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn loop_call(id: &str, args: serde_json::Value) -> ResponseItem {
    ResponseItem::FunctionCall {
        call_id: id.into(),
        name: "loop".into(),
        arguments: args.to_string(),
    }
}

struct InjectDuringSecondStepClient {
    step: AtomicUsize,
    inject_tx: std::sync::Mutex<Option<mpsc::UnboundedSender<WorkInjection>>>,
    requests: tokio::sync::Mutex<Vec<ModelRequest>>,
}

#[async_trait]
impl ModelClient for InjectDuringSecondStepClient {
    async fn generate(
        &self,
        request: ModelRequest,
        _on_delta: Option<DeltaCallback>,
        _cancel: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        let idx = self.step.fetch_add(1, Ordering::SeqCst);
        self.requests.lock().await.push(request);
        match idx {
            0 => Ok(ModelResponse {
                items: vec![loop_call(
                    "d1",
                    json!({
                        "action": "continue",
                        "answer": "第一版结论。",
                        "focus": "再检查一次"
                    }),
                )],
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 5,
                    total_tokens: 15,
                    ..Default::default()
                },
            }),
            1 => {
                // Inject while step 1 is preparing loop(action="finish") so
                // `take_pending_after_answer` must catch it AFTER before_model_step.
                if let Some(tx) = self.inject_tx.lock().unwrap().take() {
                    let _ = tx.send(WorkInjection {
                        injection_id: Some("inj-mid-finish".into()),
                        message: "补充约束：改成一句话。".into(),
                        target_worker_id: None,
                        artifact_ids: Vec::new(),
                        external_ref_ids: Vec::new(),
                    });
                }
                Ok(ModelResponse {
                    items: vec![loop_call("f1", json!({"action": "finish"}))],
                    usage: TokenUsage {
                        input_tokens: 12,
                        output_tokens: 3,
                        total_tokens: 15,
                        ..Default::default()
                    },
                })
            }
            2 => Ok(ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "一句话更新结论。")],
                usage: TokenUsage {
                    input_tokens: 14,
                    output_tokens: 6,
                    total_tokens: 20,
                    ..Default::default()
                },
            }),
            _ => Err(ModelError::Configuration("unexpected step")),
        }
    }
}

#[tokio::test]
async fn standard_work_exposes_loop_prompt_and_respects_mid_finish_steering() {
    let dir = tempfile::tempdir().unwrap();
    let (inject_tx, inject_rx) = mpsc::unbounded_channel::<WorkInjection>();
    let (_ctrl_tx, ctrl_rx) = mpsc::unbounded_channel();
    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let client = Arc::new(InjectDuringSecondStepClient {
        step: AtomicUsize::new(0),
        inject_tx: std::sync::Mutex::new(Some(inject_tx)),
        requests: tokio::sync::Mutex::new(Vec::new()),
    });

    let mut cfg = HeraclitusEngineConfig::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    cfg.execution_tier = WorkExecutionTier::Standard;
    cfg.capability_policy = CapabilityPolicy::for_read_only();
    let engine = HeraclitusEngine::new(
        cfg,
        Arc::new(ModelRouter::single_default(client.clone(), "mock")),
        Arc::new(openo1_tools::WorkspaceLockManager::new()),
        Arc::new(openo1_tools::SessionApprovals::new()),
        Arc::new(openo1_core::ApprovalBroker::new()),
    );
    let outcome = engine
        .run_with_inject(
            "work_loop_test".into(),
            "检查方案".into(),
            OrchestrationProfileKind::Standard,
            ev_tx,
            ctrl_rx,
            Some(inject_rx),
            CancellationToken::new(),
        )
        .await;

    assert!(outcome.completed);
    assert_eq!(outcome.final_message.as_deref(), Some("一句话更新结论。"));
    let reqs = client.requests.lock().await;
    assert_eq!(reqs.len(), 3);
    assert!(reqs[0].tools.iter().any(|s| s.name() == "loop"));
    assert!(reqs[0].instructions.contains(openo1_protocol::LOOP_TOOL_PROMPT));
    // Verify strict pairing in step 2: FunctionCall(f1), FunctionCallOutput(f1, err), Role::User(steering).
    let tail = &reqs[2].input;
    let len = tail.len();
    assert!(
        matches!(&tail[len - 3], ResponseItem::FunctionCall { call_id, name, .. } if call_id == "f1" && name == "loop"),
        "expected loop FunctionCall before output"
    );
    assert!(
        matches!(&tail[len - 2], ResponseItem::FunctionCallOutput { call_id, output } if call_id == "f1" && output.success == Some(false)),
        "expected rejected loop FunctionCallOutput before steering"
    );
    assert!(
        matches!(&tail[len - 1], ResponseItem::Message { role: Role::User, content } if content.iter().any(|c| c.as_text().is_some_and(|t| t.contains("改成一句话")))),
        "expected steering injection after paired tool output"
    );

    let mut answer_events = Vec::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let EventMsg::AgentMessage { message, role } = ev.msg {
            answer_events.push((message, role));
        }
    }
    assert_eq!(
        answer_events,
        vec![
            ("第一版结论。".into(), Some(TimelineTextRole::Answer)),
            ("一句话更新结论。".into(), None),
        ]
    );

    // Boost Solo shares `run_standard_loop` and must also expose `loop` + `LOOP_TOOL_PROMPT`.
    let solo_mock = Arc::new(ScriptedMockModelClient::new());
    solo_mock
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "4")],
            usage: TokenUsage::default(),
        })
        .await;
    let (solo_tx, _solo_rx) = mpsc::unbounded_channel();
    let (_sctrl_tx, sctrl_rx) = mpsc::unbounded_channel();
    let mut solo_cfg =
        HeraclitusEngineConfig::new(dir.path().to_path_buf(), dir.path().to_path_buf());
    solo_cfg.execution_tier = WorkExecutionTier::Boost;
    solo_cfg.capability_policy = CapabilityPolicy::for_read_only();
    let solo_engine = HeraclitusEngine::new(
        solo_cfg,
        Arc::new(ModelRouter::single_default(solo_mock.clone(), "mock")),
        Arc::new(openo1_tools::WorkspaceLockManager::new()),
        Arc::new(openo1_tools::SessionApprovals::new()),
        Arc::new(openo1_core::ApprovalBroker::new()),
    );
    let solo_outcome = solo_engine
        .run_with_inject(
            "boost_solo_loop".into(),
            "2 + 2".into(),
            OrchestrationProfileKind::Boost,
            solo_tx,
            sctrl_rx,
            None,
            CancellationToken::new(),
        )
        .await;
    assert!(solo_outcome.completed);
    let solo_reqs = solo_mock.recorded_requests().await;
    assert_eq!(solo_reqs.len(), 1);
    assert!(solo_reqs[0].tools.iter().any(|s| s.name() == "loop"));
    assert!(solo_reqs[0].instructions.contains(openo1_protocol::LOOP_TOOL_PROMPT));

    // Ensure CapabilityRegistry does NOT leak `loop` into specialists / verifiers / workflow subagents.
    let reg = openo1_tools::CapabilityRegistry::default().build_tool_registry(
        &CapabilityPolicy::for_full_access(),
        openo1_tools::ExecutionTier::WorkBoost,
        None,
    );
    assert!(
        reg.get("loop").is_none(),
        "loop must not be globally registered in CapabilityRegistry"
    );
}
