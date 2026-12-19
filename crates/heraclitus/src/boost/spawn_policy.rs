use crate::types::SpawnPolicy;
use crate::types::WorkerArchetype;

#[derive(Debug, Clone)]
pub struct WorkerHealthSnapshot {
    pub worker_id: String,
    pub archetype: WorkerArchetype,
    pub estimated_context_tokens: usize,
    pub history_item_count: usize,
    pub consecutive_failures: usize,
    pub max_context_tokens: usize,
}

pub struct SpawnPolicyEngine;

impl SpawnPolicyEngine {
    /// Determines how to instantiate or reuse a worker for a task node.
    /// Guarantees that independent verification ALWAYS spawns an isolated verifier
    /// with no shared mutable solver context.
    pub fn decide(
        target_archetype: WorkerArchetype,
        route_id: &str,
        existing: Option<&WorkerHealthSnapshot>,
    ) -> SpawnPolicy {
        if matches!(
            target_archetype,
            WorkerArchetype::Verifier | WorkerArchetype::AdversarialCritic
        ) {
            return SpawnPolicy::SpawnIndependentVerifier {
                route_id: route_id.to_string(),
            };
        }

        let Some(worker) = existing else {
            return SpawnPolicy::SpawnFreshWorker {
                archetype: target_archetype,
            };
        };

        if worker.archetype != target_archetype {
            return SpawnPolicy::SpawnFreshWorker {
                archetype: target_archetype,
            };
        }

        if worker.consecutive_failures >= 2 {
            return SpawnPolicy::StopAndReplace {
                worker_id: worker.worker_id.clone(),
                reason: format!(
                    "worker experienced {} consecutive failures",
                    worker.consecutive_failures
                ),
            };
        }

        let saturation_threshold = (worker.max_context_tokens.saturating_mul(70)) / 100;
        if worker.max_context_tokens > 0 && worker.estimated_context_tokens >= saturation_threshold
        {
            return SpawnPolicy::PromoteWithContextFork {
                parent_worker_id: worker.worker_id.clone(),
                from_item_idx: worker.history_item_count,
            };
        }

        SpawnPolicy::ContinueSameWorker {
            worker_id: worker.worker_id.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_policy_enforces_independent_verifier_and_handles_saturation_and_failure() {
        let healthy = WorkerHealthSnapshot {
            worker_id: "w1".into(),
            archetype: WorkerArchetype::Implementer,
            estimated_context_tokens: 10_000,
            history_item_count: 8,
            consecutive_failures: 0,
            max_context_tokens: 100_000,
        };

        // Verifier ALWAYS spawns independent verifier even if an existing worker is passed
        assert!(matches!(
            SpawnPolicyEngine::decide(WorkerArchetype::Verifier, "r1", Some(&healthy)),
            SpawnPolicy::SpawnIndependentVerifier { ref route_id } if route_id == "r1"
        ));

        // Healthy same archetype continues
        assert!(matches!(
            SpawnPolicyEngine::decide(WorkerArchetype::Implementer, "r1", Some(&healthy)),
            SpawnPolicy::ContinueSameWorker { ref worker_id } if worker_id == "w1"
        ));

        // Saturated context promotes with fork
        let mut saturated = healthy.clone();
        saturated.estimated_context_tokens = 80_000;
        assert!(matches!(
            SpawnPolicyEngine::decide(WorkerArchetype::Implementer, "r1", Some(&saturated)),
            SpawnPolicy::PromoteWithContextFork {
                from_item_idx: 8,
                ..
            }
        ));

        // Repeated failures -> StopAndReplace
        let mut failing = healthy;
        failing.consecutive_failures = 2;
        assert!(matches!(
            SpawnPolicyEngine::decide(WorkerArchetype::Implementer, "r1", Some(&failing)),
            SpawnPolicy::StopAndReplace { .. }
        ));
    }
}
