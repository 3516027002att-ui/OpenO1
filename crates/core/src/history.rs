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
/// Hard UTF-8 byte ceiling for the entire rendered compaction summary (header + ledger + highlights).
pub const MAX_SUMMARY_BYTES: usize = MAX_HANDOFF_LEDGER_BYTES + 1_024;
/// Default byte ceiling for the independent P0 task-control zone.
pub const MAX_P0_STATE_BYTES: usize = 2_048;

/// Conservative token estimate for an image artifact handle when estimating context budget.
const ESTIMATED_IMAGE_ARTIFACT_TOKENS: usize = 768;

/// Status of an entry in the effective P0 task-control ledger.
/// Superseded and revoked entries remain in audit history but are excluded from active prompts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P0Status {
    Active,
    Superseded,
    Revoked,
}

/// Authority level of a P0 task-control entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum P0Origin {
    /// Explicitly pinned by the user (or immutable authorization boundary).
    /// Cannot be overwritten or revoked by derived patches.
    UserPinned,
    /// Explicitly confirmed by the user.
    UserConfirmed,
    /// Extracted/derived automatically; requires confirmation before overriding user state.
    Derived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct P0Entry {
    pub id: String,
    pub topic_key: String,
    pub text: String,
    pub status: P0Status,
    pub origin: P0Origin,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_msg_id: Option<String>,
    pub seq: u64,
    #[serde(default)]
    pub pending_confirm_override: bool,
}

/// Constrained incremental mutation for [`P0ControlState`]. Blind full-text rewrites are disallowed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum P0Patch {
    Add {
        topic_key: String,
        text: String,
        origin: P0Origin,
        #[serde(default)]
        source_msg_id: Option<String>,
    },
    Replace {
        id: String,
        text: String,
        origin: P0Origin,
        #[serde(default)]
        source_msg_id: Option<String>,
        #[serde(default)]
        confirmed: bool,
    },
    Revoke {
        id: String,
        origin: P0Origin,
        #[serde(default)]
        source_msg_id: Option<String>,
        #[serde(default)]
        confirmed: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum P0ApplyOutcome {
    Applied { id: String, seq: u64 },
    PendingConfirmation { conflict_id: String, target_id: String },
    RejectedLocked { target_id: String },
    NotFound { id: String },
}

/// Effective P0 task-control state maintained independently from the compaction summary budget
/// while still accounted inside the overall context window budget.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct P0ControlState {
    #[serde(default)]
    entries: Vec<P0Entry>,
    #[serde(default)]
    next_seq: u64,
}

impl P0ControlState {
    pub fn entries(&self) -> &[P0Entry] {
        &self.entries
    }

    pub fn active_entries(&self) -> impl Iterator<Item = &P0Entry> {
        self.entries
            .iter()
            .filter(|e| e.status == P0Status::Active && !e.pending_confirm_override)
    }

    pub fn pending_confirmations(&self) -> impl Iterator<Item = &P0Entry> {
        self.entries
            .iter()
            .filter(|e| e.status == P0Status::Active && e.pending_confirm_override)
    }

    pub fn apply_patch(&mut self, patch: P0Patch) -> P0ApplyOutcome {
        match patch {
            P0Patch::Add {
                topic_key,
                text,
                origin,
                source_msg_id,
            } => {
                let text = text.trim().to_string();
                let topic_key = topic_key.trim().to_string();
                if text.is_empty() || topic_key.is_empty() {
                    return P0ApplyOutcome::NotFound { id: topic_key };
                }
                // Supersede an existing active entry on the same topic only when the new
                // origin is at least as authoritative as the existing entry; otherwise mark
                // as a pending confirmation conflict instead of overwriting silently.
                if let Some(existing_idx) = self.entries.iter().position(|e| {
                    e.status == P0Status::Active
                        && !e.pending_confirm_override
                        && e.topic_key == topic_key
                }) {
                    let existing_origin = self.entries[existing_idx].origin;
                    let existing_id = self.entries[existing_idx].id.clone();
                    if origin == P0Origin::Derived
                        && matches!(existing_origin, P0Origin::UserPinned | P0Origin::UserConfirmed)
                    {
                        self.next_seq = self.next_seq.saturating_add(1);
                        let seq = self.next_seq;
                        let id = format!("p0_{seq}");
                        self.entries.push(P0Entry {
                            id: id.clone(),
                            topic_key,
                            text,
                            status: P0Status::Active,
                            origin,
                            source_msg_id,
                            seq,
                            pending_confirm_override: true,
                        });
                        return P0ApplyOutcome::PendingConfirmation {
                            conflict_id: id,
                            target_id: existing_id,
                        };
                    }
                    if existing_origin == P0Origin::UserPinned && origin != P0Origin::UserPinned {
                        return P0ApplyOutcome::RejectedLocked {
                            target_id: existing_id,
                        };
                    }
                    self.entries[existing_idx].status = P0Status::Superseded;
                }
                if origin != P0Origin::Derived {
                    for e in &mut self.entries {
                        if e.status == P0Status::Active
                            && e.pending_confirm_override
                            && e.topic_key == topic_key
                        {
                            e.status = P0Status::Superseded;
                        }
                    }
                }
                self.next_seq = self.next_seq.saturating_add(1);
                let seq = self.next_seq;
                let id = format!("p0_{seq}");
                self.entries.push(P0Entry {
                    id: id.clone(),
                    topic_key,
                    text,
                    status: P0Status::Active,
                    origin,
                    source_msg_id,
                    seq,
                    pending_confirm_override: false,
                });
                P0ApplyOutcome::Applied { id, seq }
            }
            P0Patch::Replace {
                id,
                text,
                origin,
                source_msg_id,
                confirmed,
            } => {
                let Some(idx) = self
                    .entries
                    .iter()
                    .position(|e| e.id == id && e.status == P0Status::Active)
                else {
                    return P0ApplyOutcome::NotFound { id };
                };
                let existing_origin = self.entries[idx].origin;
                let topic_key = self.entries[idx].topic_key.clone();
                if existing_origin == P0Origin::UserPinned && origin != P0Origin::UserPinned {
                    if origin == P0Origin::Derived && !confirmed {
                        self.next_seq = self.next_seq.saturating_add(1);
                        let seq = self.next_seq;
                        let conflict_id = format!("p0_{seq}");
                        self.entries.push(P0Entry {
                            id: conflict_id.clone(),
                            topic_key,
                            text: text.trim().to_string(),
                            status: P0Status::Active,
                            origin,
                            source_msg_id,
                            seq,
                            pending_confirm_override: true,
                        });
                        return P0ApplyOutcome::PendingConfirmation {
                            conflict_id,
                            target_id: id,
                        };
                    }
                    return P0ApplyOutcome::RejectedLocked { target_id: id };
                }
                if existing_origin == P0Origin::UserConfirmed
                    && origin == P0Origin::Derived
                    && !confirmed
                {
                    self.next_seq = self.next_seq.saturating_add(1);
                    let seq = self.next_seq;
                    let conflict_id = format!("p0_{seq}");
                    self.entries.push(P0Entry {
                        id: conflict_id.clone(),
                        topic_key,
                        text: text.trim().to_string(),
                        status: P0Status::Active,
                        origin,
                        source_msg_id,
                        seq,
                        pending_confirm_override: true,
                    });
                    return P0ApplyOutcome::PendingConfirmation {
                        conflict_id,
                        target_id: id,
                    };
                }
                self.entries[idx].status = P0Status::Superseded;
                if origin != P0Origin::Derived || confirmed {
                    for e in &mut self.entries {
                        if e.status == P0Status::Active
                            && e.pending_confirm_override
                            && e.topic_key == topic_key
                        {
                            e.status = P0Status::Superseded;
                        }
                    }
                }
                self.next_seq = self.next_seq.saturating_add(1);
                let seq = self.next_seq;
                let new_id = format!("p0_{seq}");
                self.entries.push(P0Entry {
                    id: new_id.clone(),
                    topic_key,
                    text: text.trim().to_string(),
                    status: P0Status::Active,
                    origin,
                    source_msg_id,
                    seq,
                    pending_confirm_override: false,
                });
                P0ApplyOutcome::Applied { id: new_id, seq }
            }
            P0Patch::Revoke {
                id,
                origin,
                source_msg_id: _,
                confirmed,
            } => {
                let Some(idx) = self
                    .entries
                    .iter()
                    .position(|e| e.id == id && e.status == P0Status::Active)
                else {
                    return P0ApplyOutcome::NotFound { id };
                };
                let existing_origin = self.entries[idx].origin;
                if existing_origin == P0Origin::UserPinned && origin != P0Origin::UserPinned {
                    return P0ApplyOutcome::RejectedLocked { target_id: id };
                }
                if existing_origin == P0Origin::UserConfirmed
                    && origin == P0Origin::Derived
                    && !confirmed
                {
                    return P0ApplyOutcome::RejectedLocked { target_id: id };
                }
                let existing_topic = self.entries[idx].topic_key.clone();
                self.entries[idx].status = P0Status::Revoked;
                if origin != P0Origin::Derived || confirmed {
                    for e in &mut self.entries {
                        if e.status == P0Status::Active
                            && e.pending_confirm_override
                            && e.topic_key == existing_topic
                        {
                            e.status = P0Status::Superseded;
                        }
                    }
                }
                self.next_seq = self.next_seq.saturating_add(1);
                P0ApplyOutcome::Applied {
                    id,
                    seq: self.next_seq,
                }
            }
        }
    }

    /// Renders only `Active` entries (never `Superseded` / `Revoked` audit history),
    /// strictly bounded to `max_bytes`. Pending low-confidence conflicts carry `[待确认覆盖]`.
    pub fn render_active(&self, max_bytes: usize) -> Option<String> {
        if max_bytes == 0 {
            return None;
        }
        let has_active = self.entries.iter().any(|e| e.status == P0Status::Active);
        if !has_active {
            return None;
        }
        let mut active: Vec<&P0Entry> = self
            .entries
            .iter()
            .filter(|e| e.status == P0Status::Active)
            .collect();
        // Always prioritize authoritative pinned/confirmed entries before derived
        // or pending conflict proposals so low-priority notes cannot evict them.
        active.sort_by_key(|e| {
            let tier = if e.pending_confirm_override {
                3u8
            } else {
                match e.origin {
                    P0Origin::UserPinned => 0,
                    P0Origin::UserConfirmed => 1,
                    P0Origin::Derived => 2,
                }
            };
            (tier, e.seq)
        });
        let mut out = String::from("[P0 Task Control State]");
        for entry in active {
            let prefix = if entry.pending_confirm_override {
                "[待确认覆盖] "
            } else {
                ""
            };
            let lock = match entry.origin {
                P0Origin::UserPinned => "pinned",
                P0Origin::UserConfirmed => "confirmed",
                P0Origin::Derived => "derived",
            };
            let line = format!(
                "\n- [{id}|{lock}|{topic}] {prefix}{text}",
                id = entry.id,
                topic = entry.topic_key,
                text = entry.text.replace(['\r', '\n'], " "),
            );
            if out.len() + line.len() > max_bytes {
                break;
            }
            out.push_str(&line);
        }
        (out.len() > "[P0 Task Control State]".len()).then_some(out)
    }

    pub fn estimated_active_tokens(&self, max_bytes: usize) -> usize {
        self.render_active(max_bytes)
            .map_or(0, |s| approx_token_count(&s) + 4)
    }
}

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
        let mut pending_calls: HashMap<PairKeyRef<'_>, (&str, &str)> = HashMap::new();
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
                    let full = first_message_snippet(content, MAX_SUMMARY_BYTES);
                    if full.starts_with("[Context Compaction Summary]") {
                        // Preserve structured ledger fields from a previously flattened summary
                        // instead of discarding Goal/Corrections/Milestones/Blockers/ChangedFiles.
                        let raw_text = join_message_text(content, MAX_SUMMARY_BYTES);
                        ledger.merge_summary_text(
                            &raw_text,
                            &mut seen_files,
                            &mut seen_urls,
                            &mut seen_receipts,
                        );
                        continue;
                    }
                    let raw = first_message_snippet(content, 400);
                    if raw.is_empty() {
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
                    pending_calls.insert(
                        PairKeyRef::Function(call_id.as_str()),
                        (name.as_str(), arguments.as_str()),
                    );
                }
                ResponseItem::CustomToolCall {
                    call_id,
                    name,
                    input,
                } => {
                    pending_calls.insert(
                        PairKeyRef::Custom(call_id.as_str()),
                        (name.as_str(), input.as_str()),
                    );
                }
                ResponseItem::FunctionCallOutput { call_id, output } => {
                    let key = PairKeyRef::Function(call_id.as_str());
                    Self::ingest_tool_output(
                        &mut ledger,
                        pending_calls.remove(&key),
                        output,
                        &mut seen_files,
                        &mut seen_urls,
                        &mut seen_receipts,
                    );
                }
                ResponseItem::CustomToolCallOutput { call_id, output } => {
                    let key = PairKeyRef::Custom(call_id.as_str());
                    Self::ingest_tool_output(
                        &mut ledger,
                        pending_calls.remove(&key),
                        output,
                        &mut seen_files,
                        &mut seen_urls,
                        &mut seen_receipts,
                    );
                }
            }
        }
        ledger
    }

    fn ingest_tool_output(
        ledger: &mut Self,
        pending: Option<(&str, &str)>,
        output: &ToolOutputPayload,
        seen_files: &mut HashSet<String>,
        seen_urls: &mut HashSet<String>,
        seen_receipts: &mut HashSet<String>,
    ) {
        let explicit_fail = output.success == Some(false);
        let explicit_ok = output.success == Some(true);
        if let Some(tag_start) = output.content.find("[blocker_source=") {
            let line = take_bytes_at_char_boundary(
                output.content[tag_start..].lines().next().unwrap_or(""),
                180,
            );
            if !line.is_empty() {
                push_ring(&mut ledger.known_blockers, line.to_string(), 6);
            }
        }
        if explicit_fail {
            return;
        }

        // Only record explicit runtime receipts; never insert bare read-only `call_id`s
        // because doing so fills the 16-slot ring and evicts real verification receipts.
        if explicit_ok && let Some(rcpt) = extract_receipt_id(&output.content) {
            push_unique_bounded(&mut ledger.verified_receipt_ids, seen_receipts, rcpt, 16);
        }

        let Some((tool_name, args)) = pending else {
            return;
        };
        match tool_name {
            "apply_patch" => {
                extract_patch_paths(args, &mut ledger.changed_files, seen_files);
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
                                take_bytes_at_char_boundary(&format!("[{status}] {step}"), 120)
                                    .to_string(),
                            );
                        }
                    }
                }
            }
            "web_fetch" | "web_search" => {
                extract_urls(args, &mut ledger.key_urls, seen_urls, 12);
                extract_urls(&output.content, &mut ledger.key_urls, seen_urls, 12);
            }
            _ => {}
        }
    }

    fn merge_summary_text(
        &mut self,
        raw: &str,
        seen_files: &mut HashSet<String>,
        seen_urls: &mut HashSet<String>,
        seen_receipts: &mut HashSet<String>,
    ) {
        for line in raw.lines() {
            let line = line.trim();
            if let Some(goal) = line.strip_prefix("Goal: ") {
                if self.original_goal.is_none() && !goal.trim().is_empty() {
                    self.original_goal = Some(take_bytes_at_char_boundary(goal.trim(), 360).to_string());
                }
            } else if let Some(rest) = line.strip_prefix("Corrections: ") {
                for entry in rest.split(" | ") {
                    let e = entry.trim();
                    if !e.is_empty() {
                        push_ring(&mut self.follow_up_corrections, e.to_string(), 4);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("Milestones: ") {
                for entry in rest.split(" | ") {
                    let e = entry.trim();
                    if !e.is_empty() {
                        push_ring(&mut self.completed_milestones, e.to_string(), 8);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("PendingPlan: ") {
                self.pending_plan_steps.clear();
                for entry in rest.split(" | ").take(12) {
                    let e = entry.trim();
                    if !e.is_empty() {
                        self.pending_plan_steps
                            .push(take_bytes_at_char_boundary(e, 120).to_string());
                    }
                }
            } else if let Some(rest) = line.strip_prefix("Blockers: ") {
                for entry in rest.split(" | ") {
                    let e = entry.trim();
                    if !e.is_empty() {
                        push_ring(&mut self.known_blockers, e.to_string(), 6);
                    }
                }
            } else if let Some(rest) = line.strip_prefix("ChangedFiles: ") {
                for entry in rest.split(" | ") {
                    push_unique_bounded(&mut self.changed_files, seen_files, entry, 16);
                }
            } else if let Some(rest) = line.strip_prefix("Receipts: ") {
                for entry in rest.split(" | ") {
                    push_unique_bounded(&mut self.verified_receipt_ids, seen_receipts, entry, 16);
                }
            } else if let Some(rest) = line.strip_prefix("URLs: ") {
                for entry in rest.split(" | ") {
                    push_unique_bounded(&mut self.key_urls, seen_urls, entry, 12);
                }
            }
        }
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

fn join_message_text(content: &[ContentItem], max_bytes: usize) -> String {
    let mut out = String::new();
    for text in content.iter().filter_map(ContentItem::as_text) {
        if out.len() >= max_bytes {
            break;
        }
        if !out.is_empty() && !text.is_empty() {
            out.push('\n');
        }
        let room = max_bytes.saturating_sub(out.len());
        out.push_str(take_bytes_at_char_boundary(text, room));
    }
    out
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
    /// Original byte budget applied when constructing this view so repairs and
    /// checkpoint rebuilds never silently bypass the cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary_byte_cap: Option<usize>,
}

impl CompactionView {
    /// Rebuild the view after filtering transient items from a checkpoint.
    /// The caller preserves the original exchange boundary in the filtered log.
    pub fn from_prefix(prefix: &[ResponseItem]) -> Self {
        Self::from_prefix_with_budget(prefix, MAX_HANDOFF_LEDGER_BYTES)
    }

    pub fn from_prefix_with_budget(prefix: &[ResponseItem], summary_byte_cap: usize) -> Self {
        let clamped_cap = summary_byte_cap.min(MAX_SUMMARY_BYTES);
        Self::with_estimate_and_budget(
            prefix,
            ContextManager::estimate_prompt_tokens(prefix),
            clamped_cap,
            clamped_cap >= 1_024,
        )
    }

    fn with_estimate_and_budget(
        prefix: &[ResponseItem],
        tokens: usize,
        summary_byte_cap: usize,
        include_highlights: bool,
    ) -> Self {
        let split = prefix.len();
        let clamped_cap = summary_byte_cap.min(MAX_SUMMARY_BYTES);
        let header = format!(
            "[Context Compaction Summary]\n[Compacted {split} earlier history items (~{tokens} tokens, non-destructive view through index {split}).]"
        );
        let ledger_budget = clamped_cap
            .saturating_sub(header.len() + 16)
            .min(MAX_HANDOFF_LEDGER_BYTES);
        let ledger = HandoffLedger::from_prefix(prefix);
        let ledger_text = if ledger_budget >= 32 {
            ledger.render_bounded(ledger_budget)
        } else {
            String::new()
        };
        let used_with_ledger = header.len() + ledger_text.len();
        let highlights_room = clamped_cap.saturating_sub(used_with_ledger + 16);
        let summary_lines: Vec<String> = if include_highlights && highlights_room >= 48 {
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
            let clipped = take_bytes_at_char_boundary(&joined, highlights_room);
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
            summary_byte_cap: Some(clamped_cap),
        }
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ContextManager {
    /// Complete, non-destructive history log. Compaction NEVER discards items from here.
    items: Vec<ResponseItem>,
    compaction: Option<CompactionView>,
    /// Independent P0 task-control state (superseded/revoked entries stay in audit history).
    #[serde(default)]
    p0_state: P0ControlState,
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
            p0_state: P0ControlState::default(),
            active_tokens: None,
        }
    }

    pub fn p0_state(&self) -> &P0ControlState {
        &self.p0_state
    }

    pub fn p0_state_mut(&mut self) -> &mut P0ControlState {
        &mut self.p0_state
    }

    pub fn apply_p0_patch(&mut self, patch: P0Patch) -> P0ApplyOutcome {
        self.p0_state.apply_patch(patch)
    }

    pub fn p0_prompt_item(&self, max_bytes: usize) -> Option<ResponseItem> {
        self.p0_state
            .render_active(max_bytes)
            .map(|text| ResponseItem::message(Role::User, text))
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
        let existing_cap = self
            .compaction
            .as_ref()
            .and_then(|v| v.summary_byte_cap)
            .unwrap_or(MAX_HANDOFF_LEDGER_BYTES)
            .min(MAX_SUMMARY_BYTES);
        let added_to_prefix = insertions.partition_point(|(idx, _)| *idx < split);
        for (idx, output) in insertions.into_iter().rev() {
            self.items.insert(idx + 1, output);
        }
        if added_to_prefix > 0 {
            self.compaction = Some(CompactionView::from_prefix_with_budget(
                &self.items[..split + added_to_prefix],
                existing_cap,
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

    /// Non-destructive hysteresis compaction accounting for independent overhead
    /// (`kernel + P0 + re-injected question`) inside the overall context budget.
    pub fn compact_if_needed_with_reserved(
        &mut self,
        max_tokens: usize,
        keep_last_items: usize,
        reserved_tokens: usize,
    ) -> bool {
        let history_budget = max_tokens.saturating_sub(reserved_tokens);
        if history_budget == 0 {
            return self.compact_with_hysteresis(
                1,
                keep_last_items,
                DEFAULT_COMPACTION_HIGH_WATER_BPS,
                DEFAULT_COMPACTION_LOW_WATER_BPS,
            );
        }
        self.compact_with_hysteresis(
            history_budget,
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

        // Reserve room matching the actual handoff ledger ceiling (up to 25% of target
        // on smaller windows) instead of a hardcoded 128-token underestimate.
        let summary_reserve = (low_water / 4).min(MAX_HANDOFF_LEDGER_BYTES / 4);
        let suffix_budget = low_water.saturating_sub(summary_reserve);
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
            .min(MAX_SUMMARY_BYTES);
        self.compaction = Some(CompactionView::with_estimate_and_budget(
            &self.items[..start + split],
            archived.saturating_add(consumed),
            summary_byte_cap,
            summary_token_budget >= 256,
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

        let summary_reserve = (target_tokens / 4).min(MAX_HANDOFF_LEDGER_BYTES / 4);
        let suffix_budget = target_tokens.saturating_sub(summary_reserve);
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
            .min(MAX_SUMMARY_BYTES);
        self.compaction = Some(CompactionView::with_estimate_and_budget(
            &self.items[..start + split],
            archived.saturating_add(consumed),
            summary_byte_cap,
            summary_token_budget >= 256,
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
        // Zero-room budget must stay bounded (no unbounded [Highlights] dump) and never leak reasoning.
        assert!(ctx.compact_if_needed(1, 2));
        let tight = ctx.for_prompt_without_reasoning();
        assert_eq!(tight.len(), 2);
        assert!(!tight[0].message_text().unwrap().contains("private"));
        assert!(!tight[0].message_text().unwrap().contains("[Highlights:"));

        // With summary budget available, visible text is retained while reasoning stays excluded.
        let summary = CompactionView::from_prefix_with_budget(&ctx.items()[..4], 1_024);
        let text = summary.summary_item.message_text().unwrap();
        assert!(text.contains("visible old"));
        assert!(!text.contains("private"));
        let interactive = ctx.for_prompt();
        assert_eq!(interactive[1].reasoning_text(), Some("private recent"));
        assert_eq!(tight[1].message_text().as_deref(), Some("visible recent"));
    }

    #[test]
    fn handoff_ledger_namespaces_pending_calls_preserves_receipts_and_p0_locks_pinned() {
        let mut ledger_ctx = Vec::new();
        ledger_ctx.push(ResponseItem::message(Role::User, "original task goal"));
        ledger_ctx.push(ResponseItem::FunctionCall {
            call_id: "same_id".into(),
            name: "read_file".into(),
            arguments: r#"{"file_path":"a.rs"}"#.into(),
        });
        ledger_ctx.push(ResponseItem::CustomToolCall {
            call_id: "same_id".into(),
            name: "apply_patch".into(),
            input: "*** Begin Patch\n*** Update File: src/lib.rs\n*** End Patch".into(),
        });
        ledger_ctx.push(ResponseItem::FunctionCallOutput {
            call_id: "same_id".into(),
            output: ToolOutputPayload::with_success("file contents", true),
        });
        ledger_ctx.push(ResponseItem::CustomToolCallOutput {
            call_id: "same_id".into(),
            output: ToolOutputPayload::with_success("[runtime_receipt_id: rcpt_real_1] patched", true),
        });
        // Add 20 read-only calls without receipt markers; real receipt must NOT be evicted.
        for i in 0..20 {
            let cid = format!("ro_{i}");
            ledger_ctx.push(ResponseItem::FunctionCall {
                call_id: cid.clone(),
                name: "read_file".into(),
                arguments: "{}".into(),
            });
            ledger_ctx.push(ResponseItem::FunctionCallOutput {
                call_id: cid,
                output: ToolOutputPayload::with_success("ok", true),
            });
        }
        // Untagged (`success: None`) apply_patch must not be dropped as failure or forge receipt.
        ledger_ctx.push(ResponseItem::CustomToolCall {
            call_id: "untagged".into(),
            name: "apply_patch".into(),
            input: "*** Begin Patch\n*** Update File: src/legacy.rs\n*** End Patch".into(),
        });
        ledger_ctx.push(ResponseItem::CustomToolCallOutput {
            call_id: "untagged".into(),
            output: ToolOutputPayload::from_text("[runtime_receipt_id: rcpt_unverified]"),
        });

        let ledger = HandoffLedger::from_prefix(&ledger_ctx);
        assert!(ledger.changed_files.contains(&"src/lib.rs".to_string()));
        assert!(ledger.changed_files.contains(&"src/legacy.rs".to_string()));
        assert_eq!(ledger.verified_receipt_ids, vec!["rcpt_real_1".to_string()]);

        // Re-compacting a flattened summary preserves Goal and ChangedFiles.
        let flattened = vec![CompactionView::from_prefix(&ledger_ctx).summary_item];
        let rebuilt = HandoffLedger::from_prefix(&flattened);
        assert_eq!(rebuilt.original_goal.as_deref(), Some("original task goal"));
        assert!(rebuilt.changed_files.contains(&"src/lib.rs".to_string()));
        assert_eq!(rebuilt.verified_receipt_ids, vec!["rcpt_real_1".to_string()]);

        // P0 authority boundaries & superseding keep active slot lean.
        let mut p0 = P0ControlState::default();
        let P0ApplyOutcome::Applied { id: pin_id, .. } = p0.apply_patch(P0Patch::Add {
            topic_key: "scope".into(),
            text: "Do not touch prod DB".into(),
            origin: P0Origin::UserPinned,
            source_msg_id: Some("m1".into()),
        }) else {
            panic!("expected pinned add");
        };
        assert!(matches!(
            p0.apply_patch(P0Patch::Revoke {
                id: pin_id.clone(),
                origin: P0Origin::Derived,
                source_msg_id: None,
                confirmed: true,
            }),
            P0ApplyOutcome::RejectedLocked { .. }
        ));
        assert!(matches!(
            p0.apply_patch(P0Patch::Replace {
                id: pin_id,
                text: "Modify prod DB".into(),
                origin: P0Origin::Derived,
                source_msg_id: None,
                confirmed: false,
            }),
            P0ApplyOutcome::PendingConfirmation { .. }
        ));
        let rendered = p0.render_active(MAX_P0_STATE_BYTES).unwrap();
        assert!(rendered.contains("Do not touch prod DB"));
        assert!(rendered.contains("[待确认覆盖]"));

        // Priority ordering: UserPinned survives tight byte cap ahead of Derived entries.
        let mut p0_prio = P0ControlState::default();
        p0_prio.apply_patch(P0Patch::Add {
            topic_key: "note".into(),
            text: "d".repeat(120),
            origin: P0Origin::Derived,
            source_msg_id: None,
        });
        p0_prio.apply_patch(P0Patch::Add {
            topic_key: "auth".into(),
            text: "Never drop prod".into(),
            origin: P0Origin::UserPinned,
            source_msg_id: Some("m2".into()),
        });
        let tight = p0_prio.render_active(96).unwrap();
        assert!(tight.contains("Never drop prod"));
        assert!(!tight.contains("ddd"));

        // Authoritative resolution clears stale pending_confirm_override on the same topic.
        assert!(matches!(
            p0.apply_patch(P0Patch::Add {
                topic_key: "scope".into(),
                text: "Read-only prod DB".into(),
                origin: P0Origin::UserPinned,
                source_msg_id: Some("m3".into()),
            }),
            P0ApplyOutcome::Applied { .. }
        ));
        let after = p0.render_active(MAX_P0_STATE_BYTES).unwrap();
        assert!(after.contains("Read-only prod DB"));
        assert!(!after.contains("[待确认覆盖]"));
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
