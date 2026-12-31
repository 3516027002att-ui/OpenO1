//! Repository for Option A many-to-one `library_entries`, Windows `FileId`-tracked
//! `external_file_refs`, storage policy setting, and reference-counted mark-and-sweep GC.

use std::collections::HashSet;
use std::path::Path;

use rusqlite::Connection;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use serde_json::Value;

use crate::artifacts::ArtifactStore;
use crate::artifacts::is_text_mime;
use crate::artifacts::sniff_mime_type;
use crate::artifacts::validate_artifact_id;
use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::file_locator::LocatorRoots;
use crate::file_locator::compute_partial_hash;
use crate::file_locator::inspect_file_identity;
use crate::file_locator::is_in_recycle_bin;
use crate::file_locator::locate_external_ref;
use crate::file_locator::normalize_local_path;
use crate::file_locator::open_no_recall;
use crate::models::ArtifactCategory;
use crate::models::CreateLibraryEntryInput;
use crate::models::ExternalFileRef;
use crate::models::ExternalRefLocateResponse;
use crate::models::ExternalRefStatus;
use crate::models::GcReport;
use crate::models::LibraryEntry;
use crate::models::LibraryEntryPage;
use crate::models::LibraryEntryQuery;
use crate::models::LibraryStorageMode;
use crate::models::LibraryStorageUsage;
use crate::models::RegisterExternalRefInput;
use crate::models::SETTING_LIBRARY_STORAGE_POLICY;
use crate::models::StoragePolicy;
use crate::models::UpdateLibraryEntryRequest;
use crate::repo::settings::SettingsRepo;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

/// Conservative grace period before sweeping unreferenced artifacts so active
/// Chat/Work turns cannot lose freshly written `raw_tool_output` / `tool_artifact`
/// blobs before their owning `chat_nodes.tool_calls_json` or `work_file_changes`
/// row commits.
const ARTIFACT_GC_GRACE_PERIOD_MS: u64 = 5 * 60 * 1000;

#[derive(Debug, Clone)]
pub struct WritableAttachmentTarget {
    pub ref_id: String,
    pub display_name: String,
    pub mime_type: String,
    pub source_kind: &'static str,
    pub canonical_path: std::path::PathBuf,
    pub expected_volume_guid: Option<String>,
    pub expected_file_id_128: Option<String>,
    pub fallback_byte_len: Option<u64>,
}

#[derive(Clone)]
pub struct LibraryRepo {
    db: DbEngine,
    artifacts: ArtifactStore,
}

impl LibraryRepo {
    pub fn new(db: DbEngine, artifacts: ArtifactStore) -> Self {
        Self { db, artifacts }
    }

    // -----------------------------------------------------------------------
    // Storage Policy (Smart / AlwaysManaged / AlwaysExternal)
    // -----------------------------------------------------------------------

    pub async fn get_storage_policy(&self) -> StorageResult<StoragePolicy> {
        self.db
            .read_interactive(|conn| {
                let raw: Option<String> = conn
                    .query_row(
                        "SELECT value_json FROM settings WHERE key = ?1",
                        params![SETTING_LIBRARY_STORAGE_POLICY],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(raw
                    .and_then(|s| serde_json::from_str::<String>(&s).ok())
                    .map(|s| StoragePolicy::parse(&s))
                    .unwrap_or_default())
            })
            .await
    }

    pub async fn set_storage_policy(&self, policy: StoragePolicy) -> StorageResult<StoragePolicy> {
        let value_json = serde_json::to_string(policy.as_str())?;
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO settings (key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                         value_json = excluded.value_json,
                         updated_at_ms = excluded.updated_at_ms",
                    params![SETTING_LIBRARY_STORAGE_POLICY, value_json, u64_to_i64(now)],
                )?;
                Ok(policy)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // External Local File References (deduped + FileId-tracked)
    // -----------------------------------------------------------------------

    pub async fn register_external_ref(
        &self,
        input: RegisterExternalRefInput,
    ) -> StorageResult<(ExternalFileRef, Option<LibraryEntry>, bool /* deduplicated */)> {
        let raw_path = input.path.trim().to_owned();
        if raw_path.is_empty() {
            return Err(StorageError::InvalidArgument(
                "external file path cannot be empty".into(),
            ));
        }

        let probed = tokio::task::spawn_blocking(move || -> StorageResult<_> {
            let path = Path::new(&raw_path);
            let identity = inspect_file_identity(path)?;
            let canonical = identity
                .resolved_path
                .clone()
                .unwrap_or_else(|| path.to_path_buf());
            if is_in_recycle_bin(&canonical) {
                return Err(StorageError::InvalidArgument(
                    "无法引用回收站中的文件。".into(),
                ));
            }
            let display_name = canonical
                .file_name()
                .and_then(|s| s.to_str())
                .map(str::to_owned)
                .unwrap_or_else(|| canonical.to_string_lossy().into_owned());
            let (partial_hash, detected_mime, status) = if identity.is_cloud_placeholder {
                (None, None, ExternalRefStatus::CloudPlaceholder)
            } else {
                let ph = compute_partial_hash(&canonical, identity.byte_len).ok();
                let mime = open_no_recall(&canonical).ok().and_then(|mut f| {
                    use std::io::Read;
                    let mut head = [0u8; 512];
                    let n = f.read(&mut head).ok()?;
                    Some(sniff_mime_type(&head[..n]).to_string())
                });
                (ph, mime, ExternalRefStatus::Ok)
            };
            Ok((canonical, display_name, identity, partial_hash, detected_mime, status))
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))??;

        let (canonical, inferred_name, identity, partial_hash, detected_mime, status) = probed;
        let canonical_str = canonical.to_string_lossy().into_owned();
        let source_path_norm = {
            let n = normalize_local_path(&canonical_str);
            (!n.is_empty()).then_some(n)
        };
        let source_vol = identity.volume_guid_path.clone();
        let source_fid = identity
            .file_id_128
            .as_deref()
            .map(|s| s.to_ascii_lowercase());
        let display_name = input
            .display_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
            .unwrap_or(inferred_name);
        let mime_type = input
            .mime_type
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("application/octet-stream"))
            .or(detected_mime)
            .unwrap_or_else(|| "application/octet-stream".to_string());
        let now = now_epoch_ms();
        let add_to_library = input.add_to_library;

        self.db
            .write_tx(move |tx| {
                // Deduplicate strictly by (volume_guid_path, file_id_128, byte_len, mtime_ns)
                // first so immutable historical snapshots referenced by chat_nodes / works
                // are never clobbered with a newer file's byte_len or mtime_ns.
                let exact_existing: Option<ExternalFileRef> = if let (Some(vol), Some(fid), Some(mtime)) = (
                    identity.volume_guid_path.as_deref(),
                    identity.file_id_128.as_deref(),
                    identity.mtime_ns,
                ) {
                    tx.query_row(
                        &format!(
                            "SELECT {XREF_COLUMNS} FROM external_file_refs
                             WHERE volume_guid_path = ?1 AND LOWER(file_id_128) = LOWER(?2)
                               AND byte_len = ?3 AND mtime_ns = ?4
                             LIMIT 1"
                        ),
                        params![vol, fid, u64_to_i64(identity.byte_len), mtime],
                        row_to_xref,
                    )
                    .optional()?
                } else {
                    tx.query_row(
                        &format!(
                            "SELECT {XREF_COLUMNS} FROM external_file_refs
                             WHERE canonical_path = ?1 AND byte_len = ?2
                               AND COALESCE(partial_hash, '') = COALESCE(?3, '')
                             LIMIT 1"
                        ),
                        params![canonical_str, u64_to_i64(identity.byte_len), partial_hash],
                        row_to_xref,
                    )
                    .optional()?
                };

                // If the file on disk was modified in place (same vol+fid, new size/mtime),
                // reuse the existing xref row ONLY if no chat node, work attachment, injection,
                // draft, or pinned fallback relies on the older version's byte_len snapshot.
                let existing = match exact_existing {
                    Some(found) => Some(found),
                    None => if let (Some(vol), Some(fid)) = (
                        identity.volume_guid_path.as_deref(),
                        identity.file_id_128.as_deref(),
                    ) {
                        let same_file: Option<ExternalFileRef> = tx
                            .query_row(
                                &format!(
                                    "SELECT {XREF_COLUMNS} FROM external_file_refs
                                     WHERE volume_guid_path = ?1 AND LOWER(file_id_128) = LOWER(?2)
                                     ORDER BY updated_at_ms DESC, id DESC LIMIT 1"
                                ),
                                params![vol, fid],
                                row_to_xref,
                            )
                            .optional()?;
                        match same_file {
                            Some(cand) if !is_external_ref_historically_pinned_tx(tx, &cand.id)? => Some(cand),
                            _ => None,
                        }
                    } else {
                        None
                    },
                };

                let (xref, deduplicated) = if let Some(found) = existing {
                    let safe_mtime = if identity_conflicts_tx(
                        tx,
                        &found.id,
                        identity.volume_guid_path.as_deref(),
                        identity.file_id_128.as_deref(),
                        identity.byte_len,
                        identity.mtime_ns,
                    )? {
                        None
                    } else {
                        identity.mtime_ns
                    };
                    let content_changed = found.byte_len != identity.byte_len
                        || found.partial_hash != partial_hash;
                    tx.execute(
                        "UPDATE external_file_refs
                         SET canonical_path = ?2,
                             display_name = ?3,
                             mime_type = ?4,
                             byte_len = ?5,
                             mtime_ns = ?6,
                             partial_hash = COALESCE(?7, partial_hash),
                             content_sha256 = CASE WHEN ?8 THEN NULL ELSE content_sha256 END,
                             status = ?9,
                             last_verified_at_ms = ?10,
                             last_error = NULL,
                             updated_at_ms = ?10
                         WHERE id = ?1",
                        params![
                            found.id,
                            canonical_str,
                            display_name,
                            mime_type,
                            u64_to_i64(identity.byte_len),
                            safe_mtime,
                            partial_hash,
                            content_changed,
                            status.as_str(),
                            u64_to_i64(now),
                        ],
                    )?;
                    let updated = tx.query_row(
                        &format!("SELECT {XREF_COLUMNS} FROM external_file_refs WHERE id = ?1"),
                        params![found.id],
                        row_to_xref,
                    )?;
                    (updated, true)
                } else {
                    let id = new_id("xref");
                    tx.execute(
                        "INSERT INTO external_file_refs (
                            id, canonical_path, display_name, mime_type,
                            volume_guid_path, file_id_128, byte_len, mtime_ns,
                            partial_hash, content_sha256, status, project_id,
                            last_verified_at_ms, last_error, created_at_ms, updated_at_ms
                         ) VALUES (
                            ?1, ?2, ?3, ?4,
                            ?5, ?6, ?7, ?8,
                            ?9, NULL, ?10, ?11,
                            ?12, NULL, ?12, ?12
                         )",
                        params![
                            id,
                            canonical_str,
                            display_name,
                            mime_type,
                            identity.volume_guid_path,
                            source_fid,
                            u64_to_i64(identity.byte_len),
                            identity.mtime_ns,
                            partial_hash,
                            status.as_str(),
                            input.project_id,
                            u64_to_i64(now),
                        ],
                    )?;
                    let created = tx.query_row(
                        &format!("SELECT {XREF_COLUMNS} FROM external_file_refs WHERE id = ?1"),
                        params![id],
                        row_to_xref,
                    )?;
                    (created, false)
                };

                let entry = if add_to_library {
                    let upserted = upsert_library_entry_tx(
                        tx,
                        UpsertLibraryEntryTxInput {
                            storage_mode: LibraryStorageMode::ExternalRef,
                            artifact_id: None,
                            external_ref_id: Some(&xref.id),
                            display_name: &xref.display_name,
                            mime_type: &xref.mime_type,
                            byte_len: xref.byte_len,
                            project_id: input.project_id.as_deref(),
                            source_chat_id: input.source_chat_id.as_deref(),
                            source_node_id: input.source_node_id.as_deref(),
                            source_work_id: input.source_work_id.as_deref(),
                            source_volume_guid: source_vol.as_deref(),
                            source_file_id_128: source_fid.as_deref(),
                            source_path_norm: source_path_norm.as_deref(),
                            metadata_json: "{}",
                            now_ms: now,
                        },
                    )?;
                    Some(upserted)
                } else {
                    None
                };

                Ok((xref, entry, deduplicated))
            })
            .await
    }

    pub async fn get_external_ref(&self, ref_id: &str) -> StorageResult<Option<ExternalFileRef>> {
        let id = ref_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    &format!("SELECT {XREF_COLUMNS} FROM external_file_refs WHERE id = ?1"),
                    params![id],
                    row_to_xref,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    /// Runs the Windows `FileId`-first 4-layer locator and persists updated path/status.
    pub async fn verify_external_ref(
        &self,
        ref_id: &str,
        project_root: Option<std::path::PathBuf>,
    ) -> StorageResult<ExternalRefLocateResponse> {
        let stored = self
            .get_external_ref(ref_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "external_file_ref",
                id: ref_id.to_owned(),
            })?;
        let stored_clone = stored.clone();
        let outcome = tokio::task::spawn_blocking(move || {
            let roots = LocatorRoots::default_with_project(project_root);
            locate_external_ref(&stored_clone, &roots)
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;

        let now = now_epoch_ms();
        let id = stored.id.clone();
        let next_path = outcome
            .resolved_path
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or(stored.canonical_path);
        let next_vol = outcome
            .identity
            .as_ref()
            .and_then(|i| i.volume_guid_path.clone())
            .or(stored.volume_guid_path);
        let next_fid = outcome
            .identity
            .as_ref()
            .and_then(|i| i.file_id_128.as_deref().map(|s| s.to_ascii_lowercase()))
            .or_else(|| stored.file_id_128.map(|s| s.to_ascii_lowercase()));
        let next_len = outcome
            .identity
            .as_ref()
            .map(|i| i.byte_len)
            .unwrap_or(stored.byte_len);
        let next_mtime = outcome
            .identity
            .as_ref()
            .and_then(|i| i.mtime_ns)
            .or(stored.mtime_ns);
        let next_partial = outcome.partial_hash.or(stored.partial_hash);
        let next_sha = outcome.content_sha256.or(stored.content_sha256);
        let status = outcome.status;
        let note = outcome.note.clone();

        let updated = self
            .db
            .write_tx(move |tx| {
                // Guard against colliding with another row holding the same unique
                // (volume_guid_path, file_id_128, byte_len, mtime_ns) identity tuple.
                let safe_mtime = if identity_conflicts_tx(
                    tx,
                    &id,
                    next_vol.as_deref(),
                    next_fid.as_deref(),
                    next_len,
                    next_mtime,
                )? {
                    None
                } else {
                    next_mtime
                };
                tx.execute(
                    "UPDATE external_file_refs
                     SET canonical_path = ?2,
                         volume_guid_path = ?3,
                         file_id_128 = ?4,
                         byte_len = ?5,
                         mtime_ns = ?6,
                         partial_hash = ?7,
                         content_sha256 = ?8,
                         status = ?9,
                         last_verified_at_ms = ?10,
                         last_error = ?11,
                         updated_at_ms = ?10
                     WHERE id = ?1",
                    params![
                        id,
                        next_path,
                        next_vol,
                        next_fid,
                        u64_to_i64(next_len),
                        safe_mtime,
                        next_partial,
                        next_sha,
                        status.as_str(),
                        u64_to_i64(now),
                        note,
                    ],
                )?;
                let next_path_norm = {
                    let n = normalize_local_path(&next_path);
                    (!n.is_empty()).then_some(n)
                };
                tx.execute(
                    "UPDATE library_entries
                     SET byte_len = ?2,
                         source_volume_guid = COALESCE(?3, source_volume_guid),
                         source_file_id_128 = COALESCE(LOWER(?4), source_file_id_128),
                         source_path_norm = COALESCE(?5, source_path_norm),
                         updated_at_ms = ?6
                     WHERE external_ref_id = ?1",
                    params![
                        id,
                        u64_to_i64(next_len),
                        next_vol,
                        next_fid,
                        next_path_norm,
                        u64_to_i64(now),
                    ],
                )?;
                tx.query_row(
                    &format!("SELECT {XREF_COLUMNS} FROM external_file_refs WHERE id = ?1"),
                    params![id],
                    row_to_xref,
                )
                .map_err(StorageError::from)
            })
            .await?;

        Ok(ExternalRefLocateResponse {
            external_ref: updated,
            layer: outcome.layer,
            note: outcome.note,
        })
    }

    /// Manually rebinds an external reference to a new local path chosen by the user.
    pub async fn relocate_external_ref_manual(
        &self,
        ref_id: &str,
        new_path: &str,
    ) -> StorageResult<ExternalFileRef> {
        let trimmed = new_path.trim().to_owned();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidArgument("new path cannot be empty".into()));
        }
        let probed = tokio::task::spawn_blocking(move || -> StorageResult<_> {
            let p = Path::new(&trimmed);
            let identity = inspect_file_identity(p)?;
            let canonical = identity.resolved_path.clone().unwrap_or_else(|| p.to_path_buf());
            if is_in_recycle_bin(&canonical) {
                return Err(StorageError::InvalidArgument(
                    "无法将引用重新定位到回收站内的文件。".into(),
                ));
            }
            let partial = if identity.is_cloud_placeholder {
                None
            } else {
                compute_partial_hash(&canonical, identity.byte_len).ok()
            };
            let status = if identity.is_cloud_placeholder {
                ExternalRefStatus::CloudPlaceholder
            } else {
                ExternalRefStatus::Relocated
            };
            Ok((canonical, identity, partial, status))
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))??;

        let (canonical, identity, partial, status) = probed;
        let canonical_str = canonical.to_string_lossy().into_owned();
        let canonical_norm = {
            let n = normalize_local_path(&canonical_str);
            (!n.is_empty()).then_some(n)
        };
        let fid_lower = identity
            .file_id_128
            .as_deref()
            .map(|s| s.to_ascii_lowercase());
        let display_name = canonical
            .file_name()
            .and_then(|s| s.to_str())
            .map(str::to_owned)
            .unwrap_or_else(|| canonical_str.clone());
        let id = ref_id.to_owned();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let safe_mtime = if identity_conflicts_tx(
                    tx,
                    &id,
                    identity.volume_guid_path.as_deref(),
                    fid_lower.as_deref(),
                    identity.byte_len,
                    identity.mtime_ns,
                )? {
                    None
                } else {
                    identity.mtime_ns
                };
                let changed = tx.execute(
                    "UPDATE external_file_refs
                     SET canonical_path = ?2,
                         display_name = ?3,
                         volume_guid_path = ?4,
                         file_id_128 = ?5,
                         byte_len = ?6,
                         mtime_ns = ?7,
                         partial_hash = ?8,
                         content_sha256 = NULL,
                         status = ?9,
                         last_verified_at_ms = ?10,
                         last_error = NULL,
                         updated_at_ms = ?10
                     WHERE id = ?1",
                    params![
                        id,
                        canonical_str,
                        display_name,
                        identity.volume_guid_path,
                        fid_lower,
                        u64_to_i64(identity.byte_len),
                        safe_mtime,
                        partial,
                        status.as_str(),
                        u64_to_i64(now),
                    ],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "external_file_ref",
                        id,
                    });
                }
                tx.execute(
                    "UPDATE library_entries
                     SET byte_len = ?2,
                         display_name = ?3,
                         source_volume_guid = ?4,
                         source_file_id_128 = ?5,
                         source_path_norm = ?6,
                         updated_at_ms = ?7
                     WHERE external_ref_id = ?1",
                    params![
                        id,
                        u64_to_i64(identity.byte_len),
                        display_name,
                        identity.volume_guid_path,
                        fid_lower,
                        canonical_norm,
                        u64_to_i64(now),
                    ],
                )?;
                tx.query_row(
                    &format!("SELECT {XREF_COLUMNS} FROM external_file_refs WHERE id = ?1"),
                    params![id],
                    row_to_xref,
                )
                .map_err(StorageError::from)
            })
            .await
    }

    /// Marks the single latest active `external_file_refs` row matching `path`
    /// (or its Windows FileId) as `modified_by_agent` and snapshots the post-write
    /// fingerprint so subsequent external user modifications still transition cleanly to `modified`.
    pub async fn mark_external_refs_modified_by_agent(&self, path: &Path) -> StorageResult<usize> {
        self.mark_external_refs_modified_by_agent_with_reason(
            path,
            "已由 Agent 通过 apply_patch 修改",
        )
        .await
    }

    /// Same as [`Self::mark_external_refs_modified_by_agent`] with a caller-supplied reason string.
    pub async fn mark_external_refs_modified_by_agent_with_reason(
        &self,
        path: &Path,
        reason: &str,
    ) -> StorageResult<usize> {
        let reason = reason.to_owned();
        let raw_buf = path.to_path_buf();
        let probed = tokio::task::spawn_blocking(move || {
            let canonical = std::fs::canonicalize(&raw_buf).unwrap_or_else(|_| raw_buf.clone());
            let identity = inspect_file_identity(&canonical).ok();
            let resolved = identity
                .as_ref()
                .and_then(|i| i.resolved_path.clone())
                .unwrap_or_else(|| canonical.clone());
            let partial = identity
                .as_ref()
                .filter(|i| !i.is_cloud_placeholder)
                .and_then(|i| compute_partial_hash(&resolved, i.byte_len).ok());
            (raw_buf, canonical, resolved, identity, partial)
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?;

        let (raw_buf, canonical, resolved, identity, partial) = probed;
        let raw_norm = normalize_local_path(&raw_buf.to_string_lossy());
        let canon_str = canonical.to_string_lossy().into_owned();
        let canon_norm = normalize_local_path(&canon_str);
        let resolved_str = resolved.to_string_lossy().into_owned();
        let resolved_norm = normalize_local_path(&resolved_str);
        let vol = identity.as_ref().and_then(|i| i.volume_guid_path.clone());
        let fid = identity
            .as_ref()
            .and_then(|i| i.file_id_128.as_deref().map(|s| s.to_ascii_lowercase()));
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                // Only update the single latest active reference for this file (preferring
                // rows linked by `library_entries`) so historical `external_file_refs`
                // snapshots referenced by older turns/works never get batch-rewritten.
                // Match via exact `vol+fid` index hit or single-source `normalize_local_path`
                // equality in Rust (never an approximate SQL path regex).
                let latest_id: Option<String> = {
                    let mut best: Option<(bool, i64, String)> = None;
                    let mut consider = |id: String, has_lib: bool, updated: i64| {
                        let rank = (has_lib, updated, id.clone());
                        if best.as_ref().is_none_or(|cur| rank > *cur) {
                            best = Some((has_lib, updated, id));
                        }
                    };
                    if let (Some(v), Some(f)) = (vol.as_deref(), fid.as_deref()) {
                        let mut stmt = tx.prepare(
                            "SELECT x.id,
                                    EXISTS(SELECT 1 FROM library_entries e WHERE e.external_ref_id = x.id),
                                    x.updated_at_ms
                             FROM external_file_refs x
                             WHERE x.volume_guid_path = ?1 AND LOWER(x.file_id_128) = ?2",
                        )?;
                        let rows = stmt.query_map(params![v, f], |r| {
                            Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?, r.get::<_, i64>(2)?))
                        })?;
                        for r in rows {
                            let (id, has_lib, upd) = r?;
                            consider(id, has_lib, upd);
                        }
                    }
                    let target_norms = [raw_norm.as_str(), canon_norm.as_str(), resolved_norm.as_str()];
                    let basename = resolved_norm
                        .rsplit(['\\', '/'])
                        .next()
                        .unwrap_or(resolved_norm.as_str());
                    let like_pat = if basename.is_empty() {
                        None
                    } else {
                        Some(escape_like(basename))
                    };
                    if let Some(pat) = like_pat {
                        let mut stmt = tx.prepare(
                            "SELECT x.id,
                                    x.canonical_path,
                                    EXISTS(SELECT 1 FROM library_entries e WHERE e.external_ref_id = x.id),
                                    x.updated_at_ms
                             FROM external_file_refs x
                             WHERE LOWER(x.canonical_path) LIKE ?1 ESCAPE '\\'
                                OR LOWER(x.display_name) LIKE ?1 ESCAPE '\\'",
                        )?;
                        let rows = stmt.query_map(params![pat], |r| {
                            Ok((
                                r.get::<_, String>(0)?,
                                r.get::<_, String>(1)?,
                                r.get::<_, bool>(2)?,
                                r.get::<_, i64>(3)?,
                            ))
                        })?;
                        for r in rows {
                            let (id, cp, has_lib, upd) = r?;
                            let cp_norm = normalize_local_path(&cp);
                            if !cp_norm.is_empty() && target_norms.contains(&cp_norm.as_str()) {
                                consider(id, has_lib, upd);
                            }
                        }
                    }
                    best.map(|(_, _, id)| id)
                };
                let Some(xref_id) = latest_id else {
                    return Ok(0);
                };
                if let Some(ref id_info) = identity {
                    let id_fid_lower = id_info
                        .file_id_128
                        .as_deref()
                        .map(|s| s.to_ascii_lowercase());
                    let safe_mtime = if identity_conflicts_tx(
                        tx,
                        &xref_id,
                        id_info.volume_guid_path.as_deref(),
                        id_fid_lower.as_deref(),
                        id_info.byte_len,
                        id_info.mtime_ns,
                    )? {
                        None
                    } else {
                        id_info.mtime_ns
                    };
                    tx.execute(
                        "UPDATE external_file_refs
                         SET status = 'modified_by_agent',
                             canonical_path = ?2,
                             volume_guid_path = COALESCE(?3, volume_guid_path),
                             file_id_128 = COALESCE(?4, file_id_128),
                             byte_len = ?5,
                             mtime_ns = COALESCE(?6, mtime_ns),
                             partial_hash = COALESCE(?7, partial_hash),
                             content_sha256 = CASE
                                 WHEN byte_len <> ?5 OR COALESCE(partial_hash, '') <> COALESCE(?7, partial_hash, '')
                                 THEN NULL
                                 ELSE content_sha256
                             END,
                             last_verified_at_ms = ?8,
                             last_error = ?9,
                             updated_at_ms = ?8
                         WHERE id = ?1",
                        params![
                            xref_id,
                            resolved_str,
                            id_info.volume_guid_path,
                            id_fid_lower,
                            u64_to_i64(id_info.byte_len),
                            safe_mtime,
                            partial,
                            u64_to_i64(now),
                            reason,
                        ],
                    )?;
                    tx.execute(
                        "UPDATE library_entries
                         SET byte_len = ?2,
                             source_volume_guid = COALESCE(?3, source_volume_guid),
                             source_file_id_128 = COALESCE(?4, source_file_id_128),
                             source_path_norm = ?5,
                             updated_at_ms = ?6
                         WHERE external_ref_id = ?1",
                        params![
                            xref_id,
                            u64_to_i64(id_info.byte_len),
                            id_info.volume_guid_path,
                            id_fid_lower,
                            resolved_norm,
                            u64_to_i64(now),
                        ],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE external_file_refs
                         SET status = 'modified_by_agent',
                             last_error = ?3,
                             updated_at_ms = ?2
                         WHERE id = ?1",
                        params![xref_id, u64_to_i64(now), reason],
                    )?;
                }
                Ok(1)
            })
            .await
    }

    /// Resolves a writable local filesystem target for an attachment handle
    /// (`xref_...` or `art_...` linked via `library_entries.source_*`).
    ///
    /// Never allows writing directly into immutable `ArtifactStore` blobs,
    /// Recycle Bin entries, cloud placeholders, or non-cloud reparse points
    /// (symlinks / NTFS junctions). If a tracked Windows `FileId` still exists
    /// at a different path, refuses to overwrite the replacement file sitting
    /// at the old path.
    pub async fn resolve_writable_attachment_target(
        &self,
        ref_id: &str,
    ) -> StorageResult<WritableAttachmentTarget> {
        let trimmed = ref_id.trim().to_owned();
        if trimmed.is_empty() {
            return Err(StorageError::InvalidArgument("ref_id 不能为空。".into()));
        }

        let (display_name, mime_type, source_kind, stored_path, stored_vol, stored_fid, fallback_byte_len) =
            if trimmed.starts_with("xref_") {
                let xref = self
                    .get_external_ref(&trimmed)
                    .await?
                    .ok_or_else(|| StorageError::NotFound {
                        entity: "external_file_ref",
                        id: trimmed.clone(),
                    })?;
                if !is_text_mime(&xref.mime_type) {
                    return Err(StorageError::InvalidArgument(format!(
                        "附件 '{}' ({}) 不是可写回的文本文件。",
                        xref.display_name, xref.mime_type
                    )));
                }
                (
                    xref.display_name,
                    xref.mime_type,
                    "external_ref",
                    Some(std::path::PathBuf::from(xref.canonical_path)),
                    xref.volume_guid_path,
                    xref.file_id_128,
                    Some(xref.byte_len),
                )
            } else {
                validate_artifact_id(&trimmed)?;
                let id_for_q = trimmed.clone();
                let meta: Option<(String, String, i64)> = self
                    .db
                    .read_interactive(move |conn| {
                        conn.query_row(
                            "SELECT COALESCE(NULLIF(TRIM(original_name), ''), artifact_id), mime_type, byte_len
                             FROM artifacts WHERE artifact_id = ?1",
                            params![id_for_q],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(StorageError::from)
                    })
                    .await?;
                let Some((name, mime, byte_len)) = meta else {
                    return Err(StorageError::NotFound {
                        entity: "artifact",
                        id: trimmed.clone(),
                    });
                };
                if !is_text_mime(&mime) {
                    return Err(StorageError::InvalidArgument(format!(
                        "附件 '{name}' ({mime}) 不是可写回的文本文件。"
                    )));
                }
                let id_for_lib = trimmed.clone();
                let source_row: Option<(Option<String>, Option<String>, Option<String>)> = self
                    .db
                    .read_interactive(move |conn| {
                        conn.query_row(
                            "SELECT source_volume_guid, source_file_id_128, source_path_norm
                             FROM library_entries
                             WHERE artifact_id = ?1
                               AND (
                                   (source_path_norm IS NOT NULL AND TRIM(source_path_norm) <> '')
                                   OR (
                                       source_volume_guid IS NOT NULL AND TRIM(source_volume_guid) <> ''
                                       AND source_file_id_128 IS NOT NULL AND TRIM(source_file_id_128) <> ''
                                   )
                               )
                             ORDER BY updated_at_ms DESC, id DESC
                             LIMIT 1",
                            params![id_for_lib],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .optional()
                        .map_err(StorageError::from)
                    })
                    .await?;
                let Some((vol, fid, path_norm)) = source_row else {
                    return Err(StorageError::InvalidArgument(format!(
                        "附件 '{name}' 是不可变的资料库副本（无关联的本地磁盘原文件），无法直接写回磁盘。请将原文件直接拖入后再试。"
                    )));
                };
                (
                    name,
                    mime,
                    "managed_source",
                    path_norm
                        .filter(|s| !s.trim().is_empty())
                        .map(std::path::PathBuf::from),
                    vol.filter(|s| !s.trim().is_empty()),
                    fid.filter(|s| !s.trim().is_empty()),
                    Some(i64_to_u64(byte_len)),
                )
            };

        let ref_id_owned = trimmed.clone();
        tokio::task::spawn_blocking(move || -> StorageResult<WritableAttachmentTarget> {
            use crate::file_locator::{
                is_cloud_placeholder, is_non_cloud_reparse_point, resolve_file_by_id,
            };

            let resolved_by_id = stored_vol
                .as_deref()
                .zip(stored_fid.as_deref())
                .and_then(|(v, f)| resolve_file_by_id(v, f));

            let candidate = if let Some(ref sp) = stored_path {
                if let Some(ref by_id) = resolved_by_id {
                    let sp_norm = normalize_local_path(&sp.to_string_lossy());
                    let id_norm = normalize_local_path(&by_id.to_string_lossy());
                    if !sp_norm.is_empty() && sp_norm != id_norm {
                        if sp.exists() {
                            return Err(StorageError::InvalidArgument(format!(
                                "附件 '{display_name}' 对应的原文件已被移动，原路径处现为其他文件。为防误写已拒绝，请重新定位或重新拖入该文件。"
                            )));
                        }
                        by_id.clone()
                    } else {
                        by_id.clone()
                    }
                } else {
                    sp.clone()
                }
            } else if let Some(by_id) = resolved_by_id {
                by_id
            } else {
                return Err(StorageError::InvalidArgument(format!(
                    "无法定位附件 '{display_name}' 对应的本地原文件，请重新拖入或定位。"
                )));
            };

            if is_in_recycle_bin(&candidate) {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 位于回收站中，已拒绝写入。"
                )));
            }
            if is_cloud_placeholder(&candidate) {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 当前为云端占位符（未下载到本地），已拒绝写入。"
                )));
            }
            if is_non_cloud_reparse_point(&candidate) {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 为符号链接或 NTFS 联接点，已拒绝直接写入。"
                )));
            }
            let sym_meta = std::fs::symlink_metadata(&candidate).map_err(|_| {
                StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 对应的本地原文件不存在或无法访问，请重新拖入或定位。"
                ))
            })?;
            if !sym_meta.is_file() {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 对应的目标不是普通文件，已拒绝写入。"
                )));
            }
            let canonical = std::fs::canonicalize(&candidate).map_err(|e| {
                StorageError::InvalidArgument(format!(
                    "无法规范化附件 '{display_name}' 路径: {e}"
                ))
            })?;
            if is_in_recycle_bin(&canonical)
                || is_cloud_placeholder(&canonical)
                || is_non_cloud_reparse_point(&canonical)
            {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 的真实路径受安全策略限制（回收站/云占位符/链接），已拒绝写入。"
                )));
            }
            let norm_cand = normalize_local_path(&candidate.to_string_lossy());
            let norm_canon = normalize_local_path(&canonical.to_string_lossy());
            if norm_cand != norm_canon {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{display_name}' 路径包含链接重定向，已拒绝写入。"
                )));
            }

            Ok(WritableAttachmentTarget {
                ref_id: ref_id_owned,
                display_name,
                mime_type,
                source_kind,
                canonical_path: canonical,
                expected_volume_guid: stored_vol,
                expected_file_id_128: stored_fid,
                fallback_byte_len,
            })
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
    }

    /// Lightweight metadata lookup for Work attachments without exposing SettingsRepo.
    pub async fn artifact_display_meta(
        &self,
        artifact_id: &str,
    ) -> StorageResult<Option<(String, String, u64)>> {
        validate_artifact_id(artifact_id)?;
        let id = artifact_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT COALESCE(NULLIF(TRIM(original_name), ''), artifact_id), mime_type, byte_len
                     FROM artifacts WHERE artifact_id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?, i64_to_u64(r.get(2)?))),
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    /// Returns the fallback `artifact_id` pinned for an `external_ref_id`, if any.
    pub async fn fallback_artifact_for_external_ref(
        &self,
        external_ref_id: &str,
    ) -> StorageResult<Option<String>> {
        let id = external_ref_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT fallback_artifact_id FROM library_entries
                     WHERE external_ref_id = ?1 AND fallback_artifact_id IS NOT NULL
                     ORDER BY updated_at_ms DESC LIMIT 1",
                    params![id],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Many-to-One Library Entries
    // -----------------------------------------------------------------------

    pub async fn ensure_managed_library_entry(
        &self,
        input: CreateLibraryEntryInput,
    ) -> StorageResult<LibraryEntry> {
        let artifact_id = input.artifact_id.ok_or_else(|| {
            StorageError::InvalidArgument("managed library entry requires artifact_id".into())
        })?;
        validate_artifact_id(&artifact_id)?;
        let now = now_epoch_ms();
        let meta_json = serde_json::to_string(&input.metadata)?;
        self.db
            .write_tx(move |tx| {
                upsert_library_entry_tx(
                    tx,
                    UpsertLibraryEntryTxInput {
                        storage_mode: LibraryStorageMode::ManagedBlob,
                        artifact_id: Some(&artifact_id),
                        external_ref_id: None,
                        display_name: &input.display_name,
                        mime_type: &input.mime_type,
                        byte_len: input.byte_len,
                        project_id: input.project_id.as_deref(),
                        source_chat_id: input.source_chat_id.as_deref(),
                        source_node_id: input.source_node_id.as_deref(),
                        source_work_id: input.source_work_id.as_deref(),
                        source_volume_guid: None,
                        source_file_id_128: None,
                        source_path_norm: None,
                        metadata_json: &meta_json,
                        now_ms: now,
                    },
                )
            })
            .await
    }

    pub async fn get_library_entry(&self, entry_id: &str) -> StorageResult<Option<LibraryEntry>> {
        let id = entry_id.to_owned();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    &format!("{LIBRARY_ENTRY_SELECT} WHERE e.id = ?1"),
                    params![id],
                    row_to_library_entry,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn list_library_entries(
        &self,
        query: LibraryEntryQuery,
    ) -> StorageResult<LibraryEntryPage> {
        let limit = if query.limit == 0 {
            50
        } else {
            query.limit.min(200)
        };
        let search = query
            .q
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(escape_like);
        let category = query.category.unwrap_or_default();
        let storage_mode = query.storage_mode;
        let only_archived = query.only_archived;
        let include_archived = query.include_archived;
        let cursor = match (query.before_ts_ms, query.before_id) {
            (Some(ts), Some(id)) if !id.trim().is_empty() => Some((u64_to_i64(ts), id)),
            _ => None,
        };

        self.db
            .read_interactive(move |conn| {
                use rusqlite::types::Value as SqlValue;
                let mut sql = format!("{LIBRARY_ENTRY_SELECT} WHERE 1=1");
                let mut bind: Vec<SqlValue> = Vec::new();
                match category {
                    ArtifactCategory::All => {}
                    ArtifactCategory::Image => {
                        sql.push_str(" AND e.mime_type LIKE 'image/%'");
                    }
                    ArtifactCategory::Document => {
                        sql.push_str(" AND e.mime_type NOT LIKE 'image/%'");
                    }
                }
                if let Some(mode) = storage_mode {
                    let idx = bind.len() + 1;
                    sql.push_str(&format!(" AND e.storage_mode = ?{idx}"));
                    bind.push(SqlValue::Text(mode.as_str().to_owned()));
                }
                if only_archived {
                    sql.push_str(" AND e.archived = 1");
                } else if !include_archived {
                    sql.push_str(" AND e.archived = 0");
                }
                if let Some(pattern) = search {
                    let idx = bind.len() + 1;
                    sql.push_str(&format!(
                        " AND (LOWER(e.display_name) LIKE ?{idx} ESCAPE '\\'
                               OR LOWER(e.mime_type) LIKE ?{idx} ESCAPE '\\'
                               OR LOWER(COALESCE(x.canonical_path, '')) LIKE ?{idx} ESCAPE '\\')"
                    ));
                    bind.push(SqlValue::Text(pattern));
                }
                if let Some((before_ts, before_id)) = cursor {
                    let ts_idx = bind.len() + 1;
                    let id_idx = ts_idx + 1;
                    sql.push_str(&format!(
                        " AND (e.updated_at_ms < ?{ts_idx}
                               OR (e.updated_at_ms = ?{ts_idx} AND e.id < ?{id_idx}))"
                    ));
                    bind.push(SqlValue::Integer(before_ts));
                    bind.push(SqlValue::Text(before_id));
                }
                let limit_idx = bind.len() + 1;
                sql.push_str(&format!(
                    " ORDER BY e.updated_at_ms DESC, e.id DESC LIMIT ?{limit_idx}"
                ));
                bind.push(SqlValue::Integer(i64::try_from(limit + 1).unwrap_or(201)));

                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(bind))?;
                let mut items = Vec::with_capacity(limit + 1);
                while let Some(row) = rows.next()? {
                    items.push(row_to_library_entry(row)?);
                }
                let has_more = items.len() > limit;
                if has_more {
                    items.truncate(limit);
                }
                let (next_before_ts_ms, next_before_id) = if has_more {
                    items
                        .last()
                        .map(|last| (Some(last.updated_at_ms), Some(last.id.clone())))
                        .unwrap_or((None, None))
                } else {
                    (None, None)
                };
                Ok(LibraryEntryPage {
                    items,
                    next_before_ts_ms,
                    next_before_id,
                })
            })
            .await
    }

    pub async fn update_library_entry(
        &self,
        entry_id: &str,
        patch: UpdateLibraryEntryRequest,
    ) -> StorageResult<LibraryEntry> {
        let next_name = match patch.display_name {
            Some(raw) => {
                let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
                let trimmed = cleaned.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(StorageError::InvalidArgument(
                        "display_name cannot be empty".into(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let next_archived = patch.archived.map(i64::from);
        let id = entry_id.to_owned();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE library_entries
                     SET display_name = COALESCE(?2, display_name),
                         archived = COALESCE(?3, archived),
                         updated_at_ms = ?4
                     WHERE id = ?1",
                    params![id, next_name, next_archived, u64_to_i64(now)],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "library_entry",
                        id,
                    });
                }
                fetch_library_entry_tx(tx, &id)
            })
            .await
    }

    /// One-click 「固定为独立副本」: snapshots an `external_ref` library entry into the
    /// immutable CAS `ArtifactStore` and stores `fallback_artifact_id` atomically in a
    /// single SQLite write transaction so concurrent GC cannot sweep the new blob.
    pub async fn pin_library_entry_fallback(
        &self,
        _settings: &SettingsRepo,
        entry_id: &str,
    ) -> StorageResult<LibraryEntry> {
        let entry = self
            .get_library_entry(entry_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "library_entry",
                id: entry_id.to_owned(),
            })?;
        if entry.fallback_artifact_id.is_some()
            || entry.storage_mode == LibraryStorageMode::ManagedBlob
        {
            return Ok(entry);
        }
        let xref = entry.external_ref.ok_or_else(|| {
            StorageError::InvalidArgument("此资料库条目缺少有效的本地引用。".into())
        })?;
        if xref.status == ExternalRefStatus::CloudPlaceholder {
            return Err(StorageError::InvalidArgument(
                "文件当前为云端占位符（未下载到本地），请先在云盘中下载后再固定为独立副本。".into(),
            ));
        }

        let path = std::path::PathBuf::from(&xref.canonical_path);
        let store = self.artifacts.clone();
        let (blob_ref, full_sha) = tokio::task::spawn_blocking(move || -> StorageResult<_> {
            let file = open_no_recall(&path)?;
            let blob = store.put_reader(file)?;
            let sha = blob.sha256.clone();
            Ok((blob, sha))
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))??;

        let kind = if entry.mime_type.starts_with("image/") && entry.mime_type != "image/svg+xml" {
            "image"
        } else {
            "upload"
        };
        let meta_json = serde_json::json!({
            "pinned_from_external_ref": xref.id,
        })
        .to_string();

        let eid = entry.id.clone();
        let xid = xref.id.clone();
        let aid = blob_ref.artifact_id.clone();
        let sha256 = blob_ref.sha256.clone();
        let byte_len = blob_ref.byte_len;
        let mime_type = entry.mime_type.clone();
        let display_name = entry.display_name.clone();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO artifacts (
                        artifact_id, sha256, byte_len, kind, mime_type, original_name,
                        width, height, vision_caption, perceptual_hash, metadata_json,
                        created_at_ms, last_accessed_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, NULL, ?7, ?8, ?8)
                     ON CONFLICT(artifact_id) DO UPDATE SET
                        original_name = COALESCE(artifacts.original_name, excluded.original_name),
                        last_accessed_at_ms = excluded.last_accessed_at_ms",
                    params![
                        aid,
                        sha256,
                        u64_to_i64(byte_len),
                        kind,
                        mime_type,
                        display_name,
                        meta_json,
                        u64_to_i64(now),
                    ],
                )?;
                tx.execute(
                    "UPDATE library_entries
                     SET fallback_artifact_id = ?2,
                         byte_len = ?3,
                         updated_at_ms = ?4
                     WHERE id = ?1",
                    params![eid, aid, u64_to_i64(byte_len), u64_to_i64(now)],
                )?;
                tx.execute(
                    "UPDATE external_file_refs
                     SET content_sha256 = ?2,
                         byte_len = ?3,
                         updated_at_ms = ?4
                     WHERE id = ?1",
                    params![xid, full_sha, u64_to_i64(byte_len), u64_to_i64(now)],
                )?;
                upsert_artifact_ref_tx(tx, &aid, "library_fallback", &eid, now)?;
                fetch_library_entry_tx(tx, &eid)
            })
            .await
    }

    /// Explicit permanent deletion of a library entry (releases its `artifact_refs`
    /// and deletes an unreferenced CAS blob ONLY if nothing else protects it).
    pub async fn delete_library_entry_permanent(
        &self,
        entry_id: &str,
    ) -> StorageResult<GcReport> {
        let eid = entry_id.to_owned();
        self.db
            .write_tx(move |tx| {
                let row: Option<(Option<String>, Option<String>, Option<String>)> = tx
                    .query_row(
                        "SELECT artifact_id, external_ref_id, fallback_artifact_id
                         FROM library_entries WHERE id = ?1",
                        params![eid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let Some((_, xref_id, _)) = row else {
                    return Err(StorageError::NotFound {
                        entity: "library_entry",
                        id: eid,
                    });
                };
                tx.execute("DELETE FROM library_entries WHERE id = ?1", params![eid])?;
                tx.execute(
                    "DELETE FROM artifact_refs
                     WHERE owner_kind IN ('library_entry', 'library_fallback') AND owner_id = ?1",
                    params![eid],
                )?;
                if let Some(xid) = xref_id
                    && !is_external_ref_still_used_tx(tx, &xid)?
                {
                    tx.execute("DELETE FROM external_file_refs WHERE id = ?1", params![xid])?;
                }
                Ok(())
            })
            .await?;
        self.reconcile_and_gc_artifacts().await
    }

    // -----------------------------------------------------------------------
    // P2: Storage Usage & Reference-Counted Mark-and-Sweep GC
    // -----------------------------------------------------------------------

    pub async fn storage_usage(&self) -> StorageResult<LibraryStorageUsage> {
        let cutoff_ms = now_epoch_ms().saturating_sub(ARTIFACT_GC_GRACE_PERIOD_MS);
        self.db
            .read_interactive(move |conn| {
                let (managed_blob_count, managed_blob_bytes) = conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(byte_len), 0) FROM artifacts",
                    [],
                    |r| Ok((i64_to_u64(r.get(0)?), i64_to_u64(r.get(1)?))),
                )?;
                let (
                    library_entry_count,
                    managed_entry_count,
                    managed_entry_bytes,
                    pinned_fallback_count,
                    pinned_fallback_bytes,
                ) = conn.query_row(
                    "SELECT
                         COUNT(*),
                         COALESCE(SUM(CASE WHEN storage_mode = 'managed_blob' THEN 1 ELSE 0 END), 0),
                         COALESCE(SUM(CASE WHEN storage_mode = 'managed_blob' THEN byte_len ELSE 0 END), 0),
                         COALESCE(SUM(CASE WHEN fallback_artifact_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                         COALESCE(SUM(CASE WHEN fallback_artifact_id IS NOT NULL THEN byte_len ELSE 0 END), 0)
                     FROM library_entries",
                    [],
                    |r| {
                        Ok((
                            i64_to_u64(r.get(0)?),
                            i64_to_u64(r.get(1)?),
                            i64_to_u64(r.get(2)?),
                            i64_to_u64(r.get(3)?),
                            i64_to_u64(r.get(4)?),
                        ))
                    },
                )?;
                let (external_ref_count, external_ref_bytes) = conn.query_row(
                    "SELECT
                         COALESCE(SUM(CASE WHEN storage_mode = 'external_ref' THEN 1 ELSE 0 END), 0),
                         COALESCE(SUM(CASE WHEN storage_mode = 'external_ref' THEN byte_len ELSE 0 END), 0)
                     FROM library_entries",
                    [],
                    |r| Ok((i64_to_u64(r.get(0)?), i64_to_u64(r.get(1)?))),
                )?;
                let (internal_blob_count, internal_blob_bytes) = conn.query_row(
                    "SELECT COUNT(*), COALESCE(SUM(a.byte_len), 0)
                     FROM artifacts a
                     WHERE NOT EXISTS (
                         SELECT 1 FROM library_entries e
                         WHERE e.artifact_id = a.artifact_id
                            OR e.fallback_artifact_id = a.artifact_id
                     )",
                    [],
                    |r| Ok((i64_to_u64(r.get(0)?), i64_to_u64(r.get(1)?))),
                )?;
                let live_ids = collect_live_artifact_ids(conn)?;
                let mut unreferenced_blob_count = 0u64;
                let mut unreferenced_blob_bytes = 0u64;
                let mut stmt = conn.prepare(
                    "SELECT artifact_id, byte_len, kind, created_at_ms, last_accessed_at_ms
                     FROM artifacts",
                )?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    let aid: String = row.get(0)?;
                    let len = i64_to_u64(row.get(1)?);
                    let kind: String = row.get(2)?;
                    let created_at = i64_to_u64(row.get(3)?);
                    let accessed_at = i64_to_u64(row.get(4)?);
                    // Mirror `reconcile_and_gc_artifacts` sweep criteria strictly so the
                    // header's "可清理" matches what clicking GC can actually reclaim.
                    if !live_ids.contains(&aid)
                        && kind != "imported_reasoning_archive"
                        && created_at <= cutoff_ms
                        && accessed_at <= cutoff_ms
                    {
                        unreferenced_blob_count += 1;
                        unreferenced_blob_bytes = unreferenced_blob_bytes.saturating_add(len);
                    }
                }
                Ok(LibraryStorageUsage {
                    managed_blob_count,
                    managed_blob_bytes,
                    library_entry_count,
                    managed_entry_count,
                    managed_entry_bytes,
                    external_ref_count,
                    external_ref_bytes,
                    pinned_fallback_count,
                    pinned_fallback_bytes,
                    internal_blob_count,
                    internal_blob_bytes,
                    unreferenced_blob_count,
                    unreferenced_blob_bytes,
                })
            })
            .await
    }

    /// Reconciles `artifact_refs` from all authoritative owner tables and sweeps only
    /// strictly unreferenced CAS blobs older than [`ARTIFACT_GC_GRACE_PERIOD_MS`]
    /// (by both `created_at_ms` and `last_accessed_at_ms`). Always protects:
    /// - `work_file_changes` rollback chains (`before_artifact_id` & `after_artifact_id`)
    /// - `imported_reasoning_archive` rows and `chat_nodes.metadata_json.imported_reasoning`
    /// - `chat_nodes.attachments_json` and `chat_nodes.tool_calls_json` (`raw_artifact_ref`, etc.)
    /// - `work_attachments`
    /// - `work_injections`
    /// - `works.checkpoint_artifact_id`
    /// - `library_entries.artifact_id` & `library_entries.fallback_artifact_id`
    /// - `composer_drafts.attachments_json`
    /// - `manual_pin` entries in `artifact_refs`
    pub async fn reconcile_and_gc_artifacts(&self) -> StorageResult<GcReport> {
        let now = now_epoch_ms();
        let cutoff_ms = now.saturating_sub(ARTIFACT_GC_GRACE_PERIOD_MS);
        let store = self.artifacts.clone();
        let (reconciled, deleted_rows, deleted_blobs, reclaimed_bytes) = self
            .db
            .write_tx(move |tx| {
                // Rebuild automatic owner rows inside the same transaction while preserving `manual_pin`.
                tx.execute(
                    "DELETE FROM artifact_refs WHERE owner_kind <> 'manual_pin'",
                    [],
                )?;
                let mut refs_count = 0u64;
                let mut insert_ref = tx.prepare(
                    "INSERT OR IGNORE INTO artifact_refs (artifact_id, owner_kind, owner_id, created_at_ms)
                     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS(SELECT 1 FROM artifacts WHERE artifact_id = ?1)",
                )?;

                // 1. Library entries + pinned fallbacks
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, artifact_id, fallback_artifact_id FROM library_entries",
                    )?;
                    let rows: Vec<(String, Option<String>, Option<String>)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<Result<_, _>>()?;
                    for (id, aid, fid) in rows {
                        if let Some(a) = aid {
                            refs_count += insert_ref.execute(params![a, "library_entry", id, u64_to_i64(now)])? as u64;
                        }
                        if let Some(f) = fid {
                            refs_count += insert_ref.execute(params![f, "library_fallback", id, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                // 2. Chat nodes attachments, tool call raw outputs & imported reasoning archives
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, attachments_json, metadata_json, tool_calls_json FROM chat_nodes
                         WHERE attachments_json <> '[]'
                            OR metadata_json LIKE '%imported_reasoning%'
                            OR tool_calls_json LIKE '%art_%'",
                    )?;
                    let rows: Vec<(String, String, String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                        .collect::<Result<_, _>>()?;
                    for (nid, att_json, meta_json, tool_calls_json) in rows {
                        for aid in extract_artifact_ids_from_json(&att_json) {
                            refs_count += insert_ref.execute(params![aid, "chat_node", nid, u64_to_i64(now)])? as u64;
                        }
                        for aid in extract_tool_call_artifact_ids(&tool_calls_json) {
                            refs_count += insert_ref.execute(params![aid, "chat_node", nid, u64_to_i64(now)])? as u64;
                        }
                        for aid in extract_imported_reasoning_ids(&meta_json) {
                            refs_count += insert_ref.execute(params![aid, "imported_reasoning_archive", nid, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                // 3. Work attachments
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, artifact_id FROM work_attachments WHERE artifact_id IS NOT NULL",
                    )?;
                    let rows: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    for (id, aid) in rows {
                        refs_count += insert_ref.execute(params![aid, "work_attachment", id, u64_to_i64(now)])? as u64;
                    }
                }

                // 4. Work injections
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, artifact_ids_json FROM work_injections WHERE artifact_ids_json <> '[]'",
                    )?;
                    let rows: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    for (id, json) in rows {
                        for aid in extract_string_array(&json) {
                            refs_count += insert_ref.execute(params![aid, "work_injection", id, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                // 5. Work file change rollback ledger (strictly protected!)
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, before_artifact_id, after_artifact_id FROM work_file_changes",
                    )?;
                    let rows: Vec<(String, Option<String>, Option<String>)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                        .collect::<Result<_, _>>()?;
                    for (id, before, after) in rows {
                        if let Some(a) = before {
                            refs_count += insert_ref.execute(params![a, "work_file_change", id, u64_to_i64(now)])? as u64;
                        }
                        if let Some(a) = after {
                            refs_count += insert_ref.execute(params![a, "work_file_change", id, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                // 6. Work checkpoints
                {
                    let mut stmt = tx.prepare(
                        "SELECT id, checkpoint_artifact_id FROM works WHERE checkpoint_artifact_id IS NOT NULL",
                    )?;
                    let rows: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    for (id, aid) in rows {
                        refs_count += insert_ref.execute(params![aid, "work_checkpoint", id, u64_to_i64(now)])? as u64;
                    }
                }

                // 7. Composer drafts
                {
                    let mut stmt = tx.prepare(
                        "SELECT draft_key, attachments_json FROM composer_drafts WHERE attachments_json <> '[]'",
                    )?;
                    let rows: Vec<(String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect::<Result<_, _>>()?;
                    for (key, json) in rows {
                        for aid in extract_artifact_ids_from_json(&json) {
                            refs_count += insert_ref.execute(params![aid, "composer_draft", key, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                // 8. OpenUI documents (persistent Canvas / Chat / Work artifacts)
                {
                    let mut stmt = tx.prepare(
                        "SELECT doc_id, source_text, state_json, saved_queries_json
                         FROM openui_documents
                         WHERE source_text LIKE '%art_%'
                            OR state_json LIKE '%art_%'
                            OR saved_queries_json LIKE '%art_%'",
                    )?;
                    let rows: Vec<(String, String, String, String)> = stmt
                        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                        .collect::<Result<_, _>>()?;
                    for (doc_id, source_text, state_json, saved_queries_json) in rows {
                        let mut doc_ids = std::collections::BTreeSet::new();
                        doc_ids.extend(crate::repo::openui::extract_openui_artifact_ids(&source_text));
                        doc_ids.extend(crate::repo::openui::extract_openui_artifact_ids(&state_json));
                        doc_ids.extend(crate::repo::openui::extract_openui_artifact_ids(&saved_queries_json));
                        for aid in doc_ids {
                            refs_count += insert_ref.execute(params![aid, "openui_document", doc_id, u64_to_i64(now)])? as u64;
                        }
                    }
                }

                drop(insert_ref);

                // Sweep only artifacts with zero refs, NOT imported_reasoning_archive,
                // and strictly older than the grace period by both creation and last access.
                let victims: Vec<(String, u64)> = {
                    let mut stmt = tx.prepare(
                        "SELECT a.artifact_id, a.byte_len
                         FROM artifacts a
                         WHERE a.kind <> 'imported_reasoning_archive'
                           AND a.created_at_ms <= ?1
                           AND a.last_accessed_at_ms <= ?1
                           AND NOT EXISTS (
                               SELECT 1 FROM artifact_refs r WHERE r.artifact_id = a.artifact_id
                           )",
                    )?;
                    stmt.query_map(params![u64_to_i64(cutoff_ms)], |r| {
                        Ok((r.get(0)?, i64_to_u64(r.get(1)?)))
                    })?
                    .collect::<Result<_, _>>()?
                };

                // Unlink blob files while holding the DB write transaction so a concurrent
                // `register_artifact_meta` cannot re-insert the same SHA-256 and lose its file.
                // Guard each row with a SAVEPOINT so FK-referenced rows are skipped cleanly and
                // failed unlinks (e.g. locked file) keep metadata for retry on the next GC pass.
                let mut deleted_rows = 0u64;
                let mut deleted_blobs = 0u64;
                let mut reclaimed_bytes = 0u64;
                for (aid, len) in &victims {
                    tx.execute_batch("SAVEPOINT artifact_gc_row")?;
                    match tx.execute("DELETE FROM artifacts WHERE artifact_id = ?1", params![aid]) {
                        Ok(0) => {
                            tx.execute_batch("RELEASE SAVEPOINT artifact_gc_row")?;
                        }
                        Ok(_) => match store.delete_blob(aid) {
                            Ok(true) => {
                                tx.execute_batch("RELEASE SAVEPOINT artifact_gc_row")?;
                                deleted_rows += 1;
                                deleted_blobs += 1;
                                reclaimed_bytes = reclaimed_bytes.saturating_add(*len);
                            }
                            Ok(false) => {
                                tx.execute_batch("RELEASE SAVEPOINT artifact_gc_row")?;
                                deleted_rows += 1;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    artifact_id = %aid,
                                    %err,
                                    "artifact GC failed removing blob file; keeping metadata row for retry"
                                );
                                tx.execute_batch(
                                    "ROLLBACK TO SAVEPOINT artifact_gc_row; RELEASE SAVEPOINT artifact_gc_row;",
                                )?;
                            }
                        },
                        Err(rusqlite::Error::SqliteFailure(err, _))
                            if err.code == rusqlite::ErrorCode::ConstraintViolation =>
                        {
                            tracing::warn!(
                                artifact_id = %aid,
                                %err,
                                "artifact GC skipped row still referenced by foreign key"
                            );
                            tx.execute_batch(
                                "ROLLBACK TO SAVEPOINT artifact_gc_row; RELEASE SAVEPOINT artifact_gc_row;",
                            )?;
                        }
                        Err(err) => {
                            let _ = tx.execute_batch(
                                "ROLLBACK TO SAVEPOINT artifact_gc_row; RELEASE SAVEPOINT artifact_gc_row;",
                            );
                            return Err(err.into());
                        }
                    }
                }

                Ok((refs_count, deleted_rows, deleted_blobs, reclaimed_bytes))
            })
            .await?;

        Ok(GcReport {
            live_refs_reconciled: reconciled,
            deleted_artifact_rows: deleted_rows,
            deleted_blob_files: deleted_blobs,
            reclaimed_bytes,
        })
    }

    /// Reads a UTF-8 safe slice from either an `external_ref_id` (falling back to
    /// `library_entries.fallback_artifact_id` if missing/offline/recycled) or a managed `artifact_id`.
    pub async fn read_attachment_slice(
        &self,
        ref_id: &str,
        byte_offset: u64,
        limit: usize,
    ) -> StorageResult<(String, String, u64, Option<u64>, bool)> {
        if ref_id.starts_with("xref_") {
            let xref = self
                .get_external_ref(ref_id)
                .await?
                .ok_or_else(|| StorageError::NotFound {
                    entity: "external_file_ref",
                    id: ref_id.to_owned(),
                })?;
            if !is_text_mime(&xref.mime_type) {
                return Err(StorageError::InvalidArgument(format!(
                    "附件 '{}' ({}) 不是可分页读取的文本类型。",
                    xref.display_name, xref.mime_type
                )));
            }
            let fallback = self.fallback_artifact_for_external_ref(ref_id).await?;
            let path = std::path::PathBuf::from(&xref.canonical_path);
            let name = xref.display_name.clone();
            let mime = xref.mime_type.clone();
            let store = self.artifacts.clone();
            let status = xref.status;
            return tokio::task::spawn_blocking(move || {
                if status != ExternalRefStatus::CloudPlaceholder
                    && let Ok(mut file) = open_no_recall(&path)
                {
                    let total = file.metadata()?.len();
                    let (content, total_len, next, eof) =
                        crate::artifacts::read_file_slice_utf8(&mut file, total, byte_offset, limit)?;
                    return Ok((name, mime, total_len, next, eof).with_content(content));
                }
                if let Some(fb_id) = fallback {
                    let (content, total_len, next, eof) =
                        store.read_slice_utf8(&fb_id, byte_offset, limit)?;
                    return Ok((name, mime, total_len, next, eof).with_content(content));
                }
                Err(StorageError::InvalidArgument(format!(
                    "本地引用文件 '{}' 当前不可读（状态: {}），且没有固定独立副本。",
                    name,
                    status.as_str()
                )))
            })
            .await
            .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
            .map(|(name, _mime, total, next, eof, content)| (content, name, total, next, eof));
        }

        validate_artifact_id(ref_id)?;
        let meta: Option<(String, String)> = self
            .db
            .read_interactive({
                let id = ref_id.to_owned();
                move |conn| {
                    conn.query_row(
                        "SELECT COALESCE(NULLIF(TRIM(original_name), ''), artifact_id), mime_type
                         FROM artifacts WHERE artifact_id = ?1",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                    .map_err(StorageError::from)
                }
            })
            .await?;
        let Some((name, mime)) = meta else {
            return Err(StorageError::NotFound {
                entity: "artifact",
                id: ref_id.to_owned(),
            });
        };
        if !is_text_mime(&mime) {
            return Err(StorageError::InvalidArgument(format!(
                "附件 '{name}' ({mime}) 不是可分页读取的文本类型。"
            )));
        }
        let store = self.artifacts.clone();
        let id = ref_id.to_owned();
        let (content, total, next, eof) = tokio::task::spawn_blocking(move || {
            store.read_slice_utf8(&id, byte_offset, limit)
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))??;
        Ok((content, name, total, next, eof))
    }

    /// Reads up to `max_bytes` from an `external_ref_id` (or its fallback) without hydrating cloud files.
    pub async fn read_external_ref_prefix(
        &self,
        ref_id: &str,
        max_bytes: usize,
    ) -> StorageResult<(Vec<u8>, u64)> {
        let xref = self
            .get_external_ref(ref_id)
            .await?
            .ok_or_else(|| StorageError::NotFound {
                entity: "external_file_ref",
                id: ref_id.to_owned(),
            })?;
        let fallback = self.fallback_artifact_for_external_ref(ref_id).await?;
        let path = std::path::PathBuf::from(&xref.canonical_path);
        let status = xref.status;
        let store = self.artifacts.clone();
        tokio::task::spawn_blocking(move || {
            use std::io::Read;
            if status != ExternalRefStatus::CloudPlaceholder
                && let Ok(file) = open_no_recall(&path)
            {
                let total = file.metadata()?.len();
                let mut buf = Vec::with_capacity(usize::try_from(total.min(max_bytes as u64)).unwrap_or(max_bytes));
                file.take(max_bytes as u64).read_to_end(&mut buf)?;
                return Ok((buf, total));
            }
            if let Some(fb_id) = fallback {
                return store.read_prefix(&fb_id, max_bytes);
            }
            Err(StorageError::InvalidArgument(format!(
                "本地引用文件当前不可读（状态: {}）。",
                status.as_str()
            )))
        })
        .await
        .map_err(|e| StorageError::Io(std::io::Error::other(e.to_string())))?
    }
}

trait TupleWithContent {
    fn with_content(self, content: String) -> (String, String, u64, Option<u64>, bool, String);
}
impl TupleWithContent for (String, String, u64, Option<u64>, bool) {
    fn with_content(self, content: String) -> (String, String, u64, Option<u64>, bool, String) {
        (self.0, self.1, self.2, self.3, self.4, content)
    }
}

const XREF_COLUMNS: &str = "id, canonical_path, display_name, mime_type,
    volume_guid_path, file_id_128, byte_len, mtime_ns,
    partial_hash, content_sha256, status, project_id,
    last_verified_at_ms, last_error, created_at_ms, updated_at_ms";

const LIBRARY_ENTRY_SELECT: &str = "SELECT
    e.id, e.storage_mode, e.artifact_id, e.external_ref_id, e.fallback_artifact_id,
    e.display_name, e.mime_type, e.byte_len, e.project_id, e.source_chat_id,
    e.source_node_id, e.source_work_id, e.archived, e.metadata_json,
    e.created_at_ms, e.updated_at_ms,
    x.id, x.canonical_path, x.display_name, x.mime_type,
    x.volume_guid_path, x.file_id_128, x.byte_len, x.mtime_ns,
    x.partial_hash, x.content_sha256, x.status, x.project_id,
    x.last_verified_at_ms, x.last_error, x.created_at_ms, x.updated_at_ms
FROM library_entries e
LEFT JOIN external_file_refs x ON x.id = e.external_ref_id";

fn row_to_xref(row: &Row<'_>) -> rusqlite::Result<ExternalFileRef> {
    row_to_xref_at(row, 0)
}

fn row_to_xref_at(row: &Row<'_>, offset: usize) -> rusqlite::Result<ExternalFileRef> {
    let status_raw: String = row.get(offset + 10)?;
    Ok(ExternalFileRef {
        id: row.get(offset)?,
        canonical_path: row.get(offset + 1)?,
        display_name: row.get(offset + 2)?,
        mime_type: row.get(offset + 3)?,
        volume_guid_path: row.get(offset + 4)?,
        file_id_128: row.get(offset + 5)?,
        byte_len: i64_to_u64(row.get(offset + 6)?),
        mtime_ns: row.get(offset + 7)?,
        partial_hash: row.get(offset + 8)?,
        content_sha256: row.get(offset + 9)?,
        status: ExternalRefStatus::parse(&status_raw),
        project_id: row.get(offset + 11)?,
        last_verified_at_ms: row.get::<_, Option<i64>>(offset + 12)?.map(i64_to_u64),
        last_error: row.get(offset + 13)?,
        created_at_ms: i64_to_u64(row.get(offset + 14)?),
        updated_at_ms: i64_to_u64(row.get(offset + 15)?),
    })
}

fn row_to_library_entry(row: &Row<'_>) -> rusqlite::Result<LibraryEntry> {
    let mode_raw: String = row.get(1)?;
    let meta_json: String = row.get(13)?;
    let metadata = serde_json::from_str(&meta_json).unwrap_or_else(|_| Value::Object(Default::default()));
    let xref_present: Option<String> = row.get(16)?;
    let external_ref = if xref_present.is_some() {
        Some(row_to_xref_at(row, 16)?)
    } else {
        None
    };
    Ok(LibraryEntry {
        id: row.get(0)?,
        storage_mode: LibraryStorageMode::parse(&mode_raw),
        artifact_id: row.get(2)?,
        external_ref_id: row.get(3)?,
        fallback_artifact_id: row.get(4)?,
        display_name: row.get(5)?,
        mime_type: row.get(6)?,
        byte_len: i64_to_u64(row.get(7)?),
        project_id: row.get(8)?,
        source_chat_id: row.get(9)?,
        source_node_id: row.get(10)?,
        source_work_id: row.get(11)?,
        archived: row.get::<_, i64>(12)? != 0,
        metadata,
        external_ref,
        created_at_ms: i64_to_u64(row.get(14)?),
        updated_at_ms: i64_to_u64(row.get(15)?),
    })
}

fn fetch_library_entry_tx(tx: &Connection, id: &str) -> StorageResult<LibraryEntry> {
    tx.query_row(
        &format!("{LIBRARY_ENTRY_SELECT} WHERE e.id = ?1"),
        params![id],
        row_to_library_entry,
    )
    .map_err(StorageError::from)
}

pub(crate) fn upsert_artifact_ref_tx(
    tx: &Connection,
    artifact_id: &str,
    owner_kind: &str,
    owner_id: &str,
    now_ms: u64,
) -> StorageResult<()> {
    tx.execute(
        "INSERT OR IGNORE INTO artifact_refs (artifact_id, owner_kind, owner_id, created_at_ms)
         SELECT ?1, ?2, ?3, ?4 WHERE EXISTS(SELECT 1 FROM artifacts WHERE artifact_id = ?1)",
        params![artifact_id, owner_kind, owner_id, u64_to_i64(now_ms)],
    )?;
    Ok(())
}

pub(crate) fn base_mime_type(mime: &str) -> String {
    mime.split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

pub(crate) struct UpsertLibraryEntryTxInput<'a> {
    pub storage_mode: LibraryStorageMode,
    pub artifact_id: Option<&'a str>,
    pub external_ref_id: Option<&'a str>,
    pub display_name: &'a str,
    pub mime_type: &'a str,
    pub byte_len: u64,
    pub project_id: Option<&'a str>,
    pub source_chat_id: Option<&'a str>,
    pub source_node_id: Option<&'a str>,
    pub source_work_id: Option<&'a str>,
    pub source_volume_guid: Option<&'a str>,
    pub source_file_id_128: Option<&'a str>,
    pub source_path_norm: Option<&'a str>,
    pub metadata_json: &'a str,
    pub now_ms: u64,
}

#[derive(Debug)]
struct MatchedEntryRow {
    id: String,
    artifact_id: Option<String>,
    external_ref_id: Option<String>,
    fallback_artifact_id: Option<String>,
    source_chat_id: Option<String>,
    source_node_id: Option<String>,
    source_work_id: Option<String>,
    source_volume_guid: Option<String>,
    source_file_id_128: Option<String>,
    source_path_norm: Option<String>,
    updated_at_ms: i64,
    created_at_ms: i64,
}

/// Single authoritative upsert path for `library_entries` (used by `settings.rs`,
/// `ensure_managed_library_entry`, and `register_external_ref`).
///
/// Deduplication priority ("仅保留最新"):
/// 1. Strong key `(source_volume_guid, source_file_id_128)` (case-insensitive `file_id_128`).
/// 2. Strong key `source_path_norm` (handles atomic saves replacing `FileId`).
/// 3. Weak fallback `(COALESCE(project_id, ''), base_mime, LOWER(TRIM(display_name)))`:
///    - When incoming has a strong key, only matches identity-less/historical rows so
///      distinct files sharing a basename across folders never collide.
///    - When incoming has no strong key, prefers identity-less rows, falling back to a
///      single matching row if unambiguous.
///
/// Always unarchives (`archived = 0`) and bumps `updated_at_ms = now_ms` ("顶到最新").
fn sanitize_fk_id(tx: &Connection, sql: &str, raw: Option<&str>) -> StorageResult<Option<String>> {
    let Some(id) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let exists: bool = tx.query_row(sql, params![id], |r| r.get(0))?;
    Ok(exists.then(|| id.to_owned()))
}

pub(crate) fn upsert_library_entry_tx(
    tx: &Connection,
    input: UpsertLibraryEntryTxInput<'_>,
) -> StorageResult<LibraryEntry> {
    let display_name = input.display_name.trim();
    let display_name = if display_name.is_empty() {
        input
            .artifact_id
            .or(input.external_ref_id)
            .unwrap_or("unnamed")
    } else {
        display_name
    };
    let mime_type = {
        let trimmed = input.mime_type.trim();
        if trimmed.is_empty() {
            "application/octet-stream"
        } else {
            trimmed
        }
    };
    let base_mime = base_mime_type(mime_type);
    let safe_project_id = sanitize_fk_id(
        tx,
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id = ?1)",
        input.project_id,
    )?;
    let safe_chat_id = sanitize_fk_id(
        tx,
        "SELECT EXISTS(SELECT 1 FROM chats WHERE id = ?1 AND temporary = 0)",
        input.source_chat_id,
    )?;
    let safe_node_id = sanitize_fk_id(
        tx,
        "SELECT EXISTS(SELECT 1 FROM chat_nodes WHERE id = ?1)",
        input.source_node_id,
    )?;
    let safe_work_id = sanitize_fk_id(
        tx,
        "SELECT EXISTS(SELECT 1 FROM works WHERE id = ?1)",
        input.source_work_id,
    )?;
    let project_key = safe_project_id.as_deref().unwrap_or("");
    let name_key: String = display_name.chars().flat_map(char::to_lowercase).collect();
    let src_vol = input.source_volume_guid.map(str::trim).filter(|s| !s.is_empty());
    let src_fid = input
        .source_file_id_128
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty());
    let src_path = input
        .source_path_norm
        .map(normalize_local_path)
        .filter(|s| !s.is_empty());
    let has_strong_key = (src_vol.is_some() && src_fid.is_some()) || src_path.is_some();

    let read_row = |row: &Row<'_>| -> rusqlite::Result<MatchedEntryRow> {
        Ok(MatchedEntryRow {
            id: row.get(0)?,
            artifact_id: row.get(1)?,
            external_ref_id: row.get(2)?,
            fallback_artifact_id: row.get(3)?,
            source_chat_id: row.get(4)?,
            source_node_id: row.get(5)?,
            source_work_id: row.get(6)?,
            source_volume_guid: row.get(7)?,
            source_file_id_128: row.get(8)?,
            source_path_norm: row.get(9)?,
            updated_at_ms: row.get(10)?,
            created_at_ms: row.get(11)?,
        })
    };
    const MATCH_COLS: &str = "id, artifact_id, external_ref_id, fallback_artifact_id,
        source_chat_id, source_node_id, source_work_id,
        source_volume_guid, source_file_id_128, source_path_norm,
        updated_at_ms, created_at_ms";

    let mut matched: Vec<MatchedEntryRow> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut push_unique = |rows: Vec<MatchedEntryRow>| {
        for r in rows {
            if seen_ids.insert(r.id.clone()) {
                matched.push(r);
            }
        }
    };

    // 0. Exact same artifact_id / external_ref_id (satisfies `idx_library_entries_backfill_artifact`).
    if let Some(aid) = input.artifact_id {
        let mut stmt = tx.prepare(&format!(
            "SELECT {MATCH_COLS} FROM library_entries
             WHERE storage_mode = 'managed_blob' AND artifact_id = ?1 AND external_ref_id IS NULL"
        ))?;
        let rows = stmt.query_map(params![aid], read_row)?.collect::<Result<Vec<_>, _>>()?;
        push_unique(rows);
    }
    if let Some(xid) = input.external_ref_id {
        let mut stmt = tx.prepare(&format!(
            "SELECT {MATCH_COLS} FROM library_entries
             WHERE storage_mode = 'external_ref' AND external_ref_id = ?1"
        ))?;
        let rows = stmt.query_map(params![xid], read_row)?.collect::<Result<Vec<_>, _>>()?;
        push_unique(rows);
    }

    // 1. Strong key: (source_volume_guid, source_file_id_128).
    if let (Some(vol), Some(fid)) = (src_vol, src_fid.as_deref()) {
        let mut stmt = tx.prepare(&format!(
            "SELECT {MATCH_COLS} FROM library_entries
             WHERE source_volume_guid = ?1 AND LOWER(source_file_id_128) = ?2"
        ))?;
        let rows = stmt.query_map(params![vol, fid], read_row)?.collect::<Result<Vec<_>, _>>()?;
        push_unique(rows);
    }

    // 2. Strong key: normalized local path (handles atomic save changing FileId).
    if let Some(path_norm) = src_path.as_deref() {
        let mut stmt = tx.prepare(&format!(
            "SELECT {MATCH_COLS} FROM library_entries WHERE source_path_norm = ?1"
        ))?;
        let rows = stmt
            .query_map(params![path_norm], read_row)?
            .collect::<Result<Vec<_>, _>>()?;
        push_unique(rows);
    }

    // 3. Weak fallback: (project_id, base_mime, unicode_lower(trim(display_name))).
    // Fetch `mime_type` and `display_name` in the same SELECT to avoid N+1 queries.
    {
        let mut same_mime: Vec<MatchedEntryRow> = Vec::new();
        if name_key.is_ascii() {
            let mut stmt = tx.prepare(&format!(
                "SELECT {MATCH_COLS}, mime_type FROM library_entries
                 WHERE COALESCE(project_id, '') = ?1 AND LOWER(TRIM(display_name)) = ?2"
            ))?;
            let rows = stmt
                .query_map(params![project_key, name_key], |row| {
                    Ok((read_row(row)?, row.get::<_, String>(12)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (cand, cand_mime) in rows {
                if base_mime_type(&cand_mime) == base_mime {
                    same_mime.push(cand);
                }
            }
        } else {
            let mut stmt = tx.prepare(&format!(
                "SELECT {MATCH_COLS}, mime_type, display_name FROM library_entries
                 WHERE COALESCE(project_id, '') = ?1"
            ))?;
            let rows = stmt
                .query_map(params![project_key], |row| {
                    Ok((read_row(row)?, row.get::<_, String>(12)?, row.get::<_, String>(13)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            for (cand, cand_mime, cand_name) in rows {
                let cand_name_key: String = cand_name
                    .trim()
                    .chars()
                    .flat_map(char::to_lowercase)
                    .collect();
                if cand_name_key == name_key && base_mime_type(&cand_mime) == base_mime {
                    same_mime.push(cand);
                }
            }
        }
        let pathless: Vec<MatchedEntryRow> = same_mime
            .iter()
            .filter(|c| {
                c.source_volume_guid.is_none()
                    && c.source_file_id_128.is_none()
                    && c.source_path_norm.is_none()
            })
            .map(|c| MatchedEntryRow {
                id: c.id.clone(),
                artifact_id: c.artifact_id.clone(),
                external_ref_id: c.external_ref_id.clone(),
                fallback_artifact_id: c.fallback_artifact_id.clone(),
                source_chat_id: c.source_chat_id.clone(),
                source_node_id: c.source_node_id.clone(),
                source_work_id: c.source_work_id.clone(),
                source_volume_guid: c.source_volume_guid.clone(),
                source_file_id_128: c.source_file_id_128.clone(),
                source_path_norm: c.source_path_norm.clone(),
                updated_at_ms: c.updated_at_ms,
                created_at_ms: c.created_at_ms,
            })
            .collect();
        if has_strong_key {
            // Only absorb historical/pathless entries; never collide two distinct pathed files.
            push_unique(pathless);
        } else if !pathless.is_empty() {
            push_unique(pathless);
        } else if same_mime.len() == 1 {
            push_unique(same_mime);
        }
    }

    let entry_id = if !matched.is_empty() {
        matched.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| b.created_at_ms.cmp(&a.created_at_ms))
                .then_with(|| b.id.cmp(&a.id))
        });
        let winner = matched.remove(0);
        let mut obsolete_xrefs: Vec<String> = Vec::new();
        let mut preserved_chat = None;
        let mut preserved_node = None;
        let mut preserved_work = None;
        let mut preserved_vol = None;
        let mut preserved_fid = None;
        let mut preserved_path = None;
        let mut preserved_fallback = None;
        let winner_same_content = winner.artifact_id.as_deref() == input.artifact_id
            && winner.external_ref_id.as_deref() == input.external_ref_id;
        if winner_same_content {
            preserved_chat = winner.source_chat_id.clone();
            preserved_node = winner.source_node_id.clone();
            preserved_work = winner.source_work_id.clone();
            preserved_vol = winner.source_volume_guid.clone();
            preserved_fid = winner.source_file_id_128.clone();
            preserved_path = winner.source_path_norm.clone();
            if input.storage_mode == LibraryStorageMode::ExternalRef {
                preserved_fallback = winner.fallback_artifact_id.clone();
            }
        }
        for loser in matched {
            let loser_same_content = loser.artifact_id.as_deref() == input.artifact_id
                && loser.external_ref_id.as_deref() == input.external_ref_id;
            if loser_same_content {
                if preserved_chat.is_none() {
                    preserved_chat = loser.source_chat_id;
                }
                if preserved_node.is_none() {
                    preserved_node = loser.source_node_id;
                }
                if preserved_work.is_none() {
                    preserved_work = loser.source_work_id;
                }
                if preserved_vol.is_none() {
                    preserved_vol = loser.source_volume_guid;
                }
                if preserved_fid.is_none() {
                    preserved_fid = loser.source_file_id_128;
                }
                if preserved_path.is_none() {
                    preserved_path = loser.source_path_norm;
                }
                if input.storage_mode == LibraryStorageMode::ExternalRef
                    && preserved_fallback.is_none()
                {
                    preserved_fallback = loser.fallback_artifact_id;
                }
            }
            tx.execute("DELETE FROM library_entries WHERE id = ?1", params![loser.id])?;
            tx.execute(
                "DELETE FROM artifact_refs
                 WHERE owner_kind IN ('library_entry', 'library_fallback') AND owner_id = ?1",
                params![loser.id],
            )?;
            if let Some(xid) = loser.external_ref_id {
                obsolete_xrefs.push(xid);
            }
        }

        let next_fallback = preserved_fallback;
        if let Some(old_xid) = winner.external_ref_id.clone()
            && input.external_ref_id != Some(old_xid.as_str())
        {
            obsolete_xrefs.push(old_xid);
        }

        let next_chat_id = safe_chat_id.as_deref().or(preserved_chat.as_deref());
        let next_node_id = safe_node_id.as_deref().or(preserved_node.as_deref());
        let next_work_id = safe_work_id.as_deref().or(preserved_work.as_deref());
        let next_vol = src_vol.or(preserved_vol.as_deref());
        let next_fid = src_fid.as_deref().or(preserved_fid.as_deref());
        let next_path = src_path.as_deref().or(preserved_path.as_deref());

        tx.execute(
            "UPDATE library_entries
             SET storage_mode = ?2,
                 artifact_id = ?3,
                 external_ref_id = ?4,
                 fallback_artifact_id = ?5,
                 display_name = ?6,
                 mime_type = ?7,
                 byte_len = ?8,
                 project_id = COALESCE(?9, project_id),
                 source_chat_id = ?10,
                 source_node_id = ?11,
                 source_work_id = ?12,
                 source_volume_guid = ?13,
                 source_file_id_128 = ?14,
                 source_path_norm = ?15,
                 archived = 0,
                 metadata_json = ?16,
                 updated_at_ms = ?17
             WHERE id = ?1",
            params![
                winner.id,
                input.storage_mode.as_str(),
                input.artifact_id,
                input.external_ref_id,
                next_fallback,
                display_name,
                mime_type,
                u64_to_i64(input.byte_len),
                safe_project_id,
                next_chat_id,
                next_node_id,
                next_work_id,
                next_vol,
                next_fid,
                next_path,
                input.metadata_json,
                u64_to_i64(input.now_ms),
            ],
        )?;

        if let Some(aid) = input.artifact_id {
            tx.execute(
                "DELETE FROM artifact_refs
                 WHERE owner_kind = 'library_entry' AND owner_id = ?1 AND artifact_id <> ?2",
                params![winner.id, aid],
            )?;
            upsert_artifact_ref_tx(tx, aid, "library_entry", &winner.id, input.now_ms)?;
        } else {
            tx.execute(
                "DELETE FROM artifact_refs WHERE owner_kind = 'library_entry' AND owner_id = ?1",
                params![winner.id],
            )?;
        }
        if let Some(fb) = next_fallback.as_deref() {
            upsert_artifact_ref_tx(tx, fb, "library_fallback", &winner.id, input.now_ms)?;
        } else {
            tx.execute(
                "DELETE FROM artifact_refs WHERE owner_kind = 'library_fallback' AND owner_id = ?1",
                params![winner.id],
            )?;
        }

        obsolete_xrefs.sort();
        obsolete_xrefs.dedup();
        for old_xid in obsolete_xrefs {
            if !is_external_ref_still_used_tx(tx, &old_xid)? {
                tx.execute("DELETE FROM external_file_refs WHERE id = ?1", params![old_xid])?;
            }
        }
        winner.id
    } else {
        let id = new_id("lib");
        tx.execute(
            "INSERT INTO library_entries (
                id, storage_mode, artifact_id, external_ref_id, fallback_artifact_id,
                display_name, mime_type, byte_len, project_id, source_chat_id,
                source_node_id, source_work_id, source_volume_guid, source_file_id_128,
                source_path_norm, archived, metadata_json, created_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4, NULL,
                ?5, ?6, ?7, ?8, ?9,
                ?10, ?11, ?12, ?13,
                ?14, 0, ?15, ?16, ?16
             )",
            params![
                id,
                input.storage_mode.as_str(),
                input.artifact_id,
                input.external_ref_id,
                display_name,
                mime_type,
                u64_to_i64(input.byte_len),
                safe_project_id,
                safe_chat_id,
                safe_node_id,
                safe_work_id,
                src_vol,
                src_fid,
                src_path,
                input.metadata_json,
                u64_to_i64(input.now_ms),
            ],
        )?;
        if let Some(aid) = input.artifact_id {
            upsert_artifact_ref_tx(tx, aid, "library_entry", &id, input.now_ms)?;
        }
        id
    };

    fetch_library_entry_tx(tx, &entry_id)
}

fn is_external_ref_historically_pinned_tx(tx: &Connection, xid: &str) -> StorageResult<bool> {
    let pinned: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM library_entries WHERE external_ref_id = ?1 AND fallback_artifact_id IS NOT NULL
            UNION ALL
            SELECT 1 FROM work_attachments WHERE external_ref_id = ?1
            UNION ALL
            SELECT 1 FROM work_injections
            WHERE EXISTS(SELECT 1 FROM json_each(external_ref_ids_json) WHERE value = ?1)
               OR EXISTS(SELECT 1 FROM json_each(artifact_ids_json) WHERE value = ?1)
            UNION ALL
            SELECT 1 FROM chat_nodes
            WHERE attachments_json <> '[]'
              AND EXISTS(
                  SELECT 1 FROM json_each(attachments_json) item
                  WHERE json_extract(item.value, '$.artifact_id') = ?1
                     OR json_extract(item.value, '$.external_ref_id') = ?1
              )
            UNION ALL
            SELECT 1 FROM composer_drafts
            WHERE attachments_json <> '[]'
              AND EXISTS(
                  SELECT 1 FROM json_each(attachments_json) item
                  WHERE item.value = ?1
                     OR json_extract(item.value, '$.artifact_id') = ?1
                     OR json_extract(item.value, '$.external_ref_id') = ?1
              )
        )",
        params![xid],
        |r| r.get(0),
    )?;
    Ok(pinned)
}

fn is_external_ref_still_used_tx(tx: &Connection, xid: &str) -> StorageResult<bool> {
    let used: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM library_entries WHERE external_ref_id = ?1
            UNION ALL
            SELECT 1 FROM work_attachments WHERE external_ref_id = ?1
            UNION ALL
            SELECT 1 FROM work_injections
            WHERE EXISTS(SELECT 1 FROM json_each(external_ref_ids_json) WHERE value = ?1)
               OR EXISTS(SELECT 1 FROM json_each(artifact_ids_json) WHERE value = ?1)
            UNION ALL
            SELECT 1 FROM chat_nodes
            WHERE attachments_json <> '[]'
              AND EXISTS(
                  SELECT 1 FROM json_each(attachments_json) item
                  WHERE json_extract(item.value, '$.artifact_id') = ?1
                     OR json_extract(item.value, '$.external_ref_id') = ?1
              )
            UNION ALL
            SELECT 1 FROM composer_drafts
            WHERE attachments_json <> '[]'
              AND EXISTS(
                  SELECT 1 FROM json_each(attachments_json) item
                  WHERE item.value = ?1
                     OR json_extract(item.value, '$.artifact_id') = ?1
                     OR json_extract(item.value, '$.external_ref_id') = ?1
              )
        )",
        params![xid],
        |r| r.get(0),
    )?;
    Ok(used)
}

/// Backfills `source_chat_id` / `source_node_id` on `library_entries` uploaded
/// before a chat existed (e.g. on the new-chat screen). Never bumps `updated_at_ms`.
pub(crate) fn backfill_library_source_from_attachments_tx(
    tx: &Connection,
    attachments: &[openo1_protocol::ContentItem],
    chat_id: &str,
    node_id: &str,
) -> StorageResult<()> {
    for item in attachments {
        let Some(ref_id) = item.artifact_id() else {
            continue;
        };
        if ref_id.starts_with("art_") {
            tx.execute(
                "UPDATE library_entries
                 SET source_chat_id = COALESCE(source_chat_id, ?2),
                     source_node_id = COALESCE(source_node_id, ?3)
                 WHERE (artifact_id = ?1 OR fallback_artifact_id = ?1)
                   AND (source_chat_id IS NULL OR source_node_id IS NULL)",
                params![ref_id, chat_id, node_id],
            )?;
        } else if ref_id.starts_with("xref_") {
            tx.execute(
                "UPDATE library_entries
                 SET source_chat_id = COALESCE(source_chat_id, ?2),
                     source_node_id = COALESCE(source_node_id, ?3)
                 WHERE external_ref_id = ?1
                   AND (source_chat_id IS NULL OR source_node_id IS NULL)",
                params![ref_id, chat_id, node_id],
            )?;
        }
    }
    Ok(())
}

/// Backfills `source_work_id` on `library_entries` bound when creating a Work.
pub(crate) fn backfill_library_source_work_tx(
    tx: &Connection,
    artifact_id: Option<&str>,
    external_ref_id: Option<&str>,
    work_id: &str,
) -> StorageResult<()> {
    if let Some(aid) = artifact_id
        && aid.starts_with("art_")
    {
        tx.execute(
            "UPDATE library_entries
             SET source_work_id = COALESCE(source_work_id, ?2)
             WHERE (artifact_id = ?1 OR fallback_artifact_id = ?1)
               AND source_work_id IS NULL",
            params![aid, work_id],
        )?;
    }
    if let Some(xid) = external_ref_id
        && xid.starts_with("xref_")
    {
        tx.execute(
            "UPDATE library_entries
             SET source_work_id = COALESCE(source_work_id, ?2)
             WHERE external_ref_id = ?1
               AND source_work_id IS NULL",
            params![xid, work_id],
        )?;
    }
    Ok(())
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 4);
    out.push('%');
    for ch in raw.chars() {
        if matches!(ch, '\\' | '%' | '_') {
            out.push('\\');
        }
        for lower in ch.to_lowercase() {
            out.push(lower);
        }
    }
    out.push('%');
    out
}

fn identity_conflicts_tx(
    tx: &Connection,
    self_id: &str,
    vol: Option<&str>,
    fid: Option<&str>,
    byte_len: u64,
    mtime_ns: Option<i64>,
) -> StorageResult<bool> {
    let (Some(v), Some(f), Some(m)) = (vol, fid, mtime_ns) else {
        return Ok(false);
    };
    let exists: bool = tx.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM external_file_refs
            WHERE id <> ?1 AND volume_guid_path = ?2 AND LOWER(file_id_128) = LOWER(?3)
              AND byte_len = ?4 AND mtime_ns = ?5
        )",
        params![self_id, v, f, u64_to_i64(byte_len), m],
        |r| r.get(0),
    )?;
    Ok(exists)
}

fn extract_artifact_ids_from_json(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(aid) = item.as_str()
                && aid.starts_with("art_")
            {
                out.push(aid.to_owned());
                continue;
            }
            if let Some(aid) = item.get("artifact_id").and_then(Value::as_str)
                && aid.starts_with("art_")
            {
                out.push(aid.to_owned());
            }
            if let Some(fb) = item.get("fallback_artifact_id").and_then(Value::as_str)
                && fb.starts_with("art_")
            {
                out.push(fb.to_owned());
            }
        }
    }
    out
}

fn extract_tool_call_artifact_ids(raw: &str) -> Vec<String> {
    if !raw.contains("art_") {
        return Vec::new();
    }
    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in arr {
        for key in ["raw_artifact_ref", "artifact_id", "fallback_artifact_id"] {
            if let Some(aid) = item.get(key).and_then(Value::as_str)
                && validate_artifact_id(aid).is_ok()
            {
                out.push(aid.to_owned());
            }
        }
    }
    out
}

fn extract_imported_reasoning_ids(raw: &str) -> Vec<String> {
    let Ok(val) = serde_json::from_str::<Value>(raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(ir) = val.get("imported_reasoning") {
        if let Some(aid) = ir.as_str()
            && aid.starts_with("art_")
        {
            out.push(aid.to_owned());
        } else if let Some(aid) = ir.get("artifact_id").and_then(Value::as_str)
            && aid.starts_with("art_")
        {
            out.push(aid.to_owned());
        }
    }
    out
}

fn extract_string_array(raw: &str) -> Vec<String> {
    let Ok(arr) = serde_json::from_str::<Vec<String>>(raw) else {
        return Vec::new();
    };
    arr.into_iter().filter(|s| s.starts_with("art_")).collect()
}

fn collect_live_artifact_ids(conn: &Connection) -> StorageResult<HashSet<String>> {
    let mut live = HashSet::new();
    for sql in [
        "SELECT artifact_id FROM library_entries WHERE artifact_id IS NOT NULL",
        "SELECT fallback_artifact_id FROM library_entries WHERE fallback_artifact_id IS NOT NULL",
        "SELECT artifact_id FROM work_attachments WHERE artifact_id IS NOT NULL",
        "SELECT before_artifact_id FROM work_file_changes WHERE before_artifact_id IS NOT NULL",
        "SELECT after_artifact_id FROM work_file_changes WHERE after_artifact_id IS NOT NULL",
        "SELECT checkpoint_artifact_id FROM works WHERE checkpoint_artifact_id IS NOT NULL",
        "SELECT artifact_id FROM artifact_refs WHERE owner_kind = 'manual_pin'",
        "SELECT artifact_id FROM artifacts WHERE kind = 'imported_reasoning_archive'",
    ] {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for r in rows {
            live.insert(r?);
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT attachments_json, metadata_json, tool_calls_json FROM chat_nodes
             WHERE attachments_json <> '[]'
                OR metadata_json LIKE '%imported_reasoning%'
                OR tool_calls_json LIKE '%art_%'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let att: String = row.get(0)?;
            let meta: String = row.get(1)?;
            let tool_calls: String = row.get(2)?;
            live.extend(extract_artifact_ids_from_json(&att));
            live.extend(extract_tool_call_artifact_ids(&tool_calls));
            live.extend(extract_imported_reasoning_ids(&meta));
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT artifact_ids_json FROM work_injections WHERE artifact_ids_json <> '[]'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let json: String = row.get(0)?;
            live.extend(extract_string_array(&json));
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT attachments_json FROM composer_drafts WHERE attachments_json <> '[]'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let json: String = row.get(0)?;
            live.extend(extract_artifact_ids_from_json(&json));
        }
    }
    {
        let mut stmt = conn.prepare(
            "SELECT source_text, state_json, saved_queries_json
             FROM openui_documents
             WHERE source_text LIKE '%art_%'
                OR state_json LIKE '%art_%'
                OR saved_queries_json LIKE '%art_%'",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let source_text: String = row.get(0)?;
            let state_json: String = row.get(1)?;
            let saved_queries_json: String = row.get(2)?;
            live.extend(crate::repo::openui::extract_openui_artifact_ids(&source_text));
            live.extend(crate::repo::openui::extract_openui_artifact_ids(&state_json));
            live.extend(crate::repo::openui::extract_openui_artifact_ids(&saved_queries_json));
        }
    }
    Ok(live)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Storage;
    use crate::models::PutArtifactMeta;

    #[tokio::test]
    async fn library_gc_protects_openui_docs_respects_grace_and_bumps_reupload() -> StorageResult<()>
    {
        let dir = tempfile::tempdir()?;
        let storage = Storage::open_in_dir(dir.path())?;
        let old_ts = u64_to_i64(now_epoch_ms().saturating_sub(ARTIFACT_GC_GRACE_PERIOD_MS + 60_000));

        // 1. Canvas-only artifact referenced strictly by `openui_documents`.
        let (_, openui_art) = storage
            .settings()
            .put_artifact_bytes(
                b"canvas-only-blob".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/plain".into(),
                    original_name: Some("canvas.txt".into()),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;
        let (_, unref_old) = storage
            .settings()
            .put_artifact_bytes(
                b"expired-garbage".to_vec(),
                PutArtifactMeta {
                    kind: "raw_tool_output".into(),
                    mime_type: "application/json".into(),
                    original_name: Some("old.json".into()),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;
        let (_, unref_fresh) = storage
            .settings()
            .put_artifact_bytes(
                b"fresh-raw-output".to_vec(),
                PutArtifactMeta {
                    kind: "raw_tool_output".into(),
                    mime_type: "application/json".into(),
                    original_name: Some("fresh.json".into()),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;

        let openui_id = openui_art.artifact_id.clone();
        let old_id = unref_old.artifact_id.clone();
        let fresh_id = unref_fresh.artifact_id.clone();
        storage
            .db()
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE artifacts SET created_at_ms = ?2, last_accessed_at_ms = ?2 WHERE artifact_id IN (?1, ?3)",
                    params![openui_id, old_ts, old_id],
                )?;
                tx.execute(
                    "INSERT INTO openui_documents (doc_id, owner_kind, surface, source_text, created_at_ms, updated_at_ms)
                     VALUES ('ouid_gc', 'chat_canvas', 'canvas', ?1, ?2, ?2)",
                    params![format!("root = Text(\"{openui_id}\")"), old_ts],
                )?;
                Ok(())
            })
            .await?;

        let usage = storage.library().storage_usage().await?;
        // Only `unref_old` is past the 5-minute grace period; `openui_art` is live and `unref_fresh` is protected by grace.
        assert_eq!(usage.unreferenced_blob_count, 1);
        assert_eq!(usage.unreferenced_blob_bytes, unref_old.byte_len);
        assert_eq!(usage.internal_blob_count, 3);

        let report = storage.library().reconcile_and_gc_artifacts().await?;
        assert_eq!(report.deleted_artifact_rows, 1);
        assert!(storage.artifacts().exists(&openui_art.artifact_id)?);
        assert!(storage.artifacts().exists(&fresh_id)?);
        assert!(!storage.artifacts().exists(&unref_old.artifact_id)?);

        // 2. Upload v1, archive it, upload v2 (atomic save with new FileId, same path),
        //    then re-upload v1 bytes -> unarchived and bumped to top, only 1 entry remains.
        let (_, v1) = storage
            .settings()
            .put_artifact_bytes(
                b"prd-v1".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/markdown".into(),
                    original_name: Some("PRD.md".into()),
                    add_to_library: true,
                    source_volume_guid: Some("vol1".into()),
                    source_file_id_128: Some("FID1".into()),
                    source_path_norm: Some("D:/Docs/PRD.md".into()),
                    ..Default::default()
                },
            )
            .await?;
        let page1 = storage.library().list_library_entries(LibraryEntryQuery::default()).await?;
        assert_eq!(page1.items.len(), 1);
        let eid = page1.items[0].id.clone();
        storage
            .library()
            .update_library_entry(
                &eid,
                UpdateLibraryEntryRequest {
                    display_name: None,
                    archived: Some(true),
                },
            )
            .await?;
        let (_, v2) = storage
            .settings()
            .put_artifact_bytes(
                b"prd-v2".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/markdown".into(),
                    original_name: Some("PRD.md".into()),
                    add_to_library: true,
                    source_volume_guid: Some("vol1".into()),
                    source_file_id_128: Some("FID2".into()),
                    source_path_norm: Some(r"\\?\d:\docs\prd.md".into()),
                    ..Default::default()
                },
            )
            .await?;
        // Older v1 bytes re-uploaded -> bumps back to top and stays unarchived.
        storage
            .settings()
            .put_artifact_bytes(
                b"prd-v1".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/markdown".into(),
                    original_name: Some("PRD.md".into()),
                    add_to_library: true,
                    source_volume_guid: Some("vol1".into()),
                    source_file_id_128: Some("FID2".into()),
                    source_path_norm: Some("d:\\docs\\prd.md".into()),
                    ..Default::default()
                },
            )
            .await?;
        let page2 = storage.library().list_library_entries(LibraryEntryQuery {
            include_archived: true,
            ..Default::default()
        }).await?;
        assert_eq!(page2.items.len(), 1);
        assert_eq!(page2.items[0].artifact_id.as_deref(), Some(v1.artifact_id.as_str()));
        assert!(!page2.items[0].archived);
        // Immutable v2 blob remains in CAS!
        assert!(storage.artifacts().exists(&v2.artifact_id)?);

        // 3. `mark_external_refs_modified_by_agent` updates only the latest active xref row
        //    and matches paths via exact `normalize_local_path` (including duplicate separators/trailing slash).
        let disk_file = dir.path().join("note.txt");
        std::fs::write(&disk_file, b"updated-content-123456")?;
        let disk_str = disk_file.to_string_lossy().into_owned();
        let disk_norm = normalize_local_path(&disk_str);
        let messy_str = format!("  {}\\\\  ", disk_str.replace('\\', "\\\\"));
        storage
            .db()
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO external_file_refs (id, canonical_path, display_name, mime_type, byte_len, created_at_ms, updated_at_ms)
                     VALUES ('xref_old', ?1, 'note.txt', 'text/plain', 5, 100, 100),
                            ('xref_cur', ?2, 'note.txt', 'text/plain', 10, 200, 200)",
                    params![disk_str, messy_str],
                )?;
                tx.execute(
                    "INSERT INTO library_entries (id, storage_mode, external_ref_id, display_name, mime_type, byte_len, source_path_norm, created_at_ms, updated_at_ms)
                     VALUES ('lib_note', 'external_ref', 'xref_cur', 'note.txt', 'text/plain', 10, ?1, 200, 200)",
                    params![disk_norm],
                )?;
                Ok(())
            })
            .await?;
        // `storage_usage()` counts library external refs (1), NOT historical orphan xref rows (2).
        let ref_usage = storage.library().storage_usage().await?;
        assert_eq!(ref_usage.external_ref_count, 1);
        assert_eq!(ref_usage.external_ref_bytes, 10);

        let updated = storage.library().mark_external_refs_modified_by_agent(&disk_file).await?;
        assert_eq!(updated, 1);
        let old_ref = storage.library().get_external_ref("xref_old").await?.unwrap();
        let cur_ref = storage.library().get_external_ref("xref_cur").await?.unwrap();
        assert_eq!(old_ref.byte_len, 5);
        assert_eq!(cur_ref.byte_len, 22);
        assert_eq!(cur_ref.status, ExternalRefStatus::ModifiedByAgent);

        // 4. OpenUI `state_json` references also protect artifacts from GC.
        let (_, state_art) = storage
            .settings()
            .put_artifact_bytes(
                b"openui-state-blob".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/plain".into(),
                    original_name: Some("state.txt".into()),
                    add_to_library: false,
                    ..Default::default()
                },
            )
            .await?;
        let state_id = state_art.artifact_id.clone();
        storage
            .db()
            .write_tx(move |tx| {
                tx.execute(
                    "UPDATE artifacts SET created_at_ms = ?2, last_accessed_at_ms = ?2 WHERE artifact_id = ?1",
                    params![state_id, old_ts],
                )?;
                tx.execute(
                    "INSERT INTO openui_documents (doc_id, owner_kind, surface, source_text, state_json, created_at_ms, updated_at_ms)
                     VALUES ('ouid_state', 'chat_canvas', 'canvas', 'root = Text(\"ok\")', ?1, ?2, ?2)",
                    params![format!("{{\"asset\":\"{state_id}\"}}"), old_ts],
                )?;
                Ok(())
            })
            .await?;
        let state_usage = storage.library().storage_usage().await?;
        assert_eq!(state_usage.unreferenced_blob_count, 0);
        let state_gc = storage.library().reconcile_and_gc_artifacts().await?;
        assert_eq!(state_gc.deleted_artifact_rows, 0);
        assert!(storage.artifacts().exists(&state_art.artifact_id)?);

        // 5. Stale/missing FKs do not abort upload, and Unicode case-folding dedups pathless entries.
        let (_, u1) = storage
            .settings()
            .put_artifact_bytes(
                b"unicode-v1".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/markdown".into(),
                    original_name: Some("Über.md".into()),
                    add_to_library: true,
                    project_id: Some("proj_missing".into()),
                    source_chat_id: Some("chat_missing".into()),
                    source_node_id: Some("node_missing".into()),
                    source_work_id: Some("work_missing".into()),
                    ..Default::default()
                },
            )
            .await?;
        let (_, u2) = storage
            .settings()
            .put_artifact_bytes(
                b"unicode-v2".to_vec(),
                PutArtifactMeta {
                    kind: "upload".into(),
                    mime_type: "text/markdown; charset=utf-8".into(),
                    original_name: Some("über.md".into()),
                    add_to_library: true,
                    ..Default::default()
                },
            )
            .await?;
        let entries_after = storage.library().list_library_entries(LibraryEntryQuery::default()).await?;
        let uber_rows: Vec<_> = entries_after
            .items
            .iter()
            .filter(|e| e.display_name.to_lowercase() == "über.md")
            .collect();
        assert_eq!(uber_rows.len(), 1);
        assert_eq!(uber_rows[0].artifact_id.as_deref(), Some(u2.artifact_id.as_str()));
        assert!(uber_rows[0].source_chat_id.is_none());
        assert!(storage.artifacts().exists(&u1.artifact_id)?);
        Ok(())
    }
}
