use std::path::PathBuf;

use async_trait::async_trait;
use openo1_apply_patch::ApplyPatchError;
use openo1_apply_patch::Hunk;
use openo1_apply_patch::ParseError;
use openo1_apply_patch::apply_hunks_with_verified_paths;
use openo1_apply_patch::is_within_allowed_roots;
use openo1_apply_patch::parse_patch;
use openo1_apply_patch::verify_patch_paths;
use openo1_protocol::ApprovalPolicy;
use openo1_protocol::CapabilityKind;
use openo1_protocol::SandboxPolicy;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::locks::resolve_effective_workdir;
use crate::orchestrator::ApprovalRequirement;
use crate::orchestrator::ToolOrchestrator;
use crate::registry::BlockingCommit;
use crate::registry::ToolHandler;
use crate::spec::ApplyPatchMode;
use crate::spec::FreeformToolFormat;
use crate::spec::FreeformToolSpec;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

const APPLY_PATCH_LARK_GRAMMAR: &str = include_str!("../../assets/apply_patch.lark");

#[derive(Debug, Clone, Copy)]
pub struct ApplyPatchHandler {
    mode: ApplyPatchMode,
}

impl ApplyPatchHandler {
    pub fn new(mode: ApplyPatchMode) -> Self {
        Self { mode }
    }
}

#[derive(Deserialize)]
struct ApplyPatchJsonArgs {
    #[serde(alias = "input")]
    patch: String,
}

fn extract_patch_text(invocation: &ToolInvocation) -> Result<std::borrow::Cow<'_, str>, ToolError> {
    match &invocation.payload {
        ToolPayload::Custom { input } => Ok(input.as_str().into()),
        ToolPayload::Function { arguments } => {
            let parsed: ApplyPatchJsonArgs = serde_json::from_str(arguments).map_err(|err| {
                if invocation.context.patch_observer.is_some() {
                    ToolError::RespondToModel(format!(
                        "invalid apply_patch arguments at line {}, column {}",
                        err.line(),
                        err.column(),
                    ))
                } else {
                    ToolError::RespondToModel(format!(
                        "failed to parse apply_patch arguments: {err}"
                    ))
                }
            })?;
            Ok(parsed.patch.into())
        }
    }
}

struct PatchCommit {
    hunks: Vec<Hunk>,
    resolved_paths: Vec<PathBuf>,
}

fn parse_and_collect(invocation: &ToolInvocation) -> Result<PatchCommit, ToolError> {
    let raw_patch = extract_patch_text(invocation)?;
    let parsed = parse_patch(&raw_patch).map_err(|err| {
        if invocation.context.patch_observer.is_some()
            && let ParseError::InvalidHunkError { line_number, .. } = &err
        {
            return ToolError::RespondToModel(format!(
                "apply_patch verification failed: invalid hunk at line {line_number}"
            ));
        }
        ToolError::RespondToModel(format!("apply_patch verification failed: {err}"))
    })?;
    if parsed.hunks.is_empty() {
        return Err(ToolError::RespondToModel(
            "apply_patch verification failed: patch contains no file operations".to_string(),
        ));
    }
    let resolved_paths =
        verify_patch_paths(&parsed.hunks, &invocation.context.cwd, &[]).map_err(|err| {
            ToolError::RespondToModel(format!("apply_patch verification failed: {err}"))
        })?;
    Ok(PatchCommit {
        hunks: parsed.hunks,
        resolved_paths,
    })
}

#[async_trait]
impl ToolHandler for ApplyPatchHandler {
    fn name(&self) -> &'static str {
        "apply_patch"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Workspace)
    }

    fn spec(&self) -> ToolSpec {
        match self.mode {
            ApplyPatchMode::Freeform => ToolSpec::Freeform(FreeformToolSpec {
                name: "apply_patch".to_string(),
                description: "The `apply_patch` tool can be used to edit files. This is a FREEFORM tool, so do not wrap the patch in JSON.".to_string(),
                format: FreeformToolFormat {
                    r#type: "grammar".to_string(),
                    syntax: "lark".to_string(),
                    definition: APPLY_PATCH_LARK_GRAMMAR.to_string(),
                },
            }),
            ApplyPatchMode::Function => ToolSpec::Function(FunctionToolSpec {
                name: "apply_patch".to_string(),
                description: "Apply a structured patch using the Codex `*** Begin Patch` / `*** End Patch` format.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "patch": {
                            "type": "string",
                            "description": "The full patch body starting with `*** Begin Patch` and ending with `*** End Patch`."
                        }
                    },
                    "required": ["patch"],
                    "additionalProperties": false
                }),
                strict: false,
            }),
        }
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        true
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        match parse_and_collect(invocation) {
            Ok(plan) => MutationDomain::WorkspacePaths(plan.resolved_paths),
            _ => MutationDomain::WorkspaceGlobal,
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        parse_and_collect(invocation)?.approval_requirement(invocation)
    }

    fn prepare_blocking_commit(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<Option<Box<dyn BlockingCommit>>, ToolError> {
        Ok(Some(Box::new(parse_and_collect(invocation)?)))
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        // Direct callers also use the orchestrator's scope, approval and lock gates.
        ToolOrchestrator::execute_inner(self, invocation).await
    }
}

impl BlockingCommit for PatchCommit {
    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let ctx = &invocation.context;
        ConcurrencyDomain::from_legacy(
            MutationDomain::WorkspacePaths(self.resolved_paths.clone()),
            resolve_effective_workdir(&ctx.workspace_root, Some(&ctx.cwd)),
        )
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let resolved_paths = &self.resolved_paths;
        let ctx = &invocation.context;

        if !ctx.capability_policy.allow_workspace_write {
            return Ok(ApprovalRequirement::Forbidden {
                reason: "apply_patch is forbidden because capability_policy.allow_workspace_write is false".to_string(),
            });
        }

        match &ctx.sandbox_policy {
            SandboxPolicy::ReadOnly => {
                return Ok(ApprovalRequirement::Forbidden {
                    reason: "apply_patch is forbidden under read-only sandbox policy".to_string(),
                });
            }
            SandboxPolicy::WorkspaceWrite { .. } => {
                let roots = ctx.allowed_write_roots();
                for path in resolved_paths {
                    if !is_within_allowed_roots(path, &roots) {
                        return Ok(ApprovalRequirement::Forbidden {
                            reason: format!(
                                "apply_patch target '{}' is outside writable workspace roots",
                                path.display()
                            ),
                        });
                    }
                }
            }
            SandboxPolicy::DangerFullAccess => {}
        }

        let needs_approval = match (&ctx.sandbox_policy, ctx.approval_policy) {
            (
                SandboxPolicy::WorkspaceWrite { .. },
                ApprovalPolicy::Never | ApprovalPolicy::OnRequest | ApprovalPolicy::OnFailure,
            ) => false,
            (SandboxPolicy::WorkspaceWrite { .. }, ApprovalPolicy::UnlessTrusted) => true,
            (SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never) => false,
            (
                SandboxPolicy::DangerFullAccess,
                ApprovalPolicy::OnRequest
                | ApprovalPolicy::OnFailure
                | ApprovalPolicy::UnlessTrusted,
            ) => {
                let mut roots = vec![ctx.workspace_root.clone()];
                roots.extend(ctx.allowed_write_roots());
                let all_inside = resolved_paths
                    .iter()
                    .all(|p| is_within_allowed_roots(p, &roots));
                ctx.approval_policy == ApprovalPolicy::UnlessTrusted || !all_inside
            }
            (SandboxPolicy::ReadOnly, _) => unreachable!(),
        };

        if needs_approval {
            let summary = self
                .hunks
                .iter()
                .map(|h| {
                    let (src, dst) = h.paths();
                    match dst {
                        Some(dst) => format!("{} -> {}", src.display(), dst.display()),
                        None => src.display().to_string(),
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            let mut sorted_paths: Vec<String> = resolved_paths
                .iter()
                .map(|p| p.display().to_string())
                .collect();
            sorted_paths.sort();
            sorted_paths.dedup();
            Ok(ApprovalRequirement::NeedsApproval {
                key: format!("apply_patch:{}", sorted_paths.join("|")),
                reason: "Applying patch requires user approval under current policy".to_string(),
                summary: format!("apply_patch [{summary}]"),
            })
        } else {
            Ok(ApprovalRequirement::Skip)
        }
    }

    fn execute(self: Box<Self>, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let context = &invocation.context;
        if context.cancel_token.is_cancelled() {
            return Err(ToolError::Aborted("turn interrupted".into()));
        }
        let observer = context.patch_observer.as_deref();
        if context.work_project && !matches!(context.sandbox_policy, SandboxPolicy::DangerFullAccess) {
            // Recheck after approval and lock acquisition, before the first
            // write. Includes both ends of a move and existing hard links.
            crate::project_file::check_write_targets(&context.workspace_root, &self.resolved_paths)
                .map_err(|err| ToolError::RespondToModel(format!("项目文件写入被拒绝。{err}")))?;
        }
        context.check_permission()?;
        let summary = apply_hunks_with_verified_paths(
            &self.hunks,
            &context.cwd,
            &self.resolved_paths,
            observer,
        )
        .map_err(|err| match err {
            ApplyPatchError::ComputeReplacements(_) if observer.is_some() => {
                ToolError::RespondToModel(
                    "apply_patch failed: context did not match the file".into(),
                )
            }
            _ => ToolError::RespondToModel(format!("apply_patch failed: {err}")),
        })?;
        let mut metadata = json!({
            "added": summary.affected.added,
            "modified": summary.affected.modified,
            "deleted": summary.affected.deleted,
        });
        if observer.is_none() {
            metadata["unified_diff"] = summary.unified_diff.into();
        }
        Ok(ToolResult::ok_with_metadata(summary.summary, metadata))
    }
}
