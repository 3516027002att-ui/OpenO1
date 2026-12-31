//! Scoped `write_attachment` tool shared by Chat and Work.
//!
//! Security & integrity invariants:
//! - Chat scope: verifies `ref_id` (`art_...` or `xref_...`) belongs to a visible
//!   ancestor `chat_nodes.attachments_json` on the active branch.
//! - Work scope: verifies `ref_id` belongs to `work_attachments` or `work_injections`
//!   bound to THIS `work_id`.
//! - Never accepts raw local filesystem paths and never echoes host absolute paths
//!   back to the model (approval prompts shown to the user may display the path).
//! - Never mutates immutable `ArtifactStore` SHA-256 blobs in place; refuses
//!   artifacts without a live local backing source file.
//! - Participates fully in `/plan` read-only denial, `CapabilityPolicy`,
//!   `SandboxPolicy`, `ApprovalPolicy`, `ToolAccessPolicy`, `ResourceCoordinator`
//!   path-level locking (mutually exclusive with `apply_patch` on the same file),
//!   and `ReplayClass::SideEffecting`.
//! - Rejects Recycle Bin paths, cloud placeholders, symlinks, NTFS junctions,
//!   hard-linked files, read-only files, and moved+replaced Windows `FileId`s.
//! - Preserves text encoding (UTF-8 / UTF-8 BOM / UTF-16 LE / UTF-16 BE) and pure
//!   CRLF line endings; commits via same-directory temp file + `sync_all` + CAS
//!   re-verification + atomic replace (`ReplaceFileW` on Windows / `rename` on Unix).

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use openo1_protocol::{ApprovalPolicy, CapabilityKind, PermissionTier, SandboxPolicy};
use openo1_storage::{
    ChatsRepo, LibraryRepo, RecoveryRepo, WritableAttachmentTarget, inspect_file_identity,
    is_cloud_placeholder, is_in_recycle_bin, is_non_cloud_reparse_point, normalize_local_path,
    resolve_file_by_id, sha256_hex,
};
use openo1_tools::is_within_allowed_roots;
use openo1_tools::orchestrator::ApprovalRequirement;
use openo1_tools::project_file::{linked, open_absolute_regular_single_link};
use openo1_tools::registry::BlockingCommit;
use openo1_tools::{
    ConcurrencyDomain, FunctionToolSpec, MutationDomain, ReplayClass, ToolContext, ToolError,
    ToolHandler, ToolInvocation, ToolOrchestrator, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;
use uuid::Uuid;

use super::parse_fn_args;

const MAX_WRITE_FILE_BYTES: u64 = 64 * 1024 * 1024;
const REASON_WRITE_ATTACHMENT: &str = "已由 Agent 通过 write_attachment 修改";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteAttachmentArgs {
    ref_id: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    old_text: Option<String>,
    #[serde(default)]
    new_text: Option<String>,
    #[serde(default)]
    replace_all: bool,
    #[serde(default)]
    expected_sha256: Option<String>,
    #[serde(default)]
    expected_byte_len: Option<u64>,
}

enum EditPlan {
    ReplaceAllContent(String),
    ReplaceText {
        old_text: String,
        new_text: String,
        replace_all: bool,
    },
}

enum AttachmentScope {
    Chat {
        chats: ChatsRepo,
        chat_id: String,
        branch_id: String,
        project_id: Option<String>,
    },
    Work {
        recovery: RecoveryRepo,
        work_id: String,
    },
}

pub struct WriteAttachmentTool {
    library: LibraryRepo,
    scope: AttachmentScope,
    committed_paths: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl WriteAttachmentTool {
    pub fn for_chat(
        chats: ChatsRepo,
        library: LibraryRepo,
        chat_id: String,
        branch_id: String,
        project_id: Option<String>,
    ) -> Arc<Self> {
        Arc::new(Self {
            library,
            scope: AttachmentScope::Chat {
                chats,
                chat_id,
                branch_id,
                project_id,
            },
            committed_paths: Arc::default(),
        })
    }

    pub fn for_work(recovery: RecoveryRepo, library: LibraryRepo, work_id: String) -> Arc<Self> {
        Arc::new(Self {
            library,
            scope: AttachmentScope::Work { recovery, work_id },
            committed_paths: Arc::default(),
        })
    }

    async fn check_access(&self, ref_id: &str) -> Result<(), ToolError> {
        let allowed = match &self.scope {
            AttachmentScope::Chat {
                chats,
                chat_id,
                branch_id,
                project_id,
            } => chats
                .visible_attachment_ref(chat_id, branch_id, project_id.as_deref(), ref_id)
                .await
                .map_err(|e| ToolError::RespondToModel(format!("附件权限校验失败: {e}")))?,
            AttachmentScope::Work { recovery, work_id } => recovery
                .work_has_attachment_ref(work_id, ref_id)
                .await
                .map_err(|e| ToolError::RespondToModel(format!("附件权限校验失败: {e}")))?,
        };
        if !allowed {
            return Err(ToolError::RespondToModel(
                "无权写入该附件：仅允许写入当前会话可见分支或当前任务已绑定的本地文本附件。".into(),
            ));
        }
        Ok(())
    }
}

fn parse_edit_plan(args: WriteAttachmentArgs) -> Result<(String, EditPlan, Option<String>, Option<u64>), ToolError> {
    let ref_id = args.ref_id.trim().to_owned();
    if ref_id.is_empty() {
        return Err(ToolError::RespondToModel("ref_id 不能为空。".into()));
    }
    let expected_sha256 = args
        .expected_sha256
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    if let Some(ref sha) = expected_sha256
        && (sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return Err(ToolError::RespondToModel(
            "expected_sha256 必须是 64 位十六进制 SHA-256 字符串。".into(),
        ));
    }

    let plan = match (args.content, args.old_text, args.new_text) {
        (Some(content), None, None) => {
            if args.replace_all {
                return Err(ToolError::RespondToModel(
                    "replace_all 只能与 old_text / new_text 一起使用。".into(),
                ));
            }
            EditPlan::ReplaceAllContent(content)
        }
        (None, Some(old_text), Some(new_text)) => {
            if old_text.is_empty() {
                return Err(ToolError::RespondToModel("old_text 不能为空。".into()));
            }
            EditPlan::ReplaceText {
                old_text,
                new_text,
                replace_all: args.replace_all,
            }
        }
        _ => {
            return Err(ToolError::RespondToModel(
                "请二选一提供参数：要么仅传 `content`（整文件替换），要么同时传 `old_text` 与 `new_text`（精确替换）。".into(),
            ));
        }
    };
    Ok((ref_id, plan, expected_sha256, args.expected_byte_len))
}

fn base_policy_denial(ctx: &ToolContext) -> Option<ApprovalRequirement> {
    if !ctx.capability_policy.allow_workspace_write
        || ctx.capability_policy.permission_tier == PermissionTier::ReadOnly
    {
        return Some(ApprovalRequirement::Forbidden {
            reason: "write_attachment is forbidden because workspace write access is disabled"
                .to_string(),
        });
    }
    if matches!(ctx.sandbox_policy, SandboxPolicy::ReadOnly) {
        return Some(ApprovalRequirement::Forbidden {
            reason: "write_attachment is forbidden under read-only sandbox policy".to_string(),
        });
    }
    None
}

#[async_trait]
impl ToolHandler for WriteAttachmentTool {
    fn archive_output(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "write_attachment"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Workspace)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "write_attachment".to_string(),
            description: "Writes directly back to a local text file dragged/attached to the current visible Chat branch or bound Work (`art_...` with a local source or `xref_...`). Never accepts raw filesystem paths and never mutates immutable ArtifactStore blobs. Use either `content` (full overwrite) or `old_text`+`new_text` (exact unique replacement unless `replace_all: true`). Only call when the user explicitly asked to modify/write the file.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref_id": {
                        "type": "string",
                        "description": "Attachment reference ID (`art_...` or `xref_...`)."
                    },
                    "content": {
                        "type": "string",
                        "description": "Full replacement UTF-8 text (mutually exclusive with old_text/new_text)."
                    },
                    "old_text": {
                        "type": "string",
                        "description": "Exact non-empty substring to replace (must appear exactly once unless replace_all is true)."
                    },
                    "new_text": {
                        "type": "string",
                        "description": "Replacement text for old_text."
                    },
                    "replace_all": {
                        "type": "boolean",
                        "description": "Replace every occurrence of old_text (default false)."
                    },
                    "expected_sha256": {
                        "type": "string",
                        "description": "Optional lowercase 64-hex SHA-256 optimistic concurrency precondition."
                    },
                    "expected_byte_len": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional exact current file byte length precondition."
                    }
                },
                "required": ["ref_id"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        true
    }

    fn replay_class(&self, _: &ToolInvocation) -> ReplayClass {
        ReplayClass::SideEffecting
    }

    fn mutation_domain(&self, _: &ToolInvocation) -> MutationDomain {
        MutationDomain::WorkspaceGlobal
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        Ok(base_policy_denial(&invocation.context).unwrap_or(ApprovalRequirement::Skip))
    }

    async fn prepare_blocking_commit_async(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<Option<Box<dyn BlockingCommit>>, ToolError> {
        let args: WriteAttachmentArgs = parse_fn_args("write_attachment", &invocation.payload)?;
        let (ref_id, plan, expected_sha256, expected_byte_len) = parse_edit_plan(args)?;
        self.check_access(&ref_id).await?;
        let target = self
            .library
            .resolve_writable_attachment_target(&ref_id)
            .await
            .map_err(|e| ToolError::RespondToModel(e.to_string()))?;

        Ok(Some(Box::new(AttachmentWriteCommit {
            target,
            plan,
            expected_sha256,
            expected_byte_len,
            committed_paths: Arc::clone(&self.committed_paths),
        })))
    }

    async fn after_commit(&self, _context: &ToolContext, call_id: &str, succeeded: bool) {
        let written = self
            .committed_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(call_id);
        if succeeded && let Some(path) = written {
            let _ = self
                .library
                .mark_external_refs_modified_by_agent_with_reason(&path, REASON_WRITE_ATTACHMENT)
                .await;
        }
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        ToolOrchestrator::execute_inner(self, invocation).await
    }
}

struct AttachmentWriteCommit {
    target: WritableAttachmentTarget,
    plan: EditPlan,
    expected_sha256: Option<String>,
    expected_byte_len: Option<u64>,
    committed_paths: Arc<Mutex<HashMap<String, PathBuf>>>,
}

impl BlockingCommit for AttachmentWriteCommit {
    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let ctx = &invocation.context;
        let effective_workdir =
            openo1_tools::resolve_effective_workdir(&ctx.workspace_root, Some(&ctx.cwd));
        // Lock under `effective_workdir` when inside it (matching `apply_patch`);
        // otherwise partition by the file's parent directory so two callers with
        // different cwds (e.g. Chat vs Work) serialize on the same target file
        // instead of holding unrelated workspace read guards.
        let lock_workdir = if ctx.access_policy.is_none()
            && !is_within_allowed_roots(&self.target.canonical_path, std::slice::from_ref(&effective_workdir))
        {
            self.target
                .canonical_path
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or(effective_workdir)
        } else {
            effective_workdir
        };
        ConcurrencyDomain::from_legacy(
            MutationDomain::WorkspacePaths(vec![self.target.canonical_path.clone()]),
            lock_workdir,
        )
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let ctx = &invocation.context;
        if let Some(denied) = base_policy_denial(ctx) {
            return Ok(denied);
        }
        let path = &self.target.canonical_path;
        match &ctx.sandbox_policy {
            SandboxPolicy::ReadOnly => unreachable!("handled by base_policy_denial"),
            SandboxPolicy::WorkspaceWrite { .. } => {
                let roots = ctx.allowed_write_roots();
                if !is_within_allowed_roots(path, &roots) {
                    return Ok(ApprovalRequirement::Forbidden {
                        reason: format!(
                            "write_attachment target '{}' is outside writable workspace roots",
                            self.target.display_name
                        ),
                    });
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
                let inside = is_within_allowed_roots(path, &roots);
                ctx.approval_policy == ApprovalPolicy::UnlessTrusted || !inside
            }
            (SandboxPolicy::ReadOnly, _) => unreachable!(),
        };

        if needs_approval {
            Ok(ApprovalRequirement::NeedsApproval {
                key: format!("write_attachment:{}", path.display()),
                reason: "Writing to an attached local file requires user approval under current policy".to_string(),
                summary: format!("write_attachment [{} ({})]", self.target.display_name, path.display()),
            })
        } else {
            Ok(ApprovalRequirement::Skip)
        }
    }

    fn execute(self: Box<Self>, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ctx = &invocation.context;
        if ctx.cancel_token.is_cancelled() {
            return Err(ToolError::Aborted("turn interrupted".into()));
        }
        ctx.check_permission()?;

        let path = &self.target.canonical_path;
        let name = &self.target.display_name;

        // Re-verify live file identity & link invariants immediately before reading.
        let original_bytes = read_safe_regular(path, name)?;
        let actual_meta = fs::symlink_metadata(path)
            .map_err(|e| ToolError::RespondToModel(format!("无法读取附件 '{name}' 状态: {e}")))?;
        if actual_meta.permissions().readonly() {
            return Err(ToolError::RespondToModel(format!(
                "附件 '{name}' 当前为只读文件，未修改磁盘。"
            )));
        }
        if let (Some(vol), Some(fid)) = (
            self.target.expected_volume_guid.as_deref(),
            self.target.expected_file_id_128.as_deref(),
        ) {
            if let Ok(cur_id) = inspect_file_identity(path)
                && let Some(cur_fid) = cur_id.file_id_128.as_deref()
                && !cur_fid.eq_ignore_ascii_case(fid)
                && let Some(by_id) = resolve_file_by_id(vol, fid)
            {
                let path_norm = normalize_local_path(&path.to_string_lossy());
                let id_norm = normalize_local_path(&by_id.to_string_lossy());
                if !path_norm.is_empty() && path_norm != id_norm {
                    return Err(ToolError::RespondToModel(format!(
                        "附件 '{name}' 对应的原文件已被移动，已拒绝写入以避免覆盖其他文件。"
                    )));
                }
            }
        }

        let current_sha = sha256_hex(&original_bytes);
        if let Some(expected_len) = self.expected_byte_len
            && original_bytes.len() as u64 != expected_len
        {
            return Err(ToolError::RespondToModel(format!(
                "附件 '{name}' 当前大小 ({}) 与 expected_byte_len ({expected_len}) 不符，未写入。",
                original_bytes.len()
            )));
        }
        if let Some(expected_sha) = self.expected_sha256.as_deref()
            && current_sha != expected_sha
        {
            return Err(ToolError::RespondToModel(format!(
                "附件 '{name}' 当前内容哈希与 expected_sha256 不符，未写入。"
            )));
        }

        let (encoding, crlf, current_text) = decode_text(&original_bytes, name)?;
        let (next_text, mode, replacements) = match self.plan {
            EditPlan::ReplaceAllContent(content) => {
                let normalized = if crlf {
                    content.replace("\r\n", "\n")
                } else {
                    content
                };
                (normalized, "overwrite", 1usize)
            }
            EditPlan::ReplaceText {
                old_text,
                new_text,
                replace_all,
            } => {
                let (needle, replacement) = if crlf {
                    (old_text.replace("\r\n", "\n"), new_text.replace("\r\n", "\n"))
                } else {
                    (old_text, new_text)
                };
                let count = current_text.matches(&needle).count();
                if count == 0 {
                    return Err(ToolError::RespondToModel(format!(
                        "在附件 '{name}' 中未找到匹配的 old_text，未写入。"
                    )));
                }
                if !replace_all && count > 1 {
                    return Err(ToolError::RespondToModel(format!(
                        "old_text 在附件 '{name}' 中匹配了 {count} 处；请提供更多上下文以保证唯一匹配，或设置 replace_all=true。"
                    )));
                }
                let updated = if replace_all {
                    current_text.replace(&needle, &replacement)
                } else {
                    current_text.replacen(&needle, &replacement, 1)
                };
                (updated, "replace", count)
            }
        };

        let next_bytes = encode_text(&next_text, encoding, crlf);
        if next_bytes == original_bytes {
            return Ok(ToolResult::ok_with_metadata(
                format!("No changes needed for attachment '{name}' ({}).", self.target.ref_id),
                json!({
                    "ref_id": self.target.ref_id,
                    "name": name,
                    "source_kind": self.target.source_kind,
                    "mode": mode,
                    "changed": false,
                    "replacements": 0,
                    "byte_len": original_bytes.len() as u64,
                    "sha256": current_sha,
                }),
            ));
        }

        // Write to sibling temp file, fsync, CAS re-verify, preserve permissions, atomic replace.
        let dir = path
            .parent()
            .ok_or_else(|| ToolError::RespondToModel("无法确定目标文件目录。".into()))?;
        let tmp = dir.join(format!(".openo1-wa-{}.tmp", Uuid::new_v4().simple()));
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| ToolError::RespondToModel(format!("无法创建临时文件: {e}")))?;

        let commit_res = (|| -> Result<(), ToolError> {
            output
                .write_all(&next_bytes)
                .and_then(|_| output.sync_all())
                .map_err(|e| ToolError::RespondToModel(format!("写入临时文件失败: {e}")))?;
            drop(output);

            ctx.check_permission()?;
            if ctx.cancel_token.is_cancelled() {
                return Err(ToolError::Aborted("turn interrupted".into()));
            }
            let latest_bytes = read_safe_regular(path, name)?;
            let latest_meta = fs::symlink_metadata(path)
                .map_err(|e| ToolError::RespondToModel(format!("原文件状态变化: {e}")))?;
            if latest_meta.permissions().readonly()
                || latest_bytes.len() != original_bytes.len()
                || latest_bytes != original_bytes
            {
                return Err(ToolError::RespondToModel(format!(
                    "附件 '{name}' 在写入期间已被外部修改或变为只读，已取消覆盖。"
                )));
            }
            fs::set_permissions(&tmp, latest_meta.permissions())
                .map_err(|e| ToolError::RespondToModel(format!("无法保留文件权限: {e}")))?;
            replace_existing(&tmp, path)
                .map_err(|e| ToolError::RespondToModel(format!("无法原子替换原文件: {e}")))?;
            Ok(())
        })();

        if commit_res.is_err() {
            let _ = fs::remove_file(&tmp);
            commit_res?;
        }

        self.committed_paths
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(invocation.call_id, path.clone());
        let next_sha = sha256_hex(&next_bytes);
        let snapshot_note = if self.target.source_kind == "managed_source" {
            " Note: the backing local file was updated, while the historical `art_...` snapshot remains immutable (re-reading that old `art_...` handle still returns the pre-write bytes)."
        } else {
            ""
        };
        let summary = format!(
            "Updated attachment '{name}' ({}, mode={mode}, replacements={replacements}, bytes={}).{snapshot_note}",
            self.target.ref_id,
            next_bytes.len(),
        );
        // Never echo the host absolute filesystem path back to the model.
        Ok(ToolResult::ok_with_metadata(
            summary,
            json!({
                "ref_id": self.target.ref_id,
                "name": name,
                "source_kind": self.target.source_kind,
                "mode": mode,
                "changed": true,
                "replacements": replacements,
                "byte_len": next_bytes.len() as u64,
                "sha256": next_sha,
                "artifact_snapshot_immutable": self.target.source_kind == "managed_source",
            }),
        ))
    }
}

#[derive(Clone, Copy)]
enum TextEncoding {
    Utf8,
    Utf8Bom,
    Utf16Le,
    Utf16Be,
}

fn read_safe_regular(path: &Path, name: &str) -> Result<Vec<u8>, ToolError> {
    if is_in_recycle_bin(path) {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 位于回收站中，已拒绝写入。"
        )));
    }
    if is_cloud_placeholder(path) {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 为云端占位符，已拒绝写入。"
        )));
    }
    if is_non_cloud_reparse_point(path) {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 为符号链接或联接点，已拒绝写入。"
        )));
    }
    let sym_meta = fs::symlink_metadata(path)
        .map_err(|e| ToolError::RespondToModel(format!("附件 '{name}' 不可访问: {e}")))?;
    if !sym_meta.is_file() || linked(&sym_meta) {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 不是普通文件，已拒绝写入。"
        )));
    }
    let file = open_absolute_regular_single_link(path).map_err(|e| {
        ToolError::RespondToModel(format!(
            "无法以安全单链接方式打开附件 '{name}': {e}"
        ))
    })?;
    let meta = file
        .metadata()
        .map_err(|e| ToolError::RespondToModel(format!("无法读取附件 '{name}' 元数据: {e}")))?;
    if !meta.is_file() || linked(&meta) {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 不是普通文件，已拒绝写入。"
        )));
    }
    let canonical = fs::canonicalize(path)
        .map_err(|e| ToolError::RespondToModel(format!("无法规范化附件 '{name}' 路径: {e}")))?;
    if normalize_local_path(&canonical.to_string_lossy())
        != normalize_local_path(&path.to_string_lossy())
    {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 路径已发生重定向，已拒绝写入。"
        )));
    }
    if meta.len() > MAX_WRITE_FILE_BYTES {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 超过 64 MiB 单文件限制，未写入。"
        )));
    }
    let mut bytes = Vec::with_capacity(meta.len().min(MAX_WRITE_FILE_BYTES) as usize);
    file.take(MAX_WRITE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| ToolError::RespondToModel(format!("读取附件 '{name}' 失败: {e}")))?;
    if bytes.len() as u64 > MAX_WRITE_FILE_BYTES {
        return Err(ToolError::RespondToModel(format!(
            "附件 '{name}' 超过 64 MiB 单文件限制，未写入。"
        )));
    }
    Ok(bytes)
}

fn decode_text(bytes: &[u8], name: &str) -> Result<(TextEncoding, bool, String), ToolError> {
    let unsupported = || {
        ToolError::RespondToModel(format!(
            "附件 '{name}' 不是支持的文本编码（UTF-8 / 带 BOM 的 UTF-16），未写入。"
        ))
    };
    let (encoding, mut text) = match bytes {
        [255, 254, rest @ ..] | [254, 255, rest @ ..] => {
            if !rest.len().is_multiple_of(2) {
                return Err(unsupported());
            }
            let le = bytes[0] == 255;
            let units = rest.chunks_exact(2).map(|b| {
                if le {
                    u16::from_le_bytes([b[0], b[1]])
                } else {
                    u16::from_be_bytes([b[0], b[1]])
                }
            });
            let text = char::decode_utf16(units)
                .collect::<Result<String, _>>()
                .map_err(|_| unsupported())?;
            (
                if le {
                    TextEncoding::Utf16Le
                } else {
                    TextEncoding::Utf16Be
                },
                text,
            )
        }
        _ => {
            let raw = std::str::from_utf8(bytes).map_err(|_| unsupported())?;
            if let Some(stripped) = raw.strip_prefix('\u{feff}') {
                (TextEncoding::Utf8Bom, stripped.to_owned())
            } else {
                (TextEncoding::Utf8, raw.to_owned())
            }
        }
    };
    if text
        .chars()
        .any(|ch| ch.is_control() && !matches!(ch, '\t' | '\r' | '\n' | '\u{c}'))
    {
        return Err(unsupported());
    }
    let crlf = text.contains("\r\n")
        && text
            .as_bytes()
            .windows(2)
            .all(|p| p[1] != b'\n' || p[0] == b'\r')
        && !text.starts_with('\n');
    if crlf {
        text = text.replace("\r\n", "\n");
    }
    Ok((encoding, crlf, text))
}

fn encode_text(text: &str, encoding: TextEncoding, crlf: bool) -> Vec<u8> {
    let restored;
    let body = if crlf {
        restored = text.replace("\r\n", "\n").replace('\n', "\r\n");
        restored.as_str()
    } else {
        text
    };
    match encoding {
        TextEncoding::Utf8 => body.as_bytes().to_owned(),
        TextEncoding::Utf8Bom => [b"\xef\xbb\xbf".as_slice(), body.as_bytes()].concat(),
        TextEncoding::Utf16Le => std::iter::once(0xfeffu16)
            .chain(body.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect(),
        TextEncoding::Utf16Be => std::iter::once(0xfeffu16)
            .chain(body.encode_utf16())
            .flat_map(u16::to_be_bytes)
            .collect(),
    }
}

#[cfg(windows)]
fn replace_existing(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null;
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    fn wide(p: &Path) -> std::io::Result<Vec<u16>> {
        let mut w: Vec<u16> = p.as_os_str().encode_wide().collect();
        if w.contains(&0) {
            return Err(std::io::ErrorKind::InvalidInput.into());
        }
        w.push(0);
        Ok(w)
    }
    let (src, dst) = (wide(tmp)?, wide(dst)?);
    // SAFETY: NUL-terminated UTF-16 buffers live for the duration of the call.
    // ReplaceFileW preserves original Windows ACLs and alternate data streams.
    let ok = unsafe { ReplaceFileW(dst.as_ptr(), src.as_ptr(), null(), 0, null(), null()) };
    if ok == 0 {
        Err(std::io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(not(windows))]
fn replace_existing(tmp: &Path, dst: &Path) -> std::io::Result<()> {
    fs::rename(tmp, dst)
}

#[cfg(test)]
mod tests;
