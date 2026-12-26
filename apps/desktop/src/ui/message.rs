//! One chat node, the live streaming row, activity summaries and disclosures.
//!
//! Conditional rendering rule: a thinking disclosure, a tool row or a reaction
//! row only exists when there is data for it — no empty placeholders.
//!
//! Keys are scoped by node id so two rows never collide.

mod tools;

use std::borrow::Cow;

use rune::{El, ScrollSpec, SurfaceFit, Tx, auto_grow, col, el, row, text, text_input};
use serde_json::Value;

use crate::api::dto::{
    ChatNode, ChatRole, ContentItem, EditNodeRequest, NodeVisibility, RevertNodeRequest,
};
use crate::app::Command;
use crate::app::state::{LiveTurn, StoppedReply, ToolCallView};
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

pub fn node_row(root: &Root, node: &ChatNode, width: f32) -> El {
    let hovered = root.ui.hover_node.as_deref() == Some(node.id.as_str());
    let menu_open = root.ui.node_menu_open.as_deref() == Some(node.id.as_str());
    let actions_visible = hovered || menu_open;
    let editing = root.ui.editing_node.as_deref() == Some(node.id.as_str());
    let disclosure = node_disclosure(root, node);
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
        model,
        node.created_at_ms,
        (display.local.appearance as u8, display.local.reply_size),
        display.reduced_motion(),
        display.reduced_transparency(),
        width.to_bits(),
    );
    rune::memo(format!("node-{}", node.id), version, build)
}

fn build_node(
    root: &Root,
    node: &ChatNode,
    width: f32,
    actions_visible: bool,
    menu_open: bool,
    editing: bool,
    disclosure: Option<Disclosure<'_>>,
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
        body = body.child(thinking(scope, disclosure, false));
    }

    if let Some(imported) = node.metadata.get("imported_reasoning")
        && let Some(archive) = imported_reasoning_card(root, scope, imported)
    {
        body = body.child(archive);
    }

    if !node.tool_calls.is_empty() {
        let turn = node.metadata.get("turn_id").and_then(Value::as_str).unwrap_or(scope);
        body = body.child(tools::group(root, Some(turn), tools::Calls::Saved(&node.tool_calls)));
    }

    if let Some(layout) = inline_files::layout(root, node) {
        body = body.child(inline_attachments(scope, layout, width * 0.7).self_end());
    }
    if editing {
        body = body.child(editor(root, scope, node));
    } else if !inline_files::body(root, node).trim().is_empty() || !node.attachments.is_empty() {
        body = body.child(content(root, scope, node, width));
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

    body.child(meta(root, scope, node, width, actions_visible, menu_open))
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
                        .radius(22.0)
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
            let mut group = crate::ui::annotations::selectable(
                col().w_full().gap(tokens::S2), node.id.clone(), None);
            if !node.content_text.trim().is_empty() {
                group = group.child(kit::markdown_block(
                    scope,
                    &node.content_text,
                    width,
                    false,
                    false,
                ));
            }
            if !node.attachments.is_empty() {
                group = group.child(attachments(root, scope, &node.attachments, width));
            }
            group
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
                    tile = tile.pixels_fit(image.pixels(), SurfaceFit::Fit);
                } else {
                    let label = if root.ui.preview_failures.contains_key(artifact_id) {
                        "预览失败，点击重试"
                    } else if root.ui.preview_loading.contains(artifact_id) {
                        "图片加载中…"
                    } else {
                        "图片附件"
                    };
                    tile = tile.child(
                        text(format!("{label} · {mime_type}"))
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
                let display_name = name.as_deref().unwrap_or(artifact_id.as_str()).to_string();
                let suggested = sanitize_save_name(&display_name);
                let id = artifact_id.clone();
                let size = byte_len
                    .map(|n| format!(" · {}", tokens::human_bytes(n)))
                    .unwrap_or_default();
                wrap = wrap.child(
                    row()
                        .key(format!("{scope}/att-{position}-{artifact_id}"))
                        .role("button")
                        .label(format!("下载附件 {display_name}"))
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
                            text(format!("{display_name} · {mime_type}{size}"))
                                .font(tokens::caption())
                                .color(t.text_secondary)
                                .max_w((limit - 68.0).clamp(1.0, 300.0))
                                .truncate_middle(),
                        )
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
                let label = name
                    .as_deref()
                    .or(mime_type.as_deref())
                    .unwrap_or(kind.as_str());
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
            }));
        }

        if node.role == ChatRole::User {
            let id = node.id.clone();
            line = line.child(action("编辑", move |root: &mut Root, _tx: &mut Tx| {
                adapter::begin_edit(root, &id);
            }));
        }

        let id = node.id.clone();
        line = line.child(action("分叉", move |root: &mut Root, _tx: &mut Tx| {
            adapter::begin_fork(root, &id);
        }));
    }
    if menu_open {
        let id = node.id.clone();
        line = line.child(action("撤回", move |root: &mut Root, _tx: &mut Tx| {
            let Some(chat_id) = root.app.chat.chat_id.clone() else {
                return;
            };
            let req = RevertNodeRequest {
                cancel_running_works: root.ui.revert_cancel_works,
                revert_turn_l_a2: false,
            };
            let idem = root.app.next_idempotency_key();
            adapter::dispatch(
                root,
                Command::RevertNode {
                    chat_id,
                    node_id: id.clone(),
                    req,
                    idem,
                },
            );
        }));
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

fn submit_edit(root: &mut Root, id: &str) {
    let Some(chat_id) = root.app.chat.chat_id.clone() else {
        return;
    };
    if root.ui.editing_node.as_deref() != Some(id)
        || root.ui.edit_draft.is_composing()
        || root.ui.edit_draft.text.trim().is_empty()
        || crate::ui::slash::Field::Chat.issue_for(root, &root.ui.edit_draft.text).is_some()
    {
        return;
    }
    let content = root.ui.edit_draft.text.clone();
    let req = EditNodeRequest {
        content,
        attachments: None,
        annotations: None,
        cancel_running_works: root.ui.revert_cancel_works,
        revert_turn_l_a2: false,
        regenerate: true,
    };
    let idem = root.app.next_idempotency_key();
    adapter::dispatch(
        root,
        Command::EditNode {
            chat_id,
            node_id: id.to_owned(),
            req,
            idem,
        },
    );
}

fn editor(root: &Root, scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    let id = node.id.clone();
    let submit_id = node.id.clone();
    let field = text_input(&root.ui.edit_draft, tokens::body())
        .key(format!("{scope}/edit-draft"))
        .label(crate::ui::composer::input_label(root, "编辑消息", "保存并重新生成"))
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .no_focus_ring()
        .color(t.text)
        .w_full()
        .on_edit(|root: &mut Root| &mut root.ui.edit_draft)
        .on_submit(move |root: &mut Root, _| submit_edit(root, &submit_id));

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
    let cancel_works = root.ui.revert_cancel_works;
    editor.child(
        row()
            .gap(tokens::S2)
            .flex_wrap()
            .items_center()
            .child(
                widgets::chip(
                    "编辑/撤回时同时取消关联运行中 Work",
                    cancel_works,
                    |root| {
                        root.ui.revert_cancel_works = !root.ui.revert_cancel_works;
                    },
                )
                .key(format!("{scope}/cancel-works"))
                .h(24.0),
            )
            .child(el().grow(1.0))
            .child(widgets::button(
                "取消",
                widgets::Tone::Ghost,
                |root: &mut Root| {
                    root.ui.editing_node = None;
                    root.ui.edit_draft = rune::TextEdit::new("");
                },
            ))
            .child(
                widgets::button(
                    "保存并重新生成",
                    widgets::Tone::Primary,
                    move |root: &mut Root| submit_edit(root, &id),
                )
                .disabled(issue.is_some())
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
        .child(
            text(format!("{} 个分支 · 切换", siblings.total()))
                .font(tokens::caption())
                .color(t.text_secondary),
        );
    for branch_id in siblings.alternatives() {
        let branch_id = branch_id.to_owned();
        let chat_id = root.app.chat.chat_id.clone().unwrap_or_default();
        bar = bar.child(
            el().key(format!("{scope}/branch-{branch_id}"))
                .role("button")
                .label(format!("切换到分支 {branch_id}"))
                .focusable(true)
                .h(20.0)
                .px(tokens::S2)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.accent_soft)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(
                    text(branch_id.clone())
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
    let turn = node.metadata.get("turn_id")?.as_str()?;
    let value = root.app.chat.recent_reasoning.get(turn)?;
    value.visible().then(|| Disclosure::from_turn(Some(turn), value))
}

fn thinking(scope: &str, disclosure: Disclosure<'_>, streaming: bool) -> El {
    let t = tokens::tokens();
    let Disclosure { turn, body, chars, warning, expanded } = disclosure;
    let id = turn.map(str::to_owned);
    let mut head = tools::toggle("memory", "思考", expanded)
        .key(format!("{scope}/think-head"))
        .label(format!("{} · {chars} 字", if expanded { "收起思考" } else { "展开思考" }))
        .on_press(move |root: &mut Root| root.app.chat.toggle_reasoning(id.as_deref()));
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

/// The Agent terminal is a command log. Each receipt stays independently addressable there.
pub(super) fn node_tool_calls(root: &Root, scope: &str, turn: &str, calls: &[Value]) -> El {
    let mut wrap = col().key(format!("{scope}/tools")).w_full().gap(tokens::S1);
    for (idx, call) in calls.iter().enumerate() {
        let disclosure = call
            .get("call_id")
            .or_else(|| call.get("id"))
            .and_then(Value::as_str)
            .map(|id| format!("{turn}/{id}"))
            .unwrap_or_else(|| format!("{scope}-tool-{idx}"));
        let name = call
            .get("tool_name")
            .or_else(|| call.get("name"))
            .and_then(Value::as_str)
            .unwrap_or("tool");
        let args = call
            .get("arguments_preview")
            .or_else(|| call.get("arguments"))
            .map(json_preview)
            .unwrap_or_default();
        let output = call
            .get("output_preview")
            .or_else(|| call.get("output"))
            .map(json_preview);
        let success = call.get("success").and_then(Value::as_bool);
        let duration_ms = call.get("duration_ms").and_then(Value::as_u64);
        wrap = wrap.child(chat_tool_card(root, &format!("{scope}/tool-{idx}"), disclosure, ToolPreview {
            tool_name: name,
            arguments_preview: &args,
            output_preview: output.as_deref(),
            success,
            duration_ms,
            active: false,
        }));
    }
    wrap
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

fn chat_tool_card(
    root: &Root,
    key: &str,
    id: String,
    preview: ToolPreview<'_>,
) -> El {
    let generation = root.app.chat.generation;
    let expanded = root.app.chat.expanded_tool_calls.contains(&id);
    tool_call_card(key, preview, expanded, move |root| {
        let chat = &mut root.app.chat;
        if chat.generation == generation && !chat.expanded_tool_calls.remove(&id) {
            chat.expanded_tool_calls.insert(id.clone());
        }
    })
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
    let out_lines = output_preview.map(|s| s.lines().count()).unwrap_or(0);
    let mut header = row()
        .key(format!("{key}/toggle"))
        .role("button")
        .label(format!("工具调用 {tool_name}，{status}"))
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
            text(tool_name)
                .font(tokens::mono())
                .color(t.text)
                .min_w(0.0)
                .shrink()
                .truncate()
                .help_when_truncated(tool_name),
        )
        .child(text(status).font(tokens::caption()).color(match success {
            Some(false) => t.error,
            Some(true) => t.success,
            None => t.text_secondary,
        }));
    if out_lines > 0 {
        header = header.child(
            text(format!("{out_lines} 行"))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );
    }
    if let Some(ms) = duration_ms {
        header = header.child(el().grow(1.0)).child(
            text(format!("{ms} ms"))
                .font(tokens::tabular(tokens::mono()))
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

pub(super) fn turn_receipts(root: &Root, mut body: El, turn: &str, calls: &[ToolCallView], active: bool) -> El {
    for call in calls {
        let key = format!("{turn}/{}", call.call_id);
        body = body.child(chat_tool_card(root, &format!("turn/tool-{key}"), key, ToolPreview {
            tool_name: &call.tool_name,
            arguments_preview: &call.arguments_preview,
            output_preview: call.output_preview.as_deref(),
            success: call.success,
            duration_ms: call.duration_ms,
            active,
        }));
    }
    body
}

/// The in-flight assistant turn.
pub fn live_row(root: &Root, live: &LiveTurn, width: f32) -> El {
    let t = tokens::tokens();
    let mut body = col().w_full().pb(18.0).gap(6.0);

    if live.reasoning.visible() {
        body = body.child(thinking(
            "live",
            Disclosure::from_turn(live.turn_id.as_deref(), &live.reasoning),
            live.active,
        ));
    }

    if !live.tool_calls.is_empty() {
        body = body.child(tools::group(
            root,
            live.turn_id.as_deref(),
            tools::Calls::Stream(&live.tool_calls, live.active),
        ));
    }

    if !live.message.trim().is_empty() {
        let scope = live.turn_id.as_deref().unwrap_or("live");
        let animate = root.ui.reading.animate_tail(root.app.chat.generation, live);
        body = body.child(crate::ui::annotations::selectable(col().w_full().child(kit::markdown_block(
            scope,
            &live.message,
            width,
            live.active,
            animate,
        )), format!("turn:{scope}"), None));
    } else if live.active && !live.tool_calls.iter().any(|call| call.success.is_none()) {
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
            false,
        ));
    }
    if !reply.tool_calls.is_empty() {
        body = body.child(tools::group(
            root,
            Some(&reply.turn_id),
            tools::Calls::Stream(&reply.tool_calls, false),
        ));
    }
    if !reply.message.trim().is_empty() {
        body = body.child(crate::ui::annotations::selectable(col().w_full().child(kit::markdown_block(
            &reply.turn_id,
            &reply.message,
            width,
            false,
            false,
        )), format!("turn:{}",reply.turn_id), None));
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

fn sanitize_save_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or(raw).trim();
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            other => other,
        })
        .collect();
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        "attachment".into()
    } else {
        trimmed.to_owned()
    }
}

fn clock(ms: u64) -> String {
    crate::platform::time::format_local(ms)
}
