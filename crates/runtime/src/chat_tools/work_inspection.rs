//! A Work ID is a lookup key, never proof of access. All three Chat tools
//! re-resolve the visible lineage at invocation time, including continuations.
use super::*;
use openo1_heraclitus::store::{StoreError, WorkEvidence, WorkToolReceipt};
use openo1_heraclitus::{CheckpointBinding, CheckpointStore};
use openo1_protocol::TokenUsage;
use openo1_storage::repo::works::notifications::ChatWorkPreview;
use openo1_storage::{WorkRecord, WorkStatus};
use serde::Serialize;
use std::collections::HashMap;
use std::io::Write;

fn unavailable() -> ToolError {
    ToolError::RespondToModel(
        "No matching Work is available on this Chat branch in the current scope.".into(),
    )
}

fn too_small() -> ToolError {
    ToolError::RespondToModel(
        "The output window is too small to return a Work and its continuation.".into(),
    )
}

fn changed() -> ToolError {
    ToolError::RespondToModel(
        "The Work changed. Restart with the same work_id at start_byte=0 without snapshot.".into(),
    )
}

fn can_wait(status: &str) -> bool {
    matches!(status, "running" | "waiting_approval")
}

// The broker owns approval state. Never turn a historical SQLite status
// into a live request, or let a lingering waiter override a terminal Work.
fn visible_status(status: &str, pending: usize) -> &str {
    if !can_wait(status) {
        status
    } else if pending > 0 {
        WorkStatus::WaitingApproval.as_str()
    } else {
        WorkStatus::Running.as_str()
    }
}

impl ChatWorkScope {
    async fn page(
        &self,
        id: Option<&str>,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ChatWorkPreview>, ToolError> {
        self.storage
            .works()
            .visible_chat_works(
                &self.chat_id,
                &self.branch_id,
                id,
                self.batch.as_deref(),
                offset,
                limit,
            )
            .await
            .map_err(|_| unavailable())
    }

    pub(super) async fn authorize(&self, id: &str) -> Result<ChatWorkPreview, ToolError> {
        self.page(Some(id), 0, 1)
            .await?
            .pop()
            .ok_or_else(unavailable)
    }

    pub(super) async fn inspect(
        &self,
        args: InspectWorkArgs,
        budget: usize,
    ) -> Result<ToolResult, ToolError> {
        let Some(id) = args.work_id.as_deref() else {
            if args.start_byte != 0 || args.snapshot.is_some() {
                return Err(ToolError::RespondToModel(
                    "start_byte and snapshot require a specific work_id.".into(),
                ));
            }
            let limit = args.limit.unwrap_or(32).clamp(1, 100);
            let works = self.page(None, args.offset, limit + 1).await?;
            let counts = self.work_manager.pending_work_counts(
                &self.chat_id,
                works
                    .iter()
                    .take(limit)
                    .filter(|w| can_wait(&w.status))
                    .map(|w| w.id.as_str()),
            );
            let live_phases: HashMap<&str, String> = works
                .iter()
                .take(limit)
                .filter(|w| can_wait(&w.status))
                .filter_map(|w| {
                    self.work_manager
                        .live_metrics(&w.id)
                        .map(|(phase, _)| (w.id.as_str(), phase))
                })
                .collect();
            return list_page(&works, &counts, &live_phases, args.offset, limit, budget);
        };
        if args.offset != 0 || args.limit.is_some() {
            return Err(ToolError::RespondToModel(
                "Use offset and limit for lists. To continue a single Work use start_byte.".into(),
            ));
        }
        let preview = self.authorize(id).await?;
        let work = self
            .work_manager
            .get_work(id)
            .await
            .map_err(|_| unavailable())?;
        if work.id != id || work.parent_chat_id.as_deref() != Some(self.chat_id.as_str()) {
            return Err(unavailable());
        }
        let status = work.status.as_str();
        let permission_revision = work.permission_revision;
        let pending_now = || {
            if can_wait(status) {
                self.work_manager.pending_work_counts(&self.chat_id, [id])[id]
            } else {
                0
            }
        };
        let pending = pending_now();
        let live_steering = self.work_manager.live_steering(id);
        let live_metrics = if can_wait(status) {
            self.work_manager.live_metrics(id)
        } else {
            None
        };
        let root = self.work_manager.work_runtime_dir(id).join("checkpoints");
        let result = tokio::task::spawn_blocking(move || {
            let binding = CheckpointBinding {
                seq: work.checkpoint_seq,
                sha256: work.checkpoint_sha256.clone(),
                rolled_back: Vec::new(),
            };
            let (evidence, evidence_status) =
                match CheckpointStore::read_work_evidence(root, &work.id) {
                    Ok(view) if binding.check_identity(&view.meta).is_ok() => {
                        (Some(view), "verified")
                    }
                    Err(StoreError::NotFound(_))
                        if binding.seq == 0 && binding.sha256.is_none() =>
                    {
                        (None, "not_saved")
                    }
                    _ => (None, "unavailable_or_changed"),
                };
            let detail = WorkDetail::new(
                &work,
                pending,
                preview.report_status.as_deref(),
                live_steering.as_ref(),
                live_metrics.as_ref().map(|(phase, _)| phase.as_str()),
                live_metrics.as_ref().map(|(_, usage)| *usage),
                evidence.as_ref(),
                evidence_status,
            );
            detail_window(&detail, args.start_byte, args.snapshot.as_deref(), budget)
        })
        .await
        .map_err(|_| unavailable())??;
        // Reading and verifying a long checkpoint chain can outlive a branch
        // switch or retraction. Do not release the result after losing access.
        let current = self.authorize(id).await?;
        if current.status != status || current.permission_revision != permission_revision || pending_now() != pending {
            return Err(changed());
        }
        Ok(result)
    }
}

fn list_page(
    works: &[ChatWorkPreview],
    counts: &HashMap<&str, usize>,
    live_phases: &HashMap<&str, String>,
    offset: usize,
    limit: usize,
    budget: usize,
) -> Result<ToolResult, ToolError> {
    let total = works.len();
    let mut content = String::from("{\"works\":[");
    let mut shown = 0;
    for w in works.iter().take(limit) {
        let pending = counts.get(w.id.as_str()).copied().unwrap_or_default();
        let status = visible_status(&w.status, pending);
        let phase = live_phases
            .get(w.id.as_str())
            .map(String::as_str)
            .unwrap_or(w.phase.as_str());
        let mut item = json!({
            "work_id": w.id, "title": w.title, "status": status, "pending_approvals": pending,
            "phase": phase,
            "execution_tier": w.execution_tier, "permission_tier": w.permission_tier,
            "max_permission_tier": w.max_permission_tier, "permission_revision": w.permission_revision,
            "summary": w.summary, "report_status": w.report_status,
        });
        if w.partial {
            item["read_full_with_work_id"] = Value::Bool(true);
        }
        let mut row = item.to_string();
        let capacity = budget.saturating_sub(content.len() + 52);
        if row.len() > capacity && shown == 0 {
            row = json!({
                "work_id": w.id, "status": status, "pending_approvals": pending,
                "read_full_with_work_id": true,
            })
            .to_string();
        }
        if row.len() > capacity {
            break;
        }
        if shown > 0 {
            content.push(',');
        }
        content.push_str(&row);
        shown += 1;
    }
    if total > 0 && shown == 0 {
        return Err(too_small());
    }
    let next = (shown < total).then(|| offset.saturating_add(shown));
    content.push_str("],\"next_offset\":");
    content.push_str(&json!(next).to_string());
    content.push('}');
    Ok(ToolResult::ok_with_metadata(
        content,
        json!({"next_offset":next}),
    ))
}

#[derive(Serialize)]
struct WorkDetail<'a> {
    work_id: &'a str,
    title: &'a str,
    status: &'a str,
    pending_approvals: usize,
    phase: &'a str,
    execution_tier: OrchestrationProfileKind,
    permission_tier: Option<PermissionTier>,
    max_permission_tier: Option<PermissionTier>,
    permission_revision: u64,
    budget_mode: BudgetMode,
    usage: TokenUsage,
    tool_calls_count: Option<u64>,
    report_status: Option<&'a str>,
    steering: Option<&'a Value>,
    workspace_review_required: bool,
    checkpoint_status: &'a str,
    checkpoint_seq: Option<u64>,
    checkpoint_synced: Option<&'a Value>,
    error_message: Option<&'a str>,
    abort_reason: Option<&'a Value>,
    verification: Option<&'a Value>,
    boost_progress: Option<&'a Value>,
    remaining_gaps: Option<Vec<&'a str>>,
    diff_files_count: Option<usize>,
    touched_files: Option<Vec<&'a str>>,
    summary: Option<&'a str>,
    receipt_ids: Option<Vec<&'a str>>,
    receipts: Option<&'a [WorkToolReceipt]>,
}

impl<'a> WorkDetail<'a> {
    fn new(
        work: &'a WorkRecord,
        pending_approvals: usize,
        report_status: Option<&'a str>,
        steering: Option<&'a Value>,
        live_phase: Option<&'a str>,
        live_usage: Option<TokenUsage>,
        evidence: Option<&'a WorkEvidence>,
        checkpoint_status: &'a str,
    ) -> Self {
        let field = |name: &str| work.result.as_ref()?.get(name);
        let strings = |name: &str| {
            Some(
                field(name)?
                    .as_array()?
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>(),
            )
        };
        let touched_files = strings("touched_files")
            .or_else(|| evidence.map(|v| v.touched_files.iter().map(String::as_str).collect()));
        Self {
            work_id: &work.id,
            title: &work.title,
            status: visible_status(work.status.as_str(), pending_approvals),
            pending_approvals,
            phase: live_phase.unwrap_or(&work.phase),
            execution_tier: work.execution_tier,
            permission_tier: work.permission_tier,
            max_permission_tier: work.max_permission_tier,
            permission_revision: work.permission_revision,
            budget_mode: work.budget_mode,
            usage: live_usage.unwrap_or(work.usage),
            tool_calls_count: field("tool_calls_count")
                .and_then(Value::as_u64)
                .or_else(|| evidence.and_then(|v| v.tool_calls_count).map(|n| n as u64)),
            report_status,
            steering: steering.or_else(|| field("steering")),
            workspace_review_required: work.workspace_review_required()
                || evidence.is_some_and(|v| v.workspace_review_required),
            checkpoint_status,
            checkpoint_seq: evidence.map(|v| v.meta.seq),
            checkpoint_synced: field("checkpoint_synced"),
            error_message: work.error_message.as_deref(),
            abort_reason: field("abort_reason"),
            verification: field("verification"),
            boost_progress: field("boost_progress"),
            remaining_gaps: strings("remaining_gaps").or_else(|| {
                evidence.map(|v| v.remaining_gaps.iter().map(String::as_str).collect())
            }),
            diff_files_count: touched_files.as_ref().map(Vec::len),
            touched_files,
            summary: work.summary.as_deref(),
            receipt_ids: strings("receipt_ids").or_else(|| {
                evidence.map(|v| v.receipts.iter().map(|r| r.receipt_id.as_str()).collect())
            }),
            receipts: evidence.map(|v| v.receipts.as_slice()),
        }
    }
}

/// Stream JSON into a single bounded window. The digest covers the entire
/// projection so a later request cannot splice two versions of a live Work.
struct Window {
    hash: openo1_tools::Sha256Hasher,
    start: usize,
    capacity: usize,
    bytes: Vec<u8>,
    total: usize,
}

impl Write for Window {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        self.hash.update(data);
        let skip = self.start.saturating_sub(self.total).min(data.len());
        let keep = (data.len() - skip).min(self.capacity - self.bytes.len());
        self.bytes.extend_from_slice(&data[skip..skip + keep]);
        self.total += data.len();
        Ok(data.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn detail_window(
    detail: &WorkDetail<'_>,
    start: usize,
    expected: Option<&str>,
    budget: usize,
) -> Result<ToolResult, ToolError> {
    let mut window = Window {
        hash: Default::default(),
        start,
        capacity: budget,
        bytes: Vec::new(),
        total: 0,
    };
    serde_json::to_writer(&mut window, detail).map_err(|_| unavailable())?;
    let snapshot = window.hash.finalize_hex();
    if expected.is_some_and(|s| s != snapshot) {
        return Err(changed());
    }
    let invalid = || {
        ToolError::RespondToModel(
            "Invalid start_byte. Use next_byte from the previous inspection.".into(),
        )
    };
    if start >= window.total {
        return Err(invalid());
    }
    let valid = match std::str::from_utf8(&window.bytes) {
        Ok(text) => text,
        Err(err) if err.error_len().is_none() => {
            std::str::from_utf8(&window.bytes[..err.valid_up_to()]).map_err(|_| invalid())?
        }
        Err(_) => return Err(invalid()),
    };
    if start == 0 && window.total <= budget {
        return Ok(ToolResult::ok(valid));
    }
    // Reserve room for two 64-bit indices, a digest and the JSON delimiters.
    let fragment = openo1_protocol::take_bytes_at_char_boundary(valid, budget.saturating_sub(176));
    if fragment.is_empty() {
        return Err(too_small());
    }
    let end = start + fragment.len();
    let next = (end < window.total).then_some(end);
    let cursor = json!({"start_byte": start, "next_byte": next, "snapshot": snapshot});
    Ok(ToolResult::ok_with_metadata(
        format!("{cursor}\n{fragment}"),
        cursor,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::OpenO1Runtime;
    use openo1_core::ApprovalContext;
    use openo1_storage::CreateChat;
    use openo1_storage::repo::works::workspace::{WorkWorkspace, WorkspaceOrigin};
    use openo1_tools::ApprovalRequest;

    #[tokio::test]
    async fn inspect_work_only_counts_live_approvals_on_the_visible_chat_branch()
    -> Result<(), Box<dyn std::error::Error>> {
        let home = tempfile::tempdir()?;
        let runtime = OpenO1Runtime::open_in_dir(home.path()).await?;
        let chat = runtime.create_chat(CreateChat::default()).await?;
        let work = runtime
            .storage()
            .works()
            .create_running_work(
                serde_json::from_value(json!({"parent_chat_id": chat.id, "prompt": "test"}))?,
                WorkWorkspace {
                    permissions: None,
                    project: None,
                    origin: Some(WorkspaceOrigin::Scratch),
                },
                None,
            )
            .await?;
        let mut scope = ChatWorkScope {
            storage: runtime.storage().clone(),
            chat_id: chat.id.clone(),
            branch_id: chat.active_branch_id,
            work_manager: Arc::clone(runtime.work_manager()),
            batch: None,
        };
        let register = |wid: &str, parent: &str| {
            runtime.approval_broker().register_with_context(
                "worker",
                ApprovalRequest {
                    call_id: "private-call".into(),
                    tool_name: "exec_command".into(),
                    reason: "private-reason".into(),
                    summary: "private-command".into(),
                },
                ApprovalContext {
                    work_id: Some(wid.into()),
                    chat_id: Some(parent.into()),
                    capability: None,
                },
            )
        };
        let _other_chat = register(&work.id, "another-chat");
        let _other_work = register("another-work", &chat.id);
        let first = register(&work.id, &chat.id);
        let second = register(&work.id, &chat.id);
        let args = |v| serde_json::from_value::<InspectWorkArgs>(v).unwrap();
        let detail = || args(json!({"work_id": work.id}));
        for (request, budget) in [
            (args(json!({})), 4096),
            (args(json!({})), 200),
            (detail(), 4096),
        ] {
            let out = scope.inspect(request, budget).await?;
            assert!(out.content.len() <= budget);
            for hidden in ["private-", "exec_command", "appr_"] {
                assert!(!out.content.contains(hidden));
            }
            let page: Value = serde_json::from_str(&out.content)?;
            let row = page.get("works").map_or(&page, |rows| &rows[0]);
            assert_eq!(row["status"], "waiting_approval");
            assert_eq!(row["pending_approvals"], 2);
        }
        assert_eq!(
            runtime.get_work(&work.id).await?.status,
            WorkStatus::Running
        );
        let cursor = scope.inspect(detail(), 256).await?.metadata;
        assert!(cursor["snapshot"].is_string());
        drop(first);
        let continuation = args(json!({
            "work_id": work.id, "start_byte": cursor["next_byte"], "snapshot": cursor["snapshot"],
        }));
        assert!(matches!(scope.inspect(continuation, 256).await,
            Err(ToolError::RespondToModel(msg)) if msg.contains("Work changed")));
        drop(second);
        let page: Value = serde_json::from_str(&scope.inspect(detail(), 4096).await?.content)?;
        assert_eq!(page["status"], "running");
        assert_eq!(page["pending_approvals"], 0);
        let _new = register(&work.id, &chat.id);
        scope.batch = Some(vec!["another-work".into()]);
        assert!(scope.inspect(detail(), 4096).await.is_err());
        scope.batch = None;
        scope.branch_id = "another-branch".into();
        assert!(scope.inspect(detail(), 4096).await.is_err());
        let page = scope.inspect(args(json!({})), 4096).await?;
        assert_eq!(
            serde_json::from_str::<Value>(&page.content)?["works"],
            json!([])
        );
        runtime.shutdown().await?;
        Ok(())
    }
}
