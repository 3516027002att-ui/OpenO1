use openo1_core::ModelError;
use openo1_heraclitus::LeaseError;
use openo1_heraclitus::ResumeError;
use openo1_heraclitus::RollbackConflict;
use openo1_heraclitus::StoreError;
use openo1_heraclitus::WorkControlError;
use openo1_heraclitus::WorkRollbackOutcome;
use openo1_heraclitus::WorkRollbackPartial;
use openo1_storage::StorageError;
use serde_json::Value;
use serde_json::json;
use thiserror::Error;

/// Unified domain error for `openo1-runtime` with deterministic HTTP status & API error codes.
#[derive(Debug, Error)]
pub enum RuntimeError {
    #[error("not found: {entity} '{id}'")]
    NotFound { entity: &'static str, id: String },

    #[error("invalid argument: {0}")]
    InvalidArgument(String),

    #[error("Pro 已锁定。请使用 Standard 或 Boost 新建任务。")]
    WorkTierLocked,

    #[error("conflict on {entity} '{id}': {reason}")]
    Conflict {
        code: &'static str,
        entity: &'static str,
        id: String,
        reason: String,
        details: Value,
    },

    #[error("rollback conflict on work '{work_id}': {} file(s) modified externally", conflicts.len())]
    RollbackConflict {
        work_id: String,
        conflicts: Vec<RollbackConflict>,
    },

    #[error(
        "rollback of work '{work_id}' finished on disk but bookkeeping failed, inspect the workspace before taking further action"
    )]
    RollbackBookkeepingFailed {
        work_id: String,
        outcome: Box<WorkRollbackOutcome>,
    },

    #[error(
        "rollback of work '{work_id}' stopped after writing files, inspect the workspace before taking further action"
    )]
    RollbackPartial {
        work_id: String,
        partial: Box<WorkRollbackPartial>,
        bookkeeping_saved: bool,
    },

    #[error(
        "workspace fingerprint drift on work '{work_id}': checkpoint '{checkpoint_fp}' != current '{current_fp}'"
    )]
    ResumeDrift {
        work_id: String,
        checkpoint_fp: String,
        current_fp: String,
    },

    #[error("locked {entity} '{id}': {reason}")]
    Locked {
        entity: &'static str,
        id: String,
        reason: String,
    },

    #[error("resource busy: {0}")]
    Busy(String),

    #[error("model provider not configured: {0}")]
    ProviderNotConfigured(String),

    #[error("model error: {0}")]
    Model(#[from] ModelError),

    #[error("work control error: {0}")]
    WorkControl(String),

    #[error("storage error: {0}")]
    Storage(String),

    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),

    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),

    #[error("internal runtime error: {0}")]
    Internal(String),
}

pub type RuntimeResult<T> = Result<T, RuntimeError>;

impl RuntimeError {
    /// Shared by task admission and daemon requests interrupted before HTTP drain.
    pub fn shutting_down() -> Self {
        Self::conflict(
            "runtime_shutting_down",
            "runtime",
            "local",
            "运行时正在关闭，已停止接收新任务。",
            Value::Null,
        )
    }

    pub fn conflict(
        code: &'static str,
        entity: &'static str,
        id: impl Into<String>,
        reason: impl Into<String>,
        details: Value,
    ) -> Self {
        Self::Conflict {
            code,
            entity,
            id: id.into(),
            reason: reason.into(),
            details,
        }
    }

    /// Canonical HTTP status code for `openo1-daemon` `/v1/*` error responses.
    pub const fn http_status(&self) -> u16 {
        match self {
            Self::NotFound { .. } => 404,
            Self::InvalidArgument(_) => 400,
            Self::Conflict { .. }
            | Self::RollbackConflict { .. }
            | Self::ResumeDrift { .. }
            | Self::Busy(_) => 409,
            Self::Locked { .. } | Self::WorkTierLocked => 423,
            Self::ProviderNotConfigured(_) => 503,
            Self::Model(_) => 502,
            Self::RollbackBookkeepingFailed { .. }
            | Self::RollbackPartial { .. }
            | Self::WorkControl(_)
            | Self::Storage(_)
            | Self::Io(_)
            | Self::Internal(_) => 500,
            Self::Serde(_) => 400,
        }
    }

    /// Machine-readable error code for `{ "error": { "code", "message", "details" } }`.
    pub const fn error_code(&self) -> &'static str {
        match self {
            Self::NotFound { .. } => "not_found",
            Self::InvalidArgument(_) => "invalid_argument",
            Self::Conflict { code, .. } => code,
            Self::RollbackConflict { .. } => "work_rollback_conflict",
            Self::RollbackBookkeepingFailed { .. } => "work_rollback_bookkeeping_failed",
            Self::RollbackPartial { .. } => "work_rollback_partial",
            Self::ResumeDrift { .. } => "workspace_fingerprint_drift",
            Self::Locked { .. } => "locked",
            Self::WorkTierLocked => "work_tier_locked",
            Self::Busy(_) => "busy",
            Self::ProviderNotConfigured(_) => "provider_not_configured",
            Self::Model(_) => "model_error",
            Self::WorkControl(_) => "work_control_error",
            Self::Storage(_) => "storage_error",
            Self::Io(_) => "io_error",
            Self::Serde(_) => "serialization_error",
            Self::Internal(_) => "internal_error",
        }
    }

    /// Structured JSON details payload suitable for client recovery UIs (CAS version mismatch,
    /// Work rollback conflict list, workspace drift fingerprints, etc.).
    pub fn details(&self) -> Value {
        match self {
            Self::NotFound { entity, id } => json!({ "entity": entity, "id": id }),
            Self::WorkTierLocked => json!({ "execution_tier": "pro" }),
            Self::Conflict {
                entity,
                id,
                reason,
                details,
                ..
            } => {
                if details.is_null() {
                    json!({ "entity": entity, "id": id, "reason": reason })
                } else {
                    details.clone()
                }
            }
            Self::RollbackConflict { work_id, conflicts } => {
                json!({ "work_id": work_id, "conflicts": conflicts })
            }
            Self::RollbackBookkeepingFailed { work_id, outcome } => {
                json!({ "work_id": work_id, "outcome": outcome })
            }
            Self::RollbackPartial {
                work_id,
                partial,
                bookkeeping_saved,
            } => json!({
                "work_id": work_id,
                "partial": partial,
                "bookkeeping_saved": bookkeeping_saved,
            }),
            Self::ResumeDrift {
                work_id,
                checkpoint_fp,
                current_fp,
            } => json!({
                "work_id": work_id,
                "checkpoint_fingerprint": checkpoint_fp,
                "current_fingerprint": current_fp,
            }),
            Self::Locked { entity, id, reason } => {
                json!({ "entity": entity, "id": id, "reason": reason })
            }
            _ => Value::Null,
        }
    }
}

impl From<StorageError> for RuntimeError {
    fn from(err: StorageError) -> Self {
        match err {
            StorageError::NotFound { entity, id } => Self::NotFound { entity, id },
            StorageError::InvalidArgument(msg) => Self::InvalidArgument(msg),
            StorageError::Locked { entity, id, reason } => Self::Locked { entity, id, reason },
            StorageError::Conflict { entity, id, reason } => {
                let code = match entity {
                    "memory" | "project_memory" | "thinking_thread" => "cas_conflict",
                    "approval" => "approval_already_resolved",
                    "dream_run" => "dream_already_running",
                    "model_provider" => "provider_in_use",
                    "chat_branch" => "chat_branch_changed",
                    "work_workspace_binding" => "work_workspace_binding_changed",
                    "work_permission" => "work_permission_changed",
                    _ => "conflict",
                };
                Self::Conflict {
                    code,
                    entity,
                    id: id.clone(),
                    reason: reason.clone(),
                    details: json!({ "entity": entity, "id": id, "reason": reason }),
                }
            }
            other => Self::Storage(other.to_string()),
        }
    }
}

impl RuntimeError {
    pub fn from_work_control(work_id: &str, err: WorkControlError) -> Self {
        match err {
            WorkControlError::RollbackPartial { partial, .. }
            | WorkControlError::Lease(LeaseError::RollbackPartial(partial)) => {
                Self::RollbackPartial {
                    work_id: work_id.to_owned(),
                    partial,
                    bookkeeping_saved: false,
                }
            }
            WorkControlError::Lease(LeaseError::InvalidRollbackRequest(msg)) => {
                Self::InvalidArgument(msg)
            }
            WorkControlError::Resume(ResumeError::WorkspaceReviewRequired) => Self::conflict(
                "work_workspace_review_required",
                "work",
                work_id,
                "请先审阅当前任务的文件变更，再确认续跑或选择要回滚的文件。",
                json!({ "work_id": work_id }),
            ),
            WorkControlError::Resume(ResumeError::CheckpointChanged) => Self::conflict(
                "work_checkpoint_changed",
                "work",
                work_id,
                "检查点与已记录的任务不一致，请重新核对任务和变更。",
                json!({ "work_id": work_id }),
            ),
            WorkControlError::CheckpointChanged { expected, actual } => Self::conflict(
                "work_checkpoint_changed",
                "work",
                work_id,
                "the reviewed Work checkpoint has changed, reload the diff",
                json!({ "work_id": work_id, "expected_checkpoint_seq": expected, "actual_checkpoint_seq": actual }),
            ),
            WorkControlError::Lease(LeaseError::RollbackConflictsChanged) => Self::conflict(
                "work_rollback_conflicts_changed",
                "work",
                work_id,
                "the conflicting files changed after review, check the diff again",
                json!({ "work_id": work_id }),
            ),
            WorkControlError::Lease(LeaseError::RollbackConflict { conflicts }) => {
                Self::RollbackConflict {
                    work_id: work_id.to_string(),
                    conflicts,
                }
            }
            WorkControlError::Resume(ResumeError::WorkspaceFingerprintDrift {
                checkpoint_fp,
                current_fp,
            }) => Self::ResumeDrift {
                work_id: work_id.to_string(),
                checkpoint_fp,
                current_fp,
            },
            WorkControlError::Resume(ResumeError::InvalidWorkflow { reason }) => Self::conflict(
                "work_workflow_resume_invalid",
                "work",
                work_id,
                reason,
                Value::Null,
            ),
            WorkControlError::Resume(ResumeError::AlreadyCompleted { run_id }) => Self::conflict(
                "work_already_completed",
                "work",
                run_id,
                "work is already completed",
                Value::Null,
            ),
            WorkControlError::Store(StoreError::NotFound(id))
            | WorkControlError::Resume(ResumeError::Store(StoreError::NotFound(id))) => {
                Self::NotFound {
                    entity: "work_checkpoint",
                    id,
                }
            }
            other => Self::WorkControl(other.to_string()),
        }
    }
}
