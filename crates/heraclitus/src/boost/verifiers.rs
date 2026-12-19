use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use openo1_apply_patch::resolve_target_path;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::CapabilityKind;
use openo1_protocol::CapabilityPolicy;
use openo1_protocol::SandboxPolicy;
use openo1_tools::ApplyPatchMode;
use openo1_tools::CapabilityBundleConfig;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ExecutionTier as CapabilityExecutionTier;
use openo1_tools::RawOutputRecorder;
use openo1_tools::ToolCall;
use openo1_tools::ToolContext;
use openo1_tools::ToolPayload;
use openo1_tools::ToolRouter;
use openo1_tools::VerificationShellPolicy;
use openo1_tools::WorkspaceCleanlinessSnapshot;
use openo1_tools::WorkspaceLockManager;
use openo1_tools::sha256_hex;
use serde_json::json;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::state::ModuleResult;
use crate::state::SharedState;
use crate::state::StatePatch;
use crate::store::ArtifactStore;
use crate::types::EvidenceItem;
use crate::types::EvidenceKind;
use crate::types::ExecutionReceipt;
use crate::types::VerificationVerdict;
use crate::types::WorkerArchetype;
use crate::types::WorkerReport;
use crate::types::now_epoch_ms;

/// Borrow current report inputs. Never copy the complete Work ledger or
/// infer which retry emitted a receipt by looking at its worker ID alone.
#[derive(Default)]
struct CitationInputs<'a> {
    evidence: BTreeMap<&'a str, &'a EvidenceItem>,
    receipts: BTreeMap<&'a str, &'a ExecutionReceipt>,
}

impl<'a> CitationInputs<'a> {
    fn for_reports(
        state: &'a SharedState,
        route_id: &str,
        reports: &[&WorkerReport],
        issues: &mut Vec<String>,
    ) -> Self {
        let mut inputs = Self::default();
        if reports.is_empty() {
            issues.push("no current investigation report".into());
        }
        for report in reports {
            let Some(sources) = state
                .pro_report_sources
                .get(&report.report_id)
                .filter(|_| report.route_id == route_id)
            else {
                issues.push(format!(
                    "missing runtime sources for report '{}'",
                    report.report_id
                ));
                continue;
            };
            for id in &sources.receipt_ids {
                if let Some(receipt) = state.runtime_receipts.get(id)
                    && receipt.receipt_id == *id
                    && receipt.run_id == state.run_id
                    && receipt.worker_id == report.worker_id
                {
                    inputs.receipts.insert(id.as_str(), receipt);
                } else {
                    issues.push(format!(
                        "invalid runtime receipt '{id}' for report '{}'",
                        report.report_id
                    ));
                }
            }
            for id in &sources.evidence_ids {
                if let Some(item) = state.evidence.get(id)
                    && item.evidence_id == *id
                {
                    inputs.evidence.insert(id.as_str(), item);
                } else {
                    issues.push(format!(
                        "missing evidence '{id}' for report '{}'",
                        report.report_id
                    ));
                }
            }
        }
        // A downstream branch may cite a current prerequisite. A bare ID
        // referring only to a historical publication cannot count as evidence.
        for report in reports {
            for id in report.evidence_ids.iter().chain(
                report
                    .claims
                    .iter()
                    .flat_map(|claim| &claim.supporting_evidence_ids),
            ) {
                if !inputs.evidence.contains_key(id.as_str()) {
                    issues.push(format!("evidence '{id}' is outside the current round"));
                }
            }
            for id in &report.receipt_ids {
                if !inputs.receipts.contains_key(id.as_str()) {
                    issues.push(format!("receipt '{id}' is outside the current round"));
                }
            }
        }
        inputs
    }
}

pub struct InvestigationCitationVerifier {
    pub verifier_id: String,
}

impl Default for InvestigationCitationVerifier {
    fn default() -> Self {
        Self {
            verifier_id: "verifier_investigation_citation".to_string(),
        }
    }
}

impl InvestigationCitationVerifier {
    pub fn new(verifier_id: impl Into<String>) -> Self {
        Self {
            verifier_id: verifier_id.into(),
        }
    }

    /// Independently re-reads every `FileLineCitation` on disk and verifies `WebCitation` /
    /// `VisualObservation` receipts & artifacts, excerpt hashes, receipt authenticity, and
    /// workspace cleanliness.
    pub fn verify(
        &self,
        state: &SharedState,
        route_id: &str,
        workspace_root: &Path,
    ) -> Result<ModuleResult, std::io::Error> {
        self.verify_with_artifacts(state, route_id, workspace_root, None)
    }

    /// Full citation & observation verifier backed by an optional [`ArtifactStore`] to verify
    /// `WebCitation` content digests and `VisualObservation` blobs alongside disk `FileLineCitation`s.
    pub fn verify_with_artifacts(
        &self,
        state: &SharedState,
        route_id: &str,
        workspace_root: &Path,
        artifacts: Option<&ArtifactStore>,
    ) -> Result<ModuleResult, std::io::Error> {
        let before = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        let mut issues = Vec::new();
        let inputs = super::engine::citation_reports(state, route_id)
            .as_deref()
            .map(|reports| CitationInputs::for_reports(state, route_id, reports, &mut issues));
        let receipt = |id: &str| match &inputs {
            Some(inputs) => inputs.receipts.get(id).copied(),
            None => state.runtime_receipts.get(id),
        };
        let evidence: Box<dyn Iterator<Item = &EvidenceItem> + '_> = match &inputs {
            Some(inputs) => Box::new(inputs.evidence.values().copied()),
            None => Box::new(state.evidence.values()),
        };
        let mut verified_evidence_ids = Vec::new();
        let mut checked_receipt_ids = Vec::new();
        let mut seen_receipts = HashSet::new();
        let mut file_citation_count = 0usize;
        let mut web_citation_count = 0usize;
        let mut visual_observation_count = 0usize;

        for ev in evidence {
            let eid = &ev.evidence_id;
            if let Some(ref rid) = ev.receipt_id {
                if receipt(rid).is_none() {
                    issues.push(format!(
                        "evidence '{eid}' cites non-existent runtime receipt '{rid}'"
                    ));
                    continue;
                }
                if seen_receipts.insert(rid.as_str()) {
                    checked_receipt_ids.push(rid.clone());
                }
            }

            match &ev.kind {
                EvidenceKind::FileLineCitation {
                    path,
                    start_line,
                    end_line,
                    excerpt_sha256,
                } => {
                    file_citation_count += 1;
                    let resolved = resolve_target_path(workspace_root, path);
                    if !resolved.is_file() {
                        issues.push(format!("cited file does not exist: {}", path.display()));
                        continue;
                    }
                    if *start_line == 0 || *end_line < *start_line {
                        issues.push(format!(
                            "invalid line range {start_line}..={end_line} in {}",
                            path.display()
                        ));
                        continue;
                    }
                    let text = match fs::read_to_string(&resolved) {
                        Ok(t) => t,
                        Err(err) => {
                            issues.push(format!(
                                "failed reading cited file {}: {err}",
                                path.display()
                            ));
                            continue;
                        }
                    };
                    let lines: Vec<&str> = text.lines().collect();
                    if *end_line > lines.len() {
                        issues.push(format!(
                            "cited end_line {end_line} exceeds file length {} in {}",
                            lines.len(),
                            path.display()
                        ));
                        continue;
                    }
                    let excerpt = lines[(*start_line - 1)..*end_line].join("\n");
                    if !excerpt_sha256.is_empty() {
                        let actual_hash = sha256_hex(excerpt.as_bytes());
                        if actual_hash != *excerpt_sha256 {
                            issues.push(format!(
                                "citation hash mismatch for {}:L{}-L{}",
                                path.display(),
                                start_line,
                                end_line
                            ));
                            continue;
                        }
                    }
                    verified_evidence_ids.push(eid.clone());
                }
                EvidenceKind::WebCitation {
                    url,
                    content_sha256,
                    artifact_id,
                    ..
                } => {
                    web_citation_count += 1;
                    let trimmed_url = url.trim();
                    if !(trimmed_url.starts_with("http://") || trimmed_url.starts_with("https://"))
                    {
                        issues.push(format!(
                            "web citation '{eid}' has invalid url '{trimmed_url}'"
                        ));
                        continue;
                    }
                    let Some(ref rid) = ev.receipt_id else {
                        issues.push(format!(
                            "web citation '{eid}' ({trimmed_url}) is missing a runtime receipt_id"
                        ));
                        continue;
                    };
                    let Some(rec) = receipt(rid) else {
                        issues.push(format!(
                            "web citation '{eid}' cites unknown runtime receipt '{rid}'"
                        ));
                        continue;
                    };
                    if !rec.success || !is_web_tool_name(&rec.tool_name) {
                        issues.push(format!(
                            "web citation '{eid}' receipt '{rid}' is not a successful web/browser tool receipt (tool='{}', success={})",
                            rec.tool_name, rec.success
                        ));
                        continue;
                    }
                    let effective_artifact_id = artifact_id
                        .as_deref()
                        .or(rec.raw_output_artifact_id.as_deref());
                    if let Some(aid) = effective_artifact_id {
                        if let Some(store) = artifacts {
                            match store.read_bytes(aid) {
                                Ok(bytes) => {
                                    if !content_sha256.is_empty()
                                        && !artifact_matches_sha256(&bytes, content_sha256)
                                    {
                                        issues.push(format!(
                                            "web citation '{eid}' artifact '{aid}' sha256 mismatch for {trimmed_url}"
                                        ));
                                        continue;
                                    }
                                }
                                Err(err) => {
                                    issues.push(format!(
                                        "web citation '{eid}' artifact '{aid}' missing or unreadable: {err}"
                                    ));
                                    continue;
                                }
                            }
                        } else if !state.artifacts.contains(aid)
                            && rec.raw_output_artifact_id.as_deref() != Some(aid)
                        {
                            issues.push(format!(
                                "web citation '{eid}' references unrecorded artifact '{aid}'"
                            ));
                            continue;
                        }
                    } else if content_sha256.is_empty() {
                        issues.push(format!(
                            "web citation '{eid}' ({trimmed_url}) lacks both artifact_id and content_sha256"
                        ));
                        continue;
                    }
                    verified_evidence_ids.push(eid.clone());
                }
                EvidenceKind::VisualObservation {
                    source,
                    artifact_id,
                    ..
                } => {
                    visual_observation_count += 1;
                    if source.trim().is_empty() || artifact_id.trim().is_empty() {
                        issues.push(format!(
                            "visual observation '{eid}' has empty source or artifact_id"
                        ));
                        continue;
                    }
                    if let Some(ref rid) = ev.receipt_id {
                        let Some(rec) = receipt(rid) else {
                            issues.push(format!(
                                "visual observation '{eid}' cites unknown receipt '{rid}'"
                            ));
                            continue;
                        };
                        if !rec.success || !is_visual_tool_name(&rec.tool_name) {
                            issues.push(format!(
                                "visual observation '{eid}' receipt '{rid}' is not a successful visual tool receipt (tool='{}', success={})",
                                rec.tool_name, rec.success
                            ));
                            continue;
                        }
                    }
                    if let Some(store) = artifacts {
                        match store.read_bytes(artifact_id) {
                            Ok(bytes) if !bytes.is_empty() => {}
                            Ok(_) => {
                                issues.push(format!(
                                    "visual observation '{eid}' artifact '{artifact_id}' is empty"
                                ));
                                continue;
                            }
                            Err(err) => {
                                issues.push(format!(
                                    "visual observation '{eid}' artifact '{artifact_id}' unreadable: {err}"
                                ));
                                continue;
                            }
                        }
                    }
                    verified_evidence_ids.push(eid.clone());
                }
                _ => {}
            }
        }

        let total_citations = file_citation_count + web_citation_count + visual_observation_count;

        // Also accept authentic runtime inspection receipts when no explicit citation items were attached
        if total_citations == 0 {
            let receipts: Box<dyn Iterator<Item = &ExecutionReceipt> + '_> = match &inputs {
                Some(inputs) => Box::new(inputs.receipts.values().copied()),
                None => Box::new(state.runtime_receipts.values()),
            };
            let mut inspected = false;
            for rec in receipts.filter(|r| {
                r.success
                    && matches!(
                        r.tool_name.as_str(),
                        "read_file"
                            | "grep_files"
                            | "list_dir"
                            | "web_search"
                            | "web_fetch"
                            | "browser_dom_snapshot"
                            | "browser_screenshot"
                            | "desktop_screenshot"
                            | "desktop_ui_tree"
                    )
            }) {
                inspected = true;
                if seen_receipts.insert(rec.receipt_id.as_str()) {
                    checked_receipt_ids.push(rec.receipt_id.clone());
                }
            }
            if !inspected {
                issues.push(
                    "no file/web citations, visual observations, or successful inspection receipts found to verify investigation"
                        .to_string(),
                );
            }
        }

        let after = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        let clean = before.diff(&after).is_clean();
        if !clean {
            issues.push("workspace changed during citation verification".to_string());
        }

        let passed = issues.is_empty();
        let explicit_criteria = state.goal.explicit_criteria_ids();
        let (checked_criteria, missing_criteria) = if passed {
            (explicit_criteria, Vec::new())
        } else {
            (Vec::new(), explicit_criteria)
        };
        let score_bps = if passed { 10_000 } else { 0 };
        let summary = if passed {
            format!(
                "Verified {file_citation_count} file citation(s), {web_citation_count} web citation(s), {visual_observation_count} visual observation(s), and {} inspection receipt(s) cleanly",
                checked_receipt_ids.len()
            )
        } else {
            format!("Citation verification failed: {}", issues.join("; "))
        };

        let mut result = ModuleResult::worker(WorkerArchetype::Verifier, self.verifier_id.clone());
        result.goal_hash_assertion = Some(state.goal.immutable_hash.clone());
        result
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: format!("vrd_{}", Uuid::new_v4().simple()),
                    verifier_id: self.verifier_id.clone(),
                    route_id: route_id.to_string(),
                    passed,
                    score_bps,
                    verified_workspace_fingerprint: after.fingerprint,
                    workspace_remained_clean: clean,
                    checked_criteria,
                    missing_criteria,
                    evidence_ids: verified_evidence_ids,
                    receipt_ids: checked_receipt_ids,
                    summary,
                    blocking_issues: issues,
                    stale: false,
                    stale_reason: None,
                },
            });
        Ok(result)
    }
}

fn is_web_tool_name(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "web_fetch" | "web_search" | "browser_navigate" | "browser_dom_snapshot"
    ) || tool_name.starts_with("web_")
        || tool_name.starts_with("browser_")
}

fn is_visual_tool_name(tool_name: &str) -> bool {
    matches!(
        tool_name,
        "browser_screenshot" | "desktop_screenshot" | "desktop_ui_tree"
    ) || tool_name.starts_with("browser_")
        || tool_name.starts_with("desktop_")
}

fn artifact_matches_sha256(bytes: &[u8], expected_sha256: &str) -> bool {
    if sha256_hex(bytes) == expected_sha256 {
        return true;
    }
    // Also support RawOutputRecorder JSON envelopes wrapping `raw_content`.
    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(bytes)
        && let Some(raw_content) = val.get("raw_content").and_then(serde_json::Value::as_str)
        && sha256_hex(raw_content.as_bytes()) == expected_sha256
    {
        return true;
    }
    false
}

pub struct CodeTestVerifier {
    pub verifier_id: String,
    pub commands: Vec<String>,
    pub scratch_dir: PathBuf,
    pub extra_allowed_prefixes: Vec<String>,
}

impl CodeTestVerifier {
    pub fn new(commands: Vec<String>, scratch_dir: PathBuf) -> Self {
        Self {
            verifier_id: "verifier_code_tests".to_string(),
            commands,
            scratch_dir,
            extra_allowed_prefixes: Vec::new(),
        }
    }

    pub fn with_verifier_id(mut self, id: impl Into<String>) -> Self {
        self.verifier_id = id.into();
        self
    }

    pub fn with_extra_allowed_prefixes(mut self, prefixes: Vec<String>) -> Self {
        self.extra_allowed_prefixes = prefixes;
        self
    }

    /// Runs verification commands strictly under [`VerificationShellPolicy`], returning
    /// the authentic [`ExecutionReceipt`]s and a [`ModuleResult`] containing the [`VerificationVerdict`].
    pub async fn verify(
        &self,
        state: &SharedState,
        route_id: &str,
        workspace_root: &Path,
        lock_manager: Arc<WorkspaceLockManager>,
        raw_recorder: Option<Arc<dyn RawOutputRecorder>>,
        cancel: CancellationToken,
    ) -> Result<(Vec<ExecutionReceipt>, ModuleResult), std::io::Error> {
        let policy = Arc::new(
            VerificationShellPolicy::new(self.scratch_dir.clone())
                .with_extra_prefixes(self.extra_allowed_prefixes.clone()),
        );
        let cap_policy = CapabilityPolicy::for_read_only();
        let capabilities = CapabilityRegistry::build_default(CapabilityBundleConfig {
            apply_patch_mode: ApplyPatchMode::Function,
            resource_coordinator: Some(Arc::clone(lock_manager.coordinator())),
            ..Default::default()
        });
        let router = ToolRouter::new(capabilities.build_tool_registry(
            &cap_policy,
            CapabilityExecutionTier::WorkStandard,
            Some(&[CapabilityKind::Shell]),
        ));
        let mut ctx = ToolContext::new(workspace_root.to_path_buf(), workspace_root.to_path_buf());
        ctx.role_tag = WorkerArchetype::Verifier.as_str().to_string();
        ctx.scope_id = self.verifier_id.clone();
        ctx.work_id = Some(state.run_id.clone());
        ctx.approval_policy = ApprovalPolicy::Never;
        ctx.sandbox_policy = SandboxPolicy::ReadOnly;
        ctx.capability_policy = cap_policy;
        ctx.workspace_locks = lock_manager;
        ctx.verification_shell_policy = Some(policy);
        ctx.raw_output_recorder = raw_recorder;
        ctx.cancel_token = cancel;
        let ctx = Arc::new(ctx);

        let before = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        let mut receipts = Vec::new();
        let mut evidence_items = Vec::new();
        let mut evidence_ids = Vec::new();
        let mut receipt_ids = Vec::new();
        let mut issues = Vec::new();
        let mut all_clean = true;
        let mut passed_cmds = 0usize;

        if self.commands.is_empty() {
            issues.push("no verification commands configured for CodeTestVerifier".to_string());
        }

        for (idx, cmd) in self.commands.iter().enumerate() {
            let call_id = format!("verify_cmd_{idx}");
            let res = router
                .dispatch(
                    ToolCall {
                        call_id: call_id.clone(),
                        name: "shell_command".to_string(),
                        payload: ToolPayload::Function {
                            arguments: json!({ "command": cmd }).to_string(),
                        },
                    },
                    Arc::clone(&ctx),
                )
                .await;

            let exit_code = res
                .metadata
                .get("exit_code")
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| i32::try_from(v).ok());
            let cmd_clean = res
                .metadata
                .get("workspace_remained_clean")
                .and_then(serde_json::Value::as_bool);
            if cmd_clean == Some(false) {
                all_clean = false;
                issues.push(format!("verification command '{cmd}' dirtied workspace"));
            }

            let fp_now = WorkspaceCleanlinessSnapshot::capture(workspace_root)?.fingerprint;
            let receipt_id = format!("rcpt_{}", Uuid::new_v4().simple());
            let receipt = ExecutionReceipt {
                receipt_id: receipt_id.clone(),
                run_id: state.run_id.clone(),
                worker_id: self.verifier_id.clone(),
                call_id,
                tool_name: "shell_command".to_string(),
                success: res.success,
                exit_code,
                command: Some(cmd.clone()),
                workdir: Some(workspace_root.display().to_string()),
                workspace_fingerprint_after: Some(fp_now),
                workspace_remained_clean: cmd_clean,
                raw_output_artifact_id: res
                    .metadata
                    .get("raw_artifact_ref")
                    .and_then(serde_json::Value::as_str)
                    .map(String::from),
                output_sha256: sha256_hex(res.content.as_bytes()),
                recorded_at_ms: now_epoch_ms(),
            };
            receipt_ids.push(receipt_id.clone());
            receipts.push(receipt);

            if let Some(code) = exit_code {
                let ev_id = format!("ev_cmd_{idx}_{}", &Uuid::new_v4().simple().to_string()[..6]);
                evidence_ids.push(ev_id.clone());
                evidence_items.push(EvidenceItem {
                    evidence_id: ev_id,
                    receipt_id: Some(receipt_id.clone()),
                    kind: EvidenceKind::CommandReceipt {
                        receipt_id,
                        command: cmd.clone(),
                        exit_code: code,
                    },
                    summary: format!(
                        "command `{cmd}` exited with {code} (clean={})",
                        cmd_clean.unwrap_or(false)
                    ),
                });
            }

            if res.success && cmd_clean == Some(true) {
                passed_cmds += 1;
            } else if !res.success {
                issues.push(format!(
                    "verification command `{cmd}` failed (exit_code={exit_code:?}): {}",
                    res.content.lines().next().unwrap_or("")
                ));
            } else {
                issues.push(format!(
                    "verification command `{cmd}` did not produce a clean verification receipt"
                ));
            }
        }

        let after = WorkspaceCleanlinessSnapshot::capture(workspace_root)?;
        if !before.diff(&after).is_clean() {
            all_clean = false;
            issues.push(
                "overall workspace cleanliness check detected file modifications".to_string(),
            );
        }

        let passed = issues.is_empty() && all_clean && !self.commands.is_empty();
        let score_bps = if self.commands.is_empty() {
            0
        } else {
            let raw = (passed_cmds.saturating_mul(10_000)) / self.commands.len();
            if all_clean {
                u16::try_from(raw.min(10_000)).unwrap_or(10_000)
            } else {
                0
            }
        };

        let explicit_criteria = state.goal.explicit_criteria_ids();
        let (checked_criteria, missing_criteria) = if passed {
            (explicit_criteria, Vec::new())
        } else {
            (Vec::new(), explicit_criteria)
        };

        let summary = if passed {
            format!(
                "All {} verification command(s) passed with clean workspace",
                self.commands.len()
            )
        } else {
            format!("CodeTestVerifier failed: {}", issues.join("; "))
        };

        let mut result = ModuleResult::worker(WorkerArchetype::Verifier, self.verifier_id.clone());
        result.goal_hash_assertion = Some(state.goal.immutable_hash.clone());
        result.evidence = evidence_items;
        result
            .state_patches
            .push(StatePatch::SubmitVerificationVerdict {
                verdict: VerificationVerdict {
                    verdict_id: format!("vrd_{}", Uuid::new_v4().simple()),
                    verifier_id: self.verifier_id.clone(),
                    route_id: route_id.to_string(),
                    passed,
                    score_bps,
                    verified_workspace_fingerprint: after.fingerprint,
                    workspace_remained_clean: all_clean,
                    checked_criteria,
                    missing_criteria,
                    evidence_ids,
                    receipt_ids,
                    summary,
                    blocking_issues: issues,
                    stale: false,
                    stale_reason: None,
                },
            });

        Ok((receipts, result))
    }
}

#[cfg(test)]
mod tests {
    use openo1_protocol::OrchestrationProfileKind;
    use tempfile::tempdir;

    use super::*;
    use crate::budget::EffectiveBudget;
    use crate::types::CriterionOrigin;
    use crate::types::GoalCriterion;
    use crate::types::ImmutableGoal;
    use crate::types::OrchestrationProfile;
    use crate::types::TaskKind;
    use crate::types::VerificationMode;

    #[test]
    fn investigation_citation_verifier_checks_disk_lines_and_hashes() {
        let dir = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("lib.rs"), "pub fn alpha() {}\npub fn beta() {}\n").unwrap();
        let snap = WorkspaceCleanlinessSnapshot::capture(root).unwrap();

        let goal = ImmutableGoal::new(
            "g-cit",
            "Audit alpha()",
            TaskKind::Investigation,
            VerificationMode::CitationAndEvidence,
            vec![GoalCriterion {
                id: "c1".into(),
                description: "cite alpha".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        let mut state = SharedState::new(
            "run-cit",
            goal,
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost),
            EffectiveBudget::default(),
            snap.fingerprint.clone(),
        );

        // Valid citation passes
        let mut ev_ok = ModuleResult::worker(WorkerArchetype::Investigator, "inv_1");
        ev_ok.evidence.push(EvidenceItem {
            evidence_id: "ev1".into(),
            receipt_id: None,
            kind: EvidenceKind::FileLineCitation {
                path: PathBuf::from("lib.rs"),
                start_line: 1,
                end_line: 1,
                excerpt_sha256: sha256_hex(b"pub fn alpha() {}"),
            },
            summary: "alpha definition".into(),
        });
        state.apply_module_result(ev_ok).unwrap();

        let verifier = InvestigationCitationVerifier::default();
        let res_ok = verifier.verify(&state, "route_main", root).unwrap();
        state.apply_module_result(res_ok).unwrap();
        assert!(state.latest_valid_verdict_for("route_main").unwrap().passed);

        // Tampered hash fails
        let mut ev_bad = ModuleResult::worker(WorkerArchetype::Investigator, "inv_1");
        ev_bad.evidence.push(EvidenceItem {
            evidence_id: "ev2".into(),
            receipt_id: None,
            kind: EvidenceKind::FileLineCitation {
                path: PathBuf::from("lib.rs"),
                start_line: 2,
                end_line: 2,
                excerpt_sha256: "deadbeef".into(),
            },
            summary: "wrong hash".into(),
        });
        state.apply_module_result(ev_bad).unwrap();

        let res_bad = verifier.verify(&state, "route_main", root).unwrap();
        state.apply_module_result(res_bad).unwrap();
        assert!(!state.latest_valid_verdict_for("route_main").unwrap().passed);
    }

    #[tokio::test]
    async fn code_test_verifier_runs_allowlisted_commands_and_rejects_disallowed() {
        let dir = tempdir().unwrap();
        let scratch = tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("a.txt"), "hello\n").unwrap();
        let snap = WorkspaceCleanlinessSnapshot::capture(root).unwrap();

        let goal = ImmutableGoal::new(
            "g-code",
            "Verify echo check",
            TaskKind::Coding,
            VerificationMode::CodeAndTests,
            vec![GoalCriterion {
                id: "c1".into(),
                description: "echo check passes".into(),
                origin: CriterionOrigin::UserExplicit,
                required_for_completion: true,
            }],
        );
        let mut state = SharedState::new(
            "run-code",
            goal,
            OrchestrationProfile::for_kind(OrchestrationProfileKind::Boost),
            EffectiveBudget::default(),
            snap.fingerprint,
        );

        let verifier = CodeTestVerifier::new(
            vec!["echo code_verify_ok".to_string()],
            scratch.path().to_path_buf(),
        );
        let (receipts, mod_res) = verifier
            .verify(
                &state,
                "route_main",
                root,
                Arc::new(WorkspaceLockManager::new()),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();

        for r in receipts {
            state.record_runtime_receipt(r);
        }
        state.apply_module_result(mod_res).unwrap();
        let verdict = state.latest_valid_verdict_for("route_main").unwrap();
        assert!(verdict.passed);
        assert!(verdict.workspace_remained_clean);
        assert_eq!(verdict.score_bps, 10_000);

        // Disallowed command (redirection) fails verification cleanly!
        let bad_verifier = CodeTestVerifier::new(
            vec!["echo dirty > stray.txt".to_string()],
            scratch.path().to_path_buf(),
        );
        let (bad_receipts, bad_res) = bad_verifier
            .verify(
                &state,
                "route_main",
                root,
                Arc::new(WorkspaceLockManager::new()),
                None,
                CancellationToken::new(),
            )
            .await
            .unwrap();
        for r in bad_receipts {
            state.record_runtime_receipt(r);
        }
        state.apply_module_result(bad_res).unwrap();
        assert!(!state.latest_valid_verdict_for("route_main").unwrap().passed);
        assert!(!root.join("stray.txt").exists());
    }
}
