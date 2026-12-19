//! One chat node, the live streaming row, and their disclosures.
//!
//! Conditional rendering rule: a thinking disclosure, a tool row or a reaction
//! row only exists when there is data for it — no empty placeholders.
//!
//! Keys are scoped by node id so two rows never collide.

use rune::{El, SurfaceFit, Tx, col, el, row, text, text_input};

use crate::api::dto::{
    ChatNode, ChatRole, ContentItem, EditNodeRequest, InlineAnnotation,
    NodeVisibility, RevertNodeRequest,
};
use crate::app::Command;
use crate::app::state::LiveTurn;
use crate::app::thinking::Reasoning;
use crate::ui::Root;
use crate::ui::{adapter, kit, motion, tokens, widgets};

const REACTION_CHOICES: [&str; 5] = ["👍", "🎯", "🤔", "❤️", "😂"];

pub fn node_row(root: &Root, node: &ChatNode) -> El {
    let hovered = root.ui.hover_node.as_deref() == Some(node.id.as_str());
    let editing = root.ui.editing_node.as_deref() == Some(node.id.as_str());
    let disclosure = node_disclosure(root, node);
    let siblings = root.app.chat.sibling_branches(&node.id);
    let build = || build_node(root, node, hovered, editing, disclosure, siblings.as_ref());

    // Keep mutable controls and asynchronously loaded images out of the
    // memo. The common history row's handlers capture only the node ID.
    if hovered
        || editing
        || node.visibility == NodeVisibility::Reverted
        || siblings.is_some()
        || !node.annotations.is_empty()
        || !node.attachments.is_empty()
        || !node.reactions.is_empty()
    {
        return build();
    }

    // A snapshot can correct content under the same ID, even at equal
    // byte length. Include every displayed value and app-local preference.
    let display = tokens::display_preferences();
    let version = (
        node.role,
        &node.content_text,
        disclosure,
        node.tool_calls.len(),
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
    hovered: bool,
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
                root.ui.hover_node = if inside { Some(id.clone()) } else { None };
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

    if !node.tool_calls.is_empty() {
        body = body.child(widgets::caption(&format!(
            "{} 个工具调用",
            node.tool_calls.len()
        )));
    }

    if !node.annotations.is_empty() {
        body = body.child(annotations(scope, node));
    }

    if !node.reactions.is_empty() || hovered {
        body = body.child(reactions(root, scope, node, hovered));
    }

    body.child(meta(root, scope, node, hovered))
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
                // Selecting assistant text queues a quote annotation.
                .selectable(true)
                .selection_group(true)
                .on_selection_change(move |root: &mut Root, change: &rune::SelectionChange, _| {
                    if change.dragging() || change.started() {
                        return;
                    }
                    let Some(selection) = change.selection() else {
                        return;
                    };
                    for part in selection.texts() {
                        let quote = part.text().to_string();
                        if quote.trim().is_empty() {
                            continue;
                        }
                        if root
                            .app
                            .composer
                            .annotations
                            .iter()
                            .any(|a| a.quote == quote && a.target_node_id == node_id)
                        {
                            continue;
                        }
                        let range = part.range();
                        let ann_id = root.app.next_idempotency_key();
                        root.ui.annotation_notes.insert(ann_id.clone(), rune::TextEdit::new(""));
                        root.app.composer.annotations.push(InlineAnnotation {
                            id: ann_id,
                            target_node_id: node_id.clone(),
                            quote,
                            note: String::new(),
                            start_offset: Some(range.start as u32),
                            end_offset: Some(range.end as u32),
                            source_file: None,
                            source_line: None,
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

fn reactions(_root: &Root, scope: &str, node: &ChatNode, hovered: bool) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key(format!("{scope}/reactions"))
        .gap(tokens::S1)
        .items_center();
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
    if hovered {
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

fn meta(_root: &Root, scope: &str, node: &ChatNode, hovered: bool) -> El {
    let t = tokens::tokens();
    let mut line = row()
        .key(format!("{scope}/meta"))
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .child(
            text(clock(node.created_at_ms))
                .font(tokens::caption())
                .color(t.text_tertiary),
        );

    if let Some(usage) = &node.usage {
        line = line.child(
            text(format!("{} tok", usage.total_tokens))
                .font(tokens::tabular(tokens::mono()))
                .color(t.text_tertiary),
        );
    }

    line = line.child(el().grow(1.0));

    if hovered {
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
                cancel_running_works: false,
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

    line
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
    let id = node.id.clone();
    let mut editor = col()
        .key(format!("{scope}/editor"))
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S2)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            text_input(&root.ui.edit_draft, tokens::body())
                .key(format!("{scope}/edit-draft"))
                .label("编辑消息")
                .color(t.text)
                .min_h(64.0)
                .w_full()
                .on_edit(|root: &mut Root| &mut root.ui.edit_draft),
        );
    if let Some(review) = adapter::edit_review(root) {
        editor = editor.child(
            widgets::retry_review("已核对编辑", review, adapter::acknowledge_edit)
                .key(format!("{scope}/review-edit")),
        );
    }
    editor.child(
            row()
                .gap(tokens::S2)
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
                    {
                        let id = id.clone();
                        move |root: &mut Root| {
                            let Some(chat_id) = root.app.chat.chat_id.clone() else {
                                return;
                            };
                            if root.ui.editing_node.as_ref() != Some(&id)
                                || root.ui.edit_draft.is_composing()
                                || root.ui.edit_draft.text.trim().is_empty() {
                                return;
                            }
                            let content = root.ui.edit_draft.text.clone();
                            let req = EditNodeRequest {
                                content,
                                attachments: None,
                                annotations: None,
                                cancel_running_works: false,
                                revert_turn_l_a2: false,
                                regenerate: true,
                            };
                            let idem = root.app.next_idempotency_key();
                            adapter::dispatch(
                                root,
                                Command::EditNode {
                                    chat_id,
                                    node_id: id.clone(),
                                    req,
                                    idem,
                                },
                            );
                        }
                    },
                )),
        )
}

fn reverted_marker(root: &Root, scope: &str, node: &ChatNode) -> El {
    let t = tokens::tokens();
    let mut line = row()
        .key(format!("{scope}/reverted"))
        .w_full()
        .gap(tokens::S2)
        .items_center()
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .child(
            text("已隐藏")
                .font(tokens::caption())
                .color(t.text_tertiary),
        )
        .child(el().grow(1.0));

    if let (Some(group), Some(chat_id)) =
        (node.revert_group_id.clone(), root.app.chat.chat_id.clone())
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
        wrap = wrap.child(
            text(body.to_string())
                .font(tokens::body())
                .color(t.text_secondary)
                .wrap()
                .w_full()
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg),
        );
    }
    wrap
}

/// The in-flight assistant turn.
pub fn live_row(live: &LiveTurn) -> El {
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
        let status = match call.success {
            Some(true) => "完成",
            Some(false) => "失败",
            None => "进行中",
        };
        body = body.child(
            row()
                .key(format!("live/tool-{}", call.call_id))
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .child(
                    text(call.tool_name.clone())
                        .font(tokens::mono())
                        .color(t.text)
                        .truncate(),
                )
                .child(text(status).font(tokens::caption()).color(t.text_secondary))
                .child(el().grow(1.0))
                .child(
                    text(
                        call.duration_ms
                            .map(|ms| format!("{ms} ms"))
                            .unwrap_or_default(),
                    )
                    .font(tokens::tabular(tokens::mono()))
                    .color(t.text_tertiary),
                ),
        );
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

fn clock(ms: u64) -> String {
    let total_minutes = (ms / 60_000) % (24 * 60);
    format!("{:02}:{:02}", total_minutes / 60, total_minutes % 60)
}
