//! Cursor-based continuation for the Chat tool. Never materialize the bodies
//! of earlier search results or allow a caller's offset to size a buffer.
use super::*;

impl MemoryRepo {
    pub async fn recall_chat_page(
        &self,
        mut req: RecallRequest,
        offset: usize,
    ) -> StorageResult<Vec<RecallHit>> {
        req.entity_kinds
            .retain(|kind| *kind != RecallEntityKind::ProjectMemory);
        let limit = req.limit.clamp(1, 100);
        self.db.read_interactive(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let mut skip = offset;
            let mut hits = Vec::with_capacity(limit);
            let mut direct = HashSet::new();
            for reference in &req.refs {
                let reference = reference.trim().trim_matches(['[', ']']);
                if reference.is_empty() { continue; }
                if let Some(hit) = resolve_direct_ref(
                    &tx, reference, &req.entity_kinds, req.scope_id.as_deref(), &req.layers,
                )? && direct.insert((hit.entity_kind, hit.entity_id.clone())) {
                    if skip > 0 {
                        skip -= 1;
                    } else {
                        hits.push(hit);
                        if hits.len() >= limit { return Ok(hits); }
                    }
                }
            }
            let Some(query) = req.query.as_deref().filter(|q| !q.trim().is_empty()) else {
                return Ok(hits);
            };
            if req.entity_kinds.is_empty() { return Ok(hits); }
            for mode in [FtsMatchMode::StrictAnd, FtsMatchMode::RelaxedOr] {
                let Some(expr) = compile_fts_query(query, mode) else { continue };
                let (filter, mut params) = build_fts_search_filter(
                    &expr, &req.entity_kinds, req.scope_id.as_deref(), &req.layers,
                );
                // Filter stale records before OFFSET. One FTS row per entity
                // is guaranteed by search_fts_map. Direct hits precede FTS.
                let mut sql = format!(
                    "SELECT entity_kind, entity_id, bm25(search_fts,0,0,0,0,3,1) AS score
                     FROM search_fts WHERE {filter} AND CASE entity_kind
                       WHEN 'memory' THEN EXISTS (SELECT 1 FROM memories m
                            WHERE m.id=search_fts.entity_id AND m.status='active')
                       WHEN 'chat_node' THEN EXISTS (SELECT 1 FROM chat_nodes n JOIN chats c ON c.id=n.chat_id
                            WHERE n.id=search_fts.entity_id AND n.visibility='visible'
                              AND n.branch_role='active' AND c.temporary=0)
                       WHEN 'thinking_entry' THEN EXISTS (SELECT 1 FROM thinking_thread_entries e
                            WHERE e.id=search_fts.entity_id)
                       ELSE 0 END"
                );
                if !direct.is_empty() {
                    let ids = direct.iter().map(|(_, id)| id).collect::<Vec<_>>();
                    params.push(Value::Text(serde_json::to_string(&ids)?));
                    sql.push_str(" AND entity_id NOT IN (SELECT value FROM json_each(?))");
                }
                // An empty last page of strict results must not unexpectedly
                // switch to relaxed search and duplicate prior results.
                if skip > 0 && matches!(mode, FtsMatchMode::StrictAnd)
                    && req.fallback_relaxed_or
                    && !tx.prepare(&format!("{sql} LIMIT 1"))?.exists(rusqlite::params_from_iter(&params))?
                {
                    continue;
                }
                sql.push_str(" ORDER BY score, entity_kind, entity_id LIMIT ? OFFSET ?");
                params.push(Value::Integer((limit - hits.len()) as i64));
                params.push(Value::Integer(i64::try_from(skip).unwrap_or(i64::MAX)));
                let mut stmt = tx.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
                let mut candidates = Vec::new();
                while let Some(row) = rows.next()? {
                    let Some(kind) = RecallEntityKind::parse(&row.get::<_,String>(0)?) else { continue };
                    candidates.push((kind, row.get(1)?, bm25_to_relevance_bps(row.get(2)?)));
                }
                if !candidates.is_empty() || !req.fallback_relaxed_or || skip > 0 {
                    hits.extend(hydrate_recall_hits_batch(&tx, &candidates)?);
                    break;
                }
            }
            Ok(hits)
        }).await
    }
}
