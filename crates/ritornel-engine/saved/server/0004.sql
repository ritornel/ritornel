-- A server.db at schema 4, whose player has a queue, a place in it, one
-- listen open and one closed and waiting, and a move under way.

INSERT INTO server_identity (id, server_id, signing_key, public_key, name, role, library_id, created_at_ms)
VALUES (1, X'01020304050607080910111213141516', zeroblob(32), zeroblob(32), 'Invented hub', 'hub', X'02020202020202020202020202020202', 1794776400000);

INSERT INTO session (id, public_id, subject_kind, label, kind, token_hash, created_at_ms, role)
VALUES (3, X'03030303030303030303030303030303', 'person', 'local owner', 'full', X'1111111111111111111111111111111111111111111111111111111111111111', 1794776400000, 'owner');

INSERT INTO queue_entry (id, public_id, appearance_pid, position, shuffle_position, context_kind, context_ref, added_by_session_id, failed_reason, added_at_ms)
VALUES
  (4, X'e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4', X'71717171717171717171717171717171', 1024, 2048, 'album', X'61616161616161616161616161616161', 3, NULL, 1794776400000),
  (9, X'e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9', X'72727272727272727272727272727272', 2048, 1024, 'manual', NULL, NULL, 'missing', 1794776401000);

INSERT INTO playback_session (id, queue_revision, state_revision, current_entry_id, position_ms, resume_listen_pid, volume, muted, shuffle, repeat, listener_pid, updated_at_ms)
VALUES (1, 12, 40, 4, 65000, X'd3d3d3d3d3d3d3d3d3d3d3d3d3d3d3d3', 0.25, 1, 1, 'all', X'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 1794776460000);

INSERT INTO listen_staging (
  id, listen_id, queue_entry_pid, listener_pid, actor_session_id, played_on_server_pid, appearance_pid, asset_pid, copy_kind,
  source_item_pid, source_revision_no, started_at_utc_ms, zone_name, started_mono_ms, boot_id, start_reason, continues_listen_id,
  start_position_ms, track_duration_ms, ms_played, heard_ranges_json, heard_ranges_approximate, max_position_ms, seek_count,
  pause_count, context_kind, context_ref, shuffle, checkpoint_position_ms, checkpoint_at_ms, checkpoint_mono_ms,
  end_position_ms, end_reason, ended_at_utc_ms, ended_mono_ms)
VALUES
  (5, X'd1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1', X'e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9e9', X'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', NULL,
   X'01020304050607080910111213141516', X'72727272727272727272727272727272', X'82828282828282828282828282828282', 'master',
   X'92929292929292929292929292929292', 1, 1794776000000, 'America/New_York', 500000, X'babababababababababababababababa', 'user_pick', NULL,
   0, 210000, 210000, '[[0,210000]]', 0, 210000, 1, 2, 'manual', NULL, 0, 210000, 1794776210000, 710000,
   210000, 'finished', 1794776210000, 710000),
  (6, X'd2d2d2d2d2d2d2d2d2d2d2d2d2d2d2d2', X'e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4e4', X'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', 3,
   X'01020304050607080910111213141516', X'71717171717171717171717171717171', X'81818181818181818181818181818181', 'master',
   X'91919191919191919191919191919191', 1, 1794776400000, 'America/New_York', 900000, X'babababababababababababababababa', 'resume', X'd0d0d0d0d0d0d0d0d0d0d0d0d0d0d0d0',
   5000, 200000, 55000, '[[5000,60000]]', 1, 60000, 0, 1, 'album', X'61616161616161616161616161616161', 1, 60000, 1794776455000, 955000,
   NULL, NULL, NULL, NULL);

INSERT INTO outbox (id, kind, dedupe_key, attempts, next_attempt_at_ms, last_error, created_at_ms)
VALUES (2, 'history.ingest', X'd1d1d1d1d1d1d1d1d1d1d1d1d1d1d1d1', 3, 1794776500000, 'the hub did not answer', 1794776210000);

INSERT INTO command_receipt (id, command_id, request_fingerprint, method, result_json, created_at_ms)
VALUES
  (7, X'70707070707070707070707070707070', X'00', 'link.handoff.load', '{}', 1794776300000),
  (8, X'78787878787878787878787878787878', X'00', 'link.handoff.load', '{}', 1794776400000),
  (9, X'79797979797979797979797979797979', X'00', 'link.handoff.take', 'null', 1794776450000);

INSERT INTO server_setting (key, value_json)
VALUES
  ('handoff.take.79797979-7979-7979-7979-797979797979', '{"taken":true}'),
  ('library.watch', 'false');
