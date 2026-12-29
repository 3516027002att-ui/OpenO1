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
    step_has_delta: bool,
    /// `(sse_seq, reasoning_byte_len)` recorded at each committed `AgentReasoning`.
    /// Lets the UI hide already-fetched `Kind::Reasoning` steps without duplication or flicker.
    committed_steps: std::collections::VecDeque<(u64, usize)>,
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

    pub fn unpersisted_reasoning(&self, observed_signal: Option<u64>) -> &str {
        let full = self.reasoning.text();
        let Some(observed) = observed_signal else {
            return full;
        };
        let committed_len = self
            .committed_steps
            .iter()
            .rev()
            .find(|(seq, _)| *seq <= observed)
            .map_or(0, |(_, len)| *len);
        let start = full.floor_char_boundary(committed_len.min(full.len()));
        full[start..].trim_start()
    }

    pub fn observe(&mut self, scope: &EventScope, seq: u64, event: &EventMsg) {
        use EventMsg::*;
        // Only committed events can invalidate the durable page. Never
        // fetch on each delta, or compare an SSE cursor to a database seq.
        match event {
            AgentMessageDelta { .. } | AgentReasoningDelta { .. } => {}
            AgentMessage { .. }
            | AgentReasoning { .. }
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
                    self.step_has_delta = true;
                    self.reasoning.append(delta);
                } else {
                    self.message.push_str(delta);
                }
            }
            AgentReasoning { text } if !text.trim().is_empty() => {
                if self.owner.as_ref() != Some(scope) || self.gap {
                    *self = Self {
                        owner: Some(scope.clone()),
                        signal: seq,
                        streaming: true,
                        ..Default::default()
                    };
                }
                if !std::mem::take(&mut self.step_has_delta) {
                    self.reasoning.append(text);
                }
                self.reasoning.end_step();
                if self.committed_steps.len() >= 128 {
                    self.committed_steps.pop_front();
                }
                self.committed_steps
                    .push_back((seq, self.reasoning.text().len()));
            }
            AgentMessage { .. } if self.owner.as_ref() == Some(scope) => {
                self.message.clear();
                self.step_has_delta = false;
                self.reasoning.end_step();
            }
            ToolCallEnd { .. } if self.owner.as_ref() == Some(scope) => {
                self.step_has_delta = false;
                self.reasoning.end_step();
            }
            TurnComplete { turn_id, .. } | TurnAborted { turn_id, .. }
                if self.owner.as_ref() == Some(scope)
                    && self.turn.as_ref().is_none_or(|id| id == turn_id) =>
            {
                self.streaming = false;
                self.step_has_delta = false;
                self.message.clear();
            }
            _ => {}
        }
    }
}
