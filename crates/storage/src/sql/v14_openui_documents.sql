-- v14: Dual-track OpenUI Lang document storage + atomic `artifact_refs` rebuild
-- adding `'openui_document'` so persistent Canvas documents can retain `art_*`
-- references independently of individual `chat_nodes`.
--
-- Temporary chats automatically run this migration on their private in-memory
-- SQLite connection (`repo/chats/temporary.rs`), preserving strict isolation.

CREATE TABLE openui_documents (
    doc_id TEXT PRIMARY KEY,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN ('chat_node', 'chat_canvas', 'work')),
    chat_id TEXT,
    branch_id TEXT,
    node_id TEXT,
    work_id TEXT,
    title TEXT NOT NULL DEFAULT '',
    surface TEXT NOT NULL DEFAULT 'inline' CHECK (surface IN ('inline', 'canvas')),
    library_id TEXT NOT NULL DEFAULT 'openo1-core',
    library_version TEXT NOT NULL DEFAULT '1.0.0',
    source_text TEXT NOT NULL DEFAULT '',
    state_json TEXT NOT NULL DEFAULT '{}',
    saved_queries_json TEXT NOT NULL DEFAULT '{}',
    revision INTEGER NOT NULL DEFAULT 1,
    archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1)),
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);

CREATE INDEX idx_openui_documents_chat_branch
    ON openui_documents(chat_id, branch_id) WHERE chat_id IS NOT NULL;
CREATE INDEX idx_openui_documents_node
    ON openui_documents(node_id) WHERE node_id IS NOT NULL;
CREATE INDEX idx_openui_documents_work
    ON openui_documents(work_id) WHERE work_id IS NOT NULL;

-- Atomically rebuild `artifact_refs` (WITHOUT ROWID leaf table) to extend its
-- CHECK constraint with `'openui_document'`. `migrations.rs` disables
-- `PRAGMA foreign_keys` before starting this transaction and re-enables it after.
CREATE TABLE artifact_refs_v14 (
    artifact_id TEXT NOT NULL REFERENCES artifacts(artifact_id) ON DELETE CASCADE,
    owner_kind TEXT NOT NULL CHECK (owner_kind IN (
        'library_entry', 'library_fallback', 'chat_node',
        'work_attachment', 'work_injection', 'work_file_change',
        'imported_reasoning_archive', 'composer_draft',
        'work_checkpoint', 'manual_pin', 'openui_document'
    )),
    owner_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    PRIMARY KEY (artifact_id, owner_kind, owner_id)
) WITHOUT ROWID;

INSERT INTO artifact_refs_v14 (artifact_id, owner_kind, owner_id, created_at_ms)
SELECT artifact_id, owner_kind, owner_id, created_at_ms FROM artifact_refs;

DROP TABLE artifact_refs;
ALTER TABLE artifact_refs_v14 RENAME TO artifact_refs;

CREATE INDEX idx_artifact_refs_owner ON artifact_refs(owner_kind, owner_id);
