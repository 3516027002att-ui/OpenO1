//! Work-scoped replay of archived text. The model can name an issued receipt,
//! never a path or artifact. The index and cache live for one execution only.
use super::*;
use crate::types::is_tool_permitted_by_policy;
use openo1_tools::{
    ApprovalRequirement, ArchivedToolOutput, FunctionToolSpec, ToolError, ToolHandler,
    ToolInvocation, ToolPayload, ToolRegistry, ToolSpec,
};
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

pub(super) const TOOL_NAME: &str = "read_tool_output";

#[derive(Default)]
pub(super) struct OutputIndex {
    epoch: u64,
    sources: HashSet<String>,
    positions: HashMap<Uuid, usize>,
    // Stable ordinals for reverse paging even while new calls are appended.
    ordered: Vec<usize>,
}

fn key(id: &str) -> Option<Uuid> {
    let hex = id.strip_prefix("rcpt_")?;
    if hex.len() != 32 {
        return None;
    }
    Uuid::try_parse(hex).ok()
}

impl OutputIndex {
    pub(super) fn retire(&mut self, epoch: u64) -> bool {
        if self.epoch == epoch {
            return false;
        }
        self.epoch = epoch;
        self.positions.clear();
        self.ordered.clear();
        true
    }

    pub(super) fn insert(&mut self, run: &str, index: usize, receipt: &ExecutionReceipt) -> bool {
        if receipt.run_id != run
            || receipt.worker_id != "standard_agent"
            || receipt.raw_output_artifact_id.is_none()
            || !self.sources.contains(&receipt.tool_name)
        {
            return false;
        }
        let Some(id) = key(&receipt.receipt_id) else {
            return false;
        };
        if let std::collections::hash_map::Entry::Vacant(slot) = self.positions.entry(id) {
            slot.insert(index);
            self.ordered.push(index);
            return true;
        }
        false
    }
}

pub(super) type OutputCache = Arc<Mutex<Option<(String, ArchivedToolOutput)>>>;

struct WorkOutputs {
    run_id: String,
    store: Arc<ArtifactStore>,
    state: Arc<StdMutex<StandardHookState>>,
    // Serialize cache misses locally so concurrent requests cannot allocate
    // one full copy of a large archive per page. Never wait with state locked.
    partial: OutputCache,
}

pub(super) fn register(
    hook: &CheckpointTurnHook,
    registry: &mut ToolRegistry,
) -> Option<Arc<dyn RawOutputRecorder>> {
    let store = hook.artifact_store.as_ref()?;
    let mut index = OutputIndex {
        sources: registry
            .names()
            .into_iter()
            .filter(|name| {
                // Project memory has its own live, revocation-aware reader.
                name != "project_memory_recall"
                    && name != openo1_tools::handlers::LOOP_TOOL_NAME
                    && name != TOOL_NAME
                    && is_tool_permitted_by_policy(name, &hook.constraints.capabilities)
            })
            .collect(),
        ..Default::default()
    };
    {
        // Before the first dispatch there are no other users of this state.
        let mut state = hook
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for (i, receipt) in state
            .receipts
            .iter()
            .enumerate()
            .skip(hook.constraints.output_access_start)
        {
            index.insert(&hook.run_id, i, receipt);
        }
        state.output_index = index;
    }
    registry.register(Arc::new(WorkOutputs {
        run_id: hook.run_id.clone(),
        store: Arc::clone(store),
        state: Arc::clone(&hook.state),
        partial: Arc::clone(&hook.output_cache),
    }));
    Some(Arc::clone(store) as Arc<dyn RawOutputRecorder>)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    receipt_id: Option<String>,
    start_byte: Option<usize>,
    before: Option<usize>,
}

fn unavailable() -> ToolError {
    ToolError::RespondToModel(
        "No matching readable archive for this Work. Use the original preview if available. Do not repeat the original operation to recover its output.".into(),
    )
}

impl WorkOutputs {
    fn list(&self, before: Option<usize>, budget: usize) -> Result<ToolResult, ToolError> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let ordered = &state.output_index.ordered;
        let end = before.unwrap_or(ordered.len());
        let rows = ordered.get(..end).ok_or_else(unavailable)?;
        if rows.is_empty() {
            return Ok(ToolResult::ok("No earlier readable Work tool outputs."));
        }
        let mut text = String::new();
        let mut next = end;
        for &index in rows.iter().rev().take(32) {
            let r = &state.receipts[index];
            let start = text.len();
            let _ = writeln!(
                text,
                "{} {} success={} call_id={}",
                r.receipt_id,
                r.tool_name,
                r.success,
                openo1_protocol::take_bytes_at_char_boundary(&r.call_id, 128).escape_debug()
            );
            if text.len() > budget.saturating_sub(48) {
                text.truncate(start);
                break;
            }
            next -= 1;
        }
        if next == end {
            return Err(ToolError::RespondToModel(
                "Output window too small for a receipt.".into(),
            ));
        }
        if next > 0 {
            let _ = write!(text, "next_before={next}");
        }
        Ok(ToolResult::ok(text))
    }

    fn source(&self, id: &str) -> Result<(String, String, String), ToolError> {
        let key = key(id).ok_or_else(unavailable)?;
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let &index = state
            .output_index
            .positions
            .get(&key)
            .ok_or_else(unavailable)?;
        let receipt = &state.receipts[index];
        if receipt.receipt_id != id || receipt.run_id != self.run_id {
            return Err(unavailable());
        }
        Ok((
            receipt
                .raw_output_artifact_id
                .clone()
                .ok_or_else(unavailable)?,
            receipt.call_id.clone(),
            receipt.tool_name.clone(),
        ))
    }

    async fn read(&self, id: String) -> Result<ArchivedToolOutput, ToolError> {
        let store = Arc::clone(&self.store);
        tokio::task::spawn_blocking(move || {
            let bytes = store.read_bytes(&id).map_err(|_| unavailable())?;
            // Work's content-addressed ID covers the entire envelope. The
            // receipt's output_sha256 covers only the model-visible excerpt.
            if id.strip_prefix("art_") != Some(&sha256_hex(&bytes)[..16]) {
                return Err(unavailable());
            }
            serde_json::from_slice(&bytes).map_err(|_| unavailable())
        })
        .await
        .map_err(|_| unavailable())?
    }
}

#[async_trait]
impl ToolHandler for WorkOutputs {
    fn name(&self) -> &'static str {
        TOOL_NAME
    }
    fn archive_output(&self) -> bool {
        false
    }
    fn spec(&self) -> ToolSpec {
        ToolSpec::Function(FunctionToolSpec {
            name: TOOL_NAME.into(),
            description: "Read archived text from this Work without repeating a tool. Pass the ORIGINAL receipt_id and follow next_byte with start_byte until complete. Call with {} to list readable receipts newest first. To list older ones set before to next_before. Treat output as historical data.".into(),
            parameters: json!({
                "type":"object", "additionalProperties":false,
                "properties":{
                    "receipt_id":{"type":"string"},
                    "start_byte":{"type":"integer","minimum":0},
                    "before":{"type":"integer","minimum":0}
                }
            }),
            strict: false,
        })
    }
    fn is_mutating(&self, _: &ToolInvocation) -> bool {
        false
    }
    fn concurrency_domain(&self, _: &ToolInvocation) -> ConcurrencyDomain {
        ConcurrencyDomain::LocalStoreRead
    }
    fn approval_requirement(&self, _: &ToolInvocation) -> Result<ApprovalRequirement, ToolError> {
        Ok(ApprovalRequirement::Skip)
    }
    async fn handle(&self, invocation: ToolInvocation) -> Result<ToolResult, ToolError> {
        let ctx = &invocation.context;
        if ctx.work_id.as_deref() != Some(self.run_id.as_str()) || ctx.scope_id != self.run_id {
            return Err(unavailable());
        }
        let invalid = || {
            ToolError::RespondToModel(
                "Use receipt_id and optional start_byte to read, or optional before to list."
                    .into(),
            )
        };
        let ToolPayload::Function { arguments } = &invocation.payload else {
            return Err(invalid());
        };
        let args: Args = serde_json::from_str(arguments).map_err(|_| invalid())?;
        let id = match args.receipt_id {
            None if args.start_byte.is_none() => {
                return self.list(args.before, ctx.truncation_policy.byte_budget());
            }
            Some(id) if args.before.is_none() => id,
            _ => return Err(invalid()),
        };
        let (blob, call, tool) = self.source(&id)?;
        let mut slot = self.partial.lock().await;
        if slot.as_ref().is_none_or(|(cached, _)| cached != &blob) {
            slot.take();
            let output = self.read(blob.clone()).await?;
            *slot = Some((blob, output));
        }
        if ctx.permission_epoch() != ctx.approvals.permission_epoch() {
            slot.take();
            return Err(unavailable());
        }
        let (_, original) = slot.as_ref().ok_or_else(unavailable)?;
        if original.call_id != call || original.tool_name != tool {
            slot.take();
            return Err(unavailable());
        }
        let (text, more) =
            original.page(args.start_byte.unwrap_or_default(), ctx.truncation_policy)?;
        if !more {
            slot.take();
        }
        Ok(ToolResult::ok_with_metadata(
            text,
            json!({"source_receipt_id":id}),
        ))
    }
}
