-- NULL means the task predates live permissions. Never grant a new
-- default to an existing task when upgrading or restoring a checkpoint.
ALTER TABLE works ADD COLUMN permission_tier TEXT
    CHECK (permission_tier IN ('read_only','restricted','full_access'));
ALTER TABLE works ADD COLUMN max_permission_tier TEXT
    CHECK (max_permission_tier IN ('read_only','restricted','full_access'));
ALTER TABLE works ADD COLUMN permission_ceiling_json TEXT
    CHECK (permission_ceiling_json IS NULL OR
        (json_valid(permission_ceiling_json)
         AND json_extract(permission_ceiling_json,'$.permission_tier') IS max_permission_tier
         AND max_permission_tier IS NOT NULL AND permission_tier IS NOT NULL
         AND (max_permission_tier = 'full_access' OR permission_tier = 'read_only'
              OR permission_tier = max_permission_tier)));
ALTER TABLE works ADD COLUMN permission_revision INTEGER NOT NULL DEFAULT 0
    CHECK (permission_revision >= 0);
