use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use openo1_protocol::ApprovalPolicy;
use openo1_protocol::BlockerSource;
use openo1_protocol::EventMsg;
use openo1_protocol::ReviewDecision;
use openo1_protocol::TruncationPolicy;
use openo1_protocol::formatted_truncate_text;
use openo1_protocol::take_bytes_at_char_boundary;
use serde_json::Value;

use crate::capability::workspace_tool_allowed;
use crate::context::ApprovalRequest;
use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::context::permissions_changed;
use crate::locks::ResourceGuard;
use crate::registry::BlockingCommit;
use crate::registry::ToolHandler;
use crate::spec::ToolResult;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApprovalRequirement {
    Skip,
    NeedsApproval {
        key: String,
        reason: String,
        summary: String,
    },
    Forbidden {
        reason: String,
    },
}

pub struct ToolOrchestrator;

impl ToolOrchestrator {
    pub async fn run(handler: &dyn ToolHandler, mut invocation: ToolInvocation) -> ToolResult {
        invocation.context = invocation.context.permission_snapshot();
        let started_at = Instant::now();
        let call_id = invocation.call_id.clone();
        let tool_name = invocation.tool_name.clone();
        let emitter = invocation.context.event_emitter.clone();

        let args_preview =
            if invocation.context.patch_observer.is_some() && handler.name() == "apply_patch" {
                "apply_patch".to_string()
            } else if handler.name() == crate::handlers::LOOP_TOOL_NAME {
                String::new()
            } else {
                preview_text(&invocation.payload.preview(), 400)
            };
        emitter
            .emit(EventMsg::ToolCallBegin {
                call_id: call_id.clone(),
                tool_name: tool_name.clone(),
                arguments_preview: args_preview,
            })
            .await;

        let dispatched = std::sync::atomic::AtomicBool::new(false);
        let result = Self::execute_inner_tracked(handler, invocation, &dispatched).await;
        let duration_ms = u64::try_from(started_at.elapsed().as_millis()).unwrap_or(u64::MAX);

        let mut result = match result {
            Ok(out) => out,
            Err(ToolError::Blocked {
                blocker_source,
                message,
            }) => ToolResult::err_with_blocker(message, blocker_source),
            Err(ToolError::RespondToModel(msg)) => {
                ToolResult::err_with_blocker(msg, BlockerSource::TechnicalFailure)
            }
            Err(ToolError::Aborted(msg)) => ToolResult::err(format!("Tool call aborted: {msg}")),
            Err(ToolError::Fatal(msg)) => {
                ToolResult::err_with_blocker(format!("Fatal error: {msg}"), BlockerSource::TechnicalFailure)
            }
        };
        if result.metadata.is_null() {
            result.metadata = serde_json::json!({});
        }
        if !result.success && !dispatched.load(std::sync::atomic::Ordering::Relaxed)
            && let Some(obj) = result.metadata.as_object_mut()
        {
            obj.insert("no_effect".to_string(), Value::Bool(true));
        }
        if !result.success
            && let Some(src) = result
                .metadata
                .get("blocker_source")
                .and_then(Value::as_str)
                .and_then(BlockerSource::parse)
        {
            let tag = format!("[blocker_source={}]", src.as_str());
            if !result.content.starts_with(&tag) {
                result.content = format!("{tag} {}", result.content);
            }
        }
        if let Some(obj) = result.metadata.as_object_mut() {
            obj.entry("duration_ms".to_string())
                .or_insert_with(|| Value::from(duration_ms));
        }

        emitter
            .emit(EventMsg::ToolCallEnd {
                call_id,
                display_meta: openo1_protocol::event::attachment_display_meta(&tool_name, &result.metadata),
                tool_name,
                success: result.success,
                duration_ms,
                output_preview: preview_text(&result.content, 400),
            })
            .await;

        result
    }

    pub async fn execute_inner(
        handler: &dyn ToolHandler,
        invocation: ToolInvocation,
    ) -> Result<ToolResult, ToolError> {
        let dispatched = std::sync::atomic::AtomicBool::new(false);
        Self::execute_inner_tracked(handler, invocation, &dispatched).await
    }

    pub(crate) async fn execute_inner_tracked(
        handler: &dyn ToolHandler,
        mut invocation: ToolInvocation,
        dispatched: &std::sync::atomic::AtomicBool,
    ) -> Result<ToolResult, ToolError> {
        invocation.context = invocation.context.permission_snapshot();
        invocation.context.check_permission()?;
        let cancel = invocation.context.cancel_token.clone();
        if cancel.is_cancelled() {
            return Err(ToolError::Aborted("turn interrupted".to_string()));
        }

        // 0. Enforce CapabilityPolicy gate if handler belongs to a declared capability domain.
        if let Some(cap) = handler.capability()
            && !invocation
                .context
                .capability_policy
                .is_capability_enabled(cap)
        {
            return Err(ToolError::blocked(
                BlockerSource::PermissionPolicy,
                format!(
                    "Rejected: capability '{}' is disabled under current policy",
                    cap.as_str()
                ),
            ));
        }

        if !workspace_tool_allowed(handler.name(), &invocation.context.capability_policy)
            || !invocation.context.permits_work_tool(handler)
        {
            return Err(ToolError::blocked(
                BlockerSource::PermissionPolicy,
                format!(
                    "Rejected: '{}' is disabled under current workspace permissions",
                    handler.name()
                ),
            ));
        }

        // 1. Enforce ToolAccessScope BEFORE checking SessionApprovals or handler policy.
        let commit = handler.prepare_blocking_commit_async(&invocation).await?;
        let domain = match &commit {
            Some(plan) => plan.concurrency_domain(&invocation),
            None => handler.concurrency_domain(&invocation),
        };
        let is_mutating = handler.is_mutating(&invocation);
        if let Some(access_policy) = &invocation.context.access_policy
            && let Err(reason) = access_policy.check_concurrency_access(
                &invocation.tool_name,
                &domain,
                is_mutating,
                &invocation.context.cwd,
            )
        {
            return Err(ToolError::blocked(
                BlockerSource::PermissionPolicy,
                format!("Tool access denied by scope: {reason}"),
            ));
        }

        // 2. Evaluate approval requirement and acquire human confirmation BEFORE holding any resource lock.
        let requirement = match &commit {
            Some(plan) => plan.approval_requirement(&invocation)?,
            None => handler.approval_requirement(&invocation)?,
        };
        match requirement {
            ApprovalRequirement::Skip => {}
            ApprovalRequirement::Forbidden { reason } => {
                return Err(ToolError::blocked(
                    BlockerSource::PermissionPolicy,
                    format!("Rejected: {reason}"),
                ));
            }
            ApprovalRequirement::NeedsApproval {
                key,
                reason,
                summary,
            } => {
                if !invocation.context.session_approved(&key)? {
                    if invocation.context.approval_policy == ApprovalPolicy::Never {
                        return Err(ToolError::blocked(
                            BlockerSource::PermissionPolicy,
                            format!("Approval required but policy is never: {reason}"),
                        ));
                    }

                    let req = ApprovalRequest {
                        call_id: invocation.call_id.clone(),
                        tool_name: invocation.tool_name.clone(),
                        reason: reason.clone(),
                        summary: summary.clone(),
                    };

                    // Synchronously register BEFORE emitting EventMsg::ApprovalRequested to prevent races.
                    let _waiting = invocation.context.begin_user_wait();
                    let pending = invocation
                        .context
                        .approval_requester
                        .register(&invocation.context.scope_id, req);
                    invocation.context.check_permission()?;

                    invocation
                        .context
                        .event_emitter
                        .emit(EventMsg::ApprovalRequested {
                            approval_id: pending.approval_id.clone(),
                            scope_id: invocation.context.scope_id.clone(),
                            call_id: invocation.call_id.clone(),
                            tool_name: invocation.tool_name.clone(),
                            reason,
                            summary,
                        })
                        .await;

                    let decision = tokio::select! {
                        biased;
                        () = cancel.cancelled() => ReviewDecision::Abort,
                        () = invocation.context.permission_changed() => return Err(permissions_changed()),
                        d = pending.receiver => d.unwrap_or(ReviewDecision::Abort),
                    };

                    invocation.context.check_permission()?;
                    match decision {
                        ReviewDecision::Approved => {}
                        ReviewDecision::ApprovedForSession => {
                            invocation.context.remember_approval(key)?;
                        }
                        ReviewDecision::Denied => {
                            return Err(ToolError::blocked(
                                BlockerSource::UserInstruction,
                                "Tool call was denied by user",
                            ));
                        }
                        ReviewDecision::Abort => {
                            return Err(ToolError::Aborted(
                                "approval aborted by user or interrupt".to_string(),
                            ));
                        }
                    }
                }
            }
        }

        // 3. Acquire orthogonal 10-state resource lock/permit AFTER approval succeeds.
        let coordinator = invocation.context.resource_coordinator().clone();
        let priority = invocation.context.resource_priority;
        let resource_guard = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                return Err(ToolError::Aborted("turn interrupted".to_string()));
            }
            () = invocation.context.permission_changed() => return Err(permissions_changed()),
            guard = coordinator.acquire(domain, priority) => guard,
        };

        invocation.context.check_permission()?;
        if cancel.is_cancelled() {
            return Err(ToolError::Aborted("turn interrupted".to_string()));
        }

        let call_id = invocation.call_id.clone();
        let tool_name = invocation.tool_name.clone();
        let base_truncation_policy = invocation.context.truncation_policy;
        let recorder = invocation
            .context
            .raw_output_recorder
            .as_ref()
            .filter(|_| handler.archive_output())
            .cloned();

        dispatched.store(true, std::sync::atomic::Ordering::Relaxed);
        let commit_ctx = Arc::clone(&invocation.context);
        let had_commit = commit.is_some();
        let mut out = if let Some(commit) = commit {
            match run_blocking_commit(invocation, resource_guard, commit).await {
                Ok(res) => res,
                Err(err) => {
                    if had_commit {
                        handler.after_commit(&commit_ctx, &call_id, false).await;
                    }
                    return Err(err);
                }
            }
        } else {
            let handle_fut = handler.handle(invocation);
            tokio::pin!(handle_fut);
            tokio::select! {
                biased;
                res = &mut handle_fut => res?,
                () = cancel.cancelled() => {
                    // Give cancel-aware handlers (such as shell process-tree cleanup) a brief
                    // cooperative grace window to terminate child processes cleanly before dropping.
                    match tokio::time::timeout(Duration::from_secs(2), &mut handle_fut).await {
                        Ok(Err(err)) if !matches!(err, ToolError::Aborted(_)) => return Err(err),
                        _ => return Err(ToolError::Aborted("turn interrupted".to_string())),
                    }
                }
            }
        };
        if had_commit {
            handler
                .after_commit(&commit_ctx, &call_id, out.success)
                .await;
        }

        // 4. Record full raw output BEFORE performing the single truncation pass.
        let raw_bytes = out.content.len();
        let raw_artifact_ref = if let Some(rec) = recorder {
            rec.record_raw_output(&call_id, &tool_name, &out.content, &out.metadata)
                .await
        } else {
            None
        };

        let effective_policy = out
            .metadata
            .get("requested_max_output_tokens")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .map(|tokens| {
                let cap = base_truncation_policy.token_budget();
                TruncationPolicy::Tokens(tokens.min(cap))
            })
            .unwrap_or(base_truncation_policy);

        let was_truncated = raw_bytes > effective_policy.byte_budget();
        if was_truncated {
            out.content = formatted_truncate_text(&out.content, effective_policy);
        }

        enrich_metadata(
            &mut out.metadata,
            was_truncated,
            raw_bytes,
            raw_artifact_ref,
        );
        Ok(out)
    }
}

/// A queued job may be cancelled. Once it starts, Tokio cannot stop a blocking
/// job, so the worker owns the guard and completes all receipts before the
/// caller can take a checkpoint. Dropping the future aborts queued jobs too.
async fn run_blocking_commit(
    invocation: ToolInvocation,
    guard: ResourceGuard,
    commit: Box<dyn BlockingCommit>,
) -> Result<ToolResult, ToolError> {
    let cancel = invocation.context.cancel_token.clone();
    let ctx = Arc::clone(&invocation.context);
    let mut jobs = tokio::task::JoinSet::new();
    let job = jobs.spawn_blocking(move || {
        let _guard = guard;
        invocation.context.check_permission()?;
        if invocation.context.cancel_token.is_cancelled() {
            return Err(ToolError::Aborted("turn interrupted".into()));
        }
        commit.execute(invocation)
    });
    let joined = tokio::select! {
        biased;
        res = jobs.join_next() => res,
        () = cancel.cancelled() => {
            job.abort();
            jobs.join_next().await
        }
        () = ctx.permission_changed() => {
            // Already started atomic commits must finish with their receipts.
            // A queued writer will recheck its generation on the worker.
            job.abort();
            jobs.join_next().await
        }
    };
    match joined {
        Some(Ok(Err(error))) => Err(error),
        Some(Err(error)) if error.is_panic() => {
            Err(ToolError::Fatal("patch commit panicked".into()))
        }
        Some(Ok(Ok(result))) if !cancel.is_cancelled() => Ok(result),
        Some(Err(_)) if ctx.check_permission().is_err() => Err(permissions_changed()),
        _ => Err(ToolError::Aborted("turn interrupted".into())),
    }
}

fn enrich_metadata(
    metadata: &mut Value,
    was_truncated: bool,
    raw_bytes: usize,
    raw_artifact_ref: Option<String>,
) {
    if metadata.is_null() {
        *metadata = serde_json::json!({});
    }
    if let Some(obj) = metadata.as_object_mut() {
        obj.insert("truncated".to_string(), Value::Bool(was_truncated));
        obj.entry("raw_output_bytes".to_string())
            .or_insert_with(|| Value::from(raw_bytes as u64));
        if let Some(artifact_ref) = raw_artifact_ref {
            obj.insert("raw_artifact_ref".to_string(), Value::String(artifact_ref));
        }
    }
}

fn preview_text(s: &str, max_bytes: usize) -> String {
    let prefix = take_bytes_at_char_boundary(s, max_bytes);
    if prefix.len() < s.len() {
        format!("{prefix}…")
    } else {
        prefix.to_string()
    }
}
