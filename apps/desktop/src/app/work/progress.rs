//! A turn may start before the POST that created its Work returns. Retain
//! only the latest public snapshot per Work, independent of the inspector.
use std::collections::HashMap;

use serde::Deserialize;
use serde_json::Value;

use crate::api::dto::{EventMsg, EventScope, OrchestrationProfileKind, WorkRecord, WorkStatus};

#[derive(Clone, Debug, Default, Deserialize)]
pub(crate) struct Boost {
    pub route: String,
    pub reason: String,
    pub round: u64,
    pub sampling: Option<openo1_protocol::reasoning::SamplingSnapshot>,
    pub repair_reason: Option<String>,
    #[serde(default)]
    pub gaps: Vec<String>,
    pub stagnant_rounds: u64,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct Verification {
    pub round: Option<u64>,
    pub passed: bool,
    pub workspace_remained_clean: bool,
    pub summary: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default)]
pub(crate) struct Steering {
    #[serde(skip)]
    pub pending: u64,
    pub delivered: u64,
    pub undelivered: u64,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Progress {
    pub boost: Option<Boost>,
    pub verification: Option<Verification>,
    pub steering: Steering,
}

#[derive(Clone, Debug, Default)]
struct Entry {
    scope: EventScope,
    seq: u64,
    delivery_seq: u64,
    progress: Progress,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ProgressCache {
    live: HashMap<String, Entry>,
    // Decode the selected task's final result on REST updates, never on a frame tick.
    saved: Option<(String, u64, Progress)>,
}

fn active(work: &WorkRecord) -> bool {
    matches!(
        work.status,
        WorkStatus::Queued | WorkStatus::Running | WorkStatus::WaitingApproval
    )
}

impl ProgressCache {
    pub fn has_delivery_after(&self, id: &str, seq: u64) -> bool {
        self.live.get(id).is_some_and(|e| e.delivery_seq > seq)
    }

    pub fn clear(&mut self) {
        self.live.clear();
        self.saved = None;
    }

    pub fn observe(&mut self, scope: &EventScope, id: &str, seq: u64, event: &EventMsg) {
        match event {
            // The runtime publishes this before opening the injection channel.
            // On resume, queued updates can already arrive before TurnStarted.
            EventMsg::WorkStateChanged { work_id, status }
                if work_id == id && status == "running" =>
            {
                self.live.remove(id);
                if self.saved.as_ref().is_some_and(|(saved, ..)| saved == id) {
                    self.saved = None;
                }
                return;
            }
            EventMsg::BoostProgress { run_id, .. }
            | EventMsg::VerificationRecorded { run_id, .. }
            | EventMsg::WorkSteering { run_id, .. }
                if run_id == id => {}
            _ => return,
        }
        // Only an insertion scans for the oldest entry. Token and tool deltas
        // never touch this table. A repeated SSE sequence is rejected upstream.
        const MAX_RECENT: usize = 32;
        if !self.live.contains_key(id) {
            if self.live.len() >= MAX_RECENT
                && let Some(old) = self
                    .live
                    .iter()
                    .min_by_key(|(_, v)| v.seq)
                    .map(|(k, _)| k.clone())
            {
                self.live.remove(&old);
            }
            self.live.insert(
                id.to_owned(),
                Entry {
                    scope: scope.clone(),
                    ..Default::default()
                },
            );
        }
        let entry = self.live.get_mut(id).expect("inserted above");
        if entry.scope.project_id != scope.project_id || entry.scope.chat_id != scope.chat_id {
            return;
        }
        entry.seq = seq;
        let progress = &mut entry.progress;
        match event {
            EventMsg::BoostProgress {
                route,
                reason,
                round,
                sampling,
                repair_reason,
                gaps,
                stagnant_rounds,
                ..
            } => {
                progress.boost = Some(Boost {
                    route: route.clone(),
                    reason: reason.clone(),
                    round: *round,
                    sampling: *sampling,
                    repair_reason: repair_reason.clone(),
                    gaps: gaps.clone(),
                    stagnant_rounds: *stagnant_rounds,
                });
            }
            EventMsg::VerificationRecorded {
                passed,
                workspace_remained_clean,
                summary,
                ..
            } => {
                progress.verification = Some(Verification {
                    round: progress.boost.as_ref().map(|b| b.round),
                    passed: *passed,
                    workspace_remained_clean: *workspace_remained_clean,
                    summary: summary.clone(),
                });
            }
            EventMsg::WorkSteering { status, count, .. } => {
                let s = &mut progress.steering;
                match status.as_str() {
                    "queued" => s.pending = s.pending.saturating_add(*count),
                    "delivered" => {
                        entry.delivery_seq = seq;
                        s.pending = s.pending.saturating_sub(*count);
                        s.delivered = s.delivered.saturating_add(*count);
                    }
                    "undelivered" => {
                        entry.delivery_seq = seq;
                        s.pending = s.pending.saturating_sub(*count);
                        s.undelivered = s.undelivered.saturating_add(*count);
                    }
                    _ => {}
                }
            }
            _ => unreachable!(),
        }
    }

    pub fn restore(&mut self, work: Option<&WorkRecord>) {
        let Some(work) = work.filter(|work| !active(work)) else {
            self.saved = None;
            return;
        };
        let Some(result) = &work.result else {
            self.saved = None;
            return;
        };
        if self
            .saved
            .as_ref()
            .is_some_and(|(id, ts, _)| *id == work.id && *ts == work.updated_at_ms)
        {
            return;
        }
        let field = |key| {
            result.get(key).filter(|v| {
                v.get("run_id")
                    .is_none_or(|id| id.as_str() == Some(work.id.as_str()))
            })
        };
        let mut progress = Progress {
            steering: field("steering")
                .and_then(|v| Steering::deserialize(v).ok())
                .unwrap_or_default(),
            ..Default::default()
        };
        if work.execution_tier == OrchestrationProfileKind::Boost {
            progress.boost = field("boost_progress").and_then(|v| Boost::deserialize(v).ok());
            progress.verification =
                field("verification").and_then(|v| Verification::deserialize(v).ok());
            if let Some(boost) = &mut progress.boost
                && let Some(items) = result.get("remaining_gaps").and_then(Value::as_array)
            {
                // Includes final checkpoint or workspace issues that arose after verification.
                boost.gaps = items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect();
            }
        }
        self.saved = Some((work.id.clone(), work.updated_at_ms, progress));
    }

    pub fn get(&self, work: &WorkRecord) -> Option<&Progress> {
        if !active(work)
            && let Some((id, updated, saved)) = &self.saved
            && *id == work.id
            && *updated == work.updated_at_ms
        {
            return Some(saved);
        }
        self.live
            .get(&work.id)
            .filter(|entry| {
                entry.scope.project_id == work.project_id
                    && entry.scope.chat_id == work.parent_chat_id
            })
            .map(|entry| &entry.progress)
    }
}
