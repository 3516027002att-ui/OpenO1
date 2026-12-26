//! A lease owns an immutable byte baseline. Git supplies the index and ignored
//! file rules, while merge receipts always describe real filesystem bytes.
use super::*;
use std::process::{Output, Stdio};
use tempfile::{TempDir, TempPath};
use tokio_util::sync::CancellationToken;

mod publish;
mod tree;
use publish::Prepared;
pub(super) use tree::{Baseline, RegisteredTree};

pub(super) fn git(cwd: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(cwd)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .env_remove("GIT_COMMON_DIR")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(["-c", "core.hooksPath=", "-c", "core.fsmonitor=false"])
        .stdin(Stdio::null());
    cmd
}

fn git_error(action: &str, result: &Output) -> LeaseError {
    LeaseError::GitWorktree(format!(
        "{action} failed ({}): {}",
        result.status,
        String::from_utf8_lossy(&result.stderr).trim()
    ))
}

fn checked(cmd: &mut Command, action: &str) -> Result<Vec<u8>, LeaseError> {
    let out = cmd.output()?;
    if !out.status.success() {
        return Err(git_error(action, &out));
    }
    Ok(out.stdout)
}

fn check_cancel(cancel: &CancellationToken) -> Result<(), LeaseError> {
    if cancel.is_cancelled() {
        Err(LeaseError::MergeCancelled)
    } else {
        Ok(())
    }
}

/// Checked directly by the blocking writer, without relying on scheduling a
/// background watcher while a file is being staged or published.
#[derive(Clone, Copy)]
struct PublicationGuard<'a> {
    cancel: &'a CancellationToken,
    revoked: &'a CancellationToken,
}

impl PublicationGuard<'_> {
    fn check(self) -> Result<(), LeaseError> {
        check_cancel(self.cancel)?;
        check_cancel(self.revoked)
    }
}

fn conflict(reason: impl Into<String>) -> LeaseError {
    LeaseError::MergeConflict(MergeConflictDetails {
        reason: reason.into(),
        diff_artifact_id: None,
    })
}

impl WorkspaceLeaseManager {
    pub(super) fn registered(
        &self,
        lease: &WorkspaceLease,
    ) -> Result<Option<Arc<RegisteredTree>>, LeaseError> {
        let WorkspaceIsolationMode::GitWorktree {
            worktree_path,
            branch_name,
        } = &lease.isolation_mode
        else {
            return Ok(None);
        };
        let registered = self
            .active_worktrees
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&lease.lease_id)
            .cloned()
            .ok_or_else(|| conflict("unknown or released worktree lease"))?;
        if registered.effective_root() != worktree_path
            || registered.effective_root() != lease.effective_workdir
            || registered.request.worker_id != lease.worker_id
            || registered.request.route_id != lease.route_id
            || branch_name != &format!("detached-{}", &lease.lease_id[6..14])
            || lease.serialize_execution
        {
            return Err(conflict("worktree does not belong to this lease"));
        }
        Ok(Some(registered))
    }

    /// Planning reads only private data and copies of the primary files.
    /// Dropping the future during planning or lock admission cannot publish
    /// anything. Once admitted, writes and their receipts settle together.
    pub async fn merge_worktree_via_gate_cancellable(
        &self,
        lease: &WorkspaceLease,
        artifacts: Option<&ArtifactStore>,
        ledger: Option<&mut WorkFileChangeLedger>,
        cancel: &CancellationToken,
    ) -> Result<MergeOutcome, LeaseError> {
        self.merge_worktree_with_permission(lease, artifacts, ledger, cancel, cancel)
            .await
    }

    pub(crate) async fn merge_worktree_with_permission(
        &self,
        lease: &WorkspaceLease,
        artifacts: Option<&ArtifactStore>,
        ledger: Option<&mut WorkFileChangeLedger>,
        cancel: &CancellationToken,
        revoked: &CancellationToken,
    ) -> Result<MergeOutcome, LeaseError> {
        let guard = PublicationGuard { cancel, revoked };
        guard.check()?;
        let tree = self.registered(lease)?;
        let root = self.workspace_root.clone();
        let store = artifacts.cloned();
        let recording = ledger.is_some();
        let token = cancel.child_token();
        let _cancel_planning = token.clone().drop_guard();
        let planning = tokio::task::spawn_blocking(move || {
            Prepared::prepare(&root, tree.as_deref(), store.as_ref(), recording, &token)
        });
        let plan = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LeaseError::MergeCancelled),
            _ = revoked.cancelled() => return Err(LeaseError::MergeCancelled),
            result = planning => result
                .map_err(|err| conflict(format!("merge preparation stopped: {err}")))??,
        };
        let domain = ConcurrencyDomain::WorkspaceGlobal {
            workdir: self.workspace_root.clone(),
        };
        let _primary_guard = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(LeaseError::MergeCancelled),
            _ = revoked.cancelled() => return Err(LeaseError::MergeCancelled),
            guard = self.coordinator().acquire(domain, ResourcePriority::Background) => guard,
        };
        let _registered = self.registered(lease)?;
        let publish = || plan.publish(&self.workspace_root, ledger, guard);
        if tokio::runtime::Handle::current().runtime_flavor()
            == tokio::runtime::RuntimeFlavor::MultiThread
        {
            tokio::task::block_in_place(publish)
        } else {
            publish()
        }
    }

    /// Synchronous compatibility entry point. The caller owns the workspace lock.
    pub fn merge_worktree_via_gate_with_ledger(
        &self,
        lease: &WorkspaceLease,
        artifacts: Option<&ArtifactStore>,
        ledger: Option<&mut WorkFileChangeLedger>,
    ) -> Result<MergeOutcome, LeaseError> {
        let cancel = CancellationToken::new();
        let tree = self.registered(lease)?;
        let plan = Prepared::prepare(
            &self.workspace_root,
            tree.as_deref(),
            artifacts,
            ledger.is_some(),
            &cancel,
        )?;
        self.registered(lease)?;
        plan.publish(
            &self.workspace_root,
            ledger,
            PublicationGuard {
                cancel: &cancel,
                revoked: &cancel,
            },
        )
    }
}
