-- SQLite validates triggers on other tables when it renames the replacement.
DROP TRIGGER history_adjustment_kind;
DROP TRIGGER import_run_stream_kind;
DROP TRIGGER device_endpoint_unchanged_after_observation;
DROP TRIGGER device_no_delete_after_history;

CREATE TABLE history_observation_new (
  id INTEGER PRIMARY KEY,
  public_uuid BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  endpoint_id INTEGER NOT NULL REFERENCES history_endpoint(id),
  external_key BLOB NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN (
    'capture', 'scrobble_import', 'stream_import', 'device_log',
    'device_counter', 'correction', 'test_import'
  )),
  source_item_id INTEGER REFERENCES source_item(id),
  listener_id INTEGER NOT NULL REFERENCES listener(id),
  captured_at_ms INTEGER NOT NULL,
  received_at_ms INTEGER NOT NULL,
  sent_at_ms INTEGER,
  sent_mono_ms INTEGER,
  sent_boot_id BLOB CHECK (length(sent_boot_id) = 16),
  clock_skew_ms INTEGER,
  zone_name TEXT,
  zone_basis TEXT NOT NULL CHECK (zone_basis IN ('captured', 'offset_only', 'none')),
  utc_offset_minutes INTEGER,
  local_date_ymd INTEGER,
  local_hour INTEGER,
  played_at_ms INTEGER,
  continues_external_key BLOB CHECK (length(continues_external_key) = 16),
  device_read_id INTEGER REFERENCES device_read(id),
  device_object_id INTEGER REFERENCES device_object(id),
  device_ended_at_ms INTEGER,
  host_zone TEXT CHECK (host_zone IS NULL OR length(host_zone) > 0),
  ingested_at_revision INTEGER NOT NULL,
  record_version INTEGER NOT NULL,
  record TEXT NOT NULL CHECK (json_valid(record)),
  rev INTEGER NOT NULL,
  UNIQUE (endpoint_id, external_key),
  CHECK (kind <> 'capture' OR source_item_id IS NOT NULL),
  CHECK (kind <> 'correction' OR source_item_id IS NULL),
  CHECK (kind = 'capture' OR continues_external_key IS NULL),
  CHECK ((kind IN ('device_log', 'device_counter')) = (device_read_id IS NOT NULL)),
  CHECK (kind = 'device_log' OR (device_ended_at_ms IS NULL AND host_zone IS NULL)),
  CHECK (kind <> 'device_counter' OR device_object_id IS NOT NULL),
  CHECK (kind <> 'device_log' OR device_object_id IS NULL OR source_item_id IS NOT NULL),
  CHECK (kind IN ('device_log', 'device_counter') OR device_object_id IS NULL),
  CHECK (kind NOT IN ('capture', 'scrobble_import', 'stream_import') OR played_at_ms IS NOT NULL),
  CHECK (kind NOT IN ('device_counter', 'correction') OR played_at_ms IS NULL),
  CHECK ((zone_basis = 'captured') = (zone_name IS NOT NULL)),
  CHECK (zone_basis <> 'offset_only' OR utc_offset_minutes IS NOT NULL)
) STRICT;

INSERT INTO history_observation_new SELECT * FROM history_observation;
DROP TABLE history_observation;
ALTER TABLE history_observation_new RENAME TO history_observation;

CREATE INDEX observation_time ON history_observation (kind, endpoint_id, played_at_ms);

CREATE INDEX observation_continuation ON history_observation (continues_external_key)
  WHERE continues_external_key IS NOT NULL;

CREATE INDEX observation_device_object ON history_observation (device_object_id)
  WHERE device_object_id IS NOT NULL;

CREATE INDEX history_observation_source_item ON history_observation (source_item_id);

CREATE TRIGGER history_observation_no_update
BEFORE UPDATE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: record a correction instead');
END;

CREATE TRIGGER history_observation_no_delete
BEFORE DELETE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: nothing is deleted');
END;

CREATE TRIGGER history_adjustment_kind
BEFORE INSERT ON history_adjustment
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'correction'
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment holds the detail of a correction and of nothing else');
END;

CREATE TRIGGER import_run_stream_kind
BEFORE INSERT ON import_run_stream
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'stream_import'
BEGIN
  SELECT RAISE(ABORT, 'import_run_stream holds streams and nothing else');
END;

CREATE TRIGGER device_endpoint_unchanged_after_observation
BEFORE UPDATE OF endpoint_id ON device
WHEN NEW.endpoint_id IS NOT OLD.endpoint_id
  AND (
    EXISTS (
      SELECT 1 FROM device_object so
      WHERE so.device_id = NEW.id
        AND (EXISTS (SELECT 1 FROM history_observation ho WHERE ho.device_object_id = so.id)
          OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.device_object_id = so.id))
    )
    OR (OLD.endpoint_id IS NOT NULL
        AND EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.endpoint_id = OLD.endpoint_id))
    OR (OLD.endpoint_id IS NOT NULL AND NEW.endpoint_id IS NOT NULL
        AND EXISTS (SELECT 1 FROM device_read dr WHERE dr.endpoint_id = OLD.endpoint_id))
  )
BEGIN
  SELECT RAISE(ABORT, 'a device endpoint cannot change once observations or device reads reference it');
END;

CREATE TRIGGER device_no_delete_after_history
BEFORE DELETE ON device
WHEN EXISTS (
    SELECT 1 FROM device_object so
    WHERE so.device_id = OLD.id
      AND (EXISTS (SELECT 1 FROM history_observation ho WHERE ho.device_object_id = so.id)
        OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.device_object_id = so.id))
  )
  OR (OLD.endpoint_id IS NOT NULL AND (
    EXISTS (SELECT 1 FROM device_read dr WHERE dr.endpoint_id = OLD.endpoint_id)
    OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.endpoint_id = OLD.endpoint_id)
  ))
BEGIN
  SELECT RAISE(ABORT, 'a device endpoint cannot change once observations or device reads reference it');
END;

CREATE TRIGGER history_observation_device_read_matches
BEFORE INSERT ON history_observation
WHEN NEW.kind IN ('device_log', 'device_counter') AND NOT EXISTS (
  SELECT 1 FROM device_read r
  WHERE r.id = NEW.device_read_id
    AND r.kind = CASE NEW.kind WHEN 'device_log' THEN 'log' ELSE 'counter' END
    AND r.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device observation must reference a matching device_read of its endpoint');
END;

CREATE TRIGGER history_observation_counter_play_of_its_object
BEFORE INSERT ON history_observation
WHEN NEW.kind = 'device_counter' AND NOT EXISTS (
  SELECT 1 FROM device_object so
  JOIN device st ON st.id = so.device_id
  WHERE so.id = NEW.device_object_id
    AND so.source_item_id IS NEW.source_item_id
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a counter play is of its device_object''s file, at its target''s endpoint');
END;

CREATE TRIGGER history_observation_device_log_of_its_object
BEFORE INSERT ON history_observation
WHEN NEW.kind = 'device_log' AND NEW.device_object_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM device_object so
  JOIN device st ON st.id = so.device_id
  WHERE so.id = NEW.device_object_id
    AND NEW.source_item_id IS NOT NULL
    AND so.source_item_id = NEW.source_item_id
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device_log play with a device_object must match its source_item and target endpoint');
END;
