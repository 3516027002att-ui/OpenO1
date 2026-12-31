use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::items::TokenUsage;
use crate::plan::UpdatePlanArgs;
use crate::policy::DesktopLeaseState;
use crate::policy::ReviewDecision;

/// UTF-8 prefix retained for one live disclosure. This does not constrain
/// model output or execution. Deferred delivery preserves one extra character
/// when necessary so the desktop can distinguish truncation from completion.
pub const REASONING_DISPLAY_BYTES: usize = 256 * 1024;

/// Attachment identities accepted by the artifact and external-reference stores.
pub fn is_attachment_ref(id: &str) -> bool {
    id.strip_prefix("art_").is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    }) || id.strip_prefix("xref_").is_some_and(|key| {
        (1..=96).contains(&key.len())
            && key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    })
}

/// Project only handler-supplied fields suitable for both SSE and saved receipts.
/// Never copy the raw tool metadata, file body, hash or local path.
pub fn attachment_display_meta(tool: &str, meta: &serde_json::Value) -> Option<serde_json::Value> {
    use serde_json::Value;
    if !matches!(tool, "read_attachment" | "write_attachment") {
        return None;
    }
    let id = meta.get("ref_id")?.as_str().filter(|id| is_attachment_ref(id))?;
    let mut out = serde_json::json!({"ref_id": id});
    if let Some(name) = meta.get("name").and_then(Value::as_str) {
        let base = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
        let safe: String = crate::take_bytes_at_char_boundary(base, 240)
            .chars()
            .filter(|c| !c.is_control())
            .collect();
        if !safe.is_empty() {
            out["name"] = Value::String(safe);
        }
    }
    if let Some(len) = meta.get("byte_len").and_then(Value::as_u64) {
        out["byte_len"] = Value::from(len);
    }
    if tool == "read_attachment" {
        for key in ["byte_offset", "next_byte_offset"] {
            if let Some(offset) = meta.get(key).and_then(Value::as_u64) {
                out[key] = Value::from(offset);
            }
        }
    } else if let Some(changed) = meta.get("changed").and_then(Value::as_bool) {
        out["changed"] = Value::Bool(changed);
    }
    Some(out)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    pub msg: EventMsg,
}

/// Routing scope attached to every daemon SSE event envelope (PRD §2.4).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct EventScope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
}

impl EventScope {
    pub fn matches_filter(
        &self,
        project_id: Option<&str>,
        chat_id: Option<&str>,
        work_id: Option<&str>,
    ) -> bool {
        if let Some(pid) = project_id
            && self.project_id.as_deref() != Some(pid)
        {
            return false;
        }
        if let Some(cid) = chat_id
            && self.chat_id.as_deref() != Some(cid)
        {
            return false;
        }
        if let Some(wid) = work_id
            && self.work_id.as_deref() != Some(wid)
        {
            return false;
        }
        true
    }
}

/// Ordered SSE / EventBus envelope delivered over `GET /v1/events` (PRD §2.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonEventEnvelope {
    pub seq: u64,
    pub ts_ms: u64,
    pub scope: EventScope,
    pub event: EventMsg,
}

/// Only these tools produce entries in the Work terminal.
pub fn is_shell_command(name: &str) -> bool {
    matches!(name, "exec_command" | "shell_command")
}

/// One public preview, never a reconstructed pair. Call IDs can collide
/// across workers. The sequence is local to the durable log, not the SSE bus.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCommandEvent {
    pub seq: u64,
    pub ts_ms: u64,
    pub name: String,
    pub preview: String,
    pub result: Option<WorkCommandResult>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCommandResult {
    pub success: bool,
    pub duration_ms: u64,
}

/// Ascending events from the newest page strictly before the supplied cursor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCommandPage {
    pub work_id: String,
    pub events: Vec<WorkCommandEvent>,
    pub next_before: Option<u64>,
}

/// Snapshot of a Work main agent's context-window occupancy and compaction state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkContextStats {
    pub used_tokens: u64,
    pub full_tokens: u64,
    pub max_tokens: u64,
    pub auto_compact_at_tokens: u64,
    pub total_items: usize,
    pub active_items: usize,
    pub compacted_items: usize,
    pub compacted_tokens: u64,
    pub summary_tokens: u64,
    #[serde(default)]
    pub system_prompt_tokens: u64,
    #[serde(default)]
    pub tool_schema_tokens: u64,
    #[serde(default)]
    pub skill_index_tokens: u64,
    #[serde(default)]
    pub zone1_tokens: u64,
    #[serde(default)]
    pub project_tokens: u64,
    #[serde(default)]
    pub attached_tokens: u64,
    #[serde(default)]
    pub overhead_tokens: u64,
    #[serde(default)]
    pub is_estimated: bool,
    pub percent: u8,
}

/// Public timeline projections. Deliberately independent of the raw event
/// enum, so adding a field there can never leak it into a conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WorkHistoryKind {
    AgentMessage {
        message: String,
        #[serde(rename = "r", alias = "role", default, skip_serializing_if = "Option::is_none")]
        role: Option<String>,
    },
    Reasoning { text: String },
    ToolCall { name: String, success: bool, duration_ms: u64 },
    Phase { phase: String },
    State { status: String },
    Worker { archetype: String, status: String, phase: String },
    Steering { status: String, count: u64 },
    Boost { route: String, round: u64 },
    Verification { passed: bool },
    Plan {
        completed: u64,
        total: u64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        steps: Vec<crate::plan::PlanItemArg>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        explanation: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHistoryEvent {
    pub seq: u64,
    pub ts_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker_id: Option<String>,
    pub kind: WorkHistoryKind,
}

/// Ascending durable seqs, independent of ephemeral SSE sequence numbers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkHistoryPage {
    pub work_id: String,
    pub events: Vec<WorkHistoryEvent>,
    pub next_before: Option<u64>,
}

/// Rehydratable pending approval descriptor exposed to Desktop, CLI, and Mobile clients (PRD §6.4).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingApprovalView {
    pub seq: u64,
    pub approval_id: String,
    pub scope_id: String,
    pub call_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    pub tool_name: String,
    pub reason: String,
    pub summary: String,
    pub created_at_ms: u64,
}

/// A display request, never an instruction to run a command or navigate to a URL.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum PanelContent {
    Text { text: String },
    Html { html: String },
    File { path: String },
    OpenUi {
        doc_id: String,
        title: String,
        surface: String,
        library: String,
        mode: String,
        revision: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventMsg {
    QuestionsChanged { pending: usize },
    SwarmUpdated {
        work_id: String,
        revision: u64,
        head_seq: u64,
    },
    PanelRequested {
        title: String,
        content: PanelContent,
    },
    /// Durable OpenUI document snapshot update (idempotent by `(doc_id, source_revision, state_revision)`).
    OpenUiUpdated {
        doc_id: String,
        owner_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node_id: Option<String>,
        title: String,
        surface: String,
        library_id: String,
        revision: u64,
        #[serde(default)]
        source_revision: u64,
        #[serde(default)]
        state_revision: u64,
    },
    /// Reactive `$state` JSON snapshot update for an OpenUI document.
    OpenUiStateChanged {
        doc_id: String,
        revision: u64,
        #[serde(default)]
        state_revision: u64,
        state_json: String,
    },
    SessionConfigured {
        session_id: String,
        model: String,
        cwd: PathBuf,
    },
    TurnStarted {
        turn_id: String,
    },
    AgentReasoningDelta {
        delta: String,
    },
    /// Completed step-level public reasoning display text (persisted for replay).
    AgentReasoning {
        text: String,
    },
    AgentMessageDelta {
        delta: String,
    },
    AgentMessage {
        message: String,
        #[serde(alias = "r", default, skip_serializing_if = "Option::is_none")]
        role: Option<crate::timeline::TimelineTextRole>,
    },
    ToolCallBegin {
        call_id: String,
        tool_name: String,
        arguments_preview: String,
    },
    ToolCallEnd {
        call_id: String,
        tool_name: String,
        success: bool,
        duration_ms: u64,
        output_preview: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_meta: Option<serde_json::Value>,
    },
    ApprovalRequested {
        approval_id: String,
        scope_id: String,
        call_id: String,
        tool_name: String,
        reason: String,
        summary: String,
    },
    ApprovalResolved {
        approval_id: String,
        scope_id: String,
        call_id: String,
        decision: ReviewDecision,
    },
    DesktopLeaseChanged {
        state: DesktopLeaseState,
    },
    ResyncRequired {
        earliest_available_seq: u64,
        latest_seq: u64,
        reason: String,
    },
    MemoryConflictDetected {
        memory_id: String,
        layer: String,
        reason: String,
    },
    DreamLifecycle {
        run_id: String,
        status: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    WorkNotification {
        work_id: String,
        chat_id: String,
        status: String,
        summary: String,
    },
    /// Persisted Work lifecycle change, including Works with no parent chat.
    WorkStateChanged {
        work_id: String,
        status: String,
    },
    ChatNodeUpdated {
        chat_id: String,
        node_id: String,
        branch_id: String,
        kind: String,
    },
    OrchestrationPhaseChanged {
        run_id: String,
        from_phase: String,
        to_phase: String,
        reason: String,
    },
    /// Public status only. Never include the private conversation or project memory.
    BoostProgress {
        run_id: String,
        route: String,
        reason: String,
        round: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sampling: Option<crate::reasoning::SamplingSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair_reason: Option<String>,
        #[serde(default)]
        gaps: Vec<String>,
        stagnant_rounds: u64,
    },
    /// A delta, counted once per accepted Work-level instruction.
    WorkSteering {
        run_id: String,
        status: String,
        count: u64,
    },
    WorkerLifecycle {
        run_id: String,
        worker_id: String,
        archetype: String,
        status: String,
        phase: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    GateEvaluated {
        run_id: String,
        gate_name: String,
        passed: bool,
        score_bps: u16,
        reason: String,
    },
    VerificationRecorded {
        run_id: String,
        route_id: String,
        verifier_id: String,
        passed: bool,
        score_bps: u16,
        workspace_remained_clean: bool,
        summary: String,
    },
    PlanUpdate(UpdatePlanArgs),
    TokenCount(TokenUsage),
    WorkContextStats(WorkContextStats),
    Warning {
        message: String,
    },
    Error {
        message: String,
    },
    TurnAborted {
        turn_id: String,
        reason: TurnAbortReason,
    },
    TurnComplete {
        turn_id: String,
        last_agent_message: Option<String>,
        usage: TokenUsage,
        tool_calls_count: usize,
    },
    ShutdownComplete,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnAbortReason {
    Interrupted,
    GoalBlocked,
    GoalStalled,
    MaxTurnsReached,
    BudgetExhausted,
    VerificationFailed,
    Denied,
    Error,
}
