use async_trait::async_trait;
use openo1_protocol::BlockerSource;
use openo1_protocol::EventMsg;
use openo1_protocol::TimelineTextRole;
use openo1_protocol::take_bytes_at_char_boundary;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

const MAX_PHASE_BYTES: usize = 120;
const MAX_SUMMARY_BYTES: usize = 600;
const MAX_EVIDENCE_REFS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum MilestoneStatus {
    Started,
    Progress,
    Pivoted,
    Verified,
    Blocked,
}

impl MilestoneStatus {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Started => "started",
            Self::Progress => "progress",
            Self::Pivoted => "pivoted",
            Self::Verified => "verified",
            Self::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmitMilestoneArgs {
    phase: String,
    summary: String,
    status: MilestoneStatus,
    #[serde(default)]
    evidence_refs: Vec<String>,
    #[serde(default)]
    blocker_source: Option<BlockerSource>,
}

/// Shared Chat/Work tool that emits a persistent, structured timeline milestone
/// (`EventMsg::AgentMessage { role: Some(TimelineTextRole::Milestone) }`).
///
/// Validates `evidence_refs` in O(1) per entry against `ToolContext::valid_receipt_ids`
/// when present, and forwards Work milestones to `ToolContext::milestone_observer`
/// so `WorkCallbackPolicy::ReportOnMilestone` reports back to the parent Chat.
pub struct EmitMilestoneHandler;

#[async_trait]
impl ToolHandler for EmitMilestoneHandler {
    fn name(&self) -> &'static str {
        "emit_milestone"
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().to_string(),
            description: "Emit a persistent, structured milestone onto the main timeline after completing a verifiable stage, pivoting hypotheses, verifying a finding, or hitting a visible blocker in a normal (non-/goal) task. All supplied `evidence_refs` must match real receipt/call/artifact IDs observed earlier in this turn or run.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "phase": {
                        "type": "string",
                        "description": "Short stage name (e.g. 'Structure Audit', 'Root Cause Verified')."
                    },
                    "summary": {
                        "type": "string",
                        "description": "Concise factual summary of what changed, was confirmed, or is blocked."
                    },
                    "status": {
                        "type": "string",
                        "enum": ["started", "progress", "pivoted", "verified", "blocked"],
                        "description": "Lifecycle status of this milestone."
                    },
                    "evidence_refs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "maxItems": MAX_EVIDENCE_REFS,
                        "description": "Optional real receipt/call/artifact IDs observed earlier in this turn or run."
                    },
                    "blocker_source": {
                        "type": "string",
                        "enum": ["user_instruction", "permission_policy", "skill_rule", "auto_review", "technical_failure"],
                        "description": "Optional attribution when status is 'blocked'."
                    }
                },
                "required": ["phase", "summary", "status"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::ReadOnly(Vec::new())
    }

    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(ToolError::RespondToModel(
                "emit_milestone expects JSON function arguments".to_string(),
            ));
        };
        let args: EmitMilestoneArgs = serde_json::from_str(&arguments)
            .map_err(|e| ToolError::RespondToModel(format!("invalid emit_milestone arguments: {e}")))?;

        let phase = take_bytes_at_char_boundary(args.phase.trim(), MAX_PHASE_BYTES).to_string();
        let summary = take_bytes_at_char_boundary(args.summary.trim(), MAX_SUMMARY_BYTES).to_string();
        if phase.is_empty() || summary.is_empty() {
            return Err(ToolError::RespondToModel(
                "emit_milestone requires non-empty `phase` and `summary`".to_string(),
            ));
        }
        if args.evidence_refs.len() > MAX_EVIDENCE_REFS {
            return Err(ToolError::RespondToModel(format!(
                "emit_milestone accepts at most {MAX_EVIDENCE_REFS} evidence_refs"
            )));
        }

        let mut cleaned_refs = Vec::with_capacity(args.evidence_refs.len());
        let mut invalid_refs = Vec::new();
        {
            let guard = invocation
                .context
                .valid_receipt_ids
                .as_ref()
                .map(|set| set.read().unwrap_or_else(std::sync::PoisonError::into_inner));
            for raw in &args.evidence_refs {
                let r = raw.trim();
                if r.is_empty() {
                    continue;
                }
                if let Some(ref valid_set) = guard
                    && !valid_set.contains(r)
                {
                    invalid_refs.push(r.to_string());
                    continue;
                }
                if !cleaned_refs.iter().any(|existing: &String| existing == r) {
                    cleaned_refs.push(r.to_string());
                }
            }
        }
        if !invalid_refs.is_empty() {
            return Err(ToolError::RespondToModel(format!(
                "emit_milestone rejected unverified evidence_refs not observed in this turn/run: {}",
                invalid_refs.join(", ")
            )));
        }

        let status_str = args.status.as_str();
        let blocker_src = if args.status == MilestoneStatus::Blocked {
            args.blocker_source
        } else {
            None
        };

        let mut formatted = format!("[{status_str}] {phase} — {summary}");
        if let Some(src) = blocker_src {
            formatted.push_str(&format!(" [blocker_source={}]", src.as_str()));
        }
        if !cleaned_refs.is_empty() {
            formatted.push_str(&format!(" (evidence: {})", cleaned_refs.join(", ")));
        }

        invocation
            .context
            .event_emitter
            .emit(EventMsg::AgentMessage {
                message: formatted.clone(),
                role: Some(TimelineTextRole::Milestone),
            })
            .await;

        if let Some(observer) = &invocation.context.milestone_observer {
            observer
                .on_milestone(&phase, &summary, status_str, &cleaned_refs, blocker_src)
                .await;
        }

        let mut meta = json!({
            "milestone": {
                "phase": phase,
                "summary": summary,
                "status": status_str,
                "evidence_refs": cleaned_refs,
            }
        });
        if let Some(src) = blocker_src {
            meta["milestone"]["blocker_source"] = json!(src.as_str());
            meta["blocker_source"] = json!(src.as_str());
        }

        Ok(ToolResult::ok_with_metadata(
            format!("Milestone recorded: {formatted}"),
            meta,
        ))
    }
}
