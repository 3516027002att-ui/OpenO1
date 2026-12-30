use std::sync::Arc;

use openo1_protocol::ResponseItem;

use crate::context::ToolContext;
use crate::context::ToolInvocation;
use crate::orchestrator::ToolOrchestrator;
use crate::registry::ToolHandler;
use crate::registry::ToolRegistry;
use crate::spec::ToolCall;
use crate::spec::ToolPayload;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

pub struct ToolRouter {
    registry: Arc<ToolRegistry>,
}

impl ToolRouter {
    pub fn new(registry: ToolRegistry) -> Self {
        Self {
            registry: Arc::new(registry),
        }
    }

    pub fn from_arc(registry: Arc<ToolRegistry>) -> Self {
        Self { registry }
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.registry.specs()
    }

    pub fn specs_for_context(&self, ctx: &ToolContext) -> Vec<ToolSpec> {
        self.registry.specs_for_context(ctx)
    }

    pub fn handler(&self, name: &str) -> Option<&Arc<dyn ToolHandler>> {
        self.registry.get(name)
    }

    pub fn replay_class(&self, call: &ToolCall, context: Arc<ToolContext>) -> crate::registry::ReplayClass {
        let Some(handler) = self.registry.get(&call.name) else {
            return crate::registry::ReplayClass::SideEffecting;
        };
        let invocation = ToolInvocation {
            call_id: call.call_id.clone(),
            tool_name: call.name.clone(),
            payload: call.payload.clone(),
            context,
        };
        handler.replay_class(&invocation)
    }

    pub fn build_tool_call(&self, item: &ResponseItem) -> Option<ToolCall> {
        match item {
            ResponseItem::FunctionCall {
                call_id,
                name,
                arguments,
            } => Some(ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                payload: ToolPayload::Function {
                    arguments: arguments.clone(),
                },
            }),
            ResponseItem::CustomToolCall {
                call_id,
                name,
                input,
            } => Some(ToolCall {
                call_id: call_id.clone(),
                name: name.clone(),
                payload: ToolPayload::Custom {
                    input: input.clone(),
                },
            }),
            _ => None,
        }
    }

    pub async fn dispatch(&self, call: ToolCall, context: Arc<ToolContext>) -> ToolResult {
        let Some(handler) = self.registry.get(&call.name) else {
            return ToolResult::err(format!("Unknown tool: {}", call.name));
        };

        let invocation = ToolInvocation {
            call_id: call.call_id,
            tool_name: call.name,
            payload: call.payload,
            context,
        };

        ToolOrchestrator::run(handler.as_ref(), invocation).await
    }
}
