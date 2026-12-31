//! Chat writes run independently of selection changes. A receipt may settle
//! its own draft or undo group, but cannot choose a newer view's branch.
use std::sync::Arc;
use crate::app::replay::{Replay, Review, uncertain};

use crate::api::dto::{ChatNode, ChatNodeMutationResult, ChatResponse, ChatRevertResult, ChatRole,
    EditNodeRequest, NodeReactionsResponse, NodeVisibility, UndoRevertResult};
use crate::api::{ApiError, Client};
use crate::app::state::{ChatWrite, PendingWrite, RetryEdit, RevertGroup};
use crate::app::{AppState, Command, ConnPhase, ToastKind, UiHint, apply};
use crate::features::chat;
use crate::ui::{Root, inline_files};

struct Ticket {
    key: (String, ChatWrite),
    pending: PendingWrite,
    branch: Option<String>,
    selection: u64,
    context: u64,
    turn: u64,
    window: u64,
    inline: Option<inline_files::Layout>,
}

fn ready(app: &AppState) -> bool {
    !app.is_preview() && app.conn.phase == ConnPhase::Ready && app.conn.resync_pending.is_none()
}

impl Ticket {
    fn start(app: &mut AppState, chat_id: &str, kind: ChatWrite) -> Option<Self> {
        if !ready(app) || chat_id.is_empty() || app.chat.chat_id.as_deref() != Some(chat_id) {
            return None;
        }
        let key = (chat_id.to_owned(), kind);
        let Some(pending) = app.begin_chat_write(&key) else {
            app.toast(ToastKind::Info, "上次操作仍在处理中");
            return None;
        };
        Some(Self {
            key, pending, branch: app.chat.branch_id.clone(), selection: app.chat.generation,
            context: app.chat.context_generation, turn: app.chat.turn_generation,
            window: app.chat.window_generation,
            inline: None,
        })
    }

    fn finish<T>(
        &self, root: &mut Root, result: Result<T, ApiError>,
        committed: impl FnOnce(&mut Root, &T),
        apply: fn(&mut AppState, Result<T, ApiError>) -> UiHint,
    ) -> UiHint {
        let app = &mut root.app;
        if !app.finish_chat_write(&self.key, self.pending.operation) { return UiHint::None; }
        let current = ready(app) && self.pending.current(&app.conn);
        // A verified receipt from the same daemon still owns its local
        // draft or undo group, even if the event stream has been replaced.
        if let Ok(response) = &result { committed(root, response); }
        let app = &mut root.app;
        if self.key.1 == ChatWrite::Tree && (result.is_ok() || matches!(&result, Err(e) if uncertain(e))) {
            app.refresh_after_chat_write(&self.key.0);
        }
        if !current { return UiHint::None; }
        if app.chat.chat_id.as_ref() != Some(&self.key.0) { return UiHint::None; }
        let selected = self.selection == app.chat.generation && self.branch == app.chat.branch_id;
        // A verified tree success only reports its side effects and requests
        // a fresh snapshot. That remains useful after its own SSE branch change.
        if !selected && !(result.is_ok() && self.key.1 == ChatWrite::Tree) {
            if result.is_ok() && matches!(self.key.1, ChatWrite::Reaction(_)) { app.chat.stale = true; }
            return UiHint::None;
        }
        match &self.key.1 {
            ChatWrite::Interrupt(turn) if self.turn != app.chat.turn_generation
                || !app.chat.live.as_ref().is_some_and(|live| live.active && live.turn_id == *turn) =>
                return UiHint::None,
            ChatWrite::Reaction(_) if self.context != app.chat.context_generation
                || self.window != app.chat.window_generation || app.chat.stale || app.chat.loading =>
            {
                if result.is_ok() { app.chat.stale = true; }
                return UiHint::None;
            }
            _ => {}
        }
        if matches!(&result, Err(ApiError::Transport(_) | ApiError::Decode(_))) {
            app.chat.stale = true;
        }
        apply(app, result)
    }
}

fn visible<'a>(app: &'a AppState, chat_id: &str, node_id: &str) -> Option<&'a ChatNode> {
    if node_id.is_empty() || app.chat.branch_id.as_deref().is_none_or(str::is_empty) { return None; }
    // A shared ancestor can carry a different branch_id from its current leaf.
    app.chat.node(node_id).filter(|n| n.chat_id == chat_id && n.visibility == NodeVisibility::Visible)
}

fn mismatch() -> ApiError {
    ApiError::Decode("会话操作回执与请求不符，请核对最新消息".into())
}

fn validate_edit(
    response: ChatNodeMutationResult, chat_id: &str, node_id: &str, parent: &Option<String>,
    depth: u32, branch: &str, content: &str,
) -> Result<ChatNodeMutationResult, ApiError> {
    let out = &response.outcome;
    let n = &out.node;
    if n.chat_id != chat_id || n.id.is_empty() || n.id == node_id || n.parent_id != *parent
        || n.depth != depth || n.role != ChatRole::User || n.content_text != content
        || n.visibility != NodeVisibility::Visible || n.branch_id.is_empty()
        || n.branch_id == branch || n.branch_id != out.new_branch_id
        || !out.side_effects.affected_node_ids.iter().any(|id| id == node_id)
    {
        return Err(mismatch());
    }
    Ok(response)
}

fn validate_revert(
    response: ChatRevertResult, node_id: &str, parent: &Option<String>,
) -> Result<ChatRevertResult, ApiError> {
    let out = &response.outcome;
    let affected = &out.side_effects.affected_node_ids;
    if out.revert_group_id.trim().is_empty() || out.reverted_count != affected.len() as u64
        || !affected.iter().any(|id| id == node_id) || out.new_active_leaf_node_id != *parent
    {
        return Err(mismatch());
    }
    Ok(response)
}

fn validate_undo(
    response: UndoRevertResult, chat_id: &str, group_id: &str, expected: u64,
) -> Result<UndoRevertResult, ApiError> {
    if response.chat_id != chat_id || response.revert_group_id != group_id
        || response.restored_count != expected || expected == 0 { return Err(mismatch()); }
    Ok(response)
}

fn validate_branch(
    response: ChatResponse, chat_id: &str, branch_id: &str,
) -> Result<ChatResponse, ApiError> {
    if response.chat.id != chat_id || response.chat.active_branch_id != branch_id {
        return Err(mismatch());
    }
    Ok(response)
}

fn validate_reaction(
    response: NodeReactionsResponse, chat_id: &str, node_id: &str,
) -> Result<NodeReactionsResponse, ApiError> {
    if response.chat_id != chat_id || response.node_id != node_id { return Err(mismatch()); }
    Ok(response)
}

fn remember(app: &mut AppState, chat_id: &str, receipt: &ChatRevertResult) {
    let out = &receipt.outcome;
    let groups = app.revert_groups.entry(chat_id.to_owned()).or_default();
    if !groups.iter().any(|g| g.id == out.revert_group_id) {
        groups.push(RevertGroup {
            id: out.revert_group_id.clone(),
            count: out.reverted_count,
            cancelled_count: receipt.cancelled_work_ids.len(),
        });
    }
}

fn restored(app: &mut AppState, chat_id: &str, group_id: &str) {
    if let Some(groups) = app.revert_groups.get_mut(chat_id) {
        groups.retain(|group| group.id != group_id);
        if groups.is_empty() { app.revert_groups.remove(chat_id); }
    }
}

fn finish_undo(
    ticket: &Ticket, root: &mut Root, group_id: &str, result: Result<UndoRevertResult, ApiError>,
) -> UiHint {
    // Another client may have undone the group already. A generic 404,
    // an unrelated missing entity or a stale connection cannot retire it.
    let checked = match result {
        Err(ApiError::Api { status: 404, code, details, .. }) if ready(&root.app)
            && ticket.pending.current(&root.app.conn) && code == "not_found"
            && details.get("entity").and_then(|v| v.as_str()) == Some("revert_group")
            && details.get("id").and_then(|v| v.as_str()) == Some(group_id) => Ok(None),
        other => other.map(|receipt| {
            let cancelled = root.app.revert_groups.get(&ticket.key.0)
                .and_then(|groups| groups.iter().find(|g| g.id == group_id))
                .map_or(0, |group| group.cancelled_count);
            Some((receipt, cancelled))
        }),
    };
    ticket.finish(root, checked, |root, _| restored(&mut root.app, &ticket.key.0, group_id),
        |app, checked| match checked {
            Ok(None) => {
                app.chat.stale = true;
                app.toast(ToastKind::Info, "这组撤回记录已失效，正在刷新会话");
                UiHint::Instant
            }
            Ok(Some(receipt)) => apply::undo_revert(app, Ok(receipt)),
            Err(error) => apply::undo_revert(app, Err(error)),
        })
}

fn same_edit(old: &EditNodeRequest, new: &EditNodeRequest) -> bool {
    // Deliberately exhaustive: a new request field must participate too.
    let EditNodeRequest { content, attachments, annotations, cancel_running_works, cancel_work_ids, revert_turn_l_a2, regenerate } = new;
    old.content == *content && old.attachments == *attachments && old.annotations == *annotations
        && old.cancel_running_works == *cancel_running_works && old.revert_turn_l_a2 == *revert_turn_l_a2
        && old.cancel_work_ids == *cancel_work_ids
        && old.regenerate == *regenerate
}

fn editor_key(root: &Root) -> Option<(String, String, String)> {
    let app = &root.app;
    let (chat, branch) = app.draft_owner.as_ref()?;
    let node = root.ui.editing_node.as_ref()?;
    if !ready(app) || app.chat.chat_id.as_ref() != Some(chat)
        || app.chat.branch_id.as_ref() != Some(branch) || app.tree_write_pending(chat)
        || visible(app, chat, node).is_none() || root.ui.edit_draft.is_composing()
    {
        return None;
    }
    Some((chat.clone(), branch.clone(), node.clone()))
}

pub fn edit_review(root: &Root) -> Option<Review> {
    let key = editor_key(root)?;
    let previous = root.app.edit_retries.get(&key)?;
    let node = root.app.chat.node(&key.2)?;
    let draft = root.ui.edit_draft.text.as_str();
    let submitted = previous.request.content.as_str();
    if !inline_files::layout(root, node).map_or(draft == submitted,
        |layout| layout.matches_edit(node, draft, submitted)) { return None; }
    previous.replay.needed(&root.app.conn, root.app.chat.generation)
}

pub fn acknowledge_edit(root: &mut Root, shown: &Review) {
    if edit_review(root).as_ref() != Some(shown) { return; }
    let Some(key) = editor_key(root) else { return; };
    let app = &mut root.app;
    if let Some(previous) = app.edit_retries.get_mut(&key) {
        previous.replay.acknowledge(&app.conn, app.chat.generation, shown);
    }
}

fn prepare_edit(
    app: &mut AppState, ticket: &Ticket, node_id: &str, req: EditNodeRequest, new_key: String,
) -> Option<(Arc<EditNodeRequest>, String, Option<RetryEdit>)> {
    let branch = ticket.branch.as_ref().expect("visible node has a selected branch");
    let target = (ticket.key.0.clone(), branch.clone(), node_id.to_owned());
    if let Some(prev) = app.edit_retries.get_mut(&target)
        && same_edit(&prev.request, &req)
    {
        let Some(reuse) = prev.replay.approved(&app.conn, ticket.selection) else {
            app.finish_chat_write(&ticket.key, ticket.pending.operation);
            app.toast(ToastKind::Warning, "请先核对上次编辑结果，避免重复生成。");
            return None;
        };
        // The review already binds the current editor/selection. A second
        // key for the exact same reviewed edit could regenerate its answer.
        if reuse {
            let previous = prev.clone();
            prev.pending = ticket.pending;
            prev.reopened = false;
            prev.replay = prev.replay.retry(ticket.pending.operation);
            return Some((Arc::clone(&prev.request), prev.key.clone(), Some(previous)));
        }
    }
    let request = Arc::new(req);
    let previous = app.edit_retries.insert(target, RetryEdit {
        pending: ticket.pending, replay: Replay::new(&app.conn, ticket.pending.operation),
        reopened: false,
        request: Arc::clone(&request), key: new_key.clone(),
    });
    Some((request, new_key, previous))
}

fn finish_edit(
    ticket: &Ticket, root: &mut Root, source: &str, previous: Option<&RetryEdit>,
    result: Result<ChatNodeMutationResult, ApiError>,
) -> UiHint {
    let target = (ticket.key.0.clone(), ticket.branch.clone().unwrap_or_default(), source.to_owned());
    let owns = root.app.chat_writes.get(&ticket.key)
        .is_some_and(|write| write.pending == ticket.pending && write.daemon.same_daemon(&root.app))
        && root.app.edit_retries.get(&target).is_some_and(|edit| edit.pending == ticket.pending);
    let same_editor = owns && root.app.edit_retries.get(&target).is_some_and(|edit| !edit.reopened);
    let current = ready(&root.app) && ticket.pending.current(&root.app.conn);
    let unsent = matches!(&result, Err(ApiError::Invalid(_)));
    if owns && (unsent || result.is_ok() || (current && !matches!(&result, Err(error) if uncertain(error)))) {
        root.app.edit_retries.remove(&target);
        if unsent && let Some(mut previous) = previous.cloned() {
            previous.replay.invalidate_review(ticket.pending.operation);
            root.app.edit_retries.insert(target, previous);
        }
    }
    ticket.finish(root, result, |root, response| {
        let node = &response.outcome.node;
        let mut submitted = node.content_text.as_str();
        if owns && let Some(layout) = &ticket.inline {
            submitted = layout.body(node);
            root.ui.inline_files.remember(node, layout.clone());
        }
        if same_editor && let Some(branch) = ticket.branch.as_deref() {
            // validate_edit has compared the echoed content byte-for-byte
            // with the request, including any leading or trailing whitespace.
            super::drafts::settle_edit(root, &ticket.key.0, branch, source, submitted);
        }
    }, apply::node_mutation)
}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    let app = &mut root.app;
    if !ready(app) {
        if !app.is_preview() { app.toast(ToastKind::Warning, "连接恢复后可更改会话"); }
        return;
    }
    let add = matches!(cmd, C::AddReaction { .. });
    match cmd {
        C::Interrupt { chat_id, turn_id } => {
            if !app.health.as_ref().is_some_and(|h| h.chat_interrupt_turn_id) {
                app.toast(ToastKind::Warning, "请更新本机服务后再停止指定回合");
                return;
            }
            if turn_id.trim().is_empty() || !app.chat.live.as_ref().is_some_and(|live|
                live.active && live.turn_id.as_deref() == Some(turn_id.as_str())) {
                return;
            }
            let kind = ChatWrite::Interrupt(Some(turn_id.clone()));
            let Some(ticket) = Ticket::start(app, &chat_id, kind) else { return; };
            super::spawn_job(root, client, move |c| {
                let response = chat::interrupt(c, &chat_id, &turn_id)?;
                if response.chat_id != chat_id { return Err(mismatch()); }
                Ok(response)
            }, move |root, result| ticket.finish(root, result, |_, _| {}, apply::interrupt))
        }
        C::EditNode { chat_id, node_id, mut req, idem } => {
            let Some(node) = visible(&root.app, &chat_id, &node_id) else { return; };
            if node.role != ChatRole::User || root.ui.editing_node.as_ref() != Some(&node_id)
                || root.ui.edit_draft.is_composing() || root.ui.edit_draft.text != req.content
                || crate::ui::slash::is_compact_command(&req.content)
                || crate::ui::slash::Field::Chat.issue_for(root, &req.content).is_some()
                || req.content.trim().is_empty() || idem.is_empty() { return; }
            let (parent, depth, branch) = (node.parent_id.clone(), node.depth, node.branch_id.clone());
            let inline = inline_files::layout(root, node).map(|layout| layout.edit(node, &mut req.content));
            let app = &mut root.app;
            let Some(mut ticket) = Ticket::start(app, &chat_id, ChatWrite::Tree) else { return; };
            ticket.inline = inline;
            let Some((req, idem, previous)) = prepare_edit(app, &ticket, &node_id, req, idem) else { return; };
            let source = node_id.clone();
            super::spawn_job(root, client, move |c| {
                let response = chat::edit_node(c, &chat_id, &node_id, &req, &idem)?;
                validate_edit(response, &chat_id, &node_id, &parent, depth, &branch, &req.content)
            }, move |root, result| finish_edit(&ticket, root, &source, previous.as_ref(), result))
        }
        C::RevertNode { chat_id, node_id, req, idem } => {
            let Some(node) = visible(app, &chat_id, &node_id) else { return; };
            if idem.is_empty() { return; }
            let parent = node.parent_id.clone();
            let Some(ticket) = Ticket::start(app, &chat_id, ChatWrite::Tree) else { return; };
            super::spawn_job(root, client, move |c| {
                let response = chat::revert_node(c, &chat_id, &node_id, &req, &idem)?;
                validate_revert(response, &node_id, &parent)
            }, move |root, result| ticket.finish(root, result,
                |root, receipt| remember(&mut root.app, &ticket.key.0, receipt), apply::revert))
        }
        C::UndoRevert { chat_id, group_id } => {
            let Some(group) = app.revert_groups.get(&chat_id)
                .and_then(|groups| groups.iter().find(|g| g.id == group_id)) else { return; };
            let expected = group.count;
            let Some(ticket) = Ticket::start(app, &chat_id, ChatWrite::Tree) else { return; };
            let requested = group_id.clone();
            super::spawn_job(root, client, move |c| {
                let response = chat::undo_revert(c, &chat_id, &group_id)?;
                validate_undo(response, &chat_id, &group_id, expected)
            }, move |root, result| finish_undo(&ticket, root, &requested, result))
        }
        C::CompactChat { chat_id, expected_branch_id } => {
            if app.chat.chat_id.as_deref() != Some(chat_id.as_str()) || app.chat.compacting {
                return;
            }
            if app.visible_live().is_some_and(|l| l.active) {
                app.toast(ToastKind::Info, "回复结束后即可压缩上下文");
                return;
            }
            if app.health.as_ref().is_none_or(|h| !h.chat_compact) {
                app.toast(ToastKind::Warning, "请更新本机服务后再使用 /compact");
                return;
            }
            let Some(ticket) = Ticket::start(app, &chat_id, ChatWrite::Tree) else { return; };
            app.chat.compacting = true;
            let requested_branch = expected_branch_id.clone();
            super::spawn_job(root, client, move |c| {
                let response = chat::compact(c, &chat_id, expected_branch_id)?;
                if response.chat_id != chat_id {
                    return Err(mismatch());
                }
                Ok(response)
            }, move |root, result| {
                ticket.finish(root, result, |root, res| {
                    let is_same_branch = requested_branch.is_none()
                        || root.app.chat.branch_id.as_deref() == Some(res.branch_id.as_str());
                    if is_same_branch
                        && crate::ui::slash::is_compact_only(&root.ui.composer.text)
                        && !root.ui.composer.is_composing()
                    {
                        root.ui.composer = rune::TextEdit::new("");
                        root.ui.slash = None;
                    }
                }, apply::compacted)
            })
        }
        C::ActivateBranch { chat_id, branch_id } => {
            if branch_id.is_empty() || app.chat.branch_id.as_ref() == Some(&branch_id)
                || !app.chat.tree.as_ref().is_some_and(|tree| tree.chat_id == chat_id
                    && tree.branches.iter().any(|b| b.branch_id == branch_id))
            { return; }
            let Some(ticket) = Ticket::start(app, &chat_id, ChatWrite::Tree) else { return; };
            super::spawn_job(root, client, move |c| {
                let response = chat::activate_branch(c, &chat_id, &branch_id)?;
                validate_branch(response, &chat_id, &branch_id)
            }, move |root, result| ticket.finish(root, result, |_, _| {}, apply::branch_activated))
        }
        C::AddReaction { chat_id, node_id, emoji } | C::RemoveReaction { chat_id, node_id, emoji } => {
            if emoji.trim().is_empty() || visible(app, &chat_id, &node_id).is_none() { return; }
            let Some(ticket) = Ticket::start(app, &chat_id, ChatWrite::Reaction(node_id.clone())) else { return; };
            super::spawn_job(root, client, move |c| {
                let response = if add { chat::add_reaction(c, &chat_id, &node_id, &emoji)? }
                    else { chat::remove_reaction(c, &chat_id, &node_id, &emoji)? };
                validate_reaction(response, &chat_id, &node_id)
            }, move |root, result| ticket.finish(root, result, |_, _| {}, apply::reactions))
        }
        _ => unreachable!("only chat writes are routed here"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{
        Chat, ChatMutationSideEffects, ChatNodeMutationOutcome, ChatRevertOutcome,
        InterruptChatResponse, NodeReaction,
    };
    use crate::app::{state::LiveTurn, window::fixture_node};

    fn setup() -> Root {
        let mut root = Root::new();
        root.app.conn.phase = ConnPhase::Ready;
        root.app.chat.select(Some("a".into()), Some("main".into()));
        root.app.chat.nodes = (0..3).map(fixture_node).collect();
        super::super::drafts::bind(&mut root);
        root
    }

    fn tree(root: &mut Root) -> Ticket {
        Ticket::start(&mut root.app, "a", ChatWrite::Tree).unwrap()
    }

    fn branch(id: &str) -> ChatResponse {
        ChatResponse { chat: Chat {
            temporary: false, reference_memory: true, id: "a".into(), project_id: None, title: "旧标题".into(), title_locked: false,
            pinned: false, archived: false, starred: false, do_not_remember: false,
            active_branch_id: id.into(), active_leaf_node_id: None,
            memory_snapshot_version: 0, memory_snapshot_json: None, reasoning_effort: None,
            execution_tier: Default::default(), external_source: None, external_id: None,
            metadata: serde_json::json!({}), created_at_ms: 0, updated_at_ms: 0, last_message_at_ms: 0,
        }}
    }

    fn revert(group_id: &str) -> ChatRevertResult {
        ChatRevertResult {
            outcome: ChatRevertOutcome {
                revert_group_id: group_id.into(), reverted_count: 2, new_active_leaf_node_id: Some("n0".into()),
                side_effects: ChatMutationSideEffects {
                    affected_node_ids: vec!["n1".into(), "n2".into()],
                    linked_work_ids: vec!["w1".into(), "w2".into()],
                    linked_active_work_ids: vec!["w1".into()],
                    linked_la2_memory_ids: vec!["m1".into(), "m2".into()],
                },
            },
            cancelled_work_ids: vec![], reverted_memory_ids: vec![],
        }
    }

    fn undo(group_id: &str) -> UndoRevertResult {
        UndoRevertResult { chat_id: "a".into(), revert_group_id: group_id.into(), restored_count: 2 }
    }

    fn reaction(node_id: &str, emoji: &str) -> NodeReactionsResponse {
        NodeReactionsResponse {
            chat_id: "a".into(), node_id: node_id.into(),
            reactions: vec![NodeReaction { emoji: emoji.into(), actor: "user".into(), created_at_ms: 0 }],
        }
    }

    fn unauthorized() -> ApiError {
        ApiError::Http { status: 401, body: String::new() }
    }

    #[test]
    fn older_branch_receipt_cannot_select_or_replace_newer_state() {
        for reselect in [true, false] {
            let mut root = setup();
            let ticket = tree(&mut root);
            if reselect {
                root.app.chat.select(Some("b".into()), None);
                root.app.chat.select(Some("a".into()), Some("main".into()));
            } else {
                root.app.chat.switch_branch("new".into());
            }
            let mut current = branch(root.app.chat.branch_id.as_deref().unwrap()).chat;
            current.title = "新标题".into();
            root.app.chats.push(current.clone());
            root.app.chat.live = Some(LiveTurn { active: true, message: "新回复".into(), ..Default::default() });
            ticket.finish(&mut root, Ok(branch("old")), |_, _| {}, apply::branch_activated);
            assert_eq!(root.app.chat.branch_id.as_ref(), Some(&current.active_branch_id));
            assert_eq!(root.app.chats, [current]);
            assert_eq!(root.app.chat.live.as_ref().unwrap().message, "新回复");
            assert!(root.app.chat.stale);
        }
        assert!(validate_branch(branch("main"), "b", "main").is_err());
        assert!(validate_branch(branch("main"), "a", "wrong").is_err());
    }

    #[test]
    fn reconnect_keeps_the_original_write_locked_but_rejects_its_old_auth_error() {
        for stream in [true, false] {
            let mut root = setup();
            let old = tree(&mut root);
            assert!(Ticket::start(&mut root.app, "a", ChatWrite::Tree).is_none());
            root.app.toasts.clear();
            if stream { root.app.conn.stream_generation += 1; }
            else { root.app.conn.resync_generation += 1; }
            assert!(root.app.tree_write_pending("a"));
            assert!(Ticket::start(&mut root.app, "a", ChatWrite::Tree).is_none());
            root.app.toasts.clear();
            old.finish(&mut root, Err(unauthorized()), |_, _| {}, apply::branch_activated);
            assert!(!root.app.tree_write_pending("a"));
            assert_eq!(root.app.conn.phase, ConnPhase::Ready);
            assert!(root.app.toasts.is_empty());
            let current = tree(&mut root);
            current.finish(&mut root, Err(ApiError::Invalid("未启动".into())), |_, _| {}, apply::branch_activated);
            assert!(!root.app.tree_write_pending("a"));
            assert_eq!(root.app.toasts.len(), 1);
        }
    }

    #[test]
    fn another_daemons_receipt_cannot_free_the_new_slot_or_create_a_group() {
        for token_changed in [true, false] {
            let mut root = setup();
            root.app.client = Some(Client::new("http://localhost".into(), "old".into()));
            root.app.conn.stream_epoch = Some("first".into());
            let old = tree(&mut root);
            if token_changed {
                root.app.client = Some(Client::new("http://localhost".into(), "new".into()));
            } else {
                root.app.conn.stream_epoch = Some("second".into());
            }
            assert!(!root.app.tree_write_pending("a"));
            let replacement = tree(&mut root);
            old.finish(&mut root, Ok(revert("old")), |r, receipt| remember(&mut r.app, "a", receipt), apply::revert);
            assert!(root.app.revert_groups.is_empty() && !root.app.chat.stale);
            assert!(root.app.tree_write_pending("a"));
            replacement.finish(&mut root, Ok(revert("new")), |r, receipt| remember(&mut r.app, "a", receipt), apply::revert);
            assert_eq!(root.app.revert_groups["a"].len(), 1);
            assert_eq!(root.app.revert_groups["a"][0].id, "new");
            assert!(!root.app.tree_write_pending("a"));
        }
    }

    #[test]
    fn writes_cannot_start_with_invalid_ownership_or_during_recovery() {
        let mut root = setup();
        assert!(Ticket::start(&mut root.app, "b", ChatWrite::Tree).is_none());
        assert!(visible(&root.app, "b", "n1").is_none());
        assert!(visible(&root.app, "a", "missing").is_none());
        root.app.chat.nodes[0].branch_id = "ancestor".into();
        assert!(visible(&root.app, "a", "n0").is_some());
        root.app.chat.nodes[0].visibility = NodeVisibility::Reverted;
        assert!(visible(&root.app, "a", "n0").is_none());
        let key = ("a".to_owned(), ChatWrite::Tree);
        let send = root.app.begin_chat_write(&key).unwrap();
        assert!(Ticket::start(&mut root.app, "a", ChatWrite::Tree).is_none());
        assert!(root.app.finish_chat_write(&key, send.operation));
        root.app.conn.resync_pending = Some(7);
        assert!(Ticket::start(&mut root.app, "a", ChatWrite::Tree).is_none());
        root.app.conn.resync_pending = None;
        root.app.conn.phase = ConnPhase::Connecting;
        assert!(Ticket::start(&mut root.app, "a", ChatWrite::Tree).is_none());
        assert!(root.app.chat_writes.is_empty());
    }

    #[test]
    fn reactions_are_serial_per_node_and_cannot_replace_newer_snapshots() {
        let mut root = setup();
        let request = |root: &mut Root, id: &str| {
            Ticket::start(&mut root.app, "a", ChatWrite::Reaction(id.into()))
        };
        let first = request(&mut root, "n0").unwrap();
        assert!(request(&mut root, "n0").is_none());
        let second = request(&mut root, "n1").unwrap();
        second.finish(&mut root, Ok(reaction("n1", "新")), |_, _| {}, apply::reactions);
        first.finish(&mut root, Ok(reaction("n0", "好")), |_, _| {}, apply::reactions);
        assert_eq!(root.app.chat.nodes[0].reactions[0].emoji, "好");
        let stale = request(&mut root, "n1").unwrap();
        root.app.chat.context_generation += 1;
        stale.finish(&mut root, Ok(reaction("n1", "旧")), |_, _| {}, apply::reactions);
        assert_eq!(root.app.chat.nodes[1].reactions[0].emoji, "新");
        assert!(validate_reaction(reaction("n1", "旧"), "a", "n0").is_err());
        assert!(validate_reaction(reaction("n1", "旧"), "b", "n1").is_err());
    }

    #[test]
    fn interrupt_is_tied_to_the_original_live_turn() {
        let mut root = setup();
        root.app.chat.live = Some(LiveTurn { active: true, turn_id: Some("t1".into()), ..Default::default() });
        let ticket = Ticket::start(&mut root.app, "a", ChatWrite::Interrupt(Some("t1".into()))).unwrap();
        root.app.chat.turn_generation += 1;
        root.app.chat.live.as_mut().unwrap().turn_id = Some("t2".into());
        ticket.finish(&mut root, Ok(InterruptChatResponse { chat_id: "a".into(), interrupted: true }),
            |_, _| {}, apply::interrupt);
        assert!(root.app.chat.live.unwrap().active);
        assert!(root.app.toasts.is_empty());
    }

    #[test]
    fn undo_survives_sse_and_chat_switch_but_not_deletion() {
        let mut root = setup();
        let first = tree(&mut root);
        root.app.chat.switch_branch("ancestor".into());
        first.finish(&mut root, Ok(revert("r1")), |r, res| remember(&mut r.app, "a", res), apply::revert);
        assert!(root.app.chat.nodes.is_empty());
        assert_eq!(root.app.revert_groups["a"][0].id, "r1");
        let note = &root.app.toasts[0].message;
        assert!(note.contains("关联 2 个 Work") && note.contains("已取消 0 个"));
        assert!(note.contains("关联 2 条 L-A2 记忆") && note.contains("已撤回 0 条"));
        let second = tree(&mut root);
        root.app.chat.select(Some("b".into()), Some("main".into()));
        second.finish(&mut root, Ok(revert("r2")), |r, res| remember(&mut r.app, "a", res), apply::revert);
        assert!(!root.app.chat.stale && !root.app.revert_groups.contains_key("b"));
        assert_eq!(root.app.revert_groups["a"].len(), 2);
        root.app.chat.select(Some("a".into()), Some("main".into()));
        let deleted = tree(&mut root);
        root.app.forget_chat_writes("a");
        deleted.finish(&mut root, Ok(revert("r3")), |r, res| remember(&mut r.app, "a", res), apply::revert);
        assert!(root.app.revert_groups.is_empty() && !root.app.chat.stale);
    }

    #[test]
    fn delayed_revert_and_undo_preserve_exact_groups_and_supersede_early_recovery() {
        use crate::app::recovery::{Recovery, Status};
        let mut root = setup();
        remember(&mut root.app, "a", &revert("earlier"));
        remember(&mut root.app, "b", &revert("late"));
        let ticket = tree(&mut root);
        root.app.conn.resync_pending = Some(11);
        root.app.chat.scroll_to_node = Some("n1".into());
        let recovery = Recovery::begin(&mut root.app, 0..2).unwrap();
        assert_eq!(recovery.status(&root.app), Status::Current);
        let receipt = validate_revert(revert("late"), "n1", &Some("n0".into()));
        ticket.finish(&mut root, receipt, |r, receipt| remember(&mut r.app, "a", receipt), apply::revert);
        assert_eq!(recovery.status(&root.app), Status::SelectionChanged);
        assert_eq!(root.app.chat.scroll_to_node.as_deref(), Some("n1"));
        assert!(root.app.chat.stale && root.app.toasts.is_empty());
        assert_eq!(root.app.revert_groups["a"][1].id, "late");
        root.app.conn.resync_in_flight = false;
        root.app.conn.resync_pending = None;
        root.app.chat.stale = false;
        let ticket = tree(&mut root);
        root.app.conn.stream_generation += 1;
        finish_undo(&ticket, &mut root, "late", validate_undo(undo("late"), "a", "late", 2));
        assert!(root.app.chat.stale && root.app.toasts.is_empty());
        assert_eq!(root.app.revert_groups["a"].len(), 1);
        assert_eq!(root.app.revert_groups["a"][0].id, "earlier");
        assert_eq!(root.app.revert_groups["b"][0].id, "late");
    }

    #[test]
    fn undo_only_reports_tasks_cancelled_by_its_own_group() {
        let mut root = setup();
        let mut cancelled = revert("r1");
        cancelled.cancelled_work_ids.push("work".into());
        remember(&mut root.app, "a", &cancelled);
        remember(&mut root.app, "a", &revert("r2"));
        for (id, expected) in [
            ("r2", "已恢复 2 条消息"),
            ("r1", "已恢复 2 条消息。此前取消的 1 个任务未恢复"),
        ] {
            let ticket = tree(&mut root);
            finish_undo(&ticket, &mut root, id, Ok(undo(id)));
            assert_eq!(root.app.toasts.last().unwrap().message, expected);
        }
    }

    #[test]
    fn malformed_reverts_and_failed_undo_cannot_lose_or_move_a_group() {
        let mut root = setup();
        let parent = Some("n0".into());
        assert!(validate_revert(revert("r1"), "n1", &parent).is_ok());
        assert!(validate_revert(revert(""), "n1", &parent).is_err());
        assert!(validate_revert(revert("r1"), "other", &parent).is_err());
        assert!(validate_revert(revert("r1"), "n1", &None).is_err());
        let mut wrong_count = revert("r1");
        wrong_count.outcome.reverted_count += 1;
        assert!(validate_revert(wrong_count, "n1", &parent).is_err());
        for id in ["r1", "r2", "r2"] { remember(&mut root.app, "a", &revert(id)); }
        remember(&mut root.app, "b", &revert("r2"));
        for response in [
            Err(ApiError::Transport("未确认".into())),
            validate_undo(undo("r2"), "b", "r2", 2),
            validate_undo(undo("other"), "a", "r2", 2),
            validate_undo(undo("r2"), "a", "r2", 1),
            validate_undo(undo("r2"), "a", "r2", 2),
        ] {
            let success = response.is_ok();
            let pending = tree(&mut root);
            finish_undo(&pending, &mut root, "r2", response);
            assert_eq!(root.app.revert_groups["a"].len(), if success { 1 } else { 2 });
            assert_eq!(root.app.revert_groups["a"][0].id, "r1");
            assert_eq!(root.app.revert_groups["b"][0].id, "r2");
            assert!(!root.app.tree_write_pending("a"));
        }
    }

    fn edit_request() -> EditNodeRequest {
        EditNodeRequest { content: " 文本 ".into(), regenerate: true, ..Default::default() }
    }

    #[test]
    fn only_an_exact_missing_group_response_can_unblock_the_previous_undo() {
        for (status, code, entity, id, stale) in [
            (404, "not_found", "revert_group", "r2", true),
            (404, "not_found", "revert_group", "r1", false),
            (404, "not_found", "chat", "r2", false),
            (404, "route_not_found", "revert_group", "r2", false),
            (409, "not_found", "revert_group", "r2", false),
            (404, "not_found", "revert_group", "r2", false),
        ] {
            let mut root = setup();
            remember(&mut root.app, "a", &revert("r1"));
            remember(&mut root.app, "a", &revert("r2"));
            remember(&mut root.app, "b", &revert("r2"));
            let ticket = tree(&mut root);
            if stale { root.app.conn.resync_generation += 1; }
            let result = Err(ApiError::Api {
                status, code: code.into(), message: "不可用".into(),
                details: serde_json::json!({"entity": entity, "id": id}),
            });
            finish_undo(&ticket, &mut root, "r2", result);
            let removed = !stale && status == 404 && code == "not_found" && entity == "revert_group" && id == "r2";
            assert_eq!(root.app.revert_groups["a"].last().unwrap().id, if removed { "r1" } else { "r2" });
            assert_eq!(root.app.revert_groups["b"].len(), 1);
            assert_eq!(root.app.chat.stale, removed);
            assert!(root.app.toasts.iter().all(|toast| !toast.message.contains("已恢复")));
        }
    }

    #[test]
    fn manual_edit_retry_matches_editor_request_daemon_and_original_deadline() {
        use super::super::drafts::begin_edit;
        for change in ["same", "stale_401", "content", "flags", "cancel_scope", "attachments", "annotations", "epoch", "token", "expired",
                       "reopened", "reselected", "rejected", "unknown_epoch", "transient", "acknowledged"] {
            let mut root = setup();
            if change != "unknown_epoch" {
                root.app.conn.stream_epoch = Some("daemon".into());
                root.app.conn.commit_epoch();
            }
            begin_edit(&mut root, "n1");
            root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
            let ticket = tree(&mut root);
            let (_, key, _) = prepare_edit(&mut root.app, &ticket, "n1", edit_request(), "first".into()).unwrap();
            assert_eq!(key, "first");
            let target = ("a".to_owned(), "main".to_owned(), "n1".to_owned());
            let response = match change {
                "stale_401" => {
                    root.app.conn.stream_generation += 1;
                    Err(unauthorized())
                }
                "rejected" => Err(ApiError::Http { status: 409, body: String::new() }),
                "acknowledged" => Ok(edit()),
                "transient" => Err(ApiError::Decode("截断".into())),
                _ => Err(ApiError::Transport("断开".into())),
            };
            finish_edit(&ticket, &mut root, "n1", None, response);
            let mut request = edit_request();
            match change {
                "content" => request.content.push(' '),
                "flags" => request.regenerate = false,
                "cancel_scope" => request.cancel_work_ids = Some(vec!["work".into()]),
                "attachments" => request.attachments = Some(vec![]),
                "annotations" => request.annotations = Some(vec![]),
                "epoch" => {
                    root.app.conn.stream_epoch = Some("other".into());
                    root.app.conn.commit_epoch();
                }
                "token" => root.app.conn.daemon_generation += 1,
                "expired" => root.app.edit_retries.get_mut(&target).unwrap().replay.expire(),
                "reopened" => {
                    root.ui.editing_node = None;
                    begin_edit(&mut root, "n1");
                    root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
                }
                "reselected" => {
                    root.app.chat.select(Some("a".into()), Some("main".into()));
                    root.app.chat.nodes = (0..3).map(fixture_node).collect();
                }
                "unknown_epoch" | "same" => root.app.conn.stream_generation += 1,
                _ => {}
            }
            if root.app.edit_retries.get(&target).is_some_and(|prev| same_edit(&prev.request, &request)) {
                let blocked = tree(&mut root);
                assert!(prepare_edit(&mut root.app, &blocked, "n1", request.clone(), "ignored".into()).is_none());
                assert!(!root.app.tree_write_pending("a"));
                let review = edit_review(&root).unwrap();
                acknowledge_edit(&mut root, &review);
                assert!(!root.app.tree_write_pending("a"));
            }
            let retry = tree(&mut root);
            let (_, key, _) = prepare_edit(&mut root.app, &retry, "n1", request, "next".into()).unwrap();
            if matches!(change, "same" | "transient" | "stale_401" | "reopened" | "reselected") {
                assert_eq!(key, "first", "{change}");
            } else {
                assert_eq!(key, "next", "{change}");
            }
        }
    }

    #[test]
    fn locally_rejected_edits_restore_only_the_previously_unconfirmed_request() {
        use super::super::drafts::begin_edit;
        let mut root = setup();
        begin_edit(&mut root, "n1");
        root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
        let unsent = tree(&mut root);
        let (_, _, old) = prepare_edit(&mut root.app, &unsent, "n1", edit_request(), "unsent".into()).unwrap();
        finish_edit(&unsent, &mut root, "n1", old.as_ref(), Err(ApiError::Invalid("未启动".into())));
        assert!(root.app.edit_retries.is_empty());
        let first = tree(&mut root);
        let (_, _, old) = prepare_edit(&mut root.app, &first, "n1", edit_request(), "first".into()).unwrap();
        finish_edit(&first, &mut root, "n1", old.as_ref(), Err(ApiError::Transport("断开".into())));
        let review = edit_review(&root).unwrap();
        acknowledge_edit(&mut root, &review);
        let retry = tree(&mut root);
        let (_, _, old) = prepare_edit(&mut root.app, &retry, "n1", edit_request(), "second".into()).unwrap();
        finish_edit(&retry, &mut root, "n1", old.as_ref(), Err(ApiError::Invalid("未启动".into())));
        acknowledge_edit(&mut root, &review);
        let fresh = edit_review(&root).unwrap();
        acknowledge_edit(&mut root, &fresh);
        let next = tree(&mut root);
        let (_, key, _) = prepare_edit(&mut root.app, &next, "n1", edit_request(), "third".into()).unwrap();
        assert_eq!(key, "first");
        assert_eq!(root.ui.edit_draft.text, " 文本 ");
    }

    #[test]
    fn an_earlier_edit_cannot_close_a_reopened_editor_with_identical_text() {
        use super::super::drafts::{begin_edit, bind};
        for parked in [true, false] {
            let mut root = setup();
            begin_edit(&mut root, "n1");
            root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
            let ticket = tree(&mut root);
            prepare_edit(&mut root.app, &ticket, "n1", edit_request(), "first".into()).unwrap();
            root.ui.editing_node = None;
            begin_edit(&mut root, "n1");
            root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
            if parked {
                root.app.chat.select(Some("b".into()), Some("main".into()));
                bind(&mut root);
                root.app.conn.stream_generation += 1;
            }
            finish_edit(&ticket, &mut root, "n1", None, Ok(edit()));
            assert!(root.app.edit_retries.is_empty());
            if parked {
                let target = ("a".into(), "main".into(), "n1".into());
                assert_eq!(root.app.saved_edits[&target], " 文本 ");
                assert!(!root.app.chat.stale);
            } else {
                assert_eq!(root.ui.editing_node.as_deref(), Some("n1"));
                assert_eq!(root.ui.edit_draft.text, " 文本 ");
            }
        }
    }

    fn edit() -> ChatNodeMutationResult {
        let mut node = fixture_node(1);
        node.id = "edited".into();
        node.content_text = " 文本 ".into();
        node.branch_id = "new".into();
        ChatNodeMutationResult {
            outcome: ChatNodeMutationOutcome {
                node, new_branch_id: "new".into(), side_effects: revert("r1").outcome.side_effects,
            },
            cancelled_work_ids: vec![], reverted_memory_ids: vec![], turn_id: None,
        }
    }

    #[test]
    fn editing_after_submit_survives_acceptance_even_when_sse_parked_the_editor() {
        use super::super::drafts::{begin_edit, bind};
        for park in [true, false] {
            for change in ["none", "text", "ime", "node", "failed"] {
                let mut root = setup();
                begin_edit(&mut root, "n1");
                root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
                let ticket = tree(&mut root);
                prepare_edit(&mut root.app, &ticket, "n1", edit_request(), "key".into()).unwrap();
                match change {
                    "text" => root.ui.edit_draft = rune::TextEdit::new(" 文本  "),
                    "ime" => {
                        let _ = root.ui.edit_draft.ime(&rune::Ime::Preedit("新".into(), None, Vec::new()));
                    }
                    "node" => {
                        begin_edit(&mut root, "n2");
                        root.ui.edit_draft = rune::TextEdit::new(" 文本 ");
                    }
                    _ => {}
                }
                if park {
                    root.app.chat.switch_branch("new".into());
                    bind(&mut root);
                }
                let result = if change == "failed" { Err(ApiError::Transport("未确认".into())) } else { Ok(edit()) };
                finish_edit(&ticket, &mut root, "n1", None, result);
                if park {
                    let key = ("a".into(), "main".into(), if change == "node" { "n2" } else { "n1" }.into());
                    let expected = match change {
                        "none" => None, "text" => Some(" 文本  "), "ime" => Some(" 文本 新"), _ => Some(" 文本 "),
                    };
                    assert_eq!(root.app.saved_edits.get(&key).map(String::as_str), expected);
                    assert_eq!(root.app.chat.branch_id.as_deref(), Some("new"));
                } else {
                    let expected = match change { "none" => None, "node" => Some("n2"), _ => Some("n1") };
                    assert_eq!(root.ui.editing_node.as_deref(), expected);
                    if change == "ime" { assert!(root.ui.edit_draft.is_composing()); }
                }
            }
        }
    }

    #[test]
    fn edit_receipt_requires_a_new_sibling_and_the_submitted_untrimmed_text() {
        let receipt = edit();
        let check = |res| validate_edit(res, "a", "n1", &Some("n0".into()), 1, "main", " 文本 ");
        assert!(check(receipt.clone()).is_ok());
        let changes: [fn(&mut ChatNode); 8] = [
            |n| n.id = "n1".into(), |n| n.chat_id = "b".into(), |n| n.parent_id = Some("n1".into()),
            |n| n.depth += 1, |n| n.role = ChatRole::Assistant, |n| n.branch_id = "main".into(),
            |n| n.content_text = "文本".into(), |n| n.visibility = NodeVisibility::Reverted,
        ];
        for change in changes {
            let mut wrong = receipt.clone();
            change(&mut wrong.outcome.node);
            assert!(check(wrong).is_err());
        }
    }
}
