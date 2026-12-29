//! A Dream plan is derived from a specific slice of immutable Chat nodes.
//! Read on the background lane, release SQLite for inference, then compare and
//! commit the entire slice with its generated rows under one BEGIN IMMEDIATE.
use super::*;
use crate::models::ChatRole;
use serde::Deserialize;
use serde_json::json;

pub mod project;

#[derive(Debug)]
pub struct DreamSource {
    pub id: String,
    pub chat_id: String,
    pub role: ChatRole,
    pub created_at_ms: u64,
    pub title: String,
    pub title_locked: bool,
    pub offset: usize,
    pub text: String,
    raw_len: usize,
    raw_slice: Option<String>,
    pub total_bytes: usize,
    seq: i64,
}

impl DreamSource {
    pub fn end(&self) -> usize {
        self.offset + self.raw_len
    }
}

/// Only versions that were actually part of the prompt may be updated. A
/// fresh read of the target version after inference defeats optimistic locking.
#[derive(Debug, Default)]
pub struct DreamBatch {
    pub sources: Vec<DreamSource>,
    pub memories: HashMap<String, u64>,
    pub threads: HashMap<String, u64>,
}

fn stale(id: &str) -> StorageError {
    StorageError::Conflict {
        entity: "dream_source",
        id: id.to_owned(),
        reason: "Dream input changed before commit; discarded stale plan".into(),
    }
}

fn invalid(reason: &str) -> StorageError {
    StorageError::InvalidArgument(format!("invalid Dream plan: {reason}"))
}

// Edits copy metadata into a new sibling. Bind the byte cursor to the
// immutable node ID so its replacement starts from byte zero.
const CURSOR: &str = "CASE WHEN json_extract(n.metadata_json, '$.openo1_dream.node') = n.id
     THEN json_extract(n.metadata_json, '$.openo1_dream.offset') ELSE 0 END";
const ELIGIBLE: &str = "n.dream_state = 'pending' AND n.branch_role = 'active'
     AND n.visibility = 'visible' AND c.do_not_remember = 0 AND c.temporary = 0";
// Share these predicates between prompt assembly, preflight and commit. A
// source can be withdrawn even if the derived row's version stays unchanged.
const MEMORY_INDEX: &str = "m.track = 'passive' AND m.status = 'active'
    AND (m.source_chat_id IS NULL OR EXISTS (
        SELECT 1 FROM chats c WHERE c.id = m.source_chat_id AND c.do_not_remember = 0))
    AND (m.source_node_range IS NULL OR EXISTS (
        SELECT 1 FROM chat_nodes n JOIN chats c ON c.id = n.chat_id
        WHERE n.id = m.source_node_range AND c.do_not_remember = 0
        AND (m.source_chat_id IS NULL OR n.chat_id = m.source_chat_id)
        AND n.visibility = 'visible' AND n.branch_role = 'active'))";
const THREAD_INDEX: &str = "t.status = 'active' AND NOT EXISTS (
    SELECT 1 FROM thinking_thread_entries e
    LEFT JOIN chat_nodes n ON n.id = e.source_node_id
    LEFT JOIN chats c ON c.id = coalesce(e.source_chat_id, n.chat_id)
    WHERE e.thread_id = t.id AND (
        (e.source_chat_id IS NOT NULL AND (c.id IS NULL OR c.do_not_remember = 1))
        OR (e.source_node_id IS NOT NULL AND (n.id IS NULL OR c.id IS NULL
            OR c.do_not_remember = 1 OR n.visibility <> 'visible'
            OR n.branch_role <> 'active' OR n.chat_id <> c.id))))";

impl MemoryRepo {
    /// Nightly work can contain only an assistant fragment after the last
    /// user turn was consumed. The idle threshold still counts users only.
    pub async fn has_pending_dream_sources(&self) -> StorageResult<bool> {
        self.db
            .read_background(|conn| {
                let sql = format!(
                    "SELECT EXISTS (SELECT 1 FROM chat_nodes n JOIN chats c ON c.id = n.chat_id
                         WHERE {ELIGIBLE})
                     OR EXISTS (SELECT 1 FROM chat_project_dream_progress q
                         INDEXED BY idx_chat_project_dream_pending
                         CROSS JOIN chat_project_dream_sources s
                         WHERE q.complete = 0 AND s.node_id = q.node_id
                           AND s.project_id = q.project_id)"
                );
                Ok(conn.query_row(&sql, [], |r| r.get(0))?)
            })
            .await
    }

    /// Freeze intake for this run so new conversations cannot starve completion.
    pub async fn dream_watermark(&self) -> StorageResult<i64> {
        self.db
            .read_background(|conn| {
                Ok(
                    conn.query_row("SELECT coalesce(max(rowid), 0) FROM chat_nodes", [], |r| {
                        r.get(0)
                    })?,
                )
            })
            .await
    }

    /// Only copy the portion of text that can enter this request. No attachment,
    /// tool history, or private reasoning is loaded along with the text.
    pub async fn dream_sources(
        &self,
        watermark: i64,
        bytes: usize,
    ) -> StorageResult<Vec<DreamSource>> {
        self.db
            .read_background(move |conn| {
                let sql = format!(
                    "SELECT n.id, n.chat_id, n.role, n.created_at_ms, n.seq,
                        c.title, c.title_locked, {CURSOR}, n.content_text, n.metadata_json
                 FROM chat_nodes n JOIN chats c ON c.id = n.chat_id
                 WHERE {ELIGIBLE} AND n.rowid <= ?1
                 ORDER BY n.created_at_ms, n.seq, n.id"
                );
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query([watermark])?;
                read_dream_sources(&mut rows, bytes)
            })
            .await
    }

    pub async fn dream_sources_current(
        &self,
        run_id: &str,
        batch: std::sync::Arc<DreamBatch>,
    ) -> StorageResult<()> {
        let id = run_id.to_owned();
        self.db
            .read_background(move |conn| {
                let tx = conn.unchecked_transaction()?;
                batch.validate(&tx, &id)
            })
            .await
    }

    pub async fn commit_dream_batch(
        &self,
        run_id: &str,
        batch: std::sync::Arc<DreamBatch>,
        plan: DreamConsolidationPlan,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> StorageResult<FinishDreamRun> {
        let run_id = run_id.to_owned();
        self.db.write_tx(move |tx| {
            if cancelled() { return Err(stale(&run_id)); }
            batch.validate(tx, &run_id)?;
            let mut result = FinishDreamRun::default();
            batch.apply(tx, plan, &mut result)?;
            let mut finish = tx.prepare_cached(
                "UPDATE chat_nodes SET dream_state = 'digested',
                 metadata_json = CASE WHEN ?2 > 0 THEN json_remove(metadata_json, '$.openo1_dream')
                                      ELSE metadata_json END WHERE id = ?1"
            )?;
            for s in &batch.sources {
                if s.end() == s.total_bytes {
                    if finish.execute(params![s.id, s.offset])? != 1 { return Err(stale(&s.id)); }
                    result.nodes_digested += 1;
                } else {
                    if tx.execute(
                        "UPDATE chat_nodes SET metadata_json = json_set(
                            CASE WHEN json_type(metadata_json) = 'null' THEN '{}' ELSE metadata_json END,
                            '$.openo1_dream', json_object('node', id, 'offset', ?2))
                         WHERE id = ?1 AND json_type(metadata_json) IN ('object', 'null')",
                        params![s.id, s.end()]
                    )? != 1 { return Err(stale(&s.id)); }
                    result.changes.push(json!({"kind":"node_progress","node_id":s.id,
                        "next_byte":s.end(),"total_bytes":s.total_bytes}));
                }
            }
            if cancelled() { return Err(stale(&run_id)); }
            Ok(result)
        }).await
    }
}

/// Copy only the UTF-8 slice entering this request. Both Dream passes use
/// the same source layout, omitting titles in the project-only query.
fn read_dream_sources(
    rows: &mut rusqlite::Rows<'_>,
    mut bytes: usize,
) -> StorageResult<Vec<DreamSource>> {
    let mut sources = Vec::new();
    while let Some(row) = rows.next()? {
        let id: String = row.get(0)?;
        let chat_id: String = row.get(1)?;
        let offset: usize = row.get(7)?;
        let content = row.get_ref(8)?.as_str().map_err(|_| stale(&id))?;
        let metadata_json = row.get_ref(9)?.as_str().unwrap_or("{}");
        let remaining = content.get(offset..).ok_or_else(|| stale(&id))?;
        // The exact serialized size is checked again by the caller.
        let header = id.len() + chat_id.len() + 224;
        if !sources.is_empty() && bytes < header.saturating_add(remaining.len()) {
            break;
        }
        let capacity = bytes.saturating_sub(header);
        let note_ranges = openo1_protocol::timeline_note_ranges_from_json(content, metadata_json);
        let (text, raw_slice, raw_len) = slice_dream_source(remaining, offset, &note_ranges, capacity);
        if raw_len == 0 && !remaining.is_empty() {
            return Err(invalid("source identifier exceeds request capacity"));
        }
        bytes = capacity.saturating_sub(text.len());
        sources.push(DreamSource {
            id,
            chat_id,
            role: ChatRole::parse(&row.get::<_, String>(2)?)
                .ok_or_else(|| invalid("invalid source role"))?,
            created_at_ms: i64_to_u64(row.get(3)?),
            seq: row.get(4)?,
            title: row.get(5)?,
            title_locked: row.get::<_, bool>(6)?,
            offset,
            text,
            raw_len,
            raw_slice,
            total_bytes: content.len(),
        });
        if bytes == 0 {
            break;
        }
    }
    Ok(sources)
}

/// Filters `"r": "note"` timeline spans while keeping `raw_len` and optional `raw_slice`
/// aligned with SQLite's `content_text` byte cursor for optimistic validation.
fn slice_dream_source(
    remaining: &str,
    offset: usize,
    notes: &[(usize, usize)],
    capacity: usize,
) -> (String, Option<String>, usize) {
    let rem_len = remaining.len();
    let has_relevant = notes
        .iter()
        .any(|&(ns, ne)| ne > offset && ns < offset + rem_len);
    if !has_relevant {
        let end = remaining.floor_char_boundary(capacity.min(rem_len));
        return (remaining[..end].to_owned(), None, end);
    }

    let mut filtered = String::with_capacity(rem_len.min(capacity));
    let mut cursor = 0usize;
    let mut raw_end = 0usize;
    for &(ns, ne) in notes {
        if ne <= offset {
            continue;
        }
        let rs = ns.saturating_sub(offset).min(rem_len);
        let re = ne.saturating_sub(offset).min(rem_len);
        if rs >= rem_len {
            break;
        }
        if cursor < rs {
            let seg = &remaining[cursor..rs];
            let trimmed = seg.trim_matches(['\r', '\n']);
            if !trimmed.trim().is_empty() {
                let sep = if filtered.is_empty() { 0 } else { 2 };
                let avail = capacity.saturating_sub(filtered.len() + sep);
                if avail == 0 {
                    break;
                }
                let take = trimmed.floor_char_boundary(avail.min(trimmed.len()));
                if take == 0 {
                    break;
                }
                if sep > 0 {
                    filtered.push_str("\n\n");
                }
                filtered.push_str(&trimmed[..take]);
                let trim_prefix = trimmed.as_ptr() as usize - seg.as_ptr() as usize;
                if take < trimmed.len() {
                    raw_end = cursor + trim_prefix + take;
                    return (
                        filtered,
                        Some(remaining[..raw_end].to_owned()),
                        raw_end,
                    );
                }
            }
        }
        cursor = cursor.max(re);
        raw_end = cursor;
    }

    if cursor < rem_len {
        let seg = &remaining[cursor..rem_len];
        let trimmed = seg.trim_matches(['\r', '\n']);
        if trimmed.trim().is_empty() {
            raw_end = rem_len;
        } else {
            let sep = if filtered.is_empty() { 0 } else { 2 };
            let avail = capacity.saturating_sub(filtered.len() + sep);
            let take = trimmed.floor_char_boundary(avail.min(trimmed.len()));
            if take > 0 {
                if sep > 0 {
                    filtered.push_str("\n\n");
                }
                filtered.push_str(&trimmed[..take]);
                if take == trimmed.len() {
                    raw_end = rem_len;
                } else {
                    let trim_prefix = trimmed.as_ptr() as usize - seg.as_ptr() as usize;
                    raw_end = cursor + trim_prefix + take;
                }
            }
        }
    }

    (filtered, Some(remaining[..raw_end].to_owned()), raw_end)
}

fn validate_run(conn: &Connection, run_id: &str, sources: &[DreamSource]) -> StorageResult<()> {
    if sources.is_empty()
        || !conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM dream_runs r, dream_config d
          WHERE r.id = ?1 AND r.status = 'running' AND d.id = 1 AND d.enabled = 1)",
            [run_id],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(stale(run_id));
    }
    Ok(())
}

impl DreamBatch {
    fn validate(&self, conn: &Connection, run_id: &str) -> StorageResult<()> {
        validate_run(conn, run_id, &self.sources)?;
        let sql = format!(
            "SELECT EXISTS (SELECT 1 FROM chat_nodes n JOIN chats c ON c.id = n.chat_id
              WHERE {ELIGIBLE} AND n.id = ?1 AND n.chat_id = ?2 AND n.seq = ?3
                AND n.created_at_ms = ?4 AND ({CURSOR}) = ?5
                AND length(CAST(n.content_text AS BLOB)) = ?6)"
        );
        let mut stmt = conn.prepare_cached(&sql)?;
        for s in &self.sources {
            if s.end() > s.total_bytes
                || (s.raw_len == 0 && s.total_bytes != 0)
                || !stmt.query_row(
                    params![
                        s.id,
                        s.chat_id,
                        s.seq,
                        u64_to_i64(s.created_at_ms),
                        s.offset,
                        s.total_bytes
                    ],
                    |r| r.get::<_, bool>(0),
                )?
            {
                return Err(stale(&s.id));
            }
        }
        for (versions, table, kind, predicate) in [
            (&self.memories, "memories", "m", MEMORY_INDEX),
            (&self.threads, "thinking_threads", "t", THREAD_INDEX),
        ] {
            if versions.is_empty() {
                continue;
            }
            let sql = format!(
                "SELECT 1 FROM {table} {kind} WHERE {kind}.id = ?1
                 AND {kind}.version = ?2 AND {predicate}"
            );
            let mut query = conn.prepare_cached(&sql)?;
            for (id, version) in versions {
                if !query.exists(params![id, u64_to_i64(*version)])? {
                    return Err(stale(id));
                }
            }
        }
        Ok(())
    }

    fn source(&self, chat: Option<&str>, node: Option<&str>) -> StorageResult<&DreamSource> {
        let mut matches = self
            .sources
            .iter()
            .filter(|s| chat.is_none_or(|c| c == s.chat_id) && node.is_none_or(|n| n == s.id));
        let source = matches
            .next()
            .ok_or_else(|| invalid("source is outside the submitted batch"))?;
        if node.is_none() && matches.next().is_some() {
            return Err(invalid("ambiguous source node"));
        }
        Ok(source)
    }

    fn check_endpoint(&self, kind: &str, id: &str) -> StorageResult<()> {
        match kind {
            "chat" if self.sources.iter().any(|s| s.chat_id == id) => Ok(()),
            "chat_node" if self.sources.iter().any(|s| s.id == id) => Ok(()),
            "memory" if self.memories.contains_key(id) => Ok(()),
            "thinking_thread" if self.threads.contains_key(id) => Ok(()),
            _ => Err(invalid("unknown edge endpoint")),
        }
    }

    fn apply(
        &self,
        tx: &Transaction<'_>,
        plan: DreamConsolidationPlan,
        result: &mut FinishDreamRun,
    ) -> StorageResult<()> {
        let mut replacements = HashMap::new();
        for op in plan.passive_memories {
            let layer = MemoryLayer::parse(&op.layer)
                .filter(|l| l.track() == MemoryTrack::Passive)
                .ok_or_else(|| invalid("expected a passive layer"))?;
            let summary_text = op.summary_text.trim().to_owned();
            if summary_text.is_empty() {
                return Err(invalid("empty passive memory"));
            }
            let source = self.source(
                op.source_chat_id.as_deref(),
                op.source_node_range.as_deref(),
            )?;
            match op.action.as_str() {
                "update" => {
                    let id = op.id.ok_or_else(|| invalid("missing memory id"))?;
                    let version = *self.memories.get(&id).ok_or_else(|| stale(&id))?;
                    if op.expected_version.is_some_and(|v| v != version) {
                        return Err(stale(&id));
                    }
                    let updated = MemoryRepo::update_memory_cas_tx(
                        tx,
                        id.clone(),
                        WriteActor::Dream,
                        UpdateMemoryPatch {
                            expected_version: version,
                            title: op.title.filter(|s| !s.trim().is_empty()),
                            summary_text: Some(summary_text),
                            detail_text: op.detail_text,
                            tags: op.tags,
                            user_locked: None,
                            source_chat_id: Some(Some(source.chat_id.clone())),
                            source_node_range: Some(Some(source.id.clone())),
                            confidence_bps: op.confidence_bps,
                            salience_bps: op.salience_bps,
                        },
                    )?;
                    // CAS writes a new active row. Edges in this same plan
                    // refer to the prior ID that was visible in the prompt.
                    replacements.insert(id, updated.id.clone());
                    result.memories_updated += 1;
                    result
                        .changes
                        .push(json!({"kind":"memory_updated","memory_id":updated.id,
                        "layer":updated.layer.as_str(),"version":updated.version}));
                }
                "create" => {
                    let created = MemoryRepo::create_memory_tx(
                        tx,
                        WriteActor::Dream,
                        CreateMemory {
                            layer,
                            title: op.title.unwrap_or_default(),
                            summary_text,
                            detail_text: op.detail_text.unwrap_or_default(),
                            tags: op.tags.unwrap_or_default(),
                            user_locked: false,
                            source_chat_id: Some(source.chat_id.clone()),
                            source_node_range: Some(source.id.clone()),
                            confidence_bps: op.confidence_bps.unwrap_or(8_000),
                            salience_bps: op.salience_bps.unwrap_or(7_000),
                        },
                    )?;
                    result.memories_created += 1;
                    result
                        .changes
                        .push(json!({"kind":"memory_created","memory_id":created.id,
                        "layer":created.layer.as_str(),"anchor":created.anchor_handle}));
                }
                _ => return Err(invalid("unknown memory action")),
            }
        }
        for mut edge in plan.mesh_edges {
            self.check_endpoint(&edge.from_kind, &edge.from_id)?;
            self.check_endpoint(&edge.to_kind, &edge.to_id)?;
            if edge.from_kind == "memory"
                && let Some(id) = replacements.get(&edge.from_id)
            {
                edge.from_id.clone_from(id);
            }
            if edge.to_kind == "memory"
                && let Some(id) = replacements.get(&edge.to_id)
            {
                edge.to_id.clone_from(id);
            }
            let saved = MemoryRepo::upsert_mesh_edge_tx(
                tx,
                UpsertMemoryMeshEdge {
                    from_kind: edge.from_kind,
                    from_id: edge.from_id,
                    to_kind: edge.to_kind,
                    to_id: edge.to_id,
                    relation_type: edge.relation_type,
                    rationale: edge.rationale,
                    weight_bps: edge.weight_bps.unwrap_or(6_500),
                    created_by: "dream".into(),
                },
            )?;
            result.edges_created += 1;
            result
                .changes
                .push(json!({"kind":"mesh_edge_upserted","edge_id":saved.id}));
        }
        for op in plan.thinking_threads {
            let source = self.source(op.source_chat_id.as_deref(), op.source_node_id.as_deref())?;
            let delta = op
                .viewpoint_delta
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(|| invalid("missing thinking thread entry"))?;
            let tid = if let Some(id) = op.thread_id.filter(|s| !s.trim().is_empty()) {
                let version = *self.threads.get(&id).ok_or_else(|| stale(&id))?;
                let updated = MemoryRepo::update_thinking_thread_cas_tx(
                    tx,
                    id,
                    WriteActor::Dream,
                    UpdateThinkingThread {
                        expected_version: version,
                        summary_line: op.summary_line.filter(|s| !s.trim().is_empty()),
                        ..Default::default()
                    },
                )?;
                if updated.status != ThinkingThreadStatus::Active {
                    return Err(stale(&updated.id));
                }
                updated.id
            } else {
                MemoryRepo::create_thinking_thread_tx(
                    tx,
                    CreateThinkingThread {
                        topic: op.topic.ok_or_else(|| invalid("missing thread topic"))?,
                        slug: None,
                        summary_line: op.summary_line.unwrap_or_default(),
                        user_locked: false,
                    },
                )?
                .id
            };
            MemoryRepo::append_thinking_entry_tx(
                tx,
                AppendThinkingEntry {
                    thread_id: tid.clone(),
                    occurred_at_ms: None,
                    viewpoint_delta: delta,
                    source_chat_id: Some(source.chat_id.clone()),
                    source_node_id: Some(source.id.clone()),
                    anchor_ref: op.anchor_ref,
                },
            )?;
            result.threads_updated += 1;
            result
                .changes
                .push(json!({"kind":"thinking_thread_updated","thread_id":tid}));
        }
        for op in plan.chat_titles {
            let s = self
                .sources
                .iter()
                .find(|s| s.chat_id == op.chat_id)
                .ok_or_else(|| invalid("unknown title target"))?;
            let title = op.title.trim();
            if title.is_empty() {
                return Err(invalid("empty chat title"));
            }
            // A manual rename or title lock always wins. Losing a title
            // suggestion is intentional and independent of the memory writes.
            if !s.title_locked
                && tx.execute(
                    "UPDATE chats SET title=?2, updated_at_ms=?3
                 WHERE id=?1 AND title_locked=0 AND title=?4 AND do_not_remember=0",
                    params![s.chat_id, title, u64_to_i64(now_epoch_ms()), s.title],
                )? == 1
            {
                result.titles_updated += 1;
                result
                    .changes
                    .push(json!({"kind":"chat_title_updated","chat_id":op.chat_id,"title":title}));
            } else {
                result
                    .changes
                    .push(json!({"kind":"chat_title_skipped","chat_id":op.chat_id}));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamConsolidationPlan {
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

/// The index is optional background. Read only the excerpts that fit beside
/// the source text, never entire memory detail bodies or hidden source chats.
pub struct DreamIndexEntry {
    pub id: String,
    pub version: u64,
    pub locked: bool,
    pub layer: String,
    pub title: String,
    pub summary: String,
    pub is_thread: bool,
}

impl MemoryRepo {
    pub async fn dream_index(&self, mut bytes: usize) -> StorageResult<Vec<DreamIndexEntry>> {
        if bytes == 0 {
            return Ok(Vec::new());
        }
        self.db
            .read_background(move |conn| {
                let sql = format!(
                    "SELECT m.id, m.version, m.user_locked, m.layer, substr(m.title,1,80),
                        substr(m.summary_text,1,240), 0
                   FROM memories m
                  WHERE {MEMORY_INDEX}
                  UNION ALL
                 SELECT t.id, t.version, t.user_locked, 'thinking_thread', substr(t.topic,1,80),
                        substr(t.summary_line,1,200), 1
                   FROM thinking_threads t
                  WHERE {THREAD_INDEX}"
                );
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query([])?;
                let mut entries = Vec::new();
                while let Some(row) = rows.next()? {
                    let item = DreamIndexEntry {
                        id: row.get(0)?,
                        version: row.get(1)?,
                        locked: row.get(2)?,
                        layer: row.get(3)?,
                        title: row.get(4)?,
                        summary: row.get(5)?,
                        is_thread: row.get(6)?,
                    };
                    let size = item.id.len()
                        + item.layer.len()
                        + item.title.len()
                        + item.summary.len()
                        + 96;
                    if size > bytes {
                        break;
                    }
                    bytes -= size;
                    entries.push(item);
                }
                Ok(entries)
            })
            .await
    }
}
