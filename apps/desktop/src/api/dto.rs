//! Wire-format DTO mirror for the local `openo1d` daemon (`v1` REST + SSE API).
//!
//! This file is a **mirror**, not a redesign: every struct, field name, type, serde attribute,
//! rename rule, and enum representation matches the daemon's authoritative types in:
//! - `crates/storage/src/models.rs`
//! - `crates/protocol/src/{lib,items,plan,policy,event}.rs`
//! - `crates/daemon/src/{routes/*,error,lock,lib}.rs`
//! - `crates/runtime/src/{lib,chat_engine,work_manager,model_pool}.rs`
//! - `crates/heraclitus/src/{types,boost/workspace_lease}.rs`
//! - `crates/tools/src/{capability,locks}.rs`
//!
//! When any daemon DTO changes, this file MUST be regenerated/updated to stay in lockstep.
//! No `deny_unknown_fields` is used anywhere so additive daemon changes remain tolerated.

use serde::{Deserialize, Serialize};
use serde_json::Value;

// On a PATCH field, serde's default handles absence. If the key is present,
// wrap even an explicit null so only an omitted key means "unchanged".
fn deserialize_nullable_patch<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

// --- Protocol primitives (mirrors crates/protocol) -----------------------------------------

pub use openo1_protocol::OrchestrationProfileKind;
pub use openo1_protocol::ReasoningEffort;
pub use openo1_protocol::WorkModelSelection;
pub use openo1_protocol::{WorkContextStats, WorkHistoryEvent, WorkHistoryKind, WorkHistoryPage};

/// An omitted route delegates classification to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BoostRoute {
    Solo,
    Implementer,
    Investigator,
    MathProver,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionTier {
    ReadOnly,
    #[default]
    Restricted,
    FullAccess,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilityKind {
    Workspace,
    Shell,
    Web,
    Browser,
    ComputerUse,
    Math,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionTier {
    #[default]
    ChatLight,
    WorkStandard,
    WorkBoost,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderDialect {
    #[default]
    OpenAiCompatible,
    DeepSeek,
    OpenAiResponses,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityPolicy {
    #[serde(default)]
    pub permission_tier: PermissionTier,
    #[serde(default = "default_true")]
    pub allow_workspace_read: bool,
    #[serde(default = "default_true")]
    pub allow_workspace_write: bool,
    #[serde(default = "default_true")]
    pub allow_shell: bool,
    #[serde(default = "default_true")]
    pub allow_web_read: bool,
    #[serde(default)]
    pub allow_web_write: bool,
    #[serde(default = "default_true")]
    pub allow_browser_read: bool,
    #[serde(default)]
    pub allow_browser_interact: bool,
    #[serde(default)]
    pub allow_desktop_screen_read: bool,
    #[serde(default)]
    pub allow_computer_use: bool,
    #[serde(default = "default_true")]
    pub allow_math: bool,
    #[serde(default = "default_true")]
    pub enforce_ssrf_guard: bool,
    #[serde(default = "default_true")]
    pub block_daemon_loopback: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_domains: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub denied_domains: Vec<String>,
}

impl Default for CapabilityPolicy {
    fn default() -> Self {
        Self {
            permission_tier: PermissionTier::Restricted,
            allow_workspace_read: true,
            allow_workspace_write: true,
            allow_shell: true,
            allow_web_read: true,
            allow_web_write: false,
            allow_browser_read: true,
            allow_browser_interact: false,
            allow_desktop_screen_read: false,
            allow_computer_use: false,
            allow_math: true,
            enforce_ssrf_guard: true,
            block_daemon_loopback: true,
            allowed_domains: Vec::new(),
            denied_domains: Vec::new(),
        }
    }
}

/// Three-mode token budget contract (`{ "mode": "output_tokens", "limit": u64 }` |
/// `{ "mode": "total_tokens", "limit": u64 }` | `{ "mode": "unlimited" }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "mode", content = "limit", rename_all = "snake_case")]
pub enum BudgetMode {
    OutputTokens(u64),
    TotalTokens(u64),
    Unlimited,
}

impl Default for BudgetMode {
    fn default() -> Self {
        Self::TotalTokens(200_000)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ApprovedForSession,
    Denied,
    Abort,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum WorkerControlAction {
    Pause,
    Resume,
    Cancel,
    Steer { guidance: String },
}

/// Mirrors `openo1_protocol::ContentItem`: internally tagged by `type` with snake_case.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentItem {
    Text {
        text: String,
    },
    ImageArtifact {
        artifact_id: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        width: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        height: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ImageDetail>,
    },
    FileArtifact {
        artifact_id: String,
        mime_type: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_len: Option<u64>,
    },
    ExternalMediaPlaceholder {
        kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        external_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        byte_len: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        transcription: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetail {
    #[default]
    Auto,
    Low,
    High,
}

pub use openo1_protocol::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepStatus {
    Pending,
    InProgress,
    Completed,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanItemArg {
    pub step: String,
    pub status: StepStatus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePlanArgs {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    pub plan: Vec<PlanItemArg>,
}

// --- 1. Discovery (`daemon.json`) ----------------------------------------------------------

/// Atomic discovery file `<OPENO1_HOME>/daemon.json` written by `openo1d`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonInfo {
    pub pid: u32,
    pub base_url: String,
    pub token: String,
    pub api_version: String,
    pub started_at_ms: u64,
}

// --- 2. Error envelope ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ErrorEnvelope {
    pub error: ApiErrorBody,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApiErrorBody {
    pub code: String,
    pub message: String,
    /// Daemon omits `details` when absent (and never emits `null`); `default` tolerates omission.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub details: Value,
}

// --- 3. Health & capabilities --------------------------------------------------------------

/// Response of `GET /v1/health`.
#[cfg_attr(test, derive(Default))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthResponse {
    pub status: String,
    pub api_version: String,
    pub daemon_version: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub idle_shutdown: bool,
    /// Older v1 servers silently ignore unknown fields when starting a Work.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_model_override: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_command_history: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_history: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_annotation_snapshots: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_boost_route: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_permissions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_intents: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub user_questions: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_interrupt_turn_id: bool,
    /// This daemon limits edit/revert cancellation to the explicit task ids.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_cancel_work_ids: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_typing_lease: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_branch_notifications: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub temporary_chat_in_memory: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub chat_compact: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_dynamic_workflow: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub work_swarm: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub artifact_library: bool,
    #[serde(default)]
    pub library_v2: bool,
    pub pid: u32,
    pub uptime_ms: u64,
    pub latest_event_seq: u64,
    pub active_works: u64,
    pub active_chats: u64,
    pub pending_approvals: u64,
    pub dream_running: bool,
    pub providers_configured: u64,
    pub desktop_lease: DesktopLeaseState,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct UserQuestion {
    pub id: String,
    pub chat_id: Option<String>,
    pub work_id: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    pub created_at_ms: u64,
}

/// One choice, written answer or explicit dismissal per request.
#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionAnswer {
    OptionIndex(usize),
    Text(String),
    Dismiss(bool),
}

/// Mirrors `openo1_tools::CapabilityStatus`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilityView {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<CapabilityKind>,
    pub description: String,
    pub min_tier: ExecutionTier,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    pub tools: Vec<String>,
}

/// Mirrors `openo1_tools::ResourceCoordinatorStats`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceStats {
    pub active_workdir_partitions: u64,
    pub active_network_read_hosts: u64,
    pub active_network_mutating_hosts: u64,
    pub active_browser_tabs: u64,
    pub network_read_global_limit: u64,
    pub network_read_chat_reserved: u64,
    pub network_read_per_host_limit: u64,
    pub browser_max_tabs: u64,
    pub singleflight_cached_entries: u64,
    pub singleflight_in_flight: u64,
}

/// Response of `GET /v1/capabilities` (mirrors `CapabilitiesOverview`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    pub capabilities: Vec<CapabilityView>,
    pub resource_stats: ResourceStats,
    pub desktop_lease: DesktopLeaseState,
}

// --- 4. Settings / model pool --------------------------------------------------------------

/// Response of `GET /v1/settings` and `PUT /v1/settings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsResponse {
    pub settings: std::collections::BTreeMap<String, Value>,
}

/// Canonical wrapped request body for `PUT /v1/settings`
/// (the daemon also accepts a flat `{ "<key>": <value> }` object when this wrapper is omitted).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PutSettingsRequest {
    pub settings: std::collections::BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProviderKind {
    #[default]
    Llm,
    ImageGen,
    Search,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoredProviderDialect {
    OpenAiCompatible,
    DeepSeek,
    OpenAiResponses,
    Tavily,
    Brave,
    Exa,
    Searxng,
    Keenable,
    CustomHttp,
}

pub use openo1_protocol::{
    AuthMode, OutputTokenField, ReasoningReplayMode, TemperaturePolicy,
};

/// Safe public view of per-model overrides stored in `model_profiles`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileView {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_base_url: Option<String>,
    #[serde(default)]
    pub has_override_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_api_key_hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_extra_headers: Option<std::collections::BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect_override: Option<openo1_protocol::ProviderDialect>,
    #[serde(default)]
    pub reasoning_replay_mode: ReasoningReplayMode,
    #[serde(default)]
    pub temperature_policy: TemperaturePolicy,
    #[serde(default)]
    pub output_token_field: OutputTokenField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_documents: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_role_images: Option<bool>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Input payload for `PUT /v1/models/providers/{id}/models/{model_id}`.
/// Outer `Option` encodes omission (`None` = unchanged); inner `Option` encodes explicit clear (`Some(None)`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct UpsertModelProfile {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_base_url: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_api_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub override_extra_headers: Option<Option<std::collections::BTreeMap<String, String>>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<Option<AuthMode>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dialect_override: Option<Option<openo1_protocol::ProviderDialect>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reasoning_replay_mode: Option<ReasoningReplayMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature_policy: Option<TemperaturePolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub output_token_field: Option<OutputTokenField>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_documents: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supports_tool_role_images: Option<Option<bool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileResponse {
    pub profile: ModelProfileView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileDeleteResponse {
    pub deleted: bool,
    pub provider_id: String,
    pub model_id: String,
}

/// Safe public view of a configured model/search provider (never carries plaintext API keys).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderView {
    pub id: String,
    pub name: String,
    pub kind: ModelProviderKind,
    pub dialect: StoredProviderDialect,
    #[serde(default)]
    pub auth_mode: AuthMode,
    pub base_url: String,
    pub default_model: String,
    pub models: Vec<String>,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub supports_tools: bool,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_hint: Option<String>,
    pub extra_headers: std::collections::BTreeMap<String, String>,
    pub search_config: Value,
    #[serde(default)]
    pub model_profiles: Vec<ModelProfileView>,
    pub enabled: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Input payload for `POST /v1/models/providers` (create when `id` is `None`, update otherwise).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertModelProvider {
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub kind: ModelProviderKind,
    pub dialect: StoredProviderDialect,
    #[serde(default)]
    pub auth_mode: AuthMode,
    pub base_url: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default)]
    pub models: Vec<String>,
    #[serde(default)]
    pub supports_vision: bool,
    #[serde(default)]
    pub supports_reasoning: bool,
    #[serde(default = "default_true")]
    pub supports_tools: bool,
    /// `None` preserves existing key on update; `Some("")` clears key; `Some(k)` sets key.
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub extra_headers: std::collections::BTreeMap<String, String>,
    #[serde(default = "default_json_object")]
    pub search_config: Value,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProvidersResponse {
    pub providers: Vec<ModelProviderView>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderResponse {
    pub provider: ModelProviderView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProviderDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

/// Response of `POST /v1/models/providers/{id}/test` (returned unwrapped).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderTestResult {
    pub provider_id: String,
    pub provider_name: String,
    pub kind: ModelProviderKind,
    pub ok: bool,
    pub latency_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_used: Option<String>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBinding {
    pub role: String,
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Fixed-point temperature in basis points (`0..=20000`, e.g. `7000` = `0.70`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature_bps: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u64>,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertModelBinding {
    pub role: String,
    pub provider_id: String,
    pub model_id: String,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub temperature_bps: Option<u16>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BindingSource {
    Explicit,
    FallbackRole,
    AutoProvider,
    Unavailable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedBindingInfo {
    pub role: String,
    pub source: BindingSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_role: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBindingsResponse {
    pub bindings: Vec<ModelBinding>,
    #[serde(default)]
    pub resolved: Vec<ResolvedBindingInfo>,
}

/// Request body for `PUT /v1/models/bindings` (batch form; single-object form is also accepted).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutModelBindingsRequest {
    pub bindings: Vec<UpsertModelBinding>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelBindingDeleteResponse {
    pub deleted: bool,
    pub role: String,
    #[serde(default)]
    pub resolved: Vec<ResolvedBindingInfo>,
}

// --- 5. Artifacts --------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMetadata {
    pub artifact_id: String,
    pub sha256: String,
    pub byte_len: u64,
    pub kind: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vision_caption: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub perceptual_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub archived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_source: Option<String>,
    pub metadata: Value,
    pub created_at_ms: u64,
    pub last_accessed_at_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactCategory {
    #[default]
    All,
    Document,
    Image,
}

impl ArtifactCategory {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Document => "document",
            Self::Image => "image",
        }
    }
}

/// Response of `GET /v1/artifacts`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLibraryPage {
    pub items: Vec<ArtifactMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_ts_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<String>,
}

/// Request body for `PATCH /v1/artifacts/{id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateArtifactRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

/// Option A storage policy (`smart` = <= 1 MiB managed_blob / > 1 MiB external_ref).
pub const SMART_INLINE_THRESHOLD_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoragePolicy {
    #[default]
    Smart,
    AlwaysManaged,
    AlwaysExternal,
}

impl StoragePolicy {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Smart => "智能",
            Self::AlwaysManaged => "始终托管副本",
            Self::AlwaysExternal => "始终仅引用",
        }
    }

    pub const fn choose_external(self, byte_len: u64, dirty_or_scratch: bool, temporary: bool) -> bool {
        if dirty_or_scratch || temporary {
            return false;
        }
        match self {
            Self::Smart => byte_len > SMART_INLINE_THRESHOLD_BYTES,
            Self::AlwaysManaged => false,
            Self::AlwaysExternal => true,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LibraryStorageMode {
    #[default]
    ManagedBlob,
    ExternalRef,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalRefStatus {
    #[default]
    Ok,
    Relocated,
    Modified,
    ModifiedByAgent,
    Missing,
    InRecycleBin,
    OfflineVolume,
    CloudPlaceholder,
}

impl ExternalRefStatus {
    pub const fn badge(self) -> Option<&'static str> {
        match self {
            Self::Ok => None,
            Self::Relocated => Some("已迁移"),
            Self::Modified => Some("已修改"),
            Self::ModifiedByAgent => Some("Agent 已修改"),
            Self::Missing => Some("文件缺失"),
            Self::InRecycleBin => Some("在回收站"),
            Self::OfflineVolume => Some("离线卷"),
            Self::CloudPlaceholder => Some("云端占位符"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFileRef {
    pub id: String,
    pub canonical_path: String,
    pub display_name: String,
    pub mime_type: String,
    #[serde(default)]
    pub volume_guid_path: Option<String>,
    #[serde(default)]
    pub file_id_128: Option<String>,
    pub byte_len: u64,
    #[serde(default)]
    pub mtime_ns: Option<i64>,
    #[serde(default)]
    pub partial_hash: Option<String>,
    #[serde(default)]
    pub content_sha256: Option<String>,
    pub status: ExternalRefStatus,
    #[serde(default)]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: String,
    pub storage_mode: LibraryStorageMode,
    #[serde(default)]
    pub artifact_id: Option<String>,
    #[serde(default)]
    pub external_ref_id: Option<String>,
    #[serde(default)]
    pub fallback_artifact_id: Option<String>,
    pub display_name: String,
    pub mime_type: String,
    pub byte_len: u64,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub metadata: serde_json::Value,
    #[serde(default)]
    pub external_ref: Option<ExternalFileRef>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct LibraryEntryPage {
    pub items: Vec<LibraryEntry>,
    #[serde(default)]
    pub next_before_ts_ms: Option<u64>,
    #[serde(default)]
    pub next_before_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLibraryEntryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RegisterExternalRefRequest {
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_node_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_work_id: Option<String>,
    pub add_to_library: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisterExternalRefResponse {
    pub external_ref: ExternalFileRef,
    #[serde(default)]
    pub entry: Option<LibraryEntry>,
    #[serde(default)]
    pub deduplicated: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LibraryEntryResponse {
    pub entry: LibraryEntry,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExternalRefLocateResponse {
    pub external_ref: ExternalFileRef,
    pub layer: u8,
    #[serde(default)]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ExternalRefResponse {
    pub external_ref: ExternalFileRef,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct LibraryStorageUsage {
    pub managed_blob_count: u64,
    pub managed_blob_bytes: u64,
    pub library_entry_count: u64,
    pub managed_entry_count: u64,
    #[serde(default)]
    pub managed_entry_bytes: u64,
    pub external_ref_count: u64,
    pub external_ref_bytes: u64,
    pub pinned_fallback_count: u64,
    pub pinned_fallback_bytes: u64,
    #[serde(default)]
    pub internal_blob_count: u64,
    #[serde(default)]
    pub internal_blob_bytes: u64,
    pub unreferenced_blob_count: u64,
    pub unreferenced_blob_bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct GcReport {
    pub live_refs_reconciled: u64,
    pub deleted_artifact_rows: u64,
    pub deleted_blob_files: u64,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DeleteLibraryEntryResponse {
    pub deleted: bool,
    pub gc: GcReport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoragePolicyBody {
    pub policy: StoragePolicy,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ComposerDraft {
    pub draft_key: String,
    pub scope_kind: String,
    #[serde(default)]
    pub scope_id: String,
    #[serde(default)]
    pub content_text: String,
    #[serde(default)]
    pub attachments: serde_json::Value,
    #[serde(default)]
    pub annotations: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ComposerDraftsResponse {
    #[serde(default)]
    pub drafts: Vec<ComposerDraft>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatTurnStatus {
    Pending,
    Streaming,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ChatTurnRecord {
    pub turn_id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub user_node_id: String,
    #[serde(default)]
    pub assistant_node_id: Option<String>,
    pub status: ChatTurnStatus,
    #[serde(default)]
    pub partial_text: String,
    #[serde(default)]
    pub error_message: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct InterruptedTurnResponse {
    #[serde(default)]
    pub turn: Option<ChatTurnRecord>,
}

/// JSON base64 upload body for `POST /v1/artifacts` (`Content-Type: application/json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadArtifactJsonRequest {
    pub base64: String,
    #[serde(default)]
    pub kind: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub original_name: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// Response of `POST /v1/artifacts` (`201 Created`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactUploadResponse {
    pub artifact: ArtifactMetadata,
    pub deduplicated: bool,
}

/// Response of `GET /v1/artifacts/{id}/meta`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactMetaResponse {
    pub artifact: ArtifactMetadata,
}

// --- 6. Projects & project memories --------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    BoundLocalDir,
    ManagedSandbox,
    #[default]
    None,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    #[default]
    Chat,
    Work,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    #[serde(default)]
    pub project_kind: ProjectKind,
    #[serde(default)]
    pub instructions: String,
    pub id: String,
    pub name: String,
    pub description: String,
    pub workspace_mode: WorkspaceMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub permission_tier: PermissionTier,
    pub capability_policy: CapabilityPolicy,
    pub pinned: bool,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProject {
    #[serde(default)]
    pub project_kind: Option<ProjectKind>,
    #[serde(default)]
    pub instructions: String,
    #[serde(default)]
    pub id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub workspace_mode: WorkspaceMode,
    #[serde(default)]
    pub workspace_path: Option<String>,
    #[serde(default)]
    pub permission_tier: PermissionTier,
    #[serde(default)]
    pub capability_policy: Option<CapabilityPolicy>,
    #[serde(default)]
    pub pinned: bool,
}

/// PATCH body for `PATCH /v1/projects/{id}`.
///
/// With merge-patch JSON, `Some(Some(path))` sets the path, `Some(None)` clears it,
/// and `None` omits the field. Legacy application/json ignores nulls.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProject {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_mode: Option<WorkspaceMode>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_path: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<PermissionTier>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capability_policy: Option<CapabilityPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectsResponse {
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectResponse {
    pub project: Project,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    #[default]
    Active,
    Superseded,
    Deleted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemory {
    pub id: String,
    pub chain_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version_id: Option<String>,
    pub project_id: String,
    pub category: String,
    pub title: String,
    pub content: String,
    pub status: MemoryStatus,
    pub version: u64,
    pub user_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_work_id: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Request body for `POST /v1/projects/{id}/memories` (the daemon route body; `project_id` is
/// supplied by the URL path and is added server-side to its storage model).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectMemory {
    #[serde(default = "default_project_mem_category")]
    pub category: String,
    #[serde(default)]
    pub title: String,
    pub content: String,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub source_work_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProjectMemory {
    pub expected_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_locked: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoriesResponse {
    pub memories: Vec<ProjectMemory>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryResponse {
    pub memory: ProjectMemory,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectMemoryDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

// --- 7. Chats & session tree ---------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchRole {
    #[default]
    Active,
    Superseded,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeVisibility {
    #[default]
    Visible,
    Reverted,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamState {
    #[default]
    Pending,
    Digested,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    User,
    Assistant,
    System,
    Tool,
}

pub use openo1_protocol::InlineAnnotation;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReaction {
    pub emoji: String,
    pub actor: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Chat {
    #[serde(default)]
    pub temporary: bool,
    #[serde(default = "default_true")]
    pub reference_memory: bool,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub title: String,
    pub title_locked: bool,
    pub pinned: bool,
    pub archived: bool,
    #[serde(default)]
    pub starred: bool,
    #[serde(default)]
    pub do_not_remember: bool,
    pub active_branch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_node_id: Option<String>,
    pub memory_snapshot_version: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_snapshot_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Legacy response field retained for compatibility with historical Chats.
    #[serde(default)]
    pub execution_tier: OrchestrationProfileKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_message_at_ms: u64,
}

/// Request body for `POST /v1/chats`.
///
/// Older daemons required the legacy field on creation. Keep a fixed Standard
/// value for them. Current daemons accept its omission and schedule only Work
/// by execution tier.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateChat {
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub reference_memory: Option<bool>,
    pub id: Option<String>,
    pub project_id: Option<String>,
    pub title: Option<String>,
    pub title_locked: bool,
    pub pinned: bool,
    #[serde(default)]
    pub starred: bool,
    #[serde(default)]
    pub do_not_remember: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub execution_tier: OrchestrationProfileKind,
    #[serde(default)]
    pub external_source: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
}

impl Default for CreateChat {
    fn default() -> Self {
        Self {
            temporary: false,
            reference_memory: None,
            id: None,
            project_id: None,
            title: None,
            title_locked: false,
            pinned: false,
            starred: false,
            do_not_remember: false,
            reasoning_effort: None,
            execution_tier: OrchestrationProfileKind::Standard,
            external_source: None,
            external_id: None,
            metadata: default_json_object(),
        }
    }
}

/// PATCH body for `PATCH /v1/chats/{id}`.
///
/// Merge-patch JSON allows clearing `project_id` and `reasoning_effort` using
/// `Some(None)`. Outer `None` leaves each field unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateChat {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference_memory: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub project_id: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_locked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub starred: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub do_not_remember: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub reasoning_effort: Option<Option<ReasoningEffort>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNode {
    pub id: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub branch_id: String,
    pub branch_role: BranchRole,
    pub visibility: NodeVisibility,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revert_group_id: Option<String>,
    pub dream_state: DreamState,
    pub depth: u32,
    pub seq: u64,
    pub role: ChatRole,
    pub content_text: String,
    pub preview_text: String,
    /// Public display reasoning persisted for non-temporary chats.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_text: Option<String>,
    pub attachments: Vec<ContentItem>,
    pub annotations: Vec<InlineAnnotation>,
    pub reactions: Vec<NodeReaction>,
    pub tool_calls: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<TokenUsage>,
    pub metadata: Value,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOutlineItem {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub branch_id: String,
    pub depth: u32,
    pub seq: u64,
    pub role: ChatRole,
    pub preview_text: String,
    pub has_attachments: bool,
    pub annotation_count: u32,
    pub reaction_count: u32,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNodeWindow {
    pub chat_id: String,
    pub branch_id: String,
    pub nodes: Vec<ChatNode>,
    pub total_in_lineage: u32,
    pub has_more_before: bool,
    pub has_more_after: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTreeNodeSummary {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    pub branch_id: String,
    pub branch_role: BranchRole,
    pub visibility: NodeVisibility,
    pub depth: u32,
    pub seq: u64,
    pub role: ChatRole,
    pub preview_text: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatBranchHead {
    pub branch_id: String,
    pub branch_role: BranchRole,
    pub leaf_node_id: String,
    pub leaf_depth: u32,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatContextStats {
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactChatRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_branch_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactChatResponse {
    pub chat_id: String,
    pub branch_id: String,
    pub compacted: bool,
    pub before: ChatContextStats,
    pub after: ChatContextStats,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTreeView {
    pub chat_id: String,
    #[serde(default)]
    pub streaming_turn_id: Option<String>,
    /// Sequence of this Chat turn's TurnStarted on the current daemon.
    /// Older daemons and turns still publishing their start can omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub streaming_turn_start_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_usage: Option<TokenUsage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_stats: Option<ChatContextStats>,
    pub active_branch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_node_id: Option<String>,
    pub branches: Vec<ChatBranchHead>,
    pub nodes: Vec<ChatTreeNodeSummary>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatMutationSideEffects {
    pub affected_node_ids: Vec<String>,
    pub linked_work_ids: Vec<String>,
    pub linked_active_work_ids: Vec<String>,
    pub linked_la2_memory_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNodeMutationOutcome {
    pub node: ChatNode,
    pub new_branch_id: String,
    pub side_effects: ChatMutationSideEffects,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRevertOutcome {
    pub revert_group_id: String,
    pub reverted_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_active_leaf_node_id: Option<String>,
    pub side_effects: ChatMutationSideEffects,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageRequest {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_branch_id: Option<String>,
    /// Content-addressed artifact IDs (`art_...`).
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<InlineAnnotation>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub refresh_memory_snapshot: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendMessageResponse {
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_title: Option<String>,
    pub turn_id: String,
    pub user_node: ChatNode,
    pub memory_snapshot_version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InterruptChatResponse {
    pub chat_id: String,
    pub interrupted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EditNodeRequest {
    pub content: String,
    #[serde(default)]
    pub attachments: Option<Vec<String>>,
    #[serde(default)]
    pub annotations: Option<Vec<InlineAnnotation>>,
    /// Legacy opt-in to all linked tasks. Desktop always sends false.
    #[serde(default)]
    pub cancel_running_works: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_work_ids: Option<Vec<String>>,
    /// Explicit opt-in: never silently deletes turn-created L-A2 memories unless true.
    #[serde(default)]
    pub revert_turn_l_a2: bool,
    /// When true (default), regenerates an assistant reply on the edited branch.
    #[serde(default = "default_true")]
    pub regenerate: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BranchNodeRequest {
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<String>,
    #[serde(default)]
    pub annotations: Vec<InlineAnnotation>,
    #[serde(default = "default_true")]
    pub regenerate: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RevertNodeRequest {
    #[serde(default)]
    pub cancel_running_works: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel_work_ids: Option<Vec<String>>,
    #[serde(default)]
    pub revert_turn_l_a2: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatNodeMutationResult {
    pub outcome: ChatNodeMutationOutcome,
    pub cancelled_work_ids: Vec<String>,
    pub reverted_memory_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRevertResult {
    pub outcome: ChatRevertOutcome,
    pub cancelled_work_ids: Vec<String>,
    pub reverted_memory_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UndoRevertResult {
    pub chat_id: String,
    pub revert_group_id: String,
    pub restored_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatsResponse {
    /// Legacy v1 omitted the field. Current v1 explicitly sends null on
    /// its final page. Preserve that distinction when decoding the list.
    #[serde(default, deserialize_with = "deserialize_nullable_patch", skip_serializing_if = "Option::is_none")]
    pub next_after_id: Option<Option<String>>,
    pub chats: Vec<Chat>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatResponse {
    pub chat: Chat,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

/// Response of `GET /v1/chats/{id}/outline`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatOutlineResponse {
    pub chat_id: String,
    pub items: Vec<ChatOutlineItem>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionBody {
    pub emoji: String,
    #[serde(default = "default_user_actor")]
    pub actor: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeReactionsResponse {
    pub chat_id: String,
    pub node_id: String,
    pub reactions: Vec<NodeReaction>,
}

/// Mirrors `openo1_runtime::Zone1Snapshot` (returned by memory-snapshot refresh).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Zone1Snapshot {
    pub version: u64,
    pub locked_at_ms: u64,
    pub rendered_text: String,
    pub la1_count: u64,
    pub la2_inline_count: u64,
    pub la2_handle_only_count: u64,
    pub lp_index_count: u64,
    pub thinking_thread_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefreshSnapshotResponse {
    pub chat_id: String,
    pub snapshot: Zone1Snapshot,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypingStateRequest {
    pub typing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypingStateResponse {
    pub chat_id: String,
    pub typing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkNotificationKind {
    Completed,
    Milestone,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkNotificationStatus {
    #[default]
    Unread,
    Delivered,
    Acknowledged,
    Dismissed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkNotification {
    pub id: String,
    pub work_id: String,
    pub chat_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub batch_id: Option<String>,
    pub kind: WorkNotificationKind,
    pub status: WorkNotificationStatus,
    pub summary: String,
    pub payload: Value,
    pub created_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkNotificationsResponse {
    pub chat_id: String,
    #[serde(default)]
    pub branch_id: Option<String>,
    #[serde(default)]
    pub next_before_id: Option<String>,
    pub notifications: Vec<WorkNotification>,
}

// --- 8. Memories / mesh / thinking threads / dream -----------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTrack {
    Active,
    Passive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub enum MemoryLayer {
    #[serde(rename = "L-A1")]
    LA1,
    #[serde(rename = "L-A2")]
    LA2,
    #[serde(rename = "L-P1")]
    LP1,
    #[serde(rename = "L-P2")]
    LP2,
    #[serde(rename = "L-P3")]
    LP3,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub chain_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version_id: Option<String>,
    pub track: MemoryTrack,
    pub layer: MemoryLayer,
    pub status: MemoryStatus,
    pub version: u64,
    pub user_locked: bool,
    pub anchor_handle: String,
    pub title: String,
    pub summary_text: String,
    pub detail_text: String,
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_node_range: Option<String>,
    pub confidence_bps: u16,
    pub salience_bps: u16,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub last_confirmed_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateMemory {
    pub layer: MemoryLayer,
    #[serde(default)]
    pub title: String,
    pub summary_text: String,
    #[serde(default)]
    pub detail_text: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub user_locked: bool,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_range: Option<String>,
    #[serde(default = "default_full_bps")]
    pub confidence_bps: u16,
    #[serde(default = "default_full_bps")]
    pub salience_bps: u16,
}

/// PATCH body for `PATCH /v1/memories/{id}` (append-only CAS; `expected_version` is required).
///
/// Merge-patch JSON allows clearing either source field with `Some(None)`.
/// Outer `None` leaves the stored source intact.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateMemoryPatch {
    pub expected_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail_text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_locked: Option<bool>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_chat_id: Option<Option<String>>,
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub source_node_range: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub confidence_bps: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub salience_bps: Option<u16>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoriesResponse {
    pub memories: Vec<MemoryEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryResponse {
    pub memory: MemoryEntry,
}

/// Response of `GET /v1/memories/{id}` (`version_chain` only present when `include_chain=true`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryGetResponse {
    pub memory: MemoryEntry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_chain: Option<Vec<MemoryEntry>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryDeleteResponse {
    pub deleted: bool,
    pub id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallEntityKind {
    ChatNode,
    Memory,
    ProjectMemory,
    ThinkingEntry,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallRequest {
    /// Direct anchor handles (`mem:a2_...`) or entity IDs.
    #[serde(default)]
    pub refs: Vec<String>,
    #[serde(default)]
    pub query: Option<String>,
    #[serde(default)]
    pub entity_kinds: Vec<RecallEntityKind>,
    #[serde(default)]
    pub scope_id: Option<String>,
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default = "default_recall_limit")]
    pub limit: u64,
    #[serde(default = "default_true")]
    pub fallback_relaxed_or: bool,
}

// Rust's derived Default would serialize an explicit zero limit and disable
// the fallback, bypassing both of the daemon's serde defaults.
impl Default for RecallRequest {
    fn default() -> Self {
        Self {
            refs: vec![], query: None, entity_kinds: vec![], scope_id: None, layers: vec![],
            limit: default_recall_limit(), fallback_relaxed_or: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallHit {
    pub entity_kind: RecallEntityKind,
    pub entity_id: String,
    pub scope_id: String,
    pub layer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_handle: Option<String>,
    pub title: String,
    pub content: String,
    /// Deterministic relevance in basis points (`0..=10000`).
    pub relevance_bps: u16,
    pub matched_by_ref: bool,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallResponse {
    pub hits: Vec<RecallHit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryMeshEdge {
    pub id: String,
    pub from_kind: String,
    pub from_id: String,
    pub to_kind: String,
    pub to_id: String,
    pub relation_type: String,
    pub rationale: String,
    pub weight_bps: u16,
    pub created_by: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryMeshResponse {
    pub edges: Vec<MemoryMeshEdge>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingThreadStatus {
    #[default]
    Active,
    Merged,
    Archived,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThread {
    pub id: String,
    pub topic: String,
    pub slug: String,
    pub summary_line: String,
    pub status: ThinkingThreadStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_into_thread_id: Option<String>,
    pub version: u64,
    pub user_locked: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThreadEntry {
    pub id: String,
    pub thread_id: String,
    pub seq: u64,
    pub occurred_at_ms: u64,
    pub viewpoint_delta: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor_ref: Option<String>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateThinkingThread {
    pub topic: String,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub summary_line: String,
    #[serde(default)]
    pub user_locked: bool,
}

/// Storage-level update shape (`crates/storage`); `expected_version` is required.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateThinkingThread {
    pub expected_version: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ThinkingThreadStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_locked: Option<bool>,
}

/// Actual route PATCH body (`PatchThinkingThreadBody`): `expected_version` is optional because
/// providing `merge_into_thread_id` selects the merge path instead.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchThinkingThreadRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_version: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_line: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<ThinkingThreadStatus>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_locked: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub merge_into_thread_id: Option<String>,
}

/// Collection-form PATCH body (`PATCH /v1/thinking-threads`) carrying `id` inline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatchThinkingThreadCollectionRequest {
    pub id: String,
    #[serde(flatten)]
    pub patch: PatchThinkingThreadRequest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThreadsResponse {
    pub threads: Vec<ThinkingThread>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThreadResponse {
    pub thread: ThinkingThread,
}

/// Returned instead of `{ "thread": ... }` when PATCH requested a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThreadMergeResponse {
    pub merged: bool,
    pub source_thread_id: String,
    pub target_thread_id: String,
    pub moved_entries: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThinkingThreadEntriesResponse {
    pub thread_id: String,
    pub entries: Vec<ThinkingThreadEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamConfig {
    pub enabled: bool,
    pub idle_auto_enabled: bool,
    pub idle_minutes: u32,
    pub min_pending_turns: u32,
    pub nightly_window_enabled: bool,
    pub nightly_start_hour: u8,
    pub nightly_end_hour: u8,
    pub daily_token_budget: u64,
    pub image_captioning_enabled: bool,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamTriggerKind {
    Idle,
    Nightly,
    Manual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamRunStatus {
    Running,
    Completed,
    Cancelled,
    Failed,
    BudgetCapped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamRun {
    pub id: String,
    pub trigger_kind: DreamTriggerKind,
    pub status: DreamRunStatus,
    pub started_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    pub nodes_digested: u64,
    pub memories_created: u64,
    pub memories_updated: u64,
    pub edges_created: u64,
    pub threads_updated: u64,
    pub titles_updated: u64,
    pub images_captioned: u64,
    pub tokens_used: u64,
    pub changes: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamConfigResponse {
    pub config: DreamConfig,
    pub pending_turns: u64,
    pub tokens_used_24h: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamConfigEnvelope {
    pub config: DreamConfig,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamTriggerRequest {
    #[serde(default)]
    pub trigger_kind: Option<DreamTriggerKind>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamTriggerResponse {
    pub run: DreamRun,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamCancelResponse {
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DreamRunsResponse {
    pub runs: Vec<DreamRun>,
}

// --- 9. Works / diff / rollback ------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkStatus {
    #[default]
    Queued,
    Running,
    Paused,
    WaitingApproval,
    Completed,
    Failed,
    Cancelled,
    InterruptedResumable,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkCallbackPolicy {
    #[default]
    ReportOnComplete,
    ReportOnMilestone,
    SilentInbox,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRecord {
    /// Local provenance only. A compact tree row cannot authorize operations.
    #[serde(skip)]
    pub compact: bool,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_node_id: Option<String>,
    pub title: String,
    pub prompt: String,
    pub execution_tier: OrchestrationProfileKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_permission_tier: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_revision: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WorkModelSelection>,
    pub budget_mode: BudgetMode,
    pub status: WorkStatus,
    pub phase: String,
    pub callback_policy: WorkCallbackPolicy,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_fingerprint: Option<String>,
    pub checkpoint_seq: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    pub usage: TokenUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub pinned: bool,
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
}

/// Only changes requested from a Chat carry its branch and parent identity.
#[derive(Debug, Clone, Serialize)]
pub struct SetWorkPermission {
    pub permission_tier: PermissionTier,
    pub expected_permission_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_chat_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDispatchSpec {
    #[serde(default)]
    pub objective: String,
    #[serde(default)]
    pub context_brief: String,
    #[serde(default)]
    pub constraints: Vec<String>,
    #[serde(default)]
    pub acceptance_criteria: Vec<String>,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
}

/// Request body for `POST /v1/works` (`StartWorkRequest`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartWorkRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub parent_chat_id: Option<String>,
    #[serde(default)]
    pub parent_node_id: Option<String>,
    #[serde(default)]
    pub batch_id: Option<String>,
    #[serde(default)]
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub dispatch_spec: Option<WorkDispatchSpec>,
    /// A Work owns its tier. Explicit Standard also avoids legacy server inheritance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution_tier: Option<OrchestrationProfileKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_route: Option<BoostRoute>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WorkModelSelection>,
    #[serde(default)]
    pub budget_mode: BudgetMode,
    #[serde(default)]
    pub callback_policy: WorkCallbackPolicy,
    #[serde(default)]
    pub capability_policy_override: Option<CapabilityPolicy>,
    #[serde(default)]
    pub allow_computer_use: Option<bool>,
    #[serde(default)]
    pub workflow_json: Option<Value>,
    #[serde(default)]
    pub workdir_override: Option<String>,
    #[serde(default)]
    pub max_turns_override: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewedCheckpoint {
    pub work_id: String,
    pub seq: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeWorkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_checkpoint: Option<ReviewedCheckpoint>,
    #[serde(default)]
    pub allow_workspace_drift: bool,
    #[serde(default)]
    pub inject_guidance: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackWorkRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewed_checkpoint: Option<ReviewedCheckpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_checkpoint_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_conflicts: Option<Vec<RollbackConflict>>,
    #[serde(default)]
    pub paths: Option<Vec<String>>,
    #[serde(default)]
    pub force: bool,
}

/// Request body for `POST /v1/works/{id}/inject` (`openo1_heraclitus::WorkInjection`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInjection {
    pub message: String,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    #[serde(default)]
    pub target_worker_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorksResponse {
    pub works: Vec<WorkRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkResponse {
    pub work: WorkRecord,
}

/// Response of `GET /v1/works/{id}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDetailResponse {
    pub work: WorkRecord,
    pub pending_approvals: Vec<PendingApprovalView>,
    /// Only the daemon can identify verified workflows stored under the legacy tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub independent_workflow: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_stats: Option<WorkContextStats>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInjectResponse {
    pub work_id: String,
    pub accepted: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkInjectionState {
    #[default]
    Queued,
    InContext,
    Delivered,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInjectionRecord {
    pub id: String,
    pub work_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_worker_id: Option<String>,
    pub message: String,
    #[serde(default)]
    pub artifact_ids: Vec<String>,
    #[serde(default)]
    pub external_ref_ids: Vec<String>,
    pub state: WorkInjectionState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_seq: Option<u64>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkInjectionsResponse {
    #[serde(default)]
    pub injections: Vec<WorkInjectionRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerControlResponse {
    pub work_id: String,
    pub worker_id: String,
    pub applied: bool,
}

/// File change kind used by work diff (`openo1_heraclitus::FileChangeKind`):
/// only `created`/`modified`/`deleted` (no `renamed`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkDiffFileKind {
    Created,
    Modified,
    Deleted,
}

/// Mirrors `openo1_heraclitus::FileDiffEntry` (daemon names it `FileDiffEntry`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDiffFile {
    pub rel_path: String,
    pub kind: WorkDiffFileKind,
    /// An old daemon or a scan-only observation cannot authorize a write.
    #[serde(default)]
    pub rollback_eligible: bool,
    pub before_artifact_id: Option<String>,
    pub after_artifact_id: Option<String>,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub additions: u64,
    pub deletions: u64,
    pub is_binary: bool,
    pub unified_diff: String,
}

/// Response of `GET /v1/works/{id}/diff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkDiffSummary {
    pub work_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_sha256: Option<String>,
    #[serde(default)]
    pub workspace_review_required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_seq: Option<u64>,
    pub files: Vec<WorkDiffFile>,
    pub total_additions: u64,
    pub total_deletions: u64,
}

/// Mirrors `openo1_heraclitus::RollbackConflict` (element of rollback conflict `details`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackConflict {
    pub rel_path: String,
    pub expected_after_sha256: Option<String>,
    pub actual_current_sha256: Option<String>,
    pub before_sha256: Option<String>,
}

/// Response of `POST /v1/works/{id}/rollback`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackOutcome {
    pub work_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub skipped_already_clean: Vec<String>,
    pub forced_conflicts: Vec<RollbackConflict>,
    pub new_workspace_fingerprint: String,
}

/// A stop after at least one filesystem change. The final check can fail
/// even on a path which was already restored or deleted in this request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackStopReason {
    Conflict,
    Io,
    Fingerprint,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackPartial {
    pub work_id: String,
    pub restored_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub forced_conflicts: Vec<RollbackConflict>,
    pub failed_path: Option<String>,
    pub reason: RollbackStopReason,
}

/// `details` payload of a `500 work_rollback_partial` error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackPartialDetails {
    pub work_id: String,
    pub partial: WorkRollbackPartial,
    pub bookkeeping_saved: bool,
}

/// `details` payload of a `409 work_rollback_conflict` error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRollbackConflictDetails {
    pub work_id: String,
    pub conflicts: Vec<RollbackConflict>,
}

/// `details` payload of a `409 workspace_fingerprint_drift` error response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResumeDriftDetails {
    pub work_id: String,
    pub checkpoint_fingerprint: String,
    pub current_fingerprint: String,
}

// --- 10. Approvals & desktop control -------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalsListResponse {
    pub approvals: Vec<PendingApprovalView>,
}

/// Request body for `POST /v1/approvals/{approval_id}/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolveApprovalRequest {
    pub decision: ReviewDecision,
    #[serde(default)]
    pub resolved_by: Option<String>,
}

/// Returned unwrapped by `POST /v1/approvals/{approval_id}/resolve`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolution {
    pub approval_id: String,
    pub decision: ReviewDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
}

/// Machine-wide desktop Computer-Use input lease state (mirrors `openo1_protocol::DesktopLeaseState`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DesktopLeaseState {
    #[default]
    Free,
    Held {
        lease_id: String,
        holder_work_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        holder_worker_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval_id: Option<String>,
        acquired_at_ms: u64,
        expires_at_ms: u64,
    },
    EmergencyStopped {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        stop_id: String,
        stopped_at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        previous_holder_work_id: Option<String>,
        reason: String,
    },
}

/// Response envelope for `GET /v1/desktop/lease`, emergency-stop, and reset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesktopLeaseResponse {
    pub lease: DesktopLeaseState,
}

#[derive(Debug, Serialize)]
pub struct ResetEmergencyStopRequest<'a> {
    pub expected_stop_id: &'a str,
}

// --- 11. Events (SSE) ----------------------------------------------------------------------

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

/// Ordered SSE / EventBus envelope delivered over `GET /v1/events`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonEventEnvelope {
    pub seq: u64,
    pub ts_ms: u64,
    pub scope: EventScope,
    pub event: EventMsg,
}

/// Rehydratable pending approval descriptor exposed to all clients.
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

/// Mirrors `openo1_protocol::EventMsg` variant-for-variant, internally tagged by `type`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventMsg {
    SwarmUpdated {
        work_id: String,
        revision: u64,
        head_seq: u64,
    },
    QuestionsChanged {
        pending: usize,
    },
    PanelRequested {
        title: String,
        content: openo1_protocol::PanelContent,
    },
    OpenUiUpdated {
        doc_id: String,
        owner_kind: String,
        #[serde(default)]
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
        cwd: String,
    },
    TurnStarted {
        turn_id: String,
    },
    AgentReasoningDelta {
        delta: String,
    },
    AgentReasoning {
        text: String,
    },
    AgentMessageDelta {
        delta: String,
    },
    AgentMessage {
        message: String,
        #[serde(alias = "r", default, skip_serializing_if = "Option::is_none")]
        role: Option<openo1_protocol::TimelineTextRole>,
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
        display_meta: Option<Value>,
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
    WorkStateChanged {
        work_id: String,
        status: String,
    },
    WorkNotification {
        work_id: String,
        chat_id: String,
        status: String,
        summary: String,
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
    BoostProgress {
        run_id: String,
        route: String,
        reason: String,
        round: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sampling: Option<openo1_protocol::reasoning::SamplingSnapshot>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repair_reason: Option<String>,
        #[serde(default)]
        gaps: Vec<String>,
        stagnant_rounds: u64,
    },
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
        tool_calls_count: u64,
    },
    ShutdownComplete,
}

impl EventMsg {
    /// Canonical SSE `event:` value paired with this internally tagged DTO.
    /// Keep this exhaustive so adding an event forces the wire mapping to be reviewed.
    pub fn type_tag(&self) -> &'static str {
        match self {
            Self::PanelRequested { .. } => "panel_requested",
            Self::OpenUiUpdated { .. } => "open_ui_updated",
            Self::OpenUiStateChanged { .. } => "open_ui_state_changed",
            Self::QuestionsChanged { .. } => "questions_changed",
            Self::SessionConfigured { .. } => "session_configured",
            Self::TurnStarted { .. } => "turn_started",
            Self::AgentReasoningDelta { .. } => "agent_reasoning_delta",
            Self::AgentReasoning { .. } => "agent_reasoning",
            Self::AgentMessageDelta { .. } => "agent_message_delta",
            Self::AgentMessage { .. } => "agent_message",
            Self::ToolCallBegin { .. } => "tool_call_begin",
            Self::ToolCallEnd { .. } => "tool_call_end",
            Self::ApprovalRequested { .. } => "approval_requested",
            Self::ApprovalResolved { .. } => "approval_resolved",
            Self::DesktopLeaseChanged { .. } => "desktop_lease_changed",
            Self::ResyncRequired { .. } => "resync_required",
            Self::MemoryConflictDetected { .. } => "memory_conflict_detected",
            Self::DreamLifecycle { .. } => "dream_lifecycle",
            Self::WorkNotification { .. } => "work_notification",
            Self::WorkStateChanged { .. } => "work_state_changed",
            Self::SwarmUpdated { .. } => "swarm_updated",
            Self::ChatNodeUpdated { .. } => "chat_node_updated",
            Self::OrchestrationPhaseChanged { .. } => "orchestration_phase_changed",
            Self::BoostProgress { .. } => "boost_progress",
            Self::WorkSteering { .. } => "work_steering",
            Self::WorkerLifecycle { .. } => "worker_lifecycle",
            Self::GateEvaluated { .. } => "gate_evaluated",
            Self::VerificationRecorded { .. } => "verification_recorded",
            Self::PlanUpdate(_) => "plan_update",
            Self::TokenCount(_) => "token_count",
            Self::WorkContextStats(_) => "work_context_stats",
            Self::Warning { .. } => "warning",
            Self::Error { .. } => "error",
            Self::TurnAborted { .. } => "turn_aborted",
            Self::TurnComplete { .. } => "turn_complete",
            Self::ShutdownComplete => "shutdown_complete",
        }
    }
}

// --- Helpers -------------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

fn default_json_object() -> Value {
    Value::Object(serde_json::Map::new())
}

fn default_project_mem_category() -> String {
    "architecture".to_string()
}

fn default_full_bps() -> u16 {
    10_000
}

fn default_recall_limit() -> u64 {
    12
}

fn default_user_actor() -> String {
    "user".to_string()
}

#[cfg(test)]
mod request_tests {
    use super::*;
    use serde_json::{json, to_value};

    #[test]
    fn patch_dtos_omit_untouched_fields_and_preserve_explicit_values() {
        let rename = UpdateChat {
            title: Some("New".into()),
            ..Default::default()
        };
        assert_eq!(to_value(rename).unwrap(), json!({"title": "New"}));
        let unlock = UpdateMemoryPatch {
            expected_version: 4,
            user_locked: Some(false),
            ..Default::default()
        };
        assert_eq!(
            to_value(unlock).unwrap(),
            json!({"expected_version": 4, "user_locked": false})
        );
        let thread = PatchThinkingThreadRequest {
            expected_version: Some(2),
            summary_line: Some(String::new()),
            ..Default::default()
        };
        assert_eq!(
            to_value(thread).unwrap(),
            json!({"expected_version": 2, "summary_line": ""})
        );
        let project_memory = UpdateProjectMemory {
            expected_version: 5,
            content: Some("Edited".into()),
            ..Default::default()
        };
        assert_eq!(
            to_value(project_memory).unwrap(),
            json!({"expected_version": 5, "content": "Edited"})
        );

        fn round_trip<T: serde::de::DeserializeOwned + Serialize>(body: Value) {
            let patch: T = serde_json::from_value(body.clone()).unwrap();
            assert_eq!(to_value(patch).unwrap(), body);
        }
        round_trip::<UpdateProject>(json!({"workspace_path": null}));
        round_trip::<UpdateChat>(json!({"project_id": null, "reasoning_effort": "low"}));
        round_trip::<UpdateChat>(json!({"reasoning_effort": null}));
        round_trip::<UpdateMemoryPatch>(json!({
            "expected_version": 1, "source_chat_id": null, "source_node_range": null, "salience_bps": 0
        }));
    }

    #[test]
    fn start_work_omits_implicit_tier_and_keeps_explicit_standard_override() {
        let mut work = StartWorkRequest {
            prompt: "Test".into(),
            ..Default::default()
        };
        assert!(to_value(&work).unwrap().get("execution_tier").is_none());
        work.parent_chat_id = Some("chat_01".into());
        assert!(to_value(&work).unwrap().get("execution_tier").is_none());
        work.execution_tier = Some(OrchestrationProfileKind::Standard);
        assert_eq!(to_value(&work).unwrap()["execution_tier"], "standard");
        work.execution_tier = Some(OrchestrationProfileKind::Pro);
        assert_eq!(to_value(&work).unwrap()["execution_tier"], "pro");
    }
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct ChatProjectMemory {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub content: String,
}

#[derive(serde::Deserialize)]
pub struct ChatProjectMemoriesResponse {
    pub memories: Vec<ChatProjectMemory>,
}

// ---------------------------------------------------------------------------
// OpenUI Lang DTOs (`/v1/openui/*`)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpenUiDocument {
    pub doc_id: String,
    pub owner_kind: String,
    #[serde(default)]
    pub chat_id: Option<String>,
    #[serde(default)]
    pub branch_id: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub work_id: Option<String>,
    pub title: String,
    pub surface: String,
    pub library_id: String,
    pub library_version: String,
    pub source_text: String,
    pub state_json: String,
    pub saved_queries_json: String,
    pub revision: u64,
    #[serde(default)]
    pub source_revision: u64,
    #[serde(default)]
    pub state_revision: u64,
    #[serde(default)]
    pub archived: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl OpenUiDocument {
    pub const fn effective_source_revision(&self) -> u64 {
        if self.source_revision > 0 {
            self.source_revision
        } else {
            self.revision
        }
    }

    pub const fn effective_state_revision(&self) -> u64 {
        if self.state_revision > 0 {
            self.state_revision
        } else {
            self.revision
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenUiDocumentResponse {
    pub document: OpenUiDocument,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenUiDocumentsResponse {
    pub documents: Vec<OpenUiDocument>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenUiPatchStateRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    pub expected_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_state_revision: Option<u64>,
    pub state_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OpenUiPatchSourceRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    pub expected_revision: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_source_revision: Option<u64>,
    pub patch_source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expected_slice_hash: Option<String>,
    pub root_id: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct OpenUiSubmitEventRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<serde_json::Value>,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
pub struct OpenUiSubmitEventResponse {
    pub doc_id: String,
    pub chat_id: String,
    pub turn_id: String,
    pub user_node_id: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct OpenUiQueryRequest {
    pub doc_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub chat_id: Option<String>,
    pub tool_name: String,
    pub args: serde_json::Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OpenUiQueryResponse {
    #[allow(dead_code)]
    pub doc_id: String,
    #[allow(dead_code)]
    pub tool_name: String,
    pub data: serde_json::Value,
}
