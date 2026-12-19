//! Parallel workers see the same pre-dispatch state. A sibling's pending
//! evidence cannot satisfy a reference, and no write may redefine an ID.
use super::*;
use StateInvariantError::InvalidWorkerGroup;

fn index_record<'a, T: Eq>(
    kind: &str,
    id: &'a str,
    record: &'a T,
    committed: &BTreeMap<String, T>,
    pending: &mut BTreeMap<&'a str, &'a T>,
) -> Result<(), StateInvariantError> {
    if id.trim().is_empty() {
        return Err(InvalidWorkerGroup(format!("empty {kind} ID")));
    }
    if committed.get(id).is_some_and(|old| old != record)
        || pending.insert(id, record).is_some_and(|old| old != record)
    {
        return Err(InvalidWorkerGroup(format!("conflicting {kind} ID '{id}'")));
    }
    Ok(())
}

impl SharedState {
    /// Check only worker terminal results. Runtime transitions, route edits and
    /// workflow tree updates have their own write paths and cannot be batched here.
    /// All scratch indexes borrow records from this group, never the full history.
    pub(crate) fn validate_module_results<'a>(
        &self,
        results: impl IntoIterator<Item = &'a ModuleResult>,
    ) -> Result<(), StateInvariantError> {
        self.validate_goal_integrity()?;
        let mut workers = BTreeSet::new();
        let mut terminals = BTreeSet::new();
        let mut evidence = BTreeMap::new();
        let mut claims = BTreeMap::new();
        let mut blockers = BTreeMap::new();
        for result in results {
            let ModuleProducer::Worker(role) = result.producer else {
                return Err(InvalidWorkerGroup("expected a worker result".into()));
            };
            // One terminal per worker also forbids a same-group author from
            // approving their own route, in either order.
            if result.producer_id.trim().is_empty() || !workers.insert(result.producer_id.as_str())
            {
                return Err(InvalidWorkerGroup(format!(
                    "empty or duplicate worker ID '{}'",
                    result.producer_id
                )));
            }
            self.validate_result_contents(result)?;
            let (id, route, cited, report_claims, report_blockers) =
                match result.state_patches.as_slice() {
                    // A local problem map belongs to its workflow step only.
                    [] if role == WorkerArchetype::Planner
                        && result.evidence.is_empty()
                        && result.claims.is_empty()
                        && result.blockers.is_empty()
                        && result.artifacts.is_empty()
                        && result.next_actions.is_empty() =>
                    {
                        continue;
                    }
                    [StatePatch::RecordWorkerReport { report }] if report.archetype == role => (
                        &report.report_id,
                        &report.route_id,
                        &report.evidence_ids,
                        report.claims.as_slice(),
                        report.blockers.as_slice(),
                    ),
                    [StatePatch::SubmitVerificationVerdict { verdict }] => (
                        &verdict.verdict_id,
                        &verdict.route_id,
                        &verdict.evidence_ids,
                        &[][..],
                        &[][..],
                    ),
                    _ => {
                        return Err(InvalidWorkerGroup(format!(
                            "unexpected patches from worker '{}'",
                            result.producer_id
                        )));
                    }
                };
            if route != &self.active_route_id
                || id.trim().is_empty()
                || !terminals.insert(id.as_str())
            {
                return Err(InvalidWorkerGroup(format!(
                    "unexpected route or duplicate/empty terminal ID '{id}'"
                )));
            }
            let mut local = BTreeSet::new();
            for item in &result.evidence {
                index_record(
                    "evidence",
                    &item.evidence_id,
                    item,
                    &self.evidence,
                    &mut evidence,
                )?;
                local.insert(item.evidence_id.as_str());
            }
            let check_references = |ids: &[String]| {
                for key in ids {
                    if key.trim().is_empty()
                        || (!local.contains(key.as_str()) && !self.evidence.contains_key(key))
                    {
                        return Err(InvalidWorkerGroup(format!(
                            "worker '{}' cites unknown evidence '{key}'",
                            result.producer_id
                        )));
                    }
                }
                Ok(())
            };
            check_references(cited)?;
            for claim in result.claims.iter().chain(report_claims) {
                check_references(&claim.supporting_evidence_ids)?;
                index_record("claim", &claim.claim_id, claim, &self.claims, &mut claims)?;
            }
            for blocker in result.blockers.iter().chain(report_blockers) {
                if &blocker.route_id != route {
                    return Err(InvalidWorkerGroup(format!(
                        "blocker '{}' belongs to a different route",
                        blocker.blocker_id
                    )));
                }
                index_record(
                    "blocker",
                    &blocker.blocker_id,
                    blocker,
                    &self.blockers,
                    &mut blockers,
                )?;
            }
        }
        Ok(())
    }

    pub(crate) fn apply_module_results(
        &mut self,
        results: Vec<ModuleResult>,
    ) -> Result<(), StateInvariantError> {
        // Preflight cannot authorize writes after an asynchronous publication.
        self.validate_module_results(&results)?;
        for result in results {
            self.commit_validated_result(result);
        }
        Ok(())
    }
}
