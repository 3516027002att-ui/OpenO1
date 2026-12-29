//! Deterministic fixtures for layout tests. Only the test harness builds
//! this module. No application window or headless command registers it.

use serde_json::json;

use crate::api::dto::{
    BranchRole, Chat, ChatNode, ChatOutlineItem, ChatRole, DreamState, NodeReaction,
    NodeVisibility, OrchestrationProfileKind, PendingApprovalView, Project, TokenUsage,
    WorkCallbackPolicy, WorkRecord, WorkStatus,
};
use crate::app::state::{LiveTurn, Preview, ToolCallView};
use crate::ui::Root;

pub fn shell(root: &mut Root) {
    root.app.preview = Some(build(false));
}

pub fn chat_long(root: &mut Root) {
    root.app.preview = Some(build(true));
}

fn build(long: bool) -> Preview {
    let turns = if long { 240 } else { 12 };
    let now = 1_765_965_600_000u64;

    let mut nodes = Vec::with_capacity(turns);
    let mut outline = Vec::with_capacity(turns);
    for i in 0..turns {
        let is_user = i % 2 == 0;
        let role = if is_user {
            ChatRole::User
        } else {
            ChatRole::Assistant
        };
        let text = if is_user {
            format!(
                "第 {} 轮：帮我把这一段的结论改写成可验证的表述。",
                i / 2 + 1
            )
        } else {
            format!(
                "第 {} 轮回复：这里给出三条可验证结论，并说明各自的边界条件与失败模式。\n\n- 结论一\n- 结论二\n- 结论三",
                i / 2 + 1
            )
        };
        let preview: String = text.chars().take(8).collect();
        let id = format!("node_preview_{i:04}");
        nodes.push(ChatNode {
            id: id.clone(),
            chat_id: "chat_preview".into(),
            parent_id: if i == 0 {
                None
            } else {
                Some(format!("node_preview_{:04}", i - 1))
            },
            branch_id: "br_main".into(),
            branch_role: BranchRole::Active,
            visibility: NodeVisibility::Visible,
            revert_group_id: None,
            dream_state: DreamState::Pending,
            depth: i as u32,
            seq: i as u64,
            role,
            content_text: text,
            preview_text: preview.clone(),
            reasoning_text: if !is_user && i % 4 == 1 {
                Some("先确认约束，再比较两种实现路径的代价。".into())
            } else {
                None
            },
            attachments: Vec::new(),
            annotations: Vec::new(),
            reactions: if i % 6 == 3 {
                vec![NodeReaction {
                    emoji: "👍".into(),
                    actor: "user".into(),
                    created_at_ms: now,
                }]
            } else {
                Vec::new()
            },
            tool_calls: Vec::new(),
            usage: Some(TokenUsage {
                input_tokens: 120,
                output_tokens: 340,
                cached_input_tokens: 64,
                total_tokens: 460,
            }),
            metadata: json!({}),
            created_at_ms: now + i as u64 * 30_000,
        });
        outline.push(ChatOutlineItem {
            id,
            parent_id: None,
            branch_id: "br_main".into(),
            depth: i as u32,
            seq: i as u64,
            role,
            preview_text: preview,
            has_attachments: false,
            annotation_count: 0,
            reaction_count: 0,
            created_at_ms: now + i as u64 * 30_000,
        });
    }

    let live = if long {
        Some(LiveTurn {
            turn_id: Some("turn_preview".into()),
            final_reply: false,
            model: Some("deepseek-chat".into()),
            message: "正在流式输出这段回复".into(),
            reasoning: "先核对上一轮的结论，再给出改写。".into(),
            step_has_reasoning_delta: false,
            tool_calls: vec![ToolCallView {
                call_id: "call_preview".into(),
                tool_name: "web_search".into(),
                arguments_preview: "{\"query\":\"滞回压缩\"}".into(),
                output_preview: Some("3 条结果".into()),
                success: Some(true),
                duration_ms: Some(412),
            }],
            usage: TokenUsage {
                input_tokens: 220,
                output_tokens: 96,
                cached_input_tokens: 128,
                total_tokens: 316,
            },
            active: true,
            segments: Vec::new(),
            started_at: None,
            elapsed_ms: None,
        })
    } else {
        None
    };

    Preview {
        title: if long {
            "长会话预览".into()
        } else {
            "工作台预览".into()
        },
        projects: vec![
            project("proj_preview_1", "OpenO1 后端", true),
            project("proj_preview_2", "动效研究", false),
        ],
        chats: vec![
            chat("chat_preview", "proj_preview_1", "会话树与压缩导航", true),
            chat("chat_preview_2", "proj_preview_1", "记忆中心梳理", false),
            chat("chat_preview_3", "proj_preview_2", "珍珠白主题", false),
        ],
        nodes,
        outline,
        live,
        works: vec![work(now)],
        approvals: vec![PendingApprovalView {
            seq: 1,
            approval_id: "apr_preview".into(),
            scope_id: "scope_preview".into(),
            call_id: "call_preview".into(),
            work_id: Some("work_preview".into()),
            chat_id: Some("chat_preview".into()),
            capability: Some("workspace".into()),
            tool_name: "write_file".into(),
            reason: "将修改写入工作区".into(),
            summary: "crates/core/src/lib.rs".into(),
            created_at_ms: now,
        }],
    }
}

fn project(id: &str, name: &str, pinned: bool) -> Project {
    Project {
        project_kind: Default::default(), instructions: String::new(), id: id.into(),
        name: name.into(),
        description: String::new(),
        workspace_mode: Default::default(),
        workspace_path: None,
        permission_tier: Default::default(),
        capability_policy: Default::default(),
        pinned,
        archived: false,
        created_at_ms: 0,
        updated_at_ms: 0,
    }
}

fn chat(id: &str, project_id: &str, title: &str, pinned: bool) -> Chat {
    Chat {
        temporary: false, reference_memory: true, id: id.into(),
        project_id: Some(project_id.into()),
        title: title.into(),
        title_locked: false,
        pinned,
        archived: false,
        starred: false,
        do_not_remember: false,
        active_branch_id: "br_main".into(),
        active_leaf_node_id: None,
        memory_snapshot_version: 1,
        memory_snapshot_json: None,
        reasoning_effort: None,
        execution_tier: OrchestrationProfileKind::Standard,
        external_source: None,
        external_id: None,
        metadata: serde_json::json!({}),
        created_at_ms: 0,
        updated_at_ms: 0,
        last_message_at_ms: 0,
    }
}

fn work(now: u64) -> WorkRecord {
    WorkRecord {
        compact: false,
        id: "work_preview".into(),
        project_id: Some("proj_preview_1".into()),
        parent_chat_id: Some("chat_preview".into()),
        parent_node_id: None,
        title: "解析器优化".into(),
        prompt: "分析并优化查询归一化".into(),
        execution_tier: OrchestrationProfileKind::Boost,
        permission_tier: None,
        max_permission_tier: None,
        permission_revision: None,
        reasoning_effort: None,
        model_override: None,
        budget_mode: Default::default(),
        status: WorkStatus::Running,
        phase: "verifying".into(),
        callback_policy: WorkCallbackPolicy::ReportOnComplete,
        workdir: None,
        workspace_fingerprint: None,
        checkpoint_seq: 3,
        checkpoint_artifact_id: None,
        checkpoint_path: None,
        checkpoint_sha256: None,
        usage: TokenUsage {
            input_tokens: 12_000,
            output_tokens: 3_400,
            cached_input_tokens: 8_000,
            total_tokens: 15_400,
        },
        summary: None,
        result: None,
        error_message: None,
        pinned: false,
        archived: false,
        created_at_ms: now,
        updated_at_ms: now,
        finished_at_ms: None,
    }
}
