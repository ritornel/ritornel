-- server.db as v0.1 left it: the schema after its six migrations, as SQLite
-- kept it (copied from v0.1's schema/server.sql, without SQLite's own
-- sqlite_sequence, which the AUTOINCREMENT table makes). Tests build invented
-- v0.1 databases from it.
--
-- Migrations, each with the SHA-256 recorded when it is applied. A checksum
-- that changes here means a migration that has shipped was edited.
--   0001_server  dcd8fce9c43a2974357d2bcb8f016bde876f16f86ec8437e2786de62803ae0c7
--   0002_hub_link  dd4608c7904bfdcf0e97bd4fef1a83f0f77051bb90189b6a7e9dccd467984cdb
--   0003_transcode_cache  6d3ebee8a3899432d24eb529c7e10fa14a0945e4a3259a65d030c64443a44dab
--   0004_session_permissions  932cbd123e4d7bba619aa88c22613c5d6b3170ae62fdbdafe80cf253b7efc523
--   0005_multi_player  5bacdc73b7ca8be387f8004234788156fc06d54475a67debad1e3f873a14afb5
--   0006_portable_sync  2bda51e08b29521a249794dc486f4e057ad7bade0b392540e16d855ee258b1d1

CREATE TABLE schema_migration (
  version        INTEGER PRIMARY KEY,
  name           TEXT NOT NULL,
  checksum       BLOB NOT NULL,
  applied_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE server_identity (
  id             INTEGER PRIMARY KEY CHECK (id = 1),
  server_id      BLOB NOT NULL CHECK (length(server_id) = 16),
  signing_key    BLOB NOT NULL CHECK (length(signing_key) = 32),   -- Ed25519 private key; never leaves this file
  public_key     BLOB NOT NULL CHECK (length(public_key) = 32),    -- what clients and peers pin
  name           TEXT NOT NULL,
  role           TEXT NOT NULL DEFAULT 'unassigned' CHECK (role IN ('unassigned', 'hub', 'satellite')),   -- this server's own claim; the library's pointer decides
  library_id     BLOB CHECK (length(library_id) = 16),             -- the library it claims or is linked to
  created_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE server_setting (
  id          INTEGER PRIMARY KEY,
  key         TEXT NOT NULL UNIQUE,
  value_json  TEXT NOT NULL
) STRICT;

CREATE TABLE session (
  id                  INTEGER PRIMARY KEY,
  public_id           BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the actor on every command this session sends
  subject_kind        TEXT NOT NULL CHECK (subject_kind IN ('person', 'agent', 'server')),
  label               TEXT NOT NULL,                                         -- display text; never decides access
  listener_pid        BLOB CHECK (length(listener_pid) = 16),                -- public ID of a library listener
  kind                TEXT NOT NULL CHECK (kind IN ('full', 'limited')),     -- 'limited' may read the library and control playback, and may change or delete nothing
  token_hash          BLOB NOT NULL UNIQUE,                                  -- hash of the session token
  media_token_hash    BLOB UNIQUE,                                           -- hash of the media-only token from media.token (contract.md)
  created_at_ms       INTEGER NOT NULL,
  revoked_at_ms       INTEGER                                                -- sessions end by revocation, not by time
, peer_server_pid BLOB CHECK (peer_server_pid IS NULL OR length(peer_server_pid) = 16), peer_public_key BLOB CHECK (peer_public_key IS NULL OR length(peer_public_key) = 32), role TEXT CHECK (
  role IS NULL OR role IN ('owner', 'personal', 'player', 'guest', 'monitor')
), permissions_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(permissions_json))) STRICT;

CREATE TABLE root (
  id             INTEGER PRIMARY KEY,
  name           TEXT NOT NULL UNIQUE,   -- matches library_root.name for this server in library.db
  abs_path       TEXT NOT NULL,
  created_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE command_receipt (
  id                   INTEGER PRIMARY KEY,
  command_id           BLOB NOT NULL UNIQUE CHECK (length(command_id) = 16),
  request_fingerprint  BLOB NOT NULL,
  method               TEXT NOT NULL,
  result_json          TEXT NOT NULL,
  created_at_ms        INTEGER NOT NULL
) STRICT;

CREATE TABLE job (
  id                      INTEGER PRIMARY KEY,
  public_id               BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  kind                    TEXT NOT NULL,                              -- 'scan', 'rebuild_history', ...
  dedupe_key              TEXT,                                       -- for example the root name, so one root has one active scan
  target_kind             TEXT,                                       -- what its events invalidate, for example 'source'
  target_pid              BLOB CHECK (length(target_pid) = 16),
  params_json             TEXT NOT NULL,
  state                   TEXT NOT NULL DEFAULT 'queued' CHECK (state IN ('queued', 'running', 'cancelling', 'succeeded', 'failed', 'cancelled')),
  claimed_boot_id         BLOB CHECK (length(claimed_boot_id) = 16),  -- a claim from another boot is requeued at start
  heartbeat_at_ms         INTEGER,
  step                    INTEGER NOT NULL DEFAULT 0,                 -- each library write's 16-byte command ID is derived from the job's ID and this number
  checkpoint_json         TEXT,
  cancel_requested_at_ms  INTEGER,
  done                    INTEGER NOT NULL DEFAULT 0,
  total                   INTEGER,                                    -- NULL while unknown
  bytes                   INTEGER NOT NULL DEFAULT 0,
  failed_count            INTEGER NOT NULL DEFAULT 0,
  skipped_count           INTEGER NOT NULL DEFAULT 0,
  current_label           TEXT,
  error_json              TEXT,
  created_by_session_id   INTEGER REFERENCES session(id),
  created_at_ms           INTEGER NOT NULL,
  started_at_ms           INTEGER,
  finished_at_ms          INTEGER
) STRICT;

CREATE UNIQUE INDEX job_active_dedupe
  ON job (kind, dedupe_key)
  WHERE dedupe_key IS NOT NULL AND state IN ('queued', 'running', 'cancelling');

CREATE TABLE job_item (
  id          INTEGER PRIMARY KEY,
  job_id      INTEGER NOT NULL REFERENCES job(id),
  item_ref    TEXT NOT NULL,   -- what the item was, for example a root-relative path
  state       TEXT NOT NULL CHECK (state IN ('succeeded', 'failed', 'skipped')),
  detail_json TEXT
) STRICT;

CREATE TABLE outbox (
  id                  INTEGER PRIMARY KEY,
  kind                TEXT NOT NULL,   -- 'history.ingest' in M1
  dedupe_key          BLOB NOT NULL,   -- for a listen, listen_staging.listen_id, which is also the history source key
  attempts            INTEGER NOT NULL DEFAULT 0,
  next_attempt_at_ms  INTEGER NOT NULL,
  last_error          TEXT,
  created_at_ms       INTEGER NOT NULL,
  UNIQUE (kind, dedupe_key)
) STRICT;

CREATE TABLE service_session (
  id                  INTEGER PRIMARY KEY,
  service             TEXT NOT NULL UNIQUE CHECK (service IN ('lastfm')),
  account_pid         BLOB NOT NULL CHECK (length(account_pid) = 16),   -- the service_account in library.db
  account_name        TEXT NOT NULL,                                    -- as the service spells it
  session_key         TEXT NOT NULL,                                    -- a secret: never logged, never sent to a client
  subscriber          INTEGER NOT NULL CHECK (subscriber IN (0, 1)),
  signed_in_at_ms     INTEGER NOT NULL,
  scrobble_from_ms    INTEGER,                                          -- plays from this time on are sent; NULL sends none
  sign_in_again       INTEGER NOT NULL DEFAULT 0 CHECK (sign_in_again IN (0, 1))   -- the service refused the session; nothing is sent until a new sign-in
) STRICT;

CREATE TABLE hub_link (
  id                 INTEGER PRIMARY KEY CHECK (id = 1),
  hub_server_id      BLOB NOT NULL CHECK (length(hub_server_id) = 16),
  hub_public_key     BLOB NOT NULL CHECK (length(hub_public_key) = 32),   -- checked against the descriptor's proof on every connection
  hub_name           TEXT NOT NULL,                                       -- untrusted display text
  library_id         BLOB NOT NULL CHECK (length(library_id) = 16),
  hub_epoch          INTEGER NOT NULL,
  routes_json        TEXT NOT NULL CHECK (json_valid(routes_json)),       -- ["192.168.1.20:4747", ...], tried in order
  token              TEXT NOT NULL,                                       -- the link session's token at the hub: a secret, never logged
  linked_at_ms       INTEGER NOT NULL
) STRICT;

CREATE TABLE transcode_pin (
  id INTEGER PRIMARY KEY,
  entry_id INTEGER NOT NULL REFERENCES transcode_entry(id) ON DELETE CASCADE,
  pin_id BLOB NOT NULL CHECK (length(pin_id) = 16),
  boot_id BLOB NOT NULL CHECK (length(boot_id) = 16),
  owner_kind TEXT NOT NULL CHECK (owner_kind IN ('sync_batch', 'http_transfer', 'ab_session')),
  created_at_ms INTEGER NOT NULL,
  UNIQUE(entry_id, pin_id)
) STRICT;

CREATE INDEX transcode_pin_owner ON transcode_pin(pin_id);

CREATE TABLE transcode_size_hint (
  id INTEGER PRIMARY KEY,
  cache_key TEXT NOT NULL UNIQUE CHECK (length(cache_key) = 64 AND cache_key NOT GLOB '*[^0-9a-f]*'),
  size_bytes INTEGER NOT NULL CHECK (size_bytes > 0)
) STRICT;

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

CREATE UNIQUE INDEX listen_staging_open ON listen_staging (player_pid)
  WHERE ended_at_utc_ms IS NULL;

CREATE TABLE transcode_entry (
  id              INTEGER PRIMARY KEY,
  cache_key       TEXT NOT NULL UNIQUE CHECK (length(cache_key) = 64 AND cache_key NOT GLOB '*[^0-9a-f]*'),
  codec           TEXT NOT NULL CHECK (length(codec) > 0),
  size_bytes      INTEGER NOT NULL CHECK (size_bytes > 0),
  file_hash       BLOB NOT NULL CHECK (length(file_hash) = 32),
  sampled_hash    BLOB NOT NULL CHECK (length(sampled_hash) = 32),
  created_at_ms   INTEGER NOT NULL,
  last_used_at_ms INTEGER NOT NULL
) STRICT;

CREATE INDEX transcode_lru ON transcode_entry (last_used_at_ms, id);

CREATE TABLE sync_plan (
  id                INTEGER PRIMARY KEY AUTOINCREMENT,
  target_pid        BLOB NOT NULL UNIQUE CHECK (length(target_pid) = 16),   -- public ID of the library's sync_target
  inputs_hash       BLOB NOT NULL CHECK (length(inputs_hash) = 32),         -- what it was worked out from, to tell whether it still holds
  library_revision  INTEGER NOT NULL,
  basis             TEXT NOT NULL CHECK (basis IN ('live', 'last_seen')),   -- from an inventory of this session, or the last one taken
  fits              INTEGER NOT NULL CHECK (fits IN (0, 1)),
  summary_json      TEXT NOT NULL CHECK (json_valid(summary_json)),
  made_at_ms        INTEGER NOT NULL
) STRICT;


CREATE TABLE sync_target_cache (
  target_pid      BLOB PRIMARY KEY CHECK (length(target_pid) = 16),
  room_json       TEXT NOT NULL CHECK (json_valid(room_json)),
  wanted_json     TEXT NOT NULL CHECK (json_valid(wanted_json)),
  updated_at_ms   INTEGER NOT NULL
) STRICT;

CREATE TABLE sync_plan_action (
  id               INTEGER PRIMARY KEY,
  plan_id          INTEGER NOT NULL REFERENCES sync_plan(id) ON DELETE CASCADE,
  action_pid       BLOB NOT NULL CHECK (length(action_pid) = 16),
  ordinal          INTEGER NOT NULL CHECK (ordinal >= 0),
  kind             TEXT NOT NULL CHECK (length(kind) > 0),
  reason           TEXT NOT NULL CHECK (length(reason) > 0),
  rule_pid         BLOB CHECK (length(rule_pid) = 16),                      -- the sync rule that claimed it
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

CREATE TABLE sync_choice (
  target_pid      BLOB NOT NULL CHECK (length(target_pid) = 16),
  action_pid      BLOB NOT NULL CHECK (length(action_pid) = 16),
  sync_object_id  INTEGER NOT NULL,
  signature       TEXT NOT NULL,
  choice          TEXT NOT NULL CHECK (choice IN ('keep_library', 'keep_device', 'skip')),
  updated_at_ms   INTEGER NOT NULL,
  PRIMARY KEY (target_pid, action_pid)
) STRICT;

CREATE TABLE sync_eject (
  target_pid     BLOB PRIMARY KEY CHECK (length(target_pid) = 16),
  ejected_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE sync_eject_open (
  command_id  BLOB NOT NULL CHECK (length(command_id) = 16),
  target_pid  BLOB NOT NULL CHECK (length(target_pid) = 16),
  PRIMARY KEY (command_id, target_pid)
) STRICT;

CREATE INDEX sync_eject_open_target ON sync_eject_open (target_pid);

CREATE TABLE sync_root (
  id             INTEGER PRIMARY KEY,
  root_pid       BLOB NOT NULL UNIQUE CHECK (length(root_pid) = 16),
  path           TEXT NOT NULL UNIQUE CHECK (length(path) > 0),   -- absolute
  created_at_ms  INTEGER NOT NULL,
  updated_at_ms  INTEGER NOT NULL
) STRICT;
