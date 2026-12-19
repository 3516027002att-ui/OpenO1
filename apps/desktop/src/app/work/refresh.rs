//! Coalesce a burst into one list read plus at most one pending follow-up.
//! Legacy daemons can finish the event bridge before committing a final row.

use std::collections::HashSet;

use super::WorkView;
use crate::api::dto::{TokenUsage, WorkRecord, WorkStatus};

const MIN_INTERVAL_MS: u64 = 350;
const RECHECK_MS: [u64; 2] = [700, 2_500];
const MAX_WATCHED: usize = 128;

#[derive(Debug, Clone, Default)]
pub struct Refresh {
    dirty: bool,
    next_ms: u64,
    retry_ms: u64,
    recheck: usize,
    waiting: HashSet<String>,
    overflow: bool,
    detail: bool,
    diff: bool,
}

impl Refresh {
    pub fn changed(&mut self) {
        self.dirty = true;
    }

    pub fn request_diff(&mut self) {
        self.diff = true;
    }

    pub(super) fn awaiting_diff(&self) -> bool {
        self.diff
    }

    pub(crate) fn forget_diff(&mut self) {
        self.diff = false;
    }

    pub(super) fn listed(&mut self, id: &str, found: bool) {
        self.detail |= !found && (self.diff || self.waiting.contains(id) || self.overflow);
    }

    pub(super) fn request_detail(&mut self) {
        self.detail = true;
    }

    pub(super) fn forget_detail(&mut self) {
        self.detail = false;
    }

    pub fn detail_due(&self) -> bool {
        self.detail && !self.dirty
    }

    pub fn diff_due(&self) -> bool {
        self.diff && !self.dirty
    }

    pub fn finished_turn(&mut self, id: &str) {
        self.changed();
        if self.waiting.len() < MAX_WATCHED {
            self.waiting.insert(id.to_owned());
        } else {
            self.overflow = true;
        }
        self.recheck = 0;
    }

    pub fn persisted(&mut self, id: &str) {
        self.waiting.remove(id);
        self.changed();
    }

    pub fn deadline(&self) -> Option<u64> {
        if self.dirty {
            Some(self.next_ms)
        } else {
            (self.overflow || !self.waiting.is_empty()).then_some(self.next_ms.max(self.retry_ms))
        }
    }

    pub(super) fn started(&mut self, now: u64) {
        self.dirty = false;
        self.next_ms = now.saturating_add(MIN_INTERVAL_MS);
    }

    pub fn completed(&mut self, rows: &[WorkRecord], now: u64) {
        if self.dirty {
            return;
        }
        if !self.waiting.is_empty() {
            for row in rows {
                if matches!(
                    row.status,
                    WorkStatus::Completed
                        | WorkStatus::Cancelled
                        | WorkStatus::Failed
                        | WorkStatus::InterruptedResumable
                        | WorkStatus::Paused
                ) {
                    self.waiting.remove(&row.id);
                }
            }
        }
        if self.waiting.is_empty() && !self.overflow {
            return;
        }
        if let Some(delay) = RECHECK_MS.get(self.recheck) {
            self.retry_ms = now.saturating_add(*delay);
            self.recheck += 1;
        } else {
            self.waiting.clear();
            self.overflow = false;
        }
    }
}

impl WorkView {
    pub fn persisted(&mut self, id: &str) {
        self.refresh.persisted(id);
        if self.selected.as_deref() == Some(id) {
            self.review_state_changed();
        }
    }

    // Show the observed deltas separately from the stored counter. Neither
    // REST nor replay provides a watermark permitting addition to a snapshot.
    pub fn observe_usage(&mut self, delta: TokenUsage) {
        let observed = self.live_usage.get_or_insert_with(TokenUsage::default);
        observed.input_tokens = observed.input_tokens.saturating_add(delta.input_tokens);
        observed.output_tokens = observed.output_tokens.saturating_add(delta.output_tokens);
        observed.cached_input_tokens = observed
            .cached_input_tokens
            .saturating_add(delta.cached_input_tokens);
        observed.total_tokens = observed.total_tokens.saturating_add(delta.total_tokens);
    }
}
