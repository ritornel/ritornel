-- Persists which imported scrobble observation accounts for each Last.fm
-- delivery, records the library revision of each send dispatch, and adds a
-- schema-checked reason_code replacing prose detail discriminants.

CREATE TABLE history_delivery_new (
  id                      INTEGER PRIMARY KEY,
  observation_id          INTEGER NOT NULL REFERENCES history_observation(id),   -- the play's primary observation: a listen
  endpoint_id             INTEGER NOT NULL REFERENCES history_endpoint(id),      -- the destination, a service account's endpoint
  state                   TEXT NOT NULL CHECK (state IN ('pending', 'sending', 'accepted', 'ignored', 'refused', 'unknown', 'withdrawn')),   -- 'sending' is written before the request leaves; 'accepted' and 'ignored' are the service's answers, final and apart; 'withdrawn' was never sent, because its play was no longer eligible when its turn came
  sent_at_s               INTEGER NOT NULL,   -- the time it is sent with, in seconds: what its echo is matched on
  artist                  TEXT NOT NULL,      -- what it is sent as
  title                   TEXT NOT NULL,
  album                   TEXT,
  album_artist            TEXT,
  track_number            INTEGER,
  duration_ms             INTEGER,
  accepted_artist         TEXT,               -- the names the service took it under, which it may have corrected
  accepted_title          TEXT,
  ignored_code            INTEGER,            -- the service's reason, as it sent it
  detail                  TEXT,               -- human-readable service message or transition note
  attempts                INTEGER NOT NULL DEFAULT 0,
  next_attempt_at_ms      INTEGER,            -- when a pending or retried unknown row is next due
  created_at_ms           INTEGER NOT NULL,
  updated_at_ms           INTEGER NOT NULL,
  rev                     INTEGER NOT NULL,
  sent_by_server_id       INTEGER REFERENCES server(id),
  scrobble_observation_id INTEGER REFERENCES history_observation(id),            -- paired scrobble_import on endpoint_id that accounts for this delivery
  send_revision           INTEGER CHECK (send_revision IS NULL OR send_revision > 0),   -- library revision when last dispatched to 'sending'
  reason_code             TEXT CHECK (reason_code IS NULL OR reason_code IN (
    'service_accepted',
    'echo_imported',
    'restored',
    'unanswered',
    'abandoned',
    'send_again',
    'resend_blocked',
    'restored_unmarked',
    'already_scrobbled',
    'superseded',
    'ineligible'
  )),
  UNIQUE (observation_id, endpoint_id),
  CHECK ((state = 'accepted') = (accepted_artist IS NOT NULL AND accepted_title IS NOT NULL)),
  CHECK ((state = 'ignored') = (ignored_code IS NOT NULL)),
  CHECK (
    scrobble_observation_id IS NULL
    OR state = 'accepted'
    OR (state = 'withdrawn' AND reason_code IS 'already_scrobbled')
  ),
  CHECK (
    reason_code IS NULL
    OR (state = 'sending' AND reason_code = 'send_again')
    OR (state = 'accepted' AND reason_code IN ('service_accepted', 'echo_imported', 'restored'))
    OR (state = 'unknown' AND reason_code IN ('unanswered', 'abandoned', 'send_again', 'resend_blocked', 'restored_unmarked'))
    OR (state = 'withdrawn' AND reason_code IN ('already_scrobbled', 'superseded', 'ineligible'))
  )
) STRICT;

INSERT INTO history_delivery_new (
  id, observation_id, endpoint_id, state, sent_at_s, artist, title,
  album, album_artist, track_number, duration_ms, accepted_artist,
  accepted_title, ignored_code, detail, attempts, next_attempt_at_ms,
  created_at_ms, updated_at_ms, rev, sent_by_server_id,
  scrobble_observation_id, send_revision, reason_code
)
SELECT
  id, observation_id, endpoint_id, state, sent_at_s, artist, title,
  album, album_artist, track_number, duration_ms, accepted_artist,
  accepted_title, ignored_code, detail, attempts, next_attempt_at_ms,
  created_at_ms, updated_at_ms, rev, sent_by_server_id,
  NULL,
  NULL,
  CASE state
    WHEN 'sending' THEN
      CASE WHEN detail = 'an import found that the service does not have it'
           THEN 'send_again' END
    WHEN 'accepted' THEN
      CASE
        WHEN detail = 'an import brought it back from the service' THEN 'echo_imported'
        WHEN detail = 'the service had it already when the library was restored' THEN 'restored'
        WHEN detail IS NULL THEN 'service_accepted'
      END
    WHEN 'unknown' THEN
      CASE
        WHEN detail = 'an import found that the service does not have it' THEN 'send_again'
        WHEN detail = 'the server stopped while it was being sent' THEN 'abandoned'
        WHEN detail = 'the library was restored before it was sent again' THEN 'restored_unmarked'
        WHEN detail LIKE 'it was not sent again: %' THEN 'resend_blocked'
        ELSE 'unanswered'
      END
    WHEN 'withdrawn' THEN
      CASE
        WHEN detail = 'the account already has this play from another player' THEN 'already_scrobbled'
        WHEN detail IN (
          'its play is no longer derived from this listen',
          'its play was sent from another of its listens',
          'the account already has this play'
        ) THEN 'superseded'
        ELSE 'ineligible'
      END
  END
FROM history_delivery;

DROP TABLE history_delivery;

ALTER TABLE history_delivery_new RENAME TO history_delivery;

CREATE INDEX history_delivery_endpoint_state ON history_delivery (endpoint_id, state);

CREATE INDEX history_delivery_echo ON history_delivery (endpoint_id, sent_at_s);

CREATE INDEX history_delivery_due ON history_delivery (endpoint_id, next_attempt_at_ms)
  WHERE state = 'pending';

CREATE UNIQUE INDEX history_delivery_scrobble_observation
  ON history_delivery (scrobble_observation_id)
  WHERE scrobble_observation_id IS NOT NULL;

CREATE TRIGGER history_delivery_scrobble_observation_insert
BEFORE INSERT ON history_delivery
WHEN NEW.scrobble_observation_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM history_observation o
  WHERE o.id = NEW.scrobble_observation_id
    AND o.kind = 'scrobble_import'
    AND o.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'history_delivery.scrobble_observation_id must reference a scrobble_import of the same endpoint');
END;

CREATE TRIGGER history_delivery_scrobble_observation_update
BEFORE UPDATE OF scrobble_observation_id, endpoint_id ON history_delivery
WHEN NEW.scrobble_observation_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM history_observation o
  WHERE o.id = NEW.scrobble_observation_id
    AND o.kind = 'scrobble_import'
    AND o.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'history_delivery.scrobble_observation_id must reference a scrobble_import of the same endpoint');
END;

-- Conservatively backfill scrobble_observation_id only when the mapping
-- between a legacy paired delivery and a same-endpoint scrobble_import is
-- provably 1-to-1 unambiguous. Because history_observation is append-only
-- and v1 validated track identity before writing the delivery, the import
-- that justified the row is always a candidate; any competing track in the
-- window raises the candidate count above 1 and leaves the link NULL.
-- Both pe.excluded and unprojected history_adjustment exclusions are checked
-- because migration runs before derived play projection catches up.
WITH candidates(delivery_id, obs_id, is_withdrawal) AS (
  SELECT d.id, o.id, 0
  FROM history_delivery d
  CROSS JOIN history_observation o
  WHERE d.state = 'accepted'
    AND d.reason_code IN ('echo_imported', 'restored')
    AND o.kind = 'scrobble_import'
    AND o.endpoint_id = d.endpoint_id
    AND o.played_at_ms = d.sent_at_s * 1000
  UNION ALL
  SELECT d.id, o.id, 1
  FROM history_delivery d
  CROSS JOIN history_observation o
  WHERE d.state = 'withdrawn'
    AND d.reason_code = 'already_scrobbled'
    AND o.kind = 'scrobble_import'
    AND o.endpoint_id = d.endpoint_id
    AND o.played_at_ms BETWEEN (d.sent_at_s - 1) * 1000 AND (d.sent_at_s + 1) * 1000 + 999
),
delivery_counts(delivery_id, n) AS (
  SELECT delivery_id, count(*) FROM candidates GROUP BY delivery_id
),
obs_counts(obs_id, n) AS (
  SELECT obs_id, count(*) FROM candidates GROUP BY obs_id
),
unambiguous(delivery_id, obs_id) AS (
  SELECT c.delivery_id, c.obs_id
  FROM candidates c
  JOIN delivery_counts dc ON dc.delivery_id = c.delivery_id AND dc.n = 1
  JOIN obs_counts oc ON oc.obs_id = c.obs_id AND oc.n = 1
  JOIN history_delivery d ON d.id = c.delivery_id
  JOIN history_observation o ON o.id = c.obs_id
  WHERE NOT EXISTS (
      SELECT 1 FROM history_delivery other
      WHERE other.id <> d.id
        AND other.endpoint_id = d.endpoint_id
        AND other.state IN ('sending', 'accepted', 'unknown')
        AND other.sent_at_s = CASE
          WHEN o.played_at_ms >= 0 OR o.played_at_ms % 1000 = 0 THEN o.played_at_ms / 1000
          ELSE o.played_at_ms / 1000 - 1
        END
    )
    AND (
      c.is_withdrawal = 0
      OR NOT EXISTS (
        SELECT 1 FROM play_event_observation peo
        JOIN play_event pe ON pe.id = peo.play_event_id
        WHERE peo.observation_id = o.id AND pe.is_ours = 1
      )
    )
    AND NOT EXISTS (
      SELECT 1 FROM play_event_observation peo
      JOIN play_event pe ON pe.id = peo.play_event_id
      WHERE peo.observation_id = o.id AND pe.excluded = 1
    )
    AND NOT EXISTS (
      SELECT 1 FROM history_adjustment a
      LEFT JOIN history_adjustment_target t
        ON t.adjustment_id = a.observation_id AND t.target_observation_id = o.id
      WHERE a.verb = 'exclude'
        AND (
          t.id IS NOT NULL
          OR (
            a.target_endpoint_id = o.endpoint_id
            AND (a.target_from_at_ms IS NULL OR o.played_at_ms >= a.target_from_at_ms)
            AND (a.target_to_at_ms IS NULL OR o.played_at_ms <= a.target_to_at_ms)
          )
        )
        AND NOT EXISTS (
          SELECT 1 FROM history_adjustment r
          JOIN history_adjustment_target rt ON rt.adjustment_id = r.observation_id
          WHERE r.verb = 'revoke' AND rt.target_observation_id = a.observation_id
        )
    )
)
UPDATE history_delivery
SET scrobble_observation_id = (
  SELECT u.obs_id FROM unambiguous u WHERE u.delivery_id = history_delivery.id
)
WHERE id IN (SELECT delivery_id FROM unambiguous);
