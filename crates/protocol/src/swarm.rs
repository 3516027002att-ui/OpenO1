//! Public Work-scoped team projection. Never contains private steering or model context.
use serde::{Deserialize, Serialize};

pub const SWARM_MAX_POSTS: usize = 4096;
pub const SWARM_MAX_POST_BYTES: usize = 8192;
pub const SWARM_MAX_MEMBERS: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmRole {
    Coordinator,
    Worker,
    Verifier,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmMemberStatus {
    Queued,
    Working,
    Waiting,
    Paused,
    Reported,
    Completed,
    Blocked,
    Failed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmPhase {
    Planning,
    Working,
    Verifying,
    Revising,
    Completed,
    Blocked,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SwarmPostKind {
    Brief,
    Message,
    Question,
    Report,
    Review,
    Blocker,
    Milestone,
    Final,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmMember {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub role: SwarmRole,
    pub brief: String,
    pub status: SwarmMemberStatus,
    pub model: Option<String>,
    /// A live control target, distinct from the per-dispatch evidence identity.
    pub worker_id: Option<String>,
    pub last_read_seq: u64,
    pub last_post_seq: u64,
    pub summary: Option<String>,
    pub round: u32,
    pub updated_at_ms: u64,
}

impl SwarmPhase {
    pub fn allows_control(self) -> bool {
        matches!(
            self,
            Self::Planning | Self::Working | Self::Verifying | Self::Revising
        )
    }
}

impl SwarmMember {
    pub fn controllable(&self) -> bool {
        use SwarmMemberStatus::{Paused, Queued, Waiting, Working};
        self.role != SwarmRole::Coordinator
            && !self.name.is_empty()
            && self.worker_id.as_ref() == Some(&self.name)
            && matches!(self.status, Queued | Working | Waiting | Paused)
    }

    pub fn valid_name(name: &str) -> bool {
        name != "all"
            && name.len() <= 32
            && name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
            && name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    }

    pub fn validate_at(&self, head: u64) -> Result<(), &'static str> {
        let name = self.name.as_str();
        if !Self::valid_name(name)
            || (name == "coordinator") != (self.role == SwarmRole::Coordinator)
            || (name == "verifier") != (self.role == SwarmRole::Verifier)
            || self
                .worker_id
                .as_deref()
                .is_some_and(|id| id != name || self.role == SwarmRole::Coordinator)
        {
            return Err("invalid Swarm member identity or reserved name");
        }
        if self.last_read_seq > head || self.last_post_seq > head {
            return Err("Swarm member cursor extends beyond the board");
        }
        if self.title.as_ref().is_some_and(|t| t.len() > 256)
            || self.brief.len() > SWARM_MAX_POST_BYTES
            || self
                .summary
                .as_deref()
                .is_some_and(|s| s.len() > SWARM_MAX_POST_BYTES)
        {
            return Err("Swarm member brief or summary exceeds the byte limit");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmPost {
    pub seq: u64,
    pub ts_ms: u64,
    pub sender: String,
    pub recipients: Vec<String>,
    pub kind: SwarmPostKind,
    pub body: String,
    pub reply_to: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmEdge {
    pub from: String,
    pub to: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmState {
    pub work_id: String,
    pub revision: u64,
    pub head_seq: u64,
    pub phase: SwarmPhase,
    pub summary: Option<String>,
    pub members: Vec<SwarmMember>,
    pub edges: Vec<SwarmEdge>,
    pub updated_at_ms: u64,
}

impl SwarmState {
    pub fn empty(work_id: String) -> Self {
        Self {
            work_id,
            revision: 0,
            head_seq: 0,
            phase: SwarmPhase::Planning,
            summary: None,
            members: Vec::new(),
            edges: Vec::new(),
            updated_at_ms: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwarmBoard {
    pub state: SwarmState,
    /// Ascending, scoped to state.work_id. These are not SSE transport cursors.
    pub posts: Vec<SwarmPost>,
    pub next_before: Option<u64>,
}
