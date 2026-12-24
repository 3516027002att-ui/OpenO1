//! One chat node, the live streaming row, tool-call cards and disclosures.
//!
//! Conditional rendering rule: a thinking disclosure, a tool row or a reaction
//! row only exists when there is data for it — no empty placeholders.
//!
//! Keys are scoped by node id so two rows never collide.

use rune::{El, ScrollSpec, SurfaceFit, Tx, auto_grow, col, el, row, text, text_input};
use serde_json::Value;

use crate::api::dto::{
    ChatNode, ChatRole, ContentItem, EditNodeRequest, NodeVisibility, RevertNodeRequest,
};
use crate::app::Command;
use crate::app::state::{LiveTurn, ToolCallView};
use crate::app::thinking::Reasoning;
use crate::ui::Root;
use crate::ui::state::{ImportedArchiveState, PendingQuote};
use crate::ui::{adapter, kit, motion, tokens, widgets};

const REACTION_CHOICES: [&str; 5] = ["👍", "🎯", "🤔", "❤️", "😂"];

pub fn node_row(root: &Root, node: &ChatNode) -> El {
    let hovered = root.ui.hover_node.as_deref() == Some(node.id.as_str());
    let menu_open = root.ui.node_menu_open.as_deref() == Some(node.id.as_str());
    let actions_visible = hovered || menu_open;
    let editing = root.ui.editing_node.as_deref() == Some(node.id.as_str());
    let disclosure = node_disclosure(root, node);
    let siblings = root.app.chat.sibling_branches(&node.id);
    let has_imported_reasoning = node.metadata.get("imported_reasoning").is_some();
    let build = || build_node(root, node, actions_visible, menu_open, editing, disclosure, siblings.as_ref());

    // Keep mutable controls, disclosures, tool calls, imported archives and
    // asynchronously loaded images out of the memo.
    if actions_visible
        || editing
        || node.visibility == NodeVisibility::Reverted
        || siblings.is_some()
        || !node.annotations.is_empty()
        || !node.attachments.is_empty()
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
    let cache_hits = node_cache_hits(node);
    let version = (
        node.role,
        &node.content_text,
        disclosure,
        model,
        cache_hits,
        node.usage.as_ref().map(|u| u.total_tokens),
        node.created_at_ms,
        display.local.appearance as u8,
        display.reduced_motion(),
        display.reduced_transparency(),
    );
    rune::memo(format!("node-{}", node.id), version, build)
}

fn build_node(
    root: &Root,
    node: &ChatNode,
    actions_visible: bool,
    menu_open: bool,
    editing: bool,
    disclosure: Option<Disclosure<'_>>,
    siblings: Option<&crate::app::branches::SiblingBranches<'_>>,
) -> El {
    let scope = node.id.as_str();
    let mut body = col()
        .w_full()
        .padding(tokens::S2)
        .gap(tokens::S1)
        .on_hover_change({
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

    if editing {
        body = body.child(editor(root, scope, node));
    } else {
        body = body.child(content(root, scope, node));
    }

    if let Some(disclosure) = disclosure {
        body = body.child(thinking(scope, disclosure, false));
    }

    if let Some(imported) = node.metadata.get("imported_reasoning") {
        body = body.child(imported_reasoning_card(root, scope, imported));
    }

    if !node.tool_calls.is_empty() {
        body = body.child(node_tool_calls(root, scope, &node.tool_calls));
    }

    if !node.annotations.is_empty() {
        body = body.child(annotations(scope, node));
    }

    if !node.reactions.is_empty() || actions_visible {
        body = body.child(reactions(root, scope, node, actions_visible));
    }

    body.child(meta(root, scope, node, actions_visible, menu_open))
}

fn content(root: &Root, scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    match node.role {
        ChatRole::User => col()
            .w_full()
            .padding(tokens::S3)
            .gap(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                text(node.content_text.clone())
                    .font(tokens::body())
                    .color(t.text)
                    .wrap()
                    .w_full(),
            )
            .child(attachments(root, scope, &node.attachments)),
        _ => {
            let node_id = node.id.clone();
            col()
                .w_full()
                .gap(tokens::S2)
                // Selecting assistant text stages a pending quote confirmation bar
                // instead of polluting the annotation queue during normal copy.
                .selectable(true)
                .selection_group(true)
                .on_selection_change(move |root: &mut Root, change: &rune::SelectionChange, _| {
                    if change.dragging() || change.started() {
                        return;
                    }
                    let Some(selection) = change.selection() else {
                        if root.ui.pending_quote.as_ref().is_some_and(|p| p.node_id == node_id) {
                            root.ui.pending_quote = None;
                        }
                        return;
                    };
                    let mut combined = String::new();
                    let mut start = None;
                    let mut end = None;
                    for part in selection.texts() {
                        let chunk = part.text();
                        if chunk.trim().is_empty() {
                            continue;
                        }
                        let range = part.range();
                        if start.is_none() {
                            start = Some(range.start as u32);
                        }
                        end = Some(range.end as u32);
                        if !combined.is_empty() {
                            combined.push('\n');
                        }
                        combined.push_str(chunk);
                    }
                    if combined.trim().is_empty() {
                        if root.ui.pending_quote.as_ref().is_some_and(|p| p.node_id == node_id) {
                            root.ui.pending_quote = None;
                        }
                    } else {
                        root.ui.pending_quote = Some(PendingQuote {
                            node_id: node_id.clone(),
                            quote: combined,
                            start_offset: start,
                            end_offset: end,
                        });
                    }
                })
                .child(kit::markdown_block(kit::neutral_kit(), &node.content_text))
                .child(attachments(root, scope, &node.attachments))
        }
    }
}

fn attachments(root: &Root, scope: &str, items: &[ContentItem]) -> El {
    let t = tokens::tokens();
    let mut wrap = row()
        .key(format!("{scope}/attachments"))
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
                    .size(160.0, 112.0)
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
                        text(format!("🖼 {label} · {mime_type}"))
                            .font(tokens::caption())
                            .color(t.text_secondary),
                    );
                    if root.ui.preview_failures.contains_key(artifact_id) {
                        let id = artifact_id.clone();
                        tile = tile.role("button").label("重试图片预览").focusable(true)
                            .on_press(move |root: &mut Root| {
                                adapter::dispatch(root, Command::LoadArtifactImage { artifact_id: id.clone() });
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
                        .h(26.0)
                        .px(tokens::S2)
                        .gap(tokens::S1)
                        .items_center()
                        .radius(tokens::RADIUS_SM)
                        .fill(t.sidebar_bg)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(
                            text(format!("📄 {display_name} · {mime_type}{size}"))
                                .font(tokens::caption())
                                .color(t.text_secondary)
                                .max_w(300.0)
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
                        text(format!("📎 {label}{size}（外部引用）"))
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .max_w(320.0)
                            .truncate_middle(),
                    );
                if let Some(tr) = transcription.as_deref().filter(|s| !s.trim().is_empty()) {
                    card = card.child(
                        text(format!("转写：{tr}"))
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .max_w(360.0)
                            .wrap(),
                    );
                }
                wrap = wrap.child(card);
            }
        }
    }
    wrap
}

fn annotations(scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    let mut list = col().key(format!("{scope}/annotations")).gap(tokens::S1);
    for ann in &node.annotations {
        let quote: String = ann.quote.chars().take(40).collect();
        list = list.child(
            col()
                .w_full()
                .padding(tokens::S2)
                .gap(2.0)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .child(
                    text(format!("“{quote}…”"))
                        .font(tokens::caption())
                        .color(t.text_tertiary)
                        .wrap(),
                )
                .child(
                    text(ann.note.clone())
                        .font(tokens::caption())
                        .color(t.text)
                        .wrap(),
                ),
        );
    }
    list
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

fn node_cache_hits(node: &ChatNode) -> u64 {
    node.usage
        .as_ref()
        .map(|u| u.cached_input_tokens)
        .filter(|&n| n > 0)
        .or_else(|| {
            node.metadata
                .get("prompt_cache_hit_tokens")
                .and_then(Value::as_u64)
        })
        .unwrap_or(0)
}

fn meta(_root: &Root, scope: &str, node: &ChatNode, actions_visible: bool, menu_open: bool) -> El {
    let t = tokens::tokens();
    let mut line = row()
        .key(format!("{scope}/meta"))
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .flex_wrap()
        .child(
            text(clock(node.created_at_ms))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );

    if let Some(model) = node_model(node) {
        line = line.child(
            text(model.to_owned())
                .font(tokens::mono())
                .color(t.text_tertiary)
                .max_w(160.0)
                .truncate(),
        );
    }

    if let Some(usage) = &node.usage {
        let cache = node_cache_hits(node);
        let tok_text = if cache > 0 {
            format!("{} tok · 缓存 {}", usage.total_tokens, cache)
        } else {
            format!("{} tok", usage.total_tokens)
        };
        line = line.child(
            text(tok_text)
                .font(tokens::tabular(tokens::mono()))
                .color(t.text_tertiary),
        );
    }

    line = line.child(el().grow(1.0));

    if actions_visible {
        let content = node.content_text.clone();
        line = line.child(action("复制", move |_root: &mut Root, tx: &mut Tx| {
            tx.copy(content.clone());
        }));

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
            .label("节点操作")
            .expanded(menu_open)
            .focusable(true)
            .h(20.0)
            .px(tokens::S1)
            .center()
            .radius(tokens::RADIUS_SM)
            .press(t.press_overlay)
            .child(
                text(if menu_open { "收起" } else { "⋯" })
                    .font(tokens::caption())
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
        .label("编辑消息")
        .color(t.text)
        .w_full()
        .on_edit(|root: &mut Root| &mut root.ui.edit_draft)
        .on_submit(move |root: &mut Root, _| submit_edit(root, &submit_id));

    let mut editor = col()
        .key(format!("{scope}/editor"))
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(auto_grow(field, 2, 10));
    if let Some(review) = adapter::edit_review(root) {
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
                widgets::chip("编辑/撤回时同时取消关联运行中 Work", cancel_works, |root| {
                    root.ui.revert_cancel_works = !root.ui.revert_cancel_works;
                })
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
            .child(widgets::button(
                "保存并重新生成",
                widgets::Tone::Primary,
                move |root: &mut Root| submit_edit(root, &id),
            )),
    )
}

fn dashed_rule() -> El {
    let t = tokens::tokens();
    let mut line = row().grow(1.0).h(1.0).gap(4.0).items_center();
    for i in 0..16 {
        line = line.child(el().key(format!("dash-{i}")).grow(1.0).h(1.0).fill(t.separator));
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
        if group_info.is_some() || root.app.revert_groups.get(&chat_id).is_none_or(Vec::is_empty) {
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

fn branch_pill(root: &Root, scope: &str, siblings: &crate::app::branches::SiblingBranches<'_>) -> El {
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
    #[cfg(debug_assertions)]
    if root.app.is_preview() {
        let body = node.reasoning_text.as_deref()?;
        return Some(Disclosure {
            turn: Some(&node.id),
            body,
            chars: body.chars().count(),
            warning: None,
            expanded: root.app.prefs.expanded_thinking.contains(&node.id),
        });
    }
    let turn = node.metadata.get("turn_id")?.as_str()?;
    let value = root.app.chat.recent_reasoning.get(turn)?;
    Some(Disclosure::from_turn(Some(turn), value))
}

fn thinking(scope: &str, disclosure: Disclosure<'_>, streaming: bool) -> El {
    let t = tokens::tokens();
    let Disclosure { turn, body, chars, warning, expanded } = disclosure;
    if body.trim().is_empty() {
        return text(warning.unwrap_or_default())
            .key(format!("{scope}/reasoning-gap"))
            .font(tokens::caption())
            .color(t.warn);
    }
    let id = turn.map(str::to_owned);
    let mut head = row()
        .key(format!("{scope}/think-head"))
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .h(24.0)
        .child(
            text(if expanded { "▾" } else { "▸" })
                .font(tokens::caption())
                .color(t.text_tertiary),
        )
        .child(
            text("思考过程")
                .font(tokens::caption())
                .color(t.text_secondary),
        );
    if streaming {
        head = head.child(text("…").font(tokens::caption()).color(t.accent_text));
    }
    head = head.child(
        text(format!("{chars} 字"))
            .font(tokens::tabular(tokens::mono()))
            .color(t.text_tertiary),
    );
    if let Some(warning) = warning {
        head = head.child(
            text(warning)
                .font(tokens::caption())
                .color(t.warn),
        );
    }
    head = head
        .role("button")
        .label("思考过程")
        .expanded(expanded)
        .focusable(true)
        .press(t.press_overlay)
        .press_scale(motion::PRESS_SCALE)
        .on_press(move |root: &mut Root| {
            #[cfg(debug_assertions)]
            if let Some(preview) = root.app.preview.as_mut() {
                if let Some(live) = preview.live.as_mut()
                    && live.turn_id == id
                {
                    live.reasoning.expanded = !live.reasoning.expanded;
                } else if let Some(id) = &id
                    && !root.app.prefs.expanded_thinking.remove(id)
                {
                    root.app.prefs.expanded_thinking.insert(id.clone());
                }
                return;
            }
            root.app.chat.toggle_reasoning(id.as_deref());
        });

    let mut wrap = col()
        .key(format!("{scope}/thinking"))
        .w_full()
        .gap(tokens::S1)
        .child(head);
    if expanded {
        wrap = wrap.child(motion::text_accordion_body(
            col()
                .key(format!("{scope}/think-body"))
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .scroll(ScrollSpec {
                    stick_bottom: streaming,
                })
                .child(
                    text(body.to_string())
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .wrap()
                        .w_full(),
                ),
        ));
    }
    wrap
}

/// Archived OpenAI imported reasoning pointer — strictly isolated from live
/// `recent_reasoning`, loaded lazily from `ArtifactStore` on expand.
fn imported_reasoning_card(root: &Root, scope: &str, pointer: &Value) -> El {
    let t = tokens::tokens();
    let Some(artifact_id) = pointer.get("artifact_id").and_then(Value::as_str) else {
        return el().w(0.0).h(0.0);
    };
    let count = pointer
        .get("thought_items_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let recap = pointer.get("recap").and_then(Value::as_str);
    let art_key = artifact_id.to_owned();
    let expanded = root.ui.expanded_imported_reasoning.contains(&art_key);
    let click_id = art_key.clone();
    let label = match recap.filter(|s| !s.trim().is_empty()) {
        Some(r) => format!("历史思考归档（{count} 条）· {r}"),
        None => format!("历史思考归档（{count} 条）"),
    };
    let mut wrap = col()
        .key(format!("{scope}/imported-reasoning"))
        .w_full()
        .gap(tokens::S1)
        .child(
            row()
                .role("button")
                .label("展开历史思考归档")
                .expanded(expanded)
                .focusable(true)
                .w_full()
                .h(24.0)
                .gap(tokens::S2)
                .items_center()
                .press(t.press_overlay)
                .child(
                    text(if expanded { "▾" } else { "▸" })
                        .font(tokens::caption())
                        .color(t.text_tertiary),
                )
                .child(
                    text(label)
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .truncate()
                        .grow(1.0),
                )
                .on_press(move |root: &mut Root| {
                    if !root.ui.expanded_imported_reasoning.remove(&click_id) {
                        root.ui.expanded_imported_reasoning.insert(click_id.clone());
                        adapter::fetch_imported_reasoning(root, click_id.clone());
                    }
                }),
        );
    if expanded {
        let body = match root.ui.imported_reasoning.get(&art_key) {
            Some(ImportedArchiveState::Loaded(text)) => text.clone(),
            Some(ImportedArchiveState::Loading) => "正在加载历史思考归档…".to_string(),
            Some(ImportedArchiveState::Error(err)) => format!("读取失败：{err}"),
            None => "准备加载…".to_string(),
        };
        wrap = wrap.child(motion::text_accordion_body(
            col()
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .scroll(ScrollSpec { stick_bottom: false })
                .child(
                    text(body)
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap()
                        .w_full(),
                ),
        ));
    }
    wrap
}

fn node_tool_calls(root: &Root, scope: &str, calls: &[Value]) -> El {
    let mut wrap = col().key(format!("{scope}/tools")).w_full().gap(tokens::S1);
    for (idx, call) in calls.iter().enumerate() {
        let call_id = call
            .get("call_id")
            .or_else(|| call.get("id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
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
        wrap = wrap.child(tool_call_card(
            root,
            &format!("{scope}/tool-{idx}"),
            &call_id,
            name,
            &args,
            output.as_deref(),
            success,
            duration_ms,
        ));
    }
    wrap
}

fn json_preview(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_else(|_| other.to_string()),
    }
}

fn tool_call_card(
    root: &Root,
    key: &str,
    call_id: &str,
    tool_name: &str,
    arguments_preview: &str,
    output_preview: Option<&str>,
    success: Option<bool>,
    duration_ms: Option<u64>,
) -> El {
    let t = tokens::tokens();
    let expanded = root.app.prefs.expanded_tool_calls.contains(call_id);
    let status = match success {
        Some(true) => "完成",
        Some(false) => "失败",
        None => "进行中",
    };
    let out_lines = output_preview.map(|s| s.lines().count()).unwrap_or(0);
    let id = call_id.to_owned();
    let mut header = row()
        .role("button")
        .label(format!("工具调用 {tool_name}"))
        .expanded(expanded)
        .focusable(true)
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.sidebar_bg)
        .press(t.press_overlay)
        .child(
            text(if expanded { "▾" } else { "▸" })
                .font(tokens::caption())
                .color(t.text_tertiary),
        )
        .child(text(tool_name).font(tokens::mono()).color(t.text).truncate())
        .child(
            text(status)
                .font(tokens::caption())
                .color(match success {
                    Some(false) => t.error,
                    Some(true) => t.success,
                    None => t.text_secondary,
                }),
        );
    if out_lines > 0 {
        header = header.child(
            text(format!("{out_lines} 行"))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );
    }
    header = header
        .child(el().grow(1.0))
        .child(
            text(duration_ms.map(|ms| format!("{ms} ms")).unwrap_or_default())
                .font(tokens::tabular(tokens::mono()))
                .color(t.text_tertiary),
        )
        .on_press(move |root: &mut Root| {
            if !root.app.prefs.expanded_tool_calls.remove(&id) {
                root.app.prefs.expanded_tool_calls.insert(id.clone());
            }
        });
    let mut card = col().key(key).w_full().gap(tokens::S1).child(header);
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
            .scroll(ScrollSpec { stick_bottom: false });
        if !arguments_preview.trim().is_empty() {
            detail = detail
                .child(widgets::caption("参数"))
                .child(
                    text(arguments_preview.to_owned())
                        .font(tokens::mono())
                        .color(t.text_secondary)
                        .wrap_anywhere(),
                );
        }
        if let Some(out) = output_preview.filter(|s| !s.trim().is_empty()) {
            detail = detail
                .child(widgets::caption("输出"))
                .child(
                    text(out.to_owned())
                        .font(tokens::mono())
                        .color(t.text)
                        .wrap_anywhere(),
                );
        }
        if arguments_preview.trim().is_empty() && output_preview.is_none_or(|s| s.trim().is_empty()) {
            detail = detail.child(widgets::caption("无参数与输出预览"));
        }
        card = card.child(motion::accordion_body(detail));
    }
    card
}

/// The in-flight assistant turn.
pub fn live_row(root: &Root, live: &LiveTurn) -> El {
    let t = tokens::tokens();
    let mut body = col().w_full().padding(tokens::S2).gap(tokens::S1);

    if live.reasoning.incomplete || !live.reasoning.text().trim().is_empty() {
        body = body.child(thinking(
            "live",
            Disclosure::from_turn(live.turn_id.as_deref(), &live.reasoning),
            live.active,
        ));
    }

    for call in &live.tool_calls {
        let ToolCallView {
            call_id,
            tool_name,
            arguments_preview,
            output_preview,
            success,
            duration_ms,
        } = call;
        body = body.child(tool_call_card(
            root,
            &format!("live/tool-{call_id}"),
            call_id,
            tool_name,
            arguments_preview,
            output_preview.as_deref(),
            *success,
            *duration_ms,
        ));
    }

    if !live.message.trim().is_empty() {
        body = body.child(kit::markdown_block(kit::neutral_kit(), &live.message));
    } else if live.active {
        body = body.child(
            text("生成中…")
                .font(tokens::caption())
                .color(t.text_tertiary),
        );
    }

    if live.usage.total_tokens > 0 {
        body = body.child(
            text(format!("{} tok", live.usage.total_tokens))
                .font(tokens::tabular(tokens::mono()))
                .color(t.text_tertiary),
        );
    }
    body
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
