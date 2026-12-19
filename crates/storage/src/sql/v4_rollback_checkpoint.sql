-- Existing rollback history cannot prove which checkpoint was reviewed.
-- Leave it unbound. A Work's checkpoint sequence pins its immutable payload hash.
ALTER TABLE work_file_changes ADD COLUMN rollback_checkpoint_seq INTEGER
    CHECK (rollback_checkpoint_seq IS NULL OR (rolled_back = 1 AND rollback_checkpoint_seq >= 0));
CREATE UNIQUE INDEX idx_work_rollback_checkpoint
    ON work_file_changes(work_id, rollback_checkpoint_seq, rel_path)
    WHERE rollback_checkpoint_seq IS NOT NULL;
