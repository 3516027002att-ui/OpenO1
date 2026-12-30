use std::collections::BTreeMap;

use openo1_protocol::BudgetMode;
use openo1_protocol::TokenUsage;
use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

use crate::types::WorkerArchetype;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveBudget {
    pub total_token_limit: u64,
    pub total_tool_call_limit: usize,
    pub total_wall_ms_limit: u64,
    /// Basis points (0..=10000) locked exclusively for Verifier / Synthesizer.
    pub verifier_reserve_bps: u16,
    /// Optional 3-mode token budget contract (`OutputTokens | TotalTokens | Unlimited`).
    /// New runs store an explicit mode. A missing mode in a legacy checkpoint
    /// keeps its original numeric token, tool call and wall time limits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub budget_mode: Option<BudgetMode>,
}

impl Default for EffectiveBudget {
    fn default() -> Self {
        Self::with_mode(BudgetMode::default())
    }
}

impl EffectiveBudget {
    pub fn with_mode(mode: BudgetMode) -> Self {
        // These companion limits apply only to a metered Work. Unlimited
        // bypasses all three checks while still recording actual consumption.
        Self {
            total_token_limit: u64::MAX,
            total_tool_call_limit: 120,
            total_wall_ms_limit: 300_000,
            verifier_reserve_bps: 2500,
            budget_mode: None,
        }
        .with_budget_mode(mode)
    }

    pub fn with_budget_mode(mut self, mode: BudgetMode) -> Self {
        self.budget_mode = Some(mode);
        self.total_token_limit = match mode {
            BudgetMode::OutputTokens(limit) | BudgetMode::TotalTokens(limit) => limit,
            BudgetMode::Unlimited => u64::MAX,
        };
        self
    }

    pub const fn effective_mode(&self) -> BudgetMode {
        match self.budget_mode {
            Some(mode) => mode,
            None => BudgetMode::TotalTokens(self.total_token_limit),
        }
    }

    pub const fn verifier_token_floor(&self) -> u64 {
        let bps = self.verifier_reserve_bps as u64;
        let clamped = if bps > 10_000 { 10_000 } else { bps };
        match self.effective_mode() {
            BudgetMode::OutputTokens(limit) | BudgetMode::TotalTokens(limit) => {
                limit.saturating_mul(clamped) / 10_000
            }
            BudgetMode::Unlimited => 0,
        }
    }

    pub const fn verifier_tool_call_floor(&self) -> usize {
        if matches!(self.effective_mode(), BudgetMode::Unlimited) {
            return 0;
        }
        let bps = self.verifier_reserve_bps as usize;
        let clamped = if bps > 10_000 { 10_000 } else { bps };
        self.total_tool_call_limit.saturating_mul(clamped) / 10_000
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetReservation {
    pub reservation_id: String,
    pub holder: WorkerArchetype,
    pub reserved_tokens: u64,
    pub reserved_tool_calls: usize,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BudgetError {
    #[error(
        "insufficient token budget for {archetype:?}: requested {requested}, available {available}"
    )]
    InsufficientTokens {
        archetype: WorkerArchetype,
        requested: u64,
        available: u64,
    },
    #[error(
        "insufficient tool call budget for {archetype:?}: requested {requested}, available {available}"
    )]
    InsufficientToolCalls {
        archetype: WorkerArchetype,
        requested: usize,
        available: usize,
    },
    #[error("duplicate reservation id '{0}'")]
    DuplicateReservation(String),
    #[error("unknown reservation id '{0}'")]
    UnknownReservation(String),
}

/// Two-phase budget accounting ledger (`reserve` -> `commit` / `commit_usage` / `release`)
/// supporting 3-mode `BudgetMode` (`OutputTokens | TotalTokens | Unlimited`), fine-grained
/// input/output/cached token accounting, and a locked verification reserve floor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BudgetLedger {
    pub budget: EffectiveBudget,
    /// Metered tokens spent against the active [`BudgetMode`] (`output_tokens` in `OutputTokens`
    /// mode, `total_tokens` in `TotalTokens` / `Unlimited` mode).
    pub spent_tokens: u64,
    #[serde(default)]
    pub spent_input_tokens: u64,
    #[serde(default)]
    pub spent_output_tokens: u64,
    #[serde(default)]
    pub spent_cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub spent_cache_reported_input_tokens: u64,
    #[serde(default)]
    pub spent_total_tokens: u64,
    pub spent_tool_calls: usize,
    pub verifier_spent_tokens: u64,
    #[serde(default)]
    pub verifier_spent_input_tokens: u64,
    #[serde(default)]
    pub verifier_spent_output_tokens: u64,
    #[serde(default)]
    pub verifier_spent_cached_input_tokens: Option<u64>,
    #[serde(default)]
    pub verifier_spent_cache_reported_input_tokens: u64,
    #[serde(default)]
    pub verifier_spent_total_tokens: u64,
    pub verifier_spent_tool_calls: usize,
    pub elapsed_wall_ms: u64,
    pub active_reservations: BTreeMap<String, BudgetReservation>,
    pub exhaustion_events: Vec<String>,
}

impl<'de> Deserialize<'de> for BudgetLedger {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct RawBudgetLedger {
            budget: EffectiveBudget,
            spent_tokens: u64,
            #[serde(default)]
            spent_input_tokens: u64,
            #[serde(default)]
            spent_output_tokens: u64,
            #[serde(default)]
            spent_cached_input_tokens: Option<u64>,
            #[serde(default)]
            spent_cache_reported_input_tokens: Option<u64>,
            #[serde(default)]
            spent_total_tokens: u64,
            spent_tool_calls: usize,
            verifier_spent_tokens: u64,
            #[serde(default)]
            verifier_spent_input_tokens: u64,
            #[serde(default)]
            verifier_spent_output_tokens: u64,
            #[serde(default)]
            verifier_spent_cached_input_tokens: Option<u64>,
            #[serde(default)]
            verifier_spent_cache_reported_input_tokens: Option<u64>,
            #[serde(default)]
            verifier_spent_total_tokens: u64,
            verifier_spent_tool_calls: usize,
            elapsed_wall_ms: u64,
            active_reservations: BTreeMap<String, BudgetReservation>,
            exhaustion_events: Vec<String>,
        }
        fn normalize_cache(
            cached: Option<u64>,
            reported: Option<u64>,
            input: u64,
        ) -> (Option<u64>, u64) {
            match reported {
                Some(r) => (cached, r),
                None => match cached {
                    Some(hits) if hits > 0 => (Some(hits), input),
                    _ => (None, 0),
                },
            }
        }
        let raw = RawBudgetLedger::deserialize(deserializer)?;
        let (spent_cached_input_tokens, spent_cache_reported_input_tokens) = normalize_cache(
            raw.spent_cached_input_tokens,
            raw.spent_cache_reported_input_tokens,
            raw.spent_input_tokens,
        );
        let (verifier_spent_cached_input_tokens, verifier_spent_cache_reported_input_tokens) =
            normalize_cache(
                raw.verifier_spent_cached_input_tokens,
                raw.verifier_spent_cache_reported_input_tokens,
                raw.verifier_spent_input_tokens,
            );
        Ok(Self {
            budget: raw.budget,
            spent_tokens: raw.spent_tokens,
            spent_input_tokens: raw.spent_input_tokens,
            spent_output_tokens: raw.spent_output_tokens,
            spent_cached_input_tokens,
            spent_cache_reported_input_tokens,
            spent_total_tokens: raw.spent_total_tokens,
            spent_tool_calls: raw.spent_tool_calls,
            verifier_spent_tokens: raw.verifier_spent_tokens,
            verifier_spent_input_tokens: raw.verifier_spent_input_tokens,
            verifier_spent_output_tokens: raw.verifier_spent_output_tokens,
            verifier_spent_cached_input_tokens,
            verifier_spent_cache_reported_input_tokens,
            verifier_spent_total_tokens: raw.verifier_spent_total_tokens,
            verifier_spent_tool_calls: raw.verifier_spent_tool_calls,
            elapsed_wall_ms: raw.elapsed_wall_ms,
            active_reservations: raw.active_reservations,
            exhaustion_events: raw.exhaustion_events,
        })
    }
}

impl BudgetLedger {
    pub fn new(budget: EffectiveBudget) -> Self {
        Self {
            budget,
            spent_tokens: 0,
            spent_input_tokens: 0,
            spent_output_tokens: 0,
            spent_cached_input_tokens: None,
            spent_cache_reported_input_tokens: 0,
            spent_total_tokens: 0,
            spent_tool_calls: 0,
            verifier_spent_tokens: 0,
            verifier_spent_input_tokens: 0,
            verifier_spent_output_tokens: 0,
            verifier_spent_cached_input_tokens: None,
            verifier_spent_cache_reported_input_tokens: 0,
            verifier_spent_total_tokens: 0,
            verifier_spent_tool_calls: 0,
            elapsed_wall_ms: 0,
            active_reservations: BTreeMap::new(),
            exhaustion_events: Vec::new(),
        }
    }

    pub const fn effective_mode(&self) -> BudgetMode {
        self.budget.effective_mode()
    }

    pub const fn spent_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.spent_input_tokens,
            output_tokens: self.spent_output_tokens,
            cached_input_tokens: self.spent_cached_input_tokens,
            cache_reported_input_tokens: self.spent_cache_reported_input_tokens,
            total_tokens: if self.spent_total_tokens > 0 {
                self.spent_total_tokens
            } else {
                self.spent_tokens
            },
        }
    }

    pub const fn verifier_spent_usage(&self) -> TokenUsage {
        TokenUsage {
            input_tokens: self.verifier_spent_input_tokens,
            output_tokens: self.verifier_spent_output_tokens,
            cached_input_tokens: self.verifier_spent_cached_input_tokens,
            cache_reported_input_tokens: self.verifier_spent_cache_reported_input_tokens,
            total_tokens: if self.verifier_spent_total_tokens > 0 {
                self.verifier_spent_total_tokens
            } else {
                self.verifier_spent_tokens
            },
        }
    }

    pub const fn metered_tokens_for_usage(&self, usage: TokenUsage) -> u64 {
        match self.effective_mode() {
            BudgetMode::OutputTokens(_) => usage.output_tokens,
            BudgetMode::TotalTokens(_) | BudgetMode::Unlimited => {
                if usage.total_tokens > 0 {
                    usage.total_tokens
                } else {
                    usage.input_tokens.saturating_add(usage.output_tokens)
                }
            }
        }
    }

    pub const fn consumed_bps(&self) -> Option<u16> {
        self.effective_mode().consumed_bps(self.spent_usage())
    }

    pub const fn is_token_budget_exceeded(&self) -> bool {
        self.effective_mode().is_exceeded(self.spent_usage())
    }

    pub fn is_privileged_verifier_pool(archetype: WorkerArchetype) -> bool {
        matches!(
            archetype,
            WorkerArchetype::Verifier | WorkerArchetype::Synthesizer
        )
    }

    pub fn total_reserved_tokens(&self) -> u64 {
        self.active_reservations
            .values()
            .map(|r| r.reserved_tokens)
            .sum()
    }

    pub fn total_reserved_tool_calls(&self) -> usize {
        self.active_reservations
            .values()
            .map(|r| r.reserved_tool_calls)
            .sum()
    }

    pub fn verifier_reserved_tokens(&self) -> u64 {
        self.active_reservations
            .values()
            .filter(|r| Self::is_privileged_verifier_pool(r.holder))
            .map(|r| r.reserved_tokens)
            .sum()
    }

    pub fn verifier_reserved_tool_calls(&self) -> usize {
        self.active_reservations
            .values()
            .filter(|r| Self::is_privileged_verifier_pool(r.holder))
            .map(|r| r.reserved_tool_calls)
            .sum()
    }

    /// Available metered tokens for `archetype`, respecting the active [`BudgetMode`]
    /// and locked verifier reserve floor.
    pub fn available_tokens_for(&self, archetype: WorkerArchetype) -> u64 {
        let limit = match self.effective_mode() {
            BudgetMode::OutputTokens(limit) | BudgetMode::TotalTokens(limit) => limit,
            BudgetMode::Unlimited => return u64::MAX,
        };
        let total_used = self
            .spent_tokens
            .saturating_add(self.total_reserved_tokens());
        let total_remaining = limit.saturating_sub(total_used);
        if Self::is_privileged_verifier_pool(archetype) {
            total_remaining
        } else {
            let verifier_floor = self.budget.verifier_token_floor();
            let verifier_consumed_or_reserved = self
                .verifier_spent_tokens
                .saturating_add(self.verifier_reserved_tokens());
            let still_locked_for_verifier =
                verifier_floor.saturating_sub(verifier_consumed_or_reserved);
            total_remaining.saturating_sub(still_locked_for_verifier)
        }
    }

    /// Available tool calls for `archetype`, respecting [`BudgetMode::Unlimited`]
    /// and the locked verifier reserve floor.
    pub fn available_tool_calls_for(&self, archetype: WorkerArchetype) -> usize {
        if matches!(self.effective_mode(), BudgetMode::Unlimited) {
            return usize::MAX;
        }
        let total_used = self
            .spent_tool_calls
            .saturating_add(self.total_reserved_tool_calls());
        let total_remaining = self.budget.total_tool_call_limit.saturating_sub(total_used);
        if Self::is_privileged_verifier_pool(archetype) {
            total_remaining
        } else {
            let verifier_floor = self.budget.verifier_tool_call_floor();
            let verifier_consumed_or_reserved = self
                .verifier_spent_tool_calls
                .saturating_add(self.verifier_reserved_tool_calls());
            let still_locked_for_verifier =
                verifier_floor.saturating_sub(verifier_consumed_or_reserved);
            total_remaining.saturating_sub(still_locked_for_verifier)
        }
    }

    pub fn reserve(
        &mut self,
        reservation_id: impl Into<String>,
        holder: WorkerArchetype,
        tokens: u64,
        tool_calls: usize,
    ) -> Result<BudgetReservation, BudgetError> {
        let reservation_id = reservation_id.into();
        if self.active_reservations.contains_key(&reservation_id) {
            return Err(BudgetError::DuplicateReservation(reservation_id));
        }

        let avail_tokens = self.available_tokens_for(holder);
        if tokens > avail_tokens {
            let msg = format!(
                "budget_reserve_rejected: {holder:?} requested {tokens} tokens, available {avail_tokens}"
            );
            self.exhaustion_events.push(msg);
            return Err(BudgetError::InsufficientTokens {
                archetype: holder,
                requested: tokens,
                available: avail_tokens,
            });
        }

        let avail_calls = self.available_tool_calls_for(holder);
        if tool_calls > avail_calls {
            let msg = format!(
                "budget_reserve_rejected: {holder:?} requested {tool_calls} tool calls, available {avail_calls}"
            );
            self.exhaustion_events.push(msg);
            return Err(BudgetError::InsufficientToolCalls {
                archetype: holder,
                requested: tool_calls,
                available: avail_calls,
            });
        }

        let res = BudgetReservation {
            reservation_id: reservation_id.clone(),
            holder,
            reserved_tokens: tokens,
            reserved_tool_calls: tool_calls,
        };
        self.active_reservations.insert(reservation_id, res.clone());
        Ok(res)
    }

    pub fn commit(
        &mut self,
        reservation_id: &str,
        actual_tokens: u64,
        actual_tool_calls: usize,
        wall_ms: u64,
    ) -> Result<(), BudgetError> {
        let usage = match self.effective_mode() {
            BudgetMode::OutputTokens(_) => TokenUsage {
                input_tokens: 0,
                output_tokens: actual_tokens,
                cached_input_tokens: None,
                cache_reported_input_tokens: 0,
                total_tokens: actual_tokens,
            },
            BudgetMode::TotalTokens(_) | BudgetMode::Unlimited => TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
                cached_input_tokens: None,
                cache_reported_input_tokens: 0,
                total_tokens: actual_tokens,
            },
        };
        self.commit_usage(reservation_id, usage, actual_tool_calls, wall_ms)
    }

    pub fn commit_usage(
        &mut self,
        reservation_id: &str,
        usage: TokenUsage,
        actual_tool_calls: usize,
        wall_ms: u64,
    ) -> Result<(), BudgetError> {
        let res = self
            .active_reservations
            .remove(reservation_id)
            .ok_or_else(|| BudgetError::UnknownReservation(reservation_id.to_string()))?;
        self.record_usage(res.holder, usage, actual_tool_calls, wall_ms);
        Ok(())
    }

    pub fn release(&mut self, reservation_id: &str) -> Result<(), BudgetError> {
        self.active_reservations
            .remove(reservation_id)
            .map(|_| ())
            .ok_or_else(|| BudgetError::UnknownReservation(reservation_id.to_string()))
    }

    pub fn record_direct_spend(
        &mut self,
        archetype: WorkerArchetype,
        tokens: u64,
        tool_calls: usize,
        wall_ms: u64,
    ) {
        let usage = match self.effective_mode() {
            BudgetMode::OutputTokens(_) => TokenUsage {
                input_tokens: 0,
                output_tokens: tokens,
                cached_input_tokens: None,
                cache_reported_input_tokens: 0,
                total_tokens: tokens,
            },
            BudgetMode::TotalTokens(_) | BudgetMode::Unlimited => TokenUsage {
                input_tokens: 0,
                output_tokens: 0,
                cached_input_tokens: None,
                cache_reported_input_tokens: 0,
                total_tokens: tokens,
            },
        };
        self.record_usage(archetype, usage, tool_calls, wall_ms);
    }

    pub fn record_usage(
        &mut self,
        archetype: WorkerArchetype,
        usage: TokenUsage,
        tool_calls: usize,
        wall_ms: u64,
    ) {
        let total = if usage.total_tokens > 0 {
            usage.total_tokens
        } else {
            usage.input_tokens.saturating_add(usage.output_tokens)
        };
        let metered = self.metered_tokens_for_usage(usage);

        self.spent_tokens = self.spent_tokens.saturating_add(metered);
        self.spent_input_tokens = self.spent_input_tokens.saturating_add(usage.input_tokens);
        self.spent_output_tokens = self.spent_output_tokens.saturating_add(usage.output_tokens);
        self.spent_cache_reported_input_tokens = self
            .spent_cache_reported_input_tokens
            .saturating_add(usage.cache_reported_input_tokens);
        self.spent_cached_input_tokens =
            match (self.spent_cached_input_tokens, usage.cached_input_tokens) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
        self.spent_total_tokens = self.spent_total_tokens.saturating_add(total);
        self.spent_tool_calls = self.spent_tool_calls.saturating_add(tool_calls);
        self.elapsed_wall_ms = self.elapsed_wall_ms.saturating_add(wall_ms);

        if Self::is_privileged_verifier_pool(archetype) {
            self.verifier_spent_tokens = self.verifier_spent_tokens.saturating_add(metered);
            self.verifier_spent_input_tokens = self
                .verifier_spent_input_tokens
                .saturating_add(usage.input_tokens);
            self.verifier_spent_output_tokens = self
                .verifier_spent_output_tokens
                .saturating_add(usage.output_tokens);
            self.verifier_spent_cache_reported_input_tokens = self
                .verifier_spent_cache_reported_input_tokens
                .saturating_add(usage.cache_reported_input_tokens);
            self.verifier_spent_cached_input_tokens = match (
                self.verifier_spent_cached_input_tokens,
                usage.cached_input_tokens,
            ) {
                (Some(a), Some(b)) => Some(a.saturating_add(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            self.verifier_spent_total_tokens =
                self.verifier_spent_total_tokens.saturating_add(total);
            self.verifier_spent_tool_calls =
                self.verifier_spent_tool_calls.saturating_add(tool_calls);
        }
    }

    pub fn is_wall_time_exhausted(&self) -> bool {
        if matches!(self.effective_mode(), BudgetMode::Unlimited) {
            return false;
        }
        self.elapsed_wall_ms >= self.budget.total_wall_ms_limit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unlimited_work_keeps_metering_and_legacy_checkpoints_keep_their_limits() {
        let mut ledger = BudgetLedger::new(EffectiveBudget::default());
        let role = WorkerArchetype::Implementer;
        ledger.record_direct_spend(role, 200_001, 121, 300_001);
        let encoded = serde_json::to_string(&ledger).unwrap();
        let resumed: BudgetLedger = serde_json::from_str(&encoded).unwrap();
        assert_eq!(resumed.effective_mode(), BudgetMode::Unlimited);
        assert_eq!(resumed.spent_usage().total_tokens, 200_001);
        assert_eq!(resumed.spent_tool_calls, 121);
        assert_eq!(resumed.elapsed_wall_ms, 300_001);
        assert_eq!(resumed.available_tokens_for(role), u64::MAX);
        assert_eq!(resumed.available_tool_calls_for(role), usize::MAX);
        assert!(!resumed.is_token_budget_exceeded());
        assert!(!resumed.is_wall_time_exhausted());

        let mut legacy: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        let budget = legacy["budget"].as_object_mut().unwrap();
        budget.remove("budget_mode");
        budget.insert("total_token_limit".into(), 200_000.into());
        budget.insert("total_tool_call_limit".into(), 120.into());
        budget.insert("total_wall_ms_limit".into(), 300_000.into());
        let resumed: BudgetLedger = serde_json::from_value(legacy).unwrap();
        assert_eq!(resumed.effective_mode(), BudgetMode::TotalTokens(200_000));
        assert_eq!(resumed.available_tool_calls_for(role), 0);
        assert!(resumed.is_token_budget_exceeded());
        assert!(resumed.is_wall_time_exhausted());
    }

    #[test]
    fn budget_ledger_locks_verifier_reserve_floor_and_commits_two_phase() {
        let mut ledger = BudgetLedger::new(EffectiveBudget {
            total_token_limit: 10_000,
            total_tool_call_limit: 20,
            total_wall_ms_limit: 60_000,
            verifier_reserve_bps: 2500, // 2,500 tokens & 5 tool calls locked for Verifier/Synthesizer
            budget_mode: None,
        });

        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Implementer),
            7_500
        );
        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Verifier),
            10_000
        );

        // Implementer CANNOT reserve into the locked verifier floor
        let err = ledger
            .reserve("res-too-big", WorkerArchetype::Implementer, 8_000, 5)
            .unwrap_err();
        assert!(matches!(err, BudgetError::InsufficientTokens { .. }));
        assert_eq!(ledger.exhaustion_events.len(), 1);

        // Implementer reserves within its 7,500 pool
        ledger
            .reserve("res-impl", WorkerArchetype::Implementer, 7_500, 15)
            .unwrap();
        assert_eq!(ledger.available_tokens_for(WorkerArchetype::Implementer), 0);
        // Verifier STILL has its full 2,500 token + 5 call floor intact!
        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Verifier),
            2_500
        );
        assert_eq!(
            ledger.available_tool_calls_for(WorkerArchetype::Verifier),
            5
        );

        // Committing actual spend lower than reserved releases unused tokens back
        ledger.commit("res-impl", 3_000, 6, 500).unwrap();
        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Implementer),
            4_500
        );
        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Verifier),
            7_000
        );

        // Release on cancel returns all reserved tokens
        ledger
            .reserve("res-cancel", WorkerArchetype::Investigator, 2_000, 4)
            .unwrap();
        ledger.release("res-cancel").unwrap();
        assert_eq!(
            ledger.available_tokens_for(WorkerArchetype::Implementer),
            4_500
        );
    }

    #[test]
    fn budget_ledger_normalizes_legacy_zero_cache_and_tracks_coverage() {
        let mut ledger = BudgetLedger::new(EffectiveBudget::default());
        ledger.record_usage(
            WorkerArchetype::Implementer,
            TokenUsage::with_cache_metrics(10_000, 10, None, 10_010),
            0,
            0,
        );
        ledger.record_usage(
            WorkerArchetype::Implementer,
            TokenUsage::with_cache_metrics(10_000, 10, Some(8_000), 10_010),
            0,
            0,
        );
        ledger.record_usage(
            WorkerArchetype::Implementer,
            TokenUsage::with_cache_metrics(10_000, 10, Some(0), 10_010),
            0,
            0,
        );
        let usage = ledger.spent_usage();
        assert_eq!(usage.cached_input_tokens, Some(8_000));
        assert_eq!(usage.cache_reported_input_tokens, 20_000);
        assert!((usage.cache_hit_rate().unwrap() - 0.4).abs() < 1e-9);
        assert!((usage.cache_coverage().unwrap() - (2.0 / 3.0)).abs() < 1e-9);

        let mut legacy: serde_json::Value = serde_json::to_value(&ledger).unwrap();
        let obj = legacy.as_object_mut().unwrap();
        obj.remove("spent_cache_reported_input_tokens");
        obj.insert("spent_cached_input_tokens".into(), 0.into());
        let resumed: BudgetLedger = serde_json::from_value(legacy).unwrap();
        assert_eq!(resumed.spent_cached_input_tokens, None);
        assert_eq!(resumed.spent_cache_reported_input_tokens, 0);
    }
}
