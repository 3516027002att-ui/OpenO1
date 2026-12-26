//! Chat activity and the branch-filtered unread Work inbox. The event stream
//! only invalidates the page. It never supplies a report's branch identity.
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use crate::api::ApiError;
use crate::api::dto::WorkNotificationKind;
use crate::app::state::InboxNote;
use crate::app::{Screen, UiHint};
use crate::features::chat;
use crate::ui::{Root, workdesk};

const RENEW: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(8);
const RETRY: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(crate) struct Typing {
    observed: Option<(u64, usize, usize, (usize, usize), Option<u64>)>,
    active_until: Option<Instant>,
    pending: Option<u64>,
    announced: Option<String>,
    due: Option<Instant>,
    daemon: u64,
}

fn editing(root: &Root) -> Option<&rune::TextEdit> {
    if root.app.nav.temporary
        || root.app.nav.screen != Screen::Chat
        || root.app.composer.sending.is_some()
    {
        return None;
    }
    let (chat, branch) = root.app.draft_owner.as_ref()?;
    if root.app.chat.chat_id.as_ref() != Some(chat)
        || root.app.chat.branch_id.as_ref() != Some(branch)
    {
        return None;
    }
    let active = |field: &&rune::TextEdit| {
        field.focused && (field.is_composing() || (!field.text.is_empty() && !field.is_pristine()))
    };
    [&root.ui.composer, &root.ui.edit_draft]
        .into_iter()
        .chain(root.ui.annotation_notes.values())
        .find(active)
}

/// At most one PUT in flight. The next poll observes current focus and
/// selection, so switching chats never lets a delayed true arrive after false.
fn poll_typing(root: &mut Root, tx: &mut rune::Tx) {
    if !root
        .app
        .health
        .as_ref()
        .is_some_and(|h| h.chat_typing_lease)
    {
        return;
    }
    let now = Instant::now();
    let observed = editing(root).map(|e| {
        (
            root.app.chat.generation,
            e.text.len(),
            e.focus,
            e.history_len(),
            // IME preedit and selection change before text or undo history.
            // Keep only a fingerprint of the unfinished composition.
            e.is_composing().then(|| {
                let mut hash = DefaultHasher::new();
                e.preedit().hash(&mut hash);
                hash.finish()
            }),
        )
    });
    let state = &mut root.ui.typing;
    if state.daemon != root.app.conn.daemon_generation {
        *state = Typing {
            daemon: root.app.conn.daemon_generation,
            ..Default::default()
        };
    }
    if observed != state.observed {
        state.observed = observed;
        state.active_until = observed.map(|_| now + IDLE);
    }
    let desired = state
        .active_until
        .filter(|deadline| *deadline > now)
        .and_then(|deadline| {
            tx.wake_after(deadline - now);
            root.app.chat.chat_id.as_ref()
        });
    if state.pending.is_some() {
        return;
    }
    let (target, typing) = match (state.announced.as_ref(), desired) {
        (None, None) => return,
        (Some(current), next) if Some(current) != next => (current.clone(), false),
        (_, Some(next)) => {
            if let Some(due) = state.due.filter(|deadline| *deadline > now) {
                tx.wake_after(due - now);
                return;
            }
            (next.clone(), true)
        }
        _ => return,
    };
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let operation = root.app.next_operation();
    root.ui.typing.pending = Some(operation);
    let chat_id = target.clone();
    super::spawn_job(
        root,
        client,
        move |client| chat::typing(client, &chat_id, typing),
        move |root, result| {
            let state = &mut root.ui.typing;
            if state.pending == Some(operation) {
                state.pending = None;
                // An uncertain true may have reached the server. Always try to
                // release it on blur. Failed releases expire with the lease.
                state.announced = typing.then(|| target.clone());
                state.due =
                    typing.then(|| Instant::now() + if result.is_ok() { RENEW } else { RETRY });
            }
            UiHint::None
        },
    );
}

#[derive(Clone, Copy)]
pub(crate) enum ReportPage {
    Latest,
    Older,
    Newer,
}

pub(super) fn poll(root: &mut Root, tx: &mut rune::Tx) -> bool {
    if !workdesk::online(root) {
        return false;
    }
    poll_typing(root, tx);
    if root.app.nav.temporary {
        return false;
    }
    let app = &mut root.app;
    let source = (
        app.conn.daemon_generation,
        app.conn.stream_generation,
        app.conn.resync_generation,
    );
    let writing = app
        .chat
        .chat_id
        .as_ref()
        .is_some_and(|id| app.tree_write_pending(id));
    let inbox = &mut app.chat.inbox;
    if inbox.source != Some(source) {
        *inbox = Default::default();
        inbox.source = Some(source);
        inbox.refresh = true;
    }
    if writing
        || !inbox.refresh
        || inbox.pending.is_some()
        || app.nav.screen != Screen::Chat
        || app.chat.chat_id.as_deref().is_none_or(str::is_empty)
        || app.chat.branch_id.as_deref().is_none_or(str::is_empty)
        || app.chat.stale
        || app.chat.loading
        || !app
            .health
            .as_ref()
            .is_some_and(|h| h.chat_branch_notifications)
    {
        return false;
    }
    read_reports(root, ReportPage::Latest);
    true
}

pub(crate) fn read_reports(root: &mut Root, direction: ReportPage) {
    if root.app.nav.temporary
        || !workdesk::online(root)
        || !root
            .app
            .health
            .as_ref()
            .is_some_and(|h| h.chat_branch_notifications)
    {
        return;
    }
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let Some(chat_id) = root.app.chat.chat_id.clone().filter(|id| !id.is_empty()) else {
        return;
    };
    let Some(branch) = root.app.chat.branch_id.clone().filter(|id| !id.is_empty()) else {
        return;
    };
    if root.app.chat.stale || root.app.chat.loading || root.app.tree_write_pending(&chat_id) {
        return;
    }
    let generation = root.app.chat.generation;
    let operation = root.app.next_operation();
    let inbox = &mut root.app.chat.inbox;
    if inbox.pending.is_some() {
        return;
    }
    let cursor = match direction {
        ReportPage::Latest => None,
        ReportPage::Older => {
            let Some(id) = inbox.next.clone() else { return };
            Some(id)
        }
        ReportPage::Newer => {
            let Some(cursor) = inbox.previous.last() else {
                return;
            };
            cursor.clone()
        }
    };
    inbox.pending = Some(operation);
    inbox.refresh = false;
    inbox.error = None;
    let before = cursor.clone();
    super::root_job(
        root,
        client,
        move |client| {
            let mut limit = 30;
            let page = loop {
                match chat::work_notifications(client, &chat_id, &branch, before.as_deref(), limit)
                {
                    Err(ApiError::ResponseTooLarge { .. }) if limit > 1 => limit /= 2,
                    result => break result?,
                }
            };
            let notes = page
                .notifications
                .into_iter()
                .map(|note| InboxNote {
                    id: note.id,
                    work_id: note.work_id,
                    status: match note.kind {
                        WorkNotificationKind::Completed => "已完成",
                        WorkNotificationKind::Milestone => "有新进展",
                        WorkNotificationKind::Blocked => "需要协助",
                        WorkNotificationKind::Failed => "未完成",
                        WorkNotificationKind::Cancelled => "已取消",
                    },
                    summary: note.summary,
                    at_ms: note.created_at_ms,
                })
                .collect::<Vec<_>>();
            Ok((notes, page.next_before_id))
        },
        move |root, result| {
            let chat = &mut root.app.chat;
            let inbox = &mut chat.inbox;
            if generation != chat.generation || inbox.pending != Some(operation) {
                return UiHint::None;
            }
            inbox.pending = None;
            if inbox.refresh {
                return UiHint::None;
            }
            match result {
                // A separate client may have delivered the remainder of the
                // inbox since our previous page. Return to the live head.
                Ok((notes, _)) if notes.is_empty() && cursor.is_some() => {
                    *inbox = Default::default();
                }
                Ok((notes, next)) => {
                    if inbox.notes.first().map(|n| &n.id) != notes.first().map(|n| &n.id) {
                        inbox.hidden = false;
                    }
                    match direction {
                        ReportPage::Latest => inbox.previous.clear(),
                        ReportPage::Older => inbox.previous.push(inbox.cursor.take()),
                        ReportPage::Newer => {
                            inbox.previous.pop();
                        }
                    }
                    inbox.cursor.clone_from(&cursor);
                    inbox.next = next;
                    inbox.notes = notes;
                }
                Err(error) => inbox.error = Some(error.user_message()),
            }
            UiHint::Instant
        },
    );
}
