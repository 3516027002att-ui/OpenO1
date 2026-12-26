//! Selected Work only. List navigation leaves the running job untouched.

use super::{injection, receipts, review};
use crate::api::dto::{OrchestrationProfileKind as Tier, StepStatus, WorkRecord, WorkStatus, WorkerControlAction};
use crate::app::work::writes::Change;
use crate::app::{Command, RightTab};
use crate::ui::{Root, adapter, icons, kit, motion, tokens, widgets, workdesk};
use rune::{El, col, el, row, text, text_input};
use workdesk::{phase_label, status_color, status_label, tier_name};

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

pub(super) fn view(root: &Root, work: &WorkRecord, width: f32) -> El {
    let t = tokens::tokens();
    let app = &root.app;
    let view = &app.works;
    let selection = view.selection_generation();
    let id = work.id.clone();
    let mut header = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .child(
            icons::button("chevron-left", "返回任务列表", move |root| {
                if root.app.works.selection_generation() == selection {
                    root.ui.workspace.list_for = Some(selection);
                    root.ui.workspace.cancel_for = None;
                }
            })
            .key("work-back"),
        )
        .child(text("任务详情").font(tokens::section()).color(t.text))
        .child(el().grow(1.0));
    if workdesk::online(root) && !app.work_busy(&id) {
        header = header.child(
            icons::button("refresh-cw", "刷新任务详情和更改", move |root| {
                if root.app.works.selection_generation() == selection
                    && root.app.works.selected.as_ref() == Some(&id)
                    && !root.app.work_busy(&id)
                    && root.app.works.conflict.is_none()
                {
                    adapter::dispatch(
                        root,
                        Command::LoadWork {
                            work_id: id.clone(),
                        },
                    );
                    adapter::dispatch(
                        root,
                        Command::LoadDiff {
                            work_id: id.clone(),
                        },
                    );
                }
            })
            .disabled(view.detail_loading || view.diff_loading || view.conflict.is_some()),
        );
    }
    let mut pane = super::scroll(&format!("work-detail-{}", work.id)).child(header);
    if !workdesk::online(root) {
        pane = pane.child(workdesk::connection(root));
    } else if view.detail_loading {
        pane = pane.child(motion::status_text(widgets::caption("正在同步任务详情…")));
    } else if view.detail_failed {
        pane = pane.child(widgets::banner(
            "未能读取任务详情，请刷新后核对。",
            widgets::Tone::Danger,
        ));
    }
    let display = workdesk::display_status(root, work);
    let mut status = row()
        .w_full()
        .gap(8.0)
        .items_center()
        .flex_wrap()
        .child(
            el().w(7.0)
                .h(7.0)
                .radius(4.0)
                .fill(status_color(display)),
        )
        .child(motion::status_text(
            text(status_label(display, work))
                .key(format!("work-status-{display:?}"))
                .font(tokens::body())
                .color(status_color(display)),
        ));
    let phase = phase_label(&work.phase);
    if !phase.is_empty() && display != WorkStatus::WaitingApproval && phase != status_label(display, work) {
        status = status.child(widgets::caption(phase));
    }
    status = status
        .child(el().grow(1.0))
        .child(widgets::caption(tier_name(work.execution_tier)));
    pane = pane.child(status).child(
        text(if work.title.trim().is_empty() {
            "未命名任务"
        } else {
            work.title.as_str()
        })
        .font(tokens::title())
        .color(t.text)
        .wrap_anywhere(),
    );
    if let Some(selected) = &work.model_override {
        let label = app.models.providers.iter().find(|p| p.id == selected.provider_id)
            .map_or_else(|| selected.model_id.clone(), |p| format!("{} · {}", p.name, selected.model_id));
        pane = pane.child(widgets::caption(&label).key("work-selected-model").wrap_anywhere());
    }
    if let Some(level) = work.reasoning_effort {
        pane = pane.child(widgets::caption(crate::ui::picker::effort_label(Some(level)))
            .key("work-selected-effort"));
    }
    if let Some(dir) = work.workdir.as_deref().filter(|dir| !dir.is_empty()) {
        pane = pane.child(
            row()
                .w_full()
                .gap(6.0)
                .items_center()
                .child(icons::icon("folder", 14.0, t.text_tertiary))
                .child(widgets::caption(dir).min_w(0.0).grow(1.0).wrap_anywhere()),
        );
    }
    pane = super::progress::append(pane, root, work);
    let conversation = workdesk::in_conversation(root);
    if !conversation && let Some(summary) = work
        .summary
        .as_deref()
        .filter(|line| !line.trim().is_empty())
    {
        let origin = format!("work:{}", work.id);
        pane = pane.child(crate::ui::annotations::selectable(
            col().key(origin.clone()).w_full().min_w(0.0)
                .child(kit::markdown_block(&origin, summary, (width - 33.0).max(1.0), false, false)),
            origin, Some(work.id.clone())
        ));
    }
    if !conversation && let Some(error) = &work.error_message {
        pane = pane.child(motion::failure_feedback(widgets::banner(
            error,
            widgets::Tone::Danger,
        )));
    }
    if !conversation {
        pane = controls(pane, root, work);
    }
    if !conversation && app.injection_target(selection)
        && (work.status == WorkStatus::Running
            || app.injection_sending()
            || !root.ui.inject_message.text.is_empty()
            || !app.works.injections.active.files.is_empty()
            || !app.works.injections.active.uploads.is_empty()
            || !app.works.injections.active.annotations.is_empty()
            || app.works.injections.active.error.is_some())
    {
        pane = pane.child(injection::view(root, work, selection));
    }
    // A resumed job can still carry the previous attempt's result. Read its
    // count only when the service has closed this execution. Live events may
    // cover only a suffix and must never be added to the persisted count.
    let total = match work.status {
        WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval => None,
        _ => work.result.as_ref()
            .and_then(|result| result.get("tool_calls_count"))
            .and_then(serde_json::Value::as_u64),
    };
    if total.is_some() || !view.tool_receipts.is_empty() {
        let mut header = row().w_full().items_center().gap(8.0)
            .child(text("工具调用").font(tokens::section()).color(t.text))
            .child(el().grow(1.0));
        if let Some(count) = total {
            header = header.child(widgets::caption(&format!("共 {count} 次")));
        }
        let mut tools = col().key("work-tools").w_full().gap(6.0)
            .child(widgets::divider()).child(header);
        if !view.tool_receipts.is_empty() {
            tools = tools.child(widgets::caption("本次查看期间收到的最近结果"));
            for receipt in view.tool_receipts.iter().rev() {
                tools = tools.child(crate::ui::message::work_tool_card(selection, receipt));
            }
        }
        pane = pane.child(tools);
    }
    if !view.plan.is_empty() {
        let completed = view
            .plan
            .iter()
            .filter(|step| step.status == StepStatus::Completed)
            .count();
        let mut plan = col().w_full().gap(10.0).child(widgets::divider()).child(
            text(format!("执行计划    {completed} / {}", view.plan.len()))
                .font(tokens::section())
                .color(t.text),
        );
        if let Some(explanation) = view.plan_explanation.as_deref().filter(|s| !s.trim().is_empty()) {
            let blocked = view.plan.iter().any(|step| step.status == StepStatus::Blocked);
            plan = plan.child(widgets::caption(explanation)
                .color(if blocked { t.warn } else { t.text_secondary })
                .w_full()
                .wrap_anywhere());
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
        pane = pane.child(plan);
    }
    if !view.workers.is_empty() {
        pane = pane.child(widgets::divider()).child(workers(root, work));
    }
    if !conversation && !work.prompt.trim().is_empty() {
        let open = root.ui.workspace.prompt_for == Some(selection);
        pane = pane.child(widgets::divider()).child(
            row()
                .w_full()
                .h(32.0)
                .items_center()
                .gap(6.0)
                .role("button")
                .label("任务指令")
                .key("work-prompt-toggle")
                .focusable(true)
                .expanded(open)
                .child(icons::icon(
                    if open {
                        "chevron-down"
                    } else {
                        "chevron-right"
                    },
                    15.0,
                    t.text_tertiary,
                ))
                .child(text("任务指令").font(tokens::section()).color(t.text))
                .on_press(move |root: &mut Root| {
                    if root.app.works.selection_generation() == selection {
                        root.ui.workspace.prompt_for = (!open).then_some(selection);
                    }
                }),
        );
        if open {
            pane = pane.child(motion::text_accordion_body(
                crate::ui::annotations::work_prompt(work),
            ));
        }
    }
    let observed = view.live_usage.filter(|u| work.status == WorkStatus::Running && u.display_total() > 0);
    if !conversation && (work.usage.display_total() > 0 || observed.is_some()) {
        let mut usage = col()
            .w_full()
            .gap(8.0)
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
        pane = pane.child(usage);
    }
    if !view.evidence.is_empty() {
        let mut evidence = col()
            .w_full()
            .gap(8.0)
            .child(widgets::divider())
            .child(text("公开证据").font(tokens::section()).color(t.text));
        for item in view.evidence.iter().rev().take(12) {
            evidence = evidence.child(widgets::caption(item).wrap_anywhere());
        }
        pane = pane.child(evidence);
    }
    pane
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
