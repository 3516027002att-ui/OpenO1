//! Project and chat navigation. A write can finish after the user moves
//! away. Its response may refresh a list, but cannot take over the selection.

use crate::api::dto::ProjectsResponse;
use crate::features::chat::ChatPage;
use crate::api::{ApiError, Client};
use crate::app::{AppState, Command, ConnPhase, ToastKind, UiHint, apply};
use crate::features::{chat, projects};
use crate::ui::Root;

pub fn select_project(root: &mut Root, project_id: String) {
    if root.app.is_preview() { return; }
    let app = &mut root.app;
    app.create_generation = app.create_generation.wrapping_add(1);
    if app.nav.project_id.as_ref() != Some(&project_id) || app.nav.unassigned_only {
        app.nav.project_id = Some(project_id);
        app.nav.unassigned_only = false;
        app.chat.select(None, None);
        super::sync_selection(root);
    }
    refresh_chats(root);
}

pub fn select_project_all(root: &mut Root) {
    if root.app.is_preview() { return; }
    let app = &mut root.app;
    app.create_generation = app.create_generation.wrapping_add(1);
    if app.nav.project_id.is_some() || app.nav.unassigned_only {
        app.nav.project_id = None;
        app.nav.unassigned_only = false;
        app.chat.select(None, None);
        super::sync_selection(root);
    }
    refresh_chats(root);
}

pub fn select_project_unassigned(root: &mut Root) {
    if root.app.is_preview() { return; }
    let app = &mut root.app;
    app.create_generation = app.create_generation.wrapping_add(1);
    if app.nav.project_id.is_some() || !app.nav.unassigned_only {
        app.nav.project_id = None;
        app.nav.unassigned_only = true;
        app.chat.select(None, None);
        super::sync_selection(root);
    }
    refresh_chats(root);
}

pub(super) fn refresh_chats(root: &mut Root) {
    super::dispatch(root, Command::LoadChats {
        project_id: root.app.nav.project_id.clone(),
        include_archived: root.app.nav.include_archived,
    });
}

/// First-message receipts belong to the conversation even when its editor
/// has already been parked. Never change selection or overwrite a later name.
pub(super) fn accepted_title(root: &mut Root, response: &crate::api::dto::SendMessageResponse) {
    let Some(title) = response.chat_title.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    let app = &mut root.app;
    let id = &response.chat_id;
    let at = response.user_node.created_at_ms;
    let Some(row) = app.chats.iter().find(|c| &c.id == id) else { return };
    if !row.needs_title() || row.created_at_ms > at {
        return;
    }
    let positioned = crate::app::sidebar_order::reposition(
        &mut app.chats, &mut app.nav.chat_next_after, id, |chat| {
            chat.title = title.to_owned();
            chat.updated_at_ms = chat.updated_at_ms.max(at);
            chat.last_message_at_ms = chat.last_message_at_ms.max(at);
        },
    );
    // A first page already in flight may predate this commit. Supersede
    // that snapshot only. Continuation pages merge by ID and keep our row.
    if !positioned || (app.nav.chats_loading && app.nav.chat_next_after.is_none()) {
        refresh_chats(root);
    }
}

struct ProjectList {
    generation: u64,
}

impl ProjectList {
    fn start(app: &mut AppState) -> Self {
        app.project_list_generation = app.project_list_generation.wrapping_add(1);
        app.nav.projects_loading = true;
        app.nav.projects_error = None;
        Self { generation: app.project_list_generation }
    }

    fn finish(&self, app: &mut AppState, result: Result<ProjectsResponse, ApiError>) -> UiHint {
        if self.generation != app.project_list_generation { return UiHint::None; }
        app.nav.projects_loading = false;
        app.nav.projects_error = result.as_ref().err().map(ApiError::user_message);
        apply::projects(app, result)
    }
}

fn load_projects(root: &mut Root, client: Client, include_archived: bool) {
    if root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some() {
        root.app.conn.bootstrap_pending = true;
        return;
    }
    let ticket = ProjectList::start(&mut root.app);
    super::root_job(root, client,
        move |c| projects::list(c, include_archived),
        move |root, result| {
            let current = ticket.generation == root.app.project_list_generation && result.is_ok();
            let hint = ticket.finish(&mut root.app, result);
            if current {
                let app = &mut root.app;
                let missing = |id: &String, kind| !app.projects.iter()
                    .any(|p| &p.id == id && p.project_kind == kind);
                use crate::api::dto::ProjectKind;
                let lost_chat = app.nav.project_id.as_ref().is_some_and(|id| missing(id, ProjectKind::Chat));
                let lost_work = app.nav.work_project_id.as_ref().is_some_and(|id| missing(id, ProjectKind::Work));
                if lost_chat {
                    app.nav.project_id = None;
                    app.nav.unassigned_only = true;
                    app.chat.select(None, None);
                }
                if lost_work { app.nav.work_project_id = None; }
                if lost_chat || lost_work { super::sync_selection(root); }
                if lost_chat { refresh_chats(root); }
            }
            hint
        })
}

#[derive(Clone)]
struct ChatList {
    generation: u64,
    project: Option<String>,
    unassigned: bool,
    archived: bool,
}

impl ChatList {
    fn start(app: &mut AppState, project: Option<String>) -> Self {
        app.chat_list_generation = app.chat_list_generation.wrapping_add(1);
        app.nav.chats_loading = true;
        app.nav.chat_next_after = None;
        app.nav.chat_legacy_partial = false;
        app.nav.chats_error = None;
        Self {
            generation: app.chat_list_generation, project,
            unassigned: app.nav.unassigned_only, archived: app.nav.include_archived,
        }
    }

    fn finish(&self, app: &mut AppState, result: Result<ChatPage,ApiError>) -> UiHint {
        if self.generation != app.chat_list_generation || self.project != app.nav.project_id
            || self.unassigned != app.nav.unassigned_only || self.archived != app.nav.include_archived
        {
            return UiHint::None;
        }
        app.nav.chats_loading = false;
        let result = result.and_then(|res| {
            if (self.project.is_some() || self.unassigned) && res.chats.iter().any(|chat| chat.project_id != self.project) {
                Err(ApiError::Invalid("返回的会话不属于请求的项目".into()))
            } else { Ok(res) }
        });
        app.nav.chats_error = result.as_ref().err().map(ApiError::user_message);
        apply::chats(app, result)
    }
}

pub(crate) fn more_chats(root: &mut Root) {
    if root.app.nav.chats_loading || !crate::ui::workdesk::online(root) { return; }
    let Some(client) = root.app.client().cloned() else { return };
    let Some(cursor) = root.app.nav.chat_next_after.clone() else { return };
    let project = root.app.nav.project_id.clone();
    let unassigned = root.app.nav.unassigned_only;
    let archived = root.app.nav.include_archived;
    let generation = root.app.chat_list_generation;
    root.app.nav.chats_loading = true;
    root.app.nav.chats_error = None;
    let target = project.clone();
    super::root_job(root, client, move |c| chat::list(c, project.as_deref(), unassigned, archived, Some(&cursor)),
        move |root, result| {
            let app = &mut root.app;
            if app.chat_list_generation != generation || target != app.nav.project_id
                || unassigned != app.nav.unassigned_only || archived != app.nav.include_archived
            { return UiHint::None; }
            app.nav.chats_loading = false;
            match result {
                Ok(page) if page.chats.iter().all(|c| !c.temporary && (!unassigned || c.project_id.is_none())
                    && (target.is_none() || c.project_id == target)) => {
                    // Index the new page, not every prior page in a large import.
                    let mut incoming: std::collections::HashSet<_> = page.chats.iter()
                        .map(|c| c.id.clone()).collect();
                    for c in &app.chats { incoming.remove(&c.id); }
                    app.chats.extend(page.chats.into_iter().filter(|c| incoming.remove(&c.id)));
                    crate::app::sidebar_order::order(&mut app.chats);
                    app.nav.chat_next_after = page.next_after_id;
                }
                Ok(_) => app.nav.chats_error = Some("聊天列表归属错误，请刷新。".into()),
                Err(e) => app.nav.chats_error = Some(e.user_message()),
            }
            root.flush_chat_reveal();
            UiHint::Instant
        });
}

#[derive(Clone)]
struct Creation {
    generation: u64,
    selection: u64,
    project: Option<String>,
}

impl Creation {
    fn start(app: &mut AppState) -> Self {
        app.create_generation = app.create_generation.wrapping_add(1);
        Self {
            generation: app.create_generation,
            selection: app.chat.generation,
            project: app.nav.project_id.clone(),
        }
    }

    fn current(&self, app: &AppState) -> bool {
        self.generation == app.create_generation && self.selection == app.chat.generation
            && self.project == app.nav.project_id
    }

}

pub(super) fn dispatch(root: &mut Root, client: Client, cmd: Command) {
    use Command as C;
    if root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some() {
        if matches!(cmd, C::LoadChats { .. } | C::LoadProjects { .. }) {
            root.app.conn.bootstrap_pending = true;
        } else {
            root.app.toast(ToastKind::Warning, "连接恢复后可更改项目或对话");
        }
        return;
    }
    match cmd {
        C::LoadProjects { include_archived } => load_projects(root, client, include_archived),
        C::CreateProject { req } => {
            if root.app.create_project_busy() {
                root.app.toast(ToastKind::Info, "正在创建项目，请稍候");
                return;
            }
            // The user's field can be blank when a new Work project uses
            // the folder name. Compare the draft fields to their own snapshot.
            let submitted_name = root.ui.new_project_name.text.trim().to_owned();
            let submitted_instructions = req.instructions.clone();
            let kind = req.project_kind.unwrap_or_default();
            let form = root.ui.project_editor.generation;
            let submitted_ws = req.workspace_path.clone().unwrap_or_default();
            let permission = req.permission_tier;
            let ticket = Creation::start(&mut root.app);
            let navigation = root.ui.shell.navigation_id;
            let pending = crate::app::state::PendingWrite {
                operation: root.app.next_operation(),
                stream: root.app.conn.stream_generation,
                resync: root.app.conn.resync_generation,
            };
            let idem = root.app.next_idempotency_key();
            root.app.create_project_pending = Some(crate::app::state::ChatRequest {
                pending,
                daemon: crate::app::state::DaemonIdentity::capture(&root.app),
            });
            // Unlike reads, writes must always settle their own slot, even
            // across an SSE restart. Never apply an old reply to a new view.
            super::spawn_job(root, client, move |c| {
                let response = projects::create(c, &req, &idem)?;
                if response.project.name != req.name
                    || response.project.project_kind != kind
                    || response.project.instructions != req.instructions
                    || response.project.permission_tier != req.permission_tier
                    || response.project.workspace_mode != req.workspace_mode
                    || req.workspace_path.as_ref().is_some_and(|path| response.project.workspace_path.as_ref() != Some(path))
                {
                    return Err(ApiError::Invalid("项目设置未生效，请检查本机服务版本。".into()));
                }
                if response.project.id.is_empty() || req.id.as_ref().is_some_and(|id| id != &response.project.id) {
                    return Err(ApiError::Invalid("新项目的标识不匹配".into()));
                }
                Ok(response)
            }, move |root, res| {
                let Some(write) = root.app.create_project_pending.take_if(|w| w.pending == pending) else {
                    return UiHint::None;
                };
                if !write.daemon.same_daemon(&root.app) {
                    return UiHint::Instant;
                }
                if !pending.current(&root.app.conn) || root.app.conn.phase != ConnPhase::Ready
                    || root.app.conn.resync_pending.is_some()
                {
                    root.app.toast(ToastKind::Info, "连接已变化，请在项目列表核对创建结果");
                    super::dispatch(root, Command::LoadProjects { include_archived: root.app.nav.include_archived });
                    return UiHint::Instant;
                }
                let created = res.is_ok();
                let mut hint = UiHint::None;
                let same_form = !root.ui.new_project_name.is_composing()
                    && form == root.ui.project_editor.generation
                    && root.ui.project_editor.id.is_none()
                    && root.ui.new_project_instructions.text.trim() == submitted_instructions
                    && !root.ui.new_project_instructions.is_composing()
                    && !root.ui.new_project_workspace.is_composing()
                    && root.ui.new_project_name.text.trim() == submitted_name
                    && root.ui.new_project_workspace.text.trim() == submitted_ws
                    && root.ui.new_project_permission == permission;
                let select = ticket.current(&root.app) && same_form
                    && root.ui.shell.project_form && root.ui.shell.navigation_id == navigation;
                if created && same_form {
                    root.ui.new_project_name = rune::TextEdit::new("");
                    root.ui.new_project_workspace = rune::TextEdit::new("");
                    root.ui.project_editor.permission_edited = false;
                    root.ui.new_project_permission = root.ui.project_editor.initial_permission(root.app.prefs.display.work_permission());
                    root.ui.new_project_instructions = rune::TextEdit::new("");
                    root.ui.shell.project_form = false;
                }
                if select {
                    if created {
                        if kind == crate::api::dto::ProjectKind::Chat {
                            super::end_temporary(root);
                            root.app.nav.screen = crate::app::Screen::Chat;
                        }
                        crate::ui::shell::remember(root);
                    }
                    hint = apply::project_created(&mut root.app, res);
                    if created {
                        if kind == crate::api::dto::ProjectKind::Chat {
                            root.app.chat.select(None, None);
                            refresh_chats(root);
                        }
                        super::sync_selection(root);
                    }
                } else if let Err(err) = res {
                    // Always surface creation errors even if the user navigated away.
                    root.app.toast(ToastKind::Error, format!("创建项目失败：{}", err.user_message()));
                } else {
                    root.app.toast(ToastKind::Success, "项目已创建，可在侧栏查看");
                }
                if created && let Some(client) = root.app.client().cloned() {
                    let include_archived = root.app.nav.include_archived;
                    // A superseded creation can refresh the list, but a
                    // later projectless CreateChat still owns the selection.
                    load_projects(root, client, include_archived);
                }
                hint
            })
        }
        C::UpdateProject { project_id, req } => {
            let generation = root.ui.project_editor.generation;
            let editing = req.pinned.is_none() && root.ui.shell.project_form
                && root.ui.project_editor.id.as_ref() == Some(&project_id);
            let Some(pending) = root.app.begin_project_write(&project_id) else {
                root.app.toast(ToastKind::Info, "上次项目操作仍在处理中");
                return;
            };
            let op = pending.operation;
            let pid = project_id.clone();
            super::spawn_job(root, client, move |c| {
                let response = projects::update(c, &project_id, &req)?;
                if response.project.id != project_id
                    || req.name.as_ref().is_some_and(|v| v != &response.project.name)
                    || req.instructions.as_ref().is_some_and(|v| v != &response.project.instructions)
                    || req.workspace_path.as_ref().is_some_and(|v| v != &response.project.workspace_path)
                    || req.workspace_mode.is_some_and(|v| v != response.project.workspace_mode)
                    || req.permission_tier.is_some_and(|v| v != response.project.permission_tier)
                    || req.pinned.is_some_and(|v| v != response.project.pinned)
                    || req.archived.is_some_and(|v| v != response.project.archived)
                {
                    return Err(ApiError::Invalid("项目更新回执不匹配".into()));
                }
                Ok(response)
            }, move |root, res| {
                let same = root.app.finish_project_write(&pid, op);
                if !same || !pending.current(&root.app.conn) {
                    return UiHint::None;
                }
                let updated = res.is_ok();
                let hint = apply::project_updated(&mut root.app, res);
                if updated {
                    if editing && generation == root.ui.project_editor.generation {
                        root.ui.shell.project_form = false;
                    }
                    let include_archived = root.app.nav.include_archived;
                    if let Some(client) = root.app.client().cloned() {
                        load_projects(root, client, include_archived);
                    }
                }
                hint
            })
        }
        C::DeleteProject { project_id } => {
            let Some(pending) = root.app.begin_project_write(&project_id) else {
                root.app.toast(ToastKind::Info, "上次项目操作仍在处理中");
                return;
            };
            let op = pending.operation;
            let pid = project_id.clone();
            super::spawn_job(root, client, move |c| {
                let response = projects::delete(c, &project_id)?;
                if response.id != project_id || !response.deleted {
                    return Err(ApiError::Invalid("删除项目回执不匹配".into()));
                }
                Ok(response)
            }, move |root, res| {
                let same = root.app.finish_project_write(&pid, op);
                if !same || !pending.current(&root.app.conn) {
                    return UiHint::None;
                }
                let deleted = res.is_ok();
                let hint = apply::project_deleted(&mut root.app, res);
                if deleted {
                    crate::ui::workdesk::drafts::forget(root, Some(&pid), None);
                    super::sync_selection(root);
                    refresh_chats(root);
                    let include_archived = root.app.nav.include_archived;
                    if let Some(client) = root.app.client().cloned() {
                        load_projects(root, client, include_archived);
                    }
                }
                hint
            })
        }
        C::LoadChats { project_id, include_archived } => {
            let unassigned = root.app.nav.unassigned_only;
            let ticket = ChatList::start(&mut root.app, project_id.clone());
            super::root_job(root, client,
                move |c| chat::list(c, project_id.as_deref(), unassigned, include_archived, None),
                move |root, result| {
                    let hint = ticket.finish(&mut root.app, result);
                    root.flush_chat_reveal();
                    hint
                })
        }
        C::UpdateChat { chat_id, req } => {
            let pin = req.pinned;
            let moving = req.project_id.is_some();
            let title_only = (req.title.is_some() || req.title_locked.is_some())
                && !moving && pin.is_none() && req.archived.is_none() && req.starred.is_none()
                && req.reference_memory.is_none() && req.do_not_remember.is_none()
                && req.reasoning_effort.is_none() && req.metadata.is_none();
            if root.app.chat_write_busy(&chat_id, crate::app::state::ChatWrite::Tree) {
                root.app.toast(ToastKind::Info, "该会话正在执行删除或树变更，请稍候");
                return;
            }
            let key = (chat_id.clone(), crate::app::state::ChatWrite::Meta);
            let Some(pending) = root.app.begin_chat_write(&key) else {
                root.app.toast(ToastKind::Info, "上次会话操作仍在处理中");
                return;
            };
            super::spawn_job(root, client, move |c| {
                let response = chat::update(c, &chat_id, &req)?;
                if response.chat.id != chat_id
                    || req.title.as_deref().is_some_and(|v| v.trim() != response.chat.title)
                    || req.title_locked.is_some_and(|v| v != response.chat.title_locked)
                    || req.project_id.as_ref().is_some_and(|p| p != &response.chat.project_id)
                    || req.archived.is_some_and(|v| v != response.chat.archived)
                    || pin.is_some_and(|v| v != response.chat.pinned)
                {
                    return Err(ApiError::Invalid("会话更新回执不匹配".into()));
                }
                Ok(response)
            }, move |root, res| {
                let same = root.app.finish_chat_write(&key, pending.operation);
                if !same || !pending.current(&root.app.conn) {
                    if same && (pin.is_some() || title_only) { refresh_chats(root); }
                    return UiHint::None;
                }
                // A rename or lock changes neither paging nor order. Keep
                // compact sidebar data and any concurrently updated tree.
                if title_only && let Ok(response) = &res
                    && !root.app.nav.chats_loading
                    && let Some(row) = root.app.chats.iter_mut().find(|c| c.id == response.chat.id)
                    && row.created_at_ms == response.chat.created_at_ms
                    && row.project_id == response.chat.project_id && row.archived == response.chat.archived
                    && !row.temporary && !response.chat.temporary
                {
                    row.title.clone_from(&response.chat.title);
                    row.title_locked = response.chat.title_locked;
                    row.updated_at_ms = row.updated_at_ms.max(response.chat.updated_at_ms);
                    return UiHint::Instant;
                }
                if let (Some(pinned), Ok(response)) = (pin, &res) {
                    // Preserve compact rows, selection and any already-loaded
                    // pages. This receipt is not a project navigation action.
                    let app = &mut root.app;
                    let row = app.chats.iter_mut().find(|c| c.id == response.chat.id);
                    if let Some(chat) = row
                        && chat.project_id == response.chat.project_id
                        && chat.archived == response.chat.archived && !response.chat.temporary
                        && !app.nav.chats_loading
                    {
                        chat.updated_at_ms = chat.updated_at_ms.max(response.chat.updated_at_ms);
                        if crate::app::sidebar_order::repin(
                            &mut app.chats, &mut app.nav.chat_next_after, &response.chat.id, pinned,
                        ) {
                            return UiHint::Instant;
                        }
                    }
                    refresh_chats(root);
                    return UiHint::Instant;
                }
                let updated = res.is_ok();
                let mut moved = false;
                if moving && let Ok(response) = &res
                    && root.app.chat.chat_id.as_ref() == Some(&response.chat.id)
                    && root.app.nav.project_id != response.chat.project_id
                {
                    moved = true;
                    root.app.nav.project_id.clone_from(&response.chat.project_id);
                    root.app.nav.unassigned_only = response.chat.project_id.is_none();
                    root.ui.shell.projects_folded = false;
                    root.ui.shell.chats_folded = false;
                    super::sync_selection(root);
                }
                let hint = apply::chat_updated(&mut root.app, res);
                if updated {
                    crate::ui::sidebar::leave_hidden_chat(root);
                    refresh_chats(root);
                    if moved { root.reveal_selected_chat(); }
                }
                hint
            })
        }
        C::ForkChat { chat_id } => {
            let source_id = chat_id.clone();
            let generation = root.app.conn.daemon_generation;
            super::spawn_job(root, client, move |c| chat::fork(c, &source_id), move |root, result| {
                if root.app.conn.daemon_generation != generation {
                    return UiHint::None;
                }
                match result {
                    Ok(response) => {
                        let forked = response.chat;
                        let forked_id = forked.id.clone();
                        let forked_branch = forked.active_branch_id.clone();
                        let is_temp = forked.temporary;
                        if is_temp {
                            root.app.nav.temporary = true;
                            root.app.nav.temporary_reference_memory = forked.reference_memory;
                            root.app.nav.project_id = None;
                            root.app.nav.unassigned_only = true;
                            root.app.chat.select(Some(forked_id.clone()), Some(forked_branch));
                            root.app.chat.stale = true;
                            if !root.app.chats.iter().any(|c| c.id == forked_id) {
                                root.app.chats.push(forked);
                            }
                        } else {
                            let same_scope = root.app.nav.project_id == forked.project_id
                                || (root.app.nav.project_id.is_none() && !root.app.nav.unassigned_only);
                            if same_scope {
                                root.app.chats.insert(0, forked.clone());
                                crate::app::sidebar_order::order(&mut root.app.chats);
                            }
                            root.app.nav.temporary = false;
                            root.app.nav.project_id.clone_from(&forked.project_id);
                            root.app.nav.unassigned_only = forked.project_id.is_none();
                            root.app.chat.select(Some(forked_id), Some(forked_branch));
                            root.app.chat.stale = true;
                            refresh_chats(root);
                        }
                        super::sync_selection(root);
                        root.app.toast(ToastKind::Success, "已分叉为新对话");
                        UiHint::Instant
                    }
                    Err(e) => {
                        root.app.toast(ToastKind::Warning, format!("分叉失败：{}", e.user_message()));
                        UiHint::None
                    }
                }
            });
        }
        C::DeleteChat { chat_id } => {
            if root.app.chat_write_busy(&chat_id, crate::app::state::ChatWrite::Meta) {
                root.app.toast(ToastKind::Info, "该会话正在更新元信息，请稍候");
                return;
            }
            let key = (chat_id.clone(), crate::app::state::ChatWrite::Tree);
            let Some(pending) = root.app.begin_chat_write(&key) else {
                root.app.toast(ToastKind::Info, "上次会话操作仍在处理中");
                return;
            };
            super::spawn_job(root, client, move |c| {
                let response = chat::delete(c, &chat_id)?;
                if response.id != chat_id || !response.deleted {
                    return Err(ApiError::Invalid("删除会话回执不匹配".into()));
                }
                Ok(response)
            }, move |root, result| {
                let same = root.app.finish_chat_write(&key, pending.operation);
                if !same || !pending.current(&root.app.conn) {
                    return UiHint::None;
                }
                if let Ok(deleted) = &result {
                    crate::ui::chat_window::close_for_chat(root, &deleted.id);
                    super::drafts::forget_chat(root, &deleted.id);
                    root.app.forget_chat_writes(&deleted.id);
                }
                let deleted = result.is_ok();
                let hint = apply::chat_deleted(&mut root.app, result);
                if deleted {
                    super::sync_selection(root);
                    refresh_chats(root);
                }
                hint
            })
        }
        _ => unreachable!("only navigation commands are routed here"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{Chat, Project};

    fn project(id: &str) -> ProjectsResponse {
        ProjectsResponse {
            projects: vec![Project {
                project_kind: Default::default(), instructions: String::new(), id: id.into(), name: id.into(), description: String::new(),
                workspace_mode: Default::default(), workspace_path: None,
                permission_tier: Default::default(), capability_policy: Default::default(),
                pinned: false, archived: false, created_at_ms: 0, updated_at_ms: 0,
            }],
        }
    }

    fn chat(id: &str, project_id: Option<&str>) -> Chat {
        Chat {
            temporary: false, reference_memory: true, id: id.into(), project_id: project_id.map(str::to_owned), title: id.into(),
            title_locked: false, pinned: false, archived: false, starred: false,
            do_not_remember: false, active_branch_id: "main".into(),
            active_leaf_node_id: None, memory_snapshot_version: 0, memory_snapshot_json: None,
            reasoning_effort: None, execution_tier: Default::default(),
            external_source: None, external_id: None, metadata: serde_json::json!({}),
            created_at_ms: 0, updated_at_ms: 0, last_message_at_ms: 0,
        }
    }

    #[test]
    fn switching_work_projects_invalidates_requests_and_parks_steering() {
        use crate::app::work::Request;
        let mut root = Root::new();
        select_project(&mut root, "chat-project".into());
        assert!(matches!(root.app.load_works_command(), Command::LoadWorks {
            project_id: None, parent_chat_id: None
        }));
        root.app.nav.screen = crate::app::Screen::Work;
        for id in ["a", "b"] {
            let mut p = project(id).projects.pop().unwrap();
            p.project_kind = crate::api::dto::ProjectKind::Work;
            root.app.projects.push(p);
        }
        let switch = |root: &mut Root, id: &str| {
            crate::ui::shell::select_work_scope(root, Some(id.into()), true);
            assert_eq!(root.app.nav.project_id.as_deref(), Some("chat-project"));
        };
        switch(&mut root, "a");
        root.app.works.select("w".into());
        root.bind_injection();
        root.ui.inject_message = rune::TextEdit::new("留在项目 A");
        let stale = root.app.works.begin_scoped(Request::List, Some("a"), None, true, None).unwrap();
        let stale_diff = root.app.works.begin_scoped(Request::Diff, Some("a"), None, true, Some("w")).unwrap();
        switch(&mut root, "b");
        assert!(root.app.works.selected.is_none() && root.ui.inject_message.text.is_empty());
        assert!(!root.app.works.loading && !root.app.works.diff_loading);
        assert!(matches!(root.app.load_works_command(), Command::LoadWorks {
            project_id: Some(p), parent_chat_id: None
        } if p == "b"));
        root.app.works.select("w".into());
        root.bind_injection();
        assert!(root.ui.inject_message.text.is_empty());
        switch(&mut root, "a");
        root.app.works.select("w".into());
        root.bind_injection();
        assert_eq!(root.ui.inject_message.text, "留在项目 A");
        let now = root.app.works.begin_scoped(Request::List, Some("a"), None, true, None).unwrap();
        assert!(now.current(&root.app));
        assert!(!stale.current(&root.app) && !stale_diff.current(&root.app));
        assert!(stale.apply(&mut root.app, Err(ApiError::Http { status: 401, body: String::new() }), apply::works).is_none());
        assert!(root.app.works.loading && root.app.toasts.is_empty());
    }

    #[test]
    fn opening_the_app_preserves_unassigned_chats_until_a_project_is_selected() {
        for global_first in [false, true] {
            let mut app = AppState::new();
            let projects = ProjectList::start(&mut app);
            let global = ChatList::start(&mut app, None);
            let page = || Ok(ChatPage { next_after_id: None, legacy_partial: false, chats: vec![chat("other", None)] });
            if global_first {
                assert_eq!(global.finish(&mut app, page()), UiHint::Instant);
            }
            assert_eq!(projects.finish(&mut app, Ok(project("a"))), UiHint::Instant);
            assert!(app.nav.project_id.is_none() && app.nav.unassigned_only);
            if !global_first {
                assert_eq!(global.finish(&mut app, page()), UiHint::Instant);
            }
            assert_eq!(app.chats[0].id, "other");
            app.nav.project_id = Some("a".into());
            app.nav.unassigned_only = false;
            let scoped = ChatList::start(&mut app, Some("a".into()));
            let local = chat("local", Some("a"));
            scoped.finish(&mut app, Ok(ChatPage { next_after_id: None, legacy_partial: false, chats: vec![local.clone()] }));
            global.finish(&mut app, Err(ApiError::Http { status: 401, body: String::new() }));
            assert_eq!(app.chats, [local]);
            assert!(app.toasts.is_empty());
        }
    }

    #[test]
    fn a_projectless_creation_keeps_selection_even_if_the_project_list_arrives_first() {
        for projects_first in [false, true] {
            let mut root = Root::new();
            let projects = ProjectList::start(&mut root.app);
            let create = Creation::start(&mut root.app);
            if projects_first {
                assert_eq!(projects.finish(&mut root.app, Ok(project("a"))), UiHint::Instant);
            }
            assert!(create.current(&root.app));
            apply::chat_created(&mut root.app, Ok(crate::api::dto::ChatResponse { chat: chat("free", None) }));
            super::super::sync_selection(&mut root);
            if !projects_first {
                assert_eq!(projects.finish(&mut root.app, Ok(project("a"))), UiHint::Instant);
            }
            assert!(root.app.nav.project_id.is_none());
            assert_eq!(root.app.projects[0].id, "a");
            assert_eq!(root.app.chat.chat_id.as_deref(), Some("free"));
            assert_eq!(root.app.draft_owner, Some(("free".into(), "main".into())));
            let reconnect = ProjectList::start(&mut root.app);
            assert_eq!(reconnect.finish(&mut root.app, Ok(project("b"))), UiHint::Instant);
            assert!(root.app.nav.project_id.is_none());
        }
    }

    #[test]
    fn delayed_project_creation_refresh_cannot_preempt_a_later_projectless_chat() {
        let mut app = AppState::new();
        let initial = ProjectList::start(&mut app);
        let old_project = Creation::start(&mut app);
        let chat = Creation::start(&mut app);
        assert!(!old_project.current(&app));
        let refresh = ProjectList::start(&mut app);
        assert_eq!(refresh.finish(&mut app, Ok(project("new"))), UiHint::Instant);
        assert_eq!(initial.finish(&mut app, Ok(project("old"))), UiHint::None);
        assert_eq!(app.projects[0].id, "new");
        assert!(chat.current(&app));
    }

    #[test]
    fn manual_selection_wins_over_old_list_errors() {
        let mut app = AppState::new();
        let projects = ProjectList::start(&mut app);
        app.chat.select(Some("opened".into()), Some("main".into()));
        assert_eq!(projects.finish(&mut app, Ok(project("a"))), UiHint::Instant);
        assert_eq!(app.chat.chat_id.as_deref(), Some("opened"));
        assert!(app.nav.project_id.is_none());
        let old = ProjectList::start(&mut app);
        let new = ProjectList::start(&mut app);
        new.finish(&mut app, Ok(project("b")));
        let rejected = ApiError::Http { status: 401, body: String::new() };
        assert_eq!(old.finish(&mut app, Err(rejected)), UiHint::None);
        assert_eq!(app.projects[0].id, "b");
        assert!(app.toasts.is_empty());
        assert_ne!(app.conn.phase, ConnPhase::Unauthorized);
    }

    #[test]
    fn older_project_lists_and_creations_cannot_steal_an_aba_selection() {
        let mut root = Root::new();
        let app = &mut root.app;
        app.nav.project_id = Some("a".into());
        app.chat.select(Some("x".into()), None);
        let old = ChatList::start(app, Some("a".into()));
        let create = Creation::start(app);
        app.nav.project_id = Some("b".into());
        ChatList::start(app, Some("b".into()));
        app.chat.select(Some("y".into()), None);
        app.nav.project_id = Some("a".into());
        let new = ChatList::start(app, Some("a".into()));
        app.chat.select(Some("x".into()), None);
        assert!(!create.current(app));
        let first = Creation::start(app);
        let last = Creation::start(app);
        assert!(!first.current(app) && last.current(app));
        let error = ApiError::Http { status:401, body:String::new() };
        old.finish(app, Err(error));
        assert!(app.toasts.is_empty());
        assert_eq!(new.finish(app, Ok(ChatPage { next_after_id: None, legacy_partial: false, chats:vec![] })), UiHint::Instant);
    }
}
