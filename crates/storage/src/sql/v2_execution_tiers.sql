-- Canonicalize product execution tiers.
-- Historical `boost` and `deep_research` rows represented the old deep
-- orchestration path. They are migrated to `pro`; new `boost` writes retain
-- the report-style coordinator/specialist semantics.

PRAGMA foreign_keys = OFF;

CREATE TABLE chats_v2 (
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
    execution_tier TEXT NOT NULL DEFAULT 'standard' CHECK (execution_tier IN ('standard', 'boost', 'pro')),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL,
    last_message_at_ms INTEGER NOT NULL
);

INSERT INTO chats_v2 (
    id, project_id, title, title_locked, pinned, archived, active_branch_id,
    active_leaf_node_id, memory_snapshot_version, memory_snapshot_json,
    reasoning_effort, execution_tier, created_at_ms, updated_at_ms, last_message_at_ms
)
SELECT
    id, project_id, title, title_locked, pinned, archived, active_branch_id,
    active_leaf_node_id, memory_snapshot_version, memory_snapshot_json,
    reasoning_effort,
    CASE WHEN execution_tier IN ('boost', 'deep_research') THEN 'pro' ELSE execution_tier END,
    created_at_ms, updated_at_ms, last_message_at_ms
FROM chats;

DROP TABLE chats;
ALTER TABLE chats_v2 RENAME TO chats;
CREATE INDEX idx_chats_project_order ON chats(project_id, archived, pinned DESC, last_message_at_ms DESC);
CREATE INDEX idx_chats_recent ON chats(archived, pinned DESC, last_message_at_ms DESC);

CREATE TABLE works_v2 (
    id TEXT PRIMARY KEY,
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    parent_chat_id TEXT REFERENCES chats(id) ON DELETE SET NULL,
    parent_node_id TEXT REFERENCES chat_nodes(id) ON DELETE SET NULL,
    title TEXT NOT NULL DEFAULT '',
    prompt TEXT NOT NULL,
    execution_tier TEXT NOT NULL DEFAULT 'standard' CHECK (execution_tier IN ('standard', 'boost', 'pro')),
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

INSERT INTO works_v2 (
    id, project_id, parent_chat_id, parent_node_id, title, prompt, execution_tier,
    reasoning_effort, budget_mode_json, status, phase, callback_policy, workdir,
    workspace_fingerprint, checkpoint_seq, checkpoint_artifact_id, checkpoint_path,
    checkpoint_sha256, usage_json, summary, result_json, error_message, pinned,
    archived, created_at_ms, updated_at_ms, finished_at_ms
)
SELECT
    id, project_id, parent_chat_id, parent_node_id, title, prompt,
    CASE WHEN execution_tier IN ('boost', 'deep_research') THEN 'pro' ELSE execution_tier END,
    reasoning_effort, budget_mode_json, status, phase, callback_policy, workdir,
    workspace_fingerprint, checkpoint_seq, checkpoint_artifact_id, checkpoint_path,
    checkpoint_sha256, usage_json, summary, result_json, error_message, pinned,
    archived, created_at_ms, updated_at_ms, finished_at_ms
FROM works;

DROP TABLE works;
ALTER TABLE works_v2 RENAME TO works;
CREATE INDEX idx_works_project_status ON works(project_id, status, updated_at_ms DESC);
CREATE INDEX idx_works_parent_chat ON works(parent_chat_id, created_at_ms DESC) WHERE parent_chat_id IS NOT NULL;
CREATE INDEX idx_works_parent_node ON works(parent_node_id) WHERE parent_node_id IS NOT NULL;
CREATE INDEX idx_works_inflight ON works(status) WHERE status IN ('queued', 'running', 'paused', 'waiting_approval');

PRAGMA foreign_keys = ON;
