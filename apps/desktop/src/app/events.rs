//! Applying daemon events to application state.
//!
//! Rules enforced here (FRONTEND_SPEC §3, §4):
//! * events are applied strictly in `seq` order; a repeated or older `seq` is
//!   never appended twice;
//! * the *applied* cursor only advances after a batch has been merged, so a
//!   reconnect resumes from what the user actually sees;
//! * an event for another chat never touches the active chat's view;
//! * `resync_required` pauses incremental application and hands the resume
//!   cursor back to the adapter, which re-fetches REST snapshots first.

use crate::api::dto::{DaemonEventEnvelope, EventMsg};
use crate::app::state::{AppState, ConnPhase, LiveTurn, ToastKind, ToolCallView};

#[derive(Debug, Clone, Copy, Default)]
pub struct EventOutcome {
    /// False when the event was a duplicate / already applied.
    pub applied: bool,
    /// Set when the daemon asked for a snapshot re-fetch; holds `latest_seq`.
    pub resync_from: Option<u64>,
    /// The unfiltered stream skipped a sequence. Reconnect from the last applied cursor.
    pub reconnect_required: bool,
}

pub fn apply_event(state: &mut AppState, env: DaemonEventEnvelope) -> EventOutcome {
    let DaemonEventEnvelope {
        seq,
        ts_ms,
        scope,
        event,
    } = env;

    // `resync_required` is a control-plane event. A restarted daemon can assign it
    // a sequence lower than the cursor from the previous process, so it must be
    // recognized before the ordinary stale-event check below.
    if let EventMsg::ResyncRequired {
        latest_seq, reason, ..
    } = &event
    {
        state.conn.received_seq = *latest_seq;
        state.conn.latest_seq = *latest_seq;
        state.conn.resync_pending = Some(*latest_seq);
        state.works.invalidate_requests();
        state.chat.stale = true;
        if state.conn.resync_replaces_transients() {
            // Do not display an old daemon's reply while recovery is retrying.
            state.chat.clear_transient_turns();
        } else {
            // Reasoning is live-only: whatever we missed cannot be replayed.
            state.chat.mark_stream_interrupted();
        }
        state.toast(ToastKind::Warning, format!("需要重新同步：{reason}"));
        return EventOutcome {
            applied: true,
            resync_from: Some(*latest_seq),
            reconnect_required: false,
        };
    }

    state.conn.received_seq = state.conn.received_seq.max(seq);
    state.conn.latest_seq = state.conn.latest_seq.max(seq);

    // Duplicate or out-of-order older event: never append twice.
    if seq <= state.conn.applied_seq {
        return EventOutcome::default();
    }

    // Desktop subscribes without scope filters, so ordinary events have a
    // contiguous global sequence. Do not apply past a gap. Reconnecting from
    // the last applied cursor lets the daemon replay or issue resync_required.
    if state.conn.has_applied_cursor && seq > state.conn.applied_seq.saturating_add(1) {
        return EventOutcome {
            applied: false,
            resync_from: None,
            reconnect_required: true,
        };
    }

    state.observe_approval_boundary(&scope, &event);
    let active_chat = state.chat.chat_id.as_deref();
    let for_active_chat = active_chat.is_some() && scope.chat_id.as_deref() == active_chat;
    // Keep the subscription global and advance its cursor even for other projects.
    let for_work_project = state.nav.project_id.is_none() || scope.project_id == state.nav.project_id;

    match event {
        // ---- global control events ------------------------------------------------
        EventMsg::ResyncRequired { .. } => unreachable!("handled before ordinary event ordering"),
        EventMsg::ShutdownComplete => {
            state.conn.phase = ConnPhase::Offline;
            state.conn.last_error = Some("守护进程已关闭".into());
        }
        EventMsg::DesktopLeaseChanged { state: lease } => {
            state.set_lease(lease);
        }
        // ApprovalBroker registers before the event bridge runs. A replayed
        // request can already be closed, and the event seq is NOT its FIFO seq.
        EventMsg::ApprovalRequested { .. } => state.refresh_approvals(),
        EventMsg::ApprovalResolved { approval_id, .. } => {
            state.close_approval(&approval_id);
        }
        EventMsg::MemoryConflictDetected {
            memory_id,
            layer,
            reason,
        } => {
            state.toast(
                ToastKind::Warning,
                format!("记忆冲突 · {layer} · {memory_id}：{reason}"),
            );
        }
        EventMsg::DreamLifecycle {
            run_id,
            status,
            summary,
        } => {
            state.invalidate_dream_runs();
            if let Some(parsed) = parse_dream_status(&status) {
                if parsed != crate::api::dto::DreamRunStatus::Running {
                    state.invalidate_dream_data();
                }
                // The trigger's final HTTP receipt can beat the queued start event.
                if let Some(run) = state.memory.dream_runs.iter_mut().find(|r| r.id == run_id)
                    && run.status == crate::api::dto::DreamRunStatus::Running
                {
                    run.status = parsed;
                }
            }
            if status == "failed" {
                state.toast(
                    ToastKind::Error,
                    format!("Dream 运行失败：{}", summary.unwrap_or_default()),
                );
            }
        }
        EventMsg::Warning { message } => state.toast(ToastKind::Warning, message),
        EventMsg::Error { message } => state.toast(ToastKind::Error, message),
        EventMsg::WorkNotification {
            work_id,
            chat_id,
            status,
            summary,
        } => {
            let matches_scope = for_work_project && scope.work_id.as_ref() == Some(&work_id)
                && scope.chat_id.as_ref() == Some(&chat_id);
            if matches_scope && (active_chat.is_none() || for_active_chat) {
                state.works.persisted(&work_id);
            }
            if matches_scope && for_active_chat {
                state.chat.inbox.push(crate::app::state::InboxNote {
                    work_id,
                    status,
                    summary,
                    at_ms: ts_ms,
                });
                state.chat.stale = true;
            }
        }

        // A stored Work report updates the Chat tree even though its envelope
        // includes a Work ID. The preceding AgentMessage is not a Chat turn.
        update @ EventMsg::ChatNodeUpdated { .. }
            if for_active_chat && (scope.work_id.is_none() || for_work_project) => {
            apply_chat_event(state, update);
        }
        // A child Work also carries its parent chat_id. Its live output must
        // never open, append to, or complete the parent's live Chat turn.
        other => {
            if let Some(wid) = scope.work_id.as_deref() {
                if for_work_project && !wid.is_empty() && (active_chat.is_none() || for_active_chat) {
                    apply_work_event(state, wid, ts_ms, other);
                }
            } else if for_active_chat {
                apply_chat_event(state, other);
            }
        }
    }

    state.conn.applied_seq = seq;
    state.conn.has_applied_cursor = true;
    EventOutcome {
        applied: true,
        resync_from: None,
        reconnect_required: false,
    }
}

fn ensure_live(state: &mut AppState) -> &mut LiveTurn {
    if state.chat.provisional_turn || state.chat.live.as_ref().is_some_and(|live| !live.active) {
        // A legacy tree ID can be ahead of this frame. Keep its tail
        // anonymous until a terminal event identifies the actual owner.
        state.chat.forget_live();
    }
    if state.chat.live.is_none() {
        state.chat.live = Some(LiveTurn {
            active: true,
            // This view attached after the start event.
            reasoning: super::thinking::Reasoning::interrupted(),
            ..Default::default()
        });
    }
    state.chat.live.as_mut().expect("live turn just created")
}

fn apply_chat_event(state: &mut AppState, event: EventMsg) {
    match event {
        EventMsg::TurnStarted { turn_id } => {
            state.chat.turn_generation = state.chat.turn_generation.wrapping_add(1);
            if state.chat.recent_reasoning.is_final(&turn_id) {
                return;
            }
            // HTTP acceptance can precede this queued start. A parked
            // placeholder for that ID must not shadow the actual stream.
            drop(state.chat.recent_reasoning.take_prefix(&turn_id));
            if !state.chat.provisional_turn
                && state.chat.live.as_ref().and_then(|live| live.turn_id.as_ref()) == Some(&turn_id)
            {
                return;
            }
            state.chat.forget_live();
            state.chat.recent_reasoning.seal();
            state.chat.live = Some(LiveTurn {
                turn_id: Some(turn_id),
                active: true,
                ..Default::default()
            });
        }
        EventMsg::SessionConfigured { model, .. } => {
            ensure_live(state).model = Some(model);
        }
        EventMsg::AgentMessageDelta { delta } => {
            ensure_live(state).message.push_str(&delta);
        }
        EventMsg::AgentReasoningDelta { delta } => {
            ensure_live(state).reasoning.append(&delta);
        }
        EventMsg::AgentMessage { message } => {
            // Tool steps also emit full messages. They do not append a node.
            ensure_live(state).message = message;
        }
        EventMsg::ToolCallBegin {
            call_id,
            tool_name,
            arguments_preview,
        } => {
            let live = ensure_live(state);
            if !live.tool_calls.iter().any(|t| t.call_id == call_id) {
                live.tool_calls.push(ToolCallView {
                    call_id,
                    tool_name,
                    arguments_preview,
                    ..Default::default()
                });
            }
        }
        EventMsg::ToolCallEnd {
            call_id,
            success,
            duration_ms,
            output_preview,
            ..
        } => {
            let live = ensure_live(state);
            if let Some(call) = live.tool_calls.iter_mut().find(|t| t.call_id == call_id) {
                call.success = Some(success);
                call.duration_ms = Some(duration_ms);
                call.output_preview = Some(output_preview);
            }
        }
        EventMsg::TokenCount(usage) => {
            ensure_live(state).usage = usage;
        }
        EventMsg::TurnComplete { turn_id, last_agent_message, usage, .. } => {
            state.chat.turn_generation = state.chat.turn_generation.wrapping_add(1);
            // A previously sealed turn must never claim a later anonymous tail.
            if state.chat.recent_reasoning.is_final(&turn_id) {
                return;
            }
            if let Some(live) = state.chat.live.as_mut()
                && live.active && live.turn_id.as_deref().is_none_or(|id| id == turn_id)
            {
                // The snapshot may already contain the reply. Bind anonymous
                // live data before retiring it in that case, too.
                state.chat.recent_reasoning.join_tail(&turn_id, &mut live.reasoning);
                live.turn_id.get_or_insert_with(|| turn_id.clone());
                live.active = false;
                state.chat.provisional_turn = false;
            } else {
                state.chat.recent_reasoning.seal();
                // A duplicate terminal cannot rewrite an already final reply.
                if !state.chat.contains_reply(&turn_id)
                    && !state.chat.live.as_ref().is_some_and(|l| l.final_reply && l.turn_id.as_ref() == Some(&turn_id))
                {
                    state.chat.stale = true;
                }
                return;
            }
            if state.chat.contains_reply(&turn_id) {
                state.chat.forget_live();
                return;
            }
            if let Some(live) = state.chat.live.as_mut() {
                live.final_reply = last_agent_message.as_deref().is_some_and(|m| !m.trim().is_empty());
                if let Some(message) = last_agent_message {
                    live.message = message;
                }
                live.usage = usage;
                // The persisted ChatNodeUpdated event schedules one refresh.
                // A completion with no answer has no corresponding node.
                if live.final_reply {
                    return;
                }
                if live.message.trim().is_empty() {
                    state.chat.forget_live();
                }
            }
            state.chat.stale = true;
        }
        EventMsg::TurnAborted { reason, turn_id } => {
            state.chat.turn_generation = state.chat.turn_generation.wrapping_add(1);
            if state.chat.recent_reasoning.is_final(&turn_id) || state.chat.contains_reply(&turn_id) {
                return;
            }
            // A snapshot may have parked this prefix ahead of the abort.
            drop(state.chat.recent_reasoning.take_prefix(&turn_id));
            if let Some(live) = state.chat.live.as_mut() {
                if !live.active || live.turn_id.as_deref().is_some_and(|id| id != turn_id) {
                    return;
                }
                // Aborted turns have no assistant node to own a disclosure.
                state.chat.live = None;
                state.chat.provisional_turn = false;
            }
            state.toast(ToastKind::Info, format!("回合已中止：{reason:?}"));
            state.chat.stale = true;
        }
        EventMsg::ChatNodeUpdated { chat_id, branch_id, kind, .. }
            if state.chat.chat_id.as_ref() == Some(&chat_id) =>
        {
            if matches!(kind.as_str(), "branch_activated" | "edited" | "branched" | "reverted" | "revert_undone") {
                state.chat.switch_branch(branch_id);
            } else {
                state.chat.stale = true;
            }
        }
        _ => {}
    }
}

fn apply_work_event(state: &mut AppState, work_id: &str, ts_ms: u64, event: EventMsg) {
    match event {
        EventMsg::WorkStateChanged { work_id: id, .. } if id == work_id => {
            state.works.persisted(work_id);
        }
        EventMsg::TurnStarted { .. } => state.works.refresh.changed(),
        EventMsg::TurnComplete { .. } | EventMsg::TurnAborted { .. } => {
            state.works.refresh.finished_turn(work_id);
        }
        EventMsg::OrchestrationPhaseChanged { run_id, reason, .. }
            if reason == "work_state_changed" =>
        {
            if run_id == work_id {
                state.works.persisted(work_id);
            }
        }
        EventMsg::OrchestrationPhaseChanged { to_phase, .. } => {
            state.works.apply_phase(work_id, ts_ms, to_phase);
        }
        _ if state.works.selected.as_deref() != Some(work_id) => {}
        EventMsg::TokenCount(usage) => state.works.observe_usage(usage),
        EventMsg::WorkerLifecycle {
            worker_id,
            archetype,
            status,
            phase,
            summary,
            ..
        } => {
            let line = match &summary {
                Some(s) => format!("{archetype} · {worker_id} · {status} · {phase}：{s}"),
                None => format!("{archetype} · {worker_id} · {status} · {phase}"),
            };
            state.works.workers.insert(
                worker_id.clone(),
                crate::app::work::WorkerEntry {
                    worker_id,
                    archetype,
                    status,
                    phase,
                    summary,
                },
            );
            push_evidence(&mut state.works.evidence, line);
        }
        EventMsg::GateEvaluated {
            gate_name,
            passed,
            score_bps,
            reason,
            ..
        } => {
            push_evidence(
                &mut state.works.evidence,
                format!(
                    "门控 {gate_name}：{}（{:.1}%）{reason}",
                    if passed { "通过" } else { "未通过" },
                    score_bps as f32 / 100.0
                ),
            );
        }
        EventMsg::VerificationRecorded {
            verifier_id,
            passed,
            score_bps,
            workspace_remained_clean,
            summary,
            ..
        } => {
            push_evidence(
                &mut state.works.evidence,
                format!(
                    "验证 {verifier_id}：{}（{:.1}%），工作区{}：{summary}",
                    if passed { "通过" } else { "未通过" },
                    score_bps as f32 / 100.0,
                    if workspace_remained_clean {
                        "保持干净"
                    } else {
                        "有改动"
                    }
                ),
            );
        }
        EventMsg::PlanUpdate(plan) => {
            state.works.plan = plan.plan;
        }
        _ => {}
    }
}

fn push_evidence(list: &mut Vec<String>, line: String) {
    if list.last().map(String::as_str) == Some(line.as_str()) {
        return;
    }
    list.push(line);
    if list.len() > 40 {
        let overflow = list.len() - 40;
        list.drain(..overflow);
    }
}

fn parse_dream_status(raw: &str) -> Option<crate::api::dto::DreamRunStatus> {
    use crate::api::dto::DreamRunStatus as S;
    Some(match raw {
        "running" => S::Running,
        "completed" => S::Completed,
        "cancelled" => S::Cancelled,
        "failed" => S::Failed,
        "budget_capped" => S::BudgetCapped,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::dto::{DaemonEventEnvelope, EventScope};

    fn envelope(seq: u64, event: EventMsg) -> DaemonEventEnvelope {
        DaemonEventEnvelope {
            seq,
            ts_ms: 0,
            scope: EventScope::default(),
            event,
        }
    }

    fn chat_frame(state: &mut AppState, event: EventMsg) {
        let mut frame = envelope(state.conn.applied_seq + 1, event);
        frame.scope.chat_id = state.chat.chat_id.clone();
        assert!(apply_event(state, frame).applied);
    }

    fn recovered(current: Option<&str>, start: Option<u64>) -> AppState {
        let mut state = AppState::default();
        state.chat.select(Some("a".into()), Some("main".into()));
        state.chat.reconcile_recovery(current, start, 10);
        state.conn.applied_seq = 10;
        state.conn.has_applied_cursor = true;
        state
    }

    fn final_event(turn: &str) -> EventMsg {
        EventMsg::TurnComplete {
            turn_id: turn.into(),
            last_agent_message: Some("answer".into()),
            usage: Default::default(),
            tool_calls_count: 0,
        }
    }

    fn parked_prefix() -> AppState {
        let mut state = recovered(Some("t"), Some(5));
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "甲".into() });
        state.chat.toggle_reasoning(Some("t"));
        state.chat.reconcile_recovery(Some("next"), Some(25), 20);
        state.conn.applied_seq = 20;
        assert!(state.chat.live.is_none());
        state
    }

    #[test]
    fn only_the_matching_terminal_can_join_a_parked_prefix_once() {
        for reply_first in [false, true] {
            let mut state = parked_prefix();
            let mut reply = crate::app::window::fixture_node(0);
            reply.role = crate::api::dto::ChatRole::Assistant;
            reply.metadata = serde_json::json!({"turn_id": "t"});
            if reply_first {
                state.chat.nodes.push(reply.clone());
            }
            chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "乙".into() });
            state.chat.reconcile_stream(None);
            state.chat.reconcile_stream(Some("next"));
            assert!(state.chat.live.as_ref().unwrap().turn_id.is_none());
            chat_frame(&mut state, final_event("t"));
            chat_frame(&mut state, final_event("t"));
            if !reply_first {
                let live = state.chat.live.as_ref().unwrap();
                assert!(live.final_reply && !live.active);
                assert!(live.reasoning.text() == "甲乙");
                state.chat.replace_page(crate::api::dto::ChatNodeWindow {
                    chat_id: "a".into(),
                    branch_id: "main".into(),
                    nodes: vec![reply],
                    total_in_lineage: 1,
                    has_more_before: false,
                    has_more_after: false,
                }, None);
            }
            assert!(state.chat.live.is_none());
            let combined = state.chat.recent_reasoning.get("t").unwrap();
            assert!(combined.text() == "甲乙" && combined.incomplete && combined.expanded);
            assert!(state.chat.recent_reasoning.get("next").is_none());
        }
    }

    #[test]
    fn a_different_terminal_or_an_abort_cannot_reuse_a_parked_prefix() {
        let mut state = parked_prefix();
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "乙".into() });
        chat_frame(&mut state, final_event("other"));
        assert!(state.chat.recent_reasoning.get("t").unwrap().text() == "甲");
        assert!(state.chat.live.as_ref().unwrap().reasoning.text() == "乙");
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "丙".into() });
        chat_frame(&mut state, final_event("t"));
        let live = state.chat.live.as_ref().unwrap();
        assert!(live.turn_id.is_none() && live.reasoning.text() == "丙");
        assert!(state.chat.recent_reasoning.get("t").unwrap().text() == "甲");

        let mut state = parked_prefix();
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "乙".into() });
        chat_frame(&mut state, EventMsg::TurnAborted {
            turn_id: "t".into(),
            reason: crate::api::dto::TurnAbortReason::Interrupted,
        });
        assert!(state.chat.live.is_none() && state.chat.recent_reasoning.get("t").is_none());
    }

    #[test]
    fn changing_branch_or_daemon_discards_a_parked_prefix() {
        for branch in [true, false] {
            let mut state = parked_prefix();
            if branch {
                state.chat.switch_branch("other".into());
            } else {
                state.chat.clear_transient_turns();
            }
            chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "乙".into() });
            chat_frame(&mut state, final_event("t"));
            let reasoning = &state.chat.live.as_ref().unwrap().reasoning;
            assert!(reasoning.text() == "乙" && reasoning.incomplete && !reasoning.expanded);
        }
    }

    #[test]
    fn queued_start_replaces_the_earlier_http_acceptance_placeholder() {
        let mut state = recovered(None, None);
        state.chat.live = Some(LiveTurn {
            turn_id: Some("t".into()),
            active: true,
            ..Default::default()
        });
        state.chat.mark_stream_interrupted();
        state.chat.reconcile_recovery(Some("t"), Some(13), 10);
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "旧".into() });
        chat_frame(&mut state, final_event("previous"));
        chat_frame(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "新".into() });
        chat_frame(&mut state, final_event("t"));
        let live = state.chat.live.as_ref().unwrap();
        assert!(live.final_reply && !live.active);
        assert!(live.reasoning.text() == "新" && !live.reasoning.incomplete);
        assert!(state.chat.recent_reasoning.get("t").is_none());
    }

    #[test]
    fn window_arriving_before_a_disconnect_keeps_the_incomplete_marker_without_a_tail() {
        let mut state = recovered(None, None);
        chat_frame(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "甲".into() });
        let mut reply = crate::app::window::fixture_node(0);
        reply.role = crate::api::dto::ChatRole::Assistant;
        reply.metadata = serde_json::json!({"turn_id": "t"});
        state.chat.replace_page(crate::api::dto::ChatNodeWindow {
            chat_id: "a".into(),
            branch_id: "main".into(),
            nodes: vec![reply],
            total_in_lineage: 1,
            has_more_before: false,
            has_more_after: false,
        }, None);
        assert!(!state.chat.recent_reasoning.get("t").unwrap().incomplete);
        state.chat.mark_stream_interrupted();
        chat_frame(&mut state, final_event("t"));
        let value = state.chat.recent_reasoning.get("t").unwrap();
        assert!(value.text() == "甲" && value.incomplete);
        assert!(state.chat.recent_reasoning.is_final("t"));
    }

    #[test]
    fn a_tree_ahead_of_the_cut_never_assigns_older_deltas_to_the_next_turn() {
        for start in [Some(14), None] {
            let mut state = recovered(Some("next"), start);
            if start.is_some() {
                assert!(state.chat.live.is_none());
            }
            let mut reply = crate::app::window::fixture_node(0);
            reply.role = crate::api::dto::ChatRole::Assistant;
            reply.metadata = serde_json::json!({"turn_id": "old"});
            state.chat.nodes.push(reply);
            chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "旧片段".into() });
            chat_frame(&mut state, EventMsg::AgentMessageDelta { delta: "旧回答".into() });
            // A second GET may land between the first delta and the terminal.
            state.chat.reconcile_stream(Some("next"));
            let live = state.chat.live.as_ref().unwrap();
            assert!(live.turn_id.is_none() && live.reasoning.incomplete);
            assert_eq!(live.reasoning.text(), "旧片段");
            chat_frame(&mut state, EventMsg::TurnComplete {
                turn_id: "old".into(), last_agent_message: Some("旧回答".into()),
                usage: Default::default(), tool_calls_count: 0,
            });
            assert!(state.chat.live.is_none());
            let old = state.chat.recent_reasoning.get("old").unwrap();
            assert_eq!(old.text(), "旧片段");
            assert!(old.incomplete);
            assert!(state.chat.recent_reasoning.get("next").is_none());
            chat_frame(&mut state, EventMsg::TurnStarted { turn_id: "next".into() });
            assert_eq!(state.conn.applied_seq, 14);
            chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "新片段".into() });
            let live = state.chat.live.as_ref().unwrap();
            assert_eq!(live.turn_id.as_deref(), Some("next"));
            assert_eq!(live.reasoning.text(), "新片段");
            assert!(!live.reasoning.incomplete && live.message.is_empty());
            assert!(!format!("{:?}", state.chat).contains("片段"));
        }
    }

    #[test]
    fn only_a_start_at_or_before_the_cut_can_bind_a_new_live_tail() {
        for start in [Some(1), Some(10), Some(11), None] {
            let mut state = recovered(Some("t"), start);
            chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "尾部".into() });
            let live = state.chat.live.as_ref().unwrap();
            let known = start.is_some_and(|seq| seq <= 10);
            assert_eq!(live.turn_id.as_deref(), known.then_some("t"));
            assert!(live.active && live.reasoning.incomplete);
            assert_eq!(live.reasoning.text(), "尾部");
            chat_frame(&mut state, EventMsg::TurnAborted {
                turn_id: "t".into(), reason: crate::api::dto::TurnAbortReason::Interrupted,
            });
            assert!(state.chat.live.is_none());
            assert!(state.chat.recent_reasoning.get("t").is_none());
        }
    }

    #[test]
    fn a_new_recovery_never_relabels_an_anonymous_prefix_across_a_gap() {
        let mut state = recovered(None, None);
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "旧片段".into() });
        state.chat.reconcile_recovery(Some("other"), Some(14), 20);
        let live = state.chat.live.as_ref().unwrap();
        assert_eq!(live.turn_id.as_deref(), Some("other"));
        assert!(live.reasoning.incomplete && live.reasoning.text().is_empty());
        assert!(state.chat.recent_reasoning.get("other").is_none());
    }

    #[test]
    fn an_unsequenced_start_hint_cannot_hide_the_actual_start_or_taint_a_later_turn() {
        let mut state = recovered(Some("t"), None);
        chat_frame(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
        let live = state.chat.live.as_ref().unwrap();
        assert_eq!(live.turn_id.as_deref(), Some("t"));
        assert!(!live.reasoning.incomplete);
        assert!(state.chat.recent_reasoning.get("t").is_none());
        chat_frame(&mut state, EventMsg::AgentReasoningDelta { delta: "前缀".into() });
        state.chat.reconcile_recovery(Some("t"), None, 15);
        let live = state.chat.live.as_ref().unwrap();
        assert_eq!(live.turn_id.as_deref(), Some("t"));
        assert!(live.reasoning.incomplete);
        assert_eq!(live.reasoning.text(), "前缀");
        state.chat.clear_transient_turns();
        assert!(state.chat.live.is_none() && !state.chat.provisional_turn);
    }

    #[test]
    fn intermediate_messages_do_not_refresh_the_tree_or_survive_an_abort_as_answers() {
        let mut state = AppState::default();
        apply_chat_event(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
        for text in ["tool step one", "tool step two"] {
            apply_chat_event(&mut state, EventMsg::AgentMessage { message: text.into() });
            assert!(!state.chat.stale);
        }
        apply_chat_event(&mut state, EventMsg::TurnAborted {
            reason: crate::api::dto::TurnAbortReason::Interrupted, turn_id: "unrelated".into(),
        });
        assert!(state.chat.live.as_ref().unwrap().active);
        apply_chat_event(&mut state, EventMsg::TurnAborted {
            reason: crate::api::dto::TurnAbortReason::Interrupted, turn_id: "t".into(),
        });
        assert!(state.chat.live.is_none() && state.chat.stale);
    }

    #[test]
    fn completed_reply_waits_for_its_own_assistant_node_and_survives_a_history_page() {
        use crate::api::dto::ChatRole;
        use crate::app::window::fixture_node;
        let mut state = AppState::default();
        state.chat.select(Some("a".into()), Some("main".into()));
        apply_chat_event(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
        state.chat.live.as_mut().unwrap().reasoning.incomplete = true;
        let complete = EventMsg::TurnComplete {
            turn_id: "t".into(), last_agent_message: Some("answer".into()),
            usage: Default::default(), tool_calls_count: 0,
        };
        apply_chat_event(&mut state, complete.clone());
        assert!(!state.chat.stale);
        apply_chat_event(&mut state, EventMsg::ChatNodeUpdated {
            chat_id: "a".into(), node_id: "n1".into(), branch_id: "main".into(), kind: "created".into(),
        });
        assert!(state.chat.stale);
        let mut page = crate::api::dto::ChatNodeWindow {
            chat_id: "a".into(), branch_id: "main".into(), nodes: vec![fixture_node(0)],
            total_in_lineage: 2, has_more_before: false, has_more_after: true,
        };
        page.nodes[0].metadata = serde_json::json!({"turn_id": "t"});
        state.chat.reconcile_stream(None);
        state.chat.replace_page(page.clone(), Some("n0".into()));
        let live = state.chat.live.as_ref().unwrap();
        assert_eq!(live.message, "answer");
        assert!(!live.active && live.final_reply);
        let mut reply = fixture_node(1);
        reply.role = ChatRole::Assistant;
        reply.metadata = serde_json::json!({"turn_id": "t"});
        page.nodes.push(reply);
        page.has_more_after = false;
        state.chat.replace_page(page, None);
        assert!(state.chat.live.is_none() && state.chat.recent_reasoning.get("t").is_some_and(|r| r.incomplete));
        state.chat.reconcile_stream(Some("t"));
        apply_chat_event(&mut state, complete);
        assert!(state.chat.live.is_none());
    }

    #[test]
    fn reasoning_moves_to_the_matching_assistant_and_never_crosses_selections() {
        use crate::api::dto::{ChatNodeWindow, ChatRole};
        use crate::app::window::fixture_node;
        for node_first in [false, true] {
            let mut state = AppState::default();
            state.chat.select(Some("a".into()), Some("main".into()));
            apply_chat_event(&mut state, EventMsg::TurnStarted { turn_id: "t".into() });
            apply_chat_event(&mut state, EventMsg::AgentReasoningDelta { delta: "实时".into() });
            state.chat.toggle_reasoning(Some("t"));
            let mut reply = fixture_node(0);
            reply.role = ChatRole::Assistant;
            reply.metadata = serde_json::json!({"turn_id": "t"});
            let mut wire = serde_json::to_value(&reply).unwrap();
            wire["reasoning_text"] = serde_json::json!("legacy");
            let reply: crate::api::dto::ChatNode = serde_json::from_value(wire).unwrap();
            assert!(reply.reasoning_text.is_none());
            let page = ChatNodeWindow {
                chat_id: "a".into(), branch_id: "main".into(), nodes: vec![reply],
                total_in_lineage: 1, has_more_before: false, has_more_after: false,
            };
            if node_first {
                state.chat.replace_page(page.clone(), None);
            }
            apply_chat_event(&mut state, EventMsg::TurnComplete {
                turn_id: "t".into(), last_agent_message: Some("answer".into()),
                usage: Default::default(), tool_calls_count: 0,
            });
            state.chat.replace_page(page, None);
            let value = state.chat.recent_reasoning.get("t").unwrap();
            assert_eq!(value.text(), "实时");
            assert!(value.expanded && !value.incomplete);
            assert!(!format!("{:?}", state.chat).contains("实时"));
            apply_chat_event(&mut state, EventMsg::TurnStarted { turn_id: "next".into() });
            assert!(!state.chat.live.as_ref().unwrap().reasoning.expanded);
            state.chat.switch_branch("other".into());
            assert!(state.chat.live.is_none());
            assert!(state.chat.recent_reasoning.get("t").is_none());
        }
    }

    #[test]
    fn child_work_streams_do_not_cross_into_chat_or_other_work_evidence() {
        use crate::api::dto::{PlanItemArg, StepStatus, UpdatePlanArgs};

        let mut state = AppState::default();
        state.chat.chat_id = Some("parent".into());
        state.works.select("A".into());
        let emit = |state: &mut AppState, id: &str, event| {
            let mut frame = envelope(state.conn.applied_seq + 1, event);
            frame.scope.work_id = Some(id.into());
            frame.scope.chat_id = Some("parent".into());
            assert!(apply_event(state, frame).applied);
        };
        for id in ["A", "B"] {
            emit(&mut state, id, EventMsg::AgentReasoningDelta { delta: "private".into() });
            emit(&mut state, id, EventMsg::AgentMessage { message: "work only".into() });
            emit(&mut state, id, EventMsg::PlanUpdate(UpdatePlanArgs {
                explanation: None,
                plan: vec![PlanItemArg { step: id.into(), status: StepStatus::InProgress }],
            }));
            emit(&mut state, id, EventMsg::GateEvaluated {
                run_id: id.into(), gate_name: id.into(), passed: true,
                score_bps: 10000, reason: String::new(),
            });
        }
        assert!(state.chat.live.is_none() && !state.chat.stale);
        assert_eq!(state.works.plan[0].step, "A");
        assert_eq!(state.works.evidence.len(), 1);
        assert!(state.works.evidence[0].contains('A'));
        emit(&mut state, "A", EventMsg::ChatNodeUpdated {
            chat_id: "parent".into(), node_id: "report".into(),
            branch_id: "branch".into(), kind: "work_report_created".into(),
        });
        assert!(state.chat.stale && state.chat.live.is_none());
        emit(&mut state, "B", EventMsg::WorkNotification {
            work_id: "B".into(), chat_id: "parent".into(),
            status: "completed".into(), summary: "done".into(),
        });
        assert_eq!(state.chat.inbox[0].work_id, "B");
        state.works.select("B".into());
        assert!(state.works.plan.is_empty() && state.works.evidence.is_empty());
    }

    #[test]
    fn lower_sequence_resync_bypasses_old_cursor_deduplication() {
        let mut state = AppState::default();
        state.conn.applied_seq = 900;
        state.conn.has_applied_cursor = true;

        let outcome = apply_event(
            &mut state,
            envelope(
                12,
                EventMsg::ResyncRequired {
                    earliest_available_seq: 1,
                    latest_seq: 12,
                    reason: "daemon restarted".into(),
                },
            ),
        );

        assert!(outcome.applied);
        assert_eq!(outcome.resync_from, Some(12));
        assert_eq!(state.conn.applied_seq, 900);
        assert_eq!(state.conn.latest_seq, 12);
        assert_eq!(state.conn.resync_pending, Some(12));
    }

    #[test]
    fn unfiltered_sequence_gap_is_not_applied_or_checkpointed() {
        let mut state = AppState::default();
        state.conn.applied_seq = 10;
        state.conn.has_applied_cursor = true;

        let outcome = apply_event(
            &mut state,
            envelope(
                12,
                EventMsg::Warning {
                    message: "must not be applied".into(),
                },
            ),
        );

        assert!(!outcome.applied);
        assert!(outcome.reconnect_required);
        assert_eq!(state.conn.applied_seq, 10);
        assert!(state.toasts.is_empty());
    }
}
