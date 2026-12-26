//! Pending questions belong to one daemon, independently of navigation.
//! SSE wakes a single GET. Only a broker snapshot can offer answer buttons.
use crate::api::dto::{QuestionAnswer, UserQuestion};
use crate::app::state::DaemonIdentity;
use crate::app::{AppState, Screen, ToastKind, UiHint};
use crate::features::questions;
use crate::ui::{Root, workdesk};
use rune::{TextEdit, Tx};
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Context {
    screen: Screen,
    chat: u64,
    work: u64,
    conversation: bool,
}

impl Context {
    fn of(root: &Root) -> Self {
        Self {
            screen: root.app.nav.screen,
            chat: root.app.chat.generation,
            work: root.app.works.selection_generation(),
            conversation: workdesk::in_conversation(root),
        }
    }

    fn rank(self, app: &AppState, q: &UserQuestion) -> u8 {
        match self.screen {
            Screen::Work
                if self.conversation && q.work_id.is_some() && q.work_id == app.works.selected =>
            {
                0
            }
            Screen::Chat if q.chat_id.is_some() && q.chat_id == app.chat.chat_id => {
                u8::from(q.work_id.is_some())
            }
            _ => 2,
        }
    }
}

pub(in crate::ui) struct Item {
    pub key: u64,
    pub question: UserQuestion,
    pub input: TextEdit,
    pub selected: Option<usize>,
    pub folded: Option<bool>,
    pub sending: Option<u64>,
}

impl Item {
    pub(in crate::ui) fn ready(&self) -> bool {
        self.sending.is_none()
            && !self.input.is_composing()
            && (self.selected.is_some() || !self.input.text.trim().is_empty())
    }
}

#[derive(Default)]
pub(in crate::ui) struct Queue {
    pub rows: Vec<Item>,
    pub error: Option<String>,
    pub index: usize,
    context: Option<Context>,
    daemon: Option<DaemonIdentity>,
    connection: Option<(u64, u64)>,
    retry_at: Option<Instant>,
    reading: Option<u64>,
    dirty: bool,
    confirmed: bool,
    failures: u32,
}

impl Queue {
    pub(in crate::ui) fn invalidate(&mut self) {
        self.dirty = true;
        self.confirmed = false;
    }

    pub(in crate::ui) fn current(&self) -> Option<&Item> {
        self.rows.get(self.index)
    }

    pub(in crate::ui) fn item_mut(&mut self, key: u64) -> Option<&mut Item> {
        self.rows
            .get_mut(self.index)
            .filter(|row| row.key == key && row.sending.is_none())
    }

    pub(in crate::ui) fn expanded(&self, root: &Root) -> bool {
        self.current().is_some_and(|row| {
            !row.folded
                .unwrap_or_else(|| Context::of(root).rank(&root.app, &row.question) > 1)
        })
    }

    pub(in crate::ui) fn fold(&mut self, key: u64, folded: bool) {
        if let Some(row) = self.rows.get_mut(self.index).filter(|row| row.key == key) {
            row.input.finish_composition();
            row.folded = Some(folded);
        }
    }

    pub(in crate::ui) fn show(&mut self, key: u64, next: usize) {
        if self.current().is_none_or(|row| row.key != key) || next >= self.rows.len() {
            return;
        }
        self.rows[self.index].input.finish_composition();
        self.index = next;
        self.rows[next].folded = Some(false);
    }

    fn sort(&mut self, app: &AppState, context: Context, previous: Option<u64>) {
        self.rows.sort_unstable_by(|a, b| {
            let (a, b) = (&a.question, &b.question);
            (context.rank(app, a), a.created_at_ms, &a.id).cmp(&(
                context.rank(app, b),
                b.created_at_ms,
                &b.id,
            ))
        });
        self.index = previous
            .and_then(|key| self.rows.iter().position(|r| r.key == key))
            .unwrap_or(0);
        self.context = Some(context);
    }

    fn install(&mut self, app: &mut AppState, context: Context, questions: Vec<UserQuestion>) {
        // Preserve a deliberate selection or an in-progress answer. When
        // untouched, a new question in the current conversation takes priority.
        let previous = self
            .current()
            .filter(|r| {
                r.folded == Some(false)
                    || r.selected.is_some()
                    || !r.input.text.is_empty()
                    || r.input.is_composing()
            })
            .map(|r| r.key);
        let mut old: HashMap<_, _> = self
            .rows
            .drain(..)
            .map(|row| (row.question.id.clone(), row))
            .collect();
        self.rows.extend(questions.into_iter().map(|question| {
            old.remove(&question.id)
                .filter(|r| r.question == question)
                .unwrap_or_else(|| Item {
                    key: app.next_operation(),
                    question,
                    input: TextEdit::default(),
                    selected: None,
                    folded: None,
                    sending: None,
                })
        }));
        self.sort(app, context, previous);
        self.confirmed = true;
        self.failures = 0;
        self.error = None;
        self.retry_at = None;
    }
}

pub(in crate::ui) fn ready(root: &Root) -> bool {
    let q = &root.ui.questions;
    workdesk::online(root)
        && root.app.health.as_ref().is_some_and(|h| h.user_questions)
        && q.confirmed
        && q.error.is_none()
        && q.connection
            == Some((
                root.app.conn.stream_generation,
                root.app.conn.resync_generation,
            ))
        && q.daemon.as_ref().is_some_and(|d| d.same_daemon(&root.app))
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let context = Context::of(root);
    let online = workdesk::online(root);
    let app = &mut root.app;
    let q = &mut root.ui.questions;
    let mut changed = false;
    if q.daemon.as_ref().is_some_and(|d| !d.same_daemon(app))
        || (online && !app.health.as_ref().is_some_and(|h| h.user_questions))
    {
        if q.daemon.is_some() {
            *q = Queue::default();
            changed = true;
        }
    }
    if !online || !app.health.as_ref().is_some_and(|h| h.user_questions) {
        q.connection = None;
        q.confirmed = false;
        return changed;
    }
    if q.context != Some(context) {
        for row in &mut q.rows {
            if row.folded == Some(false) {
                row.folded = None;
            }
        }
        q.sort(app, context, None);
        changed |= !q.rows.is_empty();
    }
    let connection = (app.conn.stream_generation, app.conn.resync_generation);
    if q.connection != Some(connection) {
        q.daemon = Some(DaemonIdentity::capture(app));
        q.connection = Some(connection);
        q.reading = None;
        q.confirmed = false;
        q.dirty = true;
    }
    if q.reading.is_some() {
        return changed;
    }
    if !q.dirty {
        let Some(due) = q.retry_at else {
            return changed;
        };
        let now = Instant::now();
        if due > now {
            tx.wake_after(due - now);
            return changed;
        }
    }
    let Some(client) = app.client().cloned() else {
        return changed;
    };
    let ticket = app.next_operation();
    q.reading = Some(ticket);
    q.dirty = false;
    super::root_job(root, client, questions::pending, move |root, result| {
        let context = Context::of(root);
        let q = &mut root.ui.questions;
        if q.reading != Some(ticket) {
            return UiHint::None;
        }
        q.reading = None;
        if q.dirty
            || q.connection != Some(connection)
            || !q.daemon.as_ref().is_some_and(|d| d.same_daemon(&root.app))
        {
            return UiHint::None;
        }
        match result {
            Ok(questions) => q.install(&mut root.app, context, questions),
            Err(err) => {
                q.error = Some(err.user_message());
                q.confirmed = false;
                let delay = Duration::from_secs(1 << q.failures.min(5));
                q.failures = q.failures.saturating_add(1);
                q.retry_at = Some(Instant::now() + delay);
            }
        }
        UiHint::Instant
    });
    if root.ui.questions.reading.is_none() {
        tx.request_poll();
    }
    true
}

pub(in crate::ui) fn submit(root: &mut Root, key: u64, dismiss: bool) {
    if !ready(root) || !root.ui.questions.expanded(root) {
        return;
    }
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let Some(row) = root.ui.questions.item_mut(key) else {
        return;
    };
    let answer = if dismiss {
        QuestionAnswer::Dismiss(true)
    } else if !row.ready() {
        return;
    } else if let Some(index) = row.selected {
        if index >= row.question.options.len() {
            return;
        }
        QuestionAnswer::OptionIndex(index)
    } else {
        QuestionAnswer::Text(row.input.text.trim().to_owned())
    };
    let id = row.question.id.clone();
    let operation = root.app.next_operation();
    let daemon = DaemonIdentity::capture(&root.app);
    row.sending = Some(operation);
    // A write owns this slot until its callback returns. Never automatically
    // retry: a disconnected request may already have resumed the agent.
    super::spawn_job(
        root,
        client,
        move |client| questions::answer(client, &id, &answer),
        move |root, result| {
            if !daemon.same_daemon(&root.app) {
                return UiHint::None;
            }
            let q = &mut root.ui.questions;
            q.invalidate();
            let Some(index) = q
                .rows
                .iter()
                .position(|r| r.key == key && r.sending == Some(operation))
            else {
                return UiHint::None;
            };
            match result {
                Ok(()) => {
                    q.rows.remove(index);
                    if index < q.index || q.index == q.rows.len() {
                        q.index = q.index.saturating_sub(1);
                    }
                }
                Err(error) => {
                    q.rows[index].sending = None;
                    q.confirmed = false;
                    let message = if matches!(error.status(), Some(404 | 409 | 410)) {
                        "问题已变更或结束，正在刷新。".to_owned()
                    } else {
                        format!("未能确认回答，正在刷新。{}", error.user_message())
                    };
                    root.app.toast(ToastKind::Warning, message);
                }
            }
            UiHint::Instant
        },
    );
}
