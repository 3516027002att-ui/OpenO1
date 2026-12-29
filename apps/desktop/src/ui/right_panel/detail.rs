//! Selected Work only. List navigation leaves the running job untouched.

use super::{receipts, review};
use crate::api::dto::{OrchestrationProfileKind as Tier, StepStatus, WorkRecord, WorkStatus, WorkerControlAction};
use crate::app::work::writes::Change;
use crate::app::{Command, RightTab};
use crate::ui::{Root, adapter, icons, kit, motion, tokens, widgets, workdesk};
use rune::{El, ScrollSpec, col, el, row, text, text_input};
use workdesk::phase_label;

pub(in crate::ui) fn worker_status_label(status: &str) -> &str {
    match status {
        "queued" => "排队中",
        "running" => "运行中",
        "paused" => "已暂停",
        "waiting_approval" => "等待审批",
        "completed" | "done" => "已完成",
        "failed" | "error" => "失败",
        "cancelled" | "canceled" => "已取消",
        "interrupted" => "已中断",
        other => other,
    }
}

fn usage_row(work: &str, label: &str, amount: u64) -> El {
    row()
        .w_full()
        .flex_wrap()
        .items_center()
        .gap(tokens::S2)
        .child(widgets::caption(label))
        .child(kit::rolling_number(
            kit::neutral_kit(),
            &format!("work-{work}-{label}"),
            amount as f64,
            tokens::tabular(tokens::mono()),
            tokens::tokens().text_secondary,
        ))
}

/// Light, default-collapsed disclosure inside a Work conversation carrying
/// metadata and worker controls that previously lived on the standalone
/// `< 任务详情` inspector page. Never duplicates summary, prompt or error.
pub(in crate::ui) fn meta_disclosure(root: &Root, work: &WorkRecord, height: f32) -> Option<El> {
    let t = tokens::tokens();
    let app = &root.app;
    let view = &app.works;
    let selection = view.selection_generation();
    let progress = app.works.progress.get(work);
    let boost = progress
        .filter(|_| work.execution_tier == Tier::Boost)
        .and_then(|p| p.boost.as_ref());
    let has_dir = work.workdir.as_deref().is_some_and(|dir| !dir.is_empty());
    let terminal_tools = match work.status {
        WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval => None,
        _ => work
            .result
            .as_ref()
            .and_then(|result| result.get("tool_calls_count"))
            .and_then(serde_json::Value::as_u64),
    };
    let observed = view
        .live_usage
        .filter(|u| work.status == WorkStatus::Running && u.display_total() > 0);
    let has_meta = has_dir
        || work.model_override.is_some()
        || work.reasoning_effort.is_some()
        || progress.is_some()
        || !view.workers.is_empty()
        || !view.plan.is_empty()
        || terminal_tools.is_some()
        || !view.tool_receipts.is_empty()
        || !view.command_events.events.is_empty()
        || app.health.as_ref().is_some_and(|h| h.work_command_history)
        || !view.evidence.is_empty()
        || work.usage.display_total() > 0
        || observed.is_some();
    if !has_meta {
        return None;
    }

    let open = root.ui.workspace.meta_for == Some(selection);
    let mut hint_parts: Vec<String> = Vec::new();
    if let Some(b) = boost {
        let role = super::progress::role_label(&b.route);
        if b.round > 0 {
            hint_parts.push(format!("{role} · 第 {} 轮", b.round));
        } else {
            hint_parts.push(role.to_owned());
        }
        let gap_count = b
            .gaps
            .iter()
            .filter(|g| !super::progress::is_duplicate_stop_gap(b.repair_reason.as_deref(), g))
            .count();
        if gap_count > 0 {
            hint_parts.push(format!("待解决 {gap_count} 项"));
        }
    } else if !view.workers.is_empty() {
        hint_parts.push(format!("{} 个执行者", view.workers.len()));
    } else if !view.plan.is_empty() {
        let completed = view
            .plan
            .iter()
            .filter(|step| step.status == StepStatus::Completed)
            .count();
        hint_parts.push(format!("计划 {completed}/{}", view.plan.len()));
    }
    let hint = hint_parts.join(" · ");
    let mut header = row()
        .key(format!("work-meta-toggle-{selection}"))
        .role("button")
        .label(if open { "收起执行详情" } else { "展开执行详情" })
        .focusable(true)
        .expanded(open)
        .w_full()
        .h(26.0)
        .px(4.0)
        .gap(6.0)
        .items_center()
        .radius(6.0)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .child(icons::icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            t.text_tertiary,
        ))
        .child(
            text("执行详情")
                .font(tokens::caption())
                .color(t.text_secondary),
        );
    if !hint.is_empty() {
        header = header.child(
            widgets::caption(&hint)
                .min_w(0.0)
                .shrink()
                .truncate()
                .color(t.text_tertiary),
        );
    }
    header = header.on_press(move |root: &mut Root| {
        if root.app.works.selection_generation() == selection {
            root.ui.workspace.meta_for = (!open).then_some(selection);
        }
    });

    let mut strip = col()
        .key(format!("work-meta-{selection}"))
        .w_full()
        .min_w(0.0)
        .gap(4.0)
        .child(header);
    if !open {
        return Some(strip);
    }

    let mut body = col()
        .key(format!("work-meta-body-{selection}"))
        .w_full()
        .min_w(0.0)
        .max_h((height * 0.34).min(260.0).max(80.0))
        .min_h(0.0)
        .px(10.0)
        .py(8.0)
        .gap(10.0)
        .radius(10.0)
        .fill(t.bg.mix(t.text, 0.025))
        .border(1.0, t.separator)
        .scroll(ScrollSpec {
            stick_bottom: false,
        });
    if let Some(selected) = &work.model_override {
        let label = app
            .models
            .providers
            .iter()
            .find(|p| p.id == selected.provider_id)
            .map_or_else(
                || selected.model_id.clone(),
                |p| format!("{} · {}", p.name, selected.model_id),
            );
        body = body.child(
            widgets::caption(&label)
                .key("work-selected-model")
                .wrap_anywhere(),
        );
    }
    if let Some(level) = work.reasoning_effort {
        body = body.child(
            widgets::caption(crate::ui::picker::effort_label(Some(level)))
                .key("work-selected-effort"),
        );
    }
    if let Some(dir) = work.workdir.as_deref().filter(|dir| !dir.is_empty()) {
        body = body.child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(icons::icon("folder", 14.0, t.text_tertiary))
                .child(widgets::caption(dir).min_w(0.0).grow(1.0).wrap_anywhere()),
        );
    }
    body = super::progress::append(body, root, work);
    if !view.workers.is_empty() {
        body = body.child(widgets::divider()).child(workers(root, work));
    }
    if !view.plan.is_empty() {
        let completed = view
            .plan
            .iter()
            .filter(|step| step.status == StepStatus::Completed)
            .count();
        let mut plan = col().w_full().gap(8.0).child(widgets::divider()).child(
            text(format!("执行计划    {completed} / {}", view.plan.len()))
                .font(tokens::section())
                .color(t.text),
        );
        if let Some(explanation) = view
            .plan_explanation
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            let blocked = view
                .plan
                .iter()
                .any(|step| step.status == StepStatus::Blocked);
            plan = plan.child(
                widgets::caption(explanation)
                    .color(if blocked { t.warn } else { t.text_secondary })
                    .w_full()
                    .wrap_anywhere(),
            );
        }
        for step in &view.plan {
            let (icon, color) = match step.status {
                StepStatus::Completed => ("check", t.success),
                StepStatus::InProgress => ("chevron-right", t.accent_text),
                StepStatus::Pending => ("clock", t.text_tertiary),
                StepStatus::Blocked => ("info", t.warn),
            };
            plan = plan.child(
                row()
                    .w_full()
                    .gap(8.0)
                    .items_center()
                    .child(icons::icon(icon, 15.0, color))
                    .child(
                        text(if step.status == StepStatus::Blocked {
                            format!("受阻 · {}", step.step)
                        } else {
                            step.step.clone()
                        })
                        .font(tokens::body())
                        .color(t.text_secondary)
                        .min_w(0.0)
                        .grow(1.0)
                        .wrap_anywhere(),
                    ),
            );
        }
        body = body.child(plan);
    }
    if terminal_tools.is_some() || !view.tool_receipts.is_empty() {
        let mut tools_header = row()
            .w_full()
            .items_center()
            .gap(8.0)
            .child(text("工具调用").font(tokens::section()).color(t.text))
            .child(el().grow(1.0));
        if let Some(count) = terminal_tools {
            tools_header = tools_header.child(widgets::caption(&format!("共 {count} 次")));
        }
        let mut tools = col()
            .key("work-tools")
            .w_full()
            .gap(6.0)
            .child(widgets::divider())
            .child(tools_header);
        if !view.tool_receipts.is_empty() {
            tools = tools.child(widgets::caption("本次查看期间收到的最近结果"));
            for receipt in view.tool_receipts.iter().rev() {
                tools = tools.child(crate::ui::message::work_tool_card(selection, receipt));
            }
        }
        body = body.child(tools);
    }
    if work.usage.display_total() > 0 || observed.is_some() {
        let mut usage = col()
            .w_full()
            .gap(6.0)
            .child(widgets::divider())
            .child(text("用量").font(tokens::section()).color(t.text));
        if work.usage.display_total() > 0 {
            usage = usage
                .child(usage_row(&work.id, "总计 tokens", work.usage.display_total()))
                .child(usage_row(&work.id, "输出 tokens", work.usage.output_tokens));
        }
        if let Some(delta) = observed {
            usage = usage.child(usage_row(
                &work.id,
                "查看期间收到的 tokens",
                delta.display_total(),
            ));
        }
        body = body.child(usage);
    }
    if !view.evidence.is_empty() {
        let mut evidence = col()
            .w_full()
            .gap(6.0)
            .child(widgets::divider())
            .child(text("公开证据").font(tokens::section()).color(t.text));
        for item in view.evidence.iter().rev().take(12) {
            evidence = evidence.child(widgets::caption(item).wrap_anywhere());
        }
        body = body.child(evidence);
    }
    body = body.child(crate::ui::editor::work_commands_view(root));
    strip = strip.child(motion::text_accordion_body(body));
    Some(strip)
}

pub(in crate::ui) fn controls(mut pane: El, root: &Root, work: &WorkRecord) -> El {
    pane = review::work(receipts::summary(pane, root, work), root, work);
    let app = &root.app;
    let selection = app.works.selection_generation();
    if app.work_busy(&work.id) {
        return pane.child(motion::status_text(widgets::caption("正在处理任务操作…")));
    }
    let mut actions = row().w_full().gap(8.0).items_center().flex_wrap();
    let pending = workdesk::pending_approval(root, work);
    if work.status == WorkStatus::WaitingApproval || pending.is_some() {
        let target = pending.map(|a| format!("approval-{}", a.approval_id));
        actions = actions.child(widgets::button_tx(
            "查看审批",
            widgets::Tone::Secondary,
            move |root, tx| {
                if root.app.works.selection_generation() != selection {
                    return;
                }
                crate::ui::shell::show_panel(root, RightTab::Approvals);
                if let Some(ref key) = target {
                    tx.scroll_center_in("approvals-tab", key);
                }
            },
        ).key("work-see-approval"));
    }
    if app
        .works
        .diff
        .as_ref()
        .is_some_and(|diff| diff.work_id == work.id && !diff.files.is_empty())
    {
        actions = actions.child(widgets::button(
            "查看更改",
            widgets::Tone::Secondary,
            move |root| {
                if root.app.works.selection_generation() == selection {
                    crate::ui::shell::show_panel(root, RightTab::Diff);
                }
            },
        ));
    }
    if !workdesk::online(root) {
        return pane.child(actions);
    }
    if matches!(work.status, WorkStatus::Paused | WorkStatus::InterruptedResumable)
        && !app.works.detail_loading && !app.works.detail_failed
        && app.works.resume_tier_locked(work)
    {
        pane = pane.child(
            row().key("work-locked-resume").items_center().gap(6.0)
                .child(icons::icon("lock", 13.0, tokens::tokens().text_tertiary))
                .child(widgets::caption("Pro 已锁定，暂时无法恢复此任务。").wrap()),
        );
    }
    let req = app.works.resume_request();
    let resume = Change::Resume(req.clone());
    for (change, label) in [
        (Change::Cancel, "已核对取消"),
        (resume.clone(), "已核对恢复"),
    ] {
        if let Some(shown) = app.change_review(&work.id, &change) {
            let id = work.id.clone();
            pane = pane.child(widgets::retry_review(label, shown, move |root, review| {
                if root.app.works.selection_generation() == selection {
                    root.app.acknowledge_change(&id, &change, review);
                }
            }));
        }
    }
    if app.can_change_work(&work.id, &resume) && app.change_review(&work.id, &resume).is_none() {
        let generation = app.works.rollback_generation();
        let id = work.id.clone();
        actions = actions.child(widgets::button(
            if work.execution_tier == Tier::Pro { "恢复工作流" } else { "恢复任务" },
            widgets::Tone::Primary,
            move |root| {
                if selection == root.app.works.selection_generation()
                    && generation == root.app.works.rollback_generation()
                    && req == root.app.works.resume_request()
                {
                    adapter::dispatch(
                        root,
                        Command::ResumeWork {
                            work_id: id.clone(),
                            req: req.clone(),
                        },
                    );
                }
            },
        ));
    }
    if app.can_change_work(&work.id, &Change::Cancel)
        && app.change_review(&work.id, &Change::Cancel).is_none()
    {
        let id = work.id.clone();
        if root.ui.workspace.cancel_for == Some(selection) {
            actions = actions
                .child(widgets::button(
                    "继续执行",
                    widgets::Tone::Ghost,
                    |root| {
                        root.ui.workspace.cancel_for = None;
                    },
                ))
                .child(widgets::button(
                    "确认取消任务",
                    widgets::Tone::Danger,
                    move |root| {
                        if selection == root.app.works.selection_generation()
                            && root.ui.workspace.cancel_for == Some(selection)
                        {
                            root.ui.workspace.cancel_for = None;
                            adapter::dispatch(
                                root,
                                Command::CancelWork {
                                    work_id: id.clone(),
                                },
                            );
                        }
                    },
                ));
        } else {
            actions = actions.child(widgets::button(
                "取消任务",
                widgets::Tone::Ghost,
                move |root| {
                    if selection == root.app.works.selection_generation() {
                        root.ui.workspace.cancel_for = Some(selection);
                    }
                },
            ));
        }
    }
    pane.child(actions)
}

fn worker_action(root: &Root, worker_id: &str, label: &str, action: WorkerControlAction) -> El {
    let selection = root.app.works.selection_generation();
    let worker = worker_id.to_owned();
    let disabled = root.ui.workspace.controlling.is_some() || !workdesk::online(root);
    widgets::button(label, widgets::Tone::Ghost, move |root| {
        if selection != root.app.works.selection_generation()
            || root.ui.workspace.controlling.is_some()
        {
            return;
        }
        let Some(id) = root.app.works.selected.clone() else {
            return;
        };
        if !root.app.works.workers.contains_key(&worker) || root.app.work_busy(&id) {
            return;
        }
        if let WorkerControlAction::Steer { guidance } = &action
            && (root.ui.worker_steer_draft.is_composing()
                || guidance.trim().is_empty()
                || root.ui.worker_steer_target.as_ref() != Some(&worker)
                || root.ui.worker_steer_draft.text.trim() != guidance.as_str())
        {
            return;
        }
        adapter::dispatch(
            root,
            Command::ControlWorker {
                work_id: id,
                worker_id: worker.clone(),
                action: action.clone(),
            },
        );
    })
    .disabled(disabled)
}

fn workers(root: &Root, work: &WorkRecord) -> El {
    let t = tokens::tokens();
    let selection = root.app.works.selection_generation();
    let mut section = col()
        .key("work-workers")
        .w_full()
        .gap(10.0)
        .child(text("执行者").font(tokens::section()).color(t.text));
    for worker in root.app.works.workers.values() {
        let id = &worker.worker_id;
        let mut item = col().key(format!("worker-{id}")).w_full().gap(4.0).child(
            text(format!(
                "{}    {} · {}",
                super::progress::role_label(&worker.archetype),
                worker_status_label(&worker.status),
                phase_label(&worker.phase)
            ))
            .font(tokens::body())
            .color(t.text_secondary)
            .wrap_anywhere(),
        );
        if let Some(summary) = worker.summary.as_ref().filter(|s| !s.trim().is_empty()) {
            let origin = format!("work:{}/{id}",work.id);
            item = item.child(crate::ui::annotations::selectable(col().key(origin.clone())
                .w_full().child(widgets::caption(summary).selectable(true).wrap_anywhere()), origin, Some(work.id.clone())));
        }
        if work.status == WorkStatus::Running
            && !root.app.work_busy(&work.id)
            && matches!(
                worker.status.as_str(),
                "running" | "paused" | "queued" | "waiting_approval"
            )
        {
            let mut controls = row().w_full().gap(4.0).items_center().flex_wrap();
            if worker.status == "paused" {
                controls =
                    controls.child(worker_action(root, id, "继续", WorkerControlAction::Resume));
            } else if worker.status == "running" {
                let target = id.clone();
                controls = controls
                    .child(worker_action(root, id, "暂停", WorkerControlAction::Pause))
                    .child(widgets::button(
                        "引导",
                        widgets::Tone::Ghost,
                        move |root| {
                            if root.app.works.selection_generation() != selection {
                                return;
                            }
                            let same = root.ui.workspace.worker_selection == Some(selection)
                                && root.ui.worker_steer_target.as_ref() == Some(&target);
                            if !same {
                                root.ui.worker_steer_draft = rune::TextEdit::new("");
                            }
                            root.ui.workspace.worker_selection = Some(selection);
                            root.ui.worker_steer_target = (!same).then(|| target.clone());
                        },
                    ));
            }
            item = item.child(controls.child(worker_action(
                root,
                id,
                "停止",
                WorkerControlAction::Cancel,
            )));
            if worker.status == "running"
                && root.ui.workspace.worker_selection == Some(selection)
                && root.ui.worker_steer_target.as_ref() == Some(id)
            {
                let target = id.clone();
                let guidance = root.ui.worker_steer_draft.text.trim().to_owned();
                item = item.child(
                    row()
                        .w_full()
                        .items_center()
                        .gap(6.0)
                        .child(
                            text_input(&root.ui.worker_steer_draft, tokens::body())
                                .key(format!("worker-guidance-{selection}-{id}"))
                                .label("执行者指令")
                                .placeholder("向这位执行者补充指令", t.text_tertiary)
                                .min_w(0.0)
                                .grow(1.0)
                                .h(32.0)
                                .px(8.0)
                                .fill(t.card)
                                .radius(8.0)
                                .border(1.0, t.separator)
                                .on_edit_opt(move |root: &mut Root| {
                                    (root.app.works.selection_generation() == selection
                                        && root.ui.worker_steer_target.as_ref() == Some(&target))
                                    .then_some(&mut root.ui.worker_steer_draft)
                                }),
                        )
                        .child(
                            worker_action(
                                root,
                                id,
                                "发送",
                                WorkerControlAction::Steer {
                                    guidance: guidance.clone(),
                                },
                            )
                            .disabled(
                                guidance.is_empty()
                                    || root.ui.worker_steer_draft.is_composing()
                                    || root.ui.workspace.controlling.is_some()
                                    || !workdesk::online(root),
                            ),
                        ),
                );
            }
        }
        section = section.child(item);
    }
    section
}
