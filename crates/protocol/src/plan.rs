use serde::Deserialize;
use serde::Serialize;
use thiserror::Error;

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

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum PlanValidationError {
    #[error("plan step at index {index} has empty text")]
    EmptyStep { index: usize },
    #[error("at most one step can be in_progress at a time (found {count})")]
    MultipleInProgress { count: usize },
    #[error("a blocked plan requires an explanation of the blocker and the action needed")]
    MissingBlocker,
    #[error("a blocked plan cannot also have an in_progress step")]
    BlockedWhileInProgress,
}

impl UpdatePlanArgs {
    pub fn validate(&self) -> Result<(), PlanValidationError> {
        let mut in_progress_count = 0usize;
        let mut blocked = false;
        for (index, item) in self.plan.iter().enumerate() {
            if item.step.trim().is_empty() {
                return Err(PlanValidationError::EmptyStep { index });
            }
            if item.status == StepStatus::InProgress {
                in_progress_count += 1;
            }
            blocked |= item.status == StepStatus::Blocked;
        }
        if in_progress_count > 1 {
            return Err(PlanValidationError::MultipleInProgress {
                count: in_progress_count,
            });
        }
        if blocked {
            if in_progress_count > 0 {
                return Err(PlanValidationError::BlockedWhileInProgress);
            }
            if self
                .explanation
                .as_deref()
                .is_none_or(|s| s.trim().is_empty())
            {
                return Err(PlanValidationError::MissingBlocker);
            }
        }
        Ok(())
    }
}
