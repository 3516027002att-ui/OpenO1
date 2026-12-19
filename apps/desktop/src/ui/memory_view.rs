//! Memory centre: five-layer memories, recall, mesh, thinking threads, Dream.

use rune::{El, col, el, row, text, text_input};

use crate::api::dto::{MemoryLayer, MemoryStatus, RecallRequest, UpdateMemoryPatch};
use crate::app::Command;
use crate::ui::Root;
use crate::ui::{adapter, motion, tokens, widgets};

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
                },
            )),
    );

    pane = pane.child(layer_filters(root));
    pane = pane.child(recall_box(root));

    let mut body = col()
        .key("memory-body")
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S3)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    body = body.child(memories(root));
    body = body.child(threads(root));
    body = body.child(mesh(root));
    body = body.child(dream(root));

    pane.child(body)
}

fn layer_filters(root: &Root) -> El {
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
    for (layer, label) in [
        (MemoryLayer::LA1, "L-A1"),
        (MemoryLayer::LA2, "L-A2"),
        (MemoryLayer::LP1, "L-P1"),
        (MemoryLayer::LP2, "L-P2"),
        (MemoryLayer::LP3, "L-P3"),
    ] {
        let selected = root.app.memory.layer == Some(layer);
        bar = bar.child(widgets::chip(label, selected, move |root: &mut Root| {
            adapter::dispatch(
                root,
                Command::LoadMemories {
                    layer: Some(layer),
                    status: root.app.memory.status,
                },
            );
        }));
    }
    bar
}

fn recall_box(root: &Root) -> El {
    let t = tokens::tokens();
    col()
        .key("recall")
        .w_full()
        .gap(tokens::S1)
        .child(
            row()
                .gap(tokens::S2)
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
                .child(widgets::button(
                    "召回",
                    widgets::Tone::Secondary,
                    |root: &mut Root| {
                        run_recall(root);
                    },
                )),
        )
        .child(
            col()
                .gap(2.0)
                .children(root.app.memory.recall_hits.iter().take(8).map(|hit| {
                    let snippet: String = hit.content.chars().take(60).collect();
                    text(format!("· {} — {snippet}", hit.title))
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap()
                })),
        )
}

fn run_recall(root: &mut Root) {
    if root.ui.memory_query.is_composing() {
        return;
    }
    let query = root.ui.memory_query.text.trim().to_string();
    if query.is_empty() {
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

fn memories(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("memories").w_full().gap(tokens::S1);
    list = list.child(widgets::caption(&format!(
        "记忆 {} 条",
        root.app.memory.entries.len()
    )));

    for entry in &root.app.memory.entries {
        let id = entry.id.clone();
        let version = entry.version;
        let locked = entry.user_locked;
        let lock_id = entry.id.clone();
        let delete_id = entry.id.clone();
        let status = match entry.status {
            MemoryStatus::Active => "",
            MemoryStatus::Superseded => "（已被取代）",
            MemoryStatus::Deleted => "（已删除）",
        };
        list = list.child(
            col()
                .key(format!("memory-{id}"))
                .w_full()
                .gap(2.0)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .border(1.0, t.separator)
                .child(
                    row()
                        .w_full()
                        .gap(tokens::S2)
                        .items_center()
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
                        )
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
                                .child(
                                    text(if locked { "🔒" } else { "🔓" }).font(tokens::caption()),
                                )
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
                        ),
                )
                .child(
                    text(entry.summary_text.clone())
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap(),
                ),
        );
    }
    list
}

fn threads(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col().key("threads").w_full().gap(tokens::S1);
    list = list.child(widgets::caption("思考线 · Thinking Threads"));
    for thread in &root.app.memory.threads {
        let id = thread.id.clone();
        let select_id = thread.id.clone();
        let selected = root.app.memory.selected_thread.as_deref() == Some(id.as_str());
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
                .on_press(move |root: &mut Root| {
                    adapter::dispatch(
                        root,
                        Command::LoadThreadEntries {
                            thread_id: select_id.clone(),
                        },
                    );
                }),
        );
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
    let mut panel = col()
        .key("dream")
        .w_full()
        .gap(tokens::S2)
        .padding(tokens::S3)
        .radius(tokens::RADIUS_MD)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(widgets::section_title("Dream · 记忆整合"));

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
            .child(widgets::kv(
                "24 小时预算",
                &format!(
                    "{} / {}",
                    config.tokens_used_24h, config.config.daily_token_budget
                ),
            ))
            .child(widgets::kv("待整合轮次", &config.pending_turns.to_string()));
    }

    panel = panel.child(
        row()
            .gap(tokens::S2)
            .child(widgets::button(
                "立即整合",
                widgets::Tone::Primary,
                |root: &mut Root| {
                    let idem = root.app.next_idempotency_key();
                    adapter::dispatch(root, Command::TriggerDream { idem });
                },
            ))
            .child(widgets::button(
                "取消",
                widgets::Tone::Ghost,
                |root: &mut Root| {
                    adapter::dispatch(root, Command::CancelDream);
                },
            )),
    );

    for run in root.app.memory.dream_runs.iter().take(5) {
        panel = panel.child(
            text(format!(
                "· {:?} · {:?} · 记忆 +{} / ~{} · {} tok",
                run.trigger_kind,
                run.status,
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
