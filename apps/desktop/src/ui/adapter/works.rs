//! Work adapters validate both the selection and the specific request before
//! folding any result, including transport failures, into the desktop state.

use std::time::Duration;

use crate::api::{ApiError, Client};
use crate::app::state::now_ms;
use crate::app::work::writes::Change;
use crate::app::work::{Request, WorkTicket};
use crate::app::{AppState, Command, ConnPhase, UiHint, apply};
use crate::features::works;
use crate::ui::Root;

mod injection;

fn run<T, W, A>(root: &mut Root, client: Client, ticket: WorkTicket, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut AppState, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    super::root_job(root, client, work, move |root, result| {
        if root.app.conn.phase != ConnPhase::Ready {
            return UiHint::None;
        }
        ticket
            .apply(&mut root.app, result, &apply_fn)
            .unwrap_or(UiHint::None)
    });
}

pub(super) fn poll(root: &mut Root, tx: &mut rune::Tx) -> bool {
    let app = &root.app;
    if app.is_preview()
        || app.conn.phase != ConnPhase::Ready
        || app.conn.resync_pending.is_some()
        || app.client().is_none()
    {
        return false;
    }
    if !app.works.loading
        && let Some(deadline) = app.works.refresh.deadline()
    {
        let now = now_ms();
        if deadline > now {
            tx.wake_after(Duration::from_millis(deadline - now));
        } else {
            let command = app.load_works_command();
            super::dispatch(root, command);
            return true;
        }
    }
    if app.works.refresh.detail_due()
        && !app.works.detail_loading
        && !app.works.loading
        && let Some(work_id) = app.works.selected.clone().filter(|id| !app.work_busy(id))
    {
        super::dispatch(root, Command::LoadWork { work_id });
        return true;
    }
    if app.works.refresh.diff_due()
        && !app.works.diff_loading
        && !app.works.loading
        && app.works.conflict.is_none()
        && let Some(work_id) = app.selected_work().filter(|row| !app.work_busy(&row.id)).map(|row| row.id.clone())
    {
        super::dispatch(root, Command::LoadDiff { work_id });
        return true;
    }
    false
}

fn change(root: &mut Root, client: Client, id: String, change: Change) {
    let Some(sent) = root.app.begin_change(&id, &change) else {
        return;
    };
    let key = sent.key.clone();
    super::spawn_job(
        root,
        client,
        move |c| match change {
            Change::Cancel => works::cancel(c, &id, &key),
            Change::Resume(req) => works::resume(c, &id, &req, &key),
        },
        move |root, result| root.app.settle_change(&sent, result),
    );
}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    if root.app.is_preview()
        || root.app.conn.phase != ConnPhase::Ready
        || root.app.conn.resync_pending.is_some()
    {
        return;
    }
    match cmd {
        C::CancelWork { work_id } => return change(root, client, work_id, Change::Cancel),
        C::ResumeWork { work_id, req } => {
            return change(root, client, work_id, Change::Resume(req));
        }
        C::RollbackWork { work_id, req } => {
            let Some(sent) = root.app.begin_work_rollback(&work_id, &req) else {
                return;
            };
            let key = sent.key.clone();
            let submitted_paths = req.paths.clone();
            return super::spawn_job(
                root,
                client,
                move |c| works::rollback(c, &work_id, &req, &key),
                move |root, result| {
                    let ok = result.is_ok();
                    let hint = root.app.settle_rollback(&sent, result);
                    if ok {
                        if let Some(paths) = &submitted_paths {
                            for p in paths {
                                root.ui.selected_diff_files.remove(p);
                            }
                        } else {
                            root.ui.selected_diff_files.clear();
                        }
                    }
                    hint
                },
            );
        }
        C::LoadDiff { ref work_id } if root.app.work_busy(work_id) => return,
        C::ControlWorker { ref work_id, .. } | C::LoadDiff { ref work_id }
            if !root.app.selected_work().is_some_and(|row| row.id == *work_id) => return,
        _ => {}
    }
    let project_only = root.app.nav.work_scope_project_only;
    let project = if project_only && root.app.nav.project_id.is_none() {
        None
    } else {
        root.app.nav.project_id.as_deref()
    };
    let chat = if project_only {
        None
    } else {
        root.app.chat.chat_id.as_deref()
    };
    let scope_project = root.app.nav.project_id.as_deref();
    let scope_chat = root.app.chat.chat_id.as_deref();
    let view = &mut root.app.works;
    let ticket = match &cmd {
        C::LoadWorks { project_id, parent_chat_id } => {
            if view.loading || project_id.as_deref() != project || parent_chat_id.as_deref() != chat {
                return;
            }
            view.begin_scoped(Request::List, scope_project, scope_chat, project_only, None)
        }
        C::LoadWork { work_id } if !view.detail_loading => {
            view.begin_scoped(Request::Detail, scope_project, scope_chat, project_only, Some(work_id))
        }
        C::StartWork { req, .. } => {
            if req.project_id.as_deref() != project || req.parent_chat_id.as_deref() != chat {
                return;
            }
            view.begin_scoped(Request::Start, scope_project, scope_chat, project_only, None)
        }
        // Validate the draft before issuing a ticket. A second click must
        // never supersede the only callback allowed to settle the first.
        C::InjectWork { .. } => return injection::dispatch(root, client, cmd),
        C::ControlWorker { work_id, .. } => {
            view.begin_scoped(Request::Control, scope_project, scope_chat, project_only, Some(work_id))
        }
        C::LoadDiff { work_id } if !view.diff_loading => {
            view.begin_scoped(Request::Diff, scope_project, scope_chat, project_only, Some(work_id))
        }
        _ => return,
    };
    let Some(ticket) = ticket else { return };
    match cmd {
        C::LoadWorks { project_id, parent_chat_id } => {
            run(
                root,
                client,
                ticket,
                move |c| works::list(c, project_id.as_deref(), parent_chat_id.as_deref()),
                apply::works,
            )
        }
        C::LoadWork { work_id } => run(
            root,
            client,
            ticket,
            move |c| works::get(c, &work_id),
            apply::work_detail,
        ),
        C::StartWork { req, idem } => {
            let submitted_title = req.title.clone();
            let submitted_prompt = req.prompt.clone();
            super::root_job(
                root,
                client,
                move |c| {
                    let response = works::start(c, &req, &idem)?;
                    if response.work.parent_chat_id != req.parent_chat_id
                        || response.work.project_id != req.project_id
                        || response.work.id.is_empty()
                    {
                        return Err(ApiError::Invalid("新建 Work 的标识或所属范围不匹配".into()));
                    }
                    Ok(response)
                },
                move |root, result| {
                    if root.app.conn.phase != ConnPhase::Ready {
                        return UiHint::None;
                    }
                    let ok = result.is_ok();
                    let hint = ticket
                        .apply(&mut root.app, result, |app, result| match result {
                            Ok(response) => {
                                app.upsert_work(response.work);
                                UiHint::Instant
                            }
                            Err(error) => apply::work_updated(app, Err(error)),
                        })
                        .unwrap_or(UiHint::None);
                    if ok {
                        if root.ui.new_work_title.text.trim() == submitted_title
                            && root.ui.new_work_prompt.text.trim() == submitted_prompt
                        {
                            root.ui.new_work_title = rune::TextEdit::new("");
                            root.ui.new_work_prompt = rune::TextEdit::new("");
                            root.ui.new_work_open = false;
                        }
                    }
                    hint
                },
            );
        }
        C::ControlWorker {
            work_id,
            worker_id,
            action,
        } => {
            let steer_text = match &action {
                crate::api::dto::WorkerControlAction::Steer { guidance } => Some(guidance.clone()),
                _ => None,
            };
            let target_worker = worker_id.clone();
            super::root_job(
                root,
                client,
                move |c| {
                    let response = works::control_worker(c, &work_id, &worker_id, &action)?;
                    if response.worker_id != worker_id {
                        return Err(ApiError::Invalid("Worker 标识不匹配".into()));
                    }
                    Ok(response)
                },
                move |root, result| {
                    if root.app.conn.phase != ConnPhase::Ready {
                        return UiHint::None;
                    }
                    let ok = result.is_ok();
                    let hint = ticket
                        .apply(&mut root.app, result, apply::worker_controlled)
                        .unwrap_or(UiHint::None);
                    if ok
                        && let Some(guidance) = &steer_text
                        && root.ui.worker_steer_target.as_deref() == Some(target_worker.as_str())
                        && root.ui.worker_steer_draft.text.trim() == guidance.as_str()
                    {
                        root.ui.worker_steer_draft = rune::TextEdit::new("");
                        root.ui.worker_steer_target = None;
                    }
                    hint
                },
            );
        }
        C::LoadDiff { work_id } => run(
            root,
            client,
            ticket,
            move |c| works::diff(c, &work_id),
            apply::diff,
        ),
        _ => unreachable!("the Work command was matched before creating its ticket"),
    }
}
