//! Private, non-WAL chat trees. Reuse the regular schema and transactions, but
//! never attach the persistent database, even for a session that reads memory.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock};

use rusqlite::{Connection, Transaction};
use tokio::sync::Mutex;

use super::{Chat, ChatsRepo, DbEngine, StorageError, StorageResult};
use crate::db::execute_write_tx;

type Session = Arc<Mutex<Option<Connection>>>;

#[derive(Default)]
pub(crate) struct TemporaryChats {
    active: RwLock<HashMap<String, Session>>,
    // Maps temporary OpenUI `doc_id` -> owning temporary `chat_id` so document
    // lookups without a `chat_id` query parameter stay strictly in-memory.
    openui_docs: RwLock<HashMap<String, String>>,
    // Existing client-chosen IDs predate the new namespace. Do not hide their history.
    legacy_persistent: HashSet<String>,
    // New clients use a reserved prefix, requiring no per-chat state after
    // deletion. Keep just a fingerprint for arbitrary legacy IDs until shutdown
    // so a late event or retry can never be redirected to a persistent chat.
    custom_ids: RwLock<HashSet<[u8; 32]>>,
}

fn fingerprint(id: &str) -> [u8; 32] {
    let mut hash = crate::Sha256::new();
    hash.update(id.as_bytes());
    hash.finalize()
}

fn conflict(id: &str) -> StorageError {
    StorageError::Conflict {
        entity: "chat",
        id: id.to_owned(),
        reason: "聊天 ID 已被使用或保留，请使用新 ID。".into(),
    }
}

fn missing(id: String) -> StorageError {
    StorageError::NotFound { entity: "chat", id }
}

async fn blocking<T: Send + 'static>(
    operation: impl FnOnce() -> StorageResult<T> + Send + 'static,
) -> StorageResult<T> {
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e)))?
}

impl TemporaryChats {
    pub(crate) fn open(disk: &Connection) -> StorageResult<Self> {
        let mut stmt =
            disk.prepare("SELECT id FROM chats WHERE id GLOB 'chat_tmp_*' AND temporary = 0")?;
        let legacy_persistent = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(Self {
            legacy_persistent,
            ..Default::default()
        })
    }

    fn reserved(&self, id: &str) -> bool {
        if id.starts_with("chat_tmp_") {
            return !self.legacy_persistent.contains(id);
        }
        let custom = self
            .custom_ids
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !custom.is_empty() && custom.contains(&fingerprint(id))
    }

    fn session(&self, id: &str) -> Option<Session> {
        self.active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    async fn remove(&self, id: &str, session: Session) -> bool {
        // An operation that already selected this connection either finishes
        // before close or sees None. It cannot fall back to a different DB.
        let mut guard = session.lock().await;
        let Some(connection) = guard.take() else {
            return false;
        };
        self.active
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(id);
        self.openui_docs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|_, cid| cid != id);
        drop(guard);
        let _ = tokio::task::spawn_blocking(move || drop(connection)).await;
        true
    }

    pub(crate) async fn close_all(&self) {
        // Called after the writer has stopped accepting chat registrations.
        self.openui_docs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        let sessions = std::mem::take(
            &mut *self
                .active
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if !sessions.is_empty() {
            let _ = tokio::task::spawn_blocking(move || {
                for session in sessions.into_values() {
                    let connection = session.blocking_lock().take();
                    drop(connection);
                }
            })
            .await;
        }
    }
}

impl ChatsRepo {
    /// Includes retired IDs, for event/approval producers that may run late.
    pub fn is_temporary_id(&self, id: &str) -> bool {
        self.db.temporary_chats.reserved(id)
    }

    pub(crate) fn ensure_persistent_id(&self, id: &str) -> StorageResult<()> {
        if self.is_temporary_id(id) {
            Err(conflict(id))
        } else {
            Ok(())
        }
    }

    pub(super) async fn insert_chat(
        &self,
        id: String,
        temporary: bool,
        insert: impl FnOnce(&Transaction<'_>) -> StorageResult<Chat> + Send + 'static,
    ) -> StorageResult<Chat> {
        if !temporary {
            let repo = self.clone();
            return self
                .db
                .write_tx(move |tx| {
                    repo.ensure_persistent_id(&id)?;
                    insert(tx)
                })
                .await;
        }
        // Build privately on a blocking worker. No read pool, OS thread or
        // long-running schema migration on the persistent writer per session.
        let (chat, connection) = blocking(move || {
            let mut conn = Connection::open_in_memory()?;
            conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;")?;
            crate::migrations::run_migrations(&mut conn)?;
            let chat = execute_write_tx(&mut conn, insert)?;
            Ok((chat, conn))
        })
        .await?;
        let registry = self.db.temporary_chats.clone();
        if registry.legacy_persistent.contains(&id) {
            return Err(conflict(&id));
        }
        // Serialize the ID check and publication with ordinary creates/imports.
        // Only a SELECT runs against disk, with no title, message or metadata.
        self.db
            .write(move |disk| {
                if disk
                    .prepare_cached("SELECT 1 FROM chats WHERE id = ?1")?
                    .exists([&id])?
                {
                    return Err(conflict(&id));
                }
                let mut live = registry
                    .active
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if live.contains_key(&id) {
                    return Err(conflict(&id));
                }
                if !id.starts_with("chat_tmp_") {
                    registry
                        .custom_ids
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(fingerprint(&id));
                }
                live.insert(id, Arc::new(Mutex::new(Some(connection))));
                Ok(chat)
            })
            .await
    }

    /// Registers a temporary OpenUI document ID against its owning temporary chat
    /// while that chat is still live (avoiding stale entries after concurrent delete).
    pub(crate) fn register_openui_doc(&self, doc_id: String, chat_id: String) {
        let is_live = self
            .db
            .temporary_chats
            .active
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(&chat_id);
        if is_live {
            self.db
                .temporary_chats
                .openui_docs
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(doc_id, chat_id);
        }
    }

    /// Resolves the temporary chat owning `doc_id`, if any.
    pub(crate) fn lookup_openui_temp_chat(&self, doc_id: &str) -> Option<String> {
        self.db
            .temporary_chats
            .openui_docs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(doc_id)
            .cloned()
    }

    pub(crate) fn chat_db(&self, id: &str) -> ChatDb<'_> {
        if !self.is_temporary_id(id) {
            return ChatDb::Persistent(&self.db);
        }
        ChatDb::Temporary(id.to_owned(), self.db.temporary_chats.session(id))
    }

    pub(super) async fn delete_temporary(&self, id: &str) -> bool {
        let registry = &self.db.temporary_chats;
        let Some(session) = registry.session(id) else {
            return false;
        };
        registry.remove(id, session).await
    }
}

pub(crate) enum ChatDb<'a> {
    Persistent(&'a DbEngine),
    Temporary(String, Option<Session>),
}

impl ChatDb<'_> {
    pub(crate) async fn read_interactive<T: Send + 'static>(
        self,
        read: impl FnOnce(&Connection) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        match self {
            Self::Persistent(db) => db.read_interactive(read).await,
            Self::Temporary(id, session) => with_session(id, session, move |conn| read(conn)).await,
        }
    }

    pub(crate) async fn write_tx<T: Send + 'static>(
        self,
        write: impl FnOnce(&Transaction<'_>) -> StorageResult<T> + Send + 'static,
    ) -> StorageResult<T> {
        match self {
            Self::Persistent(db) => db.write_tx(write).await,
            Self::Temporary(id, session) => {
                with_session(id, session, move |conn| execute_write_tx(conn, write)).await
            }
        }
    }
}

async fn with_session<T: Send + 'static>(
    id: String,
    session: Option<Session>,
    operation: impl FnOnce(&mut Connection) -> StorageResult<T> + Send + 'static,
) -> StorageResult<T> {
    let Some(session) = session else {
        return Err(missing(id));
    };
    // Queue asynchronously; only the session's current owner uses a worker.
    let mut guard = session.lock_owned().await;
    blocking(move || operation(guard.as_mut().ok_or_else(|| missing(id))?)).await
}
