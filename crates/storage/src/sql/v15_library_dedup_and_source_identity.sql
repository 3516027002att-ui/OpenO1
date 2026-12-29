-- v15: Library entry latest-only deduplication ("仅保留最新"), local normalized
-- source identity persistence ("直接存本机SQLite"), bump-on-reupload ordering
-- ("顶到最新"), and one-time `source_chat_id` / `source_node_id` backfill from
-- non-temporary `chat_nodes.attachments_json`.
--
-- Immutable SHA-256 `artifacts` CAS rows and historical `chat_nodes` references
-- are strictly preserved so older conversation attachments never break.
-- Temporary chats automatically run this migration on their private in-memory
-- SQLite connection (`repo/chats/temporary.rs`).

ALTER TABLE library_entries ADD COLUMN source_volume_guid TEXT;
ALTER TABLE library_entries ADD COLUMN source_file_id_128 TEXT;
ALTER TABLE library_entries ADD COLUMN source_path_norm TEXT;

-- Backfill normalized source identity on existing external_ref entries.
UPDATE library_entries
SET source_volume_guid = (
        SELECT NULLIF(TRIM(x.volume_guid_path), '')
        FROM external_file_refs x
        WHERE x.id = library_entries.external_ref_id
    ),
    source_file_id_128 = (
        SELECT LOWER(NULLIF(TRIM(x.file_id_128), ''))
        FROM external_file_refs x
        WHERE x.id = library_entries.external_ref_id AND x.file_id_128 IS NOT NULL
    ),
    source_path_norm = (
        SELECT CASE
            WHEN length(p.norm) > 3 AND p.norm LIKE '%\' THEN RTRIM(p.norm, '\')
            ELSE p.norm
        END
        FROM (
            SELECT LOWER(REPLACE(
                CASE
                    WHEN TRIM(x.canonical_path) LIKE '\\?\UNC\%' THEN '\\' || substr(TRIM(x.canonical_path), 9)
                    WHEN TRIM(x.canonical_path) LIKE '\\?\%' THEN substr(TRIM(x.canonical_path), 5)
                    ELSE TRIM(x.canonical_path)
                END,
                '/',
                '\'
            )) AS norm
            FROM external_file_refs x
            WHERE x.id = library_entries.external_ref_id
        ) p
        WHERE p.norm <> ''
    )
WHERE external_ref_id IS NOT NULL;

CREATE INDEX idx_library_entries_source_fid
    ON library_entries(source_volume_guid, source_file_id_128)
    WHERE source_volume_guid IS NOT NULL AND source_file_id_128 IS NOT NULL;
CREATE INDEX idx_library_entries_source_path
    ON library_entries(source_path_norm)
    WHERE source_path_norm IS NOT NULL;
CREATE INDEX idx_library_entries_project_name
    ON library_entries(COALESCE(project_id, ''), LOWER(TRIM(display_name)));
CREATE INDEX idx_library_entries_updated_order
    ON library_entries(archived, updated_at_ms DESC, id DESC);

-- One-time backfill of `source_chat_id` and `source_node_id` from durable
-- (non-temporary) chat node attachments for pre-v15 entries uploaded before
-- the chat existed.
UPDATE library_entries
SET source_chat_id = (
        SELECT n.chat_id
        FROM chat_nodes n
        JOIN chats c ON c.id = n.chat_id AND c.temporary = 0
        CROSS JOIN json_each(CASE WHEN json_valid(n.attachments_json) THEN n.attachments_json ELSE '[]' END) item
        WHERE n.attachments_json <> '[]'
          AND (
              (library_entries.artifact_id IS NOT NULL
               AND (json_extract(item.value, '$.artifact_id') = library_entries.artifact_id
                    OR json_extract(item.value, '$.fallback_artifact_id') = library_entries.artifact_id))
              OR (library_entries.external_ref_id IS NOT NULL
                  AND (json_extract(item.value, '$.artifact_id') = library_entries.external_ref_id
                       OR json_extract(item.value, '$.external_ref_id') = library_entries.external_ref_id))
          )
        ORDER BY n.created_at_ms ASC, n.id ASC
        LIMIT 1
    ),
    source_node_id = COALESCE(source_node_id, (
        SELECT n.id
        FROM chat_nodes n
        JOIN chats c ON c.id = n.chat_id AND c.temporary = 0
        CROSS JOIN json_each(CASE WHEN json_valid(n.attachments_json) THEN n.attachments_json ELSE '[]' END) item
        WHERE n.attachments_json <> '[]'
          AND (
              (library_entries.artifact_id IS NOT NULL
               AND (json_extract(item.value, '$.artifact_id') = library_entries.artifact_id
                    OR json_extract(item.value, '$.fallback_artifact_id') = library_entries.artifact_id))
              OR (library_entries.external_ref_id IS NOT NULL
                  AND (json_extract(item.value, '$.artifact_id') = library_entries.external_ref_id
                       OR json_extract(item.value, '$.external_ref_id') = library_entries.external_ref_id))
          )
        ORDER BY n.created_at_ms ASC, n.id ASC
        LIMIT 1
    ))
WHERE source_chat_id IS NULL
  AND EXISTS (
      SELECT 1
      FROM chat_nodes n
      JOIN chats c ON c.id = n.chat_id AND c.temporary = 0
      CROSS JOIN json_each(CASE WHEN json_valid(n.attachments_json) THEN n.attachments_json ELSE '[]' END) item
      WHERE n.attachments_json <> '[]'
        AND (
            (library_entries.artifact_id IS NOT NULL
             AND (json_extract(item.value, '$.artifact_id') = library_entries.artifact_id
                  OR json_extract(item.value, '$.fallback_artifact_id') = library_entries.artifact_id))
            OR (library_entries.external_ref_id IS NOT NULL
                AND (json_extract(item.value, '$.artifact_id') = library_entries.external_ref_id
                     OR json_extract(item.value, '$.external_ref_id') = library_entries.external_ref_id))
        )
  );

-- Deduplicate `library_entries` keeping only the latest row by
-- (updated_at_ms DESC, created_at_ms DESC, id DESC):
-- 1. Strong key: (source_volume_guid, source_file_id_128)
DELETE FROM library_entries
WHERE id IN (
    SELECT id FROM (
        SELECT id,
               ROW_NUMBER() OVER (
                   PARTITION BY source_volume_guid, source_file_id_128
                   ORDER BY updated_at_ms DESC, created_at_ms DESC, id DESC
               ) AS rn
        FROM library_entries
        WHERE source_volume_guid IS NOT NULL AND source_file_id_128 IS NOT NULL
    )
    WHERE rn > 1
);

-- 2. Strong key: normalized local path (handles atomic save changing FileId)
DELETE FROM library_entries
WHERE id IN (
    SELECT id FROM (
        SELECT id,
               ROW_NUMBER() OVER (
                   PARTITION BY source_path_norm
                   ORDER BY updated_at_ms DESC, created_at_ms DESC, id DESC
               ) AS rn
        FROM library_entries
        WHERE source_path_norm IS NOT NULL
    )
    WHERE rn > 1
);

-- 3. Weak fallback key for pathless/historical entries only:
--    (project_id, base_mime, lower(trim(display_name)))
DELETE FROM library_entries
WHERE id IN (
    SELECT id FROM (
        SELECT id,
               ROW_NUMBER() OVER (
                   PARTITION BY
                       COALESCE(project_id, ''),
                       LOWER(TRIM(
                           CASE
                               WHEN instr(mime_type, ';') > 0
                                   THEN substr(mime_type, 1, instr(mime_type, ';') - 1)
                               ELSE mime_type
                           END
                       )),
                       LOWER(TRIM(display_name))
                   ORDER BY updated_at_ms DESC, created_at_ms DESC, id DESC
               ) AS rn
        FROM library_entries
        WHERE source_volume_guid IS NULL
          AND source_file_id_128 IS NULL
          AND source_path_norm IS NULL
    )
    WHERE rn > 1
);

-- Remove stale `artifact_refs` rows owned by deduplicated library entries.
DELETE FROM artifact_refs
WHERE owner_kind IN ('library_entry', 'library_fallback')
  AND NOT EXISTS (
      SELECT 1 FROM library_entries e WHERE e.id = artifact_refs.owner_id
  );
