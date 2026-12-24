//! Per-branch drafts and asynchronous operations. Only the active draft owns
//! Rune editors. Parked drafts hold plain text, ids and attachment metadata.
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;

use rune::TextEdit;

use crate::api::ApiError;
use crate::api::dto::{ArtifactUploadResponse, ChatNode, ChatRole, ContentItem, NodeVisibility, SendMessageRequest, SendMessageResponse};
use crate::app::replay::{Replay, Review, uncertain};
use crate::app::state::{ChatWrite, Composer, Connection, RetrySend, SavedDraft, Sending, now_ms};
use crate::app::{AppState, AttachmentDraft, ConnPhase, ToastKind, UiHint, apply};
use crate::features::{artifacts, chat};
use crate::platform;
use crate::ui::Root;

const MAX_FILE_UPLOADS: usize = 2;

fn selected(root: &Root) -> Option<(&str, &str)> {
    let chat = root.app.chat.chat_id.as_deref()?;
    let branch = root.app.chat.branch_id.as_deref()?;
    (!chat.is_empty() && !branch.is_empty()).then_some((chat, branch))
}

// Chat windows reject empty branch IDs. Use this temporary key only for
// files dropped on a selected chat while its active branch is still loading.
fn awaiting_branch(chat: &str) -> (String, String) {
    (chat.to_owned(), String::new())
}

fn sync_notes(composer: &mut Composer, editors: &HashMap<String, TextEdit>) {
    for ann in &mut composer.annotations {
        if let Some(editor) = editors.get(&ann.id) {
            ann.note.clone_from(&editor.text);
        }
    }
}

fn park_edit(root: &mut Root) {
    if let Some(id) = root.ui.editing_node.take()
        && let Some((chat, branch)) = &root.app.draft_owner
    {
        root.ui.edit_draft.finish_composition();
        let text = std::mem::take(&mut root.ui.edit_draft.text);
        root.app.saved_edits.insert((chat.clone(), branch.clone(), id), text);
    }
}

pub fn begin_edit(root: &mut Root, node: &str) {
    bind(root);
    if root.ui.editing_node.as_deref() == Some(node) { return; }
    let Some((chat, branch)) = root.app.draft_owner.clone() else { return };
    if !root.app.chat.node(node).is_some_and(|n| n.chat_id == chat && n.role == ChatRole::User && n.visibility == NodeVisibility::Visible) {
        return;
    }
    park_edit(root);
    let key = (chat, branch, node.to_owned());
    let operation = root.app.next_operation();
    if let Some(previous) = root.app.edit_retries.get_mut(&key) {
        previous.reopened = true;
        previous.replay.invalidate_review(operation);
    }
    let draft = root.app.saved_edits.remove(&key)
        .unwrap_or_else(|| root.app.chat.node(node).unwrap().content_text.clone());
    root.ui.editing_node = Some(node.to_owned());
    root.ui.edit_draft = TextEdit::new(draft);
}

pub(super) fn settle_edit(root: &mut Root, chat: &str, branch: &str, node: &str, submitted: &str) {
    let key = (chat.to_owned(), branch.to_owned(), node.to_owned());
    if root.app.saved_edits.get(&key).is_some_and(|text| text == submitted) {
        root.app.saved_edits.remove(&key);
    }
    if root.app.draft_owner.as_ref().is_some_and(|(c,b)| c == chat && b == branch)
        && root.ui.editing_node.as_deref() == Some(node)
        && !root.ui.edit_draft.is_composing() && root.ui.edit_draft.text == submitted
    {
        root.ui.editing_node = None;
        root.ui.edit_draft = TextEdit::new("");
    }
}

pub fn begin_fork(root: &mut Root, node: &str) {
    bind(root);
    if root.app.composer.sending.is_some() || root.app.draft_owner.is_none() ||
        !root.app.chat.node(node).is_some_and(|n| Some(&n.chat_id) == root.app.chat.chat_id.as_ref()
            && n.visibility == NodeVisibility::Visible) {
        return;
    }
    root.app.composer.branch_from = Some(node.to_owned());
    root.app.composer.error = None;
}

pub fn cancel_fork(root: &mut Root) {
    if root.app.composer.sending.is_none() && root.app.composer.branch_from.take().is_some() {
        root.app.composer.error = None;
    }
}

fn reset_message_view(root: &mut Root) {
    root.ui.hover_node = None;
    root.ui.editing_node = None;
    root.ui.edit_draft = TextEdit::new("");
    root.ui.visible_message_rows = 0..0;
}

/// Only call after a successful deletion. Running uploads still own their
/// concurrency slots. Their callbacks will find no matching draft.
pub(super) fn forget_chat(root: &mut Root, chat_id: &str) {
    let mut removed = HashSet::new();
    root.app.saved_edits.retain(|(chat, _, _), _| chat != chat_id);
    root.app.edit_retries.retain(|(chat, _, _), _| chat != chat_id);
    if root.app.draft_owner.as_ref().is_some_and(|(chat, _)| chat == chat_id) {
        removed.extend(root.app.composer.attachments.iter().map(|a| a.draft_id));
        root.app.draft_owner = None;
        root.app.composer = Composer::default();
        root.ui.composer = TextEdit::new("");
        root.ui.annotation_notes.clear();
        reset_message_view(root);
    } else if root.app.draft_owner.is_none() && root.ui.bound_chat_id.as_deref() == Some(chat_id) {
        // A window may still be resolving its branch. Files from launch have
        // no owner yet and must survive until the first complete selection.
        reset_message_view(root);
    }
    root.app.saved_drafts.retain(|(chat, _), saved| {
        if chat != chat_id { return true; }
        removed.extend(saved.composer.attachments.iter().map(|a| a.draft_id));
        false
    });
    root.app.upload_queue.retain(|(id, _)| !removed.contains(id));
}

fn unconfirmed(composer: &mut Composer, attempt: RetrySend) {
    composer.retry = Some(attempt);
    composer.error = Some("连接已切换，发送结果未确认。草稿已保留，请先核对会话记录".into());
}

/// A temporary loss of the client during discovery is not a daemon change.
/// Resolve only the visible composer. Parked branches are checked on rebind.
fn reconcile_sending(app: &mut AppState) -> bool {
    let Some(sending) = app.composer.sending.as_ref() else { return false };
    if app.conn.phase != ConnPhase::Ready || app.conn.resync_pending.is_some()
        || app.conn.epoch_changed() || app.client.is_none()
    {
        return false;
    }
    if app.chat_writes.get(&sending.key).is_some_and(|write|
        write.pending.operation == sending.operation && write.daemon.same_daemon(app))
    {
        return false;
    }
    let sending = app.composer.sending.take().unwrap();
    app.finish_chat_write(&sending.key, sending.operation);
    unconfirmed(&mut app.composer, sending.attempt);
    true
}

pub(super) fn bind(root: &mut Root) -> bool {
    let current = root.app.draft_owner.as_ref().map(|(c,b)| (c.as_str(),b.as_str()));
    if current == selected(root) { return reconcile_sending(&mut root.app); }
    let owner = selected(root).map(|(c,b)| (c.to_owned(),b.to_owned()));
    park_edit(root);
    reset_message_view(root);
    let app = &mut root.app;
    let ui = &mut root.ui;
    let mut unbound = Vec::new();
    if let Some(old) = app.draft_owner.take() {
        let mut composer = std::mem::take(&mut app.composer);
        // A programmatic selection change may precede Rune's blur event.
        // Keep the visible preedit in its original draft, just like Rune
        // does when a text field loses focus.
        ui.composer.finish_composition();
        for note in ui.annotation_notes.values_mut() { note.finish_composition(); }
        sync_notes(&mut composer, &ui.annotation_notes);
        let content = std::mem::take(&mut ui.composer.text);
        ui.composer = TextEdit::new("");
        if !content.is_empty() || !composer.annotations.is_empty() || !composer.attachments.is_empty()
            || composer.sending.is_some() || composer.retry.is_some() || composer.error.is_some() || composer.branch_from.is_some() {
            app.saved_drafts.insert(old, SavedDraft { content, composer });
        }
    } else {
        // Launch files may arrive before daemon discovery and the first selection.
        unbound = std::mem::take(&mut app.composer.attachments);
    }
    ui.annotation_notes.clear();
    if let Some(owner) = owner {
        if let Some(mut pending) = app.saved_drafts.remove(&awaiting_branch(&owner.0)) {
            unbound.append(&mut pending.composer.attachments);
        }
        let saved = app.saved_drafts.remove(&owner).unwrap_or_else(|| {
            let mut draft = SavedDraft::default();
            if let Some(chat) = app.active_chat() {
                draft.composer.tier = chat.execution_tier;
                draft.composer.effort = chat.reasoning_effort;
            }
            draft
        });
        app.composer = saved.composer;
        app.composer.attachments.append(&mut unbound);
        ui.composer = TextEdit::new(saved.content);
        for ann in &app.composer.annotations {
            ui.annotation_notes.insert(ann.id.clone(), TextEdit::new(ann.note.clone()));
        }
        app.draft_owner = Some(owner);
        reconcile_sending(app);
    }
    true
}

#[derive(Clone, Copy)]
struct ConnectionStamp {
    daemon: u64,
    stream: u64,
    resync: u64,
}

impl ConnectionStamp {
    fn new(conn: &Connection) -> Self {
        Self { daemon: conn.daemon_generation, stream: conn.stream_generation, resync: conn.resync_generation }
    }

    fn matches(self, conn: &Connection) -> bool {
        conn.phase == ConnPhase::Ready
            && conn.resync_pending.is_none()
            && self.daemon == conn.daemon_generation
            && self.stream == conn.stream_generation
            && self.resync == conn.resync_generation
    }
}

/// Immutable request shared with the sender, also used to reconcile delayed
/// acceptance without wiping edits made while the HTTP request was in flight.
struct PendingSend {
    owner: (String,String),
    generation: u64,
    turn_generation: u64,
    connection: ConnectionStamp,
    operation: u64,
    idem: String,
    parent: Option<String>,
    request: Arc<SendMessageRequest>,
    // The request itself is the snapshot unless normalizing it removed text.
    untrimmed: Option<String>,
    attachment_ids: HashSet<u64>,
}

pub fn send_review(root: &Root) -> Option<Review> {
    let app = &root.app;
    let owner = app.draft_owner.as_ref()?;
    let previous = app.composer.retry.as_ref()?;
    if selected(root) != Some((&owner.0, &owner.1))
        || app.composer.sending.is_some() || app.composer.branch_from != previous.parent
    {
        return None;
    }
    let draft = &app.composer;
    let req = &previous.request;
    if root.ui.composer.is_composing() || req.content != root.ui.composer.text.trim()
        || (previous.parent.is_none() && (req.execution_tier != Some(draft.tier)
            || req.reasoning_effort != draft.effort))
        || !draft.attachments.iter().map(|a| a.artifact_id.as_ref()).eq(req.attachments.iter().map(Some))
        || req.annotations.len() != draft.annotations.len()
        || !draft.annotations.iter().zip(&req.annotations).all(|(current, submitted)| {
            let note = root.ui.annotation_notes.get(&current.id);
            current.id == submitted.id && current.target_node_id == submitted.target_node_id
                && current.quote == submitted.quote && current.start_offset == submitted.start_offset
                && current.end_offset == submitted.end_offset && current.source_file == submitted.source_file
                && current.source_line == submitted.source_line && note.is_none_or(|e| !e.is_composing())
                && note.map_or(&current.note, |e| &e.text) == &submitted.note
        })
    {
        return None;
    }
    previous.replay.needed(&app.conn, app.chat.generation)
}

pub fn acknowledge_send(root: &mut Root, shown: &Review) {
    if send_review(root).as_ref() != Some(shown) { return; }
    let app = &mut root.app;
    if let Some(previous) = &mut app.composer.retry {
        previous.replay.acknowledge(&app.conn, app.chat.generation, shown);
    }
}

fn prepare(root: &mut Root) -> Option<PendingSend> {
    let owner = root.app.draft_owner.clone()?;
    if selected(root) != Some((&owner.0,&owner.1)) || root.app.composer.sending.is_some()
        || root.app.chat.live.as_ref().is_some_and(|l| l.active)
        || root.ui.composer.is_composing() || root.ui.annotation_notes.values().any(TextEdit::is_composing) {
        return None;
    }
    let app = &mut root.app;
    if app.tree_write_pending(&owner.0) {
        app.toast(ToastKind::Info, "请等当前会话更新完成");
        return None;
    }
    let parent = app.composer.branch_from.clone();
    if let Some(id) = &parent && app.chat.node(id).is_none()
        && !app.chat.outline.iter().any(|item| &item.id == id) {
        app.composer.error = Some("分叉点不在当前分支中，请重新选择或取消分叉".into());
        return None;
    }
    let composer = &mut app.composer;
    if composer.attachments.iter().any(|a| a.uploading) {
        app.toast(ToastKind::Info, "附件仍在上传");
        return None;
    }
    let Some(attachments) = composer.attachments.iter()
        .map(|a| a.artifact_id.as_ref().filter(|id| !id.trim().is_empty()).cloned())
        .collect::<Option<Vec<_>>>() else {
        app.toast(ToastKind::Warning, "请移除或重新添加上传失败的附件");
        return None;
    };
    let content = root.ui.composer.text.trim();
    if content.is_empty() && attachments.is_empty() && composer.annotations.is_empty() {
        return None;
    }
    sync_notes(composer, &root.ui.annotation_notes);
    let untrimmed = (content.len() != root.ui.composer.text.len())
        .then(|| root.ui.composer.text.clone());
    let request = Arc::new(SendMessageRequest {
        expected_branch_id: parent.is_none().then(|| owner.1.clone()),
        content: content.to_owned(), attachments, annotations: composer.annotations.clone(),
        reasoning_effort: if parent.is_none() { composer.effort } else { None },
        execution_tier: parent.is_none().then_some(composer.tier),
        refresh_memory_snapshot: false,
    });
    let attachment_ids = composer.attachments.iter().map(|a| a.draft_id).collect();
    // Keep any previous retry key until the worker has actually started.
    let same = composer.retry.as_ref().filter(|prev| prev.parent == parent && prev.request == request);
    let reuse = if let Some(prev) = same {
        let Some(reuse) = prev.replay.approved(&app.conn, app.chat.generation) else {
            composer.error = Some("请先核对上次发送结果，避免重复发送。".into());
            return None;
        };
        reuse.then(|| (prev.key.clone(), prev.replay.clone()))
    } else { None };
    let key = (owner.0.clone(), ChatWrite::Tree);
    let operation = app.begin_chat_write(&key)?.operation;
    let (idem, replay) = match reuse {
        Some((key, replay)) => (key, replay.retry(operation)),
        None => (app.next_idempotency_key(), Replay::new(&app.conn, operation)),
    };
    app.composer.sending = Some(Box::new(Sending {
        key, operation,
        attempt: RetrySend {
            key: idem.clone(), replay, parent: parent.clone(), request: Arc::clone(&request),
        },
    }));
    app.composer.error = None;
    Some(PendingSend { owner, generation: app.chat.generation, turn_generation: app.chat.turn_generation,
        connection: ConnectionStamp::new(&app.conn), operation, idem, parent, request, untrimmed, attachment_ids })
}

enum Accepted {
    Message(SendMessageResponse),
    Fork(crate::api::dto::ChatNodeMutationResult),
}

impl PendingSend {
    fn matches_node(&self, node: &ChatNode) -> bool {
        node.chat_id == self.owner.0 && node.role == ChatRole::User
            && !node.id.trim().is_empty() && node.visibility == NodeVisibility::Visible
            && node.content_text == self.request.content
            && node.annotations == self.request.annotations
            && node.attachments.len() == self.request.attachments.len()
            && node.attachments.iter().zip(&self.request.attachments).all(|(item, expected)| {
                // The daemon serializes non-image uploads as ContentItem::Text.
                // Match the complete id field, never a substring of a file name.
                let actual = match item {
                    ContentItem::ImageArtifact { artifact_id, .. }
                    | ContentItem::FileArtifact { artifact_id, .. } => Some(artifact_id.as_str()),
                    ContentItem::ExternalMediaPlaceholder { .. } => None,
                    ContentItem::Text { text } => text.strip_prefix("[Attached Artifact: id=")
                        .and_then(|rest| rest.split_once(" mime=")).map(|(id, _)| id),
                };
                actual == Some(expected.as_str())
            })
    }

    fn submit(&self, client: &crate::api::Client) -> Result<Accepted, ApiError> {
        if let Some(parent) = &self.parent {
            let req = crate::api::dto::BranchNodeRequest {
                content: self.request.content.clone(),
                attachments: self.request.attachments.clone(),
                annotations: self.request.annotations.clone(),
                regenerate: true,
            };
            chat::branch_node(client, &self.owner.0, parent, &req, &self.idem).map(Accepted::Fork)
        } else {
            chat::send_message(client, &self.owner.0, &self.request, &self.idem).map(Accepted::Message)
        }
    }

    fn validate(&self, result: Accepted) -> Result<Accepted, ApiError> {
        let valid = match (&result, &self.parent) {
            (Accepted::Message(r), None) => r.chat_id == self.owner.0 && self.matches_node(&r.user_node)
                && r.user_node.branch_id == self.owner.1 && !r.turn_id.trim().is_empty(),
            (Accepted::Fork(r), Some(parent)) => {
                let node = &r.outcome.node;
                self.matches_node(node) && node.parent_id.as_ref() == Some(parent) && &node.id != parent
                    && node.branch_id == r.outcome.new_branch_id && node.branch_id != self.owner.1
                    && !node.branch_id.trim().is_empty()
            }
            _ => false,
        };
        if valid { Ok(result) } else {
            Err(ApiError::Decode("发送回执与当前分支不一致，请先核对会话记录".into()))
        }
    }
}

fn settle(root: &mut Root, sent: PendingSend, result: Result<Accepted,ApiError>) -> UiHint {
    let app = &mut root.app;
    let active = app.draft_owner.as_ref() == Some(&sent.owner);
    let current_connection = sent.connection.matches(&app.conn);
    let selected_owner = active && app.chat.chat_id.as_ref() == Some(&sent.owner.0)
        && app.chat.branch_id.as_ref() == Some(&sent.owner.1);
    let slot = if active {
        &mut app.composer.sending
    } else if let Some(saved) = app.saved_drafts.get_mut(&sent.owner) {
        &mut saved.composer.sending
    } else { return UiHint::None };
    if slot.as_ref().map(|s| s.operation) != Some(sent.operation) { return UiHint::None; }
    let sending = slot.take().unwrap();
    let same_daemon = app.finish_chat_write(&sending.key, sent.operation);
    let validated = result.and_then(|r| sent.validate(r));
    if same_daemon && (validated.is_ok() || matches!(&validated, Err(e) if uncertain(e))) {
        app.refresh_after_chat_write(&sent.owner.0);
    }
    let (composer, content) = if active {
        (&mut app.composer, &mut root.ui.composer.text)
    } else {
        let saved = app.saved_drafts.get_mut(&sent.owner).unwrap();
        (&mut saved.composer, &mut saved.content)
    };
    if !same_daemon {
        unconfirmed(composer, sending.attempt);
        return UiHint::None;
    }
    if let Err(ApiError::Invalid(message)) = &validated {
        if let Some(previous) = &mut composer.retry {
            previous.replay.invalidate_review(sent.operation);
        }
        composer.error = Some(format!("请求未发送，草稿已保留。{message}"));
        return UiHint::Instant;
    }
    composer.retry = None;
    let response = match validated {
        Ok(response) => response,
        Err(error) => {
            if !current_connection {
                unconfirmed(composer, sending.attempt);
                return UiHint::None;
            }
            if uncertain(&error) { composer.retry = Some(sending.attempt); }
            composer.error = Some(if error.code() == Some("chat_branch_changed") {
                "当前分支已变化，原草稿已保留，请核对会话后再发送".into()
            } else { error.user_message() });
            if selected_owner && app.chat.generation == sent.generation {
                app.chat.stale = true;
                if error.is_unauthorized() { app.conn.phase = ConnPhase::Unauthorized; }
            }
            return UiHint::None;
        }
    };
    composer.error = None;
    if composer.branch_from == sent.parent {
        composer.branch_from = None;
    }
    if active { sync_notes(composer, &root.ui.annotation_notes); }
    let sent_notes: HashMap<_, _> = sent.request.annotations.iter().map(|a| (&a.id, &a.note)).collect();
    composer.annotations.retain(|a| {
        let remove = sent_notes.get(&a.id).is_some_and(|note| *note == &a.note)
            && !(active && root.ui.annotation_notes.get(&a.id).is_some_and(TextEdit::is_composing));
        if remove && active { root.ui.annotation_notes.remove(&a.id); }
        !remove
    });
    composer.attachments.retain(|a| !sent.attachment_ids.contains(&a.draft_id));
    let clear_content = content.as_str() == sent.untrimmed.as_deref().unwrap_or(&sent.request.content);
    if !active {
        if clear_content { content.clear(); }
        if composer.attachments.is_empty() && composer.annotations.is_empty() && content.is_empty() {
            app.saved_drafts.remove(&sent.owner);
        }
        return UiHint::None;
    }
    if clear_content && !root.ui.composer.is_composing() { root.ui.composer = TextEdit::new(""); }
    // A validated acceptance settles only the matching draft. Never reapply
    // an old stream's live turn or defaults over a newer chat snapshot.
    if !selected_owner || !current_connection || app.chat.generation != sent.generation {
        return UiHint::None;
    }
    // SSE owns branch activation. A tree GET also recovers a missed event.
    let Accepted::Message(response) = response else { return UiHint::Instant };
    if let Some(chat) = app.chats.iter_mut().find(|c| c.id == sent.owner.0) {
        if let Some(tier) = sent.request.execution_tier { chat.execution_tier = tier; }
        if let Some(effort) = sent.request.reasoning_effort { chat.reasoning_effort = Some(effort); }
    }
    apply::accepted_turn(app, response, sent.turn_generation)
}

pub fn send_composer(root: &mut Root) {
    if root.app.is_preview() { return; }
    let (Some(handle), Some(client), ConnPhase::Ready, None) =
        (super::handle(), root.app.client.clone(), root.app.conn.phase, root.app.conn.resync_pending)
    else {
        root.app.toast(ToastKind::Warning, "连接恢复后可发送，草稿已保留");
        return;
    };
    let Some(sent) = prepare(root) else { return };
    let operation = sent.operation;
    if rune::task::spawn("openo1-send", move || {
        let response = super::worker_result(|| sent.submit(&client));
        handle.update(move |root, tx| {
            let hint = settle(root, sent, response);
            super::hint_tx(tx, hint);
            tx.request_poll();
        });
    }).is_err() {
        if root.app.composer.sending.as_ref().map(|s| s.operation) != Some(operation) { return; }
        let sending = root.app.composer.sending.take().unwrap();
        root.app.finish_chat_write(&sending.key, operation);
        if let Some(previous) = &mut root.app.composer.retry {
            previous.replay.invalidate_review(operation);
        }
        root.app.composer.error = Some("无法启动发送任务，草稿已保留".into());
    }
}

fn begin_attachment(root: &mut Root, name: String, mime: String) -> u64 {
    let draft_id = root.app.next_operation();
    let composer = if root.app.draft_owner.is_none()
        && let Some(chat) = root.app.chat.chat_id.as_deref().filter(|id| !id.is_empty())
    {
        &mut root.app.saved_drafts.entry(awaiting_branch(chat)).or_default().composer
    } else {
        &mut root.app.composer
    };
    composer.attachments.push(AttachmentDraft {
        draft_id, name, mime, artifact_id: None, byte_len: 0, width: None,
        height: None, uploading: true, error: None,
    });
    draft_id
}

pub fn attach_files(root: &mut Root, paths: &[PathBuf]) {
    if root.app.is_preview() { return; }
    bind(root);
    for path in paths {
        let Some(name) = path.file_name() else { continue };
        let name = name.to_string_lossy().into_owned();
        let mime = super::guess_mime(&name);
        let id = begin_attachment(root, name, mime);
        root.app.upload_queue.push_back((id, path.clone()));
    }
    if root.app.draft_owner.is_none() {
        let message = if root.app.chat.chat_id.is_some() {
            "文件已暂存到当前会话，分支加载完成后可查看"
        } else {
            "选择会话后将上传待添加的文件"
        };
        root.app.toast(ToastKind::Info, message);
    }
    pump_uploads(root);
}

fn finish_upload(
    root: &mut Root,
    id: u64,
    connection: ConnectionStamp,
    result: Result<ArtifactUploadResponse, ApiError>,
) {
    if !connection.matches(&root.app.conn) {
        // The new daemon may not know this artifact. Never apply a previous
        // connection's 401 to it, either.
        if let Some(slot) = root.app.pending_attachment(id) {
            slot.uploading = false;
            slot.error = Some("连接已切换，请重新添加附件".into());
        }
        return;
    }
    let result = result.and_then(|response| {
        if response.artifact.artifact_id.trim().is_empty() {
            Err(ApiError::Decode("附件回执缺少文件标识，请重新添加".into()))
        } else { Ok(response) }
    });
    apply::upload(&mut root.app, id, result);
}

pub(super) fn pump_uploads(root: &mut Root) -> bool {
    if root.app.upload_queue.is_empty() || root.app.conn.phase != ConnPhase::Ready
        || root.app.conn.resync_pending.is_some()
        || root.app.draft_owner.is_none() || root.app.is_preview() { return false; }
    let mut changed = false;
    while root.app.uploads_in_flight < MAX_FILE_UPLOADS {
        let (Some(handle),Some(client)) = (super::handle(), root.app.client.clone()) else { break };
        let Some((id, path)) = root.app.upload_queue.pop_front() else { break };
        let Some(slot) = root.app.pending_attachment(id) else { continue };
        let (name, mime) = (slot.name.clone(), slot.mime.clone());
        let connection = ConnectionStamp::new(&root.app.conn);
        let result = rune::task::spawn("openo1-upload", move || {
            let response = super::worker_result(|| artifacts::upload_file(&client, &path, &name, &mime));
            handle.update(move |root, tx| {
                root.app.uploads_in_flight -= 1;
                finish_upload(root, id, connection, response);
                tx.request_poll();
            });
        });
        if result.is_ok() { root.app.uploads_in_flight += 1; }
        else { apply::upload(&mut root.app, id, Err(ApiError::Invalid("无法启动上传任务".into()))); }
        changed = true;
    }
    changed
}

pub(super) fn capture_screen(root: &mut Root) {
    capture_with(root, platform::capture_primary_screen);
}

pub fn capture_virtual_screen(root: &mut Root) {
    capture_with(root, platform::capture_virtual_desktop);
}

pub fn capture_region_screen(root: &mut Root, x: i32, y: i32, width: u32, height: u32) {
    capture_with(root, move || platform::capture_region(x, y, width, height));
}

fn capture_with<F>(root: &mut Root, grab: F)
where
    F: FnOnce() -> Result<platform::ScreenCapture, platform::CaptureError> + Send + 'static,
{
    if root.app.capture_pending || root.app.is_preview() { return; }
    bind(root);
    let (Some(handle),Some(client),Some(_),ConnPhase::Ready,None) =
        (super::handle(), root.app.client.clone(), &root.app.draft_owner, root.app.conn.phase, root.app.conn.resync_pending)
    else {
        root.app.toast(ToastKind::Warning, "请先连接守护进程并打开会话");
        return;
    };
    let name = format!("screenshot-{}.png",now_ms());
    let id = begin_attachment(root, name.clone(), "image/png".into());
    let connection = ConnectionStamp::new(&root.app.conn);
    root.app.capture_pending = true;
    if rune::task::spawn("openo1-capture", move || {
        let response = super::worker_result(|| {
            let shot = grab()
                .map_err(|e| ApiError::Invalid(format!("截屏失败：{e}")))?;
            artifacts::upload_bytes(&client, &shot.png, &name, "image/png")
        });
        handle.update(move |root, tx| {
            root.app.capture_pending = false;
            finish_upload(root, id, connection, response);
            tx.request_poll();
        });
    }).is_err() {
        root.app.capture_pending = false;
        apply::upload(&mut root.app, id, Err(ApiError::Invalid("无法启动截屏任务".into())));
    }
}

pub fn download_artifact(root: &mut Root, artifact_id: String, dest: std::path::PathBuf) {
    if root.app.is_preview() { return; }
    let (Some(handle), Some(client)) = (super::handle(), root.app.client.clone()) else {
        root.app.toast(ToastKind::Warning, "尚未连接守护进程");
        return;
    };
    let label = dest
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| artifact_id.clone());
    root.app.toast(ToastKind::Info, format!("开始下载 {label}…"));
    if rune::task::spawn("openo1-download", move || {
        let res = super::worker_result(|| artifacts::download_to_file(&client, &artifact_id, &dest));
        handle.update(move |root, tx| {
            match res {
                Ok(bytes) => root.app.toast(
                    ToastKind::Success,
                    format!("已保存 {label}（{}）", crate::ui::tokens::human_bytes(bytes)),
                ),
                Err(e) => root.app.toast(ToastKind::Error, format!("下载失败：{}", e.user_message())),
            }
            tx.request_poll();
        });
    }).is_err() {
        root.app.toast(ToastKind::Error, "无法启动下载任务");
    }
}

/// Lazily fetch an imported OpenAI historical reasoning archive JSON blob
/// into the bounded UI cache (strictly isolated from live `recent_reasoning`).
pub fn fetch_imported_reasoning(root: &mut Root, artifact_id: String) {
    use crate::ui::state::ImportedArchiveState;
    if root.app.is_preview() { return; }
    if matches!(
        root.ui.imported_reasoning.get(&artifact_id),
        Some(ImportedArchiveState::Loading | ImportedArchiveState::Loaded(_))
    ) {
        return;
    }
    let (Some(handle), Some(client)) = (super::handle(), root.app.client.clone()) else {
        root.ui.imported_reasoning.insert(
            artifact_id,
            ImportedArchiveState::Error("尚未连接守护进程".into()),
        );
        return;
    };
    if root.ui.imported_reasoning.len() >= 16 {
        // Evict one settled, collapsed entry first so expanded archives stay visible.
        let evict_key = root
            .ui
            .imported_reasoning
            .iter()
            .find(|(id, state)| {
                !matches!(state, ImportedArchiveState::Loading)
                    && !root.ui.expanded_imported_reasoning.contains(*id)
            })
            .or_else(|| {
                root.ui
                    .imported_reasoning
                    .iter()
                    .find(|(_, state)| !matches!(state, ImportedArchiveState::Loading))
            })
            .map(|(id, _)| id.clone());
        if let Some(id) = evict_key {
            root.ui.imported_reasoning.remove(&id);
        }
    }
    root.ui
        .imported_reasoning
        .insert(artifact_id.clone(), ImportedArchiveState::Loading);
    let key = artifact_id.clone();
    let fetch_id = artifact_id.clone();
    if rune::task::spawn("openo1-imported-reasoning", move || {
        let res = super::worker_result(|| {
            let bytes = client.get_bytes_limited(
                &format!("/v1/artifacts/{fetch_id}"),
                &[],
                2 * 1024 * 1024,
            )?;
            let text = format_imported_reasoning_archive(&bytes);
            Ok(text)
        });
        handle.update(move |root, tx| {
            let entry = match res {
                Ok(text) => ImportedArchiveState::Loaded(text),
                Err(err) => ImportedArchiveState::Error(err.user_message()),
            };
            root.ui.imported_reasoning.insert(key, entry);
            tx.request_poll();
        });
    }).is_err() {
        root.ui.imported_reasoning.insert(
            artifact_id,
            ImportedArchiveState::Error("无法启动归档读取任务".into()),
        );
    }
}

/// Matches the real schema written by `crates/storage/src/openai_import.rs`:
/// `{ source, items: [{ node_id, content_type, create_time_ms, content }] }`.
/// For `thoughts`, `content.thoughts` is an array of `{ summary, content }`;
/// for `reasoning_recap`, `content.content` is the recap string.
fn format_imported_reasoning_archive(bytes: &[u8]) -> String {
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    let mut lines = Vec::new();
    if let Some(items) = val.get("items").and_then(|v| v.as_array()) {
        for item in items {
            let ctype = item.get("content_type").and_then(|v| v.as_str()).unwrap_or("");
            let payload = item.get("content");
            match ctype {
                "thoughts" => {
                    if let Some(thoughts) = payload
                        .and_then(|p| p.get("thoughts"))
                        .and_then(|v| v.as_array())
                    {
                        for t in thoughts {
                            let summary = t.get("summary").and_then(|v| v.as_str()).unwrap_or("").trim();
                            let content = t.get("content").and_then(|v| v.as_str()).unwrap_or("").trim();
                            if !summary.is_empty() && !content.is_empty() {
                                lines.push(format!("• {summary}\n{content}"));
                            } else if !content.is_empty() {
                                lines.push(content.to_owned());
                            } else if !summary.is_empty() {
                                lines.push(format!("• {summary}"));
                            }
                        }
                    }
                }
                "reasoning_recap" => {
                    if let Some(recap) = payload
                        .and_then(|p| p.get("content"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        lines.push(format!("[摘要] {recap}"));
                    }
                }
                _ => {
                    if let Some(text) = payload
                        .and_then(|p| p.get("content"))
                        .and_then(|v| v.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        lines.push(text.to_owned());
                    }
                }
            }
        }
    }
    if lines.is_empty() {
        serde_json::to_string_pretty(&val).unwrap_or_else(|_| String::from_utf8_lossy(bytes).into_owned())
    } else {
        lines.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{InlineAnnotation, DaemonEventEnvelope, EventMsg, EventScope};
    use crate::app::{events::apply_event, window::fixture_node};

    fn select(root: &mut Root, chat: &str, branch: &str) {
        root.app.conn.phase = ConnPhase::Ready;
        root.app.chat.select(Some(chat.into()), Some(branch.into()));
        bind(root);
    }

    fn finish(root: &mut Root, sent: PendingSend, result: Result<SendMessageResponse, ApiError>) -> UiHint {
        settle(root, sent, result.map(Accepted::Message))
    }

    fn response(sent: &PendingSend) -> SendMessageResponse {
        let mut user_node = fixture_node(0);
        user_node.content_text.clone_from(&sent.request.content);
        user_node.annotations.clone_from(&sent.request.annotations);
        user_node.attachments = sent.request.attachments.iter().map(|id| {
            ContentItem::ImageArtifact { artifact_id: id.clone(), mime_type: "image/png".into(),
                width: None, height: None, detail: None }
        }).collect();
        SendMessageResponse {
            chat_id: "a".into(), turn_id: "t".into(),
            user_node, memory_snapshot_version: 0,
        }
    }

    fn accept(root: &mut Root, sent: PendingSend) {
        let receipt = response(&sent);
        finish(root, sent, Ok(receipt));
    }

    fn fork_receipt(sent: &PendingSend) -> crate::api::dto::ChatNodeMutationResult {
        use crate::api::dto::{ChatNodeMutationOutcome, ChatNodeMutationResult};
        let mut node = response(sent).user_node;
        node.id = "forked".into();
        node.branch_id = "other".into();
        node.parent_id = sent.parent.clone();
        ChatNodeMutationResult {
            outcome: ChatNodeMutationOutcome {
                node, new_branch_id: "other".into(), side_effects: Default::default(),
            },
            cancelled_work_ids: vec![], reverted_memory_ids: vec![], turn_id: None,
        }
    }

    fn forking() -> Root {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        root.app.chat.nodes = vec![fixture_node(0), fixture_node(1)];
        root.app.chat.nodes[0].branch_id = "ancestor".into();
        root.ui.composer = TextEdit::new("  新问题  ");
        annotate(&mut root, "note", "备注");
        for id in ["art_first", "art_second"] {
            let slot = begin_attachment(&mut root, id.into(), "image/png".into());
            apply::upload(&mut root.app, slot, Ok(uploaded(id)));
        }
        begin_fork(&mut root, "n0");
        root
    }

    fn review_and_prepare(root: &mut Root) -> PendingSend {
        assert!(prepare(root).is_none());
        let shown = send_review(root).unwrap();
        acknowledge_send(root, &shown);
        assert!(root.app.composer.sending.is_none());
        prepare(root).unwrap()
    }

    #[test]
    fn tree_writes_sends_and_forks_exclude_each_other_across_branches_only_within_one_chat() {
        for fork in [true, false] {
            let mut root = forking();
            if !fork { cancel_fork(&mut root); }
            let key = ("a".to_owned(), ChatWrite::Tree);
            let tree = root.app.begin_chat_write(&key).unwrap();
            assert!(prepare(&mut root).is_none());
            assert!(root.app.finish_chat_write(&key, tree.operation));
            let sent = prepare(&mut root).unwrap();
            root.app.conn.stream_generation += 1;
            root.app.conn.resync_generation += 1;
            select(&mut root, "a", "other");
            root.ui.composer = TextEdit::new("另一个分支");
            assert!(prepare(&mut root).is_none());
            assert!(root.app.begin_chat_write(&key).is_none());
            select(&mut root, "b", "main");
            root.ui.composer = TextEdit::new("另一个会话");
            let other = prepare(&mut root).unwrap();
            settle(&mut root, sent, Err(ApiError::Transport("断开".into())));
            assert!(!root.app.tree_write_pending("a"));
            assert!(root.app.tree_write_pending("b"));
            assert!(!root.app.chat.stale);
            assert_eq!(root.ui.composer.text, "另一个会话");
            settle(&mut root, other, Err(ApiError::Invalid("未提交".into())));
            assert!(root.app.chat_writes.is_empty());
        }
    }

    #[test]
    fn a_new_daemon_requires_review_and_old_receipts_cannot_clear_its_replacement() {
        use crate::api::Client;
        for parked in [true, false] {
            for fork in [true, false] {
                let mut root = forking();
                if !fork { cancel_fork(&mut root); }
                root.app.client = Some(Client::new("http://localhost".into(), "one".into()));
                root.app.conn.stream_epoch = Some("one".into());
                root.app.conn.commit_epoch();
                let sent = prepare(&mut root).unwrap();
                let accepted = if fork { Accepted::Fork(fork_receipt(&sent)) }
                    else { Accepted::Message(response(&sent)) };
                root.app.conn.phase = ConnPhase::Offline;
                root.app.client = None;
                assert!(!bind(&mut root));
                assert!(root.app.composer.sending.is_some());
                root.app.conn.phase = ConnPhase::Ready;
                root.app.conn.stream_generation += 1;
                root.app.client = Some(Client::new("http://localhost".into(), "one".into()));
                assert!(!bind(&mut root));
                assert!(root.app.tree_write_pending("a"));
                if parked { select(&mut root, "b", "main"); }
                root.app.client = Some(Client::new("http://localhost".into(), "two".into()));
                root.app.conn.daemon_generation += 1;
                if !parked { root.app.conn.stream_epoch = Some("two".into()); }
                root.app.conn.commit_epoch();
                if parked {
                    select(&mut root, "a", "main");
                    root.app.chat.nodes = vec![fixture_node(0)];
                } else {
                    assert!(bind(&mut root));
                }
                assert!(!root.app.tree_write_pending("a"));
                assert_eq!(root.app.composer.retry.as_ref().unwrap().key, sent.idem);
                let replacement = review_and_prepare(&mut root);
                assert_ne!(replacement.idem, sent.idem);
                settle(&mut root, sent, Ok(accepted));
                assert_eq!(root.app.composer.sending.as_ref().unwrap().operation, replacement.operation);
                assert!(root.app.tree_write_pending("a") && !root.app.chat.stale);
                assert!(root.app.chat.live.is_none());
                assert_eq!(root.ui.composer.text, "  新问题  ");
                assert_eq!(root.ui.annotation_notes["note"].text, "备注");
                assert_eq!(root.app.composer.attachments.len(), 2);
            }
        }
    }

    #[test]
    fn timeout_retry_binds_review_to_the_draft_service_and_original_deadline() {
        for fork in [true, false] {
            for change in ["same", "restart", "token", "expired", "legacy", "headers"] {
                let mut root = forking();
                if !fork { cancel_fork(&mut root); }
                if change != "legacy" {
                    root.app.conn.stream_epoch = Some("a".into());
                    root.app.conn.commit_epoch();
                }
                let sent = prepare(&mut root).unwrap();
                let key = sent.idem.clone();
                settle(&mut root, sent, Err(ApiError::Http { status: 408, body: String::new() }));
                let old = send_review(&root).unwrap();
                root.ui.annotation_notes.insert("note".into(), TextEdit::new("其他"));
                acknowledge_send(&mut root, &old);
                assert!(send_review(&root).is_none());
                root.ui.annotation_notes.insert("note".into(), TextEdit::new("备注"));
                assert!(send_review(&root).is_some());
                select(&mut root, "b", "main");
                acknowledge_send(&mut root, &old);
                assert!(root.app.composer.retry.is_none());
                select(&mut root, "a", "main");
                root.app.chat.nodes = vec![fixture_node(0)];
                acknowledge_send(&mut root, &old);
                assert!(prepare(&mut root).is_none());
                let shown = send_review(&root).unwrap();
                acknowledge_send(&mut root, &shown);
                match change {
                    "restart" => {
                        root.app.conn.stream_epoch = Some("b".into());
                        root.app.conn.commit_epoch();
                    }
                    "token" => root.app.conn.daemon_generation += 1,
                    "headers" => root.app.conn.stream_epoch = None,
                    "expired" => root.app.composer.retry.as_mut().unwrap().replay.expire(),
                    _ => root.app.conn.stream_generation += 1,
                }
                assert_eq!(root.ui.composer.text, "  新问题  ");
                assert_eq!(root.app.composer.attachments.len(), 2);
                assert_eq!(root.ui.annotation_notes["note"].text, "备注");
                let retry = review_and_prepare(&mut root);
                assert_eq!(retry.idem == key, change == "same", "{change}");
                settle(&mut root, retry, Err(ApiError::Decode("bad response".into())));
                acknowledge_send(&mut root, &shown);
                assert!(prepare(&mut root).is_none());
            }
        }
    }

    #[test]
    fn a_worker_panic_releases_the_chat_and_requires_review_before_resending() {
        let mut root = forking();
        let sent = prepare(&mut root).unwrap();
        let key = sent.idem.clone();
        let result = super::super::worker_result(|| panic!("private panic payload"));
        settle(&mut root, sent, result);
        assert!(!root.app.tree_write_pending("a"));
        assert!(!root.app.composer.error.as_deref().unwrap().contains("private panic payload"));
        assert_eq!(root.ui.composer.text, "  新问题  ");
        assert_eq!(root.app.composer.attachments.len(), 2);
        assert_eq!(review_and_prepare(&mut root).idem, key);
    }

    #[test]
    fn local_rejection_does_not_lose_an_unconfirmed_message_or_fork() {
        for fork in [true, false] {
            let mut root = forking();
            if !fork { cancel_fork(&mut root); }
            let unsent = prepare(&mut root).unwrap();
            settle(&mut root, unsent, Err(ApiError::Invalid("未发送".into())));
            assert!(root.app.composer.retry.is_none());
            let sent = prepare(&mut root).unwrap();
            let key = sent.idem.clone();
            settle(&mut root, sent, Err(ApiError::Transport("中断".into())));
            let retry = review_and_prepare(&mut root);
            settle(&mut root, retry, Err(ApiError::Invalid("未发送".into())));
            let next = review_and_prepare(&mut root);
            assert_eq!(next.idem, key);
        }
    }

    #[test]
    fn fork_cancel_and_retries_keep_input_but_cannot_reuse_a_different_target_key() {
        let mut root = forking();
        let first = prepare(&mut root).unwrap();
        assert_eq!(first.parent.as_deref(), Some("n0"));
        assert!(first.request.execution_tier.is_none() && first.request.reasoning_effort.is_none());
        assert!(first.request.expected_branch_id.is_none());
        let key = first.idem.clone();
        cancel_fork(&mut root);
        assert_eq!(root.app.composer.branch_from.as_deref(), Some("n0"));
        settle(&mut root, first, Err(ApiError::Transport("disconnected".into())));
        let same = review_and_prepare(&mut root);
        assert_eq!(same.idem, key);
        settle(&mut root, same, Err(ApiError::Transport("disconnected".into())));
        begin_fork(&mut root, "n1");
        let second = prepare(&mut root).unwrap();
        assert_ne!(second.idem, key);
        let key = second.idem.clone();
        settle(&mut root, second, Err(ApiError::Transport("disconnected".into())));
        cancel_fork(&mut root);
        assert_eq!(root.ui.composer.text, "  新问题  ");
        assert_eq!(root.ui.annotation_notes["note"].text, "备注");
        let normal = prepare(&mut root).unwrap();
        assert!(normal.parent.is_none());
        assert_ne!(normal.idem, key);
        assert_eq!(normal.request.expected_branch_id.as_deref(), Some("main"));
        assert_eq!(normal.request.attachments, ["art_first", "art_second"]);
    }

    #[test]
    fn invalid_fork_or_message_receipts_never_consume_any_part_of_the_draft() {
        for case in 0..7 {
            let mut root = forking();
            if case >= 4 { cancel_fork(&mut root); }
            let sent = prepare(&mut root).unwrap();
            let receipt = if case < 4 {
                let mut r = fork_receipt(&sent);
                match case {
                    0 => r.outcome.node.parent_id = Some("n1".into()),
                    1 => r.outcome.node.attachments.swap(0, 1),
                    2 => r.outcome.node.annotations[0].note.clear(),
                    _ => r.outcome.node.visibility = NodeVisibility::Reverted,
                }
                Accepted::Fork(r)
            } else {
                let mut r = response(&sent);
                match case {
                    4 => r.user_node.attachments[0] = ContentItem::Text {
                        text: "[Attached Artifact: id=art_first-more mime=text/plain name=art_first]".into(),
                    },
                    5 => r.user_node.content_text.clear(),
                    _ => r.user_node.attachments.clear(),
                }
                Accepted::Message(r)
            };
            let key = sent.idem.clone();
            settle(&mut root, sent, Ok(receipt));
            assert!(root.app.composer.error.is_some());
            assert_eq!(root.ui.composer.text, "  新问题  ");
            assert_eq!(root.app.composer.attachments.len(), 2);
            assert_eq!(root.ui.annotation_notes["note"].text, "备注");
            assert_eq!(review_and_prepare(&mut root).idem, key);
        }
    }

    #[test]
    fn fork_receipt_after_sse_switch_only_settles_the_original_branch() {
        let mut root = forking();
        let sent = prepare(&mut root).unwrap();
        let mut r = fork_receipt(&sent);
        r.outcome.node.attachments[1] = ContentItem::Text {
            text: "[Attached Artifact: id=art_second mime=text/plain name=文 件.txt]".into(),
        };
        event(&mut root, EventMsg::ChatNodeUpdated {
            chat_id: "a".into(), node_id: "forked".into(), branch_id: "other".into(), kind: "branched".into(),
        });
        assert!(bind(&mut root));
        assert_eq!(root.app.chat.branch_id.as_deref(), Some("other"));
        root.ui.composer = TextEdit::new("新分支正文");
        event(&mut root, EventMsg::TurnStarted { turn_id: "new-turn".into() });
        settle(&mut root, sent, Ok(Accepted::Fork(r)));
        assert_eq!(root.ui.composer.text, "新分支正文");
        assert_eq!(root.app.chat.live.as_ref().unwrap().turn_id.as_deref(), Some("new-turn"));
        select(&mut root, "a", "main");
        assert!(root.ui.composer.text.is_empty());
        assert!(root.app.composer.branch_from.is_none() && root.app.composer.attachments.is_empty());
        assert!(root.ui.annotation_notes.is_empty());
    }

    fn event(root: &mut Root, event: EventMsg) {
        let seq = root.app.conn.applied_seq + 1;
        apply_event(&mut root.app, DaemonEventEnvelope {
            seq, ts_ms: 0, scope: EventScope { chat_id: Some("a".into()), ..Default::default() }, event
        });
    }

    fn uploaded(id: &str) -> ArtifactUploadResponse {
        serde_json::from_value(serde_json::json!({
            "artifact": { "artifact_id": id, "sha256":"", "byte_len":42, "kind":"image",
                "mime_type":"image/png", "metadata":{}, "created_at_ms":0, "last_accessed_at_ms":0 },
            "deduplicated":false
        })).unwrap()
    }

    fn annotate(root: &mut Root, id: &str, note: &str) {
        root.app.composer.annotations.push(InlineAnnotation {
            id: id.into(), target_node_id: "q".into(), quote: id.into(), note: String::new(),
            start_offset:None, end_offset:None, source_file:None, source_line:None,
        });
        root.ui.annotation_notes.insert(id.into(), TextEdit::new(note));
    }

    #[test]
    fn normalized_request_only_clears_the_exact_original_text() {
        for parked in [false, true] {
            for (original, edited, expected) in [
                (" 文本\n", " 文本\n", ""),
                (" 文本\n", "文本", "文本"),
                ("文本", "文本\n ", "文本\n "),
                ("　", "  ", "  "),
            ] {
                let mut root = Root::new();
                select(&mut root, "a", "main");
                annotate(&mut root, "quote", "note");
                root.ui.composer = TextEdit::new(original);
                let sent = prepare(&mut root).unwrap();
                assert_eq!(sent.request.content, original.trim());
                root.ui.composer = TextEdit::new(edited);
                if parked { select(&mut root, "b", "main"); }
                accept(&mut root, sent);
                if parked { select(&mut root, "a", "main"); }
                assert_eq!(root.ui.composer.text, expected);
                assert!(root.app.composer.annotations.is_empty());
                assert!(root.app.composer.sending.is_none());
            }
        }
    }

    #[test]
    fn ime_preedit_is_neither_sent_nor_lost_on_acceptance_or_switch() {
        for park_before_receipt in [true, false] {
            let mut root = Root::new();
            select(&mut root, "a", "main");
            root.ui.composer = TextEdit::new("原文");
            annotate(&mut root, "quote", "备注");
            let preedit = rune::Ime::Preedit("新".into(), None, Vec::new());
            let _ = root.ui.composer.ime(&preedit);
            assert!(prepare(&mut root).is_none());
            root.ui.composer.cancel_composition();
            let _ = root.ui.annotation_notes.get_mut("quote").unwrap().ime(&preedit);
            assert!(prepare(&mut root).is_none());
            root.ui.annotation_notes.get_mut("quote").unwrap().cancel_composition();
            let sent = prepare(&mut root).unwrap();
            let _ = root.ui.composer.ime(&preedit);
            let _ = root.ui.annotation_notes.get_mut("quote").unwrap().ime(&preedit);
            if park_before_receipt { select(&mut root, "b", "main"); }
            accept(&mut root, sent);
            if !park_before_receipt {
                assert!(root.ui.composer.is_composing());
                assert!(root.ui.annotation_notes["quote"].is_composing());
                select(&mut root, "b", "main");
            }
            assert!(root.ui.composer.text.is_empty());
            assert!(root.ui.annotation_notes.is_empty());
            select(&mut root, "a", "main");
            assert_eq!(root.ui.composer.text, "原文新");
            assert_eq!(root.ui.annotation_notes["quote"].text, "备注新");
        }
    }

    #[test]
    fn stale_connection_can_settle_its_draft_and_refresh_but_not_change_the_turn_defaults_or_auth() {
        use crate::api::dto::{OrchestrationProfileKind, ReasoningEffort};
        let mut changes: [fn(&mut Connection); 4] = [
            |conn| conn.stream_generation += 1,
            |conn| conn.resync_generation += 1,
            |conn| conn.resync_pending = Some(4),
            |conn| conn.phase = ConnPhase::Connecting,
        ];
        for change in &mut changes {
            for result in [
                Ok(()),
                Err(ApiError::Transport("上次连接断开".into())),
                Err(ApiError::Http { status: 401, body: String::new() }),
            ] {
                let mut root = Root::new();
                select(&mut root, "a", "main");
                root.app.composer.effort = Some(ReasoningEffort::Low);
                root.ui.composer = TextEdit::new("question");
                let sent = prepare(&mut root).unwrap();
                let idem = sent.idem.clone();
                change(&mut root.app.conn);
                let phase = root.app.conn.phase;
                root.app.chats.push(serde_json::from_value(serde_json::json!({
                    "id":"a", "title":"a", "title_locked":false, "pinned":false, "archived":false,
                    "active_branch_id":"main", "memory_snapshot_version":0, "execution_tier":"pro",
                    "reasoning_effort":"high", "created_at_ms":0, "updated_at_ms":0, "last_message_at_ms":0
                })).unwrap());
                let ok = result.is_ok();
                let retryable = result.as_ref().is_err_and(ApiError::is_retryable);
                let result = result.map(|()| response(&sent));
                finish(&mut root, sent, result);
                assert!(root.app.composer.sending.is_none());
                assert!(root.app.chat.live.is_none());
                assert_eq!(root.app.chat.stale, ok || retryable);
                assert_eq!(root.app.chats[0].execution_tier, OrchestrationProfileKind::Pro);
                assert_eq!(root.app.chats[0].reasoning_effort, Some(ReasoningEffort::High));
                assert_eq!(root.app.conn.phase, phase);
                assert_eq!(root.ui.composer.text, if ok { "" } else { "question" });
                assert_eq!(root.app.composer.error.is_some(), !ok);
                if retryable {
                    root.app.conn.phase = ConnPhase::Ready;
                    root.app.conn.resync_pending = None;
                    let same_connection = root.app.conn.stream_generation == 0 && root.app.conn.resync_generation == 0;
                    assert_eq!(review_and_prepare(&mut root).idem == idem, same_connection);
                }
            }
        }
    }

    #[test]
    fn startup_and_branch_pending_files_bind_to_their_intended_chats() {
        let mut root = Root::new();
        attach_files(&mut root, &["startup.png".into()]);
        root.app.chat.select(Some("a".into()), None);
        attach_files(&mut root, &["for-a.png".into()]);
        forget_chat(&mut root, "unrelated");
        select(&mut root, "b", "main");
        assert_eq!(root.app.composer.attachments.len(), 1);
        assert_eq!(root.app.composer.attachments[0].name, "startup.png");
        root.app.chat.select(Some("a".into()), Some("main".into()));
        // The platform can deliver another file before the next UI poll.
        attach_files(&mut root, &["also-for-a.png".into()]);
        let names: Vec<_> = root.app.composer.attachments.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["for-a.png", "also-for-a.png"]);
        assert_eq!(root.app.upload_queue.len(), 3);
        forget_chat(&mut root, "b");
        assert_eq!(root.app.upload_queue.len(), 2);
        assert_eq!(root.app.composer.attachments.len(), 2);
    }

    #[test]
    fn deletion_removes_all_branches_without_releasing_running_jobs_or_other_files() {
        let mut root = Root::new();
        select(&mut root, "b", "main");
        attach_files(&mut root, &["keep.png".into()]);
        select(&mut root, "a", "other");
        attach_files(&mut root, &["other.png".into()]);
        select(&mut root, "a", "main");
        root.ui.composer = TextEdit::new("question");
        annotate(&mut root, "quote", "note");
        let pending = prepare(&mut root).unwrap();
        attach_files(&mut root, &["main.png".into()]);
        let removed = begin_attachment(&mut root, "running.png".into(), "image/png".into());
        root.app.uploads_in_flight = 1;
        root.app.capture_pending = true;
        root.ui.edit_draft = TextEdit::new("edit");
        root.ui.editing_node = Some("node".into());
        root.app.chat.select(None, None);
        forget_chat(&mut root, "a");
        root.app.forget_chat_writes("a");
        assert_eq!(root.app.saved_drafts.len(), 1);
        assert_eq!(root.app.upload_queue.len(), 1);
        assert_eq!(root.app.upload_queue[0].1, PathBuf::from("keep.png"));
        assert_eq!(root.app.uploads_in_flight, 1);
        assert!(root.app.capture_pending);
        assert!(root.ui.annotation_notes.is_empty());
        assert!(root.ui.editing_node.is_none());
        assert!(root.ui.edit_draft.text.is_empty());
        assert!(root.ui.composer.text.is_empty());
        assert!(root.app.draft_owner.is_none());
        select(&mut root, "a", "main");
        root.ui.composer = TextEdit::new("question");
        let new = prepare(&mut root).unwrap();
        accept(&mut root, pending);
        apply::upload(&mut root.app, removed, Ok(uploaded("removed")));
        assert_eq!(root.app.composer.sending.as_ref().map(|s| s.operation), Some(new.operation));
        assert_eq!(root.ui.composer.text, "question");
        assert!(root.app.chat.live.is_none());
        assert!(root.app.composer.attachments.is_empty());
        select(&mut root, "b", "main");
        assert_eq!(root.app.composer.attachments[0].name, "keep.png");
    }

    #[test]
    fn stale_or_invalid_upload_and_readded_identical_file_do_not_corrupt_draft() {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        let add = |root: &mut Root| begin_attachment(root, "same.png".into(), "image/png".into());
        let previous = ConnectionStamp::new(&root.app.conn);
        let first = add(&mut root);
        root.app.conn.stream_generation += 1;
        let current = ConnectionStamp::new(&root.app.conn);
        finish_upload(&mut root, first, previous, Err(ApiError::Http { status: 401, body: String::new() }));
        assert_eq!(root.app.conn.phase, ConnPhase::Ready);
        assert!(!root.app.composer.attachments[0].uploading);
        assert!(root.app.composer.attachments[0].error.is_some());
        let invalid = add(&mut root);
        finish_upload(&mut root, invalid, current, Ok(uploaded(" ")));
        assert!(root.app.composer.attachments[1].error.is_some());
        assert!(prepare(&mut root).is_none());
        root.app.composer.attachments.clear();
        let sent_id = add(&mut root);
        finish_upload(&mut root, sent_id, current, Ok(uploaded("same")));
        let pending = prepare(&mut root).unwrap();
        root.app.composer.attachments.clear();
        let new_id = add(&mut root);
        finish_upload(&mut root, new_id, current, Ok(uploaded("same")));
        accept(&mut root, pending);
        assert_eq!(root.app.composer.attachments.len(), 1);
        assert_eq!(root.app.composer.attachments[0].draft_id, new_id);
    }

    #[test]
    fn same_names_out_of_order_removed_and_inactive_uploads_are_isolated() {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        let mut add = || begin_attachment(&mut root, "same.png".into(), "image/png".into());
        let first = add();
        let removed = add();
        let last = add();
        root.app.composer.attachments.remove(1);
        apply::upload(&mut root.app, last, Ok(uploaded("third")));
        apply::upload(&mut root.app, removed, Ok(uploaded("removed")));
        select(&mut root, "b", "main");
        apply::upload(&mut root.app, first, Ok(uploaded("first")));
        assert!(root.app.composer.attachments.is_empty());
        select(&mut root, "a", "main");
        assert_eq!(prepare(&mut root).unwrap().request.attachments, ["first", "third"]);
    }

    #[test]
    fn annotation_only_retry_preserves_ids_notes_and_later_edits() {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        for i in 0..10 { annotate(&mut root, &i.to_string(), &format!("note {i}")); }
        root.app.composer.annotations.remove(0);
        root.ui.annotation_notes.remove("0");
        let first = prepare(&mut root).unwrap();
        let key = first.idem.clone();
        assert_eq!(first.request.annotations[0].note, "note 1");
        assert_eq!(first.request.annotations[8].note, "note 9");
        assert!(prepare(&mut root).is_none());
        finish(&mut root, first, Err(ApiError::Transport("断开".into())));
        let retry = review_and_prepare(&mut root);
        assert_eq!(key, retry.idem);
        root.ui.composer = TextEdit::new("new");
        *root.ui.annotation_notes.get_mut("1").unwrap() = TextEdit::new("changed");
        annotate(&mut root, "next", "more");
        begin_attachment(&mut root, "new".into(), "text/plain".into());
        accept(&mut root, retry);
        assert_eq!(root.ui.composer.text, "new");
        assert_eq!(root.app.composer.attachments.len(), 1);
        assert_eq!(root.ui.annotation_notes.len(), 2);
        assert_eq!(root.app.composer.annotations[0].note, "changed");
    }

    #[test]
    fn switching_branches_and_chats_never_installs_a_late_live_turn() {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        root.ui.composer = TextEdit::new("first");
        let first = prepare(&mut root).unwrap();
        select(&mut root, "a", "other");
        assert!(root.ui.composer.text.is_empty());
        root.ui.composer = TextEdit::new("other branch");
        select(&mut root, "b", "main");
        root.ui.composer = TextEdit::new("other chat");
        select(&mut root, "a", "main");
        assert_eq!(root.ui.composer.text, "first");
        accept(&mut root, first);
        assert!(root.ui.composer.text.is_empty());
        assert!(root.app.chat.live.is_none());
        assert!(root.app.chat.stale);
        select(&mut root, "b", "main");
        assert_eq!(root.ui.composer.text, "other chat");
        select(&mut root, "a", "other");
        assert_eq!(root.ui.composer.text, "other branch");
    }

    #[test]
    fn late_acceptance_cannot_blank_or_restart_an_sse_turn() {
        for complete in [false,true] {
            let mut root = Root::new();
            select(&mut root, "a", "main");
            root.ui.composer = TextEdit::new("question");
            let pending = prepare(&mut root).unwrap();
            event(&mut root, EventMsg::TurnStarted { turn_id: "t".into() });
            event(&mut root, EventMsg::AgentMessageDelta { delta: "reply".into() });
            if complete {
                event(&mut root, EventMsg::TurnComplete {
                    turn_id: "t".into(), last_agent_message: None, usage: Default::default(), tool_calls_count:0
                });
            }
            event(&mut root, EventMsg::TurnComplete {
                turn_id: "unrelated".into(), last_agent_message: Some("bad".into()),
                usage: Default::default(), tool_calls_count:0
            });
            accept(&mut root, pending);
            let live = root.app.chat.live.unwrap();
            assert_eq!(live.message, "reply");
            assert_eq!(live.active, !complete);
            assert!(root.app.chat.nodes.is_empty());
        }
    }

    #[test]
    fn failed_attachment_or_wrong_branch_never_consumes_the_draft() {
        let mut root = Root::new();
        select(&mut root, "a", "main");
        root.ui.composer = TextEdit::new("hello");
        let id = begin_attachment(&mut root, "file".into(), "text/plain".into());
        apply::upload(&mut root.app, id, Err(ApiError::Invalid("file".into())));
        assert!(prepare(&mut root).is_none());
        root.app.composer.attachments.clear();
        let sent = prepare(&mut root).unwrap();
        let previous_key = sent.idem.clone();
        let mut wrong = response(&sent);
        wrong.user_node.branch_id = "other".into();
        finish(&mut root, sent, Ok(wrong));
        assert_eq!(root.ui.composer.text, "hello");
        assert!(root.app.chat.live.is_none());
        root.ui.composer = TextEdit::new("edited");
        assert_ne!(prepare(&mut root).unwrap().idem, previous_key);
    }

    #[test]
    fn shared_ancestor_edits_are_scoped_by_branch_and_preserve_ime_preedit() {
        let mut root = Root::new();
        let open = |root: &mut Root, branch: &str| {
            select(root, "a", branch);
            root.app.chat.nodes = vec![fixture_node(0)];
            begin_edit(root, "n0");
        };
        open(&mut root, "main");
        root.ui.edit_draft = TextEdit::new("提交原文");
        let _ = root.ui.edit_draft.ime(&rune::Ime::Preedit("未确认".into(), None, Vec::new()));
        settle_edit(&mut root, "a", "main", "n0", "提交原文");
        assert!(root.ui.edit_draft.is_composing());
        open(&mut root, "other");
        assert!(root.ui.edit_draft.text.is_empty());
        root.ui.edit_draft = TextEdit::new("提交原文");
        settle_edit(&mut root, "a", "main", "n0", "提交原文");
        assert_eq!(root.ui.editing_node.as_deref(), Some("n0"));
        open(&mut root, "main");
        assert_eq!(root.ui.edit_draft.text, "提交原文未确认");
        assert!(!root.ui.edit_draft.is_composing());
        settle_edit(&mut root, "a", "other", "n0", "提交原文");
        assert!(root.app.saved_edits.is_empty());
        assert_eq!(root.ui.edit_draft.text, "提交原文未确认");
        forget_chat(&mut root, "a");
        assert!(root.app.saved_edits.is_empty() && root.ui.editing_node.is_none());
    }
}
