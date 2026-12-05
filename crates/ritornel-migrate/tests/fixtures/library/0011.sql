-- Rows added to the library of 0010.sql once it is at schema 11: two files
-- scanned before ReplayGain was kept, one tagged with it and one without,
-- each with an older revision that is no longer current, and one retired.

INSERT INTO audio_asset (id, public_id, hash_scheme, audio_hash, flac_md5, codec, sample_rate_hz, channel_layout, bit_depth, bitrate_kbps, lossless, duration_ms, rev)
VALUES
  (11, X'8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b8b', 1, X'0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b0b', NULL, 'flac', 44100, 'stereo', 16, 900, 1, 180000, 7);

INSERT INTO source_item (id, public_id, source_instance_id, item_kind, provider_key, current_revision_id, current_recording_id, size_bytes, mtime_ms, missing_since_ms, retired_at_ms, first_seen_at_ms, rev)
VALUES
  (11, X'9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b9b', 1, 'file', 'Moss Arcade/Tin Weather/02 Copper Rain.flac', NULL, 1, 1000, 1794776400000, 1794776500000, NULL, 1794776400000, 7),
  (12, X'9c9c9c9c9c9c9c9c9c9c9c9c9c9c9c9c', 1, 'file', 'Moss Arcade/Tin Weather/03 Lead Sky.flac', NULL, 1, 1000, 1794776400000, NULL, NULL, 1794776400000, 7),
  (13, X'9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d9d', 1, 'file', 'Moss Arcade/Tin Weather/04 Old Path.flac', NULL, 1, 1000, 1794776400000, NULL, 1794776500000, 1794776400000, 7);

INSERT INTO source_item_revision (id, source_item_id, revision_no, payload_hash, payload_json, audio_asset_id, observed_at_ms, rev)
VALUES
  (11, 11, 1, X'0c', '{"v":1,"path":"a","size":1,"mtime_ms":1,"tags":[{"key":"REPLAYGAIN_TRACK_GAIN","block":"flac","values":["+9.99 dB"]}]}', 11, 1794776400000, 7),
  (12, 11, 2, X'0d', '{"v":1,"path":"a","size":1,"mtime_ms":1,"tags":[{"key":"REPLAYGAIN_TRACK_GAIN","block":"flac","values":["-7.50 dB"]},{"key":"REPLAYGAIN_TRACK_PEAK","block":"flac","values":["0.5"]},{"key":"REPLAYGAIN_ALBUM_GAIN","block":"flac","values":["-6.25 dB"]},{"key":"REPLAYGAIN_ALBUM_PEAK","block":"flac","values":["1.0"]}]}', 11, 1794776400000, 7),
  (13, 12, 1, X'0e', '{"v":1,"path":"b","size":1,"mtime_ms":1,"tags":[{"key":"TITLE","block":"flac","values":["Lead Sky"]}]}', 11, 1794776400000, 7),
  (14, 13, 1, X'0f', '{"v":1,"path":"c","size":1,"mtime_ms":1,"tags":[]}', 11, 1794776400000, 7);

UPDATE source_item SET current_revision_id = 12 WHERE id = 11;
UPDATE source_item SET current_revision_id = 13 WHERE id = 12;
UPDATE source_item SET current_revision_id = 14 WHERE id = 13;
