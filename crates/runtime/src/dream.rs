use std::collections::BTreeMap;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;

use openo1_core::ModelRequest;
use openo1_protocol::ContentItem;
use openo1_protocol::EventMsg;
use openo1_protocol::EventScope;
use openo1_protocol::ImageDetail;
use openo1_protocol::ResponseItem;
use openo1_protocol::Role;
use openo1_protocol::approx_token_count;
use openo1_protocol::take_bytes_at_char_boundary;
use openo1_storage::AppendThinkingEntry;
use openo1_storage::Chat;
use openo1_storage::ChatNode;
use openo1_storage::CreateMemory;
use openo1_storage::CreateThinkingThread;
use openo1_storage::DreamConfig;
use openo1_storage::DreamRun;
use openo1_storage::DreamRunStatus;
use openo1_storage::DreamState;
use openo1_storage::DreamTriggerKind;
use openo1_storage::FinishDreamRun;
use openo1_storage::MemoryLayer;
use openo1_storage::MemoryStatus;
use openo1_storage::Storage;
use openo1_storage::StorageError;
use openo1_storage::ThinkingThreadStatus;
use openo1_storage::UpdateMemoryPatch;
use openo1_storage::UpdateThinkingThread;
use openo1_storage::UpsertMemoryMeshEdge;
use openo1_storage::WriteActor;
use serde::Deserialize;
use serde_json::Value;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::error::RuntimeError;
use crate::error::RuntimeResult;
use crate::event_bus::EventBus;
use crate::event_bus::now_epoch_ms;
use crate::lifecycle::{RuntimeLifecycle, TaskPermit};
use crate::model_pool::ModelPool;
use crate::model_pool::ROLE_DREAM;
use crate::model_pool::ROLE_VISION;

const MS_PER_DAY: u64 = 86_400_000;
const MS_PER_HOUR: u64 = 3_600_000;
const MAX_PENDING_NODES_PER_RUN: usize = 120;
const MAX_IMAGES_PER_RUN: usize = 6;
const SCHEDULER_POLL_INTERVAL: Duration = Duration::from_secs(60);

struct ActiveDreamRun {
    lock_id: u64,
    cancel: CancellationToken,
}

/// Background Dream Consolidation Engine (Decision B = B1 Default, PRD §4.3).
///
/// Responsibilities:
/// - Idle auto-trigger (>= 10 min idle & >= 4 undigested active-branch turns) + nightly window + manual trigger/cancel.
/// - Machine-wide single-flight mutual exclusion (in-memory + SQLite `dream_runs`).
/// - Hard daily token budget cap (default 100,000 tokens).
/// - Strictly consumes `chat_nodes.dream_state = 'pending'` on visible active branches and marks
///   `digested` atomically only after consolidation succeeds.
/// - Enforces user sovereignty via `WriteActor::Dream` (`WHERE id = ? AND version = ? AND user_locked = 0`
///   and `title_locked = 0`); NEVER touches `L-A1`/`L-A2` and NEVER emits intrusive morning briefings.
pub struct DreamEngine {
    lifecycle: Arc<RuntimeLifecycle>,
    storage: Storage,
    model_pool: Arc<ModelPool>,
    event_bus: Arc<EventBus>,
    next_lock_id: AtomicU64,
    active_run: StdMutex<Option<ActiveDreamRun>>,
    last_user_activity_ms: AtomicU64,
    last_nightly_day_index: AtomicU64,
}

impl DreamEngine {
    pub fn new(
        storage: Storage,
        model_pool: Arc<ModelPool>,
        event_bus: Arc<EventBus>,
    ) -> Arc<Self> {
        Self::with_lifecycle(storage, model_pool, event_bus, RuntimeLifecycle::new())
    }

    pub(crate) fn with_lifecycle(
        storage: Storage,
        model_pool: Arc<ModelPool>,
        event_bus: Arc<EventBus>,
        lifecycle: Arc<RuntimeLifecycle>,
    ) -> Arc<Self> {
        Arc::new(Self {
            lifecycle,
            storage,
            model_pool,
            event_bus,
            next_lock_id: AtomicU64::new(1),
            active_run: StdMutex::new(None),
            last_user_activity_ms: AtomicU64::new(now_epoch_ms()),
            last_nightly_day_index: AtomicU64::new(0),
        })
    }

    /// Cleans up any orphaned `running` `dream_runs` left behind by a prior ungraceful daemon exit.
    pub async fn recover_stale_runs(&self) -> RuntimeResult<usize> {
        let runs = self.storage.memory().list_dream_runs(16).await?;
        let mut recovered = 0usize;
        for run in runs {
            if run.status == DreamRunStatus::Running {
                let _ = self
                    .storage
                    .memory()
                    .finish_dream_run(
                        &run.id,
                        FinishDreamRun {
                            status: Some(DreamRunStatus::Cancelled),
                            error_message: Some(
                                "Recovered orphaned Dream run after daemon restart".to_string(),
                            ),
                            ..Default::default()
                        },
                    )
                    .await;
                recovered += 1;
            }
        }
        Ok(recovered)
    }

    pub fn note_user_activity(&self) {
        self.last_user_activity_ms
            .store(now_epoch_ms(), Ordering::Relaxed);
    }

    pub fn is_running(&self) -> bool {
        self.active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    pub async fn get_config(&self) -> RuntimeResult<DreamConfig> {
        Ok(self.storage.memory().get_dream_config().await?)
    }

    pub async fn put_config(&self, cfg: DreamConfig) -> RuntimeResult<DreamConfig> {
        Ok(self.storage.memory().put_dream_config(cfg).await?)
    }

    pub async fn list_runs(&self, limit: usize) -> RuntimeResult<Vec<DreamRun>> {
        Ok(self.storage.memory().list_dream_runs(limit).await?)
    }

    /// Cancels an in-flight Dream run if one is active.
    pub fn cancel(&self) -> bool {
        let guard = self
            .active_run
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(ref active) = *guard {
            active.cancel.cancel();
            true
        } else {
            false
        }
    }

    /// Spawns the silent background idle + nightly Dream scheduler loop (B1 default).
    pub fn spawn_scheduler(
        self: &Arc<Self>,
        shutdown: CancellationToken,
    ) -> tokio::task::JoinHandle<()> {
        let Ok(permit) = self.lifecycle.admit() else {
            return tokio::spawn(async {});
        };
        let stop = self.lifecycle.child_token();
        let engine = Arc::clone(self);
        tokio::spawn(async move {
            let _permit = permit;
            let mut interval = tokio::time::interval(SCHEDULER_POLL_INTERVAL);
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            // Skip immediate tick at t=0 so startup remains calm.
            interval.tick().await;

            loop {
                tokio::select! {
                    biased;
                    () = stop.cancelled() => break,
                    () = shutdown.cancelled() => {
                        engine.cancel();
                        break;
                    }
                    _ = interval.tick() => {
                        tokio::select! {
                            biased;
                            () = stop.cancelled() => break,
                            () = shutdown.cancelled() => {
                                engine.cancel();
                                break;
                            }
                            () = engine.evaluate_scheduled_triggers() => {}
                        }
                    }
                }
            }
        })
    }

    async fn evaluate_scheduled_triggers(self: &Arc<Self>) {
        if self.is_running() {
            return;
        }
        let Ok(cfg) = self.storage.memory().get_dream_config().await else {
            return;
        };
        if !cfg.enabled {
            return;
        }

        let now = now_epoch_ms();
        let pending_turns = self
            .storage
            .chats()
            .count_pending_dream_turns()
            .await
            .unwrap_or(0);

        // 1. Idle auto-trigger: idle >= idle_minutes AND pending turns >= min_pending_turns.
        if cfg.idle_auto_enabled {
            let last_act = self.last_user_activity_ms.load(Ordering::Relaxed);
            let idle_threshold_ms = u64::from(cfg.idle_minutes).saturating_mul(60_000);
            if now.saturating_sub(last_act) >= idle_threshold_ms
                && pending_turns >= u64::from(cfg.min_pending_turns)
            {
                let _ = self.trigger(DreamTriggerKind::Idle).await;
                return;
            }
        }

        // 2. Nightly window trigger (at most once per UTC day during [start_hour, end_hour)).
        if cfg.nightly_window_enabled {
            let day_index = now / MS_PER_DAY;
            let hour_utc = ((now % MS_PER_DAY) / MS_PER_HOUR) as u8;
            let in_window =
                is_hour_in_window(hour_utc, cfg.nightly_start_hour, cfg.nightly_end_hour);
            if in_window && self.last_nightly_day_index.load(Ordering::Relaxed) < day_index {
                let has_images = if cfg.image_captioning_enabled {
                    self.storage
                        .settings()
                        .list_uncaptioned_image_artifacts(1)
                        .await
                        .map(|v| !v.is_empty())
                        .unwrap_or(false)
                } else {
                    false
                };
                if (pending_turns > 0 || has_images)
                    && let Ok(run) = self.trigger(DreamTriggerKind::Nightly).await
                    && matches!(
                        run.status,
                        DreamRunStatus::Completed | DreamRunStatus::BudgetCapped
                    )
                {
                    self.last_nightly_day_index
                        .store(day_index, Ordering::Relaxed);
                }
            }
        }
    }

    /// Executes a single-flight Dream consolidation run (manual, idle, or nightly).
    /// Returns the finished `DreamRun` summary (or `409 Conflict` if a Dream run is already active).
    pub async fn trigger(self: &Arc<Self>, trigger: DreamTriggerKind) -> RuntimeResult<DreamRun> {
        let permit = self.lifecycle.admit()?;
        // Acquire in-memory single-flight lock BEFORE creating any SQLite `dream_runs` row
        // so concurrent triggers never leak spurious cancelled audit records.
        let lock_id = self.next_lock_id.fetch_add(1, Ordering::Relaxed);
        let cancel = self.lifecycle.child_token();
        let acquired = {
            let mut guard = self
                .active_run
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.is_some() {
                false
            } else {
                *guard = Some(ActiveDreamRun {
                    lock_id,
                    cancel: cancel.clone(),
                });
                true
            }
        };
        if !acquired {
            return Err(RuntimeError::conflict(
                "dream_already_running",
                "dream_run",
                "active",
                "a Dream consolidation run is already in progress",
                Value::Null,
            ));
        }

        // Once SQLite has accepted the INSERT, dropping its receiver cannot
        // retract the write. Always receive the ID and persist a terminal row,
        // even if the initiating HTTP request or scheduler disappears.
        let _cancel_on_drop = cancel.clone().drop_guard();
        let engine = Arc::clone(self);
        tokio::spawn(async move { engine.run_admitted(trigger, lock_id, cancel, permit).await })
            .await
            .map_err(|err| RuntimeError::Internal(format!("Dream task failed: {err}")))?
    }

    async fn run_admitted(
        self: &Arc<Self>,
        trigger: DreamTriggerKind,
        lock_id: u64,
        cancel: CancellationToken,
        permit: TaskPermit,
    ) -> RuntimeResult<DreamRun> {
        // RAII guard clears `active_run` AND closes any started SQLite `dream_runs` row
        // if this future is dropped/cancelled/panicked before `finish_dream_run` completes.
        struct ActiveRunGuard {
            permit: TaskPermit,
            engine: Arc<DreamEngine>,
            lock_id: u64,
            db_run_id: Option<String>,
            db_finished: bool,
        }
        impl Drop for ActiveRunGuard {
            fn drop(&mut self) {
                {
                    let mut guard = self
                        .engine
                        .active_run
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if guard.as_ref().is_some_and(|a| a.lock_id == self.lock_id) {
                        *guard = None;
                    }
                }
                if !self.db_finished
                    && let Some(run_id) = self.db_run_id.take()
                    && let Ok(handle) = tokio::runtime::Handle::try_current()
                {
                    let storage = self.engine.storage.clone();
                    let cleanup = self.permit.clone();
                    handle.spawn(async move {
                        let _permit = cleanup;
                        let _ = storage
                            .memory()
                            .finish_dream_run(
                                &run_id,
                                FinishDreamRun {
                                    status: Some(DreamRunStatus::Cancelled),
                                    error_message: Some(
                                        "Dream run aborted before completion".to_string(),
                                    ),
                                    ..Default::default()
                                },
                            )
                            .await;
                    });
                }
            }
        }
        let mut active_guard = ActiveRunGuard {
            permit,
            engine: Arc::clone(self),
            lock_id,
            db_run_id: None,
            db_finished: false,
        };

        let cfg = self.storage.memory().get_dream_config().await?;
        let run = self.storage.memory().start_dream_run(trigger).await?;
        let run_id = run.id.clone();
        active_guard.db_run_id = Some(run_id.clone());

        self.emit_lifecycle(
            &run_id,
            "running",
            Some(format!("trigger={}", trigger.as_str())),
        )
        .await;

        let summary = self.execute_run(&run_id, &cfg, cancel).await;
        let final_status = summary.status.unwrap_or(DreamRunStatus::Completed);
        let finished = self
            .storage
            .memory()
            .finish_dream_run(&run_id, summary)
            .await?;
        active_guard.db_finished = true;

        let status_summary = format!(
            "digested={} mem_created={} mem_updated={} edges={} threads={} titles={} images={} tokens={}",
            finished.nodes_digested,
            finished.memories_created,
            finished.memories_updated,
            finished.edges_created,
            finished.threads_updated,
            finished.titles_updated,
            finished.images_captioned,
            finished.tokens_used,
        );
        self.emit_lifecycle(&run_id, final_status.as_str(), Some(status_summary))
            .await;

        Ok(finished)
    }

    async fn execute_run(
        &self,
        run_id: &str,
        cfg: &DreamConfig,
        cancel: CancellationToken,
    ) -> FinishDreamRun {
        let mut summary = FinishDreamRun::default();
        if cancel.is_cancelled() {
            summary.status = Some(DreamRunStatus::Cancelled);
            return summary;
        }

        // 1. Daily token budget hard cap check.
        let now = now_epoch_ms();
        let day_start_ms = (now / MS_PER_DAY) * MS_PER_DAY;
        let used_today = self
            .storage
            .memory()
            .dream_tokens_used_since(day_start_ms)
            .await
            .unwrap_or(0);
        if cfg.daily_token_budget > 0 && used_today >= cfg.daily_token_budget {
            summary.status = Some(DreamRunStatus::BudgetCapped);
            summary.changes.push(json!({
                "kind": "budget_capped",
                "used_today": used_today,
                "daily_token_budget": cfg.daily_token_budget,
            }));
            return summary;
        }
        let mut remaining_budget = if cfg.daily_token_budget == 0 {
            u64::MAX
        } else {
            cfg.daily_token_budget.saturating_sub(used_today)
        };

        // 2. Fetch undigested active-branch visible chat nodes.
        let pending_nodes = match self
            .storage
            .chats()
            .list_pending_dream_nodes(MAX_PENDING_NODES_PER_RUN)
            .await
        {
            Ok(nodes) => nodes,
            Err(err) => {
                summary.status = Some(DreamRunStatus::Failed);
                summary.error_message = Some(format!("failed loading pending dream nodes: {err}"));
                return summary;
            }
        };

        if !pending_nodes.is_empty() {
            if cancel.is_cancelled() {
                summary.status = Some(DreamRunStatus::Cancelled);
                return summary;
            }

            let resolved = match self.model_pool.resolve_role(ROLE_DREAM).await {
                Ok(model) => model,
                Err(RuntimeError::ProviderNotConfigured(msg)) => {
                    // Do NOT mark nodes digested without a model; complete cleanly with note.
                    summary.status = Some(DreamRunStatus::Completed);
                    summary.changes.push(json!({
                        "kind": "skipped_no_provider",
                        "reason": msg,
                    }));
                    return summary;
                }
                Err(err) => {
                    summary.status = Some(DreamRunStatus::Failed);
                    summary.error_message = Some(err.to_string());
                    return summary;
                }
            };

            let prompt_payload = match self.build_consolidation_prompt(&pending_nodes).await {
                Ok(text) => text,
                Err(err) => {
                    summary.status = Some(DreamRunStatus::Failed);
                    summary.error_message = Some(format!("failed assembling Dream prompt: {err}"));
                    return summary;
                }
            };

            let est_input_tokens = u64::try_from(
                approx_token_count(DREAM_SYSTEM_PROMPT)
                    .saturating_add(approx_token_count(&prompt_payload)),
            )
            .unwrap_or(u64::MAX);
            const MIN_CONSOLIDATION_OUTPUT_TOKENS: u64 = 256;
            if cfg.daily_token_budget > 0
                && est_input_tokens.saturating_add(MIN_CONSOLIDATION_OUTPUT_TOKENS)
                    > remaining_budget
            {
                summary.status = Some(DreamRunStatus::BudgetCapped);
                summary.changes.push(json!({
                    "kind": "budget_capped_precheck",
                    "estimated_input_tokens": est_input_tokens,
                    "remaining_budget": remaining_budget,
                    "daily_token_budget": cfg.daily_token_budget,
                }));
                return summary;
            }

            let available_output_tokens = if cfg.daily_token_budget == 0 {
                4_096
            } else {
                remaining_budget.saturating_sub(est_input_tokens).min(4_096)
            };
            let max_out = resolved
                .max_output_tokens
                .unwrap_or(2_048)
                .min(u32::try_from(available_output_tokens).unwrap_or(4_096))
                .max(1);

            let mut req = ModelRequest::new(
                resolved.model.clone(),
                DREAM_SYSTEM_PROMPT,
                vec![ResponseItem::message(Role::User, prompt_payload)],
                Vec::new(),
            );
            req.parallel_tool_calls = false;
            req.max_output_tokens = Some(max_out);
            req.temperature = resolved.temperature.or(Some(0.2));

            let response = match resolved.client.generate(req, None, cancel.clone()).await {
                Ok(resp) => resp,
                Err(openo1_core::ModelError::Cancelled) => {
                    summary.status = Some(DreamRunStatus::Cancelled);
                    return summary;
                }
                Err(err) => {
                    summary.status = Some(DreamRunStatus::Failed);
                    summary.error_message = Some(format!("Dream model call failed: {err}"));
                    return summary;
                }
            };

            let spent = if response.usage.total_tokens > 0 {
                response.usage.total_tokens
            } else {
                response
                    .usage
                    .input_tokens
                    .saturating_add(response.usage.output_tokens)
            };
            summary.tokens_used = summary.tokens_used.saturating_add(spent);
            remaining_budget = remaining_budget.saturating_sub(spent);

            let raw_text = response
                .items
                .iter()
                .filter_map(ResponseItem::message_text)
                .collect::<Vec<_>>()
                .join("\n");

            let Some(plan) = parse_dream_plan(&raw_text) else {
                // Keep nodes `pending` on malformed model output so consolidation can retry cleanly.
                summary.status = Some(DreamRunStatus::Failed);
                summary.error_message = Some(format!(
                    "Dream model output for run '{run_id}' was not valid JSON; left nodes pending"
                ));
                return summary;
            };
            self.apply_consolidation_plan(plan, &mut summary).await;

            // Atomically mark consumed nodes as `digested`.
            let node_ids: Vec<String> = pending_nodes.iter().map(|n| n.id.clone()).collect();
            match self
                .storage
                .chats()
                .mark_nodes_dream_state(node_ids, DreamState::Digested)
                .await
            {
                Ok(count) => {
                    summary.nodes_digested = u64::try_from(count).unwrap_or(0);
                }
                Err(err) => {
                    summary.status = Some(DreamRunStatus::Failed);
                    summary.error_message =
                        Some(format!("failed marking dream nodes digested: {err}"));
                    return summary;
                }
            }
        }

        // 3. Optional silent vision captioning & perceptual fingerprint pass for uncaptioned images.
        if cfg.image_captioning_enabled && remaining_budget >= 512 && !cancel.is_cancelled() {
            self.run_image_caption_pass(&mut summary, &mut remaining_budget, cancel.clone())
                .await;
        }

        if cancel.is_cancelled() {
            summary.status = Some(DreamRunStatus::Cancelled);
        } else if cfg.daily_token_budget > 0 && remaining_budget == 0 {
            summary.status = Some(DreamRunStatus::BudgetCapped);
        } else {
            summary.status = Some(DreamRunStatus::Completed);
        }
        summary
    }

    async fn build_consolidation_prompt(
        &self,
        pending_nodes: &[ChatNode],
    ) -> RuntimeResult<String> {
        let lp1 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP1), Some(MemoryStatus::Active))
            .await?;
        let lp2 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP2), Some(MemoryStatus::Active))
            .await?;
        let lp3 = self
            .storage
            .memory()
            .list_memories(Some(MemoryLayer::LP3), Some(MemoryStatus::Active))
            .await?;
        let threads = self
            .storage
            .memory()
            .list_thinking_threads(Some(ThinkingThreadStatus::Active))
            .await?;

        let mut by_chat: BTreeMap<String, Vec<&ChatNode>> = BTreeMap::new();
        for node in pending_nodes {
            by_chat.entry(node.chat_id.clone()).or_default().push(node);
        }

        let mut chats_info: HashMap<String, Chat> = HashMap::new();
        for chat_id in by_chat.keys() {
            if let Ok(Some(chat)) = self.storage.chats().get_chat(chat_id).await {
                chats_info.insert(chat_id.clone(), chat);
            }
        }

        let mut out = String::with_capacity(4096);
        out.push_str("## Existing Passive Memories (only unlocked items may be updated)\n");
        for (label, list) in [("L-P3", &lp3), ("L-P2", &lp2), ("L-P1", &lp1)] {
            out.push_str(&format!("### {label}\n"));
            if list.is_empty() {
                out.push_str("(none)\n");
            }
            for m in list {
                out.push_str(&format!(
                    "- id={} version={} locked={} anchor=[{}] title=\"{}\" summary=\"{}\"\n",
                    m.id,
                    m.version,
                    m.user_locked,
                    m.anchor_handle,
                    take_bytes_at_char_boundary(&m.title, 80),
                    take_bytes_at_char_boundary(&m.summary_text, 240),
                ));
            }
        }

        out.push_str("\n## Existing Thinking Threads\n");
        if threads.is_empty() {
            out.push_str("(none)\n");
        }
        for th in &threads {
            out.push_str(&format!(
                "- id={} version={} locked={} topic=\"{}\" summary=\"{}\"\n",
                th.id,
                th.version,
                th.user_locked,
                take_bytes_at_char_boundary(&th.topic, 80),
                take_bytes_at_char_boundary(&th.summary_line, 200),
            ));
        }

        out.push_str("\n## New Pending Active-Branch Chat Turns\n");
        for (chat_id, nodes) in &by_chat {
            let (title, locked) = chats_info
                .get(chat_id)
                .map(|c| (c.title.as_str(), c.title_locked))
                .unwrap_or(("Untitled", true));
            out.push_str(&format!(
                "### Chat id={chat_id} title=\"{}\" title_locked={locked}\n",
                take_bytes_at_char_boundary(title, 80)
            ));
            for n in nodes {
                let text = take_bytes_at_char_boundary(&n.content_text, 600);
                out.push_str(&format!(
                    "- [node={} role={} ts={}] {}\n",
                    n.id,
                    n.role.as_str(),
                    n.created_at_ms,
                    text.replace('\n', " "),
                ));
            }
        }

        Ok(out)
    }

    async fn apply_consolidation_plan(
        &self,
        plan: DreamConsolidationPlan,
        summary: &mut FinishDreamRun,
    ) {
        // 1. Passive memory updates/creations (STRICTLY L-P1 / L-P2 / L-P3 via WriteActor::Dream).
        for op in plan.passive_memories {
            let Some(layer) = MemoryLayer::parse(&op.layer) else {
                continue;
            };
            if !matches!(
                layer,
                MemoryLayer::LP1 | MemoryLayer::LP2 | MemoryLayer::LP3
            ) {
                // Hard sovereignty guard: Dream NEVER mutates L-A1 or L-A2.
                continue;
            }
            let summary_text = op.summary_text.trim().to_string();
            if summary_text.is_empty() {
                continue;
            }

            if op.action == "update"
                && let Some(ref target_id) = op.id
            {
                let expected_version = match op.expected_version {
                    Some(v) => v,
                    None => match self.storage.memory().get_memory(target_id).await {
                        Ok(Some(existing)) => existing.version,
                        _ => continue,
                    },
                };
                let patch = UpdateMemoryPatch {
                    expected_version,
                    title: op.title.filter(|s| !s.trim().is_empty()),
                    summary_text: Some(summary_text),
                    detail_text: op.detail_text,
                    tags: op.tags,
                    user_locked: None,
                    source_chat_id: op.source_chat_id.map(Some),
                    source_node_range: op.source_node_range.map(Some),
                    confidence_bps: op.confidence_bps,
                    salience_bps: op.salience_bps,
                };
                match self
                    .storage
                    .memory()
                    .update_memory_cas(target_id, WriteActor::Dream, patch)
                    .await
                {
                    Ok(updated) => {
                        summary.memories_updated += 1;
                        summary.changes.push(json!({
                            "kind": "memory_updated",
                            "memory_id": updated.id,
                            "layer": updated.layer.as_str(),
                            "version": updated.version,
                        }));
                    }
                    Err(err) => {
                        summary.changes.push(json!({
                            "kind": "memory_update_skipped",
                            "memory_id": target_id,
                            "reason": err.to_string(),
                        }));
                    }
                }
            } else {
                let created = self
                    .storage
                    .memory()
                    .create_memory(
                        WriteActor::Dream,
                        CreateMemory {
                            layer,
                            title: op.title.unwrap_or_default(),
                            summary_text,
                            detail_text: op.detail_text.unwrap_or_default(),
                            tags: op.tags.unwrap_or_default(),
                            user_locked: false,
                            source_chat_id: op.source_chat_id,
                            source_node_range: op.source_node_range,
                            confidence_bps: op.confidence_bps.unwrap_or(8_000),
                            salience_bps: op.salience_bps.unwrap_or(7_000),
                        },
                    )
                    .await;
                if let Ok(entry) = created {
                    summary.memories_created += 1;
                    summary.changes.push(json!({
                        "kind": "memory_created",
                        "memory_id": entry.id,
                        "layer": entry.layer.as_str(),
                        "anchor": entry.anchor_handle,
                    }));
                }
            }
        }

        // 2. Memory Mesh causal edges.
        for edge in plan.mesh_edges {
            if edge.from_id.trim().is_empty() || edge.to_id.trim().is_empty() {
                continue;
            }
            if let Ok(saved) = self
                .storage
                .memory()
                .upsert_mesh_edge(UpsertMemoryMeshEdge {
                    from_kind: edge.from_kind,
                    from_id: edge.from_id,
                    to_kind: edge.to_kind,
                    to_id: edge.to_id,
                    relation_type: edge.relation_type,
                    rationale: edge.rationale,
                    weight_bps: edge.weight_bps.unwrap_or(6_500),
                    created_by: "dream".to_string(),
                })
                .await
            {
                summary.edges_created += 1;
                summary.changes.push(json!({
                    "kind": "mesh_edge_upserted",
                    "edge_id": saved.id,
                }));
            }
        }

        // 3. Multi-topic Thinking Threads incremental updates (honoring `user_locked`).
        for th_op in plan.thinking_threads {
            let thread_id = if let Some(tid) = th_op.thread_id.filter(|s| !s.trim().is_empty()) {
                let existing = self
                    .storage
                    .memory()
                    .list_thinking_threads(None)
                    .await
                    .ok()
                    .and_then(|list| list.into_iter().find(|t| t.id == tid));
                let Some(existing) = existing else {
                    continue;
                };
                if existing.user_locked {
                    summary.changes.push(json!({
                        "kind": "thinking_thread_skipped_locked",
                        "thread_id": tid,
                    }));
                    continue;
                }
                if let Some(new_summary) = th_op.summary_line.filter(|s| !s.trim().is_empty()) {
                    match self
                        .storage
                        .memory()
                        .update_thinking_thread_cas(
                            &tid,
                            WriteActor::Dream,
                            UpdateThinkingThread {
                                expected_version: existing.version,
                                topic: None,
                                summary_line: Some(new_summary),
                                status: None,
                                user_locked: None,
                            },
                        )
                        .await
                    {
                        Ok(_) => {}
                        Err(StorageError::Locked { .. }) => {
                            summary.changes.push(json!({
                                "kind": "thinking_thread_skipped_locked",
                                "thread_id": tid,
                            }));
                            continue;
                        }
                        Err(StorageError::Conflict { .. }) => {
                            let locked_now = self
                                .storage
                                .memory()
                                .list_thinking_threads(None)
                                .await
                                .ok()
                                .and_then(|list| list.into_iter().find(|t| t.id == tid))
                                .is_none_or(|t| t.user_locked);
                            if locked_now {
                                summary.changes.push(json!({
                                    "kind": "thinking_thread_skipped_locked",
                                    "thread_id": tid,
                                }));
                                continue;
                            }
                        }
                        Err(_) => continue,
                    }
                }
                Some(tid)
            } else if let Some(topic) = th_op.topic.filter(|s| !s.trim().is_empty()) {
                match self
                    .storage
                    .memory()
                    .create_thinking_thread(CreateThinkingThread {
                        topic,
                        slug: None,
                        summary_line: th_op.summary_line.unwrap_or_default(),
                        user_locked: false,
                    })
                    .await
                {
                    Ok(created) => Some(created.id),
                    Err(_) => None,
                }
            } else {
                None
            };

            if let Some(tid) = thread_id
                && let Some(delta) = th_op.viewpoint_delta.filter(|s| !s.trim().is_empty())
                && self
                    .storage
                    .memory()
                    .append_thinking_entry(AppendThinkingEntry {
                        thread_id: tid.clone(),
                        occurred_at_ms: None,
                        viewpoint_delta: delta,
                        source_chat_id: th_op.source_chat_id,
                        source_node_id: th_op.source_node_id,
                        anchor_ref: th_op.anchor_ref,
                    })
                    .await
                    .is_ok()
            {
                summary.threads_updated += 1;
                summary.changes.push(json!({
                    "kind": "thinking_thread_updated",
                    "thread_id": tid,
                }));
            }
        }

        // 4. Unlocked Chat title evolution (`WHERE id = ? AND title_locked = 0`).
        for title_op in plan.chat_titles {
            let trimmed = title_op.title.trim();
            if title_op.chat_id.trim().is_empty() || trimmed.is_empty() {
                continue;
            }
            if let Ok(true) = self
                .storage
                .chats()
                .update_chat_title_by_dream(&title_op.chat_id, trimmed)
                .await
            {
                summary.titles_updated += 1;
                summary.changes.push(json!({
                    "kind": "chat_title_updated",
                    "chat_id": title_op.chat_id,
                    "title": trimmed,
                }));
            }
        }
    }

    async fn run_image_caption_pass(
        &self,
        summary: &mut FinishDreamRun,
        remaining_budget: &mut u64,
        cancel: CancellationToken,
    ) {
        let Ok(images) = self
            .storage
            .settings()
            .list_uncaptioned_image_artifacts(MAX_IMAGES_PER_RUN)
            .await
        else {
            return;
        };
        if images.is_empty() {
            return;
        }
        let Ok(vision) = self.model_pool.resolve_role(ROLE_VISION).await else {
            return;
        };
        if !vision.supports_vision {
            return;
        }

        const EST_VISION_INPUT_TOKENS: u64 = 896;
        for img in images {
            if cancel.is_cancelled() || *remaining_budget < EST_VISION_INPUT_TOKENS + 128 {
                break;
            }
            let max_out = u32::try_from(
                remaining_budget
                    .saturating_sub(EST_VISION_INPUT_TOKENS)
                    .min(160),
            )
            .unwrap_or(160)
            .max(1);
            let mut req = ModelRequest::new(
                vision.model.clone(),
                "Provide a concise 1-2 sentence factual visual caption for this image so it can be retrieved later. Output plain text only.",
                vec![ResponseItem::message_with_content(
                    Role::User,
                    vec![
                        ContentItem::text("Describe this image concisely:"),
                        ContentItem::image_artifact(
                            img.artifact_id.clone(),
                            img.mime_type.clone(),
                            img.width,
                            img.height,
                            Some(ImageDetail::Low),
                        ),
                    ],
                )],
                Vec::new(),
            );
            req.parallel_tool_calls = false;
            req.max_output_tokens = Some(max_out);

            if let Ok(resp) = vision.client.generate(req, None, cancel.clone()).await {
                let spent = if resp.usage.total_tokens > 0 {
                    resp.usage.total_tokens
                } else {
                    resp.usage
                        .input_tokens
                        .saturating_add(resp.usage.output_tokens)
                };
                summary.tokens_used = summary.tokens_used.saturating_add(spent);
                *remaining_budget = remaining_budget.saturating_sub(spent);

                let caption = resp
                    .items
                    .iter()
                    .filter_map(ResponseItem::message_text)
                    .collect::<Vec<_>>()
                    .join(" ");
                let trimmed = caption.trim().to_string();
                if !trimmed.is_empty() {
                    let phash = format!("sha16_{}", take_bytes_at_char_boundary(&img.sha256, 16));
                    if self
                        .storage
                        .settings()
                        .update_artifact_vision_metadata(
                            &img.artifact_id,
                            Some(trimmed),
                            Some(phash),
                        )
                        .await
                        .is_ok()
                    {
                        summary.images_captioned += 1;
                    }
                }
            }
        }
    }

    async fn emit_lifecycle(&self, run_id: &str, status: &str, summary: Option<String>) {
        self.event_bus
            .publish(
                EventScope::default(),
                EventMsg::DreamLifecycle {
                    run_id: run_id.to_string(),
                    status: status.to_string(),
                    summary,
                },
            )
            .await;
    }
}

fn is_hour_in_window(hour: u8, start: u8, end: u8) -> bool {
    if start == end {
        return true;
    }
    if start < end {
        hour >= start && hour < end
    } else {
        // Wraps past midnight (e.g. 23..04)
        hour >= start || hour < end
    }
}

#[derive(Debug, Default, Deserialize)]
struct DreamConsolidationPlan {
    #[serde(default)]
    passive_memories: Vec<DreamPassiveMemoryOp>,
    #[serde(default)]
    mesh_edges: Vec<DreamMeshEdgeOp>,
    #[serde(default)]
    thinking_threads: Vec<DreamThinkingThreadOp>,
    #[serde(default)]
    chat_titles: Vec<DreamChatTitleOp>,
}

#[derive(Debug, Deserialize)]
struct DreamPassiveMemoryOp {
    #[serde(default = "default_create")]
    action: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    expected_version: Option<u64>,
    layer: String,
    #[serde(default)]
    title: Option<String>,
    summary_text: String,
    #[serde(default)]
    detail_text: Option<String>,
    #[serde(default)]
    tags: Option<Vec<String>>,
    #[serde(default)]
    source_chat_id: Option<String>,
    #[serde(default)]
    source_node_range: Option<String>,
    #[serde(default)]
    confidence_bps: Option<u16>,
    #[serde(default)]
    salience_bps: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct DreamMeshEdgeOp {
    from_kind: String,
    from_id: String,
    to_kind: String,
    to_id: String,
    relation_type: String,
    rationale: String,
    #[serde(default)]
    weight_bps: Option<u16>,
}

#[derive(Debug, Deserialize)]
struct DreamThinkingThreadOp {
    #[serde(default)]
    thread_id: Option<String>,
    #[serde(default)]
    topic: Option<String>,
    #[serde(default)]
    summary_line: Option<String>,
    #[serde(default)]
    viewpoint_delta: Option<String>,
    #[serde(default)]
    source_chat_id: Option<String>,
    #[serde(default)]
    source_node_id: Option<String>,
    #[serde(default)]
    anchor_ref: Option<String>,
}

#[derive(Debug, Deserialize)]
struct DreamChatTitleOp {
    chat_id: String,
    title: String,
}

fn default_create() -> String {
    "create".to_string()
}

fn parse_dream_plan(raw: &str) -> Option<DreamConsolidationPlan> {
    let trimmed = raw.trim();
    if let Ok(plan) = serde_json::from_str::<DreamConsolidationPlan>(trimmed) {
        return Some(plan);
    }
    // Extract JSON object inside optional markdown code fences or surrounding commentary.
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end <= start {
        return None;
    }
    serde_json::from_str::<DreamConsolidationPlan>(&trimmed[start..=end]).ok()
}

const DREAM_SYSTEM_PROMPT: &str = r#"You are OpenO1's silent background Dream memory consolidation engine.
Analyze the newly digested active-branch chat turns and produce STRICT JSON (no markdown fences, no commentary) with this schema:
{
  "passive_memories": [
    {
      "action": "create" | "update",
      "id": "optional existing memory id for update",
      "expected_version": 1,
      "layer": "L-P1" | "L-P2" | "L-P3",
      "title": "short descriptive title",
      "summary_text": "compact Layer-1 index summary suitable for prefix cache",
      "detail_text": "optional richer details for memory_recall",
      "tags": ["tag1"],
      "source_chat_id": "chat_...",
      "source_node_range": "node_...",
      "confidence_bps": 8000,
      "salience_bps": 7500
    }
  ],
  "mesh_edges": [
    {
      "from_kind": "chat" | "memory" | "chat_node",
      "from_id": "...",
      "to_kind": "chat" | "memory" | "chat_node",
      "to_id": "...",
      "relation_type": "extends" | "motivates" | "contrasts" | "references",
      "rationale": "one-sentence causal reason",
      "weight_bps": 7000
    }
  ],
  "thinking_threads": [
    {
      "thread_id": "optional existing thread id",
      "topic": "topic name if creating new thread",
      "summary_line": "single-line current stance",
      "viewpoint_delta": "concise evolution note for this turn",
      "source_chat_id": "chat_...",
      "source_node_id": "node_..."
    }
  ],
  "chat_titles": [
    { "chat_id": "chat_...", "title": "concise evolved title (<= 32 chars)" }
  ]
}
Rules:
- ONLY output passive layers L-P1 (short-term topics), L-P2 (mid-term pursuits/goals), L-P3 (long-term stable context). NEVER attempt to modify L-A1 or L-A2.
- NEVER modify entries marked locked=true or chats marked title_locked=true.
- Be conservative and high-signal; empty arrays are completely fine when turns contain only trivial chitchat."#;
