//! Effect execution: commands become blocking jobs on Rune worker threads,
//! and their results come back to the UI thread as plain state mutations.
//!
//! This is the only module that knows both Rune scheduling and the HTTP
//! transport. It never blocks the UI thread: every request runs inside
//! `rune::task::spawn`, and every result is applied through
//! `AppHandle::update`.

pub mod display;
#[cfg(test)]
mod callback_tests;
mod previews;
pub(crate) use previews::local_image;
mod drafts;
pub(in crate::ui) use drafts::{attach_injection_files, persist_attachment, persist_composer_draft_immediate};
mod first_turn;
pub(crate) use first_turn::{first_turn_has_file, temporary_blocker, temporary_memory_locked};

pub(super) fn end_temporary(root: &mut Root) {
    first_turn::end_temporary(root);
}

pub use first_turn::{FirstTurn, first_turn_pending, has_alternate_draft, new_chat, switch_draft};
pub use drafts::{
    acknowledge_send, attach_files, begin_edit, begin_fork, cancel_fork, capture_region_screen,
    capture_virtual_screen, download_artifact, fetch_imported_reasoning, send_composer, send_review,
};
mod reports;
pub(crate) use reports::{Typing, ReportPage, read_reports};
mod mutations;
pub use mutations::{acknowledge_edit, edit_review};
mod panels;
mod works;
pub(crate) use works::more as more_works;
mod control;
pub(super) mod questions;
mod navigation;
pub(crate) use navigation::more_chats;
pub use navigation::{select_project, select_project_all, select_project_unassigned};

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{TryRecvError, sync_channel};
use std::sync::Arc;
use std::time::Duration;

use rune::Tx;

use crate::api::event_io::StreamStop;
use crate::api::error::ConnectionIssue;
use crate::api::sse::{self, SseItem};
use crate::api::{ApiError, Client, EventStream};
use crate::app::state::{ToastKind, now_ms};
use crate::app::{Command, ConnPhase, UiHint, apply, events};
use crate::app::window::{PAGE_SIZE, WindowRequest, validate_page};
use crate::app::recovery::{Recovery, Status};
use crate::features;
use crate::ui::Root;
use crate::ui::state::StreamHandle;

/// Bounded event queue: a full queue makes the reader block on send, which is
/// the backpressure valve on the socket (nothing is silently dropped).
const STREAM_QUEUE: usize = 4096;
/// Per-frame merge budget; the rest stays queued for the next frame.
const MAX_EVENTS_PER_FRAME: usize = 256;
// Permit one replacement while a retired reader releases its socket and queue.
const MAX_STREAM_READERS: usize = 2;

fn hint_tx(tx: &mut Tx, hint: UiHint) {
    match hint {
        UiHint::Instant => tx.instant(),
        UiHint::Animated => tx.animated(),
        UiHint::None => {}
    }
}

// A worker that unwinds after dispatch may already have written to the
// daemon. Settle its lock once, with an unknown outcome and no panic payload.
fn worker_result<T>(work: impl FnOnce() -> Result<T, ApiError>) -> Result<T, ApiError> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
        .unwrap_or_else(|_| Err(ApiError::Transport("后台请求异常中断，请核对操作结果".into())))
}

/// Deliver a task-start failure through the same callback as an HTTP
/// failure. The callback remains available until the worker is accepted.
pub(super) fn spawn_job<T, W, A>(root: &mut Root, client: Client, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut Root, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    let apply_fn = Arc::new(apply_fn);
    let callback = Arc::clone(&apply_fn);
    let spawned = root.ui.handle.clone().is_some_and(|handle| {
        rune::task::spawn("openo1-job", move || {
            let result = worker_result(|| work(&client));
            handle.update(move |root, tx| {
                let hint = callback(root, result);
                hint_tx(tx, hint);
                tx.request_poll();
            });
        }).is_ok()
    });
    if !spawned {
        apply_fn(root, Err(ApiError::Invalid("无法启动后台请求".into())));
    }
}

pub(super) fn root_job<T, W, A>(root: &mut Root, client: Client, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut Root, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    let stream = root.app.conn.stream_generation;
    let resync = root.app.conn.resync_generation;
    spawn_job(root, client, work, move |root, result| {
        if root.app.conn.stream_generation != stream || root.app.conn.resync_generation != resync {
            return UiHint::None;
        }
        apply_fn(root, result)
    });
}

fn job<T, W, A>(root: &mut Root, client: Client, work: W, apply_fn: A)
where
    T: Send + 'static,
    W: FnOnce(&Client) -> Result<T, ApiError> + Send + 'static,
    A: Fn(&mut crate::app::AppState, Result<T, ApiError>) -> UiHint + Send + Sync + 'static,
{
    root_job(root, client, work, move |root, res| apply_fn(&mut root.app, res));
}

// ---------------------------------------------------------------------------
// Dispatch
// ---------------------------------------------------------------------------

pub fn dispatch(root: &mut Root, cmd: Command) {
    // Dev scenes render fixed preview data and must never reach the daemon.
    if root.app.is_preview() {
        return;
    }
    match cmd {
        Command::Connect => {
            if root.app.conn.resync_pending.is_some() {
                // The retry control retries snapshots, not the transport
                // bootstrap, while the recovery barrier is active.
                root.app.conn.resync_retry_at_ms = 0;
            } else {
                connect(root);
            }
        }
        Command::CaptureScreen => drafts::capture_screen(root),
        Command::LoadArtifactImage { artifact_id } => previews::retry(root, artifact_id),
        other => {
            let Some(client) = root.app.client().cloned() else { return };
            dispatch_with_client(root, client, other);
        }
    }
}

fn connect(root: &mut Root) {
    if root.app.conn.connect_in_flight {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else { return };
    if root.ui.stream.is_some() {
        stop_stream(root);
        mark_stream_interruption(root);
    }
    let lease_generation = root.app.lease_generation;
    root.app.conn.connect_in_flight = true;
    root.app.conn.phase = ConnPhase::Connecting;
    root.app.conn.reconnect_at_ms = 0;
    let result = rune::task::spawn("openo1-connect", move || {
        let res = worker_result(features::system::connect);
        handle.update(move |root, tx| {
            root.app.conn.connect_in_flight = false;
            let hint = apply::connect(&mut root.app, res, lease_generation);
            hint_tx(tx, hint);
            if root.app.conn.phase == ConnPhase::Ready {
                root.app.conn.phase = ConnPhase::Connecting;
                first_turn::retire_replaced(root);
                root.app.conn.bootstrap_pending = true;
                root.app.conn.recovered_work_selection = None;
                start_stream(root);
            } else if root.app.conn.phase == ConnPhase::Offline {
                schedule_reconnect(root);
            }
            tx.request_poll();
        });
    });
    if result.is_err() {
        root.app.conn.connect_in_flight = false;
        root.app.conn.phase = ConnPhase::Offline;
        root.app.conn.last_error = Some(ConnectionIssue::Interrupted);
        schedule_reconnect(root);
    }
}

/// Only after the daemon has installed the subscription. A GET made
/// before an unfiltered, cursorless open could miss intervening changes.
fn bootstrap(root: &mut Root) {
    root.app.conn.bootstrap_pending = false;
    let recovered = root.app.conn.recovered_work_selection.take();
    dispatch(
        root,
        Command::LoadProjects {
            include_archived: root.app.nav.include_archived,
        },
    );
    dispatch(
        root,
        Command::LoadChats {
            project_id: root.app.nav.project_id.clone(),
            include_archived: root.app.nav.include_archived,
        },
    );
    if recovered != Some(root.app.works.selection_generation()) {
        let command = root.app.load_works_command();
        dispatch(root, command);
        if let Some(work_id) = root.app.works.selected.clone() {
            dispatch(root, Command::LoadWork { work_id: work_id.clone() });
            dispatch(root, Command::LoadDiff { work_id });
        }
    }
    if recovered.is_none() {
        dispatch(root, Command::LoadApprovals);
        dispatch(root, Command::LoadLease);
    }
    dispatch(root, Command::LoadProviders);
    dispatch(root, Command::LoadBindings);
    if root.app.nav.screen == crate::app::Screen::Settings {
        match root.app.nav.settings_tab {
            crate::app::state::SettingsTab::Memory => {
                dispatch(root, Command::LoadMemories { layer: None, status: None });
            }
            crate::app::state::SettingsTab::General => {
                crate::ui::settings_view::refresh_max_agents(root);
                crate::ui::settings_view::refresh_storage_policy(root);
            }
            crate::app::state::SettingsTab::Models | crate::app::state::SettingsTab::Shortcuts => {}
        }
    } else if root.app.nav.screen == crate::app::Screen::Library
        && root.app.health.as_ref().is_none_or(|h| h.artifact_library)
    {
        dispatch(root, Command::LoadLibrary { reset: true });
    }
    if root.app.nav.screen != crate::app::Screen::Settings
        || root.app.nav.settings_tab != crate::app::state::SettingsTab::General
    {
        crate::ui::settings_view::sync_pending_max_agents(root);
        crate::ui::settings_view::sync_pending_storage_policy(root);
    }
    if root.app.health.as_ref().is_some_and(|h| h.library_v2) && !root.app.is_preview() {
        drafts::load_drafts(root);
    }
}

fn dispatch_with_client(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    match cmd {
        // ---- system -------------------------------------------------------------
        C::Connect | C::CaptureScreen | C::LoadArtifactImage { .. } => {}
        C::LoadLibrary { reset } => {
            let lib = &mut root.app.library;
            if !reset && (lib.loading || lib.loading_more) {
                return;
            }
            let (before_ts_ms, before_id) = if reset {
                (None, None)
            } else {
                match (lib.next_before_ts_ms, lib.next_before_id.clone()) {
                    (Some(ts), Some(id)) if !id.is_empty() => (Some(ts), Some(id)),
                    _ => return,
                }
            };
            lib.generation = lib.generation.wrapping_add(1);
            let generation = lib.generation;
            lib.loading = reset;
            lib.loading_more = !reset;
            lib.error = None;
            if reset {
                lib.next_before_ts_ms = None;
                lib.next_before_id = None;
            }
            let params = features::artifacts::LibraryQuery {
                q: lib.query.clone(),
                category: lib.category,
                only_archived: lib.only_archived,
                limit: 50,
                before_ts_ms,
                before_id,
            };
            let use_v2 = root.app.health.as_ref().is_some_and(|h| h.library_v2);
            if use_v2 {
                job(
                    root,
                    client,
                    move |c| {
                        let page = features::artifacts::list_entries(c, &params)?;
                        let usage = if reset {
                            features::artifacts::storage_usage(c).ok()
                        } else {
                            None
                        };
                        Ok((page, usage))
                    },
                    move |app, res| {
                        if app.library.generation != generation {
                            return UiHint::None;
                        }
                        app.library.loading = false;
                        app.library.loading_more = false;
                        match res {
                            Ok((page, usage)) => {
                                app.library.error = None;
                                if reset {
                                    app.library.usage = usage;
                                    if let Some((id, _)) = &app.library.action {
                                        let old = app.library.entries.iter().find(|e| &e.id == id);
                                        let next = page.items.iter().find(|e| &e.id == id);
                                        if next.is_none() || next != old {
                                            app.library.action = None;
                                        }
                                    }
                                    app.library.entries = page.items;
                                } else {
                                    for item in page.items {
                                        if !app.library.entries.iter().any(|e| e.id == item.id) {
                                            app.library.entries.push(item);
                                        }
                                    }
                                }
                                app.library.next_before_ts_ms = page.next_before_ts_ms;
                                app.library.next_before_id = page.next_before_id;
                                UiHint::Instant
                            }
                            Err(err) => {
                                app.library.error = Some(err.user_message());
                                UiHint::Instant
                            }
                        }
                    },
                );
            } else {
                job(
                    root,
                    client,
                    move |c| features::artifacts::list(c, &params),
                    move |app, res| apply::library_loaded(app, generation, reset, res),
                );
            }
        }
        C::UpdateArtifact { artifact_id, req } => {
            if !root.app.library.updating.insert(artifact_id.clone()) {
                return;
            }
            let id = artifact_id.clone();
            let daemon = root.app.conn.daemon_generation;
            job(
                root,
                client,
                move |c| features::artifacts::update(c, &id, &req),
                move |app, res| {
                    if app.conn.daemon_generation != daemon {
                        return UiHint::None;
                    }
                    apply::artifact_updated(app, &artifact_id, res)
                },
            );
        }
        C::RefreshHealth | C::RefreshCapabilities | C::LoadLease | C::ResetEmergencyStop
        | C::ResolveApproval { .. } | C::LoadApprovals => control::dispatch(root, client, cmd),

        // ---- projects & chats ---------------------------------------------------
        C::LoadProjects { .. } | C::CreateProject { .. } | C::UpdateProject { .. }
        | C::DeleteProject { .. } | C::LoadChats { .. }
        | C::UpdateChat { .. } | C::ForkChat { .. } | C::DeleteChat { .. } => {
            navigation::dispatch(root, client, cmd)
        }
        C::LoadNodeWindow(request) => load_window(root, client, request),
        C::LoadOutline { chat_id, branch_id } => {
            let guard = ChatRead::new(root);
            root_job(root,
                client,
                move |c| features::chat::outline(c, &chat_id, branch_id.as_deref()),
                move |root, res| {
                    if !guard.matches(&root.app) { return UiHint::None; }
                    if first_turn::retire_missing(root, res.as_ref().err()) { return UiHint::Instant; }
                    apply::outline(&mut root.app, res)
                },
            )
        }
        C::LoadTree { chat_id, include_reverted } => {
            let guard = ChatRead::new(root);
            let turn = root.app.chat.turn_generation;
            root_job(root,
                client,
                move |c| features::chat::tree(c, &chat_id, include_reverted)
                    .map(crate::app::branches::IndexedTree::from),
                move |root, res| {
                    if !guard.matches(&root.app) { return UiHint::None; }
                    if first_turn::retire_missing(root, res.as_ref().err()) { return UiHint::Instant; }
                    let app = &mut root.app;
                    if let Ok(tree) = &res {
                        if app.chat.chat_id.as_ref() != Some(&tree.chat_id) { return UiHint::None; }
                        if app.chat.branch_id.as_ref().is_some_and(|b| b != &tree.active_branch_id) {
                            app.chat.switch_branch(tree.active_branch_id.clone());
                            return UiHint::Instant;
                        }
                        if turn == app.chat.turn_generation &&
                            (app.chat.live.as_ref().is_some_and(|live| live.active && live.reasoning.incomplete)
                             || (app.chat.live.is_none() && tree.streaming_turn_id.is_some())) {
                            app.chat.reconcile_stream(tree.streaming_turn_id.as_deref());
                        }
                    }
                    apply::tree(app, res)
                },
            )
        }

        // ---- chat turn & tree mutations -----------------------------------------
        C::Interrupt { .. } | C::EditNode { .. } | C::RevertNode { .. }
        | C::UndoRevert { .. } | C::ActivateBranch { .. } | C::CompactChat { .. }
        | C::AddReaction { .. } | C::RemoveReaction { .. } => {
            mutations::dispatch(root, client, cmd)
        }

        // ---- works --------------------------------------------------------------
        C::LoadWorks { .. } | C::LoadWork { .. } | C::StartWork { .. }
        | C::CancelWork { .. } | C::PinWork { .. } | C::ResumeWork { .. } | C::InjectWork { .. }
        | C::ControlWorker { .. } | C::LoadDiff { .. } | C::RollbackWork { .. } => {
            works::dispatch(root, client, cmd)
        }

        C::LoadProviders | C::UpsertProvider { .. } | C::DeleteProvider { .. }
        | C::UpsertModelProfile { .. } | C::DeleteModelProfile { .. }
        | C::LoadSettings | C::SetSearchPublicFallback { .. }
        | C::TestProvider { .. } | C::LoadBindings | C::PutBindings { .. } | C::DeleteBinding { .. }
        | C::LoadMemories { .. } | C::CreateMemory { .. } | C::UpdateMemory { .. }
        | C::DeleteMemory { .. } | C::RestoreMemory { .. } | C::Recall { .. } | C::LoadMesh
        | C::LoadThreads | C::LoadThreadEntries { .. } | C::PatchThread { .. }
        | C::LoadDreamConfig | C::PutDreamConfig { .. } | C::TriggerDream { .. }
        | C::CancelDream | C::LoadDreamRuns
        | C::LoadProjectMemories { .. } | C::CreateProjectMemory { .. }
        | C::UpdateProjectMemory { .. } | C::DeleteProjectMemory { .. } => {
            panels::dispatch(root, client, cmd)
        }
    }
}

// ---------------------------------------------------------------------------
// Event stream
// ---------------------------------------------------------------------------

pub fn start_stream(root: &mut Root) {
    stop_stream(root);
    if root.app.conn.resync_pending.is_some() {
        return;
    }
    let Some(client) = root.app.client().cloned() else {
        return;
    };
    let Some(handle) = root.ui.handle.clone() else { return };
    root.ui.stream_readers.retain(|weak| weak.strong_count() > 0);
    if root.ui.stream_readers.len() >= MAX_STREAM_READERS {
        root.app.conn.phase = ConnPhase::Offline;
        root.app.conn.last_error = Some(ConnectionIssue::Interrupted);
        schedule_reconnect(root);
        return;
    }
    let cursor = root.app.conn.has_applied_cursor.then_some(root.app.conn.applied_seq);
    let epoch = root.app.conn.applied_epoch.clone();
    root.app.conn.stream_epoch = None;
    let (tx, rx) = sync_channel::<SseItem>(STREAM_QUEUE);
    let stop = Arc::new(StreamStop::default());
    root.ui.stream_readers.push(Arc::downgrade(&stop));
    let reader_stop = stop.clone();
    let wake_pending = Arc::new(AtomicBool::new(false));
    root.app.conn.stream_generation = root.app.conn.stream_generation.wrapping_add(1);
    let generation = root.app.conn.stream_generation;
    root.ui.stream = Some(StreamHandle {
        rx,
        stop,
        wake_pending: wake_pending.clone(),
        generation,
    });

    let spawned = rune::task::spawn("openo1-sse", move || {
        let wake = move || {
            if !wake_pending.swap(true, Ordering::AcqRel) {
                handle.wake();
            }
        };
        match client.open_events(cursor, epoch.as_deref(), &reader_stop) {
            Ok(stream) => sse::read_stream(stream.reader, tx, reader_stop, cursor, stream.epoch, wake),
            Err(e) => {
                if !reader_stop.is_cancelled()
                    && tx.send(SseItem::Disconnected(EventStream::connection_error(&e))).is_ok()
                    && !reader_stop.is_cancelled()
                {
                    wake();
                }
            }
        }
    });
    if spawned.is_err() {
        stop_stream(root);
        root.app.conn.phase = ConnPhase::Offline;
        root.app.conn.last_error = Some(ConnectionIssue::Interrupted);
        schedule_reconnect(root);
    }
}

pub fn stop_stream(root: &mut Root) {
    root.ui.stream = None;
}

fn drain_stream(root: &mut Root, tx: &mut Tx) -> bool {
    // The daemon subscribed before taking the recovery cut. Keep its live
    // tail in the bounded reader queue, including reasoning that cannot be
    // replayed. Leave wake_pending armed until the snapshot callback polls.
    if root.app.conn.resync_pending.is_some() {
        return false;
    }
    #[cfg(all(debug_assertions, feature = "perf"))]
    let mut batch = crate::perf::SseBatch::start();
    let mut changed = false;
    let mut resync: Option<u64> = None;
    let mut disconnected = false;
    let mut opened_ready = false;

    let mut subwin_events = Vec::new();
    if let Some(stream) = root.ui.stream.as_ref() {
        if stream.generation != root.app.conn.stream_generation {
            stop_stream(root);
            return false;
        }
        // Rearm before draining so a concurrent producer cannot miss a wake.
        stream.wake_pending.swap(false, Ordering::AcqRel);
        let track_subwin = !root.ui.chat_windows.is_empty();
        for index in 0..MAX_EVENTS_PER_FRAME {
            match stream.rx.try_recv() {
                Ok(SseItem::Opened(epoch)) => {
                    root.app.conn.stream_epoch = epoch;
                    if root.app.conn.epoch_changed() {
                        // Clear before any new-process data can be rendered,
                        // even if the subsequent recovery snapshot fails.
                        root.app.clear_daemon_transients();
                    } else {
                        root.app.conn.phase = ConnPhase::Ready;
                        if !root.app.conn.bootstrap_pending
                            && root.app.conn.resync_pending.is_none()
                        {
                            opened_ready = true;
                        }
                    }
                    root.app.conn.reconnect_at_ms = 0;
                    changed = true;
                }
                Ok(SseItem::Event(env)) => {
                    #[cfg(all(debug_assertions, feature = "perf"))]
                    batch.event();
                    let env = env.into_inner();
                    if root.app.conn.epoch_changed()
                        && !matches!(env.event, crate::api::dto::EventMsg::ResyncRequired { .. })
                    {
                        disconnected = true;
                        break;
                    }
                    let question_event = matches!(env.event, crate::api::dto::EventMsg::QuestionsChanged { .. });
                    let subwin_copy = track_subwin
                        .then(|| (env.scope.clone(), env.event.clone()));
                    let outcome = events::apply_event(&mut root.app, env);
                    changed |= outcome.applied;
                    if let Some(latest) = outcome.resync_from {
                        if let Some(ev) = subwin_copy {
                            subwin_events.push(ev);
                        }
                        resync = Some(latest);
                        break;
                    }
                    if outcome.applied {
                        if let Some(ev) = subwin_copy {
                            subwin_events.push(ev);
                        }
                        if question_event {
                            root.ui.questions.invalidate();
                        }
                        root.app.conn.commit_epoch();
                        root.app.conn.reconnect_attempts = 0;
                        root.app.conn.last_resync_seq = None;
                        root.app.conn.resync_attempts = 0;
                    }
                    if outcome.reconnect_required {
                        disconnected = true;
                        break;
                    }
                }
                Ok(SseItem::DecodeError(_) | SseItem::Disconnected(_))
                | Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
                Err(TryRecvError::Empty) => break,
            }
            if index + 1 == MAX_EVENTS_PER_FRAME {
                tx.wake_after(Duration::ZERO);
            }
        }
    }
    for (scope, event) in subwin_events {
        crate::ui::chat_window::observe_event(root, &scope, &event);
    }

    // A new daemon may reuse the same endpoint. Compare the opened epoch
    // before issuing a recovery GET or bootstrapping the previous selection.
    changed |= first_turn::retire_replaced(root);
    if let Some(latest) = resync {
        // Pause application, not the subscription. Only a committed snapshot
        // may move the applied cursor to this control frame's latest_seq.
        root.app.conn.resync_generation = root.app.conn.resync_generation.wrapping_add(1);
        root.app.conn.resync_pending = Some(latest);
        root.app.conn.resync_in_flight = false;
        root.app.conn.resync_rediscover = false;
        root.app.conn.resync_retry_at_ms = 0;
        root.app.chat.loading = false;
        invalidate_reads(root);
        root.app.conn.phase = ConnPhase::Connecting;
        if !root.app.conn.epoch_changed() && root.app.conn.last_resync_seq.is_some() {
            // A live-only gap can move the head on every attempt. A different
            // target alone is not evidence of any applied incremental event.
            schedule_resync_retry(root, ConnectionIssue::Interrupted);
        } else {
            root.app.conn.resync_attempts = 0;
            resync_snapshots(root, latest);
        }
        changed = true;
    } else if disconnected {
        stop_stream(root);
        root.app.conn.phase = ConnPhase::Offline;
        root.app.conn.last_error = Some(ConnectionIssue::Interrupted);
        mark_stream_interruption(root);
        schedule_reconnect(root);
        changed = true;
    } else if root.app.conn.bootstrap_pending && root.app.conn.phase == ConnPhase::Ready {
        bootstrap(root);
        changed = true;
    } else if opened_ready && root.app.conn.phase == ConnPhase::Ready {
        if root.app.nav.screen == crate::app::Screen::Settings
            && root.app.nav.settings_tab == crate::app::state::SettingsTab::General
        {
            crate::ui::settings_view::refresh_max_agents(root);
            crate::ui::settings_view::refresh_storage_policy(root);
        } else {
            crate::ui::settings_view::sync_pending_max_agents(root);
            crate::ui::settings_view::sync_pending_storage_policy(root);
        }
    }

    changed
}

fn invalidate_reads(root: &mut Root) {
    crate::ui::models_view::provider_connection_changed(root);
    let app = &mut root.app;
    app.retire_panel_requests();
    app.chat.context_generation = app.chat.context_generation.wrapping_add(1);
    app.retire_approval_requests();
    app.lease_generation = app.lease_generation.wrapping_add(1);
    app.chat_list_generation = app.chat_list_generation.wrapping_add(1);
    app.project_list_generation = app.project_list_generation.wrapping_add(1);
    app.nav.chats_loading = false;
    app.nav.projects_loading = false;
    app.create_generation = app.create_generation.wrapping_add(1);
    root.ui.reset_ack = None;
}

fn mark_stream_interruption(root: &mut Root) {
    invalidate_reads(root);
    root.app.conn.stream_generation = root.app.conn.stream_generation.wrapping_add(1);
    control::retire_operations(root);
    root.app.works.invalidate_requests();
    root.app.chat.invalidate_window();
    root.app.chat.stale = true;
    root.app.chat.mark_stream_interrupted();
}

enum Recovered {
    Snapshots(crate::app::recovery::Snapshots),
    OtherDaemon(Box<features::system::Connected>),
}

fn resync_snapshots(root: &mut Root, latest: u64) {
    if root.app.conn.resync_pending != Some(latest) || root.app.conn.resync_in_flight {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        schedule_resync_retry(root, ConnectionIssue::Interrupted);
        return;
    };
    let Some(ticket) = Recovery::begin(&mut root.app, root.ui.visible_message_rows.clone()) else { return };
    let previous = root.app.client().cloned();
    let rediscover = root.app.conn.resync_rediscover || previous.is_none();
    let spawn_result = rune::task::spawn("openo1-resync", move || {
        let result = worker_result(|| {
            if rediscover {
                let fresh = features::system::connect()?;
                if previous.as_ref().is_none_or(|old| !old.same_daemon(&fresh.client)) {
                    // A newly started daemon owns another event sequence space.
                    // Negotiate with the *last applied* checkpoint before GETs.
                    return Ok(Recovered::OtherDaemon(Box::new(fresh)));
                }
            }
            let client = previous.as_ref().ok_or(ApiError::Discovery(ConnectionIssue::Missing))?;
            let snapshots = ticket.fetch(client);
            // The last response may have been buffered across a daemon restart.
            // Check discovery on the worker before accepting a group or a 404.
            // A later restart closes this subscription and forces a handshake.
            if !client.matches_endpoint(&crate::api::discover()?) {
                return Ok(Recovered::OtherDaemon(Box::new(features::system::connect()?)));
            }
            snapshots.map(Recovered::Snapshots)
        });
        handle.update(move |root, tx| {
            if finish_recovery(root, ticket, result) {
                tx.instant();
                tx.request_poll();
            }
        });
    });
    if spawn_result.is_err() {
        schedule_resync_retry(root, ConnectionIssue::Interrupted);
    }
}

fn finish_recovery(root: &mut Root, ticket: Recovery, result: Result<Recovered, ApiError>) -> bool {
    match ticket.status(&root.app) {
        Status::Retired => return false,
        Status::SelectionChanged => {
            // Includes A → B → A, changed approvals and new emergency stops.
            // Ignore stale failures too. Poll immediately starts a new group.
            root.app.conn.resync_in_flight = false;
            root.app.conn.resync_retry_at_ms = 0;
            root.app.conn.resync_attempts = 0;
            return true;
        }
        Status::Current => {}
    }
    let temporary_id = root.app.nav.temporary.then(|| root.app.chat.chat_id.clone()).flatten();
    match result {
        Ok(Recovered::Snapshots(snapshots)) => {
            ticket.commit(&mut root.app, snapshots);
            root.ui.reset_ack = None;
            sync_selection(root);
            if root.ui.stream.as_ref().is_some_and(|s| s.generation == root.app.conn.stream_generation) {
                // The subscription already delivered Opened. The callback's
                // explicit poll drains the queued tail or observes its close.
                root.app.conn.phase = ConnPhase::Ready;
                if root.app.nav.screen == crate::app::Screen::Settings
                    && root.app.nav.settings_tab == crate::app::state::SettingsTab::General
                {
                    crate::ui::settings_view::refresh_max_agents(root);
                    crate::ui::settings_view::refresh_storage_policy(root);
                } else {
                    crate::ui::settings_view::sync_pending_max_agents(root);
                    crate::ui::settings_view::sync_pending_storage_policy(root);
                }
            } else {
                start_stream(root);
            }
        }
        Ok(Recovered::OtherDaemon(fresh)) => {
            let conn = &mut root.app.conn;
            conn.resync_generation = conn.resync_generation.wrapping_add(1);
            conn.resync_pending = None;
            conn.resync_in_flight = false;
            conn.resync_rediscover = false;
            conn.stream_epoch = None;
            conn.bootstrap_pending = true;
            conn.recovered_work_selection = None;
            conn.last_resync_seq = None;
            control::retire_operations(root);
            // Never bind the previous daemon's uncommitted latest_seq to
            // this process. With an applied epoch the server will resync;
            // without a cursor we must open live first, then bootstrap.
            let generation = root.app.lease_generation;
            apply::connect(&mut root.app, Ok(*fresh), generation);
            root.app.conn.phase = ConnPhase::Connecting;
            first_turn::retire_replaced(root);
            start_stream(root);
        }
        Err(error) if ticket.retire_missing(&mut root.app, &error) => {
            if let Some(id) = temporary_id && root.app.chat.chat_id.is_none() {
                first_turn::retire_temporary(root, Some(&id));
            } else {
                // Only ordinary drafts survive a missing Chat. A missing Work
                // alone leaves the current temporary conversation intact.
                sync_selection(root);
            }
        }
        Err(error) => {
            root.app.conn.resync_rediscover |= error.is_unauthorized()
                || matches!(error, ApiError::Transport(_) | ApiError::Discovery(_));
            schedule_resync_retry(root, error.connection_issue());
        }
    }
    true
}

fn schedule_resync_retry(root: &mut Root, issue: ConnectionIssue) {
    root.app.conn.resync_in_flight = false;
    root.app.conn.phase = ConnPhase::Offline;
    root.app.conn.last_error = Some(issue);
    let attempts = root.app.conn.resync_attempts.min(6);
    let delay_ms = (1_000u64 << attempts).min(60_000);
    root.app.conn.resync_attempts = root.app.conn.resync_attempts.saturating_add(1);
    root.app.conn.resync_retry_at_ms = now_ms().saturating_add(delay_ms);
    root.app.toast(
        ToastKind::Warning,
        format!("重新同步失败，{} 秒后重试", delay_ms / 1_000),
    );
}

fn maybe_retry_resync(root: &mut Root) -> bool {
    let Some(latest) = root.app.conn.resync_pending else {
        return false;
    };
    if root.app.conn.resync_in_flight
        || (root.app.conn.resync_retry_at_ms != 0 && now_ms() < root.app.conn.resync_retry_at_ms)
    {
        return false;
    }
    resync_snapshots(root, latest);
    true
}

fn schedule_reconnect(root: &mut Root) {
    let attempts = root.app.conn.reconnect_attempts.min(6);
    let delay_ms = 1_000u64 << attempts;
    root.app.conn.reconnect_attempts = root.app.conn.reconnect_attempts.saturating_add(1);
    root.app.conn.reconnect_at_ms = now_ms() + delay_ms.min(60_000);
}

fn maybe_reconnect(root: &mut Root) -> bool {
    if root.app.conn.resync_pending.is_some()
        || root.app.conn.phase != ConnPhase::Offline
        || root.app.conn.reconnect_at_ms == 0
    {
        return false;
    }
    if now_ms() < root.app.conn.reconnect_at_ms {
        return false;
    }
    root.app.conn.reconnect_at_ms = 0;
    root.app.conn.phase = ConnPhase::Connecting;
    dispatch(root, Command::Connect);
    true
}

#[derive(Clone, Copy)]
struct ChatRead {
    selection: u64,
    context: u64,
    resync: u64,
    stream: u64,
}

impl ChatRead {
    fn new(root: &Root) -> Self {
        Self {
            selection: root.app.chat.generation,
            context: root.app.chat.context_generation,
            resync: root.app.conn.resync_generation,
            stream: root.app.conn.stream_generation,
        }
    }

    fn matches(self, app: &crate::app::AppState) -> bool {
        self.selection == app.chat.generation
            && self.context == app.chat.context_generation
            && self.resync == app.conn.resync_generation
            && self.stream == app.conn.stream_generation
            && app.conn.resync_pending.is_none()
    }
}

fn load_window(root: &mut Root, client: Client, request: WindowRequest) {
    if root.app.conn.resync_pending.is_some() || root.app.conn.phase != ConnPhase::Ready {
        return;
    }
    let guard = ChatRead::new(root);
    let check_interrupted = root.app.health.as_ref().is_some_and(|h| h.library_v2)
        && !root.app.nav.temporary
        && !root.app.active_chat().is_some_and(|c| c.temporary);
    let chat = &mut root.app.chat;
    if chat.loading && !matches!(request, WindowRequest::Around { .. }) {
        return;
    }
    let Some(chat_id) = chat.chat_id.clone() else { return };
    let Some(cursor) = request.cursor(chat) else { return };
    let branch = chat.branch_id.clone();
    let chat_id_for_turn = chat_id.clone();
    let branch_for_turn = branch.clone();
    chat.invalidate_window();
    chat.loading = true;
    chat.interrupted_turn = None;
    let generation = chat.window_generation;
    root_job(root, client, move |client| {
        let page = features::chat::node_window(client, &chat_id, branch.as_deref(), cursor, PAGE_SIZE)?;
        validate_page(&page, &chat_id, branch.as_deref())?;
        let interrupted = if check_interrupted {
            features::artifacts::latest_interrupted_turn(
                client,
                &chat_id_for_turn,
                branch_for_turn.as_deref(),
            )
            .ok()
            .and_then(|r| r.turn)
        } else {
            None
        };
        Ok((page, interrupted))
    }, move |root, res| {
        if generation == root.app.chat.window_generation && guard.matches(&root.app)
            && first_turn::retire_missing(root, res.as_ref().err())
        {
            return UiHint::Instant;
        }
        match res {
            Ok((page, interrupted)) => {
                if generation == root.app.chat.window_generation && guard.matches(&root.app) {
                    root.app.chat.interrupted_turn = interrupted;
                }
                finish_window(&mut root.app, guard, generation, &request, Ok(page))
            }
            Err(err) => finish_window(&mut root.app, guard, generation, &request, Err(err)),
        }
    });
}

/// Continues an interrupted assistant turn directly from the existing `user_node`
/// without duplicating the user bubble.
pub fn continue_interrupted_turn(root: &mut Root) {
    let Some(turn) = root.app.chat.interrupted_turn.clone() else {
        return;
    };
    let Some(client) = root.app.client.clone() else {
        return;
    };
    let chat_id = turn.chat_id.clone();
    let turn_id = turn.turn_id.clone();
    root.app.chat.interrupted_turn = None;
    root_job(
        root,
        client,
        move |c| features::artifacts::continue_interrupted_turn(c, &chat_id, &turn_id),
        move |root, res| {
            match res {
                Ok(_) => {
                    root.app.chat.stale = true;
                }
                Err(err) => {
                    root.app
                        .toast(ToastKind::Warning, format!("继续生成失败：{}", err.user_message()));
                    root.app.chat.interrupted_turn = Some(turn.clone());
                }
            }
            UiHint::Instant
        },
    );
}

fn finish_window(app: &mut crate::app::AppState, guard: ChatRead, generation: u64, request: &WindowRequest,
                 page: Result<crate::api::dto::ChatNodeWindow, ApiError>) -> UiHint {
    if !guard.matches(app) || generation != app.chat.window_generation {
        return UiHint::None;
    }
    if let (Ok(page), Some(tree)) = (&page, &app.chat.tree)
        && tree.active_branch_id != page.branch_id {
        app.chat.switch_branch(tree.active_branch_id.clone());
        app.chat.loading = false;
        return UiHint::Instant;
    }
    apply::node_window(app, request, page)
}

fn maybe_refresh_chat(root: &mut Root) -> bool {
    if root.app.conn.resync_pending.is_some()
        || root.app.conn.phase != ConnPhase::Ready
        || !root.app.chat.stale
        || root.app.chat.loading
    {
        return false;
    }
    let Some(chat_id) = root.app.chat.chat_id.clone() else {
        return false;
    };
    // An SSE update may announce a temporary node before the POST returns
    // its ID. Keep the current page until the attachment receipt can bind.
    if root.app.nav.temporary && root.app.tree_write_pending(&chat_id) {
        return false;
    }
    root.app.chat.stale = false;
    root.app.chat.context_generation = root.app.chat.context_generation.wrapping_add(1);
    let branch = root.app.chat.branch_id.clone();
    let request = root.app.chat.refresh_request(root.ui.visible_message_rows.clone());
    dispatch(root, Command::LoadNodeWindow(request));
    dispatch(
        root,
        Command::LoadOutline {
            chat_id: chat_id.clone(),
            branch_id: branch,
        },
    );
    dispatch(
        root,
        Command::LoadTree {
            chat_id,
            include_reverted: true,
        },
    );
    true
}

/// Per-frame work: merge a bounded batch of events, honour resync, refresh a
/// stale snapshot, reconnect, and flush semantic scroll requests.
pub fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let mut changed = first_turn::retire_replaced(root);
    first_turn::observe_screen(root);
    changed |= drain_stream(root, tx);
    changed |= sync_selection(root);
    changed |= crate::ui::editor::poll(root, tx);
    changed |= crate::ui::annotations::retire_stale(root);
    changed |= drafts::pump_uploads(root);
    changed |= maybe_retry_resync(root);
    changed |= control::poll(root, tx);
    changed |= questions::poll(root, tx);
    changed |= panels::poll(root);
    changed |= crate::ui::openui::poll(root, tx);
    changed |= works::poll(root, tx);
    changed |= crate::ui::workdesk::sync_panel_selection(root);
    changed |= crate::ui::workdesk::conversation::poll(root, tx);
    changed |= crate::ui::workdesk::swarm::poll(root, tx);
    changed |= maybe_refresh_chat(root);
    changed |= reports::poll(root, tx);
    changed |= crate::ui::chat_window::poll(root);
    changed |= maybe_reconnect(root);
    let toast_count_before = root.app.toasts.len();
    let now = now_ms();
    let toast_deadline = root.app.prune_toasts(now).unwrap_or(0);
    if root.app.toasts.len() != toast_count_before {
        changed = true;
    }
    let conn = &root.app.conn;
    let net_deadline = if conn.resync_pending.is_some() {
        conn.resync_retry_at_ms
    } else if conn.phase == ConnPhase::Offline {
        conn.reconnect_at_ms
    } else {
        0
    };
    let deadline = match (net_deadline, toast_deadline) {
        (0, b) => b,
        (a, 0) => a,
        (a, b) => a.min(b),
    };
    let thinking_wait = if root.app.nav.screen == crate::app::Screen::Chat
        && let Some(live) = root.app.visible_live()
        && live.active
        && let Some(started) = live.started_at
    {
        let elapsed_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let tick = (root.app.chat.turn_generation, elapsed_ms / 1000);
        if root.ui.live_thinking_tick != Some(tick) {
            root.ui.live_thinking_tick = Some(tick);
            changed = true;
        }
        // Wake right on the next whole-second boundary so idle streaming never spins at 60fps.
        Some(Duration::from_millis((1000 - (elapsed_ms % 1000)).max(16)))
    } else {
        root.ui.live_thinking_tick = None;
        None
    };
    let mut wait = (deadline != 0).then(|| Duration::from_millis(deadline.saturating_sub(now)));
    if let Some(thinking_wait) = thinking_wait {
        wait = Some(wait.map_or(thinking_wait, |cur| cur.min(thinking_wait)));
    }
    if let Some(delay) = wait {
        tx.wake_after(delay);
    }
    changed |= previews::poll(root, tx);

    if root.app.nav.screen == crate::app::Screen::Chat {
        if let Some(node_id) = root.app.chat.scroll_to_node.take() {
            if root.app.visible_nodes().iter().any(|n| n.id == node_id) {
                tx.scroll_center_in("messages-scroll", format!("node-{node_id}"));
                changed = true;
            }
        }
    }
    changed
}

pub fn visible_rows(root: &mut Root, rows: std::ops::Range<usize>) {
    if root.ui.visible_message_rows != rows {
        root.ui.visible_message_rows = rows;
        if !root.app.is_preview() && let Some(handle) = &root.ui.handle {
            handle.wake();
        }
    }
}

// ---------------------------------------------------------------------------
// Chat helpers used by the views
// ---------------------------------------------------------------------------

pub fn select_chat(root: &mut Root, chat_id: String) {
    if root.app.is_preview() { return; }
    if !root.app.visible_chats().iter().any(|chat| {
        chat.id == chat_id && (root.app.nav.project_id.is_none() || chat.project_id == root.app.nav.project_id)
    }) {
        return;
    }
    root.app.chat.select(Some(chat_id), None);
    root.app.chat.stale = true;
    root.app.nav.screen = crate::app::Screen::Chat;
    sync_selection(root);
    maybe_refresh_chat(root);
}

/// Bind all dependent views in one place, including selections from Chat
/// create/delete callbacks, branch changes and snapshot recovery.
pub(super) fn sync_selection(root: &mut Root) -> bool {
    if root.app.is_preview() { return false; }
    let changed = root.ui.bound_project_id != root.app.nav.project_id
        || root.ui.bound_chat_id != root.app.chat.chat_id;
    if changed {
        root.ui.bound_project_id.clone_from(&root.app.nav.project_id);
        root.ui.bound_chat_id.clone_from(&root.app.chat.chat_id);
        root.ui.pending_quote = None;
        root.ui.node_menu_open = None;
        root.ui.sidebar_menu_project = None;
        root.ui.sidebar_menu_chat = None;
        root.ui.sidebar_confirm_delete = None;
    }
    let work_changed = root.ui.bound_work_parent_id.as_deref() != root.app.work_chat_filter()
        || &root.ui.bound_work_project_id != root.app.nav.work_project()
        || root.ui.bound_work_project_only != root.app.nav.work_scope_project_only;
    if work_changed {
        root.ui.bound_work_parent_id = root.app.work_chat_filter().map(str::to_owned);
        root.ui.bound_work_project_only = root.app.nav.work_scope_project_only;
        root.ui.bound_work_project_id.clone_from(root.app.nav.work_project());
        root.ui.workspace.reset_list();
        root.ui.collapsed_diff_files.clear();
        root.ui.selected_diff_files.clear();
        root.ui.expanded_diffs.clear();
        root.app.works.clear_for_chat();
        if root.app.conn.phase == ConnPhase::Ready && root.app.conn.resync_pending.is_none() {
            let command = root.app.load_works_command();
            dispatch(root, command);
        }
    }
    let form_changed = crate::ui::workdesk::drafts::bind(root);
    let injection_changed = root.bind_injection();
    drafts::bind(root) || injection_changed || work_changed || form_changed || changed
}

fn guess_mime(name: &str) -> String {
    let ext = name.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "bmp" => "image/bmp",
        "pdf" => "application/pdf",
        "json" => "application/json",
        "xml" => "application/xml",
        "md" | "markdown" => "text/markdown",
        "txt" | "log" | "csv" | "tsv" | "ini" | "cfg" => "text/plain",
        "rs" => "text/rust",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" | "mjs" | "cjs" => "text/javascript",
        "py" => "text/x-python",
        "go" => "text/x-go",
        "java" => "text/x-java",
        "c" | "h" => "text/x-c",
        "cpp" | "cc" | "hpp" => "text/x-c++",
        "sql" => "application/sql",
        "sh" => "application/x-sh",
        "bat" | "ps1" => "text/plain",
        "toml" => "text/toml",
        "yaml" | "yml" => "text/yaml",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        _ => "application/octet-stream",
    }
    .to_string()
}

pub(super) fn project_memory(root: &mut Root, id: String, remove: Option<String>) {
    let Some(client) = root.app.client().cloned() else { return; };
    let editor = &mut root.ui.project_editor;
    if editor.id.as_ref() != Some(&id) || editor.loading { return; }
    editor.loading = true;
    editor.error = None;
    editor.confirm = None;
    let generation = editor.generation;
    let target = id.clone();
    let daemon = root.app.conn.daemon_generation;
    spawn_job(root, client, move |c| {
        if let Some(mid) = remove {
            let response = features::projects::forget_chat_memory(c, &id, &mid)?;
            if response["deleted"] != true || response["id"] != mid {
                return Err(ApiError::Invalid("项目记忆删除回执不匹配".into()));
            }
        }
        let page = features::projects::chat_memories(c, &id)?;
        if page.memories.iter().any(|m| m.project_id != id) {
            return Err(ApiError::Invalid("项目记忆归属不匹配".into()));
        }
        Ok(page.memories)
    }, move |root, result| {
        let editor = &mut root.ui.project_editor;
        if editor.generation != generation || editor.id.as_ref() != Some(&target) {
            return UiHint::None;
        }
        editor.loading = false;
        if root.app.conn.daemon_generation != daemon {
            editor.memories.clear();
            editor.error = Some("本机服务已切换，请重新打开项目设置".into());
        } else {
            match result {
                Ok(memories) => editor.memories = memories,
                Err(e) => editor.error = Some(e.user_message()),
            }
        }
        UiHint::Instant
    });
}
