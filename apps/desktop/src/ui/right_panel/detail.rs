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
        "created" | "queued" => "排队中",
        "waiting_tool" => "等待操作结果",
        "waiting_parent" => "等待协调",
        "blocked" => "受阻",
        "running" => "运行中",
        "paused" => "已暂停",
        "waiting_approval" => "等待审批",
        "completed" | "done" => "已完成",
        "failed" | "error" => "失败",
        "cancelled" | "canceled" => "已取消",
        "interrupted" | "interrupted_resumable" => "已中断",
        _ => "状态待确认",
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

pub(in crate::ui) fn meta_disclosure(
    root: &Root,
    work: &WorkRecord,
    height: f32,
) -> Option<(El, Option<El>)> {
    let t = tokens::tokens();
    let app = &root.app;
    let view = &app.works;
    let selection = view.selection_generation();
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
        || view.progress.get(work).is_some()
        || (work.execution_tier != Tier::Swarm && !view.workers.is_empty())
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
    let header = row()
        .key(format!("work-meta-toggle-{selection}"))
        .role("button")
        .label(if open {
            "收起执行详情"
        } else {
            "展开执行详情"
        })
        .focusable(true)
        .expanded(open)
        .h(28.0)
        .px(tokens::S1)
        .gap(tokens::S1)
        .items_center()
        .radius(tokens::RADIUS_SM)
        .hover(t.press_overlay)
        .press(t.press_overlay)
        .focus_ring(2.0, 1.0, t.iris_b)
        .child(
            text("执行详情")
                .font(tokens::caption())
                .color(t.text_secondary),
        )
        .child(icons::icon(
            if open {
                "chevron-down"
            } else {
                "chevron-right"
            },
            13.0,
            t.text_tertiary,
        ))
        .on_press(move |root: &mut Root| {
            if root.app.works.selection_generation() == selection {
                root.ui.workspace.meta_for = (!open).then_some(selection);
            }
        });
    if !open {
        return Some((header, None));
    }

    let mut body = col()
        .key(format!("work-meta-body-{selection}"))
        .w_full()
        .min_w(0.0)
        .max_h((height * 0.26).clamp(80.0, 240.0))
        .min_h(0.0)
        .py(tokens::S2)
        .gap(tokens::S3)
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
    if work.execution_tier != Tier::Swarm && !view.workers.is_empty() {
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
            .child(text("检查记录").font(tokens::section()).color(t.text));
        for item in view.evidence.iter().rev().take(12) {
            evidence = evidence.child(widgets::caption(item).wrap_anywhere());
        }
        body = body.child(evidence);
    }
    body = body.child(crate::ui::editor::work_commands_view(root));
    Some((header, Some(motion::text_accordion_body(body))))
}

pub(in crate::ui) fn controls(mut pane: El, root: &Root, work: &WorkRecord) -> El {
    pane = review::work(receipts::summary(pane, root, work), root, work);
    let app = &root.app;
    let selection = app.works.selection_generation();
    if app.work_busy(&work.id) {
        return pane.child(motion::status_text(widgets::caption("正在处理任务操作…")));
    }
    let mut actions = row().w_full().gap(8.0).items_center().flex_wrap();
    if work.status != WorkStatus::Completed
        && !app.works.review_required(work)
        && app.works.diff.as_ref().is_some_and(|diff| diff.work_id == work.id && !diff.files.is_empty())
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
    if work.execution_tier == Tier::Swarm && app.health.as_ref().is_none_or(|h| !h.work_swarm)
        && matches!(work.status, WorkStatus::Paused | WorkStatus::InterruptedResumable)
    {
        pane = pane.child(widgets::caption("请更新本机服务后再恢复 Swarm 任务。").wrap());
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
                                .caret_blink(false)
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
