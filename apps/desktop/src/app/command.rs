//! User commands, expressed as plain data.
//!
//! The view layer builds a `Command`; `ui::adapter` turns it into a blocking
//! job on a worker thread and hands the result back to `app::apply`. No Rune
//! type and no HTTP detail crosses this boundary.

use crate::api::dto::{
    CreateMemory, CreateProject, CreateProjectMemory, DreamConfig, EditNodeRequest,
    MemoryLayer, MemoryStatus, PatchThinkingThreadRequest, PutModelBindingsRequest, RecallRequest,
    ResolveApprovalRequest, ResumeWorkRequest, RevertNodeRequest, RollbackWorkRequest,
    StartWorkRequest, UpdateArtifactRequest, UpdateChat, UpdateMemoryPatch, UpdateProject,
    UpdateProjectMemory, UpsertModelProfile, UpsertModelProvider, WorkInjection,
    WorkerControlAction,
};

#[derive(Debug, Clone)]
pub enum Command {
    // ---- connection & system -------------------------------------------------------
    Connect,
    RefreshHealth,
    RefreshCapabilities,
    LoadLease,
    ResetEmergencyStop,

    // ---- projects & chats ----------------------------------------------------------
    LoadProjects {
        include_archived: bool,
    },
    CreateProject {
        req: CreateProject,
    },
    UpdateProject {
        project_id: String,
        req: UpdateProject,
    },
    DeleteProject {
        project_id: String,
    },
    LoadProjectMemories {
        project_id: String,
        include_inactive: bool,
    },
    CreateProjectMemory {
        project_id: String,
        req: CreateProjectMemory,
    },
    UpdateProjectMemory {
        project_id: String,
        memory_id: String,
        req: UpdateProjectMemory,
    },
    DeleteProjectMemory {
        project_id: String,
        memory_id: String,
        expected_version: u64,
    },
    LoadChats {
        project_id: Option<String>,
        include_archived: bool,
    },
    UpdateChat {
        chat_id: String,
        req: UpdateChat,
    },
    ForkChat {
        chat_id: String,
    },
    DeleteChat {
        chat_id: String,
    },
    /// Always targets the current selection. The adapter captures its identity.
    LoadNodeWindow(super::window::WindowRequest),
    LoadOutline {
        chat_id: String,
        branch_id: Option<String>,
    },
    LoadTree {
        chat_id: String,
        include_reverted: bool,
    },

    // ---- chat turn & tree mutations ------------------------------------------------
    Interrupt {
        chat_id: String,
        turn_id: String,
    },
    CompactChat {
        chat_id: String,
        expected_branch_id: Option<String>,
    },
    EditNode {
        chat_id: String,
        node_id: String,
        req: EditNodeRequest,
        idem: String,
    },
    RevertNode {
        chat_id: String,
        node_id: String,
        req: RevertNodeRequest,
        idem: String,
    },
    UndoRevert {
        chat_id: String,
        group_id: String,
    },
    ActivateBranch {
        chat_id: String,
        branch_id: String,
    },
    AddReaction {
        chat_id: String,
        node_id: String,
        emoji: String,
    },
    RemoveReaction {
        chat_id: String,
        node_id: String,
        emoji: String,
    },

    // ---- artifacts -----------------------------------------------------------------
    /// List artifacts saved to the library (cursor-paginated).
    LoadLibrary {
        reset: bool,
    },
    /// Rename or archive/restore a library artifact.
    UpdateArtifact {
        artifact_id: String,
        req: UpdateArtifactRequest,
    },
    /// Fetch an artifact's bytes so the UI can show an image preview.
    LoadArtifactImage {
        artifact_id: String,
    },
    /// Capture the local screen and attach it (platform capture, artifact upload).
    CaptureScreen,

    // ---- works, diff, rollback -----------------------------------------------------
    LoadWorks {
        project_id: Option<String>,
        parent_chat_id: Option<String>,
    },
    LoadWork {
        work_id: String,
    },
    StartWork {
        req: StartWorkRequest,
    },
    CancelWork {
        work_id: String,
    },
    PinWork {
        work_id: String,
        pinned: bool,
    },
    ResumeWork {
        work_id: String,
        req: ResumeWorkRequest,
    },
    InjectWork {
        work_id: String,
        req: WorkInjection,
    },
    ControlWorker {
        work_id: String,
        worker_id: String,
        action: WorkerControlAction,
    },
    LoadDiff {
        work_id: String,
    },
    RollbackWork {
        work_id: String,
        req: RollbackWorkRequest,
    },

    // ---- approvals & desktop control ----------------------------------------------
    LoadApprovals,
    ResolveApproval {
        approval_id: String,
        req: ResolveApprovalRequest,
        idem: String,
    },

    // ---- model pool ----------------------------------------------------------------
    LoadProviders,
    UpsertProvider {
        req: UpsertModelProvider,
    },
    DeleteProvider {
        id: String,
    },
    UpsertModelProfile {
        provider_id: String,
        model_id: String,
        req: UpsertModelProfile,
    },
    DeleteModelProfile {
        provider_id: String,
        model_id: String,
    },
    LoadSettings,
    SetSearchPublicFallback {
        enabled: bool,
    },
    TestProvider {
        id: String,
    },
    LoadBindings,
    PutBindings {
        req: PutModelBindingsRequest,
    },
    DeleteBinding {
        role: String,
    },

    // ---- memory center -------------------------------------------------------------
    LoadMemories {
        layer: Option<MemoryLayer>,
        status: Option<MemoryStatus>,
    },
    CreateMemory {
        req: CreateMemory,
    },
    UpdateMemory {
        id: String,
        patch: UpdateMemoryPatch,
    },
    DeleteMemory {
        id: String,
        expected_version: u64,
    },
    RestoreMemory {
        id: String,
    },
    Recall {
        req: RecallRequest,
    },
    LoadMesh,
    LoadThreads,
    LoadThreadEntries {
        thread_id: String,
    },
    PatchThread {
        id: String,
        req: PatchThinkingThreadRequest,
    },
    LoadDreamConfig,
    PutDreamConfig {
        config: DreamConfig,
    },
    TriggerDream {
        idem: String,
    },
    CancelDream,
    LoadDreamRuns,
}
