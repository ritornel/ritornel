-- =============================================================================
-- Ritornel library.db, migration 0012: the ReplayGain each file was tagged
-- with, the players and folders the library is synced to, and the play logs
-- read from them. See "Portable sync" in docs/internals/schema.md.
--
-- Nothing already here is made again or changed: every table is new.
--
-- This file is never edited once it has shipped: the runner keeps a checksum
-- of every migration it applied and refuses to start if one has changed. A
-- change to the schema is a new numbered file.
-- =============================================================================

-- [evidence|rebuildable] The ReplayGain tags of one revision of a file. A revision is immutable, so what is read of it later is a row beside it. No row: not yet read. A row of nothing but NULLs: read, and the file has none.
CREATE TABLE revision_replay_gain (
  revision_id    INTEGER PRIMARY KEY REFERENCES source_item_revision(id),
  track_gain_db  REAL,
  track_peak     REAL,   -- a fraction of full scale
  album_gain_db  REAL,
  album_peak     REAL,
  rev            INTEGER NOT NULL
) STRICT;

-- [sync|durable] One player or folder, from the first time it is seen. Forgetting marks it and never deletes it.
CREATE TABLE sync_target (
  id                 INTEGER PRIMARY KEY,
  public_id          BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's deviceId
  kind               TEXT NOT NULL CHECK (length(kind) > 0),
  family             TEXT NOT NULL CHECK (length(family) > 0),              -- 'folder', 'rockbox'
  removable          INTEGER NOT NULL CHECK (removable IN (0, 1)),          -- a player or a folder on a removable volume, not an always-present folder
  name               TEXT NOT NULL CHECK (length(name) > 0),
  icon_key           TEXT,                                                  -- NULL: the family's default for the model
  setup              TEXT NOT NULL CHECK (setup IN ('new', 'ignored', 'ready', 'forgotten')),
  listener_id        INTEGER REFERENCES listener(id),                       -- whose plays its plays are
  endpoint_id        INTEGER REFERENCES history_endpoint(id),               -- of kind 'device_log': the log its plays are read from

  -- Policy, by value, so that it means the same wherever the library goes.
  format_json        TEXT NOT NULL CHECK (json_valid(format_json)),         -- the encoder's settings themselves, never a profile's name
  folder_purpose     TEXT CHECK (folder_purpose IS NULL OR length(folder_purpose) > 0),
  cover_px           INTEGER CHECK (cover_px > 0),                          -- NULL: no picture
  id3v1              INTEGER NOT NULL CHECK (id3v1 IN (0, 1)),
  layout             TEXT NOT NULL CHECK (length(layout) > 0),
  music_root         TEXT NOT NULL,                                         -- under the storage root
  reserve_bytes      INTEGER CHECK (reserve_bytes >= 0),                    -- NULL: the larger of 1% and 256 MB
  limit_bytes        INTEGER CHECK (limit_bytes > 0),                       -- an always-present folder's cap
  when_full          TEXT NOT NULL CHECK (when_full IN ('ask', 'fill')),
  on_connect         TEXT CHECK (on_connect IN ('nothing', 'ask', 'sync')),
  on_library_change  TEXT CHECK (on_library_change IN ('nothing', 'sync')),
  read_plays         INTEGER NOT NULL CHECK (read_plays IN (0, 1)),
  scrobble_plays     INTEGER NOT NULL CHECK (scrobble_plays IN (0, 1)),
  log_clock          TEXT CHECK (log_clock IN ('local', 'utc')),            -- NULL where the device keeps no play log
  remind_after_days  INTEGER CHECK (remind_after_days > 0),                 -- NULL: never
  rules_revision     INTEGER NOT NULL DEFAULT 0 CHECK (rules_revision >= 0),-- moves whenever sync_rule rows for this target change

  -- As last seen.
  write_bps          INTEGER CHECK (write_bps > 0),                         -- the write speed last measured
  capacity_bytes     INTEGER CHECK (capacity_bytes >= 0),
  free_bytes         INTEGER CHECK (free_bytes >= 0),
  probe_json         TEXT CHECK (json_valid(probe_json)),                   -- the probe as the device gave it
  last_read_at_ms    INTEGER,
  created_at_ms      INTEGER NOT NULL,
  forgotten_at_ms    INTEGER,
  rev                INTEGER NOT NULL,
  CHECK (kind <> 'player' OR (removable = 1 AND folder_purpose IS NULL)),
  CHECK (removable = 0 OR limit_bytes IS NULL),
  CHECK ((removable = 1) = (on_connect IS NOT NULL)),
  CHECK ((removable = 0) = (on_library_change IS NOT NULL)),
  CHECK (endpoint_id IS NULL OR log_clock IS NOT NULL),
  CHECK ((setup = 'forgotten') = (forgotten_at_ms IS NOT NULL))
) STRICT;

-- A log is read for one target at a time. A forgotten one keeps its endpoint.
CREATE UNIQUE INDEX sync_target_endpoint ON sync_target (endpoint_id)
  WHERE endpoint_id IS NOT NULL AND setup <> 'forgotten';

-- [sync|durable] How one transport knows a target again.
CREATE TABLE sync_target_identity (
  id               INTEGER PRIMARY KEY,
  target_id        INTEGER NOT NULL REFERENCES sync_target(id),
  transport        TEXT NOT NULL CHECK (length(transport) > 0),
  volume_serial    TEXT,                                              -- the filesystem's own
  volume_bytes     INTEGER CHECK (volume_bytes > 0),
  partition_id     TEXT,
  host_server_id   INTEGER REFERENCES server(id),                     -- the server an always-present folder is on
  root_pid         BLOB CHECK (length(root_pid) = 16),                -- a folder's, opaque: its path is in the host's server.db
  relative_path    TEXT,                                              -- a removable folder's path on its volume
  first_seen_at_ms INTEGER NOT NULL,
  last_seen_at_ms  INTEGER NOT NULL,
  rev              INTEGER NOT NULL,
  CHECK ((volume_serial IS NULL) = (volume_bytes IS NULL)),
  CHECK ((transport = 'folder') = (root_pid IS NOT NULL)),
  CHECK (transport <> 'mass_storage' OR (volume_serial IS NOT NULL AND relative_path IS NULL)),
  -- A folder is either always present on one server or at a path on a volume.
  CHECK (transport <> 'folder' OR (volume_serial IS NULL) = (relative_path IS NULL)),
  CHECK (transport <> 'folder' OR volume_serial IS NOT NULL OR host_server_id IS NOT NULL)
) STRICT;

CREATE INDEX sync_target_identity_target ON sync_target_identity (target_id);
CREATE INDEX sync_target_identity_volume ON sync_target_identity (volume_serial) WHERE volume_serial IS NOT NULL;
CREATE UNIQUE INDEX sync_target_identity_root ON sync_target_identity (root_pid) WHERE root_pid IS NOT NULL;

-- [sync|durable] One lifetime of a target's storage. A marker that is gone or names another root ends it.
CREATE TABLE sync_target_epoch (
  id              INTEGER PRIMARY KEY,
  target_id       INTEGER NOT NULL REFERENCES sync_target(id),
  number          INTEGER NOT NULL CHECK (number > 0),
  root_pid        BLOB NOT NULL UNIQUE CHECK (length(root_pid) = 16),   -- as the marker names it
  started_at_ms   INTEGER NOT NULL,
  ended_at_ms     INTEGER,
  rev             INTEGER NOT NULL,
  UNIQUE (target_id, number),
  UNIQUE (id, target_id)
) STRICT;

CREATE UNIQUE INDEX sync_target_epoch_open ON sync_target_epoch (target_id) WHERE ended_at_ms IS NULL;

-- [sync|durable] One rule of what a target holds, always holds or excludes, evaluated afresh for each plan.
CREATE TABLE sync_rule (
  id          INTEGER PRIMARY KEY,
  public_id   BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),     -- the contract's ruleId
  target_id   INTEGER NOT NULL REFERENCES sync_target(id),
  role        TEXT NOT NULL CHECK (role IN ('in_order', 'always', 'exclude')),
  position    INTEGER NOT NULL CHECK (position >= 0),
  query_json  TEXT NOT NULL CHECK (json_valid(query_json)),            -- a saved list query: its kind, its order, and its filter with the version it was written in
  unit        TEXT NOT NULL CHECK (unit IN ('albums', 'tracks')),
  row_limit   INTEGER CHECK (row_limit > 0),                           -- the first so many in the query's order
  rev         INTEGER NOT NULL,
  UNIQUE (target_id, position)
) STRICT;

-- [sync|durable] One lifetime of a file Ritornel wrote and verified. It ends when the file is replaced, removed or no longer managed, and is kept so that a path's past holders stay known.
CREATE TABLE sync_object (
  id                  INTEGER PRIMARY KEY,
  target_id           INTEGER NOT NULL REFERENCES sync_target(id),
  epoch_id            INTEGER NOT NULL,
  appearance_id       INTEGER NOT NULL REFERENCES track_appearance(id),
  source_item_id      INTEGER NOT NULL REFERENCES source_item(id),
  source_revision_id  INTEGER NOT NULL,
  object_key          TEXT NOT NULL CHECK (length(object_key) > 0),        -- a path under the storage root, or a persistent object ID
  projection_key      BLOB NOT NULL CHECK (length(projection_key) = 32),
  size_bytes          INTEGER NOT NULL CHECK (size_bytes >= 0),
  sampled_hash        BLOB NOT NULL CHECK (length(sampled_hash) = 32),
  file_hash           BLOB NOT NULL CHECK (length(file_hash) = 32),
  written_at_ms       INTEGER NOT NULL,                                    -- both times by the hub's clock
  ended_at_ms         INTEGER,
  end_reason          TEXT CHECK (end_reason IN ('replaced', 'removed', 'missing', 'unmanaged', 'epoch_ended', 'forgotten')),
  rev                 INTEGER NOT NULL,
  FOREIGN KEY (epoch_id, target_id) REFERENCES sync_target_epoch (id, target_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (id, target_id),
  CHECK ((ended_at_ms IS NULL) = (end_reason IS NULL))
) STRICT;

CREATE UNIQUE INDEX sync_object_live ON sync_object (epoch_id, object_key) WHERE ended_at_ms IS NULL;
CREATE INDEX sync_object_epoch_held ON sync_object (epoch_id, object_key, written_at_ms, id);
CREATE INDEX sync_object_appearance ON sync_object (appearance_id);

CREATE TRIGGER sync_object_ends_once
BEFORE UPDATE ON sync_object
WHEN OLD.ended_at_ms IS NOT NULL
  OR NEW.ended_at_ms IS NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.target_id IS NOT OLD.target_id
  OR NEW.epoch_id IS NOT OLD.epoch_id
  OR NEW.appearance_id IS NOT OLD.appearance_id
  OR NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.source_revision_id IS NOT OLD.source_revision_id
  OR NEW.object_key IS NOT OLD.object_key
  OR NEW.projection_key IS NOT OLD.projection_key
  OR NEW.size_bytes IS NOT OLD.size_bytes
  OR NEW.sampled_hash IS NOT OLD.sampled_hash
  OR NEW.file_hash IS NOT OLD.file_hash
  OR NEW.written_at_ms IS NOT OLD.written_at_ms
BEGIN
  SELECT RAISE(ABORT, 'a sync_object changes only by ending, once');
END;

CREATE TRIGGER sync_object_no_delete
BEFORE DELETE ON sync_object
BEGIN
  SELECT RAISE(ABORT, 'sync_object is kept: end it instead');
END;

-- [sync|rebuildable] The files in a target's music root that Ritornel did not write, as the last inventory saw them.
CREATE TABLE sync_unmanaged (
  id          INTEGER PRIMARY KEY,
  target_id   INTEGER NOT NULL REFERENCES sync_target(id),
  path        TEXT NOT NULL,                       -- under the storage root
  size_bytes  INTEGER NOT NULL CHECK (size_bytes >= 0),
  mtime_ms    INTEGER,
  rev         INTEGER NOT NULL,
  UNIQUE (target_id, path)
) STRICT;

-- [sync|durable] One run of a target. At most one is open for each.
CREATE TABLE sync_run (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),    -- the contract's runId
  target_id         INTEGER NOT NULL REFERENCES sync_target(id),
  command_id        BLOB NOT NULL UNIQUE CHECK (length(command_id) = 16),   -- made from the job's, so that a retry of either finds the other
  job_pid           BLOB NOT NULL CHECK (length(job_pid) = 16),
  host_server_id    INTEGER NOT NULL REFERENCES server(id),
  session_pid       BLOB CHECK (length(session_pid) = 16),                  -- the device session that is open, a boot's own
  epoch_id          INTEGER,                                                -- NULL until a first sync adopts the target
  inventory_pid     BLOB CHECK (length(inventory_pid) = 16),                -- the inventory every write stands on
  inventory_at_ms   INTEGER,
  plan_revision     INTEGER NOT NULL CHECK (plan_revision > 0),
  library_revision  INTEGER NOT NULL,
  begin_again       INTEGER NOT NULL CHECK (begin_again IN (0, 1)),
  accept_cut        INTEGER NOT NULL CHECK (accept_cut IN (0, 1)),
  skip_retags       INTEGER NOT NULL CHECK (skip_retags IN (0, 1)),
  expected_marker   TEXT CHECK (json_valid(expected_marker)),               -- written here before it is written to the device
  actions_total     INTEGER NOT NULL DEFAULT 0 CHECK (actions_total >= 0),
  actions_done      INTEGER NOT NULL DEFAULT 0 CHECK (actions_done >= 0),
  actions_failed    INTEGER NOT NULL DEFAULT 0 CHECK (actions_failed >= 0),
  bytes_total       INTEGER NOT NULL DEFAULT 0 CHECK (bytes_total >= 0),
  bytes_done        INTEGER NOT NULL DEFAULT 0 CHECK (bytes_done >= 0),
  plays_read        INTEGER NOT NULL DEFAULT 0 CHECK (plays_read >= 0),
  probe_json        TEXT CHECK (json_valid(probe_json)),                    -- as the device gave it
  last_step         TEXT CHECK (last_step IS NULL OR last_step IN ('read', 'plan', 'begin_again', 'copy', 'finish')),
  outcome           TEXT CHECK (outcome IN ('complete', 'cut_off', 'failed_in_part', 'failed', 'stopped', 'not_started')),
  error_code        TEXT,
  error_detail      TEXT,
  opened_at_ms      INTEGER NOT NULL,
  ended_at_ms       INTEGER,
  rev               INTEGER NOT NULL,
  FOREIGN KEY (epoch_id, target_id) REFERENCES sync_target_epoch (id, target_id),
  UNIQUE (id, target_id),
  CHECK ((outcome IS NULL) = (ended_at_ms IS NULL)),
  CHECK ((inventory_pid IS NULL) = (inventory_at_ms IS NULL)),
  CHECK (error_detail IS NULL OR error_code IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX sync_run_open ON sync_run (target_id) WHERE ended_at_ms IS NULL;
CREATE INDEX sync_run_target ON sync_run (target_id, opened_at_ms);

-- [sync|durable] One frozen action of a run, written before the device is asked for it: what it may destroy, what it must leave, and what became of it.
CREATE TABLE sync_action (
  id                    INTEGER PRIMARY KEY,
  public_id             BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's actionId
  run_id                INTEGER NOT NULL,
  target_id             INTEGER NOT NULL,
  ordinal               INTEGER NOT NULL CHECK (ordinal >= 0),
  kind                  TEXT NOT NULL CHECK (length(kind) > 0),
  reason                TEXT NOT NULL CHECK (length(reason) > 0),
  rule_pid              BLOB CHECK (length(rule_pid) = 16),                    -- the sync_rule that claimed it, which may since be gone
  appearance_id         INTEGER REFERENCES track_appearance(id),
  source_item_id        INTEGER,                                               -- the master its file is made from, and the revision of it
  source_revision_id    INTEGER,
  object_id             INTEGER,                                               -- the lifetime it ends
  object_key            TEXT,
  projection_key        BLOB CHECK (length(projection_key) = 32),
  expect_old_bytes      INTEGER CHECK (expect_old_bytes >= 0),                 -- what it may destroy
  expect_old_sampled    BLOB CHECK (length(expect_old_sampled) = 32),
  expect_new_bytes      INTEGER CHECK (expect_new_bytes >= 0),                 -- what it must leave
  expect_new_hash       BLOB CHECK (length(expect_new_hash) = 32),
  expect_new_sampled    BLOB CHECK (length(expect_new_sampled) = 32),
  bytes                 INTEGER NOT NULL CHECK (bytes >= 0),                   -- as planned
  choice                TEXT CHECK (choice IN ('keep_library', 'keep_device', 'skip')),
  state                 TEXT NOT NULL CHECK (state IN ('planned', 'issued', 'done', 'failed', 'conflict', 'skipped')),
  error_code            TEXT,
  error_detail          TEXT,
  detail_json           TEXT NOT NULL CHECK (json_valid(detail_json)),         -- what its row shows
  issued_at_ms          INTEGER,
  ended_at_ms           INTEGER,
  rev                   INTEGER NOT NULL,
  FOREIGN KEY (run_id, target_id) REFERENCES sync_run (id, target_id),
  FOREIGN KEY (object_id, target_id) REFERENCES sync_object (id, target_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (run_id, ordinal),
  CHECK ((source_item_id IS NULL) = (source_revision_id IS NULL)),
  CHECK ((expect_old_bytes IS NULL) = (expect_old_sampled IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_hash IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_sampled IS NULL)),
  -- Nothing is asked of a device before the hub has said exactly what it may destroy and what it must leave.
  CHECK (state NOT IN ('issued', 'done') OR (issued_at_ms IS NOT NULL AND object_key IS NOT NULL)),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('replace', 'remove') OR expect_old_bytes IS NOT NULL),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace') OR expect_new_bytes IS NOT NULL),
  -- What a file left in doubt is recorded by, once it is found to be what was meant.
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace')
         OR (appearance_id IS NOT NULL AND source_item_id IS NOT NULL AND projection_key IS NOT NULL))
) STRICT;

CREATE INDEX sync_action_state ON sync_action (run_id, state, ordinal);

-- [history|durable] One read of one log, with the clocks it was read by. A read at attach has no run.
CREATE TABLE device_log_read (
  id               INTEGER PRIMARY KEY,
  endpoint_id      INTEGER NOT NULL REFERENCES history_endpoint(id),
  log_name         TEXT NOT NULL CHECK (length(log_name) > 0),
  generation       INTEGER NOT NULL CHECK (generation > 0),
  file_hash        BLOB NOT NULL CHECK (length(file_hash) = 32),
  file_bytes       INTEGER NOT NULL CHECK (file_bytes >= 0),
  read_at_ms       INTEGER NOT NULL,                               -- the hub's clock
  host_server_id   INTEGER NOT NULL REFERENCES server(id),
  device_clock_ms  INTEGER,                                        -- as the device showed it, where it showed one
  host_clock_ms    INTEGER,                                        -- the host's at that moment
  host_zone        TEXT CHECK (host_zone IS NULL OR length(host_zone) > 0), -- the host's IANA time zone when read; NULL when unknown
  rev              INTEGER NOT NULL,
  UNIQUE (id, endpoint_id, log_name, generation),
  CHECK ((device_clock_ms IS NULL) = (host_clock_ms IS NULL))
) STRICT;

CREATE INDEX device_log_read_log ON device_log_read (endpoint_id, log_name, generation);

-- [history|durable] The bytes a read added to a generation of a log, verbatim.
CREATE TABLE device_log_segment (
  id           INTEGER PRIMARY KEY,
  read_id      INTEGER NOT NULL,
  endpoint_id  INTEGER NOT NULL,
  log_name     TEXT NOT NULL,
  generation   INTEGER NOT NULL,
  byte_offset  INTEGER NOT NULL CHECK (byte_offset >= 0),
  bytes        BLOB NOT NULL CHECK (length(bytes) > 0),
  rev          INTEGER NOT NULL,
  FOREIGN KEY (read_id, endpoint_id, log_name, generation)
    REFERENCES device_log_read (id, endpoint_id, log_name, generation),
  UNIQUE (endpoint_id, log_name, generation, byte_offset)
) STRICT;

-- [history|durable] The detail of an observation of kind 'device_log': one line of a log.
CREATE TABLE observation_device_log (
  observation_id    INTEGER PRIMARY KEY REFERENCES history_observation(id),
  read_id           INTEGER NOT NULL REFERENCES device_log_read(id),            -- the read that brought the line in
  log_name          TEXT NOT NULL,
  generation        INTEGER NOT NULL CHECK (generation > 0),
  byte_offset       INTEGER NOT NULL CHECK (byte_offset >= 0),                  -- with the generation, the line's source key
  line_order        INTEGER NOT NULL CHECK (line_order >= 0),
  device_ended_at   INTEGER,                                                    -- when the play ended, as the device wrote it
  position_ms       INTEGER CHECK (position_ms >= 0),
  track_length_ms   INTEGER CHECK (track_length_ms >= 0),
  device_path       TEXT NOT NULL,
  sync_object_id    INTEGER REFERENCES sync_object(id),                         -- the lifetime that held the path then; NULL: matched to none
  possible_repeat   INTEGER NOT NULL CHECK (possible_repeat IN (0, 1)),         -- a line held before, whose time cannot tell a copy from a second play
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX observation_device_log_object ON observation_device_log (sync_object_id)
  WHERE sync_object_id IS NOT NULL;

CREATE TRIGGER observation_device_log_kind
BEFORE INSERT ON observation_device_log
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log holds the detail of a device log line and of nothing else');
END;

CREATE TRIGGER observation_device_log_of_its_read
BEFORE INSERT ON observation_device_log
WHEN NOT EXISTS (
  SELECT 1 FROM device_log_read r
  JOIN history_observation o ON o.endpoint_id = r.endpoint_id
  WHERE r.id = NEW.read_id AND o.id = NEW.observation_id
    AND r.log_name = NEW.log_name AND r.generation = NEW.generation
)
BEGIN
  SELECT RAISE(ABORT, 'a device log line is of the endpoint, log and generation its read was of');
END;

CREATE TRIGGER sync_target_endpoint_kind
BEFORE INSERT ON sync_target
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a sync target has the endpoint of a device log');
END;

CREATE TRIGGER sync_target_endpoint_stays_its_kind
BEFORE UPDATE OF endpoint_id ON sync_target
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a sync target has the endpoint of a device log');
END;

CREATE TRIGGER history_endpoint_device_log_stays
BEFORE UPDATE OF kind ON history_endpoint
WHEN OLD.kind = 'device_log' AND NEW.kind <> 'device_log'
  AND (EXISTS (SELECT 1 FROM sync_target WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_log_read WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint a device log is read from stays one');
END;

CREATE TRIGGER device_log_endpoint_kind
BEFORE INSERT ON device_log_read
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device log is read from an endpoint of its own kind');
END;

CREATE TRIGGER observation_device_log_no_update
BEFORE UPDATE ON observation_device_log
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log is immutable: nothing is changed');
END;

CREATE TRIGGER observation_device_log_no_delete
BEFORE DELETE ON observation_device_log
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log is immutable: nothing is deleted');
END;

CREATE TRIGGER device_log_read_no_update
BEFORE UPDATE ON device_log_read
BEGIN
  SELECT RAISE(ABORT, 'device_log_read is immutable: nothing is changed');
END;

CREATE TRIGGER device_log_read_no_delete
BEFORE DELETE ON device_log_read
BEGIN
  SELECT RAISE(ABORT, 'device_log_read is immutable: nothing is deleted');
END;

CREATE TRIGGER device_log_segment_no_update
BEFORE UPDATE ON device_log_segment
BEGIN
  SELECT RAISE(ABORT, 'device_log_segment is immutable: nothing is changed');
END;

CREATE TRIGGER device_log_segment_no_delete
BEFORE DELETE ON device_log_segment
BEGIN
  SELECT RAISE(ABORT, 'device_log_segment is immutable: nothing is deleted');
END;
