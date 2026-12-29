use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use openo1_protocol::CapabilityPolicy;
use openo1_tools::ApplyPatchMode;
use openo1_tools::ApprovalRequirement;
use openo1_tools::CapabilityBundleConfig;
use openo1_tools::CapabilityRegistry;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::ExecutionTier as CapabilityExecutionTier;
use openo1_tools::FunctionToolSpec;
use openo1_tools::MutationDomain;
use openo1_tools::ToolError;
use openo1_tools::ToolHandler;
use openo1_tools::ToolInvocation;
use openo1_tools::ToolPayload;
use openo1_tools::ToolRegistry;
use openo1_tools::ToolResult;
use openo1_tools::ToolSpec;
use openo1_tools::handlers::ApplyPatchHandler;
use serde::Deserialize;
use serde_json::json;
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::types::BlockerRecord;
use crate::types::BlockerSeverity;
use crate::types::CapabilityGapRecord;
use crate::types::ClaimRecord;
use crate::types::EvidenceItem;
use crate::types::ExecutionTier;
use crate::types::NextAction;
use crate::types::ProblemMap;
use crate::types::ToolAccessScope;
use crate::types::VerificationVerdict;
use crate::types::WorkerArchetype;
use crate::types::WorkerReport;

#[derive(Debug, Clone)]
pub enum HostControlSignal {
    ProblemMapSubmitted {
        worker_id: String,
        problem_map: ProblemMap,
    },
    WorkerReportSubmitted {
        worker_id: String,
        report: WorkerReport,
        evidence: Vec<EvidenceItem>,
    },
    VerificationVerdictSubmitted {
        worker_id: String,
        verdict: VerificationVerdict,
        evidence: Vec<EvidenceItem>,
    },
    ProgressReported {
        worker_id: String,
        phase: String,
        summary: String,
        percent_bps: u16,
    },
    BlockerEscalated {
        worker_id: String,
        blocker: BlockerRecord,
    },
    CapabilityGapReported {
        worker_id: String,
        gap: CapabilityGapRecord,
    },
}

#[derive(Clone)]
pub struct HostToolContext {
    pub worker_id: String,
    pub route_id: String,
    pub node_id: String,
    pub archetype: WorkerArchetype,
    pub signal_tx: mpsc::UnboundedSender<HostControlSignal>,
    pub terminal_submitted: Arc<AtomicBool>,
}

fn parse_fn_json<T: for<'de> Deserialize<'de>>(
    tool_name: &str,
    payload: &ToolPayload,
) -> Result<T, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(format!(
            "{tool_name} expects JSON function arguments"
        )));
    };
    serde_json::from_str(arguments)
        .map_err(|err| ToolError::RespondToModel(format!("invalid {tool_name} arguments: {err}")))
}

/// Preserve the caller's references and append each new ID once in input order.
fn with_evidence_ids(mut ids: Vec<String>, evidence: &[EvidenceItem]) -> Vec<String> {
    if evidence.is_empty() {
        return ids;
    }
    // Only index submitted items, even when a report cites a long history.
    let mut missing: HashSet<_> = evidence
        .iter()
        .map(|item| item.evidence_id.as_str())
        .collect();
    for id in &ids {
        missing.remove(id.as_str());
        if missing.is_empty() {
            return ids;
        }
    }
    ids.reserve(missing.len());
    for item in evidence {
        if missing.remove(item.evidence_id.as_str()) {
            ids.push(item.evidence_id.clone());
            if missing.is_empty() {
                break;
            }
        }
    }
    ids
}

fn independent_branch_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "branch_id": { "type": "string" },
            "title": { "type": "string" },
            "objective": { "type": "string" },
            "archetype": {
                "type": "string",
                "enum": ["planner", "investigator", "implementer", "verifier", "adversarial_critic", "math_prover", "synthesizer"]
            },
            "target_paths": { "type": "array", "items": { "type": "string" } },
            "depends_on": { "type": "array", "items": { "type": "string" } }
        },
        "required": ["branch_id", "title", "objective", "archetype"]
    })
}

fn claim_record_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "claim_id": { "type": "string" },
            "statement": { "type": "string" },
            "supporting_evidence_ids": { "type": "array", "items": { "type": "string" } },
            "confidence_bps": { "type": "integer", "minimum": 0, "maximum": 10000 }
        },
        "required": ["claim_id", "statement", "confidence_bps"]
    })
}

fn evidence_item_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "evidence_id": { "type": "string" },
            "receipt_id": { "type": ["string", "null"] },
            "kind": {
                "oneOf": [
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["file_line_citation"] },
                            "path": { "type": "string" },
                            "start_line": { "type": "integer", "minimum": 0 },
                            "end_line": { "type": "integer", "minimum": 0 },
                            "excerpt_sha256": { "type": "string" }
                        },
                        "required": ["kind", "path", "start_line", "end_line", "excerpt_sha256"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["command_receipt"] },
                            "receipt_id": { "type": "string" },
                            "command": { "type": "string" },
                            "exit_code": { "type": "integer" }
                        },
                        "required": ["kind", "receipt_id", "command", "exit_code"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["patch_diff_receipt"] },
                            "receipt_id": { "type": "string" },
                            "affected_paths": { "type": "array", "items": { "type": "string" } },
                            "diff_artifact_id": { "type": ["string", "null"] }
                        },
                        "required": ["kind", "receipt_id", "affected_paths"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["math_verification"] },
                            "level": {
                                "type": "string",
                                "enum": ["formal_proof", "symbolic_identity", "numeric_sample"]
                            },
                            "tool": { "type": "string" },
                            "statement": { "type": "string" },
                            "artifact_id": { "type": ["string", "null"] }
                        },
                        "required": ["kind", "level", "tool", "statement"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["counterexample"] },
                            "target_hypothesis": { "type": "string" },
                            "description": { "type": "string" },
                            "witness": { "type": "string" }
                        },
                        "required": ["kind", "target_hypothesis", "description", "witness"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["web_citation"] },
                            "url": { "type": "string" },
                            "title": { "type": ["string", "null"] },
                            "fetched_at_ms": { "type": "integer", "minimum": 0 },
                            "content_sha256": { "type": "string" },
                            "artifact_id": { "type": ["string", "null"] }
                        },
                        "required": ["kind", "url", "fetched_at_ms", "content_sha256"]
                    },
                    {
                        "type": "object",
                        "properties": {
                            "kind": { "enum": ["visual_observation"] },
                            "source": { "type": "string" },
                            "artifact_id": { "type": "string" },
                            "mime_type": { "type": ["string", "null"] },
                            "width": { "type": ["integer", "null"], "minimum": 0 },
                            "height": { "type": ["integer", "null"], "minimum": 0 },
                            "caption": { "type": ["string", "null"] }
                        },
                        "required": ["kind", "source", "artifact_id"]
                    }
                ]
            },
            "summary": { "type": "string" }
        },
        "required": ["evidence_id", "kind", "summary"]
    })
}

fn blocker_record_schema() -> serde_json::Value {
    json!({
        "type": "object",
        "properties": {
            "blocker_id": { "type": "string" },
            "route_id": { "type": "string" },
            "description": { "type": "string" },
            "severity": { "type": "string", "enum": ["low", "medium", "high", "critical"] },
            "resolved": { "type": "boolean" },
            "resolution_note": { "type": ["string", "null"] }
        },
        "required": ["blocker_id", "route_id", "description", "severity", "resolved"]
    })
}

fn next_action_schema() -> serde_json::Value {
    json!({
        "oneOf": [
            {
                "type": "object",
                "properties": {
                    "kind": { "enum": ["continue_route"] },
                    "route_id": { "type": "string" },
                    "note": { "type": "string" }
                },
                "required": ["kind", "route_id", "note"]
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "enum": ["request_verification"] },
                    "route_id": { "type": "string" }
                },
                "required": ["kind", "route_id"]
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "enum": ["invoke_repair"] },
                    "route_id": { "type": "string" },
                    "reason": { "type": "string" }
                },
                "required": ["kind", "route_id", "reason"]
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "enum": ["fork_route"] },
                    "parent_route_id": { "type": "string" },
                    "hypothesis": { "type": "string" }
                },
                "required": ["kind", "parent_route_id", "hypothesis"]
            },
            {
                "type": "object",
                "properties": {
                    "kind": { "enum": ["propose_final"] },
                    "route_id": { "type": "string" }
                },
                "required": ["kind", "route_id"]
            }
        ]
    })
}

pub struct SubmitProblemMapTool {
    ctx: HostToolContext,
}

#[async_trait]
impl ToolHandler for SubmitProblemMapTool {
    fn name(&self) -> &'static str {
        "submit_problem_map"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "submit_problem_map".to_string(),
            description: "Submits the structured ProblemMap for DecompositionGate evaluation."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "objectives": { "type": "array", "items": { "type": "string" } },
                    "unknowns": { "type": "array", "items": { "type": "string" } },
                    "hypotheses": { "type": "array", "items": { "type": "string" } },
                    "evidence_needs": { "type": "array", "items": { "type": "string" } },
                    "dependencies": { "type": "array", "items": { "type": "string" } },
                    "independent_branches": { "type": "array", "items": independent_branch_schema() },
                    "verification_needs": { "type": "array", "items": { "type": "string" } },
                    "risks": { "type": "array", "items": { "type": "string" } },
                    "single_branch_justification": { "type": ["string", "null"] }
                },
                "required": ["objectives", "unknowns", "hypotheses", "evidence_needs", "verification_needs"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let map: ProblemMap = parse_fn_json(self.name(), &invocation.payload)?;
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::ProblemMapSubmitted {
                worker_id: self.ctx.worker_id.clone(),
                problem_map: map,
            });
        self.ctx.terminal_submitted.store(true, Ordering::SeqCst);
        Ok(ToolResult::ok("ProblemMap submitted to runtime."))
    }
}

#[derive(Deserialize)]
struct SubmitWorkerReportArgs {
    summary: String,
    #[serde(default)]
    claims: Vec<ClaimRecord>,
    #[serde(default)]
    evidence: Vec<EvidenceItem>,
    #[serde(default)]
    evidence_ids: Vec<String>,
    #[serde(default)]
    receipt_ids: Vec<String>,
    /// Strictly required (no default): workers must explicitly report remaining gaps.
    remaining_gaps: Vec<String>,
    #[serde(default)]
    artifacts: Vec<String>,
    #[serde(default)]
    blockers: Vec<BlockerRecord>,
    #[serde(default)]
    proposed_next_actions: Vec<NextAction>,
}

pub struct SubmitWorkerReportTool {
    ctx: HostToolContext,
}

#[async_trait]
impl ToolHandler for SubmitWorkerReportTool {
    fn name(&self) -> &'static str {
        "submit_worker_report"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "submit_worker_report".to_string(),
            description: "Submits candidate findings, evidence, receipt IDs, and mandatory remaining_gaps to the center runtime.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "summary": { "type": "string" },
                    "claims": { "type": "array", "items": claim_record_schema() },
                    "evidence": { "type": "array", "items": evidence_item_schema() },
                    "evidence_ids": { "type": "array", "items": { "type": "string" } },
                    "receipt_ids": { "type": "array", "items": { "type": "string" } },
                    "remaining_gaps": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "REQUIRED: unresolved gaps or empty list if none."
                    },
                    "artifacts": { "type": "array", "items": { "type": "string" } },
                    "blockers": { "type": "array", "items": blocker_record_schema() },
                    "proposed_next_actions": { "type": "array", "items": next_action_schema() }
                },
                "required": ["summary", "remaining_gaps"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: SubmitWorkerReportArgs = parse_fn_json(self.name(), &invocation.payload)?;
        let evidence_ids = with_evidence_ids(args.evidence_ids, &args.evidence);
        let report = WorkerReport {
            report_id: format!("rpt_{}", Uuid::new_v4().simple()),
            worker_id: self.ctx.worker_id.clone(),
            route_id: self.ctx.route_id.clone(),
            node_id: self.ctx.node_id.clone(),
            archetype: self.ctx.archetype,
            summary: args.summary,
            claims: args.claims,
            evidence_ids,
            receipt_ids: args.receipt_ids,
            remaining_gaps: args.remaining_gaps,
            artifacts: args.artifacts,
            blockers: args.blockers,
            proposed_next_actions: args.proposed_next_actions,
        };
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::WorkerReportSubmitted {
                worker_id: self.ctx.worker_id.clone(),
                report,
                evidence: args.evidence,
            });
        self.ctx.terminal_submitted.store(true, Ordering::SeqCst);
        Ok(ToolResult::ok(
            "WorkerReport submitted to central runtime for invariant & gate checking.",
        ))
    }
}

#[derive(Deserialize)]
struct SubmitVerificationVerdictArgs {
    passed: bool,
    score_bps: u16,
    verified_workspace_fingerprint: String,
    workspace_remained_clean: bool,
    #[serde(default)]
    checked_criteria: Vec<String>,
    #[serde(default)]
    missing_criteria: Vec<String>,
    #[serde(default)]
    evidence: Vec<EvidenceItem>,
    #[serde(default)]
    evidence_ids: Vec<String>,
    #[serde(default)]
    receipt_ids: Vec<String>,
    summary: String,
    #[serde(default)]
    blocking_issues: Vec<String>,
}

pub struct SubmitVerificationVerdictTool {
    ctx: HostToolContext,
}

#[async_trait]
impl ToolHandler for SubmitVerificationVerdictTool {
    fn name(&self) -> &'static str {
        "submit_verification_verdict"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "submit_verification_verdict".to_string(),
            description: "Submits an independent VerificationVerdict bound to workspace fingerprint and cleanliness.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "passed": { "type": "boolean" },
                    "score_bps": { "type": "integer", "minimum": 0, "maximum": 10000 },
                    "verified_workspace_fingerprint": { "type": "string" },
                    "workspace_remained_clean": { "type": "boolean" },
                    "checked_criteria": { "type": "array", "items": { "type": "string" } },
                    "missing_criteria": { "type": "array", "items": { "type": "string" } },
                    "evidence": { "type": "array", "items": evidence_item_schema() },
                    "evidence_ids": { "type": "array", "items": { "type": "string" } },
                    "receipt_ids": { "type": "array", "items": { "type": "string" } },
                    "summary": { "type": "string" },
                    "blocking_issues": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["passed", "score_bps", "verified_workspace_fingerprint", "workspace_remained_clean", "summary"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: SubmitVerificationVerdictArgs = parse_fn_json(self.name(), &invocation.payload)?;
        if args.score_bps > 10_000 {
            return Err(ToolError::RespondToModel(format!(
                "invalid score_bps {} (must be 0..=10000)",
                args.score_bps
            )));
        }
        let evidence_ids = with_evidence_ids(args.evidence_ids, &args.evidence);
        let verdict = VerificationVerdict {
            verdict_id: format!("vrd_{}", Uuid::new_v4().simple()),
            verifier_id: self.ctx.worker_id.clone(),
            route_id: self.ctx.route_id.clone(),
            passed: args.passed,
            score_bps: args.score_bps,
            verified_workspace_fingerprint: args.verified_workspace_fingerprint,
            workspace_remained_clean: args.workspace_remained_clean,
            checked_criteria: args.checked_criteria,
            missing_criteria: args.missing_criteria,
            evidence_ids,
            receipt_ids: args.receipt_ids,
            summary: args.summary,
            blocking_issues: args.blocking_issues,
            stale: false,
            stale_reason: None,
        };
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::VerificationVerdictSubmitted {
                worker_id: self.ctx.worker_id.clone(),
                verdict,
                evidence: args.evidence,
            });
        self.ctx.terminal_submitted.store(true, Ordering::SeqCst);
        Ok(ToolResult::ok("VerificationVerdict submitted to runtime."))
    }
}

#[derive(Deserialize)]
struct ReportProgressArgs {
    phase: String,
    summary: String,
    #[serde(default)]
    percent_bps: u16,
}

pub struct ReportProgressTool {
    ctx: HostToolContext,
}

#[async_trait]
impl ToolHandler for ReportProgressTool {
    fn name(&self) -> &'static str {
        "report_progress"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "report_progress".to_string(),
            description: "Pushes structured mid-run progress to the parent SubagentSupervisor."
                .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "phase": { "type": "string" },
                    "summary": { "type": "string" },
                    "percent_bps": { "type": "integer", "minimum": 0, "maximum": 10000 }
                },
                "required": ["phase", "summary"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ReportProgressArgs = parse_fn_json(self.name(), &invocation.payload)?;
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::ProgressReported {
                worker_id: self.ctx.worker_id.clone(),
                phase: args.phase,
                summary: args.summary,
                percent_bps: args.percent_bps.min(10_000),
            });
        Ok(ToolResult::ok("Progress reported."))
    }
}

#[derive(Deserialize)]
struct EscalateBlockerArgs {
    description: String,
    #[serde(default = "default_blocker_severity")]
    severity: BlockerSeverity,
}

fn default_blocker_severity() -> BlockerSeverity {
    BlockerSeverity::High
}

pub struct EscalateBlockerTool {
    ctx: HostToolContext,
}

#[async_trait]
impl ToolHandler for EscalateBlockerTool {
    fn name(&self) -> &'static str {
        "escalate_blocker"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "escalate_blocker".to_string(),
            description: "Escalates an unresolved blocker to the central runtime.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "description": { "type": "string" },
                    "severity": { "type": "string", "enum": ["low", "medium", "high", "critical"] }
                },
                "required": ["description"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: EscalateBlockerArgs = parse_fn_json(self.name(), &invocation.payload)?;
        let blocker = BlockerRecord {
            blocker_id: format!("blk_{}", Uuid::new_v4().simple()),
            route_id: self.ctx.route_id.clone(),
            description: args.description,
            severity: args.severity,
            resolved: false,
            resolution_note: None,
        };
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::BlockerEscalated {
                worker_id: self.ctx.worker_id.clone(),
                blocker,
            });
        Ok(ToolResult::ok("Blocker escalated to runtime."))
    }
}

#[derive(Deserialize)]
struct ReportCapabilityGapArgs {
    requested_capability: String,
    requested_tier: ExecutionTier,
    justification: String,
}

pub struct ReportCapabilityGapTool {
    ctx: HostToolContext,
    current_tier: ExecutionTier,
}

#[async_trait]
impl ToolHandler for ReportCapabilityGapTool {
    fn name(&self) -> &'static str {
        "report_capability_gap"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "report_capability_gap".to_string(),
            description:
                "Requests a higher execution tier or missing capability with structured justification."
                    .to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "requested_capability": { "type": "string" },
                    "requested_tier": {
                        "type": "string",
                        "enum": ["tier0_direct_tool", "tier1_isolate", "tier2_ephemeral_container", "tier3_persistent"]
                    },
                    "justification": { "type": "string" }
                },
                "required": ["requested_capability", "requested_tier", "justification"]
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ReportCapabilityGapArgs = parse_fn_json(self.name(), &invocation.payload)?;
        let gap = CapabilityGapRecord {
            gap_id: format!("gap_{}", Uuid::new_v4().simple()),
            worker_id: self.ctx.worker_id.clone(),
            requested_capability: args.requested_capability,
            current_tier: self.current_tier,
            requested_tier: args.requested_tier,
            justification: args.justification,
        };
        let _ = self
            .ctx
            .signal_tx
            .send(HostControlSignal::CapabilityGapReported {
                worker_id: self.ctx.worker_id.clone(),
                gap,
            });
        Ok(ToolResult::ok(
            "Capability gap recorded for Execution Broker evaluation.",
        ))
    }
}

/// Builds a worker-scoped [`ToolRegistry`] from a shared [`CapabilityRegistry`] honoring
/// `policy`, `max_tier`, `apply_patch_mode`, `scope.allowed_tools`, and Host Control Tools.
pub fn build_worker_registry_from_capabilities(
    scope: &ToolAccessScope,
    capabilities: &CapabilityRegistry,
    policy: &CapabilityPolicy,
    max_tier: CapabilityExecutionTier,
    apply_patch_mode: ApplyPatchMode,
    host_ctx: HostToolContext,
) -> ToolRegistry {
    let available = capabilities.build_tool_registry(policy, max_tier, None);
    let mut registry = ToolRegistry::new();

    for name in available.names() {
        if scope.allowed_tools.contains(&name)
            && let Some(handler) = available.get(&name)
        {
            if name == "apply_patch" {
                registry.register(Arc::new(ApplyPatchHandler::new(apply_patch_mode)));
            } else {
                registry.register(Arc::clone(handler));
            }
        }
    }

    let control_handlers: Vec<Arc<dyn ToolHandler>> = vec![
        Arc::new(SubmitProblemMapTool {
            ctx: host_ctx.clone(),
        }),
        Arc::new(SubmitWorkerReportTool {
            ctx: host_ctx.clone(),
        }),
        Arc::new(SubmitVerificationVerdictTool {
            ctx: host_ctx.clone(),
        }),
        Arc::new(ReportProgressTool {
            ctx: host_ctx.clone(),
        }),
        Arc::new(EscalateBlockerTool {
            ctx: host_ctx.clone(),
        }),
        Arc::new(ReportCapabilityGapTool {
            ctx: host_ctx,
            current_tier: scope.execution_tier,
        }),
    ];

    for handler in control_handlers {
        if scope.allowed_tools.contains(handler.name()) {
            registry.register(handler);
        }
    }

    registry
}

/// Convenience wrapper building a worker-scoped [`ToolRegistry`] from default capabilities.
pub fn build_worker_registry(
    scope: &ToolAccessScope,
    apply_patch_mode: ApplyPatchMode,
    host_ctx: HostToolContext,
) -> ToolRegistry {
    let capabilities = CapabilityRegistry::build_default(CapabilityBundleConfig {
        apply_patch_mode,
        ..Default::default()
    });
    let policy = if scope.read_only_only {
        CapabilityPolicy::for_read_only()
    } else {
        CapabilityPolicy::for_restricted()
    };
    build_worker_registry_from_capabilities(
        scope,
        &capabilities,
        &policy,
        CapabilityExecutionTier::WorkBoost,
        apply_patch_mode,
        host_ctx,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn out_of_range_score_is_retryable_and_evidence_keeps_reference_order() {
        let (signal_tx, mut signals) = mpsc::unbounded_channel();
        let submitted = Arc::new(AtomicBool::new(false));
        let tool = SubmitVerificationVerdictTool {
            ctx: HostToolContext {
                worker_id: "reviewer".into(),
                route_id: "route_main".into(),
                node_id: "verify".into(),
                archetype: WorkerArchetype::Verifier,
                signal_tx,
                terminal_submitted: submitted.clone(),
            },
        };
        let invocation = |score: u16| {
            let evidence = ["z", "a", "z", "b"].map(|id| {
                json!({
                    "evidence_id": id, "summary":"line",
                    "kind":{"kind":"file_line_citation", "path":"src.rs",
                            "start_line":1, "end_line":1,"excerpt_sha256":"abc"}
                })
            });
            ToolInvocation {
                call_id: "verdict".into(),
                tool_name: tool.name().into(),
                context: Arc::new(openo1_tools::ToolContext::new(".".into(), ".".into())),
                payload: ToolPayload::Function {
                    arguments: json!({
                        "passed":true, "score_bps":score, "verified_workspace_fingerprint":"fp",
                        "workspace_remained_clean":true, "summary":"checked",
                        "evidence_ids":["c","a"], "evidence": evidence
                    })
                    .to_string(),
                },
            }
        };
        assert!(matches!(
            tool.handle(invocation(10_001)).await,
            Err(ToolError::RespondToModel(message)) if message.contains("score_bps")
        ));
        assert!(signals.try_recv().is_err());
        assert!(!submitted.load(Ordering::SeqCst));
        tool.handle(invocation(10_000)).await.unwrap();
        assert!(submitted.load(Ordering::SeqCst));
        let HostControlSignal::VerificationVerdictSubmitted { verdict, .. } =
            signals.try_recv().unwrap()
        else {
            panic!("expected a verdict");
        };
        assert_eq!(verdict.score_bps, 10_000);
        assert_eq!(verdict.evidence_ids, ["c", "a", "z", "b"]);
    }
}
