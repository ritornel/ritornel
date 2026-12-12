ALTER TABLE history_delivery
  ADD COLUMN scrobble_observation_id INTEGER REFERENCES history_observation(id);

ALTER TABLE history_delivery ADD COLUMN send_revision INTEGER;

-- A later answer or retry decision may have advanced rev past the send.
-- Only requests that may have arrived can claim new echoes. An acceptance
-- inferred from an import already used its evidence, even after a retry.
UPDATE history_delivery SET send_revision = rev
WHERE state IN ('sending', 'unknown') OR (state = 'accepted' AND detail IS NULL);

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
-- pre-send evidence. Leave it unclaimed. Withdrawals and inferred acceptances
-- instead used imports already present at the time of that decision.
-- Keep the pre-backup library separate from an interrupted restore
-- import, even if another backup has since stamped the hold again.
WITH holds AS MATERIALIZED (
  SELECT a.endpoint_id, coalesce(first_hold_revision(h.value_json), h.rev) AS rev
  FROM library_setting h
  JOIN service_account a ON a.public_uuid = unhex(substr(h.key, -36), '-')
  WHERE h.key GLOB 'scrobbling.held_until_import.*'
), candidates AS (
  SELECT d.id AS delivery, o.id AS scrobble,
         count(*) OVER (PARTITION BY d.id) AS imports,
         count(*) OVER (PARTITION BY o.id) AS deliveries
  FROM history_delivery AS d
  LEFT JOIN holds ON holds.endpoint_id = d.endpoint_id
  CROSS JOIN history_observation AS o
    ON o.kind = 'scrobble_import' AND o.endpoint_id = d.endpoint_id
   AND o.played_at_ms >= (d.sent_at_s - 1) * 1000
   AND o.played_at_ms < (d.sent_at_s + 2) * 1000
  WHERE (holds.rev IS NULL OR o.ingested_at_revision <= holds.rev)
    AND CASE
    WHEN d.state = 'withdrawn' THEN
      d.detail = 'the account already has this play from another player'
      AND o.ingested_at_revision <= d.rev
    WHEN o.played_at_ms <> d.sent_at_s * 1000 THEN 0
    WHEN d.state = 'accepted' AND d.detail IN (
      'the service had it already when the library was restored',
      'an import brought it back from the service'
    )
      THEN o.ingested_at_revision <= d.rev
    WHEN d.state IN ('sending', 'accepted', 'unknown') THEN
      o.ingested_at_revision > d.send_revision
    ELSE 0
  END
  -- Count the entire window before applying the stricter legacy name
  -- and exclusion checks. Neither can turn an ambiguous pair into a claim.
)
UPDATE history_delivery AS delivery
SET scrobble_observation_id = candidates.scrobble
FROM candidates
JOIN history_observation AS o ON o.id = candidates.scrobble
WHERE delivery.id = candidates.delivery
  AND candidates.imports = 1 AND candidates.deliveries = 1
  AND NOT EXISTS (
    SELECT 1 FROM history_adjustment_target t
    JOIN history_adjustment a ON a.observation_id = t.adjustment_id
    WHERE t.target_observation_id = o.id AND a.verb = 'exclude'
  )
  AND (scrobble_matches(o.record, delivery.artist, delivery.title)
    OR (delivery.state = 'accepted'
        AND scrobble_matches(o.record, delivery.accepted_artist, delivery.accepted_title)));
