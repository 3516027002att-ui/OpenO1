-- A deleted project sets works.project_id to NULL. Preserve whether a
-- workspace depended on that project, even for a user-chosen directory.
-- Older rows cannot distinguish an override from a former project root.
ALTER TABLE works ADD COLUMN workspace_origin TEXT
    CHECK (workspace_origin IS NULL OR workspace_origin IN (
        'bound_local_dir', 'managed_sandbox', 'project_override',
        'project_scratch', 'override', 'scratch', 'legacy_project'
    ));

-- Preserve known project ownership without guessing the original path source.
UPDATE works SET workspace_origin = 'legacy_project' WHERE project_id IS NOT NULL;
