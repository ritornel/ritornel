-- MTP/Zune portable sync: MTP device identities, key-based unmanaged inventory,
-- in-place retag actions with carried usage, and immutable play-counter evidence.
--
-- No durable table is rebuilt. `sync_unmanaged` is rebuildable and is reshaped
-- in place while preserving its existing rows.

-- ---------------------------------------------------------------- MTP identity

ALTER TABLE sync_target_identity ADD COLUMN mtp_serial TEXT;
ALTER TABLE sync_target_identity ADD COLUMN usb_vid INTEGER;
ALTER TABLE sync_target_identity ADD COLUMN usb_pid INTEGER;

CREATE INDEX sync_target_identity_mtp ON sync_target_identity (mtp_serial)
  WHERE mtp_serial IS NOT NULL;

CREATE TRIGGER sync_target_identity_mtp_insert
BEFORE INSERT ON sync_target_identity
WHEN (NEW.transport = 'mtp') <> (NEW.mtp_serial IS NOT NULL AND length(NEW.mtp_serial) > 0)
  OR (NEW.transport <> 'mtp' AND (
        NEW.mtp_serial IS NOT NULL
     OR NEW.usb_vid IS NOT NULL
     OR NEW.usb_pid IS NOT NULL))
  OR (NEW.transport = 'mtp' AND (
        NEW.volume_serial IS NOT NULL
     OR NEW.volume_bytes IS NOT NULL
     OR NEW.partition_id IS NOT NULL
     OR NEW.root_pid IS NOT NULL
     OR NEW.relative_path IS NOT NULL
     OR NEW.usb_vid IS NULL))
  OR ((NEW.usb_vid IS NULL) <> (NEW.usb_pid IS NULL))
  OR (NEW.usb_vid IS NOT NULL AND (NEW.usb_vid < 0 OR NEW.usb_vid > 65535))
  OR (NEW.usb_pid IS NOT NULL AND (NEW.usb_pid < 0 OR NEW.usb_pid > 65535))
BEGIN
  SELECT RAISE(ABORT, 'an mtp identity requires mtp_serial and valid usb_vid/usb_pid, with no volume or folder columns');
END;

CREATE TRIGGER sync_target_identity_mtp_update
BEFORE UPDATE ON sync_target_identity
WHEN (NEW.transport = 'mtp') <> (NEW.mtp_serial IS NOT NULL AND length(NEW.mtp_serial) > 0)
  OR (NEW.transport <> 'mtp' AND (
        NEW.mtp_serial IS NOT NULL
     OR NEW.usb_vid IS NOT NULL
     OR NEW.usb_pid IS NOT NULL))
  OR (NEW.transport = 'mtp' AND (
        NEW.volume_serial IS NOT NULL
     OR NEW.volume_bytes IS NOT NULL
     OR NEW.partition_id IS NOT NULL
     OR NEW.root_pid IS NOT NULL
     OR NEW.relative_path IS NOT NULL
     OR NEW.usb_vid IS NULL))
  OR ((NEW.usb_vid IS NULL) <> (NEW.usb_pid IS NULL))
  OR (NEW.usb_vid IS NOT NULL AND (NEW.usb_vid < 0 OR NEW.usb_vid > 65535))
  OR (NEW.usb_pid IS NOT NULL AND (NEW.usb_pid < 0 OR NEW.usb_pid > 65535))
BEGIN
  SELECT RAISE(ABORT, 'an mtp identity requires mtp_serial and valid usb_vid/usb_pid, with no volume or folder columns');
END;

-- ------------------------------------------------------- key-based unmanaged
-- [sync|rebuildable]
-- Reshaped to key by `object_key` while keeping human-readable `display_path`.
-- Existing rows are preserved with `object_key = display_path = path`.

CREATE TABLE sync_unmanaged_v13 (
  id            INTEGER PRIMARY KEY,
  target_id     INTEGER NOT NULL REFERENCES sync_target(id),
  object_key    TEXT NOT NULL CHECK (length(object_key) > 0),   -- device object key (relative path or persistent object ID)
  display_path  TEXT NOT NULL,                                  -- path or title shown in the UI
  size_bytes    INTEGER NOT NULL CHECK (size_bytes >= 0),
  mtime_ms      INTEGER,
  rev           INTEGER NOT NULL,
  UNIQUE (target_id, object_key)
) STRICT;

INSERT INTO sync_unmanaged_v13 (id, target_id, object_key, display_path, size_bytes, mtime_ms, rev)
SELECT id, target_id, path, path, size_bytes, mtime_ms, rev
FROM sync_unmanaged
WHERE length(path) > 0;

DROP TABLE sync_unmanaged;
ALTER TABLE sync_unmanaged_v13 RENAME TO sync_unmanaged;

-- ------------------------------------------------- per-object observation timestamp
-- [sync|durable]
-- Latest timestamp at which each live managed `sync_object` was observed on a
-- counter-based player, so idle reconnects narrow future observation windows
-- only for objects actually present in that read without mutating `sync_object`.

CREATE TABLE device_counter_observed (
  sync_object_id  INTEGER PRIMARY KEY REFERENCES sync_object(id),
  observed_at_ms  INTEGER NOT NULL,
  rev             INTEGER NOT NULL
) STRICT;

-- ------------------------------------------------- retag & carried usage on sync_action

ALTER TABLE sync_action ADD COLUMN carry_play_count INTEGER CHECK (carry_play_count >= 0);
ALTER TABLE sync_action ADD COLUMN carry_rating INTEGER CHECK (carry_rating BETWEEN 0 AND 65535);

CREATE TRIGGER sync_action_retag_insert
BEFORE INSERT ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.appearance_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

CREATE TRIGGER sync_action_retag_update
BEFORE UPDATE ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.appearance_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

-- ----------------------------------------------- immutable play-counter evidence

-- [history|durable]
-- One read of a counter-based player's usage properties. Immutable.
CREATE TABLE device_counter_read (
  id              INTEGER PRIMARY KEY,
  endpoint_id     INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_at_ms      INTEGER NOT NULL,
  host_server_id  INTEGER NOT NULL REFERENCES server(id),
  rev             INTEGER NOT NULL
) STRICT;

CREATE INDEX device_counter_read_endpoint ON device_counter_read (endpoint_id, read_at_ms);

-- [history|durable]
-- Raw counter and rating state observed for one managed device object at write
-- time (`kind = 'written'`) or during a counter read (`kind = 'read'`). Immutable.
CREATE TABLE device_counter_snapshot (
  id              INTEGER PRIMARY KEY,
  endpoint_id     INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_id         INTEGER REFERENCES device_counter_read(id),
  sync_object_id  INTEGER NOT NULL REFERENCES sync_object(id),
  object_key      TEXT NOT NULL CHECK (length(object_key) > 0),
  kind            TEXT NOT NULL CHECK (kind IN ('written', 'read')),
  at_ms           INTEGER NOT NULL,
  play_count      INTEGER NOT NULL CHECK (play_count >= 0),
  rating          INTEGER NOT NULL CHECK (rating BETWEEN 0 AND 65535),
  rev             INTEGER NOT NULL,
  CHECK ((kind = 'read') = (read_id IS NOT NULL))
) STRICT;

CREATE INDEX device_counter_snapshot_key ON device_counter_snapshot (endpoint_id, object_key, id);

CREATE INDEX device_counter_snapshot_object ON device_counter_snapshot (sync_object_id);

CREATE UNIQUE INDEX device_counter_snapshot_read_key ON device_counter_snapshot (read_id, object_key)
  WHERE read_id IS NOT NULL;

-- [history|durable]
-- Detail of a `history_observation` (kind = 'device_log') derived from a
-- play-counter delta on a managed object. Immutable.
CREATE TABLE observation_device_counter (
  observation_id  INTEGER PRIMARY KEY REFERENCES history_observation(id),
  read_id         INTEGER NOT NULL REFERENCES device_counter_read(id),
  snapshot_id     INTEGER NOT NULL REFERENCES device_counter_snapshot(id),
  sync_object_id  INTEGER NOT NULL REFERENCES sync_object(id),
  object_key      TEXT NOT NULL CHECK (length(object_key) > 0),
  play_ordinal    INTEGER NOT NULL CHECK (play_ordinal >= 0),
  not_before_ms   INTEGER NOT NULL,
  not_after_ms    INTEGER NOT NULL,
  rev             INTEGER NOT NULL,
  CHECK (not_after_ms >= not_before_ms)
) STRICT;

CREATE INDEX observation_device_counter_object ON observation_device_counter (sync_object_id);

CREATE TRIGGER device_counter_read_endpoint_kind
BEFORE INSERT ON device_counter_read
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device counter read requires a device_log endpoint');
END;

CREATE TRIGGER device_counter_snapshot_endpoint_kind
BEFORE INSERT ON device_counter_snapshot
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot requires a device_log endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_read
BEFORE INSERT ON device_counter_snapshot
WHEN NEW.read_id IS NOT NULL
  AND (SELECT endpoint_id FROM device_counter_read WHERE id = NEW.read_id) IS NOT NEW.endpoint_id
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must share its read''s endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_object
BEFORE INSERT ON device_counter_snapshot
WHEN NOT EXISTS (
  SELECT 1 FROM sync_object so
  JOIN sync_target st ON st.id = so.target_id
  WHERE so.id = NEW.sync_object_id
    AND so.object_key = NEW.object_key
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must match its sync_object, target endpoint, and object_key');
END;

CREATE TRIGGER history_endpoint_device_counter_stays
BEFORE UPDATE OF kind ON history_endpoint
WHEN OLD.kind = 'device_log' AND NEW.kind <> 'device_log'
  AND (EXISTS (SELECT 1 FROM device_counter_read WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_counter_snapshot WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint with device counter reads or snapshots stays a device_log endpoint');
END;

CREATE TRIGGER observation_device_counter_kind
BEFORE INSERT ON observation_device_counter
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter holds the detail of a device_log observation and of nothing else');
END;

CREATE TRIGGER observation_device_counter_of_its_read
BEFORE INSERT ON observation_device_counter
WHEN NOT EXISTS (
  SELECT 1 FROM device_counter_read r
  JOIN device_counter_snapshot s ON s.id = NEW.snapshot_id
  JOIN history_observation o ON o.id = NEW.observation_id
  JOIN sync_object so ON so.id = NEW.sync_object_id
  JOIN sync_target st ON st.id = so.target_id
  WHERE r.id = NEW.read_id
    AND s.read_id = r.id
    AND s.endpoint_id = r.endpoint_id
    AND s.sync_object_id = NEW.sync_object_id
    AND s.object_key = NEW.object_key
    AND so.object_key = NEW.object_key
    AND st.endpoint_id = r.endpoint_id
    AND o.endpoint_id = r.endpoint_id
    AND o.source_item_id = so.source_item_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter observation must match its read, snapshot, sync_object, source_item, endpoint, and object_key');
END;

CREATE TRIGGER device_counter_read_no_update
BEFORE UPDATE ON device_counter_read
BEGIN
  SELECT RAISE(ABORT, 'device_counter_read is immutable: nothing is changed');
END;

CREATE TRIGGER device_counter_read_no_delete
BEFORE DELETE ON device_counter_read
BEGIN
  SELECT RAISE(ABORT, 'device_counter_read is immutable: nothing is deleted');
END;

CREATE TRIGGER device_counter_snapshot_no_update
BEFORE UPDATE ON device_counter_snapshot
BEGIN
  SELECT RAISE(ABORT, 'device_counter_snapshot is immutable: nothing is changed');
END;

CREATE TRIGGER device_counter_snapshot_no_delete
BEFORE DELETE ON device_counter_snapshot
BEGIN
  SELECT RAISE(ABORT, 'device_counter_snapshot is immutable: nothing is deleted');
END;

CREATE TRIGGER observation_device_counter_no_update
BEFORE UPDATE ON observation_device_counter
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter is immutable: nothing is changed');
END;

CREATE TRIGGER observation_device_counter_no_delete
BEFORE DELETE ON observation_device_counter
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter is immutable: nothing is deleted');
END;
