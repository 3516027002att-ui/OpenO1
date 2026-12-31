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
    Migration {
        version: 6,
        name: "v6_reasoning_effort",
        sql: include_str!("sql/v6_reasoning_effort.sql"),
    },
    Migration {
        version: 7,
        name: "v7_work_model_override",
        sql: include_str!("sql/v7_work_model_override.sql"),
    },
    Migration {
        version: 8,
        name: "v8_work_workspace_origin",
        sql: include_str!("sql/v8_work_workspace_origin.sql"),
    },
    Migration {
        version: 9,
        name: "v9_project_scopes",
        sql: include_str!("sql/v9_project_scopes.sql"),
    },
    Migration {
        version: 10,
        name: "v10_chat_project_dream",
        sql: include_str!("sql/v10_chat_project_dream.sql"),
    },
    Migration {
        version: 11,
        name: "v11_work_permissions",
        sql: include_str!("sql/v11_work_permissions.sql"),
    },
    Migration {
        version: 12,
        name: "v12_attachments_recovery_library",
        sql: include_str!("sql/v12_attachments_recovery_library.sql"),
    },
    Migration {
        version: 13,
        name: "v13_workflow_execution_tier",
        sql: include_str!("sql/v13_workflow_execution_tier.sql"),
    },
    Migration {
        version: 14,
        name: "v14_openui_documents",
        sql: include_str!("sql/v14_openui_documents.sql"),
    },
    Migration {
        version: 15,
        name: "v15_library_dedup_and_source_identity",
        sql: include_str!("sql/v15_library_dedup_and_source_identity.sql"),
    },
    Migration {
        version: 16,
        name: "v16_openui_dual_revisions",
        sql: include_str!("sql/v16_openui_dual_revisions.sql"),
    },
    Migration {
        version: 17,
        name: "v17_work_swarm",
        sql: include_str!("sql/v17_work_swarm.sql"),
    },
    Migration {
        version: 18,
        name: "v18_model_profiles",
        sql: include_str!("sql/v18_model_profiles.sql"),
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
        5 => [
            "2a676bd183a4ef00dbb3d5b1e78b93195bbd19eaae7bc49434be545284eab305",
            "faa1e3a61e8c5206d7d185fc68d17cc98c2963577c9cba70e05a5477f9c0897b",
        ],
        6 => [
            "6d1918762ab8d80618c2be8f85f8a1bc0b9191a6dd3d454bcec28dfe334dd832",
            "404352ad1ef5ab0ec76ddd07aaa96d61c22c98cdcc95d050b1293265cfda8e3a",
        ],
        7 => [
            "a74aef8a10e05ab05529e5e044ceb48040f89303e803723e5e6558c65a653912",
            "5c6d4e1ac74f281011f8ab8a7ddc900c4aa73c615d9e7bbcc4dfeb256542d81d",
        ],
        8 => [
            "d087d3d3c34209e4cf9a63f91b7752b8f9bd77b2a2b7ca2f145af6b5f2143059",
            "cc9fe5309b4f6670429d7792f956d878502a0c43fca2a0cbefaa5fb0676b4dab",
        ],
        9 => [
            "231347ab2f392aeb968a7ef628135001e3fb6661129854f6bdea19327b740c72",
            "d6fa7fa0007b82911dde7e28578c41534f5c3bdd88a565e76d9f5d42859b4ca7",
        ],
        10 => [
            "285d3e638794566be4781129cd62aa5fc9f9dcd352b0cf4a963696375c891104",
            "0ef3311e8bf40b9f264b8fdfc16f23bf94eb02cb26de07fc42377556c08aec2d",
        ],
        11 => [
            "c2af011219f7970dafc75e1226c281a8fa1618dac77ee327accb0c37fff9317a",
            "774f3e364ee4d6d7e3e0f2200c37114ee8a27d16e96ef59c45938bfd120c26ac",
        ],
        12 => [
            "2d91b0887eb211926c1b3c4d185b7009f6e694695a082f85b6b59ca4863075d3",
            "a16b7c82e4f6186c16352ba39501b8e676b526fa5e7d4c6032f7a4ef0e5f5cb8",
        ],
        13 => [
            "6cc9cc39f83bc4848e7e016fa56e7e509b4be41e31e6bc71ac25d993d54d1587",
            "8d5d464557937d9ea376e552354bf0ff99f1cbcce3182bf94befd122a1bd99d8",
        ],
        14 => [
            "3989d45d616b195e6086a1a02fd957593aa3b67199e504cb4f4d9dd16541c030",
            "e8c3b3fa9d0795e06df74f7f5914f8e613ee8da422d5009809df8f3c22485e94",
        ],
        15 => [
            "421f22058404c74a3482ea582832a1fb13ec4aa2a277fa2ac1a970884de45f9c",
            "ca442924862951dca92c4dfa7a56f4460b562cdb8391dfa2bf7fe1bab869b80c",
        ],
        16 => [
            "dc1cc85879960d43827efe1760bca7f10988d653cf58e30f22a66be7830d6391",
            "f246349c99af5e532346b9c34f1775237b9fb0925a4225dc493bd17d8ac104bd",
        ],
        17 => [
            "02c09293d2978ad85cdcca712cf20ca0c59cab3aba631ef520cf6e8dc79ad118",
            "d05f853c21dcf5d811c3cef1fb70600b666ba05f469030229c959a0397403059",
        ],
        18 => [
            "e7ada797497a677a3cdc9b5090640c14e1f47559d895340faa33e9951551c5ff",
            "345893aacdf43ec8dbe018d0a60ce371266bee0879230a875b3b8426b9379390",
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
        let rebuilds_foreign_key_parents = migration.version == 2 || migration.version == 14;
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
    fn v17_enables_swarm_without_detaching_existing_works() -> StorageResult<()> {
        let mut conn = Connection::open_in_memory()?;
        old_database(&conn, 16)?;
        for tier in ["standard", "boost", "workflow", "pro"] {
            insert_tier(&conn, tier, tier)?;
        }
        run_migrations(&mut conn)?;
        insert_tier(&conn, "swarm", "swarm")?;
        for tier in ["standard", "boost", "workflow", "pro", "swarm"] {
            check_tier(&conn, tier, tier)?;
        }
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        Ok(())
    }

    #[test]
    fn v6_preserves_imports_and_extends_effort_without_losing_links() -> StorageResult<()> {
        use crate::models::parse_reasoning_effort;
        use openo1_protocol::ReasoningEffort;

        let mut conn = Connection::open_in_memory()?;
        old_database(&conn, 5)?;
        insert_tier(&conn, "legacy", "boost")?;
        conn.execute_batch(
            "INSERT INTO model_providers (id, name, base_url, created_at_ms, updated_at_ms)
             VALUES ('p', 'provider', 'https://example.invalid', 1, 1);
             INSERT INTO model_bindings (role, provider_id, model_id, reasoning_effort, updated_at_ms)
             VALUES ('chat', 'p', 'model', 'medium', 1);
             UPDATE chats SET reasoning_effort = 'low', external_source = 'import', external_id = 'c',
                 starred = 1, do_not_remember = 1, metadata_json = '{\"imported\":true}';
             UPDATE works SET reasoning_effort = 'high';
             INSERT INTO artifacts (artifact_id, sha256, byte_len, kind, created_at_ms,
                 last_accessed_at_ms, source_chat_id, source_node_id)
             VALUES ('file', 'hash', 1, 'file', 1, 1, 'legacy', 'legacy');
             CREATE TEMP TRIGGER reject_v6 BEFORE INSERT ON schema_migrations
             WHEN NEW.version = 6 BEGIN SELECT RAISE(ABORT, 'test rollback'); END;",
        )?;
        assert!(run_migrations(&mut conn).is_err());
        assert_eq!(current_schema_version(&conn)?, 5);
        assert!(
            conn.execute("UPDATE chats SET reasoning_effort = 'max'", [])
                .is_err()
        );
        conn.execute_batch("DROP TRIGGER reject_v6;")?;
        run_migrations(&mut conn)?;
        assert_eq!(
            current_schema_version(&conn)?,
            MIGRATIONS.last().unwrap().version
        );
        check_tier(&conn, "legacy", "boost")?;
        assert!(conn.prepare(
            "SELECT 1 FROM chats c JOIN artifacts a ON a.source_chat_id = c.id
             WHERE c.external_source = 'import' AND c.external_id = 'c'
               AND c.starred = 1 AND c.do_not_remember = 1 AND c.metadata_json = '{\"imported\":true}'
               AND a.source_node_id = c.active_leaf_node_id",
        )?.exists([])?);
        assert!(
            conn.prepare(
                "SELECT 1 FROM pragma_index_list('chats')
             WHERE name = 'idx_chats_external_ref' AND \"unique\" = 1 AND partial = 1",
            )?
            .exists([])?
        );

        for (table, previous) in [
            ("model_bindings", "medium"),
            ("chats", "low"),
            ("works", "high"),
        ] {
            let get = format!("SELECT reasoning_effort FROM {table}");
            let set = format!("UPDATE {table} SET reasoning_effort = ?1");
            assert_eq!(
                conn.query_row(&get, [], |row| row.get::<_, String>(0))?,
                previous
            );
            assert!(conn.execute(&set, ["unknown"]).is_err());
            for value in [
                None,
                Some("none"),
                Some("minimal"),
                Some("low"),
                Some("medium"),
                Some("high"),
                Some("xhigh"),
                Some("max"),
            ] {
                assert_eq!(conn.execute(&set, [value])?, 1);
                let stored = conn.query_row(&get, [], |row| row.get(0))?;
                assert_eq!(
                    parse_reasoning_effort(stored).map(ReasoningEffort::as_str),
                    value
                );
            }
        }
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        Ok(())
    }

    #[test]
    fn v7_preserves_legacy_works_and_requires_paired_model_ids() -> StorageResult<()> {
        let mut conn = Connection::open_in_memory()?;
        old_database(&conn, 6)?;
        insert_tier(&conn, "legacy", "boost")?;
        conn.execute_batch(
            "CREATE TEMP TRIGGER reject_v7 BEFORE INSERT ON schema_migrations
             WHEN NEW.version = 7 BEGIN SELECT RAISE(ABORT, 'test rollback'); END;",
        )?;
        assert!(run_migrations(&mut conn).is_err());
        assert_eq!(current_schema_version(&conn)?, 6);
        assert!(
            !conn
                .prepare(
                    "SELECT 1 FROM pragma_table_info('works') WHERE name LIKE 'model_override_%'"
                )?
                .exists([])?
        );
        conn.execute_batch("DROP TRIGGER reject_v7;")?;
        run_migrations(&mut conn)?;
        assert_eq!(
            current_schema_version(&conn)?,
            MIGRATIONS.last().unwrap().version
        );
        check_tier(&conn, "legacy", "boost")?;
        assert!(
            conn.prepare(
                "SELECT 1 FROM works WHERE id = 'legacy'
             AND model_override_provider_id IS NULL AND model_override_model_id IS NULL
             AND workspace_origin IS NULL"
            )?
            .exists([])?
        );
        let set = "UPDATE works SET model_override_provider_id = ?1, model_override_model_id = ?2";
        for pair in [
            [Some("p"), None],
            [None, Some("m")],
            [Some(" "), Some("m")],
            [Some("p"), Some("")],
        ] {
            assert!(conn.execute(set, pair).is_err());
        }
        assert_eq!(conn.execute(set, ["p", "m"])?, 1);
        run_migrations(&mut conn)?;
        assert!(conn.prepare(
            "SELECT 1 FROM works WHERE model_override_provider_id = 'p' AND model_override_model_id = 'm'"
        )?.exists([])?);
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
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
        assert_eq!(
            current_schema_version(&conn)?,
            MIGRATIONS.last().unwrap().version
        );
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
        assert_eq!(
            current_schema_version(&conn)?,
            MIGRATIONS.last().unwrap().version
        );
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
            assert_eq!(
                current_schema_version(&conn)?,
                MIGRATIONS.last().unwrap().version
            );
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

    #[test]
    fn v15_dedups_library_backfills_source_chat_and_preserves_artifacts() -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("library-v15.db");
        let conn = Connection::open(&path)?;
        old_database(&conn, 14)?;
        conn.execute_batch(
            "INSERT INTO chats (id, active_branch_id, active_leaf_node_id, temporary, do_not_remember, created_at_ms, updated_at_ms, last_message_at_ms)
             VALUES ('c_real', 'main', 'n_real', 0, 0, 10, 10, 10),
                    ('c_tmp', 'main', 'n_tmp', 1, 1, 11, 11, 11);

             INSERT INTO artifacts (artifact_id, sha256, byte_len, kind, mime_type, original_name, metadata_json, created_at_ms, last_accessed_at_ms)
             VALUES ('art_11111111', '1111111111111111111111111111111111111111111111111111111111111111', 100, 'upload', 'text/markdown', 'PRD.md', '{}', 100, 100),
                    ('art_22222222', '2222222222222222222222222222222222222222222222222222222222222222', 200, 'upload', 'text/markdown', 'PRD.md', '{}', 200, 200),
                    ('art_33333333', '3333333333333333333333333333333333333333333333333333333333333333', 300, 'upload', 'text/markdown', 'PRD.md', '{}', 300, 300),
                    ('art_aaaaaaaa', 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa', 40, 'upload', 'text/markdown', 'README.md', '{}', 100, 100),
                    ('art_bbbbbbbb', 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb', 50, 'upload', 'text/markdown', 'README.md', '{}', 200, 200);

             INSERT INTO library_entries (id, storage_mode, artifact_id, display_name, mime_type, byte_len, created_at_ms, updated_at_ms)
             VALUES ('lib_old', 'managed_blob', 'art_11111111', 'PRD.md', 'text/markdown', 100, 100, 100),
                    ('lib_mid', 'managed_blob', 'art_22222222', 'prd.md', 'text/markdown; charset=utf-8', 200, 200, 250),
                    ('lib_new', 'managed_blob', 'art_33333333', 'PRD.md', 'text/markdown', 300, 300, 300);

             INSERT INTO chat_nodes (id, chat_id, branch_id, seq, role, attachments_json, created_at_ms)
             VALUES ('n_real', 'c_real', 'main', 1, 'user', '[{\"type\":\"file_artifact\",\"artifact_id\":\"art_33333333\"}]', 400),
                    ('n_tmp', 'c_tmp', 'main', 1, 'user', '[{\"type\":\"file_artifact\",\"artifact_id\":\"art_11111111\"}]', 410),
                    ('n_bad', 'c_real', 'main', 2, 'user', 'not-valid-json', 420);",
        )?;
        // Add two pathed external_ref rows sharing the same basename `README.md`.
        conn.execute_batch(
            "INSERT INTO external_file_refs (id, canonical_path, display_name, mime_type, byte_len, created_at_ms, updated_at_ms)
             VALUES ('xref_a', '  D:\\a\\README.md\\  ', 'README.md', 'text/markdown', 40, 100, 100),
                    ('xref_b', 'D:\\b\\README.md', 'README.md', 'text/markdown', 50, 200, 200);
             INSERT INTO library_entries (id, storage_mode, external_ref_id, display_name, mime_type, byte_len, created_at_ms, updated_at_ms)
             VALUES ('lib_xa', 'external_ref', 'xref_a', 'README.md', 'text/markdown', 40, 100, 100),
                    ('lib_xb', 'external_ref', 'xref_b', 'README.md', 'text/markdown', 50, 200, 200);",
        )?;
        drop(conn);

        let mut conn = Connection::open(&path)?;
        conn.execute_batch("PRAGMA foreign_keys = ON;")?;
        run_migrations(&mut conn)?;
        assert_eq!(current_schema_version(&conn)?, MIGRATIONS.last().unwrap().version);

        // Only the latest pathless PRD.md remains, while both distinct pathed README.md survive.
        let mut stmt = conn.prepare(
            "SELECT id, source_chat_id, source_node_id, source_path_norm FROM library_entries ORDER BY id",
        )?;
        type Row = (String, Option<String>, Option<String>, Option<String>);
        let rows: Vec<Row> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<_>>()?;
        assert_eq!(
            rows,
            vec![
                (
                    "lib_new".to_string(),
                    Some("c_real".to_string()),
                    Some("n_real".to_string()),
                    None,
                ),
                (
                    "lib_xa".to_string(),
                    None,
                    None,
                    Some("d:\\a\\readme.md".to_string()),
                ),
                (
                    "lib_xb".to_string(),
                    None,
                    None,
                    Some("d:\\b\\readme.md".to_string()),
                ),
            ]
        );

        // All 3 immutable SHA-256 artifacts remain untouched.
        let art_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM artifacts", [], |r| r.get(0))?;
        assert_eq!(art_count, 5);
        assert!(!conn.prepare("PRAGMA foreign_key_check")?.exists([])?);
        Ok(())
    }
}
