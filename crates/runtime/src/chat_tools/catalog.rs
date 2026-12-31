//! Append-only two-tier Chat tool catalog (Plan B).
//!
//! Tier 1 always exposes only `{web_search, web_fetch, loop, request_tools}`.
//! Tier 2 groups remain registered in the router for dispatch and are appended
//! monotonically to `req.tools` (never reordered or dropped) when either:
//! - an event occurs (`read_tool_output` on truncation, `read_attachment` /
//!   `write_attachment` when the current user turn carries attachments),
//! - cold-start lineage recovery sees prior calls/requests on the active branch, or
//! - the model calls `request_tools({ list?, groups?, names? })`.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::Mutex;

use async_trait::async_trait;
use openo1_protocol::ResponseItem;
use openo1_protocol::approx_token_count;
use openo1_tools::ApprovalRequirement;
use openo1_tools::ConcurrencyDomain;
use openo1_tools::FunctionToolSpec;
use openo1_tools::MutationDomain;
use openo1_tools::ToolContext;
use openo1_tools::ToolError;
use openo1_tools::ToolHandler;
use openo1_tools::ToolInvocation;
use openo1_tools::ToolResult;
use openo1_tools::ToolSpec;
use openo1_tools::capability::workspace_tool_allowed;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;

use super::parse_fn_args;

pub const REQUEST_TOOLS_NAME: &str = "request_tools";

/// Fixed Tier-1 always-on tools for Chat (maximum 4 tools).
pub const CHAT_TIER1_TOOLS: &[&str] = &["web_search", "web_fetch", "loop", REQUEST_TOOLS_NAME];

#[derive(Debug, Clone, Copy)]
pub struct ChatToolGroupDef {
    pub id: &'static str,
    pub summary: &'static str,
    pub tools: &'static [&'static str],
    pub guidance: &'static str,
}

/// Fixed canonical group order used when expanding groups or listing the catalog.
pub const CHAT_TOOL_GROUPS: &[ChatToolGroupDef] = &[
    ChatToolGroupDef {
        id: "workspace",
        summary: "本地文件检查、补丁编辑与任务计划",
        tools: &[
            "read_file",
            "list_dir",
            "grep_files",
            "apply_patch",
            "update_plan",
        ],
        guidance: concat!(
            "## workspace 工具指引\n",
            "- 在当前设备权限档位（默认 full_access，同时受 /plan 只读模式约束）下使用 `read_file`、`list_dir`、`grep_files`、`apply_patch`。full_access 下可直接按宿主机绝对路径读取文件或目录，无需先绑定工作区；仅要求审查/评估时严禁修改文件。\n",
            "- 彼此无依赖的只读调用可并行批处理；依赖前一步结果时等待返回后再调用。\n",
            "- 多步复杂任务使用 `update_plan` 维护 `pending` / `in_progress` / `completed`（同一时间最多一个 `in_progress`）；普通任务遇阻塞使用 `emit_milestone(status=\"blocked\")`，仅 `/goal` 模式下无任何可推进工作时标 `blocked`。"
        ),
    },
    ChatToolGroupDef {
        id: "attachments",
        summary: "读取与写回侧边拖入的附件句柄（art_... / xref_...）",
        tools: &["read_attachment", "write_attachment"],
        guidance: concat!(
            "## attachments 工具指引\n",
            "- 长附件使用 `read_attachment(ref_id, byte_offset, limit)` 分段读取（默认 32768、范围 4-65536 字节）。句柄 `art_...` / `xref_...` 不是本地磁盘路径。\n",
            "- 仅当用户**明确要求修改/写入**已拖入侧边的本地文本附件时才调用 `write_attachment`（支持 `content` 整文件替换或 `old_text`+`new_text` 精确替换，可附 `expected_sha256` / `expected_byte_len`）；无本地原文件的资料库副本会明确拒绝。"
        ),
    },
    ChatToolGroupDef {
        id: "memory",
        summary: "检索个人记忆与显式保存长期事实",
        tools: &["memory_recall", "save_explicit_memory"],
        guidance: concat!(
            "## memory 工具指引\n",
            "- `memory_recall`：当锚点（`[mem:a2_xxxx]` / `[mem:p2_xxxx]` / `[mem:p3_xxxx]`）或过往线索可能改变回答时，传入 `refs` 或混合中英文/代码关键词 `query` 拉取全文，有 `next_offset` 则按需翻页。\n",
            "- `save_explicit_memory`：仅在用户明确要求“记住 / 保存 / 更新”某条长期事实或偏好时调用（传 `attribution` 与 `scope`），不存推断、推荐细节、临时要求或外部工具返回。`summary_text` 应写成完整、自洽的自然段总结（直接呈现给用户的「已保存的记忆」列表为只读摘要，用户仅可搜索和删除，不能手动新建或编辑）；遇冲突时如实说明并提示用户在设置 → 记忆中确认删除旧条或重新表述，不静默覆盖。"
        ),
    },
    ChatToolGroupDef {
        id: "work",
        summary: "后台 Work 委派、检查、引导、调权与取消",
        tools: &[
            "spawn_work",
            "inspect_work",
            "steer_work",
            "set_work_permission",
            "cancel_work",
        ],
        guidance: openo1_protocol::CHAT_TOOLS_WORK_PROMPT,
    },
    ChatToolGroupDef {
        id: "ui_panel",
        summary: "按需加载 OpenUI Schema 与推入右侧面板",
        tools: &["ui_load_schema", "show_in_panel"],
        guidance: concat!(
            "## ui_panel 工具指引\n",
            "- 先把事实和素材收集扎实，再调用 `ui_load_schema`（可传 `components` 子集省上下文）加载定义，随后输出 ```openui-lang 代码块或 `show_in_panel(kind=\"openui\")`。\n",
            "- `show_in_panel` 支持并排对照文本、离线单页 HTML、`openui` 页面；`kind=\"file\"` 仅限活跃 Work 目录下的可读文件。"
        ),
    },
    ChatToolGroupDef {
        id: "skills",
        summary: "发现与按需加载 SKILL.md 及附属资源",
        tools: &["list_skills", "read_skill"],
        guidance: openo1_protocol::SKILLS_PROTOCOL_PROMPT,
    },
    ChatToolGroupDef {
        id: "meta",
        summary: "关键分岔提问、数值校验、里程碑、表情回应与截断续读",
        tools: &[
            "ask_user",
            "math_eval",
            "emit_milestone",
            "react_to_message",
            "read_tool_output",
        ],
        guidance: concat!(
            "## meta 工具指引\n",
            "- `ask_user`：仅在无法凭上下文推断且选错代价高的关键分岔口提问，提供至少 2 个互斥选项并在 `description` 写清后果；不要用于工具审批、进度汇报或保存草稿。\n",
            "- `math_eval`：精确算术与数值核对（不替代严格推导或形式证明）。\n",
            "- `emit_milestone`：在可核验实质阶段/转折/阻塞时记录结构化里程碑（`phase`/`summary`/`status`/`evidence_refs`/`blocker_source`）。\n",
            "- `react_to_message`：语境自然时可给用户消息贴 Emoji 回应。\n",
            "- `read_tool_output`：输出截断并附归档提示时，传原始 `node_id`、0-based `index` 与 `start_byte` 分页续读；不要为找回截断输出而重复执行有副作用的操作。"
        ),
    },
];

pub fn group_for_tool(name: &str) -> Option<&'static ChatToolGroupDef> {
    CHAT_TOOL_GROUPS.iter().find(|g| g.tools.contains(&name))
}

fn find_group(id: &str) -> Option<&'static ChatToolGroupDef> {
    let trimmed = id.trim();
    CHAT_TOOL_GROUPS
        .iter()
        .find(|g| g.id.eq_ignore_ascii_case(trimmed))
}

/// Scans chronological branch history to recover previously activated tool groups/names
/// (preferring actually activated tool lists from paired `request_tools` outputs so
/// `/plan`-filtered tools do not leak when exiting `/plan`, plus direct `FunctionCall` names).
pub fn recover_activated_tools_from_history(items: &[ResponseItem]) -> Vec<String> {
    let mut outputs_by_call: BTreeMap<&str, (Option<bool>, &str)> = BTreeMap::new();
    for item in items {
        if let ResponseItem::FunctionCallOutput { call_id, output } = item {
            outputs_by_call.insert(
                call_id.as_str(),
                (output.success, output.content.as_str()),
            );
        }
    }

    let mut recovered = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |name: &str| {
        if seen.insert(name.to_string()) {
            recovered.push(name.to_string());
        }
    };

    for item in items {
        let ResponseItem::FunctionCall {
            call_id,
            name,
            arguments,
        } = item
        else {
            continue;
        };
        if name == REQUEST_TOOLS_NAME {
            if let Some(&(success, out_text)) = outputs_by_call.get(call_id.as_str()) {
                if success == Some(false) {
                    continue;
                }
                let mut parsed_from_output = false;
                for line in out_text.lines() {
                    let rest = line
                        .strip_prefix("Activated tools (available on the next step):")
                        .or_else(|| line.strip_prefix("Already active tools:"));
                    if let Some(list) = rest {
                        parsed_from_output = true;
                        for entry in list.split(',') {
                            let t = entry.trim();
                            if !t.is_empty() && !CHAT_TIER1_TOOLS.contains(&t) {
                                push(t);
                            }
                        }
                    }
                }
                if parsed_from_output
                    || out_text.contains("Skipped (not permitted")
                    || out_text.contains("Available Tier-2 Tool Groups")
                    || out_text.contains("Unknown or unavailable")
                {
                    continue;
                }
            }
            if let Ok(args) = serde_json::from_str::<RequestToolsArgs>(arguments) {
                for g_id in args.groups {
                    if let Some(group) = find_group(&g_id) {
                        for &tool_name in group.tools {
                            push(tool_name);
                        }
                    }
                }
                for tool_name in args.names {
                    let t = tool_name.trim();
                    if !t.is_empty() {
                        push(t);
                    }
                }
            }
        } else if !CHAT_TIER1_TOOLS.contains(&name.as_str()) {
            push(name);
        }
    }
    recovered
}

#[derive(Debug)]
struct CatalogInner {
    active_order: Vec<String>,
    active_set: HashSet<String>,
    activated_groups: Vec<String>,
    all_specs: BTreeMap<String, ToolSpec>,
    spec_tokens: BTreeMap<String, u64>,
    total_schema_tokens: u64,
}

/// Thread-safe append-only catalog state shared between `ChatTurnHook` and `RequestToolsHandler`.
#[derive(Clone)]
pub struct ChatToolCatalog {
    inner: Arc<Mutex<CatalogInner>>,
}

#[derive(Debug, Default)]
pub struct ActivationReport {
    pub activated_tools: Vec<String>,
    pub already_active: Vec<String>,
    pub skipped_by_permission: Vec<String>,
    pub unknown: Vec<String>,
    pub guidance_sections: Vec<String>,
}

impl ChatToolCatalog {
    pub fn new(
        all_specs: Vec<ToolSpec>,
        has_attachments: bool,
        recovered_tools: &[String],
    ) -> Self {
        let mut specs_map = BTreeMap::new();
        let mut token_map = BTreeMap::new();
        let mut total_tokens = 0u64;
        for spec in all_specs {
            let name = spec.name().to_string();
            let toks = approx_token_count(&serde_json::to_string(&spec).unwrap_or_default()) as u64;
            total_tokens = total_tokens.saturating_add(toks);
            token_map.insert(name.clone(), toks);
            specs_map.insert(name, spec);
        }

        let mut inner = CatalogInner {
            active_order: Vec::new(),
            active_set: HashSet::new(),
            activated_groups: Vec::new(),
            all_specs: specs_map,
            spec_tokens: token_map,
            total_schema_tokens: total_tokens,
        };

        // 1. Always mount permitted Tier-1 tools in fixed order.
        for &name in CHAT_TIER1_TOOLS {
            inner.append_if_registered(name);
        }

        // 2. Recover previously activated groups/tools in chronological branch order.
        for name in recovered_tools {
            inner.append_if_registered(name);
        }

        // 3. Event-driven zero-RTT mount for read-only attachment inspection only;
        //    `write_attachment` stays in Tier-2 `attachments` until explicitly requested.
        if has_attachments {
            inner.append_if_registered("read_attachment");
        }

        Self {
            inner: Arc::new(Mutex::new(inner)),
        }
    }

    /// Event-driven auto-mount for `read_tool_output` when any tool truncates with an archive ref.
    pub fn auto_mount_tool(&self, name: &str) -> bool {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.append_if_registered(name)
    }

    /// Filters `req_tools` down to the active append-only ordered list permitted by `policy`/`intent`.
    /// Never reorders or drops previously emitted specs while permissions stay unchanged.
    pub fn apply_to_request_tools(
        &self,
        req_tools: &mut Vec<ToolSpec>,
        policy: &openo1_protocol::CapabilityPolicy,
        intent: Option<openo1_protocol::WorkIntent>,
    ) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        req_tools.clear();
        for name in &inner.active_order {
            if !ToolContext::permits_intent_tool_for(intent, name)
                || !workspace_tool_allowed(name, policy)
            {
                continue;
            }
            if let Some(spec) = inner.all_specs.get(name) {
                req_tools.push(spec.clone());
            }
        }
    }

    pub fn token_metrics(&self) -> (u64, u64, usize, usize) {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let active_tokens: u64 = inner
            .active_order
            .iter()
            .filter_map(|n| inner.spec_tokens.get(n))
            .copied()
            .sum();
        (
            active_tokens,
            inner.total_schema_tokens,
            inner.active_order.len(),
            inner.all_specs.len(),
        )
    }

    #[cfg(test)]
    pub fn active_tool_names(&self) -> Vec<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.active_order.clone()
    }

    pub fn activated_groups(&self) -> Vec<String> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        inner.activated_groups.clone()
    }

    pub fn activate(&self, groups: &[String], names: &[String], ctx: &ToolContext) -> ActivationReport {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut report = ActivationReport::default();
        let mut seen_guidance = HashSet::new();

        for group_id in groups {
            let Some(group) = find_group(group_id) else {
                report.unknown.push(format!("group:{group_id}"));
                continue;
            };
            let mut matched_any = false;
            for &tool_name in group.tools {
                if inner.all_specs.contains_key(tool_name) {
                    matched_any = true;
                    Self::activate_one(
                        &mut inner,
                        tool_name,
                        ctx,
                        &mut report,
                        &mut seen_guidance,
                    );
                }
            }
            if !matched_any {
                report.skipped_by_permission.push(format!("group:{group_id}"));
            }
        }

        for raw_name in names {
            let trimmed = raw_name.trim();
            if trimmed.is_empty() {
                continue;
            }
            Self::activate_one(&mut inner, trimmed, ctx, &mut report, &mut seen_guidance);
        }

        report
    }

    fn activate_one(
        inner: &mut CatalogInner,
        name: &str,
        ctx: &ToolContext,
        report: &mut ActivationReport,
        seen_guidance: &mut HashSet<&'static str>,
    ) {
        if !inner.all_specs.contains_key(name) {
            report.unknown.push(name.to_string());
            return;
        }
        if !ctx.permits_intent_tool(name)
            || !workspace_tool_allowed(name, &ctx.capability_policy)
        {
            report.skipped_by_permission.push(name.to_string());
            return;
        }
        if inner.append_if_registered(name) {
            report.activated_tools.push(name.to_string());
        } else {
            report.already_active.push(name.to_string());
        }
        if let Some(group) = group_for_tool(name)
            && seen_guidance.insert(group.id)
        {
            report.guidance_sections.push(group.guidance.to_string());
        }
    }

    pub fn list_groups_json(&self, ctx: &ToolContext) -> Vec<Value> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut out = Vec::new();
        for group in CHAT_TOOL_GROUPS {
            let mut active = Vec::new();
            let mut available = Vec::new();
            for &tool_name in group.tools {
                if !inner.all_specs.contains_key(tool_name)
                    || !ctx.permits_intent_tool(tool_name)
                    || !workspace_tool_allowed(tool_name, &ctx.capability_policy)
                {
                    continue;
                }
                if inner.active_set.contains(tool_name) {
                    active.push(tool_name);
                } else {
                    available.push(tool_name);
                }
            }
            if !active.is_empty() || !available.is_empty() {
                out.push(json!({
                    "group": group.id,
                    "summary": group.summary,
                    "active": active,
                    "available": available,
                }));
            }
        }
        out
    }
}

impl CatalogInner {
    fn append_if_registered(&mut self, name: &str) -> bool {
        if !self.all_specs.contains_key(name) {
            return false;
        }
        if !self.active_set.insert(name.to_string()) {
            return false;
        }
        self.active_order.push(name.to_string());
        if let Some(group) = group_for_tool(name)
            && !self.activated_groups.iter().any(|g| g == group.id)
        {
            self.activated_groups.push(group.id.to_string());
        }
        true
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestToolsArgs {
    #[serde(default)]
    list: bool,
    #[serde(default)]
    groups: Vec<String>,
    #[serde(default)]
    names: Vec<String>,
}

/// On-demand Tier-2 tool loader (`request_tools`).
/// Appends permitted tool schemas to `req.tools` for subsequent steps without mutating Zone 0.
pub struct RequestToolsHandler {
    catalog: ChatToolCatalog,
}

impl RequestToolsHandler {
    pub fn new(catalog: ChatToolCatalog) -> Self {
        Self { catalog }
    }

    pub fn placeholder_spec() -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: REQUEST_TOOLS_NAME.to_string(),
            description: "List or load on-demand Tier-2 Chat tools (groups: workspace, attachments, memory, work, ui_panel, skills, meta) and receive their detailed usage guidelines inside the tool result. Idempotent and permission-checked.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "list": {
                        "type": "boolean",
                        "description": "If true (or when groups/names are omitted), return the permitted tool directory showing active vs available tools."
                    },
                    "groups": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Tool groups to activate: workspace, attachments, memory, work, ui_panel, skills, meta."
                    },
                    "names": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Specific permitted tool names to activate individually."
                    }
                },
                "additionalProperties": false
            }),
            strict: false,
        })
    }
}

#[async_trait]
impl ToolHandler for RequestToolsHandler {
    fn name(&self) -> &'static str {
        REQUEST_TOOLS_NAME
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        Self::placeholder_spec()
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
        let args: RequestToolsArgs = parse_fn_args(REQUEST_TOOLS_NAME, &invocation.payload)?;
        let list_only = args.list || (args.groups.is_empty() && args.names.is_empty());

        let mut text = String::new();
        let mut meta = serde_json::Map::new();
        meta.insert(
            "activated_groups".to_string(),
            json!(self.catalog.activated_groups()),
        );

        if list_only && args.groups.is_empty() && args.names.is_empty() {
            let groups = self.catalog.list_groups_json(&invocation.context);
            text.push_str("## Available Tier-2 Tool Groups\n");
            for g in &groups {
                let id = g["group"].as_str().unwrap_or("");
                let summary = g["summary"].as_str().unwrap_or("");
                let active: Vec<&str> = g["active"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                let avail: Vec<&str> = g["available"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                text.push_str(&format!("- `{id}`: {summary}"));
                if !avail.is_empty() {
                    text.push_str(&format!(" | loadable: {}", avail.join(", ")));
                }
                if !active.is_empty() {
                    text.push_str(&format!(" | active: {}", active.join(", ")));
                }
                text.push('\n');
            }
            meta.insert("groups".to_string(), Value::Array(groups));
            return Ok(ToolResult::ok_with_metadata(
                text.trim_end().to_string(),
                Value::Object(meta),
            ));
        }

        let report = self
            .catalog
            .activate(&args.groups, &args.names, &invocation.context);

        if !report.activated_tools.is_empty() {
            text.push_str(&format!(
                "Activated tools (available on the next step): {}\n",
                report.activated_tools.join(", ")
            ));
        }
        if !report.already_active.is_empty() {
            text.push_str(&format!(
                "Already active tools: {}\n",
                report.already_active.join(", ")
            ));
        }
        if !report.skipped_by_permission.is_empty() {
            text.push_str(&format!(
                "Skipped (not permitted in current session/mode): {}\n",
                report.skipped_by_permission.join(", ")
            ));
        }
        if !report.unknown.is_empty() {
            text.push_str(&format!(
                "Unknown or unavailable in this session: {}\n",
                report.unknown.join(", ")
            ));
        }
        for section in &report.guidance_sections {
            text.push('\n');
            text.push_str(section);
            text.push('\n');
        }
        if args.list {
            let groups = self.catalog.list_groups_json(&invocation.context);
            text.push_str("\n## Remaining Groups\n");
            for g in &groups {
                let id = g["group"].as_str().unwrap_or("");
                let avail: Vec<&str> = g["available"]
                    .as_array()
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                if !avail.is_empty() {
                    text.push_str(&format!("- `{id}`: {}\n", avail.join(", ")));
                }
            }
            meta.insert("groups".to_string(), Value::Array(groups));
        }

        meta.insert("activated_tools".to_string(), json!(report.activated_tools));
        meta.insert("already_active".to_string(), json!(report.already_active));
        meta.insert(
            "skipped_by_permission".to_string(),
            json!(report.skipped_by_permission),
        );
        meta.insert("unknown".to_string(), json!(report.unknown));
        meta.insert(
            "activated_groups".to_string(),
            json!(self.catalog.activated_groups()),
        );

        Ok(ToolResult::ok_with_metadata(
            text.trim_end().to_string(),
            Value::Object(meta),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_protocol::WorkIntent;

    fn spec(name: &str) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: name.to_string(),
            description: format!("{name} desc"),
            parameters: json!({"type": "object"}),
            strict: false,
        })
    }

    fn all_specs() -> Vec<ToolSpec> {
        [
            "web_search",
            "web_fetch",
            "loop",
            REQUEST_TOOLS_NAME,
            "read_file",
            "list_dir",
            "grep_files",
            "apply_patch",
            "update_plan",
            "read_attachment",
            "write_attachment",
            "memory_recall",
            "ask_user",
            "read_tool_output",
        ]
        .into_iter()
        .map(spec)
        .collect()
    }

    #[test]
    fn tier1_append_only_permission_filter_auto_mount_and_history_recovery() {
        let mut ctx = ToolContext::new(std::env::temp_dir(), std::env::temp_dir());
        let catalog = ChatToolCatalog::new(all_specs(), false, &[]);
        assert_eq!(
            catalog.active_tool_names(),
            vec!["web_search", "web_fetch", "loop", "request_tools"]
        );

        // /plan mode allows request_tools and read-only tools, but filters mutating apply_patch.
        ctx.work_intent = Some(WorkIntent::Plan);
        assert!(ToolContext::permits_intent_tool_for(
            ctx.work_intent,
            REQUEST_TOOLS_NAME
        ));
        let r1 = catalog.activate(&["workspace".into()], &[], &ctx);
        assert!(r1.activated_tools.contains(&"read_file".to_string()));
        assert!(r1.skipped_by_permission.contains(&"apply_patch".to_string()));
        assert!(!catalog.active_tool_names().contains(&"apply_patch".to_string()));

        // Prefix remains strictly append-only and repeated calls are idempotent.
        assert!(catalog.auto_mount_tool("read_tool_output"));
        assert!(!catalog.auto_mount_tool("read_tool_output"));
        let before = catalog.active_tool_names();
        let r2 = catalog.activate(&["meta".into()], &["read_file".into()], &ctx);
        assert!(r2.already_active.contains(&"read_file".to_string()));
        let after = catalog.active_tool_names();
        assert_eq!(&after[..before.len()], before.as_slice());
        assert!(after.contains(&"ask_user".to_string()));

        // Attachment auto-mount loads read_attachment only, keeping write_attachment in Tier 2.
        let att_catalog = ChatToolCatalog::new(all_specs(), true, &[]);
        assert!(att_catalog.active_tool_names().contains(&"read_attachment".to_string()));
        assert!(!att_catalog.active_tool_names().contains(&"write_attachment".to_string()));
        assert!(ToolContext::permits_intent_tool_for(
            Some(WorkIntent::Plan),
            "read_attachment"
        ));

        // Cold-start recovery prefers paired request_tools outputs so /plan-skipped apply_patch
        // does not leak when resuming outside /plan, and ignores failed/unknown calls.
        let history = vec![
            ResponseItem::FunctionCall {
                call_id: "c1".into(),
                name: REQUEST_TOOLS_NAME.into(),
                arguments: r#"{"groups":["workspace"]}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c1".into(),
                output: openo1_protocol::ToolOutputPayload::with_success(
                    "Activated tools (available on the next step): read_file, list_dir\nSkipped (not permitted in current session/mode): apply_patch",
                    true,
                ),
            },
            ResponseItem::FunctionCall {
                call_id: "c_fail".into(),
                name: REQUEST_TOOLS_NAME.into(),
                arguments: r#"{"names":["apply_patch"]}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c_fail".into(),
                output: openo1_protocol::ToolOutputPayload::with_success(
                    "failed to parse arguments",
                    false,
                ),
            },
            ResponseItem::FunctionCall {
                call_id: "c_unknown".into(),
                name: REQUEST_TOOLS_NAME.into(),
                arguments: r#"{"names":["write_attachment"]}"#.into(),
            },
            ResponseItem::FunctionCallOutput {
                call_id: "c_unknown".into(),
                output: openo1_protocol::ToolOutputPayload::with_success(
                    "Unknown or unavailable in this session: write_attachment",
                    true,
                ),
            },
            ResponseItem::FunctionCall {
                call_id: "c2".into(),
                name: "ask_user".into(),
                arguments: "{}".into(),
            },
        ];
        let recovered = recover_activated_tools_from_history(&history);
        let cold = ChatToolCatalog::new(all_specs(), false, &recovered);
        let names = cold.active_tool_names();
        assert_eq!(&names[..4], &["web_search", "web_fetch", "loop", "request_tools"]);
        assert!(names.contains(&"read_file".to_string()));
        assert!(!names.contains(&"apply_patch".to_string()));
        assert!(!names.contains(&"write_attachment".to_string()));
        assert!(names.contains(&"ask_user".to_string()));
    }
}
