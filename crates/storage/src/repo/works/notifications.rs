//! Stable inbox pagination and atomic, branch-local report delivery.
use super::*;
use crate::models::Chat;
use crate::repo::chats::resolve_lineage_leaf;

#[derive(Default)]
pub struct InboxQuery {
    pub status: Option<WorkNotificationStatus>,
    pub branch_id: Option<String>,
    pub before_id: Option<String>,
    pub descending: bool,
    pub proactive: bool,
    pub limit: usize,
}

pub struct InboxPage {
    pub notifications: Vec<WorkNotification>,
    pub next_before_id: Option<String>,
}

/// Small projection for the Chat tool picker. Keep prompts, result arrays and
/// checkpoint paths out of list pages, even for a large delegated run.
pub struct ChatWorkPreview {
    pub id: String,
    pub title: String,
    pub status: String,
    pub phase: String,
    pub execution_tier: String,
    pub summary: Option<String>,
    pub partial: bool,
    pub report_status: Option<String>,
    pub permission_tier: Option<String>,
    pub max_permission_tier: Option<String>,
    pub permission_revision: u64,
}

// A shared ancestor of two branches is valid in both. Depth must decrease
// on every edge, so a corrupt cycle cannot hang a read or the SQLite writer.
const LINEAGE: &str = "WITH RECURSIVE lineage(id,parent_id,depth,branch_role) AS (
    SELECT id,parent_id,depth,branch_role FROM chat_nodes
    WHERE chat_id = :chat AND id = :leaf AND visibility = 'visible'
    UNION ALL
    SELECT n.id,n.parent_id,n.depth,n.branch_role FROM chat_nodes n
    JOIN lineage l ON l.parent_id = n.id AND l.depth = n.depth + 1
    WHERE n.chat_id = :chat AND n.visibility = 'visible'
) ";

// A legacy inbox payload can retain a parent whose FK was later cleared.
// Such a reference must still resolve, never silently become a global report.
const VISIBLE: &str = "w.parent_chat_id = :chat
    AND w.parent_project_id IS (SELECT project_id FROM chats WHERE id = :chat) AND (
    coalesce(w.parent_node_id, json_extract(n.payload_json, '$.parent_node_id')) IS NULL OR
    coalesce(w.parent_node_id, json_extract(n.payload_json, '$.parent_node_id'))
        IN (SELECT id FROM lineage WHERE branch_role = 'active')
)";

const CHAT_WORK_VISIBLE: &str = "w.parent_chat_id = :chat AND c.active_branch_id = :branch
                  AND w.parent_project_id IS c.project_id
                  AND (w.parent_node_id IN (SELECT id FROM lineage WHERE branch_role = 'active')
                    OR (w.parent_node_id IS NULL AND NOT EXISTS (
                        SELECT 1 FROM work_notifications n WHERE n.work_id = w.id AND n.chat_id = :chat
                          AND json_extract(n.payload_json, '$.parent_node_id') IS NOT NULL
                          AND json_extract(n.payload_json, '$.parent_node_id') NOT IN
                              (SELECT id FROM lineage WHERE branch_role = 'active')
                    )))";

pub(super) fn check_permission_parent(
    tx: &Transaction<'_>,
    work_id: &str,
    scope: &workspace::PermissionParent,
) -> StorageResult<()> {
    let leaf = resolve_lineage_leaf(tx, &scope.chat_id, Some(&scope.branch_id))?;
    let sql = format!("{LINEAGE} SELECT 1 FROM works w JOIN chats c ON c.id=w.parent_chat_id
        WHERE w.id=:work AND c.temporary=0 AND {CHAT_WORK_VISIBLE}");
    if scope.user_node_id.as_ref().is_some_and(|node| Some(node) != leaf.as_ref())
        || !tx.prepare_cached(&sql)?.exists(rusqlite::named_params! {
            ":chat": scope.chat_id, ":branch": scope.branch_id, ":leaf": leaf, ":work": work_id,
        })?
    {
        return Err(StorageError::Conflict {
            entity: "work_permission",
            id: work_id.into(),
            reason: "当前会话分支无法调整此任务的权限。".into(),
        });
    }
    Ok(())
}

impl WorksRepo {
    /// Check scope in the same read transaction as the selected leaf. A
    /// report's explicit batch narrows branch visibility, never expands it.
    /// If an old parent FK was cleared, honor any retained notification
    /// origin. Only genuinely chat-wide Works are visible without a node.
    pub async fn visible_chat_works(
        &self,
        chat_id: &str,
        branch_id: &str,
        work_id: Option<&str>,
        batch: Option<&[String]>,
        offset: usize,
        limit: usize,
    ) -> StorageResult<Vec<ChatWorkPreview>> {
        let chat = chat_id.to_owned();
        let branch = branch_id.to_owned();
        let work = work_id.map(str::to_owned);
        let batch = batch.map(serde_json::to_string).transpose()?;
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let count = limit.clamp(1, 101) as i64;
        self.db.read_interactive(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let leaf = resolve_lineage_leaf(&tx, &chat, Some(&branch))?;
            // Keep the ID equality directly indexable on specific inspections.
            let selector = if work.is_some() { "w.id = :work" } else { ":work IS NULL" };
            let sql = format!("{LINEAGE}
                SELECT w.id, substr(w.title,1,128), w.status, w.phase, w.execution_tier,
                       substr(w.summary,1,256),
                       (substr(w.title,129,1) <> '' OR coalesce(substr(w.summary,257,1),'') <> ''),
                       (SELECT n.status FROM work_notifications n
                        WHERE n.work_id = w.id AND n.chat_id = :chat
                        ORDER BY n.created_at_ms DESC, n.id DESC LIMIT 1),
                       w.permission_tier, w.max_permission_tier, w.permission_revision
                FROM works w JOIN chats c ON c.id = w.parent_chat_id
                WHERE {CHAT_WORK_VISIBLE} AND {selector}
                  AND (:batch IS NULL OR w.id IN (SELECT value FROM json_each(:batch)))
                ORDER BY w.created_at_ms DESC, w.id DESC LIMIT :count OFFSET :offset");
            let mut stmt = tx.prepare_cached(&sql)?;
            let rows = stmt.query_map(rusqlite::named_params! {
                ":chat": chat, ":leaf": leaf, ":branch": branch, ":work": work,
                ":batch": batch, ":offset": offset, ":count": count,
            }, |r| Ok(ChatWorkPreview {
                id: r.get(0)?, title: r.get(1)?, status: r.get(2)?, phase: r.get(3)?,
                execution_tier: r.get(4)?, summary: r.get(5)?, partial: r.get(6)?,
                report_status: r.get(7)?, permission_tier: r.get(8)?, max_permission_tier: r.get(9)?,
                permission_revision: i64_to_u64(r.get(10)?),
            }))?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        }).await
    }

    pub async fn inbox_page(&self, chat_id: &str, query: InboxQuery) -> StorageResult<InboxPage> {
        let chat = chat_id.to_owned();
        let limit = query.limit.clamp(1, 200);
        self.db.read_interactive(move |conn| {
            let tx = conn.unchecked_transaction()?;
            let leaf = if let Some(branch) = &query.branch_id {
                resolve_lineage_leaf(&tx, &chat, Some(branch))?
            } else {
                None
            };
            let dir = if query.descending { "DESC" } else { "ASC" };
            let cmp = if query.descending { "<" } else { ">" };
            let sql = format!("{LINEAGE}
                SELECT n.id,n.work_id,n.chat_id,n.batch_id,n.kind,n.status,
                       n.summary,n.payload_json,n.created_at_ms,n.delivered_at_ms
                FROM work_notifications n JOIN works w ON n.work_id = w.id
                WHERE n.chat_id = :chat AND (:status IS NULL OR n.status = :status)
                  AND (:scoped = 0 OR ({VISIBLE}))
                  AND (:proactive = 0 OR (w.callback_policy != 'silent_inbox'
                    AND coalesce(json_extract(n.payload_json, '$.callback_policy'),'') != 'silent_inbox'))
                  AND (:cursor IS NULL OR (n.created_at_ms,n.id) {cmp}
                     (SELECT created_at_ms,id FROM work_notifications WHERE chat_id = :chat AND id = :cursor))
                ORDER BY n.created_at_ms {dir},n.id {dir} LIMIT :count");
            let mut stmt = tx.prepare_cached(&sql)?;
            let mut rows = stmt.query(rusqlite::named_params! {
                ":chat": chat,
                ":leaf": leaf,
                ":scoped": query.branch_id.is_some(),
                ":proactive": query.proactive,
                ":status": query.status.map(|s| s.as_str()),
                ":cursor": query.before_id,
                ":count": (limit + 1) as i64,
            })?;
            let mut notifications = Vec::new();
            let mut next_before_id = None;
            while let Some(row) = rows.next()? {
                if notifications.len() == limit {
                    next_before_id = notifications.last().map(|n: &WorkNotification| n.id.clone());
                    break;
                }
                notifications.push(row_to_work_notification_sql(row)??);
            }
            Ok(InboxPage { notifications, next_before_id })
        }).await
    }
}

pub(in crate::repo) fn acknowledge_at_head(
    tx: &Transaction<'_>,
    chat: &Chat,
    ids: &[String],
    now: u64,
) -> StorageResult<()> {
    let sql = format!(
        "{LINEAGE}
        UPDATE work_notifications SET status = 'delivered', delivered_at_ms = :now
        WHERE id IN (
            SELECT n.id FROM work_notifications n JOIN works w ON w.id = n.work_id
            WHERE n.id IN (SELECT value FROM json_each(:ids))
              AND n.chat_id = :chat AND n.status = 'unread' AND {VISIBLE}
        )"
    );
    let changed = tx.execute(
        &sql,
        rusqlite::named_params! {
            ":chat": chat.id, ":leaf": chat.active_leaf_node_id,
            ":now": u64_to_i64(now), ":ids": serde_json::to_string(ids)?,
        },
    )?;
    if changed != ids.len() {
        return Err(StorageError::Conflict {
            entity: "work_notification",
            id: chat.id.clone(),
            reason: "report sources changed before delivery".into(),
        });
    }
    Ok(())
}
