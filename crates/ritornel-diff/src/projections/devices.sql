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

WITH pruned AS (
    SELECT new.id AS new_object, old.id AS old_object,
           count(*) OVER (PARTITION BY new.id) AS new_matches,
           count(*) OVER (PARTITION BY old.id) AS old_matches
    FROM sync_object new
    JOIN sync_object old
      ON old.target_id = new.target_id AND old.epoch_id = new.epoch_id
     AND old.object_key = new.object_key AND old.end_reason = 'replaced'
     AND old.ended_at_ms = new.written_at_ms AND old.id < new.id
    WHERE new.id NOT IN (SELECT new_object FROM replacements)
      AND old.id NOT IN (SELECT old_object FROM replacements)
      AND NOT EXISTS (
        SELECT 1 FROM sync_object other
        WHERE other.target_id = new.target_id AND other.epoch_id = new.epoch_id
          AND other.written_at_ms = old.ended_at_ms
          AND other.id <> new.id AND other.id > old.id
          AND other.id NOT IN (SELECT new_object FROM replacements)
      )
)
INSERT INTO replacements SELECT new_object,old_object FROM pruned
WHERE new_matches=1 AND old_matches=1;

CREATE TEMP TABLE mtp_placeholders (action INTEGER PRIMARY KEY, valid INTEGER NOT NULL);
INSERT INTO mtp_placeholders
SELECT a.id,a.kind IN ('add','replace') AND a.state<>'done'
            AND matches_upload(a.object_key,r.public_id,a.public_id)
FROM sync_action a JOIN sync_run r ON r.id=a.run_id
WHERE a.object_key LIKE 'pending:%' AND EXISTS (
    SELECT 1 FROM sync_target_identity i WHERE i.target_id=a.target_id AND i.transport='mtp'
);

CREATE TEMP VIEW expected_device_read AS
WITH log_max AS (SELECT coalesce(max(id), 0) AS m FROM device_log_read),
     read_split AS (
       SELECT r.id AS read_id,
              EXISTS (
                SELECT 1 FROM device_log_segment s
                WHERE s.read_id = r.id
                  AND s.endpoint_id = r.endpoint_id
                  AND s.log_name = r.log_name
                  AND s.generation = r.generation
                  AND s.rev <> r.rev
              ) AS split_header
       FROM device_log_read r
     ),
     log_segs AS (
       SELECT r.id AS read_id, r.endpoint_id, r.log_name, r.generation,
              r.file_hash, r.file_bytes, r.read_at_ms, r.host_server_id,
              r.device_clock_ms, r.host_clock_ms, r.host_zone,
              r.rev AS rev,
              CAST(NULL AS INTEGER) AS byte_offset,
              CAST(NULL AS INTEGER) AS bytes,
              0 AS ordinal,
              CAST(NULL AS INTEGER) AS seg_id
       FROM device_log_read r
       JOIN read_split rs ON rs.read_id = r.id
       WHERE rs.split_header
          OR NOT EXISTS (
               SELECT 1 FROM device_log_segment s
               WHERE s.read_id = r.id
                 AND s.endpoint_id = r.endpoint_id
                 AND s.log_name = r.log_name
                 AND s.generation = r.generation
             )
       UNION ALL
       SELECT r.id AS read_id, r.endpoint_id, r.log_name, r.generation,
              r.file_hash, r.file_bytes, r.read_at_ms, r.host_server_id,
              r.device_clock_ms, r.host_clock_ms, r.host_zone,
              s.rev AS rev,
              s.byte_offset, s.bytes,
              row_number() OVER (PARTITION BY r.id ORDER BY s.byte_offset, s.id)
                - iif(rs.split_header, 0, 1) AS ordinal,
              s.id AS seg_id
       FROM device_log_read r
       JOIN read_split rs ON rs.read_id = r.id
       JOIN device_log_segment s
         ON s.read_id = r.id
        AND s.endpoint_id = r.endpoint_id
        AND s.log_name = r.log_name
        AND s.generation = r.generation
     ),
     extra_segs AS (
       SELECT read_id, seg_id,
              (SELECT m FROM log_max)
                + row_number() OVER (ORDER BY read_id, ordinal) AS extra_id
       FROM log_segs
       WHERE ordinal > 0
     ),
     log_rows AS (
       SELECT coalesce(e.extra_id, l.read_id) AS id, 'log' AS kind, l.endpoint_id,
              legacy_read_group_uuid(l.read_id) AS read_group_uuid, l.ordinal AS segment_ordinal,
              l.log_name, l.generation, l.file_hash, l.file_bytes, l.byte_offset, l.bytes,
              l.read_at_ms, l.host_server_id, l.device_clock_ms, l.host_clock_ms, l.host_zone,
              l.rev
       FROM log_segs l
       LEFT JOIN extra_segs e ON e.read_id = l.read_id AND e.seg_id = l.seg_id
     ),
     counter_offset AS (SELECT coalesce(max(id), 0) AS m FROM log_rows)
SELECT id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation,
       file_hash, file_bytes, byte_offset, bytes, read_at_ms, host_server_id,
       device_clock_ms, host_clock_ms, host_zone, rev
FROM log_rows
UNION ALL
SELECT (SELECT m FROM counter_offset) + c.id AS id, 'counter' AS kind, c.endpoint_id,
       NULL AS read_group_uuid, NULL AS segment_ordinal, NULL AS log_name, NULL AS generation,
       NULL AS file_hash, NULL AS file_bytes, NULL AS byte_offset, NULL AS bytes,
       c.read_at_ms, c.host_server_id, NULL AS device_clock_ms, NULL AS host_clock_ms,
       NULL AS host_zone, c.rev
FROM device_counter_read c;
