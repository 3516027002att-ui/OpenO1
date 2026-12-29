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
