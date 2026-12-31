//! One quiet disclosure per contiguous run. A reply or user instruction
//! ends the run. Expanded rows retain order, source and actual durations.
use super::{Root, history};
use crate::api::dto::{WorkHistoryEvent as Entry, WorkHistoryKind as Kind};
use crate::ui::{message, motion, right_panel::detail, tokens, widgets, workdesk};
use rune::{El, ScrollSpec, col, el, row, text};

fn milestone(root: &Root, seq: u64, message: &str) -> El {
    let t = tokens::tokens();
    let generation = root.app.works.selection_generation();
    let message = message.trim();
    let (label, color, body) = match message.strip_prefix('[').and_then(|m| m.split_once(']')) {
        Some(("verified", body)) => ("已核实", t.success, body.trim()),
        Some(("blocked", body)) => ("受阻", t.error, body.trim()),
        Some(("pivoted", body)) => ("调整方向", t.accent_text, body.trim()),
        Some(("started", body)) => ("开始", t.text_secondary, body.trim()),
        Some(("progress", body)) => ("进展", t.accent_text, body.trim()),
        _ => ("进展", t.accent_text, message),
    };
    let end = body
        .find(" (evidence:")
        .into_iter()
        .chain(body.find("[blocker_source="))
        .chain(body.char_indices().nth(128).map(|(i, _)| i))
        .filter(|end| *end > 0)
        .min()
        .unwrap_or(body.len());
    let mut line = col()
        .key(format!("work-milestone-{generation}-{seq}"))
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .items_start();
    let mut finding = row().w_full().min_w(0.0).items_start().gap(tokens::S2);
    if label != "进展" {
        finding = finding.child(text(label).pt(2.0).font(tokens::caption()).color(color));
    }
    line = line.child(
        finding.child(
            text(body[..end].trim_end())
                .font(tokens::section())
                .color(t.text)
                .selectable(true)
                .min_w(0.0)
                .grow(1.0)
                .wrap_anywhere(),
        ),
    );
    if end < body.len() {
        let open = history::expanded(root, seq);
        line = line.child(
            message::activity_toggle("layers", "详情", open)
                .key(format!("work-milestone-toggle-{generation}-{seq}"))
                .label(if open {
                    "收起进展详情"
                } else {
                    "展开进展详情"
                })
                .on_press(move |root: &mut Root| history::toggle(root, generation, seq)),
        );
        if open {
            line = line.child(
                text(body[end..].trim())
                    .font(tokens::body())
                    .color(t.text_secondary)
                    .selectable(true)
                    .w_full()
                    .wrap_anywhere(),
            );
        }
    }
    line
}

pub(super) fn team_action(name: &str) -> bool {
    matches!(name, "swarm_post" | "swarm_read" | "swarm_wait")
}

fn hidden(kind: &Kind) -> bool {
    matches!(kind, Kind::ToolCall { name, success: true, .. } if team_action(name))
}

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
            let action = message::activity_name(name);
            if *success {
                action.to_owned()
            } else {
                format!("{action}失败")
            }
        }
        Kind::Phase { phase } => match workdesk::phase_label(phase) {
            "" => "阶段更新",
            label => label,
        }
        .to_owned(),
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

fn summary(group: &[Entry], swarm: bool) -> String {
    let mut first = [None::<(&str, usize)>; 2];
    let mut others = 0usize;
    let mut workers = 0usize;
    let mut reports = 0usize;
    let mut started = 0usize;
    let mut last_member = None;
    let mut reviewed = false;
    let mut verified = false;
    let mut steering = 0u64;
    let mut last = None;
    for entry in group.iter().filter(|entry| !hidden(&entry.kind)) {
        match &entry.kind {
            Kind::Worker { archetype, status, .. } if swarm => {
                if status == "running"
                    && matches!(archetype.as_str(), "investigator" | "implementer" | "math_prover")
                {
                    started += 1;
                }
                last_member = Some((archetype.as_str(), status.as_str()));
            }
            Kind::ToolCall { name, success: true, .. } if swarm && name == "submit_worker_report" => {
                reports += 1;
            }
            Kind::ToolCall { name, success: true, .. } if swarm && name == "submit_verification_verdict" => {
                reviewed = true;
            }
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
    }
    if reports > 0 {
        parts.push(format!("收到 {reports} 份汇报"));
    } else if workers > 0 {
        parts.push(format!("完成 {workers} 项分工"));
    } else if verified {
        parts.push("核验通过".into());
    } else if reviewed {
        parts.push("已提交核验意见".into());
    } else if steering > 0 {
        parts.push(format!("{steering} 条补充指令已送达"));
    }
    if parts.is_empty() {
        match last {
            Some(kind @ Kind::Plan { .. }) | Some(kind @ Kind::Boost { .. }) => label(kind),
            _ => match last_member {
                Some((_, "running")) if started > 0 => format!("{started} 名成员开始工作"),
                Some(("synthesizer", "completed" | "done")) => "已汇总结果".to_owned(),
                Some((role, status)) => format!(
                    "{} · {}",
                    crate::ui::right_panel::role_label(role),
                    detail::worker_status_label(status)
                ),
                None => "执行过程".to_owned(),
            },
        }
    } else {
        parts.join("、")
    }
}

fn phase(entry: &Entry) -> Option<&str> {
    if entry.worker_id.is_some() {
        return None;
    }
    match &entry.kind {
        Kind::Phase { phase } => {
            let title = workdesk::phase_label(phase);
            (!title.is_empty()
                && title != phase
                && !matches!(
                    title,
                    "已完成" | "失败" | "已取消" | "已暂停" | "已中断" | "等待审批"
                ))
            .then_some(title)
        }
        Kind::Plan { steps, .. } => steps
            .iter()
            .find(|step| step.status == openo1_protocol::StepStatus::InProgress)
            .map(|step| step.step.trim())
            .filter(|s| !s.is_empty()),
        _ => None,
    }
}

pub(super) fn append(
    mut column: El,
    root: &Root,
    events: &[Entry],
    conclusion: Option<(u64, &str)>,
) -> El {
    let mut start = 0;
    let mut title = None;
    for (i, entry) in events.iter().enumerate() {
        if let Some(next) = phase(entry)
            && Some(next) != title
        {
            column = group_view(column, root, &events[start..i], title, None);
            start = i;
            title = Some(next);
        }
    }
    group_view(column, root, &events[start..], title, conclusion)
}

fn group_view(
    column: El,
    root: &Root,
    group: &[Entry],
    title: Option<&str>,
    conclusion: Option<(u64, &str)>,
) -> El {
    let activity = disclosure(root, group, title);
    if activity.is_none() && conclusion.is_none() {
        return column;
    }
    let t = tokens::tokens();
    let mut block = col()
        .w_full()
        .min_w(0.0)
        .pl(tokens::S4)
        .gap(tokens::S1)
        .child(
            el().w(1.0)
                .pin(Some(2.0), Some(4.0), None, Some(4.0))
                .fill(t.separator)
                .inert(),
        );
    if let Some(activity) = activity {
        block = block.child(activity);
    }
    if let Some((seq, body)) = conclusion {
        block = block.child(milestone(root, seq, body));
    }
    if title.is_some() || conclusion.is_some() {
        column.child(col().w_full().min_w(0.0).pt(tokens::S2).child(block))
    } else {
        column.child(block)
    }
}

fn disclosure(root: &Root, group: &[Entry], title: Option<&str>) -> Option<El> {
    let visible = || group.iter().filter(|e| !hidden(&e.kind));
    let first = visible().next()?;
    let mut count = 0;
    let mut failures = 0;
    let mut issue = None;
    let mut approval = false;
    let mut has_content = false;
    for entry in visible() {
        count += 1;
        let kind = &entry.kind;
        if failure(kind) {
            failures += 1;
            if issue.is_none() || matches!(kind, Kind::Verification { .. }) {
                issue = Some(kind);
            }
        }
        approval |= matches!(kind, Kind::State { status } | Kind::Worker { status, .. }
            | Kind::Phase { phase: status } if status == "waiting_approval");
        has_content |= !matches!(kind, Kind::State { .. } | Kind::Phase { .. });
    }
    if !has_content && issue.is_none() && !approval {
        return None;
    }
    let key = first.seq;
    let generation = root.app.works.selection_generation();
    let expanded = history::expanded(root, key);
    let t = tokens::tokens();
    let mut block = col()
        .key(format!("work-activity-{generation}-{key}"))
        .w_full()
        .min_w(0.0)
        .gap(tokens::S1)
        .items_start();
    let swarm = root.app.selected_work().is_some_and(|work| {
        work.execution_tier == openo1_protocol::OrchestrationProfileKind::Swarm
    });
    let caption = summary(group, swarm);
    let toggle = message::activity_toggle("layers", &caption, expanded)
        .key(format!("work-disclosure-{generation}-{key}"))
        .label(format!("{caption} · {count} 条记录"))
        .on_press(move |root: &mut Root| history::toggle(root, generation, key));
    if let Some(title) = title {
        let heading = text(title)
            .font(tokens::body())
            .color(t.text_secondary)
            .truncate()
            .help_when_truncated(title);
        if title.chars().take(9).count() > 8 {
            block = block.child(heading.w_full()).child(toggle);
        } else {
            block = block.child(
                row()
                    .w_full()
                    .min_w(0.0)
                    .items_center()
                    .gap(tokens::S3)
                    .child(heading)
                    .child(toggle),
            );
        }
    } else {
        block = block.child(toggle);
    }
    if let Some(kind) = issue {
        let rest = failures - 1;
        let mut warning = label(kind);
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
    if approval {
        block = block.child(widgets::caption("曾请求审批").role("status").color(t.warn));
    }
    if expanded {
        let mut rows = col()
            .key(format!("work-steps-{generation}-{key}"))
            .w_full()
            .min_w(0.0)
            .pl(tokens::S2)
            .max_h(292.0)
            .min_h(0.0)
            .scroll(ScrollSpec {
                stick_bottom: false,
            })
            .gap(tokens::S1);
        let mut seen_notes = std::collections::HashSet::new();
        for entry in visible() {
            if let Kind::AgentMessage { message, .. } = &entry.kind {
                let trimmed = message.trim();
                if !trimmed.is_empty() && seen_notes.insert(trimmed) {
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
            if let Some(worker) = &entry.worker_id
                && !matches!(entry.kind, Kind::Worker { .. })
                && let Some(info) = root.app.works.workers.get(worker)
            {
                let role = crate::ui::right_panel::role_label(&info.archetype);
                line = line.child(widgets::caption(role).max_w(132.0).truncate());
            }
            if let Kind::ToolCall { duration_ms, .. } = &entry.kind {
                line = line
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
    Some(block)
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

pub(super) fn thinking(root: &Root, work: &super::WorkRecord) -> Option<El> {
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
    let mut head = message::activity_toggle("memory", "思考", expanded)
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
                    stick_bottom: live.streaming && workdesk::online(root),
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
