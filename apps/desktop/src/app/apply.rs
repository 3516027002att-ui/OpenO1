//! Folding command results into application state.
//!
//! Every function takes the finished `Result` of one endpoint call and mutates
//! state. They run on the UI thread (called from `AppHandle::update`), so they
//! must stay cheap and must not touch Rune.

use crate::api::dto::{
    ApprovalResolution, ApprovalsListResponse, ArtifactUploadResponse, CapabilitiesResponse,
    ChatDeleteResponse, ChatNodeMutationResult, ChatNodeWindow, ChatOutlineResponse, ChatResponse,
    ChatRevertResult, ChatsResponse, DesktopLeaseResponse, DreamCancelResponse,
    DreamConfigEnvelope, DreamConfigResponse, DreamRunsResponse, DreamTriggerResponse,
    HealthResponse, MemoriesResponse, MemoryDeleteResponse, MemoryMeshResponse, MemoryResponse,
    ModelBindingDeleteResponse, ModelBindingsResponse, ModelProviderDeleteResponse,
    ModelProviderResponse, ModelProvidersResponse, NodeReactionsResponse, ProjectDeleteResponse,
    ProjectMemoriesResponse, ProjectMemoryDeleteResponse, ProjectMemoryResponse, ProjectResponse,
    ProjectsResponse, ProviderTestResult, RecallResponse, SendMessageResponse, SettingsResponse,
    ThinkingThreadEntriesResponse, ThinkingThreadsResponse, UndoRevertResult, WorkDetailResponse,
    WorkDiffSummary, WorkInjectResponse, WorkResponse, WorkRollbackOutcome, WorkerControlResponse,
    WorksResponse,
};
use crate::api::error::ApiError;
use crate::app::state::{AppState, ConnPhase, LiveTurn, ToastKind, UiHint};
use crate::features::memory::ThreadPatch;
use crate::features::system::Connected;

fn fail(state: &mut AppState, what: &str, err: &ApiError) {
    if err.is_unauthorized() {
        state.conn.phase = ConnPhase::Unauthorized;
        state.conn.last_error = Some("令牌失效（401），请重启守护进程".into());
    }
    state.toast(ToastKind::Error, format!("{what}：{}", err.user_message()));
}

// ---- connection & system -----------------------------------------------------------

pub fn connect(state: &mut AppState, res: Result<Connected, ApiError>, lease_generation: u64) -> UiHint {
    match res {
        Ok(c) => {
            let previous = state.client.as_ref().or(state.disconnected_client.as_ref());
            if previous.is_none_or(|previous| !previous.same_daemon(&c.client)) {
                state.conn.daemon_generation = state.conn.daemon_generation.wrapping_add(1);
            }
            state.disconnected_client = None;
            state.conn.phase = ConnPhase::Ready;
            state.conn.base_url = Some(c.endpoint.base_url);
            state.conn.daemon_version = Some(c.health.daemon_version.clone());
            state.conn.last_error = None;
            state.conn.latest_seq = c.health.latest_event_seq;
            if state.lease_generation == lease_generation && !state.emergency_stop_pending && !state.reset_pending {
                state.set_lease(c.capabilities.desktop_lease.clone());
            }
            state.health = Some(c.health);
            state.capabilities = Some(c.capabilities);
            state.client = Some(c.client);
            UiHint::Instant
        }
        Err(e) => {
            if let Some(previous) = state.client.take() {
                state.disconnected_client = Some(previous);
            }
            state.conn.phase = if e.is_unauthorized() {
                ConnPhase::Unauthorized
            } else {
                ConnPhase::Offline
            };
            state.conn.last_error = Some(e.user_message());
            UiHint::None
        }
    }
}

pub fn health(state: &mut AppState, res: Result<HealthResponse, ApiError>) -> UiHint {
    match res {
        Ok(h) => {
            state.conn.latest_seq = state.conn.latest_seq.max(h.latest_event_seq);
            state.set_lease(h.desktop_lease.clone());
            state.health = Some(h);
            UiHint::None
        }
        Err(e) => {
            fail(state, "健康检查失败", &e);
            UiHint::None
        }
    }
}

pub fn capabilities(state: &mut AppState, res: Result<CapabilitiesResponse, ApiError>) -> UiHint {
    match res {
        Ok(c) => {
            state.set_lease(c.desktop_lease.clone());
            state.capabilities = Some(c);
            UiHint::None
        }
        Err(e) => {
            fail(state, "能力查询失败", &e);
            UiHint::None
        }
    }
}

pub fn lease(state: &mut AppState, res: Result<DesktopLeaseResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.set_lease(r.lease);
            UiHint::None
        }
        Err(e) => {
            fail(state, "桌面控制权查询失败", &e);
            UiHint::None
        }
    }
}

/// The daemon's answer is presented immediately; no animation gate.
pub fn emergency_stop(state: &mut AppState, res: Result<DesktopLeaseResponse, ApiError>) -> UiHint {
    state.emergency_stop_pending = false;
    match res {
        Ok(r) => {
            state.set_lease(r.lease);
            state.toast(ToastKind::Warning, "急停已生效");
            UiHint::None
        }
        Err(e) => {
            fail(state, "急停提交失败", &e);
            UiHint::None
        }
    }
}

pub fn reset_emergency_stop(
    state: &mut AppState,
    res: Result<DesktopLeaseResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.set_lease(r.lease);
            state.toast(ToastKind::Success, "急停已复位");
            UiHint::None
        }
        Err(e) => {
            fail(state, "急停复位失败", &e);
            UiHint::None
        }
    }
}

// ---- projects & chats --------------------------------------------------------------

pub fn projects(
    state: &mut AppState,
    res: Result<ProjectsResponse, ApiError>,
    select_default: bool,
) -> UiHint {
    match res {
        Ok(r) => {
            state.projects = r.projects;
            if select_default
                && state.nav.project_id.is_none()
                && !state.nav.unassigned_only
                && state.chat.chat_id.is_none()
            {
                state.nav.project_id = state.projects.first().map(|p| p.id.clone());
            }
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "项目加载失败", &e);
            UiHint::None
        }
    }
}

pub fn project_created(state: &mut AppState, res: Result<ProjectResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.projects.retain(|p| p.id != r.project.id);
            state.projects.push(r.project.clone());
            state.nav.project_id = Some(r.project.id);
            state.nav.unassigned_only = false;
            state.toast(ToastKind::Success, "项目已创建");
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "创建项目失败", &e);
            UiHint::None
        }
    }
}

pub fn project_updated(state: &mut AppState, res: Result<ProjectResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if let Some(slot) = state.projects.iter_mut().find(|p| p.id == r.project.id) {
                *slot = r.project;
            }
            state.toast(ToastKind::Success, "项目已更新");
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "更新项目失败", &e);
            UiHint::None
        }
    }
}

pub fn project_deleted(
    state: &mut AppState,
    res: Result<ProjectDeleteResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.projects.retain(|p| p.id != r.id);
            if state.nav.project_id.as_deref() == Some(r.id.as_str()) {
                state.nav.project_id = None;
                state.nav.unassigned_only = false;
                state.chat.select(None, None);
            }
            state.toast(ToastKind::Success, "项目已删除");
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "删除项目失败", &e);
            UiHint::None
        }
    }
}

pub fn project_memories(
    state: &mut AppState,
    res: Result<ProjectMemoriesResponse, ApiError>,
) -> UiHint {
    state.memory.project_memories_loading = false;
    match res {
        Ok(r) => {
            state.memory.project_memories = r.memories;
            state.memory.project_memories_error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.memory.project_memories_error = Some(e.user_message());
            fail(state, "项目记忆加载失败", &e);
            UiHint::None
        }
    }
}

pub fn project_memory_saved(
    state: &mut AppState,
    res: Result<ProjectMemoryResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            let m = r.memory;
            let entries = &mut state.memory.project_memories;
            if let Some(slot) = entries.iter_mut().find(|x| x.chain_id == m.chain_id) {
                if slot.version <= m.version {
                    *slot = m;
                }
            } else {
                entries.push(m);
            }
            state.toast(ToastKind::Success, "项目记忆已保存");
            UiHint::Instant
        }
        Err(e) => {
            if matches!(e.code(), Some("version_conflict" | "cas_conflict")) {
                state.toast(ToastKind::Warning, "项目记忆版本冲突，请刷新后重试");
            } else {
                fail(state, "保存项目记忆失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn project_memory_deleted(
    state: &mut AppState,
    res: Result<ProjectMemoryDeleteResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.project_memories.retain(|m| m.id != r.id);
            state.toast(ToastKind::Success, "项目记忆已删除");
            UiHint::None
        }
        Err(e) => {
            if matches!(e.code(), Some("version_conflict" | "cas_conflict")) {
                state.toast(ToastKind::Warning, "项目记忆版本冲突，请刷新后重试");
            } else {
                fail(state, "删除项目记忆失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn chats(state: &mut AppState, res: Result<ChatsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.chats = r.chats;
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "会话加载失败", &e);
            UiHint::None
        }
    }
}

pub fn chat_created(state: &mut AppState, res: Result<ChatResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.chats.retain(|c| c.id != r.chat.id);
            state.chats.push(r.chat.clone());
            state.chat.select(Some(r.chat.id), Some(r.chat.active_branch_id));
            state.chat.stale = true;
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "创建会话失败", &e);
            UiHint::None
        }
    }
}

pub fn chat_updated(state: &mut AppState, res: Result<ChatResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if let Some(slot) = state.chats.iter_mut().find(|c| c.id == r.chat.id) {
                *slot = r.chat;
            }
            UiHint::None
        }
        Err(e) => {
            fail(state, "更新会话失败", &e);
            UiHint::None
        }
    }
}

pub fn chat_deleted(state: &mut AppState, res: Result<ChatDeleteResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.chats.retain(|c| c.id != r.id);
            if state.chat.chat_id.as_deref() == Some(r.id.as_str()) {
                state.chat.select(None, None);
            }
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "删除会话失败", &e);
            UiHint::None
        }
    }
}

pub fn node_window(
    state: &mut AppState,
    request: &super::window::WindowRequest,
    res: Result<ChatNodeWindow, ApiError>,
) -> UiHint {
    if res.as_ref().is_ok_and(|page| {
        state.chat.chat_id.as_deref() != Some(&page.chat_id)
            || state.chat.branch_id.as_ref().is_some_and(|b| b != &page.branch_id)
    }) {
        return UiHint::None;
    }
    state.chat.loading = false;
    match res.and_then(|page| state.chat.merge_page(request, page)) {
        Ok(()) => {
            // A new SSE event can have marked the window stale during the GET.
            // Only the dispatcher is allowed to consume that invalidation.
            state.chat.error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.chat.error = Some(e.user_message());
            fail(state, "消息窗口加载失败", &e);
            UiHint::None
        }
    }
}

pub fn outline(state: &mut AppState, res: Result<ChatOutlineResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if state.chat.chat_id.as_deref() == Some(r.chat_id.as_str()) {
                state.chat.replace_outline(r.items);
            }
            UiHint::None
        }
        Err(e) => {
            fail(state, "大纲加载失败", &e);
            UiHint::None
        }
    }
}

pub fn tree(state: &mut AppState, res: Result<super::branches::IndexedTree, ApiError>) -> UiHint {
    match res {
        Ok(t) => {
            if state.chat.chat_id.as_deref() == Some(t.chat_id.as_str()) {
                state.chat.replace_tree(t);
            }
            UiHint::None
        }
        Err(e) => {
            fail(state, "会话树加载失败", &e);
            UiHint::None
        }
    }
}

// ---- chat turn & tree mutations ----------------------------------------------------

/// HTTP acceptance can follow SSE output or even a complete, persisted turn.
/// Never append a user node to a history window or replace an existing stream.
pub fn accepted_turn(state: &mut AppState, response: SendMessageResponse, turn_generation: u64) -> UiHint {
    let chat = &mut state.chat;
    chat.stale = true;
    if chat.turn_generation == turn_generation
        && !chat.live.as_ref().is_some_and(|live| live.active || live.turn_id.as_ref() == Some(&response.turn_id))
        && !chat.nodes.iter().any(|node| node.metadata.get("turn_id").and_then(|v| v.as_str()) == Some(response.turn_id.as_str()))
    {
        chat.forget_live();
        chat.live = Some(LiveTurn {
            turn_id: Some(response.turn_id),
            active: true,
            ..Default::default()
        });
    }
    UiHint::Animated
}

pub fn interrupt(
    state: &mut AppState,
    res: Result<crate::api::dto::InterruptChatResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            if r.interrupted {
                state.toast(ToastKind::Info, "已请求中断");
            }
            UiHint::None
        }
        Err(e) => {
            fail(state, "中断失败", &e);
            UiHint::None
        }
    }
}

fn describe_effects(
    mut note: String,
    effects: &crate::api::dto::ChatMutationSideEffects,
    cancelled: usize,
    reverted: usize,
) -> String {
    if !effects.linked_work_ids.is_empty() || !effects.linked_active_work_ids.is_empty() || cancelled > 0 {
        note.push_str(&format!("。关联 {} 个 Work，其中 {} 个尚未结束，本次已取消 {} 个",
            effects.linked_work_ids.len(), effects.linked_active_work_ids.len(), cancelled));
    }
    if !effects.linked_la2_memory_ids.is_empty() || reverted > 0 {
        note.push_str(&format!("。关联 {} 条 L-A2 记忆，本次已撤回 {} 条",
            effects.linked_la2_memory_ids.len(), reverted));
    }
    note
}

pub fn node_mutation(
    state: &mut AppState,
    res: Result<ChatNodeMutationResult, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            if state.chat.chat_id.as_ref() != Some(&r.outcome.node.chat_id) { return UiHint::None; }
            state.toast(ToastKind::Success, describe_effects("已创建新分支".into(),
                &r.outcome.side_effects, r.cancelled_work_ids.len(), r.reverted_memory_ids.len()));
            // Only the event stream and a fresh tree read choose the branch.
            // The HTTP receipt may be older than the active streaming turn.
            state.chat.stale = true;
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "会话树变更失败", &e);
            UiHint::None
        }
    }
}

pub fn revert(state: &mut AppState, res: Result<ChatRevertResult, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.toast(
                ToastKind::Info,
                describe_effects(format!("已撤回 {} 条消息", r.outcome.reverted_count),
                    &r.outcome.side_effects, r.cancelled_work_ids.len(), r.reverted_memory_ids.len()),
            );
            state.chat.stale = true;
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "撤回失败", &e);
            UiHint::None
        }
    }
}

pub fn undo_revert(state: &mut AppState, res: Result<UndoRevertResult, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if state.chat.chat_id.as_ref() != Some(&r.chat_id) { return UiHint::None; }
            state.toast(
                ToastKind::Success,
                format!("已恢复 {} 条节点", r.restored_count),
            );
            state.chat.stale = true;
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "撤销撤回失败", &e);
            UiHint::None
        }
    }
}

pub fn branch_activated(state: &mut AppState, res: Result<ChatResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if state.chat.chat_id.as_ref() != Some(&r.chat.id) { return UiHint::None; }
            state.chat.stale = true;
            UiHint::Animated
        }
        Err(e) => {
            fail(state, "切换分支失败", &e);
            UiHint::None
        }
    }
}

pub fn reactions(state: &mut AppState, res: Result<NodeReactionsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            if state.chat.chat_id.as_ref() != Some(&r.chat_id) { return UiHint::None; }
            if let Some(node) = state.chat.nodes.iter_mut().find(|n| n.id == r.node_id && n.chat_id == r.chat_id) {
                node.reactions = r.reactions;
            }
            UiHint::None
        }
        Err(e) => {
            fail(state, "回应失败", &e);
            UiHint::None
        }
    }
}

// ---- artifacts ---------------------------------------------------------------------

pub fn upload(
    state: &mut AppState,
    draft_id: u64,
    res: Result<ArtifactUploadResponse, ApiError>,
) -> UiHint {
    let Some(slot) = state.pending_attachment(draft_id) else {
        // Removed attachments cannot be resurrected by delayed success or error.
        return UiHint::None;
    };
    slot.uploading = false;
    match res {
        Ok(r) => {
            let meta = r.artifact;
            slot.artifact_id = Some(meta.artifact_id);
            slot.byte_len = meta.byte_len;
            slot.width = meta.width;
            slot.height = meta.height;
            slot.error = None;
        }
        Err(e) => {
            slot.error = Some(e.user_message());
            if state.composer.attachments.iter().any(|draft| draft.draft_id == draft_id) {
                fail(state, "上传失败", &e);
            }
        }
    }
    UiHint::None
}

// ---- works, diff, rollback ---------------------------------------------------------

pub fn works(state: &mut AppState, res: Result<WorksResponse, ApiError>) -> UiHint {
    state.works.loading = false;
    match res {
        Ok(r) => {
            if r.works.iter().any(|w| !state.work_in_scope(w)) {
                return works(state, Err(ApiError::Invalid("Work 列表所属项目或会话不匹配".into())));
            }
            state.works.replace_list(r.works, state.conn.resync_pending.is_some());
            state.works.error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.works.error = Some(e.user_message());
            state.works.refresh.completed(&[], crate::app::state::now_ms());
            fail(state, "Work 列表加载失败", &e);
            UiHint::None
        }
    }
}

pub fn work_detail(state: &mut AppState, res: Result<WorkDetailResponse, ApiError>) -> UiHint {
    state.works.detail_loading = false;
    state.works.detail_failed = true;
    match res {
        Ok(r) if state.works.selected.as_ref() == Some(&r.work.id)
            && state.work_in_scope(&r.work) =>
        {
            state.works.detail_failed = false;
            // Global approvals are owned by the pending queue and its SSE
            // events. A slower detail snapshot cannot resurrect a decision.
            state.upsert_work(r.work);
            UiHint::None
        }
        Ok(_) => UiHint::None,
        Err(e) => {
            fail(state, "Work 详情加载失败", &e);
            UiHint::None
        }
    }
}

pub fn work_updated(state: &mut AppState, res: Result<WorkResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) if state.works.selected.as_ref() == Some(&r.work.id)
            && state.work_in_scope(&r.work) =>
        {
            state.upsert_work(r.work);
            UiHint::None
        }
        Ok(_) => UiHint::None,
        Err(e) => {
            fail(state, "Work 操作失败", &e);
            UiHint::None
        }
    }
}

pub fn work_injected(state: &mut AppState, res: Result<WorkInjectResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) if state.works.selected.as_ref() != Some(&r.work_id) => UiHint::None,
        Ok(r) => {
            state.toast(
                ToastKind::Success,
                if r.accepted {
                    "已注入"
                } else {
                    "注入未被接受"
                },
            );
            UiHint::None
        }
        Err(e) => {
            fail(state, "注入失败", &e);
            UiHint::None
        }
    }
}

pub fn worker_controlled(
    state: &mut AppState,
    res: Result<WorkerControlResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) if state.works.selected.as_ref() != Some(&r.work_id) => UiHint::None,
        Ok(r) => {
            state.toast(
                ToastKind::Success,
                if r.applied {
                    "已应用到 Worker"
                } else {
                    "未应用"
                },
            );
            UiHint::None
        }
        Err(e) => {
            fail(state, "Worker 控制失败", &e);
            UiHint::None
        }
    }
}

pub fn diff(state: &mut AppState, res: Result<WorkDiffSummary, ApiError>) -> UiHint {
    state.works.diff_loading = false;
    state.works.revoke_review();
    match res {
        Ok(d) if state.works.selected.as_ref() != Some(&d.work_id) => {
            state.works.diff_error = Some("Diff 所属 Work 不匹配，请重新加载".into());
            UiHint::Instant
        }
        Ok(d) => {
            state.works.dismiss_conflict();
            state.works.diff_error = None;
            state.works.observe_diff(&d);
            state.works.diff = Some(d);
            UiHint::Instant
        }
        Err(ApiError::ResponseTooLarge { limit }) => {
            state.works.dismiss_conflict();
            state.works.diff = None;
            state.works.refresh.forget_diff();
            let warning = format!(
                "Diff 超过 {} MiB，无法完整审阅。续跑和回滚已停用，其他面板仍可使用。",
                limit / (1024 * 1024)
            );
            state.works.diff_error = Some(warning.clone());
            state.toast(ToastKind::Warning, warning);
            UiHint::Instant
        }
        Err(e) => {
            state.works.diff_error = Some(e.user_message());
            fail(state, "Diff 加载失败", &e);
            UiHint::None
        }
    }
}

/// A CAS conflict is surfaced with its file list; it is never retried or forced
/// automatically.
pub fn rollback(state: &mut AppState, res: Result<WorkRollbackOutcome, ApiError>) -> UiHint {
    let Some(scope) = state.works.submission() else {
        return UiHint::None;
    };
    if let Some(notice) = scope.notice(&res, true) {
        let message = notice.message();
        state.works.remember_notice(&scope, notice);
        state.works.invalidate_rollback_view(message);
        state.toast(ToastKind::Warning, message);
        return UiHint::Instant;
    }
    match res {
        Ok(o) => {
            state.works.revoke_review();
            state.works.finish_rollback(None);
            state.works.refresh.changed();
            state.toast(
                ToastKind::Success,
                format!(
                    "已回滚：恢复 {} 个文件，删除 {} 个，跳过 {} 个",
                    o.restored_files.len(),
                    o.deleted_files.len(),
                    o.skipped_already_clean.len()
                ),
            );
            state.works.last_rollback = Some(o);
            UiHint::Animated
        }
        Err(e) => {
            let conflict = match &e {
                ApiError::Api { status: 409, code, details, .. }
                    if code == "work_rollback_conflict" =>
                {
                    serde::Deserialize::deserialize(details).ok()
                }
                _ => None,
            };
            if state.works.finish_rollback(conflict) {
                state.toast(
                    ToastKind::Warning,
                    "回滚被 CAS 冲突阻止：文件已被其他改动覆盖",
                );
            } else if e.is_conflict() && matches!(e.code(),
                Some("work_checkpoint_changed" | "work_rollback_conflicts_changed" | "work_workspace_review_required"))
            {
                state.works.review_refused(e.code() == Some("work_workspace_review_required"));
                state.toast(ToastKind::Warning, "旧确认已失效，请重新审阅 Diff");
            } else {
                state.works.revoke_review();
                fail(state, "回滚失败", &e);
            }
            UiHint::None
        }
    }
}

// ---- approvals ---------------------------------------------------------------------

pub fn approvals(state: &mut AppState, res: Result<ApprovalsListResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.install_approvals(r);
            UiHint::None
        }
        Err(e) => {
            state.approval_list_failed = true;
            fail(state, "审批队列加载失败", &e);
            UiHint::None
        }
    }
}

pub fn approval_resolved(
    state: &mut AppState,
    res: Result<ApprovalResolution, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.close_approval(&r.approval_id);
            state.resolved_approvals.push(r);
            if state.resolved_approvals.len() > 20 {
                state.resolved_approvals.remove(0);
            }
            UiHint::None
        }
        Err(e) => {
            if e.is_conflict() && e.code() == Some("approval_already_resolved") {
                state.toast(ToastKind::Warning, "该审批已处理或已失效，正在重新核对待审批队列");
            } else if e.is_not_found() && e.code() == Some("not_found") {
                state.toast(ToastKind::Warning, "未找到该审批，正在重新核对待审批队列");
            } else {
                fail(state, "审批处理失败", &e);
            }
            UiHint::None
        }
    }
}

// ---- model pool --------------------------------------------------------------------

pub fn providers(state: &mut AppState, res: Result<ModelProvidersResponse, ApiError>) -> UiHint {
    state.models.loading = false;
    match res {
        Ok(r) => {
            state.models.providers = r.providers;
            state.models.error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.models.error = Some(e.user_message());
            fail(state, "模型供应商加载失败", &e);
            UiHint::None
        }
    }
}

pub fn provider_upsert(
    state: &mut AppState,
    res: Result<ModelProviderResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            let p = r.provider;
            if let Some(slot) = state.models.providers.iter_mut().find(|x| x.id == p.id) {
                *slot = p;
            } else {
                state.models.providers.push(p);
            }
            state.toast(ToastKind::Success, "供应商已保存");
            UiHint::None
        }
        Err(e) => {
            fail(state, "保存供应商失败", &e);
            UiHint::None
        }
    }
}

pub fn provider_deleted(
    state: &mut AppState,
    res: Result<ModelProviderDeleteResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.models.providers.retain(|p| p.id != r.id);
            state.toast(ToastKind::Success, "供应商已删除");
            UiHint::None
        }
        Err(e) => {
            if e.code() == Some("provider_in_use") {
                state.toast(ToastKind::Warning, "该供应商仍被模型绑定引用，无法删除");
            } else {
                fail(state, "删除供应商失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn provider_test(state: &mut AppState, res: Result<ProviderTestResult, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state
                .models
                .test_results
                .insert(r.provider_id.clone(), r.clone());
            state.toast(
                if r.ok {
                    ToastKind::Success
                } else {
                    ToastKind::Warning
                },
                format!("连通性测试：{}", r.message),
            );
            UiHint::None
        }
        Err(e) => {
            fail(state, "连通性测试失败", &e);
            UiHint::None
        }
    }
}

pub fn bindings(state: &mut AppState, res: Result<ModelBindingsResponse, ApiError>) -> UiHint {
    state.models.bindings_ready = res.is_ok();
    match res {
        Ok(r) => {
            state.models.bindings = r.bindings;
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "模型绑定加载失败", &e);
            UiHint::None
        }
    }
}

/// PUT returns only the roles written by this request. Only GET is a snapshot.
pub fn bindings_saved(state: &mut AppState, res: Result<ModelBindingsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            for binding in r.bindings {
                if let Some(slot) = state.models.bindings.iter_mut().find(|b| b.role == binding.role) {
                    *slot = binding;
                } else {
                    state.models.bindings.push(binding);
                }
            }
            state.toast(ToastKind::Success, "角色绑定已保存");
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "保存角色绑定失败", &e);
            UiHint::None
        }
    }
}

pub fn binding_deleted(
    state: &mut AppState,
    res: Result<ModelBindingDeleteResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state.models.bindings.retain(|b| b.role != r.role);
            UiHint::None
        }
        Err(e) => {
            fail(state, "删除绑定失败", &e);
            UiHint::None
        }
    }
}

pub fn settings(state: &mut AppState, res: Result<SettingsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.models.settings = r.settings;
            UiHint::None
        }
        Err(e) => {
            fail(state, "设置读取失败", &e);
            UiHint::None
        }
    }
}

// ---- memory center -----------------------------------------------------------------

pub fn memories(state: &mut AppState, res: Result<MemoriesResponse, ApiError>) -> UiHint {
    state.memory.loading = false;
    match res {
        Ok(r) => {
            state.memory.entries = r.memories;
            state.memory.error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.memory.error = Some(e.user_message());
            fail(state, "记忆加载失败", &e);
            UiHint::None
        }
    }
}

pub fn memory_saved(state: &mut AppState, res: Result<MemoryResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            let m = r.memory;
            // Restores can supersede a *different* active head of the same chain.
            // Do not insert the new active version into an unrelated filter.
            if state.memory.status.unwrap_or_default() == m.status
                && state.memory.layer.is_none_or(|layer| layer == m.layer)
            {
                let entries = &mut state.memory.entries;
                if let Some(slot) = entries.iter_mut().find(|x| x.chain_id == m.chain_id) {
                    if slot.version <= m.version {
                        *slot = m;
                    }
                } else {
                    entries.push(m);
                }
            }
            UiHint::Instant
        }
        Err(e) => {
            if matches!(e.code(), Some("version_conflict" | "cas_conflict")) {
                state.toast(ToastKind::Warning, "记忆版本冲突，请刷新后重试");
            } else {
                fail(state, "保存记忆失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn memory_deleted(state: &mut AppState, res: Result<MemoryDeleteResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.entries.retain(|m| m.id != r.id);
            UiHint::None
        }
        Err(e) => {
            if matches!(e.code(), Some("version_conflict" | "cas_conflict")) {
                state.toast(ToastKind::Warning, "记忆版本冲突，请刷新后重试");
            } else {
                fail(state, "删除记忆失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn recall(state: &mut AppState, res: Result<RecallResponse, ApiError>) -> UiHint {
    state.memory.recall_loading = false;
    match res {
        Ok(r) => {
            state.memory.recall_hits = r.hits;
            state.memory.recall_searched = true;
            state.memory.recall_error = None;
            UiHint::Instant
        }
        Err(e) => {
            state.memory.recall_searched = true;
            state.memory.recall_error = Some(e.user_message());
            fail(state, "召回失败", &e);
            UiHint::None
        }
    }
}

pub fn mesh(state: &mut AppState, res: Result<MemoryMeshResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.mesh = r.edges;
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "记忆织网加载失败", &e);
            UiHint::None
        }
    }
}

pub fn threads(state: &mut AppState, res: Result<ThinkingThreadsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.threads = r.threads;
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "思考线加载失败", &e);
            UiHint::None
        }
    }
}

pub fn thread_entries(
    state: &mut AppState,
    res: Result<ThinkingThreadEntriesResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            state
                .memory
                .thread_entries
                .insert(r.thread_id.clone(), r.entries);
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "思考线条目加载失败", &e);
            UiHint::None
        }
    }
}

pub fn thread_patched(state: &mut AppState, res: Result<ThreadPatch, ApiError>) -> UiHint {
    match res {
        Ok(ThreadPatch::Updated(thread)) => {
            if let Some(slot) = state.memory.threads.iter_mut().find(|t| t.id == thread.id) {
                *slot = thread;
            }
            UiHint::None
        }
        Ok(ThreadPatch::Merged(m)) => {
            state.memory.threads.retain(|t| t.id != m.source_thread_id);
            state.toast(
                ToastKind::Success,
                format!("已合并 {} 条条目", m.moved_entries),
            );
            UiHint::None
        }
        Err(e) => {
            if e.code() == Some("cas_conflict") {
                state.toast(ToastKind::Warning, "思考线版本冲突，请刷新后重试");
            } else {
                fail(state, "更新思考线失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn dream_config(state: &mut AppState, res: Result<DreamConfigResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.dream_config = Some(r);
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "Dream 配置加载失败", &e);
            UiHint::None
        }
    }
}

pub fn dream_config_saved(
    state: &mut AppState,
    res: Result<DreamConfigEnvelope, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            if let Some(existing) = state.memory.dream_config.as_mut() {
                existing.config = r.config;
            }
            state.toast(ToastKind::Success, "Dream 配置已保存");
            UiHint::None
        }
        Err(e) => {
            fail(state, "保存 Dream 配置失败", &e);
            UiHint::None
        }
    }
}

pub fn dream_triggered(
    state: &mut AppState,
    res: Result<DreamTriggerResponse, ApiError>,
) -> UiHint {
    match res {
        Ok(r) => {
            // The trigger waits for consolidation. A lifecycle event or a
            // list snapshot can arrive first, without the final counters.
            let status = r.run.status;
            if let Some(slot) = state.memory.dream_runs.iter_mut().find(|run| run.id == r.run.id) {
                if status != crate::api::dto::DreamRunStatus::Running
                    || slot.status == crate::api::dto::DreamRunStatus::Running {
                    *slot = r.run;
                }
            } else {
                state.memory.dream_runs.insert(0, r.run);
            }
            use crate::api::dto::DreamRunStatus as S;
            let (kind, message) = match status {
                S::Running => (ToastKind::Info, "Dream 正在运行"),
                S::Completed => (ToastKind::Success, "Dream 整合完成"),
                S::Failed => (ToastKind::Error, "Dream 整合失败"),
                S::Cancelled => (ToastKind::Info, "Dream 已取消"),
                S::BudgetCapped => (ToastKind::Warning, "Dream 已达到预算上限"),
            };
            state.toast(kind, message);
            UiHint::None
        }
        Err(e) => {
            if e.code() == Some("dream_already_running") {
                state.toast(ToastKind::Warning, "Dream 正在运行");
            } else {
                fail(state, "触发 Dream 失败", &e);
            }
            UiHint::None
        }
    }
}

pub fn dream_cancelled(state: &mut AppState, res: Result<DreamCancelResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.toast(
                ToastKind::Info,
                if r.cancelled {
                    "已请求取消 Dream"
                } else {
                    "没有正在运行的 Dream"
                },
            );
            UiHint::None
        }
        Err(e) => {
            fail(state, "取消 Dream 失败", &e);
            UiHint::None
        }
    }
}

pub fn dream_runs(state: &mut AppState, res: Result<DreamRunsResponse, ApiError>) -> UiHint {
    match res {
        Ok(r) => {
            state.memory.dream_runs = r.runs;
            UiHint::Instant
        }
        Err(e) => {
            fail(state, "Dream 运行记录加载失败", &e);
            UiHint::None
        }
    }
}
