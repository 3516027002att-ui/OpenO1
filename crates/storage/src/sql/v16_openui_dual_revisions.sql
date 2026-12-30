-- v16: Split OpenUI document revision into independent `source_revision` and
-- `state_revision` counters so high-frequency `$state` updates never cause Edit Mode
-- `source_text` CAS conflicts. Legacy `revision` remains as the monotonic total version.

ALTER TABLE openui_documents ADD COLUMN source_revision INTEGER NOT NULL DEFAULT 1;
ALTER TABLE openui_documents ADD COLUMN state_revision INTEGER NOT NULL DEFAULT 1;

UPDATE openui_documents
SET source_revision = revision,
    state_revision = revision;
