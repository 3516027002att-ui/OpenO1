//! Project and chat navigation. A write can finish after the user moves
//! away. Its response may refresh a list, but cannot take over the selection.

use crate::api::dto::{ChatResponse, ChatsResponse, ProjectsResponse};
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

fn refresh_chats(root: &mut Root) {
    super::dispatch(root, Command::LoadChats {
        project_id: root.app.nav.project_id.clone(),
        include_archived: root.app.nav.include_archived,
    });
}

struct ProjectList {
    generation: u64,
    // Only the initial list may choose a default. A user can create or
    // select a projectless chat while this request is still outstanding.
    default_for: Option<(u64, u64)>,
}

impl ProjectList {
    fn start(app: &mut AppState, select_default: bool) -> Self {
        app.project_list_generation = app.project_list_generation.wrapping_add(1);
        Self {
            generation: app.project_list_generation,
            default_for: (select_default && app.nav.project_id.is_none() && app.chat.chat_id.is_none())
                .then_some((app.create_generation, app.chat.generation)),
        }
    }

    fn finish(&self, app: &mut AppState, result: Result<ProjectsResponse, ApiError>) -> (UiHint, bool) {
        if self.generation != app.project_list_generation { return (UiHint::None, false); }
        let select_default = self.default_for == Some((app.create_generation, app.chat.generation))
            && app.nav.project_id.is_none();
        let hint = apply::projects(app, result, select_default);
        (hint, select_default && app.nav.project_id.is_some())
    }
}

fn load_projects(root: &mut Root, client: Client, include_archived: bool, select_default: bool) {
    if root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some() {
        root.app.conn.bootstrap_pending = true;
        return;
    }
    let ticket = ProjectList::start(&mut root.app, select_default);
    super::root_job(root, client,
        move |c| projects::list(c, include_archived),
        move |root, result| {
            let (hint, selected) = ticket.finish(&mut root.app, result);
            // The global page is capped across all projects. Filtering it
            // locally can hide every chat from the selected project.
            if selected {
                super::sync_selection(root);
                refresh_chats(root);
            }
            hint
        })
}

#[derive(Clone)]
struct ChatList {
    generation: u64,
    project: Option<String>,
}

impl ChatList {
    fn start(app: &mut AppState, project: Option<String>) -> Self {
        app.chat_list_generation = app.chat_list_generation.wrapping_add(1);
        Self { generation: app.chat_list_generation, project }
    }

    fn finish(&self, app: &mut AppState, result: Result<ChatsResponse,ApiError>) -> UiHint {
        if self.generation != app.chat_list_generation || self.project != app.nav.project_id {
            return UiHint::None;
        }
        apply::chats(app, result.and_then(|res| {
            if self.project.is_some() && res.chats.iter().any(|chat| chat.project_id != self.project) {
                Err(ApiError::Invalid("返回的会话不属于请求的项目".into()))
            } else { Ok(res) }
        }))
    }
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

    fn finish_chat(&self, root: &mut Root, result: Result<ChatResponse, ApiError>) -> UiHint {
        if !self.current(&root.app) {
            if result.is_ok() && root.app.nav.project_id == self.project {
                refresh_chats(root);
            }
            return UiHint::None;
        }
        let created = result.is_ok();
        let hint = apply::chat_created(&mut root.app, result);
        if created {
            super::sync_selection(root);
            refresh_chats(root);
        }
        hint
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
        C::LoadProjects { include_archived } => load_projects(root, client, include_archived, true),
        C::CreateProject { req } => {
            if root.app.create_project_busy() {
                root.app.toast(ToastKind::Info, "正在创建项目，请稍候");
                return;
            }
            let submitted_name = req.name.trim().to_owned();
            let submitted_ws = req.workspace_path.clone().unwrap_or_default();
            let ticket = Creation::start(&mut root.app);
            let daemon = crate::app::state::DaemonIdentity::capture(&root.app);
            let idem = root.app.next_idempotency_key();
            root.app.create_project_pending = true;
            root.app.create_project_daemon = Some(daemon.clone());
            root.app.pending_project_name = Some(submitted_name.clone());
            super::root_job(root, client, move |c| {
                let response = projects::create(c, &req, &idem)?;
                if response.project.id.is_empty() || req.id.as_ref().is_some_and(|id| id != &response.project.id) {
                    return Err(ApiError::Invalid("新项目的标识不匹配".into()));
                }
                Ok(response)
            }, move |root, res| {
                let same_daemon = daemon.same_daemon(&root.app);
                if same_daemon {
                    root.app.create_project_pending = false;
                    root.app.create_project_daemon = None;
                    root.app.pending_project_name = None;
                }
                let created = res.is_ok();
                let mut hint = UiHint::None;
                if created {
                    if root.ui.new_project_name.text.trim() == submitted_name {
                        root.ui.new_project_name = rune::TextEdit::new("");
                    }
                    if root.ui.new_project_workspace.text.trim() == submitted_ws {
                        root.ui.new_project_workspace = rune::TextEdit::new("");
                        root.ui.new_project_options_open = false;
                    }
                }
                if ticket.current(&root.app) {
                    hint = apply::project_created(&mut root.app, res);
                    if created {
                        root.app.chat.select(None, None);
                        super::sync_selection(root);
                        refresh_chats(root);
                    }
                } else if let Err(err) = res && same_daemon {
                    // Always surface creation errors even if the user navigated away.
                    root.app.toast(ToastKind::Error, format!("创建项目失败：{}", err.user_message()));
                }
                if created && let Some(client) = root.app.client().cloned() {
                    let include_archived = root.app.nav.include_archived;
                    // A superseded creation can refresh the list, but a
                    // later projectless CreateChat still owns the selection.
                    load_projects(root, client, include_archived, false);
                }
                hint
            })
        }
        C::UpdateProject { project_id, req } => {
            let Some(pending) = root.app.begin_project_write(&project_id) else {
                root.app.toast(ToastKind::Info, "上次项目操作仍在处理中");
                return;
            };
            let op = pending.operation;
            let pid = project_id.clone();
            super::root_job(root, client, move |c| {
                let response = projects::update(c, &project_id, &req)?;
                if response.project.id != project_id {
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
                    let include_archived = root.app.nav.include_archived;
                    if let Some(client) = root.app.client().cloned() {
                        load_projects(root, client, include_archived, false);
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
            super::root_job(root, client, move |c| {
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
                    super::sync_selection(root);
                    refresh_chats(root);
                    let include_archived = root.app.nav.include_archived;
                    if let Some(client) = root.app.client().cloned() {
                        load_projects(root, client, include_archived, false);
                    }
                }
                hint
            })
        }
        C::LoadChats { project_id, include_archived } => {
            let ticket = ChatList::start(&mut root.app, project_id.clone());
            super::job(root, client,
                move |c| chat::list(c, project_id.as_deref(), include_archived),
                move |app, result| ticket.finish(app, result))
        }
        C::CreateChat { req, idem } => {
            if req.project_id != root.app.nav.project_id { return; }
            let ticket = Creation::start(&mut root.app);
            super::root_job(root, client, move |c| {
                let response = chat::create(c, &req, &idem)?;
                if response.chat.project_id != req.project_id || response.chat.id.is_empty()
                    || response.chat.active_branch_id.is_empty()
                    || req.id.as_ref().is_some_and(|id| id != &response.chat.id) {
                    return Err(ApiError::Invalid("新会话的标识或项目不匹配".into()));
                }
                Ok(response)
            }, move |root, result| ticket.finish_chat(root, result))
        }
        C::UpdateChat { chat_id, req } => {
            if root.app.chat_write_busy(&chat_id, crate::app::state::ChatWrite::Tree) {
                root.app.toast(ToastKind::Info, "该会话正在执行删除或树变更，请稍候");
                return;
            }
            let key = (chat_id.clone(), crate::app::state::ChatWrite::Meta);
            let Some(pending) = root.app.begin_chat_write(&key) else {
                root.app.toast(ToastKind::Info, "上次会话操作仍在处理中");
                return;
            };
            super::root_job(root, client, move |c| {
                let response = chat::update(c, &chat_id, &req)?;
                if response.chat.id != chat_id { return Err(ApiError::Invalid("会话更新回执不匹配".into())); }
                Ok(response)
            }, move |root, res| {
                let same = root.app.finish_chat_write(&key, pending.operation);
                if !same || !pending.current(&root.app.conn) {
                    return UiHint::None;
                }
                let updated = res.is_ok();
                let hint = apply::chat_updated(&mut root.app, res);
                if updated { refresh_chats(root); }
                hint
            })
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
            super::root_job(root, client, move |c| {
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
                id: id.into(), name: id.into(), description: String::new(),
                workspace_mode: Default::default(), workspace_path: None,
                permission_tier: Default::default(), capability_policy: Default::default(),
                pinned: false, archived: false, created_at_ms: 0, updated_at_ms: 0,
            }],
        }
    }

    fn chat(id: &str, project_id: Option<&str>) -> Chat {
        Chat {
            id: id.into(), project_id: project_id.map(str::to_owned), title: id.into(),
            title_locked: false, pinned: false, archived: false, starred: false,
            do_not_remember: false, active_branch_id: "main".into(),
            active_leaf_node_id: None, memory_snapshot_version: 0, memory_snapshot_json: None,
            reasoning_effort: None, execution_tier: Default::default(),
            external_source: None, external_id: None, metadata: serde_json::json!({}),
            created_at_ms: 0, updated_at_ms: 0, last_message_at_ms: 0,
        }
    }

    #[test]
    fn switching_projects_without_a_chat_invalidates_work_requests_and_parks_steering() {
        use crate::app::work::Request;
        let mut root = Root::new();
        select_project(&mut root, "a".into());
        root.app.works.select("w".into());
        root.bind_injection();
        root.ui.inject_message = rune::TextEdit::new("留在项目 A");
        let stale = root.app.works.begin(Request::List, Some("a"), None, None).unwrap();
        let stale_diff = root.app.works.begin(Request::Diff, Some("a"), None, Some("w")).unwrap();
        select_project(&mut root, "b".into());
        assert!(root.app.works.selected.is_none() && root.ui.inject_message.text.is_empty());
        assert!(!root.app.works.loading && !root.app.works.diff_loading);
        assert!(matches!(root.app.load_works_command(), Command::LoadWorks {
            project_id: Some(p), parent_chat_id: None
        } if p == "b"));
        root.app.works.select("w".into());
        root.bind_injection();
        assert!(root.ui.inject_message.text.is_empty());
        select_project(&mut root, "a".into());
        root.app.works.select("w".into());
        root.bind_injection();
        assert_eq!(root.ui.inject_message.text, "留在项目 A");
        let now = root.app.works.begin(Request::List, Some("a"), None, None).unwrap();
        assert!(now.current(&root.app));
        assert!(!stale.current(&root.app) && !stale_diff.current(&root.app));
        assert!(stale.apply(&mut root.app, Err(ApiError::Http { status: 401, body: String::new() }), apply::works).is_none());
        assert!(root.app.works.loading && root.app.toasts.is_empty());
    }

    #[test]
    fn initial_project_selection_replaces_the_global_chat_page_in_either_reply_order() {
        for global_first in [false, true] {
            let mut app = AppState::new();
            let projects = ProjectList::start(&mut app, true);
            let global = ChatList::start(&mut app, None);
            let page = || Ok(ChatsResponse { chats: vec![chat("other", Some("b"))] });
            if global_first {
                assert_eq!(global.finish(&mut app, page()), UiHint::Instant);
            }
            assert_eq!(projects.finish(&mut app, Ok(project("a"))), (UiHint::Instant, true));
            assert_eq!(app.nav.project_id.as_deref(), Some("a"));
            if !global_first {
                assert_eq!(global.finish(&mut app, page()), UiHint::None);
                assert!(app.chats.is_empty());
            }
            let scoped = ChatList::start(&mut app, Some("a".into()));
            let local = chat("local", Some("a"));
            scoped.finish(&mut app, Ok(ChatsResponse { chats: vec![local.clone()] }));
            global.finish(&mut app, Err(ApiError::Http { status: 401, body: String::new() }));
            assert_eq!(app.chats, [local]);
            assert!(app.toasts.is_empty());
        }
    }

    #[test]
    fn a_projectless_creation_keeps_selection_even_if_the_project_list_arrives_first() {
        for projects_first in [false, true] {
            let mut root = Root::new();
            let projects = ProjectList::start(&mut root.app, true);
            let create = Creation::start(&mut root.app);
            if projects_first {
                assert_eq!(projects.finish(&mut root.app, Ok(project("a"))), (UiHint::Instant, false));
            }
            assert!(create.current(&root.app));
            create.finish_chat(&mut root, Ok(ChatResponse { chat: chat("free", None) }));
            if !projects_first {
                assert_eq!(projects.finish(&mut root.app, Ok(project("a"))), (UiHint::Instant, false));
            }
            assert!(root.app.nav.project_id.is_none());
            assert_eq!(root.app.projects[0].id, "a");
            assert_eq!(root.app.chat.chat_id.as_deref(), Some("free"));
            assert_eq!(root.app.draft_owner, Some(("free".into(), "main".into())));
            let reconnect = ProjectList::start(&mut root.app, true);
            assert_eq!(reconnect.finish(&mut root.app, Ok(project("b"))), (UiHint::Instant, false));
            assert!(root.app.nav.project_id.is_none());
        }
    }

    #[test]
    fn delayed_project_creation_refresh_cannot_preempt_a_later_projectless_chat() {
        let mut app = AppState::new();
        let initial = ProjectList::start(&mut app, true);
        let old_project = Creation::start(&mut app);
        let chat = Creation::start(&mut app);
        assert!(!old_project.current(&app));
        let refresh = ProjectList::start(&mut app, false);
        assert_eq!(refresh.finish(&mut app, Ok(project("new"))), (UiHint::Instant, false));
        assert_eq!(initial.finish(&mut app, Ok(project("old"))), (UiHint::None, false));
        assert_eq!(app.projects[0].id, "new");
        assert!(chat.current(&app));
    }

    #[test]
    fn manual_selection_wins_over_default_and_old_list_errors() {
        let mut app = AppState::new();
        let projects = ProjectList::start(&mut app, true);
        app.chat.select(Some("opened".into()), Some("main".into()));
        assert_eq!(projects.finish(&mut app, Ok(project("a"))), (UiHint::Instant, false));
        assert_eq!(app.chat.chat_id.as_deref(), Some("opened"));
        assert!(app.nav.project_id.is_none());
        let old = ProjectList::start(&mut app, true);
        let new = ProjectList::start(&mut app, true);
        new.finish(&mut app, Ok(project("b")));
        let rejected = ApiError::Http { status: 401, body: String::new() };
        assert_eq!(old.finish(&mut app, Err(rejected)), (UiHint::None, false));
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
        assert_eq!(new.finish(app, Ok(ChatsResponse { chats:vec![] })), UiHint::Instant);
    }
}
