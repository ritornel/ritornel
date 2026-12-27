-- Pictures that online services have: what each said when it was asked, the
-- pictures it offered, and which of them is shown. The bytes are in the server's
-- cache, and a backup has none of them.
--
-- A subject is what a picture is of. Its key is the public ID of the release or
-- the artist, or for somebody credited their ID at a service, with its scheme.

CREATE TABLE artwork_lookup (
  subject_kind  TEXT NOT NULL CHECK (subject_kind IN ('album_cover', 'artist_portrait', 'artist_header', 'person_portrait')),
  subject_key   TEXT NOT NULL CHECK (length(subject_key) > 0),
  entity_id     INTEGER REFERENCES entity(id),   -- the durable identity, which a rebuild of the catalog keeps; NULL for somebody credited, who has none
  source        TEXT NOT NULL CHECK (length(source) > 0),   -- the key of the source that was asked, such as `itunes`
  key_kind      TEXT NOT NULL CHECK (length(key_kind) > 0),   -- what it was asked by, a word, such as `barcode`
  lookup_key    TEXT NOT NULL CHECK (length(lookup_key) > 0),   -- and that itself
  outcome       TEXT NOT NULL CHECK (outcome IN ('there', 'not_there')),   -- a source that could not say has no row
  match_scheme  TEXT CHECK (length(match_scheme) > 0),   -- what the album was matched to when the key came from its match, which takes the row with it when it is refused
  match_value   TEXT CHECK (length(match_value) > 0),
  asked_at_ms   INTEGER NOT NULL,
  rev           INTEGER NOT NULL,
  PRIMARY KEY (subject_kind, subject_key, source, key_kind, lookup_key),
  CHECK ((entity_id IS NULL) = (subject_kind = 'person_portrait')),
  CHECK ((match_scheme IS NULL) = (match_value IS NULL))
) STRICT;

CREATE INDEX artwork_lookup_match ON artwork_lookup (entity_id, match_scheme, match_value)
  WHERE match_scheme IS NOT NULL;

CREATE TABLE artwork_offer (
  subject_kind    TEXT NOT NULL CHECK (subject_kind IN ('album_cover', 'artist_portrait', 'artist_header', 'person_portrait')),
  subject_key     TEXT NOT NULL CHECK (length(subject_key) > 0),
  entity_id       INTEGER REFERENCES entity(id),
  source          TEXT NOT NULL CHECK (length(source) > 0),
  key_kind        TEXT NOT NULL CHECK (length(key_kind) > 0),
  lookup_key      TEXT NOT NULL CHECK (length(lookup_key) > 0),
  reference       TEXT NOT NULL CHECK (length(reference) > 0),   -- the source's own name for this one picture
  source_order    INTEGER NOT NULL CHECK (source_order >= 0),   -- its place in the answer
  address         TEXT CHECK (length(address) > 0),   -- where it is downloaded from; NULL where that is not known
  width           INTEGER CHECK (width > 0),   -- as the source says, if it does
  height          INTEGER CHECK (height > 0),
  credit_line     TEXT CHECK (length(credit_line) > 0),   -- what is shown with it, where the source asks for that
  credit_url      TEXT CHECK (length(credit_url) > 0),
  edition_unsure  INTEGER NOT NULL CHECK (edition_unsure IN (0, 1)),   -- it may be of another edition
  cassette_only   INTEGER NOT NULL CHECK (cassette_only IN (0, 1)),   -- it is of a release that is all cassettes, and comes last
  status          TEXT NOT NULL CHECK (status IN ('pending', 'stored', 'dropped')),   -- dropped: it can never be used
  image_id        INTEGER REFERENCES image(id),   -- once it was downloaded, for as long as the cache has it
  updated_at_ms   INTEGER NOT NULL,
  rev             INTEGER NOT NULL,
  PRIMARY KEY (subject_kind, subject_key, source, key_kind, lookup_key, reference),
  FOREIGN KEY (subject_kind, subject_key, source, key_kind, lookup_key)
    REFERENCES artwork_lookup (subject_kind, subject_key, source, key_kind, lookup_key) ON DELETE CASCADE,
  CHECK ((entity_id IS NULL) = (subject_kind = 'person_portrait')),
  CHECK ((width IS NULL) = (height IS NULL)),
  CHECK (credit_url IS NULL OR credit_line IS NOT NULL),
  CHECK ((image_id IS NOT NULL) = (status = 'stored'))
) STRICT;

CREATE INDEX artwork_offer_entity ON artwork_offer (entity_id);
CREATE INDEX artwork_offer_image ON artwork_offer (image_id) WHERE image_id IS NOT NULL;

-- The picture that shows for a subject that has none of its own, or in place of
-- its own where a listener said so. A row names a picture only while the cache
-- holds the bytes. What a release shows of its own files is in
-- `release.display_image_id`, which is all that a device is given.
CREATE TABLE artwork_display (
  subject_kind    TEXT NOT NULL CHECK (subject_kind IN ('album_cover', 'artist_portrait', 'artist_header', 'person_portrait')),
  subject_key     TEXT NOT NULL CHECK (length(subject_key) > 0),
  entity_id       INTEGER REFERENCES entity(id),
  override_own    INTEGER NOT NULL DEFAULT 0 CHECK (override_own IN (0, 1)),   -- it goes before the subject's own picture
  image_id        INTEGER REFERENCES image(id),   -- NULL: no picture is to show
  source          TEXT CHECK (length(source) > 0),
  reference       TEXT CHECK (length(reference) > 0),
  edition_unsure  INTEGER NOT NULL CHECK (edition_unsure IN (0, 1)),
  credit_line     TEXT CHECK (length(credit_line) > 0),
  credit_url      TEXT CHECK (length(credit_url) > 0),
  shown_at_ms     INTEGER NOT NULL,
  rev             INTEGER NOT NULL,
  PRIMARY KEY (subject_kind, subject_key),
  CHECK ((entity_id IS NULL) = (subject_kind = 'person_portrait')),
  CHECK (image_id IS NOT NULL OR override_own = 1),
  CHECK ((image_id IS NULL) = (source IS NULL)),
  CHECK ((image_id IS NULL) = (reference IS NULL)),
  CHECK (image_id IS NOT NULL OR (edition_unsure = 0 AND credit_line IS NULL AND credit_url IS NULL)),
  CHECK (credit_url IS NULL OR credit_line IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX artwork_display_entity ON artwork_display (subject_kind, entity_id)
  WHERE entity_id IS NOT NULL;
CREATE INDEX artwork_display_image ON artwork_display (image_id) WHERE image_id IS NOT NULL;
