use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::items::TokenUsage;
use crate::plan::UpdatePlanArgs;
use crate::policy::DesktopLeaseState;
use crate::policy::ReviewDecision;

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventMsg {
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
    AgentMessageDelta {
        delta: String,
    },
    AgentMessage {
        message: String,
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
    MaxTurnsReached,
    BudgetExhausted,
    VerificationFailed,
    Denied,
    Error,
}
