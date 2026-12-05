-- Rows added to the library of 0012.sql once it is at schema 13: a run of
-- one Spotify stream with what it played on, whose stored payload carries
-- an address no archive's stream should keep, and a counter play read from
-- the player's usage counters.

INSERT INTO history_endpoint (id, public_id, kind, name, rev)
VALUES
  (91, X'a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8a8', 'import', 'spotify', 8);

INSERT INTO import_run
  (id, public_id, endpoint_id, applied_by_server_id, session_pid, reader, records_hash,
   streams, new_streams, created_at_ms, rev)
VALUES
  (1, X'a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9a9', 91, 1, NULL, 'ritornelctl 0.1.0',
   X'b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5b5', 1, 1,
   1794780100000, 8);

INSERT INTO history_observation
  (id, endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms,
   received_at_utc_ms, zone_basis, payload_json, rev)
VALUES
  (910, 91, X'c2c2c2c2', 'import', NULL, 1, 1794780100000, 1794780100000, 'none',
   '{"endedAt":1794780100000,"msPlayed":180000,"trackUri":"spotify:track:inventedA","title":"Paper Kites","artist":"Moss Arcade","album":"Tin Weather","reasonEnd":"trackdone","ip_addr":"MARKED_IP","connCountry":"MARKED_COUNTRY"}',
   8),
  (920, 90, X'c3c3c3c3', 'device_log', 1, 1, 1794780006000, 1794780006000, 'none',
   '{"objectKey":"Music/Moss Arcade/Tin Weather/01.flac","playOrdinal":0,"playCount":1,"rating":0,"notBeforeMs":1794780002000,"notAfterMs":1794780006000}',
   8);

INSERT INTO observation_import
  (observation_id, played_at_utc_ms, artist, album, title, artist_mbid, album_mbid, track_mbid, rev)
VALUES
  (910, 1794779920000, 'Moss Arcade', 'Tin Weather', 'Paper Kites', NULL, NULL, NULL, 8);

INSERT INTO observation_import_stream
  (observation_id, ended_at_utc_ms, ms_played, reason_start, reason_end, shuffle, skipped,
   offline, offline_timestamp, incognito, rev)
VALUES
  (910, 1794780100000, 180000, NULL, 'trackdone', NULL, NULL, NULL, NULL, NULL, 8);

INSERT INTO import_run_stream (run_id, observation_id, rev)
VALUES
  (1, 910, 8);

INSERT INTO stream_device (observation_id, platform, device_kind, via, run_id, rev)
VALUES
  (910, 'android', 'phone', 'app', 1, 8);

INSERT INTO device_counter_read (id, endpoint_id, read_at_ms, host_server_id, rev)
VALUES
  (1, 90, 1794780006000, 1, 8);

INSERT INTO device_counter_snapshot
  (id, endpoint_id, read_id, sync_object_id, object_key, kind, at_ms, play_count, rating, rev)
VALUES
  (1, 90, 1, 1, 'Music/Moss Arcade/Tin Weather/01.flac', 'read', 1794780006000, 1, 0, 8);

INSERT INTO observation_device_counter
  (observation_id, read_id, snapshot_id, sync_object_id, object_key, play_ordinal,
   not_before_ms, not_after_ms, rev)
VALUES
  (920, 1, 1, 1, 'Music/Moss Arcade/Tin Weather/01.flac', 0, 1794780002000, 1794780006000, 8);
