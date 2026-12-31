ALTER TABLE chats RENAME COLUMN execution_tier TO execution_tier_v16;
ALTER TABLE chats ADD COLUMN execution_tier TEXT NOT NULL DEFAULT 'standard'
    CHECK (execution_tier IN ('standard', 'boost', 'workflow', 'swarm', 'pro'));
UPDATE chats SET execution_tier = execution_tier_v16;
ALTER TABLE chats DROP COLUMN execution_tier_v16;

ALTER TABLE works RENAME COLUMN execution_tier TO execution_tier_v16;
ALTER TABLE works ADD COLUMN execution_tier TEXT NOT NULL DEFAULT 'standard'
    CHECK (execution_tier IN ('standard', 'boost', 'workflow', 'swarm', 'pro'));
UPDATE works SET execution_tier = execution_tier_v16;
ALTER TABLE works DROP COLUMN execution_tier_v16;

CREATE TABLE work_swarm_boards (
    work_id           TEXT PRIMARY KEY NOT NULL REFERENCES works(id) ON DELETE CASCADE,
    revision          INTEGER NOT NULL CHECK (revision > 0),
    head_seq          INTEGER NOT NULL CHECK (head_seq BETWEEN 0 AND 4096),
    previous_head_seq INTEGER NOT NULL CHECK (previous_head_seq BETWEEN 0 AND head_seq),
    state_json        TEXT NOT NULL CHECK (json_valid(state_json))
);

CREATE TABLE work_swarm_posts (
    work_id   TEXT NOT NULL REFERENCES work_swarm_boards(work_id) ON DELETE CASCADE,
    seq       INTEGER NOT NULL CHECK (seq BETWEEN 1 AND 4096),
    post_json TEXT NOT NULL CHECK (json_valid(post_json)),
    PRIMARY KEY (work_id, seq)
) WITHOUT ROWID;

CREATE TRIGGER work_swarm_posts_no_updates BEFORE UPDATE ON work_swarm_posts
BEGIN
    SELECT RAISE(ABORT, 'swarm posts are immutable');
END;

CREATE TRIGGER work_swarm_posts_no_deletes BEFORE DELETE ON work_swarm_posts
WHEN EXISTS (SELECT 1 FROM work_swarm_boards WHERE work_id = OLD.work_id)
BEGIN
    SELECT RAISE(ABORT, 'swarm posts are append-only');
END;
