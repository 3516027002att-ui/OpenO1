//! A Work is a document in its own right. The inspector is optional and
//! owns the execution details, approvals, files and command console.
mod activity;
mod history;
pub(super) use history::History;
pub(in crate::ui) use history::poll;

use super::{Root, WorkRecord, WorkStatus, online, status_color, status_label, tier_name};
use crate::api::dto::{WorkHistoryKind as Kind, WorkInjectionRecord, WorkInjectionState};
use crate::app::{Command, RightTab};
use crate::ui::{
    adapter, annotations, composer, icons, kit, message, motion, right_panel, shell, tokens,
    widgets,
};
use rune::{El, ScrollSpec, col, el, row, text};

pub(in crate::ui) const SCROLL: &str = "work-conversation-scroll";
pub(in crate::ui) const PANEL_SCROLL: &str = "work-panel-conversation-scroll";

pub(in crate::ui) fn scroll_key(root: &Root) -> &'static str {
    if super::in_panel_conversation(root) {
        PANEL_SCROLL
    } else {
        SCROLL
    }
}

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
        Kind::AgentMessage { message, .. } => Some(message.as_str()),
        _ => None,
    }
}

pub(in crate::ui) fn central_node(root: &Root, node: &str) -> bool {
    super::in_conversation(root) && matches_node(root, node)
}

pub(in crate::ui) fn panel_node(root: &Root, node: &str) -> bool {
    super::in_panel_conversation(root) && matches_node(root, node)
}

fn matches_node(root: &Root, node: &str) -> bool {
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
    if source(root, work, suffix).is_some() {
        return true;
    }
    if let Some(worker_id) = suffix
        .strip_prefix('/')
        .filter(|s| !s.is_empty() && !s.contains('/'))
        && !suffix.starts_with("/message/")
        && suffix != "/stream"
        && root.ui.workspace.meta_for == Some(root.app.works.selection_generation())
    {
        return root
            .app
            .works
            .workers
            .get(worker_id)
            .is_some_and(|w| w.summary.as_deref().is_some_and(|s| !s.trim().is_empty()));
    }
    false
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

fn injection_state_label(state: WorkInjectionState) -> &'static str {
    match state {
        WorkInjectionState::Queued => "补充指令 · 排队中",
        WorkInjectionState::InContext => "补充指令 · 已入上下文",
        WorkInjectionState::Delivered => "补充指令 · 已送达",
        WorkInjectionState::Cancelled => "补充指令 · 已取消",
    }
}

fn sent(
    column: El,
    work: &WorkRecord,
    width: f32,
    entry: &crate::app::work::injection::Accepted,
    state: Option<WorkInjectionState>,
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
    if let Some(state) = state {
        body = body.child(widgets::caption(injection_state_label(state)));
    }
    column.child(instruction(&key, width, body))
}

fn remote_injection(
    column: El,
    root: &Root,
    work: &WorkRecord,
    width: f32,
    entry: &WorkInjectionRecord,
) -> El {
    let selection = root.app.works.selection_generation();
    let key = format!("remote-inj-{}-{}", work.id, entry.id);
    let mut body = col().min_w(0.0).gap(5.0);
    let msg = entry.message.trim();
    if !msg.is_empty() {
        const PREVIEW_CHARS: usize = 1200;
        let expanded = history::injection_expanded(root, &entry.id);
        let cut = (!expanded)
            .then(|| msg.char_indices().nth(PREVIEW_CHARS).map(|(idx, _)| idx))
            .flatten();
        let shown = match cut {
            Some(end) => format!("{}…", &msg[..end]),
            None => msg.to_owned(),
        };
        body = body.child(annotations::work_instruction(&key, &shown));
        if cut.is_some() || expanded {
            let iid = entry.id.clone();
            body = body.child(
                widgets::button(
                    if expanded { "收起全文" } else { "展开全文" },
                    widgets::Tone::Ghost,
                    move |root| history::toggle_injection(root, selection, iid.clone()),
                )
                .self_start(),
            );
        }
    }
    let att_count = entry.artifact_ids.len() + entry.external_ref_ids.len();
    if att_count > 0 {
        body = body.child(widgets::caption(&format!("{att_count} 个附件")));
    }
    body = body.child(widgets::caption(injection_state_label(entry.state)));
    column.child(instruction(&key, width, body))
}

enum TimelineInjection<'a> {
    Local(&'a crate::app::work::injection::Accepted, Option<WorkInjectionState>),
    Remote(&'a WorkInjectionRecord),
}

impl TimelineInjection<'_> {
    fn at(&self) -> u64 {
        match self {
            Self::Local(entry, _) => entry.at,
            Self::Remote(entry) => entry.created_at_ms,
        }
    }
}

fn worked_ms(work: &WorkRecord) -> Option<u64> {
    if work.status != WorkStatus::Completed {
        return None;
    }
    work.result
        .as_ref()
        .and_then(|r| r.get("worked_ms"))
        .and_then(serde_json::Value::as_u64)
        .or_else(|| {
            work.finished_at_ms
                .and_then(|end| end.checked_sub(work.created_at_ms))
        })
}

fn worked_label(ms: u64) -> El {
    let t = tokens::tokens();
    text(format!("已工作 {}", activity::elapsed(ms)))
        .key("work-worked-elapsed")
        .font(tokens::tabular(tokens::caption()))
        .color(t.text_tertiary)
}

fn timeline(mut column: El, root: &Root, work: &WorkRecord, width: f32) -> El {
    let latest = history::latest(root);
    let earliest = history::earliest(root);
    let events = history::events(root);
    let final_text = latest.then(|| summary(work)).flatten();
    let worked = latest.then(|| worked_ms(work)).flatten();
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
    let mut thinking = latest.then(|| activity::thinking(root, work, worked)).flatten();
    let worked_in_thinking = thinking.is_some();
    // Merge locally accepted injections with persisted rows from SQLite
    // (including Chat `steer_work` calls). Match one-to-one so a message sent
    // from this client keeps its local attachments and gains its server status.
    let accepted = root.app.works.injections.sent(work);
    let remote = history::injections(root);
    let mut used_remote = vec![false; remote.len()];
    let mut merged: Vec<TimelineInjection<'_>> = Vec::with_capacity(accepted.len() + remote.len());
    for entry in accepted {
        let local_msg = entry.attempt.request.message.trim();
        let (local_arts, local_xrefs) = entry
            .attempt
            .request
            .artifact_ids
            .iter()
            .map(String::as_str)
            .fold(
                (std::collections::BTreeSet::new(), std::collections::BTreeSet::new()),
                |(mut arts, mut xrefs), raw| {
                    let id = raw.trim();
                    if id.starts_with("xref_") {
                        xrefs.insert(id);
                    } else if !id.is_empty() {
                        arts.insert(id);
                    }
                    (arts, xrefs)
                },
            );
        let matched = remote.iter().enumerate().find(|(idx, rec)| {
            if used_remote[*idx]
                || rec.state == WorkInjectionState::Cancelled
                || rec.message.trim() != local_msg
                || rec.created_at_ms.abs_diff(entry.at) > 60_000
            {
                return false;
            }
            let rec_arts: std::collections::BTreeSet<&str> = rec
                .artifact_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            let rec_xrefs: std::collections::BTreeSet<&str> = rec
                .external_ref_ids
                .iter()
                .map(|s| s.trim())
                .filter(|s| !s.is_empty())
                .collect();
            rec_arts == local_arts && rec_xrefs == local_xrefs
        });
        let state = matched.map(|(idx, rec)| {
            used_remote[idx] = true;
            rec.state
        });
        merged.push(TimelineInjection::Local(entry, state));
    }
    for (idx, rec) in remote.iter().enumerate() {
        if !used_remote[idx]
            && rec.state != WorkInjectionState::Cancelled
            && (!rec.message.trim().is_empty()
                || !rec.artifact_ids.is_empty()
                || !rec.external_ref_ids.is_empty())
        {
            merged.push(TimelineInjection::Remote(rec));
        }
    }
    merged.sort_by_key(TimelineInjection::at);
    let start = if earliest {
        0
    } else {
        merged.partition_point(|e| events.first().is_some_and(|first| e.at() < first.ts_ms))
    };
    let mut next = start;
    let mut group = 0;
    let last_message = events
        .iter()
        .rposition(|e| matches!(e.kind, Kind::AgentMessage { .. }));
    let emit_inj = |column: El, item: &TimelineInjection<'_>| match item {
        TimelineInjection::Local(entry, state) => sent(column, work, width, entry, *state),
        TimelineInjection::Remote(entry) => remote_injection(column, root, work, width, entry),
    };
    let last_activity_idx = events.iter().rposition(|e| {
        !matches!(e.kind, Kind::AgentMessage { .. } | Kind::Reasoning { .. })
    });
    let mut seen_answer_role = false;
    let mut answer_only_parts: Vec<&str> = Vec::new();
    let mut delivered_parts: Vec<&str> = Vec::new();
    for (i, entry) in events.iter().enumerate() {
        if merged.get(next).is_some_and(|s| s.at() <= entry.ts_ms) {
            column = activity::append(column, root, &events[group..i]);
            group = i;
            while let Some(s) = merged.get(next).filter(|s| s.at() <= entry.ts_ms) {
                column = emit_inj(column, s);
                next += 1;
            }
        }
        match &entry.kind {
            Kind::Reasoning { text } => {
                column = activity::append(column, root, &events[group..i]);
                group = i + 1;
                column = column.child(activity::persisted_reasoning(root, entry.seq, text));
            }
            Kind::AgentMessage { message, role } => {
                let is_answer = role.as_deref() == Some("answer");
                let is_milestone = role.as_deref() == Some("milestone");
                let is_final = !is_milestone
                    && Some(i) == last_message
                    && final_text == Some(message.trim());
                let is_note = !is_final
                    && !is_milestone
                    && !is_answer
                    && match role.as_deref() {
                        Some("note") => true,
                        _ => {
                            last_activity_idx.is_some_and(|ai| i < ai)
                                && openo1_protocol::is_interim_note_text(message)
                        }
                    };
                if is_note {
                    continue;
                }
                if is_answer {
                    seen_answer_role = true;
                    answer_only_parts.push(message.trim());
                    delivered_parts.push(message.trim());
                } else if seen_answer_role && !is_milestone {
                    delivered_parts.push(message.trim());
                }
                column = activity::append(column, root, &events[group..i]);
                group = i + 1;
                if is_final {
                    final_shown = true;
                    if let Some(disclosure) = thinking.take() {
                        column = column.child(disclosure);
                    } else if let Some(ms) = worked {
                        column = column.child(worked_label(ms));
                    }
                    column = column.child(answer(work, "", message, width, false));
                } else if is_milestone {
                    column = column.child(crate::ui::message::milestone_bar(
                        root,
                        format!("{}/ms-{}", work.id, entry.seq),
                        message,
                    ));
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
            _ => {}
        }
    }
    column = activity::append(column, root, &events[group..]);
    if !final_shown
        && seen_answer_role
        && let Some(body) = final_text
        && (answer_only_parts.join("\n\n") == body || delivered_parts.join("\n\n") == body)
    {
        final_shown = true;
    }
    if !latest {
        return column;
    }
    for s in &merged[next..] {
        column = emit_inj(column, s);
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
    if !view.active_tools.is_empty()
        && matches!(
            work.status,
            WorkStatus::Running | WorkStatus::WaitingApproval
        )
    {
        let t = tokens::tokens();
        let reduce = tokens::display_preferences().local.reduce_motion;
        for call in view.active_tools.values() {
            let action = message::activity_name(&call.tool_name);
            let title = if action == "调用工具" {
                call.tool_name.as_str()
            } else {
                action
            };
            let secs = call.started_at.elapsed().as_secs();
            let elapsed = if secs >= 60 {
                format!("{}分{}秒", secs / 60, secs % 60)
            } else {
                format!("{secs}秒")
            };
            let mut dot = el().size(6.0, 6.0).radius(3.0).fill(t.accent_text);
            if !reduce {
                dot = dot.motion(motion::indicator());
            }
            let mut r = row()
                .key(format!(
                    "work-active-tool-{}-{}",
                    call.worker_id.as_deref().unwrap_or("main"),
                    call.call_id
                ))
                .w_full()
                .min_w(0.0)
                .items_center()
                .gap(7.0)
                .child(dot)
                .child(
                    text(title)
                        .font(tokens::caption())
                        .color(t.text_secondary),
                );
            if !call.summary.is_empty() {
                r = r.child(
                    widgets::caption(&call.summary)
                        .min_w(0.0)
                        .grow(1.0)
                        .truncate()
                        .help_when_truncated(call.summary.clone()),
                );
            } else {
                r = r.child(el().grow(1.0));
            }
            r = r.child(
                text(elapsed)
                    .font(tokens::tabular(tokens::caption()))
                    .color(t.text_tertiary),
            );
            column = column.child(r);
        }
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
        if !worked_in_thinking && let Some(ms) = worked {
            column = column.child(worked_label(ms));
        }
        column = column.child(answer(work, "", body, width, false));
    } else if !final_shown && !worked_in_thinking && let Some(ms) = worked {
        column = column.child(worked_label(ms));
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

fn status(root: &Root, work: &WorkRecord, _width: f32, panel: bool) -> El {
    let t = tokens::tokens();
    let selected = root.app.works.selection_generation();
    let display_status = super::display_status(root, work);
    let active = matches!(display_status, WorkStatus::Running | WorkStatus::Queued);
    let phase = super::phase_label(&work.phase);
    let label = status_label(display_status, work);
    let active_step = active.then(|| {
        root.app
            .works
            .plan
            .iter()
            .find(|s| s.status == crate::api::dto::StepStatus::InProgress)
            .map(|s| s.step.as_str())
    }).flatten();
    let running_elapsed = active.then(|| {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX));
        now_ms.saturating_sub(work.created_at_ms)
    }).filter(|ms| *ms >= 1000);
    let mut dot = el()
        .size(6.0, 6.0)
        .radius(3.0)
        .fill(status_color(display_status));
    if active && !tokens::display_preferences().local.reduce_motion {
        dot = dot.motion(motion::indicator());
    }
    let mut line = row()
        .key("work-state-line")
        .w_full()
        .min_w(0.0)
        .items_center()
        .gap(8.0)
        .child(dot)
        .child(motion::status_text(
            text(label)
                .key(format!("task-state-{label}"))
                .font(tokens::caption())
                .color(status_color(display_status)),
        ));
    if active && !phase.is_empty() && phase != label && !phase.contains('_') {
        line = line.child(widgets::caption(phase).min_w(0.0).shrink().truncate());
    }
    if let Some(step) = active_step {
        line = line.child(
            widgets::caption(step)
                .min_w(0.0)
                .shrink()
                .truncate()
                .color(t.text_secondary)
                .help_when_truncated(step.to_owned()),
        );
    }
    if let Some(ms) = running_elapsed {
        line = line.child(
            text(activity::elapsed(ms))
                .font(tokens::tabular(tokens::caption()))
                .color(t.text_tertiary),
        );
    } else if !active
        && display_status != WorkStatus::Completed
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
    if !history::latest(root) || history::detached(root) {
        line = line.child(history::return_to_end(root));
    }
    if !panel {
        let open = root.ui.workspace.meta_for == Some(selected);
        line = line.child(
            icons::button("layers", "执行详情", move |root| {
                if selected == root.app.works.selection_generation() {
                    root.ui.workspace.meta_for = (!open).then_some(selected);
                }
            })
            .key("task-inspect")
            .expanded(open),
        );
    }
    line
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
    render(root, width, height, false, false)
}

pub(in crate::ui) fn injection_visible(root: &Root, work: &WorkRecord) -> bool {
    let app = &root.app;
    let selection = app.works.selection_generation();
    let draft = &app.works.injections.active;
    let has_draft = app.injection_sending()
        || !root.ui.inject_message.text.is_empty()
        || !draft.uploads.is_empty()
        || !draft.files.is_empty()
        || !draft.annotations.is_empty()
        || draft.error.is_some();
    app.injection_target(selection) && (work.status == WorkStatus::Running || has_draft)
}

pub(in crate::ui) fn panel_view(root: &Root, width: f32, height: f32, show_back: bool) -> El {
    render(root, width, height, true, show_back)
}

fn panel_header(root: &Root, work: &WorkRecord, show_back: bool) -> El {
    let t = tokens::tokens();
    let app = &root.app;
    let view = &app.works;
    let selection = view.selection_generation();
    let id = work.id.clone();
    let display = super::display_status(root, work);
    let title = if work.title.trim().is_empty() {
        "未命名任务"
    } else {
        work.title.as_str()
    };
    let mut header = row()
        .key("work-panel-header")
        .w_full()
        .min_w(0.0)
        .px(12.0)
        .py(8.0)
        .items_center()
        .gap(8.0);
    if show_back {
        header = header.child(
            icons::button("chevron-left", "返回任务列表", move |root| {
                if root.app.works.selection_generation() == selection {
                    root.ui.workspace.list_for = Some(selection);
                    root.ui.workspace.cancel_for = None;
                }
            })
            .key("work-panel-back"),
        );
    }
    header = header
        .child(
            el().size(7.0, 7.0)
                .radius(4.0)
                .fill(status_color(display)),
        )
        .child(
            text(title)
                .font(tokens::section())
                .color(t.text)
                .min_w(0.0)
                .grow(1.0)
                .truncate()
                .help_when_truncated(title.to_owned()),
        );
    if online(root) && !app.work_busy(&id) {
        header = header.child(
            icons::button("refresh-cw", "刷新任务和更改", move |root| {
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
    col()
        .w_full()
        .min_w(0.0)
        .child(header)
        .child(widgets::divider())
}

fn render(root: &Root, width: f32, height: f32, panel: bool, show_back: bool) -> El {
    let Some(work) = root.app.selected_work() else {
        return unavailable(root);
    };
    let app = &root.app;
    let selection = app.works.selection_generation();
    let measure = if panel {
        (width - 28.0).max(160.0)
    } else {
        tokens::column_width(width)
    };
    let mut body = col()
        .key(if panel {
            format!("panel-task-content-{selection}")
        } else {
            format!("task-content-{selection}")
        })
        .w(measure)
        .min_w(0.0)
        .pt(if panel { 14.0 } else { 24.0 })
        .pb(if panel { 14.0 } else { 20.0 })
        .gap(12.0)
        .items_start();
    body = timeline(body, root, work, measure);
    let stream_key = if panel { PANEL_SCROLL } else { SCROLL };
    let stream = col()
        .key(stream_key)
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
        .key(if panel {
            "panel-task-compose-area"
        } else {
            "task-compose-area"
        })
        .w(measure)
        .min_w(0.0)
        .max_h((height * 0.52).max(162.0))
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: false,
        })
        .gap(5.0)
        .child(status(root, work, measure, panel));
    if online(root) && app.works.detail_failed {
        bottom = bottom.child(widgets::button(
            "任务详情同步失败，重试",
            widgets::Tone::Secondary,
            retry,
        ));
    }
    bottom = right_panel::detail::controls(bottom, root, work);
    if injection_visible(root, work) {
        bottom = bottom.child(right_panel::injection::view(root, work, selection, measure));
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
    let mut container = col()
        .key(if panel {
            format!("work-panel-conversation-{selection}")
        } else {
            format!("work-conversation-{selection}")
        })
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .items_center()
        .pb(12.0);
    if panel {
        container = container.child(panel_header(root, work, show_back));
    }
    if let Some(meta) = right_panel::detail::meta_disclosure(root, work, height) {
        let bar = col()
            .w(measure)
            .min_w(0.0)
            .pt(if panel { 6.0 } else { 10.0 })
            .child(meta);
        container = container.child(bar);
    }
    container.child(stream).child(bottom)
}
