-- library.db: the schema after every migration, as SQLite keeps it.
-- Generated from crates/ritornel-store/migrations. Do not edit it: change the
-- schema with a new migration, then run `mise run schema`.
--
-- Migrations, each with the SHA-256 recorded when it is applied. A checksum
-- that changes here means a migration that has shipped was edited.
--   0001_initial  fbd75e7965aacd83bbb9224b65644ca24f4d3261ed4307d65e5825e42726ea2d
--   0002_delivery_pairing  b79ff8eb7e618160a5ff23c91977596d7c87279d0439dec4a3b93966a67e040d
--   0003_release_identification  fbbde915301f461d7676f0ca7e772b3df47c2c6de20ed44dffd054e59dbca811
--   0004_artwork  fe37d8a03bcd2232e7070e610e94d7b521ccf41073f1b4990e3a44a65839a46a
--   0005_nearest_release  25848a8b6398f65df12c469f4ca0f890aa26730ab29d81f2b230da48e72d486f

CREATE TABLE schema_migration (
  version        INTEGER PRIMARY KEY,
  name           TEXT NOT NULL,
  checksum       BLOB NOT NULL CHECK (length(checksum) = 32),     -- hash of the migration file; the server refuses to start if a shipped one changed
  applied_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE server (
  id                INTEGER PRIMARY KEY,
  public_uuid       BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- the server's own ID from its server.db
  name              TEXT NOT NULL,                                         -- untrusted display text
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE library_meta (
  id                INTEGER PRIMARY KEY CHECK (id = 1),
  library_uuid      BLOB NOT NULL CHECK (length(library_uuid) = 16),
  hub_server_id     INTEGER REFERENCES server(id),   -- NULL means released: no server may write
  hub_epoch         INTEGER NOT NULL,                -- raised by every release and adopt
  rev               INTEGER NOT NULL,                -- the revision counter itself: this row changes in every write transaction
  derived_schema_version INTEGER NOT NULL CHECK (derived_schema_version > 0),
  normalizer_version INTEGER NOT NULL CHECK (normalizer_version > 0),
  created_at_ms     INTEGER NOT NULL,
  history_input_revision INTEGER NOT NULL DEFAULT 0,
  catalog_revision INTEGER NOT NULL DEFAULT 0,
  projected_catalog_revision INTEGER NOT NULL DEFAULT 0,
  history_rebuild_pending INTEGER NOT NULL DEFAULT 0 CHECK (history_rebuild_pending IN (0, 1))
) STRICT;

CREATE TABLE library_revision (
  rev                  INTEGER PRIMARY KEY,
  method               TEXT NOT NULL,
  actor_session_uuid   BLOB CHECK (length(actor_session_uuid) = 16),
  actor_kind           TEXT CHECK (actor_kind IN ('person', 'agent', 'server')),
  committed_at_ms      INTEGER NOT NULL,
  command_uuid         BLOB UNIQUE CHECK (length(command_uuid) = 16),
  request_fingerprint  BLOB,
  result_json          TEXT,
  catalog_revision     INTEGER NOT NULL DEFAULT 0,
  CHECK (request_fingerprint IS NULL OR command_uuid IS NOT NULL),
  CHECK (result_json IS NULL OR request_fingerprint IS NOT NULL)
) STRICT;

CREATE TRIGGER library_revision_no_delete
BEFORE DELETE ON library_revision
BEGIN
  SELECT RAISE(ABORT, 'library revisions are permanent');
END;

CREATE TRIGGER library_revision_identity
BEFORE UPDATE ON library_revision
WHEN NEW.rev IS NOT OLD.rev OR NEW.command_uuid IS NOT OLD.command_uuid
  OR NEW.request_fingerprint IS NOT OLD.request_fingerprint OR NEW.method IS NOT OLD.method
  OR NEW.actor_session_uuid IS NOT OLD.actor_session_uuid OR NEW.actor_kind IS NOT OLD.actor_kind
  OR NEW.committed_at_ms IS NOT OLD.committed_at_ms OR NEW.catalog_revision IS NOT OLD.catalog_revision
  OR (NEW.result_json IS NOT OLD.result_json AND NEW.result_json IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'library revision identity is permanent');
END;

CREATE TRIGGER library_revision_no_replace
BEFORE INSERT ON library_revision
WHEN EXISTS (SELECT 1 FROM library_revision WHERE rev = NEW.rev OR command_uuid = NEW.command_uuid)
BEGIN
  SELECT RAISE(ABORT, 'library revisions are permanent');
END;

CREATE TABLE library_setting (
  id                INTEGER PRIMARY KEY,
  key               TEXT NOT NULL UNIQUE,
  value_json        TEXT NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE artist_credit (
  id                INTEGER PRIMARY KEY,
  display_text      TEXT NOT NULL,   -- the whole credit as one string
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE artist_credit_name (
  id                INTEGER PRIMARY KEY,
  artist_credit_id  INTEGER NOT NULL REFERENCES artist_credit(id),
  position          INTEGER NOT NULL,
  artist_id         INTEGER NOT NULL REFERENCES artist(id),
  credited_name     TEXT NOT NULL,              -- the name as written on this credit
  join_phrase       TEXT NOT NULL DEFAULT '',   -- text between this name and the next, such as ' & '
  rev               INTEGER NOT NULL,
  UNIQUE (artist_credit_id, position)
) STRICT;

CREATE TABLE source (
  id                INTEGER PRIMARY KEY,
  public_uuid       BLOB NOT NULL CHECK (length(public_uuid) = 16),
  kind              TEXT NOT NULL,
  name              TEXT NOT NULL,
  server_id         INTEGER REFERENCES server(id),
  root_id           INTEGER UNIQUE REFERENCES source(id),
  manage_tags       INTEGER NOT NULL DEFAULT 0 CHECK (manage_tags IN (0, 1)),
  manage_layout     INTEGER NOT NULL DEFAULT 0 CHECK (manage_layout IN (0, 1)),
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  role              TEXT NOT NULL,
  UNIQUE (role, public_uuid),
  UNIQUE (role, server_id, name),
  -- 'cache' already says what such a root holds, copies derived from the masters, so it keeps its word.
  CHECK (role = CASE WHEN kind IN ('master', 'cache') THEN 'root'
                     WHEN kind = 'images' THEN 'images' ELSE 'items' END),
  CHECK ((role = 'items') = (server_id IS NULL)),
  CHECK ((role = 'items' AND kind = 'folder') = (root_id IS NOT NULL)),
  CHECK ((role = 'root' AND kind = 'master') OR (manage_tags = 0 AND manage_layout = 0))
) STRICT;

CREATE TABLE artist_image (
  id                INTEGER PRIMARY KEY,
  artist_id         INTEGER NOT NULL REFERENCES artist(id),
  kind              TEXT NOT NULL CHECK (kind IN ('portrait')),   -- the square image for the circle and the banner
  image_id        INTEGER NOT NULL REFERENCES image(id),
  folder_id         INTEGER NOT NULL REFERENCES source(id),
  path              TEXT NOT NULL,                                -- relative to the folder, such as '<mbid>/portrait.deezer.0a1b2c.jpg'
  matched_by        TEXT NOT NULL CHECK (matched_by IN ('mbid', 'name')),   -- the artist's MusicBrainz ID, or their name where they have none
  source            TEXT,                                         -- who supplied it, as the manifest says: 'theaudiodb', 'deezer', 'owner'
  chosen_by         TEXT,                                         -- who chose it, as the manifest says: 'rule:v1', 'owner'
  rev               INTEGER NOT NULL,
  UNIQUE (artist_id, kind)
) STRICT;

CREATE INDEX artist_image_image ON artist_image (image_id);

CREATE TABLE source_item (
  id                    INTEGER PRIMARY KEY,
  public_uuid           BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  source_id    INTEGER NOT NULL REFERENCES source(id),   -- for a file, the folder, which names the root
  item_kind             TEXT NOT NULL,                              -- for example, 'file', 'scrobble_subject' or 'spotify_track'
  provider_key          TEXT NOT NULL,                              -- for a file, the path relative to the root; re-keyed when the file moves
  current_revision_id   INTEGER,                                    -- one of this item's own revisions, by the composite key below
  current_recording_id  INTEGER REFERENCES recording(id),           -- derived cache of the current placement, for reads
  size_bytes            INTEGER,                                    -- files: the whole file, tags included
  mtime_ms              INTEGER,                                    -- files: unchanged size and time let a rescan skip the file
  missing_since_ms      INTEGER,                                    -- files: set when a scan of a reachable root no longer finds the file, cleared if it returns
  retired_at_ms         INTEGER,                                    -- set when a different song took the path; the item keeps its rows
  first_seen_at_ms      INTEGER NOT NULL,                           -- the resolver processes items in this order
  rev                   INTEGER NOT NULL,
  FOREIGN KEY (id, current_revision_id) REFERENCES source_item_revision (source_item_id, id),
  CHECK (item_kind = 'file' OR (size_bytes IS NULL AND mtime_ms IS NULL AND missing_since_ms IS NULL))
) STRICT;

CREATE UNIQUE INDEX source_item_live_key
  ON source_item (source_id, item_kind, provider_key)
  WHERE retired_at_ms IS NULL;

CREATE TABLE source_item_revision (
  id                INTEGER PRIMARY KEY,
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  revision_number   INTEGER NOT NULL,                    -- counts from 1 per item; a listen names (item, revision_number)
  payload_hash      BLOB NOT NULL,
  payload_zstd      BLOB NOT NULL,
  container         TEXT,
  scan_error_kind   TEXT,
  scan_error_message TEXT,
  opus_output_gain_q8 INTEGER CHECK (opus_output_gain_q8 BETWEEN -32768 AND 32767),
  audio_asset_id    INTEGER REFERENCES audio_asset(id),  -- the audio this revision held; NULL if the file could not be read as audio
  observed_at_ms    INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  UNIQUE (source_item_id, revision_number),
  UNIQUE (source_item_id, payload_hash),
  UNIQUE (source_item_id, id)                          -- lets an item and its claims name a revision only together with its item
) STRICT;

CREATE TRIGGER source_item_revision_no_update
BEFORE UPDATE ON source_item_revision
BEGIN
  SELECT RAISE(ABORT, 'source_item_revision is immutable');
END;

CREATE TRIGGER source_item_revision_no_delete
BEFORE DELETE ON source_item_revision
BEGIN
  SELECT RAISE(ABORT, 'source_item_revision is immutable');
END;

CREATE TABLE placement (
  source_item_id   INTEGER PRIMARY KEY REFERENCES source_item(id),
  recording_id     INTEGER NOT NULL REFERENCES recording(id),
  track_id         INTEGER,
  release_id       INTEGER REFERENCES entity(id),
  release_group_id INTEGER REFERENCES entity(id),
  method           TEXT NOT NULL CHECK (method IN
                     ('user', 'same_audio', 'identifier', 'tags_duration', 'new', 'scrobble_text')),
  by_user          INTEGER NOT NULL DEFAULT 0 CHECK (by_user IN (0, 1)),
  needs_review     INTEGER NOT NULL DEFAULT 0 CHECK (needs_review IN (0, 1)),
  across_albums    INTEGER NOT NULL DEFAULT 0 CHECK (across_albums IN (0, 1)),
  rev              INTEGER NOT NULL,
  FOREIGN KEY (track_id, recording_id) REFERENCES track (id, recording_id),
  CHECK ((release_id IS NULL) = (release_group_id IS NULL)),
  CHECK (track_id IS NOT NULL OR release_id IS NULL)
) STRICT;

CREATE INDEX placement_recording ON placement (recording_id);

CREATE INDEX placement_track ON placement (track_id) WHERE track_id IS NOT NULL;

CREATE INDEX placement_release ON placement (release_id) WHERE release_id IS NOT NULL;

CREATE TABLE audio_asset (
  id                 INTEGER PRIMARY KEY,
  public_uuid        BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- a listen records which asset played
  hash_scheme        INTEGER NOT NULL,                                      -- versions the hash so it can be replaced; scheme 1 is the audio-hash spike's
  audio_hash         BLOB NOT NULL,                                         -- BLAKE3 over the scheme, codec, codec parameters and every audio packet's payload
  flac_md5           BLOB,                                                  -- STREAMINFO MD5 of the decoded audio when not zero; evidence only, never a key
  codec              TEXT NOT NULL,
  sample_rate_hz     INTEGER NOT NULL,
  channel_layout     TEXT NOT NULL,
  bit_depth          INTEGER,
  bitrate_kbps       INTEGER,
  lossless           INTEGER NOT NULL CHECK (lossless IN (0, 1)),
  duration_ms        INTEGER NOT NULL,                                      -- from the packets read
  rev                INTEGER NOT NULL,
  UNIQUE (hash_scheme, audio_hash)
) STRICT;

CREATE TABLE image (
  id                INTEGER PRIMARY KEY,
  public_uuid       BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- the contract's imageId; a changed image is a new row
  content_hash      BLOB NOT NULL UNIQUE,
  dominant_color    INTEGER CHECK (dominant_color BETWEEN 0 AND 92004
                         AND (dominant_color & 255) <= 100),   -- hue in degrees, saturation in the low byte
  mime_type         TEXT NOT NULL,
  width             INTEGER,
  height            INTEGER,
  size_bytes        INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE revision_image (
  id                INTEGER PRIMARY KEY,
  revision_id       INTEGER NOT NULL REFERENCES source_item_revision(id),
  image_id        INTEGER NOT NULL REFERENCES image(id),
  position          INTEGER NOT NULL,   -- order within the file; folder images follow the embedded ones
  source_kind       TEXT NOT NULL CHECK (source_kind IN ('embedded', 'folder_image')),
  file_name         TEXT,               -- folder image: its name beside the audio file, such as 'cover.jpg'
  picture_type      INTEGER,            -- embedded: the tag format's own type number; 3 is a front cover
  rev               INTEGER NOT NULL,
  UNIQUE (revision_id, position),
  CHECK ((source_kind = 'folder_image') = (file_name IS NOT NULL))
) STRICT;

CREATE INDEX revision_image_image ON revision_image (image_id);

CREATE VIRTUAL TABLE search_text USING fts5(
  title,
  artist,
  album,
  tokenize = 'trigram remove_diacritics 1'
);

CREATE TABLE 'search_text_data'(id INTEGER PRIMARY KEY, block BLOB);

CREATE TABLE 'search_text_idx'(segid, term, pgno, PRIMARY KEY(segid, term)) WITHOUT ROWID;

CREATE TABLE 'search_text_content'(id INTEGER PRIMARY KEY, c0, c1, c2);

CREATE TABLE 'search_text_docsize'(id INTEGER PRIMARY KEY, sz BLOB);

CREATE TABLE 'search_text_config'(k PRIMARY KEY, v) WITHOUT ROWID;

CREATE TABLE listener (
  id                INTEGER PRIMARY KEY,
  public_uuid       BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  name              TEXT NOT NULL,
  zone_periods_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(zone_periods_json)),
  zones_rev         INTEGER NOT NULL DEFAULT 0,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE history_endpoint (
  id                   INTEGER PRIMARY KEY,
  public_uuid          BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  kind                 TEXT NOT NULL CHECK (kind IN ('player', 'device_log', 'device_counter', 'service', 'import', 'manual')),
  server_id            INTEGER REFERENCES server(id),   -- a player's server
  name                 TEXT NOT NULL,
  player_uuid          BLOB CHECK (player_uuid IS NULL OR length(player_uuid) = 16),
  cursor_json          TEXT CHECK (cursor_json IS NULL OR json_valid(cursor_json)),
  cursor_updated_at_ms INTEGER,
  rev                  INTEGER NOT NULL,
  CHECK (kind <> 'player' OR server_id IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX history_endpoint_manual ON history_endpoint (kind) WHERE kind = 'manual';

CREATE TABLE service_account (
  id                  INTEGER PRIMARY KEY,
  public_uuid         BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  service             TEXT NOT NULL CHECK (service IN ('lastfm')),
  account_name        TEXT NOT NULL,                                          -- as the service spells it; untrusted display text
  listener_id         INTEGER NOT NULL REFERENCES listener(id),               -- whose plays and loves these are
  endpoint_id         INTEGER NOT NULL UNIQUE REFERENCES history_endpoint(id),   -- of kind 'service': the account's plays are its observations
  source_id  INTEGER NOT NULL UNIQUE REFERENCES source(id),    -- of the service's kind: what a play was of is one of its items
  created_at_ms       INTEGER NOT NULL,
  rev                 INTEGER NOT NULL,
  UNIQUE (service, account_name COLLATE NOCASE)
) STRICT;

CREATE TABLE history_observation (
  id                    INTEGER PRIMARY KEY,
  public_uuid           BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  endpoint_id           INTEGER NOT NULL REFERENCES history_endpoint(id),
  external_key            BLOB NOT NULL,                        -- made by the reporter and never from a clock of ours; a listen's is its 16-byte ID
  kind                  TEXT NOT NULL CHECK (kind IN ('capture', 'scrobble_import', 'stream_import', 'device_log', 'device_counter', 'adjustment')),
  source_item_id        INTEGER REFERENCES source_item(id),   -- the master behind the copy played, or the device file; NULL on an adjustment
  listener_id           INTEGER NOT NULL REFERENCES listener(id),   -- as claimed at ingest; on an adjustment, who made it

  -- Clocks. history.md decision 20.
  captured_at_ms        INTEGER NOT NULL,                     -- the reporter's wall clock when it made or read the record
  received_at_ms        INTEGER NOT NULL,                     -- the hub's clock at ingest
  sent_at_ms            INTEGER,                              -- the sender's wall clock at this send; every send, retries included, is stamped afresh
  sent_mono_ms          INTEGER,                              -- the sender's monotonic clock at this send: one that keeps counting while the machine sleeps
  sent_boot_uuid          BLOB CHECK (length(sent_boot_uuid) = 16),   -- the sender's boot at this send; equal to a listen's own boot ID means its age is exact
  clock_skew_ms         INTEGER,                              -- sender minus hub, measured by the hub at the send

  -- Zone and local date, only what the source knew. Frozen. Assumed zones are worked out at derive time. history.md decisions 18 and 19.
  zone_name             TEXT,                                 -- IANA name
  zone_basis            TEXT NOT NULL CHECK (zone_basis IN ('captured', 'offset_only', 'none')),
  utc_offset_minutes    INTEGER,
  local_date_ymd        INTEGER,                              -- YYYYMMDD
  local_hour            INTEGER,

  -- What observations are looked up by. Everything else is in the record.
  played_at_ms          INTEGER,                              -- when the source says it played: a listen's start, an import's time, a log line's end by the device's wall clock; NULL for a counter play or an adjustment
  continues_observation_uuid  BLOB CHECK (length(continues_observation_uuid) = 16),   -- a listen's: the earlier listen it resumes
  device_read_id        INTEGER REFERENCES device_read(id),   -- a device observation's: the read that brought it in
  device_object_id        INTEGER REFERENCES device_object(id),       -- a device play's: the lifetime that held its file; NULL: matched to none
  device_ended_at_ms    INTEGER,                              -- a log line's: end timestamp by the device's wall clock, where given
  host_zone             TEXT CHECK (host_zone IS NULL OR length(host_zone) > 0),   -- a log line's: the host's IANA zone when it was read, where known
  ingested_at_revision  INTEGER NOT NULL,

  record_version        INTEGER NOT NULL,
  record                TEXT NOT NULL CHECK (json_valid(record)),   -- what it says, in the shape its kind and record_version give: "Observation records" in history.md
  rev                   INTEGER NOT NULL,
  UNIQUE (endpoint_id, external_key),
  CHECK (kind <> 'capture' OR source_item_id IS NOT NULL),
  CHECK (kind <> 'adjustment' OR source_item_id IS NULL),
  CHECK (kind = 'capture' OR continues_observation_uuid IS NULL),
  CHECK ((kind IN ('device_log', 'device_counter')) = (device_read_id IS NOT NULL)),
  CHECK (kind = 'device_log' OR (device_ended_at_ms IS NULL AND host_zone IS NULL)),
  CHECK (kind <> 'device_counter' OR device_object_id IS NOT NULL),
  CHECK (kind <> 'device_log' OR device_object_id IS NULL OR source_item_id IS NOT NULL),
  CHECK (kind IN ('device_log', 'device_counter') OR device_object_id IS NULL),
  CHECK (kind NOT IN ('capture', 'scrobble_import', 'stream_import') OR played_at_ms IS NOT NULL),
  CHECK (kind NOT IN ('device_counter', 'adjustment') OR played_at_ms IS NULL),
  CHECK ((zone_basis = 'captured') = (zone_name IS NOT NULL)),
  CHECK (zone_basis <> 'offset_only' OR utc_offset_minutes IS NOT NULL)
) STRICT;

CREATE INDEX observation_time ON history_observation (kind, endpoint_id, played_at_ms);

CREATE INDEX observation_continuation ON history_observation (continues_observation_uuid)
  WHERE continues_observation_uuid IS NOT NULL;

CREATE INDEX observation_device_object ON history_observation (device_object_id)
  WHERE device_object_id IS NOT NULL;

CREATE TABLE history_observation_raw (
  observation_id  INTEGER PRIMARY KEY REFERENCES history_observation(id),
  raw_zstd        BLOB NOT NULL,      -- the reply as an outside source sent it, less what is private, compressed with zstd at level 3; nothing is derived from it
  rev             INTEGER NOT NULL
) STRICT;

CREATE TRIGGER history_observation_raw_no_update
BEFORE UPDATE ON history_observation_raw
BEGIN
  SELECT RAISE(ABORT, 'history_observation_raw is immutable: nothing is changed');
END;

CREATE TRIGGER history_observation_raw_no_delete
BEFORE DELETE ON history_observation_raw
BEGIN
  SELECT RAISE(ABORT, 'history_observation_raw is immutable: nothing is deleted');
END;

CREATE INDEX history_observation_source_item ON history_observation (source_item_id);

CREATE TRIGGER history_observation_no_update
BEFORE UPDATE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: record an adjustment instead');
END;

CREATE TRIGGER history_observation_no_delete
BEFORE DELETE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: nothing is deleted');
END;

CREATE TABLE history_ingest_conflict (
  id                       INTEGER PRIMARY KEY,
  endpoint_id              INTEGER NOT NULL REFERENCES history_endpoint(id),
  external_key             BLOB NOT NULL,
  existing_observation_id  INTEGER NOT NULL REFERENCES history_observation(id),
  payload_json             TEXT NOT NULL,
  received_at_ms           INTEGER NOT NULL,
  rev                      INTEGER NOT NULL
) STRICT;

CREATE TABLE play_event (
  id                  INTEGER PRIMARY KEY,
  public_uuid         BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- 16 bytes computed from the earliest observation's endpoint and source key; not a UUIDv7. A rebuild returns the same ID, and the ID changes if that observation changes
  listener_id         INTEGER NOT NULL REFERENCES listener(id),
  recording_id        INTEGER REFERENCES recording(id),          -- canonical; NULL while the source item is unbound
  track_id            INTEGER REFERENCES track(id),   -- from the placement, when it names one
  source_item_id      INTEGER REFERENCES source_item(id),        -- so an unbound play can still be shown
  heard_album_id      INTEGER REFERENCES heard_album(id),
  album_spelling      TEXT,

  -- Time: nullable, with separate axes.
  event_at_ms         INTEGER,                                   -- the start when it can be computed; NULL for an undated play
  time_anchor         TEXT NOT NULL CHECK (time_anchor IN ('start', 'end', 'none')),   -- what the source reported
  clock_basis         TEXT NOT NULL CHECK (clock_basis IN ('hub_age', 'server_wall', 'device_wall', 'device_offset', 'source_utc', 'none')),   -- which clock the instant rests on
  time_precision_ms   INTEGER,
  zone_name           TEXT,
  zone_basis          TEXT NOT NULL CHECK (zone_basis IN ('captured', 'assumed', 'offset_only', 'none')),
  utc_offset_minutes  INTEGER,
  local_date_ymd      INTEGER,                                   -- YYYYMMDD
  month_day           INTEGER,                                   -- MMDD, for "on this day"
  local_hour          INTEGER,
  local_dow           INTEGER,                                   -- 0 is Sunday
  calendar_basis      TEXT NOT NULL CHECK (calendar_basis IN ('zone', 'device_wall', 'offset', 'none')),   -- where the local date came from
  not_before_ms       INTEGER,                                   -- bounds of an event with no time
  not_after_ms        INTEGER,

  evidence_class      TEXT NOT NULL CHECK (evidence_class IN ('observed', 'manual')),
  played_ms           INTEGER,
  track_duration_ms   INTEGER,
  outcome             TEXT NOT NULL CHECK (outcome IN ('listened', 'skipped', 'partial', 'unknown')),
  counts              INTEGER NOT NULL CHECK (counts IN (0, 1)),
  count_basis         TEXT NOT NULL CHECK (count_basis IN ('play_rule', 'source_verdict', 'device_position')),
  play_rule_version   INTEGER NOT NULL,
  grouper_version     INTEGER NOT NULL,
  excluded            INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),   -- an active 'exclude' targets one of its observations
  context_kind        TEXT CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_uuid         BLOB CHECK (length(context_uuid) = 16),
  shuffle             INTEGER CHECK (shuffle IN (0, 1)),
  is_ours             INTEGER NOT NULL CHECK (is_ours IN (0, 1)),
  rev                 INTEGER NOT NULL
) STRICT;

CREATE INDEX play_event_recent ON play_event (listener_id, event_at_ms DESC, public_uuid DESC);

CREATE INDEX play_event_counted ON play_event (listener_id, recording_id, event_at_ms DESC)
  WHERE counts = 1 AND excluded = 0;

CREATE INDEX play_event_on_this_day ON play_event (listener_id, month_day, local_date_ymd);

CREATE INDEX counted_date ON play_event (listener_id, local_date_ymd)
  WHERE counts = 1 AND excluded = 0 AND local_date_ymd IS NOT NULL;

CREATE INDEX play_event_at ON play_event (event_at_ms)
  WHERE event_at_ms IS NOT NULL;

CREATE INDEX play_event_heard_album ON play_event (heard_album_id, counts, excluded)
  WHERE heard_album_id IS NOT NULL;

CREATE INDEX play_event_album_listed ON play_event (listener_id, counts, excluded, heard_album_id, local_date_ymd, event_at_ms)
  WHERE heard_album_id IS NOT NULL;

CREATE TABLE play_event_observation (
  id              INTEGER PRIMARY KEY,
  play_event_id   INTEGER NOT NULL REFERENCES play_event(id),
  observation_id  INTEGER NOT NULL REFERENCES history_observation(id),
  role            TEXT NOT NULL CHECK (role IN ('primary', 'corroborating')),   -- the primary supplies time, played time and outcome
  rev             INTEGER NOT NULL,
  joined_by       TEXT CHECK (joined_by IN ('chain', 'echo', 'repeat', 'start', 'during', 'renamed', 'pin')),
  UNIQUE (play_event_id, observation_id)
) STRICT;

CREATE INDEX play_event_observation_observation ON play_event_observation (observation_id);

CREATE INDEX play_members ON play_event_observation (play_event_id, role, observation_id);

CREATE TABLE history_adjustment (
  observation_id      INTEGER PRIMARY KEY REFERENCES history_observation(id),   -- the adjustment's own observation
  verb                TEXT NOT NULL CHECK (verb IN ('exclude', 'set_listener', 'split', 'join', 'set_clock_offset', 'set_recording', 'revoke')),
  set_listener_id     INTEGER REFERENCES listener(id),           -- set_listener: who the plays move to
  target_endpoint_id  INTEGER REFERENCES history_endpoint(id),   -- a target by window: this endpoint's observations in the range. NULL when the targets are listed
  target_from_at_ms      INTEGER,                                   -- NULL is open
  target_to_at_ms        INTEGER,
  clock_offset_ms     INTEGER,                                   -- set_clock_offset: added to times dated by that endpoint's wall clock
  recording_id        INTEGER REFERENCES recording(id),          -- set_recording: stored as named; read through entity_successor. NULL means unbound
  track_id       INTEGER,                                   -- set_recording: an optional track on recording_id
  source_item_id      INTEGER REFERENCES source_item(id),        -- set_recording by window: only observations of this source item
  note                TEXT,
  actor_session_uuid   BLOB CHECK (length(actor_session_uuid) = 16),   -- the client session that made the adjustment
  rev                 INTEGER NOT NULL,
  FOREIGN KEY (track_id, recording_id) REFERENCES track (id, recording_id),
  CHECK ((verb = 'set_listener') = (set_listener_id IS NOT NULL)),
  CHECK ((verb = 'set_clock_offset') = (clock_offset_ms IS NOT NULL)),
  CHECK (verb <> 'set_clock_offset' OR target_endpoint_id IS NOT NULL),
  CHECK (verb NOT IN ('split', 'join', 'revoke') OR target_endpoint_id IS NULL),
  CHECK (target_endpoint_id IS NOT NULL OR (target_from_at_ms IS NULL AND target_to_at_ms IS NULL)),
  CHECK (verb <> 'set_recording' OR target_from_at_ms IS NULL OR target_to_at_ms IS NULL OR target_from_at_ms < target_to_at_ms),
  CHECK (verb = 'set_recording' OR (recording_id IS NULL AND track_id IS NULL AND source_item_id IS NULL)),
  CHECK (track_id IS NULL OR recording_id IS NOT NULL),
  CHECK (source_item_id IS NULL OR target_endpoint_id IS NOT NULL)
) STRICT;

CREATE TRIGGER history_adjustment_kind
BEFORE INSERT ON history_adjustment
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'adjustment'
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment holds the detail of an adjustment and of nothing else');
END;

CREATE TRIGGER history_adjustment_no_update
BEFORE UPDATE ON history_adjustment
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment is immutable: revoke it instead');
END;

CREATE TRIGGER history_adjustment_no_delete
BEFORE DELETE ON history_adjustment
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment is immutable: nothing is deleted');
END;

CREATE TABLE history_adjustment_target (
  id                     INTEGER PRIMARY KEY,
  adjustment_id          INTEGER NOT NULL REFERENCES history_adjustment(observation_id),
  target_observation_id  INTEGER NOT NULL REFERENCES history_observation(id),   -- for 'revoke', the adjustment being undone
  rev                    INTEGER NOT NULL
) STRICT;

CREATE UNIQUE INDEX adjustment_forward ON history_adjustment_target (adjustment_id, target_observation_id);

CREATE INDEX adjustment_reverse ON history_adjustment_target (target_observation_id, adjustment_id);

CREATE TRIGGER history_adjustment_target_no_update
BEFORE UPDATE ON history_adjustment_target
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment_target is immutable: revoke the adjustment instead');
END;

CREATE TRIGGER history_adjustment_target_no_delete
BEFORE DELETE ON history_adjustment_target
BEGIN
  SELECT RAISE(ABORT, 'history_adjustment_target is immutable: nothing is deleted');
END;

CREATE TABLE artist_key (
  id                  INTEGER PRIMARY KEY,
  key_kind            TEXT NOT NULL CHECK (key_kind IN ('mbid', 'name')),
  key_value           TEXT NOT NULL CHECK (length(key_value) > 0),
  artist_id           INTEGER NOT NULL REFERENCES artist(id),
  normalizer_version  INTEGER,                                             -- NULL for 'mbid'; the normaliser version that made key_value for 'name'
  rev                 INTEGER NOT NULL,
  UNIQUE (key_kind, key_value),
  CHECK ((key_kind = 'mbid') = (normalizer_version IS NULL))
) STRICT;

CREATE INDEX artist_key_artist ON artist_key (artist_id);

CREATE TABLE import_run (
  id                    INTEGER PRIMARY KEY,
  public_uuid           BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- the run as the client staged it
  endpoint_id           INTEGER NOT NULL REFERENCES history_endpoint(id),
  applied_by_server_id  INTEGER NOT NULL REFERENCES server(id),
  session_uuid          BLOB CHECK (length(session_uuid) = 16),                -- the session that asked, when one did
  reader                TEXT NOT NULL,                                       -- the program and version that read it
  records_hash          BLOB NOT NULL CHECK (length(records_hash) = 32),     -- SHA-256 of the kept records in their own order: the same archive has the same hash, whatever is stored
  streams               INTEGER NOT NULL CHECK (streams >= 0),               -- the streams the archive held
  new_streams           INTEGER NOT NULL CHECK (new_streams BETWEEN 0 AND streams),   -- of those, the ones it stored
  state                 TEXT NOT NULL DEFAULT 'applied' CHECK (state IN ('applied', 'undone')),
  applied_at_ms         INTEGER NOT NULL,
  undone_at_ms          INTEGER,
  created_at_ms         INTEGER NOT NULL,
  rev                   INTEGER NOT NULL,
  CHECK ((state = 'undone') = (undone_at_ms IS NOT NULL))
) STRICT;

CREATE TRIGGER import_run_identity
BEFORE UPDATE ON import_run
WHEN OLD.state <> 'applied'
  OR NEW.state <> 'undone'
  OR NEW.undone_at_ms IS NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.public_uuid IS NOT OLD.public_uuid
  OR NEW.endpoint_id IS NOT OLD.endpoint_id
  OR NEW.applied_by_server_id IS NOT OLD.applied_by_server_id
  OR NEW.session_uuid IS NOT OLD.session_uuid
  OR NEW.reader IS NOT OLD.reader
  OR NEW.records_hash IS NOT OLD.records_hash
  OR NEW.streams IS NOT OLD.streams
  OR NEW.new_streams IS NOT OLD.new_streams
  OR NEW.applied_at_ms IS NOT OLD.applied_at_ms
  OR NEW.created_at_ms IS NOT OLD.created_at_ms
BEGIN
  SELECT RAISE(ABORT, 'import_run only transitions once from applied to undone');
END;

CREATE TRIGGER import_run_no_delete
BEFORE DELETE ON import_run
BEGIN
  SELECT RAISE(ABORT, 'import_run is immutable: nothing is deleted');
END;

CREATE TABLE import_run_stream (
  run_id          INTEGER NOT NULL REFERENCES import_run(id),
  observation_id  INTEGER NOT NULL REFERENCES history_observation(id),   -- every stream the run's archive held, new or stored before
  platform        TEXT CHECK (platform IN ('ios', 'android', 'mac', 'windows', 'linux', 'other')),   -- what the run's reader says it was played on: the operating system only
  hardware_kind   TEXT CHECK (hardware_kind IN ('computer', 'phone', 'tablet', 'watch', 'speaker', 'tv', 'car', 'console', 'group', 'other')),   -- the hardware the sound came out of
  via             TEXT CHECK (via IN ('app', 'web', 'cast', 'connect', 'airplay', 'other')),   -- how that device played it
  rev             INTEGER NOT NULL,
  PRIMARY KEY (run_id, observation_id)
) STRICT;

CREATE INDEX import_run_stream_observation ON import_run_stream (observation_id, run_id);

CREATE TRIGGER import_run_stream_kind
BEFORE INSERT ON import_run_stream
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'stream_import'
BEGIN
  SELECT RAISE(ABORT, 'import_run_stream holds streams and nothing else');
END;

CREATE TRIGGER import_run_stream_no_update
BEFORE UPDATE ON import_run_stream
BEGIN
  SELECT RAISE(ABORT, 'import_run_stream is immutable');
END;

CREATE TRIGGER import_run_stream_no_delete
BEFORE DELETE ON import_run_stream
BEGIN
  SELECT RAISE(ABORT, 'import_run_stream is immutable: nothing is deleted');
END;

CREATE TABLE heard_artist (
  id                 INTEGER PRIMARY KEY,
  artist_id          INTEGER UNIQUE REFERENCES artist(id),   -- the library's artist a bound play's credit names, as canonical when linked; NULL for a name
  name_key           TEXT,                                   -- a name's key (accents folded, no leading 'The' or featured credit); NULL for the library's
  name               TEXT,                                   -- a name's spelling played most; NULL for the library's
  library_artist_id  INTEGER REFERENCES artist(id),          -- for a name, the library's artist it is, when exactly one it can be has its key
  rev                INTEGER NOT NULL,
  CHECK ((artist_id IS NULL) = (name_key IS NOT NULL)),
  CHECK ((name_key IS NULL) = (name IS NULL)),
  CHECK (name_key IS NOT NULL OR library_artist_id IS NULL)
) STRICT;

CREATE UNIQUE INDEX heard_artist_name ON heard_artist (name_key) WHERE name_key IS NOT NULL;

CREATE TABLE heard_album (
  id                INTEGER PRIMARY KEY,
  release_group_id  INTEGER UNIQUE REFERENCES release_group(id),   -- the record a bound play was heard from; NULL for a name
  heard_artist_id   INTEGER REFERENCES heard_artist(id),           -- the artist's name it is under; NULL for the library's
  name_key          TEXT,                                          -- a name's key under its artist; NULL for the library's
  name              TEXT,                                          -- a name's spelling played most; NULL for the library's
  library_group_id  INTEGER REFERENCES release_group(id),          -- for a name, the library's record it is, when its artist is the library's and exactly one of theirs has its title
  rev               INTEGER NOT NULL,
  CHECK ((release_group_id IS NULL) = (heard_artist_id IS NOT NULL)),
  CHECK ((heard_artist_id IS NULL) = (name_key IS NULL)),
  CHECK ((name_key IS NULL) = (name IS NULL)),
  CHECK (name_key IS NOT NULL OR library_group_id IS NULL)
) STRICT;

CREATE UNIQUE INDEX heard_album_name ON heard_album (heard_artist_id, name_key)
  WHERE heard_artist_id IS NOT NULL;

CREATE TABLE play_event_artist (
  id               INTEGER PRIMARY KEY,
  heard_artist_id  INTEGER NOT NULL REFERENCES heard_artist(id),
  play_event_id    INTEGER NOT NULL REFERENCES play_event(id),
  listener_id      INTEGER NOT NULL REFERENCES listener(id),     -- the play's
  counted          INTEGER NOT NULL CHECK (counted IN (0, 1)),   -- counts and not excluded
  local_date_ymd   INTEGER,                                      -- YYYYMMDD
  event_at_ms      INTEGER,                                      -- the play's, so that one stamped after now is never a list's first or last
  spelling         TEXT,                                         -- the name as the play gave it, for a name
  rev              INTEGER NOT NULL,
  UNIQUE (play_event_id, heard_artist_id)
) STRICT;

CREATE INDEX play_event_artist_heard ON play_event_artist (heard_artist_id, counted);

CREATE INDEX play_event_artist_listed ON play_event_artist (listener_id, counted, heard_artist_id, local_date_ymd, event_at_ms);

CREATE TABLE sidecar (
  id                 INTEGER PRIMARY KEY, -- the evidence revision ID
  source_id INTEGER NOT NULL REFERENCES source(id),
  rel_path           TEXT NOT NULL,
  current            INTEGER NOT NULL CHECK (current IN (0, 1)),
  content_hash       BLOB NOT NULL CHECK (length(content_hash) = 32),
  content_zstd       BLOB NOT NULL,
  observed_at_ms     INTEGER NOT NULL,
  content_rev        INTEGER NOT NULL,
  size_bytes         INTEGER NOT NULL,
  mtime_ms           INTEGER NOT NULL,
  missing_since_ms   INTEGER,
  first_seen_at_ms   INTEGER NOT NULL,
  rev                INTEGER NOT NULL,
  UNIQUE (source_id, rel_path, content_hash)
) STRICT;

CREATE UNIQUE INDEX sidecar_current_path ON sidecar (source_id, rel_path) WHERE current = 1;

CREATE TRIGGER sidecar_content_no_update
BEFORE UPDATE OF id, source_id, rel_path, content_hash, content_zstd,
                 observed_at_ms, content_rev, first_seen_at_ms ON sidecar
BEGIN
  SELECT RAISE(ABORT, 'sidecar evidence is immutable');
END;

CREATE TRIGGER sidecar_no_delete
BEFORE DELETE ON sidecar
BEGIN
  SELECT RAISE(ABORT, 'sidecar evidence is immutable');
END;

CREATE TRIGGER sidecar_no_replace
BEFORE INSERT ON sidecar
WHEN EXISTS (SELECT 1 FROM sidecar WHERE id = NEW.id)
  OR EXISTS (SELECT 1 FROM sidecar
             WHERE source_id = NEW.source_id AND rel_path = NEW.rel_path
               AND (content_hash = NEW.content_hash OR first_seen_at_ms <> NEW.first_seen_at_ms
                    OR (current AND NEW.current)))
BEGIN
  SELECT RAISE(ABORT, 'sidecar evidence is immutable');
END;

CREATE TABLE lookup_response (
  id                INTEGER PRIMARY KEY,
  catalog         TEXT NOT NULL,                  -- 'musicbrainz'
  request_kind      TEXT NOT NULL,                  -- 'disc'
  request_key       TEXT NOT NULL,                  -- the disc ID
  includes          TEXT NOT NULL,                  -- what the request asked to be included
  status            INTEGER NOT NULL CHECK (status IN (200, 404)),
  body_zstd         BLOB NOT NULL,
  body_hash         BLOB NOT NULL CHECK (length(body_hash) = 32),   -- BLAKE3 of body
  received_at_ms    INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX lookup_response_request
  ON lookup_response (catalog, request_kind, request_key, includes, id);

CREATE TRIGGER lookup_response_no_update
BEFORE UPDATE ON lookup_response
BEGIN
  SELECT RAISE(ABORT, 'lookup_response is immutable');
END;

CREATE TRIGGER lookup_response_no_delete
BEFORE DELETE ON lookup_response
BEGIN
  SELECT RAISE(ABORT, 'lookup_response is immutable');
END;

CREATE TRIGGER lookup_response_no_replace
BEFORE INSERT ON lookup_response
WHEN EXISTS (SELECT 1 FROM lookup_response WHERE id = NEW.id)
BEGIN
  SELECT RAISE(ABORT, 'lookup_response is immutable');
END;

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
  actor_session_uuid  BLOB CHECK (length(actor_session_uuid) = 16),          -- the client session it was said through
  rated_at_ms        INTEGER NOT NULL,                                     -- when it was said, by whoever said it: for a love from Last.fm, the time Last.fm gives
  rev                INTEGER NOT NULL,
  CHECK ((kind = 'rating' AND cleared = 0) = (value IS NOT NULL)),
  CHECK ((recording_id IS NULL) <> (source_item_id IS NULL)),              -- it is about a recording or about a source item: one or the other
  CHECK ((endpoint_id IS NULL) = (actor_kind IS NOT NULL)),                -- said here by someone, or reported by something: one or the other
  CHECK ((endpoint_id IS NULL) = (source_item_id IS NULL)),                -- and the two go together: a report names a source item, and what is said here names a recording
  CHECK (actor_session_uuid IS NULL OR actor_kind IS NOT NULL)
) STRICT;

CREATE TRIGGER listener_rating_no_delete
BEFORE DELETE ON listener_rating
BEGIN
  SELECT RAISE(ABORT, 'listener_rating is append-only: clearing a rating is a new row');
END;

CREATE INDEX listener_rating_listener ON listener_rating (listener_id);

CREATE INDEX listener_rating_reported ON listener_rating (endpoint_id, kind, source_item_id);

CREATE UNIQUE INDEX history_endpoint_player ON history_endpoint (player_uuid) WHERE kind = 'player';

CREATE TRIGGER history_endpoint_player_named
BEFORE INSERT ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_uuid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

CREATE TRIGGER history_endpoint_player_stays_named
BEFORE UPDATE ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_uuid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

CREATE TABLE device (
  id                 INTEGER PRIMARY KEY,
  public_uuid        BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- the contract's deviceId
  kind               TEXT NOT NULL CHECK (kind IN ('portable', 'folder')),
  family             TEXT NOT NULL CHECK (length(family) > 0),              -- 'folder', 'rockbox'
  removable          INTEGER NOT NULL CHECK (removable IN (0, 1)),          -- a player or a folder on a removable volume, not an always-present folder
  name               TEXT NOT NULL CHECK (length(name) > 0),
  icon_key           TEXT,                                                  -- NULL: the family's default for the model
  setup              TEXT NOT NULL CHECK (setup IN ('new', 'ignored', 'ready', 'forgotten')),
  listener_id        INTEGER REFERENCES listener(id),                       -- whose plays its plays are
  endpoint_id        INTEGER REFERENCES history_endpoint(id),               -- 'device_log' with a log_clock, else 'device_counter': where its plays are read from

  -- Policy, by value, so that it means the same wherever the library goes.
  format_json        TEXT NOT NULL CHECK (json_valid(format_json)),         -- the encoder's settings themselves, never a profile's name
  folder_purpose     TEXT CHECK (folder_purpose IS NULL OR length(folder_purpose) > 0),
  cover_px           INTEGER CHECK (cover_px > 0),                          -- NULL: no image
  id3v1              INTEGER NOT NULL CHECK (id3v1 IN (0, 1)),
  layout             TEXT NOT NULL CHECK (length(layout) > 0),
  music_root         TEXT NOT NULL,                                         -- under the storage root
  reserve_bytes      INTEGER CHECK (reserve_bytes >= 0),                    -- NULL: the larger of 1% and 256 MB
  limit_bytes        INTEGER CHECK (limit_bytes > 0),                       -- an always-present folder's cap
  when_full          TEXT NOT NULL CHECK (when_full IN ('ask', 'fill')),
  on_connect         TEXT CHECK (on_connect IN ('nothing', 'ask', 'sync')),
  on_library_change  TEXT CHECK (on_library_change IN ('nothing', 'sync')),
  read_plays         INTEGER NOT NULL CHECK (read_plays IN (0, 1)),
  scrobble_plays     INTEGER NOT NULL CHECK (scrobble_plays IN (0, 1)),
  log_clock          TEXT CHECK (log_clock IN ('local', 'utc')),            -- NULL where the device keeps no play log
  remind_after_days  INTEGER CHECK (remind_after_days > 0),                 -- NULL: never
  rules_revision     INTEGER NOT NULL DEFAULT 0 CHECK (rules_revision >= 0),-- moves whenever sync_rule rows for this target change

  -- As last seen.
  write_bps          INTEGER CHECK (write_bps > 0),                         -- the write speed last measured
  capacity_bytes     INTEGER CHECK (capacity_bytes >= 0),
  free_bytes         INTEGER CHECK (free_bytes >= 0),
  probe_json         TEXT CHECK (json_valid(probe_json)),                   -- the probe as the device gave it
  last_read_at_ms    INTEGER,
  created_at_ms      INTEGER NOT NULL,
  forgotten_at_ms    INTEGER,
  rev                INTEGER NOT NULL,
  ejected_at_ms      INTEGER,
  CHECK (kind <> 'portable' OR (removable = 1 AND folder_purpose IS NULL)),
  CHECK (removable = 0 OR limit_bytes IS NULL),
  CHECK ((removable = 1) = (on_connect IS NOT NULL)),
  CHECK ((removable = 0) = (on_library_change IS NOT NULL)),
  CHECK ((setup = 'forgotten') = (forgotten_at_ms IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX device_endpoint ON device (endpoint_id)
  WHERE endpoint_id IS NOT NULL AND setup <> 'forgotten';

CREATE TABLE device_identity (
  id               INTEGER PRIMARY KEY,
  device_id        INTEGER NOT NULL REFERENCES device(id),
  transport        TEXT NOT NULL CHECK (length(transport) > 0),
  volume_serial    TEXT,                                              -- the filesystem's own
  volume_bytes     INTEGER CHECK (volume_bytes > 0),
  partition_id     TEXT,
  host_server_id   INTEGER REFERENCES server(id),                     -- the server an always-present folder is on
  root_uuid         BLOB CHECK (length(root_uuid) = 16),                -- a folder's, opaque: its path is in the host's server.db
  relative_path    TEXT,                                              -- a removable folder's path on its volume
  first_seen_at_ms INTEGER NOT NULL,
  last_seen_at_ms  INTEGER NOT NULL,
  rev              INTEGER NOT NULL,
  mtp_serial       TEXT CHECK (length(mtp_serial) > 0),
  usb_vendor_id    INTEGER CHECK (usb_vendor_id BETWEEN 0 AND 65535),
  usb_product_id   INTEGER CHECK (usb_product_id BETWEEN 0 AND 65535),
  CHECK ((transport = 'mtp') = (mtp_serial IS NOT NULL)),
  CHECK ((transport = 'mtp') = (usb_vendor_id IS NOT NULL)),
  CHECK ((transport = 'mtp') = (usb_product_id IS NOT NULL)),
  CHECK (transport <> 'mtp' OR (volume_serial IS NULL AND partition_id IS NULL
         AND relative_path IS NULL)),
  CHECK ((volume_serial IS NULL) = (volume_bytes IS NULL)),
  CHECK ((transport = 'folder') = (root_uuid IS NOT NULL)),
  CHECK (transport <> 'mass_storage' OR (volume_serial IS NOT NULL AND relative_path IS NULL)),
  -- A folder is either always present on one server or at a path on a volume.
  CHECK (transport <> 'folder' OR (volume_serial IS NULL) = (relative_path IS NULL)),
  CHECK (transport <> 'folder' OR volume_serial IS NOT NULL OR host_server_id IS NOT NULL)
) STRICT;

CREATE INDEX device_identity_device ON device_identity (device_id);

CREATE INDEX device_identity_volume ON device_identity (volume_serial) WHERE volume_serial IS NOT NULL;

CREATE UNIQUE INDEX device_identity_root ON device_identity (root_uuid) WHERE root_uuid IS NOT NULL;

CREATE TABLE device_epoch (
  id              INTEGER PRIMARY KEY,
  device_id       INTEGER NOT NULL REFERENCES device(id),
  number          INTEGER NOT NULL CHECK (number > 0),
  root_uuid        BLOB NOT NULL UNIQUE CHECK (length(root_uuid) = 16),   -- as the marker names it
  started_at_ms   INTEGER NOT NULL,
  ended_at_ms     INTEGER,
  rev             INTEGER NOT NULL,
  UNIQUE (device_id, number),
  UNIQUE (id, device_id)
) STRICT;

CREATE UNIQUE INDEX device_epoch_open ON device_epoch (device_id) WHERE ended_at_ms IS NULL;

CREATE TABLE sync_rule (
  id          INTEGER PRIMARY KEY,
  public_uuid BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),     -- the contract's ruleId
  device_id   INTEGER NOT NULL REFERENCES device(id),
  role        TEXT NOT NULL CHECK (role IN ('in_order', 'always', 'exclude')),
  position    INTEGER NOT NULL CHECK (position >= 0),
  query_json  TEXT NOT NULL CHECK (json_valid(query_json)),            -- a saved list query: its kind, its order, and its filter with the version it was written in
  unit        TEXT NOT NULL CHECK (unit IN ('albums', 'tracks')),
  row_limit   INTEGER CHECK (row_limit > 0),                           -- the first so many in the query's order
  rev         INTEGER NOT NULL,
  UNIQUE (device_id, position)
) STRICT;

CREATE TABLE device_object (
  id                  INTEGER PRIMARY KEY,
  device_id           INTEGER NOT NULL REFERENCES device(id),
  epoch_id            INTEGER NOT NULL,
  track_id       INTEGER NOT NULL REFERENCES track(id),
  source_item_id      INTEGER NOT NULL REFERENCES source_item(id),
  source_revision_id  INTEGER NOT NULL,
  object_key          TEXT NOT NULL CHECK (length(object_key) > 0),        -- a path under the storage root, or a persistent object ID
  projection_key      BLOB NOT NULL CHECK (length(projection_key) = 32),
  size_bytes          INTEGER NOT NULL CHECK (size_bytes >= 0),
  sampled_hash        BLOB NOT NULL CHECK (length(sampled_hash) = 32),
  file_hash           BLOB NOT NULL CHECK (length(file_hash) = 32),
  written_at_ms       INTEGER NOT NULL,                                    -- both times by the hub's clock
  ended_at_ms         INTEGER,
  end_reason          TEXT CHECK (end_reason IN ('replaced', 'removed', 'missing', 'unmanaged', 'epoch_ended', 'forgotten')),
  rev                 INTEGER NOT NULL,
  last_observed_at_ms INTEGER,
  replaces_object_id  INTEGER,
  FOREIGN KEY (replaces_object_id, device_id) REFERENCES device_object (id, device_id),
  CHECK (replaces_object_id IS NULL OR replaces_object_id <> id),
  FOREIGN KEY (epoch_id, device_id) REFERENCES device_epoch (id, device_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (id, device_id),
  CHECK ((ended_at_ms IS NULL) = (end_reason IS NULL))
) STRICT;

CREATE UNIQUE INDEX device_object_live ON device_object (epoch_id, object_key) WHERE ended_at_ms IS NULL;

CREATE INDEX device_object_live_key ON device_object (device_id, object_key) WHERE ended_at_ms IS NULL;

CREATE INDEX device_object_epoch_held ON device_object (epoch_id, object_key, written_at_ms, id);

CREATE INDEX device_object_track ON device_object (track_id);

CREATE TRIGGER device_object_no_delete
BEFORE DELETE ON device_object
BEGIN
  SELECT RAISE(ABORT, 'device_object is kept: end it instead');
END;

CREATE TABLE sync_run (
  id                INTEGER PRIMARY KEY,
  public_uuid       BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),    -- the contract's runId
  device_id         INTEGER NOT NULL REFERENCES device(id),
  command_uuid        BLOB NOT NULL UNIQUE CHECK (length(command_uuid) = 16),   -- made from the job's, so that a retry of either finds the other
  job_uuid           BLOB NOT NULL CHECK (length(job_uuid) = 16),
  host_server_id    INTEGER NOT NULL REFERENCES server(id),
  device_run_nonce       BLOB CHECK (length(device_run_nonce) = 16),                  -- the device session that is open, a boot's own
  epoch_id          INTEGER,                                                -- NULL until a first sync adopts the target
  inventory_uuid     BLOB CHECK (length(inventory_uuid) = 16),                -- the inventory every write stands on
  inventory_at_ms   INTEGER,
  plan_revision     INTEGER NOT NULL CHECK (plan_revision > 0),
  library_revision  INTEGER NOT NULL,
  begin_again       INTEGER NOT NULL CHECK (begin_again IN (0, 1)),
  accept_cut        INTEGER NOT NULL CHECK (accept_cut IN (0, 1)),
  skip_retags       INTEGER NOT NULL CHECK (skip_retags IN (0, 1)),
  expected_marker   TEXT CHECK (json_valid(expected_marker)),               -- written here before it is written to the device
  actions_total     INTEGER NOT NULL DEFAULT 0 CHECK (actions_total >= 0),
  actions_done      INTEGER NOT NULL DEFAULT 0 CHECK (actions_done >= 0),
  actions_failed    INTEGER NOT NULL DEFAULT 0 CHECK (actions_failed >= 0),
  bytes_total       INTEGER NOT NULL DEFAULT 0 CHECK (bytes_total >= 0),
  bytes_done        INTEGER NOT NULL DEFAULT 0 CHECK (bytes_done >= 0),
  plays_read        INTEGER NOT NULL DEFAULT 0 CHECK (plays_read >= 0),
  probe_json        TEXT CHECK (json_valid(probe_json)),                    -- as the device gave it
  last_step         TEXT CHECK (last_step IS NULL OR last_step IN ('read', 'plan', 'begin_again', 'copy', 'finish')),
  outcome           TEXT CHECK (outcome IN ('complete', 'cut_off', 'failed_in_part', 'failed', 'stopped', 'not_started')),
  error_code        TEXT,
  error_detail      TEXT,
  opened_at_ms      INTEGER NOT NULL,
  ended_at_ms       INTEGER,
  rev               INTEGER NOT NULL,
  FOREIGN KEY (epoch_id, device_id) REFERENCES device_epoch (id, device_id),
  UNIQUE (id, device_id),
  CHECK ((outcome IS NULL) = (ended_at_ms IS NULL)),
  CHECK ((inventory_uuid IS NULL) = (inventory_at_ms IS NULL)),
  CHECK (error_detail IS NULL OR error_code IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX sync_run_open ON sync_run (device_id) WHERE ended_at_ms IS NULL;

CREATE INDEX sync_run_device ON sync_run (device_id, opened_at_ms);

CREATE TABLE sync_action (
  id                    INTEGER PRIMARY KEY,
  public_uuid           BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),   -- the contract's actionId
  run_id                INTEGER NOT NULL,
  device_id             INTEGER NOT NULL,
  ordinal               INTEGER NOT NULL CHECK (ordinal >= 0),
  kind                  TEXT NOT NULL CHECK (length(kind) > 0),
  reason                TEXT NOT NULL CHECK (length(reason) > 0),
  rule_uuid              BLOB CHECK (length(rule_uuid) = 16),                    -- the sync_rule that claimed it, which may since be gone
  track_id         INTEGER REFERENCES track(id),
  source_item_id        INTEGER,                                               -- the master its file is made from, and the revision of it
  source_revision_id    INTEGER,
  object_id             INTEGER,                                               -- the lifetime it ends
  object_key            TEXT CHECK (object_key IS NULL OR length(object_key) > 0),
  projection_key        BLOB CHECK (length(projection_key) = 32),
  expect_old_bytes      INTEGER CHECK (expect_old_bytes >= 0),                 -- what it may destroy
  expect_old_sampled    BLOB CHECK (length(expect_old_sampled) = 32),
  expect_new_bytes      INTEGER CHECK (expect_new_bytes >= 0),                 -- what it must leave
  expect_new_hash       BLOB CHECK (length(expect_new_hash) = 32),
  expect_new_sampled    BLOB CHECK (length(expect_new_sampled) = 32),
  bytes                 INTEGER NOT NULL CHECK (bytes >= 0),                   -- as planned
  choice                TEXT CHECK (choice IN ('keep_library', 'keep_device', 'skip')),
  state                 TEXT NOT NULL CHECK (state IN ('planned', 'issued', 'done', 'failed', 'conflict', 'skipped')),
  error_code            TEXT,
  error_detail          TEXT,
  detail_json           TEXT NOT NULL CHECK (json_valid(detail_json)),         -- what its row shows
  issued_at_ms          INTEGER,
  ended_at_ms           INTEGER,
  rev                   INTEGER NOT NULL,
  carry_play_count      INTEGER CHECK (carry_play_count >= 0),
  carry_raw_device_rating          INTEGER CHECK (carry_raw_device_rating BETWEEN 0 AND 65535),
  FOREIGN KEY (run_id, device_id) REFERENCES sync_run (id, device_id),
  FOREIGN KEY (object_id, device_id) REFERENCES device_object (id, device_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (run_id, ordinal),
  CHECK ((source_item_id IS NULL) = (source_revision_id IS NULL)),
  CHECK ((expect_old_bytes IS NULL) = (expect_old_sampled IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_hash IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_sampled IS NULL)),
  -- Nothing is asked of a device before the hub has said exactly what it may destroy and what it must leave.
  CHECK (state NOT IN ('issued', 'done') OR issued_at_ms IS NOT NULL),
  CHECK (object_key IS NOT NULL OR state NOT IN ('issued', 'done')
         OR (state = 'issued' AND kind IN ('add', 'replace'))),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('replace', 'remove') OR expect_old_bytes IS NOT NULL),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace') OR expect_new_bytes IS NOT NULL),
  -- What a file left in doubt is recorded by, once it is found to be what was meant.
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace')
         OR (track_id IS NOT NULL AND source_item_id IS NOT NULL AND projection_key IS NOT NULL))
) STRICT;

CREATE INDEX sync_action_device_state ON sync_action (device_id, state);

CREATE INDEX sync_action_state ON sync_action (run_id, state, ordinal);

CREATE TABLE device_read (
  id               INTEGER PRIMARY KEY,
  kind             TEXT NOT NULL CHECK (kind IN ('device_log', 'device_counter')),
  endpoint_id      INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_group_uuid  BLOB CHECK (read_group_uuid IS NULL OR length(read_group_uuid) = 16),
  segment_ordinal  INTEGER CHECK (segment_ordinal IS NULL OR segment_ordinal >= 0),
  log_name         TEXT CHECK (log_name IS NULL OR length(log_name) > 0),
  generation       INTEGER CHECK (generation IS NULL OR generation > 0),
  file_hash        BLOB CHECK (file_hash IS NULL OR length(file_hash) = 32),
  file_bytes       INTEGER CHECK (file_bytes IS NULL OR file_bytes >= 0),
  byte_offset      INTEGER CHECK (byte_offset IS NULL OR byte_offset >= 0),
  bytes            BLOB CHECK (bytes IS NULL OR length(bytes) > 0),
  read_at_ms       INTEGER NOT NULL,                               -- the hub's clock
  host_server_id   INTEGER NOT NULL REFERENCES server(id),
  device_clock_at_ms  INTEGER,                                        -- as the device showed it, where it showed one
  host_clock_at_ms    INTEGER,                                        -- the host's at that moment
  host_zone        TEXT CHECK (host_zone IS NULL OR length(host_zone) > 0), -- the host's IANA time zone when read; NULL when unknown
  rev              INTEGER NOT NULL,
  CHECK ((device_clock_at_ms IS NULL) = (host_clock_at_ms IS NULL)),
  CHECK ((byte_offset IS NULL) = (bytes IS NULL)),
  CHECK (kind = 'device_log' OR (read_group_uuid IS NULL AND segment_ordinal IS NULL
                          AND log_name IS NULL AND generation IS NULL
                          AND file_hash IS NULL AND file_bytes IS NULL
                          AND byte_offset IS NULL AND device_clock_at_ms IS NULL
                          AND host_zone IS NULL)),
  CHECK (kind = 'device_counter' OR (read_group_uuid IS NOT NULL AND segment_ordinal IS NOT NULL
                              AND log_name IS NOT NULL AND generation IS NOT NULL
                              AND file_hash IS NOT NULL AND file_bytes IS NOT NULL)),
  UNIQUE (read_group_uuid, segment_ordinal),
  UNIQUE (endpoint_id, log_name, generation, byte_offset)
) STRICT;

CREATE INDEX device_read_endpoint ON device_read (endpoint_id, read_at_ms);

CREATE INDEX device_read_log ON device_read (endpoint_id, log_name, generation)
  WHERE kind = 'device_log';

CREATE TRIGGER device_endpoint_kind
BEFORE INSERT ON device
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id)
    IS NOT CASE WHEN NEW.log_clock IS NULL THEN 'device_counter' ELSE 'device_log' END
BEGIN
  SELECT RAISE(ABORT, 'a device with a log clock has a device_log endpoint, and one without a device_counter endpoint');
END;

CREATE TRIGGER device_endpoint_stays_its_kind
BEFORE UPDATE OF endpoint_id, log_clock ON device
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id)
    IS NOT CASE WHEN NEW.log_clock IS NULL THEN 'device_counter' ELSE 'device_log' END
BEGIN
  SELECT RAISE(ABORT, 'a device with a log clock has a device_log endpoint, and one without a device_counter endpoint');
END;

CREATE TRIGGER device_endpoint_unchanged_after_observation
BEFORE UPDATE OF endpoint_id ON device
WHEN NEW.endpoint_id IS NOT OLD.endpoint_id
  AND (
    EXISTS (
      SELECT 1 FROM device_object so
      WHERE so.device_id = NEW.id
        AND (EXISTS (SELECT 1 FROM history_observation ho WHERE ho.device_object_id = so.id)
          OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.device_object_id = so.id))
    )
    OR (OLD.endpoint_id IS NOT NULL
        AND EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.endpoint_id = OLD.endpoint_id))
    OR (OLD.endpoint_id IS NOT NULL AND NEW.endpoint_id IS NOT NULL
        AND EXISTS (SELECT 1 FROM device_read dr WHERE dr.endpoint_id = OLD.endpoint_id))
  )
BEGIN
  SELECT RAISE(ABORT, 'a device endpoint cannot change once observations or device reads reference it');
END;

CREATE TRIGGER device_no_delete_after_history
BEFORE DELETE ON device
WHEN EXISTS (
    SELECT 1 FROM device_object so
    WHERE so.device_id = OLD.id
      AND (EXISTS (SELECT 1 FROM history_observation ho WHERE ho.device_object_id = so.id)
        OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.device_object_id = so.id))
  )
  OR (OLD.endpoint_id IS NOT NULL AND (
    EXISTS (SELECT 1 FROM device_read dr WHERE dr.endpoint_id = OLD.endpoint_id)
    OR EXISTS (SELECT 1 FROM device_counter_snapshot dcs WHERE dcs.endpoint_id = OLD.endpoint_id)
  ))
BEGIN
  SELECT RAISE(ABORT, 'a device endpoint cannot change once observations or device reads reference it');
END;

CREATE TRIGGER history_endpoint_device_stays
BEFORE UPDATE OF kind ON history_endpoint
WHEN OLD.kind IN ('device_log', 'device_counter') AND NEW.kind <> OLD.kind
  AND (EXISTS (SELECT 1 FROM device WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_read WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_counter_snapshot WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint a device is read from stays one');
END;

CREATE TRIGGER history_endpoint_device_no_delete
BEFORE DELETE ON history_endpoint
WHEN OLD.kind IN ('device_log', 'device_counter')
  AND (EXISTS (SELECT 1 FROM device WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_read WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_counter_snapshot WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint a device is read from stays one');
END;

CREATE TRIGGER device_read_endpoint_kind
BEFORE INSERT ON device_read
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id)
  IS NOT NEW.kind
BEGIN
  SELECT RAISE(ABORT, 'a log read requires a device_log endpoint, and a counter read a device_counter endpoint');
END;

CREATE TRIGGER device_read_group_consistent
BEFORE INSERT ON device_read
WHEN NEW.kind = 'device_log' AND EXISTS (
  SELECT 1 FROM device_read other
  WHERE other.read_group_uuid = NEW.read_group_uuid
    AND (other.endpoint_id <> NEW.endpoint_id
         OR other.log_name IS NOT NEW.log_name
         OR other.generation IS NOT NEW.generation)
)
BEGIN
  SELECT RAISE(ABORT, 'rows sharing a read_group_uuid must share endpoint, log_name, and generation');
END;

CREATE TRIGGER device_read_no_update
BEFORE UPDATE ON device_read
BEGIN
  SELECT RAISE(ABORT, 'device_read is immutable: nothing is changed');
END;

CREATE TRIGGER device_read_no_delete
BEFORE DELETE ON device_read
BEGIN
  SELECT RAISE(ABORT, 'device_read is immutable: nothing is deleted');
END;

CREATE INDEX device_identity_mtp ON device_identity (mtp_serial)
  WHERE mtp_serial IS NOT NULL;

CREATE TABLE "device_unmanaged" (
  id            INTEGER PRIMARY KEY,
  device_id     INTEGER NOT NULL REFERENCES device(id),
  object_key    TEXT NOT NULL CHECK (length(object_key) > 0),   -- device object key (relative path or persistent object ID)
  display_path  TEXT NOT NULL,                                  -- path or title shown in the UI
  size_bytes    INTEGER NOT NULL CHECK (size_bytes >= 0),
  mtime_ms      INTEGER,
  rev           INTEGER NOT NULL,
  UNIQUE (device_id, object_key)
) STRICT;

CREATE TRIGGER sync_action_retag_insert
BEFORE INSERT ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.track_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_raw_device_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

CREATE TRIGGER sync_action_retag_update
BEFORE UPDATE ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.track_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_raw_device_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

CREATE TABLE device_counter_snapshot (
  id              INTEGER PRIMARY KEY,
  endpoint_id     INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_id         INTEGER REFERENCES device_read(id),
  device_object_id  INTEGER NOT NULL REFERENCES device_object(id),
  object_key      TEXT NOT NULL CHECK (length(object_key) > 0),
  kind            TEXT NOT NULL CHECK (kind IN ('written', 'read')),
  taken_at_ms       INTEGER NOT NULL,
  play_count        INTEGER NOT NULL CHECK (play_count >= 0),
  raw_device_rating INTEGER NOT NULL CHECK (raw_device_rating BETWEEN 0 AND 65535),
  rev             INTEGER NOT NULL,
  CHECK ((kind = 'read') = (read_id IS NOT NULL))
) STRICT;

CREATE INDEX device_counter_snapshot_key ON device_counter_snapshot (endpoint_id, object_key, id);

CREATE INDEX device_counter_snapshot_object ON device_counter_snapshot (device_object_id);

CREATE UNIQUE INDEX device_counter_snapshot_read_key ON device_counter_snapshot (read_id, object_key)
  WHERE read_id IS NOT NULL;

CREATE TRIGGER device_counter_snapshot_endpoint_kind
BEFORE INSERT ON device_counter_snapshot
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_counter'
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot requires a device_counter endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_read
BEFORE INSERT ON device_counter_snapshot
WHEN NEW.read_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM device_read r
  WHERE r.id = NEW.read_id AND r.kind = 'device_counter' AND r.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must share its read''s endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_object
BEFORE INSERT ON device_counter_snapshot
WHEN NOT EXISTS (
  SELECT 1 FROM device_object so
  JOIN device st ON st.id = so.device_id
  WHERE so.id = NEW.device_object_id
    AND so.object_key = NEW.object_key
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must match its device_object, target endpoint, and object_key');
END;

CREATE TRIGGER history_observation_device_read_matches
BEFORE INSERT ON history_observation
WHEN NEW.kind IN ('device_log', 'device_counter') AND NOT EXISTS (
  SELECT 1 FROM device_read r
  WHERE r.id = NEW.device_read_id
    AND r.kind = NEW.kind
    AND r.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device observation must reference a matching device_read of its endpoint');
END;

CREATE TRIGGER history_observation_counter_play_of_its_object
BEFORE INSERT ON history_observation
WHEN NEW.kind = 'device_counter' AND NOT EXISTS (
  SELECT 1 FROM device_object so
  JOIN device st ON st.id = so.device_id
  WHERE so.id = NEW.device_object_id
    AND so.source_item_id IS NEW.source_item_id
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a counter play is of its device_object''s file, at its target''s endpoint');
END;

CREATE TRIGGER history_observation_device_log_of_its_object
BEFORE INSERT ON history_observation
WHEN NEW.kind = 'device_log' AND NEW.device_object_id IS NOT NULL AND NOT EXISTS (
  SELECT 1 FROM device_object so
  JOIN device st ON st.id = so.device_id
  WHERE so.id = NEW.device_object_id
    AND NEW.source_item_id IS NOT NULL
    AND so.source_item_id = NEW.source_item_id
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device_log play with a device_object must match its source_item and target endpoint');
END;

CREATE TRIGGER device_counter_snapshot_no_update
BEFORE UPDATE ON device_counter_snapshot
BEGIN
  SELECT RAISE(ABORT, 'device_counter_snapshot is immutable: nothing is changed');
END;

CREATE TRIGGER device_counter_snapshot_no_delete
BEFORE DELETE ON device_counter_snapshot
BEGIN
  SELECT RAISE(ABORT, 'device_counter_snapshot is immutable: nothing is deleted');
END;

CREATE TABLE device_skip_choice (
  id             INTEGER PRIMARY KEY,
  device_id      INTEGER NOT NULL REFERENCES device(id) ON DELETE CASCADE,
  action_uuid    BLOB NOT NULL CHECK (length(action_uuid) = 16),
  device_object_id INTEGER NOT NULL,
  signature      TEXT NOT NULL CHECK (length(signature) > 0),
  updated_at_ms  INTEGER NOT NULL,
  rev            INTEGER NOT NULL,
  FOREIGN KEY (device_object_id, device_id) REFERENCES device_object (id, device_id),
  UNIQUE (device_id, action_uuid)
) STRICT;

CREATE INDEX device_skip_choice_device ON device_skip_choice (device_id, updated_at_ms, action_uuid);

CREATE TABLE entity (
  id           INTEGER PRIMARY KEY,
  kind         TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  public_uuid  BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  rev          INTEGER NOT NULL,
  UNIQUE (id, kind)
) STRICT;

CREATE TRIGGER entity_no_update
BEFORE UPDATE ON entity
BEGIN
  SELECT RAISE(ABORT, 'entity is immutable');
END;

CREATE TRIGGER entity_no_delete
BEFORE DELETE ON entity
BEGIN
  SELECT RAISE(ABORT, 'entity is immutable');
END;

CREATE TABLE entity_origin_memory (
  entity_id       INTEGER NOT NULL REFERENCES entity(id),
  source_item_id  INTEGER NOT NULL REFERENCES source_item(id),
  rev             INTEGER NOT NULL,
  PRIMARY KEY (entity_id, source_item_id)
) STRICT;

CREATE TRIGGER entity_origin_memory_no_update
BEFORE UPDATE ON entity_origin_memory
BEGIN
  SELECT RAISE(ABORT, 'entity_origin_memory is immutable');
END;

CREATE TRIGGER entity_origin_memory_no_delete
BEFORE DELETE ON entity_origin_memory
BEGIN
  SELECT RAISE(ABORT, 'entity_origin_memory is immutable');
END;

CREATE TABLE entity_emptied_memory (
  entity_id       INTEGER NOT NULL REFERENCES entity(id),
  source_item_id  INTEGER NOT NULL REFERENCES source_item(id),
  rev             INTEGER NOT NULL,
  PRIMARY KEY (entity_id, source_item_id)
) STRICT;

CREATE TABLE entity_successor (
  entity_id     INTEGER PRIMARY KEY,
  kind          TEXT NOT NULL CHECK (kind IN ('artist', 'recording', 'release_group', 'release', 'track')),
  successor_id  INTEGER NOT NULL CHECK (successor_id <> entity_id),
  rev           INTEGER NOT NULL,
  FOREIGN KEY (entity_id, kind) REFERENCES entity (id, kind),
  FOREIGN KEY (successor_id, kind) REFERENCES entity (id, kind)
) STRICT;

CREATE INDEX entity_successor_successor ON entity_successor (successor_id, kind, entity_id);

CREATE TABLE "artist" (
  id                 INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid        BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  display_name       TEXT,
  display_sort_name  TEXT,
  match_name         TEXT,
  filed_name         TEXT,
  listed             INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  rev                INTEGER NOT NULL
) STRICT;

CREATE INDEX artist_name ON artist (listed, filed_name, id);

CREATE INDEX artist_credit_name_artist ON artist_credit_name (artist_id);

CREATE TABLE "recording" (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid               BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  rev                       INTEGER NOT NULL
) STRICT;

CREATE TABLE "release_group" (
  id                            INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid                   BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  presentation                  TEXT CHECK (presentation IN ('collapsed', 'expanded')),
  display_release_id            INTEGER REFERENCES release(id),
  display_primary_type          TEXT CHECK (display_primary_type IN ('album', 'single', 'ep', 'broadcast', 'other')),
  display_secondary_types_json  TEXT NOT NULL DEFAULT '[]',
  display_first_date            TEXT,
  display_first_year            INTEGER,
  rev                           INTEGER NOT NULL
) STRICT;

CREATE TABLE "release" (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid               BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  release_group_id          INTEGER NOT NULL REFERENCES release_group(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_date              TEXT,
  display_year              INTEGER,
  display_image_id          INTEGER REFERENCES image(id),
  tile_key                  INTEGER,
  listed                    INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  filed_artist              TEXT,
  filed_title               TEXT,
  plain_title               TEXT,
  sort_year                 INTEGER,
  added_at_ms               INTEGER,
  plays                     INTEGER NOT NULL DEFAULT 0,
  rev                       INTEGER NOT NULL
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
  artist_id    INTEGER NOT NULL REFERENCES artist(id),
  shelf        INTEGER NOT NULL CHECK (shelf >= 0),
  year         INTEGER,
  filed_title  TEXT NOT NULL,
  tile_key     INTEGER NOT NULL,
  rev          INTEGER NOT NULL,
  PRIMARY KEY (artist_id, tile_key)
) STRICT;

CREATE INDEX discography ON artist_tile_shelf (artist_id, shelf, (year IS NULL), year DESC, filed_title, tile_key);

CREATE TABLE "track" (
  id                        INTEGER PRIMARY KEY REFERENCES entity(id),
  public_uuid               BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  recording_id              INTEGER NOT NULL REFERENCES recording(id),
  release_id                INTEGER REFERENCES release(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_disc_number       INTEGER,
  display_track_number      INTEGER,
  display_duration_ms       INTEGER,
  display_added_at_ms       INTEGER,
  listed                    INTEGER NOT NULL DEFAULT 0 CHECK (listed IN (0, 1)),
  filed_title               TEXT,
  filed_album_artist        TEXT,
  album_year                INTEGER,
  album_title               TEXT,
  plays                     INTEGER,
  rev                       INTEGER NOT NULL,
  UNIQUE (id, recording_id)
) STRICT;

CREATE INDEX track_release ON track (release_id);

CREATE INDEX track_recording ON track (recording_id);

CREATE INDEX track_display_artist_credit ON track (display_artist_credit_id);

CREATE INDEX track_title ON track (listed, filed_title, id);

CREATE INDEX track_album ON track (listed, (release_id IS NULL), filed_album_artist, (album_year IS NULL), album_year, album_title, release_id, (CASE WHEN release_id IS NOT NULL THEN (display_disc_number IS NULL) END), (CASE WHEN release_id IS NOT NULL THEN display_disc_number END), (CASE WHEN release_id IS NOT NULL THEN (display_track_number IS NULL) END), (CASE WHEN release_id IS NOT NULL THEN display_track_number END), (CASE WHEN release_id IS NULL THEN filed_title END), id);

CREATE INDEX track_plays ON track (listed, (plays IS NULL), plays DESC, filed_title, id);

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

CREATE TRIGGER listener_rating_no_update
BEFORE UPDATE ON listener_rating
BEGIN
  SELECT RAISE(ABORT, 'listener_rating is append-only: a changed rating is a new row');
END;

CREATE TRIGGER device_object_ends_once
BEFORE UPDATE ON device_object
WHEN OLD.ended_at_ms IS NOT NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.device_id IS NOT OLD.device_id
  OR NEW.epoch_id IS NOT OLD.epoch_id
  OR NEW.track_id IS NOT OLD.track_id
  OR NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.source_revision_id IS NOT OLD.source_revision_id
  OR NEW.object_key IS NOT OLD.object_key
  OR NEW.projection_key IS NOT OLD.projection_key
  OR NEW.size_bytes IS NOT OLD.size_bytes
  OR NEW.sampled_hash IS NOT OLD.sampled_hash
  OR NEW.file_hash IS NOT OLD.file_hash
  OR NEW.replaces_object_id IS NOT OLD.replaces_object_id
  OR NEW.written_at_ms IS NOT OLD.written_at_ms
  OR (NEW.ended_at_ms IS NULL AND NEW.last_observed_at_ms IS OLD.last_observed_at_ms)
  OR (NEW.last_observed_at_ms IS NOT OLD.last_observed_at_ms
      AND (NEW.last_observed_at_ms IS NULL
           OR (OLD.last_observed_at_ms IS NOT NULL
               AND NEW.last_observed_at_ms < OLD.last_observed_at_ms)))
BEGIN
  SELECT RAISE(ABORT, 'a device_object changes only by ending once or advancing last_observed_at_ms');
END;

CREATE TABLE source_item_facts (
  revision_id             INTEGER PRIMARY KEY REFERENCES source_item_revision(id),
  extractor_version       INTEGER NOT NULL,
  claims_json             TEXT NOT NULL CHECK (json_valid(claims_json)),
  has_mbid                INTEGER NOT NULL CHECK (has_mbid IN (0, 1)),
  gain_read               INTEGER NOT NULL DEFAULT 0 CHECK (gain_read IN (0, 1)),
  track_gain_db           REAL,
  track_peak              REAL,
  album_gain_db           REAL,
  album_peak              REAL,
  has_original_date_year  INTEGER NOT NULL CHECK (has_original_date_year IN (0, 1)),
  rev                     INTEGER NOT NULL
) STRICT;

CREATE TRIGGER schema_migration_no_update
BEFORE UPDATE ON schema_migration
BEGIN
  SELECT RAISE(ABORT, 'schema_migration is immutable');
END;

CREATE TRIGGER schema_migration_no_delete
BEFORE DELETE ON schema_migration
BEGIN
  SELECT RAISE(ABORT, 'schema_migration is immutable');
END;

CREATE TABLE "history_delivery" (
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
  rev              INTEGER NOT NULL, near_json TEXT
  CHECK (near_json IS NULL OR
         (outcome = 'nothing' AND json_valid(near_json) AND json_type(near_json) = 'object')),
  CHECK ((edition_scheme IS NOT NULL OR album_scheme IS NOT NULL) = (outcome IN ('attached', 'suggested'))),   -- a match is an album, a release of it, or both
  CHECK ((edition_value IS NULL) = (edition_scheme IS NULL)),
  CHECK ((basis_json IS NOT NULL) = (outcome IN ('attached', 'suggested'))),
  CHECK (basis_json IS NULL OR json_valid(basis_json)),
  CHECK ((tied_json IS NOT NULL) = (outcome = 'tie')),
  CHECK (tied_json IS NULL OR json_valid(tied_json)),
  CHECK ((album_value IS NULL) = (album_scheme IS NULL)),
  CHECK (step IS NOT NULL OR outcome = 'nothing')
) STRICT;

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

CREATE TABLE "curation_decision" (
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
