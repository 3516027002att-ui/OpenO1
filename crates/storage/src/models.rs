use std::collections::BTreeMap;

use openo1_protocol::AuthMode;
use openo1_protocol::BudgetMode;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::ContentItem;
use openo1_protocol::DaemonEventEnvelope;
use openo1_protocol::OrchestrationProfileKind;
use openo1_protocol::OutputTokenField;
use openo1_protocol::PermissionTier;
use openo1_protocol::ProviderDialect;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ReasoningReplayMode;
use openo1_protocol::TemperaturePolicy;
use openo1_protocol::TokenUsage;
use openo1_protocol::WorkModelSelection;
use serde::Deserialize;
use serde::Serialize;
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

// ---------------------------------------------------------------------------
// Settings, Model Providers & Bindings
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingEntry {
    pub key: String,
    pub value: Value,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelProviderKind {
    #[default]
    Llm,
    ImageGen,
    Search,
}

impl ModelProviderKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Llm => "llm",
            Self::ImageGen => "image_gen",
            Self::Search => "search",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "llm" => Some(Self::Llm),
            "image_gen" => Some(Self::ImageGen),
            "search" => Some(Self::Search),
            _ => None,
        }
    }
}

/// Wire / search provider dialect stored in `model_providers`.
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

impl StoredProviderDialect {
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "open_ai_compatible",
            Self::DeepSeek => "deep_seek",
            Self::OpenAiResponses => "open_ai_responses",
            Self::Tavily => "tavily",
            Self::Brave => "brave",
            Self::Exa => "exa",
            Self::Searxng => "searxng",
            Self::Keenable => "keenable",
            Self::CustomHttp => "custom_http",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "deep_seek" | "deepseek" => Self::DeepSeek,
            "open_ai_responses" | "openai_responses" => Self::OpenAiResponses,
            "tavily" => Self::Tavily,
            "brave" => Self::Brave,
            "exa" => Self::Exa,
            "searxng" => Self::Searxng,
            "keenable" => Self::Keenable,
            "custom_http" => Self::CustomHttp,
            _ => Self::OpenAiCompatible,
        }
    }

    pub fn to_llm_dialect(&self) -> Option<ProviderDialect> {
        match self {
            Self::OpenAiCompatible => Some(ProviderDialect::OpenAiCompatible),
            Self::DeepSeek => Some(ProviderDialect::DeepSeek),
            Self::OpenAiResponses => Some(ProviderDialect::OpenAiResponses),
            _ => None,
        }
    }
}

impl From<ProviderDialect> for StoredProviderDialect {
    fn from(d: ProviderDialect) -> Self {
        match d {
            ProviderDialect::OpenAiCompatible => Self::OpenAiCompatible,
            ProviderDialect::DeepSeek => Self::DeepSeek,
            ProviderDialect::OpenAiResponses => Self::OpenAiResponses,
        }
    }
}

/// Safe public view of per-model overrides stored in `model_profiles`.
/// NEVER carries plaintext API keys — only `has_override_api_key` and `override_api_key_hint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelProfileView {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_base_url: Option<String>,
    pub has_override_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_api_key_hint: Option<String>,
    /// `None` inherits provider `extra_headers`; `Some(map)` replaces them (empty map clears).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub override_extra_headers: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dialect_override: Option<ProviderDialect>,
    #[serde(default)]
    pub reasoning_replay_mode: ReasoningReplayMode,
    #[serde(default)]
    pub temperature_policy: TemperaturePolicy,
    #[serde(default)]
    pub output_token_field: OutputTokenField,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_vision: Option<bool>,
    /// Reserved placeholder field only; native PDF/binary document passthrough is not implemented.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_documents: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supports_tool_role_images: Option<bool>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub updated_at_ms: u64,
}

/// Input payload for `PUT /v1/models/providers/{id}/models/{model_id}`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertModelProfile {
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub display_name: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub override_base_url: Option<Option<String>>,
    /// `None` preserves existing key; `Some("")` clears key; `Some(k)` encrypts via DPAPI.
    /// Changing `override_base_url` requires explicitly re-entering or clearing `override_api_key`.
    #[serde(default)]
    pub override_api_key: Option<String>,
    /// `None` preserves existing override; `Some(None)` inherits provider headers; `Some(Some(map))` sets override.
    /// Changing `override_base_url` requires explicitly re-entering or clearing non-empty headers.
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub override_extra_headers: Option<Option<BTreeMap<String, String>>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub auth_mode: Option<Option<AuthMode>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub dialect_override: Option<Option<ProviderDialect>>,
    #[serde(default)]
    pub reasoning_replay_mode: Option<ReasoningReplayMode>,
    #[serde(default)]
    pub temperature_policy: Option<TemperaturePolicy>,
    #[serde(default)]
    pub output_token_field: Option<OutputTokenField>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub supports_vision: Option<Option<bool>>,
    /// Reserved placeholder field only; native PDF/binary document passthrough is not implemented.
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub supports_documents: Option<Option<bool>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub supports_reasoning: Option<Option<bool>>,
    #[serde(default, deserialize_with = "deserialize_nullable_patch")]
    pub supports_tool_role_images: Option<Option<bool>>,
    #[serde(default)]
    pub enabled: Option<bool>,
}

/// Safe public view of a configured model/search provider.
///
/// By construction, this struct NEVER carries plaintext API keys — only `has_api_key` and
/// a masked `api_key_hint` (e.g. `sk-***abcd`).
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
    /// Compatibility field. LLMs always expose the authorized tool catalogue.
    pub supports_tools: bool,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_hint: Option<String>,
    pub extra_headers: BTreeMap<String, String>,
    pub search_config: Value,
    #[serde(default)]
    pub model_profiles: Vec<ModelProfileView>,
    pub enabled: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Input payload for creating or updating a model/search provider.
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
    /// Ignored for LLMs. Older clients can still send this field.
    #[serde(default = "default_true")]
    pub supports_tools: bool,
    /// `None` preserves existing key on update; `Some("")` clears key; `Some(k)` encrypts via DPAPI.
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub extra_headers: BTreeMap<String, String>,
    #[serde(default = "default_json_object")]
    pub search_config: Value,
    #[serde(default = "default_true")]
    pub enabled: bool,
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

// ---------------------------------------------------------------------------
// Artifacts Metadata
// ---------------------------------------------------------------------------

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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PutArtifactMeta {
    pub kind: String,
    pub mime_type: String,
    #[serde(default)]
    pub original_name: Option<String>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub vision_caption: Option<String>,
    #[serde(default)]
    pub perceptual_hash: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
    #[serde(default)]
    pub add_to_library: bool,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub source_work_id: Option<String>,
    #[serde(default)]
    pub source_volume_guid: Option<String>,
    #[serde(default)]
    pub source_file_id_128: Option<String>,
    #[serde(default)]
    pub source_path_norm: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactCategory {
    #[default]
    All,
    Document,
    Image,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLibraryQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub category: Option<ArtifactCategory>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub only_archived: bool,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub before_ts_ms: Option<u64>,
    #[serde(default)]
    pub before_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactLibraryPage {
    pub items: Vec<ArtifactMetadata>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_ts_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateArtifactRequest {
    #[serde(default)]
    pub original_name: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

// ---------------------------------------------------------------------------
// L1 Projects & Project Memories
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkspaceMode {
    BoundLocalDir,
    ManagedSandbox,
    #[default]
    None,
}

impl WorkspaceMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BoundLocalDir => "bound_local_dir",
            Self::ManagedSandbox => "managed_sandbox",
            Self::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "bound_local_dir" => Some(Self::BoundLocalDir),
            "managed_sandbox" => Some(Self::ManagedSandbox),
            "none" => Some(Self::None),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    #[default]
    Chat,
    Work,
}

impl ProjectKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chat => "chat",
            Self::Work => "work",
        }
    }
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
    // Infer a default only after resolving the project kind. Null, unlike
    // omission, is still an invalid tier and must not grant full access.
    #[serde(
        default,
        deserialize_with = "deserialize_project_tier",
        skip_serializing_if = "Option::is_none"
    )]
    pub permission_tier: Option<PermissionTier>,
    #[serde(default, deserialize_with = "deserialize_project_policy")]
    pub capability_policy: Option<CapabilityPolicy>,
    #[serde(default)]
    pub pinned: bool,
}

fn deserialize_project_tier<'de, D>(d: D) -> Result<Option<PermissionTier>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    PermissionTier::deserialize(d).map(Some)
}

/// A project policy may further limit the selected tier. An omitted nested
/// tier adds no limit. Preserve the protocol defaults for all other fields.
fn deserialize_project_policy<'de, D>(d: D) -> Result<Option<CapabilityPolicy>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    struct ProjectPolicy {
        #[serde(default, deserialize_with = "deserialize_project_tier")]
        permission_tier: Option<PermissionTier>,
        #[serde(flatten)]
        policy: CapabilityPolicy,
    }
    Ok(
        Option::<ProjectPolicy>::deserialize(d)?.map(|p| CapabilityPolicy {
            permission_tier: p.permission_tier.unwrap_or(PermissionTier::FullAccess),
            ..p.policy
        }),
    )
}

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
    /// `Some(Some(path))` sets path; `Some(None)` clears path; `None` leaves unchanged.
    #[serde(
        default,
        deserialize_with = "deserialize_nullable_patch",
        skip_serializing_if = "Option::is_none"
    )]
    pub workspace_path: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<PermissionTier>,
    #[serde(
        default,
        deserialize_with = "deserialize_project_policy",
        skip_serializing_if = "Option::is_none"
    )]
    pub capability_policy: Option<CapabilityPolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pinned: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectMemory {
    pub project_id: String,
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

// ---------------------------------------------------------------------------
// L2 Chats & Tree-Structured Chat Nodes
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchRole {
    #[default]
    Active,
    Superseded,
}

impl BranchRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "superseded" => Self::Superseded,
            _ => Self::Active,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeVisibility {
    #[default]
    Visible,
    Reverted,
}

impl NodeVisibility {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Reverted => "reverted",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "reverted" => Self::Reverted,
            _ => Self::Visible,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DreamState {
    #[default]
    Pending,
    Digested,
    Skipped,
}

impl DreamState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Digested => "digested",
            Self::Skipped => "skipped",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "digested" => Self::Digested,
            "skipped" => Self::Skipped,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    User,
    Assistant,
    System,
    Tool,
}

impl ChatRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::System => "system",
            Self::Tool => "tool",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "system" => Some(Self::System),
            "tool" => Some(Self::Tool),
            _ => None,
        }
    }
}

pub use openo1_protocol::InlineAnnotation;

/// Emoji reaction attached to a chat node (PRD §3.3).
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Compatibility with legacy records and clients. Never used to dispatch Work.
    #[serde(default)]
    pub execution_tier: OrchestrationProfileKind,
    #[serde(default)]
    pub external_source: Option<String>,
    #[serde(default)]
    pub external_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
}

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
    /// Bounded public display reasoning text (persisted for non-temporary chats only).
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
pub struct AppendChatNode {
    #[serde(default)]
    pub id: Option<String>,
    pub chat_id: String,
    /// If `None`, appends to the chat's current `active_leaf_node_id`.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// If `None`, uses the chat's current `active_branch_id`.
    #[serde(default)]
    pub branch_id: Option<String>,
    pub role: ChatRole,
    pub content_text: String,
    /// Ignored even for direct Rust callers. The column is reserved for legacy databases.
    #[serde(skip)]
    pub reasoning_text: Option<String>,
    #[serde(default)]
    pub attachments: Vec<ContentItem>,
    #[serde(default)]
    pub annotations: Vec<InlineAnnotation>,
    #[serde(default)]
    pub tool_calls: Vec<Value>,
    #[serde(default)]
    pub usage: Option<TokenUsage>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
    #[serde(default)]
    pub dream_state: DreamState,
}

/// Lightweight outline row for the frosted-glass dynamic compression bar (PRD §3.3).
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTreeView {
    pub chat_id: String,
    pub active_branch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_leaf_node_id: Option<String>,
    pub branches: Vec<ChatBranchHead>,
    pub nodes: Vec<ChatTreeNodeSummary>,
}

/// Explicit non-destructive side effects reported by `edit` / `branch` / `revert` (PRD §4.1).
/// Storage NEVER silently cancels running works or deletes L-A2 memories.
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
    pub reverted_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new_active_leaf_node_id: Option<String>,
    pub side_effects: ChatMutationSideEffects,
}

// ---------------------------------------------------------------------------
// Dual-Track 5-Layer Personal Memories, Mesh, Thinking Threads & Dream
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryTrack {
    Active,
    Passive,
}

impl MemoryTrack {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Passive => "passive",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "passive" => Some(Self::Passive),
            _ => None,
        }
    }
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

impl MemoryLayer {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LA1 => "L-A1",
            Self::LA2 => "L-A2",
            Self::LP1 => "L-P1",
            Self::LP2 => "L-P2",
            Self::LP3 => "L-P3",
        }
    }

    pub const fn track(self) -> MemoryTrack {
        match self {
            Self::LA1 | Self::LA2 => MemoryTrack::Active,
            Self::LP1 | Self::LP2 | Self::LP3 => MemoryTrack::Passive,
        }
    }

    pub const fn anchor_prefix(self) -> &'static str {
        match self {
            Self::LA1 => "mem:a1_",
            Self::LA2 => "mem:a2_",
            Self::LP1 => "mem:p1_",
            Self::LP2 => "mem:p2_",
            Self::LP3 => "mem:p3_",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "L-A1" => Some(Self::LA1),
            "L-A2" => Some(Self::LA2),
            "L-P1" => Some(Self::LP1),
            "L-P2" => Some(Self::LP2),
            "L-P3" => Some(Self::LP3),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStatus {
    #[default]
    Active,
    Superseded,
    Deleted,
}

impl MemoryStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Superseded => "superseded",
            Self::Deleted => "deleted",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "superseded" => Some(Self::Superseded),
            "deleted" => Some(Self::Deleted),
            _ => None,
        }
    }
}

/// Who is attempting a memory write (enforces user sovereignty & L-A1 / user_locked protection).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteActor {
    /// Explicit user action via Memory Center or `/v1/memories`.
    User,
    /// Runtime Chat agent (e.g. live L-A2 capture on user request).
    ChatRuntime,
    /// Background Dream consolidation engine (MUST obey `user_locked=0` and never touch `L-A1`/`L-A2`).
    Dream,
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
pub struct UpsertMemoryMeshEdge {
    pub from_kind: String,
    pub from_id: String,
    pub to_kind: String,
    pub to_id: String,
    pub relation_type: String,
    pub rationale: String,
    #[serde(default = "default_half_bps")]
    pub weight_bps: u16,
    #[serde(default = "default_dream_actor")]
    pub created_by: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThinkingThreadStatus {
    #[default]
    Active,
    Merged,
    Archived,
}

impl ThinkingThreadStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Merged => "merged",
            Self::Archived => "archived",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "merged" => Self::Merged,
            "archived" => Self::Archived,
            _ => Self::Active,
        }
    }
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppendThinkingEntry {
    pub thread_id: String,
    pub occurred_at_ms: Option<u64>,
    pub viewpoint_delta: String,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub anchor_ref: Option<String>,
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

impl DreamTriggerKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Nightly => "nightly",
            Self::Manual => "manual",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "nightly" => Self::Nightly,
            "manual" => Self::Manual,
            _ => Self::Idle,
        }
    }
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

impl DreamRunStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
            Self::BudgetCapped => "budget_capped",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "completed" => Self::Completed,
            "cancelled" => Self::Cancelled,
            "failed" => Self::Failed,
            "budget_capped" => Self::BudgetCapped,
            _ => Self::Running,
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FinishDreamRun {
    pub status: Option<DreamRunStatus>,
    pub nodes_digested: u64,
    pub memories_created: u64,
    pub memories_updated: u64,
    pub edges_created: u64,
    pub threads_updated: u64,
    pub titles_updated: u64,
    pub images_captioned: u64,
    pub tokens_used: u64,
    pub changes: Vec<Value>,
    pub error_message: Option<String>,
}

// ---------------------------------------------------------------------------
// Hybrid Parallel Memory Recall
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecallEntityKind {
    ChatNode,
    Memory,
    ProjectMemory,
    ThinkingEntry,
}

impl RecallEntityKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ChatNode => "chat_node",
            Self::Memory => "memory",
            Self::ProjectMemory => "project_memory",
            Self::ThinkingEntry => "thinking_entry",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "chat_node" => Some(Self::ChatNode),
            "memory" => Some(Self::Memory),
            "project_memory" => Some(Self::ProjectMemory),
            "thinking_entry" => Some(Self::ThinkingEntry),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallRequest {
    /// Direct anchor handles (`mem:a2_...`) or entity IDs (`node_...`, `mem_...`).
    #[serde(default)]
    pub refs: Vec<String>,
    /// Free-text CJK / English / code query executed against the single hybrid FTS5 table.
    #[serde(default)]
    pub query: Option<String>,
    /// Filter entity kinds (empty defaults to `[Memory, ChatNode, ThinkingEntry]`, excluding
    /// `ProjectMemory` unless explicitly requested to preserve strict Chat vs Work isolation).
    #[serde(default)]
    pub entity_kinds: Vec<RecallEntityKind>,
    /// Optional scope filter (`chat_id` or `project_id`).
    #[serde(default)]
    pub scope_id: Option<String>,
    /// Optional layer filter (e.g. `L-A2`, `L-P2`, `L-P3`).
    #[serde(default)]
    pub layers: Vec<String>,
    #[serde(default = "default_recall_limit")]
    pub limit: usize,
    /// When true, falls back to `RelaxedOr` if `StrictAnd` yields 0 FTS hits.
    #[serde(default = "default_true")]
    pub fallback_relaxed_or: bool,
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
    /// Deterministic relevance in basis points (`0..=10000`; `10000` for direct ref resolution).
    pub relevance_bps: u16,
    pub matched_by_ref: bool,
    pub created_at_ms: u64,
}

// ---------------------------------------------------------------------------
// Works (T0), Work File Changes, Work Notifications, Event Log & Approvals
// ---------------------------------------------------------------------------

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

impl WorkStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Paused => "paused",
            Self::WaitingApproval => "waiting_approval",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
            Self::InterruptedResumable => "interrupted_resumable",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "queued" => Some(Self::Queued),
            "running" => Some(Self::Running),
            "paused" => Some(Self::Paused),
            "waiting_approval" => Some(Self::WaitingApproval),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "cancelled" => Some(Self::Cancelled),
            "interrupted_resumable" => Some(Self::InterruptedResumable),
            _ => None,
        }
    }

    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkCallbackPolicy {
    #[default]
    ReportOnComplete,
    ReportOnMilestone,
    SilentInbox,
}

impl WorkCallbackPolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ReportOnComplete => "report_on_complete",
            Self::ReportOnMilestone => "report_on_milestone",
            Self::SilentInbox => "silent_inbox",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "report_on_milestone" => Self::ReportOnMilestone,
            "silent_inbox" => Self::SilentInbox,
            _ => Self::ReportOnComplete,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkRecord {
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
    /// Current Work-local selection. Older tasks keep their original constraints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_tier: Option<PermissionTier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_permission_tier: Option<PermissionTier>,
    /// Changes on every live permission change and execution restart.
    #[serde(default)]
    pub permission_revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WorkModelSelection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<ReasoningEffort>,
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

impl WorkRecord {
    /// Restart changes paused Works to interrupted_resumable. Older cancellations
    /// could also overwrite the phase while leaving the review result intact.
    pub fn workspace_review_required(&self) -> bool {
        matches!(
            self.phase.as_str(),
            "workspace_review_required" | "rollback_review_required"
        ) || self
            .result
            .as_ref()
            .and_then(|result| result.get("workspace_review_required"))
            .and_then(Value::as_bool)
            == Some(true)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWork {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub parent_chat_id: Option<String>,
    #[serde(default)]
    pub parent_node_id: Option<String>,
    #[serde(default)]
    pub title: String,
    pub prompt: String,
    #[serde(default)]
    pub execution_tier: Option<OrchestrationProfileKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<WorkModelSelection>,
    #[serde(default)]
    pub reasoning_effort: Option<ReasoningEffort>,
    #[serde(default)]
    pub budget_mode: BudgetMode,
    #[serde(default)]
    pub callback_policy: WorkCallbackPolicy,
    #[serde(default)]
    pub workdir: Option<String>,
    #[serde(default)]
    pub workspace_fingerprint: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateWorkState {
    pub status: Option<WorkStatus>,
    pub phase: Option<String>,
    pub title: Option<String>,
    pub workspace_fingerprint: Option<Option<String>>,
    pub usage: Option<TokenUsage>,
    pub summary: Option<Option<String>>,
    pub result: Option<Option<Value>>,
    pub error_message: Option<Option<String>>,
    pub pinned: Option<bool>,
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkCheckpointUpdate {
    pub checkpoint_seq: u64,
    pub checkpoint_artifact_id: Option<String>,
    pub checkpoint_path: Option<String>,
    pub checkpoint_sha256: Option<String>,
    pub workspace_fingerprint: Option<String>,
    pub phase: Option<String>,
    pub usage: Option<TokenUsage>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileChangeKind {
    Created,
    Modified,
    Deleted,
    Renamed,
}

impl FileChangeKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Created => "created",
            Self::Modified => "modified",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "created" => Some(Self::Created),
            "modified" => Some(Self::Modified),
            "deleted" => Some(Self::Deleted),
            "renamed" => Some(Self::Renamed),
            _ => None,
        }
    }
}

/// Work-scoped file change ledger entry supporting CAS conflict detection on rollback (PRD §5.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkFileChange {
    pub id: String,
    pub work_id: String,
    pub step_seq: u64,
    pub rel_path: String,
    pub change_kind: FileChangeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    pub rolled_back: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_back_at_ms: Option<u64>,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordWorkFileChange {
    pub work_id: String,
    pub step_seq: u64,
    pub rel_path: String,
    pub change_kind: FileChangeKind,
    pub before_artifact_id: Option<String>,
    pub before_sha256: Option<String>,
    pub after_artifact_id: Option<String>,
    pub after_sha256: Option<String>,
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

impl WorkNotificationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Milestone => "milestone",
            Self::Blocked => "blocked",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "milestone" => Self::Milestone,
            "blocked" => Self::Blocked,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Completed,
        }
    }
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

impl WorkNotificationStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unread => "unread",
            Self::Delivered => "delivered",
            Self::Acknowledged => "acknowledged",
            Self::Dismissed => "dismissed",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "delivered" => Self::Delivered,
            "acknowledged" => Self::Acknowledged,
            "dismissed" => Self::Dismissed,
            _ => Self::Unread,
        }
    }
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
pub struct CreateWorkNotification {
    pub work_id: String,
    pub chat_id: String,
    #[serde(default)]
    pub batch_id: Option<String>,
    pub kind: WorkNotificationKind,
    pub summary: String,
    #[serde(default = "default_json_object")]
    pub payload: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReplayFilter {
    pub project_id: Option<String>,
    pub chat_id: Option<String>,
    pub work_id: Option<String>,
    pub limit: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventReplayPage {
    pub events: Vec<DaemonEventEnvelope>,
    pub earliest_available_seq: u64,
    pub latest_seq: u64,
    pub resync_required: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalStatus {
    Pending,
    Approved,
    ApprovedForSession,
    Denied,
    Aborted,
    Expired,
}

impl ApprovalStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::ApprovedForSession => "approved_for_session",
            Self::Denied => "denied",
            Self::Aborted => "aborted",
            Self::Expired => "expired",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "approved" => Self::Approved,
            "approved_for_session" => Self::ApprovedForSession,
            "denied" => Self::Denied,
            "aborted" => Self::Aborted,
            "expired" => Self::Expired,
            _ => Self::Pending,
        }
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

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

fn default_half_bps() -> u16 {
    5_000
}

fn default_dream_actor() -> String {
    "dream".to_string()
}

fn default_recall_limit() -> usize {
    12
}

pub(crate) fn execution_tier_to_str(tier: OrchestrationProfileKind) -> &'static str {
    match tier {
        OrchestrationProfileKind::Standard => "standard",
        OrchestrationProfileKind::Boost => "boost",
        OrchestrationProfileKind::Workflow => "workflow",
        OrchestrationProfileKind::Swarm => "swarm",
        OrchestrationProfileKind::Pro => "pro",
    }
}

pub(crate) fn parse_execution_tier(s: &str) -> OrchestrationProfileKind {
    match s {
        "boost" => OrchestrationProfileKind::Boost,
        "workflow" | "dynamic_workflow" | "dynamic-workflow" => OrchestrationProfileKind::Workflow,
        "swarm" => OrchestrationProfileKind::Swarm,
        "pro" | "deep_research" | "deep-research" => OrchestrationProfileKind::Pro,
        _ => OrchestrationProfileKind::Standard,
    }
}

pub(crate) fn permission_tier_to_str(tier: PermissionTier) -> &'static str {
    match tier {
        PermissionTier::ReadOnly => "read_only",
        PermissionTier::Restricted => "restricted",
        PermissionTier::FullAccess => "full_access",
    }
}

pub(crate) fn parse_permission_tier(s: &str) -> PermissionTier {
    match s {
        "read_only" => PermissionTier::ReadOnly,
        "full_access" => PermissionTier::FullAccess,
        _ => PermissionTier::Restricted,
    }
}

pub(crate) fn parse_reasoning_effort(s: Option<String>) -> Option<ReasoningEffort> {
    s.as_deref().and_then(ReasoningEffort::parse)
}

/// Computes a concise preview snippet (up to 24 Unicode scalar values, single-line) for the
/// frosted-glass dynamic compression bar (PRD §3.3).
pub fn make_preview_text(content: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_space = false;
    for c in content.trim().chars() {
        let ch = if c.is_whitespace() { ' ' } else { c };
        if ch == ' ' {
            if last_space {
                continue;
            }
            last_space = true;
        } else {
            last_space = false;
        }
        if count >= 24 {
            out.push('…');
            break;
        }
        out.push(ch);
        count += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Schema v12: Option A Storage Policy, External File Refs, Library Entries,
// Composer Drafts, Crash-Recoverable Chat Turns, Work Attachments & Injections
// ---------------------------------------------------------------------------

/// Option A default threshold: files `<= 1 MiB` go to `managed_blob`,
/// unmodified local files `> 1 MiB` default to `external_ref`.
pub const SMART_INLINE_THRESHOLD_BYTES: u64 = 1024 * 1024;
pub const SETTING_LIBRARY_STORAGE_POLICY: &str = "library.storage_policy";

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoragePolicy {
    #[default]
    Smart,
    AlwaysManaged,
    AlwaysExternal,
}

impl StoragePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Smart => "smart",
            Self::AlwaysManaged => "always_managed",
            Self::AlwaysExternal => "always_external",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "always_managed" => Self::AlwaysManaged,
            "always_external" => Self::AlwaysExternal,
            _ => Self::Smart,
        }
    }

    /// Resolves whether a local unmodified file of `byte_len` should become a
    /// `managed_blob` or `external_ref` under this policy.
    pub const fn choose_mode(
        self,
        byte_len: u64,
        dirty_or_scratch: bool,
        in_memory_only: bool,
    ) -> LibraryStorageMode {
        if dirty_or_scratch || in_memory_only {
            return LibraryStorageMode::ManagedBlob;
        }
        match self {
            Self::Smart => {
                if byte_len <= SMART_INLINE_THRESHOLD_BYTES {
                    LibraryStorageMode::ManagedBlob
                } else {
                    LibraryStorageMode::ExternalRef
                }
            }
            Self::AlwaysManaged => LibraryStorageMode::ManagedBlob,
            Self::AlwaysExternal => LibraryStorageMode::ExternalRef,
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

impl LibraryStorageMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManagedBlob => "managed_blob",
            Self::ExternalRef => "external_ref",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "external_ref" => Self::ExternalRef,
            _ => Self::ManagedBlob,
        }
    }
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
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Relocated => "relocated",
            Self::Modified => "modified",
            Self::ModifiedByAgent => "modified_by_agent",
            Self::Missing => "missing",
            Self::InRecycleBin => "in_recycle_bin",
            Self::OfflineVolume => "offline_volume",
            Self::CloudPlaceholder => "cloud_placeholder",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "relocated" => Self::Relocated,
            "modified" => Self::Modified,
            "modified_by_agent" => Self::ModifiedByAgent,
            "missing" => Self::Missing,
            "in_recycle_bin" => Self::InRecycleBin,
            "offline_volume" => Self::OfflineVolume,
            "cloud_placeholder" => Self::CloudPlaceholder,
            _ => Self::Ok,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalFileRef {
    pub id: String,
    pub canonical_path: String,
    pub display_name: String,
    pub mime_type: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub volume_guid_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id_128: Option<String>,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mtime_ns: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub partial_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    pub status: ExternalRefStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegisterExternalRefInput {
    pub path: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub mime_type: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub source_work_id: Option<String>,
    #[serde(default = "default_true_flag")]
    pub add_to_library: bool,
}

fn default_true_flag() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntry {
    pub id: String,
    pub storage_mode: LibraryStorageMode,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_artifact_id: Option<String>,
    pub display_name: String,
    pub mime_type: String,
    pub byte_len: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_chat_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_node_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_work_id: Option<String>,
    pub archived: bool,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref: Option<ExternalFileRef>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntryQuery {
    #[serde(default)]
    pub q: Option<String>,
    #[serde(default)]
    pub category: Option<ArtifactCategory>,
    #[serde(default)]
    pub storage_mode: Option<LibraryStorageMode>,
    #[serde(default)]
    pub include_archived: bool,
    #[serde(default)]
    pub only_archived: bool,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub before_ts_ms: Option<u64>,
    #[serde(default)]
    pub before_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LibraryEntryPage {
    pub items: Vec<LibraryEntry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_ts_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before_id: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateLibraryEntryRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub archived: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateLibraryEntryInput {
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
    pub project_id: Option<String>,
    #[serde(default)]
    pub source_chat_id: Option<String>,
    #[serde(default)]
    pub source_node_id: Option<String>,
    #[serde(default)]
    pub source_work_id: Option<String>,
    #[serde(default = "default_json_object")]
    pub metadata: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposerDraft {
    pub draft_key: String,
    pub scope_kind: String,
    #[serde(default)]
    pub scope_id: String,
    #[serde(default)]
    pub content_text: String,
    #[serde(default)]
    pub attachments: Value,
    #[serde(default)]
    pub annotations: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatTurnStatus {
    Pending,
    Streaming,
    Completed,
    Interrupted,
    Failed,
    Cancelled,
}

impl ChatTurnStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Streaming => "streaming",
            Self::Completed => "completed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "pending" => Self::Pending,
            "streaming" => Self::Streaming,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            "cancelled" => Self::Cancelled,
            _ => Self::Interrupted,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatTurnRecord {
    pub turn_id: String,
    pub chat_id: String,
    pub branch_id: String,
    pub user_node_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_node_id: Option<String>,
    pub status: ChatTurnStatus,
    #[serde(default)]
    pub partial_text: String,
    #[serde(default)]
    pub snapshot_codec: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_message: Option<String>,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkAttachmentRecord {
    pub id: String,
    pub work_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub external_ref_id: Option<String>,
    pub display_name: String,
    pub mime_type: String,
    pub byte_len: u64,
    pub storage_mode: LibraryStorageMode,
    pub created_at_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorkAttachment {
    #[serde(default)]
    pub artifact_id: Option<String>,
    #[serde(default)]
    pub external_ref_id: Option<String>,
    #[serde(default)]
    pub display_name: String,
    #[serde(default)]
    pub mime_type: String,
    #[serde(default)]
    pub byte_len: u64,
    #[serde(default)]
    pub storage_mode: LibraryStorageMode,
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

impl WorkInjectionState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::InContext => "in_context",
            Self::Delivered => "delivered",
            Self::Cancelled => "cancelled",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s.trim() {
            "in_context" => Self::InContext,
            "delivered" => Self::Delivered,
            "cancelled" => Self::Cancelled,
            _ => Self::Queued,
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub live_refs_reconciled: u64,
    pub deleted_artifact_rows: u64,
    pub deleted_blob_files: u64,
    pub reclaimed_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalRefLocateResponse {
    pub external_ref: ExternalFileRef,
    pub layer: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}
