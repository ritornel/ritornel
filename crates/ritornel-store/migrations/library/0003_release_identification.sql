-- What was decided about which album at an online service each release is.

CREATE TABLE release_identification (
  release_id       INTEGER PRIMARY KEY REFERENCES entity(id),   -- the durable identity, which a rebuild of the catalog keeps
  outcome          TEXT NOT NULL CHECK (outcome IN ('attached', 'suggested', 'tie', 'nothing')),
  step             TEXT CHECK (step IS NULL OR length(step) > 0),   -- the step of the policy that decided, a word; NULL when no step had anything to look up
  reason           TEXT CHECK (reason IS NULL OR length(reason) > 0),   -- why it is not attached, a word, where there is more to say than the outcome
  album_scheme     TEXT CHECK (album_scheme IS NULL OR length(album_scheme) > 0),   -- the album at the service, where the step told it
  album_value      TEXT CHECK (album_value IS NULL OR length(album_value) > 0),
  edition_scheme   TEXT CHECK (edition_scheme IS NULL OR length(edition_scheme) > 0),   -- the release of it that stands for the album
  edition_value    TEXT CHECK (edition_value IS NULL OR length(edition_value) > 0),
  owned            INTEGER NOT NULL CHECK (owned IN (0, 1)),   -- 1 when the files are known to be of that very release
  basis_json       TEXT,   -- that release as it was compared, to be compared again without the service
  identifying_hash BLOB NOT NULL CHECK (length(identifying_hash) = 32),   -- of the identifiers and discs that were looked up
  describing_hash  BLOB NOT NULL CHECK (length(describing_hash) = 32),   -- of the names and lengths that were compared
  policy_version   TEXT NOT NULL CHECK (length(policy_version) > 0),
  reader_version   TEXT NOT NULL CHECK (length(reader_version) > 0),
  decided_at_ms    INTEGER NOT NULL,
  rev              INTEGER NOT NULL,
  CHECK ((edition_scheme IS NOT NULL) = (outcome IN ('attached', 'suggested'))),
  CHECK ((edition_value IS NULL) = (edition_scheme IS NULL)),
  CHECK ((basis_json IS NULL) = (edition_scheme IS NULL)),
  CHECK ((album_value IS NULL) = (album_scheme IS NULL)),
  CHECK (step IS NOT NULL OR outcome = 'nothing'),
  CHECK (edition_scheme IS NOT NULL OR album_scheme IS NULL),
  CHECK (album_scheme IS NOT NULL OR owned = 0)   -- the discs that show which release it is name its album too
) STRICT;
