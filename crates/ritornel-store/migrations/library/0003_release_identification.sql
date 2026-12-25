-- What was decided about which album at an online service each release is: by
-- the server in a table of its own, and by hand in the curation ledger. And
-- who made those albums.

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

-- Who made each album, as online services say it: their replies as they were
-- read, and which editions of an album its credits are taken from. Both go by
-- the services' own IDs, so two releases of the library that are one album
-- share them.

CREATE TABLE credit_document (
  source          TEXT NOT NULL CHECK (length(source) > 0),   -- the key of the source that was asked, such as `discogs`
  scheme          TEXT NOT NULL CHECK (length(scheme) > 0),   -- what it was asked about: a release, or an album whose editions could not be listed
  value           TEXT NOT NULL CHECK (length(value) > 0),
  outcome         TEXT NOT NULL CHECK (outcome IN ('found', 'absent', 'unreadable')),   -- absent: the source has no such thing. unreadable: the reader could not read its reply
  reader_version  INTEGER NOT NULL CHECK (reader_version > 0),   -- of the reader that the outcome is of, and of the stored format, in one number
  asked_version   INTEGER NOT NULL CHECK (asked_version > 0),   -- the same of the reader that asked last; only a reply that can be read takes the place of one that still can be
  snapshot        TEXT CHECK (length(snapshot) > 0),   -- the state of the source that was asked last, and not the one that the document is of; null for a live service
  fetched_at_ms   INTEGER NOT NULL,
  rev             INTEGER NOT NULL,
  document_zstd   BLOB CHECK (length(document_zstd) > 0),   -- what was read, as JSON that says its own format
  PRIMARY KEY (source, scheme, value),
  CHECK ((document_zstd IS NOT NULL) = (outcome = 'found'))
) STRICT;

CREATE TABLE credit_album (
  match_scheme    TEXT NOT NULL CHECK (length(match_scheme) > 0),   -- what an album is matched to
  match_value     TEXT NOT NULL CHECK (length(match_value) > 0),
  source          TEXT NOT NULL CHECK (length(source) > 0),   -- the key of the source of the documents
  documents_json  TEXT NOT NULL CHECK (json_valid(documents_json)),   -- those of its documents that were chosen for the match, by scheme and value
  basis           TEXT NOT NULL CHECK (length(basis) > 0),   -- what the choice was made under, in the source's own form; it is made again under any other
  rev             INTEGER NOT NULL,   -- the library revision that last changed the documents
  PRIMARY KEY (match_scheme, match_value, source)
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
