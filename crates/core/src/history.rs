use std::collections::HashMap;
use std::collections::HashSet;

use openo1_protocol::ContentItem;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::ToolOutputPayload;
use openo1_protocol::approx_token_count;
use openo1_protocol::take_bytes_at_char_boundary;
use serde::Deserialize;
use serde::Serialize;

/// Default compaction trigger threshold (80% of `max_tokens` in basis points).
pub const DEFAULT_COMPACTION_HIGH_WATER_BPS: u16 = 8_000;
/// Default compaction target after compacting (40% of `max_tokens` in basis points),
/// preserving a wide append-only runway for Prefix Cache hits (PRD §4.2).
pub const DEFAULT_COMPACTION_LOW_WATER_BPS: u16 = 4_000;
/// Hard UTF-8 byte ceiling for deterministic `HandoffLedger` rendering inside `CompactionView`.
pub const MAX_HANDOFF_LEDGER_BYTES: usize = 4_096;

/// Conservative token estimate for an image artifact handle when estimating context budget.
const ESTIMATED_IMAGE_ARTIFACT_TOKENS: usize = 768;

/// Deterministic, zero-reasoning handoff ledger extracted in single-pass O(N) over a compacted
/// history prefix. Safe to rebuild from checkpoints that intentionally strip `summary_item`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HandoffLedger {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_goal: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub follow_up_corrections: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub completed_milestones: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub changed_files: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified_receipt_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_urls: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_plan_steps: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub known_blockers: Vec<String>,
}

impl HandoffLedger {
    /// Extracts a strictly bounded, reasoning-free handoff ledger in O(N) time over `prefix`.
    pub fn from_prefix(prefix: &[ResponseItem]) -> Self {
        let mut ledger = Self::default();
        let mut pending_calls: HashMap<&str, (&str, &str)> = HashMap::new();
        let mut seen_files: HashSet<String> = HashSet::new();
        let mut seen_urls: HashSet<String> = HashSet::new();
        let mut seen_receipts: HashSet<String> = HashSet::new();

        for item in prefix {
            match item {
                // Never read private reasoning into summaries that cross model/checkpoint boundaries.
                ResponseItem::Reasoning { .. } => {}
                ResponseItem::Message {
                    role: Role::User,
                    content,
                } => {
                    let raw = first_message_snippet(content, 400);
                    if raw.is_empty() || raw.starts_with("[Context Compaction Summary]") {
                        continue;
                    }
                    if ledger.original_goal.is_none() {
                        ledger.original_goal = Some(raw);
                    } else {
                        push_ring(&mut ledger.follow_up_corrections, raw, 4);
                    }
                }
                ResponseItem::Message { .. } => {}
                ResponseItem::FunctionCall {
                    call_id,
                    name,
                    arguments,
                } => {
                    pending_calls.insert(call_id.as_str(), (name.as_str(), arguments.as_str()));
                }
                ResponseItem::CustomToolCall {
                    call_id,
                    name,
                    input,
                } => {
                    pending_calls.insert(call_id.as_str(), (name.as_str(), input.as_str()));
                }
                ResponseItem::FunctionCallOutput { call_id, output }
                | ResponseItem::CustomToolCallOutput { call_id, output } => {
                    let ok = output.success.unwrap_or(false);
                    if !ok {
                        if let Some(tag_start) = output.content.find("[blocker_source=") {
                            let line = take_bytes_at_char_boundary(
                                output.content[tag_start..].lines().next().unwrap_or(""),
                                180,
                            );
                            if !line.is_empty() {
                                push_ring(&mut ledger.known_blockers, line.to_string(), 6);
                            }
                        }
                        pending_calls.remove(call_id.as_str());
                        continue;
                    }

                    if let Some(rcpt) = extract_receipt_id(&output.content) {
                        push_unique_bounded(&mut ledger.verified_receipt_ids, &mut seen_receipts, rcpt, 16);
                    } else {
                        push_unique_bounded(
                            &mut ledger.verified_receipt_ids,
                            &mut seen_receipts,
                            call_id.as_str(),
                            16,
                        );
                    }

                    let Some((tool_name, args)) = pending_calls.remove(call_id.as_str()) else {
                        continue;
                    };
                    match tool_name {
                        "apply_patch" => {
                            extract_patch_paths(args, &mut ledger.changed_files, &mut seen_files);
                        }
                        "emit_milestone" => {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(args) {
                                let status = val
                                    .get("status")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("progress");
                                let phase = val
                                    .get("phase")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("");
                                let summary = val
                                    .get("summary")
                                    .and_then(serde_json::Value::as_str)
                                    .unwrap_or("");
                                if !phase.is_empty() || !summary.is_empty() {
                                    let entry = take_bytes_at_char_boundary(
                                        &format!("[{status}] {phase}: {summary}"),
                                        200,
                                    )
                                    .to_string();
                                    if status == "blocked" {
                                        push_ring(&mut ledger.known_blockers, entry, 6);
                                    } else {
                                        push_ring(&mut ledger.completed_milestones, entry, 8);
                                    }
                                }
                            }
                        }
                        "update_plan" => {
                            if let Ok(val) = serde_json::from_str::<serde_json::Value>(args)
                                && let Some(steps) = val.get("plan").and_then(serde_json::Value::as_array)
                            {
                                ledger.pending_plan_steps.clear();
                                for s in steps.iter().take(12) {
                                    let status = s
                                        .get("status")
                                        .and_then(serde_json::Value::as_str)
                                        .unwrap_or("");
                                    if status != "completed"
                                        && let Some(step) = s.get("step").and_then(serde_json::Value::as_str)
                                    {
                                        ledger.pending_plan_steps.push(
                                            take_bytes_at_char_boundary(
                                                &format!("[{status}] {step}"),
                                                120,
                                            )
                                            .to_string(),
                                        );
                                    }
                                }
                            }
                        }
                        "web_fetch" | "web_search" => {
                            extract_urls(args, &mut ledger.key_urls, &mut seen_urls, 12);
                            extract_urls(&output.content, &mut ledger.key_urls, &mut seen_urls, 12);
                        }
                        _ => {}
                    }
                }
            }
        }
        ledger
    }

    pub fn render_bounded(&self, max_bytes: usize) -> String {
        let mut out = String::with_capacity(max_bytes.min(1024));
        if let Some(goal) = &self.original_goal {
            let g = take_bytes_at_char_boundary(goal, 360);
            let line = format!("\nGoal: {g}");
            if line.len() <= max_bytes {
                out.push_str(&line);
            }
        }
        let mut push_section = |header: &str, lines: &[String]| {
            if lines.is_empty() || out.len() >= max_bytes {
                return;
            }
            let block_hdr = format!("\n{header}: ");
            if out.len() + block_hdr.len() >= max_bytes {
                return;
            }
            out.push_str(&block_hdr);
            for (idx, line) in lines.iter().enumerate() {
                let sep = if idx == 0 { "" } else { " | " };
                if out.len() + sep.len() + line.len() > max_bytes {
                    let room = max_bytes.saturating_sub(out.len() + sep.len() + 3);
                    if room > 8 {
                        out.push_str(sep);
                        out.push_str(take_bytes_at_char_boundary(line, room));
                        out.push_str("...");
                    }
                    break;
                }
                out.push_str(sep);
                out.push_str(line);
            }
        };
        push_section("Corrections", &self.follow_up_corrections);
        push_section("Milestones", &self.completed_milestones);
        push_section("PendingPlan", &self.pending_plan_steps);
        push_section("Blockers", &self.known_blockers);
        push_section("ChangedFiles", &self.changed_files);
        push_section("Receipts", &self.verified_receipt_ids);
        push_section("URLs", &self.key_urls);
        out
    }
}

fn first_message_snippet(content: &[ContentItem], max_bytes: usize) -> String {
    let mut out = String::new();
    for text in content.iter().filter_map(ContentItem::as_text) {
        if out.len() >= max_bytes {
            break;
        }
        if !out.is_empty() && !text.is_empty() {
            out.push(' ');
        }
        let room = max_bytes.saturating_sub(out.len());
        out.push_str(take_bytes_at_char_boundary(text.trim(), room));
    }
    out.replace(['\r', '\n'], " ").trim().to_string()
}

fn push_ring(target: &mut Vec<String>, item: String, max_len: usize) {
    if target.last().is_some_and(|prev| prev == &item) {
        return;
    }
    if target.len() >= max_len {
        target.remove(0);
    }
    target.push(item);
}

fn push_unique_bounded(
    target: &mut Vec<String>,
    seen: &mut HashSet<String>,
    value: &str,
    max_len: usize,
) {
    let v = value.trim();
    if v.is_empty() || target.len() >= max_len || seen.contains(v) {
        return;
    }
    let owned = take_bytes_at_char_boundary(v, 160).to_string();
    seen.insert(owned.clone());
    target.push(owned);
}

fn extract_receipt_id(content: &str) -> Option<&str> {
    let marker = "[runtime_receipt_id: ";
    let start = content.find(marker)? + marker.len();
    let end = content[start..].find(']')?;
    let id = content[start..start + end].trim();
    (!id.is_empty()).then_some(id)
}

fn extract_patch_paths(raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    let patch_text = serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| v.get("patch").and_then(serde_json::Value::as_str).map(String::from));
    let src = patch_text.as_deref().unwrap_or(raw);
    for line in src.lines() {
        let trimmed = line.trim();
        let path = trimmed
            .strip_prefix("*** Add File:")
            .or_else(|| trimmed.strip_prefix("*** Update File:"))
            .or_else(|| trimmed.strip_prefix("*** Delete File:"))
            .or_else(|| trimmed.strip_prefix("*** Move to:"));
        if let Some(p) = path {
            push_unique_bounded(out, seen, p.trim(), 16);
        }
    }
}

fn extract_urls(raw: &str, out: &mut Vec<String>, seen: &mut HashSet<String>, max_len: usize) {
    let mut cursor = 0usize;
    while out.len() < max_len && cursor < raw.len() {
        let tail = &raw[cursor..];
        let next_http = tail.find("http://");
        let next_https = tail.find("https://");
        let rel = match (next_http, next_https) {
            (Some(a), Some(b)) => a.min(b),
            (Some(a), None) => a,
            (None, Some(b)) => b,
            (None, None) => break,
        };
        let start = cursor + rel;
        let rest = &raw[start..];
        let end = rest
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(rest.len());
        let candidate = rest[..end].trim_end_matches(['.', ';']);
        if candidate.len() > 10 && candidate.len() <= 160 {
            push_unique_bounded(out, seen, candidate, max_len);
        }
        cursor = start + end.max(1);
    }
}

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
        Self::with_estimate_and_budget(prefix, tokens, MAX_HANDOFF_LEDGER_BYTES, true)
    }

    fn with_estimate_and_budget(
        prefix: &[ResponseItem],
        tokens: usize,
        summary_byte_cap: usize,
        include_highlights: bool,
    ) -> Self {
        let split = prefix.len();
        let header = format!(
            "[Context Compaction Summary]\n[Compacted {split} earlier history items (~{tokens} tokens, non-destructive view through index {split}).]"
        );
        let ledger_budget = summary_byte_cap
            .saturating_sub(header.len() + 16)
            .min(MAX_HANDOFF_LEDGER_BYTES);
        let ledger = HandoffLedger::from_prefix(prefix);
        let ledger_text = if ledger_budget >= 32 {
            ledger.render_bounded(ledger_budget)
        } else {
            String::new()
        };
        let used_with_ledger = header.len() + ledger_text.len();
        let highlights_room = summary_byte_cap.saturating_sub(used_with_ledger + 16);
        let summary_lines: Vec<String> = if include_highlights && (highlights_room >= 48 || summary_byte_cap == 0) {
            if prefix.len() <= 8 {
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
            }
        } else {
            Vec::new()
        };
        let mut summary = header;
        if !ledger_text.is_empty() {
            summary.push_str(&ledger_text);
        }
        if !summary_lines.is_empty() {
            let joined = summary_lines.join(" | ");
            let clipped = if summary_byte_cap == 0 {
                joined.as_str()
            } else {
                take_bytes_at_char_boundary(&joined, highlights_room)
            };
            if !clipped.is_empty() {
                summary.push_str("\n[Highlights: ");
                summary.push_str(clipped);
                summary.push(']');
            }
        }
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
        let remaining = active_tokens.saturating_sub(consumed);
        let summary_token_budget = low_water.saturating_sub(remaining);
        let summary_byte_cap = summary_token_budget
            .saturating_mul(4)
            .min(MAX_HANDOFF_LEDGER_BYTES + 1024);
        self.compaction = Some(CompactionView::with_estimate_and_budget(
            &self.items[..start + split],
            archived.saturating_add(consumed),
            summary_byte_cap,
            summary_token_budget == 0 || summary_token_budget >= 256,
        ));
        self.active_tokens = Some(remaining);
        true
    }

    /// Non-destructive manual compaction that ignores the automatic high-water
    /// trigger and compacts earlier complete exchanges down to `target_tokens`
    /// (bounded by keeping at least `keep_last_items` raw tail items).
    /// Returns `true` when the compaction boundary advanced.
    pub fn force_compact(&mut self, target_tokens: usize, keep_last_items: usize) -> bool {
        let min_keep = keep_last_items.max(2);
        let start = self
            .compaction
            .as_ref()
            .map_or(0, |v| v.compacted_through_idx.min(self.items.len()));
        let active = &self.items[start..];
        if active.len() <= min_keep {
            return false;
        }
        let active_tokens = *self
            .active_tokens
            .get_or_insert_with(|| Self::estimate_prompt_tokens(active));

        const SUMMARY_OVERHEAD_ESTIMATE: usize = 128;
        let suffix_budget = target_tokens.saturating_sub(SUMMARY_OVERHEAD_ESTIMATE);
        let max_split = active.len() - min_keep;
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
            if target_tokens > 0 && active_tokens.saturating_sub(consumed) <= suffix_budget {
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
        let remaining = active_tokens.saturating_sub(consumed);
        let summary_token_budget = if target_tokens > 0 {
            target_tokens.saturating_sub(remaining)
        } else {
            MAX_HANDOFF_LEDGER_BYTES / 4
        };
        let summary_byte_cap = summary_token_budget
            .saturating_mul(4)
            .min(MAX_HANDOFF_LEDGER_BYTES + 1024);
        self.compaction = Some(CompactionView::with_estimate_and_budget(
            &self.items[..start + split],
            archived.saturating_add(consumed),
            summary_byte_cap,
            summary_token_budget == 0 || summary_token_budget >= 256,
        ));
        self.active_tokens = Some(remaining);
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
