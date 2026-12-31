//! Agent display requests share the editor, never the attachment or command paths.
use super::{Buffer, Space, preview};
use crate::app::{RightTab, Screen, ToastKind};
use crate::ui::{Root, adapter, icons, tokens, widgets, workdesk};
use openo1_protocol::PanelContent;
use rune::{El, Tx, row};
use std::path::{Component, Path, PathBuf};

fn visible(root: &Root) -> bool {
    root.app.nav.screen == Screen::Chat || workdesk::in_conversation(root)
}

fn workspace(root: &Root) -> Option<&Path> {
    let work = root.app.selected_work()?;
    let dir = Path::new(work.workdir.as_deref()?);
    (root.app.nav.screen == Screen::Work && dir.is_absolute()).then_some(dir)
}

fn busy(root: &Root) -> bool {
    let ed = &root.ui.editor;
    if ed.reviewing() {
        return true;
    }
    if root.app.prefs.right_collapsed {
        return false;
    }
    if root.app.nav.right_tab != RightTab::Editor {
        if root.app.nav.right_tab == RightTab::Canvas {
            let active_id = root.app.openui.active_canvas().map(|d| d.doc_id.as_str());
            let editing_canvas = root.app.openui.annotation.is_some()
                || !root.ui.openui.patch_in_flight.is_empty()
                || active_id.is_some_and(|id| {
                    root.ui.openui.docs.get(id).is_some_and(|doc| {
                        doc.annotate_mode
                            || doc.edit_draft.focused
                            || doc.edit_draft.is_composing()
                    })
                });
            return editing_canvas;
        }
        return root.app.nav.right_tab == RightTab::Approvals;
    }
    matches!(ed.space, Space::Search | Space::Terminal | Space::Swarm)
        || ed.active.and_then(|id| ed.docs.get(&id)).is_some_and(|doc| {
            doc.dirty() || doc.saving || matches!(doc.buffer, Buffer::Loading)
                || matches!(&doc.buffer, Buffer::Text { edit, .. } if edit.focused || edit.is_composing())
        })
}

pub(super) fn poll(root: &mut Root, tx: &mut Tx) -> bool {
    let Some((item, _)) = root.app.next_panel() else {
        return false;
    };
    if !item.automatic {
        return false;
    }
    if matches!(item.content, PanelContent::File { .. }) && workspace(root).is_none() {
        return false;
    }
    let key = item.key;
    if !visible(root) || busy(root) {
        root.app.take_panel(key, true);
    } else {
        present(root, key, tx);
    }
    true
}

pub(in crate::ui) fn pending(root: &Root) -> Option<El> {
    if !visible(root) {
        return None;
    }
    let (item, count) = root.app.next_panel()?;
    let key = item.key;
    let (glyph, action) = match item.content {
        PanelContent::Text { .. } => ("file", "查看文本"),
        PanelContent::Html { .. } => ("browser", "查看网页"),
        PanelContent::File { .. } => ("file", "查看文件"),
        PanelContent::OpenUi { .. } => ("canvas", "打开画布"),
    };
    let unavailable =
        matches!(item.content, PanelContent::File { .. }) && workspace(root).is_none();
    let label = if unavailable {
        if root.app.works.detail_loading {
            "正在确认任务的工作区".to_owned()
        } else {
            "暂时无法确认工作区，请刷新任务后重试".to_owned()
        }
    } else if count == 1 {
        item.title.clone()
    } else {
        format!("{count} 项待查看 · {}", item.title)
    };
    let t = tokens::tokens();
    Some(
        row()
            .key(format!("display-request-{key}"))
            .w_full()
            .min_w(0.0)
            .px(14.0)
            .py(5.0)
            .gap(6.0)
            .items_center()
            .child(icons::icon(glyph, 16.0, t.text_secondary))
            .child(
                widgets::caption(&label)
                    .min_w(0.0)
                    .grow(1.0)
                    .truncate()
                    .help_when_truncated(&label),
            )
            .child(
                widgets::button_tx(action, widgets::Tone::Secondary, move |root, tx| {
                    if visible(root) {
                        present(root, key, tx);
                    }
                })
                .key("display-open")
                .disabled(unavailable),
            )
            .child(
                icons::button("x", "忽略此次展示", move |root| {
                    if visible(root) {
                        root.app.take_panel(key, false);
                    }
                })
                .key("display-dismiss"),
            ),
    )
}

fn present(root: &mut Root, key: u64, tx: &mut Tx) {
    if root
        .app
        .next_panel()
        .is_some_and(|(r, _)| matches!(r.content, PanelContent::File { .. }))
        && workspace(root).is_none()
    {
        return;
    }
    let Some(item) = root.app.take_panel(key, false) else {
        return;
    };
    match item.content {
        PanelContent::Text { text } => document(root, &item.title, text, false, tx),
        PanelContent::Html { html } => document(root, &item.title, html, true, tx),
        PanelContent::File { path } => open(root, PathBuf::from(path), key, tx),
        PanelContent::OpenUi { doc_id, .. } => {
            crate::ui::openui::open_canvas(root, doc_id);
        }
    }
}

fn document(root: &mut Root, title: &str, source: String, html: bool, tx: &mut Tx) {
    // A title can never become a local destination or a script extension.
    let label = title.rsplit(['/', '\\']).next().unwrap_or("").trim();
    let name: String = label
        .chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    let mut name = name.trim_matches([' ', '.']).to_owned();
    if name.is_empty() {
        name.push_str(if html { "网页" } else { "文本" });
    }
    let ext = Path::new(&name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if html {
        if !is_html(Path::new(&name)) {
            name.push_str(".html");
        }
    } else if !matches!(ext.to_ascii_lowercase().as_str(), "txt" | "md" | "markdown") {
        name.push_str(".txt");
    }
    super::scratch(root, &name, source);
    // The unmodified document is a received snapshot, not an unsaved user edit.
    let editor = &mut root.ui.editor;
    if let Some(doc) = editor.active.and_then(|id| editor.docs.get_mut(&id))
        && let Buffer::Text { edit, saved, .. } = &mut doc.buffer
    {
        *saved = edit.text.as_str().into();
        edit.set_caret(0);
        doc.modified = false;
    }
    if html && cfg!(windows) {
        preview::run(root, tx);
    }
}

fn is_html(path: &Path) -> bool {
    path.extension()
        .and_then(|s| s.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("html") || ext.eq_ignore_ascii_case("htm"))
}

/// Windows canonical paths from the daemon use the verbatim drive prefix,
/// while file dialogs often omit it. Compare the two without hitting disk.
pub(super) fn local_path(path: &Path) -> &Path {
    #[cfg(windows)]
    if let Some(path) = path.to_str().and_then(|p| p.strip_prefix(r"\\?\")) {
        return Path::new(path);
    }
    path
}

fn local_file(path: &Path) -> bool {
    if !path.is_absolute() || path.file_name().is_none() {
        return false;
    }
    #[cfg(windows)]
    if !matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(
        p.kind(), std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)))
    {
        return false;
    }
    path.components().all(|part| match part {
        Component::Normal(part) => !part.to_string_lossy().contains(':'),
        Component::RootDir | Component::Prefix(_) => true,
        _ => false,
    })
}

pub(super) struct FileRequest {
    owner: String,
    daemon: u64,
    directory: PathBuf,
    refresh: Option<Refresh>,
}

struct Refresh {
    key: u64,
    revision: u64,
    path: PathBuf,
}

// Re-read a previously displayed Work result. Do not overwrite a user's
// current buffer, even if it happened to be clean when the read began.
fn reusable(root: &Root, id: u64, path: &Path) -> bool {
    root.ui.editor.docs.get(&id).is_some_and(|doc| {
        !doc.scratch
            && !doc.temporary
            && !doc.saving
            && !doc.dirty()
            && doc.visible
            && local_path(&doc.path) == local_path(path)
            && !matches!(doc.buffer, Buffer::Loading)
            && !matches!(&doc.buffer, Buffer::Text { edit, .. } if edit.focused)
            && !root.app.attachments().any(|f| f.draft_id == id)
            && !adapter::first_turn_has_file(&root.ui.first_turn, id)
    })
}

impl FileRequest {
    fn new(root: &Root) -> Option<Self> {
        let app = &root.app;
        Some(Self {
            owner: app.works.selected.clone()?,
            daemon: app.conn.daemon_generation,
            directory: workspace(root)?.to_owned(),
            refresh: None,
        })
    }

    pub(super) fn can_refresh(&self, root: &Root, id: u64) -> bool {
        let Some(refresh) = &self.refresh else {
            return false;
        };
        root.app.conn.daemon_generation == self.daemon
            && root.app.works.selected.as_deref() == Some(&self.owner)
            && workspace(root) == Some(&self.directory)
            && root.ui.editor.docs.get(&id).is_some_and(|doc| {
                doc.panel_refresh == refresh.key && doc.revision == refresh.revision
            })
            && reusable(root, id, &refresh.path)
    }

    pub(super) fn apply_read(
        &self,
        root: &mut Root,
        id: u64,
        path: &Path,
        error: Option<&str>,
    ) -> bool {
        let Some(refresh) = &self.refresh else {
            return true;
        };
        if local_path(&refresh.path) != local_path(path) || !self.can_refresh(root, id) {
            return false;
        }
        if let Some(error) = error {
            root.app
                .toast(ToastKind::Warning, format!("已保留原来的内容。{error}"));
            return false;
        }
        let doc = root.ui.editor.docs.get_mut(&id).unwrap();
        doc.revision = doc.revision.wrapping_add(1);
        doc.origin = format!("file:{}", crate::api::client::idempotency_key());
        doc.caret = (1, 1);
        doc.error = None;
        true
    }

    /// Run on the existing I/O worker immediately before opening the file.
    /// A file replaced with a symlink since the daemon checked it is stale.
    pub(super) fn allows(&self, path: &Path, canonical: &Path) -> bool {
        local_file(canonical)
            && local_path(path) == local_path(canonical)
            && self
                .directory
                .canonicalize()
                .is_ok_and(|base| canonical.starts_with(base))
    }

    pub(super) fn loaded(self, root: &mut Root, id: u64, tx: &mut Tx) {
        let editor = &root.ui.editor;
        let app = &root.app;
        if !cfg!(windows)
            || app.conn.daemon_generation != self.daemon
            || !workdesk::in_conversation(root)
            || app.works.selected.as_deref() != Some(self.owner.as_str())
            || workspace(root) != Some(self.directory.as_path())
            || app.nav.right_tab != RightTab::Editor
            || app.prefs.right_collapsed
            || editor.active != Some(id)
            || editor.space != Space::Edit
        {
            return;
        }
        if editor.docs.get(&id).is_some_and(|doc| {
            is_html(&doc.path) && !doc.dirty() && matches!(doc.buffer, Buffer::Text { .. })
        }) {
            preview::run(root, tx);
        }
    }
}

fn open(root: &mut Root, path: PathBuf, key: u64, tx: &mut Tx) {
    if !local_file(&path) {
        root.app.toast(
            ToastKind::Warning,
            "无法展示该文件，请选择工作区内的本地文件。",
        );
        return;
    }
    let Some(mut request) = FileRequest::new(root) else {
        return;
    };
    if let Some(id) = root
        .ui
        .editor
        .tabs
        .iter()
        .rev()
        .copied()
        .find(|&id| reusable(root, id, &path))
    {
        let ed = &mut root.ui.editor;
        let doc = ed.docs.get_mut(&id).unwrap();
        doc.panel_refresh = key;
        request.refresh = Some(Refresh { key, revision: doc.revision, path });
        if ed.panel_files.insert(id, request).is_none() {
            ed.queued.push_back(id);
        }
        super::show(root, id);
        tx.request_poll();
        return;
    }
    let id = root.app.next_operation();
    root.ui.editor.panel_files.insert(id, request);
    super::register(root, id, path, false, false);
}

#[cfg(test)]
#[test]
fn panel_files_require_a_local_canonical_work_path() {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let request = FileRequest {
        owner: "work".into(),
        daemon: 1,
        directory: directory.clone(),
        refresh: None,
    };
    let file = directory.join("Cargo.toml");
    let canonical = file.canonicalize().unwrap();
    assert!(request.allows(&file, &canonical));
    assert!(super::file::load_checked(&canonical, &request).is_ok());
    assert!(!request.allows(&directory.join("Cargo.lock"), &canonical));
    let outside = directory.join("../../Cargo.toml").canonicalize().unwrap();
    assert!(!request.allows(&outside, &outside));
    assert!(!local_file(Path::new("../escape.html")));
    assert!(!local_file(Path::new("https://example.org")));
    #[cfg(windows)]
    assert!(!local_file(Path::new(r"\\server\share\index.html")));
}
