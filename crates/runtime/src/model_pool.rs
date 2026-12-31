use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::OnceLock;
use std::sync::RwLock as StdRwLock;
use std::time::Duration;
use std::time::Instant;

use async_trait::async_trait;
use openo1_core::ArtifactLoader;
use openo1_core::LoadedArtifact;
use openo1_core::ModelClient;
use openo1_core::ModelRequest;
use openo1_core::ProviderConfig;
use openo1_core::WireApi;
use openo1_core::create_client;
use openo1_heraclitus::ModelRouter;
use openo1_heraclitus::OrchestrationPhase;
use openo1_heraclitus::RouteModelOverride;
use openo1_heraclitus::WorkerArchetype;
use openo1_protocol::AuthMode;
use openo1_protocol::ModelCapabilities;
use openo1_protocol::OutputTokenField;
use openo1_protocol::ProviderDialect;
use openo1_protocol::ReasoningEffort;
use openo1_protocol::ReasoningReplayMode;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::TemperaturePolicy;
use openo1_protocol::WorkModelSelection;
use openo1_protocol::normalize_provider_base_url;
use openo1_storage::ModelBinding;
use openo1_storage::ModelProfileView;
use openo1_storage::ModelProviderKind;
use openo1_storage::ModelProviderView;
use openo1_storage::PutArtifactMeta;
use openo1_storage::Storage;
use openo1_storage::StoredProviderDialect;
use openo1_storage::sniff_mime_type;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::FallbackSearchProvider;
use openo1_tools::RawOutputRecorder;
use openo1_tools::SearchCooldownTable;
use openo1_tools::SearchProvider;
use openo1_tools::SearchProviderConfig;
use openo1_tools::SearchQuery;
use openo1_tools::SearchResponse;
use openo1_tools::SsrfGuard;
use openo1_tools::StoredBinaryArtifact;
use openo1_tools::ToolError;
use openo1_tools::build_default_search_provider;
use openo1_tools::build_search_provider;
use openo1_tools::has_any_header_case_insensitive;
use serde::Deserialize;
use serde::Serialize;
use tokio::sync::Mutex as AsyncMutex;
use tokio::sync::OnceCell;
use tokio::sync::RwLock as AsyncRwLock;
use tokio_util::sync::CancellationToken;

use crate::error::RuntimeError;
use crate::error::RuntimeResult;

pub const ROLE_CHAT: &str = "chat";
pub const ROLE_WORK_STANDARD: &str = "work_standard";
pub const ROLE_BOOST_DEFAULT: &str = "boost_default";
pub const ROLE_DREAM: &str = "dream";
pub const ROLE_VISION: &str = "vision";
pub const ROLE_IMAGE_GEN: &str = "image_gen";
pub const ROLE_SEARCH: &str = "search";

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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum WorkModelPath {
    Standard,
    Boost(WorkerArchetype),
    Orchestrated {
        needs_planner: bool,
    },
    /// A general-purpose router for callers which have not yet decided a tier.
    Any,
}

pub const fn boost_role_for_archetype(archetype: WorkerArchetype) -> &'static str {
    match archetype {
        WorkerArchetype::Planner => "boost_planner",
        WorkerArchetype::Investigator => "boost_investigator",
        WorkerArchetype::Implementer => "boost_implementer",
        WorkerArchetype::Verifier => "boost_verifier",
        WorkerArchetype::AdversarialCritic => "boost_adversarial_critic",
        WorkerArchetype::MathProver => "boost_math_prover",
        WorkerArchetype::Synthesizer => "boost_synthesizer",
    }
}

/// Lazy `ArtifactLoader` backed directly by `openo1-storage`'s global sharded `ArtifactStore`.
#[derive(Clone)]
pub struct StorageArtifactLoader {
    storage: Storage,
}

impl StorageArtifactLoader {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }
}

impl ArtifactLoader for StorageArtifactLoader {
    fn load_artifact(&self, artifact_id: &str) -> Option<LoadedArtifact> {
        let bytes = self.storage.artifacts().read_bytes(artifact_id).ok()?;
        let mime_type = sniff_mime_type(&bytes).to_string();
        Some(LoadedArtifact { bytes, mime_type })
    }
}

/// `BinaryArtifactWriter` sink storing screenshots/HTML/downloads straight into
/// `openo1-storage`'s sharded `ArtifactStore` + SQLite `artifacts` metadata table.
#[derive(Clone)]
pub struct StorageBinaryArtifactWriter {
    storage: Storage,
}

impl StorageBinaryArtifactWriter {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl BinaryArtifactWriter for StorageBinaryArtifactWriter {
    async fn write_binary_artifact(
        &self,
        bytes: &[u8],
        mime_type: &str,
        filename_hint: Option<&str>,
        width: Option<u32>,
        height: Option<u32>,
    ) -> Result<StoredBinaryArtifact, String> {
        let kind = if mime_type.starts_with("image/") {
            "image"
        } else if mime_type.starts_with("text/html") {
            "web_page"
        } else {
            "tool_artifact"
        };
        let meta = PutArtifactMeta {
            kind: kind.to_string(),
            mime_type: mime_type.to_string(),
            original_name: filename_hint.map(str::to_string),
            width,
            height,
            vision_caption: None,
            perceptual_hash: None,
            metadata: serde_json::json!({ "source": "tool_runtime" }),
            add_to_library: false,
            ..Default::default()
        };
        let (blob_ref, _) = self
            .storage
            .settings()
            .put_artifact_bytes(bytes.to_vec(), meta)
            .await
            .map_err(|e| format!("failed storing binary artifact: {e}"))?;

        Ok(StoredBinaryArtifact {
            artifact_id: blob_ref.artifact_id,
            mime_type: mime_type.to_string(),
            byte_len: blob_ref.byte_len,
            sha256: blob_ref.sha256,
            width,
            height,
            local_path: Some(blob_ref.path),
        })
    }
}

/// `RawOutputRecorder` persisting untruncated tool outputs into the global `ArtifactStore`.
#[derive(Clone)]
pub struct StorageRawOutputRecorder {
    storage: Storage,
}

impl StorageRawOutputRecorder {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }
}

#[async_trait]
impl RawOutputRecorder for StorageRawOutputRecorder {
    async fn record_raw_output(
        &self,
        call_id: &str,
        tool_name: &str,
        raw_content: &str,
        metadata: &serde_json::Value,
    ) -> Option<String> {
        let bytes = openo1_tools::ArchivedToolOutput::encode(
            call_id, tool_name, raw_content, metadata,
        )?;
        let meta = PutArtifactMeta {
            kind: "raw_tool_output".to_string(),
            mime_type: "application/json".to_string(),
            original_name: Some(format!("{tool_name}_{call_id}.json")),
            width: None,
            height: None,
            vision_caption: None,
            perceptual_hash: None,
            metadata: serde_json::json!({
                "call_id": call_id,
                "tool_name": tool_name,
            }),
            add_to_library: false,
            ..Default::default()
        };
        self.storage
            .settings()
            .put_artifact_bytes(bytes, meta)
            .await
            .ok()
            .map(|(blob_ref, _)| blob_ref.artifact_id)
    }
}

/// Hot-swappable [`SearchProvider`] facade wired into `CapabilityRegistry` once at startup
/// so adding/editing search providers via `/v1/models/providers` takes effect immediately.
pub struct DynamicSearchProvider {
    inner: StdRwLock<Arc<dyn SearchProvider>>,
}

impl DynamicSearchProvider {
    pub fn new(initial: Arc<dyn SearchProvider>) -> Self {
        Self {
            inner: StdRwLock::new(initial),
        }
    }

    pub fn swap(&self, next: Arc<dyn SearchProvider>) {
        let mut guard = self
            .inner
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = next;
    }

    pub fn current(&self) -> Arc<dyn SearchProvider> {
        Arc::clone(
            &self
                .inner
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

#[async_trait]
impl SearchProvider for DynamicSearchProvider {
    fn provider_name(&self) -> &str {
        "configured_search_pool"
    }

    fn endpoint_host(&self) -> &str {
        "search.openo1.pool"
    }

    fn active_provider_name(&self) -> String {
        self.current().active_provider_name()
    }

    fn active_endpoint_host(&self) -> String {
        self.current().active_endpoint_host()
    }

    async fn search(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, ToolError> {
        let provider = self.current();
        provider.search(req, guard, cancel).await
    }

    async fn search_with_retry_info(
        &self,
        req: &SearchQuery,
        guard: &SsrfGuard,
        cancel: &CancellationToken,
    ) -> Result<SearchResponse, openo1_tools::SearchCallError> {
        let provider = self.current();
        provider.search_with_retry_info(req, guard, cancel).await
    }
}

/// Effective per-model runtime configuration merged from provider defaults and optional `model_profiles` row.
#[derive(Debug, Clone)]
pub struct EffectiveModelConfig {
    pub provider_id: String,
    pub model_id: String,
    pub base_url: String,
    pub uses_override_api_key: bool,
    pub inherits_provider_api_key: bool,
    pub extra_headers: BTreeMap<String, String>,
    pub auth_mode: AuthMode,
    pub dialect: ProviderDialect,
    pub reasoning_replay_mode: ReasoningReplayMode,
    pub temperature_policy: TemperaturePolicy,
    pub output_token_field: OutputTokenField,
    pub supports_vision: bool,
    pub supports_documents: bool,
    pub supports_reasoning: bool,
    pub supports_tool_role_images: bool,
    pub enabled: bool,
    pub capabilities: ModelCapabilities,
}

/// Single source of truth merging provider-level settings with an optional per-model profile.
pub fn resolve_effective_model_config(
    provider: &ModelProviderView,
    profile_opt: Option<&ModelProfileView>,
    model_id: &str,
) -> EffectiveModelConfig {
    let provider_base_norm = normalize_provider_base_url(&provider.base_url);
    let override_base_norm = profile_opt
        .and_then(|p| p.override_base_url.as_deref())
        .map(normalize_provider_base_url)
        .filter(|s| !s.is_empty());
    let base_url_changed = override_base_norm
        .as_deref()
        .is_some_and(|ov| ov != provider_base_norm);
    let base_url = override_base_norm.unwrap_or(provider_base_norm);
    let has_override_key = profile_opt.is_some_and(|p| p.has_override_api_key);
    let inherits_provider_api_key = !has_override_key && !base_url_changed;

    let extra_headers = match profile_opt.and_then(|p| p.override_extra_headers.as_ref()) {
        Some(ov) => ov.clone(),
        None if base_url_changed => BTreeMap::new(),
        None => provider.extra_headers.clone(),
    };
    let auth_mode = profile_opt
        .and_then(|p| p.auth_mode)
        .unwrap_or(provider.auth_mode);
    let dialect = profile_opt
        .and_then(|p| p.dialect_override)
        .or_else(|| provider.dialect.to_llm_dialect())
        .unwrap_or(ProviderDialect::OpenAiCompatible);
    let reasoning_replay_mode = profile_opt
        .map(|p| p.reasoning_replay_mode)
        .unwrap_or_default();
    let temperature_policy = profile_opt
        .map(|p| p.temperature_policy)
        .unwrap_or_default();
    let output_token_field = profile_opt
        .map(|p| p.output_token_field)
        .unwrap_or_default();
    let supports_vision = profile_opt
        .and_then(|p| p.supports_vision)
        .unwrap_or(provider.supports_vision);
    let supports_documents = profile_opt
        .and_then(|p| p.supports_documents)
        .unwrap_or(false);
    let supports_reasoning = profile_opt
        .and_then(|p| p.supports_reasoning)
        .unwrap_or(provider.supports_reasoning);
    let supports_tool_role_images = profile_opt
        .and_then(|p| p.supports_tool_role_images)
        .unwrap_or(false);
    let enabled = provider.enabled && profile_opt.is_none_or(|p| p.enabled);

    let capabilities = ModelCapabilities::for_model(dialect, &base_url, model_id, supports_reasoning)
        .with_overrides(temperature_policy, output_token_field);

    EffectiveModelConfig {
        provider_id: provider.id.clone(),
        model_id: model_id.to_string(),
        base_url,
        uses_override_api_key: has_override_key,
        inherits_provider_api_key,
        extra_headers,
        auth_mode,
        dialect,
        reasoning_replay_mode,
        temperature_policy,
        output_token_field,
        supports_vision,
        supports_documents,
        supports_reasoning,
        supports_tool_role_images,
        enabled,
        capabilities,
    }
}

fn find_model_profile<'a>(
    provider: &'a ModelProviderView,
    model_id: &str,
) -> Option<&'a ModelProfileView> {
    provider
        .model_profiles
        .iter()
        .find(|p| p.model_id == model_id)
}

/// Resolved model client + inference parameters for a logical role (`chat`, `dream`, `work_standard`, etc.).
#[derive(Clone)]
pub struct ResolvedModel {
    pub role: String,
    pub provider_id: String,
    pub provider_name: String,
    pub model: String,
    pub dialect: ProviderDialect,
    pub supports_vision: bool,
    pub supports_reasoning: bool,
    pub capabilities: ModelCapabilities,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub temperature: Option<f32>,
    pub max_output_tokens: Option<u32>,
    pub client: Arc<dyn ModelClient>,
}

// Only a subset of specialist roles may be used. Fail an incompatible role
// when it actually runs, without falling back to an unrelated paid model.
struct UnavailableWorkModel {
    role: WorkerArchetype,
    issue: &'static str,
    failure: Arc<OnceLock<String>>,
}

#[async_trait]
impl ModelClient for UnavailableWorkModel {
    async fn generate(
        &self,
        _req: ModelRequest,
        _on_delta: Option<openo1_core::DeltaCallback>,
        _cancel: CancellationToken,
    ) -> Result<openo1_core::ModelResponse, openo1_core::ModelError> {
        // Publish only our own configuration message, never upstream HTTP
        // errors, response bodies, headers or secrets.
        self.failure.get_or_init(|| {
            let role = match self.role {
                WorkerArchetype::Planner => "规划",
                WorkerArchetype::Investigator => "调研",
                WorkerArchetype::Implementer => "执行",
                WorkerArchetype::Verifier => "验证",
                WorkerArchetype::AdversarialCritic => "独立评审",
                WorkerArchetype::MathProver => "数学证明",
                WorkerArchetype::Synthesizer => "汇总",
            };
            format!("{role}模型配置不兼容。{}", self.issue)
        });
        Err(openo1_core::ModelError::Configuration(self.issue))
    }
}

pub(crate) struct WorkModels {
    pub router: Arc<ModelRouter>,
    pub failure: Arc<OnceLock<String>>,
}

fn work_model_issue(
    caps: ModelCapabilities,
    requested: Option<ReasoningEffort>,
) -> Option<&'static str> {
    if requested.is_some() && caps.normalize(requested).is_none() {
        return Some("当前接口不支持所选思考强度。请使用模型默认值或选择其他强度。");
    }
    None
}

/// Result returned by `POST /v1/models/providers/:id/test`.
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

type ClientCell = Arc<OnceCell<Arc<dyn ModelClient>>>;

#[derive(Default)]
struct PoolSnapshot {
    providers: Vec<ModelProviderView>,
    providers_by_id: HashMap<String, ModelProviderView>,
    bindings_by_role: HashMap<String, ModelBinding>,
    /// Cached built `ModelClient`s keyed by `(provider_id, model_id)`.
    clients: StdMutex<HashMap<(String, String), ClientCell>>,
}

struct OverrideClient {
    client: Arc<dyn ModelClient>,
    model: String,
    supports_vision: bool,
}

/// Unified Model Pool managing DPAPI-protected providers, role bindings, single-provider fallback,
/// `ArtifactLoader` wiring, and hot-swappable `SearchProvider`.
pub struct ModelPool {
    storage: Storage,
    artifact_loader: Arc<dyn ArtifactLoader>,
    search_provider: Arc<DynamicSearchProvider>,
    search_cooldowns: Arc<SearchCooldownTable>,
    snapshot: AsyncRwLock<Arc<PoolSnapshot>>,
    reload_guard: AsyncMutex<()>,
    override_client: StdRwLock<Option<OverrideClient>>,
}

impl ModelPool {
    pub async fn new(storage: Storage) -> RuntimeResult<Arc<Self>> {
        let artifact_loader: Arc<dyn ArtifactLoader> =
            Arc::new(StorageArtifactLoader::new(storage.clone()));
        let search_cooldowns = Arc::new(SearchCooldownTable::new());
        let default_search = build_default_search_provider(true, Arc::clone(&search_cooldowns));
        let search_provider = Arc::new(DynamicSearchProvider::new(default_search));

        let pool = Arc::new(Self {
            storage,
            artifact_loader,
            search_provider,
            search_cooldowns,
            snapshot: AsyncRwLock::new(Arc::default()),
            reload_guard: AsyncMutex::new(()),
            override_client: StdRwLock::new(None),
        });
        pool.reload().await?;
        Ok(pool)
    }

    pub fn artifact_loader(&self) -> Arc<dyn ArtifactLoader> {
        Arc::clone(&self.artifact_loader)
    }

    pub fn search_provider(&self) -> Arc<DynamicSearchProvider> {
        Arc::clone(&self.search_provider)
    }

    /// Installs an in-memory mock/override `ModelClient` (used for embedded testing or CLI direct injection).
    pub fn set_override_client(
        &self,
        client: Arc<dyn ModelClient>,
        model: impl Into<String>,
        supports_vision: bool,
    ) {
        let mut guard = self
            .override_client
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = Some(OverrideClient {
            client,
            model: model.into(),
            supports_vision,
        });
    }

    pub fn clear_override_client(&self) {
        let mut guard = self
            .override_client
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *guard = None;
    }

    /// Reloads providers & role bindings from `SettingsRepo`, invalidates cached HTTP clients,
    /// and hot-swaps the active `SearchProvider`.
    pub async fn reload(&self) -> RuntimeResult<()> {
        // Do not let a slow reload publish an older view over a newer edit.
        let _reload = self.reload_guard.lock().await;
        let providers = self.storage.settings().list_model_providers(None).await?;
        let bindings = self.storage.settings().list_model_bindings().await?;

        let mut providers_by_id = HashMap::with_capacity(providers.len());
        for p in &providers {
            providers_by_id.insert(p.id.clone(), p.clone());
        }
        let mut bindings_by_role = HashMap::with_capacity(bindings.len());
        for b in bindings {
            bindings_by_role.insert(b.role.clone(), b);
        }

        let next_search = self
            .build_active_search_provider(&providers, &providers_by_id, &bindings_by_role)
            .await;
        let mut snap = self.snapshot.write().await;
        self.search_provider.swap(next_search);
        *snap = Arc::new(PoolSnapshot {
            providers,
            providers_by_id,
            bindings_by_role,
            clients: StdMutex::default(),
        });
        Ok(())
    }

    pub async fn configured_provider_count(&self) -> usize {
        self.snapshot
            .read()
            .await
            .providers
            .iter()
            .filter(|p| p.enabled)
            .count()
    }

    /// Resolves a logical role (`chat`, `work_standard`, `dream`, `vision`, `boost_*`) into a ready
    /// [`ResolvedModel`]. Works out-of-the-box with even a single enabled LLM provider (PRD §6.5).
    pub async fn resolve_role(&self, role: &str) -> RuntimeResult<ResolvedModel> {
        let snapshot = self.snapshot.read().await.clone();
        self.resolve_role_from(&snapshot, role).await
    }

    /// Returns resolution provenance metadata for the desktop-facing roles (`chat`, `work_standard`)
    /// without building HTTP clients or failing when unconfigured.
    pub async fn resolved_binding_infos(&self) -> Vec<ResolvedBindingInfo> {
        {
            let ov = self
                .override_client
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref custom) = *ov {
                return [ROLE_CHAT, ROLE_WORK_STANDARD]
                    .into_iter()
                    .map(|role| ResolvedBindingInfo {
                        role: role.to_owned(),
                        source: BindingSource::AutoProvider,
                        resolved_role: None,
                        provider_id: Some("override".to_owned()),
                        provider_name: Some("override".to_owned()),
                        model_id: Some(custom.model.clone()),
                        reason: Some("override_client".to_owned()),
                    })
                    .collect();
            }
        }
        let snapshot = self.snapshot.read().await.clone();
        [ROLE_CHAT, ROLE_WORK_STANDARD]
            .into_iter()
            .map(|role| resolve_role_metadata(&snapshot, role))
            .collect()
    }

    async fn resolve_role_from(
        &self,
        snapshot: &PoolSnapshot,
        role: &str,
    ) -> RuntimeResult<ResolvedModel> {
        {
            let ov = self
                .override_client
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(ref custom) = *ov {
                return Ok(ResolvedModel {
                    role: role.to_string(),
                    provider_id: "override".to_string(),
                    provider_name: "override".to_string(),
                    model: custom.model.clone(),
                    dialect: ProviderDialect::OpenAiCompatible,
                    supports_vision: custom.supports_vision,
                    supports_reasoning: true,
                    capabilities: ModelCapabilities::for_model(
                        ProviderDialect::OpenAiCompatible, "", "override", true,
                    ),
                    reasoning_effort: None,
                    temperature: None,
                    max_output_tokens: None,
                    client: Arc::clone(&custom.client),
                });
            }
        }

        let (provider, model_id, binding_opt) = select_provider_and_model(snapshot, role)?;
        let profile = find_model_profile(&provider, &model_id);
        let eff = resolve_effective_model_config(&provider, profile, &model_id);
        if !eff.enabled {
            return Err(RuntimeError::InvalidArgument(format!(
                "模型 {model_id} 已在供应商 {} 的模型配置中停用。",
                provider.name
            )));
        }
        let client = self
            .get_or_build_client(snapshot, &provider, profile, &model_id, &eff)
            .await?;

        Ok(ResolvedModel {
            role: role.to_string(),
            provider_id: provider.id.clone(),
            provider_name: provider.name.clone(),
            capabilities: eff.capabilities,
            model: model_id,
            dialect: eff.dialect,
            supports_vision: eff.supports_vision,
            supports_reasoning: eff.supports_reasoning,
            reasoning_effort: binding_opt.as_ref().and_then(|b| b.reasoning_effort),
            temperature: binding_opt
                .as_ref()
                .and_then(|b| b.temperature_bps)
                .map(|bps| f32::from(bps) / 10_000.0),
            max_output_tokens: binding_opt
                .as_ref()
                .and_then(|b| b.max_output_tokens)
                .and_then(|v| u32::try_from(v).ok()),
            client,
        })
    }

    /// Builds an `openo1-heraclitus` [`ModelRouter`] populated from the pool's role bindings,
    /// seamlessly falling back to a single provider when no per-archetype overrides are configured.
    pub async fn build_heraclitus_router(
        &self,
        reasoning_effort_override: Option<ReasoningEffort>,
    ) -> RuntimeResult<Arc<ModelRouter>> {
        Ok(self
            .build_work_router(None, reasoning_effort_override, WorkModelPath::Any)
            .await?
            .router)
    }

    pub(crate) async fn build_work_router(
        &self,
        selection: Option<&WorkModelSelection>,
        reasoning_effort_override: Option<ReasoningEffort>,
        path: WorkModelPath,
    ) -> RuntimeResult<WorkModels> {
        let snapshot = self.snapshot.read().await.clone();
        let failure = Arc::new(OnceLock::new());
        if let Some(selection) = selection {
            let provider = snapshot
                .providers_by_id
                .get(&selection.provider_id)
                .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
                .ok_or_else(|| {
                    RuntimeError::InvalidArgument(
                        "为此任务选择的模型供应商已停用或不存在。请检查模型设置。".into(),
                    )
                })?;
            let model = &selection.model_id;
            if model.trim().is_empty()
                || (model != &provider.default_model
                    && !provider.models.contains(model)
                    && find_model_profile(provider, model).is_none())
            {
                return Err(RuntimeError::InvalidArgument(
                    "所选模型不在该供应商的模型列表中。请检查模型设置。".into(),
                ));
            }
            let profile = find_model_profile(provider, model);
            if profile.and_then(|p| p.dialect_override).is_none()
                && provider.dialect.to_llm_dialect().is_none()
            {
                return Err(RuntimeError::InvalidArgument(
                    "所选供应商的接口无法用于语言模型。".into(),
                ));
            }
            let eff = resolve_effective_model_config(provider, profile, model);
            if !eff.enabled {
                return Err(RuntimeError::InvalidArgument(format!(
                    "模型 {model} 已在供应商 {} 中停用。请检查模型设置。",
                    provider.name
                )));
            }
            if let Some(issue) = work_model_issue(eff.capabilities, reasoning_effort_override) {
                return Err(RuntimeError::InvalidArgument(format!(
                    "模型 {model} 配置不兼容。{issue}"
                )));
            }
            let client = self
                .get_or_build_client(&snapshot, provider, profile, model, &eff)
                .await?;
            return Ok(WorkModels {
                router: Arc::new(ModelRouter::fixed_for_work(
                    client,
                    model.clone(),
                    eff.capabilities.normalize(reasoning_effort_override),
                )),
                failure,
            });
        }

        // An orchestrated run may have only specialist bindings. In particular
        // a missing or misconfigured Standard provider must not block it.
        let base = match self.resolve_role_from(&snapshot, ROLE_WORK_STANDARD).await {
            Ok(base) => base,
            Err(_) if matches!(path, WorkModelPath::Orchestrated { .. } | WorkModelPath::Boost(_)) => {
                self.resolve_role_from(
                    &snapshot,
                    boost_role_for_archetype(WorkerArchetype::Synthesizer),
                )
                .await?
            }
            Err(err) => return Err(err),
        };
        let mut router = ModelRouter::single_default(Arc::clone(&base.client), base.model.clone());
        if !matches!(path, WorkModelPath::Orchestrated { .. } | WorkModelPath::Boost(_)) {
            if path == WorkModelPath::Standard
                && let Some(issue) = work_model_issue(base.capabilities, reasoning_effort_override)
            {
                return Err(RuntimeError::InvalidArgument(format!(
                    "Standard 模型 {} 配置不兼容。{issue}",
                    base.model
                )));
            }

            // Pin `Standard` (`OrchestrationPhase::FastPath`) explicitly to `ROLE_WORK_STANDARD` (`base`)
            // so configuring `boost_default` or `boost_implementer` never hijacks Standard Works!
            let base_effort = reasoning_effort_override.or(base.reasoning_effort);
            router = router.with_client_override(
                WorkerArchetype::Implementer,
                Some(OrchestrationPhase::FastPath),
                Arc::clone(&base.client),
                Some(base.model.clone()),
                base_effort,
                base.max_output_tokens,
            );
            if base.temperature.is_some() {
                router = router
                    .with_override(
                        WorkerArchetype::Implementer,
                        Some(OrchestrationPhase::FastPath),
                        RouteModelOverride {
                            model: Some(base.model.clone()),
                            provider: None,
                            reasoning_effort: base_effort,
                            max_output_tokens: base.max_output_tokens,
                            temperature: base.temperature,
                        },
                    )
                    .map_err(RuntimeError::from)?;
            }
            if path == WorkModelPath::Standard {
                return Ok(WorkModels {
                    router: Arc::new(router),
                    failure,
                });
            }
        }

        let archetypes = [
            WorkerArchetype::Planner,
            WorkerArchetype::Investigator,
            WorkerArchetype::Implementer,
            WorkerArchetype::Verifier,
            WorkerArchetype::AdversarialCritic,
            WorkerArchetype::MathProver,
            WorkerArchetype::Synthesizer,
        ];

        for arch in archetypes {
            let role = boost_role_for_archetype(arch);
            let required = match path {
                WorkModelPath::Boost(specialist) => {
                    if arch != specialist && !matches!(arch, WorkerArchetype::Verifier | WorkerArchetype::Synthesizer) {
                        continue;
                    }
                    true
                }
                WorkModelPath::Orchestrated { needs_planner } => {
                    arch == WorkerArchetype::Synthesizer
                        || (needs_planner && arch == WorkerArchetype::Planner)
                }
                _ => false,
            };
            let resolved = match self.resolve_role_from(&snapshot, role).await {
                Ok(resolved) => resolved,
                Err(err) if required => return Err(err),
                Err(_) => {
                    router = router.with_client_override(
                        arch,
                        None,
                        Arc::new(UnavailableWorkModel {
                            role: arch,
                            issue: "请检查该角色的模型绑定和供应商设置。",
                            failure: Arc::clone(&failure),
                        }),
                        None,
                        None,
                        None,
                    );
                    continue;
                }
            };
            let effort = reasoning_effort_override.or(resolved.reasoning_effort);
            if let Some(issue) = work_model_issue(resolved.capabilities, reasoning_effort_override) {
                if required {
                    let label = match arch {
                        WorkerArchetype::Planner => "规划",
                        WorkerArchetype::Synthesizer => "汇总",
                        WorkerArchetype::Verifier => "核验",
                        _ => "专员",
                    };
                    return Err(RuntimeError::InvalidArgument(format!(
                        "任务的{label}模型 {} 配置不兼容。{issue}",
                        resolved.model,
                    )));
                }
                router = router.with_client_override(
                    arch,
                    None,
                    Arc::new(UnavailableWorkModel {
                        role: arch,
                        issue,
                        failure: Arc::clone(&failure),
                    }),
                    Some(resolved.model),
                    effort,
                    None,
                );
                continue;
            }
            if resolved.provider_id != base.provider_id
                || resolved.model != base.model
                || effort.is_some()
                || resolved.max_output_tokens.is_some()
                || resolved.temperature.is_some()
            {
                let model_name = resolved.model.clone();
                router = router.with_client_override(
                    arch,
                    None,
                    resolved.client,
                    Some(model_name.clone()),
                    effort,
                    resolved.max_output_tokens,
                );
                if resolved.temperature.is_some() {
                    // Preserve explicit model + effort + max_output_tokens alongside temperature override.
                    router = router
                        .with_override(
                            arch,
                            None,
                            RouteModelOverride {
                                model: Some(model_name),
                                provider: None,
                                reasoning_effort: effort,
                                max_output_tokens: resolved.max_output_tokens,
                                temperature: resolved.temperature,
                            },
                        )
                        .map_err(RuntimeError::from)?;
                }
            }
        }

        Ok(WorkModels {
            router: Arc::new(router),
            failure,
        })
    }

    /// Tests connectivity and credentials for a configured LLM, Search, or ImageGen provider.
    pub async fn test_provider(
        &self,
        provider_id: &str,
        daemon_loopback_port: Option<u16>,
    ) -> RuntimeResult<ProviderTestResult> {
        let provider = self
            .storage
            .settings()
            .get_model_provider(provider_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "model_provider",
                id: provider_id.to_string(),
            })?;

        let started = Instant::now();
        match provider.kind {
            ModelProviderKind::Llm => {
                let model = resolve_provider_default_model(&provider).ok_or_else(|| {
                    RuntimeError::InvalidArgument("请先填写供应商的默认模型或模型列表".into())
                })?;
                let profile = find_model_profile(&provider, &model);
                let eff = resolve_effective_model_config(&provider, profile, &model);
                let client = self
                    .build_fresh_client(&provider, profile, &model, &eff, Duration::from_secs(20))
                    .await?;
                let mut req = ModelRequest::new(
                    model.clone(),
                    "You are a connectivity probe. Reply briefly with OK.",
                    vec![ResponseItem::message(Role::User, "ping")],
                    Vec::new(),
                );
                req.max_output_tokens = Some(16);
                req.parallel_tool_calls = false;

                let cancel = CancellationToken::new();
                match client.generate(req, None, cancel).await {
                    Ok(resp) => {
                        let reply = resp
                            .items
                            .iter()
                            .find_map(ResponseItem::message_text)
                            .unwrap_or_else(|| "OK".to_string());
                        Ok(ProviderTestResult {
                            provider_id: provider.id,
                            provider_name: provider.name,
                            kind: provider.kind,
                            ok: true,
                            latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                            model_used: Some(model),
                            message: format!(
                                "connected (response: {})",
                                openo1_protocol::take_bytes_at_char_boundary(reply.trim(), 120)
                            ),
                        })
                    }
                    Err(err) => Ok(ProviderTestResult {
                        provider_id: provider.id,
                        provider_name: provider.name,
                        kind: provider.kind,
                        ok: false,
                        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                        model_used: Some(model),
                        message: err.to_string(),
                    }),
                }
            }
            ModelProviderKind::Search => {
                let api_key = self
                    .storage
                    .settings()
                    .resolve_provider_api_key(&provider.id)
                    .await?
                    .unwrap_or_default();
                let search = build_search_from_stored(&provider, api_key);
                let guard = SsrfGuard {
                    enforce_private_block: true,
                    block_daemon_loopback: true,
                    daemon_loopback_port,
                    allowed_domains: Vec::new(),
                    denied_domains: Vec::new(),
                };
                let query = SearchQuery {
                    query: "OpenO1 Rust".to_string(),
                    max_results: 1,
                    topic: None,
                    objective: None,
                    include_domains: Vec::new(),
                    exclude_domains: Vec::new(),
                };
                let cancel = CancellationToken::new();
                match search.search(&query, &guard, &cancel).await {
                    Ok(resp) => {
                        let empty = resp.results.is_empty();
                        let message = if empty {
                            format!(
                                "search provider '{}' 返回 0 条结果，可能是空响应或字段配置不匹配",
                                resp.provider
                            )
                        } else {
                            format!(
                                "search provider '{}' returned {} result(s)",
                                resp.provider,
                                resp.results.len()
                            )
                        };
                        Ok(ProviderTestResult {
                            provider_id: provider.id,
                            provider_name: provider.name,
                            kind: provider.kind,
                            ok: true,
                            latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                            model_used: None,
                            message,
                        })
                    }
                    Err(err) => Ok(ProviderTestResult {
                        provider_id: provider.id,
                        provider_name: provider.name,
                        kind: provider.kind,
                        ok: false,
                        latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                        model_used: None,
                        message: err.to_string(),
                    }),
                }
            }
            ModelProviderKind::ImageGen => {
                let url_valid = url::Url::parse(&provider.base_url).is_ok_and(|url|
                    matches!(url.scheme(), "http" | "https") && url.host_str().is_some());
                let default_model = resolve_provider_default_model(&provider);
                Ok(ProviderTestResult {
                    provider_id: provider.id,
                    provider_name: provider.name,
                    kind: provider.kind,
                    ok: url_valid && provider.enabled,
                    latency_ms: u64::try_from(started.elapsed().as_millis()).unwrap_or(0),
                    model_used: default_model,
                    message: if url_valid {
                        "image_gen provider configuration validated".to_string()
                    } else {
                        "invalid image provider URL".to_string()
                    },
                })
            }
        }
    }

    async fn get_or_build_client(
        &self,
        snapshot: &PoolSnapshot,
        provider: &ModelProviderView,
        profile: Option<&ModelProfileView>,
        model_id: &str,
        eff: &EffectiveModelConfig,
    ) -> RuntimeResult<Arc<dyn ModelClient>> {
        // Cache cells belong to one immutable snapshot. A cold client built
        // during reload can never overwrite the next generation's cache.
        let cell = snapshot
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((provider.id.clone(), model_id.to_owned()))
            .or_default()
            .clone();
        let client = cell
            .get_or_try_init(|| {
                self.build_fresh_client(provider, profile, model_id, eff, Duration::from_secs(180))
            })
            .await?;
        Ok(Arc::clone(client))
    }

    async fn build_fresh_client(
        &self,
        provider: &ModelProviderView,
        profile: Option<&ModelProfileView>,
        model_id: &str,
        eff: &EffectiveModelConfig,
        timeout: Duration,
    ) -> RuntimeResult<Arc<dyn ModelClient>> {
        let api_key = if eff.uses_override_api_key {
            self.storage
                .settings()
                .resolve_model_profile_api_key(&provider.id, model_id)
                .await?
                .unwrap_or_default()
        } else if eff.inherits_provider_api_key {
            self.storage
                .settings()
                .resolve_provider_api_key(&provider.id)
                .await?
                .unwrap_or_default()
        } else {
            String::new()
        };

        // A provider or profile edit might have committed before the pool was reloaded.
        // Do not pair a newly saved key with an older endpoint.
        let fresh_provider = self
            .storage
            .settings()
            .get_model_provider(&provider.id)
            .await?;
        if fresh_provider.as_ref() != Some(provider) {
            return Err(RuntimeError::Busy("模型供应商或模型配置已更新，请重试。".into()));
        }
        let fresh_profile = self
            .storage
            .settings()
            .get_model_profile(&provider.id, model_id)
            .await?;
        if fresh_profile.as_ref() != profile {
            return Err(RuntimeError::Busy("模型配置已更新，请重试。".into()));
        }

        let wire_api = match eff.dialect {
            ProviderDialect::OpenAiResponses => WireApi::Responses,
            ProviderDialect::DeepSeek | ProviderDialect::OpenAiCompatible => {
                WireApi::ChatCompletions
            }
        };

        let mut cfg = ProviderConfig::new(eff.base_url.clone(), api_key, model_id, wire_api)
            .with_dialect(eff.dialect)
            .with_vision(eff.supports_vision)
            .with_tool_role_images(eff.supports_tool_role_images)
            .with_artifact_loader(Arc::clone(&self.artifact_loader));
        cfg.auth_mode = eff.auth_mode;
        cfg.reasoning_replay_mode = eff.reasoning_replay_mode;
        cfg.temperature_policy = eff.temperature_policy;
        cfg.output_token_field = eff.output_token_field;
        cfg.supports_reasoning = eff.supports_reasoning;
        cfg.extra_headers = eff.extra_headers.clone();
        cfg.request_timeout = timeout;

        Ok(create_client(cfg)?)
    }

    async fn build_active_search_provider(
        &self,
        providers: &[ModelProviderView],
        providers_by_id: &HashMap<String, ModelProviderView>,
        bindings_by_role: &HashMap<String, ModelBinding>,
    ) -> Arc<dyn SearchProvider> {
        let mut chain: Vec<Arc<dyn SearchProvider>> = Vec::new();

        // 1. Explicit `search` role binding takes top precedence.
        if let Some(binding) = bindings_by_role.get(ROLE_SEARCH)
            && let Some(prov) = providers_by_id.get(&binding.provider_id)
            && prov.enabled
            && prov.kind == ModelProviderKind::Search
        {
            let key = self
                .storage
                .settings()
                .resolve_provider_api_key(&prov.id)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            chain.push(build_search_from_stored(prov, key));
        }

        // 2. Remaining enabled Search providers in creation order.
        for prov in providers {
            if !prov.enabled || prov.kind != ModelProviderKind::Search {
                continue;
            }
            if bindings_by_role
                .get(ROLE_SEARCH)
                .is_some_and(|b| b.provider_id == prov.id)
            {
                continue;
            }
            let key = self
                .storage
                .settings()
                .resolve_provider_api_key(&prov.id)
                .await
                .ok()
                .flatten()
                .unwrap_or_default();
            chain.push(build_search_from_stored(prov, key));
        }

        // 3. Env-keyed / self-hosted providers:
        //    TAVILY_API_KEY -> BRAVE_API_KEY -> EXA_API_KEY -> SEARXNG_BASE_URL -> KEENABLE_API_KEY.
        for cfg in SearchProviderConfig::env_keyed_configs() {
            chain.push(build_search_provider(cfg));
        }

        // 4. Zero-key public default chain: Keenable Public -> Exa Hosted MCP -> DuckDuckGoHtml.
        //    Controlled by `search_allow_public_fallback` setting (default true).
        let allow_public_fallback = self
            .storage
            .settings()
            .get_setting("search_allow_public_fallback")
            .await
            .ok()
            .flatten()
            .and_then(|e| e.value.as_bool())
            .unwrap_or(true);
        if allow_public_fallback {
            for cfg in SearchProviderConfig::zero_key_public_configs() {
                chain.push(build_search_provider(cfg));
            }
        }

        Arc::new(FallbackSearchProvider::with_cooldowns(
            chain,
            Arc::clone(&self.search_cooldowns),
        ))
    }
}

fn role_fallback_chain(role: &str) -> Vec<&str> {
    if role.starts_with("boost_") && role != ROLE_BOOST_DEFAULT {
        vec![role, ROLE_BOOST_DEFAULT, ROLE_WORK_STANDARD, ROLE_CHAT]
    } else if role == ROLE_BOOST_DEFAULT {
        vec![ROLE_BOOST_DEFAULT, ROLE_WORK_STANDARD, ROLE_CHAT]
    } else if role == ROLE_WORK_STANDARD {
        vec![ROLE_WORK_STANDARD, ROLE_CHAT]
    } else if role == ROLE_DREAM {
        vec![ROLE_DREAM, ROLE_CHAT, ROLE_WORK_STANDARD]
    } else if role == ROLE_VISION {
        vec![ROLE_VISION, ROLE_CHAT, ROLE_WORK_STANDARD]
    } else if role == ROLE_CHAT {
        vec![ROLE_CHAT, ROLE_WORK_STANDARD]
    } else {
        vec![role, ROLE_CHAT, ROLE_WORK_STANDARD]
    }
}

fn select_provider_and_model_detailed(
    snap: &PoolSnapshot,
    role: &str,
) -> (
    Option<(ModelProviderView, String, Option<ModelBinding>)>,
    ResolvedBindingInfo,
) {
    let mut primary_skip_reason: Option<&'static str> = None;
    for candidate_role in role_fallback_chain(role) {
        let Some(binding) = snap.bindings_by_role.get(candidate_role) else {
            continue;
        };
        let Some(prov) = snap.providers_by_id.get(&binding.provider_id) else {
            if candidate_role == role {
                primary_skip_reason = Some("binding_provider_missing");
            }
            continue;
        };
        if prov.kind != ModelProviderKind::Llm {
            if candidate_role == role {
                primary_skip_reason = Some("binding_provider_wrong_kind");
            }
            continue;
        }
        if !prov.enabled {
            if candidate_role == role {
                primary_skip_reason = Some("binding_provider_disabled");
            }
            continue;
        }
        let model = if binding.model_id.trim().is_empty() {
            let Some(id) = resolve_provider_default_model(prov) else {
                if candidate_role == role {
                    primary_skip_reason = Some("binding_provider_no_enabled_model");
                }
                continue;
            };
            id
        } else {
            binding.model_id.clone()
        };
        if find_model_profile(prov, &model).is_some_and(|pf| !pf.enabled) {
            if candidate_role == role {
                primary_skip_reason = Some("model_profile_disabled");
            }
            continue;
        }
        let source = if candidate_role == role {
            BindingSource::Explicit
        } else {
            BindingSource::FallbackRole
        };
        let reason = if candidate_role == role {
            None
        } else {
            Some(primary_skip_reason.unwrap_or("role_unbound").to_owned())
        };
        let info = ResolvedBindingInfo {
            role: role.to_owned(),
            source,
            resolved_role: Some(candidate_role.to_owned()),
            provider_id: Some(prov.id.clone()),
            provider_name: Some(prov.name.clone()),
            model_id: Some(model.clone()),
            reason,
        };
        return (Some((prov.clone(), model, Some(binding.clone()))), info);
    }

    // For `vision`, check effective per-model `supports_vision` across every enabled provider/model.
    if role == ROLE_VISION {
        for prov in snap
            .providers
            .iter()
            .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
        {
            let mut candidates: Vec<String> = Vec::new();
            if !prov.default_model.trim().is_empty() {
                candidates.push(prov.default_model.clone());
            }
            for m in &prov.models {
                if !m.trim().is_empty() && !candidates.iter().any(|c| c == m) {
                    candidates.push(m.clone());
                }
            }
            for pf in &prov.model_profiles {
                if !pf.model_id.trim().is_empty() && !candidates.iter().any(|c| c == &pf.model_id) {
                    candidates.push(pf.model_id.clone());
                }
            }
            for model_id in candidates {
                let eff = resolve_effective_model_config(
                    prov,
                    find_model_profile(prov, &model_id),
                    &model_id,
                );
                if eff.enabled && eff.supports_vision {
                    let info = ResolvedBindingInfo {
                        role: role.to_owned(),
                        source: BindingSource::AutoProvider,
                        resolved_role: None,
                        provider_id: Some(prov.id.clone()),
                        provider_name: Some(prov.name.clone()),
                        model_id: Some(model_id.clone()),
                        reason: Some(primary_skip_reason.unwrap_or("vision_auto_selected").to_owned()),
                    };
                    return (Some((prov.clone(), model_id, None)), info);
                }
            }
        }
    }

    // Single-provider zero-config fallback: first enabled LLM provider/model.
    for prov in snap
        .providers
        .iter()
        .filter(|p| p.enabled && p.kind == ModelProviderKind::Llm)
    {
        if let Some(model) = resolve_provider_default_model(prov) {
            let info = ResolvedBindingInfo {
                role: role.to_owned(),
                source: BindingSource::AutoProvider,
                resolved_role: None,
                provider_id: Some(prov.id.clone()),
                provider_name: Some(prov.name.clone()),
                model_id: Some(model.clone()),
                reason: Some(primary_skip_reason.unwrap_or("auto_first_enabled").to_owned()),
            };
            return (Some((prov.clone(), model, None)), info);
        }
    }

    let info = ResolvedBindingInfo {
        role: role.to_owned(),
        source: BindingSource::Unavailable,
        resolved_role: None,
        provider_id: None,
        provider_name: None,
        model_id: None,
        reason: Some(primary_skip_reason.unwrap_or("no_enabled_provider").to_owned()),
    };
    (None, info)
}

fn resolve_role_metadata(snap: &PoolSnapshot, role: &str) -> ResolvedBindingInfo {
    select_provider_and_model_detailed(snap, role).1
}

fn select_provider_and_model(
    snap: &PoolSnapshot,
    role: &str,
) -> RuntimeResult<(ModelProviderView, String, Option<ModelBinding>)> {
    select_provider_and_model_detailed(snap, role)
        .0
        .ok_or_else(|| {
            RuntimeError::ProviderNotConfigured(format!(
                "no enabled LLM provider configured for role '{role}'; add a provider via POST /v1/models/providers"
            ))
        })
}

fn resolve_provider_default_model(provider: &ModelProviderView) -> Option<String> {
    std::iter::once(&provider.default_model)
        .chain(&provider.models)
        .find(|id| !id.trim().is_empty() && find_model_profile(provider, id).is_none_or(|pf| pf.enabled))
        .cloned()
}

fn build_search_from_stored(
    provider: &ModelProviderView,
    api_key: String,
) -> Arc<dyn SearchProvider> {
    let base_url = if provider.base_url.trim().is_empty() {
        None
    } else {
        Some(provider.base_url.clone())
    };
    let config = match provider.dialect {
        StoredProviderDialect::Tavily => SearchProviderConfig::Tavily { api_key, base_url },
        StoredProviderDialect::Brave => SearchProviderConfig::Brave { api_key, base_url },
        StoredProviderDialect::Exa => SearchProviderConfig::Exa { api_key, base_url },
        StoredProviderDialect::Searxng => SearchProviderConfig::Searxng {
            base_url: base_url.unwrap_or_else(|| "http://127.0.0.1:8080".to_string()),
            api_key: if api_key.is_empty() {
                None
            } else {
                Some(api_key)
            },
            headers: provider.extra_headers.clone(),
        },
        StoredProviderDialect::Keenable => {
            let mode = provider
                .search_config
                .get("mode")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let disable_cards = provider
                .search_config
                .get("disable_cards")
                .and_then(|v| v.as_bool());
            SearchProviderConfig::Keenable {
                api_key: (!api_key.is_empty()).then_some(api_key),
                base_url,
                mode,
                disable_cards,
            }
        }
        StoredProviderDialect::CustomHttp
        | StoredProviderDialect::OpenAiCompatible
        | StoredProviderDialect::DeepSeek
        | StoredProviderDialect::OpenAiResponses => {
            let mut headers: BTreeMap<String, String> = provider.extra_headers.clone();
            let has_auth = has_any_header_case_insensitive(
                &headers,
                &["authorization", "x-api-key", "api-key", "x-subscription-token"],
            );
            if !api_key.is_empty() && !has_auth {
                headers.insert("Authorization".to_string(), format!("Bearer {api_key}"));
            }
            let method = provider
                .search_config
                .get("method")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let query_param = provider
                .search_config
                .get("query_param")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let results_field = provider
                .search_config
                .get("results_field")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            SearchProviderConfig::GenericHttp {
                name: provider.name.clone(),
                endpoint_url: provider.base_url.clone(),
                method,
                headers,
                query_param,
                results_field,
            }
        }
    };
    build_search_provider(config)
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_storage::UpsertModelProfile;
    use openo1_tools::{SearchCooldownKey, SearchQuery, SearchResponse};

    struct NamedSearch(&'static str, &'static str);

    #[async_trait::async_trait]
    impl SearchProvider for NamedSearch {
        fn provider_name(&self) -> &str {
            self.0
        }
        fn endpoint_host(&self) -> &str {
            self.1
        }
        async fn search(
            &self,
            req: &SearchQuery,
            _: &openo1_tools::SsrfGuard,
            _: &tokio_util::sync::CancellationToken,
        ) -> Result<SearchResponse, openo1_tools::ToolError> {
            Ok(SearchResponse {
                provider: self.0.to_string(),
                query: req.query.clone(),
                results: Vec::new(),
                fetched_at_ms: 0,
                fallback_attempts: Vec::new(),
            })
        }
    }

    #[test]
    fn effective_config_blocks_parent_secret_inheritance_on_url_change() {
        let provider = ModelProviderView {
            id: "p1".into(),
            name: "gw".into(),
            kind: ModelProviderKind::Llm,
            dialect: openo1_storage::StoredProviderDialect::OpenAiCompatible,
            auth_mode: AuthMode::Bearer,
            base_url: "https://parent.example/v1/chat/completions".into(),
            default_model: "m1".into(),
            models: vec!["m1".into(), "m2".into()],
            supports_vision: true,
            supports_reasoning: true,
            supports_tools: true,
            has_api_key: true,
            api_key_hint: Some("sk-...11".into()),
            extra_headers: BTreeMap::from([("x-parent".into(), "secret".into())]),
            search_config: serde_json::json!({}),
            enabled: true,
            model_profiles: Vec::new(),
            created_at_ms: 1,
            updated_at_ms: 1,
        };
        let profile = ModelProfileView {
            provider_id: "p1".into(),
            model_id: "m1".into(),
            display_name: None,
            override_base_url: Some("https://other.example/v1".into()),
            has_override_api_key: false,
            override_api_key_hint: None,
            override_extra_headers: None,
            auth_mode: Some(AuthMode::XApiKey),
            dialect_override: None,
            reasoning_replay_mode: ReasoningReplayMode::ToolHistory,
            temperature_policy: TemperaturePolicy::Always,
            output_token_field: OutputTokenField::MaxCompletionTokens,
            supports_vision: Some(false),
            supports_documents: Some(true),
            supports_reasoning: None,
            supports_tool_role_images: None,
            enabled: true,
            updated_at_ms: 2,
        };
        let eff = resolve_effective_model_config(&provider, Some(&profile), "m1");
        assert_eq!(eff.base_url, "https://other.example/v1");
        assert!(!eff.inherits_provider_api_key);
        assert!(eff.extra_headers.is_empty());
        assert_eq!(eff.auth_mode, AuthMode::XApiKey);
        assert_eq!(eff.reasoning_replay_mode, ReasoningReplayMode::ToolHistory);
        assert!(!eff.supports_vision);
        assert!(eff.supports_documents);

        let dyn_sp = DynamicSearchProvider::new(Arc::new(NamedSearch("keenable", "api.keenable.ai")));
        assert_eq!(dyn_sp.active_provider_name(), "keenable");
        assert_eq!(dyn_sp.active_endpoint_host(), "api.keenable.ai");
        dyn_sp.swap(Arc::new(NamedSearch("exa_mcp", "mcp.exa.ai")));
        assert_eq!(dyn_sp.active_provider_name(), "exa_mcp");
        assert_eq!(dyn_sp.active_endpoint_host(), "mcp.exa.ai");
    }

    #[tokio::test]
    async fn vision_selection_uses_model_profiles_and_cooldown_survives_reload()
    -> RuntimeResult<()> {
        let dir = tempfile::tempdir()?;
        let storage = openo1_storage::Storage::open_in_dir(dir.path())?;
        let provider = storage
            .settings()
            .upsert_model_provider(serde_json::from_value(serde_json::json!({
                "name": "mixed",
                "dialect": "open_ai_compatible",
                "base_url": "https://mixed.example/v1",
                "default_model": "text-m",
                "models": ["text-m", "disabled-v", "real-v"],
                "supports_vision": true
            }))?)
            .await?;
        storage
            .settings()
            .upsert_model_profile(
                &provider.id,
                "text-m",
                UpsertModelProfile {
                    supports_vision: Some(Some(false)),
                    ..Default::default()
                },
            )
            .await?;
        storage
            .settings()
            .upsert_model_profile(
                &provider.id,
                "disabled-v",
                UpsertModelProfile {
                    supports_vision: Some(Some(true)),
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await?;

        let pool = ModelPool::new(storage).await?;
        let key = SearchCooldownKey::new("keenable", "https://api.keenable.ai/v1/search", None);
        pool.search_cooldowns
            .record_rate_limit(key.clone(), Some(Duration::from_secs(90)));
        pool.reload().await?;
        assert!(pool.search_cooldowns.remaining(&key).is_some());

        let snap = pool.snapshot.read().await;
        let (selected_prov, selected_model, _) =
            select_provider_and_model(&snap, ROLE_VISION).expect("vision model must resolve");
        assert_eq!(selected_prov.id, provider.id);
        assert_eq!(selected_model, "real-v");
        Ok(())
    }

    #[tokio::test]
    async fn resolved_binding_infos_report_bidirectional_fallback_and_disabled_targets()
    -> RuntimeResult<()> {
        let dir = tempfile::tempdir()?;
        let storage = openo1_storage::Storage::open_in_dir(dir.path())?;
        let p_off = storage
            .settings()
            .upsert_model_provider(serde_json::from_value(serde_json::json!({
                "name": "off-gw",
                "dialect": "open_ai_compatible",
                "base_url": "https://off.example/v1",
                "default_model": "m-off",
                "models": ["m-off"],
                "enabled": false
            }))?)
            .await?;
        let p_on = storage
            .settings()
            .upsert_model_provider(serde_json::from_value(serde_json::json!({
                "name": "on-gw",
                "dialect": "open_ai_compatible",
                "base_url": "https://on.example/v1",
                "default_model": "m-on",
                "models": ["m-on", "m-disabled"],
                "enabled": true
            }))?)
            .await?;
        storage
            .settings()
            .upsert_model_profile(
                &p_on.id,
                "m-disabled",
                UpsertModelProfile {
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .await?;

        // chat bound to disabled provider, work_standard bound to active model -> chat falls back to work_standard.
        storage
            .settings()
            .put_model_bindings_batch(vec![
                openo1_storage::UpsertModelBinding {
                    role: ROLE_CHAT.into(),
                    provider_id: p_off.id.clone(),
                    model_id: "m-off".into(),
                    reasoning_effort: None,
                    temperature_bps: None,
                    max_output_tokens: None,
                },
                openo1_storage::UpsertModelBinding {
                    role: ROLE_WORK_STANDARD.into(),
                    provider_id: p_on.id.clone(),
                    model_id: "m-on".into(),
                    reasoning_effort: None,
                    temperature_bps: None,
                    max_output_tokens: None,
                },
            ])
            .await?;
        let pool = ModelPool::new(storage.clone()).await?;
        let infos = pool.resolved_binding_infos().await;
        let chat = infos.iter().find(|i| i.role == ROLE_CHAT).unwrap();
        assert_eq!(chat.source, BindingSource::FallbackRole);
        assert_eq!(chat.resolved_role.as_deref(), Some(ROLE_WORK_STANDARD));
        assert_eq!(chat.reason.as_deref(), Some("binding_provider_disabled"));
        assert_eq!(chat.model_id.as_deref(), Some("m-on"));
        let work = infos.iter().find(|i| i.role == ROLE_WORK_STANDARD).unwrap();
        assert_eq!(work.source, BindingSource::Explicit);
        assert_eq!(work.resolved_role.as_deref(), Some(ROLE_WORK_STANDARD));

        // Now chat bound to active model and work_standard bound to disabled model profile -> work falls back to chat.
        storage
            .settings()
            .put_model_bindings_batch(vec![
                openo1_storage::UpsertModelBinding {
                    role: ROLE_CHAT.into(),
                    provider_id: p_on.id.clone(),
                    model_id: "m-on".into(),
                    reasoning_effort: None,
                    temperature_bps: None,
                    max_output_tokens: None,
                },
                openo1_storage::UpsertModelBinding {
                    role: ROLE_WORK_STANDARD.into(),
                    provider_id: p_on.id.clone(),
                    model_id: "m-disabled".into(),
                    reasoning_effort: None,
                    temperature_bps: None,
                    max_output_tokens: None,
                },
            ])
            .await?;
        pool.reload().await?;
        let infos = pool.resolved_binding_infos().await;
        let work = infos.iter().find(|i| i.role == ROLE_WORK_STANDARD).unwrap();
        assert_eq!(work.source, BindingSource::FallbackRole);
        assert_eq!(work.resolved_role.as_deref(), Some(ROLE_CHAT));
        assert_eq!(work.reason.as_deref(), Some("model_profile_disabled"));
        Ok(())
    }
}
