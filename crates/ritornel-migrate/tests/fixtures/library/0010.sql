-- Rows added to the library of 0009.sql once it is at schema 10: a satellite
-- and its player, and a listen heard at the hub's player and at the
-- satellite's, the second carrying on the first, each stored with its record.

INSERT INTO server (id, public_id, name, created_at_ms, rev)
VALUES (2, X'05050505050505050505050505050505', 'invented-desk', 1794776470000, 7);

INSERT INTO history_endpoint (id, public_id, kind, server_id, name, rev)
VALUES (4, X'b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4b4', 'player', 2, 'player', 7);

INSERT INTO history_observation (id, endpoint_id, source_key, kind, source_item_id, listener_id, captured_at_utc_ms, received_at_utc_ms, sent_at_utc_ms, sent_mono_ms, sent_boot_id, clock_skew_ms, zone_name, zone_basis, utc_offset_minutes, local_date, local_hour, payload_json, rev)
VALUES
  (4, 1, X'd4d4d4d4d4d4d4d4d4d4d4d4d4d4d4d4', 'listen', 1, 1, 1794776600000, 1794776601000, 1794776601000, 1101000, X'babababababababababababababababa', 0, 'America/New_York', 'captured', -300, 20261115, 16, '{"v":1,"listener":"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1","appearance":"71717171-7171-7171-7171-717171717171","asset":"81818181-8181-8181-8181-818181818181","copyKind":"master","sourceItem":"91919191-9191-9191-9191-919191919191","sourceRevision":1,"zone":"America/New_York","seekCount":0,"pauseCount":0,"contextKind":"album","shuffle":false,"listenId":"d4d4d4d4-d4d4-d4d4-d4d4-d4d4d4d4d4d4","actorSession":"5a5a5a5a-5a5a-5a5a-5a5a-5a5a5a5a5a5a","playedOnServer":"01010101-0101-0101-0101-010101010101","startedAtMs":1794776500000,"startedMonoMs":1000000,"boot":"babababa-baba-baba-baba-babababababa","startReason":"user_pick","startPositionMs":0,"trackDurationMs":200000,"msPlayed":100000,"heardRanges":[[0,100000]],"maxPositionMs":100000,"endPositionMs":100000,"endReason":"stopped","endedAtMs":1794776600000,"endedMonoMs":1100000}', 7),
  (5, 4, X'd5d5d5d5d5d5d5d5d5d5d5d5d5d5d5d5', 'listen', 1, 1, 1794776710000, 1794776711000, 1794776711000, 2111000, X'bcbcbcbcbcbcbcbcbcbcbcbcbcbcbcbc', 0, 'America/New_York', 'captured', -300, 20261115, 16, '{"v":1,"listener":"a1a1a1a1-a1a1-a1a1-a1a1-a1a1a1a1a1a1","appearance":"71717171-7171-7171-7171-717171717171","asset":"81818181-8181-8181-8181-818181818181","copyKind":"master","sourceItem":"91919191-9191-9191-9191-919191919191","sourceRevision":1,"zone":"America/New_York","seekCount":0,"pauseCount":0,"contextKind":"album","shuffle":false,"listenId":"d5d5d5d5-d5d5-d5d5-d5d5-d5d5d5d5d5d5","playedOnServer":"05050505-0505-0505-0505-050505050505","startedAtMs":1794776610000,"startedMonoMs":2010000,"boot":"bcbcbcbc-bcbc-bcbc-bcbc-bcbcbcbcbcbc","startReason":"resume","continues":"d4d4d4d4-d4d4-d4d4-d4d4-d4d4d4d4d4d4","startPositionMs":100000,"trackDurationMs":200000,"msPlayed":100000,"heardRanges":[[100000,200000]],"maxPositionMs":200000,"endPositionMs":200000,"endReason":"finished","endedAtMs":1794776710000,"endedMonoMs":2110000}', 7);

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
