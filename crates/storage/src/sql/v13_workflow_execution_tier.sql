-- Allow the dedicated `workflow` (Dynamic Workflow) execution tier on both
-- `chats` and `works`. Neither table has an index, trigger, or cross-column
-- CHECK referencing `execution_tier`, so column replacement preserves all
-- existing rows, indexes, and foreign keys in place (matching v6).

ALTER TABLE chats RENAME COLUMN execution_tier TO execution_tier_v12;
ALTER TABLE chats ADD COLUMN execution_tier TEXT NOT NULL DEFAULT 'standard'
    CHECK (execution_tier IN ('standard', 'boost', 'workflow', 'pro'));
UPDATE chats SET execution_tier = execution_tier_v12;
ALTER TABLE chats DROP COLUMN execution_tier_v12;

ALTER TABLE works RENAME COLUMN execution_tier TO execution_tier_v12;
ALTER TABLE works ADD COLUMN execution_tier TEXT NOT NULL DEFAULT 'standard'
    CHECK (execution_tier IN ('standard', 'boost', 'workflow', 'pro'));
UPDATE works SET execution_tier = execution_tier_v12;
ALTER TABLE works DROP COLUMN execution_tier_v12;
