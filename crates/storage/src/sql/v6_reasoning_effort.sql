-- No key or index depends on these nullable columns. Replace each column in
-- the migration transaction with foreign keys enabled, preserving parent
-- rows, indexes, imported metadata and all child links. NULL still inherits
-- the applicable default; 'none' is an explicit choice.

ALTER TABLE model_bindings RENAME COLUMN reasoning_effort TO reasoning_effort_v5;
ALTER TABLE model_bindings ADD COLUMN reasoning_effort TEXT
    CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'));
UPDATE model_bindings SET reasoning_effort = reasoning_effort_v5 WHERE reasoning_effort_v5 IS NOT NULL;
ALTER TABLE model_bindings DROP COLUMN reasoning_effort_v5;

ALTER TABLE chats RENAME COLUMN reasoning_effort TO reasoning_effort_v5;
ALTER TABLE chats ADD COLUMN reasoning_effort TEXT
    CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'));
UPDATE chats SET reasoning_effort = reasoning_effort_v5 WHERE reasoning_effort_v5 IS NOT NULL;
ALTER TABLE chats DROP COLUMN reasoning_effort_v5;

ALTER TABLE works RENAME COLUMN reasoning_effort TO reasoning_effort_v5;
ALTER TABLE works ADD COLUMN reasoning_effort TEXT
    CHECK (reasoning_effort IS NULL OR reasoning_effort IN ('none', 'minimal', 'low', 'medium', 'high', 'xhigh', 'max'));
UPDATE works SET reasoning_effort = reasoning_effort_v5 WHERE reasoning_effort_v5 IS NOT NULL;
ALTER TABLE works DROP COLUMN reasoning_effort_v5;
