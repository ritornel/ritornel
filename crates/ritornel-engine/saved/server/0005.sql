-- A server.db at schema 5, whose transcode cache has both layers, pinned by
-- a boot that has ended, and transcode jobs of each kind and state.

INSERT INTO server_identity (id, server_id, signing_key, public_key, name, role, library_id, created_at_ms)
VALUES (1, X'01020304050607080910111213141516', zeroblob(32), zeroblob(32), 'Invented hub', 'hub', X'02020202020202020202020202020202', 1794776400000);

INSERT INTO transcode_entry (id, cache_key, layer, codec, master_scheme, source_key, size_bytes, file_hash, sampled_hash, created_at_ms, last_used_at_ms)
VALUES
  (3, '1111111111111111111111111111111111111111111111111111111111111111', 'derivative', 'mp3', NULL, NULL, 1000, zeroblob(32), zeroblob(32), 1794776400000, 1794776500000),
  (5, '2222222222222222222222222222222222222222222222222222222222222222', 'packaged', 'mp3', NULL, '1111111111111111111111111111111111111111111111111111111111111111', 1200, zeroblob(32), zeroblob(32), 1794776410000, 1794776510000),
  (6, '3333333333333333333333333333333333333333333333333333333333333333', 'packaged', 'flac', 1, '4444444444444444444444444444444444444444444444444444444444444444', 9000, zeroblob(32), zeroblob(32), 1794776420000, 1794776520000);

INSERT INTO transcode_pin (id, entry_id, pin_id, boot_id, owner_kind, created_at_ms)
VALUES
  (1, 3, X'a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1a1', X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', 'sync_batch', 1794776500000),
  (2, 5, X'a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2a2', X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', 'http_transfer', 1794776500000);

INSERT INTO transcode_size_hint (id, cache_key, size_bytes)
VALUES (4, '5555555555555555555555555555555555555555555555555555555555555555', 777);

INSERT INTO job (id, public_id, kind, dedupe_key, target_kind, params_json, state, claimed_boot_id, checkpoint_json, done, total, bytes, created_at_ms, started_at_ms, finished_at_ms)
VALUES
  (1, X'c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1c1', 'transcode.start', 'one', 'server', '{"appearances":["71717171-7171-7171-7171-717171717171"],"profile":{"target":{"codec":"mp3","mode":"v2"}},"layer":"packaged"}', 'queued', NULL, NULL, 0, NULL, 0, 1794776400000, NULL, NULL),
  (2, X'c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2c2', 'transcode.start', 'two', 'server', '{"appearances":["71717171-7171-7171-7171-717171717171"],"profile":{"target":{"codec":"mp3","mode":"v2"}},"layer":"packaged"}', 'running', X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', NULL, 0, 1, 0, 1794776400000, 1794776410000, NULL),
  (3, X'c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3c3', 'transcode.start', 'three', 'server', '{"appearances":["71717171-7171-7171-7171-717171717171"],"profile":{"target":{"codec":"mp3","mode":"v2"}},"layer":"derivative"}', 'queued', NULL, NULL, 0, NULL, 0, 1794776400000, NULL, NULL),
  (4, X'c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4c4', 'transcode.start', 'four', 'server', '{"appearances":["71717171-7171-7171-7171-717171717171"],"profile":{"target":{"codec":"mp3","mode":"v2"}},"layer":"packaged"}', 'succeeded', X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', '[{"appearanceId":"71717171-7171-7171-7171-717171717171","layer":"packaged","key":"2222222222222222222222222222222222222222222222222222222222222222","sizeBytes":1200,"fileHash":"00","sampledHash":"00"}]', 1, 1, 1200, 1794776400000, 1794776410000, 1794776420000),
  (5, X'c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5', 'scan', 'masters', 'source', '{}', 'running', X'b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1b1', '{"kept":true}', 3, 9, 0, 1794776400000, 1794776410000, NULL);
