//! Intermediate single-agent checkpoints are immutable, digest-linked deltas.
//! Full snapshots at start, geometric intervals and exit bound write volume
//! without invalidating any previously issued checkpoint reference.
use super::*;

#[derive(Serialize, Deserialize)]
pub(crate) struct StandardAppend {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal_plan: Option<openo1_protocol::UpdatePlanArgs>,
    pub items: Vec<ResponseItem>,
    pub compacted_through: Option<usize>,
    pub receipts: Vec<ExecutionReceipt>,
    #[serde(default)]
    pub consumed_injection_ids: Vec<String>,
    pub usage: TokenUsage,
    pub tool_calls_count: usize,
    pub step: usize,
    pub workspace_fingerprint: String,
    pub saved_at_ms: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "checkpoint_kind", rename = "standard_delta")]
pub(crate) struct StandardDelta<T = StandardAppend> {
    pub run_id: String,
    pub seq: u64,
    pub previous_seq: u64,
    pub previous_sha256: String,
    pub file_change_ledger: WorkFileChangeLedger,
    pub removed: Vec<String>,
    pub append: T,
}

impl<T> StandardDelta<T> {
    pub(super) fn apply_ledger(self, ledger: &mut WorkFileChangeLedger) -> T {
        for path in self.removed {
            ledger.entries.remove(&path);
        }
        ledger.entries.extend(self.file_change_ledger.entries);
        self.append
    }
}

#[derive(Deserialize)]
pub(super) struct Kind<'a> {
    pub checkpoint_kind: Option<&'a str>,
}

impl<T: DeserializeOwned> StandardDelta<T> {
    /// Visit verified deltas newest first, reading the base directly from its
    /// file buffer. Revalidation can discard each delta immediately, while
    /// replay collects only the projection needed by its caller.
    pub(super) fn read_chain<B>(
        meta: &CheckpointMeta,
        payload: &str,
        mut visit: impl FnMut(Self),
        read_base: impl FnOnce(&str) -> serde_json::Result<B>,
    ) -> Result<(CheckpointMeta, B), StoreError> {
        let mut current = meta.clone();
        let mut delta: Self = serde_json::from_str(payload)?;
        loop {
            check_work_identity(
                &current,
                &delta.run_id,
                delta.seq,
                &delta.file_change_ledger,
            )?;
            if delta.previous_seq.checked_add(1) != Some(current.seq) {
                return Err(StoreError::WrongWork(meta.run_id.clone()));
            }
            current.seq = delta.previous_seq;
            current
                .path
                .set_file_name(format!("checkpoint-{:06}.json", current.seq));
            current.payload_sha256 = std::mem::take(&mut delta.previous_sha256);
            visit(delta);
            let bytes = fs::read(&current.path)?;
            let parent = verified_envelope(&bytes, Some(&current))?;
            let raw = parent.payload.get();
            match serde_json::from_str::<Kind<'_>>(raw)?.checkpoint_kind {
                Some("standard_delta") => delta = serde_json::from_str(raw)?,
                Some("standard") => return Ok((current, read_base(raw)?)),
                _ => return Err(StoreError::WrongWork(meta.run_id.clone())),
            }
        }
    }
}

pub(super) fn restore(
    meta: &CheckpointMeta,
    payload: &str,
) -> Result<Box<StandardRunCheckpoint>, StoreError> {
    let mut deltas = Vec::new();
    let mut item_count = 0;
    let mut receipt_count = 0;
    let (base, mut full) = StandardDelta::<StandardAppend>::read_chain(
        meta,
        payload,
        |delta| {
            item_count += delta.append.items.len();
            receipt_count += delta.append.receipts.len();
            deltas.push(delta);
        },
        |raw| serde_json::from_str::<Box<StandardRunCheckpoint>>(raw),
    )?;
    check_work_identity(&base, &full.run_id, full.seq, &full.file_change_ledger)?;
    if full.completed || full.abort_reason.is_some() {
        return Err(StoreError::WrongWork(meta.run_id.clone()));
    }
    full.context.items.reserve_exact(item_count);
    full.receipts.reserve_exact(receipt_count);
    let mut boundary = None;
    for delta in deltas.into_iter().rev() {
        full.seq = delta.seq;
        let append = delta.apply_ledger(&mut full.file_change_ledger);
        if full.step.checked_add(1) != Some(append.step)
            || append.tool_calls_count
                != full.tool_calls_count.saturating_add(append.receipts.len())
            || append.receipts.iter().any(|r| r.run_id != full.run_id)
            || !append.items.iter().all(is_visible)
        {
            return Err(StoreError::WrongWork(meta.run_id.clone()));
        }
        if let Some(plan) = append.goal_plan {
            full.goal_plan = Some(plan);
        }
        full.context.items.extend(append.items);
        boundary = append.compacted_through;
        if boundary.is_some_and(|end| end > full.context.items.len()) {
            return Err(StoreError::WrongWork(meta.run_id.clone()));
        }
        full.receipts.extend(append.receipts);
        for iid in append.consumed_injection_ids {
            if !full.consumed_injection_ids.contains(&iid) {
                full.consumed_injection_ids.push(iid);
            }
        }
        full.usage = append.usage;
        full.tool_calls_count = append.tool_calls_count;
        full.step = append.step;
        full.workspace_fingerprint = append.workspace_fingerprint;
        full.saved_at_ms = append.saved_at_ms;
    }
    // The base was filtered on deserialization and each append was checked
    // above. A boundary that did not advance needs no new summary.
    if full
        .context
        .compaction
        .as_ref()
        .map(|v| v.compacted_through_idx)
        != boundary
    {
        full.context = ContextSnapshot::from_visible(full.context.items, boundary, None);
    }
    Ok(full)
}

pub(super) fn decode<T: DeserializeOwned>(
    meta: &CheckpointMeta,
    raw: &str,
) -> Result<T, StoreError> {
    // Generic callers also support arbitrary payloads that have no kind.
    if raw.starts_with('{')
        && serde_json::from_str::<Kind<'_>>(raw)
            .is_ok_and(|kind| kind.checkpoint_kind == Some("standard_delta"))
    {
        let full = restore(meta, raw)?;
        return Ok(serde_json::from_slice(&serde_json::to_vec(&full)?)?);
    }
    Ok(serde_json::from_str(raw)?)
}
