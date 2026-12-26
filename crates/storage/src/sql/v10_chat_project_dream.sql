-- Chat projects have an independent Dream cursor. A personal digest never
-- consumes a project source, and deleting a memory never rewinds its cursor.
CREATE TABLE chat_project_dream_progress (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL REFERENCES chat_nodes(id) ON DELETE CASCADE,
    created_at_ms INTEGER NOT NULL,
    seq INTEGER NOT NULL,
    byte_offset INTEGER NOT NULL DEFAULT 0 CHECK (byte_offset >= 0),
    complete INTEGER NOT NULL DEFAULT 0 CHECK (complete IN (0, 1)),
    PRIMARY KEY (node_id, project_id)
) WITHOUT ROWID;
CREATE INDEX idx_chat_project_dream_pending
    ON chat_project_dream_progress(project_id, created_at_ms, seq, node_id)
    WHERE complete = 0;
CREATE INDEX idx_chat_project_dream_project ON chat_project_dream_progress(project_id);

CREATE TABLE chat_project_memories (
    id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    content TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE INDEX idx_chat_project_memories_recent
    ON chat_project_memories(project_id, created_at_ms DESC, id);
CREATE TABLE chat_project_memory_sources (
    memory_id TEXT NOT NULL REFERENCES chat_project_memories(id) ON DELETE CASCADE,
    node_id TEXT NOT NULL REFERENCES chat_nodes(id) ON DELETE CASCADE,
    PRIMARY KEY (memory_id, node_id)
) WITHOUT ROWID;
CREATE INDEX idx_chat_project_memory_source ON chat_project_memory_sources(node_id);

-- Removing any cited node invalidates the entire inference, even when other
-- citations survive. Reversible branch and permission changes use the live
-- source view instead, so an undo does not duplicate the digest.
CREATE TRIGGER chat_project_memory_forget_node BEFORE DELETE ON chat_nodes
BEGIN
    DELETE FROM chat_project_memories WHERE id IN (
        SELECT memory_id FROM chat_project_memory_sources WHERE node_id = OLD.id
    );
END;

CREATE VIEW chat_project_dream_sources AS
SELECT c.project_id, n.id AS node_id, n.rowid AS node_rowid, n.chat_id, n.role,
       n.created_at_ms, n.seq, n.content_text, n.dream_state
FROM chat_nodes n
JOIN chats c ON c.id = n.chat_id
JOIN projects p ON p.id = c.project_id
WHERE p.project_kind = 'chat' AND c.temporary = 0 AND c.do_not_remember = 0
  AND n.dream_state IN ('pending', 'digested')
  AND n.branch_role = 'active' AND n.visibility = 'visible'
  AND n.role IN ('user', 'assistant') AND n.content_text <> '';

-- Seed only IDs and ordering keys. The existing Dream scheduler, global
-- opt-in, per-chat withdrawal and cancellation checks govern inference.
INSERT INTO chat_project_dream_progress(project_id, node_id, created_at_ms, seq)
SELECT project_id, node_id, created_at_ms, seq FROM chat_project_dream_sources;

CREATE TRIGGER chat_project_dream_append AFTER INSERT ON chat_nodes
WHEN NEW.role IN ('user', 'assistant') AND NEW.dream_state <> 'skipped'
BEGIN
    INSERT OR IGNORE INTO chat_project_dream_progress(project_id, node_id, created_at_ms, seq)
    SELECT project_id, node_id, created_at_ms, seq FROM chat_project_dream_sources
    WHERE node_id = NEW.id;
END;

CREATE TRIGGER chat_project_dream_restore
AFTER UPDATE OF branch_role, visibility, dream_state ON chat_nodes
WHEN NEW.branch_role = 'active' AND NEW.visibility = 'visible' AND NEW.dream_state <> 'skipped'
 AND (OLD.branch_role <> 'active' OR OLD.visibility <> 'visible' OR OLD.dream_state = 'skipped')
BEGIN
    INSERT OR IGNORE INTO chat_project_dream_progress(project_id, node_id, created_at_ms, seq)
    SELECT project_id, node_id, created_at_ms, seq FROM chat_project_dream_sources
    WHERE node_id = NEW.id;
END;

CREATE TRIGGER chat_project_dream_attach
AFTER UPDATE OF project_id, temporary, do_not_remember ON chats
WHEN NEW.project_id IS NOT NULL AND NEW.temporary = 0 AND NEW.do_not_remember = 0
 AND (OLD.project_id IS NOT NEW.project_id OR OLD.temporary <> 0 OR OLD.do_not_remember <> 0)
BEGIN
    INSERT OR IGNORE INTO chat_project_dream_progress(project_id, node_id, created_at_ms, seq)
    SELECT project_id, node_id, created_at_ms, seq FROM chat_project_dream_sources
    WHERE chat_id = NEW.id;
END;
