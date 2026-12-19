use std::hint::black_box;
use std::time::Duration;
use std::time::Instant;

use openo1_storage::RecallEntityKind;
use openo1_storage::RecallRequest;
use openo1_storage::Storage;
use openo1_storage::fts::upsert_fts_document;
use rusqlite::params;

const QUERY: &str = "mixedrecallmarker";
const FTS_TITLE: &str = "Mixed recall item";
const KINDS: [RecallEntityKind; 4] = [
    RecallEntityKind::Memory,
    RecallEntityKind::ChatNode,
    RecallEntityKind::ProjectMemory,
    RecallEntityKind::ThinkingEntry,
];
const KIND_NAMES: [&str; 4] = ["memory", "chat_node", "project_memory", "thinking_entry"];

struct BenchConfig {
    records: usize,
    samples: usize,
    limit: usize,
    match_strides: [usize; 4],
    stale_every: usize,
    scope_filter: Option<String>,
    layer_filter: Option<String>,
}

impl BenchConfig {
    fn from_env() -> Self {
        let default_stride = env_usize("OPENO1_MIXED_RECALL_MATCH_STRIDE", 10).max(1);
        Self {
            records: env_usize("OPENO1_MIXED_RECALL_RECORDS", 1_000).max(1),
            samples: env_usize("OPENO1_MIXED_RECALL_SAMPLES", 30).clamp(3, 200),
            limit: env_usize("OPENO1_MIXED_RECALL_LIMIT", 100).clamp(1, 100),
            match_strides: [
                env_usize("OPENO1_MIXED_RECALL_MEMORY_MATCH_STRIDE", default_stride).max(1),
                env_usize("OPENO1_MIXED_RECALL_CHAT_NODE_MATCH_STRIDE", default_stride).max(1),
                env_usize(
                    "OPENO1_MIXED_RECALL_PROJECT_MEMORY_MATCH_STRIDE",
                    default_stride,
                )
                .max(1),
                env_usize(
                    "OPENO1_MIXED_RECALL_THINKING_ENTRY_MATCH_STRIDE",
                    default_stride,
                )
                .max(1),
            ],
            stale_every: env_usize("OPENO1_MIXED_RECALL_STALE_EVERY", 0),
            scope_filter: env_string("OPENO1_MIXED_RECALL_SCOPE"),
            layer_filter: env_string("OPENO1_MIXED_RECALL_LAYER"),
        }
    }

    fn active_matches_by_kind(&self) -> [usize; 4] {
        let mut counts = [0; 4];
        for index in 0..self.records {
            for kind_index in 0..KINDS.len() {
                if index % self.match_strides[kind_index] == 0
                    && matches_filters(
                        kind_index,
                        index,
                        self.scope_filter.as_deref(),
                        self.layer_filter.as_deref(),
                    )
                {
                    counts[kind_index] += 1;
                }
            }
        }
        counts
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = BenchConfig::from_env();
    let temp = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(temp.path())?;
    seed_fixture(&storage, &config).await?;

    let request = RecallRequest {
        query: Some(QUERY.to_owned()),
        entity_kinds: KINDS.to_vec(),
        scope_id: config.scope_filter.clone(),
        layers: config.layer_filter.iter().cloned().collect(),
        limit: config.limit,
        fallback_relaxed_or: false,
        ..RecallRequest::default()
    };

    let active_matches = config.active_matches_by_kind();
    let expected_without_stale = active_matches.iter().sum::<usize>().min(config.limit);
    let mut reference_signature = None;
    for _ in 0..2 {
        let hits = storage.memory().recall(request.clone()).await?;
        validate_hits(&hits, &config)?;
        if config.stale_every == 0 && hits.len() != expected_without_stale {
            return Err(format!(
                "mixed recall returned {}, expected {expected_without_stale} active matches",
                hits.len()
            )
            .into());
        }
        let signature = hit_signature(&hits);
        if reference_signature
            .as_ref()
            .is_some_and(|reference| reference != &signature)
        {
            return Err("mixed recall results changed between warmup queries".into());
        }
        reference_signature = Some(signature);
        black_box(hits);
    }

    let reference_signature = reference_signature.expect("two warmup queries ran");
    let mut timings = Vec::with_capacity(config.samples);
    for _ in 0..config.samples {
        let started = Instant::now();
        let hits = storage.memory().recall(request.clone()).await?;
        let elapsed = started.elapsed();
        validate_hits(&hits, &config)?;
        if config.stale_every == 0 && hits.len() != expected_without_stale {
            return Err(format!(
                "mixed recall returned {}, expected {expected_without_stale} active matches",
                hits.len()
            )
            .into());
        }
        if hit_signature(&hits) != reference_signature {
            return Err("mixed recall result order or contents varied across samples".into());
        }
        timings.push(elapsed);
        black_box(hits);
    }

    timings.sort_unstable();
    let observed_counts = signature_kind_counts(&reference_signature);
    println!(
        "mixed_recall records_per_kind={} match_strides={}/{}/{}/{} stale_every={} scope={} layer={} limit={} samples={} active_matches={}/{}/{}/{} hits={}/{}/{}/{} total_hits={} p50={:.3}ms p95={:.3}ms",
        config.records,
        config.match_strides[0],
        config.match_strides[1],
        config.match_strides[2],
        config.match_strides[3],
        config.stale_every,
        config.scope_filter.as_deref().unwrap_or("all"),
        config.layer_filter.as_deref().unwrap_or("all"),
        config.limit,
        config.samples,
        active_matches[0],
        active_matches[1],
        active_matches[2],
        active_matches[3],
        observed_counts[0],
        observed_counts[1],
        observed_counts[2],
        observed_counts[3],
        reference_signature.len(),
        percentile(&timings, 50).as_secs_f64() * 1_000.0,
        percentile(&timings, 95).as_secs_f64() * 1_000.0,
    );
    storage.shutdown().await?;
    Ok(())
}

async fn seed_fixture(
    storage: &Storage,
    config: &BenchConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    let config = BenchConfig {
        records: config.records,
        samples: config.samples,
        limit: config.limit,
        match_strides: config.match_strides,
        stale_every: config.stale_every,
        scope_filter: config.scope_filter.clone(),
        layer_filter: config.layer_filter.clone(),
    };
    storage
        .db()
        .write_tx(move |tx| {
            tx.execute(
                "INSERT INTO projects (id, name, description, workspace_mode, workspace_path, permission_tier, capability_policy_json, pinned, archived, created_at_ms, updated_at_ms)
                 VALUES ('proj_mixed_bench', 'mixed bench', '', 'none', NULL, 'restricted', '{}', 0, 0, 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO chats (id, project_id, title, title_locked, pinned, archived, active_branch_id, active_leaf_node_id, memory_snapshot_version, memory_snapshot_json, reasoning_effort, execution_tier, created_at_ms, updated_at_ms, last_message_at_ms)
                 VALUES ('chat_mixed_bench', 'proj_mixed_bench', 'mixed bench', 0, 0, 0, 'br_mixed_bench', NULL, 0, NULL, NULL, 'standard', 1, 1, 1)",
                [],
            )?;
            tx.execute(
                "INSERT INTO thinking_threads (id, topic, slug, summary_line, status, merged_into_thread_id, version, user_locked, created_at_ms, updated_at_ms)
                 VALUES ('thread_mixed_bench', 'mixed bench', 'mixed-bench', '', 'active', NULL, 1, 0, 1, 1)",
                [],
            )?;

            let mut matched_ordinals = [0usize; 4];
            for index in 0..config.records {
                let mem_id = format!("mem_mixed_{index}");
                let memory_matches = index % config.match_strides[0] == 0;
                let memory_layer = layer_for(0, index);
                let memory_marker = if memory_matches { QUERY } else { "ordinary" };
                tx.execute(
                    "INSERT INTO memories (id, chain_id, previous_version_id, track, layer, status, version, user_locked, anchor_handle, title, summary_text, detail_text, tags_json, source_chat_id, source_node_range, confidence_bps, salience_bps, created_at_ms, updated_at_ms, last_confirmed_at_ms)
                     VALUES (?1, ?1, NULL, 'passive', ?2, 'active', 1, 0, ?3, ?4, ?5, 'mixed recall payload', '[]', 'chat_mixed_bench', NULL, 10000, 10000, 1, 1, 1)",
                    params![mem_id, memory_layer, format!("mem:mixed_{index}"), format!("Memory mixed record {index}"), format!("{memory_marker} memory mixed record {index}")],
                )?;
                upsert_bench_fts_document(
                    tx,
                    "memory",
                    &mem_id,
                    "chat_mixed_bench",
                    memory_layer,
                    memory_matches,
                )?;
                if memory_matches {
                    maybe_insert_stale_candidate(
                        tx,
                        0,
                        index,
                        matched_ordinals[0],
                        config.stale_every,
                    )?;
                    matched_ordinals[0] += 1;
                }

                let node_id = format!("node_mixed_{index}");
                let chat_matches = index % config.match_strides[1] == 0;
                let chat_layer = layer_for(1, index);
                let chat_marker = if chat_matches { QUERY } else { "ordinary" };
                tx.execute(
                    "INSERT INTO chat_nodes (id, chat_id, parent_id, branch_id, branch_role, visibility, revert_group_id, dream_state, depth, seq, role, content_text, preview_text, reasoning_text, attachments_json, annotations_json, reactions_json, tool_calls_json, usage_json, metadata_json, created_at_ms)
                     VALUES (?1, 'chat_mixed_bench', NULL, 'br_mixed_bench', 'active', 'visible', NULL, 'pending', 0, ?2, ?3, ?4, ?4, NULL, '[]', '[]', '[]', '[]', NULL, '{}', 1)",
                    params![node_id, index as i64, chat_layer, format!("{chat_marker} chat node mixed record {index}")],
                )?;
                upsert_bench_fts_document(
                    tx,
                    "chat_node",
                    &node_id,
                    "chat_mixed_bench",
                    chat_layer,
                    chat_matches,
                )?;
                if chat_matches {
                    maybe_insert_stale_candidate(
                        tx,
                        1,
                        index,
                        matched_ordinals[1],
                        config.stale_every,
                    )?;
                    matched_ordinals[1] += 1;
                }

                let pmem_id = format!("pmem_mixed_{index}");
                let project_matches = index % config.match_strides[2] == 0;
                let project_layer = layer_for(2, index);
                let project_marker = if project_matches { QUERY } else { "ordinary" };
                tx.execute(
                    "INSERT INTO project_memories (id, chain_id, previous_version_id, project_id, category, title, content, status, version, user_locked, source_work_id, created_at_ms, updated_at_ms)
                     VALUES (?1, ?1, NULL, 'proj_mixed_bench', ?2, ?3, ?4, 'active', 1, 0, NULL, 1, 1)",
                    params![pmem_id, project_layer, format!("{project_marker} project memory {index}"), format!("{project_marker} project payload")],
                )?;
                upsert_bench_fts_document(
                    tx,
                    "project_memory",
                    &pmem_id,
                    "proj_mixed_bench",
                    project_layer,
                    project_matches,
                )?;
                if project_matches {
                    maybe_insert_stale_candidate(
                        tx,
                        2,
                        index,
                        matched_ordinals[2],
                        config.stale_every,
                    )?;
                    matched_ordinals[2] += 1;
                }

                let entry_id = format!("tent_mixed_{index}");
                let thinking_matches = index % config.match_strides[3] == 0;
                let thinking_marker = if thinking_matches { QUERY } else { "ordinary" };
                tx.execute(
                    "INSERT INTO thinking_thread_entries (id, thread_id, seq, occurred_at_ms, viewpoint_delta, source_chat_id, source_node_id, anchor_ref, created_at_ms)
                     VALUES (?1, 'thread_mixed_bench', ?2, 1, ?3, NULL, NULL, NULL, 1)",
                    params![entry_id, index as i64, format!("{thinking_marker} thinking entry {index}")],
                )?;
                upsert_bench_fts_document(
                    tx,
                    "thinking_entry",
                    &entry_id,
                    "thread_mixed_bench",
                    "thinking",
                    thinking_matches,
                )?;
                if thinking_matches {
                    maybe_insert_stale_candidate(
                        tx,
                        3,
                        index,
                        matched_ordinals[3],
                        config.stale_every,
                    )?;
                    matched_ordinals[3] += 1;
                }
            }
            Ok(())
        })
        .await?;
    Ok(())
}

fn maybe_insert_stale_candidate(
    tx: &rusqlite::Transaction<'_>,
    kind_index: usize,
    index: usize,
    matched_ordinal: usize,
    stale_every: usize,
) -> openo1_storage::StorageResult<()> {
    if stale_every == 0 || matched_ordinal % stale_every != 0 {
        return Ok(());
    }
    let stale_id = format!("missing_mixed_{}_{}", KIND_NAMES[kind_index], index);
    let (scope, layer) = match kind_index {
        0 => ("chat_mixed_bench", layer_for(0, index)),
        1 => ("chat_mixed_bench", layer_for(1, index)),
        2 => ("proj_mixed_bench", layer_for(2, index)),
        _ => ("thread_mixed_bench", "thinking"),
    };
    upsert_bench_fts_document(
        tx,
        KINDS[kind_index].as_str(),
        &stale_id,
        scope,
        layer,
        true,
    )
}

fn upsert_bench_fts_document(
    tx: &rusqlite::Transaction<'_>,
    kind: &str,
    id: &str,
    scope: &str,
    layer: &str,
    matches: bool,
) -> openo1_storage::StorageResult<()> {
    let body = if matches {
        "mixedrecallmarker shared searchable candidate"
    } else {
        "ordinary shared searchable candidate"
    };
    upsert_fts_document(tx, kind, id, scope, layer, FTS_TITLE, body)
}

fn layer_for(kind_index: usize, index: usize) -> &'static str {
    match kind_index {
        0 if index % 2 == 0 => "L-P1",
        0 => "L-P2",
        1 if index % 2 == 0 => "assistant",
        1 => "user",
        2 if index % 2 == 0 => "architecture",
        2 => "decision",
        _ => "thinking",
    }
}

fn scope_for(kind_index: usize) -> &'static str {
    match kind_index {
        0 | 1 => "chat_mixed_bench",
        2 => "proj_mixed_bench",
        _ => "thread_mixed_bench",
    }
}

fn matches_filters(
    kind_index: usize,
    index: usize,
    scope_filter: Option<&str>,
    layer_filter: Option<&str>,
) -> bool {
    scope_filter.is_none_or(|scope| scope == scope_for(kind_index))
        && layer_filter.is_none_or(|layer| layer == layer_for(kind_index, index))
}

fn hit_signature(hits: &[openo1_storage::RecallHit]) -> Vec<(RecallEntityKind, String)> {
    hits.iter()
        .map(|hit| (hit.entity_kind, hit.entity_id.clone()))
        .collect()
}

fn signature_kind_counts(signature: &[(RecallEntityKind, String)]) -> [usize; 4] {
    let mut counts = [0; 4];
    for (kind, _) in signature {
        if let Some(index) = KINDS.iter().position(|candidate| candidate == kind) {
            counts[index] += 1;
        }
    }
    counts
}

fn validate_hits(
    hits: &[openo1_storage::RecallHit],
    config: &BenchConfig,
) -> Result<(), Box<dyn std::error::Error>> {
    if hits.len() > config.limit {
        return Err(format!("mixed recall returned more than limit {}", config.limit).into());
    }
    for hit in hits {
        if !KINDS.contains(&hit.entity_kind) {
            return Err(format!("unexpected entity kind {:?}", hit.entity_kind).into());
        }
        if let Some(scope) = config.scope_filter.as_deref()
            && hit.scope_id != scope
        {
            return Err(format!("recall returned out-of-scope hit {}", hit.entity_id).into());
        }
        if let Some(layer) = config.layer_filter.as_deref()
            && hit.layer != layer
        {
            return Err(format!("recall returned wrong-layer hit {}", hit.entity_id).into());
        }
    }
    Ok(())
}

fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(default)
}

fn env_string(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn percentile(samples: &[Duration], percentile: usize) -> Duration {
    samples[(samples.len() - 1) * percentile / 100]
}
