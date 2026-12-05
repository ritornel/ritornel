-- Rows added to the library of 0011.sql once it is at schema 12: a ready
-- Rockbox player with a volume identity, an open epoch, one rule, one
-- managed file, one unmanaged file, one completed run with an action, and
-- one device log read with an observation.

INSERT INTO history_endpoint (id, public_id, kind, name, rev)
VALUES
  (90, X'a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0a0', 'device_log', 'Sandisk Clip', 8);

INSERT INTO sync_target
  (id, public_id, kind, family, removable, name, setup, endpoint_id, format_json, id3v1,
   layout, music_root, when_full, on_connect, read_plays, scrobble_plays, log_clock,
   last_read_at_ms, created_at_ms, rev)
VALUES
  (1, X'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 'player', 'rockbox', 1, 'Sandisk Clip', 'ready', 90,
   '{"kind":"lossless","hiRes":"cd"}', 0,
   'artist_album', 'Music', 'ask', 'ask', 1, 0, 'local', 1794780005000, 1794780000000, 8);

INSERT INTO sync_target_identity
  (id, target_id, transport, volume_serial, volume_bytes, first_seen_at_ms, last_seen_at_ms, rev)
VALUES
  (1, 1, 'mass_storage', 'VOL-CLIP-01', 32000000000, 1794780000000, 1794780005000, 8);

INSERT INTO sync_target_epoch (id, target_id, number, root_pid, started_at_ms, rev)
VALUES
  (1, 1, 1, X'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', 1794780001000, 8);

INSERT INTO sync_rule (id, public_id, target_id, role, position, query_json, unit, rev)
VALUES
  (1, X'a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3a3', 1, 'in_order', 0, '{}', 'albums', 8);

INSERT INTO sync_object
  (id, target_id, epoch_id, appearance_id, source_item_id, source_revision_id, object_key,
   projection_key, size_bytes, sampled_hash, file_hash, written_at_ms, rev)
VALUES
  (1, 1, 1, 1, 1, 1, 'Music/Moss Arcade/Tin Weather/01.flac',
   X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1',
   1000,
   X'b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2',
   X'b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3',
   1794780002000, 8);

INSERT INTO sync_unmanaged (id, target_id, path, size_bytes, mtime_ms, rev)
VALUES
  (1, 1, 'Podcasts/episode-01.mp3', 4096, 1794780001000, 8);

INSERT INTO sync_run
  (id, public_id, target_id, command_id, job_pid, host_server_id, epoch_id, plan_revision,
   library_revision, begin_again, accept_cut, skip_retags, outcome, opened_at_ms, ended_at_ms, rev)
VALUES
  (1, X'a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4a4', 1, X'a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5',
   X'a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6a6', 1, 1, 1, 8, 1, 0, 0, 'complete',
   1794780001000, 1794780003000, 8);

INSERT INTO sync_action
  (id, public_id, run_id, target_id, ordinal, kind, reason, appearance_id, source_item_id,
   source_revision_id, object_key, projection_key, bytes, expect_new_bytes,
   expect_new_sampled, expect_new_hash, state, detail_json, issued_at_ms, ended_at_ms, rev)
VALUES
  (1, X'a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7a7', 1, 1, 0, 'add', 'rule', 1, 1, 1,
   'Music/Moss Arcade/Tin Weather/01.flac',
   X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1',
   1000, 1000,
   X'b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2b2',
   X'b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3b3',
   'done', '{}', 1794780001500, 1794780002000, 8);

INSERT INTO device_log_read
  (id, endpoint_id, log_name, generation, file_hash, file_bytes, read_at_ms, host_server_id, rev)
VALUES
  (1, 90, '.rockbox/playback.log', 1,
   X'b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4',
   42, 1794780005000, 1, 8);

INSERT INTO device_log_segment
  (id, read_id, endpoint_id, log_name, generation, byte_offset, bytes, rev)
VALUES
  (1, 1, 90, '.rockbox/playback.log', 1, 0, X'313739343738303030343a3138303030300a', 8);

INSERT INTO history_observation
  (id, endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms,
   received_at_utc_ms, zone_basis, payload_json, rev)
VALUES
  (900, 90, X'c1c1c1c1', 'device_log', 1, 1, 1794780005000, 1794780005000, 'none', '{}', 8);

INSERT INTO observation_device_log
  (observation_id, read_id, log_name, generation, byte_offset, line_order, device_ended_at,
   position_ms, track_length_ms, device_path, sync_object_id, possible_repeat, rev)
VALUES
  (900, 1, '.rockbox/playback.log', 1, 0, 0, 1794780004, 180000, 180000,
   'Music/Moss Arcade/Tin Weather/01.flac', 1, 0, 8);
