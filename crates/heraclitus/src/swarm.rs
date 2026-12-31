pub(crate) mod board;
mod member;
mod runtime;
mod tools;

pub(crate) use member::Member;
pub(crate) use runtime::{Checkpoint, Runtime};

use openo1_protocol::{SWARM_MAX_MEMBERS, SWARM_MAX_POST_BYTES, SwarmBoard, SwarmPost, SwarmState};

const COORDINATOR: &str = "coordinator";
const VERIFIER: &str = "verifier";
const MAX_WORKERS: usize = SWARM_MAX_MEMBERS - 2;

pub(crate) fn validate_team(map: &crate::ProblemMap) -> Result<(), String> {
    if !(1..=MAX_WORKERS).contains(&map.independent_branches.len()) {
        return Err(format!(
            "Swarm needs 1..={MAX_WORKERS} named execution branches"
        ));
    }
    let mut names = std::collections::BTreeSet::new();
    for branch in &map.independent_branches {
        let name = branch.branch_id.as_str();
        if !board::valid_name(name) || matches!(name, COORDINATOR | VERIFIER) || !names.insert(name)
        {
            return Err("Use unique lowercase branch_id matching [a-z][a-z0-9_-]{0,31} except all, coordinator, verifier".into());
        }
        if branch.title.trim().is_empty()
            || branch.objective.trim().is_empty()
            || branch.objective.len() > SWARM_MAX_POST_BYTES
        {
            return Err(format!(
                "Swarm member '{name}' needs a title and a concise objective"
            ));
        }
    }
    Ok(())
}

pub(crate) const PLAN_BRIEF: &str = "You are the Swarm coordinator. Use submit_problem_map to appoint named workers. Give each independent_branches item a distinct deliverable, a short human-readable title and objective in the user's language, unique branch_id matching [a-z][a-z0-9_-]{0,31} (except all, coordinator, verifier), archetype (investigator, implementer, math_prover), target_paths and depends_on. Prefer a small team with complementary responsibilities and disjoint writes. Use dependencies only for real prerequisites, never cycles. For indivisible work assign one named worker and give single_branch_justification. Max 30 execution workers. A separate verifier and the coordinator handle review and delivery. Do not include secrets or private steering in public briefs.";

fn compact(text: &str) -> String {
    let text = text.trim();
    if text.len() <= SWARM_MAX_POST_BYTES {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(SWARM_MAX_POST_BYTES - '…'.len_utf8());
    format!("{}…", &text[..end])
}

pub(crate) fn branch_name(node: &str) -> Option<&str> {
    let (round, name) = node.strip_prefix('r')?.split_once('_')?;
    round.parse::<usize>().ok()?;
    board::valid_name(name).then_some(name)
}

/// Durable read model. Only the Work's single coordinator may append to its board.
#[async_trait::async_trait]
pub trait SwarmStore: Send + Sync {
    async fn publish(&self, state: &SwarmState, posts: &[SwarmPost]) -> Result<(), String>;
    async fn load(&self, work_id: &str) -> Result<Option<SwarmBoard>, String>;
}
