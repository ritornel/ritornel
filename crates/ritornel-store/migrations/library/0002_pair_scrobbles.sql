ALTER TABLE history_delivery
  ADD COLUMN scrobble_observation_id INTEGER REFERENCES history_observation(id);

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

-- Count every possible pair in both directions before choosing any. A withdrawal
-- could only have seen imports already ingested at that revision. A delivery
-- that may have arrived can get its echo later, under either spelling.
WITH candidates AS (
  SELECT d.id AS delivery, o.id AS scrobble,
         count(*) OVER (PARTITION BY d.id) AS imports,
         count(*) OVER (PARTITION BY o.id) AS deliveries
  FROM history_delivery AS d
  CROSS JOIN history_observation AS o
    ON o.kind = 'scrobble_import' AND o.endpoint_id = d.endpoint_id
   AND o.played_at_ms >= (d.sent_at_s - 1) * 1000
   AND o.played_at_ms < (d.sent_at_s + 2) * 1000
  WHERE ((d.state = 'withdrawn'
          AND d.detail = 'the account already has this play from another player'
          AND o.ingested_at_revision <= d.rev)
      OR (d.state IN ('sending', 'accepted', 'unknown') AND o.played_at_ms = d.sent_at_s * 1000))
    AND (scrobble_matches(o.record, d.artist, d.title)
      OR (d.state = 'accepted' AND scrobble_matches(o.record, d.accepted_artist, d.accepted_title)))
)
UPDATE history_delivery
SET scrobble_observation_id = candidates.scrobble
FROM candidates
WHERE history_delivery.id = candidates.delivery
  AND candidates.imports = 1 AND candidates.deliveries = 1;
