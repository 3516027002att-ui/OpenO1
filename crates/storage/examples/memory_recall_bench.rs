use std::collections::HashMap;
use std::hint::black_box;
use std::time::Duration;
use std::time::Instant;

use openo1_storage::CreateMemory;
use openo1_storage::FtsMatchMode;
use openo1_storage::MemoryLayer;
use openo1_storage::RecallEntityKind;
use openo1_storage::RecallHit;
use openo1_storage::RecallRequest;
use openo1_storage::Storage;
use openo1_storage::StorageResult;
use openo1_storage::WriteActor;
use openo1_storage::compile_fts_query;
use openo1_storage::db::ReadPriority;
use openo1_storage::fts::bm25_to_relevance_bps;
use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::params;

const QUERY: &str = "recallmarker";
type MemoryRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
    i64,
);

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let record_count = std::env::var("OPENO1_BENCH_RECORDS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1_000)
        .max(1);
    let sample_count = std::env::var("OPENO1_BENCH_SAMPLES")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(30)
        .max(1);
    let result_limit = std::env::var("OPENO1_BENCH_LIMIT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(12)
        .clamp(1, 100);
    let match_stride = std::env::var("OPENO1_BENCH_MATCH_STRIDE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(10)
        .max(1);

    let temp = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(temp.path())?;
    let seed_started = Instant::now();
    for index in 0..record_count {
        storage
            .memory()
            .create_memory(
                WriteActor::User,
                CreateMemory {
                    layer: MemoryLayer::LP1,
                    title: format!("Recall benchmark record {index}"),
                    summary_text: if index % match_stride == 0 {
                        format!("{QUERY} benchmark record {index}")
                    } else {
                        format!("ordinary benchmark record {index}")
                    },
                    detail_text: "fixed payload for recall hydration comparison".to_string(),
                    tags: Vec::new(),
                    user_locked: false,
                    source_chat_id: None,
                    source_node_range: None,
                    confidence_bps: 10_000,
                    salience_bps: 10_000,
                },
            )
            .await?;
    }
    let seed_elapsed = seed_started.elapsed();

    let request = RecallRequest {
        query: Some(QUERY.to_string()),
        entity_kinds: vec![RecallEntityKind::Memory],
        limit: result_limit,
        fallback_relaxed_or: false,
        ..RecallRequest::default()
    };
    let default_kinds_request = RecallRequest {
        query: Some(QUERY.to_string()),
        limit: result_limit,
        fallback_relaxed_or: false,
        ..RecallRequest::default()
    };
    let expected_hits = record_count.div_ceil(match_stride).min(result_limit);
    let fts_query = compile_fts_query(QUERY, FtsMatchMode::StrictAnd)
        .ok_or("benchmark query produced no FTS expression")?;

    for _ in 0..2 {
        let production_hits = storage.memory().recall(request.clone()).await?;
        let default_kinds_hits = storage
            .memory()
            .recall(default_kinds_request.clone())
            .await?;
        let batched_hits = batched_recall(&storage, fts_query.clone(), result_limit).await?;
        let joined_hits = joined_recall(&storage, fts_query.clone(), result_limit).await?;
        let naive_hits = naive_recall(&storage, fts_query.clone(), result_limit).await?;
        if production_hits.len() != expected_hits
            || naive_hits != expected_hits
            || production_hits != batched_hits
            || production_hits != joined_hits
            || default_kinds_hits != production_hits
        {
            return Err(format!(
                "benchmark implementations differ or returned the wrong count: memory_only={}, default_kinds={}, batched={}, joined={}, naive={}, expected={expected_hits}",
                production_hits.len(),
                default_kinds_hits.len(),
                batched_hits.len(),
                joined_hits.len(),
                naive_hits,
            )
            .into());
        }
    }

    let mut batched_samples = Vec::with_capacity(sample_count);
    let mut naive_samples = Vec::with_capacity(sample_count);
    let mut production_samples = Vec::with_capacity(sample_count);
    let mut default_kinds_samples = Vec::with_capacity(sample_count);
    for sample in 0..sample_count {
        match sample % 3 {
            0 => {
                time_batched(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut batched_samples,
                )
                .await?;
                time_naive(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut naive_samples,
                )
                .await?;
                time_production(
                    &storage,
                    request.clone(),
                    expected_hits,
                    &mut production_samples,
                )
                .await?;
                time_default_kinds(
                    &storage,
                    default_kinds_request.clone(),
                    expected_hits,
                    &mut default_kinds_samples,
                )
                .await?;
            }
            1 => {
                time_naive(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut naive_samples,
                )
                .await?;
                time_production(
                    &storage,
                    request.clone(),
                    expected_hits,
                    &mut production_samples,
                )
                .await?;
                time_batched(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut batched_samples,
                )
                .await?;
                time_default_kinds(
                    &storage,
                    default_kinds_request.clone(),
                    expected_hits,
                    &mut default_kinds_samples,
                )
                .await?;
            }
            _ => {
                time_batched(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut batched_samples,
                )
                .await?;
                time_production(
                    &storage,
                    request.clone(),
                    expected_hits,
                    &mut production_samples,
                )
                .await?;
                time_naive(
                    &storage,
                    fts_query.clone(),
                    result_limit,
                    expected_hits,
                    &mut naive_samples,
                )
                .await?;
                time_default_kinds(
                    &storage,
                    default_kinds_request.clone(),
                    expected_hits,
                    &mut default_kinds_samples,
                )
                .await?;
            }
        }
    }

    batched_samples.sort_unstable();
    naive_samples.sort_unstable();
    production_samples.sort_unstable();
    default_kinds_samples.sort_unstable();
    println!(
        "memory_recall records={record_count} match_stride={match_stride} result_limit={result_limit} samples={sample_count} seed={:.3}s batch_hydrate_reference_p50={:.3}ms batch_hydrate_reference_p95={:.3}ms naive_n_plus_1_p50={:.3}ms naive_n_plus_1_p95={:.3}ms production_memory_only_join_p50={:.3}ms production_memory_only_join_p95={:.3}ms production_default_kinds_p50={:.3}ms production_default_kinds_p95={:.3}ms",
        seed_elapsed.as_secs_f64(),
        percentile(&batched_samples, 50).as_secs_f64() * 1_000.0,
        percentile(&batched_samples, 95).as_secs_f64() * 1_000.0,
        percentile(&naive_samples, 50).as_secs_f64() * 1_000.0,
        percentile(&naive_samples, 95).as_secs_f64() * 1_000.0,
        percentile(&production_samples, 50).as_secs_f64() * 1_000.0,
        percentile(&production_samples, 95).as_secs_f64() * 1_000.0,
        percentile(&default_kinds_samples, 50).as_secs_f64() * 1_000.0,
        percentile(&default_kinds_samples, 95).as_secs_f64() * 1_000.0,
    );
    storage.shutdown().await?;
    Ok(())
}

async fn time_batched(
    storage: &Storage,
    fts_query: String,
    result_limit: usize,
    expected_hits: usize,
    samples: &mut Vec<Duration>,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let hits = batched_recall(storage, fts_query, result_limit).await?;
    let elapsed = started.elapsed();
    if hits.len() != expected_hits {
        return Err(format!(
            "batched recall returned {} hits, expected {expected_hits}",
            hits.len()
        )
        .into());
    }
    black_box(hits);
    samples.push(elapsed);
    Ok(())
}

async fn time_naive(
    storage: &Storage,
    fts_query: String,
    result_limit: usize,
    expected_hits: usize,
    samples: &mut Vec<Duration>,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let hits = naive_recall(storage, fts_query, result_limit).await?;
    let elapsed = started.elapsed();
    if hits != expected_hits {
        return Err(format!("naive recall returned {hits} hits, expected {expected_hits}").into());
    }
    black_box(hits);
    samples.push(elapsed);
    Ok(())
}

async fn time_production(
    storage: &Storage,
    request: RecallRequest,
    expected_hits: usize,
    samples: &mut Vec<Duration>,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let hits = storage.memory().recall(request).await?;
    let elapsed = started.elapsed();
    if hits.len() != expected_hits {
        return Err(format!(
            "joined recall returned {} hits, expected {expected_hits}",
            hits.len()
        )
        .into());
    }
    black_box(hits);
    samples.push(elapsed);
    Ok(())
}

async fn time_default_kinds(
    storage: &Storage,
    request: RecallRequest,
    expected_hits: usize,
    samples: &mut Vec<Duration>,
) -> Result<(), Box<dyn std::error::Error>> {
    let started = Instant::now();
    let hits = storage.memory().recall(request).await?;
    let elapsed = started.elapsed();
    if hits.len() != expected_hits {
        return Err(format!(
            "default-kind recall returned {} hits, expected {expected_hits}",
            hits.len()
        )
        .into());
    }
    black_box(hits);
    samples.push(elapsed);
    Ok(())
}

/// Replays the grouped batch hydrator as a reference using the same read pool and FTS query.
async fn batched_recall(
    storage: &Storage,
    fts_query: String,
    result_limit: usize,
) -> StorageResult<Vec<RecallHit>> {
    storage
        .db()
        .read(ReadPriority::Interactive, move |conn| {
            let fetch_cap = result_limit.clamp(16, 400);
            let candidates = {
                let mut stmt = conn.prepare(
                    "SELECT search_fts.entity_kind, search_fts.entity_id,
                                bm25(search_fts, 0.0, 0.0, 0.0, 0.0, 3.0, 1.0) AS rank_score
                     FROM search_fts
                         WHERE search_fts MATCH ?1 AND search_fts.entity_kind IN (?2)
                         ORDER BY rank_score ASC LIMIT ?3",
                )?;
                stmt.query_map(
                    params![
                        fts_query,
                        RecallEntityKind::Memory.as_str(),
                        fetch_cap as i64
                    ],
                    |row| {
                        Ok((
                            row.get::<_, String>(1)?,
                            bm25_to_relevance_bps(row.get::<_, f64>(2)?),
                        ))
                    },
                )?
                .take(result_limit)
                .collect::<Result<Vec<_>, _>>()?
            };
            let mut candidate_by_id = HashMap::with_capacity(candidates.len());
            let mut ids = Vec::with_capacity(candidates.len());
            for (index, (id, relevance)) in candidates.iter().enumerate() {
                ids.push(id.as_str());
                candidate_by_id.insert(id.as_str(), (index, *relevance));
            }
            if ids.is_empty() {
                return Ok(Vec::new());
            }

            let placeholders = std::iter::repeat_n("?", ids.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id, layer, anchor_handle, title, summary_text, detail_text,
                        source_chat_id, created_at_ms
                 FROM memories WHERE status = 'active' AND id IN ({placeholders})"
            );
            let values = ids
                .iter()
                .map(|id| rusqlite::types::Value::Text((*id).to_string()))
                .collect::<Vec<_>>();
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(values), |row| {
                let id: String = row.get(0)?;
                let (candidate_index, relevance_bps) = candidate_by_id
                    .get(id.as_str())
                    .copied()
                    .ok_or(rusqlite::Error::QueryReturnedNoRows)?;
                let summary: String = row.get(4)?;
                let detail: String = row.get(5)?;
                let scope: Option<String> = row.get(6)?;
                let created: i64 = row.get(7)?;
                let hit = RecallHit {
                    entity_kind: RecallEntityKind::Memory,
                    entity_id: id,
                    scope_id: scope.unwrap_or_else(|| "global".to_string()),
                    layer: row.get(1)?,
                    anchor_handle: Some(row.get(2)?),
                    title: row.get(3)?,
                    content: if detail.is_empty() {
                        summary
                    } else {
                        format!("{summary}\n{detail}")
                    },
                    relevance_bps,
                    matched_by_ref: false,
                    created_at_ms: u64::try_from(created).unwrap_or(0),
                };
                Ok((candidate_index, hit))
            })?;
            let mut hits = rows.collect::<Result<Vec<_>, _>>()?;
            hits.sort_unstable_by_key(|(candidate_index, _)| *candidate_index);
            Ok(hits.into_iter().map(|(_, hit)| hit).collect())
        })
        .await
}

/// Verifies that the joined SQL reference returns the same memory hits on this all-active fixture.
async fn naive_recall(
    storage: &Storage,
    fts_query: String,
    result_limit: usize,
) -> StorageResult<usize> {
    storage
        .db()
        .read(ReadPriority::Interactive, move |conn| {
            naive_recall_on_connection(conn, &fts_query, result_limit)
        })
        .await
}

async fn joined_recall(
    storage: &Storage,
    fts_query: String,
    result_limit: usize,
) -> StorageResult<Vec<RecallHit>> {
    storage
        .db()
        .read(ReadPriority::Interactive, move |conn| {
            let mut stmt = conn.prepare(
                "WITH candidates AS (
                     SELECT entity_id,
                            bm25(search_fts, 0.0, 0.0, 0.0, 0.0, 3.0, 1.0) AS rank_score
                     FROM search_fts
                     WHERE search_fts MATCH ?1 AND entity_kind = 'memory'
                     ORDER BY rank_score ASC
                     LIMIT ?2
                 )
                 SELECT m.id, m.layer, m.anchor_handle, m.title, m.summary_text,
                        m.detail_text, m.source_chat_id, m.created_at_ms,
                        candidates.rank_score
                 FROM candidates
                 JOIN memories m ON m.id = candidates.entity_id AND m.status = 'active'
                 ORDER BY candidates.rank_score ASC",
            )?;
            let rows = stmt.query_map(params![fts_query, result_limit as i64], |row| {
                let summary: String = row.get(4)?;
                let detail: String = row.get(5)?;
                let scope: Option<String> = row.get(6)?;
                let created: i64 = row.get(7)?;
                let bm25_raw: f64 = row.get(8)?;
                Ok(RecallHit {
                    entity_kind: RecallEntityKind::Memory,
                    entity_id: row.get(0)?,
                    scope_id: scope.unwrap_or_else(|| "global".to_string()),
                    layer: row.get(1)?,
                    anchor_handle: Some(row.get(2)?),
                    title: row.get(3)?,
                    content: if detail.is_empty() {
                        summary
                    } else {
                        format!("{summary}\n{detail}")
                    },
                    relevance_bps: bm25_to_relevance_bps(bm25_raw),
                    matched_by_ref: false,
                    created_at_ms: u64::try_from(created).unwrap_or(0),
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .await
}

fn naive_recall_on_connection(
    conn: &Connection,
    fts_query: &str,
    result_limit: usize,
) -> StorageResult<usize> {
    let candidate_ids = {
        let mut stmt = conn.prepare(
            "SELECT entity_id, bm25(search_fts, 0.0, 0.0, 0.0, 0.0, 3.0, 1.0) AS rank_score
             FROM search_fts
             WHERE search_fts MATCH ?1 AND entity_kind = 'memory'
             ORDER BY rank_score ASC LIMIT ?2",
        )?;
        stmt.query_map(params![fts_query, result_limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };

    let mut hits = Vec::with_capacity(candidate_ids.len());
    for (id, bm25_raw) in candidate_ids {
        let hit: Option<MemoryRow> = conn
            .query_row(
                "SELECT id, layer, anchor_handle, title, summary_text, detail_text,
                        source_chat_id, created_at_ms
                 FROM memories WHERE status = 'active' AND id = ?1",
                params![id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                    ))
                },
            )
            .optional()?;
        if let Some((id, layer, anchor, title, summary, detail, scope, created)) = hit {
            hits.push(RecallHit {
                entity_kind: RecallEntityKind::Memory,
                entity_id: id,
                scope_id: scope.unwrap_or_else(|| "global".to_string()),
                layer,
                anchor_handle: Some(anchor),
                title,
                content: if detail.is_empty() {
                    summary
                } else {
                    format!("{summary}\n{detail}")
                },
                relevance_bps: bm25_to_relevance_bps(bm25_raw),
                matched_by_ref: false,
                created_at_ms: u64::try_from(created).unwrap_or(0),
            });
        }
    }
    let hit_count = hits.len();
    black_box(hits);
    Ok(hit_count)
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    let index = samples
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(samples.len().saturating_sub(1));
    samples[index]
}
