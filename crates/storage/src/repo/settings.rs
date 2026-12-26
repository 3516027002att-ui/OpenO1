use std::collections::BTreeMap;

use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use serde_json::Value;

use crate::artifacts::ArtifactBlobRef;
use crate::artifacts::ArtifactStore;
use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::models::ArtifactMetadata;
use crate::models::ModelBinding;
use crate::models::ModelProviderKind;
use crate::models::ModelProviderView;
use crate::models::PutArtifactMeta;
use crate::models::SettingEntry;
use crate::models::StoredProviderDialect;
use crate::models::UpsertModelBinding;
use crate::models::UpsertModelProvider;
use crate::models::parse_reasoning_effort;
use crate::secret::SecretStore;
use crate::secret::mask_secret;
use crate::time::i64_to_u64;
use crate::time::new_id;
use crate::time::now_epoch_ms;
use crate::time::u64_to_i64;

/// Repository for global settings, DPAPI-protected model/search providers, model bindings,
/// and SQLite-indexed artifact metadata.
#[derive(Clone)]
pub struct SettingsRepo {
    db: DbEngine,
    secrets: SecretStore,
    artifacts: ArtifactStore,
}

fn validate_output_limit(value: Option<u64>) -> StorageResult<()> {
    if value.is_some_and(|v| v == 0 || v > u64::from(u32::MAX)) {
        return Err(StorageError::InvalidArgument(
            "max_output_tokens must be between 1 and 4294967295".to_string(),
        ));
    }
    Ok(())
}

impl SettingsRepo {
    pub fn new(db: DbEngine, secrets: SecretStore, artifacts: ArtifactStore) -> Self {
        Self {
            db,
            secrets,
            artifacts,
        }
    }

    // -----------------------------------------------------------------------
    // Settings (KV JSON)
    // -----------------------------------------------------------------------

    pub async fn get_setting(&self, key: &str) -> StorageResult<Option<SettingEntry>> {
        let key = key.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT key, value_json, updated_at_ms FROM settings WHERE key = ?1",
                    params![key],
                    |row| {
                        let k: String = row.get(0)?;
                        let v_str: String = row.get(1)?;
                        let ts: i64 = row.get(2)?;
                        Ok((k, v_str, ts))
                    },
                )
                .optional()?
                .map(|(k, v_str, ts)| {
                    Ok(SettingEntry {
                        key: k,
                        value: serde_json::from_str(&v_str)?,
                        updated_at_ms: i64_to_u64(ts),
                    })
                })
                .transpose()
            })
            .await
    }

    pub async fn list_settings(&self) -> StorageResult<BTreeMap<String, Value>> {
        self.db
            .read_interactive(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT key, value_json FROM settings ORDER BY key ASC")?;
                let mut rows = stmt.query([])?;
                let mut out = BTreeMap::new();
                while let Some(row) = rows.next()? {
                    let key: String = row.get(0)?;
                    let val_str: String = row.get(1)?;
                    let val: Value = serde_json::from_str(&val_str)?;
                    out.insert(key, val);
                }
                Ok(out)
            })
            .await
    }

    pub async fn put_setting(&self, key: &str, value: &Value) -> StorageResult<SettingEntry> {
        let key = key.to_string();
        let value = value.clone();
        let value_json = serde_json::to_string(&value)?;
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO settings (key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at_ms = excluded.updated_at_ms",
                    params![key, value_json, u64_to_i64(now)],
                )?;
                Ok(SettingEntry {
                    key,
                    value,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn put_settings_batch(&self, entries: BTreeMap<String, Value>) -> StorageResult<()> {
        let serialized: Vec<(String, String)> = entries
            .into_iter()
            .map(|(k, v)| Ok((k, serde_json::to_string(&v)?)))
            .collect::<StorageResult<_>>()?;
        let now = u64_to_i64(now_epoch_ms());
        self.db
            .write_tx(move |tx| {
                let mut stmt = tx.prepare(
                    "INSERT INTO settings (key, value_json, updated_at_ms)
                     VALUES (?1, ?2, ?3)
                     ON CONFLICT(key) DO UPDATE SET
                        value_json = excluded.value_json,
                        updated_at_ms = excluded.updated_at_ms",
                )?;
                for (k, v_json) in serialized {
                    stmt.execute(params![k, v_json, now])?;
                }
                Ok(())
            })
            .await
    }

    pub async fn delete_setting(&self, key: &str) -> StorageResult<bool> {
        let key = key.to_string();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute("DELETE FROM settings WHERE key = ?1", params![key])?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Model & Search Providers (DPAPI-protected API keys, strictly masked views)
    // -----------------------------------------------------------------------

    pub async fn upsert_model_provider(
        &self,
        input: UpsertModelProvider,
    ) -> StorageResult<ModelProviderView> {
        let name = input.name.trim().to_string();
        if name.is_empty() {
            return Err(StorageError::InvalidArgument(
                "model provider name cannot be empty".to_string(),
            ));
        }
        let base_url = input.base_url.trim().to_string();
        if base_url.is_empty() {
            return Err(StorageError::InvalidArgument(
                "model provider base_url cannot be empty".to_string(),
            ));
        }

        // Encrypt any newly provided secret BEFORE entering the SQLite writer thread.
        let new_secret: Option<Option<(Vec<u8>, String)>> = match input.api_key.as_deref() {
            None => None,
            Some(raw) if raw.trim().is_empty() => Some(None),
            Some(raw) => {
                let trimmed = raw.trim();
                let protected = self.secrets.protect_str(trimmed)?;
                let hint = mask_secret(trimmed);
                Some(Some((protected, hint)))
            }
        };

        let id = input
            .id
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| new_id("prov"));
        let models_json = serde_json::to_string(&input.models)?;
        let extra_headers_json = serde_json::to_string(&input.extra_headers)?;
        let search_config_json = serde_json::to_string(&input.search_config)?;
        // Kept for older clients. A past false value must never advertise
        // a disabled tool catalogue on a language model.
        let supports_tools = input.kind == ModelProviderKind::Llm || input.supports_tools;
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                let existing: Option<(Option<Vec<u8>>, Option<String>, i64)> = tx
                    .query_row(
                        "SELECT encrypted_api_key, api_key_hint, created_at_ms
                         FROM model_providers WHERE id = ?1",
                        params![id],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;

                let (enc_key, hint, created_at_ms) = match (existing, new_secret) {
                    (Some((_, _, created)), Some(Some((enc, h)))) => {
                        (Some(enc), Some(h), i64_to_u64(created))
                    }
                    (Some((_, _, created)), Some(None)) => (None, None, i64_to_u64(created)),
                    (Some((old_enc, old_hint, created)), None) => {
                        (old_enc, old_hint, i64_to_u64(created))
                    }
                    (None, Some(Some((enc, h)))) => (Some(enc), Some(h), now),
                    (None, _) => (None, None, now),
                };

                tx.execute(
                    "INSERT INTO model_providers (
                        id, name, kind, dialect, base_url, default_model, models_json,
                        supports_vision, supports_reasoning, supports_tools,
                        encrypted_api_key, api_key_hint, extra_headers_json, search_config_json,
                        enabled, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                        ?8, ?9, ?10,
                        ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17
                     )
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        dialect = excluded.dialect,
                        base_url = excluded.base_url,
                        default_model = excluded.default_model,
                        models_json = excluded.models_json,
                        supports_vision = excluded.supports_vision,
                        supports_reasoning = excluded.supports_reasoning,
                        supports_tools = excluded.supports_tools,
                        encrypted_api_key = excluded.encrypted_api_key,
                        api_key_hint = excluded.api_key_hint,
                        extra_headers_json = excluded.extra_headers_json,
                        search_config_json = excluded.search_config_json,
                        enabled = excluded.enabled,
                        updated_at_ms = excluded.updated_at_ms",
                    params![
                        id,
                        name,
                        input.kind.as_str(),
                        input.dialect.as_str(),
                        base_url,
                        input.default_model,
                        models_json,
                        i64::from(input.supports_vision),
                        i64::from(input.supports_reasoning),
                        i64::from(supports_tools),
                        enc_key.as_deref(),
                        hint.as_deref(),
                        extra_headers_json,
                        search_config_json,
                        i64::from(input.enabled),
                        u64_to_i64(created_at_ms),
                        u64_to_i64(now),
                    ],
                )?;

                Ok(ModelProviderView {
                    id,
                    name,
                    kind: input.kind,
                    dialect: input.dialect,
                    base_url,
                    default_model: input.default_model,
                    models: input.models,
                    supports_vision: input.supports_vision,
                    supports_reasoning: input.supports_reasoning,
                    supports_tools,
                    has_api_key: enc_key.is_some(),
                    api_key_hint: hint,
                    extra_headers: input.extra_headers,
                    search_config: input.search_config,
                    enabled: input.enabled,
                    created_at_ms,
                    updated_at_ms: now,
                })
            })
            .await
    }

    /// Lists configured providers (strictly masked; never queries or returns plaintext secrets).
    pub async fn list_model_providers(
        &self,
        kind: Option<ModelProviderKind>,
    ) -> StorageResult<Vec<ModelProviderView>> {
        self.db
            .read_interactive(move |conn| {
                let mut out = Vec::new();
                if let Some(k) = kind {
                    let mut stmt = conn.prepare(
                        "SELECT id, name, kind, dialect, base_url, default_model, models_json,
                                supports_vision, supports_reasoning, supports_tools,
                                (encrypted_api_key IS NOT NULL) AS has_api_key, api_key_hint,
                                extra_headers_json, search_config_json, enabled,
                                created_at_ms, updated_at_ms
                         FROM model_providers
                         WHERE kind = ?1
                         ORDER BY created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query(params![k.as_str()])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_provider_view(row)?);
                    }
                } else {
                    let mut stmt = conn.prepare(
                        "SELECT id, name, kind, dialect, base_url, default_model, models_json,
                                supports_vision, supports_reasoning, supports_tools,
                                (encrypted_api_key IS NOT NULL) AS has_api_key, api_key_hint,
                                extra_headers_json, search_config_json, enabled,
                                created_at_ms, updated_at_ms
                         FROM model_providers
                         ORDER BY created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_provider_view(row)?);
                    }
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_model_provider(&self, id: &str) -> StorageResult<Option<ModelProviderView>> {
        let id = id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT id, name, kind, dialect, base_url, default_model, models_json,
                            supports_vision, supports_reasoning, supports_tools,
                            (encrypted_api_key IS NOT NULL) AS has_api_key, api_key_hint,
                            extra_headers_json, search_config_json, enabled,
                            created_at_ms, updated_at_ms
                     FROM model_providers WHERE id = ?1",
                    params![id],
                    row_to_provider_view_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    /// Decrypts the stored API key for a provider via DPAPI for internal runtime HTTP clients ONLY.
    /// Never expose this return value over public REST listing endpoints.
    pub async fn resolve_provider_api_key(&self, id: &str) -> StorageResult<Option<String>> {
        let query_id = id.to_string();
        let blob: Option<Option<Vec<u8>>> = self
            .db
            .read_interactive(move |conn| {
                let row: Option<Option<Vec<u8>>> = conn
                    .query_row(
                        "SELECT encrypted_api_key FROM model_providers WHERE id = ?1",
                        params![query_id],
                        |row| row.get(0),
                    )
                    .optional()?;
                Ok(row)
            })
            .await?;

        let Some(maybe_cipher) = blob else {
            return Err(StorageError::NotFound {
                entity: "model_provider",
                id: id.to_string(),
            });
        };
        match maybe_cipher {
            Some(cipher) => Ok(Some(self.secrets.unprotect_str(&cipher)?)),
            None => Ok(None),
        }
    }

    pub async fn delete_model_provider(&self, id: &str) -> StorageResult<bool> {
        let id = id.to_string();
        self.db
            .write_tx(move |tx| {
                let bound_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM model_bindings WHERE provider_id = ?1",
                    params![id],
                    |row| row.get(0),
                )?;
                if bound_count > 0 {
                    return Err(StorageError::Conflict {
                        entity: "model_provider",
                        id,
                        reason: format!(
                            "provider is still referenced by {bound_count} model binding(s)"
                        ),
                    });
                }
                let changed =
                    tx.execute("DELETE FROM model_providers WHERE id = ?1", params![id])?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Model Bindings (Role -> Provider + Model)
    // -----------------------------------------------------------------------

    pub async fn list_model_bindings(&self) -> StorageResult<Vec<ModelBinding>> {
        self.db
            .read_interactive(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT role, provider_id, model_id, reasoning_effort,
                            temperature_bps, max_output_tokens, updated_at_ms
                     FROM model_bindings ORDER BY role ASC",
                )?;
                let mut rows = stmt.query([])?;
                let mut out = Vec::new();
                while let Some(row) = rows.next()? {
                    out.push(row_to_binding(row)?);
                }
                Ok(out)
            })
            .await
    }

    pub async fn get_model_binding(&self, role: &str) -> StorageResult<Option<ModelBinding>> {
        let role = role.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT role, provider_id, model_id, reasoning_effort,
                            temperature_bps, max_output_tokens, updated_at_ms
                     FROM model_bindings WHERE role = ?1",
                    params![role],
                    row_to_binding,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    pub async fn upsert_model_binding(
        &self,
        input: UpsertModelBinding,
    ) -> StorageResult<ModelBinding> {
        validate_output_limit(input.max_output_tokens)?;
        let role = input.role.trim().to_string();
        if role.is_empty() {
            return Err(StorageError::InvalidArgument(
                "model binding role cannot be empty".to_string(),
            ));
        }
        if let Some(temp) = input.temperature_bps
            && temp > 20_000
        {
            return Err(StorageError::InvalidArgument(
                "temperature_bps must be <= 20000".to_string(),
            ));
        }
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM model_providers WHERE id = ?1",
                        params![input.provider_id],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !exists {
                    return Err(StorageError::NotFound {
                        entity: "model_provider",
                        id: input.provider_id,
                    });
                }

                tx.execute(
                    "INSERT INTO model_bindings (
                        role, provider_id, model_id, reasoning_effort,
                        temperature_bps, max_output_tokens, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(role) DO UPDATE SET
                        provider_id = excluded.provider_id,
                        model_id = excluded.model_id,
                        reasoning_effort = excluded.reasoning_effort,
                        temperature_bps = excluded.temperature_bps,
                        max_output_tokens = excluded.max_output_tokens,
                        updated_at_ms = excluded.updated_at_ms",
                    params![
                        role,
                        input.provider_id,
                        input.model_id,
                        input.reasoning_effort.map(|e| e.as_str()),
                        input.temperature_bps.map(i64::from),
                        input.max_output_tokens.map(u64_to_i64),
                        u64_to_i64(now),
                    ],
                )?;

                Ok(ModelBinding {
                    role,
                    provider_id: input.provider_id,
                    model_id: input.model_id,
                    reasoning_effort: input.reasoning_effort,
                    temperature_bps: input.temperature_bps,
                    max_output_tokens: input.max_output_tokens,
                    updated_at_ms: now,
                })
            })
            .await
    }

    /// Atomically upserts a batch of role -> model bindings inside a single SQLite transaction.
    pub async fn put_model_bindings_batch(
        &self,
        bindings: Vec<UpsertModelBinding>,
    ) -> StorageResult<Vec<ModelBinding>> {
        let mut normalized = Vec::with_capacity(bindings.len());
        for input in bindings {
            validate_output_limit(input.max_output_tokens)?;
            let role = input.role.trim().to_string();
            if role.is_empty() {
                return Err(StorageError::InvalidArgument(
                    "model binding role cannot be empty".to_string(),
                ));
            }
            if let Some(temp) = input.temperature_bps
                && temp > 20_000
            {
                return Err(StorageError::InvalidArgument(
                    "temperature_bps must be <= 20000".to_string(),
                ));
            }
            normalized.push((role, input));
        }

        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let mut check_provider =
                    tx.prepare("SELECT 1 FROM model_providers WHERE id = ?1")?;
                let mut upsert = tx.prepare(
                    "INSERT INTO model_bindings (
                        role, provider_id, model_id, reasoning_effort,
                        temperature_bps, max_output_tokens, updated_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                     ON CONFLICT(role) DO UPDATE SET
                        provider_id = excluded.provider_id,
                        model_id = excluded.model_id,
                        reasoning_effort = excluded.reasoning_effort,
                        temperature_bps = excluded.temperature_bps,
                        max_output_tokens = excluded.max_output_tokens,
                        updated_at_ms = excluded.updated_at_ms",
                )?;

                let mut out = Vec::with_capacity(normalized.len());
                for (role, input) in normalized {
                    let exists = check_provider
                        .query_row(params![input.provider_id], |_| Ok(true))
                        .optional()?
                        .unwrap_or(false);
                    if !exists {
                        return Err(StorageError::NotFound {
                            entity: "model_provider",
                            id: input.provider_id,
                        });
                    }
                    upsert.execute(params![
                        role,
                        input.provider_id,
                        input.model_id,
                        input.reasoning_effort.map(|e| e.as_str()),
                        input.temperature_bps.map(i64::from),
                        input.max_output_tokens.map(u64_to_i64),
                        u64_to_i64(now),
                    ])?;
                    out.push(ModelBinding {
                        role,
                        provider_id: input.provider_id,
                        model_id: input.model_id,
                        reasoning_effort: input.reasoning_effort,
                        temperature_bps: input.temperature_bps,
                        max_output_tokens: input.max_output_tokens,
                        updated_at_ms: now,
                    });
                }
                Ok(out)
            })
            .await
    }

    pub async fn delete_model_binding(&self, role: &str) -> StorageResult<bool> {
        let role = role.to_string();
        self.db
            .write_tx(move |tx| {
                let changed =
                    tx.execute("DELETE FROM model_bindings WHERE role = ?1", params![role])?;
                Ok(changed > 0)
            })
            .await
    }

    // -----------------------------------------------------------------------
    // Artifact Metadata Index (coupled with Global Sharded SHA-256 ArtifactStore)
    // -----------------------------------------------------------------------

    /// Persists blob bytes into the sharded `ArtifactStore` (content-addressed dedup) and
    /// upserts MIME / image / vision metadata in SQLite.
    pub async fn put_artifact_bytes(
        &self,
        bytes: Vec<u8>,
        meta: PutArtifactMeta,
    ) -> StorageResult<(ArtifactBlobRef, ArtifactMetadata)> {
        let blob_ref = self.artifacts.put_bytes_async(bytes).await?;
        let record = self.register_artifact_meta(&blob_ref, meta).await?;
        Ok((blob_ref, record))
    }

    /// Indexes an already-written `ArtifactBlobRef` into the SQLite `artifacts` table.
    pub async fn register_artifact_meta(
        &self,
        blob_ref: &ArtifactBlobRef,
        meta: PutArtifactMeta,
    ) -> StorageResult<ArtifactMetadata> {
        let artifact_id = blob_ref.artifact_id.clone();
        let sha256 = blob_ref.sha256.clone();
        let byte_len = blob_ref.byte_len;
        let kind = if meta.kind.trim().is_empty() {
            "blob".to_string()
        } else {
            meta.kind
        };
        let mime_type = if meta.mime_type.trim().is_empty() {
            "application/octet-stream".to_string()
        } else {
            meta.mime_type
        };
        let meta_json = serde_json::to_string(&meta.metadata)?;
        let now = now_epoch_ms();

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO artifacts (
                        artifact_id, sha256, byte_len, kind, mime_type, original_name,
                        width, height, vision_caption, perceptual_hash, metadata_json,
                        created_at_ms, last_accessed_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(artifact_id) DO UPDATE SET
                        original_name = COALESCE(excluded.original_name, artifacts.original_name),
                        width = COALESCE(excluded.width, artifacts.width),
                        height = COALESCE(excluded.height, artifacts.height),
                        vision_caption = COALESCE(excluded.vision_caption, artifacts.vision_caption),
                        perceptual_hash = COALESCE(excluded.perceptual_hash, artifacts.perceptual_hash),
                        last_accessed_at_ms = excluded.last_accessed_at_ms",
                    params![
                        artifact_id,
                        sha256,
                        u64_to_i64(byte_len),
                        kind,
                        mime_type,
                        meta.original_name,
                        meta.width.map(i64::from),
                        meta.height.map(i64::from),
                        meta.vision_caption,
                        meta.perceptual_hash,
                        meta_json,
                        u64_to_i64(now),
                        u64_to_i64(now),
                    ],
                )?;

                tx.query_row(
                    "SELECT artifact_id, sha256, byte_len, kind, mime_type, original_name,
                            width, height, vision_caption, perceptual_hash, metadata_json,
                            created_at_ms, last_accessed_at_ms
                     FROM artifacts WHERE artifact_id = ?1",
                    params![artifact_id],
                    row_to_artifact_meta_sql,
                )?
            })
            .await
    }

    pub async fn get_artifact_meta(
        &self,
        artifact_id: &str,
    ) -> StorageResult<Option<ArtifactMetadata>> {
        let id = artifact_id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT artifact_id, sha256, byte_len, kind, mime_type, original_name,
                            width, height, vision_caption, perceptual_hash, metadata_json,
                            created_at_ms, last_accessed_at_ms
                     FROM artifacts WHERE artifact_id = ?1",
                    params![id],
                    row_to_artifact_meta_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    pub async fn update_artifact_vision_metadata(
        &self,
        artifact_id: &str,
        vision_caption: Option<String>,
        perceptual_hash: Option<String>,
    ) -> StorageResult<ArtifactMetadata> {
        let id = artifact_id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE artifacts
                     SET vision_caption = COALESCE(?2, vision_caption),
                         perceptual_hash = COALESCE(?3, perceptual_hash),
                         last_accessed_at_ms = ?4
                     WHERE artifact_id = ?1",
                    params![id, vision_caption, perceptual_hash, u64_to_i64(now)],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "artifact",
                        id,
                    });
                }
                tx.query_row(
                    "SELECT artifact_id, sha256, byte_len, kind, mime_type, original_name,
                            width, height, vision_caption, perceptual_hash, metadata_json,
                            created_at_ms, last_accessed_at_ms
                     FROM artifacts WHERE artifact_id = ?1",
                    params![id],
                    row_to_artifact_meta_sql,
                )?
            })
            .await
    }

    pub async fn list_uncaptioned_image_artifacts(
        &self,
        limit: usize,
    ) -> StorageResult<Vec<ArtifactMetadata>> {
        Ok(self
            .list_dream_images(limit)
            .await?
            .into_iter()
            .map(|s| s.image)
            .collect())
    }

    pub async fn list_dream_images(&self, limit: usize) -> StorageResult<Vec<DreamImage>> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        self.db
            .read_background(move |conn| {
                // Scan attachment-bearing nodes once, not once per artifact. The
                // content hash may be shared by several independent attachments.
                let sql = format!(
                "SELECT a.artifact_id, a.sha256, a.byte_len, a.kind, a.mime_type, a.original_name,
                        a.width, a.height, a.vision_caption, a.perceptual_hash, a.metadata_json,
                        a.created_at_ms, a.last_accessed_at_ms, MIN(n.id), n.chat_id
                 {ELIGIBLE_DREAM_IMAGES}
                 GROUP BY a.artifact_id ORDER BY a.created_at_ms, a.artifact_id LIMIT ?1"
            );
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query([limit])?;
                let mut images = Vec::new();
                while let Some(row) = rows.next()? {
                    images.push(DreamImage {
                        image: row_to_artifact_meta_sql(row)??,
                        node_id: row.get(13)?,
                        chat_id: row.get(14)?,
                    });
                }
                Ok(images)
            })
            .await
    }

    /// Recheck after model resolution and before every request, including
    /// images that waited behind earlier vision calls.
    pub async fn dream_image_current(
        &self,
        run_id: &str,
        source: &DreamImage,
    ) -> StorageResult<bool> {
        let proof = source.proof(run_id);
        self.db
            .read_background(move |conn| proof.current(conn))
            .await
    }

    pub async fn commit_dream_image(
        &self,
        run_id: &str,
        source: &DreamImage,
        caption: String,
        hash: String,
    ) -> StorageResult<bool> {
        let proof = source.proof(run_id);
        self.db.write_tx(move |tx| {
            if !proof.current(tx)? { return Ok(false); }
            Ok(tx.execute(
                "UPDATE artifacts SET vision_caption = ?2, perceptual_hash = ?3, last_accessed_at_ms = ?4
                 WHERE artifact_id = ?1 AND vision_caption IS NULL",
                params![proof.artifact,caption,hash,u64_to_i64(now_epoch_ms())],
            )? == 1)
        }).await
    }
}

// Uploaded images can precede message creation and imported blobs can be
// shared. An actual visible attachment grants eligibility, never an unbound
// upload, a stale source pointer, a file name, or caller-provided metadata.
const ELIGIBLE_DREAM_IMAGES: &str = "
    FROM chat_nodes n
    JOIN chats c ON c.id = n.chat_id
    CROSS JOIN json_each(n.attachments_json) item
    JOIN artifacts a ON a.artifact_id = json_extract(item.value, '$.artifact_id')
    WHERE n.attachments_json <> '[]' AND n.visibility = 'visible'
      AND n.branch_role = 'active' AND c.do_not_remember = 0
      AND json_extract(item.value, '$.type') = 'image_artifact'
      AND a.mime_type LIKE 'image/%' AND a.vision_caption IS NULL AND a.archived = 0
      AND EXISTS (SELECT 1 FROM dream_config WHERE id = 1 AND enabled = 1 AND image_captioning_enabled = 1)";

pub struct DreamImage {
    pub image: ArtifactMetadata,
    node_id: String,
    chat_id: String,
}

struct DreamImageProof {
    run: String,
    node: String,
    chat: String,
    artifact: String,
}

impl DreamImage {
    fn proof(&self, run_id: &str) -> DreamImageProof {
        DreamImageProof {
            run: run_id.to_owned(),
            node: self.node_id.clone(),
            chat: self.chat_id.clone(),
            artifact: self.image.artifact_id.clone(),
        }
    }
}

impl DreamImageProof {
    fn current(&self, conn: &rusqlite::Connection) -> StorageResult<bool> {
        let sql = format!(
            "SELECT EXISTS (SELECT 1 {ELIGIBLE_DREAM_IMAGES}
              AND n.id = ?1 AND n.chat_id = ?2 AND a.artifact_id = ?3
              AND EXISTS (SELECT 1 FROM dream_runs WHERE id = ?4 AND status = 'running'))"
        );
        Ok(conn.query_row(
            &sql,
            params![self.node, self.chat, self.artifact, self.run],
            |r| r.get(0),
        )?)
    }
}

fn row_to_provider_view(row: &Row<'_>) -> StorageResult<ModelProviderView> {
    let kind_str: String = row.get(2)?;
    let kind = ModelProviderKind::parse(&kind_str).unwrap_or(ModelProviderKind::Llm);
    let dialect_str: String = row.get(3)?;
    let models_json: String = row.get(6)?;
    let extra_headers_json: String = row.get(12)?;
    let search_config_json: String = row.get(13)?;

    Ok(ModelProviderView {
        id: row.get(0)?,
        name: row.get(1)?,
        kind,
        dialect: StoredProviderDialect::parse(&dialect_str),
        base_url: row.get(4)?,
        default_model: row.get(5)?,
        models: serde_json::from_str(&models_json)?,
        supports_vision: row.get::<_, i64>(7)? != 0,
        supports_reasoning: row.get::<_, i64>(8)? != 0,
        supports_tools: kind == ModelProviderKind::Llm || row.get::<_, i64>(9)? != 0,
        has_api_key: row.get::<_, i64>(10)? != 0,
        api_key_hint: row.get(11)?,
        extra_headers: serde_json::from_str(&extra_headers_json)?,
        search_config: serde_json::from_str(&search_config_json)?,
        enabled: row.get::<_, i64>(14)? != 0,
        created_at_ms: i64_to_u64(row.get(15)?),
        updated_at_ms: i64_to_u64(row.get(16)?),
    })
}

fn row_to_provider_view_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<ModelProviderView>> {
    Ok(row_to_provider_view(row))
}

fn row_to_binding(row: &Row<'_>) -> rusqlite::Result<ModelBinding> {
    let effort_str: Option<String> = row.get(3)?;
    let temp: Option<i64> = row.get(4)?;
    let max_out: Option<i64> = row.get(5)?;
    Ok(ModelBinding {
        role: row.get(0)?,
        provider_id: row.get(1)?,
        model_id: row.get(2)?,
        reasoning_effort: parse_reasoning_effort(effort_str),
        temperature_bps: temp.and_then(|v| u16::try_from(v).ok()),
        max_output_tokens: max_out.map(i64_to_u64),
        updated_at_ms: i64_to_u64(row.get(6)?),
    })
}

fn row_to_artifact_meta_sql(row: &Row<'_>) -> rusqlite::Result<StorageResult<ArtifactMetadata>> {
    let meta_json: String = row.get(10)?;
    let width: Option<i64> = row.get(6)?;
    let height: Option<i64> = row.get(7)?;
    let artifact_id: String = row.get(0)?;
    let sha256: String = row.get(1)?;
    let byte_len = i64_to_u64(row.get(2)?);
    let kind: String = row.get(3)?;
    let mime_type: String = row.get(4)?;
    let original_name: Option<String> = row.get(5)?;
    let vision_caption: Option<String> = row.get(8)?;
    let perceptual_hash: Option<String> = row.get(9)?;
    let created_at_ms = i64_to_u64(row.get(11)?);
    let last_accessed_at_ms = i64_to_u64(row.get(12)?);

    Ok(serde_json::from_str(&meta_json)
        .map(|metadata| ArtifactMetadata {
            artifact_id,
            sha256,
            byte_len,
            kind,
            mime_type,
            original_name,
            width: width.and_then(|v| u32::try_from(v).ok()),
            height: height.and_then(|v| u32::try_from(v).ok()),
            vision_caption,
            perceptual_hash,
            metadata,
            created_at_ms,
            last_accessed_at_ms,
        })
        .map_err(StorageError::from))
}
