//! Right panel: Work tracking, Diff review with CAS rollback, approvals queue.

use rune::{El, col, el, row, text, text_input};

use crate::api::dto::{
    BudgetMode, OrchestrationProfileKind, ResolveApprovalRequest, ReviewDecision, StartWorkRequest,
    WorkStatus, WorkerControlAction,
};
use crate::app::work::writes::Change;
use crate::app::{Command, ConnPhase, RightTab, ToastKind};
use crate::ui::Root;
use crate::ui::{adapter, kit, motion, tokens, widgets};

mod injection;
mod receipts;
mod review;

pub fn view(root: &Root, drawer: bool) -> El {
    let t = tokens::tokens();
    let mut pane = col()
        .key(if drawer { "right-drawer" } else { "right" })
        .w(tokens::RIGHT_W)
        // The work controls share the shortfall with the sidebar above 1100 pt.
        .min_w(320.0)
        .shrink()
        .h_full()
        .padding(tokens::S2)
        .gap(tokens::S2)
        .fill(t.sidebar_bg);

    let mut tabs = row()
        .key("right-tabs")
        .role("tablist")
        .label("右侧面板")
        .w_full()
        .flex_wrap()
        .items_center()
        .gap(tokens::S1);
    let approvals = format!("审批 {}", root.app.visible_approvals().len());
    for (tab, key, label) in [
        (RightTab::Work, "right-work", "Work · 运行"),
        (RightTab::Diff, "right-diff", "Diff"),
        (RightTab::Approvals, "right-approvals", approvals.as_str()),
    ] {
        tabs = tabs.child(
            widgets::tab_chip(label, root.app.nav.right_tab == tab, move |root| {
                root.app.nav.right_tab = tab;
            })
            .key(key),
        );
    }
    if drawer {
        tabs = tabs.child(el().grow(1.0)).child(
            widgets::button("关闭", widgets::Tone::Ghost, |root| {
                root.ui.right_drawer_open = false;
            })
            .key("drawer-close")
            .label("关闭右侧面板"),
        );
    }
    pane = pane.child(tabs);

    match root.app.nav.right_tab {
        RightTab::Work => pane.child(work_tab(root)),
        RightTab::Diff => pane.child(diff_tab(root)),
        RightTab::Approvals => pane.child(approvals_tab(root)),
    }
}

fn status_label(status: WorkStatus) -> &'static str {
    match status {
        WorkStatus::Queued => "排队",
        WorkStatus::Running => "运行中",
        WorkStatus::Paused => "已暂停",
        WorkStatus::WaitingApproval => "等待审批",
        WorkStatus::Completed => "已完成",
        WorkStatus::Failed => "失败",
        WorkStatus::Cancelled => "已取消",
        WorkStatus::InterruptedResumable => "可恢复",
    }
}

fn phase_label(phase: &str) -> &str {
    match phase {
        "intake" => "接收",
        "planning" | "plan" => "规划",
        "running" | "executing" | "execute" => "执行",
        "verifying" | "verify" | "review" => "校验",
        "waiting_approval" => "等待审批",
        "completed" | "done" => "完成",
        "failed" | "error" => "失败",
        "cancelled" | "canceled" => "已取消",
        "paused" => "已暂停",
        "interrupted" => "已中断",
        "finalizing" | "finalize" => "收尾",
        "workspace_review_required" => "工作区待核对",
        "rollback_review_required" => "回滚后待核对",
        other => other,
    }
}

fn worker_status_label(status: &str) -> &str {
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

fn work_tab(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("work-tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S1)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    let all_label = if root.app.nav.project_id.is_some() {
        "项目全部 Work"
    } else {
        "全部 Work"
    };
    list = list.child(
        row()
            .key("work-scope-bar")
            .w_full()
            .gap(tokens::S1)
            .flex_wrap()
            .items_center()
            .child(
                widgets::chip("当前会话", !root.app.nav.work_scope_project_only, |root| {
                    if root.app.nav.work_scope_project_only {
                        root.app.nav.work_scope_project_only = false;
                        root.app.works.clear_for_chat();
                        let cmd = root.app.load_works_command();
                        adapter::dispatch(root, cmd);
                    }
                })
                .key("work-scope-chat")
                .h(22.0)
                .px(tokens::S2),
            )
            .child(
                widgets::chip(all_label, root.app.nav.work_scope_project_only, |root| {
                    if !root.app.nav.work_scope_project_only {
                        root.app.nav.work_scope_project_only = true;
                        root.app.works.clear_for_chat();
                        let cmd = root.app.load_works_command();
                        adapter::dispatch(root, cmd);
                    }
                })
                .key("work-scope-all")
                .h(22.0)
                .px(tokens::S2),
            )
            .child(el().grow(1.0))
            .child(
                widgets::button(
                    if root.ui.new_work_open { "收起" } else { "新建 Work" },
                    widgets::Tone::Secondary,
                    |root| {
                        root.ui.new_work_open = !root.ui.new_work_open;
                    },
                )
                .key("new-work-toggle"),
            ),
    );

    if root.ui.new_work_open {
        list = list.child(new_work_form(root));
    }

    let selection = root.app.works.selection_generation();
    if root.app.works.loading {
        list = list.child(motion::status_text(
            widgets::caption("正在加载 Work…").key("work-loading"),
        ));
    } else if let Some(error) = &root.app.works.error {
        list = list.child(widgets::caption(&format!("Work 列表加载失败 · {error}")).wrap());
        if root.app.conn.phase == ConnPhase::Ready && root.app.conn.resync_pending.is_none() {
            list = list.child(widgets::button(
                "重试加载",
                widgets::Tone::Secondary,
                move |root| {
                    if selection == root.app.works.selection_generation() {
                        let command = root.app.load_works_command();
                        adapter::dispatch(root, command);
                    }
                },
            ));
        }
    } else if !root.app.is_preview()
        && (root.app.conn.phase != ConnPhase::Ready || root.app.conn.resync_pending.is_some())
    {
        list = list.child(widgets::caption("连接恢复后将同步 Work"));
    } else if root.app.visible_works().is_empty() && root.app.selected_work().is_none() {
        list = list.child(widgets::empty_state(
            "暂无 Work",
            "可切换「项目全部 Work」，或点击「新建 Work」直接发起后台任务",
        ));
    }

    for work in root.app.visible_works() {
        let selected = root.app.works.selected.as_deref() == Some(work.id.as_str());
        let id = work.id.clone();
        list = list.child(
            row()
                .key(format!("work-{id}"))
                .w_full()
                .padding(tokens::S2)
                .gap(tokens::S2)
                .items_center()
                .radius(tokens::RADIUS_SM)
                .fill(if selected { t.accent_soft } else { t.card })
                .press(t.press_overlay)
                .press_scale(motion::PRESS_SCALE)
                .motion(motion::indicator())
                .child(
                    col()
                        .grow(1.0)
                        .gap(2.0)
                        .child(
                            text(work.title.clone())
                                .font(tokens::body())
                                .color(t.text)
                                .truncate(),
                        )
                        .child(motion::status_text(
                            text(format!(
                                "{} · {}",
                                status_label(work.status),
                                phase_label(&work.phase)
                            ))
                            .key(format!("work-status-{id}-{:?}-{}", work.status, work.phase))
                            .font(tokens::caption())
                            .color(t.text_tertiary)
                            .truncate(),
                        )),
                )
                .child(kit::rolling_number(
                    kit::neutral_kit(),
                    &format!("work-tokens-{id}"),
                    work.usage.total_tokens as f64,
                    tokens::tabular(tokens::mono()),
                    t.text_secondary,
                ))
                .on_press(move |root: &mut Root| {
                    if selection != root.app.works.selection_generation()
                        || !root
                            .app
                            .visible_works()
                            .iter()
                            .any(|w| w.id == id && root.app.work_in_scope(w))
                    {
                        return;
                    }
                    if root.app.works.selected.as_ref() != Some(&id) {
                        root.ui.selected_diff_files.clear();
                        root.ui.collapsed_diff_files.clear();
                        root.ui.expanded_diffs.clear();
                        root.app.works.select(id.clone());
                        root.bind_injection();
                    }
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
                }),
        );
    }

    if let Some(work) = root.app.selected_work() {
        let mut detail = col()
            .key("work-detail")
            .w_full()
            .gap(tokens::S2)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(widgets::section_title("高层进展"))
            .child(widgets::kv("阶段", phase_label(&work.phase)))
            .child(widgets::kv("状态", status_label(work.status)))
            .child(widgets::kv(
                "执行模式",
                match work.execution_tier {
                    OrchestrationProfileKind::Standard => "Standard",
                    OrchestrationProfileKind::Boost => "Boost",
                    OrchestrationProfileKind::Pro => "Pro",
                },
            ))
            .child(match work.budget_mode {
                BudgetMode::OutputTokens(n) => usage_row(&work.id, "输出 Token 上限", n),
                BudgetMode::TotalTokens(n) => usage_row(&work.id, "总 Token 上限", n),
                BudgetMode::Unlimited => widgets::kv("预算", "不限"),
            })
            .child(usage_row(
                &work.id,
                "已记录总 Token",
                work.usage.total_tokens,
            ))
            .child(usage_row(
                &work.id,
                "已记录输出 Token",
                work.usage.output_tokens,
            ));
        if !work.prompt.trim().is_empty() {
            detail = detail.child(widgets::caption("任务指令")).child(
                col()
                    .w_full()
                    .max_h(120.0)
                    .min_h(0.0)
                    .padding(tokens::S2)
                    .radius(tokens::RADIUS_SM)
                    .fill(t.bg)
                    .scroll(rune::ScrollSpec {
                        stick_bottom: false,
                    })
                    .child(
                        text(work.prompt.clone())
                            .font(tokens::caption())
                            .color(t.text_secondary)
                            .wrap(),
                    ),
            );
        }
        if work.status == WorkStatus::Running
            && let Some(delta) = root.app.works.live_usage
        {
            detail = detail.child(usage_row(
                &work.id,
                "选中期间收到的 Token",
                delta.total_tokens,
            ));
        }
        if let Some(summary) = &work.summary {
            detail = detail.child(widgets::caption(summary).wrap());
        }
        if let Some(error) = &work.error_message {
            detail = detail.child(motion::failure_feedback(widgets::caption(error).wrap()));
        }

        if !root.app.works.workers.is_empty() {
            detail = detail.child(workers_section(root, &work.id));
        }

        if !root.app.works.plan.is_empty() {
            let mut plan = col().gap(2.0);
            for step in &root.app.works.plan {
                plan = plan.child(
                    text(format!("· {}", step.step))
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap(),
                );
            }
            detail = detail.child(plan);
        }

        if !root.app.works.evidence.is_empty() {
            let mut evidence = col().gap(2.0).child(widgets::caption("公开证据"));
            for line in root.app.works.evidence.iter().rev().take(6) {
                evidence = evidence.child(
                    text(line.clone())
                        .font(tokens::caption())
                        .color(t.text_secondary)
                        .wrap(),
                );
            }
            detail = detail.child(evidence);
        }

        detail = receipts::summary(detail, root, work);
        detail = review::work(detail, root, work);
        if root.app.work_busy(&work.id) {
            detail = detail.child(widgets::caption("正在处理 Work 操作…"));
        } else if root.app.can_change_work(&work.id, &Change::Cancel) {
            let id = work.id.clone();
            let resume = Change::Resume(root.app.works.resume_request());
            for (kind, change, label) in [
                ("cancel", Change::Cancel, "已核对取消"),
                ("resume", resume, "已核对恢复"),
            ] {
                if let Some(review) = root.app.change_review(&id, &change) {
                    let target = id.clone();
                    detail = detail.child(
                        widgets::retry_review(label, review, move |root, shown| {
                            root.app.acknowledge_change(&target, &change, shown);
                        })
                        .key(format!("review-change-{kind}-{selection}")),
                    );
                }
            }
            let mut actions = row().gap(tokens::S2).child(widgets::button(
                "取消",
                widgets::Tone::Danger,
                move |root| {
                    if selection == root.app.works.selection_generation() {
                        adapter::dispatch(
                            root,
                            Command::CancelWork {
                                work_id: id.clone(),
                            },
                        );
                    }
                },
            ));
            let req = root.app.works.resume_request();
            if root.app.can_change_work(&work.id, &Change::Resume(req.clone())) {
                let generation = root.app.works.rollback_generation();
                let id = work.id.clone();
                actions = actions.child(widgets::button(
                    "恢复",
                    widgets::Tone::Secondary,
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
            detail = detail.child(actions);
        }

        if root.app.injection_target(selection) {
            detail = detail.child(injection::view(root, work, selection));
        }

        list = list.child(detail);
    }

    list
}

fn new_work_form(root: &Root) -> El {
    let t = tokens::tokens();
    let tier_label = match root.ui.new_work_tier {
        OrchestrationProfileKind::Standard => "Standard",
        OrchestrationProfileKind::Boost => "Boost",
        OrchestrationProfileKind::Pro => "Pro",
    };
    let budget_label = if root.ui.new_work_budget_unlimited {
        "预算：不限".to_string()
    } else {
        format!("预算：{} tok", root.ui.new_work_budget)
    };
    col()
        .key("new-work-form")
        .w_full()
        .gap(tokens::S1)
        .padding(tokens::S2)
        .radius(tokens::RADIUS_SM)
        .fill(t.card)
        .border(1.0, t.separator)
        .child(
            text_input(&root.ui.new_work_title, tokens::caption())
                .key("new-work-title")
                .label("Work 标题")
                .placeholder("任务标题（可选）", t.text_tertiary)
                .color(t.text)
                .h(24.0)
                .px(tokens::S1)
                .radius(tokens::RADIUS_SM)
                .fill(t.bg)
                .w_full()
                .on_edit(|root: &mut Root| &mut root.ui.new_work_title),
        )
        .child(
            text_input(&root.ui.new_work_prompt, tokens::caption())
                .key("new-work-prompt")
                .label("Work 指令")
                .placeholder("描述要执行的后台任务…", t.text_tertiary)
                .color(t.text)
                .min_h(56.0)
                .px(tokens::S1)
                .radius(tokens::RADIUS_SM)
                .fill(t.bg)
                .w_full()
                .on_edit(|root: &mut Root| &mut root.ui.new_work_prompt),
        )
        .child(
            row()
                .gap(tokens::S1)
                .flex_wrap()
                .items_center()
                .child(
                    widgets::chip(tier_label, false, |root| {
                        root.ui.new_work_tier = match root.ui.new_work_tier {
                            OrchestrationProfileKind::Standard => OrchestrationProfileKind::Boost,
                            OrchestrationProfileKind::Boost => OrchestrationProfileKind::Pro,
                            OrchestrationProfileKind::Pro => OrchestrationProfileKind::Standard,
                        };
                    })
                    .h(22.0),
                )
                .child(
                    widgets::chip(&budget_label, false, |root| {
                        if root.ui.new_work_budget_unlimited {
                            root.ui.new_work_budget_unlimited = false;
                            root.ui.new_work_budget = 200_000;
                        } else if root.ui.new_work_budget < 500_000 {
                            root.ui.new_work_budget = 500_000;
                        } else {
                            root.ui.new_work_budget_unlimited = true;
                        }
                    })
                    .h(22.0),
                )
                .child(el().grow(1.0))
                .child(widgets::button("启动", widgets::Tone::Primary, |root| {
                    if root.ui.new_work_prompt.is_composing() || root.ui.new_work_title.is_composing() {
                        root.app.toast(ToastKind::Info, "请先确认输入法中的文字");
                        return;
                    }
                    let prompt = root.ui.new_work_prompt.text.trim().to_owned();
                    if prompt.is_empty() {
                        root.app.toast(ToastKind::Warning, "请填写 Work 任务指令");
                        return;
                    }
                    let title = root.ui.new_work_title.text.trim();
                    let budget_mode = if root.ui.new_work_budget_unlimited {
                        BudgetMode::Unlimited
                    } else {
                        BudgetMode::TotalTokens(root.ui.new_work_budget)
                    };
                    let req = StartWorkRequest {
                        project_id: root.app.nav.project_id.clone(),
                        parent_chat_id: if root.app.nav.work_scope_project_only {
                            None
                        } else {
                            root.app.chat.chat_id.clone()
                        },
                        title: title.to_owned(),
                        prompt,
                        execution_tier: Some(root.ui.new_work_tier),
                        budget_mode,
                        ..Default::default()
                    };
                    let idem = root.app.next_idempotency_key();
                    // Keep title/prompt/form open until StartWork confirms Ok.
                    adapter::dispatch(root, Command::StartWork { req, idem });
                })),
        )
}

fn workers_section(root: &Root, work_id: &str) -> El {
    let t = tokens::tokens();
    let mut section = col()
        .key("work-workers")
        .w_full()
        .gap(tokens::S1)
        .child(widgets::caption(&format!(
            "Workers · {}",
            root.app.works.workers.len()
        )));
    for worker in root.app.works.workers.values() {
        let wid = worker.worker_id.clone();
        let pause_w = work_id.to_owned();
        let pause_id = wid.clone();
        let resume_w = work_id.to_owned();
        let resume_id = wid.clone();
        let cancel_w = work_id.to_owned();
        let cancel_id = wid.clone();
        let steer_id = wid.clone();
        let steering = root.ui.worker_steer_target.as_deref() == Some(wid.as_str());
        let mut card = col()
            .key(format!("worker-{wid}"))
            .w_full()
            .gap(2.0)
            .padding(tokens::S1)
            .radius(tokens::RADIUS_SM)
            .fill(t.bg)
            .child(
                text(format!(
                    "{} · {} · {}",
                    worker.archetype,
                    worker_status_label(&worker.status),
                    phase_label(&worker.phase)
                ))
                .font(tokens::caption())
                .color(t.text_secondary)
                .truncate(),
            )
            .child(
                row()
                    .gap(tokens::S1)
                    .flex_wrap()
                    .child(widgets::button("暂停", widgets::Tone::Ghost, move |root| {
                        adapter::dispatch(
                            root,
                            Command::ControlWorker {
                                work_id: pause_w.clone(),
                                worker_id: pause_id.clone(),
                                action: WorkerControlAction::Pause,
                            },
                        );
                    }))
                    .child(widgets::button("继续", widgets::Tone::Ghost, move |root| {
                        adapter::dispatch(
                            root,
                            Command::ControlWorker {
                                work_id: resume_w.clone(),
                                worker_id: resume_id.clone(),
                                action: WorkerControlAction::Resume,
                            },
                        );
                    }))
                    .child(widgets::button("停止", widgets::Tone::Ghost, move |root| {
                        adapter::dispatch(
                            root,
                            Command::ControlWorker {
                                work_id: cancel_w.clone(),
                                worker_id: cancel_id.clone(),
                                action: WorkerControlAction::Cancel,
                            },
                        );
                    }))
                    .child(widgets::button("引导", widgets::Tone::Ghost, move |root| {
                        root.ui.worker_steer_target = if root.ui.worker_steer_target.as_deref() == Some(steer_id.as_str()) {
                            None
                        } else {
                            Some(steer_id.clone())
                        };
                    })),
            );
        if steering {
            let send_w = work_id.to_owned();
            let send_id = wid.clone();
            card = card.child(
                row()
                    .gap(tokens::S1)
                    .child(
                        text_input(&root.ui.worker_steer_draft, tokens::caption())
                            .label("引导指令")
                            .placeholder("给该 Worker 的指导…", t.text_tertiary)
                            .color(t.text)
                            .h(22.0)
                            .px(tokens::S1)
                            .radius(tokens::RADIUS_SM)
                            .fill(t.card)
                            .grow(1.0)
                            .on_edit(|root: &mut Root| &mut root.ui.worker_steer_draft),
                    )
                    .child(widgets::button("发送", widgets::Tone::Secondary, move |root| {
                        let guidance = root.ui.worker_steer_draft.text.trim().to_owned();
                        if guidance.is_empty() || root.ui.worker_steer_draft.is_composing() {
                            return;
                        }
                        // Clear only after ControlWorker succeeds.
                        adapter::dispatch(
                            root,
                            Command::ControlWorker {
                                work_id: send_w.clone(),
                                worker_id: send_id.clone(),
                                action: WorkerControlAction::Steer { guidance },
                            },
                        );
                    })),
            );
        }
        section = section.child(card);
    }
    section
}

fn submit_rollback(root: &mut Root, id: &str, generation: u64, path: Option<&str>) {
    let Some(req) = root.app.works.rollback_request(generation, path) else {
        return;
    };
    adapter::dispatch(
        root,
        Command::RollbackWork {
            work_id: id.to_owned(),
            req,
        },
    );
}

fn submit_rollback_paths(root: &mut Root, id: &str, generation: u64, paths: Vec<String>) {
    let Some(req) = root.app.works.rollback_paths_request(generation, paths) else {
        return;
    };
    adapter::dispatch(
        root,
        Command::RollbackWork {
            work_id: id.to_owned(),
            req,
        },
    );
}

fn diff_tab(root: &Root) -> El {
    let t = tokens::tokens();
    let mut pane = col()
        .key("diff-tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S2)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    let view = &root.app.works;
    let rollback_generation = view.rollback_generation();
    let online = root.app.conn.phase == ConnPhase::Ready && root.app.conn.resync_pending.is_none();
    pane = receipts::details(pane, root);
    if view.diff_loading {
        return pane.child(widgets::caption("正在加载 Diff…"));
    }
    if let Some(error) = &view.diff_error
        && !root.app.selected_work().is_some_and(|work| {
            view.rollback_notices(work)
                .any(|notice| notice.message() == error.as_str())
        })
    {
        pane = pane.child(motion::failure_feedback(
            widgets::caption(error).wrap_anywhere(),
        ));
    }
    if view.detail_failed {
        pane = pane.child(widgets::caption("任务详情读取失败，请重新加载详情和 Diff。").wrap());
    }
    if let Some(id) = view.selected.as_ref() {
        if root.app.work_busy(id) {
            pane = pane.child(widgets::caption("正在处理 Work 操作…"));
        } else if online && view.conflict.is_none() {
            let id = id.clone();
            pane = pane.child(widgets::button(
                "重新加载 Diff",
                widgets::Tone::Ghost,
                move |root| {
                    if root.app.works.rollback_generation() == rollback_generation {
                        if root.app.works.detail_failed {
                            adapter::dispatch(root, Command::LoadWork { work_id: id.clone() });
                        }
                        adapter::dispatch(
                            root,
                            Command::LoadDiff {
                                work_id: id.clone(),
                            },
                        );
                    }
                },
            ));
        }
    }
    let Some(diff) = view
        .diff
        .as_ref()
        .filter(|diff| root.app.is_preview() || view.selected.as_ref() == Some(&diff.work_id))
    else {
        return if view.selected.is_none() {
            pane.child(widgets::empty_state("暂无 Diff", "选择一个 Work 查看变更"))
        } else {
            pane
        };
    };
    pane = review::diff(pane, root);
    let allow_rollback = root.app.can_rollback_work(&diff.work_id);
    let normal = allow_rollback && view.conflict.is_none();
    let eligible_paths: Vec<String> = diff
        .files
        .iter()
        .filter(|file| file.rollback_eligible && !view.rollback_blocked(diff, &file.rel_path))
        .map(|file| file.rel_path.clone())
        .collect();
    let view_only = diff.files.len().saturating_sub(eligible_paths.len());
    if diff.checkpoint_seq.is_none() && !diff.files.is_empty() {
        pane = pane.child(widgets::caption("缺少检查点版本，仅可查看变更").wrap());
    } else if view_only > 0 {
        let explanation = if !eligible_paths.is_empty() && normal {
            format!("{view_only} 个文件缺少可靠的回滚依据，仅可查看。可回滚其余 {} 个合格文件或逐个勾选。", eligible_paths.len())
        } else {
            format!("{view_only} 个文件缺少可靠的回滚依据，仅可查看变更。")
        };
        pane = pane.child(widgets::caption(&explanation).wrap());
    }
    let selected_eligible: Vec<String> = eligible_paths
        .iter()
        .filter(|p| root.ui.selected_diff_files.contains(*p))
        .cloned()
        .collect();
    let mut header = row()
        .key("diff-summary")
        .w_full()
        .gap(tokens::S1)
        .flex_wrap()
        .items_center()
        .child(
            text(format!(
                "{} 个文件 · +{} −{}",
                diff.files.len(),
                diff.total_additions,
                diff.total_deletions
            ))
            .font(tokens::tabular(tokens::caption()))
            .color(t.text_secondary)
            .min_w(0.0)
            .wrap_anywhere()
            .grow(1.0),
        );
    if normal && !selected_eligible.is_empty() {
        let work_id = diff.work_id.clone();
        let count = selected_eligible.len();
        header = header.child(widgets::button(
            &format!("回滚所选 ({count})"),
            widgets::Tone::Primary,
            move |root| {
                let paths = selected_eligible.clone();
                submit_rollback_paths(root, &work_id, rollback_generation, paths);
            },
        ));
    }
    if normal && view_only == 0 {
        let work_id = diff.work_id.clone();
        header = header.child(widgets::button(
            "全部回滚",
            widgets::Tone::Secondary,
            move |root| {
                submit_rollback(root, &work_id, rollback_generation, None);
            },
        ));
    } else if normal && !eligible_paths.is_empty() {
        let work_id = diff.work_id.clone();
        let count = eligible_paths.len();
        header = header.child(widgets::button(
            &format!("回滚其余合格文件 ({count})"),
            widgets::Tone::Secondary,
            move |root| {
                submit_rollback_paths(root, &work_id, rollback_generation, eligible_paths.clone());
            },
        ));
    }
    pane = pane.child(header);

    if let Some(prompt) = &root.app.works.conflict {
        let conflicts = &prompt.details;
        let can_force = allow_rollback && view.can_force_rollback(rollback_generation);
        let mut panel = col()
            .key("rollback-conflicts")
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.diff_del_bg)
            .child(
                text("回滚被 CAS 冲突阻止：文件已被其他改动覆盖")
                    .font(tokens::caption())
                    .color(t.diff_del_fg)
                    .wrap(),
            );
        for conflict in &conflicts.conflicts {
            panel = panel.child(
                text(format!(
                    "{} · 期望 {} / 实际 {}",
                    conflict.rel_path,
                    short_sha(conflict.expected_after_sha256.as_deref()),
                    short_sha(conflict.actual_current_sha256.as_deref())
                ))
                .font(tokens::mono())
                .color(t.text)
                .wrap_anywhere(),
            );
        }
        if can_force && prompt.armed {
            let scope = format!("原请求中的 {} 个文件", prompt.file_count());
            panel = panel.child(
                text(format!("将强制回滚{scope}，覆盖后续改动。"))
                    .font(tokens::caption())
                    .color(t.diff_del_fg)
                    .wrap(),
            );
        }
        panel = panel.child(
            row()
                .gap(tokens::S2)
                .flex_wrap()
                .child(widgets::button(
                    "重新加载 Diff",
                    widgets::Tone::Secondary,
                    {
                        let work_id = conflicts.work_id.clone();
                        move |root: &mut Root| {
                            if rollback_generation != root.app.works.rollback_generation() {
                                return;
                            }
                            root.app.works.dismiss_conflict();
                            adapter::dispatch(
                                root,
                                Command::LoadDiff {
                                    work_id: work_id.clone(),
                                },
                            );
                        }
                    },
                ))
                .child(widgets::button(
                    "保留现状",
                    widgets::Tone::Ghost,
                    move |root: &mut Root| {
                        if rollback_generation == root.app.works.rollback_generation() {
                            root.app.works.dismiss_conflict();
                        }
                    },
                ))
                .child(if !can_force {
                    widgets::caption("当前状态无法强制回滚")
                } else if prompt.armed {
                    widgets::button("确认强制回滚", widgets::Tone::Danger, {
                        let work_id = conflicts.work_id.clone();
                        move |root: &mut Root| {
                            let Some(req) = root.app.works.force_request(rollback_generation)
                            else {
                                return;
                            };
                            adapter::dispatch(
                                root,
                                Command::RollbackWork {
                                    work_id: work_id.clone(),
                                    req,
                                },
                            );
                        }
                    })
                } else {
                    widgets::button(
                        "强制回滚…",
                        widgets::Tone::Ghost,
                        move |root: &mut Root| {
                            root.app.works.arm(rollback_generation);
                        },
                    )
                }),
        );
        pane = pane.child(motion::failure_feedback(panel));
    }

    for file in &diff.files {
        let rel_path = file.rel_path.clone();
        let work_id = diff.work_id.clone();
        let collapsed = root.ui.collapsed_diff_files.contains(&rel_path);
        let checked = root.ui.selected_diff_files.contains(&rel_path);
        let eligible = file.rollback_eligible && !view.rollback_blocked(diff, &rel_path);
        let toggle_path = rel_path.clone();
        let select_path = rel_path.clone();
        let mut title = row()
            .key("diff-file-title")
            .w_full()
            .flex_wrap()
            .gap(tokens::S1)
            .items_center()
            .child(
                el().role("button")
                    .label(if collapsed { "展开文件差异" } else { "折叠文件差异" })
                    .expanded(!collapsed)
                    .focusable(true)
                    .w(20.0)
                    .h(20.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .press(t.press_overlay)
                    .child(
                        text(if collapsed { "▸" } else { "▾" })
                            .font(tokens::caption())
                            .color(t.text_tertiary),
                    )
                    .on_press(move |root: &mut Root| {
                        if !root.ui.collapsed_diff_files.remove(&toggle_path) {
                            root.ui.collapsed_diff_files.insert(toggle_path.clone());
                        }
                    }),
            );
        if normal && eligible {
            title = title.child(
                el().role("checkbox")
                    .label(format!("选择 {rel_path}"))
                    .checked(checked)
                    .focusable(true)
                    .w(18.0)
                    .h(18.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .fill(if checked { t.accent_soft } else { t.bg })
                    .child(
                        text(if checked { "✓" } else { "" })
                            .font(tokens::caption())
                            .color(t.accent_text),
                    )
                    .on_press(move |root: &mut Root| {
                        if !root.ui.selected_diff_files.remove(&select_path) {
                            root.ui.selected_diff_files.insert(select_path.clone());
                        }
                    }),
            );
        }
        title = title
            .child(
                text(rel_path.clone())
                    .key("diff-file-path")
                    .font(tokens::mono())
                    .color(t.text)
                    .wrap_anywhere()
                    .min_w(100.0)
                    .grow(1.0),
            )
            .child(
                text(format!("+{} −{}", file.additions, file.deletions))
                    .key("diff-file-counts")
                    .font(tokens::tabular(tokens::mono()))
                    .max_w(220.0)
                    .wrap_anywhere()
                    .color(t.text_tertiary),
            );
        if view.rollback_blocked(diff, &rel_path) {
            title = title.child(widgets::caption("已提交过回滚，仅查看"));
        } else if !file.rollback_eligible {
            title = title.child(widgets::caption("仅查看"));
        } else if normal {
            let path = rel_path.clone();
            title = title.child(
                widgets::button("回滚", widgets::Tone::Ghost, move |root| {
                    submit_rollback(root, &work_id, rollback_generation, Some(&path));
                })
                .key("diff-file-rollback"),
            );
        }
        let mut card = col()
            .key(format!("diff-{rel_path}"))
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_SM)
            .fill(t.card)
            .child(title);
        if !collapsed {
            let expanded = root.ui.expanded_diffs.contains(&rel_path);
            let (body, hidden_lines) =
                kit::unified_diff(kit::neutral_kit(), &rel_path, &file.unified_diff, expanded);
            card = card.child(motion::accordion_body(body));
            if hidden_lines > 0 && !expanded {
                let exp_path = rel_path.clone();
                card = card.child(widgets::button(
                    &format!("展开其余 {hidden_lines} 行"),
                    widgets::Tone::Ghost,
                    move |root| {
                        root.ui.expanded_diffs.insert(exp_path.clone());
                    },
                ));
            }
        }
        pane = pane.child(card);
    }

    pane
}

fn approvals_tab(root: &Root) -> El {
    let t = tokens::tokens();
    let mut list = col()
        .key("approvals-tab")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .gap(tokens::S2)
        .scroll(rune::ScrollSpec {
            stick_bottom: false,
        });

    let app = &root.app;
    let ready = app.is_preview() || app.approval_queue_ready();
    list = list.child(
        row()
            .w_full()
            .items_center()
            .child(motion::status_text(
                widgets::caption(&format!("待处理 {} 项", app.visible_approvals().len()))
                    .key(format!("approvals-count-{}", app.visible_approvals().len())),
            ))
            .child(el().grow(1.0))
            .child(
                widgets::button("刷新", widgets::Tone::Ghost, |root| {
                    adapter::dispatch(root, Command::LoadApprovals);
                })
                .key("refresh-approvals"),
            ),
    );
    if !ready {
        let online = app.conn.phase == ConnPhase::Ready && app.conn.resync_pending.is_none();
        if online
            && app.approval_list_failed
            && !app.approval_list_in_flight
            && !app.approvals_stale
        {
            list = list
                .child(widgets::caption("审批队列加载失败，请重新核对"))
                .child(
                    widgets::button("重试加载", widgets::Tone::Secondary, |root| {
                        adapter::dispatch(root, Command::LoadApprovals);
                    })
                    .key("retry-approvals"),
                );
        } else {
            list = list.child(widgets::caption(if online {
                "正在核对待审批项…"
            } else {
                "等待连接恢复后核对待审批项"
            }));
        }
        if app.visible_approvals().is_empty() {
            return list;
        }
    }
    if root.app.visible_approvals().is_empty() {
        return list.child(widgets::empty_state(
            "没有待处理审批",
            "需要你确认的操作会出现在这里",
        ));
    }

    for approval in root.app.visible_approvals() {
        let id = approval.approval_id.clone();
        let sending = app.approval_busy(&id);
        let enabled = ready && !sending;
        let mut card = col()
            .key(format!("approval-{id}"))
            .w_full()
            .gap(tokens::S1)
            .padding(tokens::S2)
            .radius(tokens::RADIUS_MD)
            .fill(t.card)
            .border(1.0, t.separator)
            .child(
                text(approval.tool_name.clone())
                    .font(tokens::body())
                    .wrap_anywhere()
                    .color(t.text),
            )
            .child(
                text(approval.summary.clone())
                    .font(tokens::caption())
                    .color(t.text_secondary)
                    .wrap_anywhere(),
            )
            .child(
                text(approval.reason.clone())
                    .font(tokens::caption())
                    .color(t.text_tertiary)
                    .wrap_anywhere(),
            );
        if let Some(chat_title) = approval
            .chat_id
            .as_deref()
            .and_then(|cid| app.visible_chats().iter().find(|c| c.id == cid))
            .map(|c| c.title.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            card = card.child(widgets::caption(&format!("来源会话：{chat_title}")).wrap_anywhere());
        }
        if let Some(work_title) = approval
            .work_id
            .as_deref()
            .and_then(|wid| app.visible_works().iter().find(|w| w.id == wid))
            .map(|w| w.title.as_str())
            .filter(|s| !s.trim().is_empty())
        {
            card = card.child(widgets::caption(&format!("来源 Work：{work_title}")).wrap_anywhere());
        }
        if sending {
            card = card.child(widgets::caption("正在提交审批…"));
        }
        card = card.child(
            row()
                .key("approval-actions")
                .gap(tokens::S1)
                .flex_wrap()
                .child(decision_button(&id, ReviewDecision::Approved, "批准").disabled(!enabled))
                .child(
                    decision_button(&id, ReviewDecision::ApprovedForSession, "本会话批准")
                        .disabled(!enabled),
                )
                .child(decision_button(&id, ReviewDecision::Denied, "拒绝").disabled(!enabled))
                .child(decision_button(&id, ReviewDecision::Abort, "中止").disabled(!enabled)),
        );
        list = list.child(card);
    }
    list
}

fn decision_button(approval_id: &str, decision: ReviewDecision, label: &str) -> El {
    let id = approval_id.to_string();
    let (action, tone) = match decision {
        ReviewDecision::Approved => ("approve", widgets::Tone::Secondary),
        ReviewDecision::ApprovedForSession => ("approve-session", widgets::Tone::Secondary),
        ReviewDecision::Denied => ("deny", widgets::Tone::Ghost),
        ReviewDecision::Abort => ("abort", widgets::Tone::Ghost),
    };
    widgets::button(label, tone, move |root: &mut Root| {
        let idem = root.app.next_idempotency_key();
        adapter::dispatch(
            root,
            Command::ResolveApproval {
                approval_id: id.clone(),
                req: ResolveApprovalRequest {
                    decision,
                    resolved_by: Some("desktop".into()),
                },
                idem,
            },
        );
    })
    .key(format!("approval-{approval_id}-{action}"))
}

fn short_sha(sha: Option<&str>) -> String {
    sha.map(|s| s.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "—".into())
}
