//! The `workflow` tool exposed inside Work (`Standard`, `Boost` solo, and
//! `Boost` specialists). Runs deterministic multi-agent orchestration scripts
//! purely in Rust with positional `journal.jsonl` resume and live concurrency cap.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use async_trait::async_trait;
use openo1_tools::{
    ApprovalRequirement, ConcurrencyDomain, FunctionToolSpec, MutationDomain, ToolError,
    ToolHandler, ToolInvocation, ToolPayload, ToolResult, ToolSpec,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use super::builtins;
use super::exec_ext::{WorkflowCell, parse_exec_pragma};
use super::journal::{check_not_symlink, ensure_safe_dir_chain};
use super::parser::{parse_workflow_script, reject_hidden_characters};
use super::runtime::{
    effective_capability_policy, execute_workflow_with_shared, read_workflow_script_file,
    resolve_allowed_script_path_with_policy, valid_run_id,
};
use super::{
    DynamicWorkflowHost, MAX_RESULT_PREVIEW_CHARS, MAX_SCRIPT_BYTES, WORKFLOW_TOOL_NAME,
};

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkflowToolArgs {
    #[serde(default)]
    script: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    script_path: Option<String>,
    #[serde(default)]
    args: Option<Value>,
    #[serde(default)]
    resume_from_run_id: Option<String>,
}

pub struct WorkflowTool {
    host: DynamicWorkflowHost,
}

impl WorkflowTool {
    pub fn new(host: DynamicWorkflowHost) -> Self {
        Self { host }
    }
}

#[async_trait]
impl ToolHandler for WorkflowTool {
    fn name(&self) -> &'static str {
        WORKFLOW_TOOL_NAME
    }

    fn spec(&self) -> ToolSpec {
        let builtins_list = builtins::builtin_names().join(", ");
        ToolSpec::Function(FunctionToolSpec {
            name: WORKFLOW_TOOL_NAME.to_owned(),
            description: format!(
                "Execute a deterministic JavaScript workflow script that orchestrates multiple subagents concurrently (capped by the user's Settings concurrency limit, 1-256) and/or invokes allowed host tools via `tools.<name>(args)` (see `ALL_TOOLS`). Supports an optional first-line pragma `// @exec: {{ \"yield_time_ms\": ..., \"max_output_tokens\": ... }}`, work-scoped `store(key, value)` / `load(key)`, and incremental `wait(cell_id)`. Provide exactly one source: inline `script`, built-in `name` ({builtins_list}), or `scriptPath`. Scripts must start with a pure-literal `export const meta = {{ name, description, phases? }}` header and can use `args`, `budget`, `phase(title)`, `log(msg)`, `agent(prompt, opts?)`, `pipeline(items, s1, s2, ...)`, `parallel(thunks)`, and single-level `workflow(nameOrRef, args?)`. Every host tool call and subagent inherits the parent Work's exact permission/sandbox/approval ceiling. Each run persists `script.js`, `journal.jsonl` (positional resume cache), and `result.json`."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "script": {
                        "type": "string",
                        "description": "Self-contained plain JS workflow script beginning with `export const meta = { name, description, phases }` (no TypeScript, no Date.now()/Math.random()/new Date(), no FS/Node APIs)."
                    },
                    "name": {
                        "type": "string",
                        "description": format!("Built-in workflow name: {builtins_list}.")
                    },
                    "scriptPath": {
                        "type": "string",
                        "description": "Path to a workflow script inside the current workspace or this Work's workflows directory."
                    },
                    "args": {
                        "description": "JSON value passed directly as the script's `args` global (do not double-stringify objects/arrays)."
                    },
                    "resumeFromRunId": {
                        "type": "string",
                        "description": "Prior workflow run ID (`wf_...`) in this Work to resume via positional `journal.jsonl` replay."
                    }
                },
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
        // Pure orchestration container: individual subagent tools acquire their
        // own granular domain locks via the shared ResourceCoordinator.
        ConcurrencyDomain::InternalStateOnly
    }

    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        // Subagents still execute every mutating/network/shell tool through the
        // parent Work's live ApprovalBroker & SessionApprovals ceiling.
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(ToolError::RespondToModel(
                "workflow expects JSON function arguments".to_owned(),
            ));
        };
        let input: WorkflowToolArgs = serde_json::from_str(&arguments)
            .map_err(|e| ToolError::RespondToModel(format!("invalid workflow arguments: {e}")))?;

        let source_count = usize::from(input.script.as_ref().is_some_and(|s| !s.trim().is_empty()))
            + usize::from(input.name.as_ref().is_some_and(|s| !s.trim().is_empty()))
            + usize::from(input.script_path.as_ref().is_some_and(|s| !s.trim().is_empty()));
        if source_count == 0 {
            return Err(ToolError::RespondToModel(
                "must provide script, name, or scriptPath".to_owned(),
            ));
        }
        if source_count > 1 {
            return Err(ToolError::RespondToModel(
                "provide exactly one of script, name, or scriptPath (not multiple)".to_owned(),
            ));
        }

        let workflow_dir = self.host.runtime_dir.join("workflows");
        let (script_text, _origin_label) = if let Some(inline) = input.script.filter(|s| !s.trim().is_empty()) {
            reject_hidden_characters(&inline, "script").map_err(ToolError::RespondToModel)?;
            (inline, "inline".to_owned())
        } else if let Some(name) = input.name.filter(|s| !s.trim().is_empty()) {
            let trimmed = name.trim();
            reject_hidden_characters(trimmed, "name").map_err(ToolError::RespondToModel)?;
            let src = builtins::builtin_script(trimmed).ok_or_else(|| {
                ToolError::RespondToModel(format!(
                    "unknown workflow '{trimmed}'. Available built-ins: {}",
                    builtins::builtin_names().join(", ")
                ))
            })?;
            (src.to_owned(), trimmed.to_owned())
        } else {
            let raw_path = input.script_path.unwrap_or_default();
            let policy = effective_capability_policy(&self.host);
            let path = resolve_allowed_script_path_with_policy(
                &self.host.workspace_root,
                &workflow_dir,
                &raw_path,
                policy.allow_workspace_read && !self.host.independent_scratch,
            )
            .map_err(ToolError::RespondToModel)?;
            let src = read_workflow_script_file(&path, MAX_SCRIPT_BYTES)
                .map_err(ToolError::RespondToModel)?;
            (src, path.display().to_string())
        };

        // Pre-validate optional leading `// @exec:` pragma, syntax, `meta` header, and determinism.
        let pragma = parse_exec_pragma(&script_text).map_err(ToolError::RespondToModel)?;
        let _ = parse_workflow_script(&script_text).map_err(ToolError::RespondToModel)?;

        if let Some(ref prev_id) = input.resume_from_run_id
            && !valid_run_id(prev_id)
        {
            return Err(ToolError::RespondToModel(
                "resumeFromRunId must match wf_<alphanumeric>".to_owned(),
            ));
        }

        let wf_run_id = format!("wf_{}", &Uuid::new_v4().simple().to_string()[..12]);
        let run_dir = ensure_safe_dir_chain(&self.host.runtime_dir, &["workflows", &wf_run_id])
            .map_err(ToolError::RespondToModel)?;
        let script_file = run_dir.join("script.js");
        check_not_symlink(&script_file).map_err(ToolError::RespondToModel)?;
        write_new_file(&script_file, &script_text).map_err(|e| {
            ToolError::RespondToModel(format!(
                "failed writing workflow script file {}: {e}",
                script_file.display()
            ))
        })?;

        let args_val = input.args.unwrap_or(Value::Null);
        let journal_file = run_dir.join("journal.jsonl");
        let shared_logs = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let cell_cancel = self.host.parent_cancel.child_token();

        let (summary, yielded_cell_id) = if let Some(yield_ms) = pragma.yield_time_ms {
            let Some(cell_mgr) = self.host.cell_manager.clone() else {
                return Err(ToolError::RespondToModel(
                    "@exec yield_time_ms requires an attached WorkflowCellManager".to_owned(),
                ));
            };
            let cell_id = format!("cell_{}", &Uuid::new_v4().simple().to_string()[..12]);
            let cell = WorkflowCell::new(
                cell_id.clone(),
                wf_run_id.clone(),
                std::sync::Arc::clone(&shared_logs),
                cell_cancel.clone(),
            );
            cell_mgr
                .insert(std::sync::Arc::clone(&cell))
                .map_err(ToolError::RespondToModel)?;

            let host_bg = self.host.clone();
            let run_id_bg = wf_run_id.clone();
            let script_bg = script_text.clone();
            let resume_bg = input.resume_from_run_id.clone();
            let logs_bg = std::sync::Arc::clone(&shared_logs);
            let cell_bg = std::sync::Arc::clone(&cell);
            let result_file_bg = run_dir.join("result.json");
            let script_file_bg = script_file.clone();
            let journal_file_bg = journal_file.clone();
            let run_dir_bg = run_dir.clone();

            tokio::spawn(async move {
                let res = execute_workflow_with_shared(
                    host_bg,
                    run_id_bg,
                    &script_bg,
                    args_val,
                    resume_bg.as_deref(),
                    logs_bg,
                    cell_cancel,
                )
                .await;
                let mapped = match res {
                    Ok((_m, summary)) => {
                        let json_str = serde_json::to_string_pretty(&summary.result)
                            .unwrap_or_else(|_| "null".to_owned());
                        let _ = check_not_symlink(&result_file_bg)
                            .and_then(|()| write_new_file(&result_file_bg, &json_str));
                        Ok(summary)
                    }
                    Err(err) => {
                        if !journal_file_bg.exists() {
                            let _ = fs::remove_file(&script_file_bg);
                            let _ = fs::remove_dir(&run_dir_bg);
                        }
                        Err(err)
                    }
                };
                cell_bg.complete(mapped);
            });

            let outcome = cell.wait_timeout(yield_ms).await;
            if outcome.status == "running" {
                let mut msg = format!(
                    "Workflow yielded after {yield_ms}ms.\nCell ID: {cell_id}\nRun ID: {wf_run_id}\nResume/poll with `wait(\"{cell_id}\")` inside a workflow call."
                );
                if !outcome.logs_delta.is_empty() {
                    msg.push_str("\nLogs:\n");
                    for line in &outcome.logs_delta {
                        msg.push_str("  - ");
                        msg.push_str(line);
                        msg.push('\n');
                    }
                }
                let mut meta = json!({
                    "status": "running",
                    "cell_id": cell_id,
                    "run_id": wf_run_id,
                    "logs_delta": outcome.logs_delta,
                });
                if let Some(max_tok) = pragma.max_output_tokens {
                    meta["requested_max_output_tokens"] = json!(max_tok);
                }
                return Ok(ToolResult::ok_with_metadata(msg, meta));
            }
            let summary = match cell.snapshot_summary() {
                Ok(s) => s,
                Err(err) => return Err(ToolError::RespondToModel(err)),
            };
            (summary, Some(cell_id))
        } else {
            match execute_workflow_with_shared(
                self.host.clone(),
                wf_run_id.clone(),
                &script_text,
                args_val,
                input.resume_from_run_id.as_deref(),
                shared_logs,
                cell_cancel,
            )
            .await
            {
                Ok((_m, s)) => (s, None),
                Err(err) => {
                    if !journal_file.exists() {
                        let _ = fs::remove_file(&script_file);
                        let _ = fs::remove_dir(&run_dir);
                    }
                    return Err(ToolError::RespondToModel(err));
                }
            }
        };

        let result_file = run_dir.join("result.json");
        let full_result_json = serde_json::to_string_pretty(&summary.result)
            .unwrap_or_else(|_| "null".to_owned());
        // Background yielded completions may already have created result.json.
        let result_write_error = if yielded_cell_id.is_some() && result_file.exists() {
            None
        } else {
            check_not_symlink(&result_file)
                .and_then(|()| write_new_file(&result_file, &full_result_json))
                .err()
        };
        if let Some(ref err) = result_write_error {
            tracing::warn!(
                path = %result_file.display(),
                %err,
                "failed writing workflow result.json"
            );
        }

        let (result_preview, truncated) = truncate_chars(&full_result_json, MAX_RESULT_PREVIEW_CHARS);

        let result_line = match &result_write_error {
            None => display_path(&result_file),
            Some(err) => format!("(write failed: {err})"),
        };
        let mut text = format!(
            "Workflow \"{}\" {}.\nRun ID: {}\nScript file: {}\nJournal: {}\nResult file: {}\nAgents: {} (replayed: {}, concurrency cap: {})\nTokens: {} (output: {}), Tool calls: {}, Duration: {}ms",
            summary.workflow_name,
            summary.status,
            summary.run_id,
            display_path(&script_file),
            display_path(&journal_file),
            result_line,
            summary.agent_count,
            summary.replayed_agents,
            summary.max_concurrent_agents,
            summary.total_tokens,
            summary.output_tokens,
            summary.total_tool_calls,
            summary.duration_ms,
        );
        if summary.dropped_for_budget > 0 {
            text.push_str(&format!(
                "\nDropped for budget: {}",
                summary.dropped_for_budget
            ));
        }
        if !summary.phases.is_empty() {
            let phase_list: Vec<&str> = summary.phases.iter().map(|p| p.title.as_str()).collect();
            text.push_str(&format!("\nPhases: {}", phase_list.join(" -> ")));
        }
        if !summary.logs.is_empty() {
            let tail_start = summary.logs.len().saturating_sub(20);
            text.push_str("\nLogs:\n");
            for line in &summary.logs[tail_start..] {
                text.push_str("  - ");
                text.push_str(line);
                text.push('\n');
            }
        }
        if !summary.ambiguous_ops.is_empty() {
            text.push_str("\nAmbiguous paused operations (awaiting explicit user resolution):");
            for op in &summary.ambiguous_ops {
                text.push_str(&format!(
                    "\n  - logical_op_id={} tool={} call_key={} idempotency_key={} reason={}",
                    op.logical_op_id, op.tool_name, op.call_key, op.idempotency_key, op.reason
                ));
            }
        }
        if let Some(ref err) = summary.error {
            text.push_str(&format!(
                "\nError: {err}\nRecovery: workflow({{ scriptPath: \"{}\", resumeFromRunId: \"{}\" }})",
                display_path(&script_file).replace('\\', "/"),
                summary.run_id,
            ));
        } else {
            text.push_str(&format!("\n\nResult:\n{result_preview}"));
            if truncated {
                match &result_write_error {
                    None => text.push_str(&format!(
                        "\n[truncated to {MAX_RESULT_PREVIEW_CHARS} chars; full output saved in {}]",
                        display_path(&result_file)
                    )),
                    Some(err) => text.push_str(&format!(
                        "\n[truncated to {MAX_RESULT_PREVIEW_CHARS} chars; full output could not be saved: {err}]"
                    )),
                }
            }
        }

        let result_path_meta = if result_write_error.is_none() {
            Value::String(display_path(&result_file))
        } else {
            Value::Null
        };
        let mut meta = json!({
            "run_id": summary.run_id,
            "workflow_lineage_id": summary.workflow_lineage_id,
            "workflow_name": summary.workflow_name,
            "status": summary.status,
            "agent_count": summary.agent_count,
            "replayed_agents": summary.replayed_agents,
            "max_concurrent_agents": summary.max_concurrent_agents,
            "total_tokens": summary.total_tokens,
            "output_tokens": summary.output_tokens,
            "total_tool_calls": summary.total_tool_calls,
            "duration_ms": summary.duration_ms,
            "script_path": display_path(&script_file),
            "journal_path": display_path(&journal_file),
            "result_path": result_path_meta,
            "dropped_for_budget": summary.dropped_for_budget,
            "ambiguous_ops": summary.ambiguous_ops,
        });
        if let Some(ref cid) = yielded_cell_id {
            meta["cell_id"] = Value::String(cid.clone());
        }
        if let Some(max_tok) = pragma.max_output_tokens {
            // Delegate UTF-8 truncation and ArtifactStore archival to `ToolOrchestrator`
            // so `read_tool_output(receipt_id=...)` reads the full `ArchivedToolOutput`.
            meta["requested_max_output_tokens"] = json!(max_tok);
            let policy = openo1_protocol::TruncationPolicy::Tokens(max_tok);
            if text.len() > policy.byte_budget() {
                let out_file = run_dir.join(format!("{wf_run_id}_output.txt"));
                if check_not_symlink(&out_file).is_ok()
                    && !out_file.exists()
                    && write_new_file(&out_file, &text).is_ok()
                {
                    meta["output_path"] = Value::String(display_path(&out_file));
                }
            }
        }
        if let Some(err) = result_write_error {
            meta["result_write_error"] = Value::String(err);
        }
        if summary.error.is_some() || summary.status == "ambiguous_paused" {
            Ok(ToolResult {
                content: text,
                success: false,
                metadata: meta,
                attachments: Vec::new(),
            })
        } else {
            Ok(ToolResult::ok_with_metadata(text, meta))
        }
    }
}

pub(super) fn write_new_file(path: &Path, content: &str) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("{e}"))?;
    if let Err(e) = file.write_all(content.as_bytes()).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(format!("{e}"));
    }
    Ok(())
}

fn display_path(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn truncate_chars(s: &str, max_chars: usize) -> (String, bool) {
    match s.char_indices().nth(max_chars) {
        Some((byte_idx, _)) => (s[..byte_idx].to_owned(), true),
        None => (s.to_owned(), false),
    }
}
