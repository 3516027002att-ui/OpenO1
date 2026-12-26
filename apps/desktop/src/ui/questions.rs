//! A single, non-modal question surface. The Chat/Work composer keeps its
//! draft and focus, and questions from other views stay reachable when folded.
use crate::api::dto::UserQuestion;
use crate::ui::adapter::questions::{self, Item};
use crate::ui::{Root, composer, icons, motion, picker, tokens, widgets, workdesk};
use rune::{El, ScrollSpec, Tx, auto_grow, col, el, row, text, text_input};

pub(super) fn collapse(root: &mut Root) -> bool {
    let queue = &root.ui.questions;
    if !queue.expanded(root) {
        return false;
    }
    let Some(item) = queue.current() else {
        return false;
    };
    if item.input.is_composing() {
        return true;
    }
    let key = item.key;
    root.ui.questions.fold(key, true);
    true
}

fn owner(root: &Root, q: &UserQuestion) -> String {
    if let Some(id) = &q.work_id {
        if let Some(work) = root
            .app
            .works
            .detail
            .iter()
            .chain(root.app.visible_works())
            .find(|work| work.id == *id && !work.title.trim().is_empty())
        {
            return format!("Work · {}", work.title);
        }
        return if workdesk::in_conversation(root) && root.app.works.selected.as_ref() == Some(id) {
            "当前任务".to_owned()
        } else {
            let start = id.char_indices().rev().nth(7).map_or(0, |(i, _)| i);
            format!("Work · {}", &id[start..])
        };
    }
    if let Some(id) = &q.chat_id {
        if root.app.chat.chat_id.as_ref() == Some(id) {
            return format!("Chat · {}", root.app.chat_title());
        }
        if let Some(chat) = root.app.visible_chats().iter().find(|c| c.id == *id) {
            return format!("Chat · {}", chat.display_title());
        }
    }
    "其他会话".into()
}

fn header(root: &Root, item: &Item, expanded: bool) -> El {
    let t = tokens::tokens();
    let key = item.key;
    let queue = &root.ui.questions;
    let index = queue.index;
    let count = queue.rows.len();
    let context = owner(root, &item.question);
    let title = if expanded {
        context.clone()
    } else {
        format!("待回答 · {context}")
    };
    let mut head = row().w_full().min_w(0.0).items_center().gap(4.0).child(
        row()
            .key("questions-toggle")
            .role("button")
            .focusable(true)
            .expanded(expanded)
            .label(if expanded {
                "收起问题"
            } else {
                "查看待回答的问题"
            })
            .min_w(0.0)
            .grow(1.0)
            .h(30.0)
            .px(5.0)
            .items_center()
            .gap(6.0)
            .radius(tokens::RADIUS_SM)
            .hover(t.press_overlay)
            .press(t.press_overlay)
            .child(icons::icon("chat", 15.0, t.accent_text))
            .child(
                text(&title)
                    .font(tokens::caption())
                    .color(t.accent_text)
                    .min_w(0.0)
                    .shrink()
                    .truncate()
                    .help_when_truncated(&title),
            )
            .child(icons::icon(
                if expanded {
                    "chevron-down"
                } else {
                    "chevron-up"
                },
                13.0,
                t.text_secondary,
            ))
            .on_press(move |root: &mut Root| root.ui.questions.fold(key, expanded)),
    );
    if count > 1 {
        let previous = if index == 0 { count - 1 } else { index - 1 };
        let next = (index + 1) % count;
        head = head
            .child(
                icons::button("chevron-left", "上一个问题", move |root| {
                    root.ui.questions.show(key, previous);
                })
                .key("questions-previous"),
            )
            .child(
                widgets::caption(&format!("{} / {count}", index + 1))
                    .font(tokens::tabular(tokens::caption())),
            )
            .child(
                icons::button("chevron-right", "下一个问题", move |root| {
                    root.ui.questions.show(key, next);
                })
                .key("questions-next"),
            );
    }
    head
}

fn choices(item: &Item) -> El {
    let key = item.key;
    let enabled = item.sending.is_none();
    let t = tokens::tokens();
    let mut list = col()
        .key(format!("question-choices-{key}"))
        .w_full()
        .min_w(0.0)
        .gap(2.0)
        .role("radiogroup")
        .label("可选回答")
        .focus_group();
    for (index, option) in item.question.options.iter().enumerate() {
        let active = item.selected == Some(index);
        let option_label = format!("{}. {}", index + 1, option.label);
        let choice = picker::detail_option(&option_label, &option.description, active)
            .key(format!("question-{key}-option-{index}"))
            .role("radio")
            .checked(active)
            .focusable(enabled)
            .disabled(!enabled)
            .focus_highlight(t.text.alpha(0.06))
            .focus_ring(1.0, 0.0, t.iris_a)
            .on_press(move |root: &mut Root| {
                if let Some(item) = root.ui.questions.item_mut(key) {
                    item.input.finish_composition();
                    item.selected = Some(index);
                }
            });
        list = list.child(choice);
    }
    list
}

fn editor(root: &Root, item: &Item) -> El {
    let key = item.key;
    let t = tokens::tokens();
    let input = text_input(&item.input, tokens::body())
        .key(format!("question-{key}-answer"))
        .label(composer::input_label(root, "自定义回答", "提交"))
        .placeholder(
            if item.question.options.is_empty() {
                "写下回答…"
            } else {
                "或输入其他回答…"
            },
            t.text_tertiary,
        )
        .return_inserts_newline(root.app.prefs.display.send_key.enter_newline())
        .disabled(item.sending.is_some())
        .color(t.text)
        .w_full()
        .min_w(0.0)
        .no_focus_ring()
        .on_edit_opt(move |root: &mut Root| root.ui.questions.item_mut(key).map(|r| &mut r.input))
        .on_input_change(move |root: &mut Root, _| {
            if let Some(item) = root.ui.questions.item_mut(key) {
                item.selected = None;
            }
        })
        .on_submit(move |root: &mut Root, _: &mut Tx| questions::submit(root, key, false));
    col()
        .w_full()
        .min_w(0.0)
        .px(10.0)
        .py(7.0)
        .radius(10.0)
        .border(1.0, t.separator)
        .fill(t.bg)
        .focus_within_ring(1.0, 0.0, t.iris_a)
        .focus_within_flat()
        .child(auto_grow(input, 1, 4))
}

fn footer(root: &Root, item: &Item) -> El {
    let key = item.key;
    let busy = item.sending.is_some();
    let ready = questions::ready(root);
    let submit = ready && item.ready();
    let label = if busy {
        "提交中…"
    } else if item.selected.is_some() {
        "提交选项"
    } else {
        "提交回答"
    };
    let mut line = row().w_full().min_w(0.0).items_center().gap(5.0).child(
        widgets::button("取消提问", widgets::Tone::Ghost, move |root| {
            questions::submit(root, key, true);
        })
        .key("question-dismiss")
        .help("结束这次提问，不提交回答")
        .disabled(busy || !ready)
        .focusable(!busy && ready),
    );
    if !ready {
        line = line.child(
            widgets::caption(if workdesk::online(root) {
                "正在同步…"
            } else {
                "等待重连…"
            })
            .min_w(0.0)
            .shrink()
            .truncate(),
        );
    }
    line.child(el().min_w(0.0).grow(1.0)).child(
        widgets::button(
            label,
            if submit {
                widgets::Tone::Primary
            } else {
                widgets::Tone::Secondary
            },
            move |root| questions::submit(root, key, false),
        )
        .key("question-submit")
        .disabled(!submit)
        .focusable(submit)
        .help(composer::send_help(root, label)),
    )
}

pub(super) fn view(root: &Root, width: f32, height: f32) -> Option<El> {
    let q = &root.ui.questions;
    let t = tokens::tokens();
    let mut card = col()
        .key("user-questions")
        .role("region")
        .label("待回答的问题")
        .w(tokens::column_width(width))
        .min_w(0.0)
        .min_h(0.0)
        .self_center()
        .max_h((height * 0.48).clamp(194.0, 452.0))
        .shrink()
        .gap(5.0)
        .px(if width < 450.0 { 8.0 } else { 14.0 })
        .py(6.0)
        .radius(tokens::RADIUS_LG)
        .border(1.0, t.separator)
        .fill(t.card)
        .motion(motion::container());
    if let Some(error) = &q.error {
        card = card.child(
            row()
                .w_full()
                .items_center()
                .gap(8.0)
                .child(
                    widgets::caption("待回答的问题同步失败")
                        .role("alert")
                        .help(error)
                        .color(t.warn)
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate(),
                )
                .child(
                    widgets::button("重试", widgets::Tone::Secondary, |root| {
                        root.ui.questions.invalidate();
                    })
                    .key("question-retry")
                    .disabled(!workdesk::online(root)),
                ),
        );
    }
    let Some(item) = q.current() else {
        return q.error.as_ref().map(|_| card);
    };
    let expanded = q.expanded(root);
    card = card.child(header(root, item, expanded));
    if expanded {
        let mut body = col()
            .key(format!("question-scroll-{}", item.key))
            .w_full()
            .min_h(0.0)
            .min_w(0.0)
            .shrink()
            .gap(6.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .child(
                text(&item.question.question)
                    .font(tokens::section())
                    .color(t.text)
                    .w_full()
                    .px(5.0)
                    .wrap_anywhere()
                    .selectable(true),
            );
        if !item.question.options.is_empty() {
            body = body.child(choices(item));
        }
        body = body.child(editor(root, item));
        card = card
            .child(motion::accordion_body(body))
            .child(footer(root, item));
    }
    Some(card)
}
