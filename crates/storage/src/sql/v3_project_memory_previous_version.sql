-- The self-referencing RESTRICT check runs for every cascaded version.
-- Versions at the root of a chain never participate in that lookup.
CREATE INDEX idx_project_memories_previous_version
    ON project_memories(previous_version_id)
    WHERE previous_version_id IS NOT NULL;
