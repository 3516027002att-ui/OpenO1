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

impl CompactionView {
    /// Rebuild the view after filtering transient items from a checkpoint.
    /// The caller preserves the original exchange boundary in the filtered log.
    pub fn from_prefix(prefix: &[ResponseItem]) -> Self {
        Self::with_estimate(prefix, ContextManager::estimate_prompt_tokens(prefix))
    }

    fn with_estimate(prefix: &[ResponseItem], tokens: usize) -> Self {
        let summary_lines: Vec<String> = if prefix.len() <= 8 {
            prefix.iter().filter_map(summarize_item_brief).collect()
        } else {
            let mut lines: Vec<_> = prefix
                .iter()
                .take(4)
                .filter_map(summarize_item_brief)
                .collect();
            lines.push("...".to_string());
            lines.extend(
                prefix[prefix.len() - 4..]
                    .iter()
                    .filter_map(summarize_item_brief),
            );
            lines
        };
        let split = prefix.len();
        let summary = format!(
            "[Context Compaction Summary]\n[Compacted {split} earlier history items (~{tokens} tokens, non-destructive view through index {split}). Highlights: {}]",
            summary_lines.join(" | ")
        );
        // The user role keeps Zone 0 + Zone 1 byte-identical for prefix caching.
        Self {
            compacted_through_idx: split,
            summary_item: ResponseItem::message(Role::User, summary),
            compacted_token_estimate: tokens,
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextManager {
    /// Complete, non-destructive history log. Compaction NEVER discards items from here.
    items: Vec<ResponseItem>,
    compaction: Option<CompactionView>,
    /// Raw suffix only, excluding the summary. Initialized lazily on the first
    /// compaction check and maintained by append operations thereafter.
    #[serde(skip)]
    active_tokens: Option<usize>,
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
        Self {
            items,
            compaction,
            active_tokens: None,
        }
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
        self.active_tokens = None;
    }

    /// Creates an independent forked context up to `through_idx` (exclusive),
    /// clamping to the nearest safe exchange boundary at or before `through_idx`.
    pub fn fork_from(&self, through_idx: usize) -> Self {
        let clamped = through_idx.min(self.items.len());
        let boundaries = compute_safe_exchange_boundaries(&self.items);
        let safe_end = boundaries.into_iter().rfind(|&b| b <= clamped).unwrap_or(0);
        Self::from_parts(self.items[..safe_end].to_vec(), None)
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

    /// Background synthesis receives only visible exchanges, even when the
    /// same client also owns the interactive tool loop's private history.
    pub fn for_prompt_without_reasoning(&self) -> Vec<ResponseItem> {
        let start = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_through_idx);
        let suffix = &self.items[start.min(self.items.len())..];
        let mut items = Vec::with_capacity(self.compaction.is_some() as usize + suffix.len());
        items.extend(
            self.compaction
                .iter()
                .map(|v| &v.summary_item)
                .chain(suffix)
                .filter(|item| !matches!(item, ResponseItem::Reasoning { .. }))
                .cloned(),
        );
        items
    }

    /// Move the active exchange into a checkpoint when a worker has drained.
    /// Avoid allocating and cloning a second copy of large tool results.
    pub fn into_prompt_without_reasoning(mut self) -> Vec<ResponseItem> {
        if let Some(view) = self.compaction {
            let split = view.compacted_through_idx.min(self.items.len());
            self.items.splice(..split, [view.summary_item]);
        }
        self.items
            .retain(|item| !matches!(item, ResponseItem::Reasoning { .. }));
        self.items
    }

    pub fn estimate_prompt_tokens(items: &[ResponseItem]) -> usize {
        items
            .iter()
            .map(estimate_item_tokens)
            .fold(0, usize::saturating_add)
    }

    pub fn record_item(&mut self, item: ResponseItem) {
        if let Some(tokens) = &mut self.active_tokens {
            *tokens = tokens.saturating_add(estimate_item_tokens(&item));
        }
        self.items.push(item);
    }

    pub fn record_items(&mut self, items: impl IntoIterator<Item = ResponseItem>) {
        let start = self.items.len();
        self.items.extend(items);
        if let Some(tokens) = &mut self.active_tokens {
            *tokens = tokens.saturating_add(Self::estimate_prompt_tokens(&self.items[start..]));
        }
    }

    pub fn estimated_tokens(&self) -> usize {
        let start = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_through_idx);
        let active = self.active_tokens.unwrap_or_else(|| {
            Self::estimate_prompt_tokens(&self.items[start.min(self.items.len())..])
        });
        active.saturating_add(self.summary_tokens())
    }

    fn summary_tokens(&self) -> usize {
        self.compaction
            .as_ref()
            .map_or(0, |v| estimate_item_tokens(&v.summary_item))
    }

    pub fn full_estimated_tokens(&self) -> usize {
        Self::estimate_prompt_tokens(&self.items)
    }

    /// Ensure every FunctionCall / CustomToolCall has a matching output item.
    /// Inserts synthetic "aborted" outputs right after unpaired calls in reverse order.
    pub fn ensure_call_outputs_paired(&mut self) {
        let mut present_outputs = HashSet::new();
        for item in &self.items {
            match item {
                ResponseItem::FunctionCallOutput { call_id, .. } => {
                    present_outputs.insert(PairKeyRef::Function(call_id));
                }
                ResponseItem::CustomToolCallOutput { call_id, .. } => {
                    present_outputs.insert(PairKeyRef::Custom(call_id));
                }
                _ => {}
            }
        }

        let mut insertions: Vec<(usize, ResponseItem)> = Vec::new();
        for (idx, item) in self.items.iter().enumerate() {
            match item {
                ResponseItem::FunctionCall { call_id, .. }
                    if !present_outputs.contains(&PairKeyRef::Function(call_id)) =>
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
                    if !present_outputs.contains(&PairKeyRef::Custom(call_id)) =>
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

        if insertions.is_empty() {
            return;
        }
        drop(present_outputs);
        self.active_tokens = None;
        let split = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_through_idx.min(self.items.len()));
        let added_to_prefix = insertions.partition_point(|(idx, _)| *idx < split);
        for (idx, output) in insertions.into_iter().rev() {
            self.items.insert(idx + 1, output);
        }
        if added_to_prefix > 0 {
            self.compaction = Some(CompactionView::from_prefix(
                &self.items[..split + added_to_prefix],
            ));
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

        // The previous split already ends a complete exchange. Do not scan
        // the archived prefix or allocate a prefix-sum table on every turn.
        let start = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_through_idx.min(self.items.len()));
        let active = &self.items[start..];
        if active.len() <= keep_last_items {
            return false;
        }
        let active_tokens = *self
            .active_tokens
            .get_or_insert_with(|| Self::estimate_prompt_tokens(active));
        if active_tokens.saturating_add(self.summary_tokens()) <= high_water {
            return false;
        }

        // Estimate small summary overhead (~128 tokens) when targeting the low watermark.
        const SUMMARY_OVERHEAD_ESTIMATE: usize = 128;
        let suffix_budget = low_water.saturating_sub(SUMMARY_OVERHEAD_ESTIMATE);
        let max_split = active.len() - keep_last_items;
        let mut split = 0;
        let mut consumed = 0usize;
        for b in compute_safe_exchange_boundaries(active) {
            if b > max_split {
                break;
            }
            if b == 0 || start + b <= 1 {
                continue;
            }
            consumed = consumed.saturating_add(Self::estimate_prompt_tokens(&active[split..b]));
            split = b;
            if active_tokens.saturating_sub(consumed) <= suffix_budget {
                break;
            }
        }
        if split == 0 {
            return false;
        }
        let archived = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_token_estimate);
        self.compaction = Some(CompactionView::with_estimate(
            &self.items[..start + split],
            archived.saturating_add(consumed),
        ));
        self.active_tokens = Some(active_tokens.saturating_sub(consumed));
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

fn summarize_item_brief(item: &ResponseItem) -> Option<String> {
    Some(match item {
        ResponseItem::Message { role, content } => {
            // A checkpoint may rebuild this view on every step. Read no more
            // than the snippet, including separators between text parts.
            let mut line = format!("{role:?}: ");
            let mut remaining = 48;
            for text in content.iter().filter_map(ContentItem::as_text) {
                if remaining < 48 && !text.is_empty() {
                    line.push('\n');
                    remaining -= 1;
                }
                for ch in text.chars().take(remaining) {
                    line.push(ch);
                    remaining -= 1;
                }
                if remaining == 0 {
                    break;
                }
            }
            line
        }
        // A summary is an ordinary user message and may cross model boundaries.
        ResponseItem::Reasoning { .. } => return None,
        ResponseItem::FunctionCall { name, .. } | ResponseItem::CustomToolCall { name, .. } => {
            format!("call:{name}")
        }
        ResponseItem::FunctionCallOutput { call_id, .. }
        | ResponseItem::CustomToolCallOutput { call_id, .. } => format!("output:{call_id}"),
    })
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
    fn compaction_and_reports_never_expose_reasoning_text() {
        let mut ctx = ContextManager::new();
        ctx.record_items([
            ResponseItem::message(Role::User, "first"),
            ResponseItem::reasoning("private old"),
            ResponseItem::message(Role::Assistant, "visible old"),
            ResponseItem::message(Role::User, "second"),
            ResponseItem::reasoning("private recent"),
            ResponseItem::message(Role::Assistant, "visible recent"),
        ]);
        assert!(ctx.compact_if_needed(1, 2));
        let interactive = ctx.for_prompt();
        assert_eq!(interactive[1].reasoning_text(), Some("private recent"));
        let report = ctx.for_prompt_without_reasoning();
        assert_eq!(report.len(), 2);
        assert!(report[0].message_text().unwrap().contains("visible old"));
        assert!(!report[0].message_text().unwrap().contains("private"));
        assert_eq!(report[1].message_text().as_deref(), Some("visible recent"));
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
