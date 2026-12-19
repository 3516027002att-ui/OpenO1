//! Review only the inspected checkpoint. The confirmation does not submit a write.

use rune::El;

use crate::api::dto::{WorkRecord, WorkStatus};
use crate::app::{Command, RightTab};
use crate::ui::{Root, adapter, widgets};

pub(super) fn work(mut detail: El, root: &Root, row: &WorkRecord) -> El {
    let view = &root.app.works;
    if row.checkpoint_unsynced() {
        detail = detail.child(
            widgets::caption("检查点尚未同步到任务记录。请核对磁盘文件和 Diff 的实际版本。").wrap(),
        );
    }
    if !view.review_required(row) {
        return detail;
    }
    let text = if row.review_checkpoint_unavailable() {
        "无法确认最终检查点。请核对任务记录和当前文件，暂时无法恢复或回滚。"
    } else if view.acknowledged(row) {
        "已核对当前检查点。重新加载或切换任务后需再次确认。"
    } else if row.rollback_review_required() {
        "上次回滚中断。请在 Diff 中核对任务记录和当前磁盘文件，再决定下一步。"
    } else {
        "工作区可能已有部分改动。请在 Diff 中核对文件并确认，再决定是否恢复或回滚。"
    };
    let selection = view.selection_generation();
    let id = row.id.clone();
    detail.child(widgets::caption(text).wrap()).child(
        widgets::button(
            "查看工作区 Diff",
            widgets::Tone::Secondary,
            move |root| {
                if selection != root.app.works.selection_generation()
                    || !root.app.selected_work().is_some_and(|work| work.id == id)
                {
                    return;
                }
                root.app.nav.right_tab = RightTab::Diff;
                if root.app.works.diff.is_none() && !root.app.works.diff_loading {
                    adapter::dispatch(
                        root,
                        Command::LoadDiff {
                            work_id: id.clone(),
                        },
                    );
                }
            },
        )
        .key("open-work-review"),
    )
}

pub(super) fn diff(mut pane: El, root: &Root) -> El {
    let view = &root.app.works;
    let (Some(work), Some(diff)) = (root.app.selected_work(), view.diff.as_ref()) else {
        return pane;
    };
    if !view.review_required(work) {
        return pane;
    }
    pane = pane.child(widgets::section_title("工作区审阅"));
    if let Some(reason) = work.error_message.as_deref().or(work.summary.as_deref()) {
        pane = pane.child(widgets::caption(reason).wrap_anywhere());
    }
    if work.checkpoint_unsynced() {
        pane =
            pane.child(widgets::caption("检查点未同步到任务记录，请检查磁盘上的实际文件。").wrap());
    }
    if let Some(seq) = diff.checkpoint_seq {
        pane = pane.child(widgets::caption(&format!("Diff 检查点 #{seq}")).wrap_anywhere());
    }
    if let Some(digest) = diff.checkpoint_sha256.as_deref() {
        pane = pane.child(
            widgets::mono(digest)
                .key("work-review-digest")
                .wrap_anywhere(),
        );
    }
    if work.review_checkpoint_unavailable() {
        return pane.child(
            widgets::caption("无法确认最终检查点。下方历史变更可能已过期，无法据此恢复或回滚。")
                .wrap(),
        );
    }
    let resumable = matches!(
        work.status,
        WorkStatus::Paused | WorkStatus::InterruptedResumable
    );
    if view.acknowledged(work) {
        let text = if resumable {
            "已确认当前检查点。可在 Work 里恢复，或在此选择回滚。"
        } else {
            "已确认当前检查点。可在下方选择允许回滚的文件。"
        };
        return pane.child(widgets::caption(text).wrap());
    }
    if let Some(shown) = root.app.review_candidate() {
        let generation = view.rollback_generation();
        let text = if resumable {
            "请逐项核对下方历史变更和当前磁盘文件。确认后仍需单独选择恢复或回滚。"
        } else {
            "请逐项核对下方历史变更和当前磁盘文件。确认后仍需单独选择回滚。"
        };
        return pane.child(widgets::caption(text).wrap()).child(
            widgets::button(
                "我已核对工作区和 Diff",
                widgets::Tone::Secondary,
                move |root| {
                    if root.app.nav.right_tab == RightTab::Diff {
                        root.app.acknowledge_workspace(generation, &shown);
                    }
                },
            )
            .key("acknowledge-work-review"),
        );
    }
    pane.child(
        widgets::caption("当前状态或检查点信息不足，暂时无法确认。请等待同步完成后重新加载 Diff。")
            .wrap(),
    )
}
