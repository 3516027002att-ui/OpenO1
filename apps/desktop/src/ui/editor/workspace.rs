//! Local navigation never queues an upload. Only the composer's explicit file
//! picker and file drops create attachment slots.
use super::{Buffer, Space, explorer, preview, register, show, view};
use crate::app::{AppState, RightTab, Screen, ToastKind};
use crate::ui::{Root, adapter, icons, motion, shell, tokens, widgets, workdesk};
use rune::{El, Tx, col, el, row, text};
use std::path::PathBuf;

/// Metadata on a disconnected share can block for seconds. A FIFO worker
/// preserves drop order, and no item is uploaded until ownership is checked.
#[derive(Default)]
pub(super) struct Drops {
    worker: Option<rune::task::Queue<(u64, Vec<PathBuf>)>>,
    pending: std::collections::BTreeMap<u64, Owner>,
}

pub(super) struct Owner {
    screen: Screen,
    daemon: u64,
    scope: explorer::Scope,
    branch: Option<String>,
    chat_generation: u64,
    task: Option<TaskTarget>,
}

struct TaskTarget {
    id: String,
    selection: u64,
    project: Option<String>,
    parent: Option<String>,
}

impl TaskTarget {
    fn capture(app: &AppState) -> Option<Self> {
        let id = app.works.selected.clone()?;
        let (project, parent) = app.work_draft_owner();
        Some(Self {
            id,
            selection: app.works.selection_generation(),
            project,
            parent,
        })
    }

    fn matches(&self, app: &AppState) -> bool {
        app.works.selected.as_ref() == Some(&self.id)
            && app.works.selection_generation() == self.selection
            && app.nav.work_project() == &self.project
            && app.work_chat_filter() == self.parent.as_deref()
    }
}

impl Owner {
    pub(super) fn new(root: &Root) -> Self {
        let task = if workdesk::in_conversation(root) {
            TaskTarget::capture(&root.app)
        } else {
            None
        };
        Self::capture(&root.app, task)
    }

    fn capture(app: &AppState, task: Option<TaskTarget>) -> Self {
        Self {
            screen: app.nav.screen,
            daemon: app.conn.daemon_generation,
            scope: explorer::Scope::new(app),
            branch: app.chat.branch_id.clone(),
            chat_generation: app.chat.generation,
            task,
        }
    }

    pub(super) fn injection(root: &Root, selection: u64) -> Option<Self> {
        if !root.app.injection_target(selection) || !workdesk::steering_visible(root) {
            return None;
        }
        let task = TaskTarget::capture(&root.app)?;
        Some(Self::capture(&root.app, Some(task)))
    }

    pub(super) fn matches(&self, root: &Root) -> bool {
        let visible = if self.task.is_some() {
            workdesk::steering_visible(root)
        } else {
            !workdesk::in_conversation(root)
        };
        visible && self.matches_target(&root.app, self.task.is_some())
    }

    fn matches_target(&self, app: &AppState, conversation: bool) -> bool {
        self.screen == app.nav.screen
            // Files passed on the command line can arrive before discovery.
            && ((self.daemon == 0 && !conversation) || self.daemon == app.conn.daemon_generation)
            && self.scope.matches(app)
            && self.task.is_some() == conversation
            && self.task.as_ref().is_none_or(|task| task.matches(app))
            && (self.screen == Screen::Work
                || (self.branch == app.chat.branch_id && self.chat_generation == app.chat.generation))
    }

    pub(super) fn attach(&self, root: &mut Root, files: &[PathBuf]) {
        if let Some(task) = &self.task {
            adapter::attach_injection_files(root, files, task.selection);
        } else {
            adapter::attach_files(root, files);
        }
    }
}

impl Drops {
    pub(super) fn current(&self, app: &AppState, conversation: bool) -> bool {
        self.pending.values().any(|owner| owner.matches_target(app, conversation))
    }
}

pub(in crate::ui) fn receiving(root: &Root) -> Option<El> {
    pending_drop(root, false)
}

pub(in crate::ui) fn receiving_injection(root: &Root) -> Option<El> {
    pending_drop(root, true)
}

fn pending_drop(root: &Root, conversation: bool) -> Option<El> {
    if !root.ui.editor.drops.current(&root.app, conversation) {
        return None;
    }
    Some(
        row()
            .key(if conversation { "inject-drop-pending" } else { "drop-pending" })
            .items_center()
            .gap(6.0)
            .child(widgets::caption("正在识别拖入的文件和目录…"))
            .child(icons::button("x", "取消本次拖入", move |r| {
                let drops = &mut r.ui.editor.drops;
                drops.pending.retain(|_, owner| !owner.matches_target(&r.app, conversation));
                if drops.pending.is_empty() {
                    drops.worker = None;
                }
            })),
    )
}

pub(in crate::ui) fn pick_folder(root: &mut Root, tx: &mut Tx) {
    activate(root, Space::Files, tx);
    explorer::pick(root, tx);
}

pub(in crate::ui) fn pick_files(root: &mut Root, tx: &mut Tx) {
    let owner = Owner::new(root);
    tx.open_files(
        rune::FileDialogOptions {
            title: "在工作区打开".into(),
            add_to_recent: false,
            ..Default::default()
        },
        move |root: &mut Root, result, tx| match result {
            Ok(Some(_)) if !owner.matches(root) => root
                .app
                .toast(ToastKind::Info, "已切换工作区，请重新选择文件。"),
            Ok(Some(paths)) => {
                for path in paths {
                    open_local(root, path, None, tx);
                }
            }
            Ok(None) => {}
            Err(e) => root
                .app
                .toast(ToastKind::Error, format!("无法打开文件选择器。{e}")),
        },
    );
}

pub(crate) fn drop_paths(root: &mut Root, paths: &[PathBuf], tx: &mut Tx) {
    queue_drop(root, Owner::new(root), paths, tx);
}

pub(in crate::ui) fn injection_drop_zone(area: El, selection: u64) -> El {
    area.on_drop_hover(move |root: &mut Root, over, _| {
        if over || root.ui.workspace.drop_for == Some(selection) {
            root.ui.workspace.drop_for = over.then_some(selection);
        }
    })
    .on_drop_files(move |root: &mut Root, paths, tx| {
        root.ui.file_drag = false;
        root.ui.workspace.drop_for = None;
        if let Some(owner) = Owner::injection(root, selection) {
            queue_drop(root, owner, paths, tx);
        } else {
            root.app.toast(ToastKind::Info, "任务已切换，请重新拖入文件。");
        }
    })
}

fn queue_drop(root: &mut Root, owner: Owner, paths: &[PathBuf], tx: &mut Tx) {
    if paths.is_empty() || root.app.is_preview() {
        return;
    }
    let Some(handle) = root.ui.handle.clone() else {
        apply_drop(root, owner, classify(paths.to_vec()), tx);
        return;
    };
    let op = root.app.next_operation();
    let drops = &mut root.ui.editor.drops;
    let worker = drops.worker.get_or_insert_with(|| {
        rune::task::queue("openo1-classify-drop", move |(op, paths)| {
            let result = classify(paths);
            handle.update(move |root, tx| {
                let Some(owner) = root.ui.editor.drops.pending.remove(&op) else {
                    return;
                };
                apply_drop(root, owner, result, tx);
                tx.request_poll();
            });
            std::ops::ControlFlow::Continue(())
        })
    });
    if worker.send((op, paths.to_vec())).is_err() {
        drops.worker = None;
        root.app
            .toast(ToastKind::Warning, "暂时无法读取拖入的文件，请重试。");
    } else {
        drops.pending.insert(op, owner);
    }
}

fn classify(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    paths.into_iter().partition(|p| p.is_dir())
}

fn apply_drop(
    root: &mut Root,
    owner: Owner,
    (dirs, files): (Vec<PathBuf>, Vec<PathBuf>),
    tx: &mut Tx,
) {
    if !owner.matches(root) {
        root.app.toast(ToastKind::Info, "目标已切换，未添加文件。请在当前页面重新拖入。");
        return;
    }
    if !files.is_empty() {
        owner.attach(root, &files);
    }
    if let Some(path) = dirs.first() {
        activate(root, Space::Files, tx);
        explorer::open_folder(root, path.clone(), tx);
        if dirs.len() > 1 {
            root.app.toast(
                ToastKind::Info,
                "已打开第一个目录。可在文件栏切换其他目录。",
            );
        }
    }
}

#[cfg(all(test, debug_assertions))]
#[test]
fn delayed_panel_drop_never_falls_back_to_a_different_draft() {
    use crate::api::dto::WorkStatus;
    let mut root = Root::new();
    crate::ui::scenes::shell(&mut root);
    root.app.works.list = root.app.preview.take().unwrap().works;
    shell::open_work_in_panel(&mut root, "work_preview");
    let mut rt = rune::Runtime::new(
        root,
        shell::view,
        tokens::WINDOW_SIZE,
        rune::Env::new(false, 1.0),
    );
    rt.update(|root, tx| {
        let capture = |root: &Root| {
            Owner::injection(root, root.app.works.selection_generation()).unwrap()
        };
        let first = capture(root);
        assert!(first.matches(root));
        shell::open_work_in_panel(root, "other");
        shell::open_work_in_panel(root, "work_preview");
        let files = || (vec![], vec![PathBuf::from("late.txt")]);
        apply_drop(root, first, files(), tx);
        let second = capture(root);
        root.app.nav.work_scope_project_only = true;
        root.app.nav.work_project_id = Some("proj_preview_1".into());
        root.app.works.injections.switch(
            Some("proj_preview_1"),
            None,
            Some("work_preview"),
            String::new(),
        );
        let third = capture(root);
        assert!(!second.matches(root));
        apply_drop(root, second, files(), tx);
        root.app.works.list[0].status = WorkStatus::Completed;
        apply_drop(root, third, files(), tx);
        assert!(root.app.works.injections.active.uploads.is_empty());
        assert!(root.app.work_attachments.is_empty());
        assert!(root.app.composer.attachments.is_empty());
        assert!(root.app.upload_queue.is_empty());
    });
}

pub(super) fn existing_tab(root: &Root, path: &std::path::Path) -> Option<u64> {
    let temporary = root.app.nav.screen == Screen::Chat && root.app.nav.temporary;
    root.ui.editor.tabs.iter().chain(root.ui.editor.drafts.closed.iter().rev()).copied().find(|id| {
        root.ui.editor.docs.get(id).is_some_and(|doc| {
            super::panels::local_path(&doc.path) == super::panels::local_path(path)
                && doc.temporary == temporary
                && !doc.scratch
                && !doc.backup.removing
                && doc.temporary_serial == temporary.then_some(root.app.nav.temporary_serial)
                && !matches!(doc.buffer, Buffer::Failed(_) | Buffer::External(_))
        })
    })
}

pub(super) fn open_local(
    root: &mut Root,
    path: PathBuf,
    needle: Option<(usize, String)>,
    tx: &mut Tx,
) {
    let temporary = root.app.nav.screen == Screen::Chat && root.app.nav.temporary;
    let id = if let Some(id) = existing_tab(root, &path) {
        show(root, id);
        tx.request_poll();
        id
    } else {
        let id = root.app.next_operation();
        register(root, id, path, false, temporary);
        id
    };
    if let Some(doc) = root.ui.editor.docs.get_mut(&id) {
        doc.locate = needle;
    }
    locate(root, id, tx);
}

pub(super) fn locate(root: &mut Root, id: u64, tx: &mut Tx) {
    let Some(doc) = root.ui.editor.docs.get_mut(&id) else {
        return;
    };
    let Buffer::Text { edit, .. } = &mut doc.buffer else {
        return;
    };
    let Some((line, needle)) = doc.locate.take() else {
        return;
    };
    if edit.is_composing() {
        root.app
            .toast(ToastKind::Info, "请先确认正在输入的文字，再定位搜索结果。");
        return;
    }
    let range = edit.line_range(line.saturating_sub(1));
    let Some(offset) = edit.text[range.clone()].find(&needle) else {
        root.app.toast(
            ToastKind::Warning,
            "文件内容已变化，当前编辑稿该行不再匹配。",
        );
        return;
    };
    let start = range.start + offset;
    edit.set_selection(start, start + needle.len());
    doc.update_caret();
    if root.ui.editor.active == Some(id)
        && root.ui.editor.space == Space::Edit
        && root.app.nav.right_tab == RightTab::Editor
        && !root.app.prefs.right_collapsed
    {
        reveal(id, line, tx);
    }
}

pub(super) fn reveal(id: u64, line: usize, tx: &mut Tx) {
    tx.scroll_to_instant(
        format!("editor-scroll-{id}"),
        0.0,
        line.saturating_sub(4) as f32 * 20.0,
    );
    tx.focus_when_shown_in(format!("editor-text-{id}"), "input", false);
}

pub(in crate::ui) fn search(root: &mut Root, tx: &mut Tx) {
    activate(root, Space::Search, tx);
}

pub(in crate::ui) fn terminal(root: &mut Root, tx: &mut Tx) {
    activate(root, Space::Terminal, tx);
}

fn activate(root: &mut Root, space: Space, tx: &mut Tx) {
    if space == Space::Swarm && !super::has_swarm(root) {
        return;
    }
    preview::stop(root);
    root.ui.editor.space = space;
    shell::show_panel(root, RightTab::Editor);
    if space == Space::Edit {
        root.ui.editor.reveal = root.ui.editor.active;
    }
    if space == Space::Search {
        tx.focus_when_shown("workspace-query", false);
    }
    tx.request_poll();
}

fn navigation(current: Space, team: bool, width: f32) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("workspace-tabs")
        .role("tablist")
        .label("工作区")
        .h(40.0)
        .px(7.0)
        .w_full()
        .items_center()
        .gap(2.0);
    for (space, key, glyph, name, hint) in [
        (
            Space::Files,
            "workspace-files",
            "folder",
            "目录",
            "浏览目录    Ctrl + Shift + O",
        ),
        (
            Space::Search,
            "workspace-search",
            "search",
            "搜索",
            "搜索文件和内容    Ctrl + Shift + F",
        ),
        (
            Space::Edit,
            "workspace-edit",
            "pencil",
            "编辑",
            "编辑文件    Ctrl + O",
        ),
        (Space::Swarm, "workspace-swarm", "swarm", "团队", "查看任务团队"),
        (
            Space::Terminal,
            "workspace-terminal",
            "terminal",
            "终端",
            "打开终端    Ctrl + 反引号",
        ),
    ] {
        if space == Space::Swarm && !team {
            continue;
        }
        let selected = current == space || (current == Space::Preview && space == Space::Edit);
        let fg = if selected {
            t.accent_text
        } else {
            t.text_secondary
        };
        let mut tab = row()
            .key(key)
            .role("tab")
            .label(name)
            .help(hint)
            .checked(selected)
            .focusable(true)
            .h(28.0)
            .grow(1.0)
            .min_w(0.0)
            .radius(8.0)
            .center()
            .gap(5.0)
            .motion(motion::indicator())
            .hover(t.press_overlay)
            .press(t.press_overlay)
            .press_scale(motion::PRESS_SCALE);
        if selected {
            tab = tab.fill(t.accent_soft);
        }
        if width > 334.0 || selected {
            tab = tab.child(icons::icon(glyph, 15.0, fg));
        }
        bar = bar.child(
            tab.child(text(name).font(tokens::caption()).color(fg))
                .on_press(move |root: &mut Root, tx: &mut Tx| activate(root, space, tx)),
        );
    }
    bar
}

pub(in crate::ui) fn panel(root: &Root, width: f32, focused: bool) -> El {
    let team = super::has_swarm(root);
    let current = match root.ui.editor.space {
        Space::Swarm if !team => Space::Edit,
        space => space,
    };
    let content = match current {
        Space::Files | Space::Search => explorer::view(root, width),
        Space::Edit => view::panel(root, width),
        Space::Preview => preview::view(root, width),
        Space::Swarm => workdesk::swarm::view(root, width, focused),
        Space::Terminal => super::terminal::view(root, width),
    };
    col()
        .key("workspace")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .child(navigation(current, team, width))
        .child(widgets::divider())
        .child(content)
}

pub(super) fn empty() -> El {
    let t = tokens::tokens();
    col().key("workspace-empty").w_full().grow(1.0).min_h(0.0).items_center()
        .center().gap(10.0).px(20.0)
        .child(el().size(42.0,42.0).center().fill(t.sidebar_bg).radius(14.0)
            .child(icons::icon("file", 22.0, t.text_secondary)))
        .child(row().items_center().gap(6.0)
            .child(widgets::button_tx("打开文件", widgets::Tone::Secondary, pick_files).key("workspace-open-file"))
            .child(widgets::button_tx("打开目录", widgets::Tone::Ghost, pick_folder).key("workspace-open-folder")))
}
