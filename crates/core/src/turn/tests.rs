use super::*;
use crate::ScriptedMockModelClient;
use openo1_tools::{ApplyPatchMode, ToolRouter, build_default_registry};
use serde_json::json;

struct Intent(WorkIntent);

impl TurnHook for Intent {
    fn work_intent(&self) -> Option<WorkIntent> {
        Some(self.0)
    }
}

fn setup(
    root: &std::path::Path,
    mock: Arc<ScriptedMockModelClient>,
) -> (TurnParams, mpsc::UnboundedReceiver<Event>) {
    let (event_tx, rx) = mpsc::unbounded_channel();
    let registry = build_default_registry(ApplyPatchMode::Freeform);
    (
        TurnParams {
            submission_id: "turn-intent".into(),
            items: vec![UserInputItem::text("处理任务")],
            cwd: root.to_owned(),
            workspace_root: root.to_owned(),
            role_tag: "worker".into(),
            scope_id: "test".into(),
            model: "mock".into(),
            instructions: String::new(),
            approval_policy: ApprovalPolicy::Never,
            sandbox_policy: SandboxPolicy::DangerFullAccess,
            truncation_policy: TruncationPolicy::default(),
            max_turns: None,
            max_history_tokens: 100_000,
            max_output_tokens: None,
            reasoning_effort: None,
            temperature: None,
            sampling_defaults: None,
            model_client: mock,
            runtime: ToolCallRuntime::new(Arc::new(ToolRouter::new(registry))),
            history: Arc::new(Mutex::new(ContextManager::new())),
            approvals: Arc::new(SessionApprovals::new()),
            approval_broker: Arc::new(ApprovalBroker::new()),
            plan_state: Arc::new(Mutex::new(None)),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            event_tx,
            cancel: CancellationToken::new(),
            emit_turn_lifecycle: true,
            emit_agent_messages: true,
        },
        rx,
    )
}

fn respond(items: Vec<ResponseItem>) -> ModelResponse {
    ModelResponse {
        items,
        usage: TokenUsage::default(),
    }
}

fn answer(text: &str) -> ModelResponse {
    respond(vec![ResponseItem::message(Role::Assistant, text)])
}

fn plan(id: &str, status: &str, why: &str) -> ResponseItem {
    ResponseItem::FunctionCall {
        call_id: id.into(),
        name: "update_plan".into(),
        arguments: json!({"plan":[{"step":"核验结果","status":status}], "explanation":why})
            .to_string(),
    }
}

#[tokio::test]
async fn planning_filters_tools_and_rejects_forged_writes_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup(dir.path(), mock.clone());
    mock.push_response(respond(vec![
        ResponseItem::CustomToolCall {
            call_id: "forged".into(),
            name: "apply_patch".into(),
            input: "*** Begin Patch\n*** Add File: surprise.txt\n+oops\n*** End Patch".into(),
        },
        plan("ok", "pending", ""),
    ]))
    .await;
    mock.push_response(answer("计划内容")).await;
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Plan))]).await;
    assert!(out.completed && !dir.path().join("surprise.txt").exists());
    let requests = mock.recorded_requests().await;
    assert!(requests[0].tools.iter().all(|s| matches!(
        s.name(),
        "read_file" | "list_dir" | "grep_files" | "update_plan"
    )));
    assert!(requests[0].instructions.contains("/plan"));
    let input = &requests[1].input;
    assert!(
        matches!(&input[input.len()-2], ResponseItem::CustomToolCallOutput { call_id, output } if call_id == "forged" && output.success == Some(false))
    );
    assert!(
        matches!(&input[input.len()-1], ResponseItem::FunctionCallOutput { call_id, output } if call_id == "ok" && output.success == Some(true))
    );
}

#[tokio::test]
async fn premature_answer_is_not_delivered_or_kept_in_history() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, mut rx) = setup(dir.path(), mock.clone());
    let history = params.history.clone();
    mock.push_response(respond(vec![plan("p", "pending", "")]))
        .await;
    mock.push_response(answer("提前结束")).await;
    mock.push_response(respond(vec![plan("c", "completed", "")]))
        .await;
    mock.push_response(answer("已核验")).await;
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Goal))]).await;
    assert!(out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some("已核验"));
    assert_eq!(out.tool_calls_count, 2);
    assert!(
        mock.recorded_requests().await[2]
            .instructions
            .contains("no observable progress")
    );
    assert!(
        history
            .lock()
            .await
            .items()
            .iter()
            .all(|i| i.message_text().as_deref() != Some("提前结束"))
    );
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event.msg, EventMsg::AgentMessageDelta { delta } | EventMsg::AgentMessage { message: delta, .. } if delta == "提前结束")
        );
    }
}

#[tokio::test]
async fn blocked_goal_keeps_the_complete_reason_and_pairs_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup(dir.path(), mock.clone());
    let history = params.history.clone();
    let reason = "缺少验收数据。\n需要提供对应日期的记录。";
    mock.push_response(respond(vec![plan("bad", "blocked", "  ")]))
        .await;
    mock.push_response(respond(vec![plan("ok", "blocked", reason)]))
        .await;
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Goal))]).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::GoalBlocked));
    assert!(!out.completed && out.last_agent_message.unwrap().contains(reason));
    let history = history.lock().await;
    assert!(
        history
            .items()
            .last()
            .unwrap()
            .message_text()
            .unwrap()
            .contains(reason)
    );
    let successes = history
        .items()
        .iter()
        .filter_map(|item| match item {
            ResponseItem::FunctionCallOutput { output, .. } => output.success,
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(successes, [false, true]);
}

#[tokio::test]
async fn stalled_goal_and_single_step_answers_have_distinct_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup(dir.path(), mock.clone());
    for id in ["first", "second", "third"] {
        mock.push_response(respond(vec![plan(id, "in_progress", id)]))
            .await;
    }
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Goal))]).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::GoalStalled));
    assert!(!out.completed && out.last_agent_message.unwrap().contains("核验结果"));
    for intent in [Some(WorkIntent::Goal), None] {
        let (params, _rx) = setup(dir.path(), mock.clone());
        mock.push_response(answer("答案")).await;
        let hooks = intent
            .into_iter()
            .map(|i| Arc::new(Intent(i)) as Arc<dyn TurnHook>)
            .collect();
        assert!(run_turn_with_hooks(params, hooks).await.completed);
    }
    assert!(
        mock.recorded_requests()
            .await
            .last()
            .unwrap()
            .instructions
            .is_empty()
    );
}

fn setup_with_loop(
    root: &std::path::Path,
    mock: Arc<ScriptedMockModelClient>,
) -> (TurnParams, mpsc::UnboundedReceiver<Event>) {
    let (event_tx, rx) = mpsc::unbounded_channel();
    let mut registry = build_default_registry(ApplyPatchMode::Freeform);
    registry.register(Arc::new(openo1_tools::handlers::LoopHandler));
    (
        TurnParams {
            submission_id: "turn-loop".into(),
            items: vec![UserInputItem::text("认真想清楚这个问题")],
            cwd: root.to_owned(),
            workspace_root: root.to_owned(),
            role_tag: "chat".into(),
            scope_id: "test-loop".into(),
            model: "mock".into(),
            instructions: String::new(),
            approval_policy: ApprovalPolicy::Never,
            sandbox_policy: SandboxPolicy::DangerFullAccess,
            truncation_policy: TruncationPolicy::default(),
            max_turns: None,
            max_history_tokens: 100_000,
            max_output_tokens: None,
            reasoning_effort: None,
            temperature: None,
            sampling_defaults: None,
            model_client: mock,
            runtime: ToolCallRuntime::new(Arc::new(ToolRouter::new(registry))),
            history: Arc::new(Mutex::new(ContextManager::new())),
            approvals: Arc::new(SessionApprovals::new()),
            approval_broker: Arc::new(ApprovalBroker::new()),
            plan_state: Arc::new(Mutex::new(None)),
            access_policy: None,
            verification_shell_policy: None,
            raw_output_recorder: None,
            event_tx,
            cancel: CancellationToken::new(),
            emit_turn_lifecycle: true,
            emit_agent_messages: true,
        },
        rx,
    )
}

fn loop_call(id: &str, args: serde_json::Value) -> ResponseItem {
    ResponseItem::FunctionCall {
        call_id: id.into(),
        name: openo1_tools::handlers::LOOP_TOOL_NAME.into(),
        arguments: args.to_string(),
    }
}

fn usage(input: u64, output: u64) -> TokenUsage {
    TokenUsage {
        input_tokens: input,
        output_tokens: output,
        total_tokens: input + output,
        ..Default::default()
    }
}

#[tokio::test]
async fn loop_direct_pure_continue_and_answer_then_finish() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Direct answer: 1 request, 1 message, no loop overhead.
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "4")],
        usage: usage(10, 2),
    })
    .await;
    let out = run_turn_with_hooks(params, vec![]).await;
    assert!(out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some("4"));
    assert_eq!(out.tool_calls_count, 0);
    assert_eq!(mock.recorded_requests().await.len(), 1);
    assert_eq!(out.usage.total_tokens, 12);

    // 2. Two pure loop(continue) steps + final answer: 3 requests, 1 body, draft suppressed.
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, mut rx) = setup_with_loop(dir.path(), mock.clone());
    mock.push_response(ModelResponse {
        items: vec![
            ResponseItem::message(Role::Assistant, "内部草稿不应发布"),
            loop_call(
                "l1",
                json!({"action": "continue", "focus": "检查第二种解释"}),
            ),
        ],
        usage: usage(10, 5),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![loop_call(
            "l2",
            json!({"action": "continue", "focus": "寻找反例", "note": "排除了第一种"}),
        )],
        usage: usage(12, 4),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![ResponseItem::message(Role::Assistant, "最终一句回答。")],
        usage: usage(15, 6),
    })
    .await;
    let out = run_turn_with_hooks(params, vec![]).await;
    assert!(out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some("最终一句回答。"));
    assert_eq!(out.tool_calls_count, 2);
    assert_eq!(mock.recorded_requests().await.len(), 3);
    assert_eq!(out.usage.input_tokens, 37);
    assert_eq!(out.usage.output_tokens, 15);
    let mut agent_msgs = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        match ev.msg {
            EventMsg::AgentMessage { message, role } => agent_msgs.push((message, role)),
            EventMsg::ToolCallBegin {
                tool_name,
                arguments_preview,
                ..
            } if tool_name == "loop" => {
                assert!(
                    arguments_preview.is_empty(),
                    "loop control args must not leak into tool card"
                );
            }
            _ => {}
        }
    }
    assert_eq!(agent_msgs, vec![("最终一句回答。".into(), None)]);

    // 3. Deliver short answer then finish: exactly 2 requests, immediate role=Answer, no duplicate.
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, mut rx) = setup_with_loop(dir.path(), mock.clone());
    let delivered = "两边都在进步，差距却在拉大。";
    mock.push_response(ModelResponse {
        items: vec![loop_call(
            "d1",
            json!({
                "action": "continue",
                "answer": delivered,
                "focus": "试试更短的表达"
            }),
        )],
        usage: usage(20, 8),
    })
    .await;
    mock.push_response(ModelResponse {
        items: vec![loop_call("f1", json!({"action": "finish"}))],
        usage: usage(22, 3),
    })
    .await;
    let out = run_turn_with_hooks(params, vec![]).await;
    assert!(out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some(delivered));
    assert_eq!(mock.recorded_requests().await.len(), 2);
    assert_eq!(out.usage.input_tokens, 42);
    assert_eq!(out.usage.output_tokens, 11);
    let second_req_text = format!("{:?}", mock.recorded_requests().await[1].input);
    assert!(
        !second_req_text.contains("Answer delivered. Continuing.\n两边都在进步"),
        "loop receipt must not echo delivered answer back"
    );
    let mut agent_msgs = Vec::new();
    let mut completes = Vec::new();
    let mut first_loop_end_seen = false;
    let mut answer_after_loop_end = false;
    while let Ok(ev) = rx.try_recv() {
        match ev.msg {
            EventMsg::AgentMessage { message, role } => {
                if role == Some(openo1_protocol::TimelineTextRole::Answer) {
                    answer_after_loop_end = first_loop_end_seen;
                }
                agent_msgs.push((message, role));
            }
            EventMsg::TurnComplete { last_agent_message, .. } => completes.push(last_agent_message),
            EventMsg::ToolCallEnd { call_id, tool_name, output_preview, .. } if tool_name == "loop" => {
                if call_id == "d1" {
                    first_loop_end_seen = true;
                }
                assert!(!output_preview.contains(delivered));
            }
            _ => {}
        }
    }
    assert!(
        answer_after_loop_end,
        "ToolCallEnd(loop) must precede AgentMessage(Answer) so live and persisted timelines match"
    );
    assert_eq!(
        agent_msgs,
        vec![(delivered.into(), Some(openo1_protocol::TimelineTextRole::Answer))]
    );
    assert_eq!(completes, vec![Some(delivered.into())]);
}

#[tokio::test]
async fn loop_rejects_empty_finish_mixed_batch_multiple_calls_and_unfinished_goal() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, mut rx) = setup_with_loop(dir.path(), mock.clone());
    let history = params.history.clone();

    // Step 0: empty finish without delivered answer -> rejected.
    mock.push_response(respond(vec![loop_call("empty_f", json!({"action": "finish"}))]))
        .await;
    // Step 1: two loop calls in one batch -> both rejected.
    mock.push_response(respond(vec![
        loop_call("m1", json!({"action": "continue", "answer": "不应交付", "focus": "a"})),
        loop_call("m2", json!({"action": "continue", "focus": "b"})),
    ]))
    .await;
    // Step 2: valid delivery.
    mock.push_response(respond(vec![loop_call(
        "d1",
        json!({"action": "continue", "answer": "初答。", "focus": "核查"}),
    )]))
    .await;
    // Step 3: finish mixed with another tool call -> finish rejected, sibling still executes.
    mock.push_response(respond(vec![
        ResponseItem::FunctionCall {
            call_id: "ld".into(),
            name: "list_dir".into(),
            arguments: json!({"dir_path": dir.path().to_string_lossy()}).to_string(),
        },
        loop_call("mixed_f", json!({"action": "finish"})),
    ]))
    .await;
    // Step 4: substantive supplement/correction ends turn cleanly in order.
    mock.push_response(answer("补充：已核对目录。")).await;

    let out = run_turn_with_hooks(params, vec![]).await;
    assert!(out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some("初答。\n\n补充：已核对目录。"));
    let h = history.lock().await;
    let outcomes: Vec<(&str, Option<bool>)> = h
        .items()
        .iter()
        .filter_map(|i| match i {
            ResponseItem::FunctionCallOutput { call_id, output } => {
                Some((call_id.as_str(), output.success))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        outcomes,
        vec![
            ("empty_f", Some(false)),
            ("m1", Some(false)),
            ("m2", Some(false)),
            ("d1", Some(true)),
            ("ld", Some(true)),
            ("mixed_f", Some(false)),
        ]
    );
    let mut delivered_msgs = Vec::new();
    while let Ok(ev) = rx.try_recv() {
        if let EventMsg::AgentMessage { message, role } = ev.msg {
            delivered_msgs.push((message, role));
        }
    }
    assert_eq!(
        delivered_msgs,
        vec![
            ("初答。".into(), Some(openo1_protocol::TimelineTextRole::Answer)),
            ("补充：已核对目录。".into(), None),
        ]
    );

    // /goal: loop cannot deliver premature answer, cannot finish with pending plan,
    // and varying focus does NOT bypass GoalStalled.
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    mock.push_response(respond(vec![plan("p1", "pending", "")])).await;
    mock.push_response(respond(vec![loop_call(
        "premature",
        json!({"action": "continue", "answer": "提前答案", "focus": "focus-1"}),
    )]))
    .await;
    mock.push_response(respond(vec![loop_call(
        "premature_f",
        json!({"action": "finish"}),
    )]))
    .await;
    mock.push_response(respond(vec![loop_call(
        "spin1",
        json!({"action": "continue", "focus": "focus-2"}),
    )]))
    .await;
    mock.push_response(respond(vec![loop_call(
        "spin2",
        json!({"action": "continue", "focus": "focus-3"}),
    )]))
    .await;
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Goal))]).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::GoalStalled));
    assert!(!out.completed);
    let goal_msgs = out.last_agent_message.unwrap_or_default();
    assert!(!goal_msgs.contains("提前答案"));

    // Regression: alternating repeated read_file <-> loop under /goal MUST still stall.
    let sample_file = dir.path().join("a.txt");
    std::fs::write(&sample_file, "same").unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    mock.push_response(respond(vec![plan("p1", "pending", "")])).await;
    for i in 0..4 {
        mock.push_response(respond(vec![ResponseItem::FunctionCall {
            call_id: format!("rf_{i}"),
            name: "read_file".into(),
            arguments: json!({"file_path": sample_file.to_string_lossy()}).to_string(),
        }]))
        .await;
        mock.push_response(respond(vec![loop_call(
            &format!("lp_{i}"),
            json!({"action": "continue", "focus": format!("alt-{i}")}),
        )]))
        .await;
    }
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Goal))]).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::GoalStalled));
    assert!(!out.completed);

    // Regression: finish with empty focus/note string is strictly rejected.
    assert!(
        openo1_tools::handlers::parse_loop_args(&openo1_tools::ToolPayload::Function {
            arguments: json!({"action": "finish", "focus": ""}).to_string(),
        })
        .is_err()
    );
    assert!(
        openo1_tools::handlers::parse_loop_args(&openo1_tools::ToolPayload::Function {
            arguments: json!({"action": "finish", "note": "   "}).to_string(),
        })
        .is_err()
    );

    // Regression: cancel triggered after step 0 delivery (before step 1 starts) keeps delivered answer.
    struct CancelOnStep1Hook(CancellationToken);
    #[async_trait]
    impl TurnHook for CancelOnStep1Hook {
        async fn before_model_step(&self, step: usize, _req: &mut ModelRequest) {
            if step == 1 {
                self.0.cancel();
            }
        }
    }
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    let cancel = params.cancel.clone();
    mock.push_response(respond(vec![loop_call(
        "d_cancel",
        json!({"action": "continue", "answer": "取消前已交付。", "focus": "复核"}),
    )]))
    .await;
    let out = run_turn_with_hooks(params, vec![Arc::new(CancelOnStep1Hook(cancel))]).await;
    assert_eq!(out.abort_reason, Some(TurnAbortReason::Interrupted));
    assert!(!out.completed);
    assert_eq!(out.last_agent_message.as_deref(), Some("取消前已交付。"));
}

struct PendingSteeringHook {
    pending: tokio::sync::Mutex<Vec<String>>,
    saw_steering_after_loop_output: std::sync::atomic::AtomicBool,
}

#[async_trait]
impl TurnHook for PendingSteeringHook {
    async fn take_pending_after_answer(&self, _step: usize) -> Vec<String> {
        std::mem::take(&mut *self.pending.lock().await)
    }

    async fn before_model_step(&self, step: usize, req: &mut ModelRequest) {
        if step == 2 {
            // Verify strict call/output pairing: FunctionCallOutput(f1) immediately precedes Role::User(steering).
            let len = req.input.len();
            if len >= 2
                && matches!(&req.input[len - 2], ResponseItem::FunctionCallOutput { call_id, output } if call_id == "f1" && output.success == Some(false))
                && matches!(&req.input[len - 1], ResponseItem::Message { role: Role::User, .. })
            {
                self.saw_steering_after_loop_output
                    .store(true, std::sync::atomic::Ordering::Relaxed);
            }
        }
    }
}

#[tokio::test]
async fn loop_finish_rejected_by_pending_steering_and_plan_retains_loop() {
    let dir = tempfile::tempdir().unwrap();
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    let steering_hook = Arc::new(PendingSteeringHook {
        pending: tokio::sync::Mutex::new(vec!["用户补充：改为英文回答".into()]),
        saw_steering_after_loop_output: std::sync::atomic::AtomicBool::new(false),
    });

    mock.push_response(respond(vec![loop_call(
        "d1",
        json!({"action": "continue", "answer": "旧答案", "focus": "复核"}),
    )]))
    .await;
    mock.push_response(respond(vec![loop_call("f1", json!({"action": "finish"}))]))
        .await;
    // After steering invalidates old delivery, a second finish MUST fail; then final English answer succeeds.
    mock.push_response(respond(vec![loop_call("f2", json!({"action": "finish"}))]))
        .await;
    mock.push_response(answer("Updated English answer.")).await;

    let out = run_turn_with_hooks(params, vec![steering_hook.clone()]).await;
    assert!(out.completed);
    assert!(
        steering_hook
            .saw_steering_after_loop_output
            .load(std::sync::atomic::Ordering::Relaxed),
        "steering message must follow paired FunctionCallOutput"
    );
    assert_eq!(out.last_agent_message.as_deref(), Some("Updated English answer."));

    // /plan permits `loop` without exposing mutating tools.
    let mock = Arc::new(ScriptedMockModelClient::new());
    let (params, _rx) = setup_with_loop(dir.path(), mock.clone());
    mock.push_response(respond(vec![loop_call(
        "p_loop",
        json!({"action": "continue", "focus": "检查计划遗漏"}),
    )]))
    .await;
    mock.push_response(answer("只读计划")).await;
    let out = run_turn_with_hooks(params, vec![Arc::new(Intent(WorkIntent::Plan))]).await;
    assert!(out.completed);
    let reqs = mock.recorded_requests().await;
    assert!(reqs[0].tools.iter().any(|s| s.name() == "loop"));
    assert!(reqs[0].tools.iter().all(|s| s.name() != "apply_patch"));
}
