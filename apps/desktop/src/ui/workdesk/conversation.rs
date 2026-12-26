//! A Work is a document in its own right. The inspector is optional and
//! owns the execution details, approvals, files and command console.
mod activity;
mod history;
pub(super) use history::History;
pub(in crate::ui) use history::poll;

use super::{Root, WorkRecord, WorkStatus, online, status_color, status_label, tier_name};
use crate::api::dto::WorkHistoryKind as Kind;
use crate::app::{Command, RightTab};
use crate::ui::{
    adapter, annotations, composer, icons, kit, motion, right_panel, shell, tokens, widgets,
};
use rune::{El, ScrollSpec, col, el, row, text};

pub(in crate::ui) const SCROLL: &str = "work-conversation-scroll";

pub(in crate::ui) fn source<'a>(
    root: &'a Root,
    work: &WorkRecord,
    suffix: &str,
) -> Option<&'a str> {
    let live = &root.app.works.transcript;
    if suffix == "/stream" {
        return (history::latest(root) && live.belongs(work) && !live.message.is_empty())
            .then_some(live.message.as_str());
    }
    let seq: u64 = suffix.strip_prefix("/message/")?.parse().ok()?;
    let events = history::events(root);
    let idx = events.binary_search_by_key(&seq, |e| e.seq).ok()?;
    match &events[idx].kind {
        Kind::AgentMessage { message } => Some(message.as_str()),
        _ => None,
    }
}

pub(in crate::ui) fn central_node(root: &Root, node: &str) -> bool {
    if !super::in_conversation(root) {
        return false;
    }
    let Some(work) = root.app.selected_work() else {
        return false;
    };
    let Some(suffix) = node
        .strip_prefix("work:")
        .and_then(|n| n.strip_prefix(&work.id))
    else {
        return false;
    };
    if suffix.is_empty() {
        return history::latest(root) && summary(work).is_some();
    }
    source(root, work, suffix).is_some()
}

fn summary(work: &WorkRecord) -> Option<&str> {
    if matches!(
        work.status,
        WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval
    ) {
        return None;
    }
    work.summary
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn instruction(key: &str, width: f32, body: El) -> El {
    let t = tokens::tokens();
    row().key(key).w_full().min_w(0.0).justify_end().child(
        col()
            .max_w(width * 0.78)
            .min_w(0.0)
            .px(16.0)
            .py(10.0)
            .gap(6.0)
            .radius(20.0)
            .fill(t.bg.mix(t.text, 0.055))
            .child(body),
    )
}

fn answer(work: &WorkRecord, suffix: &str, message: &str, width: f32, live: bool) -> El {
    let key = format!("work:{}{suffix}", work.id);
    annotations::selectable(
        col()
            .key(key.clone())
            .w_full()
            .min_w(0.0)
            .child(kit::markdown_block(&key, message, width, live, live)),
        key,
        Some(work.id.clone()),
    )
}

fn sent(
    column: El,
    work: &WorkRecord,
    width: f32,
    entry: &crate::app::work::injection::Accepted,
) -> El {
    let attempt = &entry.attempt;
    if attempt.parent != work.parent_chat_id || attempt.project != work.project_id {
        return column;
    }
    let key = format!("sent-{}-{}", work.id, entry.operation);
    let req = &attempt.request;
    let mut body = col().min_w(0.0).gap(5.0);
    if !req.message.is_empty() {
        body = body.child(annotations::work_instruction(&key, &req.message));
    }
    if !req.artifact_ids.is_empty() {
        body = body.child(widgets::caption(&format!(
            "{} 个附件",
            req.artifact_ids.len()
        )));
    }
    column.child(instruction(&key, width, body))
}

fn timeline(mut column: El, root: &Root, work: &WorkRecord, width: f32) -> El {
    let latest = history::latest(root);
    let earliest = history::earliest(root);
    let events = history::events(root);
    let final_text = latest.then(|| summary(work)).flatten();
    let mut final_shown = false;
    if earliest && !work.prompt.trim().is_empty() {
        column = column.child(instruction(
            "task-instruction",
            width,
            annotations::work_prompt(work),
        ));
    }
    if let Some(nav) = history::pager(root) {
        column = column.child(nav);
    }
    // Live thinking belongs near the current reply, even when this page
    // starts with messages from a previous execution of the same task.
    let mut thinking = latest.then(|| activity::thinking(root, work)).flatten();
    // Only accepted local instructions have text. Partition them by wall
    // time within this page. Don't assign a global delivery receipt to one
    // specific instruction, since it may have come from another client.
    let accepted = root.app.works.injections.sent(work);
    let start = if earliest {
        0
    } else {
        accepted.partition_point(|e| events.first().is_some_and(|first| e.at < first.ts_ms))
    };
    let mut next = start;
    let mut group = 0;
    let last_message = events
        .iter()
        .rposition(|e| matches!(e.kind, Kind::AgentMessage { .. }));
    for (i, entry) in events.iter().enumerate() {
        if accepted.get(next).is_some_and(|s| s.at <= entry.ts_ms) {
            column = activity::append(column, root, &events[group..i]);
            group = i;
            while let Some(s) = accepted.get(next).filter(|s| s.at <= entry.ts_ms) {
                column = sent(column, work, width, s);
                next += 1;
            }
        }
        if let Kind::AgentMessage { message } = &entry.kind {
            column = activity::append(column, root, &events[group..i]);
            group = i + 1;
            if Some(i) == last_message && final_text == Some(message.trim()) {
                final_shown = true;
                if let Some(disclosure) = thinking.take() {
                    column = column.child(disclosure);
                }
                column = column.child(answer(work, "", message, width, false));
            } else {
                column = column.child(answer(
                    work,
                    &format!("/message/{}", entry.seq),
                    message,
                    width,
                    false,
                ));
            }
        }
    }
    column = activity::append(column, root, &events[group..]);
    if !latest {
        return column;
    }
    for s in &accepted[next..] {
        column = sent(column, work, width, s);
    }
    let view = &root.app.works;
    if !history::supported(root) && !view.tool_receipts.is_empty() {
        column = column.child(
            widgets::button(
                &format!("查看最近 {} 次工具调用", view.tool_receipts.len()),
                widgets::Tone::Ghost,
                |r| shell::show_panel(r, RightTab::Work),
            )
            .self_start(),
        );
    }
    if let Some(disclosure) = thinking {
        column = column.child(disclosure);
    }
    let live = &view.transcript;
    if live.belongs(work)
        && live.streaming
        && !live.message.trim().is_empty()
        && matches!(
            work.status,
            WorkStatus::Running | WorkStatus::WaitingApproval
        )
    {
        column = column.child(answer(work, "/stream", &live.message, width, true));
    }
    if !final_shown && let Some(body) = final_text {
        column = column.child(answer(work, "", body, width, false));
    }
    if let Some(reason) = work
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|v| !v.is_empty() && Some(*v) != final_text)
    {
        column = column.child(motion::failure_feedback(widgets::banner(
            reason,
            widgets::Tone::Danger,
        )));
    }
    column
}

fn status(root: &Root, work: &WorkRecord, width: f32) -> El {
    let t = tokens::tokens();
    let selected = root.app.works.selection_generation();
    let display_status = super::display_status(root, work);
    let active = matches!(display_status, WorkStatus::Running | WorkStatus::Queued);
    let phase = super::phase_label(&work.phase);
    let label = status_label(display_status, work);
    let mut line = row()
        .key("work-state-line")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .child(
            el().size(6.0, 6.0)
                .radius(3.0)
                .fill(status_color(display_status)),
        )
        .child(motion::status_text(
            text(label)
                .key(format!("task-state-{label}"))
                .font(tokens::caption())
                .color(status_color(display_status)),
        ));
    if active && !phase.is_empty() && phase != label && !phase.contains('_') {
        line = line.child(widgets::caption(phase).min_w(0.0).shrink().truncate());
    } else if !active
        && let Some(ms) = work
            .finished_at_ms
            .and_then(|end| end.checked_sub(work.created_at_ms))
            .filter(|n| *n >= 1000)
    {
        line = line.child(widgets::caption(&format!("用时 {}", activity::elapsed(ms))));
    }
    line = line
        .child(widgets::caption(tier_name(work.execution_tier)).color(t.text_tertiary))
        .child(el().grow(1.0));
    if let Some(button) = super::permissions::task_control(root, work, width) {
        line = line.child(button);
    }
    if !history::latest(root) || history::detached(root) {
        line = line.child(history::return_to_end(root));
    }
    line.child(
        icons::button("layers", "查看任务详情", move |root| {
            if selected == root.app.works.selection_generation() {
                root.ui.workspace.list_for = None;
                shell::show_panel(root, RightTab::Work);
            }
        })
        .key("task-inspect"),
    )
}

fn retry(root: &mut Root) {
    if let Some(work_id) = root.app.works.selected.clone()
        && online(root)
    {
        adapter::dispatch(root, Command::LoadWork { work_id });
    }
}

fn unavailable(root: &Root) -> El {
    let view = &root.app.works;
    let label = if view.detail_too_large.is_some() {
        "任务详情过大，暂时无法完整打开。"
    } else if !online(root) {
        "连接恢复后可重新打开任务。"
    } else if view.detail_loading {
        "正在打开任务…"
    } else {
        "无法读取此任务，请重试或返回任务列表。"
    };
    let mut pane = col()
        .w_full()
        .grow(1.0)
        .center()
        .gap(12.0)
        .child(widgets::caption(label).wrap());
    if !view.detail_loading {
        pane = pane
            .child(widgets::button("重试", widgets::Tone::Secondary, retry).disabled(!online(root)))
            .child(widgets::button_tx(
                "返回任务列表",
                widgets::Tone::Ghost,
                shell::new_work,
            ));
    }
    pane
}

pub(super) fn view(root: &Root, width: f32, height: f32) -> El {
    let Some(work) = root.app.selected_work() else {
        return unavailable(root);
    };
    let app = &root.app;
    let selection = app.works.selection_generation();
    let measure = tokens::column_width(width);
    let mut body = col()
        .key(format!("task-content-{selection}"))
        .w(measure)
        .min_w(0.0)
        .pt(24.0)
        .pb(20.0)
        .gap(14.0)
        .items_start();
    body = timeline(body, root, work, measure);
    let stream = col()
        .key(SCROLL)
        .w_full()
        .min_w(0.0)
        .min_h(0.0)
        .grow(1.0)
        .items_center()
        .scroll(ScrollSpec {
            stick_bottom: history::latest(root) && !history::selecting(root),
        })
        .on_scroll_tail_gap_if(96.0, move |root: &mut Root, far| {
            history::set_detached(root, selection, far)
        })
        .child(body);
    let mut bottom = col()
        .key("task-compose-area")
        .w(measure)
        .min_w(0.0)
        .max_h((height * 0.52).max(162.0))
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .gap(5.0)
        .child(status(root, work, measure));
    if online(root) && app.works.detail_failed {
        bottom = bottom.child(widgets::button(
            "任务详情同步失败，重试",
            widgets::Tone::Secondary,
            retry,
        ));
    }
    bottom = right_panel::detail::controls(bottom, root, work);
    let draft = &app.works.injections.active;
    let has_draft = app.injection_sending()
        || !root.ui.inject_message.text.is_empty()
        || !draft.uploads.is_empty()
        || !draft.files.is_empty()
        || !draft.annotations.is_empty()
        || draft.error.is_some();
    if app.injection_target(selection) && (work.status == WorkStatus::Running || has_draft) {
        bottom = bottom.child(right_panel::injection::view(root, work, selection));
    } else if matches!(
        work.status,
        WorkStatus::Completed | WorkStatus::Cancelled | WorkStatus::Failed
    ) {
        bottom = bottom.child(
            widgets::button_tx("新建任务", widgets::Tone::Secondary, shell::new_work)
                .key("work-next-task")
                .self_start(),
        );
    }
    if let Some(usage) = composer::work_usage(root, work) {
        bottom = bottom.child(usage);
    }
    col()
        .key(format!("work-conversation-{selection}"))
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .pb(12.0)
        .child(stream)
        .child(bottom)
}
