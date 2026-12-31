//! The selection toolbar is independent of the composer. Only an explicit
//! action snapshots a selection into the currently bound draft.
mod snippet;
mod toolbar;
pub(super) use toolbar::{retire_stale, selectable, toolbar};

use crate::api::dto::{InlineAnnotation, WorkStatus};
use crate::app::{RightTab, Screen, ToastKind};
use crate::ui::{Root, editor::collaboration, icons, shell, tokens};
use rune::{El, TextEdit, Tx, auto_grow, col, row, text, text_input};
use std::collections::HashMap;

type Notes = HashMap<String, TextEdit>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Chat,
    Launch,
    Steer,
}

impl Destination {
    fn attached(self, root: &Root, id: u64) -> bool {
        let same = |other| root.ui.editor.same_file(id, other);
        match self {
            Self::Chat => root
                .app
                .composer
                .attachments
                .iter()
                .any(|file| same(file.draft_id)),
            Self::Launch => crate::ui::editor::work_files(root)
                .iter()
                .any(|file| same(file.draft_id)),
            Self::Steer => root
                .app
                .works
                .injections
                .active
                .files
                .iter()
                .any(|file| same(file.draft_id)),
        }
    }

    fn detach(self, root: &mut Root, id: u64) {
        let mut removed = std::collections::HashSet::new();
        let mut keep = |other| {
            if !root.ui.editor.same_file(id, other) {
                return true;
            }
            removed.insert(other);
            false
        };
        match self {
            Self::Chat => root
                .app
                .composer
                .attachments
                .retain(|file| keep(file.draft_id)),
            Self::Launch => {
                let owner = crate::ui::editor::work_owner(root);
                if let Some(files) = root.app.work_attachments.get_mut(&owner) {
                    files.retain(|file| keep(file.draft_id));
                    if files.is_empty() {
                        root.app.work_attachments.remove(&owner);
                    }
                }
            }
            Self::Steer => {
                // The launch draft and the steering message are independent.
                root.app
                    .works
                    .injections
                    .active
                    .files
                    .retain(|file| keep(file.draft_id));
                return;
            }
        }
        root.app
            .upload_queue
            .retain(|(queued, _)| !removed.contains(queued));
    }
    fn entries(self, root: &Root) -> &[InlineAnnotation] {
        match self {
            Self::Chat => &root.app.composer.annotations,
            Self::Launch => &root.ui.launch_quotes,
            Self::Steer => &root.app.works.injections.active.annotations,
        }
    }
    fn notes(self, root: &Root) -> &Notes {
        match self {
            Self::Chat => &root.ui.annotation_notes,
            Self::Launch => &root.ui.launch_notes,
            Self::Steer => &root.ui.inject_notes,
        }
    }
    fn draft(self, root: &mut Root) -> (&mut Vec<InlineAnnotation>, &mut Notes) {
        match self {
            Self::Chat => (
                &mut root.app.composer.annotations,
                &mut root.ui.annotation_notes,
            ),
            Self::Launch => (&mut root.ui.launch_quotes, &mut root.ui.launch_notes),
            Self::Steer => (
                &mut root.app.works.injections.active.annotations,
                &mut root.ui.inject_notes,
            ),
        }
    }
    fn key(self, root: &Root) -> String {
        match self {
            Self::Chat => "composer-input".into(),
            Self::Launch => "new-work-prompt".into(),
            Self::Steer => format!("inject-message-{}", root.app.works.selection_generation()),
        }
    }
    fn viewport(self) -> &'static str {
        match self {
            Self::Chat => "composer-extras",
            Self::Launch => "launch-quotes",
            Self::Steer => "steer-quotes",
        }
    }
}

pub(super) fn park(entries: &mut [InlineAnnotation], notes: &mut Notes) {
    for ann in entries {
        if let Some(edit) = notes.get_mut(&ann.id) {
            edit.finish_composition();
            ann.note = std::mem::take(&mut edit.text);
        }
    }
    notes.clear();
}
pub(super) fn restore(entries: &[InlineAnnotation], notes: &mut Notes) {
    notes.clear();
    notes.extend(
        entries
            .iter()
            .map(|a| (a.id.clone(), TextEdit::new(a.note.clone()))),
    );
}

fn running(root: &Root) -> bool {
    root.app.nav.screen == Screen::Work
        && root
            .app
            .injection_target(root.app.works.selection_generation())
        && root
            .app
            .selected_work()
            .is_some_and(|w| w.status == WorkStatus::Running)
}

fn insert(
    root: &mut Root,
    tx: &mut Tx,
    dest: Destination,
    entry: InlineAnnotation,
    note: bool,
    file: Option<u64>,
) {
    if dest == Destination::Launch && crate::ui::workdesk::in_conversation(root) {
        shell::new_work(root, tx);
    }
    if dest == Destination::Steer {
        if !running(root) {
            root.app
                .toast(ToastKind::Info, "任务已结束，请添加到新任务。");
            return;
        }
        if !crate::ui::workdesk::inline_steering(root) {
            root.ui.workspace.list_for = None;
            shell::show_panel(root, RightTab::Work);
        }
    }
    if let Some(id) = file.filter(|&id| dest.attached(root, id)) {
        dest.detach(root, id);
        if dest == Destination::Chat {
            crate::ui::adapter::persist_composer_draft_immediate(root);
        }
        root.app
            .toast(ToastKind::Info, "已移除此文件的全文附件，仅引用选区。");
    }
    let input = if note {
        format!("composer-ann-note-{}", entry.id)
    } else {
        dest.key(root)
    };
    let key = format!("composer-ann-{}", entry.id);
    root.ui.expanded_quote = None;
    let (list, notes) = dest.draft(root);
    notes.insert(entry.id.clone(), TextEdit::new(entry.note.clone()));
    list.push(entry);
    tx.clear_text_selection();
    root.ui.pending_quote = None;
    tx.scroll_into_view_in(dest.viewport(), key);
    tx.focus_when_shown(input, false);
    tx.request_poll();
}

pub(super) fn source(ann: &InlineAnnotation) -> String {
    if let Some(name) = &ann.source_file {
        return match ann.source_line {
            Some(n) => format!("{name} · 第 {n} 行"),
            None => name.clone(),
        };
    }
    match ann.target_node_id.as_str() {
        "terminal:agent" => "Agent 命令",
        "terminal:local" => "本机终端",
        id if id.starts_with("work:") => "任务回复",
        _ => "助手回复",
    }
    .into()
}

/// Earlier v1 services include target_node_id in model input and silently
/// drop the reply flag. Keep the original draft for receipts and retries,
/// and send only readable quotes to those services.
pub(super) fn legacy_body(text: &str, notes: &[InlineAnnotation]) -> String {
    let mut body = text.trim().to_owned();
    for ann in notes {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        let kind = if ann.reply {
            "回复"
        } else if ann.note.is_empty() {
            "引用"
        } else {
            "批注"
        };
        body.push_str(&format!(
            "【{kind} · {}】",
            source(ann).replace(['\r', '\n'], " ")
        ));
        for line in ann.quote.split('\n') {
            body.push_str("\n> ");
            body.push_str(line);
        }
        if !ann.note.is_empty() {
            body.push_str("\n\n");
            body.push_str(&ann.note);
        }
    }
    body
}

fn reveal(root: &mut Root, ann: &InlineAnnotation, tx: &mut Tx) {
    if ann.source_file.is_some() {
        if !collaboration::locate_quote(root, ann, tx) {
            root.app.toast(
                ToastKind::Info,
                "原文件已关闭或改过，引用仍保留选中时的原文。",
            );
        }
    } else if ann.target_node_id.starts_with("terminal:") {
        root.app
            .toast(ToastKind::Info, "终端内容随运行更新，已保留选中时的快照。");
    } else if let Some(rest) = ann.target_node_id.strip_prefix("work:") {
        let (id, suffix) = match rest.find('/') {
            Some(pos) => (&rest[..pos], &rest[pos..]),
            None => (rest, ""),
        };
        if let Some(worker_id) = suffix
            .strip_prefix('/')
            .filter(|s| !s.is_empty() && !s.contains('/'))
            && !suffix.starts_with("/message/")
            && suffix != "/stream"
            && root.app.works.selected.as_deref() == Some(id)
            && root
                .app
                .works
                .workers
                .get(worker_id)
                .is_some_and(|w| w.summary.as_deref().is_some_and(|s| !s.trim().is_empty()))
        {
            if !crate::ui::workdesk::work_conversation_visible(root) {
                root.ui.workspace.list_for = None;
                shell::show_panel(root, RightTab::Work);
            }
            let selection = root.app.works.selection_generation();
            root.ui.workspace.meta_for = Some(selection);
            tx.scroll_center_in(format!("work-meta-body-{selection}"), &ann.target_node_id);
            return;
        }
        if crate::ui::workdesk::conversation::central_node(root, &ann.target_node_id) {
            let scroll = crate::ui::workdesk::conversation::SCROLL;
            tx.release_stick_bottom(scroll);
            tx.scroll_center_in(scroll, &ann.target_node_id);
            return;
        }
        if crate::ui::workdesk::conversation::panel_node(root, &ann.target_node_id) {
            let scroll = crate::ui::workdesk::conversation::PANEL_SCROLL;
            tx.release_stick_bottom(scroll);
            tx.scroll_center_in(scroll, &ann.target_node_id);
            return;
        }
        if ann.target_node_id.contains("/message/") || ann.target_node_id.ends_with("/stream") {
            root.app.toast(ToastKind::Info, "这条消息已不在当前页，引用保留了选中的原文。");
            return;
        }
        if root.app.works.selected.as_deref() == Some(id) {
            root.ui.workspace.list_for = None;
            shell::show_panel(root, RightTab::Work);
            tx.scroll_center_in(
                crate::ui::workdesk::conversation::PANEL_SCROLL,
                &ann.target_node_id,
            );
        } else {
            root.app
                .toast(ToastKind::Info, "任务已切换，保留原回复快照。");
        }
    } else if let Some(key) = message_key(root, &ann.target_node_id) {
        tx.release_stick_bottom("messages-scroll");
        tx.scroll_center_in("messages-scroll", key);
    } else {
        root.app
            .toast(ToastKind::Info, "原消息不在当前窗口，引用仍保留原文。");
    }
}

fn message_key(root: &Root, target: &str) -> Option<String> {
    if let Some(turn) = target.strip_prefix("turn:") {
        if let Some(node) = root.app.visible_nodes().iter().find(|n| {
            n.role == crate::api::dto::ChatRole::Assistant
                && n.metadata
                    .get("turn_id")
                    .and_then(serde_json::Value::as_str)
                    == Some(turn)
        }) {
            return Some(format!("node-{}", node.id));
        }
        if root
            .app
            .chat
            .stopped
            .as_ref()
            .is_some_and(|s| s.turn_id == turn)
        {
            return Some("stopped".into());
        }
        if root
            .app
            .visible_live()
            .is_some_and(|l| l.turn_id.as_deref() == Some(turn))
        {
            return Some("live".into());
        }
        return None;
    }
    root.app.chat.node(target).map(|_| format!("node-{target}"))
}

pub(super) fn chat_row(root: &Root, ann: &InlineAnnotation, width: f32) -> El {
    entry(root, Destination::Chat, ann, width)
}

pub(super) fn work_list(root: &Root, steer: bool, width: f32) -> Option<El> {
    let dest = if steer {
        Destination::Steer
    } else {
        Destination::Launch
    };
    let entries = dest.entries(root);
    if entries.is_empty() {
        return None;
    }
    let mut list = col()
        .key(dest.viewport())
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .max_h(152.0)
        .gap(5.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });
    for ann in entries {
        list = list.child(entry(root, dest, ann, width));
    }
    Some(list)
}

fn entry(root: &Root, dest: Destination, ann: &InlineAnnotation, width: f32) -> El {
    let t = tokens::tokens();
    let name = source(ann);
    let preview: String = ann
        .quote
        .chars()
        .take(120)
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .collect();
    let reply = ann.reply;
    let selection = root.app.works.selection_generation();
    let origin = ann.id.clone();
    let id = ann.id.clone();
    let note_id = ann.id.clone();
    let remove = ann.id.clone();
    let page = root
        .ui
        .expanded_quote
        .as_ref()
        .filter(|(id, _)| id == &ann.id)
        .map(|(_, page)| *page);
    let key = format!("composer-ann-{}", ann.id);
    let mut strip = row().w_full().min_w(0.0).items_center().gap(7.0).child(
        col()
            .min_w(0.0)
            .w((width * 0.36).clamp(78.0, 220.0))
            .gap(1.0)
            .role("button")
            .label(format!("定位来源 {name}"))
            .focusable(true)
            .help(format!("{name}\n{preview}"))
            .child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .gap(4.0)
                    .items_center()
                    .child(icons::icon(
                        if reply { "reply" } else { "quote" },
                        13.0,
                        t.accent_text,
                    ))
                    .child(
                        text(name)
                            .font(tokens::caption())
                            .color(t.accent_text)
                            .min_w(0.0)
                            .truncate_middle(),
                    ),
            )
            .child(
                text(preview)
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .truncate(),
            )
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                if let Some(ann) = dest.entries(root).iter().find(|a| a.id == origin).cloned() {
                    reveal(root, &ann, tx);
                }
            }),
    );
    if let Some(note) = dest.notes(root).get(&ann.id) {
        let field = text_input(note, tokens::body())
            .key(format!("composer-ann-note-{}", ann.id))
            .label(if reply {
                "回复选区"
            } else {
                "选区批注"
            })
            .placeholder(
                if reply {
                    "回复这段文字…"
                } else {
                    "添加批注…"
                },
                t.text_tertiary,
            )
            .color(t.text)
            .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
            .w_full()
            .min_w(0.0)
            .on_edit_opt(move |root: &mut Root| dest.draft(root).1.get_mut(&id))
            .on_input_change(move |root: &mut Root, _| {
                // Work validates the exact outgoing prompt on retry and
                // receipt. Sync only the changed note, never a file copy.
                let (entries, notes) = dest.draft(root);
                if let Some(editor) = notes.get(&note_id)
                    && let Some(a) = entries.iter_mut().find(|a| a.id == note_id)
                {
                    a.note.clone_from(&editor.text);
                }
            })
            .on_submit(move |root: &mut Root, tx| match dest {
                Destination::Chat if root.app.nav.screen == Screen::Chat => {
                    crate::ui::composer::send(root, tx)
                }
                Destination::Launch => crate::ui::workdesk::submit(root),
                Destination::Steer => crate::ui::right_panel::injection::send(root, selection),
                _ => {}
            });
        strip = strip.child(col().grow(1.0).min_w(0.0).child(auto_grow(field, 1, 4)));
    }
    let expanded = page.is_some();
    let toggle = ann.id.clone();
    let target = key.clone();
    strip = strip
        .child(
            icons::control(
                if expanded {
                    "chevron-up"
                } else {
                    "chevron-down"
                },
                if expanded {
                    "收起引用原文"
                } else {
                    "查看引用原文"
                },
                true,
            )
            .key(format!("expand-quote-{}", ann.id))
            .checked(expanded)
            .on_press(move |root: &mut Root, tx: &mut Tx| {
                root.ui.expanded_quote = (!expanded).then(|| (toggle.clone(), 0));
                tx.scroll_into_view_in(dest.viewport(), target.clone());
            }),
        )
        .child(
            icons::button("x", "移除引用", move |root| {
                if root
                    .ui
                    .expanded_quote
                    .as_ref()
                    .is_some_and(|(id, _)| id == &remove)
                {
                    root.ui.expanded_quote = None;
                }
                let (entries, notes) = dest.draft(root);
                entries.retain(|a| a.id != remove);
                notes.remove(&remove);
            })
            .key(format!("remove-quote-{}", ann.id)),
        );
    let mut card = col()
        .key(key)
        .w_full()
        .min_w(0.0)
        .px(7.0)
        .py(5.0)
        .radius(10.0)
        .fill(t.sidebar_bg)
        .gap(4.0)
        .child(strip);
    if let Some(page) = page {
        card = card.child(original(ann, page));
    }
    card
}

/// The preview follows the frozen quote, even if the file was edited or a
/// terminal has scrolled. Page by byte offset to bound layout and allocations
/// for a selection spanning an entire file. Never truncate the submitted text.
fn original(ann: &InlineAnnotation, page: usize) -> El {
    const PAGE: usize = 4096;
    let src = &ann.quote;
    let pages = src.len().div_ceil(PAGE).max(1);
    let page = page.min(pages - 1);
    let start = src.floor_char_boundary(page * PAGE);
    let end = src.floor_char_boundary((page + 1) * PAGE);
    let t = tokens::tokens();
    let body = col()
        .key(format!("quote-original-{}-{page}", ann.id))
        .min_w(0.0)
        .grow(1.0)
        .max_h(76.0)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        })
        .child(
            text(&src[start..end])
                .font(tokens::mono())
                .color(t.text)
                .selectable(true)
                .wrap_anywhere(),
        );
    let mut review = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(4.0)
        .child(body);
    if pages > 1 {
        let step = |name, hint, target: usize, enabled| {
            let id = ann.id.clone();
            icons::control(name, hint, enabled).on_press(move |r: &mut Root| {
                if let Some((current, n)) = &mut r.ui.expanded_quote
                    && current == &id
                    && enabled
                {
                    *n = target;
                }
            })
        };
        review = review
            .child(step(
                "chevron-left",
                "上一段引用原文",
                page.saturating_sub(1),
                page > 0,
            ))
            .child(
                text(format!("{}/{pages}", page + 1))
                    .font(tokens::caption())
                    .color(t.text_secondary),
            )
            .child(step(
                "chevron-right",
                "下一段引用原文",
                page + 1,
                page + 1 < pages,
            ));
    }
    review
}

fn quote_label(reply: bool, note: &str) -> El {
    let kind = if reply {
        "回复"
    } else if note.is_empty() {
        "引用"
    } else {
        "批注"
    };
    text(kind)
        .font(tokens::caption())
        .color(tokens::tokens().accent_text)
}

pub(super) fn work_prompt(work: &crate::api::dto::WorkRecord) -> El {
    work_instruction(&work.id, &work.prompt)
}

pub(super) fn work_instruction(key: &str, instruction: &str) -> El {
    let t = tokens::tokens();
    let display = tokens::display_preferences();
    rune::memo(
        format!("work-prompt-{key}"),
        (
            instruction,
            display.local.appearance as u8,
            display.local.reply_size,
        ),
        || {
            let body = |src: &str| {
                text(src.to_owned())
                    .font(tokens::body())
                    .color(t.text)
                    .selectable(true)
                    .wrap_anywhere()
            };
            let Some((prompt, quotes)) = openo1_protocol::work_quotes(instruction) else {
                return body(instruction);
            };
            let mut list = col().w_full().min_w(0.0).gap(6.0);
            if !prompt.is_empty() {
                list = list.child(body(prompt));
            }
            for item in quotes {
                let mut name = item.source_file.map_or_else(
                    || {
                        match item.source.as_deref() {
                            Some("agent_command") => "Agent 命令",
                            Some("local_terminal") => "本机终端",
                            _ => "任务回复",
                        }
                        .to_owned()
                    },
                    |s| s.into_owned(),
                );
                if let Some(n) = item.source_line {
                    name.push_str(&format!(" · 第 {n} 行"));
                }
                let mut card = col()
                    .w_full()
                    .min_w(0.0)
                    .padding(8.0)
                    .radius(8.0)
                    .fill(t.sidebar_bg)
                    .gap(4.0)
                    .child(
                        row()
                            .w_full()
                            .min_w(0.0)
                            .items_center()
                            .gap(5.0)
                            .child(quote_label(item.reply, &item.note))
                            .child(
                                text(name)
                                    .font(tokens::caption())
                                    .color(t.text_secondary)
                                    .min_w(0.0)
                                    .truncate_middle(),
                            ),
                    )
                    .child(
                        text(item.quote.into_owned())
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .wrap_anywhere()
                            .selectable(true),
                    );
                if !item.note.is_empty() {
                    card = card.child(body(&item.note));
                }
                list = list.child(card);
            }
            list
        },
    )
}

pub(super) fn sent(scope: &str, node: &crate::api::dto::ChatNode) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key(format!("{scope}/annotations"))
        .w_full()
        .gap(tokens::S1);
    for ann in &node.annotations {
        let node_id = node.id.clone();
        let id = ann.id.clone();
        let name = source(ann);
        let mut card = col()
            .w_full()
            .min_w(0.0)
            .padding(tokens::S2)
            .gap(3.0)
            .radius(tokens::RADIUS_SM)
            .fill(t.sidebar_bg)
            .child(
                row()
                    .role("button")
                    .label(format!("定位来源 {name}"))
                    .items_center()
                    .focusable(true)
                    .gap(4.0)
                    .child(icons::icon(
                        if ann.reply { "reply" } else { "quote" },
                        14.0,
                        t.accent_text,
                    ))
                    .child(quote_label(ann.reply, &ann.note))
                    .child(
                        text(name)
                            .font(tokens::caption())
                            .color(t.accent_text)
                            .min_w(0.0)
                            .truncate_middle(),
                    )
                    .on_press(move |r: &mut Root, tx: &mut Tx| {
                        if let Some(ann) = r
                            .app
                            .chat
                            .node(&node_id)
                            .and_then(|n| n.annotations.iter().find(|a| a.id == id))
                            .cloned()
                        {
                            reveal(r, &ann, tx);
                        }
                    }),
            )
            .child(
                col()
                    .w_full()
                    .max_h(114.0)
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(
                        text(ann.quote.clone())
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .selectable(true)
                            .wrap_anywhere(),
                    ),
            );
        if !ann.note.is_empty() {
            card = card.child(
                text(ann.note.clone())
                    .font(tokens::body())
                    .color(t.text)
                    .selectable(true)
                    .wrap_anywhere(),
            );
        }
        list = list.child(card);
    }
    list
}
