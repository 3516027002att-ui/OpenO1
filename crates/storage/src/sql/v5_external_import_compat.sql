-- External import compatibility (e.g. OpenAI ChatGPT export).
-- Live `chat_nodes.reasoning_text` stays strictly live-only and unused.
-- Imported historical reasoning is stored as immutable ArtifactStore blobs
-- referenced from `chat_nodes.metadata_json.imported_reasoning`.

ALTER TABLE chats ADD COLUMN external_source TEXT;
ALTER TABLE chats ADD COLUMN external_id TEXT;
ALTER TABLE chats ADD COLUMN do_not_remember INTEGER NOT NULL DEFAULT 0 CHECK (do_not_remember IN (0, 1));
ALTER TABLE chats ADD COLUMN starred INTEGER NOT NULL DEFAULT 0 CHECK (starred IN (0, 1));
ALTER TABLE chats ADD COLUMN metadata_json TEXT NOT NULL DEFAULT '{}';
CREATE UNIQUE INDEX idx_chats_external_ref
    ON chats(external_source, external_id)
    WHERE external_source IS NOT NULL AND external_id IS NOT NULL;

ALTER TABLE chat_nodes ADD COLUMN external_id TEXT;
CREATE INDEX idx_chat_nodes_external_id
    ON chat_nodes(chat_id, external_id)
    WHERE external_id IS NOT NULL;

ALTER TABLE projects ADD COLUMN external_source TEXT;
ALTER TABLE projects ADD COLUMN external_id TEXT;
CREATE UNIQUE INDEX idx_projects_external_ref
    ON projects(external_source, external_id)
    WHERE external_source IS NOT NULL AND external_id IS NOT NULL;

ALTER TABLE artifacts ADD COLUMN external_source TEXT;
ALTER TABLE artifacts ADD COLUMN external_id TEXT;
ALTER TABLE artifacts ADD COLUMN project_id TEXT REFERENCES projects(id) ON DELETE SET NULL;
ALTER TABLE artifacts ADD COLUMN source_chat_id TEXT REFERENCES chats(id) ON DELETE SET NULL;
ALTER TABLE artifacts ADD COLUMN source_node_id TEXT REFERENCES chat_nodes(id) ON DELETE SET NULL;
ALTER TABLE artifacts ADD COLUMN archived INTEGER NOT NULL DEFAULT 0 CHECK (archived IN (0, 1));
CREATE INDEX idx_artifacts_external_ref
    ON artifacts(external_source, external_id)
    WHERE external_source IS NOT NULL AND external_id IS NOT NULL;
CREATE INDEX idx_artifacts_project
    ON artifacts(project_id, archived, created_at_ms DESC)
    WHERE project_id IS NOT NULL;
