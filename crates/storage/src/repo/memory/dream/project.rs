//! Per-Chat-project digests. The project ID comes exclusively from the live
//! source relation, never from a model response or the currently selected UI.
use super::*;
use serde::Serialize;
use std::sync::Arc;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatProjectMemory {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub content: String,
    pub created_at_ms: u64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectDreamPlan {
    project_memories: Vec<ProjectDigest>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectDigest {
    title: String,
    content: String,
    source_node_ids: Vec<String>,
}

pub struct ProjectDreamBatch {
    project_id: String,
    sources: Vec<DreamSource>,
}

impl ProjectDreamBatch {
    pub fn project_id(&self) -> &str {
        &self.project_id
    }

    pub fn sources(&self) -> &[DreamSource] {
        &self.sources
    }

    fn validate(&self, conn: &Connection, run_id: &str) -> StorageResult<()> {
        validate_run(conn, run_id, &self.sources)?;
        let mut check = conn.prepare_cached(
            "SELECT 1 FROM chat_project_dream_sources s
             JOIN chat_project_dream_progress q
               ON q.node_id = s.node_id AND q.project_id = s.project_id
             WHERE s.project_id = ?1 AND s.node_id = ?2 AND s.chat_id = ?3
               AND s.seq = ?4 AND s.created_at_ms = ?5 AND s.role = ?6
               AND q.byte_offset = ?7 AND q.complete = 0
               AND length(CAST(s.content_text AS BLOB)) = ?8
               AND substr(CAST(s.content_text AS BLOB), ?7 + 1, ?9) = ?10",
        )?;
        for s in &self.sources {
            let raw_bytes = s.raw_slice.as_deref().unwrap_or(&s.text).as_bytes();
            if raw_bytes.is_empty()
                || !check.exists(params![
                    self.project_id,
                    s.id,
                    s.chat_id,
                    s.seq,
                    u64_to_i64(s.created_at_ms),
                    s.role.as_str(),
                    s.offset,
                    s.total_bytes,
                    raw_bytes.len(),
                    raw_bytes,
                ])?
            {
                return Err(stale(&s.id));
            }
        }
        Ok(())
    }

    fn apply(&self, tx: &Transaction<'_>, plan: ProjectDreamPlan) -> StorageResult<FinishDreamRun> {
        let mut result = FinishDreamRun::default();
        let allowed: HashSet<&str> = self.sources.iter().map(|s| s.id.as_str()).collect();
        let mut insert = tx.prepare_cached(
            "INSERT INTO chat_project_memories(id, project_id, title, content, created_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        let mut cite = tx.prepare_cached(
            "INSERT INTO chat_project_memory_sources(memory_id, node_id) VALUES (?1, ?2)",
        )?;
        let now = u64_to_i64(now_epoch_ms());
        for digest in plan.project_memories {
            let title = digest.title.trim();
            let content = digest.content.trim();
            if title.is_empty() || content.is_empty() || digest.source_node_ids.is_empty() {
                return Err(invalid("empty project memory or missing citations"));
            }
            let id = new_id("cpm");
            insert.execute(params![id, self.project_id, title, content, now])?;
            let mut cited = HashSet::new();
            for node in &digest.source_node_ids {
                if !allowed.contains(node.as_str()) {
                    return Err(invalid("project citation is outside the submitted batch"));
                }
                if cited.insert(node) {
                    cite.execute(params![id, node])?;
                }
            }
            result.memories_created += 1;
            result.changes.push(json!({
                "kind":"chat_project_memory_created", "project_id":self.project_id, "memory_id":id,
            }));
        }
        let mut advance = tx.prepare_cached(
            "UPDATE chat_project_dream_progress SET byte_offset = ?4, complete = ?5
             WHERE node_id = ?1 AND project_id = ?2 AND byte_offset = ?3 AND complete = 0",
        )?;
        let mut completed = 0;
        for s in &self.sources {
            let done = s.end() == s.total_bytes;
            if advance.execute(params![s.id, self.project_id, s.offset, s.end(), done])? != 1 {
                return Err(stale(&s.id));
            }
            if done {
                completed += 1;
            }
        }
        // Keep personal nodes_digested meaningful when both passes read a turn.
        result.changes.push(json!({
            "kind":"chat_project_dream_progress", "project_id":self.project_id,
            "nodes_completed":completed, "fragments":self.sources.len(),
        }));
        Ok(result)
    }
}

impl MemoryRepo {
    /// The partial index lets a long import rotate across projects without
    /// rereading past digests or sorting large source bodies. Both lookups
    /// use one snapshot, released before the provider is contacted.
    pub async fn project_dream_sources(
        &self,
        watermark: i64,
        after: Option<&str>,
        bytes: usize,
    ) -> StorageResult<Option<ProjectDreamBatch>> {
        let after = after.map(str::to_owned);
        self.db
            .read_background(move |conn| {
                let tx = conn.unchecked_transaction()?;
                let mut select = tx.prepare_cached(
                    "SELECT q.project_id FROM chat_project_dream_progress q
                 INDEXED BY idx_chat_project_dream_pending
                 CROSS JOIN chat_project_dream_sources s
                 WHERE q.complete = 0 AND q.project_id > ?1 AND s.node_rowid <= ?2
                   AND s.node_id = q.node_id AND s.project_id = q.project_id
                 ORDER BY q.project_id, q.created_at_ms, q.seq, q.node_id LIMIT 1",
                )?;
                let mut next = |cursor: &str| -> rusqlite::Result<Option<String>> {
                    select
                        .query_row(params![cursor, watermark], |r| r.get(0))
                        .optional()
                };
                let mut project_id = next(after.as_deref().unwrap_or_default())?;
                if project_id.is_none() && after.is_some() {
                    project_id = next("")?;
                }
                let Some(project_id) = project_id else {
                    return Ok(None);
                };
                let mut stmt = tx.prepare_cached(
                    "SELECT s.node_id, s.chat_id, s.role, s.created_at_ms, s.seq, '', 0,
                        q.byte_offset, s.content_text, n.metadata_json
                 FROM chat_project_dream_progress q INDEXED BY idx_chat_project_dream_pending
                 CROSS JOIN chat_project_dream_sources s
                 JOIN chat_nodes n ON n.id = s.node_id
                 WHERE q.complete = 0 AND q.project_id = ?1 AND s.node_rowid <= ?2
                   AND s.node_id = q.node_id AND s.project_id = q.project_id
                 ORDER BY q.created_at_ms, q.seq, q.node_id",
                )?;
                let mut rows = stmt.query(params![project_id, watermark])?;
                let sources = read_dream_sources(&mut rows, bytes)?;
                Ok(Some(ProjectDreamBatch {
                    project_id,
                    sources,
                }))
            })
            .await
    }

    pub async fn project_dream_sources_current(
        &self,
        run_id: &str,
        batch: Arc<ProjectDreamBatch>,
    ) -> StorageResult<()> {
        let run_id = run_id.to_owned();
        self.db
            .read_background(move |conn| {
                let tx = conn.unchecked_transaction()?;
                batch.validate(&tx, &run_id)
            })
            .await
    }

    pub async fn commit_project_dream_batch(
        &self,
        run_id: &str,
        batch: Arc<ProjectDreamBatch>,
        plan: ProjectDreamPlan,
        cancelled: impl Fn() -> bool + Send + 'static,
    ) -> StorageResult<FinishDreamRun> {
        let run_id = run_id.to_owned();
        self.db
            .write_tx(move |tx| {
                if cancelled() {
                    return Err(stale(&run_id));
                }
                batch.validate(tx, &run_id)?;
                let result = batch.apply(tx, plan)?;
                if cancelled() {
                    return Err(stale(&run_id));
                }
                Ok(result)
            })
            .await
    }

    /// Shared by settings and model prompts. If even one citation is no
    /// longer eligible, the entire memory is excluded from the next read.
    pub async fn chat_project_memories(
        &self,
        project_id: &str,
    ) -> StorageResult<Vec<ChatProjectMemory>> {
        let project_id = project_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare_cached(
                    "SELECT m.id, m.project_id, m.title, m.content, m.created_at_ms
                 FROM chat_project_memories m
                 WHERE m.project_id = ?1
                   AND EXISTS (SELECT 1 FROM chat_project_memory_sources r WHERE r.memory_id = m.id)
                   AND NOT EXISTS (
                       SELECT 1 FROM chat_project_memory_sources r WHERE r.memory_id = m.id
                         AND NOT EXISTS (
                             SELECT 1 FROM chat_project_dream_sources s
                             WHERE s.node_id = r.node_id AND s.project_id = m.project_id))
                 ORDER BY m.created_at_ms DESC, m.id",
                )?;
                let rows = stmt.query_map([project_id], |r| {
                    Ok(ChatProjectMemory {
                        id: r.get(0)?,
                        project_id: r.get(1)?,
                        title: r.get(2)?,
                        content: r.get(3)?,
                        created_at_ms: i64_to_u64(r.get(4)?),
                    })
                })?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .await
    }

    pub async fn delete_chat_project_memory(
        &self,
        project_id: &str,
        memory_id: &str,
    ) -> StorageResult<bool> {
        let project_id = project_id.to_owned();
        let memory_id = memory_id.to_owned();
        self.db
            .write_tx(move |tx| {
                Ok(tx.execute(
                    "DELETE FROM chat_project_memories WHERE project_id = ?1 AND id = ?2
                   AND EXISTS (SELECT 1 FROM projects WHERE id = ?1 AND project_kind = 'chat')",
                    params![project_id, memory_id],
                )? == 1)
            })
            .await
    }
}
