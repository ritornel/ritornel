-- Resident ResolverTask and derived catalog projections:
--   - Add catalog_revision and projected_catalog_revision watermarks to library_meta.
--   - Add derived source_item_facts replacing legacy EAV claim tables.
--   - Add immutability triggers on schema_migration.
--   - Drop legacy SQLite claim, evidence, and proposal tables (layouts and
--     proposals now live in ResolverTask RAM).

ALTER TABLE library_meta ADD COLUMN catalog_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE library_meta ADD COLUMN projected_catalog_revision INTEGER NOT NULL DEFAULT 0;
ALTER TABLE library_command ADD COLUMN catalog_revision INTEGER NOT NULL DEFAULT 0;
-- Legacy pre-0016 writes shared one revision clock and projected inline, so
-- `rev` is a conservative upper-bound fence (`<= library_meta.catalog_revision`)
-- for pre-migration receipts, including legacy non-catalog commands.
UPDATE library_command SET catalog_revision = rev;

UPDATE library_meta
SET catalog_revision = rev,
    projected_catalog_revision = CASE
      WHEN EXISTS (SELECT 1 FROM library_setting WHERE key = 'identity.resolution_pending')
        OR EXISTS (
          SELECT 1 FROM source_item
          WHERE item_kind = 'file' AND current_revision_id IS NOT NULL
        )
      THEN 0
      ELSE rev
    END;

DELETE FROM library_setting
WHERE key IN (
  'identity.resolution_pending',
  'corrections.layout_version',
  'corrections.layouts_pending',
  'corrections.reader_version',
  'corrections.proposer_version'
);

CREATE TABLE source_item_facts (
  revision_id             INTEGER PRIMARY KEY REFERENCES source_item_revision(id),
  extractor_version       INTEGER NOT NULL,
  claims_json             TEXT NOT NULL CHECK (json_valid(claims_json)),
  has_mbid                INTEGER NOT NULL CHECK (has_mbid IN (0, 1)),
  has_original_date_year  INTEGER NOT NULL CHECK (has_original_date_year IN (0, 1)),
  rev                     INTEGER NOT NULL
) STRICT;

INSERT INTO source_item_facts
  (revision_id, extractor_version, claims_json, has_mbid, has_original_date_year, rev)
SELECT
  c.revision_id,
  min(c.extractor_version),
  json_group_array(
    json_object(
      'identifier', json(CASE WHEN c.is_id = 1 THEN 'true' ELSE 'false' END),
      'scope', CASE c.scope
        WHEN 'recording' THEN 'Recording'
        WHEN 'track_appearance' THEN 'TrackAppearance'
        WHEN 'release' THEN 'Release'
        WHEN 'release_group' THEN 'ReleaseGroup'
        WHEN 'artist' THEN 'Artist'
      END,
      'name', c.name,
      'value', c.value,
      'ordinal', c.ordinal,
      'source', CASE c.source_kind
        WHEN 'inferred' THEN 'Inferred'
        ELSE 'FileTags'
      END
    )
  ),
  max(CASE WHEN c.is_id = 1 AND substr(c.name, 1, 3) = 'mb_' THEN 1 ELSE 0 END),
  max(CASE WHEN c.is_id = 0 AND c.name = 'original_date'
            AND length(c.value) >= 4
            AND substr(c.value, 1, 1) IN ('1', '2')
            AND substr(c.value, 2, 1) GLOB '[0-9]'
            AND substr(c.value, 3, 1) GLOB '[0-9]'
            AND substr(c.value, 4, 1) GLOB '[0-9]'
           THEN 1 ELSE 0 END),
  max(c.rev)
FROM (
  SELECT mc.revision_id, mc.extractor_version, 0 AS is_id, mc.scope,
         mc.field AS name, mc.value, mc.ordinal, ms.kind AS source_kind, mc.rev
  FROM metadata_claim mc
  JOIN metadata_source ms ON ms.id = mc.metadata_source_id
  WHERE ms.kind IN ('file_tags', 'inferred')
  UNION ALL
  SELECT ic.revision_id, ic.extractor_version, 1 AS is_id, ic.scope,
         ic.namespace AS name, ic.value, ic.ordinal, ms.kind AS source_kind, ic.rev
  FROM identifier_claim ic
  JOIN metadata_source ms ON ms.id = ic.metadata_source_id
  WHERE ms.kind IN ('file_tags', 'inferred')
) c
GROUP BY c.revision_id;

CREATE TRIGGER schema_migration_no_update
BEFORE UPDATE ON schema_migration
BEGIN
  SELECT RAISE(ABORT, 'schema_migration is immutable');
END;

CREATE TRIGGER schema_migration_no_delete
BEFORE DELETE ON schema_migration
BEGIN
  SELECT RAISE(ABORT, 'schema_migration is immutable');
END;

DROP TABLE proposal_evidence;
DROP TABLE proposal_candidate;
DROP TABLE proposal_item;
DROP TABLE proposal;
DROP TABLE evidence_claim;
DROP TABLE evidence_disc_item;
DROP TABLE evidence_disc;
DROP TABLE metadata_claim;
DROP TABLE identifier_claim;
DROP TABLE metadata_source;
