-- A completed replacement must identify exactly one later object lifetime, and
-- that lifetime must be explained by exactly one journal entry.
CREATE TEMP TABLE replacements (new_object INTEGER PRIMARY KEY, old_object INTEGER NOT NULL);
WITH candidates AS (
    SELECT a.id AS action, old.id AS old_object, new.id AS new_object
    FROM sync_object old JOIN sync_action a ON a.object_id=old.id
    JOIN sync_run r ON r.id=a.run_id
    JOIN sync_object new ON new.id>old.id AND new.epoch_id=r.epoch_id
        AND new.target_id=a.target_id AND new.object_key=a.object_key
        AND new.appearance_id=a.appearance_id AND new.source_revision_id=a.source_revision_id
        AND new.written_at_ms=max(old.written_at_ms,a.issued_at_ms)
    WHERE a.state='done' AND a.kind IN ('replace','retag')
), unique_matches AS (
    SELECT *,count(*) OVER (PARTITION BY action) AS successors,
             count(*) OVER (PARTITION BY new_object) AS actions FROM candidates
)
INSERT INTO replacements SELECT new_object,old_object FROM unique_matches
WHERE successors=1 AND actions=1;

CREATE TEMP TABLE mtp_placeholders (action INTEGER PRIMARY KEY, valid INTEGER NOT NULL);
INSERT INTO mtp_placeholders
SELECT a.id,a.kind IN ('add','replace') AND a.state<>'done'
            AND matches_upload(a.object_key,r.public_id,a.public_id)
FROM sync_action a JOIN sync_run r ON r.id=a.run_id
WHERE a.object_key LIKE 'pending:%' AND EXISTS (
    SELECT 1 FROM sync_target_identity i WHERE i.target_id=a.target_id AND i.transport='mtp'
);
