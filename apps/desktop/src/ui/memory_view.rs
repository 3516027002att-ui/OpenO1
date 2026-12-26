//! Only user-maintained active memories belong in the desktop editor.
use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{CreateMemory, MemoryEntry, MemoryLayer, MemoryStatus, UpdateMemoryPatch};
use crate::app::panels::PanelWrite;
use crate::app::{Command, ToastKind};
use crate::ui::Root;
use crate::ui::settings_view::{actions, connection_note, error_note, hint, page, ready, section};
use crate::ui::state::UiState;
use crate::ui::widgets::{Tone, button};
use crate::ui::{adapter, icons, tokens, widgets};

pub fn view(root: &Root) -> El {
    let mem = &root.app.memory;
    let mut body = col().gap(tokens::S6);
    if !ready(root) {
        body = body.child(connection_note(root));
    } else if mem.loading {
        body = body.child(hint("正在读取记忆…").role("status"));
    } else if let Some(err) = &mem.error {
        body = body.child(error_note(err, refresh));
    }
    for (layer, title, description) in [
        (
            MemoryLayer::LA1,
            "用户指令",
            "告诉 OpenO1 回答时应遵循哪些要求。",
        ),
        (
            MemoryLayer::LA2,
            "希望 Agent 记住的",
            "记录你希望在以后的对话中沿用的偏好和背景。",
        ),
    ] {
        if layer == MemoryLayer::LA2 {
            body = body.child(widgets::divider());
        }
        let show_form = form_open(root) && root.ui.memory_form_layer == layer;
        let mut group = col()
            .key(format!("memory-{layer:?}"))
            .w_full()
            .gap(tokens::S4)
            .child(
                row()
                    .w_full()
                    .gap(tokens::S3)
                    .items_center()
                    .child(
                        col()
                            .min_w(0.0)
                            .grow(1.0)
                            .gap(tokens::S1)
                            .child(section(title))
                            .child(hint(description)),
                    )
                    .child(
                        button("添加", Tone::Secondary, move |r| {
                            open_form(r, layer, None)
                        })
                        .label(format!("添加{title}"))
                        .disabled(!can_open(root)),
                    ),
            );
        let mut empty = true;
        let mut inserted = false;
        if show_form && root.ui.memory_create_open {
            group = group.child(form(root));
            inserted = true;
        }
        for item in mem
            .entries
            .iter()
            .filter(|m| m.status == MemoryStatus::Active && m.layer == layer)
        {
            if !empty {
                group = group.child(widgets::divider());
            }
            empty = false;
            if show_form && root.ui.memory_edit_id.as_deref() == Some(item.id.as_str()) {
                group = group.child(form(root));
                inserted = true;
            } else {
                group = group.child(entry(root, item));
            }
        }
        // A refresh can replace the active version while the user is typing.
        if show_form && !inserted {
            group = group.child(form(root));
        } else if empty && !show_form && ready(root) && !mem.loading && mem.error.is_none() {
            group = group.child(hint(if layer == MemoryLayer::LA1 {
                "尚未添加指令"
            } else {
                "尚未添加记忆"
            }));
        }
        body = body.child(group);
    }
    if ready(root) && mem.error.is_none() && !mem.loading {
        body = body.child(
            actions()
                .w_full()
                .child(el().grow(1.0))
                .child(button("刷新记忆", Tone::Ghost, refresh).disabled(pending(root))),
        );
    }
    page("memory", body)
}

fn refresh(root: &mut Root) {
    adapter::dispatch(
        root,
        Command::LoadMemories {
            layer: None,
            status: None,
        },
    );
}

fn form_open(root: &Root) -> bool {
    root.ui.memory_create_open || root.ui.memory_edit_id.is_some()
}

fn can_open(root: &Root) -> bool {
    ready(root) && !form_open(root) && !root.app.memory.loading && root.app.memory.error.is_none()
}

fn active<'a>(root: &'a Root, id: &str, version: u64) -> Option<&'a MemoryEntry> {
    root.app.memory.entries.iter().find(|e| {
        e.id == id
            && e.version == version
            && e.status == MemoryStatus::Active
            && matches!(e.layer, MemoryLayer::LA1 | MemoryLayer::LA2)
    })
}

fn entry(root: &Root, item: &MemoryEntry) -> El {
    let t = tokens::tokens();
    let id = item.id.clone();
    let del = id.clone();
    let version = item.version;
    let layer = item.layer;
    let pending = root
        .app
        .panel_write_pending(&PanelWrite::Memory(Some(item.chain_id.clone())));
    let confirm = root
        .ui
        .settings
        .memory_delete
        .as_ref()
        .is_some_and(|(i, v)| i == &id && *v == version);
    let mut copy = col().min_w(0.0).grow(1.0).gap(tokens::S1);
    if !item.title.trim().is_empty() && item.title != item.summary_text {
        copy = copy.child(hint(&item.title));
    }
    copy = copy.child(
        text(&item.summary_text)
            .font(tokens::body())
            .color(t.text)
            .wrap_anywhere(),
    );
    if !item.detail_text.trim().is_empty() && item.detail_text != item.summary_text {
        copy = copy.child(hint(&item.detail_text));
    }
    let mut line = row().w_full().gap(tokens::S2).child(copy);
    if !pending && !confirm {
        let available = can_open(root);
        line = line
            .child(
                icons::button("pencil", "编辑记忆", move |r| {
                    open_form(r, layer, Some((&id, version)));
                })
                .disabled(!available),
            )
            .child(
                icons::button("trash", "删除记忆", move |r| {
                    if can_open(r) && active(r, &del, version).is_some() {
                        r.ui.settings.memory_delete = Some((del.clone(), version));
                    }
                })
                .disabled(!available),
            );
    }
    let mut content = col()
        .key(format!("memory-entry-{}", item.id))
        .w_full()
        .gap(tokens::S2)
        .child(line);
    if pending {
        content = content.child(hint("正在删除…").role("status"));
    } else if confirm {
        let target = item.id.clone();
        content = content.child(
            actions()
                .child(hint("确定删除这条记忆？"))
                .child(button("取消", Tone::Ghost, |r| {
                    r.ui.settings.memory_delete = None
                }))
                .child(
                    button("确认删除", Tone::Danger, move |r| {
                        if can_open(r)
                            && active(r, &target, version).is_some()
                            && r.ui
                                .settings
                                .memory_delete
                                .as_ref()
                                .is_some_and(|(i, v)| i == &target && *v == version)
                        {
                            r.ui.settings.memory_delete = None;
                            adapter::dispatch(
                                r,
                                Command::DeleteMemory {
                                    id: target.clone(),
                                    expected_version: version,
                                },
                            );
                        }
                    })
                    .disabled(!can_open(root)),
                ),
        );
    }
    content
}

fn open_form(root: &mut Root, layer: MemoryLayer, editing: Option<(&str, u64)>) {
    if !can_open(root) {
        return;
    }
    let (title, summary, detail, chain) = if let Some((id, version)) = editing {
        let Some(item) = active(root, id, version).filter(|m| m.layer == layer) else {
            root.app
                .toast(ToastKind::Warning, "这条记忆已变更，请重新选择。");
            return;
        };
        (
            item.title.clone(),
            item.summary_text.clone(),
            item.detail_text.clone(),
            Some(item.chain_id.clone()),
        )
    } else {
        (String::new(), String::new(), String::new(), None)
    };
    if root
        .app
        .panel_write_pending(&PanelWrite::Memory(chain.clone()))
    {
        return;
    }
    let ui = &mut root.ui;
    ui.settings.memory_delete = None;
    ui.settings.memory_generation = ui.settings.memory_generation.wrapping_add(1);
    ui.settings.memory_version = editing.map(|(_, version)| version);
    ui.settings.memory_chain = chain;
    ui.memory_create_open = editing.is_none();
    ui.memory_edit_id = editing.map(|(id, _)| id.to_owned());
    ui.memory_form_layer = layer;
    ui.memory_form_title = TextEdit::new(title);
    ui.memory_form_summary = TextEdit::new(summary);
    ui.memory_form_content = TextEdit::new(detail);
}

fn pending(root: &Root) -> bool {
    root.app
        .panel_write_pending(&PanelWrite::Memory(root.ui.settings.memory_chain.clone()))
}

fn current(root: &Root, generation: u64) -> bool {
    form_open(root) && root.ui.settings.memory_generation == generation && !pending(root)
}

fn form(root: &Root) -> El {
    let ui = &root.ui;
    let generation = ui.settings.memory_generation;
    let mut panel = col()
        .key(format!("memory-form-{generation}"))
        .w_full()
        .gap(tokens::S2);
    if pending(root) {
        return panel.child(hint("正在保存记忆…").role("status"));
    }
    let changed = ui.memory_edit_id.as_ref().is_some_and(|id| {
        active(root, id, ui.settings.memory_version.unwrap_or_default()).is_none()
    });
    if changed && ready(root) && !root.app.memory.loading {
        panel = panel.child(
            hint("原记录已变更。请先复制需要保留的草稿，再取消编辑并核对最新内容。")
                .role("alert")
                .color(tokens::tokens().warn),
        );
    }
    let main_label = if ui.memory_form_layer == MemoryLayer::LA1 {
        "输入希望 OpenO1 遵循的指令"
    } else {
        "输入希望 Agent 记住的内容"
    };
    panel
        .child(input(
            generation,
            "title",
            "标题（可选）",
            &ui.memory_form_title,
            |u| &mut u.memory_form_title,
        ))
        .child(input(
            generation,
            "summary",
            main_label,
            &ui.memory_form_summary,
            |u| &mut u.memory_form_summary,
        ))
        .child(input(
            generation,
            "detail",
            "补充说明（可选）",
            &ui.memory_form_content,
            |u| &mut u.memory_form_content,
        ))
        .child(
            actions()
                .w_full()
                .child(el().grow(1.0))
                .child(button("取消", Tone::Ghost, move |r| {
                    if current(r, generation) {
                        r.ui.memory_create_open = false;
                        r.ui.memory_edit_id = None;
                        r.ui.settings.memory_generation = generation.wrapping_add(1);
                        r.ui.memory_form_title = TextEdit::new("");
                        r.ui.memory_form_summary = TextEdit::new("");
                        r.ui.memory_form_content = TextEdit::new("");
                    }
                }))
                .child(
                    button("保存", Tone::Primary, move |r| save(r, generation)).disabled(
                        !ready(root)
                            || changed
                            || root.app.memory.loading
                            || ui.memory_form_summary.text.trim().is_empty(),
                    ),
                ),
        )
}

fn input(
    generation: u64,
    name: &str,
    label: &str,
    value: &TextEdit,
    select: fn(&mut UiState) -> &mut TextEdit,
) -> El {
    let t = tokens::tokens();
    let input = text_input(value, tokens::body())
        .key(format!("memory-{name}-{generation}"))
        .label(label)
        .placeholder(label, t.text_tertiary)
        .color(t.text)
        .w_full()
        .min_w(0.0)
        .px(tokens::S3)
        .fill(t.card)
        .radius(tokens::RADIUS_MD)
        .border(1.0, t.separator)
        .on_edit_opt(move |r: &mut Root| {
            if current(r, generation) {
                Some(select(&mut r.ui))
            } else {
                None
            }
        });
    if name == "title" {
        input.single_line().h(36.0)
    } else {
        input
            .return_inserts_newline(true)
            .py(tokens::S2)
            .min_h(if name == "summary" { 80.0 } else { 56.0 })
            .max_h(220.0)
    }
}

fn save(root: &mut Root, generation: u64) {
    if !current(root, generation) || !ready(root) || root.app.memory.loading {
        return;
    }
    let ui = &root.ui;
    if [
        &ui.memory_form_title,
        &ui.memory_form_summary,
        &ui.memory_form_content,
    ]
    .into_iter()
    .any(TextEdit::is_composing)
    {
        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
        return;
    }
    let title = ui.memory_form_title.text.as_str();
    let summary = ui.memory_form_summary.text.as_str();
    let detail = ui.memory_form_content.text.as_str();
    if summary.trim().is_empty() {
        root.app.toast(ToastKind::Warning, "请填写内容");
        return;
    }
    let command = if let Some(id) = &ui.memory_edit_id {
        let Some(entry) = active(root, id, ui.settings.memory_version.unwrap_or_default()) else {
            root.app
                .toast(ToastKind::Warning, "原记录已变更，请刷新后核对。");
            return;
        };
        if entry.title == title && entry.summary_text == summary && entry.detail_text == detail {
            root.ui.memory_edit_id = None;
            return;
        }
        Command::UpdateMemory {
            id: id.clone(),
            patch: UpdateMemoryPatch {
                expected_version: entry.version,
                title: (entry.title != title).then(|| title.trim().to_owned()),
                summary_text: (entry.summary_text != summary).then(|| summary.trim().to_owned()),
                detail_text: (entry.detail_text != detail).then(|| detail.trim().to_owned()),
                ..Default::default()
            },
        }
    } else {
        Command::CreateMemory {
            req: CreateMemory {
                layer: ui.memory_form_layer,
                title: title.trim().to_owned(),
                summary_text: summary.trim().to_owned(),
                detail_text: detail.trim().to_owned(),
                tags: Vec::new(),
                user_locked: false,
                source_chat_id: None,
                source_node_range: None,
                confidence_bps: 10_000,
                salience_bps: 10_000,
            },
        }
    };
    adapter::dispatch(root, command);
}
