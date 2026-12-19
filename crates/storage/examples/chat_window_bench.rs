use std::collections::BTreeMap;
use std::env;
use std::time::Duration;
use std::time::Instant;

use openo1_storage::CreateChat;
use openo1_storage::Storage;
use openo1_storage::StorageResult;
use rusqlite::Connection;
use rusqlite::params;

const LINEAGE_SQL: &str = "WITH RECURSIVE lineage AS (
    SELECT id, parent_id, depth, seq
    FROM chat_nodes
    WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'
    UNION ALL
    SELECT p.id, p.parent_id, p.depth, p.seq
    FROM chat_nodes p
    JOIN lineage c ON c.parent_id = p.id
    WHERE p.visibility = 'visible'
)
SELECT id, depth FROM lineage ORDER BY depth ASC, seq ASC";

const BOUNDED_LINEAGE_SQL: &str = "WITH RECURSIVE lineage AS (
    SELECT id, parent_id, depth, seq
    FROM chat_nodes
    WHERE id = ?1 AND chat_id = ?2 AND visibility = 'visible'
    UNION ALL
    SELECT p.id, p.parent_id, p.depth, p.seq
    FROM chat_nodes p
    JOIN lineage c ON c.parent_id = p.id
    WHERE p.visibility = 'visible'
)
SELECT id, depth, seq FROM lineage";

#[derive(Clone, Copy, Debug)]
enum Cursor {
    Tail,
    Before(u32),
    After(u32),
}

impl Cursor {
    fn api_args(self) -> (Option<u32>, Option<u32>) {
        match self {
            Self::Tail => (None, None),
            Self::Before(depth) => (Some(depth), None),
            Self::After(depth) => (None, Some(depth)),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Tail => "tail",
            Self::Before(_) => "before",
            Self::After(_) => "after",
        }
    }
}

fn old_full_spine_selector(
    conn: &Connection,
    chat_id: &str,
    leaf_id: &str,
    cursor: Cursor,
    limit: usize,
) -> StorageResult<(usize, Vec<String>)> {
    let mut stmt = conn.prepare(LINEAGE_SQL)?;
    let spine = stmt
        .query_map(params![leaf_id, chat_id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, u32>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let total = spine.len();
    let (start, end) = match cursor {
        Cursor::Before(depth) => {
            let end = spine.partition_point(|(_, candidate_depth)| *candidate_depth < depth);
            (end.saturating_sub(limit), end)
        }
        Cursor::After(depth) => {
            let start = spine.partition_point(|(_, candidate_depth)| *candidate_depth <= depth);
            (start, (start + limit).min(total))
        }
        Cursor::Tail => (total.saturating_sub(limit), total),
    };
    let ids = spine[start..end].iter().map(|(id, _)| id.clone()).collect();
    Ok((total, ids))
}

fn bounded_spine_selector(
    conn: &Connection,
    chat_id: &str,
    leaf_id: &str,
    cursor: Cursor,
    limit: usize,
) -> StorageResult<(usize, Vec<String>)> {
    let mut stmt = conn.prepare(BOUNDED_LINEAGE_SQL)?;
    let mut rows = stmt.query(params![leaf_id, chat_id])?;
    let mut selected = BTreeMap::new();
    let mut total = 0usize;
    let mut eligible = 0usize;
    while let Some(row) = rows.next()? {
        let id_value = row.get_ref(0)?;
        let id = id_value.as_str().map_err(|error| {
            rusqlite::Error::FromSqlConversionFailure(0, id_value.data_type(), Box::new(error))
        })?;
        let depth: i64 = row.get(1)?;
        let seq: i64 = row.get(2)?;
        let key = (depth, seq);
        total = total.saturating_add(1);
        match cursor {
            Cursor::Before(before) if depth < i64::from(before) => {
                eligible = eligible.saturating_add(1);
                if selected.len() < limit {
                    selected.insert(key, id.to_string());
                } else if selected
                    .first_key_value()
                    .is_some_and(|(smallest, _)| key > *smallest)
                {
                    selected.pop_first();
                    selected.insert(key, id.to_string());
                }
            }
            Cursor::After(after) if depth > i64::from(after) => {
                eligible = eligible.saturating_add(1);
                if selected.len() < limit {
                    selected.insert(key, id.to_string());
                } else if selected
                    .last_key_value()
                    .is_some_and(|(largest, _)| key < *largest)
                {
                    selected.pop_last();
                    selected.insert(key, id.to_string());
                }
            }
            Cursor::Tail => {
                if selected.len() < limit {
                    selected.insert(key, id.to_string());
                } else if selected
                    .first_key_value()
                    .is_some_and(|(smallest, _)| key > *smallest)
                {
                    selected.pop_first();
                    selected.insert(key, id.to_string());
                }
            }
            _ => {}
        }
    }
    drop(rows);
    drop(stmt);
    let _pagination_flags = match cursor {
        Cursor::Before(_) => (eligible > selected.len(), total > eligible),
        Cursor::After(_) => (total > eligible, eligible > selected.len()),
        Cursor::Tail => (total > selected.len(), false),
    };
    Ok((total, selected.into_values().collect()))
}

fn percentile_ms(samples: &[Duration], percentile: usize) -> f64 {
    let mut values = samples
        .iter()
        .map(Duration::as_secs_f64)
        .collect::<Vec<_>>();
    values.sort_by(f64::total_cmp);
    let index = ((values.len() * percentile).div_ceil(100))
        .saturating_sub(1)
        .min(values.len().saturating_sub(1));
    values[index] * 1_000.0
}

fn parse_sizes() -> Vec<usize> {
    env::var("OPENO1_BENCH_RECORDS")
        .unwrap_or_else(|_| "1000,10000,100000".to_string())
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .filter(|value| *value > 0)
        .collect()
}

async fn run_case(records: usize, samples: usize, limit: usize) -> StorageResult<()> {
    let temp = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(temp.path())?;
    let chat = storage
        .chats()
        .create_chat(CreateChat {
            id: Some("chat-window-bench".to_string()),
            ..CreateChat::default()
        })
        .await?;
    let chat_id = chat.id.clone();
    let branch_id = chat.active_branch_id.clone();
    let leaf_id = format!("bench-node-{}", records - 1);

    let inserted_chat_id = chat_id.clone();
    let inserted_branch_id = branch_id.clone();
    let inserted_leaf_id = leaf_id.clone();
    storage
        .db()
        .write_tx(move |tx| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO chat_nodes (
                    id, chat_id, parent_id, branch_id, depth, seq, role,
                    content_text, preview_text, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'user', 'bench', 'bench', ?7)",
            )?;
            let mut parent_id: Option<String> = None;
            for index in 0..records {
                let id = format!("bench-node-{index}");
                stmt.execute(params![
                    id,
                    inserted_chat_id,
                    parent_id,
                    inserted_branch_id,
                    i64::try_from(index).unwrap_or(i64::MAX),
                    i64::try_from(index + 1).unwrap_or(i64::MAX),
                    i64::try_from(index).unwrap_or(i64::MAX),
                ])?;
                parent_id = Some(id);
            }
            tx.execute(
                "UPDATE chats SET active_leaf_node_id = ?2 WHERE id = ?1",
                params![inserted_chat_id, inserted_leaf_id],
            )?;
            Ok(())
        })
        .await?;

    println!("\nrecords={records} limit={limit} samples={samples}");
    for cursor in [
        Cursor::Tail,
        Cursor::Before(u32::try_from(records.saturating_sub(limit / 2)).unwrap_or(u32::MAX)),
        Cursor::After(u32::try_from(records.saturating_sub(limit * 2)).unwrap_or(u32::MAX)),
    ] {
        let mut reference_samples = Vec::with_capacity(samples);
        let mut bounded_samples = Vec::with_capacity(samples);
        let mut expected: Option<(usize, Vec<String>)> = None;
        for sample in 0..samples {
            let chat_for_read = chat_id.clone();
            let leaf_for_read = leaf_id.clone();
            if sample % 2 == 0 {
                let started = Instant::now();
                let actual = storage
                    .db()
                    .read_interactive({
                        let chat = chat_for_read.clone();
                        let leaf = leaf_for_read.clone();
                        move |conn| old_full_spine_selector(conn, &chat, &leaf, cursor, limit)
                    })
                    .await?;
                reference_samples.push(started.elapsed());
                expected = Some(actual);

                let started = Instant::now();
                let actual = storage
                    .db()
                    .read_interactive(move |conn| {
                        bounded_spine_selector(conn, &chat_for_read, &leaf_for_read, cursor, limit)
                    })
                    .await?;
                bounded_samples.push(started.elapsed());
                assert_eq!(Some(actual), expected, "selector mismatch for {cursor:?}");
            } else {
                let started = Instant::now();
                let actual = storage
                    .db()
                    .read_interactive({
                        let chat = chat_for_read.clone();
                        let leaf = leaf_for_read.clone();
                        move |conn| bounded_spine_selector(conn, &chat, &leaf, cursor, limit)
                    })
                    .await?;
                bounded_samples.push(started.elapsed());
                assert_eq!(Some(actual), expected, "selector mismatch for {cursor:?}");

                let started = Instant::now();
                let actual = storage
                    .db()
                    .read_interactive(move |conn| {
                        old_full_spine_selector(conn, &chat_for_read, &leaf_for_read, cursor, limit)
                    })
                    .await?;
                reference_samples.push(started.elapsed());
                assert_eq!(Some(actual), expected, "selector mismatch for {cursor:?}");
            }
        }
        println!(
            "  {:>6} reference p50/p95={:.3}/{:.3} ms, bounded p50/p95={:.3}/{:.3} ms, retained IDs <= {}",
            cursor.label(),
            percentile_ms(&reference_samples, 50),
            percentile_ms(&reference_samples, 95),
            percentile_ms(&bounded_samples, 50),
            percentile_ms(&bounded_samples, 95),
            limit
        );

        let (before, after) = cursor.api_args();
        let expected_page = storage
            .db()
            .read_interactive({
                let chat = chat_id.clone();
                let leaf = leaf_id.clone();
                move |conn| old_full_spine_selector(conn, &chat, &leaf, cursor, limit)
            })
            .await?;
        let mut api_samples = Vec::with_capacity(samples);
        for _ in 0..samples {
            let started = Instant::now();
            let page = storage
                .chats()
                .get_chat_nodes_window(&chat_id, None, before, after, limit)
                .await?;
            api_samples.push(started.elapsed());
            assert_eq!(page.total_in_lineage as usize, expected_page.0);
            assert_eq!(
                page.nodes
                    .iter()
                    .map(|node| node.id.as_str())
                    .collect::<Vec<_>>(),
                expected_page
                    .1
                    .iter()
                    .map(String::as_str)
                    .collect::<Vec<_>>()
            );
        }
        println!(
            "  {:>6} production API p50/p95={:.3}/{:.3} ms",
            cursor.label(),
            percentile_ms(&api_samples, 50),
            percentile_ms(&api_samples, 95)
        );
    }

    storage.shutdown().await?;
    Ok(())
}

#[tokio::main]
async fn main() -> StorageResult<()> {
    let samples = env::var("OPENO1_BENCH_SAMPLES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(30usize)
        .max(1);
    let limit = env::var("OPENO1_BENCH_LIMIT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(20usize)
        .clamp(1, 200);
    for records in parse_sizes() {
        run_case(records, samples, limit).await?;
    }
    Ok(())
}
