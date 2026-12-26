-- A reporting destination belongs to Chat. The execution directory belongs
-- to Work. Keep the original dispatch scope even when a chat is later moved.
ALTER TABLE projects ADD COLUMN project_kind TEXT NOT NULL DEFAULT 'chat'
    CHECK (project_kind IN ('chat','work'));
ALTER TABLE projects ADD COLUMN instructions TEXT NOT NULL DEFAULT '';
ALTER TABLE chats ADD COLUMN temporary INTEGER NOT NULL DEFAULT 0
    CHECK (temporary IN (0,1) AND (temporary = 0 OR (do_not_remember = 1 AND project_id IS NULL)));
ALTER TABLE chats ADD COLUMN reference_memory INTEGER NOT NULL DEFAULT 1 CHECK (reference_memory IN (0,1));
ALTER TABLE works ADD COLUMN parent_project_id TEXT;
UPDATE works SET parent_project_id = project_id WHERE parent_chat_id IS NOT NULL;

-- Keep local Work IDs stable (managed directories use the ID as a path).
-- Imported ChatGPT project IDs must remain stable across repeated imports.
UPDATE projects AS p SET project_kind = 'work'
WHERE workspace_mode <> 'none'
   OR EXISTS (SELECT 1 FROM works WHERE project_id = p.id)
   OR EXISTS (SELECT 1 FROM project_memories WHERE project_id = p.id);

CREATE TEMP TABLE project_split (old_id TEXT PRIMARY KEY, chat_id TEXT NOT NULL, work_id TEXT NOT NULL);
INSERT INTO project_split
SELECT id,
    CASE WHEN external_source IS NOT NULL THEN id ELSE 'proj_' || lower(hex(randomblob(16))) END,
    CASE WHEN external_source IS NOT NULL THEN 'proj_' || lower(hex(randomblob(16))) ELSE id END
FROM projects AS p WHERE project_kind = 'work'
    AND (external_source IS NOT NULL OR EXISTS (SELECT 1 FROM chats WHERE project_id = p.id));

INSERT INTO projects (id, project_kind, name, description, workspace_mode,
    workspace_path, permission_tier, capability_policy_json, pinned, archived, created_at_ms, updated_at_ms)
SELECT s.work_id, 'work', p.name, p.description, p.workspace_mode,
    p.workspace_path, p.permission_tier, p.capability_policy_json, p.pinned, p.archived, p.created_at_ms, p.updated_at_ms
FROM project_split s JOIN projects p ON p.id = s.old_id WHERE s.work_id <> s.old_id;
INSERT INTO projects (id, project_kind, name, description, workspace_mode,
    pinned, archived, created_at_ms, updated_at_ms)
SELECT s.chat_id, 'chat', p.name, p.description, 'none',
    p.pinned, p.archived, p.created_at_ms, p.updated_at_ms
FROM project_split s JOIN projects p ON p.id = s.old_id WHERE s.chat_id <> s.old_id;

UPDATE works SET project_id = s.work_id FROM project_split s
    WHERE project_id = s.old_id AND s.work_id <> s.old_id;
UPDATE project_memories SET project_id = s.work_id FROM project_split s
    WHERE project_id = s.old_id AND s.work_id <> s.old_id;
UPDATE works SET parent_project_id = s.chat_id FROM project_split s
    WHERE parent_project_id = s.old_id AND s.chat_id <> s.old_id;
UPDATE chats SET project_id = s.chat_id FROM project_split s
    WHERE project_id = s.old_id AND s.chat_id <> s.old_id;
UPDATE artifacts SET project_id = s.chat_id FROM project_split s
    WHERE project_id = s.old_id AND s.chat_id <> s.old_id AND source_chat_id IS NOT NULL;
UPDATE projects SET project_kind = 'chat', workspace_mode = 'none', workspace_path = NULL,
    permission_tier = 'restricted', capability_policy_json = '{}'
    WHERE id IN (SELECT old_id FROM project_split WHERE old_id = chat_id);
DROP TABLE project_split;

CREATE INDEX idx_chats_tree ON chats(project_id, archived, pinned DESC, last_message_at_ms DESC, id DESC)
    WHERE temporary = 0;
CREATE INDEX idx_chats_temporary ON chats(id) WHERE temporary = 1;
CREATE INDEX idx_works_tree ON works(project_id, archived, pinned DESC, updated_at_ms DESC, id DESC);
