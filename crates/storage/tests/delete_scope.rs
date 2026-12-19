//! Deleting a whole owner must not depend on SQLite visiting children first.
use openo1_storage::fts::upsert_fts_document;
use openo1_storage::{Storage, StorageError, StorageResult};

async fn fixture() -> StorageResult<(tempfile::TempDir, Storage)> {
    let dir = tempfile::tempdir()?;
    let storage = Storage::open_in_dir(dir.path())?;
    storage.db().write_tx(|tx| {
        tx.execute_batch(
            "INSERT INTO projects (id, name, workspace_mode, created_at_ms, updated_at_ms)
             VALUES ('p', 'one', 'none', 1, 1), ('q', 'two', 'none', 1, 1);
             INSERT INTO project_memories
                 (id, chain_id, previous_version_id, project_id, content, version, status, created_at_ms, updated_at_ms)
             VALUES ('p1','p1',NULL,'p','old',1,'superseded',1,1), ('p2','p1','p1','p','new',2,'active',1,1),
                    ('q1','q1',NULL,'q','old',1,'superseded',1,1), ('q2','q1','q1','q','new',2,'active',1,1);
             INSERT INTO chats
                 (id, project_id, active_branch_id, active_leaf_node_id, created_at_ms, updated_at_ms, last_message_at_ms)
             VALUES ('a','p','fork','a4',1,1,1), ('b','p','main','b2',1,1,1);
             INSERT INTO chat_nodes
                 (id, chat_id, parent_id, branch_id, visibility, depth, seq, role, created_at_ms)
             VALUES ('a1','a',NULL,'main','visible',0,1,'user',1),
                    ('a2','a','a1','main','visible',1,2,'assistant',1),
                    ('a3','a','a2','main','reverted',2,3,'user',1),
                    ('a4','a','a1','fork','visible',1,4,'assistant',1),
                    ('b1','b',NULL,'main','visible',0,1,'user',1),
                    ('b2','b','b1','main','visible',1,2,'assistant',1);
             INSERT INTO works
                 (id, project_id, parent_chat_id, parent_node_id, prompt, budget_mode_json, status, created_at_ms, updated_at_ms)
             VALUES ('w','p','a','a2','run','{}','completed',1,1);
             INSERT INTO work_notifications (id, work_id, chat_id, kind, summary, created_at_ms)
             VALUES ('na','w','a','completed','done',1), ('nb','w','b','completed','done',1);",
        )?;
        for (chat, node) in [("a", "a1"), ("a", "a2"), ("a", "a4"), ("b", "b1"), ("b", "b2")] {
            upsert_fts_document(tx, "chat_node", node, chat, "user", "", "searchable")?;
        }
        for (project, version) in [("p", "p2"), ("q", "q2")] {
            upsert_fts_document(tx, "project_memory", version, project, "architecture", "", "new")?;
        }
        Ok(())
    }).await?;
    Ok((dir, storage))
}

async fn check_indexes(storage: &Storage, expected: &'static [&'static str]) -> StorageResult<()> {
    storage
        .db()
        .read_interactive(move |conn| {
            for sql in [
                "SELECT entity_id FROM search_fts ORDER BY entity_id",
                "SELECT entity_id FROM search_fts_map ORDER BY entity_id",
            ] {
                let ids = conn
                    .prepare(sql)?
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                assert_eq!(ids, expected);
            }
            assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
            Ok(())
        })
        .await
}

#[tokio::test]
async fn delete_chat_cascades_forks_and_reverted_nodes_only_in_that_chat() -> StorageResult<()> {
    let (_dir, storage) = fixture().await?;
    let other = storage.chats().get_chat_tree("b", true).await?;
    assert!(storage.chats().delete_chat("a").await?);
    assert!(!storage.chats().delete_chat("a").await?);
    assert_eq!(storage.chats().get_chat_tree("b", true).await?, other);
    storage
        .db()
        .read_interactive(|conn| {
            assert!(
                conn.prepare(
                    "SELECT 1 FROM works WHERE id = 'w' AND project_id = 'p'
                     AND parent_chat_id IS NULL AND parent_node_id IS NULL",
                )?
                .exists([])?
            );
            assert!(
                !conn
                    .prepare("SELECT 1 FROM chat_nodes WHERE chat_id = 'a'")?
                    .exists([])?
            );
            assert!(
                conn.prepare("SELECT 1 FROM work_notifications WHERE id = 'nb'")?
                    .exists([])?
            );
            assert!(
                !conn
                    .prepare("SELECT 1 FROM work_notifications WHERE id = 'na'")?
                    .exists([])?
            );
            Ok(())
        })
        .await?;
    check_indexes(&storage, &["b1", "b2", "p2", "q2"]).await?;
    storage.shutdown().await
}

#[tokio::test]
async fn delete_project_preserves_chats_and_works_and_other_version_chains() -> StorageResult<()> {
    let (_dir, storage) = fixture().await?;
    let tree = storage.chats().get_chat_tree("a", true).await?;
    let other = storage.projects().list_project_memories("q", true).await?;
    assert!(storage.projects().delete_project("p").await?);
    assert!(!storage.projects().delete_project("p").await?);
    assert_eq!(storage.chats().get_chat_tree("a", true).await?, tree);
    assert_eq!(
        storage.projects().list_project_memories("q", true).await?,
        other
    );
    assert!(
        storage
            .projects()
            .list_project_memories("p", true)
            .await?
            .is_empty()
    );
    storage
        .db()
        .read_interactive(|conn| {
            assert!(
                conn.prepare(
                    "SELECT 1 FROM works WHERE id = 'w' AND project_id IS NULL
                     AND parent_chat_id = 'a' AND parent_node_id = 'a2'",
                )?
                .exists([])?
            );
            assert_eq!(
                conn.query_row(
                    "SELECT COUNT(*) FROM chats WHERE project_id IS NULL",
                    [],
                    |r| r.get::<_, i64>(0),
                )?,
                2
            );
            Ok(())
        })
        .await?;
    check_indexes(&storage, &["a1", "a2", "a4", "b1", "b2", "q2"]).await?;
    storage.shutdown().await
}

#[tokio::test]
async fn external_references_block_deletion_and_roll_back_links_and_search() -> StorageResult<()> {
    let (_dir, storage) = fixture().await?;
    // Imported rows may be valid SQL foreign keys but cross the ownership boundary.
    storage
        .db()
        .write_tx(|tx| {
            tx.execute("UPDATE chat_nodes SET parent_id = 'a2' WHERE id = 'b1'", [])?;
            tx.execute(
                "UPDATE project_memories SET previous_version_id = 'p2' WHERE id = 'q1'",
                [],
            )?;
            Ok(())
        })
        .await?;
    let tree = storage.chats().get_chat_tree("a", true).await?;
    let versions = storage.projects().list_project_memories("p", true).await?;
    for result in [
        storage.chats().delete_chat("a").await,
        storage.projects().delete_project("p").await,
    ] {
        assert!(matches!(
            result,
            Err(StorageError::Sqlite(rusqlite::Error::SqliteFailure(err, _)))
                if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
        ));
    }
    assert_eq!(storage.chats().get_chat_tree("a", true).await?, tree);
    assert_eq!(
        storage.projects().list_project_memories("p", true).await?,
        versions
    );
    check_indexes(&storage, &["a1", "a2", "a4", "b1", "b2", "p2", "q2"]).await?;
    storage.shutdown().await
}
