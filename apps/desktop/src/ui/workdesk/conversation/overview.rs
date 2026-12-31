use super::{Root, WorkRecord, WorkStatus, activity, history, online};
use crate::api::dto::{OrchestrationProfileKind, StepStatus, WorkHistoryKind};
use crate::app::{Command, ConnPhase, RightTab};
use crate::ui::{adapter, icons, motion, right_panel, shell, tokens, widgets, workdesk};
use rune::{El, col, el, row, text};

fn heading(root: &Root, work: &WorkRecord, panel: bool, show_back: bool, toggle: Option<El>) -> El {
    let view = &root.app.works;
    let selection = view.selection_generation();
    let mut line = row()
        .key(if panel {
            "work-panel-header"
        } else {
            "work-task-header"
        })
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2);
    if show_back {
        line = line.child(
            icons::button("chevron-left", "返回任务列表", move |root| {
                if root.app.works.selection_generation() == selection {
                    root.ui.workspace.list_for = Some(selection);
                    root.ui.workspace.cancel_for = None;
                }
            })
            .key("work-panel-back"),
        );
    }
    let title = work.title.trim();
    let title = if title.is_empty() {
        "未命名任务"
    } else {
        title
    };
    line = line.child(
        text(title)
            .key("work-summary-title")
            .font(if panel {
                tokens::section()
            } else {
                tokens::title()
            })
            .color(tokens::tokens().text)
            .min_w(0.0)
            .grow(1.0)
            .truncate_middle_with(rune::MiddleTruncate::tail(4))
            .help_when_truncated(title),
    );
    if let Some(toggle) = toggle {
        line = line.child(toggle);
    }
    if panel && online(root) && !root.app.work_busy(&work.id) {
        let id = work.id.clone();
        line = line.child(
            icons::button("refresh-cw", "刷新任务和更改", move |root| {
                if online(root)
                    && root.app.works.selection_generation() == selection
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
    line
}

fn timing(root: &Root, work: &WorkRecord, displayed: WorkStatus) -> Option<El> {
    let (label, ms, key) = match displayed {
        WorkStatus::Running if history::latest(root) && !history::detached(root) => {
            // An earlier page may belong to a previous attempt. A creation time includes queuing.
            let event = history::events(root).iter().rev().find(|entry| {
                matches!(entry.kind, WorkHistoryKind::State { .. }) && entry.worker_id.is_none()
            })?;
            if !matches!(&event.kind, WorkHistoryKind::State { status } if status == "running")
                || event.ts_ms < work.created_at_ms
            {
                return None;
            }
            (
                "本次运行",
                crate::app::state::now_ms().checked_sub(event.ts_ms)?,
                "work-live-elapsed",
            )
        }
        WorkStatus::Queued => (
            "排队",
            crate::app::state::now_ms().checked_sub(work.created_at_ms)?,
            "work-queue-elapsed",
        ),
        WorkStatus::Running | WorkStatus::WaitingApproval => return None,
        _ => match work
            .result
            .as_ref()
            .and_then(|v| v.get("worked_ms"))
            .and_then(|v| v.as_u64())
        {
            Some(ms) => ("已工作", ms, "work-worked-elapsed"),
            None => (
                "历时",
                work.finished_at_ms?.checked_sub(work.created_at_ms)?,
                "work-wall-elapsed",
            ),
        },
    };
    if ms < 1000 {
        return None;
    }
    Some(
        text(format!("{label} {}", activity::elapsed(ms)))
            .key(key)
            .font(tokens::tabular(tokens::caption()))
            .color(tokens::tokens().text_secondary),
    )
}

fn status(root: &Root, work: &WorkRecord, displayed: WorkStatus, current: bool) -> El {
    let t = tokens::tokens();
    let view = &root.app.works;
    let state = workdesk::status_label(displayed, work);
    let label = if !current {
        if root.app.conn.phase == ConnPhase::Connecting || root.app.conn.resync_pending.is_some() {
            "正在同步"
        } else if online(root) {
            "同步失败"
        } else {
            "未连接"
        }
    } else if displayed == WorkStatus::Running {
        match workdesk::phase_label(&work.phase) {
            "核验" => "正在核验",
            "规划" => "正在规划",
            "汇总" => "正在汇总",
            "复核进展" => "正在复核",
            "核对结果" => "正在核对结果",
            "分派任务" => "正在分派任务",
            "收尾" => "正在收尾",
            "恢复" => "正在恢复",
            _ => state,
        }
    } else {
        state
    };
    let color = if current {
        workdesk::status_color(displayed)
    } else {
        t.warn
    };
    let mut dot = el().size(6.0, 6.0).radius(tokens::RADIUS_PILL).fill(color);
    if current
        && displayed == WorkStatus::Running
        && !tokens::display_preferences().reduced_motion()
    {
        dot = dot.motion(motion::indicator());
    }
    let mut line = row()
        .key("work-state-line")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .flex_wrap()
        .child(
            row()
                .gap(tokens::S1)
                .items_center()
                .child(dot)
                .child(motion::status_text(
                    text(label)
                        .key(format!("task-state-{label}"))
                        .font(tokens::caption())
                        .color(color),
                )),
        );
    if !current {
        line = line.child(widgets::caption(&format!("上次状态 · {state}")).color(t.text_secondary));
        if work.updated_at_ms > 0 {
            line = line.child(widgets::caption(&format!(
                "{} 更新",
                crate::platform::time::format_local(work.updated_at_ms)
            )));
        }
        return line;
    }
    if let Some(time) = timing(root, work, displayed) {
        line = line.child(time);
    }
    if work.execution_tier != OrchestrationProfileKind::Swarm && !view.workers.is_empty() {
        line = line.child(widgets::caption(&format!(
            "{} 个执行者",
            view.workers.len()
        )));
    }
    if displayed == WorkStatus::Running
        && work.execution_tier == OrchestrationProfileKind::Boost
        && let Some(b) = view.progress.get(work).and_then(|p| p.boost.as_ref())
    {
        let mut hint = right_panel::role_label(&b.route).to_owned();
        if b.round > 0 {
            hint.push_str(&format!(" · 第 {} 轮", b.round));
        }
        line = line.child(
            widgets::caption(&hint)
                .min_w(0.0)
                .truncate()
                .help_when_truncated(hint),
        );
    }
    line.child(widgets::caption(workdesk::tier_name(work.execution_tier)))
}

fn approval(root: &Root, work: &WorkRecord) -> El {
    let pending = workdesk::pending_approval(root, work);
    let approval_id = pending.map(|item| item.approval_id.clone());
    let reason = match pending.map(|item| item.reason.trim()) {
        Some("Shell command may modify workspace state") => "命令可能修改工作区",
        Some(s) if !s.is_empty() => s,
        _ => pending
            .map(|item| item.summary.trim())
            .filter(|s| !s.is_empty())
            .unwrap_or("需要你确认下一步操作"),
    };
    let generation = root.app.works.selection_generation();
    let id = work.id.clone();
    let t = tokens::tokens();
    let mut context = col().min_w(0.0).grow(1.0).gap(tokens::S1).child(
        text(reason)
            .color(t.text)
            .font(tokens::body())
            .w_full()
            .truncate()
            .help_when_truncated(reason),
    );
    if let Some(target) = pending
        .map(|item| item.summary.trim())
        .filter(|target| !target.is_empty() && !reason.contains(target))
    {
        context = context.child(
            widgets::caption(target)
                .w_full()
                .truncate_middle()
                .help_when_truncated(target),
        );
    }
    row()
        .key("work-approval-summary")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(tokens::S2)
        .child(context)
        .child(
            widgets::button_tx("查看审批", widgets::Tone::Primary, move |root, tx| {
                if !online(root) || generation != root.app.works.selection_generation() {
                    return;
                }
                let Some(work) = root.app.selected_work().filter(|work| work.id == id) else {
                    return;
                };
                if workdesk::display_status(root, work) != WorkStatus::WaitingApproval
                    || workdesk::pending_approval(root, work).map(|a| &a.approval_id)
                        != approval_id.as_ref()
                {
                    return;
                }
                shell::show_panel(root, RightTab::Approvals);
                if let Some(target) = &approval_id {
                    tx.scroll_center_in("approvals-tab", format!("approval-{target}"));
                }
            })
            .key("work-see-approval"),
        )
}

fn focus(root: &Root, work: &WorkRecord, displayed: WorkStatus) -> Option<El> {
    let view = &root.app.works;
    let t = tokens::tokens();
    match displayed {
        WorkStatus::WaitingApproval => Some(approval(root, work)),
        WorkStatus::Running => {
            let step = view
                .plan
                .iter()
                .find(|step| step.status == StepStatus::InProgress)
                .or_else(|| {
                    view.plan
                        .iter()
                        .find(|step| step.status == StepStatus::Blocked)
                })?;
            let blocked = step.status == StepStatus::Blocked;
            let task = step.step.trim();
            if task.is_empty() {
                return None;
            }
            Some(
                row()
                    .key("work-current-step")
                    .w_full()
                    .min_w(0.0)
                    .gap(tokens::S2)
                    .items_center()
                    .child(
                        widgets::caption(if blocked { "受阻" } else { "当前" }).color(if blocked {
                            t.warn
                        } else {
                            t.text_secondary
                        }),
                    )
                    .child(
                        text(task)
                            .font(tokens::body())
                            .color(t.text)
                            .min_w(0.0)
                            .grow(1.0)
                            .truncate()
                            .help_when_truncated(task),
                    ),
            )
        }
        WorkStatus::Completed if !view.review_required(work) => {
            let diff = view
                .diff
                .as_ref()
                .filter(|d| d.work_id == work.id && !d.files.is_empty())?;
            let selection = view.selection_generation();
            let id = work.id.clone();
            let count = diff.files.len();
            Some(
                row()
                    .key("work-delivery")
                    .items_center()
                    .gap(tokens::S2)
                    .w_full()
                    .child(
                        text(format!("{count} 个文件有更改"))
                            .font(tokens::body())
                            .color(t.text),
                    )
                    .child(el().grow(1.0))
                    .child(
                        widgets::button("查看更改", widgets::Tone::Secondary, move |root| {
                            if root.app.works.selection_generation() == selection
                                && root.app.selected_work().is_some_and(|w| w.id == id)
                                && root
                                    .app
                                    .works
                                    .diff
                                    .as_ref()
                                    .is_some_and(|d| d.work_id == id)
                            {
                                shell::show_panel(root, RightTab::Diff);
                            }
                        })
                        .key("work-see-changes"),
                    ),
            )
        }
        _ => None,
    }
}

pub(super) fn view(
    root: &Root,
    work: &WorkRecord,
    width: f32,
    height: f32,
    panel: bool,
    show_back: bool,
) -> El {
    let displayed = workdesk::display_status(root, work);
    let current = online(root) && !root.app.works.detail_failed;
    let (toggle, details) = match right_panel::detail::meta_disclosure(root, work, height) {
        Some((toggle, details)) => (Some(toggle), details),
        None => (None, None),
    };
    let mut bar = col()
        .key("work-summary")
        .w(width)
        .min_w(0.0)
        .pt(if panel { tokens::S2 } else { tokens::S3 })
        .gap(tokens::S1)
        .child(heading(root, work, panel, show_back, toggle))
        .child(status(root, work, displayed, current));
    if current && let Some(next) = focus(root, work, displayed) {
        bar = bar.child(next);
    }
    if let Some(details) = details {
        bar = bar.child(details);
    }
    bar.child(col().pt(tokens::S1).w_full().child(widgets::divider()))
}
