-- OpenO1 Local-first Sovereign Storage Schema (v1)

-- ---------------------------------------------------------------------------
-- 1. Settings, Model Providers (DPAPI-protected keys) & Model Bindings
-- ---------------------------------------------------------------------------

CREATE TABLE settings (
    key TEXT PRIMARY KEY,
    value_json TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
) WITHOUT ROWID;

CREATE TABLE model_providers (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    kind TEXT NOT NULL DEFAULT 'llm' CHECK (kind IN ('llm', 'image_gen', 'search')),
    dialect TEXT NOT NULL DEFAULT 'open_ai_compatible',
    base_url TEXT NOT NULL,
    default_model TEXT NOT NULL DEFAULT '',
    models_json TEXT NOT NULL DEFAULT '[]',
    supports_vision INTEGER NOT NULL DEFAULT 0 CHECK (supports_vision IN (0, 1)),
    supports_reasoning INTEGER NOT NULL DEFAULT 0 CHECK (supports_reasoning IN (0, 1)),
    supports_tools INTEGER NOT NULL DEFAULT 1 CHECK (supports_tools IN (0, 1)),
    encrypted_api_key BLOB,
    api_key_hint TEXT,
    extra_headers_json TEXT NOT NULL DEFAULT '{}',
    search_config_json TEXT NOT NULL DEFAULT '{}',
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_model_providers_kind_enabled ON model_providers(kind, enabled, created_at_ms ASC);

CREATE TABLE model_bindings (
    role TEXT PRIMARY KEY,
    provider_id TEXT NOT NULL REFERENCES model_providers(id) ON DELETE RESTRICT,
    model_id TEXT NOT NULL,
    reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('low', 'medium', 'high')),
    temperature_bps INTEGER CHECK (temperature_bps IS NULL OR (temperature_bps >= 0 AND temperature_bps <= 20000)),
    max_output_tokens INTEGER CHECK (max_output_tokens IS NULL OR max_output_tokens > 0),
    updated_at_ms INTEGER NOT NULL
) WITHOUT ROWID;

-- ---------------------------------------------------------------------------
-- 2. Global Sharded SHA-256 Artifact Metadata Index
-- ---------------------------------------------------------------------------

CREATE TABLE artifacts (
    artifact_id TEXT PRIMARY KEY,
    sha256 TEXT NOT NULL UNIQUE,
    byte_len INTEGER NOT NULL,
    kind TEXT NOT NULL,
    mime_type TEXT NOT NULL DEFAULT 'application/octet-stream',
    original_name TEXT,
    width INTEGER,
    height INTEGER,
    vision_caption TEXT,
    perceptual_hash TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    last_accessed_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_artifacts_kind_created ON artifacts(kind, created_at_ms DESC);
CREATE INDEX idx_artifacts_phash ON artifacts(perceptual_hash) WHERE perceptual_hash IS NOT NULL;

-- ---------------------------------------------------------------------------
-- 3. L1 Projects & Isolated Project Memories (Work-only domain)
-- ---------------------------------------------------------------------------

CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL DEFAULT '',
    workspace_mode TEXT NOT NULL CHECK (workspace_mode IN ('bound_local_dir', 'managed_sandbox', 'none')),
    workspace_path TEXT,
    permission_tier TEXT NOT NULL DEFAULT 'restricted' CHECK (permission_tier IN ('read_only', 'restricted', 'full_access')),
    capability_policy_json TEXT NOT NULL DEFAULT '{}',
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_projects_order ON projects(archived, pinned DESC, updated_at_ms DESC);

CREATE TABLE project_memories (
    id TEXT PRIMARY KEY,
    chain_id TEXT NOT NULL,
    previous_version_id TEXT REFERENCES project_memories(id) ON DELETE RESTRICT,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    category TEXT NOT NULL DEFAULT 'architecture',
    title TEXT NOT NULL DEFAULT '',
    content TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'superseded', 'deleted')),
    version INTEGER NOT NULL DEFAULT 1,
    user_locked INTEGER NOT NULL DEFAULT 0 CHECK (user_locked IN (0, 1)),
    source_work_id TEXT,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_project_memories_project_status ON project_memories(project_id, status, updated_at_ms DESC);
CREATE INDEX idx_project_memories_chain ON project_memories(chain_id, version DESC);

-- ---------------------------------------------------------------------------
-- 4. L2 Chats & Tree-Structured Chat Nodes (Edit / Branch / Revert / Dream)
-- ---------------------------------------------------------------------------

CREATE TABLE chats (
    id TEXT PRIMARY KEY,
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    title TEXT NOT NULL DEFAULT 'New Chat',
    title_locked INTEGER NOT NULL DEFAULT 0 CHECK (title_locked IN (0, 1)),
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    active_branch_id TEXT NOT NULL,
    active_leaf_node_id TEXT,
    memory_snapshot_version INTEGER NOT NULL DEFAULT 0,
    memory_snapshot_json TEXT,
    reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('low', 'medium', 'high')),
    execution_tier TEXT NOT NULL DEFAULT 'standard' CHECK (execution_tier IN ('standard', 'boost', 'deep_research')),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    last_message_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_chats_project_order ON chats(project_id, archived, pinned DESC, last_message_at_ms DESC);
CREATE INDEX idx_chats_recent ON chats(archived, pinned DESC, last_message_at_ms DESC);

CREATE TABLE chat_nodes (
    id TEXT PRIMARY KEY,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    parent_id TEXT REFERENCES chat_nodes(id) ON DELETE RESTRICT,
    branch_id TEXT NOT NULL,
    branch_role TEXT NOT NULL DEFAULT 'active' CHECK (branch_role IN ('active', 'superseded')),
    visibility TEXT NOT NULL DEFAULT 'visible' CHECK (visibility IN ('visible', 'reverted')),
    revert_group_id TEXT,
    dream_state TEXT NOT NULL DEFAULT 'pending' CHECK (dream_state IN ('pending', 'digested', 'skipped')),
    depth INTEGER NOT NULL DEFAULT 0,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system', 'tool')),
    content_text TEXT NOT NULL DEFAULT '',
    preview_text TEXT NOT NULL DEFAULT '',
    reasoning_text TEXT,
    attachments_json TEXT NOT NULL DEFAULT '[]',
    annotations_json TEXT NOT NULL DEFAULT '[]',
    reactions_json TEXT NOT NULL DEFAULT '[]',
    tool_calls_json TEXT NOT NULL DEFAULT '[]',
    usage_json TEXT,
    metadata_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_chat_nodes_chat_seq ON chat_nodes(chat_id, seq);
CREATE INDEX idx_chat_nodes_chat_branch_vis ON chat_nodes(chat_id, branch_id, visibility, depth, seq);
CREATE INDEX idx_chat_nodes_parent ON chat_nodes(parent_id) WHERE parent_id IS NOT NULL;
CREATE INDEX idx_chat_nodes_revert_group ON chat_nodes(chat_id, revert_group_id) WHERE revert_group_id IS NOT NULL;
CREATE INDEX idx_chat_nodes_dream_pending ON chat_nodes(dream_state, branch_role, visibility, created_at_ms ASC)
    WHERE dream_state = 'pending' AND branch_role = 'active' AND visibility = 'visible';

-- ---------------------------------------------------------------------------
-- 5. Dual-Track 5-Layer Personal Memories, Mesh, Thinking Threads & Dream
-- ---------------------------------------------------------------------------

CREATE TABLE memories (
    id TEXT PRIMARY KEY,
    chain_id TEXT NOT NULL,
    previous_version_id TEXT REFERENCES memories(id) ON DELETE RESTRICT,
    track TEXT NOT NULL CHECK (track IN ('active', 'passive')),
    layer TEXT NOT NULL CHECK (
        (track = 'active' AND layer IN ('L-A1', 'L-A2')) OR
        (track = 'passive' AND layer IN ('L-P1', 'L-P2', 'L-P3'))
    ),
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'superseded', 'deleted')),
    version INTEGER NOT NULL DEFAULT 1,
    user_locked INTEGER NOT NULL DEFAULT 0 CHECK (user_locked IN (0, 1)),
    anchor_handle TEXT NOT NULL,
    title TEXT NOT NULL DEFAULT '',
    summary_text TEXT NOT NULL,
    detail_text TEXT NOT NULL DEFAULT '',
    tags_json TEXT NOT NULL DEFAULT '[]',
    source_chat_id TEXT,
    source_node_range TEXT,
    confidence_bps INTEGER NOT NULL DEFAULT 10000 CHECK (confidence_bps >= 0 AND confidence_bps <= 10000),
    salience_bps INTEGER NOT NULL DEFAULT 10000 CHECK (salience_bps >= 0 AND salience_bps <= 10000),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    last_confirmed_at_ms INTEGER NOT NULL
);
-- Strict append-only ordering for Zone-1 Prefix-Cache stability (PRD §4.2).
CREATE INDEX idx_memories_active_layer_order ON memories(status, layer, created_at_ms ASC, id ASC);
CREATE UNIQUE INDEX idx_memories_active_anchor ON memories(anchor_handle) WHERE status = 'active';
CREATE INDEX idx_memories_chain ON memories(chain_id, version DESC);
CREATE INDEX idx_memories_source_chat ON memories(source_chat_id) WHERE source_chat_id IS NOT NULL;

CREATE TABLE memory_mesh_edges (
    id TEXT PRIMARY KEY,
    from_kind TEXT NOT NULL CHECK (from_kind IN ('chat_node', 'memory', 'thinking_thread', 'chat')),
    from_id TEXT NOT NULL,
    to_kind TEXT NOT NULL CHECK (to_kind IN ('chat_node', 'memory', 'thinking_thread', 'chat')),
    to_id TEXT NOT NULL,
    relation_type TEXT NOT NULL,
    rationale TEXT NOT NULL,
    weight_bps INTEGER NOT NULL DEFAULT 5000 CHECK (weight_bps >= 0 AND weight_bps <= 10000),
    created_by TEXT NOT NULL DEFAULT 'dream',
    created_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_mesh_unique_edge ON memory_mesh_edges(from_kind, from_id, to_kind, to_id, relation_type);
CREATE INDEX idx_mesh_from ON memory_mesh_edges(from_kind, from_id);
CREATE INDEX idx_mesh_to ON memory_mesh_edges(to_kind, to_id);

CREATE TABLE thinking_threads (
    id TEXT PRIMARY KEY,
    topic TEXT NOT NULL,
    slug TEXT NOT NULL UNIQUE,
    summary_line TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'merged', 'archived')),
    merged_into_thread_id TEXT REFERENCES thinking_threads(id) ON DELETE SET NULL,
    version INTEGER NOT NULL DEFAULT 1,
    user_locked INTEGER NOT NULL DEFAULT 0 CHECK (user_locked IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_thinking_threads_status ON thinking_threads(status, updated_at_ms DESC);

CREATE TABLE thinking_thread_entries (
    id TEXT PRIMARY KEY,
    thread_id TEXT NOT NULL REFERENCES thinking_threads(id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    occurred_at_ms INTEGER NOT NULL,
    viewpoint_delta TEXT NOT NULL,
    source_chat_id TEXT,
    source_node_id TEXT,
    anchor_ref TEXT,
    created_at_ms INTEGER NOT NULL
);
CREATE UNIQUE INDEX idx_thinking_entries_thread_seq ON thinking_thread_entries(thread_id, seq);

-- Singleton Dream configuration seeded with PRD §4.3 B1 defaults.
CREATE TABLE dream_config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0, 1)),
    idle_auto_enabled INTEGER NOT NULL DEFAULT 1 CHECK (idle_auto_enabled IN (0, 1)),
    idle_minutes INTEGER NOT NULL DEFAULT 10,
    min_pending_turns INTEGER NOT NULL DEFAULT 4,
    nightly_window_enabled INTEGER NOT NULL DEFAULT 1 CHECK (nightly_window_enabled IN (0, 1)),
    nightly_start_hour INTEGER NOT NULL DEFAULT 2 CHECK (nightly_start_hour >= 0 AND nightly_start_hour <= 23),
    nightly_end_hour INTEGER NOT NULL DEFAULT 5 CHECK (nightly_end_hour >= 0 AND nightly_end_hour <= 23),
    daily_token_budget INTEGER NOT NULL DEFAULT 100000,
    image_captioning_enabled INTEGER NOT NULL DEFAULT 1 CHECK (image_captioning_enabled IN (0, 1)),
    updated_at_ms INTEGER NOT NULL
);
INSERT INTO dream_config (
    id, enabled, idle_auto_enabled, idle_minutes, min_pending_turns,
    nightly_window_enabled, nightly_start_hour, nightly_end_hour,
    daily_token_budget, image_captioning_enabled, updated_at_ms
) VALUES (1, 1, 1, 10, 4, 1, 2, 5, 100000, 1, 0);

CREATE TABLE dream_runs (
    id TEXT PRIMARY KEY,
    trigger_kind TEXT NOT NULL CHECK (trigger_kind IN ('idle', 'nightly', 'manual')),
    status TEXT NOT NULL CHECK (status IN ('running', 'completed', 'cancelled', 'failed', 'budget_capped')),
    started_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER,
    nodes_digested INTEGER NOT NULL DEFAULT 0,
    memories_created INTEGER NOT NULL DEFAULT 0,
    memories_updated INTEGER NOT NULL DEFAULT 0,
    edges_created INTEGER NOT NULL DEFAULT 0,
    threads_updated INTEGER NOT NULL DEFAULT 0,
    titles_updated INTEGER NOT NULL DEFAULT 0,
    images_captioned INTEGER NOT NULL DEFAULT 0,
    tokens_used INTEGER NOT NULL DEFAULT 0,
    changes_json TEXT NOT NULL DEFAULT '[]',
    error_message TEXT
);
CREATE INDEX idx_dream_runs_started ON dream_runs(started_at_ms DESC);
CREATE INDEX idx_dream_runs_running ON dream_runs(status) WHERE status = 'running';

-- ---------------------------------------------------------------------------
-- 6. Works (T0), Work File Change Ledger (CAS Rollback), Notifications,
--    Durable Event Log & Rehydratable Approvals
-- ---------------------------------------------------------------------------

CREATE TABLE works (
    id TEXT PRIMARY KEY,
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    parent_chat_id TEXT REFERENCES chats(id) ON DELETE SET NULL,
    parent_node_id TEXT REFERENCES chat_nodes(id) ON DELETE SET NULL,
    title TEXT NOT NULL DEFAULT '',
    prompt TEXT NOT NULL,
    execution_tier TEXT NOT NULL DEFAULT 'standard' CHECK (execution_tier IN ('standard', 'boost', 'deep_research')),
    reasoning_effort TEXT CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('low', 'medium', 'high')),
    budget_mode_json TEXT NOT NULL,
    status TEXT NOT NULL CHECK (status IN (
        'queued', 'running', 'paused', 'waiting_approval',
        'completed', 'failed', 'cancelled', 'interrupted_resumable'
    )),
    phase TEXT NOT NULL DEFAULT 'intake',
    callback_policy TEXT NOT NULL DEFAULT 'report_on_complete'
        CHECK (callback_policy IN ('report_on_complete', 'report_on_milestone', 'silent_inbox')),
    workdir TEXT,
    workspace_fingerprint TEXT,
    checkpoint_seq INTEGER NOT NULL DEFAULT 0,
    checkpoint_artifact_id TEXT,
    checkpoint_path TEXT,
    checkpoint_sha256 TEXT,
    usage_json TEXT NOT NULL DEFAULT '{}',
    summary TEXT,
    result_json TEXT,
    error_message TEXT,
    pinned INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0, 1)),
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    finished_at_ms INTEGER
);
CREATE INDEX idx_works_project_status ON works(project_id, status, updated_at_ms DESC);
CREATE INDEX idx_works_parent_chat ON works(parent_chat_id, created_at_ms DESC) WHERE parent_chat_id IS NOT NULL;
CREATE INDEX idx_works_parent_node ON works(parent_node_id) WHERE parent_node_id IS NOT NULL;
CREATE INDEX idx_works_inflight ON works(status) WHERE status IN ('queued', 'running', 'paused', 'waiting_approval');

CREATE TABLE work_file_changes (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL REFERENCES works(id) ON DELETE CASCADE,
    step_seq INTEGER NOT NULL,
    rel_path TEXT NOT NULL,
    change_kind TEXT NOT NULL CHECK (change_kind IN ('created', 'modified', 'deleted', 'renamed')),
    before_artifact_id TEXT,
    before_sha256 TEXT,
    after_artifact_id TEXT,
    after_sha256 TEXT,
    rolled_back INTEGER NOT NULL DEFAULT 0 CHECK (rolled_back IN (0, 1)),
    rolled_back_at_ms INTEGER,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_work_file_changes_work ON work_file_changes(work_id, step_seq ASC);
CREATE INDEX idx_work_file_changes_work_path ON work_file_changes(work_id, rel_path, step_seq DESC);

CREATE TABLE work_notifications (
    id TEXT PRIMARY KEY,
    work_id TEXT NOT NULL REFERENCES works(id) ON DELETE CASCADE,
    chat_id TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
    batch_id TEXT,
    kind TEXT NOT NULL CHECK (kind IN ('completed', 'milestone', 'blocked', 'failed', 'cancelled')),
    status TEXT NOT NULL DEFAULT 'unread' CHECK (status IN ('unread', 'delivered', 'acknowledged', 'dismissed')),
    summary TEXT NOT NULL,
    payload_json TEXT NOT NULL DEFAULT '{}',
    created_at_ms INTEGER NOT NULL,
    delivered_at_ms INTEGER
);
CREATE INDEX idx_work_notifications_chat_status ON work_notifications(chat_id, status, created_at_ms ASC);
CREATE INDEX idx_work_notifications_work ON work_notifications(work_id, created_at_ms DESC);

CREATE TABLE event_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    scope_kind TEXT NOT NULL,
    scope_id TEXT NOT NULL DEFAULT '',
    project_id TEXT,
    chat_id TEXT,
    work_id TEXT,
    worker_id TEXT,
    event_type TEXT NOT NULL,
    payload_json TEXT NOT NULL
);
CREATE INDEX idx_event_log_scope ON event_log(scope_kind, scope_id, seq ASC);
CREATE INDEX idx_event_log_project ON event_log(project_id, seq ASC) WHERE project_id IS NOT NULL;
CREATE INDEX idx_event_log_chat ON event_log(chat_id, seq ASC) WHERE chat_id IS NOT NULL;
CREATE INDEX idx_event_log_work ON event_log(work_id, seq ASC) WHERE work_id IS NOT NULL;

CREATE TABLE approvals (
    approval_id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    scope_id TEXT NOT NULL,
    work_id TEXT,
    chat_id TEXT,
    call_id TEXT NOT NULL,
    capability TEXT,
    tool_name TEXT NOT NULL,
    reason TEXT NOT NULL,
    summary TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'approved', 'approved_for_session', 'denied', 'aborted', 'expired')),
    resolved_by TEXT,
    created_at_ms INTEGER NOT NULL,
    resolved_at_ms INTEGER
);
CREATE INDEX idx_approvals_status_seq ON approvals(status, seq ASC);

-- ---------------------------------------------------------------------------
-- 7. Single Hybrid CJK + Code FTS5 Table + O(log N) RowID Map
-- ---------------------------------------------------------------------------

CREATE VIRTUAL TABLE search_fts USING fts5(
    entity_kind UNINDEXED,
    entity_id UNINDEXED,
    scope_id UNINDEXED,
    layer UNINDEXED,
    title_norm,
    body_norm,
    tokenize = 'unicode61 tokenchars ''_'''
);

CREATE TABLE search_fts_map (
    entity_kind TEXT NOT NULL,
    entity_id TEXT NOT NULL,
    fts_rowid INTEGER NOT NULL,
    PRIMARY KEY (entity_kind, entity_id)
) WITHOUT ROWID;
