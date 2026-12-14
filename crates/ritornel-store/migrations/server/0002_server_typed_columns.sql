-- Move entity-owned state out of server_setting and remove the i64::MAX
-- quarantine sentinel from observation_outbox.next_attempt_at_ms.

-- 1. observation_outbox: target library, explicit quarantine timestamp,
--    shutdown handoff monotonic timestamp, and listener-clear resume guard.
ALTER TABLE observation_outbox
  ADD COLUMN target_library_uuid BLOB
  CHECK (target_library_uuid IS NULL OR length(target_library_uuid) = 16);

ALTER TABLE observation_outbox
  ADD COLUMN quarantined_at_ms INTEGER;

ALTER TABLE observation_outbox
  ADD COLUMN handoff_mono_ms INTEGER;

ALTER TABLE observation_outbox
  ADD COLUMN resume_cleared INTEGER NOT NULL DEFAULT 0
  CHECK (resume_cleared IN (0, 1));

DROP INDEX observation_outbox_due;
CREATE INDEX observation_outbox_due
  ON observation_outbox (next_attempt_at_ms, id)
  WHERE next_attempt_at_ms IS NOT NULL AND quarantined_at_ms IS NULL;

UPDATE observation_outbox
SET target_library_uuid = unhex(
  substr(s.value_json, 2, 8) || substr(s.value_json, 11, 4)
  || substr(s.value_json, 16, 4) || substr(s.value_json, 21, 4)
  || substr(s.value_json, 26, 12)
)
FROM server_setting AS s
WHERE s.key = 'outbox.library.' || hex(observation_outbox.observation_uuid)
  AND typeof(s.value_json) = 'text'
  AND length(s.value_json) = 38
  AND s.value_json = lower(s.value_json)
  AND substr(s.value_json, 1, 1) = '"'
  AND substr(s.value_json, 10, 1) = '-'
  AND substr(s.value_json, 15, 1) = '-'
  AND substr(s.value_json, 20, 1) = '-'
  AND substr(s.value_json, 25, 1) = '-'
  AND substr(s.value_json, 38, 1) = '"'
  AND length(unhex(
    substr(s.value_json, 2, 8) || substr(s.value_json, 11, 4)
    || substr(s.value_json, 16, 4) || substr(s.value_json, 21, 4)
    || substr(s.value_json, 26, 12)
  )) = 16;

-- Keep listens with unreadable library affinity markers withheld instead of
-- leaving target_library_uuid NULL (which would deliver to any linked library).
UPDATE observation_outbox
SET quarantined_at_ms = coalesce(quarantined_at_ms, queued_at_ms, ended_at_ms, 0),
    last_error = coalesce(last_error, 'invalid library affinity marker in server_setting')
WHERE target_library_uuid IS NULL
  AND EXISTS (
    SELECT 1 FROM server_setting AS s
    WHERE s.key = 'outbox.library.' || hex(observation_outbox.observation_uuid)
  );

UPDATE observation_outbox
SET resume_cleared = 1
FROM server_setting AS s
WHERE s.key GLOB 'playback.cleared.*'
  AND length(s.key) = 53
  AND length(unhex(substr(s.key, 18), '-')) = 16
  AND observation_outbox.observation_uuid = unhex(substr(s.key, 18), '-');

UPDATE observation_outbox
SET handoff_mono_ms = CAST(s.value_json AS INTEGER)
FROM server_setting AS s
WHERE s.key GLOB 'handoff.shutdown.*'
  AND length(s.key) = 53
  AND length(unhex(substr(s.key, 18), '-')) = 16
  AND observation_outbox.observation_uuid = unhex(substr(s.key, 18), '-')
  AND typeof(s.value_json) = 'text'
  AND CAST(CAST(s.value_json AS INTEGER) AS TEXT) = s.value_json;

UPDATE observation_outbox
SET quarantined_at_ms = coalesce(queued_at_ms, ended_at_ms, 0),
    next_attempt_at_ms = coalesce(queued_at_ms, ended_at_ms, 0)
WHERE next_attempt_at_ms = 9223372036854775807;

-- 2. service_session: scrobbling place binding and first refusal timestamp.
ALTER TABLE service_session
  ADD COLUMN scrobbling_place_json TEXT
  CHECK (scrobbling_place_json IS NULL OR json_valid(scrobbling_place_json));

ALTER TABLE service_session
  ADD COLUMN refused_at_ms INTEGER;

UPDATE service_session
SET scrobbling_place_json = s.value_json
FROM server_setting AS s
WHERE s.key = service_session.service || '.scrobbling_place'
  AND json_valid(s.value_json);

UPDATE service_session
SET refused_at_ms = CAST(s.value_json AS INTEGER)
FROM server_setting AS s
WHERE service_session.sign_in_again = 1
  AND s.key = service_session.service || '.refused_at_ms'
  AND typeof(s.value_json) = 'text'
  AND CAST(CAST(s.value_json AS INTEGER) AS TEXT) = s.value_json;

-- 3. session: peer player membership on active link sessions.
ALTER TABLE session
  ADD COLUMN peer_has_player INTEGER NOT NULL DEFAULT 0
  CHECK (peer_has_player IN (0, 1));

UPDATE session
SET peer_has_player = 1
WHERE peer_server_uuid IS NOT NULL
  AND revoked_at_ms IS NULL
  AND EXISTS (
    SELECT 1 FROM server_setting
    WHERE key = 'player.' || hex(session.peer_server_uuid)
  );

-- 4. command_receipt: typed retention flag, job link, player scope, and
--    pending move journal payload.
ALTER TABLE command_receipt
  ADD COLUMN retained INTEGER NOT NULL DEFAULT 0
  CHECK (retained IN (0, 1));

ALTER TABLE command_receipt
  ADD COLUMN job_id INTEGER REFERENCES job(id) ON DELETE SET NULL;

ALTER TABLE command_receipt
  ADD COLUMN player_uuid BLOB
  CHECK (player_uuid IS NULL OR length(player_uuid) = 16);

ALTER TABLE command_receipt
  ADD COLUMN pending_move_json TEXT
  CHECK (pending_move_json IS NULL OR json_valid(pending_move_json));

CREATE INDEX command_receipt_retained
  ON command_receipt (method, player_uuid)
  WHERE retained = 1;

CREATE INDEX command_receipt_pending_move
  ON command_receipt (command_uuid)
  WHERE pending_move_json IS NOT NULL;

UPDATE command_receipt
SET retained = 1
WHERE method = 'link.renew';

UPDATE command_receipt
SET job_id = j.id
FROM job AS j
WHERE length(command_receipt.result_json) = 36
  AND length(unhex(command_receipt.result_json, '-')) = 16
  AND j.public_uuid = unhex(command_receipt.result_json, '-');

UPDATE command_receipt
SET pending_move_json = s.value_json,
    retained = 1
FROM server_setting AS s
WHERE s.key GLOB 'move.*'
  AND length(s.key) = 41
  AND length(unhex(substr(s.key, 6), '-')) = 16
  AND command_receipt.command_uuid = unhex(substr(s.key, 6), '-')
  AND command_receipt.method = 'playback.move'
  AND json_valid(s.value_json);

UPDATE command_receipt
SET player_uuid = unhex(substr(s.key, 14, 36), '-'),
    result_json = s.value_json,
    retained = 1
FROM server_setting AS s
WHERE s.key GLOB 'handoff.take.*'
  AND length(s.key) = 86
  AND substr(s.key, 50, 1) = '.'
  AND length(unhex(substr(s.key, 14, 36), '-')) = 16
  AND length(unhex(substr(s.key, 51, 36), '-')) = 16
  AND command_receipt.command_uuid = unhex(substr(s.key, 51, 36), '-')
  AND command_receipt.method = 'link.handoff.take';

UPDATE command_receipt
SET player_uuid = unhex(
  substr(s.key, 14, 8) || substr(s.key, 23, 4)
  || substr(s.key, 28, 4) || substr(s.key, 33, 4)
  || substr(s.key, 38, 12)
),
    retained = 1
FROM server_setting AS s
WHERE s.key GLOB 'handoff.load.*'
  AND length(s.key) = 49
  AND s.key = lower(s.key)
  AND substr(s.key, 22, 1) = '-'
  AND substr(s.key, 27, 1) = '-'
  AND substr(s.key, 32, 1) = '-'
  AND substr(s.key, 37, 1) = '-'
  AND length(unhex(
    substr(s.key, 14, 8) || substr(s.key, 23, 4)
    || substr(s.key, 28, 4) || substr(s.key, 33, 4)
    || substr(s.key, 38, 12)
  )) = 16
  AND typeof(s.value_json) = 'text'
  AND length(s.value_json) = 38
  AND s.value_json = lower(s.value_json)
  AND substr(s.value_json, 1, 1) = '"'
  AND substr(s.value_json, 10, 1) = '-'
  AND substr(s.value_json, 15, 1) = '-'
  AND substr(s.value_json, 20, 1) = '-'
  AND substr(s.value_json, 25, 1) = '-'
  AND substr(s.value_json, 38, 1) = '"'
  AND length(unhex(
    substr(s.value_json, 2, 8) || substr(s.value_json, 11, 4)
    || substr(s.value_json, 16, 4) || substr(s.value_json, 21, 4)
    || substr(s.value_json, 26, 12)
  )) = 16
  AND command_receipt.command_uuid = unhex(
    substr(s.value_json, 2, 8) || substr(s.value_json, 11, 4)
    || substr(s.value_json, 16, 4) || substr(s.value_json, 21, 4)
    || substr(s.value_json, 26, 12)
  )
  AND command_receipt.method = 'link.handoff.load';

-- 5. Remove migrated entity-owned KV rows from server_setting, leaving
--    server-wide scalar settings and cross-database recovery journals untouched.
DELETE FROM server_setting
WHERE key GLOB 'outbox.library.*'
   OR key GLOB 'playback.cleared.*'
   OR key GLOB 'handoff.shutdown.*'
   OR key GLOB '*.scrobbling_place'
   OR key GLOB '*.refused_at_ms'
   OR key GLOB 'player.*'
   OR key GLOB 'handoff.load.*'
   OR key GLOB 'handoff.take.*'
   OR key GLOB 'move.*';
