-- replica: the satellite catalog.db replica schema (17 base tables + 1 FTS5).
-- Mirrors the hub's `replica = true` tables without durable-only payloads or host paths.

CREATE TABLE library_meta (
  id                         INTEGER PRIMARY KEY CHECK (id = 1),
  library_uuid               BLOB NOT NULL CHECK (length(library_uuid) = 16),
  hub_server_id              INTEGER,
  hub_epoch                  INTEGER NOT NULL,
  rev                        INTEGER NOT NULL,
  derived_schema_version     INTEGER NOT NULL CHECK (derived_schema_version > 0),
  normalizer_version         INTEGER NOT NULL CHECK (normalizer_version > 0),
  created_at_ms              INTEGER NOT NULL,
  history_input_revision     INTEGER NOT NULL DEFAULT 0,
  catalog_revision           INTEGER NOT NULL DEFAULT 0,
  projected_catalog_revision INTEGER NOT NULL DEFAULT 0,
  history_rebuild_pending    INTEGER NOT NULL DEFAULT 0 CHECK (history_rebuild_pending IN (0, 1))
) STRICT;

CREATE TABLE entity (
  id          INTEGER PRIMARY KEY,
  kind        TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  public_uuid BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  rev         INTEGER NOT NULL,
  UNIQUE (id, kind)
) STRICT;

CREATE TABLE listener (
  id          INTEGER PRIMARY KEY,
  public_uuid BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  name        TEXT NOT NULL
) STRICT;

CREATE TABLE image (
  id             INTEGER PRIMARY KEY,
  public_uuid    BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  content_hash   BLOB NOT NULL UNIQUE,
  dominant_color INTEGER CHECK (dominant_color BETWEEN 0 AND 92004
                              AND (dominant_color & 255) <= 100),
  mime_type      TEXT NOT NULL,
  width          INTEGER,
  height         INTEGER,
  size_bytes     INTEGER NOT NULL,
  rev            INTEGER NOT NULL
) STRICT;

CREATE TABLE "artist" (
  id                INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid       BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  display_name      TEXT,
  display_sort_name TEXT,
  match_name        TEXT,
  filed_name        TEXT,
  listed            INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX artist_name ON artist (listed, filed_name, id);

CREATE TABLE artist_image (
  id        INTEGER PRIMARY KEY,
  artist_id INTEGER NOT NULL REFERENCES artist(id),
  kind      TEXT NOT NULL CHECK (kind IN ('portrait')),
  image_id  INTEGER NOT NULL REFERENCES image(id),
  UNIQUE (artist_id, kind)
) STRICT;

CREATE INDEX artist_image_image ON artist_image (image_id);

CREATE TABLE artist_credit (
  id           INTEGER PRIMARY KEY,
  display_text TEXT NOT NULL,
  rev          INTEGER NOT NULL
) STRICT;

CREATE TABLE artist_credit_name (
  id               INTEGER PRIMARY KEY,
  artist_credit_id INTEGER NOT NULL REFERENCES artist_credit(id),
  position         INTEGER NOT NULL,
  artist_id        INTEGER NOT NULL REFERENCES artist(id),
  credited_name    TEXT NOT NULL,
  join_phrase      TEXT NOT NULL DEFAULT '',
  rev              INTEGER NOT NULL,
  UNIQUE (artist_credit_id, position)
) STRICT;

CREATE INDEX artist_credit_name_artist ON artist_credit_name (artist_id);

CREATE TABLE "recording" (
  id                       INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid              BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  display_title            TEXT,
  display_artist_credit_id INTEGER REFERENCES artist_credit(id),
  rev                      INTEGER NOT NULL
) STRICT;

CREATE TABLE "release_group" (
  id                           INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid                  BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  presentation                 TEXT CHECK (presentation IN ('collapsed', 'expanded')),
  display_release_id           INTEGER REFERENCES release(id),
  display_primary_type         TEXT CHECK (display_primary_type IN ('album', 'single', 'ep', 'broadcast', 'other')),
  display_secondary_types_json TEXT NOT NULL DEFAULT '[]',
  display_first_date           TEXT,
  display_first_year           INTEGER,
  rev                          INTEGER NOT NULL
) STRICT;

CREATE TABLE "release" (
  id                       INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid              BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  release_group_id         INTEGER NOT NULL REFERENCES release_group(id),
  display_title            TEXT,
  display_artist_credit_id INTEGER REFERENCES artist_credit(id),
  display_date             TEXT,
  display_year             INTEGER,
  display_image_id         INTEGER REFERENCES image(id),
  tile_key                 INTEGER,
  listed                   INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  filed_artist             TEXT,
  filed_title              TEXT,
  plain_title              TEXT,
  sort_year                INTEGER,
  added_at_ms              INTEGER,
  plays                    INTEGER NOT NULL DEFAULT 0,
  rev                      INTEGER NOT NULL
) STRICT;

CREATE INDEX release_release_group ON release (release_group_id);

CREATE INDEX release_display_artist_credit ON release (display_artist_credit_id);

CREATE INDEX release_tile ON release (tile_key) WHERE tile_key IS NOT NULL;

CREATE INDEX album_artist ON release (listed, filed_artist, (sort_year IS NULL), sort_year, plain_title, tile_key);

CREATE INDEX album_title ON release (listed, filed_title, filed_artist, tile_key);

CREATE INDEX album_year ON release (listed, (sort_year IS NULL), sort_year DESC, filed_artist, plain_title, tile_key);

CREATE INDEX album_added ON release (listed, (added_at_ms IS NULL), added_at_ms DESC, filed_artist, (sort_year IS NULL), sort_year, plain_title, tile_key);

CREATE INDEX album_plays ON release (listed, plays DESC, filed_artist, (sort_year IS NULL), sort_year, plain_title, tile_key);

CREATE TABLE artist_tile_shelf (
  artist_id   INTEGER NOT NULL REFERENCES artist(id),
  shelf       INTEGER NOT NULL CHECK (shelf >= 0),
  year        INTEGER,
  filed_title TEXT NOT NULL,
  tile_key    INTEGER NOT NULL,
  rev         INTEGER NOT NULL,
  PRIMARY KEY (artist_id, tile_key)
) STRICT;

CREATE INDEX discography ON artist_tile_shelf (artist_id, shelf, (year IS NULL), year DESC, filed_title, tile_key);

CREATE TABLE "track" (
  id                       INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid              BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  recording_id             INTEGER NOT NULL REFERENCES recording(id),
  release_id               INTEGER REFERENCES release(id),
  display_title            TEXT,
  display_artist_credit_id INTEGER REFERENCES artist_credit(id),
  display_disc_number      INTEGER,
  display_track_number     INTEGER,
  display_duration_ms      INTEGER,
  display_added_at_ms      INTEGER,
  listed                   INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  filed_title              TEXT,
  filed_album_artist       TEXT,
  album_year               INTEGER,
  album_title              TEXT,
  plays                    INTEGER,
  rev                      INTEGER NOT NULL,
  UNIQUE (id, recording_id)
) STRICT;

CREATE INDEX track_release ON track (release_id);

CREATE INDEX track_recording ON track (recording_id);

CREATE INDEX track_display_artist_credit ON track (display_artist_credit_id);

CREATE INDEX track_title ON track (listed, filed_title, id);

CREATE INDEX track_album ON track (listed, (release_id IS NULL), filed_album_artist, (album_year IS NULL), album_year, album_title, release_id, (CASE WHEN release_id IS NOT NULL THEN (display_disc_number IS NULL) END), (CASE WHEN release_id IS NOT NULL THEN display_disc_number END), (CASE WHEN release_id IS NOT NULL THEN (display_track_number IS NULL) END), (CASE WHEN release_id IS NOT NULL THEN display_track_number END), (CASE WHEN release_id IS NULL THEN filed_title END), id);

CREATE INDEX track_plays ON track (listed, (plays IS NULL), plays DESC, filed_title, id);

CREATE TABLE entity_successor (
  entity_id    INTEGER PRIMARY KEY,
  kind         TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  successor_id INTEGER NOT NULL,
  rev          INTEGER NOT NULL,
  FOREIGN KEY (entity_id, kind) REFERENCES entity(id, kind),
  FOREIGN KEY (successor_id, kind) REFERENCES entity(id, kind),
  CHECK (entity_id <> successor_id)
) STRICT;

CREATE INDEX entity_successor_successor ON entity_successor (successor_id);

CREATE TABLE listener_recording_state (
  listener_id          INTEGER NOT NULL REFERENCES listener(id),
  recording_id         INTEGER NOT NULL REFERENCES recording(id),
  plays                INTEGER NOT NULL DEFAULT 0 CHECK (plays >= 0),
  last_played_at_ms    INTEGER,
  last_played_date_ymd INTEGER,
  rating               INTEGER CHECK (rating IS NULL OR (rating BETWEEN 0 AND 100)),
  loved_sources        INTEGER NOT NULL DEFAULT 0 CHECK (loved_sources >= 0),
  loved                INTEGER GENERATED ALWAYS AS (loved_sources > 0) STORED,
  updated_at_revision  INTEGER NOT NULL,
  rev                  INTEGER NOT NULL,
  PRIMARY KEY (listener_id, recording_id)
) STRICT;

CREATE INDEX listener_recording_state_rev ON listener_recording_state (updated_at_revision, listener_id, recording_id);

CREATE TABLE album_play_totals (
  listener_id          INTEGER NOT NULL REFERENCES listener(id),
  tile_key             INTEGER NOT NULL,
  plays                INTEGER NOT NULL DEFAULT 0 CHECK (plays >= 0),
  last_played_at_ms    INTEGER,
  last_played_date_ymd INTEGER,
  updated_at_revision  INTEGER NOT NULL,
  rev                  INTEGER NOT NULL,
  PRIMARY KEY (listener_id, tile_key)
) STRICT;

CREATE INDEX album_play_totals_rev ON album_play_totals (updated_at_revision, listener_id, tile_key);

CREATE TABLE artwork_display (
  subject_kind    TEXT NOT NULL CHECK (subject_kind IN ('album_cover', 'artist_portrait', 'artist_header', 'person_portrait')),
  subject_key     TEXT NOT NULL CHECK (length(subject_key) > 0),
  entity_id       INTEGER REFERENCES entity(id),
  override_own    INTEGER NOT NULL DEFAULT 0 CHECK (override_own IN (0, 1)),
  image_id        INTEGER REFERENCES image(id),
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

CREATE VIRTUAL TABLE search_text USING fts5(
  title,
  artist,
  album,
  tokenize = 'trigram remove_diacritics 1'
);
