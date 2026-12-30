use std::fmt::Write;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;
use serde::Deserialize;
use serde_json::json;
use tokio_util::sync::CancellationToken;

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

/// Preserve the exact total and whole-file UTF-8 validation without retaining
/// the file or a vector of all its lines. Only the selected page grows.
fn read_page(
    path: &Path,
    project_root: Option<&Path>,
    args: &ReadFileArgs,
    cancel: &CancellationToken,
) -> Result<ToolResult, ToolError> {
    let offset = args.offset.unwrap_or(DEFAULT_OFFSET).max(1);
    let limit = args.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let last = offset.saturating_add(limit - 1);
    let io_error = |e| ToolError::RespondToModel(format!("failed to read file: {e}"));
    let mut file = match project_root {
        Some(root) => crate::project_file::ReadRoot::pin(root).and_then(|r| r.open(path)),
        None => File::open(path),
    }.map_err(io_error)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut carry = 0;
    let mut probe = BINARY_CHECK_BYTES;
    let mut lines = 0usize;
    let mut beginning = true;
    let mut body = String::new();
    loop {
        if cancel.is_cancelled() {
            return Err(ToolError::Aborted("read_file cancelled".into()));
        }
        let n = match file.read(&mut buf[carry..]) {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            result => result.map_err(io_error)?,
        };
        let check = probe.min(n);
        if buf[carry..carry + check].contains(&0) {
            return Err(ToolError::RespondToModel(
                "cannot read binary file (contains null bytes)".into(),
            ));
        }
        probe -= check;
        let end = carry + n;
        // A multibyte scalar may straddle two reads. Carry at most 3 bytes.
        let chunk = match std::str::from_utf8(&buf[..end]) {
            Ok(text) => text,
            Err(e) if e.error_len().is_none() && n > 0 => {
                std::str::from_utf8(&buf[..e.valid_up_to()]).expect("valid UTF-8 prefix")
            }
            Err(e) => {
                return Err(ToolError::RespondToModel(format!(
                    "file is not valid UTF-8: {e}"
                )));
            }
        };
        for part in chunk.split_inclusive('\n') {
            if beginning {
                lines += 1;
                if (offset..=last).contains(&lines) {
                    let _ = write!(body, "\nL{lines}: ");
                }
            }
            beginning = part.ends_with('\n');
            if (offset..=last).contains(&lines) {
                body.push_str(part.strip_suffix('\n').unwrap_or(part));
                // Also handles CR and LF falling in different chunks.
                if beginning && body.ends_with('\r') {
                    body.pop();
                }
            }
        }
        if n == 0 {
            break;
        }
        let valid = chunk.len();
        carry = end - valid;
        if carry > 0 {
            buf.copy_within(valid..end, 0);
        }
    }
    if lines == 0 {
        return Ok(ToolResult::ok(format!(
            "File: {} (0 lines, empty)",
            args.file_path
        )));
    }
    if offset > lines {
        return Err(ToolError::RespondToModel(format!(
            "offset {offset} exceeds total line count {lines}"
        )));
    }
    let header = format!(
        "File: {} (lines {offset}-{} of {lines})",
        args.file_path,
        last.min(lines)
    );
    body.insert_str(0, &header);
    Ok(ToolResult::ok(body))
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

    fn replay_class(&self, _invocation: &ToolInvocation) -> crate::registry::ReplayClass {
        crate::registry::ReplayClass::StatefulExternalRead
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
        if invocation.context.work_project && !invocation.context.is_read_allowed(&path) {
            return Err(ToolError::RespondToModel("文件已不在项目授权范围。".into()));
        }
        let cancel = invocation.context.cancel_token.clone();
        let root = invocation.context.restricted_project_root().map(Path::to_owned);
        tokio::task::spawn_blocking(move || read_page(&path, root.as_deref(), &args, &cancel))
            .await
            .map_err(|err| ToolError::Fatal(format!("read_file task panicked: {err}")))?
    }
}
