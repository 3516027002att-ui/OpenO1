//! The selected Work has a single public main-agent stream. Its ephemeral
//! text is never written to settings, used as a prompt or replayed from logs.
use crate::api::dto::{EventMsg, EventScope, StartWorkRequest, WorkRecord, WorkStatus};
use crate::app::thinking::Reasoning;
use std::collections::HashMap;

impl super::WorkView {
    /// Deletion, unlike navigation, must also retire a disclosure parked
    /// while its parent chat was not the selected one.
    pub(crate) fn forget_chat_transcript(&mut self, chat: &str) {
        if self.transcript.owner.as_ref().and_then(|s| s.chat_id.as_deref()) == Some(chat) {
            self.transcript = Live::default();
        }
        if self.pending_start.as_ref().and_then(|p| p.parent.as_deref()) == Some(chat) {
            self.pending_start = None;
        }
    }
}

/// A task may stream before the create response. Keep the matching project's
/// new main turns only while that one POST is in flight. The server chooses
/// the id, so a concurrent task must not claim the prefix on its behalf.
#[derive(Clone, Debug)]
pub(crate) struct PendingStart {
    project: Option<String>,
    parent: Option<String>,
    turns: HashMap<String, Live>,
}

impl PendingStart {
    pub fn new(req: &StartWorkRequest) -> Self {
        Self {
            project: req.project_id.clone(),
            parent: req.parent_chat_id.clone(),
            turns: HashMap::new(),
        }
    }

    pub fn observe(&mut self, id: &str, scope: &EventScope, seq: u64, event: &EventMsg) {
        if scope.worker_id.is_some()
            || self.project != scope.project_id
            || self.parent != scope.chat_id
        {
            return;
        }
        if matches!(event, EventMsg::TurnStarted { .. }) {
            self.turns.insert(id.to_owned(), Live::default());
        }
        if let Some(live) = self.turns.get_mut(id) {
            live.observe(scope, seq, event);
        }
    }

    pub fn confirmed(mut self, work: &WorkRecord) -> Option<Live> {
        self.turns
            .remove(&work.id)
            .filter(|live| live.belongs(work))
    }
}

#[derive(Clone, Default)]
pub(crate) struct Live {
    owner: Option<EventScope>,
    pub signal: u64,
    pub reasoning: Reasoning,
    pub message: String,
    pub streaming: bool,
    turn: Option<String>,
    gap: bool,
}

impl std::fmt::Debug for Live {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Live")
            .field("signal", &self.signal)
            .finish_non_exhaustive()
    }
}

impl Live {
    pub fn for_task(&self, id: &str) -> bool {
        self.owner.as_ref().and_then(|s| s.work_id.as_deref()) == Some(id)
    }

    /// Navigation may temporarily remove the selected row. Keep its existing
    /// disclosure only, never accumulate unrelated background task output.
    pub fn park(&mut self) {
        self.message = String::new();
        if !self.reasoning.visible() {
            *self = Self::default();
        }
    }

    pub fn observe_parked(&mut self, scope: &EventScope, event: &EventMsg) {
        if self.owner.as_ref() != Some(scope) {
            return;
        }
        match event {
            EventMsg::TurnStarted { .. } => *self = Self::default(),
            EventMsg::AgentReasoningDelta { delta } if !delta.trim().is_empty() => {
                // The off-screen text isn't collected. A missed prefix cannot
                // be filled by a history request when the user returns.
                self.reasoning.incomplete = true;
                self.reasoning.end_step();
            }
            EventMsg::AgentMessage { .. } | EventMsg::ToolCallEnd { .. } => self.reasoning.end_step(),
            EventMsg::TurnComplete { .. } | EventMsg::TurnAborted { .. } => self.streaming = false,
            _ => {}
        }
    }

    pub fn belongs(&self, work: &WorkRecord) -> bool {
        self.owner.as_ref().is_some_and(|scope| {
            scope.work_id.as_ref() == Some(&work.id)
                && scope.project_id == work.project_id
                && scope.chat_id == work.parent_chat_id
        })
    }

    pub fn interrupt(&mut self) {
        if self.streaming {
            self.reasoning.incomplete = true;
            self.message.clear();
        }
    }

    pub fn resync(&mut self) {
        // Resume currently reuses the Work id as turn_id. A missed start
        // cannot be disproven by an equal id. Preserve the readable prefix
        // until another delta actually arrives, then begin a separate tail.
        self.interrupt();
        if !self.streaming {
            // After a missed lifecycle, an old completed run cannot vouch
            // for the latest run, even if their Work ids are identical.
            *self = Self::default();
        }
        self.gap = true;
    }

    pub fn reconcile(&mut self, work: &WorkRecord) {
        if self.belongs(work)
            && !matches!(
                work.status,
                WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval
            )
        {
            self.streaming = false;
            self.message.clear();
        }
    }

    pub fn observe(&mut self, scope: &EventScope, seq: u64, event: &EventMsg) {
        use EventMsg::*;
        // Only committed events can invalidate the durable page. Never
        // fetch on each delta, or compare an SSE cursor to a database seq.
        match event {
            AgentMessageDelta { .. } | AgentReasoningDelta { .. } => {}
            AgentMessage { .. }
            | ToolCallEnd { .. }
            | WorkStateChanged { .. }
            | OrchestrationPhaseChanged { .. }
            | WorkerLifecycle { .. }
            | WorkSteering { .. }
            | BoostProgress { .. }
            | VerificationRecorded { .. }
            | PlanUpdate(_)
            | TurnStarted { .. }
            | TurnComplete { .. }
            | TurnAborted { .. } => {
                self.signal = seq;
            }
            _ => return,
        }
        if scope.worker_id.is_some() {
            return;
        }
        match event {
            TurnStarted { turn_id } => {
                *self = Self {
                    owner: Some(scope.clone()),
                    turn: Some(turn_id.clone()),
                    signal: seq,
                    streaming: true,
                    ..Default::default()
                };
            }
            AgentMessageDelta { delta } | AgentReasoningDelta { delta } if !delta.is_empty() => {
                if self.owner.as_ref() != Some(scope) || self.gap || !self.streaming {
                    *self = Self {
                        owner: Some(scope.clone()),
                        signal: self.signal,
                        reasoning: Reasoning::interrupted(),
                        ..Default::default()
                    };
                }
                self.streaming = true;
                if matches!(event, AgentReasoningDelta { .. }) {
                    self.reasoning.append(delta);
                } else {
                    self.message.push_str(delta);
                }
            }
            AgentMessage { .. } if self.owner.as_ref() == Some(scope) => {
                self.message.clear();
                self.reasoning.end_step();
            }
            ToolCallEnd { .. } if self.owner.as_ref() == Some(scope) => self.reasoning.end_step(),
            TurnComplete { turn_id, .. } | TurnAborted { turn_id, .. }
                if self.owner.as_ref() == Some(scope)
                    && self.turn.as_ref().is_none_or(|id| id == turn_id) =>
            {
                self.streaming = false;
                self.message.clear();
            }
            _ => {}
        }
    }
}
