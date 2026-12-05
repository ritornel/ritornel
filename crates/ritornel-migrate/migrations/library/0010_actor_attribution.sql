-- =============================================================================
-- Ritornel library.db, migration 0010: what is said through another server is
-- attributed to that server, and the revision of a listener's zones is kept.
--
-- A session is a person's, an agent's or a linked server's, and
-- library_revision.client_kind has held all three since the start. The tables
-- that record who said each row held only the first two, so what a satellite
-- sent could be attributed only to a person. Each of the five now takes
-- 'server' as well.
--
-- SQLite changes a CHECK by making the table again. Each is copied aside,
-- dropped, made under its own name and filled from the copy, with every ID
-- kept. Nothing is renamed, since renaming onto a name that other tables'
-- triggers read (as answer_value's read answer) is refused while that table is
-- gone. Dropping a table drops its indexes and triggers, so they are made again
-- after its rows are back.
--
-- listener.zones_rev is the library revision that last set the listener's
-- zones. Clearing them leaves no listener_zone_period row to read it from.
--
-- This file is never edited once it has shipped: the runner keeps a checksum
-- of every migration it applied and refuses to start if one has changed. A
-- change to the schema is a new numbered file.
-- =============================================================================

CREATE TABLE metadata_edit_before AS SELECT * FROM metadata_edit;
DROP TABLE metadata_edit;

CREATE TABLE metadata_edit (
  id                 INTEGER PRIMARY KEY,
  entity_kind        TEXT NOT NULL CHECK (entity_kind IN ('recording', 'track_appearance', 'release', 'release_group', 'artist')),   -- a release group's kind and first year are edited on the group
  entity_id          INTEGER NOT NULL,                              -- the row of that kind; read through its canonical_id after a merge, where the kind has one
  field              TEXT NOT NULL,                                 -- the same names as metadata_claim.field
  value              TEXT NOT NULL,
  ordinal            INTEGER NOT NULL DEFAULT 0,
  actor_kind         TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent', 'server')),
  actor_session_pid  BLOB CHECK (length(actor_session_pid) = 16),
  edited_at_ms       INTEGER NOT NULL,
  withdrawn_at_ms    INTEGER,                                       -- NULL while the edit is in force
  rev                INTEGER NOT NULL
) STRICT;

INSERT INTO metadata_edit (
  id, entity_kind, entity_id, field, value, ordinal, actor_kind, actor_session_pid,
  edited_at_ms, withdrawn_at_ms, rev
)
SELECT
  id, entity_kind, entity_id, field, value, ordinal, actor_kind, actor_session_pid,
  edited_at_ms, withdrawn_at_ms, rev
FROM metadata_edit_before
ORDER BY id;

DROP TABLE metadata_edit_before;

CREATE UNIQUE INDEX metadata_edit_in_force
  ON metadata_edit (entity_kind, entity_id, field, ordinal)
  WHERE withdrawn_at_ms IS NULL;

CREATE TABLE identity_decision_before AS SELECT * FROM identity_decision;
DROP TABLE identity_decision;

CREATE TABLE identity_decision (
  id                   INTEGER PRIMARY KEY,
  action               TEXT NOT NULL CHECK (action IN ('bind', 'unbind', 'merge', 'unmerge')),
  source_item_id       INTEGER REFERENCES source_item(id),   -- bind and unbind: the item decided
  entity_kind          TEXT CHECK (entity_kind IN ('recording', 'artist', 'release', 'track_appearance')),   -- merge and unmerge: what was redirected
  entity_id            INTEGER,                              -- the row whose redirect was set or cleared
  target_entity_id     INTEGER,                              -- merge: where it now points
  method               TEXT NOT NULL CHECK (method IN ('user', 'same_audio', 'identifier', 'tags_duration', 'new', 'scrobble_text')),   -- scrobble_text: a text-only item bound or unbound by its artist and title
  resolver_version     INTEGER NOT NULL,
  normalizer_version   INTEGER NOT NULL,
  score                REAL CHECK (score BETWEEN 0 AND 1),   -- a distance; 0 for exact methods, NULL for a user or unbind decision
  runner_up_gap        REAL,                                 -- NULL with no runner-up
  penalty_vector_json  TEXT,
  evidence_json        TEXT NOT NULL,                        -- claims used (by namespace or field and value, never by row ID), candidates with distances, contradictions
  needs_review         INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
  actor_kind           TEXT NOT NULL CHECK (actor_kind IN ('resolver', 'person', 'agent', 'server')),
  actor_session_pid    BLOB CHECK (length(actor_session_pid) = 16),
  rationale            TEXT,
  decided_at_ms        INTEGER NOT NULL,
  rev                  INTEGER NOT NULL,
  CHECK ((action IN ('bind', 'unbind')) = (source_item_id IS NOT NULL)),
  CHECK ((action IN ('bind', 'unbind')) = (entity_kind IS NULL AND entity_id IS NULL)),
  CHECK ((action = 'merge') = (target_entity_id IS NOT NULL)),
  CHECK (action <> 'unbind' OR score IS NULL)
) STRICT;

INSERT INTO identity_decision (
  id, action, source_item_id, entity_kind, entity_id, target_entity_id, method,
  resolver_version, normalizer_version, score, runner_up_gap, penalty_vector_json,
  evidence_json, needs_review, actor_kind, actor_session_pid, rationale, decided_at_ms,
  rev
)
SELECT
  id, action, source_item_id, entity_kind, entity_id, target_entity_id, method,
  resolver_version, normalizer_version, score, runner_up_gap, penalty_vector_json,
  evidence_json, needs_review, actor_kind, actor_session_pid, rationale, decided_at_ms,
  rev
FROM identity_decision_before
ORDER BY id;

DROP TABLE identity_decision_before;

CREATE TRIGGER identity_decision_no_update
BEFORE UPDATE ON identity_decision
BEGIN
  SELECT RAISE(ABORT, 'identity_decision is immutable');
END;

CREATE TRIGGER identity_decision_no_delete
BEFORE DELETE ON identity_decision
BEGIN
  SELECT RAISE(ABORT, 'identity_decision is immutable');
END;

CREATE TABLE identity_exclusion_before AS SELECT * FROM identity_exclusion;
DROP TABLE identity_exclusion;

CREATE TABLE identity_exclusion (
  id                INTEGER PRIMARY KEY,
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  recording_id      INTEGER NOT NULL REFERENCES recording(id),
  actor_kind        TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent', 'server')),
  actor_session_pid BLOB CHECK (length(actor_session_pid) = 16),
  reason            TEXT,
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

INSERT INTO identity_exclusion (
  id, source_item_id, recording_id, actor_kind, actor_session_pid, reason,
  created_at_ms, rev
)
SELECT
  id, source_item_id, recording_id, actor_kind, actor_session_pid, reason,
  created_at_ms, rev
FROM identity_exclusion_before
ORDER BY id;

DROP TABLE identity_exclusion_before;

CREATE TABLE listener_rating_before AS SELECT * FROM listener_rating;
DROP TABLE listener_rating;

CREATE TABLE listener_rating (
  id                 INTEGER PRIMARY KEY,
  listener_id        INTEGER NOT NULL REFERENCES listener(id),             -- whose taste this is
  recording_id       INTEGER REFERENCES recording(id),                     -- said in Ritornel: the recording it was said of
  source_item_id     INTEGER REFERENCES source_item(id),                   -- reported from outside: the source item it is about, whether or not that item is assigned to a recording
  kind               TEXT NOT NULL CHECK (kind IN ('rating', 'love')),     -- a love is never turned into stars, nor stars into a love
  value              INTEGER CHECK (value BETWEEN 0 AND 100),              -- a rating: ten to the half star, so 100 is five stars. NULL on a love and on a row that clears
  cleared            INTEGER NOT NULL DEFAULT 0 CHECK (cleared IN (0, 1)), -- 1: this row takes the rating or the love away again
  endpoint_id        INTEGER REFERENCES history_endpoint(id),              -- what said it, when it came from outside: a Last.fm account, later a device. NULL when it was said in Ritornel
  actor_kind         TEXT CHECK (actor_kind IN ('person', 'agent', 'server')), -- who said it, when it was said in Ritornel
  actor_session_pid  BLOB CHECK (length(actor_session_pid) = 16),          -- the client session it was said through
  rated_at_ms        INTEGER NOT NULL,                                     -- when it was said, by whoever said it: for a love from Last.fm, the time Last.fm gives
  rev                INTEGER NOT NULL,
  CHECK ((kind = 'rating' AND cleared = 0) = (value IS NOT NULL)),
  CHECK ((recording_id IS NULL) <> (source_item_id IS NULL)),              -- it is about a recording or about a source item: one or the other
  CHECK ((endpoint_id IS NULL) = (actor_kind IS NOT NULL)),                -- said here by someone, or reported by something: one or the other
  CHECK ((endpoint_id IS NULL) = (source_item_id IS NULL)),                -- and the two go together: a report names a source item, and what is said here names a recording
  CHECK (actor_session_pid IS NULL OR actor_kind IS NOT NULL)
) STRICT;

INSERT INTO listener_rating (
  id, listener_id, recording_id, source_item_id, kind, value, cleared, endpoint_id,
  actor_kind, actor_session_pid, rated_at_ms, rev
)
SELECT
  id, listener_id, recording_id, source_item_id, kind, value, cleared, endpoint_id,
  actor_kind, actor_session_pid, rated_at_ms, rev
FROM listener_rating_before
ORDER BY id;

DROP TABLE listener_rating_before;

CREATE TRIGGER listener_rating_no_update
BEFORE UPDATE ON listener_rating
BEGIN
  SELECT RAISE(ABORT, 'listener_rating is append-only: a changed rating is a new row');
END;

CREATE TRIGGER listener_rating_no_delete
BEFORE DELETE ON listener_rating
BEGIN
  SELECT RAISE(ABORT, 'listener_rating is append-only: clearing a rating is a new row');
END;

CREATE INDEX listener_rating_reported ON listener_rating (endpoint_id, kind, source_item_id);

CREATE TABLE answer_before AS SELECT * FROM answer;
DROP TABLE answer;

CREATE TABLE answer (
  id                      INTEGER PRIMARY KEY,
  public_id               BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  verb                    TEXT NOT NULL CHECK (length(verb) > 0),               -- 'confirm', 'decline', 'stop_asking', 'apart' or 'undo'
  kind                    TEXT CHECK (length(kind) > 0),                        -- what a yes or a no was about: 'album' or 'edition'; NULL otherwise
  proposal_public_id      BLOB CHECK (proposal_public_id IS NULL OR length(proposal_public_id) = 16),
  proposal_fingerprint    TEXT,                                                 -- the proposal as it was shown
  candidate               TEXT,                                                 -- what a yes or a no named: a release group, or for an edition a release
  undoes_answer_id        INTEGER REFERENCES answer(id),
  actor_kind              TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent', 'server', 'rule')),
  actor_session_pid       BLOB CHECK (actor_session_pid IS NULL OR length(actor_session_pid) = 16),
  answered_at_ms          INTEGER NOT NULL,
  layout_version          INTEGER NOT NULL,
  reader_version          INTEGER NOT NULL,
  proposer_version        INTEGER NOT NULL,
  evidence_json           TEXT NOT NULL,                                        -- what it rested on, by value
  before_json             TEXT NOT NULL,                                        -- each file's assignment before it
  rev                     INTEGER NOT NULL,
  CHECK (verb <> 'confirm' OR (kind IS NOT NULL AND proposal_public_id IS NOT NULL
                                AND proposal_fingerprint IS NOT NULL AND candidate IS NOT NULL
                                AND undoes_answer_id IS NULL)),
  CHECK ((verb = 'undo') = (undoes_answer_id IS NOT NULL)),
  CHECK (verb <> 'undo' OR (kind IS NULL AND proposal_public_id IS NULL
                             AND proposal_fingerprint IS NULL AND candidate IS NULL))
) STRICT;

INSERT INTO answer (
  id, public_id, verb, kind, proposal_public_id, proposal_fingerprint, candidate,
  undoes_answer_id, actor_kind, actor_session_pid, answered_at_ms, layout_version,
  reader_version, proposer_version, evidence_json, before_json, rev
)
SELECT
  id, public_id, verb, kind, proposal_public_id, proposal_fingerprint, candidate,
  undoes_answer_id, actor_kind, actor_session_pid, answered_at_ms, layout_version,
  reader_version, proposer_version, evidence_json, before_json, rev
FROM answer_before
ORDER BY id;

DROP TABLE answer_before;

CREATE UNIQUE INDEX answer_undone ON answer (undoes_answer_id) WHERE undoes_answer_id IS NOT NULL;

CREATE TRIGGER answer_no_update
BEFORE UPDATE ON answer
BEGIN
  SELECT RAISE(ABORT, 'answer is immutable');
END;

CREATE TRIGGER answer_no_delete
BEFORE DELETE ON answer
BEGIN
  SELECT RAISE(ABORT, 'answer is immutable');
END;

CREATE TRIGGER answer_undoes_an_answer
BEFORE INSERT ON answer
WHEN NEW.undoes_answer_id IS NOT NULL
 AND NOT EXISTS (SELECT 1 FROM answer WHERE id = NEW.undoes_answer_id AND verb <> 'undo')
BEGIN
  SELECT RAISE(ABORT, 'an undo names an answer that is not an undo');
END;

CREATE TRIGGER answer_no_replace
BEFORE INSERT ON answer
WHEN EXISTS (SELECT 1 FROM answer
             WHERE id = NEW.id OR public_id = NEW.public_id OR undoes_answer_id = NEW.undoes_answer_id)
BEGIN
  SELECT RAISE(ABORT, 'answer is immutable');
END;

ALTER TABLE listener ADD COLUMN zones_rev INTEGER NOT NULL DEFAULT 0;

UPDATE listener SET zones_rev = coalesce(
  (SELECT max(rev) FROM listener_zone_period WHERE listener_id = listener.id), 0);
