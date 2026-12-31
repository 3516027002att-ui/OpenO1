//! Exercise production startup on an old disk file, including FK children and a second open.
use std::path::Path;

use openo1_protocol::{BudgetMode, OrchestrationProfileKind as Tier, ReasoningEffort};
use openo1_storage::fts::upsert_fts_document;
use openo1_storage::migrations::current_schema_version;
use openo1_storage::{
    CreateChat, CreateWork, Storage, StorageConfig, StorageError, StorageResult, sha256_hex,
};
use rusqlite::{Connection, params};

const INITIAL_SCHEMA: &str = include_str!("../src/sql/v1_initial_schema.sql");

// A Work can explicitly override its parent Chat. Workflow was an execution
// path with checkpoint state, never a legal fourth value of execution_tier.
const CASES: [(&str, &str, &str, Tier, Tier); 4] = [
    ("basic", "standard", "boost", Tier::Standard, Tier::Pro),
    (
        "research",
        "deep_research",
        "standard",
        Tier::Pro,
        Tier::Standard,
    ),
    ("deep", "boost", "deep_research", Tier::Pro, Tier::Pro),
    ("workflow", "boost", "boost", Tier::Pro, Tier::Pro),
];

fn seed_old_file(path: &Path, schema: &str) -> StorageResult<()> {
    let mut conn = Connection::open(path)?;
    conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
    let tx = conn.transaction()?;
    tx.execute_batch(schema)?;
    tx.execute_batch(
        "CREATE TABLE schema_migrations (
            version INTEGER PRIMARY KEY, name TEXT NOT NULL,
            checksum TEXT NOT NULL, applied_at_ms INTEGER NOT NULL
         );
         INSERT INTO projects (id, name, workspace_mode, created_at_ms, updated_at_ms)
         VALUES ('p', 'historical', 'none', 1, 2);",
    )?;
    tx.execute(
        "INSERT INTO schema_migrations VALUES (1, 'v1_initial_schema', ?1, 123)",
        [sha256_hex(schema.as_bytes())],
    )?;
    for (id, chat_tier, work_tier, _, _) in CASES {
        tx.execute(
            "INSERT INTO chats (
                id, project_id, title, pinned, active_branch_id, active_leaf_node_id,
                memory_snapshot_version, memory_snapshot_json, reasoning_effort,
                execution_tier, created_at_ms, updated_at_ms, last_message_at_ms
             ) VALUES (?1, 'p', ?1, 1, 'fork', 'leaf-' || ?1, 3, '{}', 'low', ?2, 1, 2, 3)",
            params![id, chat_tier],
        )?;
        tx.execute(
            "INSERT INTO chat_nodes (
                id, chat_id, parent_id, branch_id, depth, seq, role, content_text, created_at_ms
             ) VALUES ('root-' || ?1, ?1, NULL, 'main', 0, 1, 'user', 'start', 2),
                      ('leaf-' || ?1, ?1, 'root-' || ?1, 'fork', 1, 2, 'assistant', 'legacy', 3)",
            [id],
        )?;
        upsert_fts_document(
            &tx,
            "chat_node",
            &format!("leaf-{id}"),
            id,
            "assistant",
            "",
            "legacy",
        )?;
        tx.execute(
            r#"INSERT INTO works (
                id, project_id, parent_chat_id, parent_node_id, title, prompt, execution_tier,
                reasoning_effort, budget_mode_json, status, phase, callback_policy,
                workspace_fingerprint, checkpoint_seq, checkpoint_artifact_id, checkpoint_path,
                checkpoint_sha256, usage_json, result_json, created_at_ms, updated_at_ms
             ) VALUES (
                'work-' || ?1, 'p', ?1, 'leaf-' || ?1, ?1, 'run', ?2, 'high',
                '{"mode":"total_tokens","limit":42000}', 'interrupted_resumable',
                CASE WHEN ?1 = 'workflow' THEN 'workflow' ELSE 'intake' END,
                'silent_inbox', 'fp-' || ?1, 9, 'art-' || ?1, ?1 || '/checkpoint-000009.json',
                'sha-' || ?1, '{"total_tokens":123}', '{"receipt_ids":["step-2"]}', 4, 5
             )"#,
            params![id, work_tier],
        )?;
        tx.execute(
            "INSERT INTO work_file_changes (
                id, work_id, step_seq, rel_path, change_kind, after_sha256,
                rolled_back, rolled_back_at_ms, created_at_ms
             ) VALUES ('a-' || ?1, 'work-' || ?1, 1, 'a', 'created', 'before', 1, 7, 6),
                      ('b-' || ?1, 'work-' || ?1, 2, 'b', 'created', 'after', 0, NULL, 8)",
            [id],
        )?;
        tx.execute(
            "INSERT INTO work_notifications (
                id, work_id, chat_id, batch_id, kind, status, summary, created_at_ms, delivered_at_ms
             ) VALUES ('note-' || ?1, 'work-' || ?1, ?1, 'batch', 'milestone', 'delivered', ?1, 6, 7)",
            [id],
        )?;
    }
    assert_eq!(current_schema_version(&tx)?, 1);
    assert!(!tx.prepare("PRAGMA foreign_key_check")?.exists([])?);
    tx.commit()?;
    Ok(())
}

async fn check_preserved_rows(storage: &Storage) -> StorageResult<()> {
    for (id, _, _, chat_tier, work_tier) in CASES {
        let chat = storage.chats().get_chat(id).await?.unwrap();
        assert_eq!(chat.execution_tier, chat_tier, "{id}");
        assert!(chat.project_id.as_deref().is_some_and(|id| id != "p"));
        assert_eq!(chat.reasoning_effort, Some(ReasoningEffort::Low));
        assert_eq!(chat.memory_snapshot_version, 3);
        assert_eq!(chat.memory_snapshot_json.as_deref(), Some("{}"));
        assert!(chat.pinned);
        let tree = storage.chats().get_chat_tree(id, true).await?;
        assert_eq!(tree.active_branch_id, "fork");
        assert_eq!(tree.nodes.len(), 2);
        assert_eq!(tree.nodes[1].parent_id.as_ref(), Some(&tree.nodes[0].id));
        assert_eq!(tree.active_leaf_node_id.as_ref(), Some(&tree.nodes[1].id));

        let work_id = format!("work-{id}");
        let work = storage.works().get_work(&work_id).await?.unwrap();
        assert_eq!(work.execution_tier, work_tier, "{id}");
        assert_eq!(work.project_id.as_deref(), Some("p"));
        assert_eq!(work.parent_chat_id.as_deref(), Some(id));
        assert_eq!(work.parent_node_id, chat.active_leaf_node_id);
        assert_eq!(work.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!(work.budget_mode, BudgetMode::TotalTokens(42000));
        assert_eq!(work.usage.total_tokens, 123);
        assert_eq!(work.status.as_str(), "interrupted_resumable");
        assert_eq!(work.callback_policy.as_str(), "silent_inbox");
        assert_eq!(
            work.phase,
            if id == "workflow" {
                "workflow"
            } else {
                "intake"
            }
        );
        assert_eq!(work.result.unwrap()["receipt_ids"][0], "step-2");
        assert_eq!(work.checkpoint_seq, 9);
        assert_eq!(work.checkpoint_artifact_id.unwrap(), format!("art-{id}"));
        assert_eq!(
            work.checkpoint_path.unwrap(),
            format!("{id}/checkpoint-000009.json")
        );
        assert_eq!(work.checkpoint_sha256.unwrap(), format!("sha-{id}"));
        assert_eq!(work.workspace_fingerprint.unwrap(), format!("fp-{id}"));

        let files = storage
            .works()
            .list_work_file_changes(&work_id, false)
            .await?;
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].id, format!("a-{id}"));
        assert!(files[0].rolled_back);
        assert_eq!(files[0].rolled_back_at_ms, Some(7));
        assert!(!files[1].rolled_back);
        assert_eq!(files[1].after_sha256.as_deref(), Some("after"));
        let notes = storage
            .works()
            .list_work_notifications(id, None, 10)
            .await?;
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].work_id, work_id);
        assert_eq!(notes[0].delivered_at_ms, Some(7));
    }
    Ok(())
}

async fn migration_ledger(storage: &Storage) -> StorageResult<Vec<(i64, String, i64)>> {
    storage
        .db()
        .read_interactive(|conn| {
            assert!(current_schema_version(conn)? >= 17);
            assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
            // Parsing also accepts aliases, so check the actual stored strings.
            let mut tiers = conn.prepare(
                "SELECT c.execution_tier, w.execution_tier FROM chats c
                 JOIN works w ON w.parent_chat_id = c.id WHERE c.id = ?1",
            )?;
            for (id, _, _, chat, work) in CASES {
                let (chat_name, work_name) = tiers.query_row([id], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                assert_eq!(serde_json::to_value(chat)?, chat_name);
                assert_eq!(serde_json::to_value(work)?, work_name);
            }
            let found: i64 = conn.query_row(
                "SELECT COUNT(*) FROM search_fts
                 JOIN search_fts_map m ON m.fts_rowid = search_fts.rowid
                    AND m.entity_id = search_fts.entity_id
                 JOIN chat_nodes n ON n.id = m.entity_id AND n.chat_id = search_fts.scope_id
                 WHERE search_fts MATCH 'legacy'",
                [],
                |row| row.get(0),
            )?;
            assert_eq!(found, CASES.len() as i64);
            let mut history = conn.prepare(
                "SELECT version, checksum, applied_at_ms FROM schema_migrations ORDER BY version",
            )?;
            let rows = history
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            Ok(rows)
        })
        .await
}

#[tokio::test]
async fn startup_upgrades_disk_tiers_once_and_preserves_dependencies() -> StorageResult<()> {
    let dir = tempfile::tempdir()?;
    let config = StorageConfig::in_dir(dir.path());
    // Simulate a database upgraded on a machine with a different checkout policy.
    let old_sql = if INITIAL_SCHEMA.contains("\r\n") {
        INITIAL_SCHEMA.replace("\r\n", "\n")
    } else {
        INITIAL_SCHEMA.replace('\n', "\r\n")
    };
    seed_old_file(&config.db.db_path, &old_sql)?;
    let storage = Storage::open(config.clone())?;
    let original = migration_ledger(&storage).await?;
    assert_eq!(original[0], (1, sha256_hex(old_sql.as_bytes()), 123));
    check_preserved_rows(&storage).await?;
    // Foreign keys are connection-local. Check the actual migrated writer too.
    let foreign_keys = storage
        .db()
        .write(|conn| Ok(conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, bool>(0))?))
        .await?;
    assert!(foreign_keys);
    let mut created = Vec::new();
    for tier in [Tier::Boost, Tier::Swarm] {
        let chat = storage
            .chats()
            .create_chat(CreateChat {
                execution_tier: tier,
                ..Default::default()
            })
            .await?;
        let work = storage
            .works()
            .create_work(serde_json::from_value::<CreateWork>(serde_json::json!({
                "prompt": "after upgrade", "execution_tier": tier, "parent_chat_id": chat.id,
            }))?)
            .await?;
        created.push((chat.id, work.id, tier));
    }
    storage.shutdown().await?;
    drop(storage);

    let reopened = Storage::open(config)?;
    assert_eq!(migration_ledger(&reopened).await?, original);
    check_preserved_rows(&reopened).await?;
    for (chat, work, tier) in created {
        assert_eq!(
            reopened
                .chats()
                .get_chat(&chat)
                .await?
                .unwrap()
                .execution_tier,
            tier
        );
        assert_eq!(
            reopened
                .works()
                .get_work(&work)
                .await?
                .unwrap()
                .execution_tier,
            tier
        );
    }
    reopened.shutdown().await
}

#[test]
fn real_sql_drift_stops_startup_before_rewriting_the_historical_file() -> StorageResult<()> {
    let dir = tempfile::tempdir()?;
    let config = StorageConfig::in_dir(dir.path());
    let path = &config.db.db_path;
    seed_old_file(path, INITIAL_SCHEMA)?;
    let unexpected =
        sha256_hex(format!("{INITIAL_SCHEMA}\nCREATE TABLE extra(id INTEGER);").as_bytes());
    Connection::open(path)?.execute(
        "UPDATE schema_migrations SET checksum = ?1 WHERE version = 1",
        [&unexpected],
    )?;
    assert!(matches!(
        Storage::open(config.clone()),
        Err(StorageError::MigrationMismatch { version: 1, .. })
    ));
    let conn = Connection::open(path)?;
    assert_eq!(current_schema_version(&conn)?, 1);
    let stored: String = conn.query_row(
        "SELECT checksum FROM schema_migrations WHERE version = 1",
        [],
        |row| row.get(0),
    )?;
    assert_eq!(stored, unexpected);
    assert!(
        conn.prepare(
            "SELECT 1 FROM works w JOIN work_file_changes f ON f.work_id = w.id
             WHERE w.id = 'work-deep' AND w.execution_tier = 'deep_research' AND f.rolled_back = 1",
        )?
        .exists([])?
    );
    assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
    Ok(())
}
