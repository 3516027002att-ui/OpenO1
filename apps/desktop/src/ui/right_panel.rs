//! Right panel: Work tracking, Diff review with CAS rollback, approvals queue.

use rune::{El, col, el, row, text};

use crate::api::dto::{
    BudgetMode, OrchestrationProfileKind, ResolveApprovalRequest, ReviewDecision, WorkStatus,
};
use crate::app::work::writes::Change;
use crate::app::{Command, ConnPhase, RightTab};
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
            widgets::chip(label, root.app.nav.right_tab == tab, move |root| {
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

    let selection = root.app.works.selection_generation();
    if root.app.works.loading {
        list = list.child(widgets::caption("正在加载 Work…"));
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
        return list.child(widgets::empty_state(
            "暂无 Work",
            "在对话中让 Agent 拉起后台任务",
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
                        .child(
                            text(format!("{} · {}", status_label(work.status), work.phase))
                                .font(tokens::caption())
                                .color(t.text_tertiary)
                                .truncate(),
                        ),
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
                        || !root.app.visible_works().iter().any(|w| w.id == id && root.app.work_in_scope(w))
                    {
                        return;
                    }
                    if root.app.works.selected.as_ref() != Some(&id) {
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
            .child(widgets::kv("阶段", &work.phase))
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
            detail = detail.child(widgets::caption(error).wrap());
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
            for (change, label) in [(Change::Cancel, "已核对取消"), (resume, "已核对恢复")] {
                if let Some(review) = root.app.change_review(&id, &change) {
                    let target = id.clone();
                    detail = detail.child(
                        widgets::retry_review(label, review, move |root, shown| {
                            root.app.acknowledge_change(&target, &change, shown);
                        })
                        .key(format!("review-change-{selection}")),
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
            view.rollback_notices(work).any(|notice| notice.message() == error.as_str())
        })
    {
        pane = pane.child(widgets::caption(error).wrap_anywhere());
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
    let view_only = diff
        .files
        .iter()
        .filter(|file| !file.rollback_eligible || view.rollback_blocked(diff, &file.rel_path))
        .count();
    if diff.checkpoint_seq.is_none() && !diff.files.is_empty() {
        pane = pane.child(widgets::caption("缺少检查点版本，仅可查看变更").wrap());
    } else if view_only > 0 {
        let explanation = if view_only < diff.files.len() && normal {
            format!("{view_only} 个文件缺少可靠的回滚依据，仅可查看。其余文件可逐个回滚。")
        } else {
            format!("{view_only} 个文件缺少可靠的回滚依据，仅可查看变更。")
        };
        pane = pane.child(widgets::caption(&explanation).wrap());
    }
    let mut header = row().key("diff-summary").w_full().gap(tokens::S2).items_center().child(
        text(format!(
            "{} 个文件 · +{} −{}",
            diff.files.len(),
            diff.total_additions,
            diff.total_deletions
        ))
        .font(tokens::caption())
        .color(t.text_secondary)
        .min_w(0.0)
        .wrap_anywhere()
        .grow(1.0),
    );
    if normal && view_only == 0 {
        let work_id = diff.work_id.clone();
        header = header.child(widgets::button(
            "全部回滚",
            widgets::Tone::Secondary,
            move |root| {
                submit_rollback(root, &work_id, rollback_generation, None);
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
        pane = pane.child(panel);
    }

    for file in &diff.files {
        let rel_path = file.rel_path.clone();
        let work_id = diff.work_id.clone();
        let mut title = row()
            .key("diff-file-title")
            .w_full()
            .flex_wrap()
            .gap(tokens::S2)
            .items_center()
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
        pane = pane.child(
            col()
                .key(format!("diff-{rel_path}"))
                .w_full()
                .gap(tokens::S1)
                .padding(tokens::S2)
                .radius(tokens::RADIUS_SM)
                .fill(t.card)
                .child(title)
                .child(kit::unified_diff(kit::neutral_kit(), &file.unified_diff)),
        );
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
        if let Some(chat_id) = &approval.chat_id {
            card = card.child(widgets::caption(&format!("会话 {chat_id}")).wrap_anywhere());
        }
        if let Some(work_id) = &approval.work_id {
            card = card.child(widgets::caption(&format!("Work {work_id}")).wrap_anywhere());
        }
        if approval.work_id.as_ref() != Some(&approval.scope_id) {
            card = card
                .child(widgets::caption(&format!("作用域 {}", approval.scope_id)).wrap_anywhere());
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
