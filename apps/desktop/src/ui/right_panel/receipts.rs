//! Delayed and partial receipts are scoped to the originating Work.

use rune::El;

use crate::api::dto::{RollbackConflict, RollbackStopReason, WorkRecord, WorkRollbackOutcome};
use crate::app::{ConnPhase, RightTab};
use crate::ui::{Root, widgets};

pub(super) fn summary(mut detail: El, root: &Root, row: &WorkRecord) -> El {
    let mut notices = root.app.works.rollback_notices(row);
    let Some(first) = notices.next() else {
        return detail;
    };
    let selection = root.app.works.selection_generation();
    detail = detail.child(widgets::caption(first.message()).wrap());
    detail.child(
        widgets::button("查看回滚记录", widgets::Tone::Secondary, move |root| {
            if selection == root.app.works.selection_generation() {
                crate::ui::shell::show_panel(root, RightTab::Diff);
            }
        })
        .key("open-rollback-records"),
    )
}

fn actions(
    mut pane: El,
    restored: &[String],
    deleted: &[String],
    forced: &[RollbackConflict],
) -> El {
    for (label, paths) in [("已恢复", restored), ("已删除", deleted)] {
        for path in paths {
            pane = pane.child(widgets::caption(&format!("{label} · {path}")).wrap_anywhere());
        }
    }
    for conflict in forced {
        pane = pane.child(
            widgets::caption(&format!("已强制覆盖 · {}", conflict.rel_path)).wrap_anywhere(),
        );
    }
    pane
}

fn paths(pane: El, result: &WorkRollbackOutcome) -> El {
    let mut pane = actions(
        pane,
        &result.restored_files,
        &result.deleted_files,
        &result.forced_conflicts,
    );
    for path in &result.skipped_already_clean {
        pane =
            pane.child(widgets::caption(&format!("原本已还原，已跳过 · {path}")).wrap_anywhere());
    }
    pane
}

pub(super) fn details(mut pane: El, root: &Root) -> El {
    let view = &root.app.works;
    let mut uncertain = false;
    if let Some(work) = root.app.selected_work() {
        for notice in view.rollback_notices(work) {
            pane = pane
                .child(widgets::section_title(&format!(
                    "回滚记录 · #{}",
                    notice.seq
                )))
                .child(widgets::caption(notice.message()).wrap());
            if let Some(result) = &notice.outcome {
                pane = paths(pane, result);
            } else if let Some(receipt) = notice.partial() {
                let partial = &receipt.partial;
                let reason = match partial.reason {
                    RollbackStopReason::Conflict => "文件在回滚期间发生变化",
                    RollbackStopReason::Io => "文件读写或检查失败",
                    RollbackStopReason::Fingerprint => "无法生成工作区指纹",
                };
                pane = pane.child(widgets::caption(reason).wrap());
                if let Some(path) = &partial.failed_path {
                    pane =
                        pane.child(widgets::caption(&format!("中止位置 · {path}")).wrap_anywhere());
                }
                pane =
                    pane.child(widgets::caption("以下操作曾执行成功，当前内容需重新核对。").wrap());
                pane = actions(
                    pane,
                    &partial.restored_files,
                    &partial.deleted_files,
                    &partial.forced_conflicts,
                );
                for path in &receipt.unconfirmed {
                    pane = pane
                        .child(widgets::caption(&format!("无写入回执 · {path}")).wrap_anywhere());
                }
            } else {
                let mut submitted: Vec<_> = notice.paths.iter().collect();
                submitted.sort_unstable();
                for path in submitted {
                    pane =
                        pane.child(widgets::caption(&format!("请求范围 · {path}")).wrap_anywhere());
                }
            }
            uncertain |= notice.uncertain();
        }
        if uncertain
            && view.diff.is_some()
            && view.diff_error.is_none()
            && !view.diff_loading
            && root.app.conn.phase == ConnPhase::Ready
            && root.app.conn.resync_pending.is_none()
            && !root.app.work_busy(&work.id)
        {
            let generation = view.rollback_generation();
            let id = work.id.clone();
            pane = pane.child(
                widgets::button(
                    "我已核对结果不明的文件",
                    widgets::Tone::Secondary,
                    move |root| {
                        if root.app.nav.right_tab == RightTab::Diff
                            && root.app.conn.phase == ConnPhase::Ready
                            && root.app.conn.resync_pending.is_none()
                            && !root.app.work_busy(&id)
                        {
                            root.app.works.verify_uncertain_rollback(generation, &id);
                        }
                    },
                )
                .key("verify-uncertain-rollback"),
            );
        }
    }
    if let Some(result) = &view.last_rollback {
        pane = pane.child(widgets::section_title("上次回滚结果"));
        pane = paths(pane, result);
        pane = pane.child(
            widgets::caption("下方保留检查点的历史变更，已还原的文件也可能出现在其中。").wrap(),
        );
    }
    pane
}
