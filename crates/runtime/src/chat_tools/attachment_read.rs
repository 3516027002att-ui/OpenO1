//! Scoped `read_attachment(ref_id, byte_offset, limit)` tool shared by Chat and Work.
//!
//! Security boundary:
//! - Chat scope: verifies `ref_id` (`art_...` or `xref_...`) belongs to a visible
//!   ancestor `chat_nodes.attachments_json` on the active branch.
//! - Work scope: verifies `ref_id` belongs to `work_attachments` or `work_injections`
//!   bound to THIS `work_id`.
//! - Never accepts raw local filesystem paths.
//! - UTF-8 safe byte-offset paging; `archive_output() = false` to prevent recursion.

use std::sync::Arc;

use async_trait::async_trait;
use openo1_storage::{ChatsRepo, LibraryRepo, RecoveryRepo};
use openo1_tools::{
    ApprovalRequirement, ConcurrencyDomain, FunctionToolSpec, MutationDomain, ToolError,
    ToolHandler, ToolInvocation, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;

use super::parse_fn_args;

const DEFAULT_PAGE_BYTES: usize = 32 * 1024;
const MAX_PAGE_BYTES: usize = 64 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadAttachmentArgs {
    ref_id: String,
    #[serde(default)]
    byte_offset: u64,
    #[serde(default)]
    limit: Option<usize>,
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

pub struct ReadAttachmentTool {
    library: LibraryRepo,
    scope: AttachmentScope,
}

impl ReadAttachmentTool {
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
        })
    }

    pub fn for_work(
        recovery: RecoveryRepo,
        library: LibraryRepo,
        work_id: String,
    ) -> Arc<Self> {
        Arc::new(Self {
            library,
            scope: AttachmentScope::Work { recovery, work_id },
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
                "无权访问该附件：仅允许读取当前会话可见分支或当前任务已绑定的附件。".into(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl ToolHandler for ReadAttachmentTool {
    fn archive_output(&self) -> bool {
        false
    }

    fn name(&self) -> &'static str {
        "read_attachment"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "read_attachment".to_string(),
            description: "Reads a UTF-8 safe byte page from an attachment (`art_...` or `xref_...`) scoped strictly to the current visible Chat branch or bound Work attachments/injections. Never accepts filesystem paths.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "ref_id": {
                        "type": "string",
                        "description": "Attachment reference ID (`art_...` or `xref_...`)."
                    },
                    "byte_offset": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "UTF-8 character-boundary byte offset to start reading from (default 0)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 4,
                        "maximum": 65536,
                        "description": "Maximum UTF-8 bytes to return (default 32768, min 4, max 65536)."
                    }
                },
                "required": ["ref_id"],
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
        ConcurrencyDomain::LocalStoreRead
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args: ReadAttachmentArgs = parse_fn_args("read_attachment", &invocation.payload)?;
        let ref_id = args.ref_id.trim();
        if ref_id.is_empty() {
            return Err(ToolError::RespondToModel("ref_id 不能为空。".into()));
        }
        self.check_access(ref_id).await?;
        let limit = args.limit.unwrap_or(DEFAULT_PAGE_BYTES).clamp(4, MAX_PAGE_BYTES);
        let (content, name, total_len, next_offset, eof) = self
            .library
            .read_attachment_slice(ref_id, args.byte_offset, limit)
            .await
            .map_err(|e| ToolError::RespondToModel(format!("读取附件失败: {e}")))?;

        let payload = json!({
            "ref_id": ref_id,
            "name": name,
            "byte_len": total_len,
            "byte_offset": args.byte_offset,
            "next_byte_offset": next_offset,
            "eof": eof,
            "content": content,
        });
        Ok(ToolResult::ok_with_metadata(
            serde_json::to_string(&payload)
                .map_err(|e| ToolError::RespondToModel(format!("序列化失败: {e}")))?,
            json!({
                "ref_id": ref_id,
                "name": name,
                "byte_len": total_len,
                "byte_offset": args.byte_offset,
                "eof": eof,
                "next_byte_offset": args.byte_offset.saturating_add(content.len() as u64),
            }),
        ))
    }
}
