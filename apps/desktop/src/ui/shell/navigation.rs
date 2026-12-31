//! A small per-window history of destinations. Never store Chat DTOs, drafts
//! or credentials here. A changed daemon invalidates the entire history.
use crate::api::dto::{Chat, ProjectKind};
use crate::app::state::SettingsTab;
use crate::app::{Command, RightTab, Screen, ToastKind, UiHint};
use crate::ui::{Root, adapter, sidebar, transcript, workdesk};
use rune::Tx;
use std::collections::VecDeque;

#[derive(Clone, PartialEq, Eq)]
struct Place {
    screen: Screen,
    settings_tab: SettingsTab,
    project: Option<String>,
    unassigned: bool,
    chat: Option<String>,
    work_project_only: bool,
    work_project: Option<String>,
    task: Option<String>,
    panel: Option<RightTab>,
}

impl Place {
    fn capture(root: &Root) -> Self {
        if let Some(target) = pending_chat(root) {
            return target.clone();
        }
        let nav = &root.app.nav;
        Self {
            screen: nav.screen,
            settings_tab: nav.settings_tab,
            project: nav.project_id.clone(),
            unassigned: nav.unassigned_only,
            chat: root.app.chat.chat_id.clone(),
            work_project_only: nav.work_scope_project_only,
            work_project: nav.work_project_id.clone(),
            task: workdesk::in_conversation(root).then(|| root.app.works.selected.clone()).flatten(),
            panel: (!root.app.prefs.right_collapsed).then_some(nav.right_tab),
        }
    }
}

#[derive(Default)]
pub(super) struct History {
    past: VecDeque<Place>,
    next: Vec<Place>,
    epoch: u64,
    waiting: Option<Restore>,
    reveal: Option<Reveal>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Reveal {
    daemon: u64,
    navigation: u64,
    selection: u64,
}

impl Reveal {
    fn current(root: &Root) -> Self {
        Self {
            daemon: root.app.conn.daemon_generation,
            navigation: root.ui.shell.navigation_id,
            selection: root.app.chat.generation,
        }
    }
}

impl Root {
    /// A direct lookup and page one may finish in either order. Reveal once
    /// after both have settled, then leave subsequent scrolling to the user.
    pub(in crate::ui) fn reveal_selected_chat(&mut self) {
        if self.app.nav.screen != Screen::Chat || self.app.chat.chat_id.is_none() {
            return;
        }
        self.ui.shell.history.reveal = Some(Reveal::current(self));
        self.flush_chat_reveal();
    }

    pub(in crate::ui) fn flush_chat_reveal(&mut self) {
        if self.app.nav.chats_loading {
            return;
        }
        let Some(ticket) = self.ui.shell.history.reveal.take() else {
            return;
        };
        let Some(handle) = &self.ui.handle else {
            return;
        };
        handle.update(move |root, tx| {
            let nav = &root.app.nav;
            if ticket != Reveal::current(root)
                || nav.screen != Screen::Chat
                || nav.temporary
                || root.ui.shell.searching
                || root.app.prefs.sidebar_collapsed
            {
                return;
            }
            let Some(chat) = root.app.active_chat() else {
                return;
            };
            if !chat.temporary
                && (nav.include_archived || !chat.archived)
                && (!nav.unassigned_only || chat.project_id.is_none())
                && (nav.project_id.is_none() || nav.project_id == chat.project_id)
            {
                tx.scroll_into_view_in("sidebar-scroll", format!("chat-{}", chat.id));
            }
        });
    }
}

struct Restore {
    request: u64,
    stream: u64,
    resync: u64,
    selection: u64,
    target: Place,
}

impl History {
    pub(super) fn can_travel(&self, forward: bool, epoch: u64) -> bool {
        self.epoch == epoch
            && if forward {
                !self.next.is_empty()
            } else {
                !self.past.is_empty()
            }
    }
    fn push(&mut self, place: Place) {
        if self.past.back() != Some(&place) {
            if self.past.len() == 64 {
                self.past.pop_front();
            }
            self.past.push_back(place);
        }
    }
}

fn dismiss(root: &mut Root) {
    root.app.library.action = None;
    root.ui.shell.navigation_id = root.ui.shell.navigation_id.wrapping_add(1);
    root.ui.shell.history.reveal = None;
    root.ui.shell.menu = None;
    root.ui.tree_modal_open = false;
    root.ui.screenshot_menu_open = false;
    root.ui.compose.dismiss();
    root.ui.workspace.dismiss();
    sidebar::close_actions(root);
}

pub(crate) fn remember(root: &mut Root) {
    dismiss(root);
    let place = Place::capture(root);
    let epoch = root.app.conn.daemon_generation;
    let history = &mut root.ui.shell.history;
    if history.epoch != epoch {
        *history = History {
            epoch,
            ..Default::default()
        };
    }
    if !root.app.nav.temporary {
        history.push(place);
    }
    history.next.clear();
    history.waiting = None;
}

fn pending_chat(root: &Root) -> Option<&Place> {
    let history = &root.ui.shell.history;
    let pending = history.waiting.as_ref()?;
    let app = &root.app;
    (history.epoch == app.conn.daemon_generation
        && pending.stream == app.conn.stream_generation
        && pending.resync == app.conn.resync_generation
        && pending.selection == app.chat.generation
        && !app.nav.temporary
        && pending.target.project == app.nav.project_id
        && pending.target.unassigned == app.nav.unassigned_only)
        .then_some(&pending.target)
}

pub(crate) fn restoring_chat(root: &Root) -> bool {
    pending_chat(root).is_some()
}

fn screen(root: &mut Root, destination: Screen) {
    switch_screen(root, destination, None);
}

fn switch_screen(root: &mut Root, destination: Screen, restored_scope: Option<bool>) {
    let previous = root.app.nav.screen;
    if previous != destination {
        root.ui.pending_quote = None;
        crate::ui::editor::stop_preview(root);
    }
    root.app.nav.screen = destination;
    if matches!(destination, Screen::Chat | Screen::Work) && previous != destination {
        root.ui.shell.searching = false;
        root.ui.shell.project_form = false;
        root.ui.shell.projects_folded = false;
        // History already knows whether this was a child of a Chat. Binding
        // first to the generic Work scope would discard its offline detail,
        // pending input and live-only reasoning, then invalidate reads twice.
        root.app.nav.work_scope_project_only = restored_scope.unwrap_or(destination == Screen::Work);
        adapter::sync_selection(root);
    }
    if !workdesk::online(root) {
        return;
    }
    match destination {
        Screen::Library => {
            if root.app.health.as_ref().is_none_or(|h| h.artifact_library)
                && !root.app.library.loading
            {
                root.app.library.query = root.ui.library_query.text.trim().to_owned();
                adapter::dispatch(root, Command::LoadLibrary { reset: true });
            }
        }
        Screen::Settings => {
            refresh_settings_tab(root, root.app.nav.settings_tab);
        }
        Screen::Work => workdesk::reload(root),
        _ => {}
    }
}

fn refresh_settings_tab(root: &mut Root, tab: SettingsTab) {
    if !workdesk::online(root) {
        return;
    }
    match tab {
        SettingsTab::General => {
            crate::ui::settings_view::refresh_max_agents(root);
            crate::ui::settings_view::refresh_storage_policy(root);
        }
        SettingsTab::Models => {
            adapter::dispatch(root, Command::LoadProviders);
            adapter::dispatch(root, Command::LoadBindings);
            adapter::dispatch(root, Command::LoadSettings);
        }
        SettingsTab::Memory => {
            if !root.app.memory.loading {
                adapter::dispatch(
                    root,
                    Command::LoadMemories {
                        layer: None,
                        status: None,
                    },
                );
            }
        }
        SettingsTab::Shortcuts => {}
    }
}

pub(crate) fn go_settings(root: &mut Root, tab: SettingsTab, tx: &mut Tx) {
    if root.app.nav.screen == Screen::Settings {
        dismiss(root);
        if root.app.nav.settings_tab != tab {
            remember(root);
            root.app.nav.settings_tab = tab;
        }
        refresh_settings_tab(root, tab);
        tx.animated();
        return;
    }
    if !root.app.prefs.right_collapsed {
        tx.read_layout("panes", |root: &mut Root, rect, _| {
            if !root.app.prefs.right_collapsed
                && rect.is_some_and(|r| r[2] < crate::ui::tokens::PANEL_FOCUS_BELOW)
            {
                toggle_right(root);
            }
        });
    }
    transcript::bookmark(root, tx);
    remember(root);
    root.app.nav.settings_tab = tab;
    screen(root, Screen::Settings);
    tx.animated();
}

pub(crate) fn go(root: &mut Root, destination: Screen, tx: &mut Tx) {
    if !root.app.prefs.right_collapsed {
        tx.read_layout("panes", |root: &mut Root, rect, _| {
            if !root.app.prefs.right_collapsed
                && rect.is_some_and(|r| r[2] < crate::ui::tokens::PANEL_FOCUS_BELOW)
            {
                toggle_right(root);
            }
        });
    }
    if root.app.nav.screen == destination {
        dismiss(root);
        return;
    }
    transcript::bookmark(root, tx);
    remember(root);
    screen(root, destination);
    tx.animated();
}

pub(crate) fn temporary_chat(root: &mut Root) {
    crate::ui::editor::stop_preview(root);
    if root.app.nav.temporary {
        new_chat(root);
        return;
    }
    remember(root);
    root.ui.shell.searching = false;
    root.ui.find_open = false;
    root.app.prefs.right_collapsed = true;
    if root.app.nav.project_id.is_some() {
        adapter::select_project_unassigned(root);
    }
    root.app.chat.select(None, None);
    root.app.nav.temporary_serial = root.app.nav.temporary_serial.wrapping_add(1);
    root.app.nav.temporary = true;
    root.app.nav.temporary_reference_memory = false;
    root.app.nav.work_scope_project_only = false;
    root.app.nav.screen = Screen::Chat;
    adapter::sync_selection(root);
}

pub(crate) fn new_chat(root: &mut Root) {
    crate::ui::editor::stop_preview(root);
    adapter::end_temporary(root);
    root.app.nav.work_scope_project_only = false;
    if root.app.has_chat_surface() || root.app.nav.screen != Screen::Chat {
        remember(root);
    } else {
        dismiss(root);
    }
    root.ui.shell.history.waiting = None;
    root.ui.find_open = false;
    root.app.prefs.right_collapsed = true;
    adapter::new_chat(root);
}

pub(crate) fn new_work(root: &mut Root, tx: &mut Tx) {
    crate::ui::editor::stop_preview(root);
    if workdesk::in_conversation(root) {
        remember(root);
        root.ui.workspace.conversation = false;
        root.ui.workspace.list_for = Some(root.app.works.selection_generation());
        tx.animated();
    } else {
        go(root, Screen::Work, tx);
    }
    root.app.prefs.right_collapsed = true;
    tx.scroll_to_instant("work-home", 0.0, 0.0);
    tx.focus_when_shown("new-work-prompt", false);
}

pub(crate) fn open_chat(root: &mut Root, id: &str) {
    if root.app.chat.chat_id.as_deref() == Some(id) {
        root.ui.shell.searching = false;
        if root.app.nav.screen != Screen::Chat {
            remember(root);
            screen(root, Screen::Chat);
        } else {
            dismiss(root);
        }
        return;
    }
    if !root.app.visible_chats().iter().any(|chat| chat.id == id) {
        return;
    }
    adapter::end_temporary(root);
    remember(root);
    root.ui.find_open = false;
    root.ui.shell.searching = false;
    root.app.nav.work_scope_project_only = false;
    let project = root
        .app
        .visible_chats()
        .iter()
        .find(|c| c.id == id)
        .and_then(|c| c.project_id.clone());
    let changed = root.app.nav.project_id != project;
    if changed {
        root.app.nav.unassigned_only = project.is_none();
        root.app.nav.project_id = project;
        root.ui.shell.projects_folded = false;
    }
    adapter::select_chat(root, id.to_owned());
    if changed {
        adapter::dispatch(
            root,
            Command::LoadChats {
                project_id: root.app.nav.project_id.clone(),
                include_archived: root.app.nav.include_archived,
            },
        );
    }
}

fn scope(root: &mut Root, project: Option<String>, unassigned: bool) {
    match project {
        Some(id) => adapter::select_project(root, id),
        None if unassigned => adapter::select_project_unassigned(root),
        None => adapter::select_project_all(root),
    }
}

pub(crate) fn select_scope(root: &mut Root, project: Option<String>, unassigned: bool) {
    if root.app.nav.screen == Screen::Work {
        select_work_scope(root, project, true);
        return;
    }
    adapter::end_temporary(root);
    if root.app.nav.project_id == project
        && root.app.nav.unassigned_only == unassigned
        && root.app.nav.screen == Screen::Chat
    {
        dismiss(root);
        return;
    }
    remember(root);
    root.app.nav.work_scope_project_only = false;
    root.ui.find_open = false;
    root.ui.shell.searching = false;
    scope(root, project, unassigned);
    screen(root, Screen::Chat);
}

/// Work project selection never overwrites the Chat draft or its parent project.
pub(crate) fn select_work_scope(root: &mut Root, project: Option<String>, project_only: bool) {
    if !project_only && (root.app.chat.chat_id.is_none() || root.app.nav.temporary) {
        return;
    }
    if let Some(id) = project.as_ref()
        && !root
            .app
            .visible_projects()
            .iter()
            .any(|p| &p.id == id && p.project_kind == crate::api::dto::ProjectKind::Work)
    {
        return;
    }
    if root.app.nav.work_project_id == project
        && root.app.nav.work_scope_project_only == project_only
    {
        dismiss(root);
        return;
    }
    remember(root);
    root.ui.shell.searching = false;
    root.app.nav.work_project_id = project;
    root.app.nav.work_scope_project_only = project_only;
    adapter::sync_selection(root);
}

pub(super) fn travel(root: &mut Root, forward: bool, tx: &mut Tx) {
    let here = Place::capture(root);
    let leaving_task = here.task.is_some();
    let temporary = root.app.nav.temporary;
    let history = &mut root.ui.shell.history;
    if !history.can_travel(forward, root.app.conn.daemon_generation) {
        return;
    }
    let target = if forward {
        history.next.pop()
    } else {
        history.past.pop_back()
    };
    let Some(mut target) = target else { return };
    history.waiting = None;
    if !temporary {
        if forward {
            history.push(here);
        } else {
            history.next.push(here);
        }
    }
    adapter::end_temporary(root);
    if target.screen != Screen::Chat {
        transcript::bookmark(root, tx);
    }
    dismiss(root);
    // A history entry never grants access to a project which was removed or
    // is now hidden. Keep the other surface's selection independent.
    let present = |id: &String, kind| {
        root.app.visible_projects().iter().any(|p| {
            &p.id == id && p.project_kind == kind && (!p.archived || root.app.nav.include_archived)
        })
    };
    if target
        .project
        .as_ref()
        .is_some_and(|id| !present(id, ProjectKind::Chat))
    {
        target.project = None;
        target.unassigned = true;
        target.chat = None;
    }
    if target
        .work_project
        .as_ref()
        .is_some_and(|id| !present(id, ProjectKind::Work))
    {
        target.work_project = None;
        if target.work_project_only {
            target.task = None;
        }
    }
    root.ui.shell.projects_folded = false;
    root.ui.shell.chats_folded = false;
    root.app
        .nav
        .work_project_id
        .clone_from(&target.work_project);
    root.app.nav.work_scope_project_only = target.work_project_only;
    if root.app.nav.project_id != target.project
        || root.app.nav.unassigned_only != target.unassigned
    {
        scope(root, target.project.clone(), target.unassigned);
    }
    let changed = root.app.chat.chat_id != target.chat;
    if changed {
        root.ui.find_open = false;
        root.app.chat.select(None, None);
    }
    root.app.nav.settings_tab = target.settings_tab;
    switch_screen(root, target.screen, Some(target.work_project_only));
    root.app.nav.work_scope_project_only = target.work_project_only;
    adapter::sync_selection(root);
    root.ui.workspace.conversation = false;
    if leaving_task || target.task.is_some() {
        root.app.prefs.right_collapsed = target.panel.is_none();
        if let Some(tab) = target.panel {
            root.app.nav.right_tab = tab;
        }
    }
    if !changed && let Some(work) = target.task.as_deref() {
        select_task(root, work);
    }
    if changed && let Some(id) = target.chat.clone() {
        if root
            .app
            .visible_chats()
            .iter()
            .any(|c| matches_destination(root, c, &target))
        {
            restore_selection(root, id);
            if let Some(work) = target.task.as_deref() {
                select_task(root, work);
            }
        } else if let Some(client) = root.app.client().cloned()
            && workdesk::online(root)
        {
            // A valid target can be hundreds of rows behind the first page.
            // Fetch just its metadata, independent of the active page cursor.
            let request = root.app.next_operation();
            root.ui.shell.history.waiting = Some(Restore {
                request,
                stream: root.app.conn.stream_generation,
                resync: root.app.conn.resync_generation,
                selection: root.app.chat.generation,
                target,
            });
            adapter::root_job(
                root,
                client,
                move |c| crate::features::chat::get(c, &id),
                move |root, result| {
                    if !root
                        .ui
                        .shell
                        .history
                        .waiting
                        .as_ref()
                        .is_some_and(|p| p.request == request)
                        || pending_chat(root).is_none()
                    {
                        return UiHint::None;
                    }
                    let Some(pending) = root.ui.shell.history.waiting.take() else {
                        return UiHint::None;
                    };
                    match result {
                        Ok(response)
                            if matches_destination(root, &response.chat, &pending.target) =>
                        {
                            let mut chat = response.chat;
                            let id = chat.id.clone();
                            if !root.app.chats.iter().any(|c| c.id == id) {
                                chat.memory_snapshot_json = None;
                                chat.metadata = serde_json::json!({});
                                root.app.chats.push(chat);
                            }
                            restore_selection(root, id);
                            if let Some(work) = pending.target.task.as_deref() {
                                select_task(root, work);
                            }
                        }
                        Err(e) if e.status() != Some(404) => {
                            root.app.toast(
                                ToastKind::Warning,
                                format!("对话恢复失败，{}", e.user_message()),
                            );
                        }
                        _ => root.app.toast(ToastKind::Info, "此对话已不在当前列表中"),
                    }
                    UiHint::Instant
                },
            );
        } else {
            root.app
                .toast(ToastKind::Info, "连接恢复后可重新打开此对话");
        }
    } else if !changed && target.screen == Screen::Chat && target.chat.is_some() {
        root.reveal_selected_chat();
    }
    tx.animated();
}

fn matches_destination(root: &Root, chat: &Chat, target: &Place) -> bool {
    target.chat.as_ref() == Some(&chat.id)
        && !chat.temporary
        && (root.app.nav.include_archived || !chat.archived)
        && (!target.unassigned || chat.project_id.is_none())
        && (target.project.is_none() || target.project == chat.project_id)
}

fn restore_selection(root: &mut Root, id: String) {
    let current = root.app.nav.screen;
    adapter::select_chat(root, id);
    root.app.nav.screen = current;
    root.reveal_selected_chat();
}

pub(crate) fn show_panel(root: &mut Root, tab: RightTab) {
    if tab != RightTab::Editor {
        crate::ui::editor::stop_preview(root);
    }
    root.ui.shell.navigation_id = root.ui.shell.navigation_id.wrapping_add(1);
    root.ui.shell.menu = None;
    if root.app.prefs.right_collapsed {
        root.ui.shell.dock_outline = false;
    }
    root.ui.shell.panel_drag_width = None;
    root.app.prefs.right_collapsed = false;
    root.app.nav.right_tab = tab;
    if !workdesk::online(root) {
        return;
    }
    match tab {
        RightTab::Approvals if !root.app.approval_list_in_flight => {
            adapter::dispatch(root, Command::LoadApprovals)
        }
        RightTab::Diff if root.app.works.diff.is_none() && !root.app.works.diff_loading => {
            if let Some(work_id) = root.app.works.selected.clone() {
                adapter::dispatch(root, Command::LoadDiff { work_id });
            }
        }
        RightTab::Work => {
            if root.app.works.list.is_empty() {
                workdesk::reload(root);
            }
            workdesk::sync_panel_selection(root);
        }
        _ => {}
    }
}

pub(crate) fn toggle_right(root: &mut Root) {
    crate::ui::editor::stop_preview(root);
    root.ui.shell.menu = None;
    if root.app.prefs.right_collapsed {
        show_panel(root, root.app.nav.right_tab);
    } else {
        root.ui.shell.panel_drag_width = None;
        root.ui.shell.dock_outline = false;
        root.ui.shell.navigation_id = root.ui.shell.navigation_id.wrapping_add(1);
        root.app.prefs.right_collapsed = true;
    }
}

/// Only the submitting view may navigate on a completed launch.
pub(crate) fn work_started(root: &mut Root, id: &str, navigation_id: u64) {
    if root.app.nav.screen != Screen::Work || root.ui.shell.navigation_id != navigation_id {
        return;
    }
    open_work(root, id);
}

pub(crate) fn open_work(root: &mut Root, id: &str) {
    if id.trim().is_empty() || restoring_chat(root) {
        return;
    }
    if !workdesk::in_conversation(root) || root.app.works.selected.as_deref() != Some(id) {
        remember(root);
    } else {
        dismiss(root);
    }
    // A Chat child keeps the parent filter that authorized its row. Going
    // through the generic mode switch here would reset it to another project.
    root.app.nav.screen = Screen::Work;
    root.ui.find_open = false;
    root.ui.pending_quote = None;
    root.ui.shell.searching = false;
    root.ui.shell.project_form = false;
    if root.app.nav.right_tab == RightTab::Work {
        root.app.prefs.right_collapsed = true;
    }
    select_task(root, id);
}

/// Open a Work directly inside the right-hand Work panel without leaving the
/// current screen (used by Chat report/tool links and multi-work panel rows).
pub(crate) fn open_work_in_panel(root: &mut Root, id: &str) {
    if id.trim().is_empty() || restoring_chat(root) {
        return;
    }
    dismiss(root);
    crate::ui::editor::stop_preview(root);
    root.app.prefs.right_collapsed = false;
    root.app.nav.right_tab = RightTab::Work;
    select_work_record(root, id, false);
    if root.app.works.list.is_empty() && workdesk::online(root) {
        workdesk::reload(root);
    }
}

pub(in crate::ui) fn select_task_in_panel(root: &mut Root, id: &str) {
    select_work_record(root, id, false);
}

fn select_task(root: &mut Root, id: &str) {
    if root.app.nav.screen != Screen::Work {
        return;
    }
    select_work_record(root, id, true);
}

fn select_work_record(root: &mut Root, id: &str, enter_main_stage: bool) {
    if id.trim().is_empty() {
        return;
    }
    if root.app.works.selected.as_deref() != Some(id) {
        root.app.works.select(id.to_owned());
        root.ui.collapsed_diff_files.clear();
        root.ui.selected_diff_files.clear();
        root.ui.expanded_diffs.clear();
        root.ui.worker_steer_target = None;
        root.bind_injection();
    }
    if enter_main_stage {
        root.ui.workspace.conversation = true;
    }
    root.ui.workspace.list_for = None;
    root.ui.workspace.files_for = None;
    root.ui.workspace.cancel_for = None;
    if workdesk::online(root) {
        adapter::dispatch(
            root,
            Command::LoadWork {
                work_id: id.to_owned(),
            },
        );
        if root.app.selected_work().is_some() {
            adapter::dispatch(
                root,
                Command::LoadDiff {
                    work_id: id.to_owned(),
                },
            );
        }
    }
}
