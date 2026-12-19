use std::path::PathBuf;

use serde::Deserialize;
use serde::Serialize;

use crate::policy::ApprovalPolicy;
use crate::policy::OrchestrationProfileKind;
use crate::policy::ReviewDecision;
use crate::policy::SandboxPolicy;
use crate::policy::WorkerControlAction;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Submission {
    pub id: String,
    pub op: Op,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Op {
    UserTurn {
        items: Vec<UserInputItem>,
        cwd: PathBuf,
        #[serde(default)]
        approval_policy: Option<ApprovalPolicy>,
        #[serde(default)]
        sandbox_policy: Option<SandboxPolicy>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        max_turns: Option<usize>,
    },
    BoostTurn {
        items: Vec<UserInputItem>,
        cwd: PathBuf,
        #[serde(default)]
        profile: OrchestrationProfileKind,
        #[serde(default)]
        approval_policy: Option<ApprovalPolicy>,
        #[serde(default)]
        sandbox_policy: Option<SandboxPolicy>,
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        max_turns: Option<usize>,
    },
    WorkerControl {
        worker_id: String,
        action: WorkerControlAction,
    },
    Interrupt,
    ExecApproval {
        #[serde(default)]
        approval_id: String,
        call_id: String,
        decision: ReviewDecision,
    },
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UserInputItem {
    Text { text: String },
}

impl UserInputItem {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text { text: text.into() }
    }
}
