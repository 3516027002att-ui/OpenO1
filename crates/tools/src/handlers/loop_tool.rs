use async_trait::async_trait;
use openo1_protocol::take_bytes_at_char_boundary;
use serde::Deserialize;
use serde_json::json;

use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ReplayClass;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

pub const LOOP_TOOL_NAME: &str = "loop";

const MAX_FOCUS_BYTES: usize = 1000;
const MAX_NOTE_BYTES: usize = 1600;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopAction {
    Continue,
    Finish,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLoopArgs {
    pub action: LoopAction,
    pub focus: Option<String>,
    pub answer: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawLoopArgs {
    action: LoopAction,
    #[serde(default)]
    focus: Option<String>,
    #[serde(default)]
    answer: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

/// Parses and validates `loop` control arguments without any side effects.
/// The runtime turn loop owns delivery, cancellation, `/goal`, steering, and finish semantics.
pub fn parse_loop_args(payload: &ToolPayload) -> Result<ParsedLoopArgs, String> {
    let ToolPayload::Function { arguments } = payload else {
        return Err("loop expects JSON function arguments".to_string());
    };
    let raw: RawLoopArgs = serde_json::from_str(arguments)
        .map_err(|e| format!("invalid loop arguments: {e}"))?;
    let has_raw_focus = raw.focus.is_some();
    let has_raw_note = raw.note.is_some();
    let has_raw_answer = raw.answer.is_some();
    let focus = raw
        .focus
        .map(|s| take_bytes_at_char_boundary(s.trim(), MAX_FOCUS_BYTES).to_string())
        .filter(|s| !s.is_empty());
    let note = raw
        .note
        .map(|s| take_bytes_at_char_boundary(s.trim(), MAX_NOTE_BYTES).to_string())
        .filter(|s| !s.is_empty());
    let answer = match raw.answer {
        Some(s) if s.trim().is_empty() => {
            return Err("loop `answer` must be non-empty when provided".to_string());
        }
        Some(s) => Some(s),
        None => None,
    };

    match raw.action {
        LoopAction::Continue => {
            if focus.is_none() {
                return Err(
                    "loop(action=\"continue\") requires a non-empty `focus` naming the next concrete question".to_string(),
                );
            }
        }
        LoopAction::Finish => {
            if has_raw_answer {
                return Err(
                    "loop(action=\"finish\") does not accept `answer`; deliver it via loop(action=\"continue\", answer=...) or reply normally".to_string(),
                );
            }
            if has_raw_focus {
                return Err("loop(action=\"finish\") does not accept `focus`".to_string());
            }
            if has_raw_note {
                return Err("loop(action=\"finish\") does not accept `note`".to_string());
            }
        }
    }

    Ok(ParsedLoopArgs {
        action: raw.action,
        focus,
        answer,
        note,
    })
}

/// Lightweight control tool that lets single-agent turns request another reasoning step,
/// optionally deliver a standalone answer first, or cleanly finish using an already
/// delivered answer without another model call.
///
/// The handler itself performs zero model calls, zero workspace/memory I/O, and never
/// echoes `answer` back in its receipt.
pub struct LoopHandler;

#[async_trait]
impl ToolHandler for LoopHandler {
    fn name(&self) -> &'static str {
        LOOP_TOOL_NAME
    }

    fn archive_output(&self) -> bool {
        false
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: LOOP_TOOL_NAME.to_string(),
            description: "Request another reasoning step within the same turn without external side effects, optionally delivering a standalone answer first, or finish cleanly using a previously delivered answer. Does not call models, read/write files, touch memory, or spawn work.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["continue", "finish"],
                        "description": "`continue` keeps the turn active for one more reasoning step; `finish` ends the turn immediately using an already delivered valid answer."
                    },
                    "focus": {
                        "type": "string",
                        "description": "Required when action is `continue`: the specific question or improvement to examine next. Do not write a full chain-of-thought."
                    },
                    "answer": {
                        "type": "string",
                        "description": "Optional when action is `continue`: a complete, standalone answer to show the user immediately before continuing."
                    },
                    "note": {
                        "type": "string",
                        "description": "Optional short conclusion to carry into the next step (not a full scratchpad)."
                    }
                },
                "required": ["action"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }

    fn replay_class(&self, _: &ToolInvocation) -> ReplayClass {
        ReplayClass::PureDeterministic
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
        let parsed = parse_loop_args(&invocation.payload).map_err(ToolError::RespondToModel)?;
        match parsed.action {
            LoopAction::Continue => {
                let text = if parsed.answer.is_some() {
                    "Answer delivered. Continuing."
                } else {
                    "Continuing."
                };
                Ok(ToolResult::ok_with_metadata(
                    text,
                    json!({
                        "loop": {
                            "action": "continue",
                            "has_answer": parsed.answer.is_some(),
                        }
                    }),
                ))
            }
            LoopAction::Finish => Ok(ToolResult::ok_with_metadata(
                "Finish requested.",
                json!({
                    "loop": {
                        "action": "finish",
                    }
                }),
            )),
        }
    }
}
