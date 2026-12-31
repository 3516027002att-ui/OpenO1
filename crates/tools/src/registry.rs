use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use openo1_protocol::CapabilityKind;

use crate::context::ToolContext;
use crate::context::ToolError;
use crate::context::ToolInvocation;
use crate::locks::ConcurrencyDomain;
use crate::locks::MutationDomain;
use crate::locks::resolve_effective_workdir;
use crate::orchestrator::ApprovalRequirement;
use crate::spec::ToolResult;
use crate::spec::ToolSpec;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolKind {
    Function,
    Freeform,
}

/// Explicit replay safety classification for crash recovery in dynamic workflows.
/// Defaults conservatively to `SideEffecting`; never inferred from `is_mutating()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplayClass {
    /// Pure deterministic computation (no external reads or side effects).
    PureDeterministic,
    /// Reads external/workspace state without producing observable side effects.
    StatefulExternalRead,
    /// May mutate state or cause externally observable side effects (files, shell, browser nav/tabs/scroll/close, memory writes, network writes, UI input, unknown tools).
    SideEffecting,
}

/// A single immutable plan feeds scope checks, approval, resource locking and
/// the blocking writer. Only the writer consumes the plan.
pub trait BlockingCommit: Send {
    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain;
    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError>;
    fn execute(self: Box<Self>, invocation: ToolInvocation) -> Result<ToolResult, ToolError>;
}

#[async_trait]
pub trait ToolHandler: Send + Sync {
    fn name(&self) -> &'static str;

    fn capability(&self) -> Option<CapabilityKind> {
        None
    }

    fn kind(&self) -> ToolKind {
        match self.spec() {
            ToolSpec::Function(_) => ToolKind::Function,
            ToolSpec::Freeform(_) => ToolKind::Freeform,
        }
    }

    fn spec(&self) -> ToolSpec;

    fn spec_for_context(&self, _context: &ToolContext) -> ToolSpec {
        self.spec()
    }

    /// Derived pages already have a durable source. They still emit normal
    /// events and receipts, without recursively archiving the page itself.
    fn archive_output(&self) -> bool {
        true
    }

    fn is_mutating(&self, invocation: &ToolInvocation) -> bool;

    /// Conservative replay classification for dynamic workflow recovery.
    /// Defaults to [`ReplayClass::SideEffecting`] so side-effecting tools that return
    /// `is_mutating() == false` (browser tabs/nav/scroll, memory writes, shell heuristics)
    /// are never re-executed automatically after a crash.
    fn replay_class(&self, _invocation: &ToolInvocation) -> ReplayClass {
        ReplayClass::SideEffecting
    }

    fn mutation_domain(&self, invocation: &ToolInvocation) -> MutationDomain {
        if self.is_mutating(invocation) {
            MutationDomain::WorkspaceGlobal
        } else {
            MutationDomain::ReadOnly(Vec::new())
        }
    }

    fn concurrency_domain(&self, invocation: &ToolInvocation) -> ConcurrencyDomain {
        let legacy = self.mutation_domain(invocation);
        let workdir = resolve_effective_workdir(
            &invocation.context.workspace_root,
            Some(&invocation.context.cwd),
        );
        ConcurrencyDomain::from_legacy(legacy, workdir)
    }

    fn approval_requirement(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<ApprovalRequirement, ToolError>;

    fn prepare_blocking_commit(
        &self,
        _invocation: &ToolInvocation,
    ) -> Result<Option<Box<dyn BlockingCommit>>, ToolError> {
        Ok(None)
    }

    /// Optional async planning hook for tools whose target path must be resolved
    /// from storage before scope checks, approvals, and path-level locking.
    async fn prepare_blocking_commit_async(
        &self,
        invocation: &ToolInvocation,
    ) -> Result<Option<Box<dyn BlockingCommit>>, ToolError> {
        self.prepare_blocking_commit(invocation)
    }

    /// Optional post-commit async hook executed after the blocking commit finishes
    /// and its resource lock is released (before `ToolCallEnd` is emitted).
    async fn after_commit(&self, _context: &ToolContext, _call_id: &str, _succeeded: bool) {}

    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError>;
}

#[derive(Default, Clone)]
pub struct ToolRegistry {
    handlers: BTreeMap<String, Arc<dyn ToolHandler>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, handler: Arc<dyn ToolHandler>) {
        self.handlers.insert(handler.name().to_string(), handler);
    }

    pub fn unregister(&mut self, name: &str) -> Option<Arc<dyn ToolHandler>> {
        self.handlers.remove(name)
    }

    pub fn merge(&mut self, other: &ToolRegistry) {
        for (name, handler) in &other.handlers {
            self.handlers.insert(name.clone(), Arc::clone(handler));
        }
    }

    pub fn get(&self, name: &str) -> Option<&Arc<dyn ToolHandler>> {
        self.handlers.get(name)
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        self.handlers
            .values()
            .map(|handler| handler.spec())
            .collect()
    }

    pub(crate) fn specs_for_context(&self, ctx: &ToolContext) -> Vec<ToolSpec> {
        self.handlers
            .values()
            .filter(|h| ctx.permits_work_tool(h.as_ref()))
            .map(|h| h.spec_for_context(ctx))
            .collect()
    }

    pub fn names(&self) -> Vec<String> {
        self.handlers.keys().cloned().collect()
    }
}

#[derive(Default)]
pub struct ToolRegistryBuilder {
    registry: ToolRegistry,
}

impl ToolRegistryBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<H: ToolHandler + 'static>(mut self, handler: H) -> Self {
        self.registry.register(Arc::new(handler));
        self
    }

    pub fn register_arc(mut self, handler: Arc<dyn ToolHandler>) -> Self {
        self.registry.register(handler);
        self
    }

    pub fn build(self) -> ToolRegistry {
        self.registry
    }
}
