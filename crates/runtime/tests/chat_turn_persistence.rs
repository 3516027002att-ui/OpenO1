//! A successful Chat terminal event is a receipt for an already durable assistant node.
use std::sync::Arc;
use std::time::Duration;

use openo1_core::{ModelResponse, ScriptedMockModelClient};
use openo1_protocol::{EventMsg, ResponseItem, Role, TurnAbortReason};
use openo1_runtime::{EventFilter, OpenO1Runtime, RuntimeResult, SendMessageRequest};
use openo1_storage::{ChatRole, CreateChat};
use tokio::time::timeout;

const PRIVATE_DELTA: &str = "chat-ephemeral-delta-7189";
const LIMIT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Case {
    Success,
    Empty,
    RejectInsert,
    Cancel,
    FailAfterTool,
}

async fn exercise(case: Case) -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let model = if case == Case::Cancel {
        ScriptedMockModelClient::new().with_delay(Duration::from_secs(60))
    } else {
        ScriptedMockModelClient::new()
    };
    let mut items = vec![
        ResponseItem::reasoning(PRIVATE_DELTA),
        ResponseItem::message(
            Role::Assistant,
            if case == Case::Empty {
                "  \n"
            } else {
                "answer"
            },
        ),
    ];
    if case == Case::FailAfterTool {
        // The second model request exhausts the mock. The preceding text
        // belonged to a tool step and cannot stand in for a final answer.
        items.push(ResponseItem::FunctionCall {
            call_id: "step".into(),
            name: "missing_tool".into(),
            arguments: "{}".into(),
        });
    }
    model
        .push_response(ModelResponse {
            items,
            usage: Default::default(),
        })
        .await;
    runtime
        .model_pool()
        .set_override_client(Arc::new(model), "mock", false);
    let chat = runtime.create_chat(CreateChat::default()).await?;
    let db = runtime.storage().db();
    db.write_tx(move |tx| {
        // Check the ordering on the actual writer, independent of task scheduling.
        tx.execute_batch(
            "CREATE TEMP TRIGGER enforce_order BEFORE INSERT ON event_log
             WHEN NEW.event_type='turn_complete' AND NOT EXISTS (
                 SELECT 1 FROM chat_nodes WHERE role='assistant' AND chat_id=NEW.chat_id
                 AND json_extract(metadata_json, '$.turn_id')=json_extract(NEW.payload_json, '$.turn_id')
             ) BEGIN SELECT RAISE(ABORT, 'completion before assistant write'); END;",
        )?;
        if case == Case::RejectInsert {
            tx.execute_batch(
                "CREATE TEMP TRIGGER reject_assistant BEFORE INSERT ON chat_nodes
                 WHEN NEW.role='assistant' BEGIN SELECT RAISE(ABORT, 'injected write error'); END;",
            )?;
        }
        Ok(())
    }).await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let sent = runtime
        .send_message(
            &chat.id,
            SendMessageRequest {
                content: "question".into(),
                expected_branch_id: Some(chat.active_branch_id.clone()),
                ..Default::default()
            },
        )
        .await?;
    let mut order = Vec::new();
    while let Some(envelope) = events.recv().await {
        assert_eq!(envelope.scope.chat_id.as_deref(), Some(chat.id.as_str()));
        match envelope.event {
            EventMsg::TurnStarted { turn_id } => {
                assert_eq!(turn_id, sent.turn_id);
                order.push("start");
                if case == Case::Cancel {
                    assert!(runtime.interrupt_chat(&chat.id).await?);
                }
            }
            EventMsg::AgentReasoningDelta { delta } => {
                assert_eq!(delta, PRIVATE_DELTA);
                order.push("delta");
            }
            EventMsg::Error { .. } => order.push("error"),
            EventMsg::TurnComplete {
                turn_id,
                last_agent_message,
                ..
            } => {
                assert_eq!(case, Case::Success);
                assert_eq!(turn_id, sent.turn_id);
                assert_eq!(last_agent_message.as_deref(), Some("answer"));
                assert!(runtime.chat_engine().streaming_turn_id(&chat.id).is_none());
                order.push("complete");
            }
            EventMsg::ChatNodeUpdated { node_id, .. } if node_id != sent.user_node.id => {
                order.push("node");
                break;
            }
            EventMsg::TurnAborted { turn_id, reason } => {
                assert_eq!(turn_id, sent.turn_id);
                assert_eq!(
                    reason,
                    if case == Case::Cancel {
                        TurnAbortReason::Interrupted
                    } else {
                        TurnAbortReason::Error
                    }
                );
                order.push("abort");
                break;
            }
            _ => {}
        }
    }
    let leaf = runtime
        .wait_for_chat_turn(&chat.id)
        .await?
        .expect("user or assistant node");
    match case {
        Case::Success => {
            assert_eq!(order, ["start", "delta", "complete", "node"]);
            assert_eq!(leaf.role, ChatRole::Assistant);
            assert_eq!(leaf.content_text, "answer");
            assert_eq!(leaf.metadata["turn_id"], sent.turn_id);
            assert_eq!(leaf.reasoning_text.as_deref(), Some(PRIVATE_DELTA));
        }
        Case::Cancel => assert_eq!(order, ["start", "abort"]),
        _ => assert_eq!(order, ["start", "delta", "error", "abort"]),
    }
    if case != Case::Success {
        assert_eq!(leaf.id, sent.user_node.id);
    }
    let counts: (i64, i64, i64, i64) = db
        .read_interactive(|conn| {
            Ok(conn.query_row(
                "SELECT (SELECT count(*) FROM chat_nodes WHERE reasoning_text IS NOT NULL),
                    (SELECT count(*) FROM event_log WHERE instr(payload_json, ?1) > 0),
                    (SELECT count(*) FROM chat_nodes WHERE role='assistant'),
                    (SELECT count(*) FROM event_log WHERE event_type='turn_complete')",
                [PRIVATE_DELTA],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )?)
        })
        .await?;
    let expected_assistant = i64::from(case == Case::Success);
    let expected_reasoning_events = i64::from(case != Case::Cancel);
    assert_eq!(
        counts,
        (
            expected_assistant,
            expected_reasoning_events,
            expected_assistant,
            expected_assistant
        )
    );
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn chat_completion_follows_commit_and_persists_reasoning() -> RuntimeResult<()> {
    timeout(LIMIT, exercise(Case::Success))
        .await
        .expect("Chat did not finish")
}

#[tokio::test]
async fn failed_cancelled_and_empty_turns_leave_no_assistant_node() -> RuntimeResult<()> {
    for case in [
        Case::RejectInsert,
        Case::Cancel,
        Case::Empty,
        Case::FailAfterTool,
    ] {
        timeout(LIMIT, exercise(case))
            .await
            .unwrap_or_else(|_| panic!("stuck in {case:?}"))?;
    }
    Ok(())
}
