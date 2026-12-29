use super::{Destination, insert, running};
use crate::api::dto::InlineAnnotation;
use crate::app::{Screen, ToastKind};
use crate::ui::editor::collaboration::{self, Target};
use crate::ui::state::PendingQuote;
use crate::ui::{Root, editor, icons, motion, tokens};
use rune::{Cx, El, Tx, row, text};

/// Rune returns ranges local to rendered text runs, which may not be byte
/// ranges of the original Markdown. Only retain unambiguous source offsets.
pub(in crate::ui) fn selectable(body: El, id: String, work: Option<String>) -> El {
    body.selectable(true)
        .selection_group(true)
        .on_selection_change(move |root: &mut Root, change, _| {
            if change.dragging() || change.cleared() {
                if root
                    .ui
                    .pending_quote
                    .as_ref()
                    .is_some_and(|q| q.node_id == id)
                {
                    root.ui.pending_quote = None;
                }
                return;
            }
            let Some(sel) = change.selection() else {
                return;
            };
            if sel.text().trim().is_empty() || sel.truncated() {
                root.ui.pending_quote = None;
                if sel.truncated() {
                    root.app
                        .toast(ToastKind::Info, "选区未被完整读取，请分段引用。");
                }
                return;
            }
            let quote = sel.text();
            let source = super::snippet::source(root, &id, work.as_deref());
            let offsets = source.and_then(|s| {
                if let [part] = sel.texts()
                    && part.len() == s.len()
                    && s.get(part.range()) == Some(quote)
                {
                    return Some(part.range());
                }
                let mut matches = s.match_indices(quote);
                let start = matches.next()?.0;
                matches
                    .next()
                    .is_none()
                    .then_some(start..start + quote.len())
            });
            root.ui.pending_quote = Some(PendingQuote {
                daemon: root.app.conn.daemon_generation,
                node_id: id.clone(),
                quote: quote.to_string(),
                start_offset: offsets.as_ref().and_then(|r| r.start.try_into().ok()),
                end_offset: offsets.and_then(|r| r.end.try_into().ok()),
                backward: sel.backward(),
                screen: root.app.nav.screen,
                generation: if work.is_some() || root.app.nav.screen == Screen::Work {
                    root.app.works.selection_generation()
                } else {
                    root.app.chat.generation
                },
                work: work.clone(),
            });
        })
}

fn pending(root: &Root) -> Option<&PendingQuote> {
    let q = root.ui.pending_quote.as_ref()?;
    if q.screen != root.app.nav.screen || q.daemon != root.app.conn.daemon_generation {
        return None;
    }
    let valid = match &q.work {
        None if q.node_id == "terminal:agent" => {
            crate::ui::workdesk::work_conversation_visible(root)
                && root.ui.workspace.meta_for == Some(root.app.works.selection_generation())
                && q.generation == root.app.works.selection_generation()
        }
        None if q.node_id.starts_with("terminal:") => {
            !root.app.prefs.right_collapsed
                && root.app.nav.right_tab == crate::app::RightTab::Editor
                && root.ui.editor.terminal_source() == Some(q.node_id.as_str())
                && q.generation
                    == if q.screen == Screen::Work {
                        root.app.works.selection_generation()
                    } else {
                        root.app.chat.generation
                    }
        }
        Some(id) => {
            (crate::ui::workdesk::conversation::central_node(root, &q.node_id)
                || crate::ui::workdesk::conversation::panel_node(root, &q.node_id))
                && root.app.works.selected.as_ref() == Some(id)
                && q.generation == root.app.works.selection_generation()
        }
        None => {
            root.app.nav.screen == Screen::Chat
                && q.generation == root.app.chat.generation
                && root.app.draft_owner.is_some()
                && super::snippet::source(root, &q.node_id, None).is_some()
        }
    };
    valid.then_some(q)
}

pub(in crate::ui) fn retire_stale(root: &mut Root) -> bool {
    if root.ui.pending_quote.is_some() && pending(root).is_none() {
        root.ui.pending_quote = None;
        return true;
    }
    false
}

#[derive(Clone, Copy)]
enum Action {
    Add(Destination),
    Comment(Destination),
    Reply(Destination),
    Replace(Target),
    Open,
    Copy,
}

fn act(root: &mut Root, tx: &mut Tx, source: Option<Target>, action: Action) {
    let mut ann = if let Some(expected) = source {
        let Some(a) = collaboration::selection(root, expected) else {
            root.app.toast(ToastKind::Info, "选区已变化，请重新选择。");
            return;
        };
        a
    } else {
        let Some(q) = pending(root) else { return };
        InlineAnnotation {
            id: root.app.next_idempotency_key(),
            target_node_id: q.node_id.clone(),
            quote: q.quote.clone(),
            reply: false,
            note: String::new(),
            start_offset: q.start_offset,
            end_offset: q.end_offset,
            source_file: None,
            source_line: None,
        }
    };
    match action {
        Action::Copy => {
            tx.copy(ann.quote);
            return;
        }
        Action::Replace(target) => collaboration::propose(root, target, ann.quote),
        Action::Open => {
            let name = super::snippet::name(root, &ann);
            editor::scratch(root, name, ann.quote);
        }
        Action::Add(dest) | Action::Reply(dest) | Action::Comment(dest) => {
            ann.reply = matches!(action, Action::Reply(_));
            let note = !matches!(action, Action::Add(_));
            insert(root, tx, dest, ann, note, source.map(|s| s.id));
            return;
        }
    }
    tx.clear_text_selection();
    root.ui.pending_quote = None;
}

fn control(
    source: Option<Target>,
    action: Action,
    key: &'static str,
    glyph: &'static str,
    label: &'static str,
    hint: &'static str,
) -> El {
    let t = tokens::tokens();
    let mut button = row()
        .key(key)
        .role("button")
        .label(hint)
        .help(hint)
        .focusable(true)
        .keeps_text_selection()
        .items_center()
        .gap(4.0)
        .px(6.0)
        .h(28.0)
        .radius(7.0)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .motion(motion::indicator())
        .press_scale(motion::PRESS_SCALE)
        .child(icons::icon(glyph, 14.0, t.text_secondary));
    if !label.is_empty() {
        button = button.child(text(label).font(tokens::caption()).color(t.text));
    }
    button.on_press(move |root: &mut Root, tx: &mut Tx| act(root, tx, source, action))
}

pub(in crate::ui) fn toolbar(root: &Root, cx: &Cx<Root>) -> Option<El> {
    let app = &root.app;
    if !matches!(app.nav.screen, Screen::Chat | Screen::Work)
        || root.ui.tree_modal_open
        || root.ui.shortcuts_open
        || root.ui.screenshot_menu_open
        || root.ui.shell.project_form
        || (!app.prefs.right_collapsed
            && app.nav.right_tab == crate::app::RightTab::Editor
            && root.ui.editor.reviewing())
    {
        return None;
    }
    let message = pending(root);
    let source = if message.is_none() {
        collaboration::target(root, true)
    } else {
        None
    };
    let (rects, backward, viewport) = if let Some(q) = message {
        let parent = match (&q.work, q.node_id.as_str()) {
            (_, "terminal:local") => "terminal-output",
            (_, "terminal:agent") => "terminal-agent-commands",
            (Some(_), id) if crate::ui::workdesk::conversation::central_node(root, id) => {
                crate::ui::workdesk::conversation::SCROLL
            }
            (Some(_), _) => crate::ui::workdesk::conversation::PANEL_SCROLL,
            _ => "messages-scroll",
        };
        (cx.selection_rects(), q.backward, cx.window_layout(parent))
    } else if let Some(file) = source {
        (
            cx.field_selection_rects(&format!("editor-text-{}", file.id)),
            file.backward,
            cx.window_layout(&format!("editor-scroll-{}", file.id)),
        )
    } else {
        return None;
    };
    let [vx, vy, vw, vh] = viewport.unwrap_or([
        0.0,
        tokens::CHROME_H,
        cx.window_width(),
        cx.window_height() - tokens::CHROME_H,
    ]);
    let visible =
        |r: &&[f32; 4]| r[1] + r[3] > vy && r[1] < vy + vh && r[0] + r[2] > vx && r[0] < vx + vw;
    let [x, y, w, h] = *if backward {
        rects.iter().find(visible)
    } else {
        rects.iter().rev().find(visible)
    }?;
    let t = tokens::tokens();
    let dest = if app.nav.screen == Screen::Chat {
        Destination::Chat
    } else if running(root) {
        Destination::Steer
    } else {
        Destination::Launch
    };
    let mut bar = row()
        .key("selection-toolbar")
        .role("toolbar")
        .label("选区操作")
        .keeps_text_selection()
        .hit()
        .raise()
        .items_center()
        .h(36.0)
        .gap(1.0)
        .px(4.0)
        .radius(11.0)
        .fill(t.card)
        .border(1.0, t.separator)
        .shadow(3.0, 12.0, t.text.alpha(0.13));
    let attached = source.is_some_and(|s| dest.attached(root, s.id));
    let (label, hint) = match dest {
        _ if attached => ("引用", "移除此文件的全文附件，仅引用选区"),
        Destination::Chat => ("加入 Chat", "添加到当前 Chat"),
        Destination::Launch => ("加入 Work", "添加到新任务"),
        Destination::Steer => ("追加", "追加到运行中的任务"),
    };
    bar = bar
        .child(control(
            source,
            Action::Add(dest),
            "quote-add",
            "plus",
            label,
            hint,
        ))
        .child(control(
            source,
            Action::Comment(dest),
            "quote-comment",
            "comment",
            "批注",
            if attached {
                "仅引用选区批注，移除此文件的全文附件"
            } else {
                "为选区添加批注"
            },
        ))
        .child(control(
            source,
            Action::Reply(dest),
            "quote-reply",
            "reply",
            "回复",
            if attached {
                "仅回复选区，移除此文件的全文附件"
            } else {
                "引用选区并回复"
            },
        ));
    let mut width = if attached { 194.0 } else { 228.0 };
    if dest == Destination::Steer {
        bar = bar.child(control(
            source,
            Action::Add(Destination::Launch),
            "quote-launch",
            "compose",
            "新任务",
            "添加到新任务",
        ));
        width += 66.0;
    }
    if message.is_some_and(|q| !q.node_id.starts_with("terminal:")) {
        if let Some(target) = collaboration::target(root, false) {
            bar = bar.child(control(
                source,
                Action::Replace(target),
                "quote-replace",
                "changes",
                "替换",
                "预览替换编辑器选区",
            ));
            width += 55.0;
        }
        bar = bar.child(control(
            source,
            Action::Open,
            "quote-edit",
            "pencil",
            "",
            "在编辑器中打开选区",
        ));
        width += 27.0;
    }
    bar = bar.child(control(
        source,
        Action::Copy,
        "quote-copy",
        "copy",
        "",
        "复制选区",
    ));
    let left =
        (x + w.min(vw) / 2.0 - width / 2.0).clamp(8.0, (cx.window_width() - width - 8.0).max(8.0));
    // Prefer the outside of the whole selection. In particular Ctrl+A on a
    // short document should not cover its first two lines with the toolbar.
    let first = rects.iter().find(visible)?;
    let last = rects.iter().rev().find(visible)?;
    let above = first[1] - 42.0;
    let below = last[1] + last[3] + 6.0;
    let top = if above >= vy && (backward || below + 36.0 > vy + vh) {
        above
    } else if below + 36.0 <= vy + vh {
        below
    } else if y >= vy + 43.0 {
        y - 42.0
    } else {
        y + h + 6.0
    };
    let top = top.clamp(
        tokens::CHROME_H,
        (cx.window_height() - 44.0).max(tokens::CHROME_H),
    );
    Some(motion::popover(bar.pin(Some(left), Some(top), None, None)))
}
