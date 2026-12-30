use std::hash::{DefaultHasher, Hash, Hasher};

use openo1_protocol::{StepStatus, TurnAbortReason, UpdatePlanArgs};
use openo1_tools::{ToolCall, ToolPayload, ToolResult};

/// Per-turn state only. A changed receipt or plan advances the goal regardless
/// of the number of previous steps. No answer text is parsed for control flow.
#[derive(Default)]
pub(super) struct Goal {
    next: Option<String>,
    plan_key: Option<u64>,
    last_observation: Option<u64>,
    needs_progress: bool,
}

pub(super) type Stop = (TurnAbortReason, String);

impl Goal {
    pub(super) fn append_guidance(&self, instructions: &mut String) {
        instructions.push_str("\n\n## /goal\nPursue the requested outcome through execution and verification. Use update_plan for multi-step work. Keep remaining steps visible until actually finished. If no independent work remains and external action is required, use update_plan with a blocked step and an explanation describing the obstacle and required action. Only report success once every planned step is completed.");
        if self.pending() {
            instructions.push_str("\nThe current plan still has unfinished steps. Continue with the next action and update the plan before your final answer.");
        }
        if self.needs_progress {
            instructions.push_str("\nThe previous response made no observable progress. Take a different concrete action, update the plan with verified progress, or report the specific external blocker. Do not repeat the same response.");
        }
    }

    pub(super) fn pending(&self) -> bool {
        self.next.is_some()
    }

    pub(super) fn reset_observation(&mut self) {
        self.needs_progress = false;
        self.last_observation = None;
    }

    /// A premature answer receives a corrective prompt. If it produces no
    /// change either, return a distinct stop instead of spending forever.
    pub(super) fn no_progress(&mut self) -> Option<Stop> {
        if !std::mem::replace(&mut self.needs_progress, true) {
            return None;
        }
        let mut reason = "目标尚未完成。提醒后仍未取得进展，已停止重复尝试。".to_owned();
        if let Some(next) = &self.next {
            reason.push_str(&format!("当前待办为「{next}」。"));
        }
        Some((TurnAbortReason::GoalStalled, reason))
    }

    /// Only inspect the accepted plan in the tool context. A malformed,
    /// rejected or revoked call cannot change the goal's completion state.
    pub(super) fn observe(
        &mut self,
        results: &[(ToolCall, ToolResult)],
        plan: Option<&UpdatePlanArgs>,
    ) -> Option<Stop> {
        let mut observed = false;
        let mut progress = false;
        let mut observation = DefaultHasher::new();
        for (call, result) in results {
            if call.name == "update_plan" && result.success {
                continue;
            }
            if call.name == openo1_tools::handlers::LOOP_TOOL_NAME {
                // `loop` is pure reasoning control: skip it completely so alternating
                // between a repeated read and `loop` cannot bypass GoalStalled.
                continue;
            }
            // Ignore volatile call IDs, host receipt footers and timings.
            // An identical successful write can still have real effects.
            if result.success
                && !matches!(
                    call.name.as_str(),
                    "read_file"
                        | "list_dir"
                        | "grep_files"
                        | "math_eval"
                        | "read_tool_output"
                        | "emit_milestone"
                        | "list_skills"
                        | "read_skill"
                        | "web_search"
                        | "web_fetch"
                        | "memory_recall"
                        | "project_memory_recall"
                        | "inspect_work"
                        | "browser_dom_snapshot"
                        | "browser_screenshot"
                        | "desktop_screenshot"
                        | "desktop_list_windows"
                        | "desktop_ui_tree"
                )
            {
                self.reset_observation();
                progress = true;
                break;
            }
            call.name.hash(&mut observation);
            match &call.payload {
                ToolPayload::Function { arguments } => arguments.hash(&mut observation),
                ToolPayload::Custom { input } => input.hash(&mut observation),
            }
            result.success.hash(&mut observation);
            result.content.hash(&mut observation);
            for attachment in &result.attachments {
                attachment.artifact_id().hash(&mut observation);
                attachment.as_text().hash(&mut observation);
            }
            observed = true;
        }
        if let Some(plan) = plan {
            let mut digest = DefaultHasher::new();
            let mut next = None;
            for item in &plan.plan {
                item.step.hash(&mut digest);
                std::mem::discriminant(&item.status).hash(&mut digest);
                match item.status {
                    StepStatus::Blocked => {
                        self.next = Some(item.step.clone());
                        self.plan_key = None;
                        let why = plan.explanation.as_deref().unwrap_or_default();
                        return Some((
                            TurnAbortReason::GoalBlocked,
                            format!("目标受阻，步骤「{}」暂时无法继续。\n{why}", item.step),
                        ));
                    }
                    StepStatus::InProgress => next = Some(&item.step),
                    StepStatus::Pending if next.is_none() => next = Some(&item.step),
                    _ => {}
                }
            }
            let key = digest.finish();
            if self.plan_key != Some(key) {
                self.plan_key = Some(key);
                self.next = next.cloned();
                self.last_observation = None;
                progress = true;
            }
        }
        if observed {
            let key = observation.finish();
            progress |= self.last_observation.replace(key) != Some(key);
        }
        if progress {
            self.needs_progress = false;
            None
        } else {
            self.no_progress()
        }
    }
}
