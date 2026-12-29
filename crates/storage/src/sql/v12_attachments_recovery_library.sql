-- OpenO1 Schema v12: Option A (<= 1 MiB managed_blob / > 1 MiB external_ref),
-- durable composer drafts, crash-recoverable chat turns, atomic work attachments,
-- 3-state work injections, external file refs with FileId locator state machine,
-- many-to-one library entries, and reference-counted artifact GC ledger.

-- ---------------------------------------------------------------------------
-- 1. External Local File References (Windows FileId-first 4-layer locator)
-- ---------------------------------------------------------------------------

CREATE TABLE external_file_refs (
    id TEXT PRIMARY KEY,
    canonical_path TEXT NOT NULL,
    display_name TEXT NOT NULL,
    mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    volume_guid_path TEXT,
    file_id_128 TEXT,
    byte_len INTEGER NOT NULL CHECK (byte_len >= 0),
    mtime_ns INTEGER,
    partial_hash TEXT,
    content_sha256 TEXT,
    status TEXT NOT NULL DEFAULT 'ok' CHECK (status IN (
        'ok', 'relocated', 'modified', 'modified_by_agent',
        'missing', 'in_recycle_bin', 'offline_volume', 'cloud_placeholder'
    )),
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    last_verified_at_ms INTEGER,
    last_error TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE UNIQUE INDEX idx_external_file_refs_identity
    ON external_file_refs(volume_guid_path, file_id_128, byte_len, mtime_ns)
    WHERE volume_guid_path IS NOT NULL AND file_id_128 IS NOT NULL AND mtime_ns IS NOT NULL;
CREATE INDEX idx_external_file_refs_vol_id
    ON external_file_refs(volume_guid_path, file_id_128)
    WHERE volume_guid_path IS NOT NULL AND file_id_128 IS NOT NULL;
CREATE INDEX idx_external_file_refs_path ON external_file_refs(canonical_path);
CREATE INDEX idx_external_file_refs_status ON external_file_refs(status, updated_at_ms DESC);

-- ---------------------------------------------------------------------------
-- 2. Many-to-One Library Entries (decoupled from immutable SHA-256 CAS rows)
-- ---------------------------------------------------------------------------

CREATE TABLE library_entries (
    id TEXT PRIMARY KEY,
    storage_mode TEXT NOT NULL CHECK (storage_mode IN ('managed_blob', 'external_ref')),
    artifact_id TEXT REFERENCES artifacts(artifact_id) ON DELETE RESTRICT,
    external_ref_id TEXT REFERENCES external_file_refs(id) ON DELETE SET NULL,
    fallback_artifact_id TEXT REFERENCES artifacts(artifact_id) ON DELETE RESTRICT,
    display_name TEXT NOT NULL,
    mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    byte_len INTEGER NOT NULL DEFAULT 0 CHECK (byte_len >= 0),
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    source_chat_id TEXT REFERENCES chats(id) ON DELETE SET NULL,
    source_node_id TEXT REFERENCES chat_nodes(id) ON DELETE SET NULL,
    source_work_id TEXT REFERENCES works(id) ON DELETE SET NULL,
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    CHECK (artifact_id IS NOT NULL OR external_ref_id IS NOT NULL OR fallback_artifact_id IS NOT NULL)
);

CREATE INDEX idx_library_entries_order ON library_entries(archived, created_at_ms DESC, id DESC);
CREATE INDEX idx_library_entries_artifact ON library_entries(artifact_id) WHERE artifact_id IS NOT NULL;
CREATE INDEX idx_library_entries_external_ref ON library_entries(external_ref_id) WHERE external_ref_id IS NOT NULL;
CREATE INDEX idx_library_entries_fallback ON library_entries(fallback_artifact_id) WHERE fallback_artifact_id IS NOT NULL;
CREATE UNIQUE INDEX idx_library_entries_backfill_artifact
    ON library_entries(artifact_id)
    WHERE storage_mode = 'managed_blob' AND external_ref_id IS NULL AND artifact_id IS NOT NULL;

-- Backfill existing user-visible library artifacts idempotently.
INSERT OR IGNORE INTO library_entries (
    id, storage_mode, artifact_id, external_ref_id, fallback_artifact_id,
    display_name, mime_type, byte_len, project_id, source_chat_id, source_node_id,
    archived, metadata_json, created_at_ms, updated_at_ms
)
SELECT
    'lib_' || substr(a.sha256, 1, 24),
    'managed_blob',
    a.artifact_id,
    NULL,
    NULL,
    COALESCE(NULLIF(TRIM(a.original_name), ''), a.artifact_id),
    a.mime_type,
    a.byte_len,
    a.project_id,
    a.source_chat_id,
    a.source_node_id,
    a.archived,
    a.metadata_json,
    COALESCE(
        CASE WHEN json_valid(a.metadata_json) AND json_type(a.metadata_json) = 'object'
             AND typeof(json_extract(a.metadata_json, '$.library_added_at_ms')) = 'integer'
             AND json_extract(a.metadata_json, '$.library_added_at_ms') >= 0
            THEN json_extract(a.metadata_json, '$.library_added_at_ms')
            ELSE NULL END,
        a.created_at_ms
    ),
    a.last_accessed_at_ms
FROM artifacts a
WHERE (
    a.kind = 'upload'
    OR (a.kind = 'image' AND COALESCE(
        CASE WHEN json_valid(a.metadata_json) AND json_type(a.metadata_json) = 'object'
             THEN json_extract(a.metadata_json, '$.source')
             ELSE NULL END,
        ''
    ) <> 'tool_runtime')
    OR (
        CASE WHEN json_valid(a.metadata_json) AND json_type(a.metadata_json) = 'object'
             THEN json_extract(a.metadata_json, '$.in_library') = 1
             ELSE 0 END
    )
)
AND a.kind NOT IN ('imported_reasoning_archive', 'raw_tool_output');

-- ---------------------------------------------------------------------------
-- 3. Durable Composer Drafts (never populated by temporary chats)
-- ---------------------------------------------------------------------------

CREATE TABLE composer_drafts (
    draft_key TEXT PRIMARY KEY,
    scope_kind TEXT NOT NULL CHECK (scope_kind IN ('chat', 'new_chat', 'work', 'work_injection')),
    scope_id TEXT NOT NULL DEFAULT '',
    content_text TEXT NOT NULL DEFAULT '',
    attachments_json TEXT NOT NULL DEFAULT '[]',
    annotations_json TEXT NOT NULL DEFAULT '[]',
    reasoning_effort TEXT,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX idx_composer_drafts_scope ON composer_drafts(scope_kind, scope_id);

-- ---------------------------------------------------------------------------
-- 4. Crash-Recoverable Chat Turns (never stores reasoning text)
-- ---------------------------------------------------------------------------

CREATE TABLE chat_turns (
    turn_id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    branch_id TEXT NOT NULL,
    user_node_id TEXT NOT NULL REFERENCES chat_nodes(id) ON DELETE CASCADE,
    assistant_node_id TEXT REFERENCES chat_nodes(id) ON DELETE SET NULL,
    status TEXT NOT NULL CHECK (status IN ('pending', 'streaming', 'completed', 'interrupted', 'failed', 'cancelled')),
    partial_text TEXT NOT NULL DEFAULT '',
    snapshot_codec TEXT NOT NULL DEFAULT 'none' CHECK (snapshot_codec IN ('none', 'zstd')),
    error_message TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);

CREATE INDEX idx_chat_turns_chat_created ON chat_turns(chat_id, created_at_ms DESC);
CREATE INDEX idx_chat_turns_active ON chat_turns(status) WHERE status IN ('pending', 'streaming');

-- ---------------------------------------------------------------------------
-- 5. Atomic Work Attachments & 3-State Work Injections
-- ---------------------------------------------------------------------------

CREATE TABLE work_attachments (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL REFERENCES works(id) ON DELETE CASCADE,
    artifact_id TEXT REFERENCES artifacts(artifact_id) ON DELETE RESTRICT,
    external_ref_id TEXT REFERENCES external_file_refs(id) ON DELETE SET NULL,
    display_name TEXT NOT NULL DEFAULT '',
    mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    byte_len INTEGER NOT NULL DEFAULT 0 CHECK (byte_len >= 0),
    storage_mode TEXT NOT NULL CHECK (storage_mode IN ('managed_blob', 'external_ref')),
    created_at_ms INTEGER NOT NULL,
    CHECK (artifact_id IS NOT NULL OR external_ref_id IS NOT NULL)
);

CREATE INDEX idx_work_attachments_work ON work_attachments(work_id, created_at_ms ASC);
CREATE INDEX idx_work_attachments_artifact ON work_attachments(artifact_id) WHERE artifact_id IS NOT NULL;
CREATE INDEX idx_work_attachments_external_ref ON work_attachments(external_ref_id) WHERE external_ref_id IS NOT NULL;

CREATE TABLE work_injections (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL REFERENCES works(id) ON DELETE CASCADE,
    target_worker_id TEXT,
    message TEXT NOT NULL DEFAULT '',
    artifact_ids_json TEXT NOT NULL DEFAULT '[]',
    external_ref_ids_json TEXT NOT NULL DEFAULT '[]',
    state TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'in_context', 'delivered', 'cancelled')),
    checkpoint_seq INTEGER,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    delivered_at_ms INTEGER
);

CREATE INDEX idx_work_injections_work_state ON work_injections(work_id, state, created_at_ms ASC);

-- ---------------------------------------------------------------------------
-- 6. Reference-Counted Artifact GC Ledger
-- ---------------------------------------------------------------------------

CREATE TABLE artifact_refs (
    artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id) ON DELETE CASCADE,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN (
        'library_entry', 'library_fallback', 'chat_node',
        'work_attachment', 'work_injection', 'work_file_change',
        'imported_reasoning_archive', 'composer_draft',
        'work_checkpoint', 'manual_pin'
    )),
    owner_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (artifact_id, owner_kind, owner_id)
) WITHOUT ROWID;

CREATE INDEX idx_artifact_refs_owner ON artifact_refs(owner_kind, owner_id);
