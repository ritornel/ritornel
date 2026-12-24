-- What was decided about which album at an online service each release is: by
-- the server in a table of its own, and by hand in the curation ledger.

CREATE TABLE release_identification (
  release_id       INTEGER PRIMARY KEY REFERENCES entity(id),   -- the durable identity, which a rebuild of the catalog keeps
  outcome          TEXT NOT NULL CHECK (outcome IN ('attached', 'suggested', 'tie', 'nothing')),
  step             TEXT CHECK (step IS NULL OR length(step) > 0),   -- the step of the policy that decided, a word; NULL when no step had anything to look up
  reason           TEXT CHECK (reason IS NULL OR length(reason) > 0),   -- why it is not attached, a word, where there is more to say than the outcome
  album_scheme     TEXT CHECK (album_scheme IS NULL OR length(album_scheme) > 0),   -- the album at the service, where the step told it
  album_value      TEXT CHECK (album_value IS NULL OR length(album_value) > 0),
  edition_scheme   TEXT CHECK (edition_scheme IS NULL OR length(edition_scheme) > 0),   -- the release of it that stands for the album; NULL when the service knows the album by no release
  edition_value    TEXT CHECK (edition_value IS NULL OR length(edition_value) > 0),
  basis_json       TEXT,   -- the match as it was compared, to be compared again without the service
  tied_json        TEXT,   -- for a tie, what fits, in the few words to tell them apart by
  identifying_hash BLOB NOT NULL CHECK (length(identifying_hash) = 32),   -- of the identifiers and discs that were looked up
  describing_hash  BLOB NOT NULL CHECK (length(describing_hash) = 32),   -- of the names and lengths that were compared
  policy_version   TEXT NOT NULL CHECK (length(policy_version) > 0),
  reader_version   TEXT NOT NULL CHECK (length(reader_version) > 0),
  decided_at_ms    INTEGER NOT NULL,
  rev              INTEGER NOT NULL,
  CHECK ((edition_scheme IS NOT NULL OR album_scheme IS NOT NULL) = (outcome IN ('attached', 'suggested'))),   -- a match is an album, a release of it, or both
  CHECK ((edition_value IS NULL) = (edition_scheme IS NULL)),
  CHECK ((basis_json IS NOT NULL) = (outcome IN ('attached', 'suggested'))),
  CHECK (basis_json IS NULL OR json_valid(basis_json)),
  CHECK ((tied_json IS NOT NULL) = (outcome = 'tie')),
  CHECK (tied_json IS NULL OR json_valid(tied_json)),
  CHECK ((album_value IS NULL) = (album_scheme IS NULL)),
  CHECK (step IS NOT NULL OR outcome = 'nothing')
) STRICT;

-- The curation ledger takes the kinds `match_choice` and `match_refusal`.
-- SQLite cannot change a CHECK, so the table is made again, with every row as
-- it is. The new one takes any word as a kind, and the program checks the
-- kinds it writes, so that another one needs no such step.

CREATE TABLE curation_decision_new (
  id                  INTEGER PRIMARY KEY,
  public_uuid         BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  kind                TEXT NOT NULL CHECK (length(kind) > 0),
  decision_origin     TEXT NOT NULL CHECK (decision_origin IN ('actor', 'resolver', 'rule')),
  actor_kind          TEXT CHECK (actor_kind IN ('person', 'agent', 'server')),
  actor_session_uuid  BLOB CHECK (actor_session_uuid IS NULL OR length(actor_session_uuid) = 16),
  record              TEXT NOT NULL CHECK (json_valid(record)),
  withdraws_id        INTEGER REFERENCES curation_decision(id),
  decided_at_ms       INTEGER NOT NULL,
  rev                 INTEGER NOT NULL,
  CHECK ((decision_origin = 'actor') = (actor_kind IS NOT NULL)),
  CHECK (actor_session_uuid IS NULL OR decision_origin = 'actor'),
  CHECK ((kind = 'withdraw') = (withdraws_id IS NOT NULL))
) STRICT;

INSERT INTO curation_decision_new
  (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid, record, withdraws_id,
   decided_at_ms, rev)
SELECT id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid, record, withdraws_id,
       decided_at_ms, rev
FROM curation_decision
ORDER BY id;

DROP TABLE curation_decision;

ALTER TABLE curation_decision_new RENAME TO curation_decision;

CREATE UNIQUE INDEX curation_decision_withdrawn
  ON curation_decision (withdraws_id)
  WHERE withdraws_id IS NOT NULL;

CREATE INDEX curation_decision_kind ON curation_decision (kind, id);

CREATE TRIGGER curation_decision_withdraws_decision
BEFORE INSERT ON curation_decision
WHEN NEW.withdraws_id IS NOT NULL
  AND NOT EXISTS (
    SELECT 1 FROM curation_decision
    WHERE id = NEW.withdraws_id AND kind <> 'withdraw'
  )
BEGIN
  SELECT RAISE(ABORT, 'a withdrawal must target a non-withdraw curation_decision');
END;

CREATE TRIGGER curation_decision_no_update
BEFORE UPDATE ON curation_decision
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;

CREATE TRIGGER curation_decision_no_delete
BEFORE DELETE ON curation_decision
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;

CREATE TRIGGER curation_decision_no_replace
BEFORE INSERT ON curation_decision
WHEN EXISTS (
  SELECT 1 FROM curation_decision
  WHERE id = NEW.id
     OR public_uuid = NEW.public_uuid
     OR (NEW.withdraws_id IS NOT NULL AND withdraws_id = NEW.withdraws_id)
)
BEGIN
  SELECT RAISE(ABORT, 'curation_decision is immutable');
END;
