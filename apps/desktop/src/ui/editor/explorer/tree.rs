//! Rune's tree owns selection, keyboard navigation and the virtual viewport.
//! Reading and sorting run on one background queue per open directory.
use std::collections::VecDeque;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use crate::app::ToastKind;
use crate::ui::{Root, kit, motion, tokens, widgets};
use rune::{AppHandle, El, Tx, col, task};
use rune_kit::{Tree, TreeItem, TreeModel, TreeStyle, file_icon, glyphs, natural_cmp};

use super::{linked, open_local};

#[derive(PartialEq, Eq)]
enum Kind {
    File,
    Folder,
    Reading,
    Loaded,
    Empty,
    Link,
    Unreadable,
}

struct Item {
    name: String,
    path: PathBuf,
    kind: Kind,
}

impl Item {
    fn folder(&self) -> bool {
        matches!(
            self.kind,
            Kind::Folder | Kind::Reading | Kind::Loaded | Kind::Empty
        )
    }
}

struct Batch {
    parent: Option<String>,
    entries: std::vec::IntoIter<Item>,
}

type Request = (Option<String>, PathBuf);

#[derive(Default)]
pub(super) struct Files {
    model: TreeModel<Item>,
    generation: u64,
    revision: u64,
    queue: Option<task::Queue<Request>>,
    token: Arc<()>,
    batches: VecDeque<Batch>,
    error: Option<String>,
    ready: bool,
}

fn read(path: &Path, token: &Weak<()>) -> Result<Vec<Item>, String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("无法读取目录。{e}"))?;
    if linked(&meta) {
        return Err("此目录是链接或重解析点，请直接打开原目录。".into());
    }
    let mut items = Vec::new();
    let mut errors = 0;
    for entry in fs::read_dir(path).map_err(|e| format!("无法打开目录。{e}"))? {
        if token.strong_count() == 0 {
            return Ok(Vec::new());
        }
        let Ok(entry) = entry else {
            errors += 1;
            continue;
        };
        let kind = match entry.metadata() {
            Ok(m) if linked(&m) => Kind::Link,
            Ok(m) if m.is_dir() => Kind::Folder,
            Ok(m) if m.is_file() => Kind::File,
            _ => Kind::Unreadable,
        };
        items.push(Item {
            name: entry.file_name().to_string_lossy().into_owned(),
            path: entry.path(),
            kind,
        });
    }
    if errors > 0 {
        items.push(Item {
            kind: Kind::Unreadable,
            path: path.into(),
            name: format!("{errors} 项无法读取"),
        });
    }
    items.sort_unstable_by(|a, b| {
        b.folder()
            .cmp(&a.folder())
            .then_with(|| natural_cmp(&a.name, &b.name))
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(items)
}

impl Files {
    pub(super) fn reset(&mut self) {
        *self = Self {
            generation: self.generation.wrapping_add(1),
            ..Self::default()
        };
    }

    pub(super) fn poll(&mut self, handle: &AppHandle<Root>, path: &Path) -> bool {
        if self.queue.is_none() {
            self.model = TreeModel::new().key("workspace-tree");
            let token = Arc::downgrade(&self.token);
            let back = handle.clone();
            self.queue = Some(task::queue(
                "openo1-folder",
                move |(parent, path): Request| {
                    if token.strong_count() == 0 {
                        return ControlFlow::Break(());
                    }
                    let result = read(&path, &token);
                    let ticket = token.clone();
                    back.update(move |root, tx| {
                        let files = &mut root.ui.editor.explorer.tree;
                        if !ticket.ptr_eq(&Arc::downgrade(&files.token)) {
                            return;
                        }
                        match result {
                            Ok(items) => files.batches.push_back(Batch {
                                parent,
                                entries: items.into_iter(),
                            }),
                            Err(reason) => files.failed(parent.as_deref(), reason),
                        }
                        tx.request_poll();
                    });
                    ControlFlow::Continue(())
                },
            ));
            self.enqueue(None, path.to_owned());
            return true;
        }
        let Some(batch) = self.batches.front_mut() else {
            return false;
        };
        self.revision = self.revision.wrapping_add(1);
        let parent = batch.parent.as_deref();
        // No cap on folder size. Amortise insertion across frames so large
        // generated directories cannot monopolise the event loop.
        for item in batch.entries.by_ref().take(1024) {
            // Rune dispatches a click to its model before running our callbacks.
            // A stale event must not select the same index in a refreshed tree.
            let id = format!("entry-{}-{}", self.generation, self.model.len());
            if item.folder() {
                self.model.insert_branch(parent, id, item);
            } else {
                self.model.insert(parent, id, item);
            }
        }
        if batch.entries.len() == 0 {
            if let Some(id) = parent {
                let populated = self.model.has_children(id);
                if let Some(item) = self.model.get_mut(id) {
                    item.kind = if populated { Kind::Loaded } else { Kind::Empty };
                }
            } else {
                self.ready = true;
            }
            self.batches.pop_front();
        }
        if !self.batches.is_empty() {
            handle.wake();
        }
        true
    }

    fn enqueue(&mut self, id: Option<&str>, path: PathBuf) {
        if self
            .queue
            .as_ref()
            .is_none_or(|q| q.send((id.map(str::to_owned), path)).is_err())
        {
            self.failed(id, "无法启动目录读取任务。".into());
        }
    }

    fn failed(&mut self, parent: Option<&str>, reason: String) {
        self.revision = self.revision.wrapping_add(1);
        if let Some(id) = parent {
            self.model.set_expanded(id, false);
            if let Some(item) = self.model.get_mut(id) {
                item.kind = Kind::Folder;
            }
        }
        self.error = Some(reason);
    }
}

fn selected(root: &mut Root, id: &str, tx: &mut Tx) {
    let ex = &root.ui.editor.explorer;
    if !ex.current(&root.app) {
        return;
    }
    let Some(item) = ex.tree.model.get(id) else {
        return;
    };
    match item.kind {
        Kind::File => open_local(root, item.path.clone(), None, tx),
        Kind::Link => root.app.toast(
            ToastKind::Info,
            "链接或重解析点不会自动打开，请选择原文件。",
        ),
        Kind::Unreadable => root
            .app
            .toast(ToastKind::Warning, "无法读取该项，请检查访问权限。"),
        _ => {}
    }
}

pub(super) fn view(root: &Root, width: f32) -> El {
    let files = &root.ui.editor.explorer.tree;
    let mut pane = col()
        .key("workspace-files-view")
        .w_full()
        .min_w(0.0)
        .grow(1.0)
        .min_h(0.0);
    if let Some(error) = &files.error {
        pane = pane.child(widgets::banner(error, widgets::Tone::Danger));
    }
    if files.model.is_empty() {
        return if files.error.is_some() {
            pane.child(widgets::button_tx(
                "重试",
                widgets::Tone::Ghost,
                super::refresh,
            ))
        } else if files.ready {
            pane.child(widgets::caption("此目录为空").padding(10.0))
        } else {
            pane.child(motion::status_text(
                widgets::caption("正在读取目录…").padding(10.0),
            ))
        };
    }
    // Unrelated view commits (especially incoming chat tokens) can reuse the
    // tree. Scroll and viewport handling remain owned by Rune's virtual list.
    let display = tokens::display_preferences();
    let version = (
        files.generation,
        files.revision,
        files.model.cursor(),
        width < 360.0,
        display.local.appearance as u8,
        display.reduced_motion(),
        display.reduced_transparency(),
    );
    pane.child(rune::memo("workspace-tree", version, || {
        build_tree(root, width)
    }))
}

fn build_tree(root: &Root, width: f32) -> El {
    let t = tokens::tokens();
    let k = kit::neutral_kit();
    let mut style = TreeStyle::from_kit(k)
        .label(tokens::body(), t.text_secondary, t.accent_text)
        .chevron_colors(t.text_tertiary, t.accent_text)
        .hover(t.press_overlay)
        .radius(tokens::RADIUS_SM)
        .gap(5.0);
    style.row_height = 30.0;
    style.indent = if width < 360.0 { 10.0 } else { 14.0 };
    style.guide = t.separator;
    style.selected = t.accent_soft;
    Tree::new(
        |r: &Root| &r.ui.editor.explorer.tree.model,
        |r: &mut Root| &mut r.ui.editor.explorer.tree.model,
        |item| item.name.as_str(),
    )
    .name("文件和文件夹")
    .style(style)
    .row(move |item, r| {
        let glyph = match r.expanded {
            Some(true) => &glyphs::FOLDER_OPEN,
            Some(false) => &glyphs::FOLDER,
            None => file_icon(&item.name),
        };
        let row = TreeItem::new(&item.name)
            .icon(glyph)
            .icon_color(if item.folder() {
                t.accent_text
            } else {
                t.text_tertiary
            });
        match item.kind {
            Kind::Reading => row.badge("读取中"),
            Kind::Empty if r.expanded == Some(true) => row.badge("空"),
            Kind::Link => row.badge("链接").label_color(t.text_tertiary),
            Kind::Unreadable => row.badge("不可用").label_color(t.text_tertiary),
            _ => row,
        }
    })
    .on_toggle(|root, id, open, _| {
        if !root.ui.editor.explorer.current(&root.app) {
            return;
        }
        let files = &mut root.ui.editor.explorer.tree;
        files.revision = files.revision.wrapping_add(1);
        if open
            && let Some(item) = files.model.get_mut(id)
            && item.kind == Kind::Folder
        {
            item.kind = Kind::Reading;
            let path = item.path.clone();
            files.error = None;
            files.enqueue(Some(id), path);
        }
    })
    .on_select(|root, id, tx| {
        // Arrow-key navigation moves the cursor without leaving the tree.
        if !tx.key_on_focused() {
            selected(root, id, tx);
        }
    })
    .on_open(selected)
    .scroll_bar(true)
    .build(root, k)
    .grow(1.0)
    .min_h(0.0)
}
