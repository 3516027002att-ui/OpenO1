use std::collections::BTreeMap;

use openo1_protocol::AuthMode;
use openo1_protocol::OutputTokenField;
use openo1_protocol::ReasoningReplayMode;
use openo1_protocol::TemperaturePolicy;
use openo1_protocol::normalize_provider_base_url;
use rusqlite::OptionalExtension;
use rusqlite::Row;
use rusqlite::params;
use serde_json::Value;

use crate::artifacts::ArtifactBlobRef;
use crate::artifacts::ArtifactStore;
use crate::db::DbEngine;
use crate::error::StorageError;
use crate::error::StorageResult;
use crate::models::ArtifactCategory;
use crate::models::ArtifactLibraryPage;
use crate::models::ArtifactLibraryQuery;
use crate::models::ArtifactMetadata;
use crate::models::ModelBinding;
use crate::models::ModelProfileView;
use crate::models::ModelProviderKind;
use crate::models::ModelProviderView;
use crate::models::PutArtifactMeta;
use crate::models::SettingEntry;
use crate::models::StoredProviderDialect;
use crate::models::UpdateArtifactRequest;
use crate::models::UpsertModelBinding;
use crate::models::UpsertModelProfile;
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

/// Cleans pasted API keys without rejecting arbitrary prefixes:
/// strips newlines/outer whitespace, unwraps one matching pair of quotes,
/// and in `Bearer` mode strips accidentally pasted duplicate `Bearer ` prefixes.
pub fn sanitize_api_key(raw: &str, auth_mode: AuthMode) -> String {
    let mut cleaned: String = raw
        .chars()
        .filter(|c| !matches!(c, '\r' | '\n'))
        .collect();
    let mut s = cleaned.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"'))
            || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s = s[1..s.len() - 1].trim();
    }
    if auth_mode == AuthMode::Bearer {
        while let Some(prefix) = s.get(..7) {
            if prefix.eq_ignore_ascii_case("bearer ") {
                s = s[7..].trim_start();
            } else {
                break;
            }
        }
    }
    if s.len() == cleaned.len() {
        cleaned
    } else {
        cleaned = s.to_string();
        cleaned
    }
}

fn validate_output_limit(role: &str, value: Option<u64>) -> StorageResult<()> {
    let max = if role == "dream" { openo1_protocol::DREAM_OUTPUT_CAPACITY } else { u32::MAX };
    if value.is_some_and(|v| v == 0 || v > u64::from(max)) {
        return Err(StorageError::InvalidArgument(
            format!("max_output_tokens must be between 1 and {max}"),
        ));
    }
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn dream_binding_limits_are_atomic_and_do_not_restrict_other_roles() -> StorageResult<()> {
    let dir = tempfile::tempdir()?;
    let storage = crate::Storage::open_in_dir(dir.path())?;
    let repo = storage.settings();
    let provider = repo.upsert_model_provider(serde_json::from_value(serde_json::json!({
        "name": "test", "dialect": "open_ai_compatible", "base_url": "http://localhost"
    }))?).await?;
    let binding = |role: &str, max| UpsertModelBinding {
        role: role.into(), provider_id: provider.id.clone(), model_id: "test-model".into(),
        reasoning_effort: None, temperature_bps: None, max_output_tokens: max,
    };
    for limit in [None, Some(1), Some(8192), Some(16384)] {
        repo.put_model_bindings_batch(vec![binding("dream", limit)]).await?;
        assert_eq!(repo.get_model_binding("dream").await?.unwrap().max_output_tokens, limit);
    }
    for invalid in [0, 16385] {
        let bad = binding(" dream ", Some(invalid));
        assert!(matches!(repo.upsert_model_binding(bad.clone()).await, Err(StorageError::InvalidArgument(_))));
        let batch = vec![binding("chat", Some(32768)), bad];
        assert!(matches!(repo.put_model_bindings_batch(batch).await, Err(StorageError::InvalidArgument(_))));
    }
    assert!(repo.get_model_binding("chat").await?.is_none());
    assert_eq!(repo.get_model_binding("dream").await?.unwrap().max_output_tokens, Some(16384));
    repo.upsert_model_binding(binding("chat", Some(32768))).await?;
    Ok(())
}

#[cfg(test)]
#[tokio::test]
async fn model_profiles_sanitize_keys_guard_url_changes_and_cascade_on_delete() -> StorageResult<()> {
    assert_eq!(sanitize_api_key("  \"Bearer sk-abc123\"\r\n", AuthMode::Bearer), "sk-abc123");
    assert_eq!(sanitize_api_key(" 'Bearer my_custom_token' ", AuthMode::XApiKey), "Bearer my_custom_token");
    assert_eq!(sanitize_api_key("arbitrary-prefix_xyz", AuthMode::Bearer), "arbitrary-prefix_xyz");

    let dir = tempfile::tempdir()?;
    let storage = crate::Storage::open_in_dir(dir.path())?;
    let repo = storage.settings();
    let provider = repo
        .upsert_model_provider(serde_json::from_value(serde_json::json!({
            "name": "gw",
            "dialect": "open_ai_compatible",
            "base_url": "https://gw.example/v1/chat/completions",
            "models": ["m1", "m2"]
        }))?)
        .await?;
    // Provider base_url is normalized on save.
    assert_eq!(provider.base_url, "https://gw.example/v1");

    let created = repo
        .upsert_model_profile(
            &provider.id,
            "m1",
            UpsertModelProfile {
                override_base_url: Some(Some("https://a.example/v1/chat/completions".into())),
                override_api_key: Some("\"Bearer oc_secret_99\"".into()),
                override_extra_headers: Some(Some(std::collections::BTreeMap::from([(
                    "x-tenant".into(),
                    "t1".into(),
                )]))),
                supports_vision: Some(Some(true)),
                supports_documents: Some(Some(true)),
                ..Default::default()
            },
        )
        .await?;
    assert_eq!(created.override_base_url.as_deref(), Some("https://a.example/v1"));
    assert!(created.has_override_api_key);
    assert_eq!(
        repo.resolve_model_profile_api_key(&provider.id, "m1").await?.as_deref(),
        Some("oc_secret_99")
    );

    // Changing override_base_url without replacing/clearing secret key must be rejected.
    let err = repo
        .upsert_model_profile(
            &provider.id,
            "m1",
            UpsertModelProfile {
                override_base_url: Some(Some("https://b.example/v1".into())),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err, StorageError::InvalidArgument(_)));

    // Replacing key without addressing non-empty extra headers must also be rejected.
    let err2 = repo
        .upsert_model_profile(
            &provider.id,
            "m1",
            UpsertModelProfile {
                override_base_url: Some(Some("https://b.example/v1".into())),
                override_api_key: Some("".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(err2, StorageError::InvalidArgument(_)));

    // Clearing both key and extra headers allows changing override_base_url.
    let moved = repo
        .upsert_model_profile(
            &provider.id,
            "m1",
            UpsertModelProfile {
                override_base_url: Some(Some("https://b.example/v1".into())),
                override_api_key: Some("".into()),
                override_extra_headers: Some(Some(std::collections::BTreeMap::new())),
                ..Default::default()
            },
        )
        .await?;
    assert!(!moved.has_override_api_key);
    assert!(moved.override_extra_headers.as_ref().is_none_or(std::collections::BTreeMap::is_empty));

    // Deleting parent provider cascades to model_profiles.
    assert!(repo.delete_model_provider(&provider.id).await?);
    assert!(repo.list_model_profiles(&provider.id).await?.is_empty());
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
        let mut base_url = input.base_url.trim().to_string();
        if base_url.is_empty() {
            if input.kind == ModelProviderKind::Search
                && input.dialect == StoredProviderDialect::Keenable
            {
                base_url = "https://api.keenable.ai".to_string();
            } else {
                return Err(StorageError::InvalidArgument(
                    "model provider base_url cannot be empty".to_string(),
                ));
            }
        } else if input.kind == ModelProviderKind::Llm {
            base_url = normalize_provider_base_url(&base_url);
        }

        // Encrypt any newly provided secret BEFORE entering the SQLite writer thread.
        let new_secret: Option<Option<(Vec<u8>, String)>> = match input.api_key.as_deref() {
            None => None,
            Some(raw) => {
                let sanitized = sanitize_api_key(raw, input.auth_mode);
                if sanitized.is_empty() {
                    Some(None)
                } else {
                    let protected = self.secrets.protect_str(&sanitized)?;
                    let hint = mask_secret(&sanitized);
                    Some(Some((protected, hint)))
                }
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
                        id, name, kind, dialect, auth_mode, base_url, default_model, models_json,
                        supports_vision, supports_reasoning, supports_tools,
                        encrypted_api_key, api_key_hint, extra_headers_json, search_config_json,
                        enabled, created_at_ms, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8,
                        ?9, ?10, ?11,
                        ?12, ?13, ?14, ?15,
                        ?16, ?17, ?18
                     )
                     ON CONFLICT(id) DO UPDATE SET
                        name = excluded.name,
                        kind = excluded.kind,
                        dialect = excluded.dialect,
                        auth_mode = excluded.auth_mode,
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
                        input.auth_mode.as_str(),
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

                let model_profiles = load_model_profiles_for_provider(tx, &id)?;
                Ok(ModelProviderView {
                    id,
                    name,
                    kind: input.kind,
                    dialect: input.dialect,
                    auth_mode: input.auth_mode,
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
                    model_profiles,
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
                                created_at_ms, updated_at_ms, auth_mode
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
                                created_at_ms, updated_at_ms, auth_mode
                         FROM model_providers
                         ORDER BY created_at_ms ASC, id ASC",
                    )?;
                    let mut rows = stmt.query([])?;
                    while let Some(row) = rows.next()? {
                        out.push(row_to_provider_view(row)?);
                    }
                }
                if !out.is_empty() {
                    let mut by_provider = load_all_model_profiles(conn)?;
                    for p in &mut out {
                        if let Some(profiles) = by_provider.remove(&p.id) {
                            p.model_profiles = profiles;
                        }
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
                let mut prov = conn
                    .query_row(
                        "SELECT id, name, kind, dialect, base_url, default_model, models_json,
                                supports_vision, supports_reasoning, supports_tools,
                                (encrypted_api_key IS NOT NULL) AS has_api_key, api_key_hint,
                                extra_headers_json, search_config_json, enabled,
                                created_at_ms, updated_at_ms, auth_mode
                         FROM model_providers WHERE id = ?1",
                        params![id],
                        row_to_provider_view_sql,
                    )
                    .optional()?
                    .transpose()?;
                if let Some(ref mut p) = prov {
                    p.model_profiles = load_model_profiles_for_provider(conn, &p.id)?;
                }
                Ok(prov)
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
    // Model Profiles (Per-model endpoint, credentials & capability overrides)
    // -----------------------------------------------------------------------

    pub async fn upsert_model_profile(
        &self,
        provider_id: &str,
        model_id: &str,
        input: UpsertModelProfile,
    ) -> StorageResult<ModelProfileView> {
        let provider_id = provider_id.trim().to_string();
        let model_id = model_id.trim().to_string();
        if provider_id.is_empty() || model_id.is_empty() {
            return Err(StorageError::InvalidArgument(
                "provider_id and model_id cannot be empty".to_string(),
            ));
        }

        // Read provider auth_mode and existing profile metadata before encrypting secrets.
        let (provider_kind, provider_auth_mode, existing_meta) = {
            let pid = provider_id.clone();
            let mid = model_id.clone();
            self.db
                .read_interactive(move |conn| {
                    let prov: Option<(String, String)> = conn
                        .query_row(
                            "SELECT kind, auth_mode FROM model_providers WHERE id = ?1",
                            params![pid],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?;
                    let Some((kind_str, auth_str)) = prov else {
                        return Err(StorageError::NotFound {
                            entity: "model_provider",
                            id: pid,
                        });
                    };
                    let existing: Option<(Option<String>, Option<String>, Option<String>)> = conn
                        .query_row(
                            "SELECT override_base_url, override_extra_headers_json, auth_mode
                             FROM model_profiles WHERE provider_id = ?1 AND model_id = ?2",
                            params![pid, mid],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .optional()?;
                    Ok((kind_str, auth_str, existing))
                })
                .await?
        };
        let is_llm = ModelProviderKind::parse(&provider_kind) == Some(ModelProviderKind::Llm);
        let effective_auth_mode = match &input.auth_mode {
            Some(Some(m)) => *m,
            Some(None) => AuthMode::parse(&provider_auth_mode).unwrap_or_default(),
            None => existing_meta
                .as_ref()
                .and_then(|(_, _, a)| a.as_deref().and_then(AuthMode::parse))
                .or_else(|| AuthMode::parse(&provider_auth_mode))
                .unwrap_or_default(),
        };

        let normalized_url_patch: Option<Option<String>> = input.override_base_url.map(|opt| {
            opt.and_then(|raw| {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    None
                } else if is_llm {
                    Some(normalize_provider_base_url(trimmed))
                } else {
                    Some(trimmed.to_string())
                }
            })
        });

        // Pre-encrypt override API key outside writer thread.
        let new_secret: Option<Option<(Vec<u8>, String)>> = match input.override_api_key.as_deref()
        {
            None => None,
            Some(raw) => {
                let sanitized = sanitize_api_key(raw, effective_auth_mode);
                if sanitized.is_empty() {
                    Some(None)
                } else {
                    let protected = self.secrets.protect_str(&sanitized)?;
                    let hint = mask_secret(&sanitized);
                    Some(Some((protected, hint)))
                }
            }
        };

        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let prov_exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM model_providers WHERE id = ?1",
                        params![provider_id],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if !prov_exists {
                    return Err(StorageError::NotFound {
                        entity: "model_provider",
                        id: provider_id,
                    });
                }

                let existing = tx
                    .query_row(
                        "SELECT display_name, override_base_url, override_encrypted_api_key,
                                override_api_key_hint, override_extra_headers_json, auth_mode,
                                dialect_override, reasoning_replay_mode, temperature_policy,
                                output_token_field, supports_vision, supports_documents,
                                supports_reasoning, supports_tool_role_images, enabled
                         FROM model_profiles
                         WHERE provider_id = ?1 AND model_id = ?2",
                        params![provider_id, model_id],
                        |row| {
                            Ok((
                                row.get::<_, Option<String>>(0)?,
                                row.get::<_, Option<String>>(1)?,
                                row.get::<_, Option<Vec<u8>>>(2)?,
                                row.get::<_, Option<String>>(3)?,
                                row.get::<_, Option<String>>(4)?,
                                row.get::<_, Option<String>>(5)?,
                                row.get::<_, Option<String>>(6)?,
                                row.get::<_, String>(7)?,
                                row.get::<_, String>(8)?,
                                row.get::<_, String>(9)?,
                                row.get::<_, Option<i64>>(10)?,
                                row.get::<_, Option<i64>>(11)?,
                                row.get::<_, Option<i64>>(12)?,
                                row.get::<_, Option<i64>>(13)?,
                                row.get::<_, i64>(14)?,
                            ))
                        },
                    )
                    .optional()?;

                let (
                    old_display_name,
                    old_base_url,
                    old_enc_key,
                    old_hint,
                    old_headers_json,
                    old_auth_mode,
                    old_dialect,
                    old_replay,
                    old_temp,
                    old_out_field,
                    old_vision,
                    old_docs,
                    old_reasoning,
                    old_tool_imgs,
                    old_enabled,
                ) = existing.unwrap_or((
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    "auto".to_string(),
                    "auto".to_string(),
                    "auto".to_string(),
                    None,
                    None,
                    None,
                    None,
                    1,
                ));

                let next_base_url = match normalized_url_patch {
                    Some(v) => v,
                    None => old_base_url.clone(),
                };
                let old_url_norm = old_base_url.as_deref().map(|u| {
                    if is_llm {
                        normalize_provider_base_url(u)
                    } else {
                        u.trim().to_string()
                    }
                });
                let base_url_changed = old_url_norm != next_base_url;
                if base_url_changed {
                    if old_enc_key.is_some() && new_secret.is_none() {
                        return Err(StorageError::InvalidArgument(
                            "changing override_base_url requires re-entering or clearing override_api_key".to_string(),
                        ));
                    }
                    let had_non_empty_headers = old_headers_json
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<BTreeMap<String, String>>(s).ok())
                        .is_some_and(|m| !m.is_empty());
                    if had_non_empty_headers && input.override_extra_headers.is_none() {
                        return Err(StorageError::InvalidArgument(
                            "changing override_base_url requires re-entering or clearing override_extra_headers".to_string(),
                        ));
                    }
                }

                let next_display_name = match input.display_name {
                    Some(opt) => opt.and_then(|s| {
                        let t = s.trim();
                        (!t.is_empty()).then(|| t.to_string())
                    }),
                    None => old_display_name,
                };
                let (next_enc_key, next_hint) = match new_secret {
                    Some(Some((enc, h))) => (Some(enc), Some(h)),
                    Some(None) => (None, None),
                    None => (old_enc_key, old_hint),
                };
                let next_headers_json = match input.override_extra_headers {
                    Some(Some(map)) => Some(serde_json::to_string(&map)?),
                    Some(None) => None,
                    None => old_headers_json,
                };
                let next_auth_mode = match input.auth_mode {
                    Some(opt) => opt,
                    None => old_auth_mode.as_deref().and_then(AuthMode::parse),
                };
                let next_dialect = match input.dialect_override {
                    Some(opt) => opt,
                    None => old_dialect.as_deref().and_then(|s| {
                        StoredProviderDialect::parse(s).to_llm_dialect()
                    }),
                };
                let next_replay = input
                    .reasoning_replay_mode
                    .or_else(|| ReasoningReplayMode::parse(&old_replay))
                    .unwrap_or_default();
                let next_temp = input
                    .temperature_policy
                    .or_else(|| TemperaturePolicy::parse(&old_temp))
                    .unwrap_or_default();
                let next_out_field = input
                    .output_token_field
                    .or_else(|| OutputTokenField::parse(&old_out_field))
                    .unwrap_or_default();
                let next_vision = match input.supports_vision {
                    Some(opt) => opt,
                    None => old_vision.map(|v| v != 0),
                };
                let next_docs = match input.supports_documents {
                    Some(opt) => opt,
                    None => old_docs.map(|v| v != 0),
                };
                let next_reasoning = match input.supports_reasoning {
                    Some(opt) => opt,
                    None => old_reasoning.map(|v| v != 0),
                };
                let next_tool_imgs = match input.supports_tool_role_images {
                    Some(opt) => opt,
                    None => old_tool_imgs.map(|v| v != 0),
                };
                let next_enabled = input.enabled.unwrap_or(old_enabled != 0);

                tx.execute(
                    "INSERT INTO model_profiles (
                        provider_id, model_id, display_name, override_base_url,
                        override_encrypted_api_key, override_api_key_hint, override_extra_headers_json,
                        auth_mode, dialect_override, reasoning_replay_mode, temperature_policy,
                        output_token_field, supports_vision, supports_documents,
                        supports_reasoning, supports_tool_role_images, enabled, updated_at_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18
                     )
                     ON CONFLICT(provider_id, model_id) DO UPDATE SET
                        display_name = excluded.display_name,
                        override_base_url = excluded.override_base_url,
                        override_encrypted_api_key = excluded.override_encrypted_api_key,
                        override_api_key_hint = excluded.override_api_key_hint,
                        override_extra_headers_json = excluded.override_extra_headers_json,
                        auth_mode = excluded.auth_mode,
                        dialect_override = excluded.dialect_override,
                        reasoning_replay_mode = excluded.reasoning_replay_mode,
                        temperature_policy = excluded.temperature_policy,
                        output_token_field = excluded.output_token_field,
                        supports_vision = excluded.supports_vision,
                        supports_documents = excluded.supports_documents,
                        supports_reasoning = excluded.supports_reasoning,
                        supports_tool_role_images = excluded.supports_tool_role_images,
                        enabled = excluded.enabled,
                        updated_at_ms = excluded.updated_at_ms",
                    params![
                        provider_id,
                        model_id,
                        next_display_name,
                        next_base_url,
                        next_enc_key.as_deref(),
                        next_hint.as_deref(),
                        next_headers_json,
                        next_auth_mode.map(AuthMode::as_str),
                        next_dialect.map(|d| StoredProviderDialect::from(d).as_str()),
                        next_replay.as_str(),
                        next_temp.as_str(),
                        next_out_field.as_str(),
                        next_vision.map(i64::from),
                        next_docs.map(i64::from),
                        next_reasoning.map(i64::from),
                        next_tool_imgs.map(i64::from),
                        i64::from(next_enabled),
                        u64_to_i64(now),
                    ],
                )?;

                let parsed_headers = next_headers_json
                    .as_deref()
                    .map(serde_json::from_str::<BTreeMap<String, String>>)
                    .transpose()?;
                Ok(ModelProfileView {
                    provider_id,
                    model_id,
                    display_name: next_display_name,
                    override_base_url: next_base_url,
                    has_override_api_key: next_enc_key.is_some(),
                    override_api_key_hint: next_hint,
                    override_extra_headers: parsed_headers,
                    auth_mode: next_auth_mode,
                    dialect_override: next_dialect,
                    reasoning_replay_mode: next_replay,
                    temperature_policy: next_temp,
                    output_token_field: next_out_field,
                    supports_vision: next_vision,
                    supports_documents: next_docs,
                    supports_reasoning: next_reasoning,
                    supports_tool_role_images: next_tool_imgs,
                    enabled: next_enabled,
                    updated_at_ms: now,
                })
            })
            .await
    }

    pub async fn get_model_profile(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> StorageResult<Option<ModelProfileView>> {
        let pid = provider_id.to_string();
        let mid = model_id.to_string();
        self.db
            .read_interactive(move |conn| {
                conn.query_row(
                    &format!(
                        "SELECT {MODEL_PROFILE_COLUMNS} FROM model_profiles
                         WHERE provider_id = ?1 AND model_id = ?2"
                    ),
                    params![pid, mid],
                    row_to_model_profile_view_sql,
                )
                .optional()?
                .transpose()
            })
            .await
    }

    pub async fn list_model_profiles(
        &self,
        provider_id: &str,
    ) -> StorageResult<Vec<ModelProfileView>> {
        let pid = provider_id.to_string();
        self.db
            .read_interactive(move |conn| load_model_profiles_for_provider(conn, &pid))
            .await
    }

    /// Decrypts a model profile's override API key via DPAPI for internal runtime HTTP clients ONLY.
    pub async fn resolve_model_profile_api_key(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> StorageResult<Option<String>> {
        let pid = provider_id.to_string();
        let mid = model_id.to_string();
        let blob: Option<Option<Vec<u8>>> = self
            .db
            .read_interactive(move |conn| {
                conn.query_row(
                    "SELECT override_encrypted_api_key FROM model_profiles
                     WHERE provider_id = ?1 AND model_id = ?2",
                    params![pid, mid],
                    |row| row.get(0),
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await?;
        match blob.flatten() {
            Some(cipher) => Ok(Some(self.secrets.unprotect_str(&cipher)?)),
            None => Ok(None),
        }
    }

    pub async fn delete_model_profile(
        &self,
        provider_id: &str,
        model_id: &str,
    ) -> StorageResult<bool> {
        let pid = provider_id.to_string();
        let mid = model_id.to_string();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "DELETE FROM model_profiles WHERE provider_id = ?1 AND model_id = ?2",
                    params![pid, mid],
                )?;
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
        let role = input.role.trim().to_string();
        validate_output_limit(&role, input.max_output_tokens)?;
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
            let role = input.role.trim().to_string();
            validate_output_limit(&role, input.max_output_tokens)?;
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
        let now = now_epoch_ms();
        let add_to_library = meta.add_to_library;
        let meta_val = if add_to_library {
            let mut obj = match meta.metadata {
                Value::Object(map) => map,
                _ => serde_json::Map::new(),
            };
            obj.insert("in_library".to_string(), Value::Bool(true));
            obj.insert("library_added_at_ms".to_string(), Value::from(now));
            Value::Object(obj)
        } else {
            meta.metadata
        };
        let meta_json = serde_json::to_string(&meta_val)?;

        self.db
            .write_tx(move |tx| {
                tx.execute(
                    "INSERT INTO artifacts (
                        artifact_id, sha256, byte_len, kind, mime_type, original_name,
                        width, height, vision_caption, perceptual_hash, metadata_json,
                        created_at_ms, last_accessed_at_ms
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
                     ON CONFLICT(artifact_id) DO UPDATE SET
                        original_name = COALESCE(artifacts.original_name, excluded.original_name),
                        width = COALESCE(artifacts.width, excluded.width),
                        height = COALESCE(artifacts.height, excluded.height),
                        vision_caption = COALESCE(artifacts.vision_caption, excluded.vision_caption),
                        perceptual_hash = COALESCE(artifacts.perceptual_hash, excluded.perceptual_hash),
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

                if add_to_library {
                    let display_name = meta
                        .original_name
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(&artifact_id);
                    super::library::upsert_library_entry_tx(
                        tx,
                        super::library::UpsertLibraryEntryTxInput {
                            storage_mode: crate::models::LibraryStorageMode::ManagedBlob,
                            artifact_id: Some(&artifact_id),
                            external_ref_id: None,
                            display_name,
                            mime_type: &mime_type,
                            byte_len,
                            project_id: meta.project_id.as_deref(),
                            source_chat_id: meta.source_chat_id.as_deref(),
                            source_node_id: meta.source_node_id.as_deref(),
                            source_work_id: meta.source_work_id.as_deref(),
                            source_volume_guid: meta.source_volume_guid.as_deref(),
                            source_file_id_128: meta.source_file_id_128.as_deref(),
                            source_path_norm: meta.source_path_norm.as_deref(),
                            metadata_json: &meta_json,
                            now_ms: now,
                        },
                    )?;
                }

                tx.query_row(
                    &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"),
                    params![artifact_id],
                    row_to_artifact_meta_sql,
                )
                .map_err(StorageError::from)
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
                    &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"),
                    params![id],
                    row_to_artifact_meta_sql,
                )
                .optional()
                .map_err(StorageError::from)
            })
            .await
    }

    /// Lists user-visible library artifacts with keyset cursor pagination on
    /// `(COALESCE(library_added_at_ms, created_at_ms) DESC, artifact_id DESC)`.
    pub async fn list_library_artifacts(
        &self,
        query: ArtifactLibraryQuery,
    ) -> StorageResult<ArtifactLibraryPage> {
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
            .map(escape_like_pattern);
        let category = query.category.unwrap_or_default();
        let include_archived = query.include_archived;
        let only_archived = query.only_archived;
        let cursor = match (query.before_ts_ms, query.before_id) {
            (Some(ts), Some(id)) if !id.trim().is_empty() => Some((u64_to_i64(ts), id)),
            _ => None,
        };

        self.db
            .read_interactive(move |conn| {
                use rusqlite::types::Value as SqlValue;
                let mut sql = format!(
                    "SELECT {ARTIFACT_COLUMNS_ALIASED}, {LIBRARY_SORT_TS_EXPR} AS sort_ts_ms
                     FROM artifacts a
                     WHERE (
                         a.kind = 'upload'
                         OR (a.kind = 'image' AND COALESCE(
                             CASE WHEN json_valid(a.metadata_json) THEN
                                 CASE WHEN json_type(a.metadata_json) = 'object'
                                      THEN json_extract(a.metadata_json, '$.source')
                                      ELSE NULL
                                 END
                             ELSE NULL END,
                             ''
                         ) <> 'tool_runtime')
                         OR (
                             CASE WHEN json_valid(a.metadata_json) THEN
                                 CASE WHEN json_type(a.metadata_json) = 'object'
                                      THEN json_extract(a.metadata_json, '$.in_library') = 1
                                      ELSE 0
                                 END
                             ELSE 0 END
                         )
                     )
                     AND a.kind NOT IN ('imported_reasoning_archive', 'raw_tool_output')"
                );
                let mut bind: Vec<SqlValue> = Vec::new();
                match category {
                    ArtifactCategory::All => {}
                    ArtifactCategory::Image => sql.push_str(" AND a.mime_type LIKE 'image/%'"),
                    ArtifactCategory::Document => {
                        sql.push_str(" AND a.mime_type NOT LIKE 'image/%'")
                    }
                }
                if only_archived {
                    sql.push_str(" AND a.archived = 1");
                } else if !include_archived {
                    sql.push_str(" AND a.archived = 0");
                }
                if let Some(pattern) = search {
                    let idx = bind.len() + 1;
                    sql.push_str(&format!(
                        " AND (LOWER(COALESCE(a.original_name, '')) LIKE ?{idx} ESCAPE '\\'
                               OR LOWER(COALESCE(a.vision_caption, '')) LIKE ?{idx} ESCAPE '\\'
                               OR LOWER(a.mime_type) LIKE ?{idx} ESCAPE '\\')"
                    ));
                    bind.push(SqlValue::Text(pattern));
                }
                if let Some((before_ts, before_id)) = cursor {
                    let ts_idx = bind.len() + 1;
                    let id_idx = ts_idx + 1;
                    sql.push_str(&format!(
                        " AND ({LIBRARY_SORT_TS_EXPR} < ?{ts_idx}
                               OR ({LIBRARY_SORT_TS_EXPR} = ?{ts_idx} AND a.artifact_id < ?{id_idx}))"
                    ));
                    bind.push(SqlValue::Integer(before_ts));
                    bind.push(SqlValue::Text(before_id));
                }
                let limit_idx = bind.len() + 1;
                sql.push_str(&format!(
                    " ORDER BY sort_ts_ms DESC, a.artifact_id DESC LIMIT ?{limit_idx}"
                ));
                bind.push(SqlValue::Integer(i64::try_from(limit + 1).unwrap_or(201)));

                let mut stmt = conn.prepare(&sql)?;
                let mut rows = stmt.query(rusqlite::params_from_iter(bind))?;
                let mut out: Vec<(ArtifactMetadata, u64)> = Vec::with_capacity(limit + 1);
                while let Some(row) = rows.next()? {
                    let meta = row_to_artifact_meta_sql(row)?;
                    let sort_ts = i64_to_u64(row.get(18)?);
                    out.push((meta, sort_ts));
                }
                let has_more = out.len() > limit;
                if has_more {
                    out.truncate(limit);
                }
                let (next_before_ts_ms, next_before_id) = if has_more {
                    match out.last() {
                        Some((last, sort_ts)) => (Some(*sort_ts), Some(last.artifact_id.clone())),
                        None => (None, None),
                    }
                } else {
                    (None, None)
                };
                Ok(ArtifactLibraryPage {
                    items: out.into_iter().map(|(m, _)| m).collect(),
                    next_before_ts_ms,
                    next_before_id,
                })
            })
            .await
    }

    pub async fn update_artifact_meta(
        &self,
        artifact_id: &str,
        patch: UpdateArtifactRequest,
    ) -> StorageResult<ArtifactMetadata> {
        let next_name = match patch.original_name {
            Some(raw) => {
                let cleaned: String = raw.chars().filter(|c| !c.is_control()).collect();
                let trimmed = cleaned.trim().to_owned();
                if trimmed.is_empty() {
                    return Err(StorageError::InvalidArgument(
                        "artifact original_name cannot be empty".to_string(),
                    ));
                }
                Some(trimmed)
            }
            None => None,
        };
        let next_archived = patch.archived.map(i64::from);
        let id = artifact_id.to_string();
        let now = now_epoch_ms();
        self.db
            .write_tx(move |tx| {
                let changed = tx.execute(
                    "UPDATE artifacts
                     SET original_name = COALESCE(?2, original_name),
                         archived = COALESCE(?3, archived),
                         last_accessed_at_ms = ?4
                     WHERE artifact_id = ?1",
                    params![id, next_name, next_archived, u64_to_i64(now)],
                )?;
                if changed == 0 {
                    return Err(StorageError::NotFound {
                        entity: "artifact",
                        id,
                    });
                }
                tx.query_row(
                    &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"),
                    params![id],
                    row_to_artifact_meta_sql,
                )
                .map_err(StorageError::from)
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
                    &format!("SELECT {ARTIFACT_COLUMNS} FROM artifacts WHERE artifact_id = ?1"),
                    params![id],
                    row_to_artifact_meta_sql,
                )
                .map_err(StorageError::from)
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
                "SELECT {ARTIFACT_COLUMNS_ALIASED}, MIN(n.id), n.chat_id
                 {ELIGIBLE_DREAM_IMAGES}
                 GROUP BY a.artifact_id ORDER BY a.created_at_ms, a.artifact_id LIMIT ?1"
            );
                let mut stmt = conn.prepare_cached(&sql)?;
                let mut rows = stmt.query([limit])?;
                let mut images = Vec::new();
                while let Some(row) = rows.next()? {
                    images.push(DreamImage {
                        image: row_to_artifact_meta_sql(row)?,
                        node_id: row.get(18)?,
                        chat_id: row.get(19)?,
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

const MODEL_PROFILE_COLUMNS: &str = "provider_id, model_id, display_name, override_base_url,
    (override_encrypted_api_key IS NOT NULL) AS has_override_api_key,
    override_api_key_hint, override_extra_headers_json, auth_mode, dialect_override,
    reasoning_replay_mode, temperature_policy, output_token_field,
    supports_vision, supports_documents, supports_reasoning, supports_tool_role_images,
    enabled, updated_at_ms";

fn row_to_model_profile_view(row: &Row<'_>) -> StorageResult<ModelProfileView> {
    let headers_json: Option<String> = row.get(6)?;
    let auth_str: Option<String> = row.get(7)?;
    let dialect_str: Option<String> = row.get(8)?;
    let replay_str: String = row.get(9)?;
    let temp_str: String = row.get(10)?;
    let out_field_str: String = row.get(11)?;
    let vision: Option<i64> = row.get(12)?;
    let docs: Option<i64> = row.get(13)?;
    let reasoning: Option<i64> = row.get(14)?;
    let tool_imgs: Option<i64> = row.get(15)?;
    let headers = headers_json
        .as_deref()
        .map(serde_json::from_str::<BTreeMap<String, String>>)
        .transpose()?;
    Ok(ModelProfileView {
        provider_id: row.get(0)?,
        model_id: row.get(1)?,
        display_name: row.get(2)?,
        override_base_url: row.get(3)?,
        has_override_api_key: row.get::<_, i64>(4)? != 0,
        override_api_key_hint: row.get(5)?,
        override_extra_headers: headers,
        auth_mode: auth_str.as_deref().and_then(AuthMode::parse),
        dialect_override: dialect_str
            .as_deref()
            .and_then(|s| StoredProviderDialect::parse(s).to_llm_dialect()),
        reasoning_replay_mode: ReasoningReplayMode::parse(&replay_str).unwrap_or_default(),
        temperature_policy: TemperaturePolicy::parse(&temp_str).unwrap_or_default(),
        output_token_field: OutputTokenField::parse(&out_field_str).unwrap_or_default(),
        supports_vision: vision.map(|v| v != 0),
        supports_documents: docs.map(|v| v != 0),
        supports_reasoning: reasoning.map(|v| v != 0),
        supports_tool_role_images: tool_imgs.map(|v| v != 0),
        enabled: row.get::<_, i64>(16)? != 0,
        updated_at_ms: i64_to_u64(row.get(17)?),
    })
}

fn row_to_model_profile_view_sql(
    row: &Row<'_>,
) -> rusqlite::Result<StorageResult<ModelProfileView>> {
    Ok(row_to_model_profile_view(row))
}

fn load_model_profiles_for_provider(
    conn: &rusqlite::Connection,
    provider_id: &str,
) -> StorageResult<Vec<ModelProfileView>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MODEL_PROFILE_COLUMNS} FROM model_profiles
         WHERE provider_id = ?1 ORDER BY model_id ASC"
    ))?;
    let mut rows = stmt.query(params![provider_id])?;
    let mut out = Vec::new();
    while let Some(row) = rows.next()? {
        out.push(row_to_model_profile_view(row)?);
    }
    Ok(out)
}

fn load_all_model_profiles(
    conn: &rusqlite::Connection,
) -> StorageResult<BTreeMap<String, Vec<ModelProfileView>>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {MODEL_PROFILE_COLUMNS} FROM model_profiles
         ORDER BY provider_id ASC, model_id ASC"
    ))?;
    let mut rows = stmt.query([])?;
    let mut out: BTreeMap<String, Vec<ModelProfileView>> = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let view = row_to_model_profile_view(row)?;
        out.entry(view.provider_id.clone()).or_default().push(view);
    }
    Ok(out)
}

fn row_to_provider_view(row: &Row<'_>) -> StorageResult<ModelProviderView> {
    let kind_str: String = row.get(2)?;
    let kind = ModelProviderKind::parse(&kind_str).unwrap_or(ModelProviderKind::Llm);
    let dialect_str: String = row.get(3)?;
    let models_json: String = row.get(6)?;
    let extra_headers_json: String = row.get(12)?;
    let search_config_json: String = row.get(13)?;
    let auth_mode_str: String = row.get(17)?;

    Ok(ModelProviderView {
        id: row.get(0)?,
        name: row.get(1)?,
        kind,
        dialect: StoredProviderDialect::parse(&dialect_str),
        auth_mode: AuthMode::parse(&auth_mode_str).unwrap_or_default(),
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
        model_profiles: Vec::new(),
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

const ARTIFACT_COLUMNS: &str = "artifact_id, sha256, byte_len, kind, mime_type, original_name,
    width, height, vision_caption, perceptual_hash, metadata_json,
    created_at_ms, last_accessed_at_ms,
    project_id, source_chat_id, source_node_id, archived, external_source";

const ARTIFACT_COLUMNS_ALIASED: &str = "a.artifact_id, a.sha256, a.byte_len, a.kind, a.mime_type, a.original_name,
    a.width, a.height, a.vision_caption, a.perceptual_hash, a.metadata_json,
    a.created_at_ms, a.last_accessed_at_ms,
    a.project_id, a.source_chat_id, a.source_node_id, a.archived, a.external_source";

const LIBRARY_SORT_TS_EXPR: &str = "COALESCE(
    CASE WHEN json_valid(a.metadata_json) THEN
        CASE WHEN json_type(a.metadata_json) = 'object' THEN
            CASE
                WHEN json_type(a.metadata_json, '$.library_added_at_ms') IN ('integer', 'real')
                     AND typeof(json_extract(a.metadata_json, '$.library_added_at_ms')) = 'integer'
                     AND json_extract(a.metadata_json, '$.library_added_at_ms') >= 0
                    THEN json_extract(a.metadata_json, '$.library_added_at_ms')
                WHEN json_type(a.metadata_json, '$.library_added_at_ms') IN ('integer', 'real')
                     AND typeof(json_extract(a.metadata_json, '$.library_added_at_ms')) = 'real'
                     AND json_extract(a.metadata_json, '$.library_added_at_ms') >= 0
                     AND json_extract(a.metadata_json, '$.library_added_at_ms') <= 9007199254740991
                    THEN CAST(json_extract(a.metadata_json, '$.library_added_at_ms') AS INTEGER)
                ELSE NULL
            END
        ELSE NULL END
    ELSE NULL END,
    a.created_at_ms
)";

fn escape_like_pattern(raw: &str) -> String {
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

fn row_to_artifact_meta_sql(row: &Row<'_>) -> rusqlite::Result<ArtifactMetadata> {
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
    let project_id: Option<String> = row.get(13)?;
    let source_chat_id: Option<String> = row.get(14)?;
    let source_node_id: Option<String> = row.get(15)?;
    let archived = row.get::<_, i64>(16)? != 0;
    let external_source: Option<String> = row.get(17)?;

    let metadata = match serde_json::from_str(&meta_json) {
        Ok(value) => value,
        Err(err) => {
            tracing::warn!(
                artifact_id = %artifact_id,
                error = %err,
                "invalid artifacts.metadata_json; falling back to empty object"
            );
            Value::Object(serde_json::Map::new())
        }
    };

    Ok(ArtifactMetadata {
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
        project_id,
        source_chat_id,
        source_node_id,
        archived,
        external_source,
        metadata,
        created_at_ms,
        last_accessed_at_ms,
    })
}
