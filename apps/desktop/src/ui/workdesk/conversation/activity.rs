//! One quiet disclosure per contiguous run. A reply or user instruction
//! ends the run. Expanded rows retain order, source and actual durations.
use super::{Root, history};
use crate::api::dto::{WorkHistoryEvent as Entry, WorkHistoryKind as Kind};
use crate::ui::{message, motion, right_panel::detail, tokens, widgets, workdesk};
use rune::{El, ScrollSpec, col, el, row, text};

fn failure(kind: &Kind) -> bool {
    match kind {
        Kind::ToolCall { success, .. } => !success,
        Kind::Verification { passed } => !passed,
        Kind::Worker { status, .. } | Kind::State { status } => {
            matches!(status.as_str(), "failed" | "error" | "interrupted")
        }
        Kind::Steering { status, .. } => status == "undelivered",
        _ => false,
    }
}

fn label(kind: &Kind) -> String {
    match kind {
        Kind::AgentMessage { message, .. } => message.trim().to_owned(),
        Kind::Reasoning { .. } => unreachable!("reasoning breaks activity groups"),
        Kind::ToolCall { name, success, .. } => {
            let title = message::activity_name(name);
            let action = if title == "调用工具" {
                name.as_str()
            } else {
                title
            };
            if *success {
                action.to_owned()
            } else {
                format!("{action}失败")
            }
        }
        Kind::Phase { phase } => workdesk::phase_label(phase).to_owned(),
        Kind::State { status } => detail::worker_status_label(status).to_owned(),
        Kind::Worker {
            archetype,
            status,
            phase,
        } => {
            let role = crate::ui::right_panel::role_label(archetype);
            let state = detail::worker_status_label(status);
            let phase = workdesk::phase_label(phase);
            if phase.is_empty() || phase == state {
                format!("{role} · {state}")
            } else {
                format!("{role} · {phase} · {state}")
            }
        }
        Kind::Steering { status, count } => {
            let action = if status == "delivered" {
                "已送达"
            } else {
                "未送达"
            };
            format!("{count} 条补充指令{action}")
        }
        Kind::Boost { route, round } => {
            let role = crate::ui::right_panel::role_label(route);
            if *round == 0 {
                role.to_owned()
            } else {
                format!("{role} · 第 {round} 轮")
            }
        }
        Kind::Verification { passed } => if *passed {
            "核验通过"
        } else {
            "核验未通过"
        }
        .to_owned(),
        Kind::Plan { completed, total, .. } => format!("执行计划 · {completed} / {total}"),
    }
}

// Count only results. A phase update or worker state transition isn't a
// tool call, and a repeated tool may touch the same file more than once.
fn summary(group: &[Entry]) -> String {
    let mut first = [None::<(&str, usize)>; 2];
    let mut others = 0usize;
    let mut workers = 0usize;
    let mut verified = false;
    let mut steering = 0u64;
    let mut last = None;
    for entry in group {
        match &entry.kind {
            Kind::ToolCall { name, .. } => {
                let action = message::activity_name(name);
                if let Some(slot) = first
                    .iter_mut()
                    .find(|s| s.is_none_or(|(k, _)| k == action))
                {
                    slot.get_or_insert((action, 0)).1 += 1;
                } else {
                    others += 1;
                }
            }
            Kind::Worker { status, .. } if matches!(status.as_str(), "done" | "completed") => {
                workers += 1
            }
            Kind::Steering { count, status } if status == "delivered" => {
                steering = steering.saturating_add(*count)
            }
            Kind::Verification { passed } => verified = *passed,
            Kind::Phase { .. } | Kind::Boost { .. } | Kind::Plan { .. } => last = Some(&entry.kind),
            _ => {}
        }
    }
    let mut parts = Vec::with_capacity(3);
    for (action, count) in first.into_iter().flatten() {
        parts.push(match action {
            "执行命令" => format!("执行了 {count} 条命令"),
            _ if count == 1 => action.to_owned(),
            _ => format!("{action} {count} 次"),
        });
    }
    if others > 0 {
        parts.push(format!("另有 {others} 次调用"));
    } else if workers > 0 {
        parts.push(format!("完成 {workers} 项分工"));
    } else if verified {
        parts.push("核验通过".into());
    } else if steering > 0 {
        parts.push(format!("{steering} 条补充指令已送达"));
    }
    if parts.is_empty() {
        match last {
            Some(kind @ Kind::Plan { .. }) | Some(kind @ Kind::Boost { .. }) => label(kind),
            _ => "执行过程".to_owned(),
        }
    } else {
        parts.join("、")
    }
}

pub(super) fn append(mut column: El, root: &Root, group: &[Entry]) -> El {
    let Some(first) = group.first() else {
        return column;
    };
    let mut failures = group.iter().filter(|e| failure(&e.kind));
    let issue = failures.next();
    // Pure terminal/status bookkeeping is already shown in the footer.
    if issue.is_none()
        && group
            .iter()
            .all(|e| matches!(&e.kind, Kind::State { .. } | Kind::Phase { .. }))
    {
        return column;
    }
    let key = first.seq;
    let generation = root.app.works.selection_generation();
    let expanded = history::expanded(root, key);
    let t = tokens::tokens();
    let mut block = col()
        .key(format!("work-activity-{generation}-{key}"))
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .items_start();
    let caption = summary(group);
    block = block.child(
        message::activity_toggle("layers", &caption, expanded)
            .key(format!("work-disclosure-{generation}-{key}"))
            .label(format!("{} · {} 条记录", caption, group.len()))
            .on_press(move |root: &mut Root| history::toggle(root, generation, key)),
    );
    if let Some(entry) = issue {
        let rest = failures.count();
        let mut warning = label(&entry.kind);
        if rest != 0 {
            warning.push_str(&format!("，另有 {rest} 项异常"));
        }
        block = block.child(
            widgets::caption(&warning)
                .role("status")
                .color(t.error)
                .wrap_anywhere(),
        );
    }
    if expanded {
        let mut rows = col()
            .key(format!("work-steps-{generation}-{key}"))
            .w_full()
            .min_w(0.0)
            .pl(18.0)
            .max_h(292.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .gap(5.0);
        let mut seen_notes: Vec<&str> = Vec::new();
        for entry in group {
            if let Kind::AgentMessage { message, .. } = &entry.kind {
                let trimmed = message.trim();
                if !trimmed.is_empty() && !seen_notes.contains(&trimmed) {
                    seen_notes.push(trimmed);
                    rows = rows.child(
                        text(trimmed.to_owned())
                            .key(format!("work-note-{generation}-{}", entry.seq))
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .pl(12.0)
                            .wrap_anywhere(),
                    );
                }
                continue;
            }
            let failed = failure(&entry.kind);
            let color = if failed { t.error } else { t.text_secondary };
            let mut line = row()
                .key(format!("work-step-{generation}-{}", entry.seq))
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(7.0)
                .child(el().size(5.0, 5.0).radius(3.0).fill(if failed {
                    t.error
                } else {
                    t.text_tertiary
                }))
                .child(
                    text(label(&entry.kind))
                        .font(tokens::caption())
                        .color(color)
                        .min_w(0.0)
                        .shrink()
                        .wrap_anywhere(),
                );
            if let Some(worker) = &entry.worker_id {
                let name = root
                    .app
                    .works
                    .workers
                    .get(worker)
                    .map(|w| crate::ui::right_panel::role_label(&w.archetype))
                    .unwrap_or(worker);
                line = line.child(
                    widgets::caption(name)
                        .max_w(132.0)
                        .truncate_middle()
                        .help(worker.clone()),
                );
            }
            if let Kind::ToolCall {
                name, duration_ms, ..
            } = &entry.kind
            {
                line = line
                    .help(name.clone())
                    .child(el().grow(1.0))
                    .child(widgets::caption(&elapsed(*duration_ms)));
            }
            rows = rows.child(line);
            if let Kind::Plan {
                steps,
                explanation,
                ..
            } = &entry.kind
            {
                if let Some(note) = explanation.as_deref().filter(|s| !s.trim().is_empty()) {
                    rows = rows.child(
                        widgets::caption(note)
                            .pl(12.0)
                            .color(t.text_secondary)
                            .wrap_anywhere(),
                    );
                }
                for step in steps {
                    let prefix = match step.status {
                        openo1_protocol::StepStatus::Completed => "✓",
                        openo1_protocol::StepStatus::InProgress => "▸",
                        openo1_protocol::StepStatus::Pending => "○",
                        openo1_protocol::StepStatus::Blocked => "!",
                    };
                    rows = rows.child(
                        widgets::caption(&format!("{prefix} {}", step.step))
                            .pl(12.0)
                            .color(t.text_secondary)
                            .wrap_anywhere(),
                    );
                }
            }
        }
        block = block.child(motion::accordion_body(rows));
    }
    column = column.child(block);
    column
}

pub(super) fn elapsed(ms: u64) -> String {
    message::elapsed_label(ms)
}

pub(super) fn persisted_reasoning(root: &Root, seq: u64, body: &str) -> El {
    let t = tokens::tokens();
    let generation = root.app.works.selection_generation();
    let expanded = history::expanded(root, seq);
    let chars = body.chars().count();
    let head = message::activity_toggle("memory", "思考", expanded)
        .key(format!("task-hist-thinking-toggle-{generation}-{seq}"))
        .label(format!("{} · {chars} 字", if expanded { "收起思考" } else { "展开思考" }))
        .on_press(move |root: &mut Root| history::toggle(root, generation, seq));
    let mut block = col()
        .key(format!("task-hist-thinking-{generation}-{seq}"))
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(4.0)
        .child(head);
    if expanded {
        block = block.child(motion::text_accordion_body(
            col()
                .key(format!("task-hist-thought-body-{generation}-{seq}"))
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .pl(21.0)
                .py(4.0)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .child(
                    text(body.to_owned())
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .selectable(true)
                        .wrap_anywhere()
                        .w_full(),
                ),
        ));
    }
    block
}

pub(super) fn thinking(
    root: &Root,
    work: &super::WorkRecord,
    worked_ms: Option<u64>,
) -> Option<El> {
    let live = &root.app.works.transcript;
    let reasoning = &live.reasoning;
    if !live.belongs(work) || !reasoning.visible() {
        return None;
    }
    let has_persisted = history::events(root)
        .iter()
        .any(|e| matches!(e.kind, Kind::Reasoning { .. }));
    let display_text = if has_persisted {
        live.unpersisted_reasoning(history::observed_signal(root))
    } else {
        reasoning.text()
    };
    if display_text.trim().is_empty() {
        return None;
    }
    let display_chars = if has_persisted {
        display_text.chars().count()
    } else {
        reasoning.chars()
    };
    let t = tokens::tokens();
    let generation = root.app.works.selection_generation();
    let expanded = reasoning.expanded;
    let title = match worked_ms {
        Some(ms) => format!("已工作 {}", elapsed(ms)),
        None => "思考".to_owned(),
    };
    let mut head = message::activity_toggle("memory", &title, expanded)
        .key(format!("task-thinking-toggle-{generation}"))
        .label(format!(
            "{} · {} 字",
            if expanded {
                "收起思考"
            } else {
                "展开思考"
            },
            display_chars
        ))
        .on_press(move |root: &mut Root| {
            if root.app.works.selection_generation() == generation {
                root.app.works.transcript.reasoning.expanded = !expanded;
            }
        });
    if let Some(warning) = reasoning.warning() {
        head = head.child(widgets::caption(warning).color(t.warn).truncate());
    }
    let mut block = col()
        .key(format!("task-thinking-{generation}"))
        .w_full()
        .min_w(0.0)
        .items_start()
        .gap(4.0)
        .child(head);
    if expanded {
        block = block.child(motion::text_accordion_body(
            col()
                .key(format!("task-thought-body-{generation}"))
                .w_full()
                .max_h(260.0)
                .min_h(0.0)
                .pl(21.0)
                .py(4.0)
                .scroll(ScrollSpec {
                    stick_bottom: live.streaming,
                })
                .child(
                    text(display_text.to_owned())
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .selectable(true)
                        .wrap_anywhere()
                        .w_full(),
                ),
        ));
    }
    Some(block)
}
