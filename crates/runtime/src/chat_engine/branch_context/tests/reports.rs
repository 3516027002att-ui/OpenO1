use super::*;
use openo1_core::{DeltaCallback, ModelClient, ModelError, ModelRequest};
use openo1_storage::{
    AppendChatNode, CreateWorkNotification, Storage, WorkNotificationKind, WorkNotificationStatus,
};
use serde_json::json;
use tokio_util::sync::CancellationToken;

// Model the concurrent writer deterministically between the prompt snapshot
// and the report write, without relying on thread interleavings or sleeps.
struct AdvanceHead {
    storage: Storage,
    next: AppendChatNode,
}

#[async_trait::async_trait]
impl ModelClient for AdvanceHead {
    async fn generate(
        &self,
        _: ModelRequest,
        _: Option<DeltaCallback>,
        _: CancellationToken,
    ) -> Result<ModelResponse, ModelError> {
        self.storage
            .chats()
            .append_node(self.next.clone())
            .await
            .unwrap();
        Ok(ModelResponse {
            items: vec![ResponseItem::message(Role::Assistant, "stale report")],
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn a_report_never_moves_to_a_different_head_during_synthesis() -> RuntimeResult<()> {
    let home = tempfile::tempdir()?;
    let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
    let engine = runtime.chat_engine();
    let storage = runtime.storage();
    for (initially_empty, fork) in [(true, false), (false, false), (false, true)] {
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let mut next: AppendChatNode = serde_json::from_value(json!({
            "chat_id": chat.id, "role": "user", "content_text": "before synthesis"
        }))?;
        let original_head = if initially_empty {
            None
        } else {
            Some(storage.chats().append_node(next.clone()).await?)
        };
        if fork {
            next.branch_id = Some("other-branch".into());
        }
        next.content_text = "new head".into();
        runtime.model_pool().set_override_client(
            Arc::new(AdvanceHead {
                storage: storage.clone(),
                next,
            }),
            "mock",
            false,
        );
        let resolved = runtime.model_pool().resolve_role(ROLE_CHAT).await?;
        let slot = engine.branch_contexts.slot(
            &chat.id,
            &chat.active_branch_id,
            &resolved.client,
            &resolved.model,
            "",
        );
        let original = original_head.map(|head| {
            let history =
                ContextManager::from_parts(vec![chat_node_to_response_item(&head).unwrap()], None);
            slot.store(head.id.clone(), history);
            head.id
        });
        let work = storage
            .works()
            .create_work(serde_json::from_value(json!({
                "parent_chat_id": chat.id, "prompt": "report"
            }))?)
            .await?;
        let notification = storage
            .works()
            .enqueue_work_notification(CreateWorkNotification {
                work_id: work.id.clone(),
                chat_id: chat.id.clone(),
                batch_id: None,
                kind: WorkNotificationKind::Completed,
                summary: "original brief".into(),
                payload: json!({}),
            })
            .await?;

        engine.try_deliver_pending_work_reports(&chat.id).await;
        assert_eq!(engine.active_chat_count(), 0);
        let leaf = engine.wait_for_turn(&chat.id).await?.unwrap();
        assert_eq!(leaf.content_text, "new head");
        assert_eq!(leaf.parent_id, original);
        assert_eq!(leaf.branch_id != chat.active_branch_id, fork);
        let pending = storage
            .works()
            .list_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, notification.id);
        assert_eq!(pending[0].status, WorkNotificationStatus::Unread);
        assert_eq!(
            slot.history
                .lock()
                .unwrap()
                .as_ref()
                .map(|h| h.leaf.clone()),
            original
        );

        // Retry from a fresh snapshot. The new leaf must be present exactly once
        // and the first synthetic response must be absent from both histories.
        let retry = Arc::new(ScriptedMockModelClient::new());
        retry
            .push_response(ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "fresh report")],
                ..Default::default()
            })
            .await;
        runtime
            .model_pool()
            .set_override_client(retry.clone(), "mock", false);
        engine.try_deliver_pending_work_reports(&chat.id).await;
        let reports = retry.recorded_requests().await;
        assert_eq!(reports.len(), 1);
        let input = &reports[0].input;
        assert_eq!(input.len(), if initially_empty { 2 } else { 3 });
        assert_eq!(
            input[input.len() - 2],
            chat_node_to_response_item(&leaf).unwrap()
        );
        let report = engine.wait_for_turn(&chat.id).await?.unwrap();
        assert_eq!(report.parent_id.as_ref(), Some(&leaf.id));
        assert_eq!(report.branch_id, leaf.branch_id);
        assert_eq!(report.content_text, "fresh report");
        let works = storage.works();
        assert!(
            works
                .work_history(&work.id, None, 1)
                .await?
                .events
                .is_empty()
        );
        // A legacy daemon wrote a duplicate right before chat_node_updated.
        // Keep the real task response even when both texts are identical.
        let scope = openo1_protocol::EventScope {
            chat_id: Some(chat.id.clone()),
            work_id: Some(work.id.clone()),
            ..Default::default()
        };
        let body = openo1_protocol::EventMsg::AgentMessage {
            message: report.content_text.clone(),
            role: None,
        };
        let original = works.append_event(scope.clone(), body.clone()).await?;
        works.append_event(scope.clone(), body).await?;
        works
            .append_event(
                scope,
                openo1_protocol::EventMsg::ChatNodeUpdated {
                    chat_id: chat.id.clone(),
                    node_id: report.id.clone(),
                    branch_id: report.branch_id.clone(),
                    kind: "work_report_created".into(),
                },
            )
            .await?;
        let page = works.work_history(&work.id, None, 1).await?;
        assert_eq!(page.events.len(), 1);
        assert_eq!(page.events[0].seq, original.seq);
        assert!(page.next_before.is_none());
        let delivered = storage
            .works()
            .list_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(delivered.len(), 1);
        assert_eq!(delivered[0].status, WorkNotificationStatus::Delivered);
    }
    runtime.shutdown().await
}
