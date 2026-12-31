//! Local-first sovereign storage engine for OpenO1 (`openo1-storage`).
//!
//! Architecture highlights:
//! - **SQLite WAL engine** (`~/.openo1/openo1.db`, `rusqlite` bundled):
//!   - `PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL; PRAGMA foreign_keys=ON;`
//!   - **Single dedicated OS writer thread** consuming commands over a bounded channel
//!     (serializes all writes, eliminates `SQLITE_BUSY`, never blocks Tokio async workers).
//!   - **Concurrent read-only connection pool** (`PRAGMA query_only=ON; PRAGMA mmap_size=268435456;`)
//!     with a reserved interactive priority lane for Chat (`memory_recall` / UI reads).
//!   - Explicit versioned schema migrations (`schema_migrations`) with SHA-256 drift detection.
//! - **Single hybrid CJK + Code FTS5 table** (`search_fts` + $O(\log N)$ `search_fts_map`):
//!   - Pure Rust normalizer shared identically between index and query time:
//!     CJK bigrams + isolated single chars (zero unigram flood on multi-char runs),
//!     ASCII/code `snake_case` & `camelCase` identifier splitting.
//! - **Global sharded SHA-256 `ArtifactStore`** (`~/.openo1/artifacts/xx/art_<sha256>.blob`):
//!   - Cross-Work content-addressed deduplication, 64 KiB streaming read/write,
//!     OS-native atomic replace (`MoveFileExW` on Windows / `rename` on Unix).
//! - **Windows DPAPI `SecretStore`**:
//!   - Local API key encryption via `CryptProtectData` / `CryptUnprotectData` with
//!     non-Windows fallback; listing APIs return strictly masked views.

pub mod artifacts;
pub mod atomic_fs;
pub mod db;
pub mod error;
pub mod file_locator;
pub mod fts;
pub mod migrations;
pub mod models;
pub mod openai_import;
pub mod repo;
pub mod secret;
pub mod sha256;
pub mod time;

use std::path::Path;
use std::path::PathBuf;

pub use artifacts::ArtifactBlobRef;
pub use artifacts::ArtifactStore;
pub use artifacts::is_text_mime;
pub use artifacts::read_file_slice_utf8;
pub use artifacts::sniff_mime_type;
pub use artifacts::supports_cow_reflink;
pub use artifacts::validate_artifact_id;
pub use artifacts::validate_external_ref_id;
pub use file_locator::FileIdentity;
pub use file_locator::LocateOutcome;
pub use file_locator::LocatorRoots;
pub use file_locator::inspect_file_identity;
pub use file_locator::is_cloud_placeholder;
pub use file_locator::is_in_recycle_bin;
pub use file_locator::is_non_cloud_reparse_point;
pub use file_locator::locate_external_ref;
pub use file_locator::normalize_local_path;
pub use file_locator::resolve_file_by_id;
pub use atomic_fs::atomic_replace_file;
pub use atomic_fs::atomic_write_bytes;
pub use db::DbConfig;
pub use db::DbEngine;
pub use db::ReadPriority;
pub use error::StorageError;
pub use error::StorageResult;
pub use fts::FtsMatchMode;
pub use fts::compile_fts_query;
pub use fts::normalize_for_fts_index;
pub use models::*;
pub use openai_import::OPENAI_SOURCE;
pub use openai_import::OpenAiImportOptions;
pub use openai_import::OpenAiImportReport;
pub use openai_import::import_openai_export;
pub use repo::chats::ChatsRepo;
pub use repo::library::LibraryRepo;
pub use repo::library::WritableAttachmentTarget;
pub use repo::memory::MemoryRepo;
pub use repo::memory::dream::project::ChatProjectMemory;
pub use repo::openui::OpenUiDocument;
pub use repo::openui::OpenUiOwnerKind;
pub use repo::openui::OpenUiRepo;
pub use repo::openui::OpenUiSurface;
pub use repo::openui::UpsertOpenUiDocument;
pub use repo::projects::ProjectsRepo;
pub use repo::recovery::RecoveryRepo;
pub use repo::settings::SettingsRepo;
pub use repo::settings::sanitize_api_key;
pub use repo::works::WorksRepo;
pub use secret::FallbackPlainProtector;
pub use secret::SecretProtector;
pub use secret::SecretStore;
pub use secret::mask_secret;
pub use sha256::Sha256;
pub use sha256::sha256_hex;
pub use sha256::sha256_reader;

/// Configuration for initializing the complete OpenO1 local storage subsystem.
#[derive(Debug, Clone)]
pub struct StorageConfig {
    pub db: DbConfig,
    pub artifacts_dir: PathBuf,
}

impl StorageConfig {
    /// Builds a `StorageConfig` rooted at `home_dir` (`<home_dir>/openo1.db` and
    /// `<home_dir>/artifacts`).
    pub fn in_dir(home_dir: impl AsRef<Path>) -> Self {
        let root = home_dir.as_ref();
        Self {
            db: DbConfig::new(root.join("openo1.db")),
            artifacts_dir: root.join("artifacts"),
        }
    }

    /// Resolves the default user data directory (`~/.openo1`).
    pub fn default_home_dir() -> PathBuf {
        if let Some(home) = std::env::var_os("OPENO1_HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home);
        }
        #[cfg(windows)]
        {
            if let Some(profile) = std::env::var_os("USERPROFILE")
                && !profile.is_empty()
            {
                return PathBuf::from(profile).join(".openo1");
            }
        }
        if let Some(home) = std::env::var_os("HOME")
            && !home.is_empty()
        {
            return PathBuf::from(home).join(".openo1");
        }
        PathBuf::from(".openo1")
    }

    pub fn default_local() -> Self {
        Self::in_dir(Self::default_home_dir())
    }
}

/// Unified handle to OpenO1's local-first SQLite engine, global sharded `ArtifactStore`,
/// DPAPI `SecretStore`, and all domain repositories.
///
/// Cheap to clone (`Arc`-backed) and safe to share across `crates/runtime` and `crates/daemon`.
#[derive(Clone)]
pub struct Storage {
    db: DbEngine,
    artifacts: ArtifactStore,
    secrets: SecretStore,
    settings: SettingsRepo,
    projects: ProjectsRepo,
    chats: ChatsRepo,
    memory: MemoryRepo,
    works: WorksRepo,
    library: LibraryRepo,
    recovery: RecoveryRepo,
    openui: OpenUiRepo,
}

impl Storage {
    pub fn open(config: StorageConfig) -> StorageResult<Self> {
        Self::open_with_secrets(config, SecretStore::platform_default())
    }

    pub fn open_with_secrets(config: StorageConfig, secrets: SecretStore) -> StorageResult<Self> {
        let artifacts = ArtifactStore::new(config.artifacts_dir)?;
        let db = DbEngine::open(config.db)?;

        let settings = SettingsRepo::new(db.clone(), secrets.clone(), artifacts.clone());
        let projects = ProjectsRepo::new(db.clone());
        let chats = ChatsRepo::new(db.clone());
        let memory = MemoryRepo::new(db.clone());
        let works = WorksRepo::new(db.clone());
        let library = LibraryRepo::new(db.clone(), artifacts.clone());
        let recovery = RecoveryRepo::new(db.clone());
        let openui = OpenUiRepo::new(db.clone(), chats.clone());

        Ok(Self {
            db,
            artifacts,
            secrets,
            settings,
            projects,
            chats,
            memory,
            works,
            library,
            recovery,
            openui,
        })
    }

    /// Opens storage rooted at `home_dir` (`<home_dir>/openo1.db`, `<home_dir>/artifacts`).
    pub fn open_in_dir(home_dir: impl AsRef<Path>) -> StorageResult<Self> {
        Self::open(StorageConfig::in_dir(home_dir))
    }

    /// Opens the default local sovereign store at `~/.openo1`.
    pub fn open_default() -> StorageResult<Self> {
        Self::open(StorageConfig::default_local())
    }

    pub fn db(&self) -> &DbEngine {
        &self.db
    }

    pub fn artifacts(&self) -> &ArtifactStore {
        &self.artifacts
    }

    pub fn secrets(&self) -> &SecretStore {
        &self.secrets
    }

    pub fn settings(&self) -> &SettingsRepo {
        &self.settings
    }

    pub fn projects(&self) -> &ProjectsRepo {
        &self.projects
    }

    pub fn chats(&self) -> &ChatsRepo {
        &self.chats
    }

    pub fn memory(&self) -> &MemoryRepo {
        &self.memory
    }

    pub fn works(&self) -> &WorksRepo {
        &self.works
    }

    pub fn library(&self) -> &LibraryRepo {
        &self.library
    }

    pub fn recovery(&self) -> &RecoveryRepo {
        &self.recovery
    }

    pub fn openui(&self) -> &OpenUiRepo {
        &self.openui
    }

    /// Flushes WAL checkpoint and shuts down the dedicated SQLite writer thread cleanly.
    pub async fn shutdown(&self) -> StorageResult<()> {
        self.db.shutdown().await
    }
}
