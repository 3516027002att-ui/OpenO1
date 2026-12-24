//! Composer: pending quote annotations, attachments, the input field and the
//! footer controls (model, effort, tier, send/stop).

use rune::{El, SurfaceFit, auto_grow, col, el, row, text, text_input};

use crate::api::dto::{OrchestrationProfileKind, ReasoningEffort};
use crate::app::{Command, Screen};
use crate::ui::Root;
use crate::ui::{adapter, motion, tokens, widgets};

pub fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let mut wrap = col()
        .key("composer")
        .w_full()
        .padding(tokens::S3)
        .gap(tokens::S2)
        .fill(t.bg);

    if let Some(chat_id) = root.app.chat.chat_id.as_ref()
        && let Some(groups) = root.app.revert_groups.get(chat_id)
        && let Some(last) = groups.last()
    {
        let group_id = last.id.clone();
        let chat_id = chat_id.clone();
        let description = if groups.len() == 1 {
            format!("已撤回 {} 条消息", last.count)
        } else {
            format!("最近撤回 {} 条消息，共 {} 次可撤销", last.count, groups.len())
        };
        let action = if root.app.tree_write_pending(&chat_id) {
            text("正在更新会话…").font(tokens::caption()).color(t.text_tertiary)
        } else {
            widgets::button("撤销撤回", widgets::Tone::Secondary, move |root: &mut Root| {
                adapter::dispatch(root, Command::UndoRevert {
                    chat_id: chat_id.clone(), group_id: group_id.clone(),
                });
            })
        };
        wrap = wrap.child(row().key("composer-undo-revert").w_full().items_center().gap(tokens::S2)
            .child(text(description).font(tokens::caption()).color(t.text_secondary).truncate().grow(1.0))
            .child(action));
    }
    if let Some(parent) = root.app.composer.branch_from.as_deref() {
        let preview = root.app.chat.node(parent).map(|n| n.preview_text.as_str())
            .or_else(|| root.app.chat.outline.iter().find(|item| item.id == parent).map(|item| item.preview_text.as_str()))
            .filter(|s| !s.trim().is_empty()).unwrap_or(parent);
        let mut strip = row().key("composer-fork").w_full().items_center().gap(tokens::S2)
            .child(text(format!("从这里分叉 · {}", preview.chars().take(42).collect::<String>()))
                .font(tokens::caption()).color(t.text_secondary).truncate().grow(1.0));
        if root.app.composer.sending.is_none() {
            strip = strip.child(widgets::button("取消分叉", widgets::Tone::Ghost, adapter::cancel_fork));
        }
        wrap = wrap.child(strip);
    }
    let draft = &root.app.composer;
    if let Some(pending) = root.ui.pending_quote.clone() {
        let preview: String = pending.quote.chars().take(60).collect();
        let node_id = pending.node_id.clone();
        let quote_for_copy = pending.quote.clone();
        wrap = wrap.child(
            row()
                .key("composer-pending-quote")
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(t.accent_soft)
                .child(
                    text(format!("已选中：“{preview}”"))
                        .font(tokens::caption())
                        .color(t.text)
                        .truncate()
                        .grow(1.0),
                )
                .child(widgets::button("加入批注", widgets::Tone::Primary, move |root| {
                    if let Some(p) = root.ui.pending_quote.take() {
                        if !root.app.composer.annotations.iter().any(|a| {
                            a.target_node_id == node_id
                                && a.quote == p.quote
                                && a.start_offset == p.start_offset
                                && a.end_offset == p.end_offset
                        }) {
                            let ann_id = root.app.next_idempotency_key();
                            root.ui.annotation_notes.insert(ann_id.clone(), rune::TextEdit::new(""));
                            root.app.composer.annotations.push(crate::api::dto::InlineAnnotation {
                                id: ann_id,
                                target_node_id: p.node_id,
                                quote: p.quote,
                                note: String::new(),
                                start_offset: p.start_offset,
                                end_offset: p.end_offset,
                                source_file: None,
                                source_line: None,
                            });
                        }
                    }
                }))
                .child(
                    el().role("button")
                        .label("复制选区")
                        .focusable(true)
                        .h(26.0)
                        .px(tokens::S2)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text("复制").font(tokens::caption()).color(t.text_secondary))
                        .on_press(move |root: &mut Root, tx: &mut rune::Tx| {
                            tx.copy(quote_for_copy.clone());
                            root.ui.pending_quote = None;
                        }),
                )
                .child(widgets::button("取消", widgets::Tone::Ghost, |root| {
                    root.ui.pending_quote = None;
                })),
        );
    }
    if !draft.annotations.is_empty() || !draft.attachments.is_empty() {
        // Keep the growing editor and send/stop controls outside this viewport.
        let mut extras = col()
            .key("composer-extras")
            .w_full()
            .max_h(104.0)
            .min_h(0.0)
            .gap(tokens::S2)
            .scroll(rune::ScrollSpec { stick_bottom: false });
        if !draft.annotations.is_empty() {
            extras = extras.child(annotations(root));
        }
        if !draft.attachments.is_empty() {
            extras = extras.child(attachments(root));
        }
        wrap = wrap.child(extras);
    }

    let field = text_input(&root.ui.composer, tokens::body())
        .key("composer-input")
        .label("消息")
        .placeholder(
            "给 Agent 发消息…（Enter 发送，Shift + Enter 换行）",
            t.text_tertiary,
        )
        .color(t.text)
        .w_full()
        .on_edit(|root: &mut Root| &mut root.ui.composer)
        .on_submit(|root: &mut Root, _| adapter::send_composer(root));

    wrap = wrap.child(
        col()
            .key("composer-field")
            .w_full()
            .padding(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(auto_grow(field, 1, 8)),
    );

    if let Some(error) = root.app.composer.error.clone() {
        wrap = wrap.child(motion::failure_feedback(
            col()
                .key("composer-error")
                .w_full()
                .max_h(56.0)
                .min_h(0.0)
                .scroll(rune::ScrollSpec { stick_bottom: false })
                .child(widgets::banner(&error, widgets::Tone::Danger)),
        ));
    }

    if let Some(review) = adapter::send_review(root) {
        wrap = wrap.child(
            widgets::retry_review("已核对会话", review, adapter::acknowledge_send)
                .key("composer-review-send"),
        );
    }
    wrap.child(footer(root))
}

fn annotations(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("composer-annotations").w_full().gap(tokens::S1);
    for ann in &root.app.composer.annotations {
        let quote: String = ann.quote.chars().take(48).collect();
        let note_slot = root.ui.annotation_notes.get(&ann.id);
        let edit_id = ann.id.clone();
        let remove_id = ann.id.clone();
        list = list.child(
            row()
                .key(format!("composer-ann-{}", ann.id))
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.sidebar_bg)
                .child(
                    text(format!("“{quote}…”"))
                        .font(tokens::caption())
                        .color(t.text_tertiary)
                        .truncate()
                        .max_w(260.0),
                )
                .child(match note_slot {
                    Some(slot) => text_input(slot, tokens::caption())
                        .key(format!("composer-ann-note-{}", ann.id))
                        .label("备注")
                        .placeholder("写一句备注…", t.text_tertiary)
                        .color(t.text)
                        .h(24.0)
                        .min_w(0.0)
                        .grow(1.0)
                        .on_edit(move |root: &mut Root| {
                            root.ui.annotation_notes.entry(edit_id.clone()).or_default()
                        }),
                    None => el().grow(1.0),
                })
                .child(
                    el().role("button")
                        .label("移除备注")
                        .focusable(true)
                        .w(20.0)
                        .h(20.0)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text("×").font(tokens::caption()).color(t.text_tertiary))
                        .on_press(move |root: &mut Root| {
                            root.app.composer.annotations.retain(|a| a.id != remove_id);
                            root.ui.annotation_notes.remove(&remove_id);
                        }),
                ),
        );
    }
    list
}

fn attachments(root: &Root) -> El {
    let t = tokens::tokens();
    let mut bar = row()
        .key("composer-attachments")
        .w_full()
        .gap(tokens::S2)
        .flex_wrap();
    for att in &root.app.composer.attachments {
        let draft_id = att.draft_id;
        let label = if att.uploading {
            format!("{} · 上传中…", att.name)
        } else if let Some(error) = &att.error {
            format!("{} · {error}", att.name)
        } else {
            format!("{} · {}", att.name, tokens::human_bytes(att.byte_len))
        };
        let mut chip = row()
                .key(format!("composer-att-{draft_id}"))
                .h(26.0)
                .px(tokens::S2)
                .gap(tokens::S1)
                .items_center()
                .radius(tokens::RADIUS_PILL)
                .fill(if att.error.is_some() {
                    t.diff_del_bg
                } else {
                    t.sidebar_bg
                });
        if let Some(image) = att.artifact_id.as_ref().and_then(|id| root.ui.previews.get(id)) {
            chip = chip.child(el().size(22.0, 22.0).radius(tokens::RADIUS_SM)
                .pixels_fit(image.pixels(), SurfaceFit::Fit));
        }
        bar = bar.child(chip
                .child(
                    text(label.clone())
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .max_w(280.0)
                        .truncate_middle()
                        .help_when_truncated(label),
                )
                .child(
                    el().role("button")
                        .label("移除附件")
                        .focusable(true)
                        .w(18.0)
                        .h(18.0)
                        .center()
                        .radius(tokens::RADIUS_PILL)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text("×").font(tokens::caption()).color(t.text_tertiary))
                        .on_press(move |root: &mut Root| {
                            root.app.composer.attachments.retain(|a| a.draft_id != draft_id);
                            root.app.upload_queue.retain(|(id,_)| *id != draft_id);
                        }),
                ),
        );
    }
    bar
}

fn footer(root: &Root) -> El {
    let t = tokens::tokens();
    let streaming = root.app.visible_live().is_some_and(|live| live.active);

    let model = root
        .app
        .visible_live()
        .and_then(|l| l.model.clone())
        .filter(|m| !m.trim().is_empty())
        .or_else(|| {
            root.app
                .models
                .bindings
                .iter()
                .find(|b| b.role == "chat")
                .map(|b| b.model_id.clone())
        })
        .unwrap_or_else(|| "未绑定模型".into());

    // Sending None preserves the Chat setting, even if it was previously High.
    let effort_label = match root.app.composer.effort {
        None => "思考：沿用会话",
        Some(ReasoningEffort::Low) => "思考：低",
        Some(ReasoningEffort::Medium) => "思考：中",
        Some(ReasoningEffort::High) => "思考：高",
    };
    let tier_label = match root.app.composer.tier {
        OrchestrationProfileKind::Standard => "执行：Standard",
        OrchestrationProfileKind::Boost => "执行：Boost",
        OrchestrationProfileKind::Pro => "执行：Pro",
    };

    let fork = root.app.composer.branch_from.is_some();
    let mut bar = row()
        .key("composer-footer")
        .w_full()
        .flex_wrap()
        .gap(tokens::S2)
        .items_center()
        .child(
            el().key("composer-attach")
                .role("button")
                .label("添加附件")
                .focusable(true)
                .h(26.0)
                .w(26.0)
                .center()
                .radius(tokens::RADIUS_PILL)
                .fill(t.sidebar_bg)
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(text("+").font(tokens::body()).color(t.text_secondary))
                .on_press(|_root: &mut Root, tx: &mut rune::Tx| {
                    let options = rune::FileDialogOptions {
                        title: "选择附件".into(),
                        ..Default::default()
                    };
                    tx.open_files(options, |root: &mut Root, result, _| {
                        if let Ok(Some(paths)) = result {
                            adapter::attach_files(root, &paths);
                        } else if let Err(err) = result {
                            root.app.toast(
                                crate::app::ToastKind::Warning,
                                format!("无法打开文件选择器：{err}"),
                            );
                        }
                    });
                }),
        )
        .child(widgets::chip(&model, false, |root: &mut Root| {
            root.app.nav.screen = Screen::Models;
        }).key("composer-model").max_w(156.0).help(model));
    if fork {
        bar = bar.child(widgets::caption("沿用会话的思考与执行设置").key("composer-fork-settings"));
    } else {
        bar = bar.child(widgets::chip(effort_label, false, |root: &mut Root| {
            root.app.composer.effort = match root.app.composer.effort {
                None => Some(ReasoningEffort::Low),
                Some(ReasoningEffort::Low) => Some(ReasoningEffort::Medium),
                Some(ReasoningEffort::Medium) => Some(ReasoningEffort::High),
                Some(ReasoningEffort::High) => None,
            };
        }).key("composer-effort"))
        .child(widgets::chip(tier_label, false, |root: &mut Root| {
            root.app.composer.tier = match root.app.composer.tier {
                OrchestrationProfileKind::Standard => OrchestrationProfileKind::Boost,
                OrchestrationProfileKind::Boost => OrchestrationProfileKind::Pro,
                OrchestrationProfileKind::Pro => OrchestrationProfileKind::Standard,
            };
        }).key("composer-tier"));
    }
    bar.child(el().key("composer-footer-spacer").grow(1.0))
        .child(if streaming {
            widgets::button("停止", widgets::Tone::Danger, |root: &mut Root| {
                if let Some(chat_id) = root.app.chat.chat_id.clone() {
                    adapter::dispatch(root, Command::Interrupt { chat_id });
                }
            }).key("composer-stop")
        } else if root.app.composer.sending.is_some() {
            widgets::caption("正在发送…").key("composer-sending")
        } else {
            widgets::button(if fork { "分叉并发送" } else { "发送" }, widgets::Tone::Primary, |root: &mut Root| {
                adapter::send_composer(root);
            }).key(if fork { "composer-send-fork" } else { "composer-send" })
        })
        .fill(t.bg)
}
