//! Work steering keeps the submitted snapshot separate from the editable draft.

use std::collections::HashSet;
use std::sync::Arc;

use crate::api::dto::{WorkInjectResponse, WorkInjection};
use crate::api::{ApiError, Client};
use crate::app::replay::{Replay, uncertain};
use crate::app::state::PendingWrite;
use crate::app::work::injection::Attempt;
use crate::app::work::{Request, WorkTicket};
use crate::app::{Command, ConnPhase, UiHint, apply};
use crate::features::works;
use crate::ui::Root;

#[cfg(test)]
mod tests;

struct Pending {
    ticket: WorkTicket,
    submitted_at: u64,
    submitted_after: u64,
    operation: PendingWrite,
    work_id: String,
    attempt: Arc<Attempt>,
    previous: Option<Arc<Attempt>>,
    // Preserve whitespace edits even though the wire format is trimmed.
    untrimmed: Option<String>,
    history: (usize, usize),
    files: HashSet<u64>,
    notes: std::collections::HashMap<String, String>,
}

fn prepare(root: &mut Root, work_id: String, request: WorkInjection) -> Option<Pending> {
    if !crate::ui::workdesk::swarm::draft_deliverable(root) {
        return None;
    }
    let app = &mut root.app;
    let editor = &mut root.ui.inject_message;
    let draft = &app.works.injections.active;
    if !app.injection_ready()
        || app.works.selected.as_ref() != Some(&work_id)
        || !root.ui.editor.steering_ready(app)
        || !app.injection_versions_current()
        || editor.is_composing()
        || request.target_worker_id.as_deref() != draft.target()
        || root.ui.inject_notes.values().any(rune::TextEdit::is_composing)
        || openo1_protocol::annotated_text(editor.text.trim(), &draft.annotations) != request.message
        || (request.message.is_empty() && request.artifact_ids.is_empty())
        || !request
            .artifact_ids
            .iter()
            .eq(draft.files.iter().map(|f| &f.artifact_id))
    {
        return None;
    }
    let files = draft.files.iter().map(|f| f.selection_id).collect();
    let work = app.selected_work()?;
    let reuse = if let Some(prev) = app
        .works
        .injections
        .retry(work)
        .filter(|prev| prev.request == request)
    {
        let Some(reuse) = prev
            .replay
            .approved(&app.conn, app.works.selection_generation())
        else {
            app.works.injections.active.error = Some("请先核对上次纠偏结果，避免重复执行。".into());
            return None;
        };
        reuse.then(|| (prev.key.clone(), prev.replay.clone()))
    } else {
        None
    };
    let project = work.project_id.clone();
    let parent = work.parent_chat_id.clone();
    let ticket = app.works.begin_scoped(
        Request::Inject,
        app.nav.work_project().as_deref(),
        app.nav.work_parent(app.chat.chat_id.as_deref()),
        app.nav.work_scope_project_only,
        Some(&work_id),
    )?;
    let operation = PendingWrite {
        operation: app.next_operation(),
        stream: app.conn.stream_generation,
        resync: app.conn.resync_generation,
    };
    let (key, replay) = match reuse {
        Some((key, replay)) => (key, replay.retry(operation.operation)),
        None => (
            app.next_idempotency_key(),
            Replay::new(&app.conn, operation.operation),
        ),
    };
    let attempt = Arc::new(Attempt {
        project,
        parent,
        request,
        key,
        replay,
    });
    app.track_injection(&work_id, operation);
    let draft = &mut app.works.injections.active;
    draft.pending = Some(operation);
    // The original request and review survive a selection or connection change.
    // The next submission must revalidate both the review and the replay window.
    let previous = app
        .works
        .injections
        .retries
        .insert(work_id.clone(), Arc::clone(&attempt));
    draft.error = None;
    editor.break_history_group();
    let untrimmed = (editor.text != attempt.request.message).then(|| editor.text.clone());
    Some(Pending {
        submitted_at: crate::app::state::now_ms(),
        notes: draft.annotations.iter().map(|a| (a.id.clone(), a.note.clone())).collect(),
        ticket,
        submitted_after: app.conn.applied_seq,
        operation,
        work_id,
        attempt,
        previous,
        untrimmed,
        history: editor.history_len(),
        files,
    })
}

fn settle(root: &mut Root, sent: &Pending, result: Result<WorkInjectResponse, ApiError>) -> UiHint {
    let app = &mut root.app;
    // Always release this POST first. Its editor may already be parked,
    // deleted or holding another daemon's request for the same Work ID.
    let Some(daemon) = app.works.injections.finish(&sent.work_id, sent.operation) else {
        return UiHint::None;
    };
    let same_daemon = daemon.same_daemon(app);
    if same_daemon && result.as_ref().is_ok_and(|r| r.work_id == sent.work_id && r.accepted)
        && sent.ticket.current(app)
        && app.selected_work().is_some_and(|w| w.project_id == sent.attempt.project
            && w.parent_chat_id == sent.attempt.parent)
    {
        app.works.injections.record(&sent.work_id, sent.submitted_at, sent.operation.operation, &sent.attempt);
    }
    let owns_draft = app.works.injections.active.pending == Some(sent.operation);
    if !same_daemon
        || !owns_draft
        || !sent.ticket.current(app)
        || !sent.operation.current(&app.conn)
        || app.conn.phase != ConnPhase::Ready
        || !app.injection_target(app.works.selection_generation())
        || !app.selected_work().is_some_and(|work| {
            work.project_id == sent.attempt.project && work.parent_chat_id == sent.attempt.parent
        })
    {
        if owns_draft {
            app.works.injections.active.interrupt();
        }
        if same_daemon
            && app.nav.work_project().as_deref().is_none_or(|id| Some(id) == sent.attempt.project.as_deref())
            && app.work_chat_filter().is_none_or(|chat| Some(chat) == sent.attempt.parent.as_deref())
        {
            app.works.refresh.changed();
        }
        return UiHint::Instant;
    }
    let draft = &mut app.works.injections.active;
    draft.pending = None;
    let retries = &mut app.works.injections.retries;
    let result = match result {
        Ok(response) if response.work_id != sent.work_id => Err(ApiError::Decode(
            "纠偏回执的 Work 不匹配，请核对后再重试".into(),
        )),
        Ok(response) if !response.accepted => {
            retries.remove(&sent.work_id);
            let message = "守护进程未接受本次纠偏，已保留输入。";
            draft.error = Some(message.into());
            app.toast(crate::app::ToastKind::Error, message);
            return UiHint::Instant;
        }
        other => other,
    };
    match &result {
        Ok(_) => {
            retries.remove(&sent.work_id);
            draft.error = None;
            draft.annotations.retain(|a| {
                if sent.notes.get(&a.id) == Some(&a.note)
                    && !root.ui.inject_notes.get(&a.id).is_some_and(rune::TextEdit::is_composing)
                {
                    root.ui.inject_notes.remove(&a.id);
                    false
                } else {
                    true
                }
            });
            draft
                .files
                .retain(|f| !sent.files.contains(&f.selection_id));
            let editor = &mut root.ui.inject_message;
            let submitted = sent
                .untrimmed
                .as_deref()
                .unwrap_or(&sent.attempt.request.message);
            if !editor.is_composing()
                && editor.text == submitted
                && editor.history_len() == sent.history
            {
                editor.clear();
                if draft.files.is_empty() && draft.annotations.is_empty() {
                    draft.recipient = None;
                }
            }
        }
        Err(err) => {
            if matches!(err, ApiError::Invalid(_)) {
                retries.remove(&sent.work_id);
                if let Some(mut prev) = sent.previous.clone() {
                    Arc::make_mut(&mut prev)
                        .replay
                        .invalidate_review(sent.operation.operation);
                    retries.insert(sent.work_id.clone(), prev);
                }
            } else if !uncertain(err) {
                retries.remove(&sent.work_id);
            }
            draft.error = Some(err.user_message());
        }
    }
    // A late HTTP response acknowledges enqueue only. If the event stream
    // already shows the outcome, don't replace it with a stale toast.
    if result.is_err() || !app.works.progress.has_delivery_after(&sent.work_id, sent.submitted_after) {
        apply::work_injected(app, result);
    }
    UiHint::Instant
}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    let Command::InjectWork { work_id, req } = cmd else {
        return;
    };
    let Some(pending) = prepare(root, work_id, req) else {
        return;
    };
    let attempt = Arc::clone(&pending.attempt);
    let id = pending.work_id.clone();
    super::super::spawn_job(
        root,
        client,
        move |c| works::inject(c, &id, &attempt.request, &attempt.key),
        move |root, result| settle(root, &pending, result),
    );
}
