//! T0 Works, diff and CAS rollback (API §9.1–9.2).

use crate::api::Client;
use crate::api::dto::{
    ResumeWorkRequest, RollbackWorkRequest, SetWorkPermission, StartWorkRequest, WorkDetailResponse, WorkDiffSummary,
    WorkInjectResponse, WorkInjection, WorkInjectionRecord, WorkInjectionsResponse, WorkResponse, WorkRollbackOutcome, WorkerControlAction,
    WorkerControlResponse, WorksResponse, WorkHistoryEvent, WorkHistoryKind, WorkHistoryPage,
};
use crate::api::error::ApiError;

/// A smaller page is still a complete, independently validated snapshot.
#[derive(serde::Deserialize)]
pub struct WorkPage {
    #[serde(flatten)]
    pub rows: WorksResponse,
    #[serde(default)]
    pub next_after_id: Option<String>,
    #[serde(default)]
    pub compact: bool,
    #[serde(skip)]
    pub reduced: bool,
}

pub fn list(
    client: &Client,
    project_id: Option<&str>,
    parent_chat_id: Option<&str>,
    after_id: Option<&str>,
) -> Result<WorkPage, ApiError> {
    let mut query = vec![("compact", "true".to_owned())];
    if let Some(id) = after_id {
        query.push(("after_id", id.to_owned()));
    }
    if let Some(p) = project_id {
        query.push(("project_id", p.to_string()));
    }
    if let Some(c) = parent_chat_id {
        query.push(("parent_chat_id", c.to_string()));
    }
    // Never relax the desktop byte budget or retry transport/identity errors.
    let mut limit = 100;
    loop {
        query.push(("limit", limit.to_string()));
        match client.get::<WorkPage>("/v1/works", &query) {
            Err(ApiError::ResponseTooLarge { .. }) if limit > 1 => {
                query.pop();
                limit /= 2;
            }
            result => {
                let mut page = result?;
                let rows = &mut page.rows.works;
                let mut seen = std::collections::HashSet::with_capacity(rows.len());
                if rows.iter().any(|row| row.id.trim().is_empty() || !seen.insert(row.id.as_str())
                    || Some(row.id.as_str()) == after_id)
                    || page.next_after_id.as_ref().is_some_and(|next| {
                        rows.last().is_none_or(|last| &last.id != next)
                    })
                {
                    return Err(ApiError::Invalid("任务列表游标异常，请刷新。".into()));
                }
                for row in rows {
                    row.compact = page.compact;
                }
                page.reduced = limit < 100;
                return Ok(page);
            }
        }
    }
}

pub fn get(client: &Client, work_id: &str) -> Result<WorkDetailResponse, ApiError> {
    client.get(&format!("/v1/works/{work_id}"), &[])
}

pub fn set_permission(
    client: &Client,
    work_id: &str,
    request: &SetWorkPermission,
) -> Result<WorkResponse, ApiError> {
    let reply: WorkResponse = client.patch_json(
        &format!("/v1/works/{work_id}/permissions"),
        &[],
        request,
    )?;
    let work = &reply.work;
    if work.id != work_id
        || work.permission_tier != Some(request.permission_tier)
        || work.max_permission_tier < work.permission_tier
        || work.permission_revision.is_none_or(|r| r <= request.expected_permission_revision)
    {
        return Err(ApiError::Decode("无法确认权限变更，请核对任务。".into()));
    }
    Ok(reply)
}

pub fn pin(client: &Client, work_id: &str, pinned: bool) -> Result<(), ApiError> {
    #[derive(serde::Deserialize)]
    struct Receipt {
        id: String,
        pinned: bool,
    }
    let result = client.patch_json::<_, Receipt>(
        &format!("/v1/works/{work_id}"),
        &[],
        &serde_json::json!({ "pinned": pinned }),
    );
    match result {
        Ok(r) if r.id == work_id && r.pinned == pinned => Ok(()),
        Ok(_) => Err(ApiError::Invalid("任务置顶回执不匹配".into())),
        Err(err) if err.status() == Some(405) => Err(ApiError::Invalid(
            "请更新并重启本机服务后再置顶任务。".into(),
        )),
        Err(err) => Err(err),
    }
}

/// Newest page or events strictly before a previously returned durable seq.
pub fn history(client: &Client, work_id: &str, before: Option<u64>) -> Result<WorkHistoryPage, ApiError> {
    let mut query = Vec::new();
    if let Some(bound) = before {
        query.push(("before", bound.to_string()));
    }
    let mut limit = 64;
    loop {
        query.push(("limit", limit.to_string()));
        let page = match client.get::<WorkHistoryPage>(&format!("/v1/works/{work_id}/history"), &query) {
            Err(ApiError::ResponseTooLarge { .. }) if limit > 1 => {
                limit /= 2;
                query.pop();
                continue;
            }
            result => result?,
        };
        if page.work_id != work_id || page.events.len() > limit
            || page.events.iter().any(|e| !valid_history_event(e, before))
            || page.events.windows(2).any(|p| p[0].seq >= p[1].seq)
            || page.next_before.is_some_and(|next| next <= 1 || page.events.first().is_none_or(|e| e.seq != next))
        {
            return Err(ApiError::Invalid("任务历史与当前任务或分页位置不一致。".into()));
        }
        return Ok(page);
    }
}

fn valid_history_event(e: &WorkHistoryEvent, before: Option<u64>) -> bool {
    if e.seq == 0 || before.is_some_and(|b| e.seq >= b)
        || e.worker_id.as_deref().is_some_and(|id| id.trim().is_empty())
    {
        return false;
    }
    match &e.kind {
        WorkHistoryKind::AgentMessage { message, .. } => e.worker_id.is_none() && !message.trim().is_empty(),
        WorkHistoryKind::Reasoning { text } => e.worker_id.is_none() && !text.trim().is_empty(),
        WorkHistoryKind::Worker { .. } => e.worker_id.is_some(),
        WorkHistoryKind::ToolCall { name, .. } => !name.trim().is_empty(),
        WorkHistoryKind::Plan { completed, total, .. } => completed <= total,
        WorkHistoryKind::Steering { status, count } => *count > 0 && matches!(status.as_str(), "delivered" | "undelivered"),
        _ => true,
    }
}

pub(crate) const SWARM_PAGE: usize = 200;

pub(crate) fn swarm(client: &Client, work_id: &str, before: Option<u64>) -> Result<openo1_protocol::SwarmBoard, ApiError> {
    let mut query = vec![("limit", SWARM_PAGE.to_string())];
    if let Some(seq) = before {
        query.push(("before", seq.to_string()));
    }
    let board = client.get(&format!("/v1/works/{work_id}/swarm"), &query)?;
    if !valid_board(&board, work_id, before) {
        return Err(ApiError::Invalid("团队记录与当前任务或分页位置不一致。".into()));
    }
    Ok(board)
}

pub(crate) fn valid_board(board: &openo1_protocol::SwarmBoard, work_id: &str, before: Option<u64>) -> bool {
    use openo1_protocol::{SWARM_MAX_MEMBERS, SWARM_MAX_POST_BYTES, SWARM_MAX_POSTS};
    let state = &board.state;
    if state.work_id != work_id || state.head_seq > SWARM_MAX_POSTS as u64
        || state.members.len() > SWARM_MAX_MEMBERS
        || state.edges.len() > SWARM_MAX_MEMBERS * SWARM_MAX_MEMBERS
    {
        return false;
    }
    let mut members = std::collections::HashMap::with_capacity(state.members.len());
    for (i, member) in state.members.iter().enumerate() {
        if member.validate_at(state.head_seq).is_err() || members.insert(member.name.as_str(), i).is_some() {
            return false;
        }
    }
    if (!members.is_empty() && !members.contains_key("coordinator"))
        || state.summary.as_deref().is_some_and(|s| s.len() > SWARM_MAX_POST_BYTES)
    {
        return false;
    }
    let mut edges = std::collections::HashSet::with_capacity(state.edges.len());
    if state.edges.iter().any(|edge| {
        edge.count == 0 || edge.from == edge.to || edge.count > state.head_seq
            || !members.contains_key(edge.from.as_str()) || !members.contains_key(edge.to.as_str())
            || !edges.insert((&edge.from, &edge.to))
    }) {
        return false;
    }
    let last = state.head_seq.min(before.unwrap_or(u64::MAX).saturating_sub(1));
    let count = last.min(SWARM_PAGE as u64);
    let first = last + 1 - count;
    let mut last_recipient = [0_u64; SWARM_MAX_MEMBERS];
    board.posts.len() == count as usize
        && board.next_before == (first > 1).then_some(first)
        && board.posts.iter().enumerate().all(|(i, p)| {
            p.seq == first + i as u64 && members.contains_key(p.sender.as_str())
                && p.recipients.len() <= SWARM_MAX_MEMBERS
                && p.recipients.iter().all(|id| {
                    let Some(&index) = members.get(id.as_str()) else { return false; };
                    id != &p.sender && std::mem::replace(&mut last_recipient[index], p.seq) != p.seq
                })
                && p.reply_to.is_none_or(|seq| seq > 0 && seq < p.seq)
                && !p.body.trim().is_empty() && p.body.len() <= SWARM_MAX_POST_BYTES
        })
}

/// A REST cursor identifies a durable event. Never substitute an SSE cursor.
pub fn commands(client: &Client, work_id: &str, before: Option<u64>) -> Result<openo1_protocol::WorkCommandPage, ApiError> {
    let limit = crate::app::work::COMMAND_PAGE;
    let mut query = vec![("limit", limit.to_string())];
    if let Some(bound) = before {
        query.push(("before", bound.to_string()));
    }
    let page:openo1_protocol::WorkCommandPage = client.get(&format!("/v1/works/{work_id}/commands"), &query)?;
    if page.work_id != work_id || page.events.len() > limit
        || page.events.iter().any(|e| e.seq == 0 || before.is_some_and(|b| e.seq >= b) || !openo1_protocol::is_shell_command(&e.name))
        || page.events.windows(2).any(|p| p[0].seq >= p[1].seq)
        || page.next_before.is_some_and(|next| next <= 1 || page.events.first().is_none_or(|e| next != e.seq))
    {
        return Err(ApiError::Invalid("命令记录与当前任务或翻页位置不一致。".into()));
    }
    Ok(page)
}

pub fn start(
    client: &Client,
    req: &StartWorkRequest,
    idem: &str,
) -> Result<WorkResponse, ApiError> {
    if req.execution_tier == Some(crate::api::dto::OrchestrationProfileKind::Pro) {
        return Err(ApiError::Invalid("Pro 已锁定，请选择 Standard、Boost、Dynamic Workflow 或 Swarm。".into()));
    }
    client.post_json("/v1/works", &[], req, Some(idem))
}

pub fn cancel(client: &Client, work_id: &str, idem: &str) -> Result<WorkResponse, ApiError> {
    client.post_empty(&format!("/v1/works/{work_id}/cancel"), &[], Some(idem))
}

pub fn resume(
    client: &Client,
    work_id: &str,
    req: &ResumeWorkRequest,
    idem: &str,
) -> Result<WorkResponse, ApiError> {
    client.post_json(&format!("/v1/works/{work_id}/resume"), &[], req, Some(idem))
}

/// Mid-flight steering and/or additional uploaded files.
pub fn inject(
    client: &Client,
    work_id: &str,
    req: &WorkInjection,
    idem: &str,
) -> Result<WorkInjectResponse, ApiError> {
    client.post_json(&format!("/v1/works/{work_id}/inject"), &[], req, Some(idem))
}

/// Persisted steering injections (including Chat `steer_work` calls).
/// Older daemons without this route return 404/405 and degrade to local history.
pub fn injections(client: &Client, work_id: &str) -> Result<Vec<WorkInjectionRecord>, ApiError> {
    match client.get::<WorkInjectionsResponse>(&format!("/v1/works/{work_id}/injections"), &[]) {
        Ok(mut reply) => {
            reply.injections.retain(|item| item.work_id == work_id);
            Ok(reply.injections)
        }
        Err(err) if matches!(err.status(), Some(404 | 405)) => Ok(Vec::new()),
        Err(err) => Err(err),
    }
}

pub fn control_worker(
    client: &Client,
    work_id: &str,
    worker_id: &str,
    action: &WorkerControlAction,
) -> Result<WorkerControlResponse, ApiError> {
    client.post_json(
        &format!("/v1/works/{work_id}/workers/{worker_id}/control"),
        &[],
        action,
        None,
    )
}

pub fn diff(client: &Client, work_id: &str) -> Result<WorkDiffSummary, ApiError> {
    client.get(&format!("/v1/works/{work_id}/diff"), &[])
}

/// CAS-guarded rollback. A `409 work_rollback_conflict` must be surfaced, never retried.
pub fn rollback(
    client: &Client,
    work_id: &str,
    req: &RollbackWorkRequest,
    idem: &str,
) -> Result<WorkRollbackOutcome, ApiError> {
    client.post_json(
        &format!("/v1/works/{work_id}/rollback"),
        &[],
        req,
        Some(idem),
    )
}
