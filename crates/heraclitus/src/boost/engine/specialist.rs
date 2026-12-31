//! Serial Boost coordination. No problem map, speculative branch, or model
//! acting as coordinator. The engine remains the sole writer of SharedState.
use super::*;
use crate::types::{EvidenceKind, VerificationVerdict};
use std::fmt::Write as _;

pub(super) fn emit_solo(tx: &mpsc::UnboundedSender<Event>, run: &str, reason: &str) {
    let _ = tx.send(Event {
        id: run.into(),
        msg: EventMsg::BoostProgress {
            run_id: run.into(),
            route: "solo".into(),
            reason: reason.into(),
            round: 1,
            sampling: None,
            repair_reason: None,
            gaps: vec![],
            stagnant_rounds: 0,
        },
    });
}

fn clip(text: &str, limit: usize) -> String {
    openo1_protocol::take_bytes_at_char_boundary(text, limit).to_owned()
}

pub(super) fn progress(state: &SharedState, round: usize, emit: &impl Fn(EventMsg)) {
    let Some(session) = state.boost.as_deref() else {
        return;
    };
    let route = BoostRoute::from_goal(&state.goal).specialist();
    emit(EventMsg::BoostProgress {
        run_id: state.run_id.clone(),
        route: route.map_or("solo", WorkerArchetype::as_str).into(),
        reason: match &session.last_restart {
            Some(restart) => format!("{} {restart}", session.reason),
            None => session.reason.clone(),
        },
        round: round.max(1) as u64,
        sampling: session.sampling,
        repair_reason: session
            .stop_reason
            .as_ref()
            .or(session.repair_reason.as_ref())
            .map(|s| clip(s, 1200)),
        gaps: session
            .gaps
            .iter()
            .filter(|g| session.stop_reason.as_deref() != Some(g.as_str()))
            .take(32)
            .map(|s| clip(s, 800))
            .collect(),
        stagnant_rounds: session.stagnant_rounds as u64,
    });
}

pub(super) fn task(state: &SharedState) -> String {
    let mut task = format!("**Task**\n{}", state.goal.raw_prompt);
    let Some(session) = state.boost.as_deref() else {
        return task;
    };
    if !session.background.is_empty() {
        task.push_str("\n\n**Additional Context**\n");
        task.push_str(&session.background);
    }
    if let Some(repair) = &state.round_guidance {
        task.push_str("\n\n**Previous progress and requested corrections**\n");
        task.push_str(repair);
    }
    append_updates(&mut task, session);
    append_rechecks(&mut task, state);
    task
}

fn append_updates(task: &mut String, session: &crate::state::BoostSession) {
    if !session.steering.is_empty() {
        task.push_str("\n\n**User updates in order**\n");
        for (i, update) in session.steering.iter().enumerate() {
            let _ = writeln!(task, "[update_{}] {update}", i + 1);
        }
    }
}

fn append_rechecks(task: &mut String, state: &SharedState) {
    let Some(session) = state.boost.as_ref() else {
        return;
    };
    for id in &session.recheck_blockers {
        if let Some(blocker) = state.blockers.get(id).filter(|b| !b.resolved) {
            let _ = writeln!(
                task,
                "\n[blocker:{id}] Previously blocked. Check whether it is resolved: {}",
                clip(&blocker.description, 1000)
            );
        }
    }
    for ev in state.active_counterexamples() {
        if let EvidenceKind::Counterexample {
            description,
            witness,
            ..
        } = &ev.kind
        {
            let _ = writeln!(
                task,
                "\n[counterexample:{}] Check the fix against this counterexample: {} / {}",
                ev.evidence_id,
                clip(description, 1000),
                clip(witness, 1000)
            );
        }
    }
}

/// The immutable goal keeps its original hash. Later instructions and
/// historical failure checks receive separate, stable verification IDs.
pub(super) fn review_ids(state: &SharedState) -> Vec<String> {
    let mut ids = state.goal.explicit_criteria_ids();
    if let Some(session) = state.boost.as_deref() {
        ids.extend((1..=session.steering.len()).map(|n| format!("update_{n}")));
        ids.extend(
            session
                .recheck_blockers
                .iter()
                .filter(|id| state.blockers.get(*id).is_some_and(|b| !b.resolved))
                .map(|id| format!("blocker:{id}")),
        );
        ids.extend(
            state
                .active_counterexamples()
                .map(|ev| format!("counterexample:{}", ev.evidence_id)),
        );
    }
    ids
}

pub(super) fn prepare_resume(state: &mut SharedState) {
    let Some(session) = state.boost.as_deref_mut() else {
        return;
    };
    session.recheck_blockers = state
        .blockers
        .values()
        .filter(|b| !b.resolved && b.route_id == state.active_route_id)
        .map(|b| b.blocker_id.clone())
        .collect();
    let pending = session.delivered < session.steering.len();
    // A resumed run accounts only for /inject messages accepted in that run.
    // Earlier updates remain in every task and are checked by stable ID.
    session.delivered = session.steering.len();
    if let Some(reason) = session.stop_reason.take() {
        session.gaps.retain(|g| g != &reason);
        session.stagnant_rounds = 0;
    }
    if pending || !session.recheck_blockers.is_empty() {
        request_revision(
            state,
            "续跑时有待处理的要求或阻塞，请核对当前现场并重新核验。",
        );
    }
}

pub(super) fn instructions(state: &SharedState) -> String {
    let evidence = match state.goal.verification_mode {
        VerificationMode::CitationAndEvidence => {
            "Cite substantive sources in this round. Include actual read_file, web_fetch, browser_dom_snapshot, desktop_ui_tree or screenshot receipt_ids, or a verifiable file_line_citation. A directory listing or search alone is insufficient."
        }
        VerificationMode::CodeAndTests => {
            "Identify what changed and how to build or test it. The independent verifier must run a permitted build or test. Include the relevant command and any limitations."
        }
        _ => {
            "Provide a checkable formal proof or symbolic derivation. Numeric samples do not establish a proof."
        }
    };
    format!(
        "You own the complete request, including every acceptance item. Re-read the original request and the user's updates. Inspect existing work before making further changes. {evidence} Report concrete progress, paths and evidence via submit_worker_report. Put every untested requirement or unresolved issue in remaining_gaps. Escalate a hard blocker immediately. Only cite receipts generated by this dispatch. Give each new evidence item a unique ID prefixed with r{}_ to preserve prior evidence.",
        state.current_round + 1
    )
}

pub(super) fn review_context(state: &SharedState) -> String {
    let Some(session) = state.boost.as_deref() else {
        return String::new();
    };
    let mut context = format!("\nDispatch and project context:\n{}", session.background);
    append_updates(&mut context, session);
    append_rechecks(&mut context, state);
    context
}

/// An update arriving after the last model request must cross the execution
/// boundary again before the old verdict can be used. A targeted injection
/// for a different or finished worker is never redirected to the specialist.
pub(super) fn drain_updates(
    state: &mut SharedState,
    rx: &mut Option<mpsc::UnboundedReceiver<WorkInjection>>,
    injections: &mut InjectionTracker,
) -> bool {
    let Some(session) = state.boost.as_deref() else {
        return false;
    };
    let worker_id = session.worker_id.clone();
    let mut accepted = Vec::new();
    if let Some(rx) = rx {
        while let Ok(msg) = rx.try_recv() {
            if msg
                .target_worker_id
                .as_deref()
                .is_none_or(|id| id == worker_id)
            {
                accepted.push(msg);
            }
        }
    }
    for msg in accepted {
        if let Some(ref iid) = msg.injection_id
            && !injections.record_in_context(state, iid)
        {
            continue;
        }
        if let Some(session) = state.boost.as_deref_mut() {
            session.steering.push(format_injection_text(&msg));
        }
    }
    state
        .boost
        .as_deref()
        .is_some_and(|session| session.delivered < session.steering.len())
}

/// Check for late instructions at a completion boundary. Never await while
/// holding the sender's lock. Unmanaged senders can still have a reserved
/// slot at close, so wait for the channel to be drained in that case.
pub(super) async fn final_updates(
    rx: &mut mpsc::UnboundedReceiver<WorkInjection>,
    worker_id: Option<&str>,
    seal: Option<&InjectionSeal>,
    consumed_ids: &[String],
) -> Vec<WorkInjection> {
    let mut updates = Vec::new();
    let accepts = |msg: &WorkInjection| {
        msg.target_worker_id
            .as_deref()
            .is_none_or(|id| Some(id) == worker_id)
            && msg
                .injection_id
                .as_deref()
                .is_none_or(|iid| !consumed_ids.iter().any(|existing| existing == iid))
    };
    loop {
        while let Ok(msg) = rx.try_recv() {
            if accepts(&msg) {
                updates.push(msg);
            }
        }
        if !updates.is_empty() && !rx.is_closed() {
            break;
        }
        if let Some(seal) = seal {
            seal(rx);
        } else {
            rx.close();
        }
        let Some(msg) = rx.recv().await else { break };
        if accepts(&msg) {
            updates.push(msg);
        }
    }
    updates
}

pub(super) async fn close_updates(
    state: &mut SharedState,
    rx: &mut Option<mpsc::UnboundedReceiver<WorkInjection>>,
    seal: Option<&InjectionSeal>,
    injections: &mut InjectionTracker,
) -> bool {
    let worker_id = match state.boost.as_deref() {
        Some(session) if session.delivered == session.steering.len() => {
            Some(session.worker_id.clone())
        }
        Some(_) => return true,
        None => return false,
    };
    if let (Some(worker_id), Some(rx)) = (worker_id, rx.as_mut()) {
        let updates =
            final_updates(rx, Some(&worker_id), seal, &state.consumed_injection_ids).await;
        for msg in updates {
            if let Some(ref iid) = msg.injection_id
                && !injections.record_in_context(state, iid)
            {
                continue;
            }
            if let Some(session) = state.boost.as_deref_mut() {
                session.steering.push(format_injection_text(&msg));
            }
        }
    }
    state
        .boost
        .as_deref()
        .is_some_and(|session| session.delivered < session.steering.len())
}

pub(super) fn begin_round(state: &mut SharedState, emit: &impl Fn(EventMsg)) {
    if let Some(session) = state.boost.as_mut() {
        session.sampling = None;
        session.verified = false;
        session.stop_reason = None;
        session.report_id = None;
    }
    branches::begin_execution_round(state);
    progress(state, state.current_round + 1, emit);
}

/// Called before acquiring the next lease. Keep a single checkpoint-owned
/// history, and compact against the actual size of the pending user message.
pub(super) fn prepare_dispatch(
    state: &mut SharedState,
    packet: &mut WorkPacket,
    emit: &impl Fn(EventMsg),
) {
    use crate::boost::supervisor::WORKER_HISTORY_TOKENS;
    let Some(session) = state.boost.as_mut() else {
        return;
    };
    if !session.restart_required {
        if session.history.items.is_empty() {
            return;
        }
        let available = WORKER_HISTORY_TOKENS.saturating_sub(
            openo1_protocol::approx_token_count(&packet.objective).saturating_add(4),
        );
        if ContextManager::estimate_prompt_tokens(&session.history.items) <= available {
            return;
        }
        let mut history = std::mem::take(&mut session.history).into_manager();
        history.compact_if_needed(available, 12);
        if history.estimated_tokens() <= available {
            session.history = crate::ContextSnapshot::from_manager(&history);
            return;
        }
    }
    let round = state.current_round.saturating_add(1);
    let reason = format!(
        "第 {round} 轮因上下文容量不足，已用原模型重开同角色专员会话，保留原始要求、纠偏和返修记录。"
    );
    let next_id = format!(
        "w_{}_boost_{}",
        packet.archetype.as_str(),
        Uuid::new_v4().simple()
    );
    packet.spawn_policy = SpawnPolicy::StopAndReplace {
        worker_id: std::mem::replace(&mut session.worker_id, next_id),
        reason: reason.clone(),
    };
    session.restart_required = false;
    session.last_restart = Some(reason.clone());
    session.history = Default::default();
    emit(EventMsg::Warning { message: reason });
    progress(state, round, emit);
}

pub(super) fn current_report_ready(state: &SharedState) -> bool {
    state
        .specialist_report()
        .is_some_and(|r| r.node_id == format!("r{}_single", state.current_round))
        && state
            .boost
            .as_ref()
            .is_some_and(|s| s.delivered == s.steering.len() && !s.verified)
}

pub(super) fn resume_synthesis(state: &SharedState) -> bool {
    state.boost.as_ref().is_some_and(|s| s.verified)
        && state.round_guidance.is_none()
        && TerminationGate::evaluate_readiness(state).passed
}

pub(super) fn request_revision(state: &mut SharedState, reason: &str) {
    // A persisted report may still be awaiting its verdict. Consume its
    // round before invalidating it, including on drift or a late injection.
    let mut previous = state.round_guidance.take().unwrap_or_default();
    if let Some(report) = state.specialist_report() {
        let advance = report.node_id == format!("r{}_single", state.current_round);
        if advance || state.boost.as_ref().is_some_and(|s| s.verified) {
            previous = format!(
                "Previous progress: {}\nArtifacts: {:?}\nPrevious evidence (diagnosis only): {:?} / {:?}\nRemaining gaps: {:?}",
                clip(&report.summary, 6000),
                report.artifacts,
                report.evidence_ids,
                report.receipt_ids,
                report.remaining_gaps
            );
        }
        if advance {
            state.current_round = state.current_round.saturating_add(1);
        }
    }
    let Some(session) = state.boost.as_mut() else {
        return;
    };
    session.verified = false;
    session.stagnant_rounds = 0;
    session.repair_reason = Some(reason.into());
    session.report_id = None;
    session.stop_reason = None;
    if !previous.contains(reason) {
        let _ = write!(
            previous,
            "\n{reason}\nInspect current files before continuing. Preserve earlier changes unless superseded."
        );
    }
    state.round_guidance = Some(previous);
}

/// Compare objective, content-addressed progress. Changing a UUID, rewording a
/// report, re-reading the same file or oscillating between old workspaces is
/// not progress. Retain only keys, never duplicate raw evidence in this index.
fn update_stagnation(state: &mut SharedState, source_keys: Vec<String>) {
    let Some(session) = state.boost.as_deref_mut() else {
        return;
    };
    let mut progress = false;
    if let Some(route) = state.routes.get(&state.active_route_id) {
        progress |= session
            .seen_fingerprints
            .insert(route.latest_workspace_fingerprint.clone());
    }
    let resolved = state.blockers.values().filter(|b| b.resolved).count();
    progress |= resolved > session.resolved_blockers;
    session.resolved_blockers = resolved;
    for key in source_keys {
        progress |= session.seen_evidence.insert(key);
    }
    if let Some(verdict) = state
        .verdicts
        .last()
        .filter(|v| !v.stale && v.route_id == state.active_route_id)
    {
        for criterion in &state.goal.criteria {
            if verdict.checked_criteria.contains(&criterion.id)
                && !verdict.missing_criteria.contains(&criterion.id)
            {
                progress |= session
                    .seen_evidence
                    .insert(format!("criterion:{}", criterion.id));
            }
        }
    }
    session.stagnant_rounds = if progress {
        0
    } else {
        session.stagnant_rounds.saturating_add(1)
    };
}

pub(super) fn blocker(state: &SharedState) -> Option<String> {
    let session = state.boost.as_deref()?;
    // Any blocker reported again is current, even if it reused a previous ID.
    state
        .specialist_report()
        .into_iter()
        .flat_map(|r| &r.blockers)
        .chain(
            state
                .blockers
                .values()
                .filter(|b| !session.recheck_blockers.contains(&b.blocker_id)),
        )
        .find(|b| !b.resolved && b.route_id == state.active_route_id)
        .map(|b| b.description.clone())
}

pub(super) fn stop(state: &mut SharedState, reason: String, emit: &impl Fn(EventMsg)) {
    if let Some(session) = state.boost.as_deref_mut() {
        session.stop_reason = Some(reason.clone());
    }
    emit(EventMsg::Warning { message: reason });
}

/// A provider error is not a defect in the specialist's work. Preserve
/// usable results for explicit resume instead of switching providers or
/// repeating a potentially side-effecting operation.
pub(super) fn model_failure(
    state: &mut SharedState,
    worker: &crate::boost::supervisor::WorkerSnapshot,
    emit: &impl Fn(EventMsg),
) {
    use crate::boost::supervisor::WorkerModelFailure;
    let Some(failure) = worker.model_failure else {
        return;
    };
    let Some(session) = state.boost.as_mut() else {
        return;
    };
    let stage = match worker.archetype {
        WorkerArchetype::Verifier => "独立核验",
        WorkerArchetype::Synthesizer => "综合交付",
        _ => "专员执行",
    };
    let reason = match failure {
        WorkerModelFailure::ContextFull if worker.worker_id == session.worker_id => {
            session.restart_required = true;
            session.history = Default::default();
            "请求超出模型上下文容量，续跑时将用原模型重开同角色会话。"
        }
        WorkerModelFailure::ContextFull => "请求超出模型上下文容量，请检查该角色的模型配置。",
        WorkerModelFailure::QuotaOrRateLimit => "供应商额度不足或请求受限，请检查额度或稍后续跑。",
        WorkerModelFailure::AccessDenied => "供应商拒绝访问，请检查该角色的模型权限和连接配置。",
        WorkerModelFailure::Unsupported => {
            "模型或请求配置未被接受，请检查接口、工具和思考强度是否兼容。"
        }
        WorkerModelFailure::RequestFailed => "模型请求失败，已保留当前进度，可在恢复连接后续跑。",
    };
    stop(state, format!("{stage}暂停。{reason}"), emit);
}

pub(super) enum Next {
    Synthesize,
    Repair,
    Blocked,
}

pub(super) fn evaluate(
    state: &mut SharedState,
    source_keys: Vec<String>,
    emit: &impl Fn(EventMsg),
) -> Next {
    let gate = TerminationGate::evaluate_readiness(state);
    let pending = state
        .boost
        .as_ref()
        .is_some_and(|s| s.delivered < s.steering.len());
    let blocker = blocker(state);
    let passed = gate.passed && !pending && blocker.is_none();
    emit(EventMsg::GateEvaluated {
        run_id: state.run_id.clone(),
        gate_name: "reorganization_gate".into(),
        passed,
        reason: gate.reason,
        score_bps: if passed { 10_000 } else { 0 },
    });
    state.reorg_rounds = state.reorg_rounds.saturating_add(1);
    state.current_round = state.current_round.saturating_add(1);
    if passed {
        let session = state.boost.as_mut().unwrap();
        session.gaps.clear();
        session.repair_reason = None;
        session.recheck_blockers.clear();
        session.stagnant_rounds = 0;
        session.verified = true;
        state.round_guidance = None;
        progress(state, state.current_round, emit);
        return Next::Synthesize;
    }
    update_stagnation(state, source_keys);
    let mut gaps = Vec::new();
    let mut note = String::new();
    if let Some(report) = state.specialist_report() {
        note.push_str(&format!(
            "Previous progress: {}\nReported evidence: {:?} / {:?}\nArtifacts: {:?}\n",
            clip(&report.summary, 6000),
            report.evidence_ids,
            report.receipt_ids,
            report.artifacts
        ));
        gaps.extend(report.remaining_gaps.iter().cloned());
    }
    if pending {
        gaps.push("新收到的用户要求需要专员处理并重新核验。".into());
    }
    if let Some(v) = state.latest_valid_verdict_for(&state.active_route_id) {
        note.push_str(&format!(
            "Independent review: {}\nReview evidence: {:?} / {:?}\n",
            v.summary, v.evidence_ids, v.receipt_ids
        ));
        gaps.extend(v.blocking_issues.iter().cloned());
        if !v.passed && !v.summary.is_empty() && gaps.is_empty() {
            gaps.push(v.summary.clone());
        }
        for c in &state.goal.criteria {
            if c.origin == crate::CriterionOrigin::UserExplicit
                && c.required_for_completion
                && (!v.checked_criteria.contains(&c.id) || v.missing_criteria.contains(&c.id))
            {
                gaps.push(format!("[{}] {}", c.id, c.description));
            }
        }
    } else if !pending {
        gaps.push("本轮未取得可用的独立核验结论。请核对报告中的证据、回执与工作区。".into());
    }
    if gaps.is_empty() {
        gaps.extend(gate.missing_items);
    }
    let mut unique = std::collections::HashSet::new();
    gaps.retain(|g| !g.trim().is_empty() && unique.insert(g.clone()));
    let session = state.boost.as_mut().unwrap();
    session.gaps = gaps;
    session.repair_reason = Some(session.gaps.join("\n"));
    note.push_str("Unfinished requirements and concrete defects:\n");
    note.push_str(&session.gaps.join("\n"));
    note.push_str("\nRecheck the relevant files. Address the defects in the existing work and cite fresh evidence. Previous receipt IDs are for diagnosis only.");
    state.round_guidance = Some(note);
    if pending {
        session.stagnant_rounds = 0;
    }
    let stagnant = session.stagnant_rounds >= state.profile.stagnation_window.max(2);
    let next = if let Some(blocker) = blocker {
        stop(state, format!("专员报告阻塞。{blocker}"), emit);
        Next::Blocked
    } else if stagnant {
        stop(
            state,
            "连续两轮没有新的实质证据、已解决的阻塞或工作区进展，已停止重复返修。".into(),
            emit,
        );
        Next::Blocked
    } else {
        Next::Repair
    };
    progress(state, state.current_round, emit);
    next
}

pub(super) fn verdict(result: &ModuleResult) -> Option<&VerificationVerdict> {
    result.state_patches.iter().find_map(|patch| match patch {
        StatePatch::SubmitVerificationVerdict { verdict } => Some(verdict),
        _ => None,
    })
}

pub(super) fn submit(
    state: &mut SharedState,
    mut result: ModuleResult,
    ids: &[String],
    emit: &impl Fn(EventMsg),
) {
    if state.is_boost() || state.is_swarm() {
        for patch in &mut result.state_patches {
            if let StatePatch::SubmitVerificationVerdict { verdict } = patch {
                for id in review_ids(state) {
                    if !verdict.checked_criteria.contains(&id)
                        && !verdict.missing_criteria.contains(&id)
                    {
                        verdict.missing_criteria.push(id);
                    }
                }
                if result
                    .evidence
                    .iter()
                    .any(|e| matches!(&e.kind, EvidenceKind::Counterexample { .. }))
                {
                    verdict
                        .blocking_issues
                        .push("核验者发现了新反例，需要返修并重新核对。".into());
                }
            }
        }
        crate::boost::verifiers::enforce_boost_evidence(state, &mut result, ids);
        if let Some(verdict) = verdict(&result).filter(|v| {
            v.passed && !v.stale && v.workspace_remained_clean && v.blocking_issues.is_empty()
        }) && let Some(session) = &state.boost
        {
            let note = format!("独立核验通过，判决 {}", verdict.verdict_id);
            for id in &session.recheck_blockers {
                if state.blockers.get(id).is_some_and(|b| !b.resolved) {
                    result.state_patches.push(StatePatch::ResolveBlocker {
                        blocker_id: id.clone(),
                        resolution_note: note.clone(),
                    });
                }
            }
        }
    }
    if let Err(err) = state.apply_module_result(result) {
        emit(EventMsg::Warning {
            message: format!("核验判决未通过运行时校验。{err}"),
        });
    }
}
