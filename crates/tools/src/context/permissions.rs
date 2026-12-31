//! One mutable permission level per Work, over immutable host and role grants.
//! A tool batch holds the generation shown to the model. Re-selecting the same
//! tier is a no-op, but returning to it later creates a distinct generation.
use std::collections::HashSet;
use std::sync::{Arc, RwLock};

use openo1_protocol::{ApprovalPolicy, CapabilityPolicy, PermissionTier, SandboxPolicy, WorkIntent};
use tokio_util::sync::CancellationToken;

use super::{ToolContext, ToolError};
use crate::capability::workspace_tool_allowed;
use crate::registry::ToolHandler;

pub(super) struct Grant {
    tier: PermissionTier,
    epoch: u64,
    revoked: CancellationToken,
}

#[derive(Default)]
struct Session {
    grant: Option<Arc<Grant>>,
    keys: HashSet<(String, String)>,
}

impl Session {
    fn matches(&self, pinned: Option<&Arc<Grant>>) -> bool {
        match (&self.grant, pinned) {
            (Some(current), Some(g)) => Arc::ptr_eq(current, g),
            (None, None) => true,
            _ => false,
        }
    }
}

/// Approval keys are scoped to the current role and permission generation.
/// Locks protect only the in-memory snapshot and key set, never an await.
#[derive(Default)]
pub struct SessionApprovals {
    state: RwLock<Session>,
}

impl SessionApprovals {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn for_work(tier: PermissionTier) -> Self {
        Self {
            state: RwLock::new(Session {
                grant: Some(Arc::new(Grant {
                    tier,
                    epoch: 0,
                    revoked: CancellationToken::new(),
                })),
                ..Default::default()
            }),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, Session> {
        self.state
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, Session> {
        self.state
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub fn permission_tier(&self) -> Option<PermissionTier> {
        self.read().grant.as_ref().map(|g| g.tier)
    }

    pub fn permission_epoch(&self) -> u64 {
        self.read().grant.as_ref().map_or(0, |g| g.epoch)
    }

    /// For host-side operations outside the ordinary tool router. Cancelling
    /// the returned child never revokes another worker or interrupts the Work.
    pub fn permission_fence(&self) -> (Option<PermissionTier>, u64, CancellationToken) {
        match &self.read().grant {
            Some(g) => (Some(g.tier), g.epoch, g.revoked.child_token()),
            None => (None, 0, CancellationToken::new()),
        }
    }

    pub fn set_permission_tier(&self, tier: PermissionTier) -> bool {
        let mut state = self.write();
        let Some(old) = &state.grant else {
            return false;
        };
        if old.tier == tier {
            return false;
        }
        let previous = Arc::clone(old);
        state.grant = Some(Arc::new(Grant {
            tier,
            epoch: previous.epoch.wrapping_add(1),
            revoked: CancellationToken::new(),
        }));
        let _retired_keys = std::mem::take(&mut state.keys);
        drop(state);
        previous.revoked.cancel();
        true
    }

    pub async fn is_approved(&self, role_tag: &str, key: &str) -> bool {
        self.read().keys.contains(&(role_tag.into(), key.into()))
    }

    pub async fn approve_for_session(&self, role_tag: impl Into<String>, key: impl Into<String>) {
        self.write().keys.insert((role_tag.into(), key.into()));
    }
}

pub(crate) fn changed() -> ToolError {
    ToolError::blocked(
        openo1_protocol::BlockerSource::PermissionPolicy,
        "Work permissions changed. The pending operation was not started. Continue with the current tools and permissions. Do not replay a previous approval.",
    )
}

impl ToolContext {
    /// Always start a new step from the original, unpinned host context. A
    /// stale pinned context cannot be refreshed by dispatching it again.
    pub fn permission_snapshot(self: &Arc<Self>) -> Arc<Self> {
        if self.grant.is_some() {
            return Arc::clone(self);
        }
        let Some(grant) = self.approvals.read().grant.clone() else {
            return Arc::clone(self);
        };
        let mut ctx = self.as_ref().clone();
        ctx.restrict_to(grant.tier);
        ctx.grant = Some(grant);
        Arc::new(ctx)
    }

    pub fn permission_epoch(&self) -> u64 {
        self.grant
            .as_ref()
            .map_or_else(|| self.approvals.permission_epoch(), |g| g.epoch)
    }

    fn restrict_to(&mut self, tier: PermissionTier) {
        use PermissionTier::*;
        let policy = &mut self.capability_policy;
        let initial = policy.permission_tier;
        let effective = tier.intersect(initial);
        if effective != FullAccess {
            policy.intersect(CapabilityPolicy::from_tier(effective));
            if effective == ReadOnly {
                self.sandbox_policy = SandboxPolicy::ReadOnly;
            } else if matches!(self.sandbox_policy, SandboxPolicy::DangerFullAccess) {
                self.sandbox_policy = policy.to_sandbox_policy();
            }
            // A Never grant under full access skips confirmation. On a
            // restricted independent Work, unsafe commands need a new review.
            if initial == FullAccess
                && !matches!(self.sandbox_policy, SandboxPolicy::ReadOnly)
                && self.approval_policy != ApprovalPolicy::UnlessTrusted
            {
                self.approval_policy = ApprovalPolicy::OnRequest;
            }
        }
        if self.work_project
            && (tier != FullAccess
                || (self.verification_shell_policy.is_none()
                    && (effective != FullAccess
                        || !matches!(self.sandbox_policy, SandboxPolicy::DangerFullAccess)
                        || !policy.allow_workspace_read
                        || !policy.allow_workspace_write)))
        {
            policy.allow_shell = false;
        }
        // Build/test commands can execute project code. A read-only Work
        // grant is stricter than a verifier's otherwise read-only file role.
        if tier == ReadOnly && self.verification_shell_policy.is_some() {
            policy.allow_shell = false;
        }
        if effective != FullAccess
            || !matches!(self.sandbox_policy, SandboxPolicy::DangerFullAccess)
        {
            policy.allow_computer_use = false;
        }
    }

    /// Single source of truth checking whether `name` is allowed under `intent`.
    /// Unknown tools must opt in after review of their side effects.
    pub fn permits_intent_tool_for(intent: Option<WorkIntent>, name: &str) -> bool {
        intent != Some(WorkIntent::Plan)
            || matches!(
                name,
                "update_plan"
                    | "request_tools"
                    | "ask_user"
                    | "show_in_panel"
                    | "read_file"
                    | "list_dir"
                    | "grep_files"
                    | "math_eval"
                    | "web_search"
                    | "web_fetch"
                    | "memory_recall"
                    | "project_memory_recall"
                    | "inspect_work"
                    | "read_attachment"
                    | "read_tool_output"
                    | "emit_milestone"
                    | "loop"
                    | "list_skills"
                    | "read_skill"
                    | "browser_dom_snapshot"
                    | "browser_screenshot"
                    | "desktop_screenshot"
                    | "desktop_list_windows"
                    | "desktop_ui_tree"
            )
    }

    /// Planning also applies to hosts without a mutable Work grant. Unknown
    /// tools must opt in after review of their side effects.
    pub fn permits_intent_tool(&self, name: &str) -> bool {
        Self::permits_intent_tool_for(self.work_intent, name)
    }

    /// Filter both advertised specs and dispatch. A model can still emit a
    /// name from an older step, so omission from the tool list is not a gate.
    pub(crate) fn permits_work_tool(&self, handler: &dyn ToolHandler) -> bool {
        if !self.permits_intent_tool(handler.name()) {
            return false;
        }
        if self.grant.is_none() {
            return true;
        }
        let policy = &self.capability_policy;
        if handler
            .capability()
            .is_some_and(|kind| !policy.is_capability_enabled(kind))
            || !workspace_tool_allowed(handler.name(), policy)
        {
            return false;
        }
        match handler.name() {
            "apply_patch" | "write_attachment" => {
                !matches!(self.sandbox_policy, SandboxPolicy::ReadOnly)
            }
            "web_fetch" | "web_search" => policy.allow_web_read,
            "browser_click" | "browser_type" => {
                policy.permission_tier != PermissionTier::ReadOnly
                    && (policy.allow_browser_interact
                        || policy.permission_tier == PermissionTier::Restricted)
            }
            name if name.starts_with("browser_") => policy.allow_browser_read,
            "desktop_screenshot" | "desktop_list_windows" | "desktop_ui_tree" => {
                policy.allow_desktop_screen_read || policy.allow_computer_use
            }
            name if name.starts_with("desktop_") => policy.allow_computer_use,
            _ => true,
        }
    }

    /// Per-request guidance only. Ordinary Chat has no mutable Work grant.
    pub fn append_permission_guidance(&self, instructions: &mut String) {
        if self.grant.is_none() {
            return;
        }
        let policy = &self.capability_policy;
        instructions.push_str("\n\n## Current Work permissions\n");
        instructions.push_str(
            if !policy.allow_workspace_read && !policy.allow_workspace_write {
                "No workspace file access."
            } else if !policy.allow_workspace_write
                || matches!(self.sandbox_policy, SandboxPolicy::ReadOnly)
            {
                "Read-only workspace. Do not edit files."
            } else if !policy.allow_workspace_read {
                "Workspace reads are disabled. Writes are limited to authorized targets."
            } else if matches!(self.sandbox_policy, SandboxPolicy::WorkspaceWrite { .. }) {
                "Edits are limited to the authorized workspace."
            } else {
                "Full file access within the assigned role and tool scope."
            },
        );
        instructions.push_str(if !policy.allow_shell {
            " Host commands are disabled."
        } else if self.verification_shell_policy.is_some() {
            " Only permitted verification commands may run."
        } else if matches!(self.sandbox_policy, SandboxPolicy::ReadOnly) {
            " Only permitted read-only commands may run."
        } else if self.approval_policy == ApprovalPolicy::Never {
            " Permitted commands run without an approval prompt."
        } else {
            " Commands may require approval."
        });
        instructions.push_str(" Use only the tools available in this step. These limits supersede earlier access descriptions.");
    }

    pub fn check_permission(&self) -> Result<(), ToolError> {
        if self.grant.is_some() && !self.approvals.read().matches(self.grant.as_ref()) {
            return Err(changed());
        }
        Ok(())
    }

    pub async fn permission_changed(&self) {
        match &self.grant {
            Some(grant) => grant.revoked.cancelled().await,
            None => std::future::pending().await,
        }
    }

    pub(crate) fn session_approved(&self, key: &str) -> Result<bool, ToolError> {
        let state = self.approvals.read();
        if !state.matches(self.grant.as_ref()) {
            return Err(changed());
        }
        Ok(state.keys.contains(&(self.role_tag.clone(), key.into())))
    }

    pub(crate) fn remember_approval(&self, key: String) -> Result<(), ToolError> {
        let mut state = self.approvals.write();
        if !state.matches(self.grant.as_ref()) {
            return Err(changed());
        }
        state.keys.insert((self.role_tag.clone(), key));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
