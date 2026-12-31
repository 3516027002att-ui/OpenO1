//! Frontend-agnostic OpenO1 domain runtime (`openo1-runtime`).
//!
//! Embeddable directly by both `openo1d` (`crates/daemon`) and `openo1-cli` (`crates/cli`):
//! - [`EventBus`]: hybrid durable SQLite `event_log(seq)` + bounded memory ring for streaming deltas.
//! - [`ModelPool`]: DPAPI-backed providers, role bindings, single-provider fallback, `ArtifactLoader`,
//!   and hot-swappable `SearchProvider`.
//! - [`ChatEngine`]: T1 Chat with 4-Zone Prefix-Cache Lock, Decision A tools + delegation guidance,
//!   non-destructive Session Tree mutations, and Decision C Subagent-to-Chat Work reporting.
//! - [`MemoryService`] & [`DreamEngine`]: Dual-Track 5-layer memory, CAS locking, CJK/Code recall,
//!   Memory Mesh, Thinking Threads, and B1 default silent Dream consolidation.
//! - [`WorkManager`]: concurrent `Standard`/`Boost`/`Workflow` Works with compile-time memory
//!   isolation, rehydratable multi-client approvals, CAS diff/rollback, and desktop emergency stop.

mod attachment_text;
pub mod chat_engine;
pub mod chat_tools;
pub mod dream;
pub mod error;
pub mod event_bus;
mod lifecycle;
pub mod memory_service;
pub mod model_pool;
pub mod interactions;
pub mod openui_service;
pub mod work_manager;

use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Weak;
use std::sync::atomic::AtomicU16;
use std::sync::atomic::Ordering;

use openo1_core::ApprovalBroker;
use openo1_heraclitus::WorkDiffSummary;
use openo1_heraclitus::WorkInjection;
use openo1_heraclitus::WorkRollbackOutcome;
use openo1_protocol::DesktopLeaseState;
use openo1_protocol::PendingApprovalView;
use openo1_protocol::ReviewDecision;
use openo1_protocol::WorkerControlAction;
use openo1_storage::ArtifactLibraryPage;
use openo1_storage::ArtifactLibraryQuery;
use openo1_storage::ArtifactMetadata;
use openo1_storage::Chat;
use openo1_storage::ChatNode;
use openo1_storage::ChatNodeWindow;
use openo1_storage::ChatOutlineItem;
use openo1_storage::ChatTreeView;
use openo1_storage::CreateChat;
use openo1_storage::CreateMemory;
use openo1_storage::CreateProject;
use openo1_storage::CreateProjectMemory;
use openo1_storage::CreateThinkingThread;
use openo1_storage::DreamConfig;
use openo1_storage::DreamRun;
use openo1_storage::DreamTriggerKind;
use openo1_storage::MemoryEntry;
use openo1_storage::MemoryLayer;
use openo1_storage::MemoryMeshEdge;
use openo1_storage::MemoryStatus;
use openo1_storage::ModelBinding;
use openo1_storage::ModelProfileView;
use openo1_storage::ModelProviderKind;
use openo1_storage::ModelProviderView;
use openo1_storage::NodeReaction;
use openo1_storage::Project;
use openo1_storage::ProjectMemory;
use openo1_storage::PutArtifactMeta;
use openo1_storage::RecallHit;
use openo1_storage::RecallRequest;
use openo1_storage::Storage;
use openo1_storage::StorageConfig;
use openo1_storage::ThinkingThread;
use openo1_storage::ThinkingThreadEntry;
use openo1_storage::ThinkingThreadStatus;
use openo1_storage::UpdateArtifactRequest;
use openo1_storage::UpdateChat;
use openo1_storage::UpdateMemoryPatch;
use openo1_storage::UpdateProject;
use openo1_storage::UpdateProjectMemory;
use openo1_storage::UpdateThinkingThread;
use openo1_storage::UpsertModelBinding;
use openo1_storage::UpsertModelProfile;
use openo1_storage::UpsertModelProvider;
use openo1_storage::WorkNotification;
use openo1_storage::WorkNotificationStatus;
use openo1_storage::WorkRecord;
use openo1_storage::WorkStatus;
use openo1_storage::WorkspaceMode;
use openo1_storage::WriteActor;
use openo1_tools::BinaryArtifactWriter;
use openo1_tools::CapabilityBundleConfig;
use openo1_tools::CapabilityRegistry;
use openo1_tools::CapabilityStatus;
use openo1_tools::DesktopLeaseManager;
use openo1_tools::RawOutputRecorder;
use openo1_tools::ResourceCoordinator;
use openo1_tools::ResourceCoordinatorStats;
use openo1_tools::SearchProvider;
use serde::Deserialize;
use serde::Serialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub use chat_engine::BranchNodeRequest;
pub use chat_engine::ChatContextStats;
pub use chat_engine::ChatEngine;
pub use chat_engine::ChatNodeMutationResult;
pub use chat_engine::ChatRevertResult;
pub use chat_engine::CompactChatResponse;
pub use chat_engine::DEFAULT_ZONE1_IDLE_REFRESH_MS;
pub use chat_engine::EditNodeRequest;
pub use chat_engine::RevertNodeRequest;
pub use chat_engine::SendMessageRequest;
pub use chat_engine::SendMessageResponse;
pub use chat_engine::UndoRevertResult;
pub use chat_engine::Zone1Snapshot;
pub use dream::DreamEngine;
pub use error::RuntimeError;
pub use error::RuntimeResult;
pub use event_bus::DEFAULT_EVENT_RING_CAPACITY;
pub use event_bus::EventBus;
pub use event_bus::EventFilter;
pub use event_bus::EventReplayBatch;
pub use event_bus::EventSubscription;
pub use memory_service::MemoryService;
pub use memory_service::SaveExplicitMemoryInput;
pub use memory_service::SaveExplicitMemoryOutcome;
pub use model_pool::BindingSource;
pub use model_pool::DynamicSearchProvider;
pub use model_pool::EffectiveModelConfig;
pub use model_pool::ModelPool;
pub use model_pool::ResolvedBindingInfo;
pub use model_pool::resolve_effective_model_config;
pub use model_pool::ProviderTestResult;
pub use model_pool::ROLE_BOOST_DEFAULT;
pub use model_pool::ROLE_CHAT;
pub use model_pool::ROLE_DREAM;
pub use model_pool::ROLE_IMAGE_GEN;
pub use model_pool::ROLE_SEARCH;
pub use model_pool::ROLE_VISION;
pub use model_pool::ROLE_WORK_STANDARD;
pub use model_pool::ResolvedModel;
pub use model_pool::StorageArtifactLoader;
pub use model_pool::StorageBinaryArtifactWriter;
pub use model_pool::StorageRawOutputRecorder;
pub use openui_service::OpenUiService;
pub use openui_service::PatchSourceInput;
pub use openui_service::PatchStateInput;
pub use openui_service::QueryRpcInput;
pub use openui_service::QueryRpcResponse;
pub use openui_service::SubmitEventInput;
pub use openui_service::SubmitEventResponse;
pub use openui_service::UiToolHandler;
pub use openui_service::UiToolRegistry;
pub use work_manager::ApprovalResolution;
pub use work_manager::ResumeWorkRequest;
pub use work_manager::RollbackWorkRequest;
pub use work_manager::StartWorkRequest;
pub use work_manager::WorkCompletionObserver;
pub use work_manager::WorkDispatchSpec;
pub use work_manager::WorkManager;
pub use work_manager::WorkReportEvent;

// ChatEngine owns WorkManager. Keep the built-in observer's return edge weak
// while preserving WorkManager's ownership of caller-supplied observers.
struct ChatCompletionObserver(Weak<ChatEngine>);

#[async_trait::async_trait]
impl WorkCompletionObserver for ChatCompletionObserver {
    async fn on_work_report(&self, report: WorkReportEvent) {
        if let Some(chat) = self.0.upgrade() {
            chat.on_work_report(report).await;
        }
    }
}

/// Configuration for initializing [`OpenO1Runtime`].
#[derive(Debug, Clone)]
pub struct RuntimeConfig {
    pub home_dir: PathBuf,
    pub event_ring_capacity: usize,
    pub zone1_idle_refresh_ms: u64,
    pub daemon_loopback_port: Option<u16>,
}

impl RuntimeConfig {
    pub fn in_dir(home_dir: impl AsRef<Path>) -> Self {
        Self {
            home_dir: home_dir.as_ref().to_path_buf(),
            event_ring_capacity: DEFAULT_EVENT_RING_CAPACITY,
            zone1_idle_refresh_ms: DEFAULT_ZONE1_IDLE_REFRESH_MS,
            daemon_loopback_port: None,
        }
    }

    pub fn default_local() -> Self {
        Self::in_dir(StorageConfig::default_home_dir())
    }
}

/// Summary returned by `GET /v1/health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeHealth {
    pub status: String,
    pub api_version: String,
    pub latest_event_seq: u64,
    pub active_works: usize,
    pub active_chats: usize,
    pub pending_approvals: usize,
    pub dream_running: bool,
    pub providers_configured: usize,
    pub desktop_lease: DesktopLeaseState,
}

/// Summary returned by `GET /v1/capabilities`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapabilitiesOverview {
    pub capabilities: Vec<CapabilityStatus>,
    pub resource_stats: ResourceCoordinatorStats,
    pub desktop_lease: DesktopLeaseState,
}

/// Unified frontend-agnostic OpenO1 domain kernel embeddable by `openo1d` and `openo1-cli`.
pub struct OpenO1Runtime {
    storage: Storage,
    event_bus: Arc<EventBus>,
    model_pool: Arc<ModelPool>,
    memory_service: Arc<MemoryService>,
    dream_engine: Arc<DreamEngine>,
    work_manager: Arc<WorkManager>,
    chat_engine: Arc<ChatEngine>,
    openui_service: Arc<OpenUiService>,
    capabilities: Arc<CapabilityRegistry>,
    approval_broker: Arc<ApprovalBroker>,
    daemon_loopback_port: Arc<AtomicU16>,
}

impl OpenO1Runtime {
    /// Initializes the complete OpenO1 domain runtime on top of an opened [`Storage`],
    /// executing startup crash recovery (marking interrupted Works `interrupted_resumable`,
    /// expiring stale approvals, and recovering orphaned Dream runs without touching disk).
    pub async fn initialize(storage: Storage, config: RuntimeConfig) -> RuntimeResult<Arc<Self>> {
        std::fs::create_dir_all(&config.home_dir)?;

        let daemon_loopback_port =
            Arc::new(AtomicU16::new(config.daemon_loopback_port.unwrap_or(0)));
        let event_bus = EventBus::new(storage.clone(), config.event_ring_capacity).await?;
        let model_pool = ModelPool::new(storage.clone()).await?;

        let coordinator = Arc::new(ResourceCoordinator::default());
        let search_provider: Arc<dyn SearchProvider> = model_pool.search_provider();
        let capabilities = Arc::new(CapabilityRegistry::build_default(CapabilityBundleConfig {
            search_provider: Some(search_provider),
            resource_coordinator: Some(coordinator),
            ..Default::default()
        }));

        let approval_broker = Arc::new(ApprovalBroker::new());
        let binary_artifact_writer: Arc<dyn BinaryArtifactWriter> =
            Arc::new(StorageBinaryArtifactWriter::new(storage.clone()));
        let raw_output_recorder: Arc<dyn RawOutputRecorder> =
            Arc::new(StorageRawOutputRecorder::new(storage.clone()));

        let memory_service = MemoryService::new(storage.clone(), Arc::clone(&event_bus));

        // WorkManager receives ONLY ProjectsRepo, WorksRepo, LibraryRepo & RecoveryRepo
        // (type-level memory isolation: zero access to MemoryRepo or ChatsRepo!).
        let work_manager = WorkManager::new(
            storage.projects().clone(),
            storage.works().clone(),
            storage.library().clone(),
            storage.recovery().clone(),
            Arc::clone(&binary_artifact_writer),
            Arc::clone(&model_pool),
            Arc::clone(&capabilities),
            Arc::clone(&approval_broker),
            Arc::clone(&event_bus),
            config.home_dir.clone(),
            Arc::clone(&daemon_loopback_port),
        );

        // Initialize the shared Work/workflow agent concurrency gate:
        // SQLite `work_max_concurrent_agents` -> desktop-display.json -> CPU default.
        let initial_concurrency = match storage
            .settings()
            .get_setting("work_max_concurrent_agents")
            .await
            .ok()
            .flatten()
        {
            Some(entry) => work_manager::permissions::parse_max_concurrent_agents_value(&entry.value)
                .ok()
                .flatten(),
            None => work_manager::permissions::load_device_preferences(&config.home_dir)
                .await
                .ok()
                .and_then(|prefs| prefs.work_max_concurrent_agents)
                .and_then(|n| {
                    openo1_heraclitus::dynamic_workflow::validate_max_concurrent_agents(u64::from(n))
                        .ok()
                }),
        };
        if let Some(limit) = initial_concurrency {
            work_manager.set_max_concurrent_agents(limit);
        }

        // Seed `library.storage_policy` from desktop-display.json only when SQLite has no
        // explicit entry yet, matching the single-source startup behavior of concurrency limit.
        if storage
            .settings()
            .get_setting(openo1_storage::SETTING_LIBRARY_STORAGE_POLICY)
            .await
            .ok()
            .flatten()
            .is_none()
            && let Some(policy) = work_manager::permissions::load_device_preferences(&config.home_dir)
                .await
                .ok()
                .and_then(|prefs| prefs.library_storage_policy)
        {
            let _ = storage.library().set_storage_policy(policy).await;
        }

        let dream_engine = DreamEngine::with_lifecycle(
            storage.clone(),
            Arc::clone(&model_pool),
            Arc::clone(&event_bus),
            Arc::clone(&work_manager.lifecycle),
        );
        let chat_engine = ChatEngine::new(
            storage.clone(),
            Arc::clone(&event_bus),
            Arc::clone(&model_pool),
            Arc::clone(&memory_service),
            Arc::clone(&dream_engine),
            Arc::clone(&work_manager),
            Arc::clone(&capabilities),
            Arc::clone(&approval_broker),
            binary_artifact_writer,
            raw_output_recorder,
            config.home_dir,
            Arc::clone(&daemon_loopback_port),
            config.zone1_idle_refresh_ms,
        );

        let openui_service = OpenUiService::new(storage.clone(), Arc::clone(&event_bus));
        openui_service.bind_chat_engine(Arc::downgrade(&chat_engine));
        work_manager
            .questions
            .set_openui_sink(Arc::clone(&openui_service) as Arc<dyn interactions::OpenUiPanelSink>);

        work_manager.set_completion_observer(Arc::new(ChatCompletionObserver(Arc::downgrade(
            &chat_engine,
        ))));
        let dream_weak = Arc::downgrade(&dream_engine);
        work_manager.set_activity_observer(Arc::new(move || {
            if let Some(dream) = dream_weak.upgrade() {
                dream.note_user_activity();
            }
        }));
        let wm_weak = Arc::downgrade(&work_manager);
        dream_engine.set_active_work_check(Arc::new(move || {
            wm_weak
                .upgrade()
                .is_some_and(|wm| wm.has_active_work())
        }));

        // Execute crash-safe startup recovery (never silently resumes disk-mutating Works).
        let _ = work_manager.recover_on_startup().await?;
        let _ = chat_engine.recover_on_startup().await?;
        let _ = dream_engine.recover_stale_runs().await?;

        Ok(Arc::new(Self {
            storage,
            event_bus,
            model_pool,
            memory_service,
            dream_engine,
            work_manager,
            chat_engine,
            openui_service,
            capabilities,
            approval_broker,
            daemon_loopback_port,
        }))
    }

    pub async fn open_in_dir(home_dir: impl AsRef<Path>) -> RuntimeResult<Arc<Self>> {
        let storage = Storage::open_in_dir(home_dir.as_ref())?;
        Self::initialize(storage, RuntimeConfig::in_dir(home_dir)).await
    }

    pub async fn open_default() -> RuntimeResult<Arc<Self>> {
        let storage = Storage::open_default()?;
        Self::initialize(storage, RuntimeConfig::default_local()).await
    }

    /// Updates the daemon's bound `127.0.0.1:<port>` (e.g. after binding `:0`) so `SsrfGuard`
    /// blocks outbound web/browser requests targeting `openo1d` itself.
    pub fn set_daemon_loopback_port(&self, port: u16) {
        self.daemon_loopback_port.store(port, Ordering::Relaxed);
    }

    pub fn daemon_loopback_port(&self) -> Option<u16> {
        let p = self.daemon_loopback_port.load(Ordering::Relaxed);
        if p == 0 { None } else { Some(p) }
    }

    /// Starts long-lived background services (currently the B1 silent `DreamEngine` scheduler).
    pub fn spawn_background_services(
        self: &Arc<Self>,
        shutdown: CancellationToken,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        vec![self.dream_engine.spawn_scheduler(shutdown)]
    }

    /// Reserve shutdown for an idle daemon. The caller must immediately signal
    /// HTTP drain on success and then run the normal shutdown sequence.
    pub fn prepare_idle_shutdown(&self) -> RuntimeResult<()> {
        self.work_manager.lifecycle.close_if_idle(&self.approval_broker)
    }

    /// Gracefully stops active Chat turns, active Works, Dream runs, capability resources, and SQLite.
    pub async fn shutdown(&self) -> RuntimeResult<()> {
        self.work_manager
            .lifecycle
            .shutdown(&self.storage, &self.approval_broker, &self.event_bus)
            .await
    }

    // -----------------------------------------------------------------------
    // Sub-Component Accessors
    // -----------------------------------------------------------------------

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    pub fn event_bus(&self) -> &Arc<EventBus> {
        &self.event_bus
    }

    pub fn model_pool(&self) -> &Arc<ModelPool> {
        &self.model_pool
    }

    pub fn chat_engine(&self) -> &Arc<ChatEngine> {
        &self.chat_engine
    }

    pub fn openui(&self) -> &Arc<OpenUiService> {
        &self.openui_service
    }

    pub fn memory_service(&self) -> &Arc<MemoryService> {
        &self.memory_service
    }

    pub fn dream_engine(&self) -> &Arc<DreamEngine> {
        &self.dream_engine
    }

    pub fn work_manager(&self) -> &Arc<WorkManager> {
        &self.work_manager
    }

    pub fn capabilities(&self) -> &Arc<CapabilityRegistry> {
        &self.capabilities
    }

    pub fn approval_broker(&self) -> &Arc<ApprovalBroker> {
        &self.approval_broker
    }

    pub fn desktop_lease_manager(&self) -> &Arc<DesktopLeaseManager> {
        self.work_manager.desktop_lease_manager()
    }

    // -----------------------------------------------------------------------
    // Health, Capabilities, Settings, Model Pool & Artifacts
    // -----------------------------------------------------------------------

    pub async fn health(&self) -> RuntimeHealth {
        RuntimeHealth {
            status: "ok".to_string(),
            api_version: "v1".to_string(),
            latest_event_seq: self.event_bus.latest_seq(),
            active_works: self.work_manager.active_work_count(),
            active_chats: self.chat_engine.active_chat_count(),
            pending_approvals: self.approval_broker.pending_count(),
            dream_running: self.dream_engine.is_running(),
            providers_configured: self.model_pool.configured_provider_count().await,
            desktop_lease: self.desktop_lease_state(),
        }
    }

    pub fn capability_statuses(&self) -> CapabilitiesOverview {
        CapabilitiesOverview {
            capabilities: self.capabilities.statuses(),
            resource_stats: self.capabilities.coordinator().stats(),
            desktop_lease: self.desktop_lease_state(),
        }
    }

    pub async fn list_settings(&self) -> RuntimeResult<BTreeMap<String, Value>> {
        Ok(self.storage.settings().list_settings().await?)
    }

    pub async fn put_settings(
        &self,
        entries: BTreeMap<String, Value>,
    ) -> RuntimeResult<BTreeMap<String, Value>> {
        let updated_limit = if let Some(val) = entries.get("work_max_concurrent_agents") {
            Some(work_manager::permissions::parse_max_concurrent_agents_value(val)?)
        } else {
            None
        };
        let reload_search = if let Some(val) = entries.get("search_allow_public_fallback") {
            if !val.is_boolean() && !val.is_null() {
                return Err(RuntimeError::InvalidArgument(
                    "search_allow_public_fallback must be a boolean or null".to_string(),
                ));
            }
            true
        } else {
            false
        };
        self.storage.settings().put_settings_batch(entries).await?;
        if let Some(limit_opt) = updated_limit {
            self.work_manager.set_max_concurrent_agents(
                limit_opt.unwrap_or_else(
                    openo1_heraclitus::dynamic_workflow::default_max_concurrent_agents,
                ),
            );
        }
        if reload_search {
            self.model_pool.reload().await?;
        }
        Ok(self.storage.settings().list_settings().await?)
    }

    pub async fn list_model_providers(
        &self,
        kind: Option<ModelProviderKind>,
    ) -> RuntimeResult<Vec<ModelProviderView>> {
        Ok(self.storage.settings().list_model_providers(kind).await?)
    }

    pub async fn upsert_model_provider(
        &self,
        input: UpsertModelProvider,
    ) -> RuntimeResult<ModelProviderView> {
        let saved = self.storage.settings().upsert_model_provider(input).await?;
        self.model_pool.reload().await?;
        Ok(saved)
    }

    pub async fn delete_model_provider(&self, id: &str) -> RuntimeResult<bool> {
        let deleted = self.storage.settings().delete_model_provider(id).await?;
        if deleted {
            self.model_pool.reload().await?;
        }
        Ok(deleted)
    }

    pub async fn upsert_model_profile(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpsertModelProfile,
    ) -> RuntimeResult<ModelProfileView> {
        let saved = self
            .storage
            .settings()
            .upsert_model_profile(provider_id, model_id, input)
            .await?;
        self.model_pool.reload().await?;
        Ok(saved)
    }

    pub async fn delete_model_profile(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> RuntimeResult<bool> {
        let deleted = self
            .storage
            .settings()
            .delete_model_profile(provider_id, model_id)
            .await?;
        if deleted {
            self.model_pool.reload().await?;
        }
        Ok(deleted)
    }

    pub async fn list_model_bindings(&self) -> RuntimeResult<Vec<ModelBinding>> {
        Ok(self.storage.settings().list_model_bindings().await?)
    }

    pub async fn resolved_model_bindings(&self) -> Vec<ResolvedBindingInfo> {
        self.model_pool.resolved_binding_infos().await
    }

    pub async fn put_model_bindings(
        &self,
        bindings: Vec<UpsertModelBinding>,
    ) -> RuntimeResult<Vec<ModelBinding>> {
        let saved = self
            .storage
            .settings()
            .put_model_bindings_batch(bindings)
            .await?;
        self.model_pool.reload().await?;
        Ok(saved)
    }

    pub async fn test_model_provider(&self, id: &str) -> RuntimeResult<ProviderTestResult> {
        self.model_pool
            .test_provider(id, self.daemon_loopback_port())
            .await
    }

    pub async fn put_artifact_bytes(
        &self,
        bytes: Vec<u8>,
        meta: PutArtifactMeta,
    ) -> RuntimeResult<ArtifactMetadata> {
        let (_, record) = self
            .storage
            .settings()
            .put_artifact_bytes(bytes, meta)
            .await?;
        Ok(record)
    }

    pub async fn get_artifact_meta(&self, artifact_id: &str) -> RuntimeResult<ArtifactMetadata> {
        self.storage
            .settings()
            .get_artifact_meta(artifact_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "artifact",
                id: artifact_id.to_string(),
            })
    }

    pub async fn list_library_artifacts(
        &self,
        query: ArtifactLibraryQuery,
    ) -> RuntimeResult<ArtifactLibraryPage> {
        Ok(self.storage.settings().list_library_artifacts(query).await?)
    }

    pub async fn update_artifact_meta(
        &self,
        artifact_id: &str,
        patch: UpdateArtifactRequest,
    ) -> RuntimeResult<ArtifactMetadata> {
        Ok(self
            .storage
            .settings()
            .update_artifact_meta(artifact_id, patch)
            .await?)
    }

    pub async fn open_artifact_read(
        &self,
        artifact_id: &str,
    ) -> RuntimeResult<(ArtifactMetadata, tokio::fs::File)> {
        let meta = self.get_artifact_meta(artifact_id).await?;
        let file = self
            .storage
            .artifacts()
            .open_read_async(artifact_id)
            .await?;
        Ok((meta, file))
    }

    // -----------------------------------------------------------------------
    // L1 Projects & Work-Isolated Project Memories
    // -----------------------------------------------------------------------

    pub async fn list_projects(&self, include_archived: bool) -> RuntimeResult<Vec<Project>> {
        Ok(self
            .storage
            .projects()
            .list_projects(include_archived)
            .await?)
    }

    pub async fn get_project(&self, id: &str) -> RuntimeResult<Project> {
        self.storage
            .projects()
            .get_project(id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound {
                entity: "project",
                id: id.to_string(),
            })
    }

    pub async fn create_project(&self, mut input: CreateProject) -> RuntimeResult<Project> {
        if input.workspace_mode == WorkspaceMode::ManagedSandbox
            && input
                .workspace_path
                .as_deref()
                .is_none_or(|p| p.trim().is_empty())
        {
            // Invalid Chat or Work metadata must not create a local directory.
            if input.project_kind == Some(openo1_storage::ProjectKind::Chat)
                || !input.instructions.is_empty()
                || input.name.trim().is_empty()
            {
                return Err(RuntimeError::InvalidArgument(
                    "托管工作目录需要有效的 Work 项目名称，项目指令请写入 AGENTS.md。".into(),
                ));
            }
            let id = input
                .id
                .take()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| format!("proj_{}", uuid::Uuid::new_v4().simple()));
            let sandbox_dir = self.work_manager.managed_directory(&id, None, true)?;
            input.id = Some(id);
            input.workspace_path = Some(sandbox_dir.to_string_lossy().into_owned());
        }
        Ok(self.storage.projects().create_project(input).await?)
    }

    pub async fn update_project(&self, id: &str, patch: UpdateProject) -> RuntimeResult<Project> {
        Ok(self.storage.projects().update_project(id, patch).await?)
    }

    pub async fn delete_project(&self, id: &str) -> RuntimeResult<bool> {
        Ok(self.storage.projects().delete_project(id).await?)
    }

    pub async fn list_project_memories(
        &self,
        project_id: &str,
        include_inactive: bool,
    ) -> RuntimeResult<Vec<ProjectMemory>> {
        Ok(self
            .storage
            .projects()
            .list_project_memories(project_id, include_inactive)
            .await?)
    }

    pub async fn create_project_memory(
        &self,
        input: CreateProjectMemory,
    ) -> RuntimeResult<ProjectMemory> {
        Ok(self.storage.projects().create_project_memory(input).await?)
    }

    pub async fn update_project_memory(
        &self,
        id: &str,
        patch: UpdateProjectMemory,
    ) -> RuntimeResult<ProjectMemory> {
        Ok(self
            .storage
            .projects()
            .update_project_memory_cas(id, WriteActor::User, patch)
            .await?)
    }

    pub async fn delete_project_memory(
        &self,
        id: &str,
        expected_version: u64,
    ) -> RuntimeResult<()> {
        Ok(self
            .storage
            .projects()
            .delete_project_memory_cas(id, expected_version, WriteActor::User)
            .await?)
    }

    // -----------------------------------------------------------------------
    // L2 Chats & Session Tree
    // -----------------------------------------------------------------------

    pub async fn list_chats(
        &self,
        project_id: Option<&str>,
        include_archived: bool,
        limit: usize,
    ) -> RuntimeResult<Vec<Chat>> {
        self.chat_engine
            .list_chats(project_id, include_archived, limit)
            .await
    }

    pub async fn get_chat(&self, chat_id: &str) -> RuntimeResult<Chat> {
        self.chat_engine.get_chat(chat_id).await
    }

    pub async fn create_chat(&self, input: CreateChat) -> RuntimeResult<Chat> {
        self.chat_engine.create_chat(input).await
    }

    pub async fn fork_chat(&self, chat_id: &str) -> RuntimeResult<Chat> {
        self.chat_engine.fork_chat(chat_id).await
    }

    pub async fn update_chat(&self, chat_id: &str, patch: UpdateChat) -> RuntimeResult<Chat> {
        self.chat_engine.update_chat(chat_id, patch).await
    }

    pub async fn delete_chat(&self, chat_id: &str) -> RuntimeResult<bool> {
        self.chat_engine.delete_chat(chat_id).await
    }

    pub async fn get_chat_tree(
        &self,
        chat_id: &str,
        include_reverted: bool,
    ) -> RuntimeResult<ChatTreeView> {
        self.chat_engine
            .get_chat_tree(chat_id, include_reverted)
            .await
    }

    pub async fn get_chat_outline(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> RuntimeResult<Vec<ChatOutlineItem>> {
        self.chat_engine.get_chat_outline(chat_id, branch_id).await
    }

    pub async fn get_chat_nodes(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
        before_depth: Option<u32>,
        after_depth: Option<u32>,
        limit: usize,
    ) -> RuntimeResult<ChatNodeWindow> {
        self.chat_engine
            .get_chat_nodes(chat_id, branch_id, before_depth, after_depth, limit)
            .await
    }

    pub async fn send_message(
        &self,
        chat_id: &str,
        req: SendMessageRequest,
    ) -> RuntimeResult<SendMessageResponse> {
        self.chat_engine.send_message(chat_id, req).await
    }

    pub async fn wait_for_chat_turn(&self, chat_id: &str) -> RuntimeResult<Option<ChatNode>> {
        self.chat_engine.wait_for_turn(chat_id).await
    }

    pub async fn edit_node(
        &self,
        chat_id: &str,
        node_id: &str,
        req: EditNodeRequest,
    ) -> RuntimeResult<ChatNodeMutationResult> {
        self.chat_engine.edit_node(chat_id, node_id, req).await
    }

    pub async fn branch_node(
        &self,
        chat_id: &str,
        node_id: &str,
        req: BranchNodeRequest,
    ) -> RuntimeResult<ChatNodeMutationResult> {
        self.chat_engine.branch_node(chat_id, node_id, req).await
    }

    pub async fn revert_node(
        &self,
        chat_id: &str,
        node_id: &str,
        req: RevertNodeRequest,
    ) -> RuntimeResult<ChatRevertResult> {
        self.chat_engine.revert_node(chat_id, node_id, req).await
    }

    pub async fn undo_revert(
        &self,
        chat_id: &str,
        revert_group_id: &str,
    ) -> RuntimeResult<UndoRevertResult> {
        self.chat_engine.undo_revert(chat_id, revert_group_id).await
    }

    pub async fn activate_branch(&self, chat_id: &str, branch_id: &str) -> RuntimeResult<Chat> {
        self.chat_engine.activate_branch(chat_id, branch_id).await
    }

    pub async fn interrupt_chat(&self, chat_id: &str) -> RuntimeResult<bool> {
        self.chat_engine.interrupt(chat_id).await
    }

    pub async fn add_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: String,
        actor: String,
    ) -> RuntimeResult<Vec<NodeReaction>> {
        self.chat_engine
            .add_reaction(chat_id, node_id, emoji, actor)
            .await
    }

    pub async fn remove_reaction(
        &self,
        chat_id: &str,
        node_id: &str,
        emoji: &str,
        actor: &str,
    ) -> RuntimeResult<Vec<NodeReaction>> {
        self.chat_engine
            .remove_reaction(chat_id, node_id, emoji, actor)
            .await
    }

    pub async fn refresh_chat_memory_snapshot(
        &self,
        chat_id: &str,
    ) -> RuntimeResult<Zone1Snapshot> {
        self.chat_engine.refresh_memory_snapshot(chat_id).await
    }

    pub async fn active_chat_branch_usage(
        &self,
        chat_id: &str,
    ) -> RuntimeResult<Option<openo1_protocol::TokenUsage>> {
        self.chat_engine.active_branch_usage(chat_id).await
    }

    pub async fn chat_context_stats(
        &self,
        chat_id: &str,
    ) -> RuntimeResult<ChatContextStats> {
        self.chat_engine.context_stats(chat_id).await
    }

    pub async fn compact_chat(
        &self,
        chat_id: &str,
        expected_branch_id: Option<&str>,
    ) -> RuntimeResult<CompactChatResponse> {
        self.chat_engine
            .compact_chat(chat_id, expected_branch_id)
            .await
    }

    pub fn set_chat_typing_state(&self, chat_id: &str, typing: bool) {
        self.chat_engine.set_typing_state(chat_id, typing);
    }

    pub async fn list_chat_work_notifications(
        &self,
        chat_id: &str,
        status: Option<WorkNotificationStatus>,
        limit: usize,
    ) -> RuntimeResult<Vec<WorkNotification>> {
        self.chat_engine
            .list_work_notifications(chat_id, status, limit)
            .await
    }

    // -----------------------------------------------------------------------
    // Personal Memory, Mesh, Thinking Threads & Dream Engine
    // -----------------------------------------------------------------------

    pub async fn list_memories(
        &self,
        layer: Option<MemoryLayer>,
        status: Option<MemoryStatus>,
    ) -> RuntimeResult<Vec<MemoryEntry>> {
        self.memory_service.list_memories(layer, status).await
    }

    pub async fn create_memory(&self, input: CreateMemory) -> RuntimeResult<MemoryEntry> {
        self.memory_service.create_memory_user(input).await
    }

    pub async fn update_memory(
        &self,
        id: &str,
        patch: UpdateMemoryPatch,
    ) -> RuntimeResult<MemoryEntry> {
        self.memory_service.update_memory_user(id, patch).await
    }

    pub async fn delete_memory(&self, id: &str, expected_version: u64) -> RuntimeResult<()> {
        self.memory_service
            .delete_memory_user(id, expected_version)
            .await
    }

    pub async fn restore_memory(&self, id: &str) -> RuntimeResult<MemoryEntry> {
        self.memory_service.restore_memory(id).await
    }

    pub async fn recall_memories(&self, req: RecallRequest) -> RuntimeResult<Vec<RecallHit>> {
        self.memory_service.recall(req).await
    }

    pub async fn list_memory_mesh(
        &self,
        node_id: Option<&str>,
        limit: usize,
    ) -> RuntimeResult<Vec<MemoryMeshEdge>> {
        self.memory_service.list_mesh_edges(node_id, limit).await
    }

    pub async fn list_thinking_threads(
        &self,
        status: Option<ThinkingThreadStatus>,
    ) -> RuntimeResult<Vec<ThinkingThread>> {
        self.memory_service.list_thinking_threads(status).await
    }

    pub async fn create_thinking_thread(
        &self,
        input: CreateThinkingThread,
    ) -> RuntimeResult<ThinkingThread> {
        self.memory_service.create_thinking_thread(input).await
    }

    pub async fn update_thinking_thread(
        &self,
        id: &str,
        patch: UpdateThinkingThread,
    ) -> RuntimeResult<ThinkingThread> {
        self.memory_service
            .update_thinking_thread_user(id, patch)
            .await
    }

    pub async fn list_thinking_thread_entries(
        &self,
        thread_id: &str,
        limit: usize,
    ) -> RuntimeResult<Vec<ThinkingThreadEntry>> {
        self.memory_service
            .list_thinking_entries(thread_id, limit)
            .await
    }

    pub async fn get_dream_config(&self) -> RuntimeResult<DreamConfig> {
        self.dream_engine.get_config().await
    }

    pub async fn put_dream_config(&self, cfg: DreamConfig) -> RuntimeResult<DreamConfig> {
        self.dream_engine.put_config(cfg).await
    }

    pub async fn trigger_dream(&self, trigger: DreamTriggerKind) -> RuntimeResult<DreamRun> {
        self.dream_engine.trigger(trigger).await
    }

    pub async fn cancel_dream(&self) -> RuntimeResult<bool> {
        Ok(self.dream_engine.cancel())
    }

    pub async fn list_dream_runs(&self, limit: usize) -> RuntimeResult<Vec<DreamRun>> {
        self.dream_engine.list_runs(limit).await
    }

    // -----------------------------------------------------------------------
    // Concurrent Works, Approvals & Desktop Emergency Stop
    // -----------------------------------------------------------------------

    pub async fn list_works(
        &self,
        project_id: Option<&str>,
        parent_chat_id: Option<&str>,
        status: Option<WorkStatus>,
        limit: usize,
    ) -> RuntimeResult<Vec<WorkRecord>> {
        self.work_manager
            .list_works(project_id, parent_chat_id, status, limit)
            .await
    }

    pub async fn get_work(&self, work_id: &str) -> RuntimeResult<WorkRecord> {
        self.work_manager.get_work(work_id).await
    }

    pub async fn create_work(&self, mut req: StartWorkRequest) -> RuntimeResult<WorkRecord> {
        work_manager::require_available_tier(req.execution_tier)?;
        // Only explicit client requests resolve IDs from storage. Chat delegation
        // can reuse a subset of its own verified turn snapshot, never fetch blobs.
        if let Some(spec) = &mut req.dispatch_spec {
            let files = attachment_text::load(&self.storage, &spec.artifact_ids).await?;
            if !files.is_empty() {
                if !spec.context_brief.is_empty() { spec.context_brief.push_str("\n\n"); }
                spec.context_brief.push_str(&files);
            }
        }
        self.work_manager.create_work(req).await
    }

    pub async fn wait_for_work(&self, work_id: &str) -> RuntimeResult<WorkRecord> {
        self.work_manager.wait_for_work(work_id).await
    }

    pub async fn cancel_work(&self, work_id: &str) -> RuntimeResult<WorkRecord> {
        self.work_manager.cancel_work(work_id).await
    }

    pub async fn resume_work(
        &self,
        work_id: &str,
        req: ResumeWorkRequest,
    ) -> RuntimeResult<WorkRecord> {
        self.work_manager.resume_work(work_id, req).await
    }

    pub async fn inject_work(&self, work_id: &str, mut injection: WorkInjection) -> RuntimeResult<()> {
        let files = attachment_text::load(&self.storage, &injection.artifact_ids).await?;
        if !files.is_empty() {
            if !injection.message.is_empty() { injection.message.push_str("\n\n"); }
            injection.message.push_str(&files);
        }
        self.work_manager.inject_work(work_id, injection).await
    }

    pub async fn control_worker(
        &self,
        work_id: &str,
        worker_id: String,
        action: WorkerControlAction,
    ) -> RuntimeResult<()> {
        self.work_manager
            .control_worker(work_id, worker_id, action)
            .await
    }

    pub async fn get_work_diff(&self, work_id: &str) -> RuntimeResult<WorkDiffSummary> {
        self.work_manager.get_work_diff(work_id).await
    }

    pub async fn rollback_work(
        &self,
        work_id: &str,
        req: RollbackWorkRequest,
    ) -> RuntimeResult<WorkRollbackOutcome> {
        self.work_manager.rollback_work(work_id, req).await
    }

    pub async fn list_pending_approvals(
        &self,
        work_id: Option<&str>,
        chat_id: Option<&str>,
    ) -> RuntimeResult<Vec<PendingApprovalView>> {
        self.work_manager
            .list_pending_approvals(work_id, chat_id)
            .await
    }

    pub async fn resolve_approval(
        &self,
        approval_id: &str,
        decision: ReviewDecision,
        resolved_by: Option<String>,
    ) -> RuntimeResult<ApprovalResolution> {
        self.work_manager
            .resolve_approval(approval_id, decision, resolved_by)
            .await
    }

    pub fn desktop_lease_state(&self) -> DesktopLeaseState {
        self.work_manager.desktop_lease_state()
    }

    pub async fn emergency_stop(&self, reason: String) -> DesktopLeaseState {
        self.work_manager.emergency_stop(reason).await
    }

    pub fn reset_emergency_stop(&self, expected_stop_id: &str) -> Option<DesktopLeaseState> {
        self.work_manager.reset_emergency_stop(expected_stop_id)
    }

    // -----------------------------------------------------------------------
    // Unified EventBus (SSE Replay + Live Stream)
    // -----------------------------------------------------------------------

    pub fn latest_event_seq(&self) -> u64 {
        self.event_bus.latest_seq()
    }

    pub fn subscribe_events(&self, filter: EventFilter) -> EventSubscription {
        self.event_bus.subscribe(filter)
    }

    pub async fn replay_events(
        &self,
        since_seq: u64,
        filter: EventFilter,
    ) -> RuntimeResult<EventReplayBatch> {
        self.event_bus.replay_since(since_seq, filter).await
    }

    pub async fn open_event_stream(
        &self,
        since_seq: Option<u64>,
        filter: EventFilter,
    ) -> RuntimeResult<(EventReplayBatch, EventSubscription)> {
        self.event_bus.open_stream(since_seq, filter).await
    }

    // -----------------------------------------------------------------------
    // Schema v12: Library Entries, External Refs, Recovery & GC Facades
    // -----------------------------------------------------------------------

    pub async fn continue_interrupted_turn(
        &self,
        chat_id: &str,
        turn_id: &str,
    ) -> RuntimeResult<SendMessageResponse> {
        self.chat_engine
            .continue_interrupted_turn(chat_id, turn_id)
            .await
    }

    pub async fn latest_interrupted_turn(
        &self,
        chat_id: &str,
        branch_id: Option<&str>,
    ) -> RuntimeResult<Option<openo1_storage::ChatTurnRecord>> {
        Ok(self
            .storage
            .recovery()
            .latest_interrupted_turn(chat_id, branch_id)
            .await?)
    }

    pub async fn list_library_entries(
        &self,
        query: openo1_storage::LibraryEntryQuery,
    ) -> RuntimeResult<openo1_storage::LibraryEntryPage> {
        Ok(self.storage.library().list_library_entries(query).await?)
    }

    pub async fn update_library_entry(
        &self,
        entry_id: &str,
        patch: openo1_storage::UpdateLibraryEntryRequest,
    ) -> RuntimeResult<openo1_storage::LibraryEntry> {
        Ok(self
            .storage
            .library()
            .update_library_entry(entry_id, patch)
            .await?)
    }

    pub async fn pin_library_entry_fallback(
        &self,
        entry_id: &str,
    ) -> RuntimeResult<openo1_storage::LibraryEntry> {
        Ok(self
            .storage
            .library()
            .pin_library_entry_fallback(self.storage.settings(), entry_id)
            .await?)
    }

    pub async fn delete_library_entry_permanent(
        &self,
        entry_id: &str,
    ) -> RuntimeResult<openo1_storage::GcReport> {
        Ok(self
            .storage
            .library()
            .delete_library_entry_permanent(entry_id)
            .await?)
    }

    pub async fn register_external_ref(
        &self,
        input: openo1_storage::RegisterExternalRefInput,
    ) -> RuntimeResult<(
        openo1_storage::ExternalFileRef,
        Option<openo1_storage::LibraryEntry>,
        bool,
    )> {
        Ok(self.storage.library().register_external_ref(input).await?)
    }

    pub async fn verify_external_ref(
        &self,
        ref_id: &str,
        project_root: Option<PathBuf>,
    ) -> RuntimeResult<openo1_storage::ExternalRefLocateResponse> {
        Ok(self
            .storage
            .library()
            .verify_external_ref(ref_id, project_root)
            .await?)
    }

    pub async fn relocate_external_ref_manual(
        &self,
        ref_id: &str,
        new_path: &str,
    ) -> RuntimeResult<openo1_storage::ExternalFileRef> {
        Ok(self
            .storage
            .library()
            .relocate_external_ref_manual(ref_id, new_path)
            .await?)
    }

    pub async fn get_library_storage_policy(
        &self,
    ) -> RuntimeResult<openo1_storage::StoragePolicy> {
        Ok(self.storage.library().get_storage_policy().await?)
    }

    pub async fn set_library_storage_policy(
        &self,
        policy: openo1_storage::StoragePolicy,
    ) -> RuntimeResult<openo1_storage::StoragePolicy> {
        Ok(self.storage.library().set_storage_policy(policy).await?)
    }

    pub async fn library_storage_usage(
        &self,
    ) -> RuntimeResult<openo1_storage::LibraryStorageUsage> {
        Ok(self.storage.library().storage_usage().await?)
    }

    pub async fn run_artifact_gc(&self) -> RuntimeResult<openo1_storage::GcReport> {
        Ok(self.storage.library().reconcile_and_gc_artifacts().await?)
    }

    pub async fn upsert_composer_draft(
        &self,
        draft: openo1_storage::ComposerDraft,
    ) -> RuntimeResult<openo1_storage::ComposerDraft> {
        Ok(self
            .storage
            .recovery()
            .upsert_composer_draft(draft)
            .await?)
    }

    pub async fn list_composer_drafts(&self) -> RuntimeResult<Vec<openo1_storage::ComposerDraft>> {
        Ok(self.storage.recovery().list_composer_drafts().await?)
    }

    pub async fn delete_composer_draft(&self, draft_key: &str) -> RuntimeResult<bool> {
        Ok(self
            .storage
            .recovery()
            .delete_composer_draft(draft_key)
            .await?)
    }

    pub async fn list_work_attachments(
        &self,
        work_id: &str,
    ) -> RuntimeResult<Vec<openo1_storage::WorkAttachmentRecord>> {
        Ok(self
            .storage
            .recovery()
            .list_work_attachments(work_id)
            .await?)
    }

    pub async fn list_work_injections(
        &self,
        work_id: &str,
    ) -> RuntimeResult<Vec<openo1_storage::WorkInjectionRecord>> {
        Ok(self
            .storage
            .recovery()
            .list_work_injections(work_id)
            .await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_core::{ModelResponse, ScriptedMockModelClient};
    use openo1_protocol::{EventMsg, ResponseItem, Role};
    use openo1_storage::{WorkCallbackPolicy, WorkNotificationKind};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    async fn work_reports_reach_chat_without_retaining_the_runtime() -> RuntimeResult<()> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let chat_engine = Arc::downgrade(runtime.chat_engine());
        let work_manager = Arc::downgrade(runtime.work_manager());
        let event_bus = Arc::downgrade(runtime.event_bus());

        let model = Arc::new(ScriptedMockModelClient::new());
        model
            .push_response(ModelResponse {
                items: vec![ResponseItem::message(Role::Assistant, "done")],
                usage: Default::default(),
            })
            .await;
        runtime
            .model_pool()
            .set_override_client(model, "mock", false);
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let mut events = runtime.subscribe_events(EventFilter::default());
        let work = runtime
            .create_work(StartWorkRequest {
                parent_chat_id: Some(chat.id.clone()),
                prompt: "Reply with done".into(),
                callback_policy: WorkCallbackPolicy::SilentInbox,
                ..Default::default()
            })
            .await?;

        // The Work slot is released before the parent notification is delivered.
        timeout(Duration::from_secs(10), async {
            while let Some(envelope) = events.recv().await {
                if let EventMsg::WorkNotification { work_id, .. } = envelope.event {
                    assert_eq!(work_id, work.id);
                    return;
                }
            }
            panic!("event stream closed before the Work report");
        })
        .await
        .expect("Work completion did not reach the parent chat");
        drop(events);
        let inbox = runtime
            .list_chat_work_notifications(&chat.id, None, 2)
            .await?;
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0].work_id, work.id);
        assert_eq!(inbox[0].kind, WorkNotificationKind::Completed);

        runtime.shutdown().await?;
        drop(runtime);
        assert!(chat_engine.upgrade().is_none());
        assert!(work_manager.upgrade().is_none());
        assert!(event_bus.upgrade().is_none());
        home.close()?;
        Ok(())
    }

    #[tokio::test]
    async fn work_max_concurrent_agents_setting_validates_and_hot_updates_gate() -> RuntimeResult<()>
    {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let gate = runtime.work_manager().concurrency_gate();

        for bad in [
            serde_json::json!(0),
            serde_json::json!(257),
            serde_json::json!(-1),
            serde_json::json!(3.5),
            serde_json::json!("8"),
            serde_json::json!(true),
        ] {
            let mut map = BTreeMap::new();
            map.insert("work_max_concurrent_agents".to_owned(), bad.clone());
            let err = runtime.put_settings(map).await.expect_err("must reject invalid value");
            assert_eq!(err.http_status(), 400, "expected 400 for {bad}, got {err:?}");
        }

        let mut set8 = BTreeMap::new();
        set8.insert("work_max_concurrent_agents".to_owned(), serde_json::json!(8));
        let updated = runtime.put_settings(set8).await?;
        assert_eq!(updated.get("work_max_concurrent_agents"), Some(&serde_json::json!(8)));
        assert_eq!(gate.limit(), 8);
        assert_eq!(runtime.work_manager().max_concurrent_agents(), 8);

        let mut reset = BTreeMap::new();
        reset.insert("work_max_concurrent_agents".to_owned(), serde_json::Value::Null);
        let cleared = runtime.put_settings(reset).await?;
        assert_eq!(cleared.get("work_max_concurrent_agents"), Some(&serde_json::Value::Null));
        assert_eq!(
            gate.limit(),
            openo1_heraclitus::dynamic_workflow::default_max_concurrent_agents()
        );

        runtime.shutdown().await?;
        drop(runtime);
        // Re-initializing keeps SQLite's explicit null (CPU default), not stale fallback.
        let runtime2 = OpenO1Runtime::open_in_dir(home.path()).await?;
        assert_eq!(
            runtime2.work_manager().max_concurrent_agents(),
            openo1_heraclitus::dynamic_workflow::default_max_concurrent_agents()
        );
        runtime2.shutdown().await?;
        drop(runtime2);
        home.close()?;
        Ok(())
    }
}
