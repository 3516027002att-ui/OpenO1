use std::fs;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::thread;
use std::thread::JoinHandle;
use std::time::Duration;

use rusqlite::Connection;
use rusqlite::OpenFlags;
use rusqlite::Transaction;
use rusqlite::TransactionBehavior;
use tokio::sync::OwnedSemaphorePermit;
use tokio::sync::Semaphore;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tracing::warn;

use crate::error::StorageError;
use crate::error::StorageResult;
use crate::migrations;

/// Priority lane for read-only WAL pool queries.
///
/// `Interactive` queries (Chat `memory_recall`, UI window & outline fetches) can access both
/// the general pool and the reserved interactive slots, guaranteeing zero starvation even under
/// saturated background Boost/Dream read load.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadPriority {
    Interactive,
    Background,
}

/// Configuration for the SQLite storage engine.
#[derive(Debug, Clone)]
pub struct DbConfig {
    pub db_path: PathBuf,
    /// Total concurrent read-only WAL connections.
    pub read_pool_size: usize,
    /// Subset of `read_pool_size` strictly reserved for `ReadPriority::Interactive` callers.
    pub reserved_chat_readers: usize,
    /// Bounded command queue depth for the single dedicated writer thread.
    pub writer_queue_capacity: usize,
    /// `PRAGMA mmap_size` in bytes on read-only connections (default: 256 MiB).
    pub read_mmap_size_bytes: i64,
    /// `PRAGMA busy_timeout` in milliseconds.
    pub busy_timeout_ms: u64,
}

impl DbConfig {
    pub fn new(db_path: PathBuf) -> Self {
        Self {
            db_path,
            read_pool_size: 8,
            reserved_chat_readers: 2,
            writer_queue_capacity: 512,
            read_mmap_size_bytes: 268_435_456, // 256 MiB
            busy_timeout_ms: 5_000,
        }
    }
}

type WriteTask = Box<dyn FnOnce(&mut Connection) + Send + 'static>;

enum WriterCommand {
    Execute(WriteTask),
    Shutdown(oneshot::Sender<StorageResult<()>>),
}

/// Constructed only after reserving a writer slot. Shutdown can already be
/// ahead of this command in the FIFO, in which case dropping the command must
/// still notify the subscriber, even if the original caller has gone away.
struct WriteCompletion<T, F: FnOnce(StorageResult<T>)> {
    callback: Option<F>,
    result_type: std::marker::PhantomData<fn(T)>,
}

impl<T, F: FnOnce(StorageResult<T>)> WriteCompletion<T, F> {
    fn finish(&mut self, result: StorageResult<T>) {
        if let Some(callback) = self.callback.take() {
            callback(result);
        }
    }
}

impl<T, F: FnOnce(StorageResult<T>)> Drop for WriteCompletion<T, F> {
    fn drop(&mut self) {
        self.finish(Err(StorageError::EngineClosed));
    }
}

pub(crate) fn execute_write_tx<T>(
    conn: &mut Connection,
    f: impl FnOnce(&Transaction<'_>) -> StorageResult<T>,
) -> StorageResult<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let out = f(&tx)?;
    tx.commit()?;
    Ok(out)
}

struct ReadPoolInner {
    connections: Mutex<Vec<Connection>>,
    general_permits: Arc<Semaphore>,
    interactive_permits: Arc<Semaphore>,
}

/// RAII checkout guard ensuring the SQLite connection is ALWAYS pushed back to the pool
/// BEFORE the semaphore permit is released, even if a closure panics.
struct PooledReadConn {
    conn: Option<Connection>,
    pool: Arc<ReadPoolInner>,
    _permit: OwnedSemaphorePermit,
}

impl PooledReadConn {
    fn as_ref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("pooled connection present until drop")
    }
}

impl Drop for PooledReadConn {
    fn drop(&mut self) {
        if let Some(conn) = self.conn.take() {
            let mut guard = self
                .pool
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.push(conn);
        }
        // `_permit` drops AFTER `conn` is pushed back to `connections`.
    }
}

/// Concurrent SQLite engine:
/// - **Single dedicated OS writer thread** consuming commands over a bounded channel
///   (serializes all writes, eliminates write-write `SQLITE_BUSY`, never blocks Tokio workers).
/// - **Concurrent WAL read-only connection pool** (`query_only=ON`, `mmap_size=256MiB`)
///   with a reserved interactive lane for Chat.
#[derive(Clone)]
pub struct DbEngine {
    // All repositories built from the same engine must share one ID namespace.
    pub(crate) temporary_chats: Arc<crate::repo::chats::TemporaryChats>,
    db_path: PathBuf,
    writer_tx: mpsc::Sender<WriterCommand>,
    read_pool: Arc<ReadPoolInner>,
    writer_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
}

impl DbEngine {
    pub fn open(config: DbConfig) -> StorageResult<Self> {
        if config.read_pool_size == 0 {
            return Err(StorageError::InvalidArgument(
                "read_pool_size must be >= 1".to_string(),
            ));
        }
        if config.writer_queue_capacity == 0 {
            return Err(StorageError::InvalidArgument(
                "writer_queue_capacity must be >= 1".to_string(),
            ));
        }

        if let Some(parent) = config.db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        // Open and initialize the sole writer connection synchronously on startup so WAL mode
        // and all schema migrations are guaranteed visible before read-only readers connect.
        let mut writer_conn = open_writer_connection(&config.db_path, config.busy_timeout_ms)?;
        migrations::run_migrations(&mut writer_conn)?;
        let temporary_chats = Arc::new(crate::repo::chats::TemporaryChats::open(&writer_conn)?);

        let total_readers = config.read_pool_size;
        let reserved_chat = config
            .reserved_chat_readers
            .min(total_readers.saturating_sub(1));
        let general_count = total_readers - reserved_chat;

        let mut reader_conns = Vec::with_capacity(total_readers);
        for _ in 0..total_readers {
            let conn = open_reader_connection(
                &config.db_path,
                config.read_mmap_size_bytes,
                config.busy_timeout_ms,
            )?;
            reader_conns.push(conn);
        }

        let (writer_tx, mut writer_rx) =
            mpsc::channel::<WriterCommand>(config.writer_queue_capacity);

        let writer_handle = thread::Builder::new()
            .name("openo1-sqlite-writer".to_string())
            .spawn(move || {
                while let Some(cmd) = writer_rx.blocking_recv() {
                    match cmd {
                        WriterCommand::Execute(task) => task(&mut writer_conn),
                        WriterCommand::Shutdown(reply) => {
                            // A sender can own a permit without having pushed
                            // its command yet. Stop new reservations and reject
                            // the entire tail, including late permit sends,
                            // before acknowledging shutdown. Never execute a
                            // write queued after the shutdown boundary.
                            writer_rx.close();
                            while let Some(rejected) = writer_rx.blocking_recv() {
                                drop(rejected);
                            }
                            let res = writer_conn
                                .execute_batch("PRAGMA wal_checkpoint(PASSIVE);")
                                .map_err(StorageError::from);
                            let _ = reply.send(res);
                            return;
                        }
                    }
                }
                if let Err(err) = writer_conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);") {
                    warn!(error = %err, "sqlite writer passive wal_checkpoint on drop failed");
                }
            })
            .map_err(StorageError::Io)?;

        let read_pool = Arc::new(ReadPoolInner {
            connections: Mutex::new(reader_conns),
            general_permits: Arc::new(Semaphore::new(general_count)),
            interactive_permits: Arc::new(Semaphore::new(reserved_chat)),
        });

        Ok(Self {
            temporary_chats,
            db_path: config.db_path,
            writer_tx,
            read_pool,
            writer_handle: Arc::new(Mutex::new(Some(writer_handle))),
        })
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    /// Executes a write closure on the dedicated writer thread with raw `Connection` access.
    pub async fn write<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> StorageResult<T> + Send + 'static,
    {
        let (tx, rx) = oneshot::channel();
        let task: WriteTask = Box::new(move |conn| {
            let _ = tx.send(f(conn));
        });
        self.writer_tx
            .send(WriterCommand::Execute(task))
            .await
            .map_err(|_| StorageError::EngineClosed)?;
        rx.await.map_err(|_| StorageError::EngineClosed)?
    }

    /// Executes a write closure inside an atomic `BEGIN IMMEDIATE` SQLite transaction
    /// on the single dedicated writer thread.
    pub async fn write_tx<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StorageResult<T> + Send + 'static,
    {
        self.write(move |conn| execute_write_tx(conn, f)).await
    }

    /// A cancellation-safe notification for event publication. The callback
    /// runs outside the transaction and must never wait for another DB task.
    pub(crate) async fn write_tx_then<T, U, F, C>(&self, f: F, complete: C) -> U
    where
        T: Send + 'static,
        U: Send + 'static,
        F: FnOnce(&Transaction<'_>) -> StorageResult<T> + Send + 'static,
        C: FnOnce(StorageResult<T>) -> U + Send + 'static,
    {
        // Before admission cancellation drops the request without a callback.
        // Afterwards ownership belongs to the writer, not to the waiting future.
        let Ok(slot) = self.writer_tx.reserve().await else {
            return complete(Err(StorageError::EngineClosed));
        };
        let (reply, result) = oneshot::channel();
        let mut completion = WriteCompletion {
            callback: Some(move |outcome| {
                let _ = reply.send(complete(outcome));
            }),
            result_type: std::marker::PhantomData,
        };
        slot.send(WriterCommand::Execute(Box::new(move |conn| {
            completion.finish(execute_write_tx(conn, f));
        })));
        result.await.expect("writer completion callback panicked")
    }

    /// Acquires a read-only WAL connection respecting priority lanes and executes `f` on
    /// Tokio's blocking pool so reads never stall async workers.
    pub async fn read<T, F>(&self, priority: ReadPriority, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StorageResult<T> + Send + 'static,
    {
        let permit = self.acquire_read_permit(priority).await?;
        let conn = {
            let mut guard = self
                .read_pool
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.pop().ok_or(StorageError::EngineClosed)?
        };
        let pooled = PooledReadConn {
            conn: Some(conn),
            pool: Arc::clone(&self.read_pool),
            _permit: permit,
        };

        tokio::task::spawn_blocking(move || {
            let res = f(pooled.as_ref());
            drop(pooled);
            res
        })
        .await
        .map_err(|err| StorageError::Io(std::io::Error::other(err.to_string())))?
    }

    /// Convenience helper for interactive Chat / UI reads.
    pub async fn read_interactive<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StorageResult<T> + Send + 'static,
    {
        self.read(ReadPriority::Interactive, f).await
    }

    /// Convenience helper for background Dream / Work reads (cannot touch reserved Chat slots).
    pub async fn read_background<T, F>(&self, f: F) -> StorageResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> StorageResult<T> + Send + 'static,
    {
        self.read(ReadPriority::Background, f).await
    }

    async fn acquire_read_permit(
        &self,
        priority: ReadPriority,
    ) -> StorageResult<OwnedSemaphorePermit> {
        match priority {
            ReadPriority::Background => self
                .read_pool
                .general_permits
                .clone()
                .acquire_owned()
                .await
                .map_err(|_| StorageError::EngineClosed),
            ReadPriority::Interactive => {
                // Fast path: prefer general pool first so reserved Chat slots remain free for bursts.
                if let Ok(permit) = self.read_pool.general_permits.clone().try_acquire_owned() {
                    return Ok(permit);
                }
                if let Ok(permit) = self
                    .read_pool
                    .interactive_permits
                    .clone()
                    .try_acquire_owned()
                {
                    return Ok(permit);
                }
                // Both saturated: race whichever frees first, biased toward reserved lane.
                let reserved = self.read_pool.interactive_permits.clone();
                let general = self.read_pool.general_permits.clone();
                tokio::select! {
                    biased;
                    res = reserved.acquire_owned() => res.map_err(|_| StorageError::EngineClosed),
                    res = general.acquire_owned() => res.map_err(|_| StorageError::EngineClosed),
                }
            }
        }
    }

    /// Flushes a passive WAL checkpoint and cleanly stops the dedicated writer thread.
    pub async fn shutdown(&self) -> StorageResult<()> {
        let (tx, rx) = oneshot::channel();
        if self
            .writer_tx
            .send(WriterCommand::Shutdown(tx))
            .await
            .is_ok()
        {
            let res = rx.await.map_err(|_| StorageError::EngineClosed)?;
            let handle = self
                .writer_handle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take();
            if let Some(handle) = handle {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = handle.join();
                })
                .await;
            }
            self.temporary_chats.close_all().await;
            return res;
        }
        Ok(())
    }
}

fn open_writer_connection(path: &Path, busy_timeout_ms: u64) -> StorageResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_CREATE
            | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.execute_batch(
        "
        PRAGMA journal_mode = WAL;
        PRAGMA synchronous = NORMAL;
        PRAGMA foreign_keys = ON;
        PRAGMA cache_size = -32000;
        PRAGMA temp_store = MEMORY;
        PRAGMA wal_autocheckpoint = 1000;
        ",
    )?;
    Ok(conn)
}

fn open_reader_connection(
    path: &Path,
    mmap_size_bytes: i64,
    busy_timeout_ms: u64,
) -> StorageResult<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    let pragmas = format!(
        "
        PRAGMA query_only = ON;
        PRAGMA foreign_keys = ON;
        PRAGMA mmap_size = {mmap_size_bytes};
        PRAGMA cache_size = -16000;
        PRAGMA temp_store = MEMORY;
        "
    );
    conn.execute_batch(&pragmas)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn shutdown_rejects_a_late_send_from_an_existing_writer_permit() {
        let dir = tempfile::tempdir().unwrap();
        let db = DbEngine::open(DbConfig::new(dir.path().join("late.sqlite"))).unwrap();
        let slot = db.writer_tx.reserve().await.unwrap();
        let close = db.clone();
        let shutdown = tokio::spawn(async move { close.shutdown().await });
        let limit = Duration::from_secs(10);
        tokio::time::timeout(limit, db.writer_tx.closed())
            .await
            .unwrap();
        let (executed, outcome) = oneshot::channel();
        slot.send(WriterCommand::Execute(Box::new(move |_| {
            let _ = executed.send(());
        })));
        assert!(tokio::time::timeout(limit, outcome).await.unwrap().is_err());
        tokio::time::timeout(limit, shutdown)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
