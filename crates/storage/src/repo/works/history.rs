//! Public Work conversation history, read directly from (work_id, seq).
//! Do not replay the SSE ring, parse private checkpoints, or return arbitrary
//! event JSON. Live stream cursors and durable SQLite seqs are independent.

use openo1_protocol::{PlanItemArg, StepStatus, WorkHistoryEvent, WorkHistoryKind, WorkHistoryPage};
use rusqlite::{Row, params, types::ValueRef};
use serde::Deserialize;

use super::{WorkStatus, WorksRepo, event_owner};
use crate::error::{StorageError, StorageResult};
use crate::time::u64_to_i64;

impl WorksRepo {
    pub async fn work_history(
        &self,
        work_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> StorageResult<WorkHistoryPage> {
        if limit == 0 {
            return Err(StorageError::InvalidArgument(
                "history page limit must be positive".into(),
            ));
        }
        let limit = limit.min(1000);
        let through = u64_to_i64(before.unwrap_or(u64::MAX).saturating_sub(1));
        let work_id = work_id.to_owned();
        self.db
            .read_background(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let (project, chat) = event_owner(&tx, &work_id)?;
                let mut events: Vec<WorkHistoryEvent> = Vec::new();
                let mut next_before = None;
                let mut size = 0usize;
                {
                    // AgentMessage is the complete, public equivalent of the
                    // deltas. TurnComplete repeats the final text. Tool starts
                    // have no result and call IDs can collide across workers.
                    let mut stmt = tx.prepare_cached(
                        "SELECT seq, ts_ms, worker_id, event_type, payload_json
                         FROM event_log
                         WHERE work_id = ?1 AND seq BETWEEN 1 AND ?2
                           AND scope_kind = 'work' AND scope_id = ?1
                           AND project_id IS ?3 AND chat_id IS ?4
                           AND event_type IN (
                               'agent_message', 'agent_reasoning', 'tool_call_end', 'orchestration_phase_changed',
                               'work_state_changed', 'worker_lifecycle', 'work_steering',
                               'boost_progress', 'verification_recorded', 'plan_update'
                           )
                         ORDER BY seq DESC",
                    )?;
                    let mut rows = stmt.query(params![work_id, through, project, chat])?;
                    while let Some(row) = rows.next()? {
                        let Some((event, bytes)) = project_event(row, &work_id) else {
                            continue;
                        };
                        if let (Some(parent), WorkHistoryKind::AgentMessage { message, .. }) =
                            (chat.as_deref(), &event.kind)
                            && legacy_report(&tx, &work_id, parent, event.seq, message)?
                        {
                            continue;
                        }
                        // Page large messages more finely without cutting any
                        // text or dropping an event. Always make progress.
                        size = size.saturating_add(bytes);
                        if !events.is_empty() && (events.len() == limit || size > 6 * 1024 * 1024) {
                            next_before = events.last().map(|e| e.seq);
                            break;
                        }
                        events.push(event);
                    }
                }
                tx.commit()?;
                events.reverse();
                Ok(WorkHistoryPage {
                    work_id,
                    events,
                    next_before,
                })
            })
            .await
    }
}

// Older services emitted a copy of a parent Chat report immediately before
// its node update. Seek forward within this task even at page boundaries.
// Verify the actual node by primary key, never deduplicate by text alone.
fn legacy_report(
    tx: &rusqlite::Transaction<'_>,
    work: &str,
    parent: &str,
    seq: u64,
    message: &str,
) -> StorageResult<bool> {
    let mut next = tx.prepare_cached(
        "SELECT event_type, payload_json FROM event_log
         WHERE work_id = ?1 AND seq > ?2 AND chat_id = ?3
           AND scope_kind = 'work' AND scope_id = ?1 AND worker_id IS NULL
           AND event_type IN ('agent_message', 'chat_node_updated')
         ORDER BY seq LIMIT 1",
    )?;
    let mut rows = next.query(params![work, seq, parent])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    if row.get_ref(0)?.as_str().ok() != Some("chat_node_updated") {
        return Ok(false);
    }
    let Ok(openo1_protocol::EventMsg::ChatNodeUpdated {
        kind,
        chat_id,
        node_id,
        branch_id,
    }) = serde_json::from_slice(row.get_ref(1)?.as_bytes().unwrap_or_default())
    else {
        return Ok(false);
    };
    if kind != "work_report_created" || chat_id != parent {
        return Ok(false);
    }
    let mut node = tx.prepare_cached(
        "SELECT 1 FROM chat_nodes
         WHERE id = ?1 AND chat_id = ?2 AND branch_id = ?3 AND role = 'assistant'
           AND content_text = ?4 AND CASE WHEN json_valid(metadata_json) THEN
             json_extract(metadata_json, '$.source') = 'work_report'
             AND json_extract(metadata_json, '$.work_ids[0]') = ?5 ELSE 0 END",
    )?;
    Ok(node.exists(params![node_id, parent, branch_id, message, work])?)
}

// Skip previews, explanations, specialist summaries and plan text while
// decoding. Only the public main agent event may carry free-form prose.
#[derive(Deserialize)]
struct PublicFields {
    #[serde(rename = "type")]
    kind: String,
    work_id: Option<String>,
    run_id: Option<String>,
    worker_id: Option<String>,
    message: Option<String>,
    text: Option<String>,
    #[serde(rename = "r", alias = "role")]
    role: Option<String>,
    tool_name: Option<String>,
    success: Option<bool>,
    duration_ms: Option<u64>,
    to_phase: Option<String>,
    phase: Option<String>,
    status: Option<String>,
    archetype: Option<String>,
    count: Option<u64>,
    route: Option<String>,
    round: Option<u64>,
    passed: Option<bool>,
    explanation: Option<String>,
    plan: Option<Vec<Step>>,
}

#[derive(Deserialize)]
struct Step {
    step: Option<String>,
    status: StepStatus,
}

fn sanitize_plan_text(raw: &str, max_bytes: usize) -> String {
    let trimmed = raw.trim();
    let end = trimmed.floor_char_boundary(trimmed.len().min(max_bytes));
    trimmed[..end].to_owned()
}

fn label(value: String) -> Option<String> {
    (!value.is_empty()
        && value.len() <= 1024
        && value
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')))
    .then_some(value)
}

fn project_event(row: &Row<'_>, id: &str) -> Option<(WorkHistoryEvent, usize)> {
    use WorkHistoryKind as Kind;
    let data = row.get_ref(4).ok()?.as_bytes().ok()?;
    let fields: PublicFields = serde_json::from_slice(data).ok()?;
    if fields.kind != row.get_ref(3).ok()?.as_str().ok()?
        || fields.work_id.as_deref().is_some_and(|work| work != id)
        || fields.run_id.as_deref().is_some_and(|run| run != id)
    {
        return None;
    }
    let worker_id = match row.get_ref(2).ok()? {
        ValueRef::Null => None,
        ValueRef::Text(bytes) => Some(label(std::str::from_utf8(bytes).ok()?.to_owned())?),
        _ => return None,
    };
    if fields.worker_id.is_some() && fields.worker_id != worker_id {
        return None;
    }
    let run = fields.run_id.is_some();
    let main = worker_id.is_none();
    let kind = match fields.kind.as_str() {
        "agent_message" if main => Kind::AgentMessage {
            message: fields.message.filter(|text| !text.trim().is_empty())?,
            role: fields.role.filter(|r| matches!(r.as_str(), "note" | "milestone" | "answer")),
        },
        "agent_reasoning" if main => Kind::Reasoning {
            text: fields.text.filter(|text| !text.trim().is_empty())?,
        },
        "tool_call_end" => Kind::ToolCall {
            name: label(fields.tool_name?)?,
            success: fields.success?,
            duration_ms: fields.duration_ms?,
        },
        "orchestration_phase_changed" if main && run => Kind::Phase {
            phase: label(fields.to_phase?)?,
        },
        "work_state_changed" if main && fields.work_id.is_some() => Kind::State {
            status: WorkStatus::parse(&fields.status?)?.as_str().to_owned(),
        },
        "worker_lifecycle" if run && fields.worker_id.is_some() => Kind::Worker {
            archetype: label(fields.archetype?)?,
            status: label(fields.status?)?,
            phase: label(fields.phase?)?,
        },
        "work_steering" if main && run => Kind::Steering {
            status: fields
                .status
                .filter(|s| matches!(s.as_str(), "delivered" | "undelivered"))?,
            count: fields.count.filter(|n| *n > 0)?,
        },
        "boost_progress" if main && run => Kind::Boost {
            route: label(fields.route?)?,
            round: fields.round?,
        },
        "verification_recorded" if main && run => Kind::Verification {
            passed: fields.passed?,
        },
        "plan_update" => {
            let plan = fields.plan?;
            let steps = plan
                .iter()
                .take(24)
                .filter_map(|s| {
                    let step = sanitize_plan_text(s.step.as_deref()?, 240);
                    (!step.is_empty()).then_some(PlanItemArg {
                        step,
                        status: s.status,
                    })
                })
                .collect();
            let explanation = fields
                .explanation
                .map(|e| sanitize_plan_text(&e, 480))
                .filter(|e| !e.is_empty());
            Kind::Plan {
                completed: plan
                    .iter()
                    .filter(|step| step.status == StepStatus::Completed)
                    .count() as u64,
                total: plan.len() as u64,
                steps,
                explanation,
            }
        }
        _ => return None,
    };
    let bytes = data
        .len()
        .saturating_add(worker_id.as_deref().map_or(0, str::len));
    Some((
        WorkHistoryEvent {
            seq: row.get(0).ok()?,
            ts_ms: row.get(1).ok()?,
            worker_id,
            kind,
        },
        bytes,
    ))
}
