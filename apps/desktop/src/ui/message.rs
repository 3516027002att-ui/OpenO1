//! One chat node, the live streaming row, activity summaries and disclosures.
//!
//! Conditional rendering rule: a thinking disclosure, a tool row or a reaction
//! row only exists when there is data for it — no empty placeholders.
//!
//! Keys are scoped by node id so two rows never collide.

mod linked_works;
mod tools;
use linked_works::Operation;

use std::borrow::Cow;

use rune::{El, ScrollSpec, SurfaceFit, Tx, auto_grow, col, el, row, text, text_input};
use serde_json::Value;

use crate::api::dto::{ChatNode, ChatRole, ContentItem, NodeVisibility};
use crate::app::Command;
use crate::app::state::{LiveSegment, LiveTurn, StoppedReply, ToolCallView};
use crate::app::thinking::Reasoning;
use crate::ui::Root;
use crate::ui::state::ImportedArchiveState;
use crate::ui::{adapter, inline_files, kit, motion, tokens, widgets};

const REACTION_CHOICES: [&str; 5] = ["👍", "🎯", "🤔", "❤️", "😂"];

pub(in crate::ui) fn activity_toggle(icon: &'static str, label: &str, expanded: bool) -> El {
    tools::toggle(icon, label, expanded)
}

pub(in crate::ui) fn activity_name(name: &str) -> &'static str {
    tools::activity_name(name)
}

pub(in crate::ui) fn elapsed_label(ms: u64) -> String {
    match ms {
        0..=999 => format!("{ms} 毫秒"),
        1000..=59999 => format!("{} 秒", ms / 1000),
        60000..=3599999 => format!("{} 分 {} 秒", ms / 60000, ms / 1000 % 60),
        _ => format!("{} 小时 {} 分", ms / 3600000, ms / 60000 % 60),
    }
}

fn live_elapsed_label(ms: u64) -> String {
    match ms {
        0..=59999 => format!("{} 秒", ms / 1000),
        60000..=3599999 => format!("{} 分 {} 秒", ms / 60000, ms / 1000 % 60),
        _ => format!("{} 小时 {} 分", ms / 3600000, ms / 60000 % 60),
    }
}

#[derive(Clone, Copy)]
enum ThinkingLabel {
    Default,
    Running(u64),
    Done(u64),
}

fn node_thinking_ms(node: &ChatNode) -> Option<u64> {
    if node.role != ChatRole::Assistant
        || node.metadata.get("source").and_then(Value::as_str) == Some("work_report")
    {
        return None;
    }
    node.metadata.get("thinking_ms").and_then(Value::as_u64).filter(|&ms| ms >= 1000)
}

fn elapsed_caption(key: String, label: &str, ms: u64) -> El {
    let t = tokens::tokens();
    text(format!("{label} {}", elapsed_label(ms)))
        .key(key)
        .font(tokens::tabular(tokens::caption()))
        .color(t.text_tertiary)
}

fn expects_openui(node: &ChatNode) -> bool {
    node.role == ChatRole::Assistant
        && node.metadata.get("openui_blocks").and_then(Value::as_u64).is_some_and(|n| n > 0)
}

pub fn node_row(root: &Root, node: &ChatNode, width: f32) -> El {
    let hovered = root.ui.hover_node.as_deref() == Some(node.id.as_str());
    let menu_open = root.ui.node_menu_open.as_deref() == Some(node.id.as_str());
    let actions_visible = hovered || menu_open;
    let editing = root.ui.editing_node.as_deref() == Some(node.id.as_str());
    let disclosure = node_disclosure(root, node);
    let thinking_ms = node_thinking_ms(node);
    let siblings = root.app.chat.sibling_branches(&node.id);
    let has_imported_reasoning = node.metadata.get("imported_reasoning").is_some();
    let build = || {
        build_node(
            root,
            node,
            width,
            actions_visible,
            menu_open,
            editing,
            disclosure,
            thinking_ms,
            siblings.as_ref(),
        )
    };

    // Keep mutable controls, disclosures, tool calls, imported archives and
    // asynchronously loaded images out of the memo.
    if actions_visible
        || editing
        || node.visibility == NodeVisibility::Reverted
        || siblings.is_some()
        || !node.annotations.is_empty()
        || !node.attachments.is_empty()
        || inline_files::layout(root, node).is_some()
        || !node.reactions.is_empty()
        || !node.tool_calls.is_empty()
        || has_imported_reasoning
        || expects_openui(node)
        || crate::ui::openui::node_has_openui(root, &node.id, &node.content_text)
    {
        return build();
    }

    // A snapshot can correct content under the same ID, even at equal
    // byte length. Include every displayed value and app-local preference.
    let display = tokens::display_preferences();
    let model = node_model(node);
    let version = (
        node.role,
        &node.content_text,
        disclosure,
        thinking_ms,
        model,
        node.created_at_ms,
        node.metadata.get("completed").and_then(Value::as_bool),
        node.metadata.get("abort_reason").and_then(Value::as_str),
        (display.local.appearance as u8, display.local.reply_size),
        display.reduced_motion(),
        display.reduced_transparency(),
        width.to_bits(),
    );
    rune::memo(format!("node-{}", node.id), version, build)
}

#[derive(Clone, Copy)]
enum NodeSegment {
    Text {
        start: usize,
        end: usize,
        role: openo1_protocol::TimelineTextRole,
    },
    Tools { start: usize, end: usize },
    OpenUi { index: usize },
}

fn parse_node_timeline(node: &ChatNode) -> Option<Vec<NodeSegment>> {
    let raw = node.metadata.get("timeline")?.as_array()?;
    if raw.is_empty() {
        return None;
    }
    let text_len = node.content_text.len();
    let tool_len = node.tool_calls.len();
    let mut out = Vec::with_capacity(raw.len());
    for item in raw {
        let kind = item.get("k").and_then(Value::as_str)?;
        match kind {
            "text" => {
                let start = usize::try_from(item.get("s").and_then(Value::as_u64)?).ok()?;
                let end = usize::try_from(item.get("e").and_then(Value::as_u64)?).ok()?;
                if start < end
                    && end <= text_len
                    && node.content_text.is_char_boundary(start)
                    && node.content_text.is_char_boundary(end)
                {
                    let role = openo1_protocol::TimelineTextRole::parse_opt(
                        item.get("r").and_then(Value::as_str),
                    );
                    out.push(NodeSegment::Text { start, end, role });
                } else {
                    return None;
                }
            }
            "tools" => {
                let start = usize::try_from(item.get("s").and_then(Value::as_u64)?).ok()?;
                let end = usize::try_from(item.get("e").and_then(Value::as_u64)?).ok()?;
                if start < end && end <= tool_len {
                    out.push(NodeSegment::Tools { start, end });
                } else {
                    return None;
                }
            }
            "openui" => {
                let index = usize::try_from(item.get("i").and_then(Value::as_u64)?).ok()?;
                out.push(NodeSegment::OpenUi { index });
            }
            _ => return None,
        }
    }
    (!out.is_empty()).then_some(out)
}

fn render_assistant_text_block(
    root: &Root,
    scope: &str,
    selectable_id: String,
    raw_text: &str,
    width: f32,
    streaming: bool,
    animate: bool,
    finished_openui: bool,
    allow_inline_openui: bool,
) -> El {
    let mut outer = col().w_full().gap(tokens::S2);
    let has_openui = allow_inline_openui && crate::ui::openui::text_has_openui(raw_text);
    if has_openui {
        let split = openo1_openui::extract_readable_text(raw_text);
        if !split.prose.trim().is_empty() {
            outer = outer.child(crate::ui::annotations::selectable(
                col().w_full().child(kit::markdown_block(
                    scope,
                    &split.prose,
                    width,
                    streaming,
                    false,
                )),
                selectable_id,
                None,
            ));
        }
        if let Some(inline_el) =
            crate::ui::openui::render_inline_blocks(root, scope, raw_text, width, finished_openui)
        {
            outer = outer.child(inline_el);
        }
    } else if !raw_text.trim().is_empty() {
        outer = outer.child(crate::ui::annotations::selectable(
            col().w_full().child(kit::markdown_block(
                scope,
                raw_text,
                width,
                streaming,
                animate,
            )),
            selectable_id,
            None,
        ));
    }
    outer
}

fn milestone_text(raw_text: &str) -> (&str, &str, &str) {
    let trimmed = raw_text.trim();
    let (status, body) = match trimmed.strip_prefix('[').and_then(|s| s.split_once(']')) {
        Some((tag @ ("verified" | "started" | "pivoted" | "blocked" | "progress"), text)) => {
            (tag, text.trim())
        }
        _ => ("progress", trimmed),
    };
    let mut summary = body;
    for _ in 0..2 {
        let (marker, end) = if summary.ends_with(']') {
            ("[blocker_source=", ']')
        } else {
            ("(evidence:", ')')
        };
        let Some((head, value)) = summary.strip_suffix(end).and_then(|s| s.rsplit_once(marker))
        else {
            break;
        };
        if value.contains(end) || (!head.is_empty() && !head.ends_with(char::is_whitespace)) {
            break;
        }
        summary = head.trim_end();
    }
    (status, body, summary)
}

pub(super) fn milestone_bar(root: &Root, key: String, raw_text: &str) -> El {
    let t = tokens::tokens();
    let (status_tag, body_text, summary_preview) = milestone_text(raw_text);
    let (label, dot_color) = match status_tag {
        "verified" => ("已核实", t.success),
        "pivoted" => ("已转向", t.accent),
        "blocked" => ("受阻", t.error),
        "started" => ("开始", t.text_tertiary),
        _ => ("进展", t.accent),
    };
    let expand_key = format!("ms:{key}");
    let expanded = root.app.chat.expanded_tool_calls.contains(&expand_key);
    let needs_toggle = summary_preview.len() > 96 || summary_preview.len() != body_text.len();
    let header_text = if !expanded && summary_preview.len() > 96 {
        let cut = summary_preview.floor_char_boundary(96);
        format!("{}…", &summary_preview[..cut])
    } else {
        summary_preview.to_owned()
    };
    let mut header = row()
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .px(tokens::S2)
        .py(5.0)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .border(1.0, t.separator)
        .child(el().size(6.0, 6.0).radius(3.0).fill(dot_color))
        .child(text(label).font(tokens::caption()).color(dot_color))
        .child(
            text(&header_text)
                .font(tokens::caption())
                .color(t.text_secondary)
                .grow(1.0)
                .min_w(0.0)
                .wrap_anywhere(),
        );
    if needs_toggle {
        header = header
            .role("button")
            .focusable(true)
            .expanded(expanded)
            .label(if expanded { "收起进展详情" } else { "查看进展详情" })
            .child(crate::ui::icons::icon(
                if expanded { "chevron-down" } else { "chevron-right" },
                13.0,
                t.text_tertiary,
            ));
    }
    let mut wrap = col().key(key).w_full().min_w(0.0).gap(4.0);
    if needs_toggle {
        let toggle_key = expand_key.clone();
        wrap = wrap.child(header.on_press(move |r: &mut Root| {
            if !r.app.chat.expanded_tool_calls.remove(&toggle_key) {
                r.app.chat.expanded_tool_calls.insert(toggle_key.clone());
            }
        }));
        if expanded {
            wrap = wrap.child(motion::accordion_body(
                col()
                    .w_full()
                    .min_w(0.0)
                    .px(tokens::S3)
                    .py(tokens::S1)
                    .child(
                        text(body_text)
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .selectable(true)
                            .w_full()
                            .wrap_anywhere(),
                    ),
            ));
        }
    } else {
        wrap = wrap.child(header);
    }
    wrap
}

fn normalize_note_key(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_end_matches(['.', '。', '…', '!', '！', ':', '：', ';', '；']);
    trimmed.chars().flat_map(char::to_lowercase).collect()
}

fn note_paragraph(key: String, selectable_id: String, raw_text: &str) -> El {
    let t = tokens::tokens();
    let style = rune::TextStyle::new(14.0, 400.0).lh(22.0);
    crate::ui::annotations::selectable(
        col().key(key).w_full().min_w(0.0).py(1.0).child(
            text(raw_text.trim().to_owned())
                .font(style)
                .color(t.text.mix(t.text_secondary, 0.35))
                .w_full()
                .wrap(),
        ),
        selectable_id,
        None,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrderedItemKind<'a> {
    Note(&'a str),
    LiveStatus(&'a str),
    Milestone(&'a str),
    Body(&'a str),
    Tools { start: usize, end: usize },
    OpenUi(usize),
}

/// Pure chronological timeline planner shared by live and persisted assistant rows.
///
/// Guarantees:
/// - Never hoists `Note` entries above preceding or subsequent `Tools` batches.
/// - Coalesces only *adjacent* `Tools` segments into one compact action capsule.
/// - Deduplicates identical/normalized repeated notes within one turn without
///   dropping substantive updates.
fn order_timeline_items<'a, I>(
    raw: I,
    active: bool,
    last_raw_idx: usize,
) -> Vec<OrderedItemKind<'a>>
where
    I: Iterator<Item = (usize, OrderedItemKind<'a>)>,
{
    let mut out: Vec<OrderedItemKind<'a>> = Vec::new();
    let mut seen_notes = std::collections::HashSet::<String>::new();
    for (idx, item) in raw {
        match item {
            OrderedItemKind::Note(slice) => {
                let trimmed = slice.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if active && idx == last_raw_idx {
                    out.push(OrderedItemKind::LiveStatus(trimmed));
                    continue;
                }
                let key = normalize_note_key(trimmed);
                if key.is_empty() || !seen_notes.insert(key) {
                    continue;
                }
                out.push(OrderedItemKind::Note(trimmed));
            }
            OrderedItemKind::Tools { start, end } if start < end => {
                if let Some(OrderedItemKind::Tools { end: prev_end, .. }) = out.last_mut()
                    && *prev_end == start
                {
                    *prev_end = end;
                } else {
                    out.push(OrderedItemKind::Tools { start, end });
                }
            }
            OrderedItemKind::Tools { .. } => {}
            other => out.push(other),
        }
    }
    out
}

fn flush_tools<'a>(
    root: &Root,
    turn_id: Option<&str>,
    episode_idx: &mut usize,
    calls: Vec<tools::Receipt<'a>>,
    out: &mut Vec<El>,
) {
    if calls.is_empty() {
        return;
    }
    let idx = *episode_idx;
    *episode_idx += 1;
    out.push(tools::episode(root, turn_id, idx, calls));
}

fn render_live_segments(
    root: &Root,
    scope: &str,
    turn_id: Option<&str>,
    full_message: &str,
    tool_calls: &[ToolCallView],
    segments: &[LiveSegment],
    width: f32,
    active: bool,
    animate_last: bool,
) -> Option<El> {
    if segments.is_empty() {
        return None;
    }
    let last_tools_idx = segments
        .iter()
        .rposition(|s| matches!(s, LiveSegment::Tools { start, end } if *start < *end));
    let mut raw: Vec<(usize, OrderedItemKind<'_>)> = Vec::with_capacity(segments.len());
    let mut has_live_body_tail = false;
    for (idx, seg) in segments.iter().enumerate() {
        match *seg {
            LiveSegment::Text {
                start,
                end,
                finalized,
                role,
            } => {
                let slice = full_message.get(start..end)?;
                if slice.trim().is_empty() {
                    continue;
                }
                let is_tail = active && !finalized && idx + 1 == segments.len();
                let has_openui = crate::ui::openui::text_has_openui(slice);
                let before_tools = last_tools_idx.is_some_and(|ti| idx < ti);
                if role == openo1_protocol::TimelineTextRole::Milestone {
                    raw.push((idx, OrderedItemKind::Milestone(slice)));
                } else if role == openo1_protocol::TimelineTextRole::Note
                    || (role != openo1_protocol::TimelineTextRole::Answer
                        && !is_tail
                        && !has_openui
                        && openo1_protocol::is_interim_note_text(slice)
                        && (before_tools || active))
                {
                    raw.push((idx, OrderedItemKind::Note(slice)));
                } else {
                    raw.push((idx, OrderedItemKind::Body(slice)));
                    if is_tail {
                        has_live_body_tail = true;
                    }
                }
            }
            LiveSegment::Tools { start, end } => {
                if end > tool_calls.len() {
                    return None;
                }
                raw.push((idx, OrderedItemKind::Tools { start, end }));
            }
        }
    }
    let last_idx = raw.last().map_or(0, |(idx, _)| *idx);
    let ordered = order_timeline_items(raw.into_iter(), active, last_idx);
    let selectable_id = format!("turn:{scope}");
    let mut out: Vec<El> = Vec::with_capacity(ordered.len());
    let mut episode_idx = 0usize;
    let mut body_cursor = 0usize;
    let total_bodies = ordered
        .iter()
        .filter(|i| matches!(i, OrderedItemKind::Body(_)))
        .count();

    for (idx, item) in ordered.into_iter().enumerate() {
        match item {
            OrderedItemKind::LiveStatus(note) => {
                out.push(tools::live_status_capsule(
                    format!("{scope}/status-capsule-{idx}"),
                    note,
                ));
            }
            OrderedItemKind::Note(note) => {
                out.push(note_paragraph(
                    format!("{scope}/note-{idx}"),
                    selectable_id.clone(),
                    note,
                ));
            }
            OrderedItemKind::Milestone(slice) => {
                out.push(milestone_bar(root, format!("{scope}/ms-{idx}"), slice));
            }
            OrderedItemKind::Body(slice) => {
                body_cursor += 1;
                let is_tail = active && body_cursor == total_bodies && has_live_body_tail;
                let has_openui = crate::ui::openui::text_has_openui(slice);
                let animate = is_tail && animate_last && !has_openui;
                out.push(render_assistant_text_block(
                    root,
                    &format!("{scope}/seg-{idx}"),
                    selectable_id.clone(),
                    slice,
                    width,
                    is_tail,
                    animate,
                    !is_tail,
                    true,
                ));
            }
            OrderedItemKind::Tools { start, end } => {
                let slice = tool_calls.get(start..end)?;
                let calls_view = tools::Calls::Stream(slice, active);
                let calls: Vec<tools::Receipt<'_>> =
                    (0..calls_view.len()).map(|i| calls_view.at(i)).collect();
                flush_tools(root, turn_id, &mut episode_idx, calls, &mut out);
            }
            OrderedItemKind::OpenUi(_) => {}
        }
    }
    if out.is_empty() {
        return None;
    }
    let mut wrap = col().w_full().gap(10.0);
    for child in out {
        wrap = wrap.child(child);
    }
    Some(wrap)
}

#[allow(clippy::too_many_arguments)]
fn build_node(
    root: &Root,
    node: &ChatNode,
    width: f32,
    actions_visible: bool,
    menu_open: bool,
    editing: bool,
    disclosure: Option<Disclosure<'_>>,
    thinking_ms: Option<u64>,
    siblings: Option<&crate::app::branches::SiblingBranches<'_>>,
) -> El {
    let scope = node.id.as_str();
    let mut body = col().w_full().pb(18.0).gap(6.0).on_hover_change({
        let id = node.id.clone();
        move |root: &mut Root, inside: bool, _| {
            if inside {
                root.ui.hover_node = Some(id.clone());
            } else if root.ui.hover_node.as_deref() == Some(id.as_str()) {
                root.ui.hover_node = None;
            }
        }
    });

    if node.visibility == NodeVisibility::Reverted {
        return body.child(reverted_marker(root, scope, node));
    }

    // Branch affordance: siblings are visible, never a silent in-place swap.
    if let Some(siblings) = siblings {
        body = body.child(branch_pill(root, scope, siblings));
    }

    // Match the live order so a final snapshot never shifts prose above its
    // tool receipts or disclosure.
    if let Some(disclosure) = disclosure {
        let label = thinking_ms.map_or(ThinkingLabel::Default, ThinkingLabel::Done);
        body = body.child(thinking(scope, disclosure, label, false));
    } else if let Some(ms) = thinking_ms {
        let prefix = if !node.tool_calls.is_empty() {
            "用时"
        } else {
            "已思考"
        };
        body = body.child(elapsed_caption(
            format!("{scope}/thinking-elapsed"),
            prefix,
            ms,
        ));
    }

    if let Some(imported) = node.metadata.get("imported_reasoning")
        && let Some(archive) = imported_reasoning_card(root, scope, imported)
    {
        body = body.child(archive);
    }

    if let Some(layout) = inline_files::layout(root, node) {
        body = body.child(inline_attachments(scope, layout, width * 0.7).self_end());
    }

    let timeline = if !editing && node.role == ChatRole::Assistant && !node.tool_calls.is_empty() {
        parse_node_timeline(node)
    } else {
        None
    };

    if let Some(segments) = timeline {
        let turn = node.metadata.get("turn_id").and_then(Value::as_str).unwrap_or(scope);
        let last_raw_idx = segments.len().saturating_sub(1);
        let raw = segments.into_iter().enumerate().filter_map(|(idx, seg)| match seg {
            NodeSegment::Text { start, end, role } => {
                let slice = &node.content_text[start..end];
                if slice.trim().is_empty() {
                    return None;
                }
                Some((
                    idx,
                    match role {
                        openo1_protocol::TimelineTextRole::Milestone => {
                            OrderedItemKind::Milestone(slice)
                        }
                        openo1_protocol::TimelineTextRole::Note => OrderedItemKind::Note(slice),
                        openo1_protocol::TimelineTextRole::Body
                        | openo1_protocol::TimelineTextRole::Answer => {
                            OrderedItemKind::Body(slice)
                        }
                    },
                ))
            }
            NodeSegment::Tools { start, end } => Some((idx, OrderedItemKind::Tools { start, end })),
            NodeSegment::OpenUi { index } => Some((idx, OrderedItemKind::OpenUi(index))),
        });
        let ordered = order_timeline_items(raw, false, last_raw_idx);
        let mut rendered_openui: Vec<String> = Vec::new();
        let mut timeline_col = col().w_full().gap(10.0);
        let mut out: Vec<El> = Vec::with_capacity(ordered.len());
        let mut episode_idx = 0usize;
        let selectable_id = node.id.clone();
        for (idx, item) in ordered.into_iter().enumerate() {
            match item {
                OrderedItemKind::Milestone(slice) => {
                    out.push(milestone_bar(root, format!("{scope}/ms-{idx}"), slice));
                }
                OrderedItemKind::Note(slice) | OrderedItemKind::LiveStatus(slice) => {
                    out.push(note_paragraph(
                        format!("{scope}/note-{idx}"),
                        selectable_id.clone(),
                        slice,
                    ));
                }
                OrderedItemKind::Body(slice) => {
                    out.push(render_assistant_text_block(
                        root,
                        &format!("{scope}/seg-{idx}"),
                        selectable_id.clone(),
                        slice,
                        width,
                        false,
                        false,
                        true,
                        true,
                    ));
                }
                OrderedItemKind::Tools { start, end } => {
                    let calls_view = tools::Calls::Saved(&node.tool_calls[start..end]);
                    let calls: Vec<tools::Receipt<'_>> =
                        (0..calls_view.len()).map(|i| calls_view.at(i)).collect();
                    flush_tools(root, Some(turn), &mut episode_idx, calls, &mut out);
                }
                OrderedItemKind::OpenUi(index) => {
                    let doc_id = if index == 0 {
                        format!("ouid_{}", node.id)
                    } else {
                        format!("ouid_{}_{index}", node.id)
                    };
                    if let Some(doc_el) =
                        crate::ui::openui::render_single_node_doc(root, &doc_id, width)
                    {
                        rendered_openui.push(doc_id);
                        out.push(doc_el);
                    }
                }
            }
        }
        for child in out {
            timeline_col = timeline_col.child(child);
        }
        body = body.child(timeline_col);
        if !node.attachments.is_empty() {
            body = body.child(attachments(root, scope, &node.attachments, width));
        }
        if let Some(docs_el) =
            crate::ui::openui::render_node_docs_excluding(root, &node.id, &rendered_openui, width)
        {
            body = body.child(docs_el);
        }
    } else {
        if !node.tool_calls.is_empty() {
            let turn = node.metadata.get("turn_id").and_then(Value::as_str).unwrap_or(scope);
            body = body.child(tools::group(root, Some(turn), tools::Calls::Saved(&node.tool_calls)));
        }

        if editing {
            body = body.child(editor(root, scope, node));
        } else if !inline_files::body(root, node).trim().is_empty()
            || !node.attachments.is_empty()
            || root.app.openui.by_node.contains_key(&node.id)
        {
            body = body.child(content(root, scope, node, width));
        }
    }

    if !editing && expects_openui(node)
        && !crate::ui::openui::text_has_openui(&node.content_text)
        && let Some(retry) = crate::ui::openui::retry_missing(root, &node.id)
    {
        body = body.child(retry);
    }

    if !node.annotations.is_empty() {
        body = body.child(crate::ui::annotations::sent(scope, node));
    }

    if !node.reactions.is_empty() || menu_open {
        let reactions = reactions(root, scope, node, menu_open);
        body = body.child(if node.role == ChatRole::User {
            reactions.justify_end()
        } else {
            reactions
        });
    }

    if node.role == ChatRole::Assistant
        && node.metadata.get("completed").and_then(Value::as_bool) == Some(false)
    {
        let reason = node
            .metadata
            .get("abort_reason")
            .and_then(|v| serde_json::from_value::<crate::api::dto::TurnAbortReason>(v.clone()).ok());
        let label = reason.map_or("生成未完成", crate::app::state::abort_reason_label);
        let failed = matches!(
            reason,
            Some(
                crate::api::dto::TurnAbortReason::Error
                    | crate::api::dto::TurnAbortReason::VerificationFailed
            )
        );
        let t = tokens::tokens();
        body = body.child(
            text(label)
                .key(format!("{scope}/abort-status"))
                .font(tokens::caption())
                .color(if failed { t.error } else { t.text_secondary }),
        );
    }

    body = body.child(meta(root, scope, node, width, actions_visible, menu_open));
    if menu_open && let Some(panel) = linked_works::panel(root, node, Operation::Revert) {
        body = body.child(panel);
    }
    body
}

fn content(root: &Root, scope: &str, node: &ChatNode, width: f32) -> El {
    let t = tokens::tokens();
    match node.role {
        ChatRole::User => {
            let limit = width * 0.70;
            let mut group = col().w_full().items_end().gap(tokens::S2);
            if !node.attachments.is_empty() {
                group =
                    group.child(attachments(root, scope, &node.attachments, limit).justify_end());
            }
            let body = inline_files::body(root, node);
            if !body.trim().is_empty() {
                group = group.child(
                    col()
                        .key(format!("{scope}/bubble"))
                        .max_w(limit)
                        .px(16.0)
                        .py(10.0)
                        .radius(tokens::RADIUS_COMPOSER)
                        .fill(t.bg.mix(t.text, 0.055))
                        .child(
                            text(body.to_owned())
                                .font(tokens::body())
                                .color(t.text)
                                .selectable(true)
                                .wrap_anywhere()
                                .max_w((limit - 32.0).max(1.0)),
                        ),
                );
            }
            group
        }
        _ => {
            let mut outer = col().w_full().gap(tokens::S2);
            let may_have_markers =
                node.content_text.contains("```") || node.content_text.contains("]]>openui:");
            let (prose_owned, has_inline_fence) = if may_have_markers {
                let split = openo1_openui::extract_readable_text(&node.content_text);
                let has_blocks = !split.blocks.is_empty();
                (Some(split.prose), has_blocks)
            } else {
                (None, false)
            };
            let prose = prose_owned.as_deref().unwrap_or(node.content_text.as_str());
            if !prose.trim().is_empty() || !node.attachments.is_empty() {
                let mut group = crate::ui::annotations::selectable(
                    col().w_full().gap(tokens::S2), node.id.clone(), None);
                if !prose.trim().is_empty() {
                    group = group.child(kit::markdown_block(
                        scope,
                        prose,
                        width,
                        false,
                        false,
                    ));
                }
                if !node.attachments.is_empty() {
                    group = group.child(attachments(root, scope, &node.attachments, width));
                }
                outer = outer.child(group);
            }
            // Interactive OpenUI segments render OUTSIDE `annotations::selectable(...)`
            // so Slider drags / TextInput selections never pop the annotation toolbar.
            if let Some(docs_el) = crate::ui::openui::render_node_docs(root, &node.id, width) {
                outer = outer.child(docs_el);
            } else if has_inline_fence
                && let Some(inline_el) = crate::ui::openui::render_inline_blocks(
                    root,
                    scope,
                    &node.content_text,
                    width,
                    true,
                )
            {
                outer = outer.child(inline_el);
            }
            outer
        }
    }
}

fn inline_attachments(scope: &str, layout: &inline_files::Layout, limit: f32) -> El {
    let t = tokens::tokens();
    let mut wrap = row()
        .key(format!("{scope}/inline-files"))
        .max_w(limit)
        .gap(tokens::S2)
        .flex_wrap()
        .justify_end();
    for (index, file) in layout.files.iter().enumerate() {
        let id = scope.to_owned();
        let label = format!("{} · {}", file.name, tokens::human_bytes(file.bytes));
        wrap = wrap.child(
            row()
                .key(format!("{scope}/inline-{index}"))
                .role("button")
                .label(format!("复制附件内容 {}", file.name))
                .help(label.clone())
                .focusable(true)
                .h(38.0)
                .max_w(limit)
                .px(tokens::S3)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(
                    text(label)
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .max_w((limit - 88.0).clamp(1.0, 300.0))
                        .truncate_middle(),
                )
                .child(text("复制内容").font(tokens::caption()).color(t.accent_text))
                .on_press(move |root: &mut Root, tx: &mut Tx| {
                    if let Some(node) = root.app.chat.node(&id)
                        && let Some(layout) = inline_files::layout(root, node)
                        && let Some(text) = layout.copy(node, index)
                    {
                        tx.copy(text);
                        root.app.toast(crate::app::ToastKind::Success, "已复制附件内容");
                    }
                }),
        );
    }
    wrap
}

fn attachments(root: &Root, scope: &str, items: &[ContentItem], limit: f32) -> El {
    let t = tokens::tokens();
    let mut wrap = row()
        .key(format!("{scope}/attachments"))
        .max_w(limit)
        .gap(tokens::S2)
        .flex_wrap();
    for (position, item) in items.iter().enumerate() {
        match item {
            ContentItem::Text { text: content } => {
                wrap = wrap.child(
                    text(content.clone())
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap(),
                );
            }
            ContentItem::ImageArtifact {
                artifact_id,
                mime_type,
                ..
            } => {
                // Previews are fetched by `adapter::poll`; a view never mutates state.
                let mut tile = el()
                    .key(format!("{scope}/att-{position}-{artifact_id}"))
                    .size(limit.min(160.0), 112.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .fill(t.sidebar_bg);
                if let Some(image) = root.ui.previews.get(artifact_id) {
                    let open_id = artifact_id.clone();
                    let open_mime = mime_type.clone();
                    let open_name = attachment_name(None, mime_type, position);
                    tile = tile
                        .role("button")
                        .label("打开图片附件")
                        .help("在右侧工作区打开图片")
                        .focusable(true)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .pixels_fit(image.pixels(), SurfaceFit::Fit)
                        .on_press(move |root: &mut Root| {
                            crate::ui::editor::open_artifact(
                                root,
                                crate::ui::editor::ArtifactOpenRequest {
                                    artifact_id: open_id.clone(),
                                    name: open_name.clone(),
                                    mime_type: open_mime.clone(),
                                    byte_len: 0,
                                },
                            );
                        });
                } else {
                    let label = if root.ui.preview_failures.contains_key(artifact_id) {
                        "预览失败，点击重试"
                    } else if root.ui.preview_loading.contains(artifact_id) {
                        "图片加载中…"
                    } else {
                        "图片附件"
                    };
                    tile = tile.child(
                        text(label)
                            .font(tokens::caption())
                            .wrap()
                            .color(t.text_secondary),
                    );
                    if root.ui.preview_failures.contains_key(artifact_id) {
                        let id = artifact_id.clone();
                        tile = tile
                            .role("button")
                            .label("重试图片预览")
                            .focusable(true)
                            .on_press(move |root: &mut Root| {
                                adapter::dispatch(
                                    root,
                                    Command::LoadArtifactImage {
                                        artifact_id: id.clone(),
                                    },
                                );
                            });
                    } else {
                        let open_id = artifact_id.clone();
                        let open_mime = mime_type.clone();
                        let open_name = attachment_name(None, mime_type, position);
                        tile = tile
                            .role("button")
                            .label("打开图片附件")
                            .focusable(true)
                            .press(t.press_overlay)
                            .on_press(move |root: &mut Root| {
                                crate::ui::editor::open_artifact(
                                    root,
                                    crate::ui::editor::ArtifactOpenRequest {
                                        artifact_id: open_id.clone(),
                                        name: open_name.clone(),
                                        mime_type: open_mime.clone(),
                                        byte_len: 0,
                                    },
                                );
                            });
                    }
                }
                wrap = wrap.child(tile);
            }
            ContentItem::FileArtifact {
                artifact_id,
                mime_type,
                name,
                byte_len,
            } => {
                let display_name = attachment_name(name.as_deref(), mime_type, position);
                let suggested = sanitize_save_name(&display_name, "attachment");
                let id = artifact_id.clone();
                let open_id = artifact_id.clone();
                let open_name = display_name.clone();
                let open_mime = mime_type.clone();
                let open_bytes = byte_len.unwrap_or(0);
                let size = byte_len
                    .map(|n| format!(" · {}", tokens::human_bytes(n)))
                    .unwrap_or_default();
                wrap = wrap.child(
                    row()
                        .key(format!("{scope}/att-{position}-{artifact_id}"))
                        .h(38.0)
                        .max_w(limit)
                        .px(tokens::S3)
                        .gap(tokens::S2)
                        .items_center()
                        .radius(tokens::RADIUS_SM)
                        .fill(t.sidebar_bg)
                        .child(
                            row()
                                .role("button")
                                .label(format!("打开附件 {display_name}"))
                                .help(format!("在右侧工作区打开\n{mime_type}"))
                                .focusable(true)
                                .h(30.0)
                                .items_center()
                                .radius(tokens::RADIUS_SM)
                                .press(t.press_overlay)
                                .press_scale(motion::PRESS_SCALE)
                                .child(
                                    text(format!("{display_name}{size}"))
                                        .font(tokens::caption())
                                        .color(t.text_secondary)
                                        .max_w((limit - 76.0).clamp(1.0, 300.0))
                                        .truncate_middle(),
                                )
                                .on_press(move |root: &mut Root| {
                                    crate::ui::editor::open_artifact(
                                        root,
                                        crate::ui::editor::ArtifactOpenRequest {
                                            artifact_id: open_id.clone(),
                                            name: open_name.clone(),
                                            mime_type: open_mime.clone(),
                                            byte_len: open_bytes,
                                        },
                                    );
                                }),
                        )
                        .child(
                            el().role("button")
                                .label(format!("下载附件 {display_name}"))
                                .focusable(true)
                                .h(26.0)
                                .px(tokens::S1)
                                .center()
                                .radius(tokens::RADIUS_SM)
                                .press(t.press_overlay)
                                .child(text("下载").font(tokens::caption()).color(t.accent_text))
                                .on_press(move |_root: &mut Root, tx: &mut Tx| {
                                    let options = rune::FileDialogOptions {
                                        title: "保存附件".into(),
                                        file_name: Some(suggested.clone()),
                                        ..Default::default()
                                    };
                                    let art_id = id.clone();
                                    tx.save_file(options, move |root: &mut Root, result, _| {
                                        if let Ok(Some(dest)) = result {
                                            adapter::download_artifact(root, art_id, dest);
                                        } else if let Err(err) = result {
                                            root.app.toast(
                                                crate::app::ToastKind::Warning,
                                                format!("无法打开保存对话框：{err}"),
                                            );
                                        }
                                    });
                                }),
                        ),
                );
            }
            ContentItem::ExternalMediaPlaceholder {
                kind,
                name,
                mime_type,
                byte_len,
                transcription,
                ..
            } => {
                let label = attachment_name(
                    name.as_deref(),
                    mime_type.as_deref().unwrap_or(kind.as_str()),
                    position,
                );
                let size = byte_len
                    .map(|n| format!(" · {}", tokens::human_bytes(n)))
                    .unwrap_or_default();
                let mut card = col()
                    .key(format!("{scope}/att-{position}-ext-{kind}"))
                    .gap(2.0)
                    .px(tokens::S2)
                    .py(tokens::S1)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.sidebar_bg)
                    .child(
                        text(format!("{label}{size}（外部引用）"))
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .max_w((limit - 16.0).clamp(1.0, 320.0))
                            .truncate_middle(),
                    );
                if let Some(tr) = transcription.as_deref().filter(|s| !s.trim().is_empty()) {
                    card = card.child(
                        text(format!("转写：{tr}"))
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .max_w((limit - 16.0).clamp(1.0, 360.0))
                            .wrap(),
                    );
                }
                wrap = wrap.child(card);
            }
        }
    }
    wrap
}

fn reactions(_root: &Root, scope: &str, node: &ChatNode, actions_visible: bool) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key(format!("{scope}/reactions"))
        .gap(tokens::S1)
        .items_center()
        .flex_wrap();
    for reaction in &node.reactions {
        let emoji = reaction.emoji.clone();
        let node_id = node.id.clone();
        bar = bar.child(
            el().key(format!("{scope}/react-{emoji}"))
                .role("button")
                .label(format!("移除回应 {emoji}"))
                .focusable(true)
                .h(22.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.accent_soft)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(text(emoji.clone()).font(tokens::caption()))
                .on_press(move |root: &mut Root| {
                    let Some(chat_id) = root.app.chat.chat_id.clone() else {
                        return;
                    };
                    adapter::dispatch(
                        root,
                        Command::RemoveReaction {
                            chat_id,
                            node_id: node_id.clone(),
                            emoji: emoji.clone(),
                        },
                    );
                }),
        );
    }
    if actions_visible {
        for emoji in REACTION_CHOICES {
            let emoji = emoji.to_string();
            let node_id = node.id.clone();
            bar = bar.child(
                el().key(format!("{scope}/add-{emoji}"))
                    .role("button")
                    .label(format!("回应 {emoji}"))
                    .focusable(true)
                    .w(22.0)
                    .h(22.0)
                    .center()
                    .radius(tokens::RADIUS_PILL)
                    .press(t.press_overlay)
                    .press_scale(motion::PRESS_SCALE)
                    .child(text(emoji.clone()).font(tokens::caption()))
                    .on_press(move |root: &mut Root| {
                        let Some(chat_id) = root.app.chat.chat_id.clone() else {
                            return;
                        };
                        adapter::dispatch(
                            root,
                            Command::AddReaction {
                                chat_id,
                                node_id: node_id.clone(),
                                emoji: emoji.clone(),
                            },
                        );
                    }),
            );
        }
    }
    bar
}

fn node_model(node: &ChatNode) -> Option<&str> {
    node.metadata
        .get("model")
        .or_else(|| node.metadata.get("model_slug"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
}

fn meta(root: &Root, scope: &str, node: &ChatNode, width: f32, actions_visible: bool, menu_open: bool) -> El {
    let t = tokens::tokens();
    let mut details = clock(node.created_at_ms);
    if let Some(model) = node_model(node) {
        details.push_str("  ·  ");
        details.push_str(model);
    }
    // A fixed-height rail keeps following paragraphs still on hover.
    let mut line = row()
        .key(format!("{scope}/meta"))
        .w_full()
        .h(26.0)
        .gap(2.0)
        .items_center();
    if node.role == ChatRole::User {
        line = line.justify_end();
    }
    let space = if actions_visible { 238.0 } else { 32.0 };
    if width > space + 56.0 {
        line = line.child(
            text(details.clone())
                .key(format!("{scope}/details"))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary)
                .max_w(width - space)
                .truncate()
                .help(details),
        );
    }
    if actions_visible {
        if !inline_files::body(root, node).is_empty() {
            let id = node.id.clone();
            line = line.child(action("复制", move |root: &mut Root, tx: &mut Tx| {
                if let Some(node) = root.app.chat.node(&id) {
                    tx.copy(inline_files::body(root, node).to_owned());
                }
            }).key(format!("{scope}/copy")));
        }

        if node.role == ChatRole::User {
            let id = node.id.clone();
            line = line.child(action("编辑", move |root: &mut Root, _tx: &mut Tx| {
                adapter::begin_edit(root, &id);
            }).key(format!("{scope}/edit")));
        }

        let id = node.id.clone();
        line = line.child(action("分叉", move |root: &mut Root, _tx: &mut Tx| {
            adapter::begin_fork(root, &id);
        }).key(format!("{scope}/fork")));
    }
    if menu_open {
        let revert = Operation::Revert.action(root, node);
        line = line.child(action("撤回", move |root: &mut Root, _tx: &mut Tx| {
            revert.submit(root);
        }).key(format!("{scope}/revert")).help("只撤回消息，保留关联任务"));
    }

    // Persistent keyboard/touch-reachable toggle so actions never rely on hover alone.
    let toggle_id = node.id.clone();
    line.child(
        el().key(format!("{scope}/menu-toggle"))
            .role("button")
            .label("更多消息操作")
            .help("更多消息操作")
            .expanded(menu_open)
            .focusable(true)
            .h(26.0)
            .px(tokens::S1)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .child(
                text(if menu_open { "收起" } else { "⋯" })
                    .font(tokens::body())
                    .color(t.text_tertiary),
            )
            .on_press(move |root: &mut Root| {
                if root.ui.node_menu_open.as_deref() == Some(toggle_id.as_str()) {
                    root.ui.node_menu_open = None;
                } else {
                    root.ui.message_action_id = root.app.next_operation();
                    root.ui.node_menu_open = Some(toggle_id.clone());
                }
            }),
    )
}

fn action(label: &str, handler: impl Fn(&mut Root, &mut Tx) + 'static) -> El {
    let t = tokens::tokens();
    el().role("button")
        .label(label)
        .focusable(true)
        .h(22.0)
        .px(tokens::S2)
        .center()
        .radius(tokens::RADIUS_SM)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .child(text(label).font(tokens::caption()).color(t.text_secondary))
        .on_press(handler)
}

fn editor(root: &Root, scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    let on_enter = Operation::Edit.action(root, node);
    let save = Operation::Edit.action(root, node);
    let field = text_input(&root.ui.edit_draft, tokens::body())
        .key(format!("{scope}/edit-draft"))
        .label(crate::ui::composer::input_label(root, "编辑消息", "保存并重新生成"))
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .no_focus_ring()
        .color(t.text)
        .caret_blink(false)
        .w_full()
        .on_edit(|root: &mut Root| &mut root.ui.edit_draft)
        .on_submit(move |root: &mut Root, _| on_enter.submit(root));

    let mut editor = col()
        .key(format!("{scope}/editor"))
        .w_full()
        .gap(tokens::S2)
        .focus_within_ring(1.5, 0.0, t.iris_c)
        .padding(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(auto_grow(field, 2, 10));
    let issue = crate::ui::slash::Field::Chat.issue_for(root, &root.ui.edit_draft.text);
    if let Some(hint) = issue {
        editor = editor.child(widgets::caption(hint).role("status").wrap());
    } else if let Some(review) = adapter::edit_review(root) {
        editor = editor.child(
            widgets::retry_review("已核对编辑", review, adapter::acknowledge_edit)
                .key(format!("{scope}/review-edit")),
        );
    }
    if let Some(panel) = linked_works::panel(root, node, Operation::Edit) {
        editor = editor.child(panel);
    }
    editor.child(
        row()
            .key(format!("{scope}/edit-actions"))
            .gap(tokens::S2)
            .flex_wrap()
            .items_center()
            .child(el().grow(1.0))
            .child(widgets::button(
                "取消",
                widgets::Tone::Ghost,
                |root: &mut Root| {
                    root.ui.editing_node = None;
                    root.ui.edit_draft = rune::TextEdit::new("");
                },
            ).key(format!("{scope}/edit-cancel")))
            .child(
                widgets::button(
                    "保存并重新生成",
                    widgets::Tone::Primary,
                    move |root: &mut Root| save.submit(root),
                )
                .key(format!("{scope}/edit-save"))
                .disabled(issue.is_some() || root.ui.edit_draft.text.trim().is_empty()
                    || root.ui.edit_draft.is_composing())
                .help(crate::ui::composer::send_help(root, "保存并重新生成")),
            ),
    )
}

fn dashed_rule() -> El {
    let t = tokens::tokens();
    let mut line = row().grow(1.0).h(1.0).gap(4.0).items_center();
    for i in 0..16 {
        line = line.child(
            el().key(format!("dash-{i}"))
                .grow(1.0)
                .h(1.0)
                .fill(t.separator),
        );
    }
    line
}

fn reverted_marker(root: &Root, scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    let group_id = node.revert_group_id.as_deref();
    let group_info = root
        .app
        .chat
        .chat_id
        .as_ref()
        .and_then(|cid| root.app.revert_groups.get(cid))
        .and_then(|groups| group_id.and_then(|gid| groups.iter().find(|g| g.id == gid)));
    let local_count = group_id.map_or(1, |gid| {
        root.app
            .visible_nodes()
            .iter()
            .filter(|n| n.revert_group_id.as_deref() == Some(gid))
            .count()
            .max(1)
    });
    let count = group_info.map_or(local_count as u64, |g| g.count);
    let label = format!("{count} 条后续已隐藏");

    let mut line = row()
        .key(format!("{scope}/reverted"))
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .child(dashed_rule())
        .child(
            text(label)
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        )
        .child(dashed_rule());

    if let (Some(group), Some(chat_id)) =
        (node.revert_group_id.clone(), root.app.chat.chat_id.clone())
    {
        if group_info.is_some()
            || root
                .app
                .revert_groups
                .get(&chat_id)
                .is_none_or(Vec::is_empty)
        {
            line = line.child(action("撤销", move |root: &mut Root, _tx: &mut Tx| {
                adapter::dispatch(
                    root,
                    Command::UndoRevert {
                        chat_id: chat_id.clone(),
                        group_id: group.clone(),
                    },
                );
            }));
        } else {
            line = line.child(widgets::caption("由上层撤回组管理"));
        }
    }
    line
}

fn branch_pill(
    root: &Root,
    scope: &str,
    siblings: &crate::app::branches::SiblingBranches<'_>,
) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key(format!("{scope}/branches"))
        .gap(tokens::S1)
        .items_center()
        .flex_wrap()
        .child(
            text(format!("共 {} 个分支", siblings.total()))
                .font(tokens::caption())
                .color(t.text_secondary),
        );
    for (index, branch_id) in siblings.alternatives().enumerate() {
        let label = format!("备选分支 {}", index + 1);
        let branch_id = branch_id.to_owned();
        let chat_id = root.app.chat.chat_id.clone().unwrap_or_default();
        bar = bar.child(
            el().key(format!("{scope}/branch-{branch_id}"))
                .role("button")
                .label(format!("切换到{label}"))
                .focusable(true)
                .h(20.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.accent_soft)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(
                    text(label)
                        .font(tokens::caption())
                        .color(t.text)
                        .truncate(),
                )
                .on_press(move |root: &mut Root| {
                    adapter::dispatch(
                        root,
                        Command::ActivateBranch {
                            chat_id: chat_id.clone(),
                            branch_id: branch_id.clone(),
                        },
                    );
                }),
        );
    }
    bar
}

/// Borrow the same buffer before and after the assistant node arrives.
/// The Rune memo signature also covers its identity, contents and gap state.
#[derive(Clone, Copy, Hash)]
struct Disclosure<'a> {
    turn: Option<&'a str>,
    body: &'a str,
    chars: usize,
    warning: Option<&'static str>,
    expanded: bool,
}

impl<'a> Disclosure<'a> {
    fn from_turn(turn: Option<&'a str>, value: &'a Reasoning) -> Self {
        Self {
            turn,
            body: value.text(),
            chars: value.chars(),
            warning: value.warning(),
            expanded: value.expanded,
        }
    }
}

fn node_disclosure<'a>(root: &'a Root, node: &'a ChatNode) -> Option<Disclosure<'a>> {
    if node.role != ChatRole::Assistant {
        return None;
    }
    if let Some(turn) = node.metadata.get("turn_id").and_then(Value::as_str)
        && let Some(value) = root.app.chat.recent_reasoning.get(turn)
        && value.visible()
    {
        return Some(Disclosure::from_turn(Some(turn), value));
    }
    let body = node.reasoning_text.as_deref().filter(|s| !s.trim().is_empty())?;
    let key = node.id.as_str();
    Some(Disclosure {
        turn: None,
        body,
        chars: body.chars().count(),
        warning: None,
        expanded: root.ui.expanded_persisted_reasoning.contains(key),
    })
}

fn thinking(
    scope: &str,
    disclosure: Disclosure<'_>,
    label: ThinkingLabel,
    streaming: bool,
) -> El {
    let t = tokens::tokens();
    let Disclosure { turn, body, chars, warning, expanded } = disclosure;
    let id = turn.map(str::to_owned);
    let node_key = scope.to_owned();
    let title = match label {
        ThinkingLabel::Default => "思考".to_owned(),
        ThinkingLabel::Running(ms) => format!("思考中 {}", live_elapsed_label(ms)),
        ThinkingLabel::Done(ms) => format!("已思考 {}", elapsed_label(ms)),
    };
    let mut head = tools::toggle("memory", &title, expanded)
        .key(format!("{scope}/think-head"))
        .label(format!("{} · {chars} 字", if expanded { "收起思考" } else { "展开思考" }))
        .on_press(move |root: &mut Root| {
            if let Some(ref tid) = id {
                root.app.chat.toggle_reasoning(Some(tid));
            } else if !root.ui.expanded_persisted_reasoning.remove(&node_key) {
                root.ui.expanded_persisted_reasoning.insert(node_key.clone());
            }
        });
    if let Some(warning) = warning {
        head = head.child(text(warning).font(tokens::caption()).color(t.warn).truncate());
    }
    let mut wrap = col()
        .key(format!("{scope}/thinking"))
        .w_full()
        .items_start()
        .gap(tokens::S1)
        .child(head);
    if expanded {
        wrap = wrap.child(motion::text_accordion_body(
            col()
                .key(format!("{scope}/think-body"))
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .pl(21.0)
                .py(tokens::S1)
                .scroll(ScrollSpec { stick_bottom: streaming })
                .child(
                    text(body.to_string())
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .selectable(true)
                        .wrap_anywhere()
                        .w_full(),
                ),
        ));
    }
    wrap
}

/// Archived OpenAI imported reasoning pointer — strictly isolated from live
/// `recent_reasoning`, loaded lazily from `ArtifactStore` on expand.
fn imported_reasoning_card(root: &Root, scope: &str, pointer: &Value) -> Option<El> {
    let t = tokens::tokens();
    let artifact = pointer.get("artifact_id")?.as_str()?.trim();
    let recap = pointer.get("recap").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let count = pointer.get("thought_items_count").and_then(Value::as_u64);
    let state = root.ui.imported_reasoning.get(artifact);
    if artifact.is_empty() || (recap.is_empty() && (count == Some(0)
        || matches!(state, Some(ImportedArchiveState::Loaded(text)) if text.trim().is_empty()))) {
        return None;
    }
    let expanded = root.ui.expanded_imported_reasoning.contains(artifact);
    let id = artifact.to_owned();
    let head = tools::toggle("memory", "思考", expanded)
        .help("查看导入的历史思考归档")
        .on_press(move |root: &mut Root| {
            if !root.ui.expanded_imported_reasoning.remove(&id) {
                root.ui.expanded_imported_reasoning.insert(id.clone());
                adapter::fetch_imported_reasoning(root, id.clone());
            }
        });
    let mut wrap = col()
        .key(format!("{scope}/imported-reasoning"))
        .w_full()
        .items_start()
        .gap(tokens::S1)
        .child(head);
    if expanded {
        let body = match state {
            Some(ImportedArchiveState::Loaded(text)) if !text.trim().is_empty() => text.clone(),
            Some(ImportedArchiveState::Error(err)) => format!("读取失败：{err}"),
            _ if !recap.is_empty() => recap.to_owned(),
            _ => "正在加载历史思考归档…".to_owned(),
        };
        wrap = wrap.child(motion::text_accordion_body(
            col()
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .pl(21.0)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(
                    text(body)
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .selectable(true)
                        .wrap_anywhere()
                        .w_full(),
                ),
        ));
    }
    Some(wrap)
}

fn json_preview(val: &Value) -> Cow<'_, str> {
    match val {
        Value::String(s) => Cow::Borrowed(s),
        other => Cow::Owned(serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string())),
    }
}

struct ToolPreview<'a> {
    tool_name: &'a str,
    arguments_preview: &'a str,
    output_preview: Option<&'a str>,
    success: Option<bool>,
    duration_ms: Option<u64>,
    active: bool,
}

pub(super) fn work_tool_card(selection: u64, receipt: &crate::app::work::WorkToolReceipt) -> El {
    let seq = receipt.seq;
    let preview = ToolPreview {
        tool_name: &receipt.name,
        arguments_preview: "",
        output_preview: Some(&receipt.output_preview),
        success: Some(receipt.success),
        duration_ms: Some(receipt.duration_ms),
        active: false,
    };
    tool_call_card(&format!("work-tool-{selection}-{seq}"), preview, receipt.expanded, move |root| {
        let view = &mut root.app.works;
        if view.selection_generation() == selection
            && let Some(item) = view.tool_receipts.iter_mut().find(|r| r.seq == seq)
        {
            item.expanded = !item.expanded;
        }
    })
}

fn tool_call_card(
    key: &str,
    preview: ToolPreview<'_>,
    expanded: bool,
    toggle: impl Fn(&mut Root) + 'static,
) -> El {
    let t = tokens::tokens();
    let ToolPreview { tool_name, arguments_preview, output_preview, success, duration_ms, active } = preview;
    let status = match success {
        Some(true) => "完成",
        Some(false) => "失败",
        None if active => "进行中",
        None => "结果未确认",
    };
    let action = activity_name(tool_name);
    let mut header = row()
        .key(format!("{key}/toggle"))
        .role("button")
        .label(format!("{action}，{status}"))
        .expanded(expanded)
        .focusable(true)
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .press(t.press_overlay)
        .child(super::icons::icon(if expanded { "chevron-down" } else { "chevron-right" }, 13.0, t.text_tertiary))
        .child(
            text(action)
                .font(tokens::body())
                .color(t.text)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(action),
        )
        .child(text(status).font(tokens::caption()).color(match success {
            Some(false) => t.error,
            Some(true) => t.success,
            None => t.text_secondary,
        }));
    if let Some(ms) = duration_ms {
        header = header.child(el().grow(1.0)).child(
            text(elapsed_label(ms))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );
    }
    let mut card = col().key(key).w_full().gap(tokens::S1).child(header.on_press(toggle));
    if expanded {
        let mut detail = col()
            .w_full()
            .max_h(220.0)
            .min_h(0.0)
            .gap(tokens::S1)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .border(1.0, t.separator)
            .scroll(ScrollSpec {
                stick_bottom: false,
            });
        detail = detail.child(widgets::caption(tool_name).wrap_anywhere());
        if !arguments_preview.trim().is_empty() {
            detail = detail.child(widgets::caption("参数")).child(
                text(arguments_preview.to_owned())
                    .font(tokens::mono())
                    .selectable(true)
                    .color(t.text_secondary)
                    .wrap_anywhere(),
            );
        }
        if let Some(out) = output_preview.filter(|s| !s.trim().is_empty()) {
            detail = detail.child(widgets::caption("输出")).child(
                text(out.to_owned())
                    .font(tokens::mono())
                    .selectable(true)
                    .color(t.text)
                    .wrap_anywhere(),
            );
        }
        if arguments_preview.trim().is_empty() && output_preview.is_none_or(|s| s.trim().is_empty())
        {
            detail = detail.child(widgets::caption("无参数与输出预览"));
        }
        card = card.child(motion::accordion_body(detail));
    }
    card
}

/// The in-flight assistant turn.
pub fn live_row(root: &Root, live: &LiveTurn, width: f32) -> El {
    let t = tokens::tokens();
    let mut body = col().w_full().pb(18.0).gap(6.0);

    let thinking_label = if live.active {
        live.started_at
            .map(|t| ThinkingLabel::Running(u64::try_from(t.elapsed().as_millis()).unwrap_or(u64::MAX)))
            .unwrap_or(ThinkingLabel::Default)
    } else {
        live.elapsed_ms
            .filter(|&ms| ms >= 1000)
            .map_or(ThinkingLabel::Default, ThinkingLabel::Done)
    };
    if live.reasoning.visible() {
        body = body.child(thinking(
            "live",
            Disclosure::from_turn(live.turn_id.as_deref(), &live.reasoning),
            thinking_label,
            live.active,
        ));
    } else if let ThinkingLabel::Running(ms) = thinking_label {
        body = body.child(
            text(format!("思考中 {}", live_elapsed_label(ms)))
                .key("live/thinking-elapsed".to_owned())
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );
    } else if let ThinkingLabel::Done(ms) = thinking_label {
        let prefix = if !live.tool_calls.is_empty() {
            "用时"
        } else {
            "已思考"
        };
        body = body.child(elapsed_caption(
            "live/thinking-elapsed".to_owned(),
            prefix,
            ms,
        ));
    }

    let scope = live.turn_id.as_deref().unwrap_or("live");
    let animate = root.ui.reading.animate_tail(root.app.chat.generation, live);
    if let Some(interleaved) = render_live_segments(
        root,
        scope,
        live.turn_id.as_deref(),
        &live.message,
        &live.tool_calls,
        &live.segments,
        width,
        live.active,
        animate,
    ) {
        body = body.child(interleaved);
    } else {
        if !live.tool_calls.is_empty() {
            body = body.child(tools::group(
                root,
                live.turn_id.as_deref(),
                tools::Calls::Stream(&live.tool_calls, live.active),
            ));
        }

        if !live.message.trim().is_empty() {
            let has_openui = crate::ui::openui::text_has_openui(&live.message);
            body = body.child(render_assistant_text_block(
                root,
                scope,
                format!("turn:{scope}"),
                &live.message,
                width,
                live.active,
                animate && !has_openui,
                !live.active,
                true,
            ));
        }
    }
    if live.message.trim().is_empty()
        && live.active
        && !live.tool_calls.iter().any(|call| call.success.is_none())
        && !(live.reasoning.visible() && matches!(thinking_label, ThinkingLabel::Running(_)))
    {
        body = body.child(
            text(if !live.reasoning.visible() {
                "正在生成…"
            } else {
                "正在思考…"
            })
            .font(tokens::caption())
            .color(t.text_tertiary),
        );
    }

    body
}

pub fn stopped_row(root: &Root, reply: &StoppedReply, width: f32) -> El {
    let t = tokens::tokens();
    let mut body = col().w_full().pb(18.0).gap(tokens::S2);
    if reply.reasoning.visible() {
        body = body.child(thinking(
            "stopped",
            Disclosure::from_turn(Some(&reply.turn_id), &reply.reasoning),
            ThinkingLabel::Default,
            false,
        ));
    }
    if let Some(interleaved) = render_live_segments(
        root,
        &reply.turn_id,
        Some(&reply.turn_id),
        &reply.message,
        &reply.tool_calls,
        &reply.segments,
        width,
        false,
        false,
    ) {
        body = body.child(interleaved);
    } else {
        if !reply.tool_calls.is_empty() {
            body = body.child(tools::group(
                root,
                Some(&reply.turn_id),
                tools::Calls::Stream(&reply.tool_calls, false),
            ));
        }
        if !reply.message.trim().is_empty() {
            body = body.child(render_assistant_text_block(
                root,
                &reply.turn_id,
                format!("turn:{}", reply.turn_id),
                &reply.message,
                width,
                false,
                false,
                true,
                true,
            ));
        }
    }
    let failed = matches!(
        reply.reason,
        crate::api::dto::TurnAbortReason::Error
            | crate::api::dto::TurnAbortReason::VerificationFailed
    );
    let mut status = row().w_full().items_center().gap(tokens::S2).child(
        text(reply.label())
            .font(tokens::caption())
            .color(if failed { t.error } else { t.text_secondary }),
    );
    if !reply.message.trim().is_empty() {
        let id = reply.turn_id.clone();
        status = status.child(action("复制", move |root, tx| {
            if let Some(reply) = root.app.chat.stopped.as_ref().filter(|r| r.turn_id == id) {
                tx.copy(reply.message.clone());
            }
        }));
    }
    body.child(status)
}

pub(in crate::ui) fn image_ext(mime_type: &str) -> &'static str {
    known_image_ext(&mime_type.trim().to_ascii_lowercase()).unwrap_or("png")
}

fn known_image_ext(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/webp" => Some("webp"),
        "image/gif" => Some("gif"),
        "image/bmp" => Some("bmp"),
        "image/svg+xml" => Some("svg"),
        _ => None,
    }
}

fn attachment_name(name: Option<&str>, mime: &str, position: usize) -> String {
    if let Some(name) = name.filter(|s| !s.trim().is_empty()) {
        return name.to_owned();
    }
    let n = position + 1;
    let mime = mime.split(';').next().unwrap_or_default().trim().to_ascii_lowercase();
    match mime.as_str() {
        "application/pdf" => format!("附件 {n}.pdf"),
        "text/plain" => format!("附件 {n}.txt"),
        _ => match mime.split('/').next() {
            Some("image") => match known_image_ext(&mime) {
                Some(ext) => format!("图片 {n}.{ext}"),
                None => format!("图片 {n}"),
            },
            Some("audio") => format!("音频 {n}"),
            Some("video") => format!("视频 {n}"),
            _ => format!("附件 {n}"),
        },
    }
}

fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end_matches(' ');
    let bytes = stem.as_bytes();
    match bytes.len() {
        3 => {
            stem.eq_ignore_ascii_case("CON")
                || stem.eq_ignore_ascii_case("PRN")
                || stem.eq_ignore_ascii_case("AUX")
                || stem.eq_ignore_ascii_case("NUL")
        }
        4 => {
            (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(bytes[3], b'1'..=b'9')
        }
        _ => false,
    }
}

pub(in crate::ui) fn sanitize_save_name(raw: &str, fallback: &str) -> String {
    let base = raw
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or("")
        .trim();
    if base.len() == 2 && base.as_bytes()[0].is_ascii_alphabetic() && base.as_bytes()[1] == b':' {
        return fallback.into();
    }
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim_start_matches(' ').trim_end_matches(['.', ' ']);
    if trimmed.is_empty() || trimmed.bytes().all(|b| b == b'.') {
        fallback.into()
    } else if is_windows_reserved_name(trimmed) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    }
}

fn clock(ms: u64) -> String {
    crate::platform::time::format_local(ms)
}

#[cfg(test)]
mod timeline_tests {
    use super::{OrderedItemKind, milestone_text, order_timeline_items};

    #[test]
    fn milestone_hides_only_trailing_metadata_and_preserves_details() {
        let body = "等待确认 (evidence: tool_1) [blocker_source=approval]";
        assert_eq!(
            milestone_text(&format!("[blocked] {body}")),
            ("blocked", body, "等待确认")
        );
        assert_eq!(milestone_text("等待确认 [blocker_source=approval]").2, "等待确认");
        assert_eq!(
            milestone_text("等待确认 [blocker_source=approval] (evidence: tool_1)").2,
            "等待确认"
        );
        let prose = "[第 2 轮] 解释 (evidence: 示例) 的含义 (保留原文)";
        assert_eq!(milestone_text(prose), ("progress", prose, prose));
    }

    #[test]
    fn preserves_chronological_interleaving_and_dedups_repeated_notes() {
        let raw = vec![
            (0, OrderedItemKind::Note("先读一下配置文件。")),
            (1, OrderedItemKind::Tools { start: 0, end: 2 }),
            (2, OrderedItemKind::Tools { start: 2, end: 3 }),
            (3, OrderedItemKind::Note("  先读一下配置文件  ")),
            (4, OrderedItemKind::Note("发现版本字段需要同步。")),
            (5, OrderedItemKind::Tools { start: 3, end: 4 }),
            (6, OrderedItemKind::Body("已完成修改。")),
        ];
        let ordered = order_timeline_items(raw.into_iter(), false, 6);
        assert_eq!(
            ordered,
            vec![
                OrderedItemKind::Note("先读一下配置文件。"),
                OrderedItemKind::Tools { start: 0, end: 3 },
                OrderedItemKind::Note("发现版本字段需要同步。"),
                OrderedItemKind::Tools { start: 3, end: 4 },
                OrderedItemKind::Body("已完成修改。"),
            ]
        );

        let live = vec![
            (0, OrderedItemKind::Note("正在检查")),
            (1, OrderedItemKind::Tools { start: 0, end: 1 }),
            (2, OrderedItemKind::Note("正在检查。")),
        ];
        // Active tail LiveStatus stays visible even when matching an earlier note.
        let live_ordered = order_timeline_items(live.into_iter(), true, 2);
        assert_eq!(
            live_ordered,
            vec![
                OrderedItemKind::Note("正在检查"),
                OrderedItemKind::Tools { start: 0, end: 1 },
                OrderedItemKind::LiveStatus("正在检查。"),
            ]
        );
    }
}
