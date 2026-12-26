//! Read-only Chat projection. Never materialize model history, private
//! reasoning, tool arguments, commands, raw outputs or file diffs.
use super::*;
use std::collections::BTreeMap;

#[derive(Deserialize, Serialize)]
pub struct WorkToolReceipt {
    #[serde(skip_serializing)]
    run_id: String,
    pub receipt_id: String,
    worker_id: String,
    call_id: String,
    tool_name: String,
    success: bool,
    exit_code: Option<i32>,
    output_sha256: String,
    recorded_at_ms: u64,
}

pub struct WorkEvidence {
    pub meta: CheckpointMeta,
    pub receipts: Vec<WorkToolReceipt>,
    pub tool_calls_count: Option<usize>,
    pub touched_files: Vec<String>,
    pub remaining_gaps: Vec<String>,
    pub workspace_review_required: bool,
}

#[derive(Deserialize)]
struct Report {
    remaining_gaps: Vec<String>,
}

#[derive(Deserialize)]
struct Specialist {
    gaps: Vec<String>,
}

#[derive(Deserialize)]
struct ReceiptAppend {
    receipts: Vec<WorkToolReceipt>,
    step: usize,
    tool_calls_count: usize,
}

#[derive(Deserialize)]
struct Projection {
    run_id: String,
    checkpoint_kind: Option<String>,
    seq: Option<u64>,
    checkpoint_seq: Option<u64>,
    step: Option<usize>,
    tool_calls_count: Option<usize>,
    accumulated_tool_calls: Option<usize>,
    #[serde(default)]
    receipts: Vec<WorkToolReceipt>,
    #[serde(default)]
    runtime_receipts: BTreeMap<String, WorkToolReceipt>,
    #[serde(default)]
    reports: Vec<Report>,
    boost: Option<Specialist>,
    #[serde(default)]
    workspace_review_required: bool,
    #[serde(default)]
    file_change_ledger: WorkFileChangeLedger,
}

impl CheckpointStore {
    /// Open without creating a directory, including when a newly queued Work
    /// has no first checkpoint yet. Follow the same digest chain as resume.
    pub fn read_work_evidence(root_dir: PathBuf, run_id: &str) -> Result<WorkEvidence, StoreError> {
        let meta = Self { root_dir }.latest_meta(run_id)?;
        let bytes = fs::read(&meta.path)?;
        let envelope = verified_envelope(&bytes, Some(&meta))?;
        let raw = envelope.payload.get();
        let mut deltas = Vec::new();
        let (base, mut view) = if serde_json::from_str::<standard::Kind<'_>>(raw)?.checkpoint_kind
            == Some("standard_delta")
        {
            StandardDelta::<ReceiptAppend>::read_chain(
                &meta,
                raw,
                |delta| deltas.push(delta),
                |raw| serde_json::from_str::<Projection>(raw),
            )?
        } else {
            (meta.clone(), serde_json::from_str(raw)?)
        };
        let wrong = || StoreError::WrongWork(run_id.to_owned());
        let seq = match (
            view.checkpoint_kind.as_deref(),
            view.seq,
            view.checkpoint_seq,
        ) {
            (Some("standard"), Some(seq), None) if view.runtime_receipts.is_empty() => seq,
            (None, None, Some(seq)) if view.receipts.is_empty() => seq,
            _ => return Err(wrong()),
        };
        check_work_identity(&base, &view.run_id, seq, &view.file_change_ledger)?;
        for delta in deltas.into_iter().rev() {
            let append = delta.apply_ledger(&mut view.file_change_ledger);
            if view.step.and_then(|step| step.checked_add(1)) != Some(append.step)
                || view
                    .tool_calls_count
                    .and_then(|n| n.checked_add(append.receipts.len()))
                    != Some(append.tool_calls_count)
            {
                return Err(wrong());
            }
            view.step = Some(append.step);
            view.tool_calls_count = Some(append.tool_calls_count);
            view.receipts.extend(append.receipts);
        }
        for (id, receipt) in view.runtime_receipts {
            if id != receipt.receipt_id {
                return Err(wrong());
            }
            view.receipts.push(receipt);
        }
        if view.receipts.iter().any(|r| r.run_id != run_id) {
            return Err(wrong());
        }
        Ok(WorkEvidence {
            meta,
            receipts: view.receipts,
            tool_calls_count: view.tool_calls_count.or(view.accumulated_tool_calls),
            touched_files: view.file_change_ledger.entries.into_keys().collect(),
            remaining_gaps: match view.boost {
                Some(specialist) => specialist.gaps,
                None => view
                    .reports
                    .into_iter()
                    .flat_map(|r| r.remaining_gaps)
                    .collect(),
            },
            workspace_review_required: view.workspace_review_required,
        })
    }
}
