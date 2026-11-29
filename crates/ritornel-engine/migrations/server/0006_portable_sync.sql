-- =============================================================================
-- Ritornel server.db, migration 0006: one layer in the transcode cache, the
-- preview of each device's next sync, and where a folder target is on this
-- machine. See "Transcode cache" in docs/internals/server.md.
--
-- A tagged copy is made for one transfer and is not kept, so the index holds
-- encodes alone. Packaged rows go, with every pin: a pin is of the boot that
-- made it, and that boot has ended. Their files are removed when the cache
-- opens, since nothing outside the database can be undone with it.
--
-- A job still to run for the packaged layer has nothing to make and is
-- cancelled. A finished job keeps its row. Its result named files of the two
-- layers and is dropped.
--
-- This file is never edited once it has shipped: the runner keeps a checksum
-- of every migration it applied and refuses to start if one has changed. A
-- change to the schema is a new numbered file.
-- =============================================================================

UPDATE job
SET state = 'cancelled',
    claimed_boot_id = NULL,
    cancel_requested_at_ms = coalesce(cancel_requested_at_ms, CAST(unixepoch('subsec') * 1000 AS INTEGER)),
    finished_at_ms = CAST(unixepoch('subsec') * 1000 AS INTEGER)
WHERE kind = 'transcode.start'
  AND state IN ('queued', 'running', 'cancelling')
  AND CASE WHEN json_valid(params_json) THEN json_extract(params_json, '$.layer') END = 'packaged';

UPDATE job SET checkpoint_json = NULL WHERE kind = 'transcode.start';

CREATE TABLE transcode_entry_before AS SELECT * FROM transcode_entry WHERE layer = 'derivative';
DELETE FROM transcode_pin;
DROP TABLE transcode_entry;

-- [media|rebuildable] One completely published encode. Its content key and codec determine its relative path in the cache.
CREATE TABLE transcode_entry (
  id              INTEGER PRIMARY KEY,
  cache_key       TEXT NOT NULL UNIQUE CHECK (length(cache_key) = 64 AND cache_key NOT GLOB '*[^0-9a-f]*'),
  codec           TEXT NOT NULL CHECK (codec IN ('mp3', 'opus', 'flac')),
  size_bytes      INTEGER NOT NULL CHECK (size_bytes > 0),
  file_hash       BLOB NOT NULL CHECK (length(file_hash) = 32),
  sampled_hash    BLOB NOT NULL CHECK (length(sampled_hash) = 32),
  created_at_ms   INTEGER NOT NULL,
  last_used_at_ms INTEGER NOT NULL
) STRICT;

CREATE INDEX transcode_lru ON transcode_entry (last_used_at_ms, id);

INSERT INTO transcode_entry (
  id, cache_key, codec, size_bytes, file_hash, sampled_hash, created_at_ms, last_used_at_ms
)
SELECT id, cache_key, codec, size_bytes, file_hash, sampled_hash, created_at_ms, last_used_at_ms
FROM transcode_entry_before;

DROP TABLE transcode_entry_before;

-- [sync|rebuildable] The preview of one device's next sync, made again whenever it is wanted. What a run does is in library.db.
CREATE TABLE sync_plan (
  id                INTEGER PRIMARY KEY,
  target_pid        BLOB NOT NULL UNIQUE CHECK (length(target_pid) = 16),   -- public ID of the library's sync_target
  plan_revision     INTEGER NOT NULL CHECK (plan_revision > 0),             -- moves only when the plan's inputs do: the library, the settings, the inventory
  inputs_hash       BLOB NOT NULL CHECK (length(inputs_hash) = 32),         -- what it was worked out from, to tell whether it still holds
  library_revision  INTEGER NOT NULL,
  basis             TEXT NOT NULL CHECK (basis IN ('live', 'last_seen')),   -- from an inventory of this session, or the last one taken
  fits              INTEGER NOT NULL CHECK (fits IN (0, 1)),
  summary_json      TEXT NOT NULL CHECK (json_valid(summary_json)),
  made_at_ms        INTEGER NOT NULL
) STRICT;

-- [sync|rebuildable] One action of a preview, in the order it is listed.
CREATE TABLE sync_plan_action (
  id               INTEGER PRIMARY KEY,
  plan_id          INTEGER NOT NULL REFERENCES sync_plan(id) ON DELETE CASCADE,
  action_pid       BLOB NOT NULL CHECK (length(action_pid) = 16),
  ordinal          INTEGER NOT NULL CHECK (ordinal >= 0),
  kind             TEXT NOT NULL CHECK (kind IN ('add', 'replace', 'remove', 'conflict', 'blocked')),
  reason           TEXT NOT NULL CHECK (length(reason) > 0),
  source_pid       BLOB CHECK (length(source_pid) = 16),                    -- the sync source that claimed it
  appearance_pid   BLOB CHECK (length(appearance_pid) = 16),
  album_pid        BLOB CHECK (length(album_pid) = 16),                     -- what it is grouped under
  object_key       TEXT,                                                    -- its identity for the device's transport
  projection_key   BLOB CHECK (length(projection_key) = 32),
  bytes            INTEGER NOT NULL CHECK (bytes >= 0),
  exact            INTEGER NOT NULL CHECK (exact IN (0, 1)),                -- whether the bytes are known or an estimate
  detail_json      TEXT NOT NULL CHECK (json_valid(detail_json)),           -- what its row shows
  UNIQUE (plan_id, ordinal),
  UNIQUE (plan_id, action_pid)
) STRICT;

CREATE INDEX sync_plan_action_kind ON sync_plan_action (plan_id, kind, ordinal);

-- [sync|durable] Where a folder target is on this machine. The library knows it by its ID alone.
CREATE TABLE sync_root (
  id             INTEGER PRIMARY KEY,
  root_pid       BLOB NOT NULL UNIQUE CHECK (length(root_pid) = 16),
  path           TEXT NOT NULL UNIQUE CHECK (length(path) > 0),   -- absolute
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
) STRICT;
