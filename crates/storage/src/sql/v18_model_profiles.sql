-- OpenO1 Schema v18: Per-provider auth_mode + per-model overrides (model_profiles)

ALTER TABLE model_providers ADD COLUMN auth_mode TEXT NOT NULL DEFAULT 'bearer'
    CHECK (auth_mode IN ('bearer', 'x_api_key', 'api_key_header', 'query_param', 'none'));

CREATE TABLE model_profiles (
    provider_id TEXT NOT NULL REFERENCES model_providers(id) ON DELETE CASCADE,
    model_id TEXT NOT NULL,
    display_name TEXT,
    override_base_url TEXT,
    override_encrypted_api_key BLOB,
    override_api_key_hint TEXT,
    override_extra_headers_json TEXT,
    auth_mode TEXT CHECK (auth_mode IS NULL OR auth_mode IN ('bearer', 'x_api_key', 'api_key_header', 'query_param', 'none')),
    dialect_override TEXT CHECK (dialect_override IS NULL OR dialect_override IN ('open_ai_compatible', 'deep_seek', 'open_ai_responses')),
    reasoning_replay_mode TEXT NOT NULL DEFAULT 'auto' CHECK (reasoning_replay_mode IN ('auto', 'omit', 'active', 'tool_history')),
    temperature_policy TEXT NOT NULL DEFAULT 'auto' CHECK (temperature_policy IN ('auto', 'always', 'never', 'when_off', 'when_off_or_default')),
    output_token_field TEXT NOT NULL DEFAULT 'auto' CHECK (output_token_field IN ('auto', 'max_tokens', 'max_completion_tokens', 'max_output_tokens')),
    supports_vision INTEGER CHECK (supports_vision IS NULL OR supports_vision IN (0, 1)),
    supports_documents INTEGER CHECK (supports_documents IS NULL OR supports_documents IN (0, 1)),
    supports_reasoning INTEGER CHECK (supports_reasoning IS NULL OR supports_reasoning IN (0, 1)),
    supports_tool_role_images INTEGER CHECK (supports_tool_role_images IS NULL OR supports_tool_role_images IN (0, 1)),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    updated_at_ms INTEGER NOT NULL,
    PRIMARY KEY (provider_id, model_id)
) WITHOUT ROWID;
