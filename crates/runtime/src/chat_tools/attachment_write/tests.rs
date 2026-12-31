use std::fs;
use std::sync::Arc;

use openo1_protocol::{
    ApprovalPolicy, CapabilityPolicy, ContentItem, PermissionTier, SandboxPolicy, WorkIntent,
};
use openo1_storage::{
    AppendChatNode, ChatRole, CreateChat, DreamState, ExternalRefStatus, PutArtifactMeta,
    RegisterExternalRefInput, Storage, inspect_file_identity, normalize_local_path, sha256_hex,
};
use openo1_tools::{
    ApprovalRequirement, ReplayClass, SessionApprovals, ToolContext, ToolHandler, ToolInvocation,
    ToolOrchestrator, ToolPayload,
};
use serde_json::json;

use super::WriteAttachmentTool;

fn make_ctx(workspace_root: &std::path::Path, sandbox: SandboxPolicy, approval: ApprovalPolicy) -> Arc<ToolContext> {
    let mut ctx = ToolContext::new(workspace_root.to_path_buf(), workspace_root.to_path_buf());
    ctx.sandbox_policy = sandbox;
    ctx.approval_policy = approval;
    ctx.capability_policy = CapabilityPolicy::from_tier(PermissionTier::FullAccess);
    ctx.approvals = Arc::new(SessionApprovals::for_work(PermissionTier::FullAccess));
    Arc::new(ctx)
}

async fn setup_chat_with_attachment(
    storage: &Storage,
    ref_id: &str,
    name: &str,
    byte_len: u64,
) -> (String, String) {
    let chat = storage
        .chats()
        .create_chat(CreateChat {
            title: Some("write-att-test".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    storage
        .chats()
        .append_node(AppendChatNode {
            id: None,
            chat_id: chat.id.clone(),
            parent_id: None,
            branch_id: Some(chat.active_branch_id.clone()),
            role: ChatRole::User,
            content_text: "请修改附件".into(),
            reasoning_text: None,
            attachments: vec![ContentItem::file_artifact(
                ref_id,
                "text/markdown",
                Some(name.into()),
                Some(byte_len),
            )],
            annotations: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            metadata: json!({}),
            dream_state: DreamState::default(),
        })
        .await
        .unwrap();
    (chat.id, chat.active_branch_id)
}

fn call_tool(
    call_id: &str,
    args: serde_json::Value,
    ctx: Arc<ToolContext>,
) -> ToolInvocation {
    ToolInvocation {
        call_id: call_id.into(),
        tool_name: "write_attachment".into(),
        payload: ToolPayload::Function {
            arguments: args.to_string(),
        },
        context: ctx,
    }
}

#[tokio::test]
async fn writes_xref_and_managed_source_preserving_encoding_and_immutability() {
    let home = tempfile::tempdir().unwrap();
    let files_dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(home.path()).unwrap();

    // 1. External ref (`xref_...`) with UTF-8 BOM + CRLF.
    let xref_path = files_dir.path().join("README.md");
    let orig_bytes = "\u{feff}Title\r\nhello world\r\n".as_bytes().to_vec();
    fs::write(&xref_path, &orig_bytes).unwrap();
    let (xref, _, _) = storage
        .library()
        .register_external_ref(RegisterExternalRefInput {
            path: xref_path.to_string_lossy().into_owned(),
            display_name: Some("README.md".into()),
            mime_type: Some("text/markdown".into()),
            add_to_library: true,
            ..Default::default()
        })
        .await
        .unwrap();

    let (chat_id, branch_id) =
        setup_chat_with_attachment(&storage, &xref.id, "README.md", orig_bytes.len() as u64).await;
    let tool = WriteAttachmentTool::for_chat(
        storage.chats().clone(),
        storage.library().clone(),
        chat_id,
        branch_id,
        None,
    );

    let sample_inv = call_tool("meta", json!({"ref_id": xref.id, "content": "x"}), make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never));
    assert!(tool.is_mutating(&sample_inv));
    assert_eq!(tool.replay_class(&sample_inv), ReplayClass::SideEffecting);

    let ctx = make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never);
    // Reject wrong expected_sha256.
    let bad_sha = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool(
            "c1",
            json!({
                "ref_id": xref.id,
                "old_text": "hello world",
                "new_text": "updated",
                "expected_sha256": "0".repeat(64)
            }),
            Arc::clone(&ctx),
        ),
    )
    .await;
    assert!(!bad_sha.success);
    assert_eq!(fs::read(&xref_path).unwrap(), orig_bytes);

    // Exact unique replacement succeeds, preserves BOM + CRLF, marks modified_by_agent,
    // and never echoes the host absolute path back to the model.
    let ok = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool(
            "c2",
            json!({
                "ref_id": xref.id,
                "old_text": "Title\nhello world",
                "new_text": "Title\nopeno1 updated",
                "expected_sha256": sha256_hex(&orig_bytes)
            }),
            Arc::clone(&ctx),
        ),
    )
    .await;
    assert!(ok.success, "{}", ok.content);
    let expected_after = "\u{feff}Title\r\nopeno1 updated\r\n".as_bytes();
    assert_eq!(fs::read(&xref_path).unwrap(), expected_after);
    assert!(
        !ok.content.contains(&xref_path.to_string_lossy().into_owned()),
        "tool response must not leak host path: {}",
        ok.content
    );
    let updated_xref = storage.library().get_external_ref(&xref.id).await.unwrap().unwrap();
    assert_eq!(updated_xref.status, ExternalRefStatus::ModifiedByAgent);

    // 2. Managed artifact (`art_...`) WITH `library_entries.source_path_norm` writes back
    //    to the real local file while leaving the immutable ArtifactStore blob untouched.
    let local_art_path = files_dir.path().join("notes.md");
    let local_orig = b"alpha\nbeta\nbeta\n".to_vec();
    fs::write(&local_art_path, &local_orig).unwrap();
    let ident = inspect_file_identity(&local_art_path).unwrap();
    let norm = normalize_local_path(&local_art_path.to_string_lossy());
    let (_, art_meta) = storage
        .settings()
        .put_artifact_bytes(
            local_orig.clone(),
            PutArtifactMeta {
                kind: "upload".into(),
                mime_type: "text/markdown".into(),
                original_name: Some("notes.md".into()),
                add_to_library: true,
                source_volume_guid: ident.volume_guid_path,
                source_file_id_128: ident.file_id_128,
                source_path_norm: Some(norm),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Also create a pathless immutable copy (`art_immutable`) with NO local source.
    let (_, art_no_src) = storage
        .settings()
        .put_artifact_bytes(
            b"immutable only".to_vec(),
            PutArtifactMeta {
                kind: "upload".into(),
                mime_type: "text/plain".into(),
                original_name: Some("pasted.txt".into()),
                add_to_library: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let chat2 = storage
        .chats()
        .create_chat(CreateChat {
            title: Some("managed-src-test".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    storage
        .chats()
        .append_node(AppendChatNode {
            id: None,
            chat_id: chat2.id.clone(),
            parent_id: None,
            branch_id: Some(chat2.active_branch_id.clone()),
            role: ChatRole::User,
            content_text: "请更新".into(),
            reasoning_text: None,
            attachments: vec![
                ContentItem::file_artifact(&art_meta.artifact_id, "text/markdown", Some("notes.md".into()), Some(local_orig.len() as u64)),
                ContentItem::file_artifact(&art_no_src.artifact_id, "text/plain", Some("pasted.txt".into()), Some(14)),
            ],
            annotations: Vec::new(),
            tool_calls: Vec::new(),
            usage: None,
            metadata: json!({}),
            dream_state: DreamState::default(),
        })
        .await
        .unwrap();
    let tool2 = WriteAttachmentTool::for_chat(
        storage.chats().clone(),
        storage.library().clone(),
        chat2.id,
        chat2.active_branch_id,
        None,
    );

    // Ambiguous old_text (appears twice) without replace_all is rejected.
    let amb = ToolOrchestrator::run(
        tool2.as_ref(),
        call_tool("c3", json!({"ref_id": art_meta.artifact_id, "old_text": "beta", "new_text": "gamma"}), Arc::clone(&ctx)),
    )
    .await;
    assert!(!amb.success);
    assert_eq!(fs::read(&local_art_path).unwrap(), local_orig);

    // replace_all=true updates the real local file, leaving ArtifactStore blob intact.
    let ok2 = ToolOrchestrator::run(
        tool2.as_ref(),
        call_tool("c4", json!({"ref_id": art_meta.artifact_id, "old_text": "beta", "new_text": "gamma", "replace_all": true}), Arc::clone(&ctx)),
    )
    .await;
    assert!(ok2.success, "{}", ok2.content);
    assert_eq!(fs::read_to_string(&local_art_path).unwrap(), "alpha\ngamma\ngamma\n");
    assert_eq!(storage.artifacts().read_bytes(&art_meta.artifact_id).unwrap(), local_orig);
    assert!(ok2.content.contains("immutable"));
    assert_eq!(ok2.metadata["artifact_snapshot_immutable"], true);

    // Pathless immutable artifact is rejected.
    let no_src = ToolOrchestrator::run(
        tool2.as_ref(),
        call_tool("c5", json!({"ref_id": art_no_src.artifact_id, "content": "nope"}), Arc::clone(&ctx)),
    )
    .await;
    assert!(!no_src.success);
    assert_eq!(storage.artifacts().read_bytes(&art_no_src.artifact_id).unwrap(), b"immutable only");
}

#[tokio::test]
async fn enforces_plan_mode_readonly_sandbox_scope_and_hardlinks() {
    let home = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(home.path()).unwrap();

    let file = outside.path().join("doc.md");
    fs::write(&file, "original").unwrap();
    let (xref, _, _) = storage
        .library()
        .register_external_ref(RegisterExternalRefInput {
            path: file.to_string_lossy().into_owned(),
            display_name: Some("doc.md".into()),
            mime_type: Some("text/markdown".into()),
            add_to_library: true,
            ..Default::default()
        })
        .await
        .unwrap();

    let (chat_id, branch_id) = setup_chat_with_attachment(&storage, &xref.id, "doc.md", 8).await;
    let tool = WriteAttachmentTool::for_chat(
        storage.chats().clone(),
        storage.library().clone(),
        chat_id,
        branch_id,
        None,
    );

    // 1. /plan mode denies write_attachment.
    let mut plan_ctx = (*make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never)).clone();
    plan_ctx.work_intent = Some(WorkIntent::Plan);
    let plan_res = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool("p1", json!({"ref_id": xref.id, "content": "plan-edit"}), Arc::new(plan_ctx)),
    )
    .await;
    assert!(!plan_res.success);
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");

    // 2. ReadOnly capability denies write_attachment.
    let mut ro_ctx = (*make_ctx(home.path(), SandboxPolicy::ReadOnly, ApprovalPolicy::Never)).clone();
    ro_ctx.capability_policy = CapabilityPolicy::from_tier(PermissionTier::ReadOnly);
    ro_ctx.approvals = Arc::new(SessionApprovals::for_work(PermissionTier::ReadOnly));
    let ro_inv = call_tool("r1", json!({"ref_id": xref.id, "content": "ro-edit"}), Arc::new(ro_ctx));
    assert!(matches!(tool.approval_requirement(&ro_inv).unwrap(), ApprovalRequirement::Forbidden { .. }));
    let ro_res = ToolOrchestrator::run(tool.as_ref(), ro_inv).await;
    assert!(!ro_res.success);
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");

    // 3. WorkspaceWrite rejects targets outside allowed workspace roots.
    let ws_ctx = make_ctx(
        home.path(),
        SandboxPolicy::WorkspaceWrite {
            writable_roots: vec![home.path().to_path_buf()],
            network_access: false,
        },
        ApprovalPolicy::Never,
    );
    let ws_res = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool("w1", json!({"ref_id": xref.id, "content": "escape"}), ws_ctx),
    )
    .await;
    assert!(!ws_res.success);
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");

    // 4. Hard-linked target is rejected to avoid mutating another path.
    let hardlink = outside.path().join("doc_hardlink.md");
    fs::hard_link(&file, &hardlink).unwrap();
    let full_ctx = make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never);
    let hl_res = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool("h1", json!({"ref_id": xref.id, "content": "hardlink-edit"}), Arc::clone(&full_ctx)),
    )
    .await;
    assert!(!hl_res.success);
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");
    fs::remove_file(&hardlink).unwrap();

    // 5. Out-of-branch ref_id is denied.
    let other_file = outside.path().join("other.md");
    fs::write(&other_file, "secret").unwrap();
    let (other_xref, _, _) = storage
        .library()
        .register_external_ref(RegisterExternalRefInput {
            path: other_file.to_string_lossy().into_owned(),
            display_name: Some("other.md".into()),
            mime_type: Some("text/markdown".into()),
            add_to_library: true,
            ..Default::default()
        })
        .await
        .unwrap();
    let scope_res = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool("s1", json!({"ref_id": other_xref.id, "content": "hijack"}), full_ctx),
    )
    .await;
    assert!(!scope_res.success);
    assert_eq!(fs::read_to_string(&other_file).unwrap(), "secret");
}

#[tokio::test]
async fn rejects_moved_and_replaced_file_id() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::open_in_dir(home.path()).unwrap();

    let orig_path = dir.path().join("target.md");
    let moved_path = dir.path().join("moved.md");
    fs::write(&orig_path, "original owner").unwrap();
    let (xref, _, _) = storage
        .library()
        .register_external_ref(RegisterExternalRefInput {
            path: orig_path.to_string_lossy().into_owned(),
            display_name: Some("target.md".into()),
            mime_type: Some("text/markdown".into()),
            add_to_library: true,
            ..Default::default()
        })
        .await
        .unwrap();

    // Move the original file elsewhere and drop an unrelated file at the old path.
    fs::rename(&orig_path, &moved_path).unwrap();
    fs::write(&orig_path, "unrelated replacement").unwrap();

    let (chat_id, branch_id) = setup_chat_with_attachment(&storage, &xref.id, "target.md", 14).await;
    let tool = WriteAttachmentTool::for_chat(
        storage.chats().clone(),
        storage.library().clone(),
        chat_id,
        branch_id,
        None,
    );
    let ctx = make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never);
    let res = ToolOrchestrator::run(
        tool.as_ref(),
        call_tool("m1", json!({"ref_id": xref.id, "content": "bad overwrite"}), ctx),
    )
    .await;
    assert!(!res.success);
    assert_eq!(fs::read_to_string(&orig_path).unwrap(), "unrelated replacement");
    assert_eq!(fs::read_to_string(&moved_path).unwrap(), "original owner");
}

#[tokio::test]
async fn write_attachment_concurrency_domain_and_replace_file_id_behavior() {
    use openo1_tools::ConcurrencyDomain;
    use super::AttachmentWriteCommit;
    use openo1_tools::registry::BlockingCommit;

    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let file = project.path().join("README.md");
    fs::write(&file, "before").unwrap();
    let canonical = fs::canonicalize(&file).unwrap();
    let before_id = inspect_file_identity(&canonical).unwrap().file_id_128;

    // Cross-workspace Chat call targeting a file outside ctx.workspace_root locks
    // by the target's parent directory instead of Chat's unrelated workspace root.
    let commit = AttachmentWriteCommit {
        target: openo1_storage::WritableAttachmentTarget {
            ref_id: "xref_test".into(),
            display_name: "README.md".into(),
            mime_type: "text/markdown".into(),
            source_kind: "external_ref",
            canonical_path: canonical.clone(),
            expected_volume_guid: None,
            expected_file_id_128: None,
            fallback_byte_len: Some(6),
        },
        plan: super::EditPlan::ReplaceAllContent("after".into()),
        expected_sha256: None,
        expected_byte_len: None,
        committed_paths: Arc::default(),
    };
    let ctx = make_ctx(home.path(), SandboxPolicy::DangerFullAccess, ApprovalPolicy::Never);
    let inv = call_tool("dom1", json!({"ref_id": "xref_test", "content": "after"}), Arc::clone(&ctx));
    let domain = commit.concurrency_domain(&inv);
    match domain {
        ConcurrencyDomain::WorkspaceWritePaths { workdir, paths } => {
            assert_eq!(workdir, canonical.parent().unwrap());
            assert_eq!(paths, vec![canonical.clone()]);
        }
        other => panic!("expected WorkspaceWritePaths, got {other:?}"),
    }

    // Verify atomic replace succeeds; on NTFS ReplaceFileW assigns a new file_id_128
    // while leaving the old ID unresolvable, confirming why resolve_writable_attachment_target
    // must gate replacement rejection on `resolve_file_by_id` still locating the old file elsewhere.
    let before_vol = inspect_file_identity(&canonical).unwrap().volume_guid_path;
    let res = Box::new(commit).execute(inv).unwrap();
    assert!(res.success);
    assert_eq!(fs::read_to_string(&canonical).unwrap(), "after");
    let after_id = inspect_file_identity(&canonical).unwrap().file_id_128;
    assert!(after_id.is_some());
    #[cfg(windows)]
    if let (Some(vol), Some(old_fid)) = (before_vol.as_deref(), before_id.as_deref()) {
        assert!(openo1_storage::resolve_file_by_id(vol, old_fid).is_none());
    }
    #[cfg(not(windows))]
    let _ = (before_vol, before_id);

    // Permission policy helpers deny write_attachment in /plan and ReadOnly modes.
    let mut plan_ctx = (*ctx).clone();
    plan_ctx.work_intent = Some(WorkIntent::Plan);
    assert!(!plan_ctx.permits_intent_tool("write_attachment"));
    assert!(!openo1_tools::capability::workspace_tool_allowed(
        "write_attachment",
        &CapabilityPolicy::from_tier(PermissionTier::ReadOnly),
    ));
}
