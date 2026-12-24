use std::collections::HashMap;
use std::collections::HashSet;

use openo1_protocol::ContentItem;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::ToolOutputPayload;
use openo1_protocol::approx_token_count;
use serde::Deserialize;
use serde::Serialize;

/// Default compaction trigger threshold (80% of `max_tokens` in basis points).
pub const DEFAULT_COMPACTION_HIGH_WATER_BPS: u16 = 8_000;
/// Default compaction target after compacting (40% of `max_tokens` in basis points),
/// preserving a wide append-only runway for Prefix Cache hits (PRD §4.2).
pub const DEFAULT_COMPACTION_LOW_WATER_BPS: u16 = 4_000;

/// Conservative token estimate for an image artifact handle when estimating context budget.
const ESTIMATED_IMAGE_ARTIFACT_TOKENS: usize = 768;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionView {
    pub compacted_through_idx: usize,
    pub summary_item: ResponseItem,
    pub compacted_token_estimate: usize,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextManager {
    /// Complete, non-destructive history log. Compaction NEVER discards items from here.
    items: Vec<ResponseItem>,
    compaction: Option<CompactionView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum PairKey {
    Function(String),
    Custom(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum PairKeyRef<'a> {
    Function(&'a str),
    Custom(&'a str),
}

impl ContextManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_parts(items: Vec<ResponseItem>, compaction: Option<CompactionView>) -> Self {
        Self { items, compaction }
    }

    /// Returns the complete un-compacted history log.
    pub fn items(&self) -> &[ResponseItem] {
        &self.items
    }

    pub fn compaction_view(&self) -> Option<&CompactionView> {
        self.compaction.as_ref()
    }

    pub fn clear_compaction(&mut self) {
        self.compaction = None;
    }

    /// Creates an independent forked context up to `through_idx` (exclusive),
    /// clamping to the nearest safe exchange boundary at or before `through_idx`.
    pub fn fork_from(&self, through_idx: usize) -> Self {
        let clamped = through_idx.min(self.items.len());
        let boundaries = compute_safe_exchange_boundaries(&self.items);
        let safe_end = boundaries.into_iter().rfind(|&b| b <= clamped).unwrap_or(0);
        Self {
            items: self.items[..safe_end].to_vec(),
            compaction: None,
        }
    }

    /// Returns the prompt view, applying non-destructive [`CompactionView`] if active.
    pub fn for_prompt(&self) -> Vec<ResponseItem> {
        match &self.compaction {
            Some(view) => {
                let start = view.compacted_through_idx.min(self.items.len());
                let mut out = Vec::with_capacity(1 + self.items.len().saturating_sub(start));
                out.push(view.summary_item.clone());
                out.extend_from_slice(&self.items[start..]);
                out
            }
            None => self.items.clone(),
        }
    }

    pub fn record_item(&mut self, item: ResponseItem) {
        self.items.push(item);
    }

    pub fn record_items(&mut self, items: impl IntoIterator<Item = ResponseItem>) {
        self.items.extend(items);
    }

    pub fn estimated_tokens(&self) -> usize {
        match &self.compaction {
            Some(view) => {
                let start = view.compacted_through_idx.min(self.items.len());
                estimate_item_tokens(&view.summary_item)
                    + self.items[start..]
                        .iter()
                        .map(estimate_item_tokens)
                        .sum::<usize>()
            }
            None => self.items.iter().map(estimate_item_tokens).sum(),
        }
    }

    pub fn full_estimated_tokens(&self) -> usize {
        self.items.iter().map(estimate_item_tokens).sum()
    }

    /// Ensure every FunctionCall / CustomToolCall has a matching output item.
    /// Inserts synthetic "aborted" outputs right after unpaired calls in reverse order.
    pub fn ensure_call_outputs_paired(&mut self) {
        let mut present_outputs: HashSet<PairKey> = HashSet::new();
        for item in &self.items {
            match item {
                ResponseItem::FunctionCallOutput { call_id, .. } => {
                    present_outputs.insert(PairKey::Function(call_id.clone()));
                }
                ResponseItem::CustomToolCallOutput { call_id, .. } => {
                    present_outputs.insert(PairKey::Custom(call_id.clone()));
                }
                _ => {}
            }
        }

        let mut insertions: Vec<(usize, ResponseItem)> = Vec::new();
        for (idx, item) in self.items.iter().enumerate() {
            match item {
                ResponseItem::FunctionCall { call_id, .. }
                    if !present_outputs.contains(&PairKey::Function(call_id.clone())) =>
                {
                    insertions.push((
                        idx,
                        ResponseItem::FunctionCallOutput {
                            call_id: call_id.clone(),
                            output: ToolOutputPayload::with_success("aborted", false),
                        },
                    ));
                }
                ResponseItem::CustomToolCall { call_id, .. }
                    if !present_outputs.contains(&PairKey::Custom(call_id.clone())) =>
                {
                    insertions.push((
                        idx,
                        ResponseItem::CustomToolCallOutput {
                            call_id: call_id.clone(),
                            output: ToolOutputPayload::with_success("aborted", false),
                        },
                    ));
                }
                _ => {}
            }
        }

        for (idx, output) in insertions.into_iter().rev() {
            self.items.insert(idx + 1, output);
            if let Some(view) = &mut self.compaction
                && idx < view.compacted_through_idx
            {
                view.compacted_through_idx += 1;
            }
        }
    }

    /// Non-destructive hysteresis compaction (default 80% trigger -> 40% target) using O(N)
    /// interval-merging safe exchange boundaries (never splitting parallel tool calls or
    /// discarding raw items from `self.items`).
    pub fn compact_if_needed(&mut self, max_tokens: usize, keep_last_items: usize) -> bool {
        self.compact_with_hysteresis(
            max_tokens,
            keep_last_items,
            DEFAULT_COMPACTION_HIGH_WATER_BPS,
            DEFAULT_COMPACTION_LOW_WATER_BPS,
        )
    }

    /// Non-destructive hysteresis compaction with explicit basis-point thresholds.
    /// Compaction triggers only when active estimated tokens exceed `high_water_bps / 10_000`
    /// of `max_tokens`, and compacts down to the earliest safe boundary whose suffix fits within
    /// `low_water_bps / 10_000` of `max_tokens` (bounded by `keep_last_items`).
    pub fn compact_with_hysteresis(
        &mut self,
        max_tokens: usize,
        keep_last_items: usize,
        high_water_bps: u16,
        low_water_bps: u16,
    ) -> bool {
        if max_tokens == 0 || self.items.len() <= keep_last_items.max(2) {
            return false;
        }

        let high_bps = high_water_bps.min(10_000) as u128;
        let low_bps = low_water_bps.min(high_water_bps.min(10_000)) as u128;
        let high_water = ((max_tokens as u128).saturating_mul(high_bps) / 10_000) as usize;
        let low_water = ((max_tokens as u128).saturating_mul(low_bps) / 10_000) as usize;

        // O(N) prefix-sum of per-item token estimates.
        let n = self.items.len();
        let mut prefix_tokens = Vec::with_capacity(n + 1);
        prefix_tokens.push(0usize);
        for item in &self.items {
            let next = prefix_tokens
                .last()
                .copied()
                .unwrap_or(0)
                .saturating_add(estimate_item_tokens(item));
            prefix_tokens.push(next);
        }
        let total_raw_tokens = prefix_tokens[n];

        let min_existing = self
            .compaction
            .as_ref()
            .map(|c| c.compacted_through_idx.min(n))
            .unwrap_or(0);
        let existing_summary_tokens = self
            .compaction
            .as_ref()
            .map(|c| estimate_item_tokens(&c.summary_item))
            .unwrap_or(0);
        let current_tokens = existing_summary_tokens
            .saturating_add(total_raw_tokens.saturating_sub(prefix_tokens[min_existing]));

        if current_tokens <= high_water {
            return false;
        }

        let max_split = n.saturating_sub(keep_last_items);
        let boundaries = compute_safe_exchange_boundaries(&self.items);

        // Estimate small summary overhead (~128 tokens) when targeting the low watermark.
        const SUMMARY_OVERHEAD_ESTIMATE: usize = 128;
        let suffix_budget = low_water.saturating_sub(SUMMARY_OVERHEAD_ESTIMATE);

        let mut earliest_under_low_water: Option<usize> = None;
        let mut rightmost_valid: Option<usize> = None;

        for b in boundaries {
            if b <= 1 || b <= min_existing || b > max_split {
                continue;
            }
            rightmost_valid = Some(b);
            let remaining_tokens = total_raw_tokens.saturating_sub(prefix_tokens[b]);
            if earliest_under_low_water.is_none() && remaining_tokens <= suffix_budget {
                earliest_under_low_water = Some(b);
            }
        }

        let Some(split_idx) = earliest_under_low_water.or(rightmost_valid) else {
            return false;
        };

        let prefix = &self.items[..split_idx];
        let compacted_tokens = prefix_tokens[split_idx];
        let summary_lines: Vec<String> = if prefix.len() <= 8 {
            prefix.iter().map(summarize_item_brief).collect()
        } else {
            let mut lines: Vec<String> = prefix.iter().take(4).map(summarize_item_brief).collect();
            lines.push("...".to_string());
            lines.extend(prefix[prefix.len() - 4..].iter().map(summarize_item_brief));
            lines
        };
        let summary = format!(
            "[Context Compaction Summary]\n[Compacted {} earlier history items (~{} tokens, non-destructive view through index {}). Highlights: {}]",
            prefix.len(),
            compacted_tokens,
            split_idx,
            summary_lines.join(" | ")
        );

        // Emit Zone 2 compaction summary as Role::User so Zone 0 + Zone 1 leading system
        // message remains byte-identical for Prefix Cache and never produces two system messages.
        self.compaction = Some(CompactionView {
            compacted_through_idx: split_idx,
            summary_item: ResponseItem::message(Role::User, summary),
            compacted_token_estimate: compacted_tokens,
        });
        true
    }
}

/// Computes indices `b` in `0..=items.len()` where splitting into `items[..b]` and
/// `items[b..]` preserves complete assistant/reasoning/tool-call/tool-output exchange groups
/// (including parallel multi-tool call batches).
///
/// Runs in strictly O(N) time and O(N) space via interval merging over a difference array
/// with zero `String` allocations.
pub(crate) fn compute_safe_exchange_boundaries(items: &[ResponseItem]) -> Vec<usize> {
    let n = items.len();
    let mut blocked_diff = vec![0i32; n + 2];

    let mut forbid = |lo: usize, hi: usize| {
        if lo <= hi && hi <= n {
            blocked_diff[lo] += 1;
            blocked_diff[hi + 1] -= 1;
        }
    };

    let mut active_call_start: HashMap<PairKeyRef<'_>, usize> = HashMap::new();
    let mut last_call_start: HashMap<PairKeyRef<'_>, usize> = HashMap::new();

    for (idx, item) in items.iter().enumerate() {
        match item {
            ResponseItem::FunctionCall { call_id, .. } => {
                let key = PairKeyRef::Function(call_id.as_str());
                active_call_start.entry(key).or_insert(idx);
                last_call_start.insert(key, idx);
                if idx > 0
                    && matches!(
                        &items[idx - 1],
                        ResponseItem::Message {
                            role: Role::Assistant,
                            ..
                        } | ResponseItem::Reasoning { .. }
                    )
                {
                    forbid(idx, idx);
                }
            }
            ResponseItem::CustomToolCall { call_id, .. } => {
                let key = PairKeyRef::Custom(call_id.as_str());
                active_call_start.entry(key).or_insert(idx);
                last_call_start.insert(key, idx);
                if idx > 0
                    && matches!(
                        &items[idx - 1],
                        ResponseItem::Message {
                            role: Role::Assistant,
                            ..
                        } | ResponseItem::Reasoning { .. }
                    )
                {
                    forbid(idx, idx);
                }
            }
            ResponseItem::FunctionCallOutput { call_id, .. } => {
                let key = PairKeyRef::Function(call_id.as_str());
                forbid(idx, idx);
                if let Some(start) = active_call_start.remove(&key) {
                    forbid(start + 1, idx);
                } else if let Some(&prev_start) = last_call_start.get(&key) {
                    forbid(prev_start + 1, idx);
                }
            }
            ResponseItem::CustomToolCallOutput { call_id, .. } => {
                let key = PairKeyRef::Custom(call_id.as_str());
                forbid(idx, idx);
                if let Some(start) = active_call_start.remove(&key) {
                    forbid(start + 1, idx);
                } else if let Some(&prev_start) = last_call_start.get(&key) {
                    forbid(prev_start + 1, idx);
                }
            }
            ResponseItem::Message {
                role: Role::Assistant,
                ..
            } => {
                if idx > 0 && matches!(&items[idx - 1], ResponseItem::Reasoning { .. }) {
                    forbid(idx, idx);
                }
            }
            ResponseItem::Message { .. } | ResponseItem::Reasoning { .. } => {}
        }
    }

    // Any still-unpaired call blocks all boundaries strictly after it, including `n`.
    for &start in active_call_start.values() {
        forbid(start + 1, n);
    }

    let mut boundaries = Vec::with_capacity(n + 1);
    let mut depth = 0i32;
    for (b, &delta) in blocked_diff.iter().enumerate().take(n + 1) {
        depth += delta;
        if depth == 0 {
            boundaries.push(b);
        }
    }

    boundaries
}

fn estimate_content_item_tokens(c: &ContentItem) -> usize {
    match c {
        ContentItem::Text { text } => approx_token_count(text) + 4,
        ContentItem::ImageArtifact { .. } => ESTIMATED_IMAGE_ARTIFACT_TOKENS,
        other => other
            .describe_attachment_text()
            .map_or(8, |s| approx_token_count(&s) + 4),
    }
}

fn estimate_item_tokens(item: &ResponseItem) -> usize {
    match item {
        ResponseItem::Message { content, .. } => {
            content.iter().map(estimate_content_item_tokens).sum()
        }
        ResponseItem::Reasoning { content } => approx_token_count(content) + 4,
        ResponseItem::FunctionCall {
            name, arguments, ..
        } => approx_token_count(name) + approx_token_count(arguments) + 8,
        ResponseItem::CustomToolCall { name, input, .. } => {
            approx_token_count(name) + approx_token_count(input) + 8
        }
        ResponseItem::FunctionCallOutput { output, .. }
        | ResponseItem::CustomToolCallOutput { output, .. } => {
            let att_tokens: usize = output
                .attachments
                .iter()
                .map(estimate_content_item_tokens)
                .sum();
            approx_token_count(&output.content) + att_tokens + 8
        }
    }
}

fn summarize_item_brief(item: &ResponseItem) -> String {
    match item {
        ResponseItem::Message { role, .. } => {
            let text = item.message_text().unwrap_or_default();
            let snippet: String = text.chars().take(48).collect();
            format!("{role:?}: {snippet}")
        }
        ResponseItem::Reasoning { content } => {
            let snippet: String = content.chars().take(32).collect();
            format!("reasoning: {snippet}")
        }
        ResponseItem::FunctionCall { name, .. } | ResponseItem::CustomToolCall { name, .. } => {
            format!("call:{name}")
        }
        ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => format!("output:{call_id}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_call_outputs_paired_inserts_synthetic_aborted() {
        let mut ctx = ContextManager::new();
        ctx.record_items([
            ResponseItem::message(Role::User, "hi"),
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            ResponseItem::CustomToolCall {
                call_id: "c2".into(),
                name: "apply_patch".into(),
                input: "patch".into(),
            },
        ]);

        ctx.ensure_call_outputs_paired();
        assert_eq!(ctx.items().len(), 5);
        assert!(matches!(
            &ctx.items()[2],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "c1"
        ));
        assert!(matches!(
            &ctx.items()[4],
            ResponseItem::CustomToolCallOutput { call_id, .. } if call_id == "c2"
        ));
    }

    #[test]
    fn compact_preserves_call_output_pairs() {
        let mut ctx = ContextManager::new();
        for i in 0..8 {
            ctx.record_item(ResponseItem::message(
                Role::User,
                format!("msg {i}: {}", "x".repeat(80)),
            ));
        }
        ctx.record_item(ResponseItem::FunctionCall {
            call_id: "call_tail".into(),
            name: "read_file".into(),
            arguments: "{}".into(),
        });
        ctx.record_item(ResponseItem::FunctionCallOutput {
            call_id: "call_tail".into(),
            output: ToolOutputPayload::with_success("ok", true),
        });

        let original_len = ctx.items().len();
        let compacted = ctx.compact_if_needed(60, 1);
        assert!(compacted);
        // Non-destructive: raw items remain intact
        assert_eq!(ctx.items().len(), original_len);
        assert!(matches!(
            &ctx.items()[ctx.items().len() - 2],
            ResponseItem::FunctionCall { call_id, .. } if call_id == "call_tail"
        ));
        assert!(matches!(
            &ctx.items()[ctx.items().len() - 1],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "call_tail"
        ));

        // Prompt view is compacted and preserves the complete tail pair; summary is Role::User
        let prompt_items = ctx.for_prompt();
        assert!(prompt_items.len() < original_len);
        assert!(matches!(
            &prompt_items[0],
            ResponseItem::Message {
                role: Role::User,
                ..
            }
        ));
        assert!(matches!(
            &prompt_items[prompt_items.len() - 2],
            ResponseItem::FunctionCall { call_id, .. } if call_id == "call_tail"
        ));
        assert!(matches!(
            &prompt_items[prompt_items.len() - 1],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "call_tail"
        ));
    }

    #[test]
    fn compact_never_splits_parallel_tool_call_batch() {
        let mut ctx = ContextManager::new();
        for i in 0..4 {
            ctx.record_item(ResponseItem::message(
                Role::User,
                format!("turn {i}: {}", "a".repeat(120)),
            ));
        }
        // Parallel batch: Assistant text + 2 calls + 2 outputs
        ctx.record_items([
            ResponseItem::message(Role::Assistant, "Reading two files in parallel."),
            ResponseItem::FunctionCall {
                call_id: "p1".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"a.rs"}"#.into(),
            },
            ResponseItem::FunctionCall {
                call_id: "p2".into(),
                name: "read_file".into(),
                arguments: r#"{"file_path":"b.rs"}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "p1".into(),
                output: ToolOutputPayload::with_success("content a", true),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "p2".into(),
                output: ToolOutputPayload::with_success("content b", true),
            },
        ]);

        // keep_last_items = 3 would naively land inside the parallel batch (on call p2!)
        assert!(ctx.compact_if_needed(40, 3));
        let prompt = ctx.for_prompt();

        // Must keep the entire assistant + p1 + p2 + out(p1) + out(p2) exchange intact
        assert_eq!(prompt.len(), 6); // 1 summary + 5 exchange items
        assert_eq!(
            prompt[1].message_text().as_deref(),
            Some("Reading two files in parallel.")
        );
        assert!(matches!(
            &prompt[2],
            ResponseItem::FunctionCall { call_id, .. } if call_id == "p1"
        ));
        assert!(matches!(
            &prompt[3],
            ResponseItem::FunctionCall { call_id, .. } if call_id == "p2"
        ));
        assert!(matches!(
            &prompt[4],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "p1"
        ));
        assert!(matches!(
            &prompt[5],
            ResponseItem::FunctionCallOutput { call_id, .. } if call_id == "p2"
        ));
    }

    #[test]
    fn hysteresis_compaction_holds_below_80_pct_and_compacts_to_40_pct() {
        let mut ctx = ContextManager::new();
        // Each item ~54 tokens (200 ascii bytes / 4 + 4)
        for i in 0..14 {
            ctx.record_item(ResponseItem::message(
                Role::User,
                format!("m{i:02}:{}", "z".repeat(196)),
            ));
        }
        // ~756 tokens < 80% of 1000 (800) => must NOT compact
        assert!(!ctx.compact_if_needed(1_000, 2));

        // Push 2 more items => ~864 tokens > 800 => triggers compaction down to <= ~400 tokens
        for i in 14..16 {
            ctx.record_item(ResponseItem::message(
                Role::User,
                format!("m{i:02}:{}", "z".repeat(196)),
            ));
        }
        assert!(ctx.compact_if_needed(1_000, 2));
        let after = ctx.estimated_tokens();
        assert!(after <= 450, "expected <= ~40% watermark, got {after}");
        // Adding one small message must NOT re-compact immediately (hysteresis runway)
        ctx.record_item(ResponseItem::message(Role::User, "small follow-up"));
        assert!(!ctx.compact_if_needed(1_000, 2));
    }
}
