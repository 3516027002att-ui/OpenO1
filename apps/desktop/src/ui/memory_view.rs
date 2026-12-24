//! Memory centre: five-layer memories, CRUD, restore, recall, mesh, thinking
//! threads (edit & merge), Dream (status & config editor) and project memories.

use rune::{El, TextEdit, col, el, row, text, text_input};

use crate::api::dto::{
    CreateMemory, CreateProjectMemory, DreamConfig, MemoryLayer, MemoryStatus,
    PatchThinkingThreadRequest, RecallRequest, ThinkingThreadStatus, UpdateMemoryPatch,
    UpdateProjectMemory,
};
use crate::app::{Command, Screen, ToastKind};
use crate::ui::Root;
use crate::ui::{adapter, kit, motion, tokens, widgets};

pub fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let mut pane = col()
        .key("memory")
        .grow(1.0)
        .min_h(0.0)
        .h_full()
        .padding(tokens::S4)
        .gap(tokens::S3)
        .fill(t.bg);

    pane = pane.child(
        row()
            .w_full()
            .gap(tokens::S2)
            .items_center()
            .child(widgets::section_title("记忆中心"))
            .child(el().grow(1.0))
            .child(widgets::button(
                if root.ui.memory_create_open {
                    "收起新建"
                } else {
                    "新增记忆"
                },
                widgets::Tone::Primary,
                |root: &mut Root| {
                    root.ui.memory_create_open = !root.ui.memory_create_open;
                    if root.ui.memory_create_open {
                        root.ui.memory_edit_id = None;
                        root.ui.memory_form_layer = root.app.memory.layer.unwrap_or(MemoryLayer::LA1);
                        root.ui.memory_form_title = TextEdit::new("");
                        root.ui.memory_form_summary = TextEdit::new("");
                        root.ui.memory_form_content = TextEdit::new("");
                        root.ui.memory_form_tags = TextEdit::new("");
                        root.ui.memory_form_source_chat = TextEdit::new("");
                        root.ui.memory_form_source_range = TextEdit::new("");
                        root.ui.memory_form_locked = false;
                    }
                },
            ))
            .child(widgets::button(
                "刷新",
                widgets::Tone::Secondary,
                |root: &mut Root| {
                    adapter::dispatch(
                        root,
                        Command::LoadMemories {
                            layer: root.app.memory.layer,
                            status: root.app.memory.status,
                        },
                    );
                    adapter::dispatch(root, Command::LoadMesh);
                    adapter::dispatch(root, Command::LoadThreads);
                    adapter::dispatch(root, Command::LoadDreamConfig);
                    adapter::dispatch(root, Command::LoadDreamRuns);
                    if let Some(pid) = root.app.nav.project_id.clone() {
                        adapter::dispatch(
                            root,
                            Command::LoadProjectMemories {
                                project_id: pid,
                                include_inactive: false,
                            },
                        );
                    }
                },
            )),
    );

    pane = pane.child(filters(root));
    pane = pane.child(recall_box(root));

    let mut body = col()
        .key("memory-body")
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S3)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    if root.ui.memory_create_open {
        body = body.child(memory_form(root, None));
    }
    body = body.child(memories(root));
    if root.app.nav.project_id.is_some() {
        body = body.child(project_memories(root));
    }
    body = body.child(threads(root));
    body = body.child(mesh(root));
    body = body.child(dream(root));

    pane.child(body)
}

fn layer_label(layer: MemoryLayer) -> &'static str {
    match layer {
        MemoryLayer::LA1 => "L-A1",
        MemoryLayer::LA2 => "L-A2",
        MemoryLayer::LP1 => "L-P1",
        MemoryLayer::LP2 => "L-P2",
        MemoryLayer::LP3 => "L-P3",
    }
}

fn filters(root: &Root) -> El {
    let mut bar = row().key("memory-layers").gap(tokens::S1).flex_wrap();
    bar = bar.child(widgets::chip(
        "全部",
        root.app.memory.layer.is_none(),
        |root: &mut Root| {
            adapter::dispatch(
                root,
                Command::LoadMemories {
                    layer: None,
                    status: root.app.memory.status,
                },
            );
        },
    ));
    for layer in [
        MemoryLayer::LA1,
        MemoryLayer::LA2,
        MemoryLayer::LP1,
        MemoryLayer::LP2,
        MemoryLayer::LP3,
    ] {
        let selected = root.app.memory.layer == Some(layer);
        bar = bar.child(widgets::chip(layer_label(layer), selected, move |root: &mut Root| {
            adapter::dispatch(
                root,
                Command::LoadMemories {
                    layer: Some(layer),
                    status: root.app.memory.status,
                },
            );
        }));
    }
    bar = bar.child(el().w(tokens::S2));
    for (status, label) in [
        (Some(MemoryStatus::Active), "生效中"),
        (Some(MemoryStatus::Superseded), "已被取代"),
        (Some(MemoryStatus::Deleted), "已删除"),
    ] {
        let selected = root.app.memory.status.unwrap_or_default() == status.unwrap_or_default();
        bar = bar.child(
            widgets::chip(label, selected, move |root: &mut Root| {
                adapter::dispatch(
                    root,
                    Command::LoadMemories {
                        layer: root.app.memory.layer,
                        status,
                    },
                );
            })
            .h(24.0)
            .px(tokens::S2),
        );
    }
    bar
}

fn recall_box(root: &Root) -> El {
    let t = tokens::tokens();
    let mem = &root.app.memory;
    let mut box_el = col().key("recall").w_full().gap(tokens::S1).child(
        row()
            .gap(tokens::S2)
            .items_center()
            .child(
                text_input(&root.ui.memory_query, tokens::body())
                    .key("memory-query")
                    .label("召回")
                    .placeholder("按关键词或句柄召回…", t.text_tertiary)
                    .color(t.text)
                    .h(28.0)
                    .px(tokens::S2)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.card)
                    .grow(1.0)
                    .on_edit(|root: &mut Root| &mut root.ui.memory_query)
                    .on_submit(|root: &mut Root, _| run_recall(root)),
            )
            .child(
                widgets::button(
                    if mem.recall_loading { "召回中…" } else { "召回" },
                    widgets::Tone::Secondary,
                    run_recall,
                )
                .disabled(mem.recall_loading),
            )
            .child(widgets::button("清空", widgets::Tone::Ghost, |root| {
                root.ui.memory_query = TextEdit::new("");
                root.app.memory.recall_hits.clear();
                root.app.memory.recall_searched = false;
                root.app.memory.recall_error = None;
            })),
    );
    if let Some(err) = &mem.recall_error {
        box_el = box_el.child(motion::failure_feedback(widgets::banner(err, widgets::Tone::Danger)));
    } else if mem.recall_loading {
        box_el = box_el.child(widgets::caption("正在检索相关记忆…"));
    } else if mem.recall_searched && mem.recall_hits.is_empty() {
        box_el = box_el.child(widgets::caption("未召回相关记忆"));
    } else if !mem.recall_hits.is_empty() {
        let mut hits = col().gap(2.0);
        for hit in mem.recall_hits.iter().take(8) {
            let snippet: String = hit.content.chars().take(72).collect();
            let hit_id = hit.entity_id.clone();
            let src_chat = root
                .app
                .memory
                .entries
                .iter()
                .find(|m| m.id == hit_id)
                .and_then(|m| m.source_chat_id.clone());
            hits = hits.child(
                row()
                    .role("button")
                    .label(format!("打开召回项 {}", hit.title))
                    .focusable(true)
                    .w_full()
                    .padding(tokens::S1)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.sidebar_bg)
                    .press(t.press_overlay)
                    .child(
                        text(format!("· {} — {snippet}", hit.title))
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .wrap()
                            .grow(1.0),
                    )
                    .on_press(move |root: &mut Root| {
                        if let Some(cid) = &src_chat
                            && root.app.chats.iter().any(|c| &c.id == cid)
                        {
                            adapter::select_chat(root, cid.clone());
                            root.app.nav.screen = Screen::Chat;
                        } else if let Some(entry) =
                            root.app.memory.entries.iter().find(|m| m.id == hit_id).cloned()
                        {
                            begin_edit_memory(root, &entry);
                        }
                    }),
            );
        }
        box_el = box_el.child(hits);
    }
    box_el
}

fn run_recall(root: &mut Root) {
    if root.ui.memory_query.is_composing() {
        return;
    }
    let query = root.ui.memory_query.text.trim().to_string();
    if query.is_empty() {
        root.app.toast(ToastKind::Warning, "请输入要召回的关键词");
        return;
    }
    adapter::dispatch(
        root,
        Command::Recall {
            req: RecallRequest {
                query: Some(query),
                ..Default::default()
            },
        },
    );
}

fn begin_edit_memory(root: &mut Root, entry: &crate::api::dto::MemoryEntry) {
    root.ui.memory_create_open = false;
    root.ui.memory_edit_id = Some(entry.id.clone());
    root.ui.memory_form_layer = entry.layer;
    root.ui.memory_form_title = TextEdit::new(entry.title.clone());
    root.ui.memory_form_summary = TextEdit::new(entry.summary_text.clone());
    root.ui.memory_form_content = TextEdit::new(entry.detail_text.clone());
    root.ui.memory_form_tags = TextEdit::new(entry.tags.join(", "));
    root.ui.memory_form_source_chat = TextEdit::new(entry.source_chat_id.clone().unwrap_or_default());
    root.ui.memory_form_source_range =
        TextEdit::new(entry.source_node_range.clone().unwrap_or_default());
    root.ui.memory_form_locked = entry.user_locked;
}

fn form_field(
    label: &'static str,
    edit: &TextEdit,
    select: fn(&mut crate::ui::state::UiState) -> &mut TextEdit,
) -> El {
    let t = tokens::tokens();
    text_input(edit, tokens::caption())
        .label(label)
        .placeholder(label, t.text_tertiary)
        .color(t.text)
        .h(26.0)
        .px(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.bg)
        .w_full()
        .on_edit(move |root: &mut Root| select(&mut root.ui))
}

fn memory_form(root: &Root, editing: Option<(String, u64)>) -> El {
    let t = tokens::tokens();
    let is_edit = editing.is_some();
    let mut panel = col()
        .key(if is_edit { "memory-edit-form" } else { "memory-create-form" })
        .w_full()
        .gap(tokens::S1)
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(widgets::caption(if is_edit { "编辑记忆（CAS 追加新版本）" } else { "新建记忆" }));
    if !is_edit {
        panel = panel.child(
            widgets::chip(
                &format!("层级：{}", layer_label(root.ui.memory_form_layer)),
                false,
                |root| {
                    root.ui.memory_form_layer = match root.ui.memory_form_layer {
                        MemoryLayer::LA1 => MemoryLayer::LA2,
                        MemoryLayer::LA2 => MemoryLayer::LP1,
                        MemoryLayer::LP1 => MemoryLayer::LP2,
                        MemoryLayer::LP2 => MemoryLayer::LP3,
                        MemoryLayer::LP3 => MemoryLayer::LA1,
                    };
                },
            )
            .h(22.0),
        );
    }
    panel = panel
        .child(form_field("标题", &root.ui.memory_form_title, |u| &mut u.memory_form_title))
        .child(form_field("摘要（必填）", &root.ui.memory_form_summary, |u| &mut u.memory_form_summary))
        .child(form_field("完整详情", &root.ui.memory_form_content, |u| &mut u.memory_form_content))
        .child(form_field("标签（逗号分隔）", &root.ui.memory_form_tags, |u| &mut u.memory_form_tags))
        .child(
            row()
                .gap(tokens::S1)
                .child(form_field("来源会话 ID（可选）", &root.ui.memory_form_source_chat, |u| &mut u.memory_form_source_chat))
                .child(form_field("来源节点范围（可选）", &root.ui.memory_form_source_range, |u| &mut u.memory_form_source_range)),
        )
        .child(
            row()
                .gap(tokens::S2)
                .items_center()
                .child(
                    widgets::chip(
                        if root.ui.memory_form_locked { "已锁定" } else { "未锁定" },
                        root.ui.memory_form_locked,
                        |root| root.ui.memory_form_locked = !root.ui.memory_form_locked,
                    )
                    .h(24.0),
                )
                .child(el().grow(1.0))
                .child(widgets::button("取消", widgets::Tone::Ghost, |root| {
                    root.ui.memory_create_open = false;
                    root.ui.memory_edit_id = None;
                }))
                .child(widgets::button("保存", widgets::Tone::Primary, move |root| {
                    let ui = &root.ui;
                    if [
                        &ui.memory_form_title,
                        &ui.memory_form_summary,
                        &ui.memory_form_content,
                        &ui.memory_form_tags,
                        &ui.memory_form_source_chat,
                        &ui.memory_form_source_range,
                    ]
                    .into_iter()
                    .any(TextEdit::is_composing)
                    {
                        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
                        return;
                    }
                    let summary = ui.memory_form_summary.text.trim().to_owned();
                    if summary.is_empty() {
                        root.app.toast(ToastKind::Warning, "摘要必填");
                        return;
                    }
                    let title = ui.memory_form_title.text.trim().to_owned();
                    let detail = ui.memory_form_content.text.trim().to_owned();
                    let tags: Vec<String> = ui
                        .memory_form_tags
                        .text
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect();
                    let src_chat = (!ui.memory_form_source_chat.text.trim().is_empty())
                        .then(|| ui.memory_form_source_chat.text.trim().to_owned());
                    let src_range = (!ui.memory_form_source_range.text.trim().is_empty())
                        .then(|| ui.memory_form_source_range.text.trim().to_owned());
                    let locked = ui.memory_form_locked;
                    let layer = ui.memory_form_layer;
                    // Close only after daemon confirms success so CAS/network errors keep input.
                    if let Some((id, version)) = &editing {
                        let patch = UpdateMemoryPatch {
                            expected_version: *version,
                            title: Some(title),
                            summary_text: Some(summary),
                            detail_text: Some(detail),
                            tags: Some(tags),
                            user_locked: Some(locked),
                            source_chat_id: Some(src_chat),
                            source_node_range: Some(src_range),
                            ..Default::default()
                        };
                        adapter::dispatch(root, Command::UpdateMemory { id: id.clone(), patch });
                    } else {
                        let req = CreateMemory {
                            layer,
                            title,
                            summary_text: summary,
                            detail_text: detail,
                            tags,
                            user_locked: locked,
                            source_chat_id: src_chat,
                            source_node_range: src_range,
                            confidence_bps: 10_000,
                            salience_bps: 10_000,
                        };
                        adapter::dispatch(root, Command::CreateMemory { req });
                    }
                })),
        );
    panel
}

fn memories(root: &Root) -> El {
    let t = tokens::tokens();
    let mem = &root.app.memory;
    let mut list = col().key("memories").w_full().gap(tokens::S1);

    if mem.loading && mem.entries.is_empty() {
        return list.child(motion::status_text(
            widgets::caption("正在加载记忆…").key("memories-loading"),
        ));
    }
    if mem.loading {
        list = list.child(motion::status_text(
            widgets::caption("正在切换筛选…").key("memories-loading"),
        ));
    }
    if let Some(err) = &mem.error {
        return list
            .child(motion::failure_feedback(widgets::banner(err, widgets::Tone::Danger)))
            .child(widgets::button("重试加载", widgets::Tone::Secondary, |root| {
                adapter::dispatch(
                    root,
                    Command::LoadMemories {
                        layer: root.app.memory.layer,
                        status: root.app.memory.status,
                    },
                );
            }));
    }

    list = list.child(
        row()
            .gap(tokens::S1)
            .items_center()
            .child(widgets::caption("记忆"))
            .child(kit::rolling_number(
                kit::neutral_kit(),
                "memories-count",
                mem.entries.len() as f64,
                tokens::tabular(tokens::mono()),
                t.text_tertiary,
            ))
            .child(widgets::caption("条")),
    );

    if mem.entries.is_empty() {
        return list.child(widgets::empty_state("当前筛选下暂无记忆", "切换层级或状态，或点击「新增记忆」"));
    }

    let show_layer_badge = mem.layer.is_none();
    for entry in &mem.entries {
        let id = entry.id.clone();
        let version = entry.version;
        let locked = entry.user_locked;
        let lock_id = entry.id.clone();
        let delete_id = entry.id.clone();
        let restore_id = entry.id.clone();
        let edit_entry = entry.clone();
        let is_editing = root.ui.memory_edit_id.as_deref() == Some(id.as_str());
        let status = match entry.status {
            MemoryStatus::Active => "",
            MemoryStatus::Superseded => "（已被取代）",
            MemoryStatus::Deleted => "（已删除）",
        };
        let mut head = row().w_full().gap(tokens::S2).items_center();
        if show_layer_badge {
            head = head.child(
                row()
                    .h(18.0)
                    .px(tokens::S1)
                    .items_center()
                    .radius(tokens::RADIUS_PILL)
                    .fill(t.accent_soft)
                    .child(
                        text(layer_label(entry.layer))
                            .font(tokens::mono())
                            .color(t.accent_text),
                    ),
            );
        }
        head = head
            .child(
                text(format!("{}{}", entry.title, status))
                    .font(tokens::body())
                    .color(t.text)
                    .truncate()
                    .grow(1.0),
            )
            .child(
                text(format!("v{}", entry.version))
                    .font(tokens::tabular(tokens::mono()))
                    .color(t.text_tertiary),
            );
        if entry.status == MemoryStatus::Active {
            head = head
                .child(widgets::button("编辑", widgets::Tone::Ghost, move |root| {
                    begin_edit_memory(root, &edit_entry);
                }))
                .child(
                    el().role("button")
                        .label(if locked { "解锁" } else { "锁定" })
                        .focusable(true)
                        .h(20.0)
                        .px(tokens::S2)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text(if locked { "🔒" } else { "🔓" }).font(tokens::caption()))
                        .on_press(move |root: &mut Root| {
                            adapter::dispatch(
                                root,
                                Command::UpdateMemory {
                                    id: lock_id.clone(),
                                    patch: UpdateMemoryPatch {
                                        expected_version: version,
                                        user_locked: Some(!locked),
                                        ..Default::default()
                                    },
                                },
                            );
                        }),
                )
                .child(
                    el().role("button")
                        .label("删除")
                        .focusable(true)
                        .h(20.0)
                        .px(tokens::S2)
                        .center()
                        .radius(tokens::RADIUS_SM)
                        .press(t.press_overlay)
                        .press_scale(motion::PRESS_SCALE)
                        .child(text("删除").font(tokens::caption()).color(t.text_secondary))
                        .on_press(move |root: &mut Root| {
                            adapter::dispatch(
                                root,
                                Command::DeleteMemory {
                                    id: delete_id.clone(),
                                    expected_version: version,
                                },
                            );
                        }),
                );
        } else {
            head = head.child(widgets::button("恢复此版本", widgets::Tone::Secondary, move |root| {
                adapter::dispatch(
                    root,
                    Command::RestoreMemory {
                        id: restore_id.clone(),
                    },
                );
            }));
        }

        let mut card = col()
            .key(format!("memory-{id}"))
            .w_full()
            .gap(2.0)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(head)
            .child(
                text(entry.summary_text.clone())
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .wrap(),
            );
        if !entry.detail_text.trim().is_empty() && entry.detail_text.trim() != entry.summary_text.trim() {
            card = card.child(
                text(entry.detail_text.clone())
                    .font(tokens::caption())
                    .color(t.text)
                    .wrap(),
            );
        }
        if !entry.tags.is_empty() || entry.source_chat_id.is_some() || entry.source_node_range.is_some() {
            let mut meta_parts = Vec::new();
            if !entry.tags.is_empty() {
                meta_parts.push(format!("标签：{}", entry.tags.join(", ")));
            }
            if let Some(cid) = &entry.source_chat_id {
                let title = root
                    .app
                    .chats
                    .iter()
                    .find(|c| &c.id == cid)
                    .map(|c| c.title.as_str())
                    .unwrap_or(cid.as_str());
                meta_parts.push(format!("来源：{title}"));
            }
            if let Some(range) = &entry.source_node_range {
                meta_parts.push(format!("范围：{range}"));
            }
            card = card.child(widgets::caption(&meta_parts.join(" · ")).wrap());
        }
        if is_editing {
            card = card.child(memory_form(root, Some((id, version))));
        }
        list = list.child(card);
    }
    list
}

fn project_memories(root: &Root) -> El {
    let t = tokens::tokens();
    let Some(project_id) = root.app.nav.project_id.clone() else {
        return el().w(0.0).h(0.0);
    };
    let mut section = col()
        .key("project-memories")
        .w_full()
        .gap(tokens::S1)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(tokens::S2)
                .child(widgets::caption(&format!(
                    "项目记忆 · {} 条",
                    root.app.memory.project_memories.len()
                )))
                .child(el().grow(1.0))
                .child(widgets::button(
                    if root.ui.proj_mem_open { "收起" } else { "新增项目记忆" },
                    widgets::Tone::Secondary,
                    |root| {
                        root.ui.proj_mem_open = !root.ui.proj_mem_open;
                        root.ui.proj_mem_edit_id = None;
                        root.ui.proj_mem_title = TextEdit::new("");
                        root.ui.proj_mem_content = TextEdit::new("");
                        root.ui.proj_mem_locked = false;
                    },
                )),
        );
    if root.app.memory.project_memories_loading {
        section = section.child(widgets::caption("正在加载项目记忆…"));
    } else if let Some(err) = &root.app.memory.project_memories_error {
        section = section.child(motion::failure_feedback(widgets::caption(err).wrap()));
    }
    if root.ui.proj_mem_open {
        let pid = project_id.clone();
        let editing = root.ui.proj_mem_edit_id.clone();
        section = section.child(
            col()
                .w_full()
                .gap(tokens::S1)
                .child(form_field("分类", &root.ui.proj_mem_category, |u| &mut u.proj_mem_category))
                .child(form_field("标题", &root.ui.proj_mem_title, |u| &mut u.proj_mem_title))
                .child(form_field("内容（必填）", &root.ui.proj_mem_content, |u| &mut u.proj_mem_content))
                .child(
                    row()
                        .gap(tokens::S2)
                        .child(
                            widgets::chip(
                                if root.ui.proj_mem_locked { "已锁定" } else { "未锁定" },
                                root.ui.proj_mem_locked,
                                |root| root.ui.proj_mem_locked = !root.ui.proj_mem_locked,
                            )
                            .h(22.0),
                        )
                        .child(el().grow(1.0))
                        .child(widgets::button("保存", widgets::Tone::Primary, move |root| {
                            let content = root.ui.proj_mem_content.text.trim().to_owned();
                            if content.is_empty() {
                                root.app.toast(ToastKind::Warning, "项目记忆内容必填");
                                return;
                            }
                            let category = {
                                let c = root.ui.proj_mem_category.text.trim();
                                if c.is_empty() { "architecture".into() } else { c.to_owned() }
                            };
                            let title = root.ui.proj_mem_title.text.trim().to_owned();
                            let user_locked = root.ui.proj_mem_locked;
                            // Keep form open until save succeeds.
                            if let Some((mid, ver)) = editing.as_ref().and_then(|mid| {
                                root.app
                                    .memory
                                    .project_memories
                                    .iter()
                                    .find(|m| &m.id == mid)
                                    .map(|m| (m.id.clone(), m.version))
                            }) {
                                adapter::dispatch(
                                    root,
                                    Command::UpdateProjectMemory {
                                        project_id: pid.clone(),
                                        memory_id: mid,
                                        req: UpdateProjectMemory {
                                            expected_version: ver,
                                            category: Some(category),
                                            title: Some(title),
                                            content: Some(content),
                                            user_locked: Some(user_locked),
                                        },
                                    },
                                );
                            } else {
                                adapter::dispatch(
                                    root,
                                    Command::CreateProjectMemory {
                                        project_id: pid.clone(),
                                        req: CreateProjectMemory {
                                            category,
                                            title,
                                            content,
                                            user_locked,
                                            source_work_id: None,
                                        },
                                    },
                                );
                            }
                        })),
                ),
        );
    }
    for pm in &root.app.memory.project_memories {
        let mid = pm.id.clone();
        let pid_del = project_id.clone();
        let ver = pm.version;
        let edit_pm = pm.clone();
        section = section.child(
            row()
                .key(format!("pm-{mid}"))
                .w_full()
                .gap(tokens::S2)
                .items_center()
                .child(
                    col()
                        .grow(1.0)
                        .min_w(0.0)
                        .child(text(format!("[{}] {}", pm.category, pm.title)).font(tokens::caption()).color(t.text).truncate())
                        .child(text(pm.content.clone()).font(tokens::caption()).color(t.text_secondary).wrap()),
                )
                .child(widgets::button("编辑", widgets::Tone::Ghost, move |root| {
                    root.ui.proj_mem_open = true;
                    root.ui.proj_mem_edit_id = Some(edit_pm.id.clone());
                    root.ui.proj_mem_category = TextEdit::new(edit_pm.category.clone());
                    root.ui.proj_mem_title = TextEdit::new(edit_pm.title.clone());
                    root.ui.proj_mem_content = TextEdit::new(edit_pm.content.clone());
                    root.ui.proj_mem_locked = edit_pm.user_locked;
                }))
                .child(widgets::button("删除", widgets::Tone::Ghost, move |root| {
                    adapter::dispatch(
                        root,
                        Command::DeleteProjectMemory {
                            project_id: pid_del.clone(),
                            memory_id: mid.clone(),
                            expected_version: ver,
                        },
                    );
                })),
        );
    }
    section
}

fn threads(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("threads").w_full().gap(tokens::S1);
    list = list.child(widgets::caption("思考线 · Thinking Threads"));
    for thread in &root.app.memory.threads {
        let id = thread.id.clone();
        let select_id = thread.id.clone();
        let edit_thread = thread.clone();
        let selected = root.app.memory.selected_thread.as_deref() == Some(id.as_str());
        let editing = root.ui.thread_edit_id.as_deref() == Some(id.as_str());
        list = list.child(
            row()
                .key(format!("thread-{id}"))
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if selected { t.accent_soft } else { t.card })
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .child(
                    text(thread.topic.clone())
                        .font(tokens::body())
                        .color(t.text)
                        .truncate()
                        .grow(1.0),
                )
                .child(
                    text(thread.summary_line.clone())
                        .font(tokens::caption())
                        .color(t.text_tertiary)
                        .truncate(),
                )
                .child(widgets::button("编辑/合并", widgets::Tone::Ghost, move |root| {
                    if root.ui.thread_edit_id.as_deref() == Some(edit_thread.id.as_str()) {
                        root.ui.thread_edit_id = None;
                    } else {
                        root.ui.thread_edit_id = Some(edit_thread.id.clone());
                        root.ui.thread_edit_topic = TextEdit::new(edit_thread.topic.clone());
                        root.ui.thread_edit_summary = TextEdit::new(edit_thread.summary_line.clone());
                        root.ui.thread_merge_target = TextEdit::new("");
                    }
                }))
                .on_press(move |root: &mut Root| {
                    adapter::dispatch(
                        root,
                        Command::LoadThreadEntries {
                            thread_id: select_id.clone(),
                        },
                    );
                }),
        );
        if editing {
            let save_id = id.clone();
            let ver = thread.version;
            let archive_id = id.clone();
            let merge_id = id.clone();
            list = list.child(
                col()
                    .w_full()
                    .padding(tokens::S2)
                    .gap(tokens::S1)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.card)
                    .border(1.0, t.separator)
                    .child(form_field("主题", &root.ui.thread_edit_topic, |u| &mut u.thread_edit_topic))
                    .child(form_field("摘要行", &root.ui.thread_edit_summary, |u| &mut u.thread_edit_summary))
                    .child(form_field("合并到目标思考线 ID（可选）", &root.ui.thread_merge_target, |u| &mut u.thread_merge_target))
                    .child(
                        row()
                            .gap(tokens::S1)
                            .child(widgets::button("保存修改", widgets::Tone::Primary, move |root| {
                                let topic = root.ui.thread_edit_topic.text.trim().to_owned();
                                let summary = root.ui.thread_edit_summary.text.trim().to_owned();
                                adapter::dispatch(
                                    root,
                                    Command::PatchThread {
                                        id: save_id.clone(),
                                        req: PatchThinkingThreadRequest {
                                            expected_version: Some(ver),
                                            topic: (!topic.is_empty()).then_some(topic),
                                            summary_line: Some(summary),
                                            ..Default::default()
                                        },
                                    },
                                );
                            }))
                            .child(widgets::button("归档", widgets::Tone::Ghost, move |root| {
                                adapter::dispatch(
                                    root,
                                    Command::PatchThread {
                                        id: archive_id.clone(),
                                        req: PatchThinkingThreadRequest {
                                            expected_version: Some(ver),
                                            status: Some(ThinkingThreadStatus::Archived),
                                            ..Default::default()
                                        },
                                    },
                                );
                            }))
                            .child(widgets::button("执行合并", widgets::Tone::Secondary, move |root| {
                                let target = root.ui.thread_merge_target.text.trim().to_owned();
                                if target.is_empty() {
                                    root.app.toast(ToastKind::Warning, "请先填写目标思考线 ID");
                                    return;
                                }
                                adapter::dispatch(
                                    root,
                                    Command::PatchThread {
                                        id: merge_id.clone(),
                                        req: PatchThinkingThreadRequest {
                                            merge_into_thread_id: Some(target),
                                            ..Default::default()
                                        },
                                    },
                                );
                            })),
                    ),
            );
        }
    }
    if let Some(entries) = root
        .app
        .memory
        .selected_thread
        .as_ref()
        .and_then(|id| root.app.memory.thread_entries.get(id))
    {
        for entry in entries.iter().rev().take(6) {
            list = list.child(
                text(format!("· {}", entry.viewpoint_delta))
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .wrap(),
            );
        }
    }
    list
}

fn mesh(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("mesh").w_full().gap(tokens::S1);
    list = list.child(widgets::caption(&format!(
        "记忆织网 · {} 条关联",
        root.app.memory.mesh.len()
    )));
    for edge in root.app.memory.mesh.iter().take(8) {
        list = list.child(
            text(format!(
                "{} → {} · {}",
                edge.from_id, edge.to_id, edge.rationale
            ))
            .font(tokens::caption())
            .color(t.text_secondary)
            .wrap(),
        );
    }
    list
}

fn dream(root: &Root) -> El {
    let t = tokens::tokens();
    let running = root.app.dream_running();
    let mut panel = col()
        .key("dream")
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            row()
                .w_full()
                .items_center()
                .gap(tokens::S2)
                .child(widgets::section_title("Dream · 记忆整合"))
                .child(motion::status_text(
                    text(if running { "运行中" } else { "空闲" })
                        .key(if running { "dream-running" } else { "dream-idle" })
                        .font(tokens::caption())
                        .color(if running { t.accent_text } else { t.text_tertiary }),
                ))
                .child(el().grow(1.0))
                .child(widgets::button(
                    if root.ui.dream_edit_open { "收起配置" } else { "编辑配置" },
                    widgets::Tone::Ghost,
                    |root| {
                        root.ui.dream_edit_open = !root.ui.dream_edit_open;
                        if root.ui.dream_edit_open
                            && let Some(cfg) = &root.app.memory.dream_config
                        {
                            root.ui.dream_idle_enabled = cfg.config.idle_auto_enabled;
                            root.ui.dream_idle_minutes =
                                TextEdit::new(cfg.config.idle_minutes.to_string());
                            root.ui.dream_min_turns =
                                TextEdit::new(cfg.config.min_pending_turns.to_string());
                            root.ui.dream_nightly_enabled = cfg.config.nightly_window_enabled;
                            root.ui.dream_nightly_start =
                                TextEdit::new(cfg.config.nightly_start_hour.to_string());
                            root.ui.dream_nightly_end =
                                TextEdit::new(cfg.config.nightly_end_hour.to_string());
                            root.ui.dream_daily_budget =
                                TextEdit::new(cfg.config.daily_token_budget.to_string());
                        }
                    },
                )),
        );

    if let Some(config) = &root.app.memory.dream_config {
        panel = panel
            .child(widgets::kv(
                "空闲触发",
                &format!(
                    "{} · {} 分钟 · ≥{} 轮",
                    if config.config.idle_auto_enabled {
                        "开"
                    } else {
                        "关"
                    },
                    config.config.idle_minutes,
                    config.config.min_pending_turns
                ),
            ))
            .child(widgets::kv(
                "夜间窗口",
                &format!(
                    "{} · {:02}:00–{:02}:00",
                    if config.config.nightly_window_enabled {
                        "开"
                    } else {
                        "关"
                    },
                    config.config.nightly_start_hour,
                    config.config.nightly_end_hour
                ),
            ))
            .child(
                row()
                    .w_full()
                    .gap(tokens::S2)
                    .items_center()
                    .child(widgets::caption("24 小时预算"))
                    .child(kit::rolling_number(
                        kit::neutral_kit(),
                        "dream-used-24h",
                        config.tokens_used_24h as f64,
                        tokens::tabular(tokens::mono()),
                        t.text,
                    ))
                    .child(widgets::caption(&format!("/ {}", config.config.daily_token_budget))),
            )
            .child(widgets::kv("待整合轮次", &config.pending_turns.to_string()));
    }

    if root.ui.dream_edit_open {
        panel = panel.child(
            col()
                .key("dream-config-form")
                .w_full()
                .gap(tokens::S1)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.bg)
                .child(
                    row()
                        .gap(tokens::S2)
                        .child(widgets::chip("空闲自动触发", root.ui.dream_idle_enabled, |root| {
                            root.ui.dream_idle_enabled = !root.ui.dream_idle_enabled;
                        }))
                        .child(widgets::chip("夜间窗口", root.ui.dream_nightly_enabled, |root| {
                            root.ui.dream_nightly_enabled = !root.ui.dream_nightly_enabled;
                        })),
                )
                .child(
                    row()
                        .gap(tokens::S1)
                        .child(form_field("空闲分钟", &root.ui.dream_idle_minutes, |u| &mut u.dream_idle_minutes))
                        .child(form_field("最少轮次", &root.ui.dream_min_turns, |u| &mut u.dream_min_turns)),
                )
                .child(
                    row()
                        .gap(tokens::S1)
                        .child(form_field("开始小时(0-23)", &root.ui.dream_nightly_start, |u| &mut u.dream_nightly_start))
                        .child(form_field("结束小时(0-23)", &root.ui.dream_nightly_end, |u| &mut u.dream_nightly_end)),
                )
                .child(form_field("每日 Token 预算", &root.ui.dream_daily_budget, |u| &mut u.dream_daily_budget))
                .child(widgets::button("保存 Dream 配置", widgets::Tone::Primary, |root| {
                    let existing = root.app.memory.dream_config.as_ref().map(|c| &c.config);
                    let Ok(idle_minutes) = root.ui.dream_idle_minutes.text.trim().parse::<u32>()
                        .and_then(|v| if v > 0 { Ok(v) } else { Err("".parse::<u32>().unwrap_err()) })
                    else {
                        root.app.toast(ToastKind::Warning, "空闲分钟须为正整数");
                        return;
                    };
                    let Ok(min_pending_turns) = root.ui.dream_min_turns.text.trim().parse::<u32>()
                        .and_then(|v| if v > 0 { Ok(v) } else { Err("".parse::<u32>().unwrap_err()) })
                    else {
                        root.app.toast(ToastKind::Warning, "最少轮次须为正整数");
                        return;
                    };
                    let Ok(nightly_start_hour) = root.ui.dream_nightly_start.text.trim().parse::<u8>()
                        .and_then(|v| if v <= 23 { Ok(v) } else { Err("".parse::<u8>().unwrap_err()) })
                    else {
                        root.app.toast(ToastKind::Warning, "夜间开始小时须为 0–23");
                        return;
                    };
                    let Ok(nightly_end_hour) = root.ui.dream_nightly_end.text.trim().parse::<u8>()
                        .and_then(|v| if v <= 23 { Ok(v) } else { Err("".parse::<u8>().unwrap_err()) })
                    else {
                        root.app.toast(ToastKind::Warning, "夜间结束小时须为 0–23");
                        return;
                    };
                    let Ok(daily_token_budget) = root.ui.dream_daily_budget.text.trim().parse::<u64>()
                        .and_then(|v| if v > 0 { Ok(v) } else { Err("".parse::<u64>().unwrap_err()) })
                    else {
                        root.app.toast(ToastKind::Warning, "每日 Token 预算须为正整数");
                        return;
                    };
                    let config = DreamConfig {
                        enabled: existing.is_none_or(|c| c.enabled),
                        idle_auto_enabled: root.ui.dream_idle_enabled,
                        idle_minutes,
                        min_pending_turns,
                        nightly_window_enabled: root.ui.dream_nightly_enabled,
                        nightly_start_hour,
                        nightly_end_hour,
                        daily_token_budget,
                        image_captioning_enabled: existing.is_some_and(|c| c.image_captioning_enabled),
                        updated_at_ms: crate::app::state::now_ms(),
                    };
                    // Keep form open until daemon confirms save.
                    adapter::dispatch(root, Command::PutDreamConfig { config });
                })),
        );
    }

    panel = panel.child(
        row()
            .gap(tokens::S2)
            .child(
                widgets::button(
                    if running { "整合进行中…" } else { "立即整合" },
                    widgets::Tone::Primary,
                    |root: &mut Root| {
                        let idem = root.app.next_idempotency_key();
                        adapter::dispatch(root, Command::TriggerDream { idem });
                    },
                )
                .disabled(running),
            )
            .child(
                widgets::button("取消", widgets::Tone::Ghost, |root: &mut Root| {
                    adapter::dispatch(root, Command::CancelDream);
                })
                .disabled(!running),
            ),
    );

    for run in root.app.memory.dream_runs.iter().take(5) {
        let trigger = match run.trigger_kind {
            crate::api::dto::DreamTriggerKind::Manual => "手动",
            crate::api::dto::DreamTriggerKind::Idle => "空闲触发",
            crate::api::dto::DreamTriggerKind::Nightly => "夜间窗口",
        };
        let status = match run.status {
            crate::api::dto::DreamRunStatus::Running => "运行中",
            crate::api::dto::DreamRunStatus::Completed => "已完成",
            crate::api::dto::DreamRunStatus::Cancelled => "已取消",
            crate::api::dto::DreamRunStatus::Failed => "失败",
            crate::api::dto::DreamRunStatus::BudgetCapped => "达预算上限",
        };
        panel = panel.child(
            text(format!(
                "· {trigger} · {status} · 记忆 +{} / ~{} · {} tok",
                run.memories_created,
                run.memories_updated,
                run.tokens_used
            ))
            .font(tokens::caption())
            .color(t.text_secondary)
            .wrap(),
        );
    }
    panel
}
