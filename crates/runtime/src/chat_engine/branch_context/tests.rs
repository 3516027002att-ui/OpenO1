use super::*;
use crate::chat_engine::{ROLE_CHAT, chat_node_into_response_item};
use crate::{EventFilter, OpenO1Runtime, RuntimeResult, SendMessageRequest};
use openo1_core::{ModelResponse, ScriptedMockModelClient};
use openo1_protocol::{ContentItem, EventMsg, Role, TurnAbortReason};
use openo1_storage::{ChatRole, CreateChat, InlineAnnotation};
use tokio::time::{Duration, timeout};

mod reports;

fn node(id: &str, parent: Option<&str>, role: ChatRole) -> ChatNode {
    ChatNode {
        id: id.to_owned(),
        parent_id: parent.map(str::to_owned),
        chat_id: "chat".into(),
        branch_id: "branch".into(),
        role,
        content_text: id.into(),
        branch_role: Default::default(),
        visibility: Default::default(),
        revert_group_id: None,
        dream_state: Default::default(),
        depth: 0,
        seq: 0,
        preview_text: String::new(),
        reasoning_text: None,
        attachments: vec![],
        annotations: vec![],
        reactions: vec![],
        tool_calls: vec![],
        usage: None,
        metadata: Default::default(),
        created_at_ms: 0,
    }
}

fn large_context() -> ContextManager {
    let mut history = ContextManager::new();
    history.record_items((0..40).map(|_| ResponseItem::message(Role::User, "x".repeat(16_000))));
    history
}

#[test]
fn turn_moves_history_once_and_preserves_the_view_and_multimodal_user() {
    let mut history = large_context();
    assert!(history.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS));
    let view = history.compaction_view().cloned();
    let slot = BranchSlot::default();
    let mut user = node("question", Some("previous"), ChatRole::User);
    user.attachments.push(ContentItem::image_artifact(
        "image",
        "image/png",
        None,
        None,
        None,
    ));
    user.annotations.push(InlineAnnotation {
        id: "annotation".into(),
        reply: false,
        target_node_id: "previous".into(),
        quote: "quoted".into(),
        note: "note".into(),
        start_offset: None,
        end_offset: None,
        source_file: None,
        source_line: None,
    });
    let expected = chat_node_into_response_item(user.clone(), "").unwrap();
    let first_text = |history: &ContextManager| {
        let ResponseItem::Message { content, .. } = &history.items()[0] else {
            panic!()
        };
        content[0].as_text().unwrap().as_ptr()
    };
    let original = first_text(&history);
    slot.store("previous".into(), history);
    assert!(
        slot.take_for_turn(&node("other", None, ChatRole::User))
            .is_none()
    );
    let moved = slot.take_for_turn(&user).unwrap();
    assert_eq!(first_text(&moved), original);
    assert_eq!(moved.compaction_view(), view.as_ref());
    assert_eq!(moved.items().last(), Some(&expected));
    assert_eq!(moved.items().len(), 41);
    slot.store(user.id.clone(), moved);
    let same_leaf = slot.take_for_turn(&user).unwrap();
    assert_eq!(same_leaf.items().len(), 41);
    drop(same_leaf);
    assert!(slot.report_prompt(Some("question")).is_none());
}

#[test]
fn report_preview_does_not_advance_compaction_or_cache_temporary_instructions() {
    let slot = BranchSlot::default();
    let mut history = large_context();
    let mut preview = history.clone();
    assert!(preview.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS));
    slot.store("leaf".into(), history);
    let mut prompt = slot.report_prompt(Some("leaf")).unwrap();
    assert_eq!(prompt, preview.for_prompt());
    prompt.push(ResponseItem::message(Role::User, "temporary"));
    history = slot
        .take_for_turn(&node("leaf", None, ChatRole::User))
        .unwrap();
    assert!(history.compaction_view().is_none());
    assert!(history.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS));
    assert_eq!(history.for_prompt(), preview.for_prompt());
    slot.store("leaf".into(), history);
    let report = node("report", Some("leaf"), ChatRole::Assistant);
    slot.advance_report(Some("stale"), &report);
    assert!(slot.report_prompt(Some("report")).is_none());
    assert_eq!(
        slot.report_prompt(Some("leaf")).unwrap(),
        preview.for_prompt()
    );
    slot.advance_report(Some("leaf"), &report);
    preview.record_item(ResponseItem::message(Role::Assistant, "report"));
    assert_eq!(
        slot.report_prompt(Some("report")).unwrap(),
        preview.for_prompt()
    );
}

#[test]
fn over_budget_report_without_a_safe_split_preserves_the_original_prompt() {
    let slot = BranchSlot::default();
    let mut history = ContextManager::new();
    history.record_items(
        (0..=KEEP_LAST_ITEMS).map(|_| ResponseItem::message(Role::User, "x".repeat(40_000))),
    );
    assert!(history.estimated_tokens() > MAX_CHAT_HISTORY_TOKENS);
    assert!(!history.compact_if_needed(MAX_CHAT_HISTORY_TOKENS, KEEP_LAST_ITEMS));
    let expected = history.for_prompt();
    slot.store("leaf".into(), history);
    assert_eq!(slot.report_prompt(Some("leaf")).unwrap(), expected);
    let moved = slot
        .take_for_turn(&node("leaf", None, ChatRole::User))
        .unwrap();
    assert!(moved.compaction_view().is_none());
    assert_eq!(moved.items(), expected);
}

#[test]
fn client_and_model_changes_detach_private_history_without_holding_clients_alive() {
    let cache = BranchContextCache::default();
    let client: Arc<dyn ModelClient> = Arc::new(ScriptedMockModelClient::new());
    let original = cache.slot("chat", "branch", &client, "model-a", "");
    let mut history = ContextManager::new();
    history.record_items([
        ResponseItem::message(Role::User, "question"),
        ResponseItem::reasoning("private"),
        ResponseItem::message(Role::Assistant, "reply"),
    ]);
    original.store("leaf".into(), history);
    let warm = cache.slot("chat", "branch", &client, "model-a", "");
    assert!(Arc::ptr_eq(&original, &warm));
    assert_eq!(
        warm.report_prompt(Some("leaf")).unwrap(),
        [
            ResponseItem::message(Role::User, "question"),
            ResponseItem::message(Role::Assistant, "reply"),
        ]
    );
    let history = warm
        .take_for_turn(&node("next", Some("leaf"), ChatRole::User))
        .unwrap();
    assert_eq!(history.items()[1].reasoning_text(), Some("private"));
    let changed = cache.slot("chat", "branch", &client, "model-b", "");
    assert!(!Arc::ptr_eq(&original, &changed));
    original.store("late".into(), history);
    assert!(changed.report_prompt(Some("late")).is_none());
    let weak = Arc::downgrade(&client);
    drop(client);
    assert!(weak.upgrade().is_none());
    let new_client: Arc<dyn ModelClient> = Arc::new(ScriptedMockModelClient::new());
    let reloaded = cache.slot("chat", "branch", &new_client, "model-b", "");
    assert!(!Arc::ptr_eq(&changed, &reloaded));
    assert_eq!(cache.0.lock().unwrap().len(), 1);
}

#[test]
fn stale_turn_and_report_do_not_revive_an_invalidated_branch() {
    let cache = BranchContextCache::default();
    let client: Arc<dyn ModelClient> = Arc::new(ScriptedMockModelClient::new());
    let slot = |chat: &str, branch: &str| cache.slot(chat, branch, &client, "mock", "");
    let previous = slot("chat", "branch");
    let unrelated = slot("other", "branch");
    let sibling = slot("chat", "sibling");
    previous.store("leaf".into(), large_context());
    // Simulate expiry of interrupt_and_wait while a model still owns a slot.
    cache.invalidate_chat("chat");
    let current = slot("chat", "branch");
    assert!(!Arc::ptr_eq(&previous, &current));
    assert!(!Arc::ptr_eq(&sibling, &slot("chat", "sibling")));
    assert!(Arc::ptr_eq(&unrelated, &slot("other", "branch")));
    previous.advance_report(
        Some("leaf"),
        &node("report", Some("leaf"), ChatRole::Assistant),
    );
    previous.store("late".into(), ContextManager::new());
    assert!(current.report_prompt(Some("late")).is_none());
    assert!(current.report_prompt(Some("report")).is_none());
    assert!(Arc::ptr_eq(&current, &slot("chat", "branch")));
    for index in 0..MAX_CACHED_BRANCH_CONTEXTS {
        slot("another", &index.to_string());
    }
    assert_eq!(cache.0.lock().unwrap().len(), MAX_CACHED_BRANCH_CONTEXTS);
}

#[tokio::test]
async fn rebuild_keeps_the_full_lineage_and_stops_at_reverted_ancestors() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let chat = runtime.create_chat(CreateChat::default()).await?;
    let engine = runtime.chat_engine();
    let db = runtime.storage().db();
    let id = chat.id.clone();
    let branch = chat.active_branch_id.clone();
    db.write_tx(move |tx| {
        tx.execute(
            "WITH RECURSIVE spine(depth) AS (
                 VALUES(0) UNION ALL SELECT depth + 1 FROM spine WHERE depth < 1000
             )
             INSERT INTO chat_nodes (id, chat_id, parent_id, branch_id, depth, seq,
                                     role, content_text, created_at_ms)
             SELECT 'n' || depth, ?1, CASE WHEN depth > 0 THEN 'n' || (depth - 1) END,
                    CASE WHEN depth < 500 THEN 'ancestor' ELSE ?2 END, depth, depth + 1,
                    'user', 'msg-' || depth, 1
             FROM spine",
            [&id, &branch],
        )?;
        tx.execute(
            "UPDATE chats SET active_leaf_node_id='n1000' WHERE id=?1",
            [&id],
        )?;
        Ok(())
    })
    .await?;
    for start in [0, 753] {
        if start == 753 {
            db.write_tx(|tx| {
                tx.execute(
                    "UPDATE chat_nodes SET visibility='reverted' WHERE id='n752'",
                    [],
                )?;
                Ok(())
            })
            .await?;
        }
        let history = engine
            .rebuild_lineage_context(&chat.id, &chat.active_branch_id, Some("n1000"), "")
            .await?;
        let expected_texts: Vec<_> = (start..=1000)
            .map(|index| format!("msg-{index}"))
            .collect();
        assert_eq!(history.items().len(), expected_texts.len());
        for (item, txt) in history.items().iter().zip(expected_texts.iter()) {
            match item {
                ResponseItem::Message { role: Role::User, content } => {
                    assert_eq!(content.first().and_then(|c| c.as_text()), Some(txt.as_str()));
                    assert!(
                        content
                            .get(1)
                            .and_then(|c| c.as_text())
                            .is_some_and(|t| t.starts_with("当前时间："))
                    );
                }
                other => panic!("expected user message, got {other:?}"),
            }
        }
    }
    let stale = engine
        .rebuild_lineage_context(&chat.id, &chat.active_branch_id, Some("n999"), "")
        .await
        .unwrap_err();
    assert_eq!(stale.error_code(), "chat_branch_changed");
    runtime.shutdown().await
}

#[tokio::test]
async fn failed_tool_step_is_excluded_when_rebuilding_the_next_turn() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let model = Arc::new(ScriptedMockModelClient::new());
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    let chat = runtime.create_chat(CreateChat::default()).await?;
    let resolved = runtime.model_pool().resolve_role(ROLE_CHAT).await?;
    let slot = runtime.chat_engine().branch_contexts.slot(
        &chat.id,
        &chat.active_branch_id,
        &resolved.client,
        &resolved.model,
        "",
    );
    for (question, answer) in [
        ("first", "saved"),
        ("second", "uncommitted"),
        ("third", "recovered"),
    ] {
        let mut items = vec![ResponseItem::message(Role::Assistant, answer)];
        if question == "second" {
            // Exhaust the mock after the tool step, leaving only the user node committed.
            items.push(ResponseItem::FunctionCall {
                call_id: "failed-tool".into(),
                name: "missing_tool".into(),
                arguments: "{}".into(),
            });
        }
        model
            .push_response(ModelResponse {
                items,
                ..Default::default()
            })
            .await;
        let sent = runtime
            .send_message(
                &chat.id,
                SendMessageRequest {
                    content: question.into(),
                    ..Default::default()
                },
            )
            .await?;
        let leaf = timeout(
            Duration::from_secs(10),
            runtime.wait_for_chat_turn(&chat.id),
        )
        .await
        .expect("history rebuild stalled the chat")?
        .unwrap();
        if question == "second" {
            assert_eq!(leaf.id, sent.user_node.id);
            assert!(slot.history.lock().unwrap().is_none());
        } else {
            assert_eq!(leaf.content_text, answer);
            assert!(slot.report_prompt(Some(&leaf.id)).is_some());
        }
    }
    let requests = model.recorded_requests().await;
    assert_eq!(requests.len(), 4);
    let last_input = &requests.last().unwrap().input;
    assert_eq!(last_input.len(), 4);
    for (idx, expected_text) in [(0, "first"), (2, "second"), (3, "third")] {
        match &last_input[idx] {
            ResponseItem::Message { role: Role::User, content } => {
                assert_eq!(content.first().and_then(|c| c.as_text()), Some(expected_text));
                assert!(
                    content
                        .get(1)
                        .and_then(|c| c.as_text())
                        .is_some_and(|t| t.starts_with("当前时间："))
                );
            }
            other => panic!("expected user message at {idx}, got {other:?}"),
        }
    }
    assert_eq!(last_input[1], ResponseItem::message(Role::Assistant, "saved"));
    runtime.shutdown().await?;
    Ok(())
}

#[tokio::test]
async fn missing_history_aborts_before_model_call_and_releases_the_reservation() -> RuntimeResult<()>
{
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let model = Arc::new(ScriptedMockModelClient::new());
    model
        .push_response(ModelResponse {
            items: vec![ResponseItem::message(
                Role::Assistant,
                "must not be generated",
            )],
            usage: Default::default(),
        })
        .await;
    runtime
        .model_pool()
        .set_override_client(model.clone(), "mock", false);
    let chat = runtime.create_chat(CreateChat::default()).await?;
    let engine = runtime.chat_engine();
    let mut user = node("missing-user", None, ChatRole::User);
    user.chat_id.clone_from(&chat.id);
    user.branch_id.clone_from(&chat.active_branch_id);
    let zone1 = engine.resolve_locked_zone1(&chat, false, false).await?;
    let resolved = runtime.model_pool().resolve_role(ROLE_CHAT).await?;
    let mut events = runtime.subscribe_events(EventFilter::default());
    let turn = engine
        .spawn_assistant_turn(chat.clone(), user, zone1, resolved, None)
        .await?;
    timeout(Duration::from_secs(10), async {
        let mut observed = Vec::new();
        while let Some(event) = events.recv().await {
            match event.event {
                EventMsg::TurnStarted { turn_id } if turn_id == turn => observed.push("start"),
                EventMsg::Error { .. } => observed.push("error"),
                EventMsg::TurnAborted { turn_id, reason } if turn_id == turn => {
                    assert_eq!(reason, TurnAbortReason::Error);
                    observed.push("abort");
                    break;
                }
                EventMsg::TurnComplete { .. } => panic!("history failure became a success"),
                _ => {}
            }
        }
        assert_eq!(observed, ["start", "error", "abort"]);
        assert!(engine.wait_for_turn(&chat.id).await.unwrap().is_none());
    })
    .await
    .expect("history failure stalled the chat");
    assert!(model.recorded_requests().await.is_empty());
    assert_eq!(engine.active_chat_count(), 0);
    runtime.shutdown().await?;
    Ok(())
}
