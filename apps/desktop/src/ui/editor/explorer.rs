//! Local workspace. Only an explicit open reaches the editor, never the
//! attachment or tool-authorization paths. Search reads saved files on disk.
mod scan;
mod search;
mod tree;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use crate::api::dto::{ProjectKind, WorkspaceMode};
use crate::app::{AppState, RightTab, Screen, ToastKind};
use crate::ui::{Root, icons, shell, tokens, widgets};
use rune::{El, Tx, col, el, row, text};

use super::{Space, open_local};

#[derive(Clone, PartialEq, Eq, Hash)]
pub(super) struct Scope {
    kind: ProjectKind,
    project: Option<String>,
    parent: Option<String>,
    temporary: Option<u64>,
}

impl Scope {
    pub(super) fn new(app: &AppState) -> Self {
        Self {
            kind: app.nav.project_kind(),
            project: app.nav.sidebar_project().map(str::to_owned),
            parent: parent(app).map(str::to_owned),
            temporary: temporary(app),
        }
    }

    // This runs on every poll, including streaming and animation frames.
    pub(super) fn matches(&self, app: &AppState) -> bool {
        self.kind == app.nav.project_kind()
            && self.project.as_deref() == app.nav.sidebar_project()
            && self.parent.as_deref() == parent(app)
            && self.temporary == temporary(app)
    }
}

fn parent(app: &AppState) -> Option<&str> {
    if app.nav.screen == Screen::Work {
        app.work_chat_filter()
    } else {
        None
    }
}

fn temporary(app: &AppState) -> Option<u64> {
    (app.nav.screen == Screen::Chat && app.nav.temporary).then_some(app.nav.temporary_serial)
}

fn bound(app: &AppState) -> Option<&Path> {
    if app.nav.screen != Screen::Work {
        return None;
    }
    let id = app.nav.work_project().as_deref()?;
    let project = app.visible_projects().iter().find(|p| {
        p.id == id
            && p.project_kind == ProjectKind::Work
            && p.workspace_mode == WorkspaceMode::BoundLocalDir
    })?;
    project
        .workspace_path
        .as_deref()
        .map(Path::new)
        .filter(|p| p.is_absolute())
}

#[derive(Default)]
pub(super) struct Explorer {
    scope: Option<Scope>,
    daemon: u64,
    // Keep only the user's chosen paths when visiting another project.
    // Neither the tree nor the search text leaves the current view.
    folders: HashMap<Scope, PathBuf>,
    cwd: Option<PathBuf>,
    tree: tree::Files,
    search: search::Search,
    serial: u64,
}

impl Explorer {
    fn current(&self, app: &AppState) -> bool {
        self.daemon == app.conn.daemon_generation
            && self.scope.as_ref().is_some_and(|s| s.matches(app))
    }

    fn sync(&mut self, app: &AppState) -> bool {
        // Initial discovery can finish after the user opens a local folder
        // offline. Do not discard the local workspace on that first connect.
        if self.daemon == 0 {
            self.daemon = app.conn.daemon_generation;
        }
        let switched = !self.current(app);
        if switched {
            if self.daemon != app.conn.daemon_generation {
                self.folders.clear();
                self.daemon = app.conn.daemon_generation;
            }
            if let Some(previous) = &self.scope
                && previous.temporary.is_some()
            {
                self.folders.remove(previous);
            }
            self.scope = Some(Scope::new(app));
        }
        let local = self.scope.as_ref().and_then(|k| self.folders.get(k));
        let dir = local.map(PathBuf::as_path).or_else(|| bound(app));
        if !switched && self.cwd.as_deref() == dir {
            return false;
        }
        self.cwd = dir.map(Path::to_owned);
        self.serial = self.serial.wrapping_add(1);
        self.tree.reset();
        self.search = search::Search::default();
        true
    }
}

pub(super) fn directory(root: &Root) -> Option<PathBuf> {
    let ex = &root.ui.editor.explorer;
    let local = if ex.current(&root.app) {
        ex.scope.as_ref().and_then(|key| ex.folders.get(key))
    } else if ex.daemon == 0 || ex.daemon == root.app.conn.daemon_generation {
        ex.folders.get(&Scope::new(&root.app))
    } else {
        None
    };
    local
        .cloned()
        .or_else(|| bound(&root.app).map(Path::to_owned))
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let editor = &mut root.ui.editor;
    let ex = &mut editor.explorer;
    let changed = ex.sync(&root.app);
    if root.app.prefs.right_collapsed
        || root.app.nav.right_tab != RightTab::Editor
        || root.app.is_preview()
    {
        return changed;
    }
    let (Some(handle), Some(path)) = (root.ui.handle.as_ref(), ex.cwd.as_deref()) else {
        return changed;
    };
    match editor.space {
        Space::Files => ex.tree.poll(handle, path) || changed,
        Space::Search => ex.search.poll(handle, path, tx) || changed,
        _ => changed,
    }
}

pub(super) fn pick(root: &mut Root, tx: &mut Tx) {
    let owner = Scope::new(&root.app);
    let daemon = root.app.conn.daemon_generation;
    tx.open_folder(
        rune::FileDialogOptions {
            title: "打开本地目录".into(),
            directory: directory(root),
            add_to_recent: false,
            ..Default::default()
        },
        move |root: &mut Root, result, tx| match result {
            Ok(Some(path))
                if owner.matches(&root.app)
                    && (daemon == 0 || daemon == root.app.conn.daemon_generation) =>
            {
                open_folder(root, path, tx);
            }
            Ok(Some(_)) => root
                .app
                .toast(ToastKind::Info, "项目已切换，请重新选择目录。"),
            Ok(None) => {}
            Err(e) => root
                .app
                .toast(ToastKind::Warning, format!("无法选择目录。{e}")),
        },
    );
}

pub(super) fn open_folder(root: &mut Root, path: PathBuf, tx: &mut Tx) {
    if !path.is_absolute() {
        root.app
            .toast(ToastKind::Warning, "请打开本地目录的完整路径。");
        return;
    }
    let ex = &mut root.ui.editor.explorer;
    ex.sync(&root.app);
    let owner = Scope::new(&root.app);
    if bound(&root.app) == Some(path.as_path()) {
        ex.folders.remove(&owner);
    } else {
        ex.folders.insert(owner, path);
    }
    if !ex.sync(&root.app) {
        ex.tree.reset();
    }
    if root.ui.editor.space == Space::Search {
        tx.focus_when_shown("workspace-query", false);
    } else {
        root.ui.editor.space = Space::Files;
    }
    shell::show_panel(root, RightTab::Editor);
    tx.request_poll();
}

fn release(root: &mut Root, tx: &mut Tx) {
    let ex = &mut root.ui.editor.explorer;
    ex.folders.remove(&Scope::new(&root.app));
    ex.sync(&root.app);
    tx.request_poll();
}

fn refresh(root: &mut Root, tx: &mut Tx) {
    let editor = &mut root.ui.editor;
    if editor.space == Space::Search {
        editor.explorer.search.refresh(tx);
    } else {
        editor.explorer.tree.reset();
    }
    tx.request_poll();
}

fn active_folder(root: &Root) -> Option<&Path> {
    let editor = &root.ui.editor;
    let doc = editor.docs.get(&editor.active?)?;
    if !doc.visible
        || doc.scratch
        || doc.temporary != temporary(&root.app).is_some()
        || doc.temporary_serial != temporary(&root.app)
    {
        return None;
    }
    doc.path.parent().filter(|dir| dir.is_absolute())
}

pub(super) fn view(root: &Root, width: f32) -> El {
    let ex = &root.ui.editor.explorer;
    let t = tokens::tokens();
    let searching = root.ui.editor.space == Space::Search;
    let panel = col()
        .key("workspace-explorer")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0)
        .px(9.0)
        .py(7.0)
        .gap(7.0);
    if !ex.current(&root.app) {
        return panel.on_mount(|_: &mut Root, tx| tx.request_poll());
    }
    let Some(path) = ex.cwd.as_ref() else {
        let mut empty = panel
            .items_center()
            .justify_center()
            .gap(11.0)
            .child(
                el().size(42.0, 42.0)
                    .center()
                    .radius(14.0)
                    .fill(t.sidebar_bg)
                    .child(icons::icon(
                        if searching { "search" } else { "folder" },
                        22.0,
                        t.text_secondary,
                    )),
            )
            .child(
                text(if searching {
                    "在本地目录中搜索"
                } else {
                    "打开本地目录"
                })
                .font(tokens::section())
                .color(t.text),
            )
            .child(widgets::caption("浏览和搜索不会把文件发给 AI。").wrap());
        if let Some(dir) = active_folder(root) {
            let serial = ex.serial;
            let active = root.ui.editor.active;
            empty = empty.child(
                widgets::button_tx(
                    "打开当前文件所在目录",
                    widgets::Tone::Secondary,
                    move |root, tx| {
                        let editor = &root.ui.editor;
                        if editor.active == active
                            && editor.explorer.current(&root.app)
                            && editor.explorer.serial == serial
                            && let Some(dir) = active_folder(root)
                        {
                            open_folder(root, dir.to_owned(), tx);
                        }
                    },
                )
                .key("workspace-open-parent")
                .help(dir.to_string_lossy().into_owned()),
            );
        }
        return empty.child(
            widgets::button_tx("选择目录", widgets::Tone::Secondary, pick)
                .key("workspace-choose-folder"),
        );
    };
    let local = ex
        .scope
        .as_ref()
        .is_some_and(|key| ex.folders.contains_key(key));
    let project = bound(&root.app);
    let name = path
        .file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy();
    let mut bar = row()
        .key("workspace-directory")
        .w_full()
        .min_w(0.0)
        .items_center()
        .h(30.0)
        .gap(4.0)
        .child(icons::icon("folder", 16.0, t.text_secondary))
        .child(
            text(name.as_ref())
                .font(tokens::body())
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .truncate_middle()
                .help(path.to_string_lossy().into_owned()),
        );
    if local && project.is_some_and(|p| p != path) {
        bar = bar.child(
            widgets::button_tx("回到项目", widgets::Tone::Ghost, release)
                .px(6.0)
                .key("workspace-back-to-project"),
        );
    } else if local && project.is_none() {
        bar = bar.child(
            icons::control("x", "关闭目录", true)
                .key("workspace-close-folder")
                .on_press(release),
        );
    }
    bar = bar
        .child(
            icons::control(
                "refresh-cw",
                if searching {
                    "重新搜索"
                } else {
                    "刷新目录"
                },
                true,
            )
            .key("workspace-refresh")
            .on_press(refresh),
        )
        .child(
            icons::control("folder-plus", "切换本地目录", true)
                .key("workspace-change-folder")
                .on_press(pick),
        );
    panel.child(bar).child(if searching {
        search::view(root)
    } else {
        tree::view(root, width)
    })
}

// A junction is a directory according to FileType on some versions of Windows.
// Don't traverse it or any other reparse point during a local scan.
fn linked(meta: &std::fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}
