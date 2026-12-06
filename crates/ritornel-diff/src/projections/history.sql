CREATE TEMP VIEW expected_import_run_stream AS
SELECT r.run_id,r.observation_id,r.rev,d.platform,d.device_kind,d.via FROM import_run_stream r
LEFT JOIN stream_device d ON d.run_id=r.run_id AND d.observation_id=r.observation_id;

CREATE TEMP VIEW expected_history_adjustment AS
SELECT c.observation_id,c.verb,c.set_listener_id,c.target_endpoint_id,
       c.target_from_utc_ms AS target_from_ms,c.target_to_utc_ms AS target_to_ms,
       c.clock_offset_ms,r.recording_id,r.appearance_id AS track_id,r.source_item_id,
       c.note,c.actor_session_pid AS actor_session_uuid,c.rev
FROM observation_correction c LEFT JOIN correction_recording r ON r.correction_id=c.observation_id;

CREATE TEMP VIEW expected_history_adjustment_target AS
SELECT id,correction_id AS adjustment_id,target_observation_id,rev FROM correction_target;

CREATE TEMP VIEW expected_history_observation_raw AS
SELECT id AS observation_id,CAST(payload_json AS BLOB) AS raw_zstd,rev FROM history_observation
WHERE kind='import' AND id NOT IN (SELECT observation_id FROM observation_import_stream);

-- Include null entries here so an optional field missing in the typed detail cannot
-- be smuggled through the payload. The stored stream omits those entries.
CREATE TEMP VIEW stream_fields AS
SELECT s.observation_id,json_object('endedAt',s.ended_at_utc_ms,'msPlayed',s.ms_played,
       'title',i.title,'artist',i.artist,'album',i.album,
       'reasonStart',s.reason_start,'reasonEnd',s.reason_end,'offlineTimestamp',s.offline_timestamp,
       'shuffle',json(CASE s.shuffle WHEN 1 THEN 'true' WHEN 0 THEN 'false' END),
       'skipped',json(CASE s.skipped WHEN 1 THEN 'true' WHEN 0 THEN 'false' END),
       'offline',json(CASE s.offline WHEN 1 THEN 'true' WHEN 0 THEN 'false' END),
       'incognito',json(CASE s.incognito WHEN 1 THEN 'true' WHEN 0 THEN 'false' END)) AS fields
FROM observation_import_stream s JOIN observation_import i USING(observation_id);

CREATE TEMP VIEW expected_history_observation AS
SELECT o.id,
       observation_uuid(e.public_id,o.source_key) AS public_uuid,
       o.endpoint_id,o.source_key AS external_key,o.source_item_id,o.listener_id,
       o.captured_at_utc_ms AS captured_at_ms,o.received_at_utc_ms AS received_at_ms,
       o.sent_at_utc_ms AS sent_at_ms,o.sent_mono_ms,o.sent_boot_id,o.clock_skew_ms,
       o.zone_name,o.zone_basis,o.utc_offset_minutes,o.local_date AS local_date_ymd,
       o.local_hour,o.rev,o.rev AS ingested_at_revision,
       CASE WHEN o.kind='listen' THEN 'capture'
            WHEN s.observation_id IS NOT NULL THEN 'stream_import'
            WHEN o.kind='import' THEN 'scrobble_import'
            WHEN c.observation_id IS NOT NULL THEN 'device_counter' ELSE o.kind END AS kind,
       coalesce(l.started_at_utc_ms,i.played_at_utc_ms,
            CASE typeof(d.device_ended_at*1000) WHEN 'integer' THEN d.device_ended_at*1000 END) AS played_at_ms,
       CASE WHEN d.observation_id IS NOT NULL THEN
            CASE typeof(d.device_ended_at*1000) WHEN 'integer' THEN d.device_ended_at*1000 END
       END AS device_ended_at_ms,
       l.continues_source_key AS continues_external_key,
       coalesce(
           d.read_id,
           c.read_id + (SELECT coalesce(max(id),0) FROM expected_device_read WHERE kind='log')
       ) AS device_read_id,
       coalesce(d.sync_object_id,c.sync_object_id) AS device_object_id,
       o.payload_json,1 AS record_version,
       CASE
       WHEN s.observation_id IS NOT NULL THEN s.fields
       WHEN i.observation_id IS NOT NULL THEN json_object(
            'playedAtMs',i.played_at_utc_ms,'title',i.title,'artist',i.artist,'album',i.album,
            'artistMbid',i.artist_mbid,'albumMbid',i.album_mbid,'trackMbid',i.track_mbid)
       WHEN d.observation_id IS NOT NULL THEN json_object(
            'log',d.log_name,'generation',d.generation,'offset',d.byte_offset,'order',d.line_order,
            'endedAt',d.device_ended_at,'positionMs',d.position_ms,'trackLengthMs',d.track_length_ms,
            'path',d.device_path,'possibleRepeat',json(iif(d.possible_repeat,'true','false')))
       WHEN c.observation_id IS NOT NULL THEN json_object(
            'readId',c.read_id+(SELECT coalesce(max(id),0) FROM expected_device_read WHERE kind='log'),
            'snapshotId',c.snapshot_id,'objectKey',c.object_key,
            'playOrdinal',c.play_ordinal,'notBeforeMs',c.not_before_ms,'notAfterMs',c.not_after_ms)
       END AS fields
FROM history_observation o
JOIN history_endpoint e ON e.id=o.endpoint_id
LEFT JOIN observation_listen l ON l.observation_id=o.id
LEFT JOIN observation_import i ON i.observation_id=o.id
LEFT JOIN stream_fields s ON s.observation_id=o.id
LEFT JOIN observation_device_log d ON d.observation_id=o.id
LEFT JOIN observation_device_counter c ON c.observation_id=o.id;
