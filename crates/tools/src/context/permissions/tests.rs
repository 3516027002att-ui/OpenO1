use super::*;
use crate::{
    ApplyPatchMode, ApprovalRequest, ApprovalRequester, ConcurrencyDomain, PendingApproval,
    ResourcePriority, ToolCall, ToolPayload, ToolRouter, build_default_registry,
};
use openo1_protocol::ReviewDecision;
use std::time::Duration;
use tokio::sync::{mpsc, oneshot};

fn context(root: &std::path::Path, tier: PermissionTier) -> ToolContext {
    let mut ctx = ToolContext::new(root.into(), root.into());
    ctx.capability_policy = CapabilityPolicy::for_full_access().with_computer_use(true);
    ctx.sandbox_policy = SandboxPolicy::DangerFullAccess;
    ctx.approval_policy = ApprovalPolicy::Never;
    ctx.approvals = Arc::new(SessionApprovals::for_work(tier));
    ctx
}

fn add_file() -> ToolCall {
    ToolCall {
        call_id: "file".into(),
        name: "apply_patch".into(),
        payload: ToolPayload::Custom {
            input: "*** Begin Patch\n*** Add File: note.txt\n+ok\n*** End Patch".into(),
        },
    }
}

#[test]
fn work_permission_changes_preserve_role_limits_and_chat_instructions() {
    use PermissionTier::*;
    let root = std::path::Path::new(".");
    let chat = Arc::new(ToolContext::new(root.into(), root.into()));
    assert!(!chat.approvals.set_permission_tier(FullAccess));
    assert_eq!(chat.approvals.permission_tier(), None);
    let mut instructions = String::new();
    chat.permission_snapshot()
        .append_permission_guidance(&mut instructions);
    assert!(instructions.is_empty());

    let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));
    let mut ctx = context(root, FullAccess);
    ctx.work_project = true;
    let ctx = Arc::new(ctx);
    let available = |name: &str| {
        router
            .specs_for_context(&ctx.permission_snapshot())
            .iter()
            .any(|spec| spec.name() == name)
    };
    assert!(available("exec_command") && available("apply_patch"));
    assert!(
        ctx.permission_snapshot()
            .capability_policy
            .allow_computer_use
    );
    assert!(ctx.approvals.set_permission_tier(Restricted));
    assert!(!available("exec_command") && available("apply_patch"));
    assert!(
        !ctx.permission_snapshot()
            .capability_policy
            .allow_computer_use
    );
    assert!(ctx.approvals.set_permission_tier(ReadOnly));
    assert!(!available("exec_command") && !available("apply_patch") && available("list_dir"));
    assert!(ctx.approvals.set_permission_tier(FullAccess));
    assert!(available("exec_command") && available("apply_patch"));

    let mut role = ctx.as_ref().clone();
    role.sandbox_policy = SandboxPolicy::default();
    let restricted_role = Arc::new(role.clone()).permission_snapshot();
    assert!(!restricted_role.capability_policy.allow_shell);
    assert!(restricted_role.capability_policy.allow_workspace_write);
    assert!(
        router
            .specs_for_context(&restricted_role)
            .iter()
            .all(|s| s.name() != "exec_command")
    );

    role.capability_policy = CapabilityPolicy::for_read_only();
    role.sandbox_policy = SandboxPolicy::ReadOnly;
    role.approval_policy = ApprovalPolicy::UnlessTrusted;
    let role = Arc::new(role).permission_snapshot();
    assert_eq!(role.sandbox_policy, SandboxPolicy::ReadOnly);
    assert_eq!(role.approval_policy, ApprovalPolicy::UnlessTrusted);
    assert!(!role.capability_policy.allow_workspace_write);
    assert!(!role.capability_policy.allow_shell);

    let mut verifier = role.as_ref().clone();
    verifier.grant = None;
    verifier.capability_policy = CapabilityPolicy::for_read_only();
    verifier.verification_shell_policy =
        Some(Arc::new(crate::VerificationShellPolicy::new(root.into())));
    let verifier = Arc::new(verifier);
    assert!(verifier.permission_snapshot().capability_policy.allow_shell);
    assert!(verifier.approvals.set_permission_tier(ReadOnly));
    assert!(!verifier.permission_snapshot().capability_policy.allow_shell);
}

struct Waiting(mpsc::UnboundedSender<oneshot::Sender<ReviewDecision>>);
impl ApprovalRequester for Waiting {
    fn register(&self, _: &str, _: ApprovalRequest) -> PendingApproval {
        let (tx, rx) = oneshot::channel();
        self.0.send(tx).unwrap();
        PendingApproval::new("waiting".into(), rx, ())
    }
}

#[tokio::test]
async fn permission_change_withdraws_pending_command_and_retires_session_approval() {
    use PermissionTier::*;
    let dir = tempfile::tempdir().unwrap();
    let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));
    let (tx, mut requests) = mpsc::unbounded_channel();
    let mut ctx = context(dir.path(), Restricted);
    ctx.approval_requester = Arc::new(Waiting(tx));
    let ctx = Arc::new(ctx);
    let step = ctx.permission_snapshot();
    assert_eq!(step.approval_policy, ApprovalPolicy::OnRequest);
    let command = ToolCall {
        call_id: "cmd".into(),
        name: "exec_command".into(),
        payload: ToolPayload::Function {
            arguments: r#"{"cmd":"echo denied > note.txt"}"#.into(),
        },
    };
    let (_, epoch, revoked) = ctx.approvals.permission_fence();
    assert_eq!(epoch, 0);
    step.remember_approval("cached".into()).unwrap();
    let pending = router.dispatch(command, Arc::clone(&step));
    tokio::pin!(pending);
    let decision = tokio::select! {
        d = requests.recv() => d.unwrap(),
        result = &mut pending => panic!("missing approval: {result:?}"),
    };
    assert!(!ctx.approvals.set_permission_tier(Restricted));
    assert!(!revoked.is_cancelled() && step.session_approved("cached").unwrap());
    assert!(ctx.approvals.set_permission_tier(FullAccess));
    assert!(revoked.is_cancelled());
    let denied = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap();
    assert!(!denied.success && denied.content.contains("permissions changed"));
    assert!(decision.send(ReviewDecision::ApprovedForSession).is_err());
    assert!(!dir.path().join("note.txt").exists());
    assert!(ctx.approvals.set_permission_tier(Restricted));
    assert_eq!(step.permission_epoch(), 0);
    assert_eq!(ctx.approvals.permission_epoch(), 2);
    assert!(step.remember_approval("cached".into()).is_err());
    assert!(
        !ctx.permission_snapshot()
            .session_approved("cached")
            .unwrap()
    );
    assert!(!router.dispatch(add_file(), step).await.success);
    assert!(!dir.path().join("note.txt").exists());
    assert!(router.dispatch(add_file(), ctx).await.success);
}

#[tokio::test]
async fn permission_change_before_workspace_lock_withdraws_old_commit() {
    use PermissionTier::*;
    let dir = tempfile::tempdir().unwrap();
    let router = ToolRouter::new(build_default_registry(ApplyPatchMode::Function));
    let ctx = Arc::new(context(dir.path(), FullAccess));
    let held = ctx
        .resource_coordinator()
        .acquire(
            ConcurrencyDomain::WorkspaceGlobal {
                workdir: dir.path().into(),
            },
            ResourcePriority::Interactive,
        )
        .await;
    let pending = router.dispatch(add_file(), Arc::clone(&ctx));
    tokio::pin!(pending);
    assert!(futures::poll!(&mut pending).is_pending());
    assert!(ctx.approvals.set_permission_tier(ReadOnly));
    let result = tokio::time::timeout(Duration::from_secs(2), pending)
        .await
        .unwrap();
    assert!(!result.success && result.content.contains("permissions changed"));
    drop(held);
    assert!(!router.dispatch(add_file(), ctx).await.success);
    assert!(!dir.path().join("note.txt").exists());
}
