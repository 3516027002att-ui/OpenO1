use async_trait::async_trait;
use openo1_protocol::EventMsg;
use openo1_protocol::StepStatus;
use openo1_protocol::UpdatePlanArgs;
use openo1_protocol::WorkIntent;
use serde_json::json;

use crate::context::ToolContext;
use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::MutationDomain;
use crate::orchestrator::ApprovalRequirement;
use crate::registry::ToolHandler;
use crate::spec::FunctionToolSpec;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

pub struct PlanHandler;

#[async_trait]
impl ToolHandler for PlanHandler {
    fn name(&self) -> &'static str {
        "update_plan"
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: "update_plan".to_string(),
            description: "Updates the task plan.\nProvide an optional explanation and a list of plan items, each with a step and status.\nAt most one step can be in_progress at a time.\n".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "explanation": {
                        "type": "string",
                        "description": "Optional explanation for this plan update."
                    },
                    "plan": {
                        "type": "array",
                        "description": "The list of steps",
                        "items": {
                            "type": "object",
                            "properties": {
                                "step": {
                                    "type": "string",
                                    "description": "Task step text."
                                },
                                "status": {
                                    "type": "string",
                                    "enum": ["pending", "in_progress", "completed"],
                                    "description": "Step status."
                                }
                            },
                            "required": ["step", "status"],
                            "additionalProperties": false
                        }
                    }
                },
                "required": ["plan"],
                "additionalProperties": false
            }),
            strict: false,
        })
    }

    fn spec_for_context(&self, context: &ToolContext) -> ToolSpec {
        let mut spec = self.spec();
        if context.work_intent == Some(WorkIntent::Goal)
            && let ToolSpec::Function(tool) = &mut spec
        {
            let plan = &mut tool.parameters["properties"]["plan"];
            plan["minItems"] = json!(1);
            plan["items"]["properties"]["status"]["enum"] =
                json!(["pending", "in_progress", "completed", "blocked"]);
            tool.description.push_str("Use blocked only when no independent work remains and an external dependency prevents progress. Include the specific reason and required action in explanation. Do not also mark any step in_progress.");
        }
        spec
    }

    fn is_mutating(&self, _invocation: &ToolInvocation) -> bool {
        false
    }

    fn mutation_domain(&self, _invocation: &ToolInvocation) -> MutationDomain {
        MutationDomain::InternalStateOnly
    }

    fn approval_requirement(
        &self,
        _invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ToolPayload::Function { arguments } = invocation.payload else {
            return Err(ToolError::RespondToModel(
                "update_plan handler received unsupported payload".to_string(),
            ));
        };

        let args: UpdatePlanArgs = serde_json::from_str(&arguments).map_err(|err| {
            ToolError::RespondToModel(format!("failed to parse function arguments: {err}"))
        })?;
        args.validate()
            .map_err(|err| ToolError::RespondToModel(format!("invalid plan update: {err}")))?;
        if invocation.context.work_intent == Some(WorkIntent::Goal) {
            if args.plan.is_empty() {
                return Err(ToolError::RespondToModel(
                    "A goal plan cannot be empty.".into(),
                ));
            }
        } else if args
            .plan
            .iter()
            .any(|step| step.status == StepStatus::Blocked)
        {
            return Err(ToolError::RespondToModel(
                "The blocked status requires /goal.".into(),
            ));
        }

        *invocation.context.plan_state.lock().await = Some(args.clone());
        invocation
            .context
            .event_emitter
            .emit(EventMsg::PlanUpdate(args))
            .await;

        Ok(ToolResult::ok("Plan updated"))
    }
}
