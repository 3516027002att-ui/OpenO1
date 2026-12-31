use openo1_protocol::{
    SWARM_MAX_MEMBERS, SWARM_MAX_POST_BYTES, SWARM_MAX_POSTS, SwarmBoard, SwarmPost, SwarmState,
};
use rusqlite::{OptionalExtension, Transaction, params};

use super::WorksRepo;
use crate::error::{StorageError, StorageResult};

fn require_swarm(tx: &Transaction<'_>, work_id: &str) -> StorageResult<()> {
    let swarm = tx
        .query_row(
            "SELECT execution_tier = 'swarm' FROM works WHERE id = ?1",
            [work_id],
            |row| row.get::<_, bool>(0),
        )
        .optional()?
        .ok_or_else(|| StorageError::NotFound {
            entity: "work",
            id: work_id.to_owned(),
        })?;
    if !swarm {
        return Err(StorageError::InvalidArgument(
            "只有 Swarm 任务具有团队看板。".into(),
        ));
    }
    Ok(())
}

fn conflict(work_id: &str, reason: &str) -> StorageError {
    StorageError::Conflict {
        entity: "work_swarm",
        id: work_id.to_owned(),
        reason: reason.to_owned(),
    }
}

impl WorksRepo {
    /// Append the delta and replace its snapshot atomically. Only an exact
    /// retry of the latest committed batch succeeds without advancing it.
    pub async fn publish_swarm(
        &self,
        state: &SwarmState,
        posts: &[SwarmPost],
    ) -> StorageResult<bool> {
        let revision = state.revision;
        let head = state.head_seq;
        if !(1..=i64::MAX as u64).contains(&revision)
            || head > SWARM_MAX_POSTS as u64
            || posts.len() as u64 > head
            || state.members.len() > SWARM_MAX_MEMBERS
            || state
                .members
                .iter()
                .any(|member| member.validate_at(head).is_err())
        {
            return Err(StorageError::InvalidArgument(
                "invalid Swarm snapshot".into(),
            ));
        }
        let previous = head - posts.len() as u64;
        let mut encoded = Vec::with_capacity(posts.len());
        for (index, post) in posts.iter().enumerate() {
            if post.seq != previous + index as u64 + 1
                || post.reply_to.is_some_and(|seq| seq == 0 || seq >= post.seq)
                || post.body.len() > SWARM_MAX_POST_BYTES
                || post.recipients.len() > SWARM_MAX_MEMBERS
            {
                return Err(StorageError::InvalidArgument("invalid Swarm post".into()));
            }
            encoded.push((post.seq, serde_json::to_string(post)?));
        }
        let work_id = state.work_id.clone();
        let json = serde_json::to_string(state)?;
        self.db
            .write_tx(move |tx| {
                require_swarm(tx, &work_id)?;
                let (current, last, prior) = tx
                    .query_row(
                        "SELECT revision, head_seq, previous_head_seq
                         FROM work_swarm_boards WHERE work_id = ?1",
                        [&work_id],
                        |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, u64>(2)?)),
                    )
                    .optional()?
                    .unwrap_or_default();
                if current == revision && head == last && previous == prior {
                    let same = tx.prepare_cached(
                        "SELECT 1 FROM work_swarm_boards WHERE work_id = ?1 AND state_json = ?2",
                    )?.exists(params![work_id, json])?;
                    if !same {
                        return Err(conflict(&work_id, "conflicting Swarm snapshot"));
                    }
                    let mut check_post = tx.prepare_cached(
                        "SELECT 1 FROM work_swarm_posts WHERE work_id = ?1 AND seq = ?2 AND post_json = ?3",
                    )?;
                    for (seq, post) in encoded {
                        if !check_post.exists(params![work_id, seq, post])? {
                            return Err(conflict(&work_id, "conflicting Swarm post"));
                        }
                    }
                    return Ok(false);
                }
                if revision != current + 1 || previous != last {
                    return Err(conflict(&work_id, "non-contiguous Swarm revision or post sequence"));
                }
                tx.execute(
                    "INSERT INTO work_swarm_boards
                         (work_id, revision, head_seq, previous_head_seq, state_json)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(work_id) DO UPDATE SET
                         revision = excluded.revision, head_seq = excluded.head_seq,
                         previous_head_seq = excluded.previous_head_seq, state_json = excluded.state_json",
                    params![work_id, revision, head, previous, json],
                )?;
                let mut insert = tx.prepare_cached(
                    "INSERT INTO work_swarm_posts (work_id, seq, post_json) VALUES (?1, ?2, ?3)",
                )?;
                for (seq, post) in encoded {
                    insert.execute(params![work_id, seq, post])?;
                }
                Ok(true)
            })
            .await
    }

    pub async fn load_swarm(&self, work_id: &str) -> StorageResult<Option<SwarmBoard>> {
        self.read_swarm(work_id, None, SWARM_MAX_POSTS).await
    }

    pub async fn swarm_page(
        &self,
        work_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> StorageResult<SwarmBoard> {
        if limit == 0 {
            return Err(StorageError::InvalidArgument(
                "Swarm page limit must be positive".into(),
            ));
        }
        Ok(self
            .read_swarm(work_id, before, limit.min(200))
            .await?
            .unwrap_or_else(|| SwarmBoard {
                state: SwarmState::empty(work_id.to_owned()),
                posts: Vec::new(),
                next_before: None,
            }))
    }

    async fn read_swarm(
        &self,
        work_id: &str,
        before: Option<u64>,
        limit: usize,
    ) -> StorageResult<Option<SwarmBoard>> {
        let work_id = work_id.to_owned();
        self.db
            .read_background(move |conn| {
                // Read both halves from one WAL snapshot even if a writer
                // appends more messages while a page is being decoded.
                let tx = conn.unchecked_transaction()?;
                require_swarm(&tx, &work_id)?;
                let Some((revision, head, json)) = tx
                    .query_row(
                        "SELECT revision, head_seq, state_json FROM work_swarm_boards WHERE work_id = ?1",
                        [&work_id],
                        |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u64>(1)?, r.get::<_, String>(2)?)),
                    )
                    .optional()?
                else {
                    return Ok(None);
                };
                let state: SwarmState = serde_json::from_str(&json)?;
                if state.work_id != work_id || state.revision != revision || state.head_seq != head {
                    return Err(conflict(&work_id, "inconsistent Swarm snapshot"));
                }
                let through = head.min(before.unwrap_or(u64::MAX).saturating_sub(1));
                let first = through.saturating_sub(limit as u64) + 1;
                let mut posts = Vec::with_capacity((through + 1 - first) as usize);
                {
                    let mut stmt = tx.prepare_cached(
                        "SELECT seq, post_json FROM work_swarm_posts
                         WHERE work_id = ?1 AND seq BETWEEN ?2 AND ?3 ORDER BY seq",
                    )?;
                    let mut rows = stmt.query(params![work_id, first, through])?;
                    for seq in first..=through {
                        let Some(row) = rows.next()? else {
                            return Err(conflict(&work_id, "missing Swarm post"));
                        };
                        let rusqlite::types::ValueRef::Text(bytes) = row.get_ref(1)? else {
                            return Err(conflict(&work_id, "invalid Swarm post encoding"));
                        };
                        let post: SwarmPost = serde_json::from_slice(bytes)?;
                        if row.get::<_, u64>(0)? != seq || post.seq != seq {
                            return Err(conflict(&work_id, "inconsistent Swarm post sequence"));
                        }
                        posts.push(post);
                    }
                }
                tx.commit()?;
                Ok(Some(SwarmBoard {
                    state,
                    posts,
                    next_before: (first > 1).then_some(first),
                }))
            })
            .await
    }
}

#[cfg(test)]
mod tests {
    use openo1_protocol::{OrchestrationProfileKind, SwarmPhase, SwarmPostKind};
    use serde_json::json;

    use super::*;
    use crate::db::{DbConfig, DbEngine};

    async fn create(
        repo: &WorksRepo,
        id: &str,
        tier: OrchestrationProfileKind,
    ) -> StorageResult<()> {
        let work = repo
            .create_work(serde_json::from_value(json!({
                "id": id, "prompt": "test", "execution_tier": tier,
            }))?)
            .await?;
        assert_eq!(work.execution_tier, tier);
        Ok(())
    }

    fn post(seq: u64) -> SwarmPost {
        SwarmPost {
            seq,
            ts_ms: seq,
            sender: "review".into(),
            recipients: vec!["lead".into()],
            kind: SwarmPostKind::Report,
            body: format!("report {seq}"),
            reply_to: (seq > 1).then_some(seq - 1),
        }
    }

    #[tokio::test]
    async fn concurrent_swarm_revisions_are_atomic_and_only_exact_retries_are_idempotent()
    -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let config = DbConfig::new(dir.path().join("swarm.db"));
        let db = DbEngine::open(config.clone())?;
        let repo = WorksRepo::new(db.clone());
        create(&repo, "a", OrchestrationProfileKind::Swarm).await?;
        let mut state = SwarmState::empty("a".into());
        state.revision = 1;
        state.head_seq = 2;
        let posts = [post(1), post(2)];
        let (left, right) = tokio::join!(
            repo.publish_swarm(&state, &posts),
            repo.publish_swarm(&state, &posts)
        );
        assert_ne!(left?, right?);
        assert!(repo.publish_swarm(&state, &[]).await.is_err());
        let mut changed = posts.clone();
        changed[0].body = "conflicting body".into();
        assert!(repo.publish_swarm(&state, &changed).await.is_err());
        let original = state.clone();
        state.phase = SwarmPhase::Working;
        assert!(repo.publish_swarm(&state, &posts).await.is_err());
        state.revision = 2;
        assert!(repo.publish_swarm(&state, &[]).await?);
        assert!(!repo.publish_swarm(&state, &[]).await?);
        assert!(repo.publish_swarm(&original, &posts).await.is_err());
        let mut next = state.clone();
        next.revision = 3;
        next.head_seq = 4;
        assert!(repo.publish_swarm(&next, &[post(4)]).await.is_err());
        assert!(
            repo.publish_swarm(&next, &[post(4), post(3)])
                .await
                .is_err()
        );

        db.write_tx(|tx| {
            tx.execute_batch(
                "CREATE TRIGGER reject_fourth BEFORE INSERT ON work_swarm_posts
                 WHEN NEW.seq = 4 BEGIN SELECT RAISE(ABORT, 'interrupted write'); END;",
            )?;
            Ok(())
        })
        .await?;
        assert!(matches!(
            repo.publish_swarm(&next, &[post(3), post(4)]).await,
            Err(StorageError::Sqlite(_))
        ));
        db.shutdown().await?;
        drop((db, repo));

        let db = DbEngine::open(config)?;
        let repo = WorksRepo::new(db.clone());
        let recovered = repo.load_swarm("a").await?.unwrap();
        assert_eq!(recovered.state, state);
        assert_eq!(recovered.posts, posts);
        db.write_tx(|tx| {
            tx.execute_batch("DROP TRIGGER reject_fourth")?;
            Ok(())
        })
        .await?;
        assert!(repo.publish_swarm(&next, &[post(3), post(4)]).await?);
        db.shutdown().await
    }

    #[tokio::test]
    async fn swarm_pages_are_bounded_scoped_and_deleted_with_the_work() -> StorageResult<()> {
        let dir = tempfile::tempdir()?;
        let db = DbEngine::open(DbConfig::new(dir.path().join("swarm.db")))?;
        let repo = WorksRepo::new(db.clone());
        create(&repo, "a", OrchestrationProfileKind::Swarm).await?;
        create(&repo, "b", OrchestrationProfileKind::Swarm).await?;
        create(&repo, "c", OrchestrationProfileKind::Standard).await?;
        assert!(matches!(
            repo.load_swarm("missing").await,
            Err(StorageError::NotFound { .. })
        ));
        assert!(matches!(
            repo.load_swarm("c").await,
            Err(StorageError::InvalidArgument(_))
        ));
        assert!(repo.swarm_page("a", None, 0).await.is_err());
        let mut state = SwarmState::empty("a".into());
        state.revision = 1;
        state.head_seq = 203;
        let posts = (1..=203).map(post).collect::<Vec<_>>();
        repo.publish_swarm(&state, &posts).await?;
        assert!(repo.load_swarm("b").await?.is_none());
        assert_eq!(
            repo.swarm_page("b", None, 5).await?.state,
            SwarmState::empty("b".into())
        );
        let latest = repo.swarm_page("a", Some(u64::MAX), usize::MAX).await?;
        assert_eq!(latest.posts, posts[3..]);
        assert_eq!(latest.next_before, Some(4));
        let earlier = repo.swarm_page("a", latest.next_before, 5).await?;
        assert_eq!(earlier.posts, posts[..3]);
        assert_eq!(earlier.next_before, None);
        assert!(repo.swarm_page("a", Some(1), 1).await?.posts.is_empty());
        assert_eq!(repo.load_swarm("a").await?.unwrap().posts, posts);
        state.work_id = "b".into();
        state.head_seq = 1;
        repo.publish_swarm(&state, &posts[..1]).await?;
        state.work_id = "c".into();
        assert!(repo.publish_swarm(&state, &posts[..1]).await.is_err());
        db.write_tx(|tx| {
            assert!(
                tx.execute(
                    "UPDATE work_swarm_posts SET post_json = '{}' WHERE work_id = 'a'",
                    []
                )
                .is_err()
            );
            assert!(
                tx.execute("DELETE FROM work_swarm_posts WHERE work_id = 'a'", [])
                    .is_err()
            );
            tx.execute("DELETE FROM works WHERE id = 'a'", [])?;
            assert!(
                !tx.prepare("SELECT 1 FROM work_swarm_posts WHERE work_id = 'a'")?
                    .exists([])?
            );
            assert!(!tx.prepare("PRAGMA foreign_key_check")?.exists([])?);
            Ok(())
        })
        .await?;
        assert_eq!(repo.load_swarm("b").await?.unwrap().posts, posts[..1]);
        db.shutdown().await
    }
}
