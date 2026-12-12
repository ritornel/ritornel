ALTER TABLE history_delivery
  ADD COLUMN scrobble_observation_id INTEGER REFERENCES history_observation(id);

ALTER TABLE history_delivery ADD COLUMN send_revision INTEGER;

-- A later answer or retry decision may have advanced rev past the send.
-- Use it as a conservative bound for assigning new echoes. A restore can
-- also have recorded an acceptance without ever dispatching a request.
UPDATE history_delivery SET send_revision = rev
WHERE attempts > 0 OR state IN ('sending', 'unknown')
   OR (state = 'accepted' AND detail IS NOT
       'the service had it already when the library was restored');

CREATE UNIQUE INDEX history_delivery_scrobble ON history_delivery (scrobble_observation_id)
  WHERE scrobble_observation_id IS NOT NULL;

CREATE TRIGGER history_delivery_scrobble_insert
BEFORE INSERT ON history_delivery
WHEN NEW.scrobble_observation_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM history_observation
  WHERE id = NEW.scrobble_observation_id
    AND kind = 'scrobble_import' AND endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a delivery can only claim a scrobble from its own endpoint');
END;

CREATE TRIGGER history_delivery_scrobble_update
BEFORE UPDATE OF scrobble_observation_id, endpoint_id ON history_delivery
WHEN NEW.scrobble_observation_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM history_observation
  WHERE id = NEW.scrobble_observation_id
    AND kind = 'scrobble_import' AND endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a delivery can only claim a scrobble from its own endpoint');
END;

-- Count eligible pairs in both directions before choosing any. A genuine
-- echo received before the last legacy update is indistinguishable from
-- pre-send evidence. Leave it unclaimed. Withdrawals and restore decisions
-- instead used imports already present at the time of that decision.
WITH candidates AS (
  SELECT d.id AS delivery, o.id AS scrobble,
         count(*) OVER (PARTITION BY d.id) AS imports,
         count(*) OVER (PARTITION BY o.id) AS deliveries
  FROM history_delivery AS d
  CROSS JOIN history_observation AS o
    ON o.kind = 'scrobble_import' AND o.endpoint_id = d.endpoint_id
   AND o.played_at_ms >= (d.sent_at_s - 1) * 1000
   AND o.played_at_ms < (d.sent_at_s + 2) * 1000
  WHERE CASE
    WHEN d.state = 'withdrawn' THEN
      d.detail = 'the account already has this play from another player'
      AND o.ingested_at_revision <= d.rev
    WHEN o.played_at_ms <> d.sent_at_s * 1000 THEN 0
    WHEN d.state = 'accepted'
         AND d.detail = 'the service had it already when the library was restored'
      THEN o.ingested_at_revision <= d.rev
    WHEN d.state IN ('sending', 'accepted', 'unknown') THEN
      o.ingested_at_revision > d.send_revision
    ELSE 0
  END
    AND (scrobble_matches(o.id, o.record, d.artist, d.title)
      OR (d.state = 'accepted'
          AND scrobble_matches(o.id, o.record, d.accepted_artist, d.accepted_title)))
)
UPDATE history_delivery
SET scrobble_observation_id = candidates.scrobble
FROM candidates
WHERE history_delivery.id = candidates.delivery
  AND candidates.imports = 1 AND candidates.deliveries = 1;
