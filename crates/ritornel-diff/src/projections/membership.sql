-- File assignments and pre-answer membership share one history, including retirement.
CREATE TEMP TABLE members AS
WITH bindings AS (
    SELECT a.source_item_id AS item, a.recording_id AS recording, a.appearance_id AS track,
           t.release_id AS album, r.release_group_id AS album_group,
           a.rev, a.superseded_at_ms AS ended
    FROM assignment a LEFT JOIN track_appearance t ON t.id=a.appearance_id
    LEFT JOIN release r ON r.id=t.release_id
    UNION ALL SELECT item,recording,track,album,album_group,rev,ended FROM before_answer
), kinds(kind) AS (VALUES('recording'),('release_group'),('release'),('track'))
SELECT kind, CASE kind
         WHEN 'recording' THEN (SELECT public_id FROM recording WHERE id=b.recording)
         WHEN 'release_group' THEN (SELECT public_id FROM release_group WHERE id=b.album_group)
         WHEN 'release' THEN (SELECT public_id FROM release WHERE id=b.album)
         ELSE (SELECT public_id FROM track_appearance WHERE id=b.track) END AS entity_id,
       b.item AS source_item_id, b.rev, CASE WHEN ended IS NULL THEN s.retired_at_ms
       WHEN s.retired_at_ms IS NULL THEN ended ELSE min(ended,s.retired_at_ms) END AS departed
FROM bindings b JOIN source_item s ON s.id=b.item CROSS JOIN kinds
WHERE s.item_kind='file' AND entity_id IS NOT NULL;
CREATE INDEX temp.member_departure ON members(entity_id,departed);

CREATE TEMP TABLE expected_entity_emptied_memory AS
SELECT m.kind,m.entity_id,m.source_item_id,max(m.rev) AS rev FROM members m
WHERE m.departed=(SELECT max(departed) FROM members WHERE entity_id=m.entity_id)
AND NOT EXISTS (SELECT 1 FROM members WHERE entity_id=m.entity_id AND departed IS NULL)
GROUP BY m.entity_id,m.source_item_id;
CREATE INDEX temp.emptied_item ON expected_entity_emptied_memory(source_item_id,kind);

CREATE TEMP VIEW expected_entity_origin_memory AS
SELECT m.entity_id,m.source_item_id,max(m.rev) AS rev FROM members m WHERE m.departed IS NULL
AND NOT EXISTS (SELECT 1 FROM expected_entity_emptied_memory e
                WHERE e.source_item_id=m.source_item_id AND e.kind=m.kind)
GROUP BY m.entity_id,m.source_item_id;
