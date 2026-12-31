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
use crate::ui::workdesk::start;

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

/// A continuation shares the list slot but never starts a refresh cycle.
pub(crate) fn more(root: &mut Root) {
    let app = &mut root.app;
    if app.is_preview() || app.conn.phase != ConnPhase::Ready || app.conn.resync_pending.is_some()
        || app.conn.epoch_changed() || app.works.loading
    {
        return;
    }
    let Some(client) = app.client().cloned() else { return };
    let Some(cursor) = app.works.next_after_id.clone() else { return };
    let project = app.nav.work_project().clone();
    let parent = app.work_chat_filter().map(str::to_owned);
    let Some(ticket) = app.works.begin_more(
        project.as_deref(), parent.as_deref(), app.nav.work_scope_project_only,
    ) else { return };
    run(root, client, ticket,
        move |client| works::list(client, project.as_deref(), parent.as_deref(), Some(&cursor)),
        apply::more_works,
    );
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
        && let Some(work_id) = app
            .selected_work()
            .filter(|row| !app.work_busy(&row.id))
            .map(|row| row.id.clone())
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

fn pin(root: &mut Root, client: Client, work_id: String, pinned: bool) {
    let Some(pending) = root.app.begin_work_pin(&work_id, pinned) else { return };
    let id = work_id.clone();
    super::spawn_job(root, client, move |c| works::pin(c, &work_id, pinned), move |root, result| {
        if !root.app.finish_work_control(&id, pending) {
            return UiHint::None;
        }
        match result {
            Ok(()) => root.app.works.pinned(&id, pinned),
            Err(error) => root.app.toast(crate::app::ToastKind::Error,
                format!("任务置顶状态保存失败，{}", error.user_message())),
        }
        UiHint::Instant
    });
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
        C::PinWork { work_id, pinned } => return pin(root, client, work_id, pinned),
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
            let selection = root.app.works.selection_generation();
            let generation = root.app.works.rollback_generation();
            let target = work_id.clone();
            return super::spawn_job(
                root,
                client,
                move |c| works::rollback(c, &work_id, &req, &key),
                move |root, result| {
                    let ok = result.is_ok()
                        && root.app.works.selection_generation() == selection
                        && root.app.works.rollback_generation() == generation
                        && root.app.works.selected.as_ref() == Some(&target);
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
            if !root
                .app
                .selected_work()
                .is_some_and(|row| row.id == *work_id) =>
        {
            return;
        }
        _ => {}
    }
    let project_only = root.app.nav.work_scope_project_only;
    let project = root.app.nav.work_project().clone();
    let scope_project = project.as_deref();
    let parent_chat = root.app.work_chat_filter().map(str::to_owned);
    let scope_chat = parent_chat.as_deref();
    if let C::StartWork { req, .. } = &cmd
        && (req.project_id.as_deref() != crate::ui::workdesk::target_project(root)
            || !crate::ui::workdesk::accepts_request(root, req)
            || crate::ui::shell::restoring_chat(root)
            || root.app.models.submission_blocker().is_some())
    {
        return;
    }
    if let C::ControlWorker { worker_id, work_id, action } = &cmd {
        let swarm = root.app.selected_work().is_some_and(|work| {
            work.execution_tier == crate::api::dto::OrchestrationProfileKind::Swarm
        });
        if root.ui.workspace.controlling.is_some() || root.app.work_busy(work_id)
            || (swarm && !crate::ui::workdesk::swarm::can_control(root, worker_id, action))
            || (!swarm && !root.app.works.workers.contains_key(worker_id))
        {
            return;
        }
    }
    let view = &mut root.app.works;
    let ticket = match &cmd {
        C::LoadWorks {
            project_id,
            parent_chat_id,
        } => {
            if view.loading
                || project_id.as_deref() != scope_project
                || parent_chat_id.as_deref() != scope_chat
            {
                return;
            }
            view.begin_scoped(Request::List, scope_project, scope_chat, project_only, None)
        }
        C::LoadWork { work_id } if !view.detail_loading => view.begin_scoped(
            Request::Detail,
            scope_project,
            scope_chat,
            project_only,
            Some(work_id),
        ),
        C::StartWork { req, .. } => {
            if root.ui.workspace.starting.is_some()
                || req.prompt.trim().is_empty()
                || req.parent_chat_id.as_deref() != scope_chat
            {
                return;
            }
            view.begin_scoped(
                Request::Start,
                scope_project,
                scope_chat,
                project_only,
                None,
            )
        }
        // Validate the draft before issuing a ticket. A second click must
        // never supersede the only callback allowed to settle the first.
        C::InjectWork { .. } => return injection::dispatch(root, client, cmd),
        C::ControlWorker {
            work_id, ..
        } => {
            view.begin_scoped(
                Request::Control,
                scope_project,
                scope_chat,
                project_only,
                Some(work_id),
            )
        }
        C::LoadDiff { work_id } if !view.diff_loading => view.begin_scoped(
            Request::Diff,
            scope_project,
            scope_chat,
            project_only,
            Some(work_id),
        ),
        _ => return,
    };
    let Some(ticket) = ticket else { return };
    match cmd {
        C::LoadWorks {
            project_id,
            parent_chat_id,
        } => run(
            root,
            client,
            ticket,
            move |c| works::list(c, project_id.as_deref(), parent_chat_id.as_deref(), None),
            apply::work_page,
        ),
        C::LoadWork { work_id } => run(
            root,
            client,
            ticket,
            move |c| works::get(c, &work_id),
            apply::work_detail,
        ),
        C::StartWork { req } => {
            // A write must release its own slot even if the stream changed.
            // Do not accept an old snapshot or silently re-send after reconnect.
            let operation = root.app.next_operation();
            let daemon = crate::app::state::DaemonIdentity::capture(&root.app);
            let Some(attempt) = start::begin(root, req, operation) else { return };
            root.app.works.pending_start = Some(
                crate::app::work::transcript::PendingStart::new(&attempt.request),
            );
            // TextEdit detaches its history on a real edit. Comparing weak
            // history identities also catches whitespace changes and undo.
            let title_history = root.ui.new_work_title.weak_history();
            let prompt_history = root.ui.new_work_prompt.weak_history();
            let submitted_files: Vec<_> = crate::ui::editor::work_files(root).iter()
                .map(|file| file.draft_id).collect();
            let submitted = std::sync::Arc::clone(&attempt.request);
            let idem = attempt.key.clone();
            let navigation_id = root.ui.shell.navigation_id;
            let stream = root.app.conn.stream_generation;
            let resync = root.app.conn.resync_generation;
            let parent_generation = submitted.parent_chat_id.as_ref().map(|_| root.app.chat.generation);
            let request = std::sync::Arc::clone(&submitted);
            super::spawn_job(
                root,
                client,
                move |c| {
                    let response = works::start(c, &request, &idem)?;
                    if response.work.parent_chat_id != request.parent_chat_id
                        || response.work.parent_node_id != request.parent_node_id
                        || response.work.project_id != request.project_id
                        || response.work.id.trim().is_empty()
                    {
                        return Err(ApiError::Decode(
                            "任务归属与请求不符，请先核对任务列表".into(),
                        ));
                    }
                    if response.work.prompt != request.prompt
                        || (!request.title.is_empty() && response.work.title != request.title)
                        || response.work.callback_policy != request.callback_policy
                        || response.work.budget_mode != request.budget_mode
                    {
                        return Err(ApiError::Decode(
                            "任务内容或运行设置与请求不符，请先核对任务列表".into(),
                        ));
                    }
                    if response.work.execution_tier != request.execution_tier.unwrap_or_default() {
                        return Err(ApiError::Decode(
                            "任务档位与所选档位不符，请先核对任务列表".into(),
                        ));
                    }
                    if request.permission_tier.is_some()
                        && (response.work.permission_tier != request.permission_tier
                            || response.work.max_permission_tier < request.permission_tier
                            || (matches!(crate::ui::slash::parse(&request.prompt),
                                Some((openo1_protocol::WorkIntent::Plan, _)))
                                && response.work.max_permission_tier != request.permission_tier)
                            || response.work.permission_revision.is_none())
                    {
                        return Err(ApiError::Decode(
                            "无法确认新任务的权限，请先核对任务列表。".into(),
                        ));
                    }
                    if response.work.model_override != request.model_override
                        || response.work.reasoning_effort != request.reasoning_effort
                    {
                        return Err(ApiError::Decode(
                            "返回的模型或思考强度与选择不符，请先核对任务列表".into(),
                        ));
                    }
                    Ok(response)
                },
                move |root, result| {
                    if root.ui.workspace.starting != Some(operation) {
                        return UiHint::None;
                    }
                    let pending = root.app.works.pending_start.take();
                    let same_daemon = daemon.same_daemon(&root.app);
                    start::settle(root, operation, &attempt, same_daemon, &result);
                    if !same_daemon
                        || root.app.conn.stream_generation != stream
                        || root.app.conn.resync_generation != resync
                        || root.app.conn.phase != ConnPhase::Ready
                        || !ticket.current(&root.app)
                        || parent_generation.is_some_and(|g| g != root.app.chat.generation)
                        || crate::ui::workdesk::target_project(root)
                            != submitted.project_id.as_deref()
                    {
                        if same_daemon && result.is_ok() {
                            root.app.toast(crate::app::ToastKind::Info, "后台任务已启动，已保留当前草稿");
                        }
                        root.app.works.refresh.changed();
                        return UiHint::Instant;
                    }
                    let created = result
                        .as_ref()
                        .ok()
                        .map(|response| response.work.id.clone());
                    let missing_provider =
                        result.as_ref().is_err_and(ApiError::is_missing_provider);
                    let Some(hint) =
                        ticket.apply(&mut root.app, result, |app, result| match result {
                            Ok(response) => {
                                app.upsert_work(response.work);
                                UiHint::Instant
                            }
                            Err(error) => apply::work_updated(app, Err(error)),
                        })
                    else {
                        return UiHint::None;
                    };
                    if missing_provider && !root.app.models.loading {
                        super::dispatch(root, C::LoadProviders);
                    }
                    if let Some(id) = created {
                        if root.ui.new_work_title.matches_history(&title_history)
                            && root.ui.new_work_prompt.matches_history(&prompt_history)
                            && crate::ui::editor::work_files(root).iter()
                                .map(|file| file.draft_id).eq(submitted_files.iter().copied())
                            && crate::ui::workdesk::accepts_request(root, &submitted)
                        {
                            root.ui.new_work_title = rune::TextEdit::new("");
                            root.ui.new_work_prompt = rune::TextEdit::new("");
                            root.ui.launch_notes.clear();
                            root.ui.launch_quotes.clear();
                            let owner = crate::ui::editor::work_owner(root);
                            root.app.work_attachments.remove(&owner);
                            root.ui.workspace.reset_choices();
                            crate::ui::shell::work_started(root, &id, navigation_id);
                            if root.app.works.selected.as_ref() == Some(&id)
                                && let Some(work) = root.app.selected_work()
                                && let Some(mut live) = pending.and_then(|p| p.confirmed(work))
                            {
                                live.reconcile(work);
                                root.app.works.transcript = live;
                            }
                        } else {
                            root.app.toast(crate::app::ToastKind::Info, "后台任务已启动，已保留当前草稿");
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
            let operation = root.app.next_operation();
            let stream = root.app.conn.stream_generation;
            let resync = root.app.conn.resync_generation;
            root.ui.workspace.controlling = Some(operation);
            let steer_text = match &action {
                crate::api::dto::WorkerControlAction::Steer { guidance } => Some(guidance.clone()),
                _ => None,
            };
            let target = worker_id.clone();
            super::spawn_job(
                root,
                client,
                move |c| {
                    let response = works::control_worker(c, &work_id, &worker_id, &action)?;
                    if response.work_id != work_id || response.worker_id != worker_id {
                        return Err(ApiError::Invalid("执行者或所属任务不匹配".into()));
                    }
                    if !response.applied {
                        return Err(ApiError::Invalid("指令未生效，请核对执行者状态。".into()));
                    }
                    Ok(response)
                },
                move |root, result| {
                    if root.ui.workspace.controlling != Some(operation) {
                        return UiHint::None;
                    }
                    root.ui.workspace.controlling = None;
                    if root.app.conn.stream_generation != stream
                        || root.app.conn.resync_generation != resync
                        || root.app.conn.phase != ConnPhase::Ready
                    {
                        return UiHint::Instant;
                    }
                    let accepted = result.as_ref().is_ok_and(|r| r.applied);
                    let Some(hint) = ticket.apply(&mut root.app, result, apply::worker_controlled)
                    else {
                        return UiHint::Instant;
                    };
                    if accepted
                        && let Some(guidance) = &steer_text
                        && root.ui.worker_steer_target.as_ref() == Some(&target)
                        && !root.ui.worker_steer_draft.is_composing()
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
