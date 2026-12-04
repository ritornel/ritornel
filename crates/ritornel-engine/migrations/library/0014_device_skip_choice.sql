-- Move persistent device skip choices and clean-eject timestamps into
-- library.db, and fold device_counter_observed into sync_object.last_observed_at_ms.

-- [sync|decision] Conflicts the owner chose to skip on a device: outlives
-- ephemeral sync previews until the object on the device changes or ends.
CREATE TABLE device_skip_choice (
  id             INTEGER PRIMARY KEY,
  target_id      INTEGER NOT NULL REFERENCES sync_target(id) ON DELETE CASCADE,
  action_pid     BLOB NOT NULL CHECK (length(action_pid) = 16),
  sync_object_id INTEGER NOT NULL REFERENCES sync_object(id),
  signature      TEXT NOT NULL CHECK (length(signature) > 0),
  updated_at_ms  INTEGER NOT NULL,
  rev            INTEGER NOT NULL,
  FOREIGN KEY (sync_object_id, target_id) REFERENCES sync_object (id, target_id),
  UNIQUE (target_id, action_pid)
) STRICT;

CREATE INDEX device_skip_choice_target ON device_skip_choice (target_id, updated_at_ms, action_pid);

-- Clean-eject timestamp folded from server.db's sync_eject onto sync_target.
ALTER TABLE sync_target ADD COLUMN ejected_at_ms INTEGER;

-- Fold 1:1 device_counter_observed sidecar into sync_object.last_observed_at_ms.
ALTER TABLE sync_object ADD COLUMN last_observed_at_ms INTEGER;

DROP TRIGGER sync_object_ends_once;

UPDATE sync_object
SET last_observed_at_ms = (
  SELECT dco.observed_at_ms
  FROM device_counter_observed dco
  WHERE dco.sync_object_id = sync_object.id
)
WHERE EXISTS (
  SELECT 1 FROM device_counter_observed dco WHERE dco.sync_object_id = sync_object.id
);

CREATE TRIGGER sync_object_ends_once
BEFORE UPDATE ON sync_object
WHEN OLD.ended_at_ms IS NOT NULL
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
  OR (NEW.ended_at_ms IS NULL AND NEW.last_observed_at_ms IS OLD.last_observed_at_ms)
  OR (NEW.last_observed_at_ms IS NOT OLD.last_observed_at_ms
      AND (NEW.last_observed_at_ms IS NULL
           OR (OLD.last_observed_at_ms IS NOT NULL
               AND NEW.last_observed_at_ms < OLD.last_observed_at_ms)))
BEGIN
  SELECT RAISE(ABORT, 'a sync_object changes only by ending once or advancing last_observed_at_ms');
END;

DROP TABLE device_counter_observed;
