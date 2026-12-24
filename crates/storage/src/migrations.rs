use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::TransactionBehavior;
use rusqlite::params;

use crate::error::StorageError;
use crate::error::StorageResult;
use crate::sha256::sha256_hex;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

struct Migration {
    version: i64,
    name: &'static str,
    sql: &'static str,
}

const MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        name: "v1_initial_schema",
        sql: include_str!("sql/v1_initial_schema.sql"),
    },
    Migration {
        version: 2,
        name: "v2_execution_tiers",
        sql: include_str!("sql/v2_execution_tiers.sql"),
    },
    Migration {
        version: 3,
        name: "v3_project_memory_previous_version",
        sql: include_str!("sql/v3_project_memory_previous_version.sql"),
    },
    Migration {
        version: 4,
        name: "v4_rollback_checkpoint",
        sql: include_str!("sql/v4_rollback_checkpoint.sql"),
    },
    Migration {
        version: 5,
        name: "v5_external_import_compat",
        sql: include_str!("sql/v5_external_import_compat.sql"),
    },
];

/// Git may check out these reviewed files with LF or CRLF.
/// Compare *both* sides with exact, version-specific hashes of the reviewed
/// SQL. Never normalize arbitrary SQL: newlines can be data inside literals.
fn checksum_matches(version: i64, compiled: &str, recorded: &str) -> bool {
    if compiled == recorded {
        return true;
    }
    let known = match version {
        1 => [
            "573bdf526c7b50dcdafacc80fa2333df30fbc0a3f3c7079cb3871dcab7f8917b",
            "766d749b8f21bf129d47f47f45fb50c86faee7c09465e5c6bc3f3a776c775337",
        ],
        2 => [
            "5c1f5f3bbdc797c0ba5c34e5cbf368533c0c0647e3f501cd4810032823690a80",
            "d859c8ed9234e618987a55d658003bfe8c147035b8947376e6ff29b94ce693e0",
        ],
        3 => [
            "6bbb1923c9d9f942f842f16e4703bcc0bfdf9fc451730d41ee0b84a2f072ea15",
            "7dee953d81cb48bec020d21e2ace0096cf848231d8164c63c43d0406ce206454",
        ],
        4 => [
            "26d3dc1b33e32b77761244a7709bc9e10752c2062c4a1afa22571cb6f7e7e26c",
            "97f8873b4ac3b9b14373ee13204fc4fe0d87355f7e299c35d7ab68611b54ad78",
        ],
        _ => return false,
    };
    known.contains(&compiled) && known.contains(&recorded)
}

/// Applies all pending versioned migrations atomically, validating checksums of previously
/// applied migrations so incompatible schema drift fails fast.
pub fn run_migrations(conn: &mut Connection) -> StorageResult<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (
             version INTEGER PRIMARY KEY,
             name TEXT NOT NULL,
             checksum TEXT NOT NULL,
             applied_at_ms INTEGER NOT NULL
         );",
    )?;

    for migration in MIGRATIONS {
        let checksum = sha256_hex(migration.sql.as_bytes());
        let applied: Option<String> = conn
            .query_row(
                "SELECT checksum FROM schema_migrations WHERE version = ?1",
                params![migration.version],
                |row| row.get(0),
            )
            .optional()?;

        if let Some(existing_checksum) = applied {
            if !checksum_matches(migration.version, &checksum, &existing_checksum) {
                return Err(StorageError::MigrationMismatch {
                    version: migration.version,
                    name: migration.name.to_string(),
                });
            }
            continue;
        }

        // v2 rebuilds the two parent tables whose foreign-key children must
        // remain intact while the CHECK constraint is replaced. SQLite only
        // accepts this PRAGMA outside a transaction, so disable it before
        // opening the atomic migration transaction and restore it afterward.
        let rebuilds_foreign_key_parents = migration.version == 2;
        if rebuilds_foreign_key_parents {
            conn.execute_batch("PRAGMA foreign_keys = OFF;")?;
        }
        let migration_result = (|| -> StorageResult<()> {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute_batch(migration.sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, name, checksum, applied_at_ms)
                 VALUES (?1, ?2, ?3, ?4)",
                params![
                    migration.version,
                    migration.name,
                    checksum,
                    u64_to_i64(now_epoch_ms())
                ],
            )?;
            tx.commit()?;
            Ok(())
        })();
        if rebuilds_foreign_key_parents {
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        }
        migration_result?;
    }

    Ok(())
}

/// Returns the highest applied migration version (`0` if none).
pub fn current_schema_version(conn: &Connection) -> StorageResult<i64> {
    let ver: Option<i64> = conn
        .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .optional()?
        .flatten();
    Ok(ver.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_reviewed_historical_sql_accepts_both_line_endings() {
        for migration in MIGRATIONS {
            let version = migration.version;
            let lf = migration.sql.replace("\r\n", "\n");
            let crlf = lf.replace('\n', "\r\n");
            let lf_hash = sha256_hex(lf.as_bytes());
            let crlf_hash = sha256_hex(crlf.as_bytes());
            assert_ne!(lf_hash, crlf_hash);
            assert!(checksum_matches(version, &lf_hash, &crlf_hash));
            assert!(checksum_matches(version, &crlf_hash, &lf_hash));
            let mixed = sha256_hex(lf.replacen('\n', "\r\n", 1).as_bytes());
            let edited = sha256_hex(format!("{lf} ").as_bytes());
            for invalid in [&mixed, &edited] {
                assert!(!checksum_matches(version, &lf_hash, invalid));
                assert!(!checksum_matches(version, invalid, &crlf_hash));
            }
            assert!(!checksum_matches(version + 1, &lf_hash, &crlf_hash));
        }
        let lf = sha256_hex(b"SELECT 'first\nsecond'");
        let crlf = sha256_hex(b"SELECT 'first\r\nsecond'");
        assert!(!checksum_matches(4, &lf, &crlf));
        assert!(checksum_matches(4, &lf, &lf));
    }

    // Materialize a real old schema and its ledger without applying later migrations.
    fn old_database(conn: &Connection, version: usize) -> StorageResult<()> {
        conn.execute_batch(
            "PRAGMA foreign_keys = ON;
             CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                name TEXT NOT NULL,
                checksum TEXT NOT NULL,
                applied_at_ms INTEGER NOT NULL
             );",
        )?;
        for migration in &MIGRATIONS[..version] {
            conn.execute_batch(migration.sql)?;
            conn.execute(
                "INSERT INTO schema_migrations (version, name, checksum, applied_at_ms)
                 VALUES (?1, ?2, ?3, 1)",
                params![
                    migration.version,
                    migration.name,
                    sha256_hex(migration.sql.as_bytes())
                ],
            )?;
        }
        assert_eq!(current_schema_version(conn)?, version as i64);
        Ok(())
    }

    fn insert_tier(conn: &Connection, id: &str, tier: &str) -> StorageResult<()> {
        conn.execute(
            "INSERT INTO chats
                (id, active_branch_id, active_leaf_node_id, execution_tier, created_at_ms, updated_at_ms, last_message_at_ms)
             VALUES (?1, 'main', ?1, ?2, 1, 1, 1)",
            params![id, tier],
        )?;
        conn.execute(
            "INSERT INTO chat_nodes (id, chat_id, branch_id, seq, role, created_at_ms)
             VALUES (?1, ?1, 'main', 1, 'user', 1)",
            params![id],
        )?;
        conn.execute(
            "INSERT INTO works
                (id, parent_chat_id, parent_node_id, prompt, execution_tier, budget_mode_json, status, created_at_ms, updated_at_ms)
             VALUES (?1, ?1, ?1, 'test', ?2, '{}', 'queued', 1, 1)",
            params![id, tier],
        )?;
        conn.execute(
            "INSERT INTO work_notifications (id, work_id, chat_id, kind, summary, created_at_ms)
             VALUES (?1, ?1, ?1, 'milestone', 'test', 1)",
            params![id],
        )?;
        Ok(())
    }

    fn check_tier(conn: &Connection, id: &str, expected: &str) -> StorageResult<()> {
        // The tier migration rebuilds both parent tables. Merely checking the tier
        // values would miss an accidental cascade or a nulled parent pointer.
        let mut linked = conn.prepare(
            "SELECT 1 FROM chats c
             JOIN chat_nodes n ON n.chat_id = c.id AND n.id = c.active_leaf_node_id
             JOIN works w ON w.parent_chat_id = c.id AND w.parent_node_id = n.id
             JOIN work_notifications t ON t.work_id = w.id AND t.chat_id = c.id
             WHERE c.id = ?1 AND w.id = ?1 AND c.execution_tier = ?2 AND w.execution_tier = ?2",
        )?;
        assert!(
            linked.exists(params![id, expected])?,
            "lost tier or links for {id}"
        );
        Ok(())
    }

    #[test]
    fn v2_migrates_legacy_deep_tiers_to_pro_and_accepts_new_boost() -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("old-tiers.db");
        let mut conn = Connection::open(&path)?;
        old_database(&conn, 1)?;
        for tier in ["standard", "boost", "deep_research"] {
            insert_tier(&conn, tier, tier)?;
        }
        run_migrations(&mut conn)?;
        insert_tier(&conn, "new_boost", "boost")?;
        for sql in [
            "UPDATE chats SET execution_tier = 'deep_research' WHERE id = 'new_boost'",
            "UPDATE works SET execution_tier = 'deep_research' WHERE id = 'new_boost'",
        ] {
            assert!(conn.execute(sql, []).is_err());
        }
        drop(conn);

        let mut conn = Connection::open(&path)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        run_migrations(&mut conn)?;
        assert_eq!(current_schema_version(&conn)?, 5);
        check_tier(&conn, "standard", "standard")?;
        check_tier(&conn, "boost", "pro")?;
        check_tier(&conn, "deep_research", "pro")?;
        check_tier(&conn, "new_boost", "boost")?;
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        Ok(())
    }

    #[test]
    fn failed_migration_rolls_back_schema_and_ledger_and_can_retry() -> StorageResult<()> {
        let mut conn = Connection::open_in_memory()?;
        old_database(&conn, 1)?;
        insert_tier(&conn, "legacy", "boost")?;
        // Fail after each migration's DDL but before its ledger row commits.
        for target in [2, 3, 4] {
            conn.execute_batch(&format!(
                "CREATE TEMP TRIGGER reject_migration BEFORE INSERT ON schema_migrations
                 WHEN NEW.version = {target} BEGIN SELECT RAISE(ABORT, 'test rollback'); END;"
            ))?;
            assert!(run_migrations(&mut conn).is_err());
            assert_eq!(current_schema_version(&conn)?, target - 1);
            assert!(conn.is_autocommit());
            assert_eq!(
                conn.query_row("PRAGMA foreign_keys", [], |row| row.get::<_, i64>(0))?,
                1
            );
            check_tier(&conn, "legacy", if target == 2 { "boost" } else { "pro" })?;
            let missing = if target < 4 {
                "idx_project_memories_previous_version"
            } else {
                "idx_work_rollback_checkpoint"
            };
            assert!(
                !conn
                    .prepare("SELECT 1 FROM sqlite_schema WHERE name = ?1")?
                    .exists([missing])?
            );
            conn.execute_batch("DROP TRIGGER reject_migration;")?;
        }
        run_migrations(&mut conn)?;
        assert_eq!(current_schema_version(&conn)?, 5);
        check_tier(&conn, "legacy", "pro")?;
        Ok(())
    }

    #[test]
    fn v3_indexes_version_checks_and_keeps_existing_chains_and_tiers() -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("project-history.db");
        let conn = Connection::open(&path)?;
        old_database(&conn, 2)?;
        for tier in ["standard", "boost", "pro"] {
            insert_tier(&conn, tier, tier)?;
        }
        conn.execute_batch(
            "INSERT INTO projects (id, name, workspace_mode, created_at_ms, updated_at_ms)
             VALUES ('p', 'history', 'none', 1, 1);
             INSERT INTO project_memories
                 (id, chain_id, previous_version_id, project_id, content, version, status, created_at_ms, updated_at_ms)
             VALUES ('m1','m1',NULL,'p','old',1,'superseded',1,1),
                    ('m2','m1','m1','p','current',2,'active',1,2);",
        )?;
        drop(conn);

        // Upgrade the old file, then run ordinary startup on the migrated file.
        for _ in 0..2 {
            let mut conn = Connection::open(&path)?;
            conn.execute_batch("PRAGMA foreign_keys = ON;")?;
            run_migrations(&mut conn)?;
            assert_eq!(current_schema_version(&conn)?, 5);
            for tier in ["standard", "boost", "pro"] {
                check_tier(&conn, tier, tier)?;
            }
            assert!(conn.prepare(
                "SELECT 1 FROM project_memories old
                 JOIN project_memories cur ON cur.previous_version_id = old.id AND cur.chain_id = old.chain_id
                 WHERE old.id = 'm1' AND old.previous_version_id IS NULL AND old.content = 'old'
                   AND old.version = 1 AND old.status = 'superseded'
                   AND cur.id = 'm2' AND cur.content = 'current' AND cur.version = 2 AND cur.status = 'active'",
            )?.exists([])?);
            assert!(
                conn.prepare(
                    "SELECT 1 FROM pragma_index_list('project_memories')
                     WHERE name = 'idx_project_memories_previous_version' AND partial = 1",
                )?
                .exists([])?
            );

            // Exercise the foreign-key lookup generated by SQLite itself.
            let plan = conn
                .prepare("EXPLAIN QUERY PLAN DELETE FROM project_memories WHERE project_id = ?1")?
                .query_map(["p"], |row| row.get::<_, String>(3))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            assert!(
                plan.iter()
                    .any(|step| step.contains("idx_project_memories_previous_version")),
                "{plan:?}"
            );
            assert!(
                conn.execute("DELETE FROM project_memories WHERE id = 'm1'", [])
                    .is_err()
            );
            assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        }
        Ok(())
    }
}
