INSERT INTO server (id, public_uuid, name, created_at_ms, rev)
VALUES (1, randomblob(16), 'Hub', 1000, 1);
INSERT INTO listener (id, public_uuid, name, rev) VALUES (1, randomblob(16), 'Listener', 1);
INSERT INTO history_endpoint (id, public_uuid, kind, name, rev) VALUES
  (1, randomblob(16), 'import', 'Archive', 1),
  (2, randomblob(16), 'manual', 'Corrections', 1),
  (3, randomblob(16), 'service', 'Scrobbles', 1),
  (4, randomblob(16), 'device_log', 'Portable player', 1),
  (5, randomblob(16), 'device_log', 'Second player', 1),
  (6, randomblob(16), 'device_counter', 'Counting player', 1);

INSERT INTO history_observation (
  id, public_uuid, endpoint_id, external_key, kind, listener_id, captured_at_ms, received_at_ms,
  zone_basis, played_at_ms, ingested_at_revision, record_version, record, rev
) VALUES
  (21, randomblob(16), 1, X'AA', 'stream_import', 1, 15000, 17000, 'none', 12000, 2, 1,
   '{"title":"Blue Glass"}', 2),
  (34, randomblob(16), 2, X'BB', 'adjustment', 1, 18000, 18005, 'none', NULL, 3, 1,
   '{"verb":"exclude"}', 3);

INSERT INTO history_observation_raw (observation_id, raw_zstd, rev)
VALUES (21, X'28B52FFD0458B100007B227469746C65223A22426C756520476C617373227DD7942CD4', 2);
INSERT INTO history_ingest_conflict (
  id, endpoint_id, external_key, existing_observation_id, payload_json, received_at_ms, rev
) VALUES (11, 1, X'AA', 21, '{"title":"Green Glass"}', 18001, 3);
INSERT INTO history_delivery (
  id, observation_id, endpoint_id, state, sent_at_s, artist, title, attempts,
  created_at_ms, updated_at_ms, rev
) VALUES (12, 21, 3, 'pending', 12, 'North Window', 'Blue Glass', 0, 17001, 17001, 2);
INSERT INTO history_adjustment (observation_id, verb, note, rev)
VALUES (34, 'exclude', 'Duplicate stream', 3);
INSERT INTO history_adjustment_target (id, adjustment_id, target_observation_id, rev)
VALUES (13, 34, 21, 3);
INSERT INTO play_event (
  id, public_uuid, listener_id, event_at_ms, time_anchor, clock_basis, zone_basis, calendar_basis,
  evidence_class, outcome, counts, count_basis, play_rule_version, grouper_version, is_ours, rev
) VALUES (14, randomblob(16), 1, 12000, 'start', 'source_utc', 'none', 'none',
          'observed', 'listened', 1, 'source_verdict', 1, 1, 0, 2);
INSERT INTO play_event_observation (id, play_event_id, observation_id, role, rev)
VALUES (15, 14, 21, 'primary', 2);
INSERT INTO import_run (
  id, public_uuid, endpoint_id, applied_by_server_id, reader, records_hash, streams, new_streams,
  applied_at_ms, created_at_ms, rev
) VALUES (16, randomblob(16), 1, 1, 'archive-reader', zeroblob(32), 1, 1, 17000, 17000, 2);
INSERT INTO import_run_stream (run_id, observation_id, platform, hardware_kind, via, rev)
VALUES (16, 21, 'ios', 'phone', 'app', 2);

-- The device's read pins its endpoint for the external UPDATE and DELETE triggers.
INSERT INTO device (
  id, public_uuid, kind, family, removable, name, setup, endpoint_id, log_clock, format_json,
  id3v1, layout, music_root, when_full, on_connect, read_plays, scrobble_plays, created_at_ms, rev
) VALUES (17, randomblob(16), 'portable', 'rockbox', 1, 'Portable', 'ready', 4, 'utc', '{}',
          0, 'artist/album', 'Music', 'ask', 'ask', 1, 0, 1000, 1);
INSERT INTO device_read (id, kind, endpoint_id, read_at_ms, host_server_id, rev)
VALUES (18, 'device_counter', 6, 19000, 1, 4);
INSERT INTO device_read (
  id, kind, endpoint_id, read_group_uuid, segment_ordinal, log_name, generation, file_hash,
  file_bytes, read_at_ms, host_server_id, rev
) VALUES (19, 'device_log', 4, randomblob(16), 0, 'plays.log', 1, zeroblob(32), 10, 19001, 1, 4);
