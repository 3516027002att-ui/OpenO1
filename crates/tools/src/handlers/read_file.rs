use std::fs;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

const DEFAULT_OFFSET: usize = 1;
const DEFAULT_LIMIT: usize = 2000;
const MAX_LIMIT: usize = 4000;
const BINARY_CHECK_BYTES: usize = 8192;

pub struct ReadFileHandler;

#[derive(Deserialize)]
struct ReadFileArgs {
    file_path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

fn parse_args(payload: &ToolPayload) -> Result<ReadFileArgs, ToolError> {
    let ToolPayload::Function { arguments } = payload else {
        return Err(ToolError::RespondToModel(
            "read_file expects JSON function arguments".to_string(),
        ));
    };
    serde_json::from_str(arguments).map_err(|err| {
        ToolError::RespondToModel(format!("failed to parse read_file arguments: {err}"))
    })
}

#[async_trait]
impl ToolHandler for ReadFileHandler {
    fn name(&self) -> &'static str {
        "read_file"
    }

    fn capability(&self) -> Option<CapabilityKind> {
        Some(CapabilityKind::Workspace)
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "read_file".to_string(),
            description: "Reads a UTF-8 text file with 1-indexed line numbers.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "file_path": {
                        "type": "string",
                        "description": "Path to the file (relative to cwd or absolute within workspace)."
                    },
                    "offset": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "1-indexed starting line number (default 1)."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_LIMIT,
                        "description": "Maximum number of lines to return (default 2000, max 4000)."
                    }
                },
                "required": ["file_path"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        match parse_args(&invocation.payload) {
            Ok(args) => {
                MutationDomain::ReadOnly(vec![invocation.context.resolve_path(&args.file_path)])
            }
            Err(_) => MutationDomain::ReadOnly(Vec::new()),
        }
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let path = invocation.context.resolve_path(&args.file_path);
        if !invocation.context.is_read_allowed(&path) {
            return Ok(ApprovalRequirement::Forbidden {
                reason: format!("read_file path '{}' is outside workspace", path.display()),
            });
        }
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let args = parse_args(&invocation.payload)?;
        let path = invocation.context.resolve_path(&args.file_path);
        let offset = args.offset.unwrap_or(DEFAULT_OFFSET).max(1);
        let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);

        let bytes = tokio::task::spawn_blocking(move || fs::read(&path))
            .await
            .map_err(|err| ToolError::Fatal(format!("read_file task panicked: {err}")))?
            .map_err(|err| ToolError::RespondToModel(format!("failed to read file: {err}")))?;

        let check_len = bytes.len().min(BINARY_CHECK_BYTES);
        if bytes[..check_len].contains(&0) {
            return Err(ToolError::RespondToModel(
                "cannot read binary file (contains null bytes)".to_string(),
            ));
        }

        let text = String::from_utf8(bytes)
            .map_err(|err| ToolError::RespondToModel(format!("file is not valid UTF-8: {err}")))?;
        let lines: Vec<&str> = text.lines().collect();
        let total_lines = lines.len();

        if total_lines == 0 {
            return Ok(ToolResult::ok(format!(
                "File: {} (0 lines, empty)",
                args.file_path
            )));
        }
        if offset > total_lines {
            return Err(ToolError::RespondToModel(format!(
                "offset {offset} exceeds total line count {total_lines}"
            )));
        }

        let start_idx = offset - 1;
        let end_idx = (start_idx + limit).min(total_lines);
        let mut out = format!(
            "File: {} (lines {}-{} of {})\n",
            args.file_path, offset, end_idx, total_lines
        );
        for (i, line) in lines[start_idx..end_idx].iter().enumerate() {
            let line_no = offset + i;
            out.push_str(&format!("L{line_no}: {line}\n"));
        }

        Ok(ToolResult::ok(out.trim_end_matches('\n').to_string()))
    }
}
