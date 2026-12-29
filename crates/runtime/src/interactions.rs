//! Host tools shared by interactive Chat and Work. Pending questions live for
//! exactly one invocation. Their opaque IDs never double as approval IDs.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use async_trait::async_trait;
use openo1_protocol::{EventMsg, EventScope, PanelContent};
use openo1_tools::{ApprovalRequirement, ConcurrencyDomain, FunctionToolSpec, ToolError, ToolHandler,
    ToolInvocation, ToolPayload, ToolRegistry, ToolResult, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::{RuntimeError, RuntimeResult, event_bus::EventBus};

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Choice {
    label: String,
    #[serde(default)]
    description: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    question: String,
    options: Vec<Choice>,
}

#[derive(Clone, Serialize)]
pub struct Question {
    id: String,
    chat_id: Option<String>,
    work_id: Option<String>,
    question: String,
    options: Vec<Choice>,
    created_at_ms: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Answer {
    option_index: Option<usize>,
    text: Option<String>,
    dismiss: Option<bool>,
}

struct Pending {
    view: Question,
    reply: oneshot::Sender<Value>,
    context: Arc<openo1_tools::ToolContext>,
}

impl Pending {
    // Cancellation may already have won before the waiting task is polled.
    fn is_open(&self) -> bool {
        !self.context.cancel_token.is_cancelled() && self.context.check_permission().is_ok()
    }
}

/// Hook allowing `show_in_panel(kind = "openui")` to persist validated OpenUI
/// documents and emit `EventMsg::OpenUiUpdated` without coupling `Questions`
/// directly to storage/runtime internals.
#[async_trait]
pub trait OpenUiPanelSink: Send + Sync {
    async fn persist_panel_openui(
        &self,
        scope: EventScope,
        doc_id: Option<String>,
        title: String,
        source_text: String,
        surface: String,
        library: Option<String>,
    ) -> RuntimeResult<PanelContent>;
}

pub struct Questions {
    pending: Mutex<HashMap<String, Pending>>,
    bus: Arc<EventBus>,
    openui_sink: OnceLock<Arc<dyn OpenUiPanelSink>>,
}

struct Waiter<'a> {
    queue: &'a Questions,
    scope: &'a EventScope,
    id: String,
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        let mut pending = self.queue.lock();
        pending.remove(&self.id);
        let count = pending.len();
        drop(pending);
        self.queue.changed(self.scope, count);
    }
}

impl Questions {
    pub(crate) fn new(bus: Arc<EventBus>) -> Self {
        Self { pending: Mutex::default(), bus, openui_sink: OnceLock::new() }
    }

    pub(crate) fn set_openui_sink(&self, sink: Arc<dyn OpenUiPanelSink>) {
        let _ = self.openui_sink.set(sink);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Pending>> {
        self.pending.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn changed(&self, scope: &EventScope, pending: usize) {
        self.bus.publish_ephemeral(scope.clone(), EventMsg::QuestionsChanged { pending });
    }

    pub fn list(&self) -> Vec<Question> {
        let mut questions: Vec<_> = self.lock().values().filter(|p| p.is_open()).map(|p| p.view.clone()).collect();
        questions.sort_unstable_by(|a,b| a.created_at_ms.cmp(&b.created_at_ms).then(a.id.cmp(&b.id)));
        questions
    }

    pub fn answer(&self, id: &str, answer: Answer) -> RuntimeResult<()> {
        let stale = || RuntimeError::conflict("question_closed", "question", id,
            "这个问题已经回答或已取消。", Value::Null);
        let invalid = || RuntimeError::InvalidArgument("请选择有效选项、填写其他答案或跳过本题。".into());
        let mut pending = self.lock();
        let q = &pending.get(id).filter(|p| p.is_open()).ok_or_else(stale)?.view;
        let result = match (answer.option_index, answer.text, answer.dismiss.unwrap_or(false)) {
            (Some(i), None, false) => {
                let option = q.options.get(i).ok_or_else(invalid)?;
                json!({"option_index":i, "label":option.label, "description":option.description})
            }
            (None, Some(text), false) if !text.trim().is_empty() => json!({"text":text.trim()}),
            (None, None, true) => json!({"dismissed":true, "instruction":"The user skipped this question. Do not assume consent or repeat the question."}),
            _ => return Err(invalid()),
        };
        let reply = pending.remove(id).ok_or_else(stale)?.reply;
        drop(pending);
        reply.send(result).map_err(|_| stale())
    }

    pub(crate) fn tools(self: &Arc<Self>, scope: EventScope) -> ToolRegistry {
        let mut tools = ToolRegistry::new();
        tools.register(Arc::new(QuestionTool { queue: Arc::clone(self), scope: scope.clone() }));
        tools.register(Arc::new(PanelTool {
            scope,
            openui_sink: self.openui_sink.get().cloned(),
        }));
        tools.register(Arc::new(openo1_tools::handlers::PlanHandler));
        tools
    }
}

fn args<T: serde::de::DeserializeOwned>(call: &ToolInvocation) -> Result<T, ToolError> {
    let ToolPayload::Function { arguments } = &call.payload else {
        return Err(ToolError::RespondToModel("Expected structured arguments".into()));
    };
    serde_json::from_str(arguments).map_err(|e| ToolError::RespondToModel(e.to_string()))
}

struct QuestionTool {
    queue: Arc<Questions>,
    scope: EventScope,
}

#[async_trait]
impl ToolHandler for QuestionTool {
    fn name(&self) -> &'static str { "ask_user" }
    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().into(),
            description: "Ask the user a necessary decision with distinct choices. Use concise labels and explain the full consequences of each option in description. Wait for the answer. Never use this for tool approval, routine progress, or saving editor drafts.".into(),
            parameters: json!({
                "type":"object", "additionalProperties":false, "required":["question","options"],
                "properties":{
                    "question":{"type":"string","minLength":1},
                    "options":{"type":"array","minItems":2,"items":{
                        "type":"object","additionalProperties":false,"required":["label","description"],
                        "properties":{"label":{"type":"string"},"description":{"type":"string"}}
                    }}
                }
            }),
            strict:false,
        })
    }
    fn archive_output(&self) -> bool { false }
    fn is_mutating(&self, _: &ToolInvocation) -> bool { false }
    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain { ConcurrencyDomain::InternalStateOnly }
    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }
    async fn handle(&self, call: ToolInvocation) -> Result<ToolResult, ToolError> {
        let Ask { question, options } = args(&call)?;
        let mut seen = std::collections::HashSet::new();
        if question.trim().is_empty() || options.len() < 2 ||
            options.iter().any(|item| item.label.trim().is_empty() || !seen.insert(item.label.trim())) {
            return Err(ToolError::RespondToModel("Supply a question and at least two distinct choices.".into()));
        }
        let id = format!("question_{}", uuid::Uuid::new_v4().simple());
        let view = Question {
            id: id.clone(), chat_id: self.scope.chat_id.clone(), work_id: self.scope.work_id.clone(),
            question, options, created_at_ms: openo1_storage::time::now_epoch_ms(),
        };
        let (reply, response) = oneshot::channel();
        let _waiting = call.context.begin_user_wait();
        call.context.check_permission()?;
        let _waiter = Waiter { queue: &self.queue, scope: &self.scope, id: id.clone() };
        let count = {
            let mut pending = self.queue.lock();
            pending.insert(id, Pending { view, reply, context: Arc::clone(&call.context) });
            pending.len()
        };
        self.queue.changed(&self.scope, count);
        tokio::select! {
            biased;
            _ = call.context.cancel_token.cancelled() => Err(ToolError::RespondToModel("Question cancelled.".into())),
            _ = call.context.permission_changed() => Err(ToolError::RespondToModel(
                "Work permissions changed. The question was withdrawn. Continue under the new permissions.".into()
            )),
            reply = response => {
                call.context.check_permission()?;
                let reply = reply.map_err(|_| ToolError::RespondToModel("Question expired.".into()))?;
                Ok(ToolResult::ok(reply.to_string()))
            }
        }
    }
}

struct PanelTool {
    scope: EventScope,
    openui_sink: Option<Arc<dyn OpenUiPanelSink>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Display {
    #[serde(default)]
    title: String,
    kind: String,
    text: Option<String>,
    html: Option<String>,
    path: Option<String>,
    source: Option<String>,
    doc_id: Option<String>,
    surface: Option<String>,
    library: Option<String>,
}

#[async_trait]
impl ToolHandler for PanelTool {
    fn name(&self) -> &'static str { "show_in_panel" }
    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: self.name().into(),
            description: "Open a useful result in the right panel alongside the conversation. Use text for a specific excerpt, draft, or code; html for a complete self-contained offline web page; file for a readable file under your active Work directory; or openui for declarative interactive OpenUI Lang (call ui_load_schema first if needed). No shell commands, JavaScript execution, or remote navigation.".into(),
            parameters: json!({
                "type":"object","additionalProperties":false,"required":["kind","title"],
                "properties":{
                    "kind":{"type":"string","enum":["text","html","file","openui"]},
                    "title":{"type":"string","description":"Short descriptive tab title"},
                    "text":{"type":"string"},"html":{"type":"string"},
                    "path":{"type":"string","description":"Path relative to the active Work workspace"},
                    "source":{"type":"string","description":"Declarative OpenUI Lang source (read-only mode, no openui-js)"},
                    "doc_id":{"type":"string","description":"Optional existing OpenUI document ID to update"},
                    "surface":{"type":"string","enum":["inline","canvas"]},
                    "library":{"type":"string","description":"Optional OpenUI library id (default openo1-core)"}
                }
            }),
            strict:false,
        })
    }
    fn archive_output(&self) -> bool { false }
    fn is_mutating(&self, _: &ToolInvocation) -> bool { false }
    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain { ConcurrencyDomain::InternalStateOnly }
    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }
    async fn handle(&self, call: ToolInvocation) -> Result<ToolResult, ToolError> {
        let Display { title, kind, text, html, path, source, doc_id, surface, library } = args(&call)?;
        let ctx = &call.context;
        let invalid = || ToolError::RespondToModel(
            "Provide only the matching nonempty text, html, openui source, or accessible workspace file path. Chat can display supplied text, HTML, or OpenUI.".into()
        );
        let content = match (kind.as_str(), text, html, path, source) {
            ("text", Some(text), None, None, None) if !text.trim().is_empty() => PanelContent::Text { text },
            ("html", None, Some(html), None, None) if !html.trim().is_empty() => PanelContent::Html { html },
            ("openui", None, None, None, Some(source)) if !source.trim().is_empty() => {
                let Some(sink) = &self.openui_sink else {
                    return Err(ToolError::RespondToModel("OpenUI panel sink is unavailable.".into()));
                };
                // Enforce Work/Chat boundary: Work only emits public progress UI docs
                // scoped to its own work_id, never referencing a chat's private state.
                let scope = if ctx.work_id.is_some() {
                    EventScope {
                        project_id: self.scope.project_id.clone(),
                        chat_id: None,
                        work_id: ctx.work_id.clone(),
                        worker_id: self.scope.worker_id.clone(),
                    }
                } else {
                    self.scope.clone()
                };
                let surface_val = surface.unwrap_or_else(|| "canvas".into());
                sink.persist_panel_openui(
                    scope,
                    doc_id,
                    title.clone(),
                    source,
                    surface_val,
                    library,
                )
                .await
                .map_err(|e| ToolError::RespondToModel(format!("openui display rejected: {e}")))?
            }
            ("file", None, None, Some(path), None) if ctx.work_id.is_some() && ctx.capability_policy.allow_workspace_read => {
                let context = Arc::clone(ctx);
                let path = tokio::task::spawn_blocking(move || {
                    let root = &context.workspace_root;
                    let base = root.canonicalize().ok()?;
                    // Check the lexical components *before* resolving an alias.
                    // Windows returns a verbatim prefix from canonicalize().
                    let input = std::path::Path::new(&path);
                    let rel = if input.is_absolute() {
                        input.strip_prefix(root).or_else(|_| input.strip_prefix(&base)).ok()?
                    } else {
                        input
                    };
                    let _file = openo1_tools::project_file::open_regular(root, rel).ok()?;
                    let canonical = base.join(rel).canonicalize().ok()?;
                    if !canonical.starts_with(&base) || !context.is_read_allowed(&canonical) { return None; }
                    canonical.to_str().map(str::to_owned)
                }).await.ok().flatten().ok_or_else(invalid)?;
                PanelContent::File { path }
            }
            _ => return Err(invalid()),
        };
        if ctx.cancel_token.is_cancelled() || ctx.permission_epoch() != ctx.approvals.permission_epoch() {
            return Err(ToolError::RespondToModel("Display request cancelled or permissions changed.".into()));
        }
        ctx.event_emitter.emit(EventMsg::PanelRequested { title, content }).await;
        Ok(ToolResult::ok("Submitted the result to the right panel.".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openo1_protocol::PermissionTier;
    use openo1_tools::{SessionApprovals, ToolContext};

    #[tokio::test]
    async fn questions_close_on_permission_change_cancel_or_drop_without_late_answers() {
        let dir = tempfile::tempdir().unwrap();
        let storage = openo1_storage::Storage::open_in_dir(dir.path()).unwrap();
        let bus = EventBus::new(storage, 16).await.unwrap();
        let queue = Arc::new(Questions::new(bus));
        let tool = QuestionTool { queue: queue.clone(), scope: EventScope::default() };
        let mut ctx = ToolContext::new(dir.path().to_owned(), dir.path().to_owned());
        ctx.approvals = Arc::new(SessionApprovals::for_work(PermissionTier::FullAccess));
        let ctx = Arc::new(ctx);
        let ask = || tool.handle(ToolInvocation {
            call_id: "pick".into(),
            tool_name: "ask_user".into(),
            payload: ToolPayload::Function {
                arguments: json!({"question":"Pick", "options":[{"label":"A"},{"label":"B"}]}).to_string(),
            },
            context: ctx.permission_snapshot(),
        });
        let answer = || Answer { option_index: Some(0), text: None, dismiss: None };
        let mut first = ask();
        assert!(futures::poll!(&mut first).is_pending());
        let id = queue.list()[0].id.clone();
        ctx.approvals.set_permission_tier(PermissionTier::ReadOnly);
        ctx.approvals.set_permission_tier(PermissionTier::FullAccess);
        // No await since the change. The old waiter hasn't run Drop yet.
        assert!(queue.list().is_empty());
        assert!(queue.answer(&id, answer()).is_err());
        assert!(first.await.is_err());
        assert!(queue.lock().is_empty());

        let mut second = ask();
        assert!(futures::poll!(&mut second).is_pending());
        let id = queue.list()[0].id.clone();
        ctx.approvals.set_permission_tier(PermissionTier::FullAccess);
        queue.answer(&id, answer()).unwrap();
        assert!(second.await.unwrap().success);

        let mut dropped = ask();
        assert!(futures::poll!(&mut dropped).is_pending());
        drop(dropped);
        assert!(queue.lock().is_empty());

        let mut cancelled = ask();
        assert!(futures::poll!(&mut cancelled).is_pending());
        let id = queue.list()[0].id.clone();
        ctx.cancel_token.cancel();
        assert!(queue.answer(&id, answer()).is_err());
        assert!(cancelled.await.is_err());
        assert!(queue.lock().is_empty());
    }
}
