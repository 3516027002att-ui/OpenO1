//! Diff display and checkpoint-bound rollback.
use super::{receipts, review};
use crate::app::{Command, RightTab};
use crate::ui::{Root, adapter, icons, kit, motion, tokens, widgets, workdesk};
use rune::{El, col, el, row, text};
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

pub(super) fn view(root: &Root) -> El {
    let t = tokens::tokens();
    let view = &root.app.works;
    let rollback_generation = view.rollback_generation();
    let selection = view.selection_generation();
    let online = workdesk::online(root);
    let mut pane = super::scroll("diff-tab");
    let Some(id) = view.selected.clone() else {
        let mut empty = col().w_full().items_center().pt(56.0).gap(10.0)
            .child(icons::icon("changes", 26.0, t.accent))
            .child(text("文件更改").font(tokens::section()).color(t.text))
            .child(widgets::caption("选择一项任务，查看它修改的文件。").wrap());
        if !root.app.visible_works().is_empty() {
            empty = empty.child(widgets::button(
                "查看任务列表", widgets::Tone::Secondary, |root| {
                    root.ui.workspace.list_for = Some(root.app.works.selection_generation());
                    root.app.nav.right_tab = RightTab::Work;
                }));
        }
        return pane.child(empty);
    };
    let title = root
        .app
        .selected_work()
        .map_or("任务更改", |work| &work.title);
    let mut header = row()
        .w_full()
        .items_center()
        .gap(8.0)
        .child(icons::button(
            "chevron-left",
            if workdesk::in_conversation(root) {
                "返回任务列表"
            } else {
                "返回任务对话"
            },
            move |root| {
                if selection == root.app.works.selection_generation() {
                    root.ui.workspace.list_for =
                        workdesk::in_conversation(root).then_some(selection);
                    root.app.nav.right_tab = RightTab::Work;
                }
            },
        ))
        .child(
            text(title)
                .font(tokens::section())
                .color(t.text)
                .truncate()
                .min_w(0.0)
                .grow(1.0),
        );
    if online && !root.app.work_busy(&id) && view.conflict.is_none() {
        let target = id.clone();
        header = header.child(
            icons::button("refresh-cw", "刷新文件更改", move |root| {
                if rollback_generation == root.app.works.rollback_generation()
                    && selection == root.app.works.selection_generation()
                    && root.app.works.selected.as_ref() == Some(&target)
                {
                    if root.app.works.detail_failed {
                        adapter::dispatch(
                            root,
                            Command::LoadWork {
                                work_id: target.clone(),
                            },
                        );
                    }
                    adapter::dispatch(
                        root,
                        Command::LoadDiff {
                            work_id: target.clone(),
                        },
                    );
                }
            })
            .disabled(view.diff_loading),
        );
    }
    pane = receipts::details(pane.child(header), root);
    if !online {
        pane = pane.child(workdesk::connection(root));
    }
    if view.detail_failed {
        pane = pane.child(widgets::caption("任务详情加载失败，请刷新后核对。").wrap());
    }
    if view.diff_loading {
        return pane.child(motion::status_text(widgets::caption("正在读取文件更改…")));
    }
    if let Some(error) = &view.diff_error
        && !root.app.selected_work().is_some_and(|work| {
            view.rollback_notices(work)
                .any(|notice| notice.message() == error.as_str())
        })
    {
        pane = pane.child(motion::failure_feedback(widgets::banner(
            error,
            widgets::Tone::Danger,
        )));
    }
    if root.app.work_busy(&id) {
        pane = pane.child(widgets::caption("正在处理任务操作…"));
    }
    let Some(diff) = view.diff.as_ref().filter(|diff| diff.work_id == id) else {
        return pane;
    };
    pane = review::diff(pane, root);
    if diff.files.is_empty() {
        return pane.child(widgets::empty_state(
            "尚无文件更改",
            "任务产生的文件差异会保留在这里。",
        ));
    }
    let allow_rollback = online && root.app.can_rollback_work(&diff.work_id);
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
            format!(
                "{view_only} 个文件缺少可靠的回滚依据，仅可查看。可回滚其余 {} 个合格文件或逐个勾选。",
                eligible_paths.len()
            )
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
                text("部分文件在任务结束后有新改动，已暂停回滚。")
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
                    "刷新文件更改",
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
            .key(format!("diff-file-title-{rel_path}"))
            .w_full()
            .flex_wrap()
            .gap(tokens::S1)
            .items_center()
            .child(
                el().role("button")
                    .label(if collapsed {
                        "展开文件差异"
                    } else {
                        "折叠文件差异"
                    })
                    .expanded(!collapsed)
                    .focusable(true)
                    .w(20.0)
                    .h(20.0)
                    .center()
                    .radius(tokens::RADIUS_SM)
                    .press(t.press_overlay)
                    .child(icons::icon(
                        if collapsed {
                            "chevron-right"
                        } else {
                            "chevron-down"
                        },
                        14.0,
                        t.text_tertiary,
                    ))
                    .on_press(move |root: &mut Root| {
                        if selection != root.app.works.selection_generation() {
                            return;
                        }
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
                    .border(1.0, t.separator)
                    .fill(if checked { t.accent_soft } else { t.bg })
                    .child(if checked {
                        icons::icon("check", 14.0, t.accent_text)
                    } else {
                        el()
                    })
                    .on_press(move |root: &mut Root| {
                        if rollback_generation != root.app.works.rollback_generation()
                            || selection != root.app.works.selection_generation()
                        {
                            return;
                        }
                        if !root.ui.selected_diff_files.remove(&select_path) {
                            root.ui.selected_diff_files.insert(select_path.clone());
                        }
                    }),
            );
        }
        title = title
            .child(
                text(rel_path.clone())
                    .key(format!("diff-file-path-{rel_path}"))
                    .font(tokens::mono())
                    .color(t.text)
                    .wrap_anywhere()
                    .min_w(100.0)
                    .grow(1.0),
            )
            .child(
                text(format!("+{} −{}", file.additions, file.deletions))
                    .key(format!("diff-file-counts-{rel_path}"))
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
                .key(format!("diff-file-rollback-{rel_path}")),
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
                        if selection == root.app.works.selection_generation() {
                            root.ui.expanded_diffs.insert(exp_path.clone());
                        }
                    },
                ));
            }
        }
        pane = pane.child(card);
    }

    pane
}

fn short_sha(sha: Option<&str>) -> String {
    sha.map(|s| s.chars().take(8).collect::<String>())
        .unwrap_or_else(|| "—".into())
}
