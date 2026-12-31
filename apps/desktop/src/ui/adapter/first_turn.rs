//! A new Chat is a local draft until the first explicit send. The daemon owns
//! chat and branch creation, and no message is posted before validation.
use std::collections::{BTreeMap, VecDeque};
use std::ops::ControlFlow;
use std::sync::{Arc, mpsc};

use super::drafts;
use crate::api::dto::{ChatResponse, CreateChat};
use crate::api::{ApiError, Client};
use crate::app::replay::{Replay, Review, uncertain};
use crate::app::state::{DaemonIdentity, SavedDraft};
use crate::app::{ConnPhase, Screen, ToastKind, UiHint, apply};
use crate::features::chat;
use crate::ui::Root;

// The temporary entrance never shares a draft, uncertain submission or
// idempotency key with a normal, projectless Chat.
// Include a generation only for temporary sessions. A late create receipt
// can clean up its own record without blocking a new temporary conversation.
type Project = (Option<String>, bool, u64);

pub(super) fn scope(app: &crate::app::AppState) -> Project {
    if app.nav.temporary {
        (None, true, app.nav.temporary_serial)
    } else {
        (app.nav.project_id.clone(), false, 0)
    }
}
type Owner = (String, String);

#[derive(Default)]
pub struct FirstTurn {
    // Empty chat id reserves one draft per project, empty branch id reserves
    // a selected chat whose initial branch has not loaded yet.
    pub(super) unbound: Owner,
    pending: BTreeMap<Project, Creation>,
    retries: BTreeMap<Project, Attempt>,
    temporary: Option<Temporary>,
    cleanup: Option<rune::task::Queue<Cleanup>>,
    pub(super) posting: BTreeMap<u64, drafts::Posting>,
    pub(super) drafts: drafts::DraftStore,
    alternates: BTreeMap<Owner, VecDeque<Owner>>,
}

/// Keep ownership of the original endpoint even while discovery is offline.
/// The worker settles this receipt before dispatching any Rune callback, so
/// quit cleanup never depends on the UI pumping another frame.
struct Temporary {
    daemon: DaemonIdentity,
    client: Client,
    id: String,
    reference_memory: bool,
    receipt: mpsc::Receiver<Option<u64>>,
}

impl Temporary {
    fn begin(root: &Root, client: &Client, id: String) -> (Self, mpsc::Sender<Option<u64>>) {
        let (tx, receipt) = mpsc::channel();
        (
            Self {
                daemon: DaemonIdentity::capture(&root.app),
                client: client.clone(),
                id,
                reference_memory: root.app.nav.temporary_reference_memory,
                receipt,
            },
            tx,
        )
    }

    /// Runs only on the cleanup worker, never on the UI thread. A failed
    /// transport can hide a successful create. Verify the exact private row
    /// before deleting, and never delete an ordinary chat on an old daemon.
    fn remove(self) -> Result<(), ApiError> {
        let Ok(created) = self.receipt.recv() else {
            return Ok(());
        };
        let current = match chat::get(&self.client, &self.id) {
            Err(error) if missing_chat(&error, &self.id) => return Ok(()),
            result => result?.chat,
        };
        if current.id != self.id
            || !current.temporary
            || !current.do_not_remember
            || current.project_id.is_some()
            || current.reference_memory != self.reference_memory
            || created.is_some_and(|stamp| current.created_at_ms != stamp)
            || (created.is_none() && current.active_leaf_node_id.is_some())
        {
            return Err(ApiError::Invalid("临时聊天身份已改变".into()));
        }
        match chat::delete(&self.client, &self.id) {
            Ok(response) if response.deleted && response.id == self.id => Ok(()),
            Ok(_) => Err(ApiError::Invalid("临时聊天删除回执不一致".into())),
            Err(error) if missing_chat(&error, &self.id) => Ok(()),
            Err(error) => Err(error),
        }
    }
}

fn missing_chat(error: &ApiError, id: &str) -> bool {
    matches!(error, ApiError::Api { status: 404, code, details, .. }
        if code == "not_found" && details["entity"] == "chat" && details["id"] == id)
}

/// Use only after validating the read generation. A missing route, branch
/// or node is not evidence that the selected conversation was removed.
pub(super) fn retire_missing(root: &mut Root, error: Option<&ApiError>) -> bool {
    if !root.app.nav.temporary {
        return false;
    }
    let (Some(error), Some(id)) = (error, root.app.chat.chat_id.as_deref()) else {
        return false;
    };
    if !missing_chat(error, id) {
        return false;
    }
    retire_temporary(root, None);
    root.app.toast(ToastKind::Info, "临时聊天已结束。");
    true
}

enum Cleanup {
    Remove(Temporary),
    Finish(Arc<rune::QuitCleanup>),
}

const CLEANUP_WARNING: &str = "未确认临时聊天已结束，本机服务退出后将释放会话";

fn cleanup_queue(handle: rune::AppHandle<Root>) -> rune::task::Queue<Cleanup> {
    rune::task::queue("openo1-temporary-cleanup", move |job| {
        match job {
            Cleanup::Remove(session) => {
                if super::worker_result(|| session.remove()).is_err() {
                    handle.update(|root, tx| {
                        root.app.toast(ToastKind::Warning, CLEANUP_WARNING);
                        tx.instant();
                    });
                }
            }
            Cleanup::Finish(token) => drop(token),
        }
        ControlFlow::Continue(())
    })
}

/// A legacy daemon may ignore "temporary" or still use its on-disk WAL.
pub(crate) fn temporary_blocker(root: &Root) -> Option<&'static str> {
    if !root.app.nav.temporary {
        return None;
    }
    match root.app.health.as_ref() {
        Some(health) if health.temporary_chat_in_memory => None,
        Some(_) => Some("请更新并重启本机服务后再发送临时消息"),
        None => Some("正在确认本机服务是否支持临时聊天"),
    }
}

pub(crate) fn temporary_memory_locked(root: &Root) -> bool {
    root.app.chat.chat_id.is_some()
        || first_turn_pending(root)
        || root.ui.first_turn.retries.contains_key(&scope(&root.app))
}

pub(crate) fn first_turn_has_file(state: &FirstTurn, id: u64) -> bool {
    state
        .pending
        .values()
        .map(|creation| &creation.submitted)
        .chain(state.posting.values().map(|post| &post.submitted))
        .any(|draft| {
            draft
                .composer
                .attachments
                .iter()
                .any(|file| file.draft_id == id)
        })
}

struct Attempt {
    request: CreateChat,
    key: String,
    replay: Replay,
}

struct Creation {
    operation: u64,
    generation: u64,
    selection: u64,
    daemon: DaemonIdentity,
    connection: super::drafts::ConnectionStamp,
    attempt: Attempt,
    submitted: SavedDraft,
    left_chat: bool,
}

pub(super) fn creating(state: &FirstTurn, project: &Project) -> bool {
    state.pending.contains_key(project)
}

pub fn first_turn_pending(root: &Root) -> bool {
    root.app.chat.chat_id.is_none() && creating(&root.ui.first_turn, &scope(&root.app))
}

pub fn new_chat(root: &mut Root) {
    if root.app.is_preview() {
        return;
    }
    let app = &mut root.app;
    if app.chat.chat_id.is_some() || app.nav.screen != Screen::Chat {
        app.create_generation = app.create_generation.wrapping_add(1);
        app.chat.select(None, None);
    }
    app.nav.screen = Screen::Chat;
    super::sync_selection(root);
}

pub(super) fn entrance(project: &Project) -> Owner {
    if project.1 {
        return (String::new(), "temporary".into());
    }
    (
        String::new(),
        project
            .0
            .as_ref()
            .map(|id| format!("project:{id}"))
            .unwrap_or_default(),
    )
}

pub(super) fn displayed(root: &Root) -> &Owner {
    root.app
        .draft_owner
        .as_ref()
        .unwrap_or(&root.ui.first_turn.unbound)
}

pub fn has_alternate_draft(root: &Root) -> bool {
    root.app.composer.sending.is_none()
        && !first_turn_pending(root)
        && root.ui.first_turn.alternates.contains_key(displayed(root))
}

// Alternate drafts also live in saved_drafts so attachment operations can
// settle by local draft id even while their editor is hidden.
pub(super) fn stash(root: &mut Root, owner: Owner, draft: SavedDraft) {
    let key = (
        String::new(),
        format!("alternate:{}", root.app.next_operation()),
    );
    root.app.saved_drafts.insert(key.clone(), draft);
    root.ui
        .first_turn
        .alternates
        .entry(owner)
        .or_default()
        .push_back(key);
}

pub(super) fn forget_alternates(
    root: &mut Root,
    chat_id: &str,
    removed: &mut std::collections::HashSet<u64>,
) {
    let app = &mut root.app;
    root.ui.first_turn.alternates.retain(|(chat, _), queue| {
        if chat != chat_id {
            return true;
        }
        for key in queue {
            if let Some(draft) = app.saved_drafts.remove(key) {
                removed.extend(draft.composer.attachments.iter().map(|file| file.draft_id));
            }
        }
        false
    });
}

pub fn switch_draft(root: &mut Root) {
    super::drafts::bind(root);
    if !has_alternate_draft(root) {
        return;
    }
    let owner = displayed(root).clone();
    let queue = root.ui.first_turn.alternates.get_mut(&owner).unwrap();
    let Some(key) = queue.pop_front() else { return };
    if queue.is_empty() {
        root.ui.first_turn.alternates.remove(&owner);
    }
    let Some(draft) = root.app.saved_drafts.remove(&key) else {
        return;
    };
    let current = super::drafts::take_current(root);
    if super::drafts::has_content(&current) {
        stash(root, owner, current);
    }
    super::drafts::install(root, draft);
}

/// Return a failed submission to its original editor. Keep any new text,
/// composition and attachments in a separate, independently editable draft.
pub(super) fn restore(root: &mut Root, owner: Owner, submitted: SavedDraft) {
    let later = if displayed(root) == &owner {
        let later = drafts::take_current(root);
        drafts::install(root, submitted);
        Some(later)
    } else {
        root.app.saved_drafts.insert(owner.clone(), submitted)
    };
    if let Some(later) = later.filter(drafts::has_content) {
        stash(root, owner, later);
    }
}

pub(super) fn review(root: &Root) -> Option<Review> {
    let app = &root.app;
    root.ui
        .first_turn
        .retries
        .get(&scope(app))?
        .replay
        .needed(&app.conn, app.chat.generation)
}

pub(super) fn acknowledge(root: &mut Root, shown: &Review) {
    let app = &root.app;
    if let Some(previous) = root.ui.first_turn.retries.get_mut(&scope(app)) {
        previous
            .replay
            .acknowledge(&app.conn, app.chat.generation, shown);
    }
}

pub(super) fn observe_screen(root: &mut Root) {
    let app = &root.app;
    let Some(pending) = root.ui.first_turn.pending.get_mut(&scope(app)) else {
        return;
    };
    pending.left_chat |= app.nav.screen != Screen::Chat;
    // A discovery gap does not prove a daemon change. Once a replacement
    // is ready, an obsolete worker must not block this editor indefinitely.
    if app.conn.phase == ConnPhase::Ready
        && app.conn.resync_pending.is_none()
        && app.client.is_some()
        && !pending.daemon.same_daemon(app)
    {
        let operation = pending.operation;
        let project = scope(app);
        finish(
            root,
            &project,
            operation,
            Err(ApiError::Transport("连接已切换".into())),
        );
    }
}

pub(super) fn start(root: &mut Root, client: Client) {
    if retire_replaced(root) {
        return;
    }
    if root.app.nav.screen != Screen::Chat
        || root.app.chat.chat_id.is_some()
        || root.app.draft_owner.is_some()
        || first_turn_pending(root)
        || root.ui.composer.is_composing()
        || root.app.composer.sending.is_some()
        || root.app.conn.epoch_changed()
    {
        return;
    }
    let app = &mut root.app;
    if app.prefs.display_loading {
        app.toast(ToastKind::Info, "正在读取新对话偏好，请稍后再发送");
        return;
    }
    if app.composer.branch_from.is_some() || app.composer.annotations.iter().any(|a|
        a.source_file.is_none() && !a.target_node_id.starts_with("work:") && !a.target_node_id.starts_with("terminal:")) {
        app.toast(ToastKind::Warning, "消息批注和分叉只能在原会话中发送");
        return;
    }
    if root.ui.composer.text.trim().is_empty() && app.composer.attachments.is_empty()
        && app.composer.annotations.is_empty() {
        return;
    }
    if !drafts::uploads_ready(app) {
        return;
    }
    let project = scope(app);
    let operation = app.next_operation();
    let state = &mut root.ui.first_turn;
    let retrying = state.retries.contains_key(&project);
    let attempt = if let Some(previous) = state.retries.get(&project) {
        let Some(reuse) = previous.replay.approved(&app.conn, app.chat.generation) else {
            app.composer.error = Some("请先核对上次创建会话的结果".into());
            return;
        };
        let mut previous = state.retries.remove(&project).unwrap();
        if reuse {
            previous.replay = previous.replay.retry(operation);
        } else {
            previous.key = app.next_idempotency_key();
            previous.replay = Replay::new(&app.conn, operation);
        }
        previous
    } else {
        Attempt {
            request: CreateChat {
                // Creating a row does not commit the draft. The daemon names
                // the chat only after the first message has been accepted.
                title: None,
                id: Some(format!(
                    "{}_{}",
                    if project.1 { "chat_tmp" } else { "chat" },
                    app.next_idempotency_key(),
                )),
                project_id: project.0.clone(),
                reasoning_effort: app.models.chat_effort(app.effective_chat_effort()),
                temporary: project.1,
                reference_memory: project.1.then_some(app.nav.temporary_reference_memory),
                do_not_remember: project.1,
                ..Default::default()
            },
            key: app.next_idempotency_key(),
            replay: Replay::new(&app.conn, operation),
        }
    };
    let request = attempt.request.clone();
    let key = attempt.key.clone();
    let receipt = if project.1 {
        let Some(id) = request.id.clone() else { return };
        let (session, receipt) = Temporary::begin(root, &client, id);
        root.ui.first_turn.temporary = Some(session);
        Some(receipt)
    } else {
        None
    };
    let mut submitted = drafts::take_current(root);
    submitted.composer.error = None;
    let app = &mut root.app;
    app.composer.effort = submitted.composer.effort;
    app.create_generation = app.create_generation.wrapping_add(1);
    root.ui.first_turn.pending.insert(
        project.clone(),
        Creation {
            operation,
            generation: app.create_generation,
            selection: app.chat.generation,
            daemon: DaemonIdentity::capture(app),
            connection: drafts::ConnectionStamp::new(&app.conn),
            attempt,
            submitted,
            left_chat: false,
        },
    );
    super::spawn_job(
        root,
        client,
        move |c| {
            // Even when the server's idempotency window has expired, the original
            // client-chosen chat id is unique. Check it before another create.
            let result = super::worker_result(|| {
                if retrying && let Some(id) = request.id.as_deref() {
                    match chat::get(c, id) {
                        Err(e) if missing_chat(&e, id) => {}
                        other => return other,
                    }
                }
                chat::create(c, &request, &key)
            });
            if let Some(receipt) = receipt {
                match &result {
                    Ok(response)
                        if response.chat.temporary
                            && response.chat.do_not_remember
                            && response.chat.project_id.is_none()
                            && Some(response.chat.reference_memory) == request.reference_memory
                            && response.chat.active_leaf_node_id.is_none()
                            && !response.chat.archived
                            && Some(&response.chat.id) == request.id.as_ref() =>
                    {
                        let _ = receipt.send(Some(response.chat.created_at_ms));
                    }
                    // A retry can fail while checking a previous ambiguous
                    // create. Its row may still need cleanup when we close.
                    Err(error) if retrying || uncertain(error) => {
                        let _ = receipt.send(None);
                    }
                    _ => {}
                }
            }
            result
        },
        move |root, result| finish(root, &project, operation, result),
    );
}

fn finish(
    root: &mut Root,
    project: &Project,
    operation: u64,
    result: Result<ChatResponse, ApiError>,
) -> UiHint {
    let state = &mut root.ui.first_turn;
    if state.pending.get(project).map(|p| p.operation) != Some(operation) {
        return UiHint::None;
    }
    let mut pending = state.pending.remove(project).unwrap();
    let app = &root.app;
    let connected = pending.daemon.same_daemon(app)
        && pending.connection.matches(&app.conn)
        && app.client.is_some()
        && !app.conn.epoch_changed();
    let current = connected
        && !pending.left_chat
        && app.nav.screen == Screen::Chat
        && app.create_generation == pending.generation
        && app.chat.generation == pending.selection
        && &scope(app) == project
        && app.chat.chat_id.is_none()
        && app.draft_owner.is_none();
    let result = result.and_then(|response| {
        let chat = &response.chat;
        if Some(&chat.id) != pending.attempt.request.id.as_ref()
            || chat.project_id != project.0
            || chat.temporary != project.1
            || (project.1
                && Some(chat.reference_memory) != pending.attempt.request.reference_memory)
            || chat.do_not_remember != pending.attempt.request.do_not_remember
            || chat.active_branch_id.trim().is_empty()
        {
            return Err(ApiError::Decode(
                "会话回执与新对话不一致，请先核对会话列表".into(),
            ));
        }
        if chat.active_leaf_node_id.is_some()
            || chat.archived
            || app.chats.iter().any(|known| {
                known.id == chat.id
                    && (known.active_leaf_node_id.is_some()
                        || known.archived
                        || known.active_branch_id != chat.active_branch_id
                        || known.project_id != chat.project_id)
            })
        {
            return Err(ApiError::Invalid(
                "原会话已发生变化。请先核对会话列表，再决定是否新建对话".into(),
            ));
        }
        // A timed-out create can already have appeared in the sidebar. Do
        // not replace drafts or write slots created by opening it manually.
        if current
            && (app.tree_write_pending(&chat.id)
                || app
                    .saved_drafts
                    .iter()
                    .any(|((id, _), saved)| id == &chat.id && drafts::has_content(saved)))
        {
            return Err(ApiError::Invalid(
                "原会话已有草稿，请打开该会话核对后再发送".into(),
            ));
        }
        Ok(response)
    });
    if project.1 && !current {
        if &scope(&root.app) != project {
            return UiHint::None;
        }
        if retire_replaced(root) {
            return UiHint::Instant;
        }
        queue_removal(root);
        if pending.selection == root.app.chat.generation {
            pending.submitted.composer.error = Some("临时消息尚未发送，请确认后重试".into());
            restore(root, entrance(project), pending.submitted);
        }
        return UiHint::Instant;
    }
    let response = match result {
        Ok(response) if current => response,
        Ok(response) if connected => {
            // A real chat now exists but the user moved away. Keep the
            // unsent message there without stealing selection or sending.
            let owner = (response.chat.id, response.chat.active_branch_id);
            pending.submitted.composer.error = Some("已切换页面，首条消息尚未发送".into());
            if displayed(root) == &owner || root.app.saved_drafts.contains_key(&owner) {
                stash(root, owner, pending.submitted);
            } else {
                root.app.saved_drafts.insert(owner, pending.submitted);
            }
            if &scope(&root.app) == project || root.app.nav.project_id.is_none() {
                super::navigation::refresh_chats(root);
            }
            root.app
                .toast(ToastKind::Info, "已切换页面，消息已暂存到刚创建的会话");
            return UiHint::Instant;
        }
        result => {
            let error = result.err();
            if !connected || error.as_ref().is_some_and(uncertain) {
                root.ui
                    .first_turn
                    .retries
                    .insert(project.clone(), pending.attempt);
            } else if project.1 {
                queue_removal(root);
            }
            pending.submitted.composer.error = Some(if connected && let Some(error) = error {
                if error.is_unauthorized() {
                    root.app.conn.phase = ConnPhase::Unauthorized;
                }
                format!("创建会话失败，草稿已保留。{}", error.user_message())
            } else {
                "连接已切换，未发送消息。请先核对会话列表".into()
            });
            restore(root, entrance(project), pending.submitted);
            return UiHint::Instant;
        }
    };
    // Preserve the active Rune editor including any ongoing IME preedit.
    let next = std::mem::take(&mut root.app.composer);
    let notes = std::mem::take(&mut root.ui.annotation_notes);
    let editor = std::mem::replace(&mut root.ui.composer, rune::TextEdit::new(""));
    if let Some(alternates) = root.ui.first_turn.alternates.remove(&entrance(project)) {
        let owner = (
            response.chat.id.clone(),
            response.chat.active_branch_id.clone(),
        );
        root.ui
            .first_turn
            .alternates
            .entry(owner)
            .or_default()
            .extend(alternates);
    }
    let hint = apply::chat_created(&mut root.app, Ok(response));
    super::sync_selection(root);
    drafts::post_first(root, pending.submitted, next, editor, notes);
    hint
}

/// Remove the UI callback's authority to post the first message, including
/// during shutdown. Only the original client is ever used for cleanup.
fn take_temporary(root: &mut Root) -> Option<Temporary> {
    if !root.app.nav.temporary {
        return None;
    }
    let project = scope(&root.app);
    root.ui.first_turn.pending.remove(&project);
    root.ui.first_turn.retries.remove(&project);
    root.ui
        .first_turn
        .temporary
        .take()
        .filter(|session| session.daemon.same_daemon(&root.app))
}

fn queue_removal(root: &mut Root) {
    let Some(session) = take_temporary(root) else {
        return;
    };
    let Some(handle) = &root.ui.handle else {
        return;
    };
    let queue = root
        .ui
        .first_turn
        .cleanup
        .get_or_insert_with(|| cleanup_queue(handle.clone()));
    if queue.send(Cleanup::Remove(session)).is_err() {
        root.app.toast(ToastKind::Warning, CLEANUP_WARNING);
    }
}

pub(super) fn flush(root: &mut Root, cleanup: &Arc<rune::QuitCleanup>) {
    queue_removal(root);
    root.ui.first_turn.drafts.flush(cleanup);
    // A conversation may just have been closed. The outstanding DELETE
    // still needs the quit barrier even when no session is selected.
    if let Some(queue) = &root.ui.first_turn.cleanup {
        let _ = queue.send(Cleanup::Finish(Arc::clone(cleanup)));
    }
}

pub(super) fn retire_replaced(root: &mut Root) -> bool {
    if !root.app.nav.temporary
        || !root
            .ui
            .first_turn
            .temporary
            .as_ref()
            .is_some_and(|session| !session.daemon.same_daemon(&root.app))
    {
        return false;
    }
    retire_temporary(root, None);
    root.app
        .toast(ToastKind::Info, "本机服务已更换，原临时聊天已结束。");
    true
}

pub(super) fn end_temporary(root: &mut Root) {
    queue_removal(root);
    retire_temporary(root, None);
}

/// Missing and replaced sessions must never issue a DELETE on the current
/// connection. Recovery already removed the selected ID before we get here.
pub(super) fn retire_temporary(root: &mut Root, missing: Option<&str>) {
    if !root.app.nav.temporary {
        return;
    }
    crate::ui::editor::end_temporary(root);
    root.ui.inline_files = Default::default();
    let project = scope(&root.app);
    drop(take_temporary(root));
    root.app.create_generation = root.app.create_generation.wrapping_add(1);
    if let Some(id) = missing
        .map(str::to_owned)
        .or_else(|| root.app.chat.chat_id.clone())
    {
        drafts::forget_chat(root, &id);
        root.app.forget_chat_writes(&id);
        root.app.chats.retain(|c| c.id != id);
    } else {
        let _ = drafts::take_current(root);
    }
    root.app.chat.select(None, None);
    let key = entrance(&project);
    root.app.saved_drafts.remove(&key);
    if let Some(others) = root.ui.first_turn.alternates.remove(&key) {
        for key in others {
            root.app.saved_drafts.remove(&key);
        }
    }
    root.app.nav.temporary = false;
    root.app.nav.temporary_reference_memory = false;
    super::sync_selection(root);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pending_temporary() -> (Root, Project, mpsc::Sender<Option<u64>>) {
        let mut root = Root::new();
        root.ui.composer = rune::TextEdit::new("普通草稿");
        crate::ui::shell::temporary_chat(&mut root);
        let client = Client::new("http://localhost".into(), "fixture".into());
        root.app.client = Some(client.clone());
        root.app.conn.phase = ConnPhase::Ready;
        root.app.conn.stream_epoch = Some("original".into());
        let (session, receipt) = Temporary::begin(&root, &client, "old".into());
        root.ui.first_turn.temporary = Some(session);
        let project = scope(&root.app);
        root.ui.first_turn.pending.insert(
            project.clone(),
            Creation {
                operation: 1,
                generation: root.app.create_generation,
                selection: root.app.chat.generation,
                daemon: DaemonIdentity::capture(&root.app),
                connection: drafts::ConnectionStamp::new(&root.app.conn),
                attempt: Attempt {
                    request: CreateChat {
                        id: Some("old".into()),
                        temporary: true,
                        do_not_remember: true,
                        reference_memory: Some(false),
                        ..Default::default()
                    },
                    key: "first".into(),
                    replay: Replay::new(&root.app.conn, 1),
                },
                submitted: SavedDraft {
                    content: "临时草稿".into(),
                    ..Default::default()
                },
                left_chat: false,
            },
        );
        (root, project, receipt)
    }

    #[test]
    fn temporary_memory_is_locked_after_acknowledging_an_uncertain_create_and_when_offline() {
        let (mut root, project, receipt) = pending_temporary();
        assert!(temporary_memory_locked(&root));
        receipt.send(None).unwrap();
        finish(
            &mut root,
            &project,
            1,
            Err(ApiError::Transport("断开".into())),
        );
        let confirmation = review(&root).unwrap();
        acknowledge(&mut root, &confirmation);
        assert!(review(&root).is_none() && temporary_memory_locked(&root));
        apply::connect(&mut root.app, Err(ApiError::Transport("断开".into())), 0);
        assert_eq!(root.app.conn.phase, ConnPhase::Offline);
        assert!(!retire_replaced(&mut root));
        assert!(review(&root).is_none() && temporary_memory_locked(&root));
        assert_eq!(root.ui.composer.text, "临时草稿");
        let session = take_temporary(&mut root).unwrap();
        assert_eq!(session.receipt.recv().unwrap(), None);
        assert!(!temporary_memory_locked(&root));
    }

    #[test]
    fn temporary_daemon_replacement_drops_private_draft_and_never_deletes_on_new_connection() {
        for epoch_only in [false, true] {
            let (mut root, _, receipt) = pending_temporary();
            if epoch_only {
                root.app.conn.stream_epoch = Some("replacement".into());
            } else {
                root.app.client = Some(Client::new("http://localhost".into(), "new".into()));
            }
            assert!(retire_replaced(&mut root));
            assert!(receipt.send(Some(1)).is_err());
            assert!(root.ui.first_turn.cleanup.is_none());
            assert!(!root.app.nav.temporary && root.ui.first_turn.pending.is_empty());
            assert_eq!(root.ui.composer.text, "普通草稿");
        }
    }

    #[test]
    fn temporary_close_before_create_disarms_the_callback_and_preserves_the_next_chat() {
        let (mut root, project, receipt) = pending_temporary();
        let old = take_temporary(&mut root).unwrap();
        retire_temporary(&mut root, None);
        assert_eq!(root.ui.composer.text, "普通草稿");
        crate::ui::shell::temporary_chat(&mut root);
        root.ui.composer = rune::TextEdit::new("新临时草稿");
        let next = scope(&root.app);
        assert_ne!(project, next);
        receipt.send(Some(42)).unwrap();
        assert_eq!(old.receipt.recv().unwrap(), Some(42));
        let late: ChatResponse = serde_json::from_value(serde_json::json!({
            "chat": { "id": "old", "temporary": true, "do_not_remember": true,
                "reference_memory": false, "active_branch_id": "main", "title": "",
                "title_locked": false, "pinned": false, "archived": false,
                "created_at_ms": 42, "updated_at_ms": 42, "last_message_at_ms": 42,
                "memory_snapshot_version": 0 }
        }))
        .unwrap();
        assert_eq!(finish(&mut root, &project, 1, Ok(late)), UiHint::None);
        assert_eq!(scope(&root.app), next);
        assert!(root.app.chat.chat_id.is_none() && root.ui.first_turn.posting.is_empty());
        assert_eq!(root.ui.composer.text, "新临时草稿");
        end_temporary(&mut root);
        assert_eq!(root.ui.composer.text, "普通草稿");
    }
}
