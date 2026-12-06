-- Preserve provider IDs; number roots, then picture folders, in their old ID order.
CREATE TEMP TABLE folder_ids AS
WITH folders(role, old_id) AS (
    SELECT 'root', id FROM library_root UNION ALL SELECT 'pictures', id FROM picture_folder
)
SELECT role, old_id, coalesce((SELECT max(id) FROM source_instance),0)
    + row_number() OVER (ORDER BY role='pictures', old_id) AS id FROM folders;
CREATE UNIQUE INDEX temp.folder_lookup ON folder_ids(role,old_id);

CREATE TEMP VIEW expected_source(id,role,public_uuid,kind,name,server_id,root_id,
                                 manage_tags,manage_layout,created_at_ms,rev) AS
SELECT i.id,'items',i.public_id,i.kind,i.name,NULL,f.id,0,0,i.created_at_ms,i.rev
FROM source_instance i LEFT JOIN folder_ids f ON f.role='root' AND f.old_id=i.root_id
UNION ALL
SELECT f.id,'root',r.public_id,r.kind,r.name,r.server_id,NULL,r.manage_tags,r.manage_layout,
       r.created_at_ms,r.rev FROM library_root r JOIN folder_ids f ON f.role='root' AND f.old_id=r.id
UNION ALL
SELECT f.id,'pictures',p.public_id,'pictures',p.name,p.server_id,NULL,0,0,p.created_at_ms,p.rev
FROM picture_folder p JOIN folder_ids f ON f.role='pictures' AND f.old_id=p.id;

CREATE TEMP VIEW expected_sidecar AS
SELECT r.id,s.source_instance_id,s.rel_path,r.id=s.current_revision_id AS current,
       r.content_hash,r.content AS content_zstd,r.observed_at_ms,r.rev AS content_rev,
       s.size_bytes,s.mtime_ms,s.missing_since_ms,s.first_seen_at_ms,s.rev
FROM sidecar_revision r JOIN sidecar s ON s.id=r.sidecar_id;

CREATE TEMP VIEW expected_source_item_facts AS
SELECT revision_id,coalesce(f.extractor_version,0) AS extractor_version,
       coalesce(f.claims_json,'[]') AS claims_json,coalesce(f.has_mbid,0) AS has_mbid,
       coalesce(f.has_original_date_year,0) AS has_original_date_year,
       g.revision_id IS NOT NULL AS gain_read,g.track_gain_db,g.album_gain_db,g.track_peak,g.album_peak,
       CASE WHEN g.rev IS NULL THEN f.rev WHEN f.rev IS NULL THEN g.rev ELSE max(g.rev,f.rev) END AS rev
FROM legacy_claim_facts f FULL OUTER JOIN revision_replay_gain g USING(revision_id);
