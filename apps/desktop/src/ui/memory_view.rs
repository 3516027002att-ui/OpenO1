//! Memory settings: `L-A1` (user instructions) stays editable; `L-A2` (saved
//! memories written by the Agent when explicitly asked) is displayed as a
//! clean read-only summary list supporting search, refresh, and delete only.

use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{CreateMemory, MemoryEntry, MemoryLayer, MemoryStatus, UpdateMemoryPatch};
use crate::app::panels::PanelWrite;
use crate::app::{Command, ToastKind};
use crate::ui::Root;
use crate::ui::settings_view::{actions, connection_note, error_note, hint, ready, section};
use crate::ui::state::UiState;
use crate::ui::widgets::{Tone, button};
use crate::ui::{adapter, icons, tokens, widgets};

pub fn view(root: &Root) -> El {
    let mem = &root.app.memory;
    let mut body = col().key("memory").w_full().gap(tokens::S6);
    if !ready(root) {
        body = body.child(connection_note(root));
    } else if mem.loading {
        body = body.child(hint("正在读取记忆…").role("status"));
    } else if let Some(err) = &mem.error {
        body = body.child(error_note(err, refresh));
    }

    // 1. L-A1: User instructions (create / edit / delete).
    let show_form = form_open(root);
    let mut la1_group = col()
        .key("memory-LA1")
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
                        .child(section("用户指令"))
                        .child(hint("告诉 OpenO1 回答时应遵循哪些长期要求。")),
                )
                .child(
                    button("添加", Tone::Secondary, |r| open_form(r, None))
                        .key("memory-la1-add")
                        .label("添加用户指令")
                        .disabled(!can_open(root)),
                ),
        );
    let mut la1_empty = true;
    let mut inserted = false;
    if show_form && root.ui.memory_create_open {
        la1_group = la1_group.child(form(root));
        inserted = true;
    }
    for item in mem
        .entries
        .iter()
        .filter(|m| m.status == MemoryStatus::Active && m.layer == MemoryLayer::LA1)
    {
        if !la1_empty {
            la1_group = la1_group.child(widgets::divider());
        }
        la1_empty = false;
        if show_form && root.ui.memory_edit_id.as_deref() == Some(item.id.as_str()) {
            la1_group = la1_group.child(form(root));
            inserted = true;
        } else {
            la1_group = la1_group.child(la1_entry(root, item));
        }
    }
    if show_form && !inserted {
        la1_group = la1_group.child(form(root));
    } else if la1_empty && !show_form && ready(root) && !mem.loading && mem.error.is_none() {
        la1_group = la1_group.child(hint("尚未添加指令"));
    }
    body = body.child(la1_group).child(widgets::divider());

    // 2. L-A2: Saved memories (read-only natural-paragraph summaries + search + refresh + delete).
    let query = root.ui.memory_query.text.trim().to_lowercase();
    let t = tokens::tokens();
    let search_bar = row()
        .key("memory-la2-search-bar")
        .w_full()
        .h(36.0)
        .pl(12.0)
        .pr(6.0)
        .gap(8.0)
        .items_center()
        .radius(tokens::RADIUS_PILL)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(icons::icon("search", 15.0, t.text_tertiary))
        .child(
            text_input(&root.ui.memory_query, tokens::body())
                .single_line()
                .key("memory-search-input")
                .label("搜索记忆")
                .placeholder("搜索记忆", t.text_tertiary)
                .color(t.text)
                .grow(1.0)
                .min_w(0.0)
                .h(30.0)
                .on_edit(|r: &mut Root| &mut r.ui.memory_query),
        )
        .child(if !root.ui.memory_query.text.is_empty() {
            icons::button("x", "清除搜索", |r| {
                r.ui.memory_query = TextEdit::new("");
            })
            .size(24.0, 24.0)
        } else {
            el()
        });

    let mut la2_group = col()
        .key("memory-LA2")
        .w_full()
        .gap(tokens::S3)
        .child(
            row()
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(
                    col()
                        .min_w(0.0)
                        .grow(1.0)
                        .gap(tokens::S1)
                        .child(section("已保存的记忆"))
                        .child(hint("你在对话中明确要求 Agent 记住的内容会显示在这里；仅支持搜索和删除。")),
                )
                .child(
                    icons::button("refresh-cw", "刷新记忆", refresh)
                        .key("memory-refresh")
                        .disabled(!ready(root) || mem.loading || pending(root)),
                ),
        )
        .child(search_bar);

    let mut la2_count = 0usize;
    let mut la2_total = 0usize;
    for item in mem
        .entries
        .iter()
        .filter(|m| m.status == MemoryStatus::Active && m.layer == MemoryLayer::LA2)
    {
        la2_total += 1;
        let display = saved_summary(item);
        if !query.is_empty()
            && !display.to_lowercase().contains(&query)
            && !item.title.to_lowercase().contains(&query)
            && !item.detail_text.to_lowercase().contains(&query)
        {
            continue;
        }
        if la2_count > 0 {
            la2_group = la2_group.child(widgets::divider());
        }
        la2_count += 1;
        la2_group = la2_group.child(la2_entry(root, item, display));
    }
    if la2_count == 0 && ready(root) && !mem.loading && mem.error.is_none() {
        la2_group = la2_group.child(hint(if la2_total == 0 {
            "暂无已保存的记忆"
        } else {
            "没有匹配的记忆"
        }));
    }
    body.child(la2_group)
}

fn saved_summary(item: &MemoryEntry) -> &str {
    if !item.summary_text.trim().is_empty() {
        item.summary_text.trim()
    } else if !item.detail_text.trim().is_empty() {
        item.detail_text.trim()
    } else {
        item.title.trim()
    }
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

fn active<'a>(root: &'a Root, id: &str, version: u64, layer: Option<MemoryLayer>) -> Option<&'a MemoryEntry> {
    root.app.memory.entries.iter().find(|e| {
        e.id == id
            && e.version == version
            && e.status == MemoryStatus::Active
            && layer.is_none_or(|l| e.layer == l)
            && matches!(e.layer, MemoryLayer::LA1 | MemoryLayer::LA2)
    })
}

fn delete_controls(root: &Root, item: &MemoryEntry, editable: bool) -> (El, Option<El>) {
    let id = item.id.clone();
    let del = id.clone();
    let version = item.version;
    let pending = root
        .app
        .panel_write_pending(&PanelWrite::Memory(Some(item.chain_id.clone())));
    let confirm = root
        .ui
        .settings
        .memory_delete
        .as_ref()
        .is_some_and(|(i, v)| i == &id && *v == version);
    let mut btns = row().gap(tokens::S1).items_center();
    if !pending && !confirm {
        let available = can_open(root);
        if editable {
            btns = btns.child(
                icons::button("pencil", "编辑指令", move |r| {
                    open_form(r, Some((&id, version)));
                })
                .disabled(!available),
            );
        }
        btns = btns.child(
            icons::button("trash", "删除记忆", move |r| {
                if can_open(r) && active(r, &del, version, None).is_some() {
                    r.ui.settings.memory_delete = Some((del.clone(), version));
                }
            })
            .key(format!("memory-delete-{}", item.id))
            .disabled(!available),
        );
    }
    let extra = if pending {
        Some(hint("正在删除…").role("status"))
    } else if confirm {
        let target = item.id.clone();
        Some(
            actions()
                .child(hint("确定删除这条记忆？"))
                .child(button("取消", Tone::Ghost, |r| {
                    r.ui.settings.memory_delete = None
                }))
                .child(
                    button("确认删除", Tone::Danger, move |r| {
                        if can_open(r)
                            && active(r, &target, version, None).is_some()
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
                    .key(format!("memory-delete-confirm-{}", item.id))
                    .disabled(!can_open(root)),
                ),
        )
    } else {
        None
    };
    (btns, extra)
}

fn la1_entry(root: &Root, item: &MemoryEntry) -> El {
    let t = tokens::tokens();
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
    let (btns, extra) = delete_controls(root, item, true);
    let mut content = col()
        .key(format!("memory-entry-{}", item.id))
        .w_full()
        .gap(tokens::S2)
        .child(row().w_full().gap(tokens::S2).child(copy).child(btns));
    if let Some(extra) = extra {
        content = content.child(extra);
    }
    content
}

fn la2_entry(root: &Root, item: &MemoryEntry, summary: &str) -> El {
    let t = tokens::tokens();
    let copy = text(summary)
        .font(tokens::body())
        .color(t.text)
        .min_w(0.0)
        .grow(1.0)
        .wrap_anywhere();
    let (btns, extra) = delete_controls(root, item, false);
    let mut content = col()
        .key(format!("memory-entry-{}", item.id))
        .w_full()
        .py(4.0)
        .gap(tokens::S2)
        .child(row().w_full().gap(tokens::S2).items_start().child(copy).child(btns));
    if let Some(extra) = extra {
        content = content.child(extra);
    }
    content
}

fn open_form(root: &mut Root, editing: Option<(&str, u64)>) {
    if !can_open(root) {
        return;
    }
    let (title, summary, detail, chain) = if let Some((id, version)) = editing {
        let Some(item) = active(root, id, version, Some(MemoryLayer::LA1)) else {
            root.app
                .toast(ToastKind::Warning, "这条指令已变更，请重新选择。");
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
    ui.memory_form_layer = MemoryLayer::LA1;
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
        return panel.child(hint("正在保存指令…").role("status"));
    }
    let changed = ui.memory_edit_id.as_ref().is_some_and(|id| {
        active(
            root,
            id,
            ui.settings.memory_version.unwrap_or_default(),
            Some(MemoryLayer::LA1),
        )
        .is_none()
    });
    if changed && ready(root) && !root.app.memory.loading {
        panel = panel.child(
            hint("原记录已变更。请先复制需要保留的草稿，再取消编辑并核对最新内容。")
                .role("alert")
                .color(tokens::tokens().warn),
        );
    }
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
            "输入希望 OpenO1 遵循的指令",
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
        let Some(entry) = active(
            root,
            id,
            ui.settings.memory_version.unwrap_or_default(),
            Some(MemoryLayer::LA1),
        ) else {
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
                layer: MemoryLayer::LA1,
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
