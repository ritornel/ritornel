-- Rows added to the library of 0009.sql once it is at schema 10: a satellite
-- and its player, and a listen heard at the hub's player and at the
-- satellite's, the second carrying on the first.

INSERT INTO server (id, public_id, name, created_at_ms, rev)
VALUES (2, X'05050505050505050505050505050505', 'invented-desk', 1794776470000, 7);

INSERT INTO history_endpoint (id, public_id, kind, server_id, name, rev)
VALUES (4, X'b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4', 'player', 2, 'player', 7);

INSERT INTO history_observation (id, endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms, received_at_utc_ms, sent_at_utc_ms, sent_mono_ms, sent_boot_id, clock_skew_ms, zone_name, zone_basis, utc_offset_minutes, local_date, local_hour, payload_json, rev)
VALUES
  (4, 1, X'd4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4', 'listen', 1, 1, 1794776600000, 1794776601000, 1794776601000, 1101000, X'babababababababababababababababa', 0, 'America/New_York', 'captured', -300, 20261115, 16, '{"v":1}', 7),
  (5, 4, X'd5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5', 'listen', 1, 1, 1794776710000, 1794776711000, 1794776711000, 2111000, X'bcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbc', 0, 'America/New_York', 'captured', -300, 20261115, 16, '{"v":1}', 7);

INSERT INTO observation_listen (
  observation_id, played_on_server_id, actor_session_pid, source_revision_no, queued_appearance_id, audio_asset_id, copy_kind,
  started_at_utc_ms, ended_at_utc_ms, started_mono_ms, ended_mono_ms, boot_id, start_reason, continues_source_key,
  start_position_ms, end_position_ms, max_position_ms, track_duration_ms, ms_played, heard_ranges_json, heard_ranges_approximate,
  seek_count, pause_count, end_reason, context_kind, context_ref, shuffle, rev)
VALUES
  (4, 1, X'5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a', 1, 1, 1, 'master', 1794776500000, 1794776600000, 1000000, 1100000, X'babababababababababababababababa', 'user_pick', NULL,
   0, 100000, 100000, 200000, 100000, '[[0,100000]]', 0, 0, 0, 'stopped', 'album', NULL, 0, 7),
  (5, 2, NULL, 1, 1, 1, 'master', 1794776610000, 1794776710000, 2010000, 2110000, X'bcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbc', 'resume', X'd4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4',
   100000, 200000, 200000, 200000, 100000, '[[100000,200000]]', 0, 0, 0, 'finished', 'album', NULL, 0, 7);
