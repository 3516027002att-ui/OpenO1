//! A selection is captured only on explicit action. Previewing a replacement
//! freezes the target, not the document. A real edit invalidates the preview.
use super::{Buffer, Document, Space, changed, show, workspace};
use crate::api::dto::InlineAnnotation;
use crate::app::{RightTab, Screen, ToastKind};
use crate::ui::{Root, adapter, icons, tokens, widgets};
use rune::{El, Tx, col, el, row, text};
use std::ops::Range;

pub(super) struct Proposal {
    scope: Scope,
    id: u64,
    revision: u64,
    range: Range<usize>,
    before: String,
    after: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Scope {
    screen: Screen,
    daemon: u64,
    generation: u64,
    temporary: Option<u64>,
}

impl Scope {
    fn current(root: &Root) -> Self {
        let app = &root.app;
        let screen = app.nav.screen;
        Self {
            screen,
            daemon: app.conn.daemon_generation,
            generation: if screen == Screen::Work {
                app.works.selection_generation()
            } else {
                app.chat.generation
            },
            temporary: (screen == Screen::Chat && app.nav.temporary)
                .then_some(app.nav.temporary_serial),
        }
    }
}

pub(super) fn retire_stale(root: &mut Root) -> bool {
    if root
        .ui
        .editor
        .proposal
        .as_ref()
        .is_some_and(|p| p.scope != Scope::current(root))
    {
        root.ui.editor.proposal = None;
        return true;
    }
    false
}

fn permits(doc: &Document, app: &crate::app::AppState) -> bool {
    !doc.temporary
        || (app.nav.screen == Screen::Chat
            && app.nav.temporary
            && doc.temporary_serial == Some(app.nav.temporary_serial))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ui) struct Target {
    pub id: u64,
    revision: u64,
    start: usize,
    end: usize,
    pub backward: bool,
}

fn active(root: &Root) -> Option<(u64, &Document)> {
    let editor = &root.ui.editor;
    let id = editor.active?;
    let doc = editor.docs.get(&id)?;
    if !permits(doc, &root.app) {
        return None;
    }
    Some((id, doc))
}

pub(in crate::ui) fn target(root: &Root, focused: bool) -> Option<Target> {
    let (id, doc) = active(root)?;
    let Buffer::Text { edit, .. } = &doc.buffer else {
        return None;
    };
    if edit.is_composing() || edit.anchor == edit.focus || !doc.visible {
        return None;
    }
    if focused
        && (!edit.focused
            || root.ui.editor.space != Space::Edit
            || root.app.nav.right_tab != RightTab::Editor
            || root.app.prefs.right_collapsed)
    {
        return None;
    }
    let (start, end) = edit.range();
    Some(Target {
        id,
        revision: doc.revision,
        start,
        end,
        backward: edit.anchor > edit.focus,
    })
}

pub(in crate::ui) fn selection(root: &Root, expected: Target) -> Option<InlineAnnotation> {
    if target(root, false) != Some(expected) {
        return None;
    }
    let (_, doc) = active(root)?;
    let Buffer::Text { edit, .. } = &doc.buffer else {
        return None;
    };
    let mut name = doc.name();
    if root.app.nav.screen == Screen::Work
        && !doc.scratch
        && let Some(project) = root.app.nav.work_project().as_ref()
        && let Some(dir) = root
            .app
            .projects
            .iter()
            .find(|p| &p.id == project)
            .and_then(|p| p.workspace_path.as_deref())
            .filter(|d| !d.is_empty())
        && let Ok(relative) = doc.path.strip_prefix(dir)
        && relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        name = relative.to_string_lossy().into_owned();
    }
    Some(InlineAnnotation {
        id: root.app.next_idempotency_key(),
        target_node_id: format!("{}:{}", doc.origin, doc.revision),
        quote: edit.selected().to_string(),
        note: String::new(),
        reply: false,
        start_offset: u32::try_from(expected.start).ok(),
        end_offset: u32::try_from(expected.end).ok(),
        source_file: Some(name),
        source_line: u32::try_from(edit.line_of_byte(expected.start) + 1).ok(),
    })
}

/// A file name in imported history is display-only. Resolve exclusively to a
/// live buffer with the same opaque identity, checked revision and bytes.
pub(in crate::ui) fn locate_quote(root: &mut Root, ann: &InlineAnnotation, tx: &mut Tx) -> bool {
    let Some((origin, revision)) = ann.target_node_id.rsplit_once(':') else {
        return false;
    };
    let (Ok(revision), Some(a), Some(b)) =
        (revision.parse::<u64>(), ann.start_offset, ann.end_offset)
    else {
        return false;
    };
    let Some((&id, doc)) = root
        .ui
        .editor
        .docs
        .iter_mut()
        .find(|(_, d)| d.origin == origin)
    else {
        return false;
    };
    if !doc.visible || !permits(doc, &root.app) {
        return false;
    }
    let Buffer::Text { edit, .. } = &mut doc.buffer else {
        return false;
    };
    let (start, end) = (a as usize, b as usize);
    if doc.revision != revision
        || edit.is_composing()
        || edit.text.get(start..end) != Some(&ann.quote)
    {
        return false;
    }
    edit.set_selection(start, end);
    doc.update_caret();
    show(root, id);
    workspace::reveal(id, ann.source_line.unwrap_or(1) as usize, tx);
    true
}

pub(in crate::ui) fn propose(root: &mut Root, expected: Target, after: String) {
    if target(root, false) != Some(expected)
        || adapter::first_turn_has_file(&root.ui.first_turn, expected.id)
    {
        root.app
            .toast(ToastKind::Warning, "目标选区已改变或正在发送，请重新选择。");
        return;
    }
    let Some((id, doc)) = active(root) else {
        return;
    };
    let Buffer::Text { edit, .. } = &doc.buffer else {
        return;
    };
    if edit.selected() == after {
        root.app.toast(ToastKind::Info, "选中的内容与原文相同。");
        return;
    }
    root.ui.editor.proposal = Some(Proposal {
        scope: Scope::current(root),
        id,
        revision: doc.revision,
        range: expected.start..expected.end,
        before: edit.selected().into(),
        after,
    });
    show(root, id);
}

fn accept(root: &mut Root, id: u64, tx: &mut Tx) {
    if retire_stale(root) {
        return;
    }
    let ed = &mut root.ui.editor;
    if ed.active != Some(id)
        || ed.proposal.as_ref().is_none_or(|p| p.id != id)
        || ed.space != Space::Edit
        || adapter::first_turn_has_file(&root.ui.first_turn, id)
    {
        return;
    }
    let Some(doc) = ed.docs.get_mut(&id) else {
        return;
    };
    let Buffer::Text { edit, .. } = &mut doc.buffer else {
        return;
    };
    if edit.is_composing() || doc.saving {
        root.app.toast(ToastKind::Info, if doc.saving { "正在写入文件，请稍候。" } else { "请先完成输入。" });
        return;
    }
    let Some(p) = ed.proposal.take() else { return };
    if doc.revision != p.revision || edit.text.get(p.range.clone()) != Some(&p.before) {
        root.app
            .toast(ToastKind::Warning, "原文已变化，请重新选择要替换的文字。");
        return;
    }
    let start = p.range.start;
    let line = edit.line_of_byte(start) + 1;
    edit.undo_group(|e| {
        e.set_selection(start, p.range.end);
        e.insert(&p.after);
    });
    edit.set_selection(start, start + p.after.len());
    changed(root, id, tx);
    workspace::reveal(id, line, tx);
    root.app
        .toast(ToastKind::Success, "已更新编辑稿，可按 Ctrl + Z 撤销。");
}

pub(super) fn review(root: &Root, id: u64) -> Option<El> {
    let p = root
        .ui
        .editor
        .proposal
        .as_ref()
        .filter(|p| p.id == id && p.scope == Scope::current(root))?;
    let t = tokens::tokens();
    let doc = root.ui.editor.docs.get(&id)?;
    let disabled = doc.saving || adapter::first_turn_has_file(&root.ui.first_turn, id);
    let snippet = |title: &str, source: &str, bg: rune::Color| {
        col()
            .w_full()
            .min_w(0.0)
            .padding(8.0)
            .gap(4.0)
            .radius(8.0)
            .fill(bg)
            .child(widgets::caption(title))
            .child(
                text(source.to_owned())
                    .font(tokens::mono())
                    .color(t.text)
                    .wrap_anywhere()
                    .selectable(true),
            )
    };
    Some(
        col()
            .key("editor-review")
            .w_full()
            .min_w(0.0)
            .px(8.0)
            .py(6.0)
            .gap(6.0)
            .child(
                row()
                    .w_full()
                    .items_center()
                    .gap(5.0)
                    .child(icons::icon("changes", 16.0, t.text_secondary))
                    .child(text("替换选区").font(tokens::body()).color(t.text))
                    .child(el().grow(1.0))
                    .child(
                        widgets::button("取消", widgets::Tone::Ghost, |r| {
                            r.ui.editor.proposal = None
                        })
                        .key("editor-reject"),
                    )
                    .child(
                        widgets::button_tx(
                            "采用改稿",
                            widgets::Tone::Secondary,
                            move |r, tx| accept(r, id, tx),
                        )
                        .key("editor-accept")
                        .disabled(disabled),
                    ),
            )
            .child(
                col()
                    .key("editor-review-scroll")
                    .w_full()
                    .max_h(204.0)
                    .min_h(0.0)
                    .scroll(rune::ScrollSpec::default())
                    .gap(5.0)
                    .child(snippet("原文", &p.before, t.diff_del_bg))
                    .child(snippet("改稿", &p.after, t.diff_add_bg)),
            ),
    )
}
