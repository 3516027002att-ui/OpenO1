use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use openo1_core::{
    DeltaCallback, ModelClient, ModelError, ModelRequest, ModelResponse, ScriptedMockModelClient,
};
use openo1_protocol::{EventMsg, ResponseItem, Role, TimelineTextRole, TokenUsage, TurnAbortReason};
use openo1_runtime::{EventFilter, OpenO1Runtime, RuntimeResult, SendMessageRequest};
use openo1_storage::{ChatRole, CreateChat};
use serde_json::json;
use tokio::time::timeout;

const LIMIT: Duration = Duration::from_secs(10);

fn loop_call(id: &str, args: serde_json::Value) -> ResponseItem {
    ResponseItem::FunctionCall {
        call_id: id.into(),
        name: "loop".into(),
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
async fn chat_loop_answer_then_finish_persists_once_and_matches_prompt() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let model = Arc::new(ScriptedMockModelClient::new());
    let delivered = "两边都在进步，差距却在拉大。";
    model
        .push_response(ModelResponse {
            items: vec![loop_call(
                "c1",
                json!({
                    "action": "continue",
                    "answer": delivered,
                    "focus": "试试更短的表达"
                }),
            )],
            usage: usage(100, 20),
        })
        .await;
    model
        .push_response(ModelResponse {
            items: vec![loop_call("c2", json!({"action": "finish"}))],
            usage: usage(110, 5),
        })
        .await;
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);

    let chat = runtime.create_chat(CreateChat::default()).await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let sent = runtime
        .send_message(
            &chat.id,
            SendMessageRequest {
                content: "帮我想一句表达".into(),
                expected_branch_id: Some(chat.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;

    let mut agent_msgs = Vec::new();
    let mut completed_msg = None;
    timeout(LIMIT, async {
        while let Some(env) = events.recv().await {
            if env.scope.chat_id.as_deref() != Some(chat.id.as_str()) {
                continue;
            }
            match env.event {
                EventMsg::AgentMessage { message, role } => agent_msgs.push((message, role)),
                EventMsg::TurnComplete {
                    last_agent_message,
                    usage,
                    tool_calls_count,
                    ..
                } => {
                    completed_msg = Some((last_agent_message, usage, tool_calls_count));
                }
                EventMsg::ChatNodeUpdated { node_id, .. } if node_id != sent.user_node.id => break,
                _ => {}
            }
        }
    })
    .await
    .expect("turn did not finish");

    let reqs = model.recorded_requests().await;
    assert_eq!(reqs.len(), 2);
    assert!(reqs[0].tools.iter().any(|s| s.name() == "loop"));
    assert!(reqs[0].instructions.contains(openo1_protocol::LOOP_TOOL_PROMPT));
    assert_eq!(
        agent_msgs,
        vec![(delivered.into(), Some(TimelineTextRole::Answer))]
    );
    let (msg, total_usage, tool_calls_count) = completed_msg.expect("TurnComplete missing");
    assert_eq!(msg.as_deref(), Some(delivered));
    assert_eq!(tool_calls_count, 2);
    assert_eq!(total_usage.input_tokens, 210);
    assert_eq!(total_usage.output_tokens, 25);

    let leaf = runtime.wait_for_chat_turn(&chat.id).await?.expect("assistant node");
    assert_eq!(leaf.role, ChatRole::Assistant);
    assert_eq!(leaf.content_text, delivered);
    assert_eq!(leaf.tool_calls.len(), 2);
    for call in &leaf.tool_calls {
        assert_eq!(call["tool_name"], "loop");
        assert_eq!(call["arguments_preview"], "");
        assert_eq!(call["output_preview"], "");
    }
    let tl = leaf.metadata["timeline"].as_array().expect("timeline array");
    assert_eq!(tl.len(), 3, "expected [tools(0..1), answer, tools(1..2)] matching live order: {tl:?}");
    assert_eq!(tl[0]["k"], "tools");
    assert_eq!(tl[0]["s"], 0);
    assert_eq!(tl[0]["e"], 1);
    assert_eq!(tl[1]["k"], "text");
    assert_eq!(tl[1]["r"], "answer");
    assert_eq!(tl[2]["k"], "tools");
    assert_eq!(tl[2]["s"], 1);
    assert_eq!(tl[2]["e"], 2);
    assert_eq!(leaf.metadata["completed"], true);

    // Reloaded next-turn prompt carries the delivered answer cleanly without duplication.
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "收到。")],
            usage: usage(50, 4),
        })
        .await;
    runtime
        .send_message(
            &chat.id,
            SendMessageRequest {
                content: "上一句很好".into(),
                expected_branch_id: Some(chat.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let _ = runtime.wait_for_chat_turn(&chat.id).await?;
    let reqs = model.recorded_requests().await;
    assert_eq!(reqs.len(), 3);
    let assistant_count = reqs[2]
        .input
        .iter()
        .filter(|i| i.message_text().is_some_and(|t| t.contains(delivered)))
        .count();
    assert_eq!(assistant_count, 1);
    runtime.shutdown().await?;
    Ok(())
}

struct ErrorOnSecondStepClient {
    step: AtomicUsize,
    first_items: Vec<ResponseItem>,
    second_truncated: bool,
}

#[async_trait]
impl ModelClient for ErrorOnSecondStepClient {
    async fn generate(
        &self,
        _request: ModelRequest,
        _on_delta: Option<DeltaCallback>,
        _cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ModelResponse {
                items: self.first_items.clone(),
                usage: usage(10, 5),
            })
        } else if self.second_truncated {
            Err(ModelError::truncated(Some(usage(12, 10))))
        } else {
            Err(ModelError::Parse("boom".into()))
        }
    }
}

#[tokio::test]
async fn chat_loop_stop_after_delivery_preserves_answer_and_real_abort_status() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let truncating_model = Arc::new(ErrorOnSecondStepClient {
        step: AtomicUsize::new(0),
        first_items: vec![loop_call(
            "d1",
            json!({
                "action": "continue",
                "answer": "先交付结论。",
                "focus": "再检查边界"
            }),
        )],
        second_truncated: true,
    });
    runtime
        .model_pool()
        .set_override_client(truncating_model, "mock", false);

    let chat = runtime.create_chat(CreateChat::default()).await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let sent = runtime
        .send_message(
            &chat.id,
            SendMessageRequest {
                content: "分析一下".into(),
                expected_branch_id: Some(chat.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;

    let mut aborted = None;
    let mut saw_complete = false;
    timeout(LIMIT, async {
        while let Some(env) = events.recv().await {
            if env.scope.chat_id.as_deref() != Some(chat.id.as_str()) {
                continue;
            }
            match env.event {
                EventMsg::TurnComplete { .. } => saw_complete = true,
                EventMsg::TurnAborted { reason, .. } => aborted = Some(reason),
                EventMsg::ChatNodeUpdated { node_id, .. } if node_id != sent.user_node.id => break,
                _ => {}
            }
        }
    })
    .await
    .expect("aborted turn did not finish");

    assert!(!saw_complete);
    assert_eq!(aborted, Some(TurnAbortReason::Error));
    let leaf = runtime.wait_for_chat_turn(&chat.id).await?.expect("assistant node");
    assert_eq!(leaf.role, ChatRole::Assistant);
    assert_eq!(leaf.content_text, "先交付结论。");
    assert_eq!(leaf.metadata["completed"], false);
    assert_eq!(leaf.metadata["abort_reason"], "error");
    let tl = leaf.metadata["timeline"].as_array().expect("timeline");
    assert_eq!(tl.len(), 2, "expected [tools(0..1), answer]: {tl:?}");
    assert_eq!(tl[0]["k"], "tools");
    assert_eq!(tl[1]["k"], "text");
    assert_eq!(tl[1]["r"], "answer");

    let model = Arc::new(ScriptedMockModelClient::new());
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    // Temporary Chat stays in-memory only while still exposing `loop` + prompt.
    model
        .push_response(ModelResponse {
            items: vec![loop_call(
                "t1",
                json!({"action": "continue", "focus": "复核"}),
            )],
            usage: usage(8, 3),
        })
        .await;
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "临时答复")],
            usage: usage(9, 4),
        })
        .await;
    let temp = runtime
        .create_chat(CreateChat {
            temporary: true,
            ..Default::default()
        })
        .await?;
    runtime
        .send_message(
            &temp.id,
            SendMessageRequest {
                content: "临时问题".into(),
                expected_branch_id: Some(temp.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let temp_leaf = runtime.wait_for_chat_turn(&temp.id).await?.expect("temp leaf");
    assert_eq!(temp_leaf.content_text, "临时答复");
    let reqs = model.recorded_requests().await;
    assert!(reqs.last().unwrap().tools.iter().any(|s| s.name() == "loop"));
    assert!(reqs.last().unwrap().instructions.contains(openo1_protocol::LOOP_TOOL_PROMPT));
    let db_temp_count: i64 = runtime
        .storage()
        .db()
        .read_interactive({
            let tid = temp.id.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT count(*) FROM chats WHERE id = ?1",
                    [tid],
                    |row| row.get(0),
                )?)
            }
        })
        .await?;
    assert_eq!(db_temp_count, 0, "temporary chat must not be persisted in SQLite");
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn chat_stop_before_delivery_leaves_no_assistant_node_and_pure_loop_runs_three_steps() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let model = Arc::new(ScriptedMockModelClient::new());

    // 1. Ordinary tool preface + missing tool + error before any explicit delivery -> no assistant node.
    let failing_model = Arc::new(ErrorOnSecondStepClient {
        step: AtomicUsize::new(0),
        first_items: vec![
            ResponseItem::message(Role::Assistant, "先查一下"),
            ResponseItem::FunctionCall {
                call_id: "x1".into(),
                name: "missing_tool".into(),
                arguments: "{}".into(),
            },
        ],
        second_truncated: false,
    });
    runtime
        .model_pool()
        .set_override_client(failing_model, "mock", false);

    let chat1 = runtime.create_chat(CreateChat::default()).await?;
    let sent1 = runtime
        .send_message(
            &chat1.id,
            SendMessageRequest {
                content: "帮我查".into(),
                expected_branch_id: Some(chat1.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let leaf1 = runtime.wait_for_chat_turn(&chat1.id).await?.expect("user node");
    assert_eq!(leaf1.id, sent1.user_node.id, "tool preface must never become assistant history");

    // 2. Two pure loop(continue) steps + final answer -> 3 requests, 1 body, zero drafts.
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    model
        .push_response(ModelResponse {
            items: vec![
                ResponseItem::message(Role::Assistant, "草稿一"),
                loop_call("p1", json!({"action": "continue", "focus": "换个角度"})),
            ],
            usage: usage(10, 5),
        })
        .await;
    model
        .push_response(ModelResponse {
            items: vec![loop_call("p2", json!({"action": "continue", "focus": "找反例"}))],
            usage: usage(12, 5),
        })
        .await;
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "唯一正文。")],
            usage: usage(14, 6),
        })
        .await;
    let chat2 = runtime.create_chat(CreateChat::default()).await?;
    let req_before = model.recorded_requests().await.len();
    runtime
        .send_message(
            &chat2.id,
            SendMessageRequest {
                content: "深度想想".into(),
                expected_branch_id: Some(chat2.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let leaf2 = runtime.wait_for_chat_turn(&chat2.id).await?.expect("assistant node");
    assert_eq!(model.recorded_requests().await.len() - req_before, 3);
    assert_eq!(leaf2.role, ChatRole::Assistant);
    assert_eq!(leaf2.content_text, "唯一正文。");
    assert!(!leaf2.content_text.contains("草稿一"));
    assert_eq!(leaf2.tool_calls.len(), 2);
    runtime.shutdown().await?;
    Ok(())
}

struct BlockOnSecondStepClient {
    step: AtomicUsize,
    first_items: Vec<ResponseItem>,
    entered_second: Arc<tokio::sync::Notify>,
}

#[async_trait]
impl ModelClient for BlockOnSecondStepClient {
    async fn generate(
        &self,
        _request: ModelRequest,
        _on_delta: Option<DeltaCallback>,
        cancel: tokio_util::sync::CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        if self.step.fetch_add(1, Ordering::SeqCst) == 0 {
            Ok(ModelResponse {
                items: self.first_items.clone(),
                usage: usage(10, 5),
            })
        } else {
            self.entered_second.notify_waiters();
            cancel.cancelled().await;
            Err(ModelError::Cancelled)
        }
    }
}

#[tokio::test]
async fn chat_loop_interrupt_after_delivery_and_supplement_ordering() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;

    // 1. Real `interrupt_chat` while step 1 is in flight after step 0 delivered an answer.
    //    Step 0 also includes a mixed ordinary preamble + list_dir so we verify preamble is stripped.
    let entered = Arc::new(tokio::sync::Notify::new());
    let blocking_model = Arc::new(BlockOnSecondStepClient {
        step: AtomicUsize::new(0),
        first_items: vec![
            ResponseItem::message(Role::Assistant, "先看一眼目录"),
            ResponseItem::FunctionCall {
                call_id: "ld1".into(),
                name: "list_dir".into(),
                arguments: json!({"dir_path": home.path().to_string_lossy()}).to_string(),
            },
            loop_call(
                "d1",
                json!({
                    "action": "continue",
                    "answer": "已交付的短答案。",
                    "focus": "继续深入核查"
                }),
            ),
        ],
        entered_second: Arc::clone(&entered),
    });
    runtime
        .model_pool()
        .set_override_client(blocking_model, "mock", false);

    let chat1 = runtime.create_chat(CreateChat::default()).await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let sent1 = runtime
        .send_message(
            &chat1.id,
            SendMessageRequest {
                content: "帮我检查".into(),
                expected_branch_id: Some(chat1.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    timeout(LIMIT, entered.notified())
        .await
        .expect("step 1 never started");
    let interrupted = runtime.interrupt_chat(&chat1.id).await?;
    assert!(interrupted);

    let mut aborted = None;
    let mut saw_complete = false;
    timeout(LIMIT, async {
        while let Some(env) = events.recv().await {
            if env.scope.chat_id.as_deref() != Some(chat1.id.as_str()) {
                continue;
            }
            match env.event {
                EventMsg::TurnComplete { .. } => saw_complete = true,
                EventMsg::TurnAborted { reason, .. } => aborted = Some(reason),
                EventMsg::ChatNodeUpdated { node_id, .. } if node_id != sent1.user_node.id => break,
                _ => {}
            }
        }
    })
    .await
    .expect("interrupted turn did not settle");

    assert!(!saw_complete);
    assert_eq!(aborted, Some(TurnAbortReason::Interrupted));
    let leaf1 = runtime.wait_for_chat_turn(&chat1.id).await?.expect("persisted delivered node");
    assert_eq!(leaf1.content_text, "已交付的短答案。");
    assert!(!leaf1.content_text.contains("先看一眼目录"));
    assert_eq!(leaf1.metadata["completed"], false);
    assert_eq!(leaf1.metadata["abort_reason"], "interrupted");
    let tl1 = leaf1.metadata["timeline"].as_array().expect("timeline");
    assert!(
        tl1.iter().any(|e| e["k"] == "text" && e["r"] == "answer"),
        "delivered answer must keep r=answer after interrupt: {tl1:?}"
    );

    // 2. Stage answer followed by substantive supplement keeps order and avoids duplication in next turn.
    let model = Arc::new(ScriptedMockModelClient::new());
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    model
        .push_response(ModelResponse {
            items: vec![loop_call(
                "s1",
                json!({
                    "action": "continue",
                    "answer": "第一版短答。",
                    "focus": "检查是否有遗漏"
                }),
            )],
            usage: usage(20, 8),
        })
        .await;
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "补充：边界条件已核对。")],
            usage: usage(25, 9),
        })
        .await;
    let chat2 = runtime.create_chat(CreateChat::default()).await?;
    runtime
        .send_message(
            &chat2.id,
            SendMessageRequest {
                content: "帮我答一下".into(),
                expected_branch_id: Some(chat2.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let leaf2 = runtime.wait_for_chat_turn(&chat2.id).await?.expect("assistant node");
    assert_eq!(leaf2.content_text, "第一版短答。\n\n补充：边界条件已核对。");
    let tl2 = leaf2.metadata["timeline"].as_array().expect("timeline");
    assert_eq!(tl2.len(), 3, "expected [tools(0..1), answer, body]: {tl2:?}");
    assert_eq!(tl2[0]["k"], "tools");
    assert_eq!(tl2[1]["k"], "text");
    assert_eq!(tl2[1]["r"], "answer");
    assert_eq!(tl2[2]["k"], "text");
    assert!(tl2[2].get("r").is_none());

    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "收到。")],
            usage: usage(30, 3),
        })
        .await;
    runtime
        .send_message(
            &chat2.id,
            SendMessageRequest {
                content: "继续聊".into(),
                expected_branch_id: Some(chat2.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let _ = runtime.wait_for_chat_turn(&chat2.id).await?;
    let reqs = model.recorded_requests().await;
    assert_eq!(reqs.len(), 3);
    let rendered = format!("{:?}", reqs[2].input);
    let pos_a = rendered.find("第一版短答。").expect("stage answer in next turn");
    let pos_b = rendered.find("补充：边界条件已核对。").expect("supplement in next turn");
    assert!(pos_a < pos_b, "stage answer must precede supplement in next turn context");
    runtime.shutdown().await?;
    Ok(())
}
