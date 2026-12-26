//! Work receives a project-bound repository view only. Both search and direct
//! continuation recheck the active version and project on every read.
use super::*;
use crate::fts::{FtsMatchMode, compile_fts_query};

pub enum ProjectMemoryLookup {
    /// Rank by the prompt without excluding unmatched or locked rows.
    Context(String),
    List,
    Search(String),
    Read { id: String, start_byte: usize },
}

pub struct ProjectMemoryChunk {
    pub id: String,
    pub category: String,
    pub title: String,
    pub locked: bool,
    pub content: String,
    pub next_byte: Option<usize>,
}

impl ProjectsRepo {
    /// Restrict the sort to IDs and scores. Text is hydrated for this page
    /// only, then sliced from the SQLite row without cloning entire documents.
    pub async fn project_memory_page(
        &self,
        project_id: &str,
        lookup: ProjectMemoryLookup,
        offset: usize,
        count: usize,
        bytes_per_item: usize,
    ) -> StorageResult<Vec<ProjectMemoryChunk>> {
        let project = project_id.to_string();
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let count = i64::try_from(count).unwrap_or(i64::MAX);
        self.db.read_interactive(move |conn| {
            let mut result = Vec::new();
            if let ProjectMemoryLookup::Read { id, start_byte } = lookup {
                let mut stmt = conn.prepare_cached(
                    "SELECT id, category, title, user_locked, content FROM project_memories
                     WHERE project_id = ?1 AND id = ?2 AND status = 'active'"
                )?;
                let mut rows = stmt.query(params![project, id])?;
                if let Some(row) = rows.next()? {
                    result.push(chunk(row, start_byte, bytes_per_item)?);
                }
                return Ok(result);
            }

            let filter = matches!(lookup, ProjectMemoryLookup::Search(_));
            let query = match lookup {
                ProjectMemoryLookup::Context(q) | ProjectMemoryLookup::Search(q) =>
                    compile_fts_query(&q, FtsMatchMode::RelaxedOr),
                _ => None,
            };
            if filter && query.is_none() {
                return Ok(result);
            }
            let mut stmt = conn.prepare_cached(
                "WITH matches AS MATERIALIZED (
                    SELECT entity_id, bm25(search_fts,0,0,0,0,3,1) AS score
                    FROM search_fts WHERE ?2 IS NOT NULL AND search_fts MATCH ?2
                      AND entity_kind = 'project_memory' AND scope_id = ?1
                 ), page AS MATERIALIZED (
                    SELECT p.id, p.user_locked, p.updated_at_ms, coalesce(matches.score,0) AS score
                    FROM project_memories p LEFT JOIN matches ON matches.entity_id = p.id
                    WHERE p.project_id = ?1 AND p.status = 'active'
                      AND (?3 = 0 OR matches.entity_id IS NOT NULL)
                    ORDER BY p.user_locked DESC, score, p.updated_at_ms DESC, p.id
                    LIMIT ?4 OFFSET ?5
                 )
                 SELECT p.id, p.category, p.title, p.user_locked, p.content
                 FROM page JOIN project_memories p ON p.id = page.id
                 ORDER BY page.user_locked DESC, page.score, page.updated_at_ms DESC, page.id"
            )?;
            let mut rows = stmt.query(params![project, query, filter, count, offset])?;
            while let Some(row) = rows.next()? {
                result.push(chunk(row, 0, bytes_per_item)?);
            }
            Ok(result)
        }).await
    }
}

fn chunk(row: &Row<'_>, start: usize, bytes: usize) -> StorageResult<ProjectMemoryChunk> {
    // SQLite stores these columns as UTF-8. Invalid offset requests must not
    // silently restart at byte zero or skip part of a multibyte character.
    let text = |index| -> StorageResult<&str> {
        row.get_ref(index)?.as_str().map_err(|e| StorageError::InvalidArgument(e.to_string()))
    };
    let value = text(4)?;
    let tail = value.get(start..).ok_or_else(|| StorageError::InvalidArgument(
        "Invalid UTF-8 start_byte. Use the next_byte from this memory version.".into()
    ))?;
    let content = openo1_protocol::take_bytes_at_char_boundary(tail, bytes.max(4));
    Ok(ProjectMemoryChunk {
        id: row.get(0)?,
        category: openo1_protocol::take_bytes_at_char_boundary(text(1)?, 96).to_owned(),
        title: openo1_protocol::take_bytes_at_char_boundary(text(2)?, 320).to_owned(),
        locked: row.get(3)?,
        content: content.to_owned(),
        next_byte: (content.len() < tail.len()).then_some(start + content.len()),
    })
}
