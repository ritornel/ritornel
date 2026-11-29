-- =============================================================================
-- Ritornel server.db, migration 0005: a player for each network device a hub
-- drives, beside the server's own. A queue entry, a session and a staged
-- listen each say which player they are of, and a staged listen says what it
-- was rendered on. See "Queue and session" and "Recording a listen" in
-- docs/internals/playback.md.
--
-- What is here already is the server's own player's, whose ID is the
-- server's. A staged listen names that server. A queue entry and a session
-- take it from server_identity. A server records its identity before it has
-- a player, so a database with either and no identity is not one a server
-- left: the migration stops there and changes nothing.
--
-- A new required column is a table made again. Each is copied aside, dropped,
-- made under its own name and filled from the copy, with every ID kept.
--
-- This file is never edited once it has shipped: the runner keeps a checksum
-- of every migration it applied and refuses to start if one has changed. A
-- change to the schema is a new numbered file.
-- =============================================================================

CREATE TEMP TABLE unowned (found INTEGER NOT NULL);
CREATE TEMP TRIGGER unowned_stops BEFORE INSERT ON unowned WHEN NEW.found > 0
BEGIN
  SELECT RAISE(ABORT, 'a queue or a playback session with no server identity to give it to');
END;
INSERT INTO unowned
SELECT (SELECT count(*) FROM queue_entry) + (SELECT count(*) FROM playback_session)
WHERE NOT EXISTS (SELECT 1 FROM server_identity WHERE id = 1);
DROP TABLE unowned;

CREATE TABLE queue_entry_before AS SELECT * FROM queue_entry;
CREATE TABLE playback_session_before AS SELECT * FROM playback_session;
CREATE TABLE listen_staging_before AS SELECT * FROM listen_staging;
DROP TABLE playback_session;
DROP TABLE queue_entry;
DROP TABLE listen_staging;

-- [playback|durable] One entry in a player's queue: a track appearance and why it was queued. It never names a file. A move between two players of this server puts the same entry in both queues until the source lets its own go, so an entry's ID is its queue's alone.
CREATE TABLE queue_entry (
  id                   INTEGER PRIMARY KEY,
  player_pid           BLOB NOT NULL CHECK (length(player_pid) = 16),         -- the player whose queue it is in
  public_id            BLOB NOT NULL CHECK (length(public_id) = 16),          -- the contract's entryId, which an entry keeps as it moves to another player's queue
  appearance_pid       BLOB NOT NULL CHECK (length(appearance_pid) = 16),     -- public ID of a library track appearance
  position             INTEGER NOT NULL,                                      -- queue order
  shuffle_position     INTEGER,                                               -- the stored play order while shuffle is on
  context_kind         TEXT NOT NULL CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_ref          BLOB CHECK (length(context_ref) = 16),                 -- public ID of the release, artist, playlist, definition or agent session
  added_by_session_id  INTEGER REFERENCES session(id),
  failed_reason        TEXT,                                                  -- 'unsupported_format', 'no_copy_reachable', 'file_changed', ...
  added_at_ms          INTEGER NOT NULL,
  UNIQUE (player_pid, public_id),
  UNIQUE (player_pid, id)   -- what a session's entry is checked against
) STRICT;

CREATE INDEX queue_entry_player ON queue_entry (player_pid, position);

INSERT INTO queue_entry (
  id, player_pid, public_id, appearance_pid, position, shuffle_position, context_kind,
  context_ref, added_by_session_id, failed_reason, added_at_ms
)
SELECT
  b.id, i.server_id, b.public_id, b.appearance_pid, b.position, b.shuffle_position,
  b.context_kind, b.context_ref, b.added_by_session_id, b.failed_reason, b.added_at_ms
FROM queue_entry_before b JOIN server_identity i ON i.id = 1
ORDER BY b.id;

DROP TABLE queue_entry_before;

-- [playback|durable] One player's session, saved so a restart restores it paused. A player that has never been used has no row.
CREATE TABLE playback_session (
  id                INTEGER PRIMARY KEY,
  player_pid        BLOB NOT NULL UNIQUE CHECK (length(player_pid) = 16),   -- the player it is of: this server's own is the server's ID
  queue_revision    INTEGER NOT NULL DEFAULT 0,                -- bumped by every queue edit, in the same transaction
  state_revision    INTEGER NOT NULL DEFAULT 0,                -- stamps the playback state sent to clients
  current_entry_id  INTEGER,                                   -- one of this player's own entries
  position_ms       INTEGER NOT NULL DEFAULT 0,                -- saved with each listen checkpoint
  resume_listen_pid BLOB CHECK (length(resume_listen_pid) = 16),   -- the listen a resume of this track would continue; set when a listen ends by crash or shutdown mid-track, kept after that listen is delivered, cleared when the track finishes or the entry changes
  volume            REAL NOT NULL DEFAULT 1.0 CHECK (volume BETWEEN 0 AND 1),   -- the player's own gain
  muted             INTEGER NOT NULL DEFAULT 0 CHECK (muted IN (0, 1)),
  shuffle           INTEGER NOT NULL DEFAULT 0 CHECK (shuffle IN (0, 1)),
  repeat            TEXT NOT NULL DEFAULT 'off' CHECK (repeat IN ('off', 'all', 'one')),
  listener_pid      BLOB CHECK (length(listener_pid) = 16),    -- the listener set on the player
  updated_at_ms     INTEGER NOT NULL,
  FOREIGN KEY (player_pid, current_entry_id) REFERENCES queue_entry (player_pid, id)
) STRICT;

INSERT INTO playback_session (
  id, player_pid, queue_revision, state_revision, current_entry_id, position_ms,
  resume_listen_pid, volume, muted, shuffle, repeat, listener_pid, updated_at_ms
)
SELECT
  b.id, i.server_id, b.queue_revision, b.state_revision, b.current_entry_id, b.position_ms,
  b.resume_listen_pid, b.volume, b.muted, b.shuffle, b.repeat, b.listener_pid,
  b.updated_at_ms
FROM playback_session_before b JOIN server_identity i ON i.id = 1;

DROP TABLE playback_session_before;

-- [playback|durable] One listen while it is open and until the hub acknowledges it: written at the first frame heard, checkpointed every 5 seconds, then delivered once. It mirrors observation_listen in library.db, field for field, with public IDs where that table has keys.
-- The envelope's send stamps (wall clock, monotonic clock, boot ID) are not columns: every send, retries included, takes them afresh.
CREATE TABLE listen_staging (
  id                        INTEGER PRIMARY KEY,
  listen_id                 BLOB NOT NULL UNIQUE CHECK (length(listen_id) = 16),   -- a UUIDv7; becomes the history source key
  queue_entry_pid           BLOB CHECK (length(queue_entry_pid) = 16),     -- the queue entry it was heard from, by public ID, so the entry can go while the listen waits. NULL only for a listen staged, and closed, before the entry was kept
  listener_pid              BLOB NOT NULL CHECK (length(listener_pid) = 16),       -- the listener set on the player
  actor_session_id          INTEGER REFERENCES session(id),                        -- the client session that queued the track
  played_on_server_pid      BLOB NOT NULL CHECK (length(played_on_server_pid) = 16),   -- the server whose player it is: this server's ID
  player_pid                BLOB NOT NULL CHECK (length(player_pid) = 16),         -- the player that made the sound: this server's own is the server's ID
  appearance_pid            BLOB NOT NULL CHECK (length(appearance_pid) = 16),     -- what was queued; history keeps it as a hint only
  asset_pid                 BLOB NOT NULL CHECK (length(asset_pid) = 16),          -- the asset that played
  copy_kind                 TEXT NOT NULL CHECK (copy_kind IN ('master', 'derived', 'stream_master', 'stream_transcode')),
  device_kind               TEXT CHECK (device_kind IN ('computer', 'phone', 'tablet', 'watch', 'speaker', 'tv', 'car', 'console', 'group', 'other')),   -- the hardware the sound came out of, where the player says
  via                       TEXT CHECK (via IN ('app', 'web', 'cast', 'connect', 'airplay', 'upnp', 'other')),   -- how that hardware played it, where the player says
  source_item_pid           BLOB NOT NULL CHECK (length(source_item_pid) = 16),    -- the master behind the copy, written when the track starts
  source_revision_no        INTEGER NOT NULL CHECK (source_revision_no > 0),
  started_at_utc_ms         INTEGER NOT NULL,
  zone_name                 TEXT,                                                  -- this server's IANA zone at the start
  started_mono_ms           INTEGER NOT NULL,                                      -- this server's monotonic clock, one that keeps counting during sleep
  boot_id                   BLOB NOT NULL CHECK (length(boot_id) = 16),            -- the boot that clock counts from: the machine's, or this server's run where the machine's could not be read
  start_reason              TEXT NOT NULL CHECK (start_reason IN ('user_pick', 'auto_advance', 'repeat', 'resume')),
  continues_listen_id       BLOB CHECK (length(continues_listen_id) = 16),         -- the listen this one resumes after a restart
  start_position_ms         INTEGER NOT NULL CHECK (start_position_ms >= 0),
  track_duration_ms         INTEGER NOT NULL CHECK (track_duration_ms >= 0),
  ms_played                 INTEGER NOT NULL DEFAULT 0 CHECK (ms_played >= 0),     -- frames handed to the output, as time
  heard_ranges_json         TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(heard_ranges_json)),   -- merged, with no cap on how many
  heard_ranges_approximate  INTEGER NOT NULL DEFAULT 0 CHECK (heard_ranges_approximate IN (0, 1)),   -- neighbours were joined to keep them under the cap; once set, never cleared
  max_position_ms           INTEGER NOT NULL DEFAULT 0 CHECK (max_position_ms >= 0),
  seek_count                INTEGER NOT NULL DEFAULT 0 CHECK (seek_count >= 0),
  pause_count               INTEGER NOT NULL DEFAULT 0 CHECK (pause_count >= 0),
  context_kind              TEXT NOT NULL CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_ref               BLOB CHECK (length(context_ref) = 16),
  shuffle                   INTEGER NOT NULL CHECK (shuffle IN (0, 1)),
  checkpoint_position_ms    INTEGER NOT NULL CHECK (checkpoint_position_ms >= 0),   -- where the track was at the last checkpoint: where a listen a crash left open ended
  checkpoint_at_ms          INTEGER NOT NULL,                                      -- the wall clock at the last checkpoint
  checkpoint_mono_ms        INTEGER,                                               -- the monotonic clock then. NULL only for a listen staged before the clock was kept
  end_position_ms           INTEGER CHECK (end_position_ms >= 0),
  end_reason                TEXT CHECK (end_reason IN ('finished', 'next', 'previous', 'jump', 'replaced', 'removed', 'stopped', 'error', 'output_lost', 'shutdown', 'crash')),
  ended_at_utc_ms           INTEGER,                                               -- NULL while open; an open row found at start is closed as 'crash'
  ended_mono_ms             INTEGER,                                               -- the monotonic clock at the end; for a crash, the last checkpoint's
  CHECK ((ended_at_utc_ms IS NULL) = (end_reason IS NULL)),
  CHECK ((ended_at_utc_ms IS NULL) = (end_position_ms IS NULL)),
  CHECK (ended_at_utc_ms IS NOT NULL OR ended_mono_ms IS NULL)
) STRICT;

INSERT INTO listen_staging (
  id, listen_id, queue_entry_pid, listener_pid, actor_session_id, played_on_server_pid,
  player_pid, appearance_pid, asset_pid, copy_kind, device_kind, via, source_item_pid,
  source_revision_no, started_at_utc_ms, zone_name, started_mono_ms, boot_id, start_reason,
  continues_listen_id, start_position_ms, track_duration_ms, ms_played, heard_ranges_json,
  heard_ranges_approximate, max_position_ms, seek_count, pause_count, context_kind,
  context_ref, shuffle, checkpoint_position_ms, checkpoint_at_ms, checkpoint_mono_ms,
  end_position_ms, end_reason, ended_at_utc_ms, ended_mono_ms
)
SELECT
  b.id, b.listen_id, b.queue_entry_pid, b.listener_pid, b.actor_session_id,
  b.played_on_server_pid, b.played_on_server_pid, b.appearance_pid, b.asset_pid,
  b.copy_kind, NULL, NULL, b.source_item_pid, b.source_revision_no, b.started_at_utc_ms,
  b.zone_name, b.started_mono_ms, b.boot_id, b.start_reason, b.continues_listen_id,
  b.start_position_ms, b.track_duration_ms, b.ms_played, b.heard_ranges_json,
  b.heard_ranges_approximate, b.max_position_ms, b.seek_count, b.pause_count,
  b.context_kind, b.context_ref, b.shuffle, b.checkpoint_position_ms, b.checkpoint_at_ms,
  b.checkpoint_mono_ms, b.end_position_ms, b.end_reason, b.ended_at_utc_ms, b.ended_mono_ms
FROM listen_staging_before b
ORDER BY b.id;

DROP TABLE listen_staging_before;

-- A player has one listen open at most.
CREATE UNIQUE INDEX listen_staging_open ON listen_staging (player_pid)
  WHERE ended_at_utc_ms IS NULL;

-- The snapshot of a queue taken for a move is kept by the player it was taken
-- from, so that what another player does leaves it. The last move loaded is
-- named by the player it was loaded into, so that each keeps its receipt.
CREATE TEMP TABLE named (player TEXT, command TEXT);
INSERT INTO named
SELECT substr(p, 1, 8) || '-' || substr(p, 9, 4) || '-' || substr(p, 13, 4) || '-'
       || substr(p, 17, 4) || '-' || substr(p, 21),
       substr(c, 1, 8) || '-' || substr(c, 9, 4) || '-' || substr(c, 13, 4) || '-'
       || substr(c, 17, 4) || '-' || substr(c, 21)
FROM (
  SELECT lower(hex(server_id)) AS p,
         (SELECT lower(hex(command_id)) FROM command_receipt
          WHERE method = 'link.handoff.load' ORDER BY id DESC LIMIT 1) AS c
  FROM server_identity WHERE id = 1
);

UPDATE server_setting
SET key = 'handoff.take.' || (SELECT player FROM named) || '.'
          || substr(key, length('handoff.take.') + 1)
WHERE key GLOB 'handoff.take.*' AND EXISTS (SELECT 1 FROM named);

INSERT INTO server_setting (key, value_json)
SELECT 'handoff.load.' || player, json_quote(command) FROM named WHERE command IS NOT NULL;

DROP TABLE named;
