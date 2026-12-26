//! Durable terminal history. Page over the existing (work_id, seq) index
//! without loading a Work prompt, checkpoint, or a full event replay.
use openo1_protocol::{
    WorkCommandEvent, WorkCommandPage, WorkCommandResult, is_shell_command,
    take_bytes_at_char_boundary,
};
use rusqlite::{Row, params, types::ValueRef};
use serde::Deserialize;

use super::WorksRepo;
use crate::error::{StorageError, StorageResult};
use crate::time::u64_to_i64;

impl WorksRepo {
    pub async fn work_commands(
        &self,
        work_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> StorageResult<WorkCommandPage> {
        if limit == 0 {
            return Err(StorageError::InvalidArgument(
                "command page limit must be positive".into(),
            ));
        }
        // Match the event replay page size. Subtract in u64 first, so a
        // cursor beyond SQLite's signed range still includes i64::MAX.
        let limit = limit.min(1000);
        let through = u64_to_i64(before.unwrap_or(u64::MAX).saturating_sub(1));
        let work_id = work_id.to_owned();
        self.db
            .read_background(move |conn| {
                // A deleted project or Chat can detach the Work. Read its
                // current owner and matching events in the same WAL snapshot.
                let tx = conn.unchecked_transaction()?;
                let (project, chat) = super::event_owner(&tx, &work_id)?;

                let mut events = Vec::new();
                let mut next_before = None;
                {
                    let mut stmt = tx.prepare_cached(
                        "SELECT seq, ts_ms, worker_id, event_type, payload_json
                         FROM event_log
                         WHERE work_id = ?1 AND seq BETWEEN 1 AND ?2
                           AND event_type IN ('tool_call_begin', 'tool_call_end')
                           AND scope_kind = 'work' AND scope_id = ?1
                           AND project_id IS ?3 AND chat_id IS ?4
                         ORDER BY seq DESC",
                    )?;
                    let mut rows = stmt.query(params![work_id, through, project, chat])?;
                    // Stream until the first additional *valid command*.
                    // LIMIT on raw rows would lose sparse or legacy pages.
                    while let Some(row) = rows.next()? {
                        let Some(event) = command_event(row) else {
                            continue;
                        };
                        if events.len() == limit {
                            next_before = events.last().map(|e: &WorkCommandEvent| e.seq);
                            break;
                        }
                        events.push(event);
                    }
                }
                tx.commit()?;
                events.reverse();
                Ok(WorkCommandPage {
                    work_id,
                    events,
                    next_before,
                })
            })
            .await
    }
}

// Project just the public preview fields. This also tolerates legacy events
// without a call_id. Never pair by that ID or return unparsed payload JSON.
#[derive(Deserialize)]
struct Preview<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    tool_name: &'a str,
    arguments_preview: Option<String>,
    output_preview: Option<String>,
    success: Option<bool>,
    duration_ms: Option<u64>,
}

fn command_event(row: &Row<'_>) -> Option<WorkCommandEvent> {
    let ValueRef::Text(payload) = row.get_ref(4).ok()? else {
        return None;
    };
    let data: Preview<'_> = serde_json::from_slice(payload).ok()?;
    if !is_shell_command(data.tool_name) || data.kind != row.get_ref(3).ok()?.as_str().ok()? {
        return None;
    }
    let (mut preview, result) = match data.kind {
        "tool_call_begin" => (data.arguments_preview?, None),
        "tool_call_end" => (
            data.output_preview?,
            Some(WorkCommandResult {
                success: data.success?,
                duration_ms: data.duration_ms?,
            }),
        ),
        _ => return None,
    };
    // Preserve the tool orchestrator's UTF-8 preview boundary for old rows
    // as well. An oversized legacy ID must not become a truncated alias.
    if preview.len() > 400 {
        preview = format!("{}…", take_bytes_at_char_boundary(&preview, 400));
    }
    let worker_id = row
        .get_ref(2)
        .ok()?
        .as_str()
        .ok()
        .filter(|id| !id.is_empty() && id.len() <= 1024)
        .map(str::to_owned);
    Some(WorkCommandEvent {
        seq: row.get(0).ok()?,
        ts_ms: row.get(1).ok()?,
        name: data.tool_name.to_owned(),
        preview,
        result,
        worker_id,
    })
}
