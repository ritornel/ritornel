-- library.db: the schema after every migration, as SQLite keeps it.
-- Generated from crates/ritornel-engine/migrations. Do not edit it: change the
-- schema with a new migration, then run `mise run schema`.
--
-- Migrations, each with the SHA-256 recorded when it is applied. A checksum
-- that changes here means a migration that has shipped was edited.
--   0001_library  62cec2a19a590384d34a42a3b8b3bb1c4cabdcc21f7f7371bcd49f848bebee56
--   0002_fold_search_text  6c46673f3d3da76a0115cc787be0537d9f2ec2660002ca9f579514ff617b498e
--   0003_claim_and_love_indexes  4247daecea906f0640d8aec80e338886d707b933201711d07a6ad210e0b9efb1
--   0004_observation_recording_correction  f500fbf7eb27851be43e1fc97395fa05818b4bd0186480758c6161fafd92059a
--   0005_artist_keys  87f1f257a31ef76053a0f7f6591d42176859dca46c9e4b8e809a5ea30467b36f
--   0006_alias_spellings_and_unbind  5d6f0f953a8e5dab6217e7eeb472fcd0c9f5154ea3a65befc16b174ab20e21d1
--   0007_delivery_sender  273949eacea8c041c35ba8fc54bc4e9c3f74a65a1c73bbf43106c987140c45cb
--   0008_spotify_streams  e9ce8045bd8ecad934d57ecb7150f891907050e0591b711f9884c1231d1747e1
--   0009_corrections  55ebfb0e5fc33e399a26a4e8320c51ee33b1f930f98a9327b159c5b5160676dd
--   0010_actor_attribution  0840cac689719ea7e2aaecc396c9f89ead8ebf321f5c30483235dc86d8e74ad1
--   0011_external_players  6edfa0cbf846ddd34496f299625f01e9ccb53c577905a3cbcfacde5660201b8e
--   0012_portable_sync  3d914927a3e61868c895fc77280cb30330795a6bacd6486894293a23172b979e
--   0013_mtp_zune_sync  4be2faa3b9c1f8af4efb93e2e07378c2a0326483b5f98d3b93d4452eec086969
--   0014_device_skip_choice  088902719479122b2b4319a4eee54a611bc1d2758c16a1670965750a51f6d08f

CREATE TABLE schema_migration (
  version        INTEGER PRIMARY KEY,
  name           TEXT NOT NULL,
  checksum       BLOB NOT NULL,     -- hash of the migration file; the server refuses to start if a shipped one changed
  applied_at_ms  INTEGER NOT NULL
) STRICT;

CREATE TABLE server (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the server's own ID from its server.db
  name              TEXT NOT NULL,                                         -- untrusted display text
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE library_meta (
  id                INTEGER PRIMARY KEY CHECK (id = 1),
  library_id        BLOB NOT NULL CHECK (length(library_id) = 16),
  hub_server_id     INTEGER REFERENCES server(id),   -- NULL means released: no server may write
  hub_epoch         INTEGER NOT NULL,                -- raised by every release and adopt
  rev               INTEGER NOT NULL,                -- the revision counter itself: this row changes in every write transaction
  created_at_ms     INTEGER NOT NULL
) STRICT;

CREATE TABLE library_revision (
  rev                INTEGER PRIMARY KEY,
  command_id         BLOB CHECK (length(command_id) = 16),          -- NULL for writes with no receipt, such as a history ingest
  method             TEXT NOT NULL,                                 -- the contract call or internal writer, for example 'scan.step'
  client_session_pid BLOB CHECK (length(client_session_pid) = 16),  -- session public ID in the handling server's server.db; NULL for internal work
  client_kind        TEXT CHECK (client_kind IN ('person', 'agent', 'server')),   -- the session's subject kind
  committed_at_ms    INTEGER NOT NULL
) STRICT;

CREATE TABLE library_command (
  id                   INTEGER PRIMARY KEY,
  command_id           BLOB NOT NULL UNIQUE CHECK (length(command_id) = 16),   -- minted by the client; a job step derives its 16 bytes from the job's ID and the step number
  request_fingerprint  BLOB NOT NULL,                                          -- same ID with another fingerprint is refused
  method               TEXT NOT NULL,
  result_json          TEXT NOT NULL,                                          -- the result to replay on a retry
  rev                  INTEGER NOT NULL REFERENCES library_revision(rev),
  created_at_ms        INTEGER NOT NULL
) STRICT;

CREATE TABLE library_setting (
  id                INTEGER PRIMARY KEY,
  key               TEXT NOT NULL UNIQUE,
  value_json        TEXT NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE artist (
  id                 INTEGER PRIMARY KEY,
  public_id          BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  redirect_to_id     INTEGER REFERENCES artist(id) CHECK (redirect_to_id <> id),   -- set by a merge, cleared by its undo
  canonical_id       INTEGER NOT NULL REFERENCES artist(id),                       -- cached end of the redirect chain; equals id when not merged
  display_name       TEXT,
  display_sort_name  TEXT,
  match_name         TEXT,                                                         -- mechanically normalised name, for exact binding; never unique
  rev                INTEGER NOT NULL,
  CHECK ((redirect_to_id IS NULL) = (canonical_id = id))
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

CREATE TABLE recording (
  id                        INTEGER PRIMARY KEY,
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  redirect_to_id            INTEGER REFERENCES recording(id) CHECK (redirect_to_id <> id),
  canonical_id              INTEGER NOT NULL REFERENCES recording(id),   -- a redirected recording is never a resolver candidate
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  rev                       INTEGER NOT NULL,
  CHECK ((redirect_to_id IS NULL) = (canonical_id = id))
) STRICT;

CREATE TABLE release_group (
  id                            INTEGER PRIMARY KEY,
  public_id                     BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  presentation                  TEXT CHECK (presentation IN ('collapsed', 'expanded')),   -- durable, the owner's; NULL follows the library default
  preferred_release_id          INTEGER REFERENCES release(id),                           -- durable, the owner's; NULL means automatic
  display_release_id            INTEGER REFERENCES release(id),                           -- derived cache: the release a collapsed tile shows, after the automatic rule
  display_primary_type          TEXT CHECK (display_primary_type IN ('album', 'single', 'ep', 'broadcast', 'other')),   -- what kind of record it is, as MusicBrainz's primary type and as a release-type tag writes it; NULL is unknown, which the interface files with the albums
  display_secondary_types_json  TEXT NOT NULL DEFAULT '[]',                               -- the marks beside the kind: a sorted JSON array of none or more of MusicBrainz's secondary types, 'compilation', 'live', 'soundtrack', 'remix', 'dj-mix', 'mixtape/street', 'demo', 'spokenword', 'interview', 'audiobook', 'audio drama', 'field recording'
  display_first_date            TEXT,                                                     -- when the record first came out, whichever version that was: 'YYYY', 'YYYY-MM' or 'YYYY-MM-DD', as precise as it is known. An original-date claim or the owner's edit, else the earliest date among the group's releases
  display_first_year            INTEGER,                                                  -- the year of display_first_date; NULL when no version has a date
  rev                           INTEGER NOT NULL
) STRICT;

CREATE TABLE release (
  id                        INTEGER PRIMARY KEY,
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  chosen_release_group_id   INTEGER REFERENCES release_group(id),            -- durable, the owner's choice of group; NULL means automatic
  release_group_id          INTEGER NOT NULL REFERENCES release_group(id),   -- derived cache: the group in effect. The choice if set, else a shared release-group MBID, else shared recordings
  redirect_to_id            INTEGER REFERENCES release(id) CHECK (redirect_to_id <> id),
  canonical_id              INTEGER NOT NULL REFERENCES release(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_date              TEXT,                                            -- 'YYYY', 'YYYY-MM' or 'YYYY-MM-DD', as precise as the claims are
  display_year              INTEGER,
  display_picture_id        INTEGER REFERENCES picture(id),                  -- the cover; its public ID is the contract's artId
  rev                       INTEGER NOT NULL,
  CHECK ((redirect_to_id IS NULL) = (canonical_id = id))
) STRICT;

CREATE INDEX release_release_group ON release (release_group_id);

CREATE INDEX release_display_artist_credit ON release (display_artist_credit_id);

CREATE TABLE track_appearance (
  id                        INTEGER PRIMARY KEY,
  public_id                 BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  recording_id              INTEGER NOT NULL REFERENCES recording(id),   -- fixed at creation; read through recording.canonical_id
  release_id                INTEGER REFERENCES release(id),
  redirect_to_id            INTEGER REFERENCES track_appearance(id) CHECK (redirect_to_id <> id),   -- playback.md follows this at prepare time
  canonical_id              INTEGER NOT NULL REFERENCES track_appearance(id),
  display_title             TEXT,
  display_artist_credit_id  INTEGER REFERENCES artist_credit(id),
  display_disc_number       INTEGER,
  display_track_number      INTEGER,
  display_duration_ms       INTEGER,
  display_added_at_ms       INTEGER,                                     -- first seen time of its oldest source item
  rev                       INTEGER NOT NULL,
  UNIQUE (id, recording_id),                                             -- the target of assignment's composite foreign key
  CHECK ((redirect_to_id IS NULL) = (canonical_id = id))
) STRICT;

CREATE INDEX track_appearance_release ON track_appearance (release_id);

CREATE TABLE picture_folder (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  server_id         INTEGER NOT NULL REFERENCES server(id),
  name              TEXT NOT NULL,
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  UNIQUE (server_id, name)
) STRICT;

CREATE TABLE artist_picture (
  id                INTEGER PRIMARY KEY,
  artist_id         INTEGER NOT NULL REFERENCES artist(id),
  kind              TEXT NOT NULL CHECK (kind IN ('portrait')),   -- the square picture for the circle and the banner
  picture_id        INTEGER NOT NULL REFERENCES picture(id),
  folder_id         INTEGER NOT NULL REFERENCES picture_folder(id),
  path              TEXT NOT NULL,                                -- relative to the folder, such as '<mbid>/portrait.deezer.0a1b2c.jpg'
  matched_by        TEXT NOT NULL CHECK (matched_by IN ('mbid', 'name')),   -- the artist's MusicBrainz ID, or their name where they have none
  source            TEXT,                                         -- who supplied it, as the manifest says: 'theaudiodb', 'deezer', 'owner'
  chosen_by         TEXT,                                         -- who chose it, as the manifest says: 'rule:v1', 'owner'
  rev               INTEGER NOT NULL,
  UNIQUE (artist_id, kind)
) STRICT;

CREATE INDEX artist_picture_picture ON artist_picture (picture_id);

CREATE TABLE metadata_source (
  id                INTEGER PRIMARY KEY,
  kind              TEXT NOT NULL UNIQUE,   -- 'user', 'musicbrainz', 'beets', 'file_tags', 'device', 'inferred'
  precedence        INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE library_root (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  server_id         INTEGER NOT NULL REFERENCES server(id),             -- the server the root is on
  name              TEXT NOT NULL,                                      -- that server's server.db `root` maps this name to an absolute path
  kind              TEXT NOT NULL CHECK (kind IN ('master', 'cache')),  -- a cache root is never scanned; its first rows arrive with M3
  manage_tags       INTEGER NOT NULL DEFAULT 0 CHECK (manage_tags IN (0, 1)),     -- 1: the owner lets the server write tags into the files here
  manage_layout     INTEGER NOT NULL DEFAULT 0 CHECK (manage_layout IN (0, 1)),   -- 1: the owner lets the server rename and move the files here
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  UNIQUE (server_id, name),
  CHECK (kind = 'master' OR (manage_tags = 0 AND manage_layout = 0))
) STRICT;

CREATE TABLE source_instance (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's sourceId
  kind              TEXT NOT NULL,                                         -- 'folder' and 'lastfm' in M1; later 'beets', 'device', 'musicbrainz'
  name              TEXT NOT NULL,
  root_id           INTEGER UNIQUE REFERENCES library_root(id),            -- a folder's root, of kind 'master'; one folder per root
  created_at_ms     INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  CHECK ((kind = 'folder') = (root_id IS NOT NULL))
) STRICT;

CREATE TABLE source_item (
  id                    INTEGER PRIMARY KEY,
  public_id             BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  source_instance_id    INTEGER NOT NULL REFERENCES source_instance(id),   -- for a file, the folder, which names the root
  item_kind             TEXT NOT NULL,                              -- 'file' and 'scrobble_subject' in M1; later 'device_object'
  provider_key          TEXT NOT NULL,                              -- for a file, the path relative to the root; re-keyed when the file moves
  current_revision_id   INTEGER,                                    -- one of this item's own revisions, by the composite key below
  current_recording_id  INTEGER REFERENCES recording(id),           -- derived cache of the current assignment, for reads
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
  ON source_item (source_instance_id, item_kind, provider_key)
  WHERE retired_at_ms IS NULL;

CREATE TABLE source_item_revision (
  id                INTEGER PRIMARY KEY,
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  revision_no       INTEGER NOT NULL,                    -- counts from 1 per item; a listen names (item, revision_no)
  payload_hash      BLOB NOT NULL,
  payload_json      TEXT NOT NULL,                       -- tags as read, path, size, times, hash and stream properties, or the read error
  audio_asset_id    INTEGER REFERENCES audio_asset(id),  -- the audio this revision held; NULL if the file could not be read as audio
  observed_at_ms    INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  UNIQUE (source_item_id, revision_no),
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

CREATE TABLE identifier_claim (
  id                  INTEGER PRIMARY KEY,
  source_item_id      INTEGER NOT NULL REFERENCES source_item(id),            -- the item that made the claim
  revision_id         INTEGER NOT NULL,                                       -- the payload it was extracted from, one of that item's own
  extractor_version   INTEGER NOT NULL,
  scope               TEXT NOT NULL CHECK (scope IN ('recording', 'track_appearance', 'release', 'release_group', 'artist')),   -- the kind of entity described, never a pointer to one
  namespace           TEXT NOT NULL,                                          -- 'mb_recording', 'mb_release', 'mb_release_group', 'mb_artist', 'isrc', 'acoustid', ...
  value               TEXT NOT NULL,
  ordinal             INTEGER NOT NULL DEFAULT 0,                             -- position among the values of a multi-valued tag
  metadata_source_id  INTEGER NOT NULL REFERENCES metadata_source(id),
  rev                 INTEGER NOT NULL,
  FOREIGN KEY (source_item_id, revision_id) REFERENCES source_item_revision (source_item_id, id)
) STRICT;

CREATE INDEX identifier_claim_item ON identifier_claim (source_item_id, namespace);

CREATE TABLE metadata_claim (
  id                  INTEGER PRIMARY KEY,
  source_item_id      INTEGER NOT NULL REFERENCES source_item(id),
  revision_id         INTEGER NOT NULL,
  extractor_version   INTEGER NOT NULL,
  scope               TEXT NOT NULL CHECK (scope IN ('recording', 'track_appearance', 'release', 'release_group', 'artist')),
  field               TEXT NOT NULL,                                          -- 'title', 'artist', 'album', 'disc_number', 'track_number', 'duration_ms', 'date', ...; on a release group 'primary_type', 'secondary_type' and 'original_date'
  value               TEXT NOT NULL,                                          -- as claimed, unparsed
  ordinal             INTEGER NOT NULL DEFAULT 0,
  metadata_source_id  INTEGER NOT NULL REFERENCES metadata_source(id),        -- 'file_tags', or 'inferred' for file and folder names
  rev                 INTEGER NOT NULL,
  FOREIGN KEY (source_item_id, revision_id) REFERENCES source_item_revision (source_item_id, id)
) STRICT;

CREATE TABLE assignment (
  id                INTEGER PRIMARY KEY,
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  recording_id      INTEGER NOT NULL REFERENCES recording(id),   -- with an appearance, that appearance's own recording; read through recording.canonical_id
  appearance_id     INTEGER,                                     -- NULL when no appearance is known
  decision_id       INTEGER NOT NULL REFERENCES identity_decision(id),
  effective_from_ms INTEGER NOT NULL,
  superseded_at_ms  INTEGER,                                     -- NULL marks the current row
  superseded_by_id  INTEGER REFERENCES assignment(id),
  rev               INTEGER NOT NULL,
  FOREIGN KEY (appearance_id, recording_id) REFERENCES track_appearance (id, recording_id)
) STRICT;

CREATE UNIQUE INDEX assignment_current
  ON assignment (source_item_id)
  WHERE superseded_at_ms IS NULL;

CREATE INDEX assignment_current_appearance
  ON assignment (appearance_id)
  WHERE superseded_at_ms IS NULL;

CREATE TRIGGER assignment_no_rebind
BEFORE UPDATE ON assignment
WHEN NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.recording_id IS NOT OLD.recording_id
  OR NEW.appearance_id IS NOT OLD.appearance_id
  OR NEW.decision_id IS NOT OLD.decision_id
  OR NEW.effective_from_ms IS NOT OLD.effective_from_ms
  OR (OLD.superseded_at_ms IS NOT NULL AND NEW.superseded_at_ms IS NOT OLD.superseded_at_ms)
  OR (OLD.superseded_by_id IS NOT NULL AND NEW.superseded_by_id IS NOT OLD.superseded_by_id)
BEGIN
  SELECT RAISE(ABORT, 'assignment is insert-only: supersede the row, never update the binding');
END;

CREATE TRIGGER assignment_no_delete
BEFORE DELETE ON assignment
BEGIN
  SELECT RAISE(ABORT, 'assignment is insert-only: rows are never deleted');
END;

CREATE TABLE audio_asset (
  id                 INTEGER PRIMARY KEY,
  public_id          BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- a listen records which asset played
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

CREATE VIEW asset_location AS
SELECT
  si.id                AS source_item_id,
  sr.audio_asset_id    AS audio_asset_id,
  src.root_id          AS root_id,
  si.provider_key      AS rel_path,
  si.size_bytes        AS size_bytes,
  si.mtime_ms          AS mtime_ms,
  si.missing_since_ms  AS missing_since_ms    -- the row stays while the file is missing; readers filter on it
FROM source_item si
JOIN source_instance src ON src.id = si.source_instance_id
JOIN source_item_revision sr ON sr.id = si.current_revision_id
WHERE si.item_kind = 'file'
  AND si.retired_at_ms IS NULL
  AND src.root_id IS NOT NULL
  AND sr.audio_asset_id IS NOT NULL;

CREATE TABLE picture (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's artId; a changed image is a new row
  content_hash      BLOB NOT NULL UNIQUE,
  mime_type         TEXT NOT NULL,
  width             INTEGER,
  height            INTEGER,
  size_bytes        INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE revision_picture (
  id                INTEGER PRIMARY KEY,
  revision_id       INTEGER NOT NULL REFERENCES source_item_revision(id),
  picture_id        INTEGER NOT NULL REFERENCES picture(id),
  position          INTEGER NOT NULL,   -- order within the file; folder images follow the embedded ones
  source_kind       TEXT NOT NULL CHECK (source_kind IN ('embedded', 'folder_image')),
  file_name         TEXT,               -- folder image: its name beside the audio file, such as 'cover.jpg'
  picture_type      INTEGER,            -- embedded: the tag format's own type number; 3 is a front cover
  rev               INTEGER NOT NULL,
  UNIQUE (revision_id, position),
  CHECK ((source_kind = 'folder_image') = (file_name IS NOT NULL))
) STRICT;

CREATE INDEX revision_picture_picture ON revision_picture (picture_id);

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
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  name              TEXT NOT NULL,
  rev               INTEGER NOT NULL
, zones_rev INTEGER NOT NULL DEFAULT 0) STRICT;

CREATE TABLE history_endpoint (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  kind              TEXT NOT NULL CHECK (kind IN ('player', 'device_log', 'service', 'import', 'manual')),   -- 'player', 'manual' and 'service' in M1
  server_id         INTEGER REFERENCES server(id),   -- a player's server
  name              TEXT NOT NULL,
  rev               INTEGER NOT NULL, player_pid BLOB CHECK (player_pid IS NULL OR length(player_pid) = 16),
  CHECK (kind <> 'player' OR server_id IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX history_endpoint_manual ON history_endpoint (kind) WHERE kind = 'manual';

CREATE TABLE service_account (
  id                  INTEGER PRIMARY KEY,
  public_id           BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  service             TEXT NOT NULL CHECK (service IN ('lastfm')),
  account_name        TEXT NOT NULL,                                          -- as the service spells it; untrusted display text
  listener_id         INTEGER NOT NULL REFERENCES listener(id),               -- whose plays and loves these are
  endpoint_id         INTEGER NOT NULL UNIQUE REFERENCES history_endpoint(id),   -- of kind 'service': the account's plays are its observations
  source_instance_id  INTEGER NOT NULL UNIQUE REFERENCES source_instance(id),    -- of the service's kind: what a play was of is one of its items
  created_at_ms       INTEGER NOT NULL,
  rev                 INTEGER NOT NULL,
  UNIQUE (service, account_name COLLATE NOCASE)
) STRICT;

CREATE TABLE history_observation (
  id                  INTEGER PRIMARY KEY,
  endpoint_id         INTEGER NOT NULL REFERENCES history_endpoint(id),
  source_key          BLOB NOT NULL,                        -- made by the reporter and never from a clock of ours; a listen's is its 16-byte ID
  kind                TEXT NOT NULL CHECK (kind IN ('listen', 'device_log', 'import', 'correction')),
  source_item_id      INTEGER REFERENCES source_item(id),   -- the master behind the copy played, or the device file; NULL on a correction
  listener_id         INTEGER NOT NULL REFERENCES listener(id),   -- as claimed at ingest; on a correction, who made it

  -- Clocks. history.md decision 20.
  captured_at_utc_ms  INTEGER NOT NULL,                     -- the reporter's wall clock when it made or read the record
  received_at_utc_ms  INTEGER NOT NULL,                     -- the hub's clock at ingest
  sent_at_utc_ms      INTEGER,                              -- the sender's wall clock at this send; every send, retries included, is stamped afresh
  sent_mono_ms        INTEGER,                              -- the sender's monotonic clock at this send: one that keeps counting while the machine sleeps
  sent_boot_id        BLOB CHECK (length(sent_boot_id) = 16),   -- the sender's boot at this send; equal to a listen's own boot ID means its age is exact
  clock_skew_ms       INTEGER,                              -- sender minus hub, measured by the hub at the send

  -- Zone and local date, only what the source knew. Frozen. Assumed zones are worked out at derive time. history.md decisions 18 and 19.
  zone_name           TEXT,                                 -- IANA name
  zone_basis          TEXT NOT NULL CHECK (zone_basis IN ('captured', 'offset_only', 'none')),
  utc_offset_minutes  INTEGER,
  local_date          INTEGER,                              -- YYYYMMDD
  local_hour          INTEGER,

  payload_json        TEXT NOT NULL,                        -- the record verbatim
  rev                 INTEGER NOT NULL,
  UNIQUE (endpoint_id, source_key),
  CHECK (kind <> 'listen' OR source_item_id IS NOT NULL),
  CHECK (kind <> 'correction' OR source_item_id IS NULL),
  CHECK ((zone_basis = 'captured') = (zone_name IS NOT NULL)),
  CHECK (zone_basis <> 'offset_only' OR utc_offset_minutes IS NOT NULL)
) STRICT;

CREATE INDEX history_observation_source_item ON history_observation (source_item_id);

CREATE TABLE observation_listen (
  observation_id            INTEGER PRIMARY KEY REFERENCES history_observation(id),
  played_on_server_id       INTEGER NOT NULL REFERENCES server(id),          -- the server whose player made the sound
  actor_session_pid         BLOB CHECK (length(actor_session_pid) = 16),     -- the client session that queued the track
  source_revision_no        INTEGER NOT NULL CHECK (source_revision_no > 0),   -- which payload of the envelope's source item was heard
  queued_appearance_id      INTEGER REFERENCES track_appearance(id),         -- a hint for display only; the recording always comes from the source item
  audio_asset_id            INTEGER REFERENCES audio_asset(id),              -- the asset that played
  copy_kind                 TEXT NOT NULL CHECK (copy_kind IN ('master', 'derived', 'stream_master', 'stream_transcode')),
  started_at_utc_ms         INTEGER NOT NULL,                                -- the playing server's wall clock; its zone is on the envelope
  ended_at_utc_ms           INTEGER NOT NULL,                                -- the same clock, which can have been set back since the start
  started_mono_ms           INTEGER NOT NULL,                                -- the playing server's monotonic clock when the track started
  ended_mono_ms             INTEGER,                                         -- the same clock at the end: for a crash, at the last checkpoint. NULL only for a listen recorded before the clock was kept
  boot_id                   BLOB NOT NULL CHECK (length(boot_id) = 16),      -- the boot that clock counts from: the machine's, as its kernel names it, or the playing server's run where the machine's could not be read
  start_reason              TEXT NOT NULL CHECK (start_reason IN ('user_pick', 'auto_advance', 'repeat', 'resume')),
  continues_source_key      BLOB CHECK (length(continues_source_key) = 16),   -- the earlier listen on this endpoint that this one resumes
  start_position_ms         INTEGER NOT NULL CHECK (start_position_ms >= 0),
  end_position_ms           INTEGER NOT NULL CHECK (end_position_ms >= 0),
  max_position_ms           INTEGER NOT NULL CHECK (max_position_ms >= 0),
  track_duration_ms         INTEGER NOT NULL CHECK (track_duration_ms >= 0),
  ms_played                 INTEGER NOT NULL CHECK (ms_played >= 0),         -- audio actually rendered
  heard_ranges_json         TEXT NOT NULL CHECK (json_valid(heard_ranges_json)),   -- merged ranges of the track that were heard, with no cap on how many
  heard_ranges_approximate  INTEGER NOT NULL CHECK (heard_ranges_approximate IN (0, 1)),   -- neighbouring ranges were joined to keep them under the player's cap
  seek_count                INTEGER NOT NULL CHECK (seek_count >= 0),
  pause_count               INTEGER NOT NULL CHECK (pause_count >= 0),
  end_reason                TEXT NOT NULL CHECK (end_reason IN ('finished', 'next', 'previous', 'jump', 'replaced', 'removed', 'stopped', 'error', 'output_lost', 'shutdown', 'crash')),
  context_kind              TEXT NOT NULL CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_ref               BLOB CHECK (length(context_ref) = 16),           -- public ID of the release, playlist, definition or agent session
  shuffle                   INTEGER NOT NULL CHECK (shuffle IN (0, 1)),
  rev                       INTEGER NOT NULL
, device_kind TEXT CHECK (device_kind IS NULL OR length(device_kind) > 0), via TEXT CHECK (via IS NULL OR length(via) > 0)) STRICT;

CREATE INDEX observation_listen_continues ON observation_listen (continues_source_key)
  WHERE continues_source_key IS NOT NULL;

CREATE TABLE observation_import (
  observation_id    INTEGER PRIMARY KEY REFERENCES history_observation(id),
  played_at_utc_ms  INTEGER NOT NULL,   -- when the service dates the play; for Last.fm its start, to the second
  artist            TEXT NOT NULL,      -- what it was of, as the service spells it; the envelope's source item stands for the three
  album             TEXT,
  title             TEXT NOT NULL,
  artist_mbid       TEXT,               -- the identifiers the service attached. They support a match and never make one alone
  album_mbid        TEXT,
  track_mbid        TEXT,
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX observation_import_played_at ON observation_import (played_at_utc_ms);

CREATE TABLE correction_target (
  id                     INTEGER PRIMARY KEY,
  correction_id          INTEGER NOT NULL REFERENCES observation_correction(observation_id),
  target_observation_id  INTEGER NOT NULL REFERENCES history_observation(id),   -- for 'revoke', the correction being undone
  rev                    INTEGER NOT NULL,
  UNIQUE (correction_id, target_observation_id)
) STRICT;

CREATE INDEX correction_target_target ON correction_target (target_observation_id);

CREATE TRIGGER observation_listen_kind
BEFORE INSERT ON observation_listen
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'listen'
BEGIN
  SELECT RAISE(ABORT, 'observation_listen holds the detail of a listen and of nothing else');
END;

CREATE TRIGGER observation_import_kind
BEFORE INSERT ON observation_import
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'import'
BEGIN
  SELECT RAISE(ABORT, 'observation_import holds the detail of an import record and of nothing else');
END;

CREATE TRIGGER history_observation_no_update
BEFORE UPDATE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: record a correction instead');
END;

CREATE TRIGGER history_observation_no_delete
BEFORE DELETE ON history_observation
BEGIN
  SELECT RAISE(ABORT, 'history_observation is immutable: nothing is deleted');
END;

CREATE TRIGGER observation_listen_no_update
BEFORE UPDATE ON observation_listen
BEGIN
  SELECT RAISE(ABORT, 'observation_listen is immutable: record a correction instead');
END;

CREATE TRIGGER observation_listen_no_delete
BEFORE DELETE ON observation_listen
BEGIN
  SELECT RAISE(ABORT, 'observation_listen is immutable: nothing is deleted');
END;

CREATE TRIGGER observation_import_no_update
BEFORE UPDATE ON observation_import
BEGIN
  SELECT RAISE(ABORT, 'observation_import is immutable: record a correction instead');
END;

CREATE TRIGGER observation_import_no_delete
BEFORE DELETE ON observation_import
BEGIN
  SELECT RAISE(ABORT, 'observation_import is immutable: nothing is deleted');
END;

CREATE TRIGGER correction_target_no_update
BEFORE UPDATE ON correction_target
BEGIN
  SELECT RAISE(ABORT, 'correction_target is immutable: revoke the correction instead');
END;

CREATE TRIGGER correction_target_no_delete
BEFORE DELETE ON correction_target
BEGIN
  SELECT RAISE(ABORT, 'correction_target is immutable: nothing is deleted');
END;

CREATE TABLE listener_zone_period (
  id                INTEGER PRIMARY KEY,
  listener_id       INTEGER NOT NULL REFERENCES listener(id),
  zone_name         TEXT NOT NULL,   -- IANA name
  valid_from_ms     INTEGER,         -- NULL is open
  valid_to_ms       INTEGER,
  rev               INTEGER NOT NULL
) STRICT;

CREATE TABLE history_ingest_conflict (
  id                       INTEGER PRIMARY KEY,
  endpoint_id              INTEGER NOT NULL REFERENCES history_endpoint(id),
  source_key               BLOB NOT NULL,
  existing_observation_id  INTEGER NOT NULL REFERENCES history_observation(id),
  payload_json             TEXT NOT NULL,
  received_at_utc_ms       INTEGER NOT NULL,
  rev                      INTEGER NOT NULL
) STRICT;

CREATE TABLE history_cursor (
  id             INTEGER PRIMARY KEY,
  endpoint_id    INTEGER NOT NULL UNIQUE REFERENCES history_endpoint(id),
  cursor_json    TEXT NOT NULL CHECK (json_valid(cursor_json)),
  updated_at_ms  INTEGER NOT NULL,
  rev            INTEGER NOT NULL
) STRICT;

CREATE TABLE history_delivery (
  id                  INTEGER PRIMARY KEY,
  observation_id      INTEGER NOT NULL REFERENCES history_observation(id),   -- the play's primary observation: a listen
  endpoint_id         INTEGER NOT NULL REFERENCES history_endpoint(id),      -- the destination, a service account's endpoint
  state               TEXT NOT NULL CHECK (state IN ('pending', 'sending', 'accepted', 'ignored', 'refused', 'unknown', 'withdrawn')),   -- 'sending' is written before the request leaves; 'accepted' and 'ignored' are the service's answers, final and apart; 'withdrawn' was never sent, because its play was no longer eligible when its turn came
  sent_timestamp_s    INTEGER NOT NULL,   -- the time it is sent with, in seconds: what its echo is matched on
  artist              TEXT NOT NULL,      -- what it is sent as
  title               TEXT NOT NULL,
  album               TEXT,
  album_artist        TEXT,
  track_number        INTEGER,
  duration_ms         INTEGER,
  accepted_artist     TEXT,               -- the names the service took it under, which it may have corrected
  accepted_title      TEXT,
  ignored_code        INTEGER,            -- the service's reason, as it sent it
  detail              TEXT,               -- the service's message, or why it was not sent or was withdrawn
  attempts            INTEGER NOT NULL DEFAULT 0,
  next_attempt_at_ms  INTEGER,            -- when a pending row is next due
  created_at_ms       INTEGER NOT NULL,
  updated_at_ms       INTEGER NOT NULL,
  rev                 INTEGER NOT NULL, sent_by_server_id INTEGER REFERENCES server(id),
  UNIQUE (observation_id, endpoint_id),
  CHECK ((state = 'accepted') = (accepted_artist IS NOT NULL AND accepted_title IS NOT NULL)),
  CHECK ((state = 'ignored') = (ignored_code IS NOT NULL))
) STRICT;

CREATE INDEX history_delivery_echo ON history_delivery (endpoint_id, sent_timestamp_s);

CREATE INDEX history_delivery_due ON history_delivery (endpoint_id, next_attempt_at_ms)
  WHERE state = 'pending';

CREATE TABLE play_event (
  id                  INTEGER PRIMARY KEY,
  public_id           BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- 16 bytes computed from the earliest observation's endpoint and source key; not a UUIDv7. A rebuild returns the same ID, and the ID changes if that observation changes
  listener_id         INTEGER NOT NULL REFERENCES listener(id),
  recording_id        INTEGER REFERENCES recording(id),          -- canonical; NULL while the source item is unbound
  appearance_id       INTEGER REFERENCES track_appearance(id),   -- from the assignment, when it names one
  source_item_id      INTEGER REFERENCES source_item(id),        -- so an unbound play can still be shown

  -- Time: nullable, with separate axes.
  event_at_utc_ms     INTEGER,                                   -- the start when it can be computed; NULL for an undated play
  time_anchor         TEXT NOT NULL CHECK (time_anchor IN ('start', 'end', 'none')),   -- what the source reported
  clock_basis         TEXT NOT NULL CHECK (clock_basis IN ('hub_age', 'server_wall', 'device_wall', 'device_offset', 'source_utc', 'none')),   -- which clock the instant rests on
  time_precision_ms   INTEGER,
  zone_name           TEXT,
  zone_basis          TEXT NOT NULL CHECK (zone_basis IN ('captured', 'assumed', 'offset_only', 'none')),
  utc_offset_minutes  INTEGER,
  local_date          INTEGER,                                   -- YYYYMMDD
  month_day           INTEGER,                                   -- MMDD, for "on this day"
  local_hour          INTEGER,
  local_dow           INTEGER,                                   -- 0 is Sunday
  calendar_basis      TEXT NOT NULL CHECK (calendar_basis IN ('zone', 'device_wall', 'offset', 'none')),   -- where the local date came from
  not_before_ms       INTEGER,                                   -- bounds of an event with no time
  not_after_ms        INTEGER,

  evidence_class      TEXT NOT NULL CHECK (evidence_class IN ('observed', 'manual')),
  ms_played           INTEGER,
  track_duration_ms   INTEGER,
  outcome             TEXT NOT NULL CHECK (outcome IN ('listened', 'skipped', 'partial', 'unknown')),
  counts              INTEGER NOT NULL CHECK (counts IN (0, 1)),
  count_basis         TEXT NOT NULL CHECK (count_basis IN ('play_rule', 'source_verdict', 'device_position')),
  play_rule_version   INTEGER NOT NULL,
  grouper_version     INTEGER NOT NULL,
  excluded            INTEGER NOT NULL DEFAULT 0 CHECK (excluded IN (0, 1)),   -- an active 'exclude' targets one of its observations
  context_kind        TEXT CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_ref         BLOB CHECK (length(context_ref) = 16),
  shuffle             INTEGER CHECK (shuffle IN (0, 1)),
  rev                 INTEGER NOT NULL
) STRICT;

CREATE INDEX play_event_recent ON play_event (listener_id, event_at_utc_ms DESC, public_id DESC);

CREATE INDEX play_event_counted ON play_event (listener_id, recording_id, event_at_utc_ms DESC)
  WHERE counts = 1 AND excluded = 0;

CREATE INDEX play_event_on_this_day ON play_event (listener_id, month_day, local_date);

CREATE TABLE play_event_observation (
  id              INTEGER PRIMARY KEY,
  play_event_id   INTEGER NOT NULL REFERENCES play_event(id),
  observation_id  INTEGER NOT NULL REFERENCES history_observation(id),
  role            TEXT NOT NULL CHECK (role IN ('primary', 'corroborating')),   -- the primary supplies time, played time and outcome
  rev             INTEGER NOT NULL, joined_by TEXT
  CHECK (joined_by IN ('chain', 'echo', 'repeat', 'start', 'during', 'renamed', 'pin')),
  UNIQUE (play_event_id, observation_id)
) STRICT;

CREATE INDEX play_event_observation_observation ON play_event_observation (observation_id);

CREATE VIEW play_effective AS
SELECT
  listener_id,
  recording_id,
  event_at_utc_ms,
  NULL AS not_before_ms,
  NULL AS not_after_ms,
  id   AS play_event_id
FROM play_event
WHERE counts = 1 AND excluded = 0 AND event_at_utc_ms IS NOT NULL;

CREATE INDEX metadata_claim_item ON metadata_claim (source_item_id, field);

CREATE TABLE "observation_correction" (
  observation_id      INTEGER PRIMARY KEY REFERENCES history_observation(id),
  verb                TEXT NOT NULL CHECK (verb IN ('exclude', 'set_listener', 'split', 'join', 'set_clock_offset', 'set_recording', 'revoke')),
  set_listener_id     INTEGER REFERENCES listener(id),           -- set_listener: who the plays move to
  target_endpoint_id  INTEGER REFERENCES history_endpoint(id),   -- a target by window: this endpoint's observations in the range. NULL when the targets are listed
  target_from_utc_ms  INTEGER,                                   -- NULL is open
  target_to_utc_ms    INTEGER,
  clock_offset_ms     INTEGER,                                   -- set_clock_offset: added to times dated by that endpoint's wall clock
  note                TEXT,
  actor_session_pid   BLOB CHECK (length(actor_session_pid) = 16),   -- the client session that made the correction
  rev                 INTEGER NOT NULL,
  CHECK ((verb = 'set_listener') = (set_listener_id IS NOT NULL)),
  CHECK ((verb = 'set_clock_offset') = (clock_offset_ms IS NOT NULL)),
  CHECK (verb <> 'set_clock_offset' OR target_endpoint_id IS NOT NULL),
  CHECK (verb NOT IN ('split', 'join', 'revoke') OR target_endpoint_id IS NULL),
  CHECK (target_endpoint_id IS NOT NULL OR (target_from_utc_ms IS NULL AND target_to_utc_ms IS NULL)),
  CHECK (verb <> 'set_recording' OR target_from_utc_ms IS NULL OR target_to_utc_ms IS NULL OR target_from_utc_ms < target_to_utc_ms)
) STRICT;

CREATE TRIGGER observation_correction_kind
BEFORE INSERT ON observation_correction
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'correction'
BEGIN
  SELECT RAISE(ABORT, 'observation_correction holds the detail of a correction and of nothing else');
END;

CREATE TRIGGER observation_correction_no_update
BEFORE UPDATE ON observation_correction
BEGIN
  SELECT RAISE(ABORT, 'observation_correction is immutable: revoke it instead');
END;

CREATE TRIGGER observation_correction_no_delete
BEFORE DELETE ON observation_correction
BEGIN
  SELECT RAISE(ABORT, 'observation_correction is immutable: nothing is deleted');
END;

CREATE TABLE correction_recording (
  correction_id   INTEGER PRIMARY KEY REFERENCES observation_correction(observation_id),
  recording_id    INTEGER REFERENCES recording(id),             -- stored as named; read through recording.canonical_id. NULL means unbound
  appearance_id   INTEGER,                                      -- optional appearance on recording_id; read through track_appearance.canonical_id
  source_item_id  INTEGER REFERENCES source_item(id),           -- optional filter for a window target: only observations of this source item
  rev             INTEGER NOT NULL,
  FOREIGN KEY (appearance_id, recording_id) REFERENCES track_appearance (id, recording_id),
  CHECK (appearance_id IS NULL OR recording_id IS NOT NULL)
) STRICT;

CREATE INDEX correction_recording_recording
  ON correction_recording (recording_id)
  WHERE recording_id IS NOT NULL;

CREATE TRIGGER correction_recording_verb
BEFORE INSERT ON correction_recording
WHEN (SELECT verb FROM observation_correction WHERE observation_id = NEW.correction_id) IS NOT 'set_recording'
BEGIN
  SELECT RAISE(ABORT, 'correction_recording holds the detail of a set_recording correction and of nothing else');
END;

CREATE TRIGGER correction_recording_source_item_window
BEFORE INSERT ON correction_recording
WHEN NEW.source_item_id IS NOT NULL
 AND (SELECT target_endpoint_id FROM observation_correction WHERE observation_id = NEW.correction_id) IS NULL
BEGIN
  SELECT RAISE(ABORT, 'correction_recording.source_item_id requires a window target');
END;

CREATE TRIGGER correction_recording_no_update
BEFORE UPDATE ON correction_recording
BEGIN
  SELECT RAISE(ABORT, 'correction_recording is immutable: revoke the correction instead');
END;

CREATE TRIGGER correction_recording_no_delete
BEFORE DELETE ON correction_recording
BEGIN
  SELECT RAISE(ABORT, 'correction_recording is immutable: nothing is deleted');
END;

CREATE TABLE artist_key (
  id                  INTEGER PRIMARY KEY,
  key_kind            TEXT NOT NULL CHECK (key_kind IN ('mbid', 'name')),
  key_value           TEXT NOT NULL CHECK (length(key_value) > 0),
  artist_id           INTEGER NOT NULL REFERENCES artist(id),
  normalizer_version  INTEGER,                                             -- NULL for 'mbid'; the normaliser version that made key_value for 'name'
  decision_id         INTEGER REFERENCES identity_decision(id),            -- set when an owner decision pinned this key
  rev                 INTEGER NOT NULL,
  UNIQUE (key_kind, key_value),
  CHECK ((key_kind = 'mbid') = (normalizer_version IS NULL))
) STRICT;

CREATE INDEX artist_key_artist ON artist_key (artist_id);

CREATE TABLE "alias_observation" (
  id                  INTEGER PRIMARY KEY,
  scope               TEXT NOT NULL CHECK (scope IN ('artist', 'title', 'release')),
  name_a              TEXT NOT NULL,   -- normalised; the pair is unordered, stored with name_a < name_b
  name_b              TEXT NOT NULL,
  spelling_a          TEXT,            -- raw spelling that produced name_a; NULL only for rows created before migration 6
  spelling_b          TEXT,            -- raw spelling that produced name_b
  normalizer_version  INTEGER NOT NULL,
  decision_id         INTEGER NOT NULL REFERENCES identity_decision(id),   -- the same-audio, identifier or user decision that linked them
  observed_at_ms      INTEGER NOT NULL,
  rev                 INTEGER NOT NULL,
  CHECK (name_a < name_b),
  CHECK ((spelling_a IS NULL) = (spelling_b IS NULL)),
  CHECK (spelling_a IS NULL OR (octet_length(spelling_a) > 0 AND octet_length(spelling_b) > 0))
) STRICT;

CREATE TABLE observation_import_stream (
  observation_id     INTEGER PRIMARY KEY REFERENCES observation_import(observation_id),
  ended_at_utc_ms    INTEGER NOT NULL,                           -- when the stream ended, as the archive says; observation_import.played_at_utc_ms is this less ms_played
  ms_played          INTEGER NOT NULL CHECK (ms_played >= 0),
  reason_start       TEXT,                                       -- as Spotify says it, such as 'clickrow'
  reason_end         TEXT,                                       -- such as 'trackdone'
  shuffle            INTEGER CHECK (shuffle IN (0, 1)),
  skipped            INTEGER CHECK (skipped IN (0, 1)),          -- Spotify's own mark
  offline            INTEGER CHECK (offline IN (0, 1)),
  offline_timestamp  INTEGER,                                    -- as the archive gives it: in seconds in some rows and milliseconds in others
  incognito          INTEGER CHECK (incognito IN (0, 1)),        -- a private session
  rev                INTEGER NOT NULL
) STRICT;

CREATE TRIGGER observation_import_stream_kind
BEFORE INSERT ON observation_import_stream
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'import'
BEGIN
  SELECT RAISE(ABORT, 'observation_import_stream holds the detail of an import record and of nothing else');
END;

CREATE TRIGGER observation_import_stream_no_update
BEFORE UPDATE ON observation_import_stream
BEGIN
  SELECT RAISE(ABORT, 'observation_import_stream is immutable: record a correction instead');
END;

CREATE TRIGGER observation_import_stream_no_delete
BEFORE DELETE ON observation_import_stream
BEGIN
  SELECT RAISE(ABORT, 'observation_import_stream is immutable: nothing is deleted');
END;

CREATE TABLE import_run (
  id                    INTEGER PRIMARY KEY,
  public_id             BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the run as the client staged it
  endpoint_id           INTEGER NOT NULL REFERENCES history_endpoint(id),
  applied_by_server_id  INTEGER NOT NULL REFERENCES server(id),
  session_pid           BLOB CHECK (length(session_pid) = 16),                -- the session that asked, when one did
  reader                TEXT NOT NULL,                                       -- the reader's name and version, such as 'ritornelctl 0.1.0'
  records_hash          BLOB NOT NULL CHECK (length(records_hash) = 32),     -- SHA-256 of the kept records in their own order: the same archive has the same hash, whatever is stored
  streams               INTEGER NOT NULL CHECK (streams >= 0),               -- the streams the archive held
  new_streams           INTEGER NOT NULL CHECK (new_streams BETWEEN 0 AND streams),   -- of those, the ones it stored
  created_at_ms         INTEGER NOT NULL,
  rev                   INTEGER NOT NULL
) STRICT;

CREATE TRIGGER import_run_no_update
BEFORE UPDATE ON import_run
BEGIN
  SELECT RAISE(ABORT, 'import_run is immutable: its ledger says whether it is in force');
END;

CREATE TRIGGER import_run_no_delete
BEFORE DELETE ON import_run
BEGIN
  SELECT RAISE(ABORT, 'import_run is immutable: nothing is deleted');
END;

CREATE TABLE import_run_event (
  id       INTEGER PRIMARY KEY,
  run_id   INTEGER NOT NULL REFERENCES import_run(id),
  state    TEXT NOT NULL CHECK (state IN ('applied', 'undone')),   -- the newest row of a run says whether it is in force
  at_ms    INTEGER NOT NULL,
  rev      INTEGER NOT NULL
) STRICT;

CREATE INDEX import_run_event_run ON import_run_event (run_id, id);

CREATE TRIGGER import_run_event_no_update
BEFORE UPDATE ON import_run_event
BEGIN
  SELECT RAISE(ABORT, 'import_run_event is append-only');
END;

CREATE TRIGGER import_run_event_no_delete
BEFORE DELETE ON import_run_event
BEGIN
  SELECT RAISE(ABORT, 'import_run_event is append-only: nothing is deleted');
END;

CREATE TABLE import_run_stream (
  run_id          INTEGER NOT NULL REFERENCES import_run(id),
  observation_id  INTEGER NOT NULL REFERENCES observation_import_stream(observation_id),   -- every stream the run's archive held, new or stored before
  rev             INTEGER NOT NULL,
  PRIMARY KEY (run_id, observation_id)
) STRICT;

CREATE INDEX import_run_stream_observation ON import_run_stream (observation_id, run_id);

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

CREATE TABLE stream_device (
  observation_id  INTEGER PRIMARY KEY REFERENCES observation_import_stream(observation_id),
  platform        TEXT CHECK (platform IN ('ios', 'android', 'mac', 'windows', 'linux', 'other')),   -- the operating system only
  device_kind     TEXT CHECK (device_kind IN ('computer', 'phone', 'tablet', 'watch', 'speaker', 'tv', 'car', 'console', 'group', 'other')),   -- the hardware the sound came out of
  via             TEXT CHECK (via IN ('app', 'web', 'cast', 'connect', 'airplay', 'other')),   -- how that device played it
  run_id          INTEGER NOT NULL REFERENCES import_run(id),   -- the run whose reader said them
  rev             INTEGER NOT NULL
) STRICT;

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
  local_date       INTEGER,                                      -- YYYYMMDD
  event_at_utc_ms  INTEGER,                                      -- the play's, so that one stamped after now is never a list's first or last
  spelling         TEXT,                                         -- the name as the play gave it, for a name
  rev              INTEGER NOT NULL,
  UNIQUE (play_event_id, heard_artist_id)
) STRICT;

CREATE INDEX play_event_artist_heard ON play_event_artist (heard_artist_id, counted);

CREATE INDEX play_event_artist_listed ON play_event_artist (listener_id, counted, heard_artist_id, local_date, event_at_utc_ms);

CREATE TABLE play_event_album (
  id              INTEGER PRIMARY KEY,
  heard_album_id  INTEGER NOT NULL REFERENCES heard_album(id),
  play_event_id   INTEGER NOT NULL UNIQUE REFERENCES play_event(id),
  listener_id     INTEGER NOT NULL REFERENCES listener(id),
  counted         INTEGER NOT NULL CHECK (counted IN (0, 1)),
  local_date      INTEGER,
  event_at_utc_ms INTEGER,
  spelling        TEXT,
  rev             INTEGER NOT NULL
) STRICT;

CREATE INDEX play_event_album_heard ON play_event_album (heard_album_id, counted);

CREATE INDEX play_event_album_listed ON play_event_album (listener_id, counted, heard_album_id, local_date, event_at_utc_ms);

CREATE INDEX track_appearance_display_artist_credit ON track_appearance (display_artist_credit_id);

CREATE TABLE sidecar (
  id                    INTEGER PRIMARY KEY,
  source_instance_id    INTEGER NOT NULL REFERENCES source_instance(id),
  rel_path              TEXT NOT NULL,                  -- relative to the root, with '/' between its parts
  current_revision_id   INTEGER,                        -- one of this sidecar's own revisions
  size_bytes            INTEGER NOT NULL,
  mtime_ms              INTEGER NOT NULL,               -- unchanged size and time let a rescan skip the file
  missing_since_ms      INTEGER,
  first_seen_at_ms      INTEGER NOT NULL,
  rev                   INTEGER NOT NULL,
  UNIQUE (source_instance_id, rel_path),
  FOREIGN KEY (id, current_revision_id) REFERENCES sidecar_revision (sidecar_id, id)
) STRICT;

CREATE TABLE sidecar_revision (
  id                INTEGER PRIMARY KEY,
  sidecar_id        INTEGER NOT NULL REFERENCES sidecar(id),
  content_hash      BLOB NOT NULL CHECK (length(content_hash) = 32),   -- BLAKE3 of content
  content           BLOB NOT NULL,                                     -- the file's bytes, which may be UTF-16 or Windows-1252
  observed_at_ms    INTEGER NOT NULL,
  rev               INTEGER NOT NULL,
  UNIQUE (sidecar_id, content_hash),
  UNIQUE (sidecar_id, id)
) STRICT;

CREATE TRIGGER sidecar_revision_no_update
BEFORE UPDATE ON sidecar_revision
BEGIN
  SELECT RAISE(ABORT, 'sidecar_revision is immutable');
END;

CREATE TRIGGER sidecar_revision_no_delete
BEFORE DELETE ON sidecar_revision
BEGIN
  SELECT RAISE(ABORT, 'sidecar_revision is immutable');
END;

CREATE TRIGGER sidecar_revision_no_replace
BEFORE INSERT ON sidecar_revision
WHEN EXISTS (SELECT 1 FROM sidecar_revision
             WHERE id = NEW.id OR (sidecar_id = NEW.sidecar_id AND content_hash = NEW.content_hash))
BEGIN
  SELECT RAISE(ABORT, 'sidecar_revision is immutable');
END;

CREATE TABLE evidence_disc (
  id                    INTEGER PRIMARY KEY,
  source_instance_id    INTEGER NOT NULL REFERENCES source_instance(id),
  folder                TEXT NOT NULL,                  -- relative to the root; '' is the root
  disc_id               TEXT NOT NULL CHECK (length(disc_id) = 28),
  track_offsets_json    TEXT NOT NULL,                  -- the sector each track starts at, from the first track's, without the lead-in
  lead_out              INTEGER NOT NULL,               -- the sector after the last track's audio
  found_json            TEXT NOT NULL,                  -- each way it was found, in order: [{"method":"log","sidecarRevisionId":12}]
  provisional           INTEGER NOT NULL CHECK (provisional IN (0, 1)),   -- a CUE sheet that disagrees with the CDDB ID it prints
  whole_file            INTEGER NOT NULL CHECK (whole_file IN (0, 1)),    -- one file holds the whole disc
  layout_version        INTEGER NOT NULL,
  rev                   INTEGER NOT NULL,
  UNIQUE (source_instance_id, folder, disc_id)
) STRICT;

CREATE TABLE evidence_disc_item (
  id                    INTEGER PRIMARY KEY,
  evidence_disc_id      INTEGER NOT NULL REFERENCES evidence_disc(id),
  position              INTEGER NOT NULL CHECK (position >= 0),
  source_item_id        INTEGER NOT NULL REFERENCES source_item(id),
  rev                   INTEGER NOT NULL,
  UNIQUE (evidence_disc_id, position)
) STRICT;

CREATE INDEX evidence_disc_item_item ON evidence_disc_item (source_item_id);

CREATE TABLE lookup_response (
  id                INTEGER PRIMARY KEY,
  catalogue         TEXT NOT NULL,                  -- 'musicbrainz'
  request_kind      TEXT NOT NULL,                  -- 'disc'
  request_key       TEXT NOT NULL,                  -- the disc ID
  includes          TEXT NOT NULL,                  -- what the request asked to be included
  status            INTEGER NOT NULL CHECK (status IN (200, 404)),
  body              TEXT NOT NULL,
  body_hash         BLOB NOT NULL CHECK (length(body_hash) = 32),   -- BLAKE3 of body
  received_at_ms    INTEGER NOT NULL,
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX lookup_response_request
  ON lookup_response (catalogue, request_kind, request_key, includes, id);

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

CREATE TABLE evidence_claim (
  id                    INTEGER PRIMARY KEY,
  lookup_response_id    INTEGER NOT NULL REFERENCES lookup_response(id),
  release_mbid          TEXT NOT NULL,                -- the release the fact is about
  field                 TEXT NOT NULL,                -- such as 'mb_release_group', 'album_artist', 'disc_number'
  value                 TEXT NOT NULL,
  ordinal               INTEGER NOT NULL,             -- the position among a field's values, from 0
  reader_version        INTEGER NOT NULL,
  rev                   INTEGER NOT NULL
) STRICT;

CREATE INDEX evidence_claim_response ON evidence_claim (lookup_response_id);

CREATE INDEX evidence_claim_release ON evidence_claim (release_mbid, field);

CREATE TABLE proposal (
  id                    INTEGER PRIMARY KEY,
  public_id             BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),
  kind                  TEXT NOT NULL CHECK (kind IN ('album', 'edition')),
  anchor_item_id        INTEGER NOT NULL REFERENCES source_item(id),
  group_public_id       BLOB NOT NULL CHECK (length(group_public_id) = 16),   -- the proposal whose anchor is its group's
  source_instance_id    INTEGER NOT NULL REFERENCES source_instance(id),
  folder                TEXT NOT NULL,                                       -- relative to the root: the anchor's
  fingerprint           TEXT NOT NULL,                                       -- a digest of all of it, which a yes names
  proposer_version      INTEGER NOT NULL,
  rev                   INTEGER NOT NULL
) STRICT;

CREATE INDEX proposal_group ON proposal (group_public_id);

CREATE TABLE proposal_item (
  id                INTEGER PRIMARY KEY,
  proposal_id       INTEGER NOT NULL REFERENCES proposal(id),
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  rev               INTEGER NOT NULL,
  UNIQUE (proposal_id, source_item_id)
) STRICT;

CREATE INDEX proposal_item_item ON proposal_item (source_item_id);

CREATE TABLE proposal_candidate (
  id                    INTEGER PRIMARY KEY,
  proposal_id           INTEGER NOT NULL REFERENCES proposal(id),
  ordinal               INTEGER NOT NULL,              -- the likeliest first
  release_group_mbid    TEXT NOT NULL,                 -- the album
  release_mbid          TEXT,                          -- for an edition: the release
  title                 TEXT,                          -- the album's, or for an edition the release's
  artist                TEXT NOT NULL,
  primary_type          TEXT,
  first_date            TEXT,                          -- the album's first, or for an edition the release's
  country               TEXT,                          -- for an edition: where the release came out
  media                 INTEGER,                       -- for an edition: how many media the release has
  releases              INTEGER NOT NULL,              -- how many of the replies' releases are of it
  change                TEXT NOT NULL CHECK (change IN ('knows', 'gains', 'moves')),
  values_json           TEXT NOT NULL,                 -- [{"item":12,"field":"disc_number","ordinal":0,"value":"2"}]
  onto_json             TEXT NOT NULL,                 -- the files of the first disc a yes joins these onto: [14,15]
  rev                   INTEGER NOT NULL,
  CHECK (release_mbid IS NOT NULL OR (country IS NULL AND media IS NULL)),
  UNIQUE (proposal_id, ordinal)
) STRICT;

CREATE TABLE proposal_evidence (
  id                    INTEGER PRIMARY KEY,
  proposal_id           INTEGER NOT NULL REFERENCES proposal(id),
  role                  TEXT NOT NULL CHECK (role IN ('rests_on')),
  disc_id               TEXT NOT NULL,
  lookup_response_id    INTEGER NOT NULL REFERENCES lookup_response(id),   -- the reply, as it was current
  rev                   INTEGER NOT NULL,
  UNIQUE (proposal_id, role, disc_id, lookup_response_id)
) STRICT;

CREATE TABLE answer_value (
  id                        INTEGER PRIMARY KEY,
  answer_id                 INTEGER NOT NULL REFERENCES answer(id),
  source_item_id            INTEGER NOT NULL REFERENCES source_item(id),
  field                     TEXT NOT NULL CHECK (length(field) > 0),            -- a field values::FIELDS names
  ordinal                   INTEGER NOT NULL CHECK (ordinal >= 0),
  value                     TEXT,                                               -- NULL clears the field
  origin                    TEXT NOT NULL CHECK (length(origin) > 0),           -- 'catalogue', MusicBrainz's reply, or 'library', another of the library's files
  withdrawn_by_answer_id    INTEGER REFERENCES answer(id),
  rev                       INTEGER NOT NULL,
  UNIQUE (answer_id, source_item_id, field, ordinal)
) STRICT;

CREATE INDEX answer_value_item ON answer_value (source_item_id, field);

CREATE TRIGGER answer_value_withdrawn_once
BEFORE UPDATE ON answer_value
WHEN OLD.withdrawn_by_answer_id IS NOT NULL
  OR NEW.withdrawn_by_answer_id IS NULL
  OR NOT EXISTS (SELECT 1 FROM answer u
                 WHERE u.id = NEW.withdrawn_by_answer_id AND u.undoes_answer_id = OLD.answer_id)
  OR NEW.id IS NOT OLD.id
  OR NEW.answer_id IS NOT OLD.answer_id
  OR NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.field IS NOT OLD.field
  OR NEW.ordinal IS NOT OLD.ordinal
  OR NEW.value IS NOT OLD.value
  OR NEW.origin IS NOT OLD.origin
BEGIN
  SELECT RAISE(ABORT, 'answer_value changes only by being withdrawn, once');
END;

CREATE TRIGGER answer_value_written_in_force
BEFORE INSERT ON answer_value
WHEN NEW.withdrawn_by_answer_id IS NOT NULL
  OR NOT EXISTS (SELECT 1 FROM answer a
                 WHERE a.id = NEW.answer_id AND a.verb = 'confirm'
                   AND NOT EXISTS (SELECT 1 FROM answer u WHERE u.undoes_answer_id = a.id))
BEGIN
  SELECT RAISE(ABORT, 'answer_value is written in force, by an answer standing');
END;

CREATE TRIGGER answer_value_no_delete
BEFORE DELETE ON answer_value
BEGIN
  SELECT RAISE(ABORT, 'answer_value is never removed');
END;

CREATE TRIGGER answer_value_no_replace
BEFORE INSERT ON answer_value
WHEN EXISTS (SELECT 1 FROM answer_value
             WHERE id = NEW.id
                OR (answer_id = NEW.answer_id AND source_item_id = NEW.source_item_id
                    AND field = NEW.field AND ordinal = NEW.ordinal))
BEGIN
  SELECT RAISE(ABORT, 'answer_value is never removed');
END;

CREATE TABLE answer_redirect (
  id           INTEGER PRIMARY KEY,
  answer_id    INTEGER NOT NULL REFERENCES answer(id),
  entity       TEXT NOT NULL CHECK (length(entity) > 0),   -- 'recording', 'track_appearance' or 'release'
  row_id       INTEGER NOT NULL,
  to_id        INTEGER NOT NULL,
  rev          INTEGER NOT NULL,
  UNIQUE (answer_id, entity, row_id)
) STRICT;

CREATE INDEX answer_redirect_row ON answer_redirect (entity, row_id);

CREATE TRIGGER answer_redirect_no_update
BEFORE UPDATE ON answer_redirect
BEGIN
  SELECT RAISE(ABORT, 'answer_redirect is immutable');
END;

CREATE TRIGGER answer_redirect_no_delete
BEFORE DELETE ON answer_redirect
BEGIN
  SELECT RAISE(ABORT, 'answer_redirect is immutable');
END;

CREATE TRIGGER answer_redirect_no_replace
BEFORE INSERT ON answer_redirect
WHEN EXISTS (SELECT 1 FROM answer_redirect
             WHERE id = NEW.id
                OR (answer_id = NEW.answer_id AND entity = NEW.entity AND row_id = NEW.row_id))
BEGIN
  SELECT RAISE(ABORT, 'answer_redirect is immutable');
END;

CREATE TABLE answer_join (
  id           INTEGER PRIMARY KEY,
  answer_id    INTEGER NOT NULL REFERENCES answer(id),
  entity       TEXT NOT NULL CHECK (length(entity) > 0),   -- 'release' or 'release_group'
  row_id       INTEGER NOT NULL,
  album_mbid   TEXT NOT NULL,                     -- the album the yes said its files are, by its release group
  rev          INTEGER NOT NULL,
  UNIQUE (answer_id, entity, row_id)
) STRICT;

CREATE TRIGGER answer_join_no_update
BEFORE UPDATE ON answer_join
BEGIN
  SELECT RAISE(ABORT, 'answer_join is immutable');
END;

CREATE TRIGGER answer_join_no_delete
BEFORE DELETE ON answer_join
BEGIN
  SELECT RAISE(ABORT, 'answer_join is immutable');
END;

CREATE TRIGGER answer_join_no_replace
BEFORE INSERT ON answer_join
WHEN EXISTS (SELECT 1 FROM answer_join
             WHERE id = NEW.id
                OR (answer_id = NEW.answer_id AND entity = NEW.entity AND row_id = NEW.row_id))
BEGIN
  SELECT RAISE(ABORT, 'answer_join is immutable');
END;

CREATE TABLE answer_dependency (
  id                      INTEGER PRIMARY KEY,
  answer_id               INTEGER NOT NULL REFERENCES answer(id),
  depends_on_answer_id    INTEGER NOT NULL REFERENCES answer(id),
  rev                     INTEGER NOT NULL,
  CHECK (answer_id <> depends_on_answer_id),
  UNIQUE (answer_id, depends_on_answer_id)
) STRICT;

CREATE INDEX answer_dependency_on ON answer_dependency (depends_on_answer_id);

CREATE TRIGGER answer_dependency_no_update
BEFORE UPDATE ON answer_dependency
BEGIN
  SELECT RAISE(ABORT, 'answer_dependency is immutable');
END;

CREATE TRIGGER answer_dependency_no_delete
BEFORE DELETE ON answer_dependency
BEGIN
  SELECT RAISE(ABORT, 'answer_dependency is immutable');
END;

CREATE TRIGGER answer_dependency_no_replace
BEFORE INSERT ON answer_dependency
WHEN EXISTS (SELECT 1 FROM answer_dependency
             WHERE id = NEW.id
                OR (answer_id = NEW.answer_id AND depends_on_answer_id = NEW.depends_on_answer_id))
BEGIN
  SELECT RAISE(ABORT, 'answer_dependency is immutable');
END;

CREATE TABLE answer_rule (
  id                        INTEGER PRIMARY KEY,
  answer_id                 INTEGER NOT NULL UNIQUE REFERENCES answer(id),
  kind                      TEXT NOT NULL CHECK (kind IN ('not_candidate', 'stop_asking', 'apart')),
  candidate                 TEXT,                     -- for not_candidate: the release group or release
  about                     TEXT,                     -- stop_asking: the kind of proposal, 'album' or 'edition' (NULL for any); apart: what the sides are kept apart as, 'album'
  withdrawn_by_answer_id    INTEGER REFERENCES answer(id),
  rev                       INTEGER NOT NULL,
  CHECK ((kind = 'not_candidate') = (candidate IS NOT NULL)),
  CHECK (kind <> 'not_candidate' OR about IS NULL)
) STRICT;

CREATE TRIGGER answer_rule_withdrawn_once
BEFORE UPDATE ON answer_rule
WHEN OLD.withdrawn_by_answer_id IS NOT NULL
  OR NEW.withdrawn_by_answer_id IS NULL
  OR NOT EXISTS (SELECT 1 FROM answer u
                 WHERE u.id = NEW.withdrawn_by_answer_id AND u.undoes_answer_id = OLD.answer_id)
  OR NEW.id IS NOT OLD.id
  OR NEW.answer_id IS NOT OLD.answer_id
  OR NEW.kind IS NOT OLD.kind
  OR NEW.candidate IS NOT OLD.candidate
  OR NEW.about IS NOT OLD.about
BEGIN
  SELECT RAISE(ABORT, 'answer_rule changes only by being withdrawn, once');
END;

CREATE TRIGGER answer_rule_written_in_force
BEFORE INSERT ON answer_rule
WHEN NEW.withdrawn_by_answer_id IS NOT NULL
  OR NOT EXISTS (SELECT 1 FROM answer a
                 WHERE a.id = NEW.answer_id AND a.verb IN ('decline', 'stop_asking', 'apart')
                   AND NOT EXISTS (SELECT 1 FROM answer u WHERE u.undoes_answer_id = a.id))
BEGIN
  SELECT RAISE(ABORT, 'answer_rule is written in force, by a no standing');
END;

CREATE TRIGGER answer_rule_no_delete
BEFORE DELETE ON answer_rule
BEGIN
  SELECT RAISE(ABORT, 'answer_rule is never removed');
END;

CREATE TRIGGER answer_rule_no_replace
BEFORE INSERT ON answer_rule
WHEN EXISTS (SELECT 1 FROM answer_rule WHERE id = NEW.id OR answer_id = NEW.answer_id)
BEGIN
  SELECT RAISE(ABORT, 'answer_rule is never removed');
END;

CREATE TABLE answer_rule_item (
  id                INTEGER PRIMARY KEY,
  rule_id           INTEGER NOT NULL REFERENCES answer_rule(id),
  source_item_id    INTEGER NOT NULL REFERENCES source_item(id),
  side              INTEGER NOT NULL CHECK (side IN (0, 1)),
  rev               INTEGER NOT NULL,
  UNIQUE (rule_id, source_item_id)
) STRICT;

CREATE INDEX answer_rule_item_item ON answer_rule_item (source_item_id);

CREATE TRIGGER answer_rule_item_no_update
BEFORE UPDATE ON answer_rule_item
BEGIN
  SELECT RAISE(ABORT, 'answer_rule_item is immutable');
END;

CREATE TRIGGER answer_rule_item_no_delete
BEFORE DELETE ON answer_rule_item
BEGIN
  SELECT RAISE(ABORT, 'answer_rule_item is immutable');
END;

CREATE TRIGGER answer_rule_item_no_replace
BEFORE INSERT ON answer_rule_item
WHEN EXISTS (SELECT 1 FROM answer_rule_item
             WHERE id = NEW.id OR (rule_id = NEW.rule_id AND source_item_id = NEW.source_item_id))
BEGIN
  SELECT RAISE(ABORT, 'answer_rule_item is immutable');
END;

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

CREATE UNIQUE INDEX metadata_edit_in_force
  ON metadata_edit (entity_kind, entity_id, field, ordinal)
  WHERE withdrawn_at_ms IS NULL;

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

CREATE UNIQUE INDEX history_endpoint_player ON history_endpoint (player_pid) WHERE kind = 'player';

CREATE TRIGGER history_endpoint_player_named
BEFORE INSERT ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_pid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

CREATE TRIGGER history_endpoint_player_stays_named
BEFORE UPDATE ON history_endpoint
WHEN (NEW.kind = 'player') <> (NEW.player_pid IS NOT NULL)
BEGIN
  SELECT RAISE(ABORT, 'a player endpoint names its player, and no other does');
END;

CREATE TABLE revision_replay_gain (
  revision_id    INTEGER PRIMARY KEY REFERENCES source_item_revision(id),
  track_gain_db  REAL,
  track_peak     REAL,   -- a fraction of full scale
  album_gain_db  REAL,
  album_peak     REAL,
  rev            INTEGER NOT NULL
) STRICT;

CREATE TABLE sync_target (
  id                 INTEGER PRIMARY KEY,
  public_id          BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's deviceId
  kind               TEXT NOT NULL CHECK (length(kind) > 0),
  family             TEXT NOT NULL CHECK (length(family) > 0),              -- 'folder', 'rockbox'
  removable          INTEGER NOT NULL CHECK (removable IN (0, 1)),          -- a player or a folder on a removable volume, not an always-present folder
  name               TEXT NOT NULL CHECK (length(name) > 0),
  icon_key           TEXT,                                                  -- NULL: the family's default for the model
  setup              TEXT NOT NULL CHECK (setup IN ('new', 'ignored', 'ready', 'forgotten')),
  listener_id        INTEGER REFERENCES listener(id),                       -- whose plays its plays are
  endpoint_id        INTEGER REFERENCES history_endpoint(id),               -- of kind 'device_log': the log its plays are read from

  -- Policy, by value, so that it means the same wherever the library goes.
  format_json        TEXT NOT NULL CHECK (json_valid(format_json)),         -- the encoder's settings themselves, never a profile's name
  folder_purpose     TEXT CHECK (folder_purpose IS NULL OR length(folder_purpose) > 0),
  cover_px           INTEGER CHECK (cover_px > 0),                          -- NULL: no picture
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
  rev                INTEGER NOT NULL, ejected_at_ms INTEGER,
  CHECK (kind <> 'player' OR (removable = 1 AND folder_purpose IS NULL)),
  CHECK (removable = 0 OR limit_bytes IS NULL),
  CHECK ((removable = 1) = (on_connect IS NOT NULL)),
  CHECK ((removable = 0) = (on_library_change IS NOT NULL)),
  CHECK (endpoint_id IS NULL OR log_clock IS NOT NULL),
  CHECK ((setup = 'forgotten') = (forgotten_at_ms IS NOT NULL))
) STRICT;

CREATE UNIQUE INDEX sync_target_endpoint ON sync_target (endpoint_id)
  WHERE endpoint_id IS NOT NULL AND setup <> 'forgotten';

CREATE TABLE sync_target_identity (
  id               INTEGER PRIMARY KEY,
  target_id        INTEGER NOT NULL REFERENCES sync_target(id),
  transport        TEXT NOT NULL CHECK (length(transport) > 0),
  volume_serial    TEXT,                                              -- the filesystem's own
  volume_bytes     INTEGER CHECK (volume_bytes > 0),
  partition_id     TEXT,
  host_server_id   INTEGER REFERENCES server(id),                     -- the server an always-present folder is on
  root_pid         BLOB CHECK (length(root_pid) = 16),                -- a folder's, opaque: its path is in the host's server.db
  relative_path    TEXT,                                              -- a removable folder's path on its volume
  first_seen_at_ms INTEGER NOT NULL,
  last_seen_at_ms  INTEGER NOT NULL,
  rev              INTEGER NOT NULL, mtp_serial TEXT, usb_vid INTEGER, usb_pid INTEGER,
  CHECK ((volume_serial IS NULL) = (volume_bytes IS NULL)),
  CHECK ((transport = 'folder') = (root_pid IS NOT NULL)),
  CHECK (transport <> 'mass_storage' OR (volume_serial IS NOT NULL AND relative_path IS NULL)),
  -- A folder is either always present on one server or at a path on a volume.
  CHECK (transport <> 'folder' OR (volume_serial IS NULL) = (relative_path IS NULL)),
  CHECK (transport <> 'folder' OR volume_serial IS NOT NULL OR host_server_id IS NOT NULL)
) STRICT;

CREATE INDEX sync_target_identity_target ON sync_target_identity (target_id);

CREATE INDEX sync_target_identity_volume ON sync_target_identity (volume_serial) WHERE volume_serial IS NOT NULL;

CREATE UNIQUE INDEX sync_target_identity_root ON sync_target_identity (root_pid) WHERE root_pid IS NOT NULL;

CREATE TABLE sync_target_epoch (
  id              INTEGER PRIMARY KEY,
  target_id       INTEGER NOT NULL REFERENCES sync_target(id),
  number          INTEGER NOT NULL CHECK (number > 0),
  root_pid        BLOB NOT NULL UNIQUE CHECK (length(root_pid) = 16),   -- as the marker names it
  started_at_ms   INTEGER NOT NULL,
  ended_at_ms     INTEGER,
  rev             INTEGER NOT NULL,
  UNIQUE (target_id, number),
  UNIQUE (id, target_id)
) STRICT;

CREATE UNIQUE INDEX sync_target_epoch_open ON sync_target_epoch (target_id) WHERE ended_at_ms IS NULL;

CREATE TABLE sync_rule (
  id          INTEGER PRIMARY KEY,
  public_id   BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),     -- the contract's ruleId
  target_id   INTEGER NOT NULL REFERENCES sync_target(id),
  role        TEXT NOT NULL CHECK (role IN ('in_order', 'always', 'exclude')),
  position    INTEGER NOT NULL CHECK (position >= 0),
  query_json  TEXT NOT NULL CHECK (json_valid(query_json)),            -- a saved list query: its kind, its order, and its filter with the version it was written in
  unit        TEXT NOT NULL CHECK (unit IN ('albums', 'tracks')),
  row_limit   INTEGER CHECK (row_limit > 0),                           -- the first so many in the query's order
  rev         INTEGER NOT NULL,
  UNIQUE (target_id, position)
) STRICT;

CREATE TABLE sync_object (
  id                  INTEGER PRIMARY KEY,
  target_id           INTEGER NOT NULL REFERENCES sync_target(id),
  epoch_id            INTEGER NOT NULL,
  appearance_id       INTEGER NOT NULL REFERENCES track_appearance(id),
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
  rev                 INTEGER NOT NULL, last_observed_at_ms INTEGER,
  FOREIGN KEY (epoch_id, target_id) REFERENCES sync_target_epoch (id, target_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (id, target_id),
  CHECK ((ended_at_ms IS NULL) = (end_reason IS NULL))
) STRICT;

CREATE UNIQUE INDEX sync_object_live ON sync_object (epoch_id, object_key) WHERE ended_at_ms IS NULL;

CREATE INDEX sync_object_epoch_held ON sync_object (epoch_id, object_key, written_at_ms, id);

CREATE INDEX sync_object_appearance ON sync_object (appearance_id);

CREATE TRIGGER sync_object_no_delete
BEFORE DELETE ON sync_object
BEGIN
  SELECT RAISE(ABORT, 'sync_object is kept: end it instead');
END;

CREATE TABLE sync_run (
  id                INTEGER PRIMARY KEY,
  public_id         BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),    -- the contract's runId
  target_id         INTEGER NOT NULL REFERENCES sync_target(id),
  command_id        BLOB NOT NULL UNIQUE CHECK (length(command_id) = 16),   -- made from the job's, so that a retry of either finds the other
  job_pid           BLOB NOT NULL CHECK (length(job_pid) = 16),
  host_server_id    INTEGER NOT NULL REFERENCES server(id),
  session_pid       BLOB CHECK (length(session_pid) = 16),                  -- the device session that is open, a boot's own
  epoch_id          INTEGER,                                                -- NULL until a first sync adopts the target
  inventory_pid     BLOB CHECK (length(inventory_pid) = 16),                -- the inventory every write stands on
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
  FOREIGN KEY (epoch_id, target_id) REFERENCES sync_target_epoch (id, target_id),
  UNIQUE (id, target_id),
  CHECK ((outcome IS NULL) = (ended_at_ms IS NULL)),
  CHECK ((inventory_pid IS NULL) = (inventory_at_ms IS NULL)),
  CHECK (error_detail IS NULL OR error_code IS NOT NULL)
) STRICT;

CREATE UNIQUE INDEX sync_run_open ON sync_run (target_id) WHERE ended_at_ms IS NULL;

CREATE INDEX sync_run_target ON sync_run (target_id, opened_at_ms);

CREATE TABLE sync_action (
  id                    INTEGER PRIMARY KEY,
  public_id             BLOB NOT NULL UNIQUE CHECK (length(public_id) = 16),   -- the contract's actionId
  run_id                INTEGER NOT NULL,
  target_id             INTEGER NOT NULL,
  ordinal               INTEGER NOT NULL CHECK (ordinal >= 0),
  kind                  TEXT NOT NULL CHECK (length(kind) > 0),
  reason                TEXT NOT NULL CHECK (length(reason) > 0),
  rule_pid              BLOB CHECK (length(rule_pid) = 16),                    -- the sync_rule that claimed it, which may since be gone
  appearance_id         INTEGER REFERENCES track_appearance(id),
  source_item_id        INTEGER,                                               -- the master its file is made from, and the revision of it
  source_revision_id    INTEGER,
  object_id             INTEGER,                                               -- the lifetime it ends
  object_key            TEXT,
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
  rev                   INTEGER NOT NULL, carry_play_count INTEGER CHECK (carry_play_count >= 0), carry_rating INTEGER CHECK (carry_rating BETWEEN 0 AND 65535),
  FOREIGN KEY (run_id, target_id) REFERENCES sync_run (id, target_id),
  FOREIGN KEY (object_id, target_id) REFERENCES sync_object (id, target_id),
  FOREIGN KEY (source_item_id, source_revision_id) REFERENCES source_item_revision (source_item_id, id),
  UNIQUE (run_id, ordinal),
  CHECK ((source_item_id IS NULL) = (source_revision_id IS NULL)),
  CHECK ((expect_old_bytes IS NULL) = (expect_old_sampled IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_hash IS NULL)),
  CHECK ((expect_new_bytes IS NULL) = (expect_new_sampled IS NULL)),
  -- Nothing is asked of a device before the hub has said exactly what it may destroy and what it must leave.
  CHECK (state NOT IN ('issued', 'done') OR (issued_at_ms IS NOT NULL AND object_key IS NOT NULL)),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('replace', 'remove') OR expect_old_bytes IS NOT NULL),
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace') OR expect_new_bytes IS NOT NULL),
  -- What a file left in doubt is recorded by, once it is found to be what was meant.
  CHECK (state NOT IN ('issued', 'done') OR kind NOT IN ('add', 'replace')
         OR (appearance_id IS NOT NULL AND source_item_id IS NOT NULL AND projection_key IS NOT NULL))
) STRICT;

CREATE INDEX sync_action_state ON sync_action (run_id, state, ordinal);

CREATE TABLE device_log_read (
  id               INTEGER PRIMARY KEY,
  endpoint_id      INTEGER NOT NULL REFERENCES history_endpoint(id),
  log_name         TEXT NOT NULL CHECK (length(log_name) > 0),
  generation       INTEGER NOT NULL CHECK (generation > 0),
  file_hash        BLOB NOT NULL CHECK (length(file_hash) = 32),
  file_bytes       INTEGER NOT NULL CHECK (file_bytes >= 0),
  read_at_ms       INTEGER NOT NULL,                               -- the hub's clock
  host_server_id   INTEGER NOT NULL REFERENCES server(id),
  device_clock_ms  INTEGER,                                        -- as the device showed it, where it showed one
  host_clock_ms    INTEGER,                                        -- the host's at that moment
  host_zone        TEXT CHECK (host_zone IS NULL OR length(host_zone) > 0), -- the host's IANA time zone when read; NULL when unknown
  rev              INTEGER NOT NULL,
  UNIQUE (id, endpoint_id, log_name, generation),
  CHECK ((device_clock_ms IS NULL) = (host_clock_ms IS NULL))
) STRICT;

CREATE INDEX device_log_read_log ON device_log_read (endpoint_id, log_name, generation);

CREATE TABLE device_log_segment (
  id           INTEGER PRIMARY KEY,
  read_id      INTEGER NOT NULL,
  endpoint_id  INTEGER NOT NULL,
  log_name     TEXT NOT NULL,
  generation   INTEGER NOT NULL,
  byte_offset  INTEGER NOT NULL CHECK (byte_offset >= 0),
  bytes        BLOB NOT NULL CHECK (length(bytes) > 0),
  rev          INTEGER NOT NULL,
  FOREIGN KEY (read_id, endpoint_id, log_name, generation)
    REFERENCES device_log_read (id, endpoint_id, log_name, generation),
  UNIQUE (endpoint_id, log_name, generation, byte_offset)
) STRICT;

CREATE TABLE observation_device_log (
  observation_id    INTEGER PRIMARY KEY REFERENCES history_observation(id),
  read_id           INTEGER NOT NULL REFERENCES device_log_read(id),            -- the read that brought the line in
  log_name          TEXT NOT NULL,
  generation        INTEGER NOT NULL CHECK (generation > 0),
  byte_offset       INTEGER NOT NULL CHECK (byte_offset >= 0),                  -- with the generation, the line's source key
  line_order        INTEGER NOT NULL CHECK (line_order >= 0),
  device_ended_at   INTEGER,                                                    -- when the play ended, as the device wrote it
  position_ms       INTEGER CHECK (position_ms >= 0),
  track_length_ms   INTEGER CHECK (track_length_ms >= 0),
  device_path       TEXT NOT NULL,
  sync_object_id    INTEGER REFERENCES sync_object(id),                         -- the lifetime that held the path then; NULL: matched to none
  possible_repeat   INTEGER NOT NULL CHECK (possible_repeat IN (0, 1)),         -- a line held before, whose time cannot tell a copy from a second play
  rev               INTEGER NOT NULL
) STRICT;

CREATE INDEX observation_device_log_object ON observation_device_log (sync_object_id)
  WHERE sync_object_id IS NOT NULL;

CREATE TRIGGER observation_device_log_kind
BEFORE INSERT ON observation_device_log
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log holds the detail of a device log line and of nothing else');
END;

CREATE TRIGGER observation_device_log_of_its_read
BEFORE INSERT ON observation_device_log
WHEN NOT EXISTS (
  SELECT 1 FROM device_log_read r
  JOIN history_observation o ON o.endpoint_id = r.endpoint_id
  WHERE r.id = NEW.read_id AND o.id = NEW.observation_id
    AND r.log_name = NEW.log_name AND r.generation = NEW.generation
)
BEGIN
  SELECT RAISE(ABORT, 'a device log line is of the endpoint, log and generation its read was of');
END;

CREATE TRIGGER sync_target_endpoint_kind
BEFORE INSERT ON sync_target
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a sync target has the endpoint of a device log');
END;

CREATE TRIGGER sync_target_endpoint_stays_its_kind
BEFORE UPDATE OF endpoint_id ON sync_target
WHEN NEW.endpoint_id IS NOT NULL
  AND (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a sync target has the endpoint of a device log');
END;

CREATE TRIGGER history_endpoint_device_log_stays
BEFORE UPDATE OF kind ON history_endpoint
WHEN OLD.kind = 'device_log' AND NEW.kind <> 'device_log'
  AND (EXISTS (SELECT 1 FROM sync_target WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_log_read WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint a device log is read from stays one');
END;

CREATE TRIGGER device_log_endpoint_kind
BEFORE INSERT ON device_log_read
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device log is read from an endpoint of its own kind');
END;

CREATE TRIGGER observation_device_log_no_update
BEFORE UPDATE ON observation_device_log
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log is immutable: nothing is changed');
END;

CREATE TRIGGER observation_device_log_no_delete
BEFORE DELETE ON observation_device_log
BEGIN
  SELECT RAISE(ABORT, 'observation_device_log is immutable: nothing is deleted');
END;

CREATE TRIGGER device_log_read_no_update
BEFORE UPDATE ON device_log_read
BEGIN
  SELECT RAISE(ABORT, 'device_log_read is immutable: nothing is changed');
END;

CREATE TRIGGER device_log_read_no_delete
BEFORE DELETE ON device_log_read
BEGIN
  SELECT RAISE(ABORT, 'device_log_read is immutable: nothing is deleted');
END;

CREATE TRIGGER device_log_segment_no_update
BEFORE UPDATE ON device_log_segment
BEGIN
  SELECT RAISE(ABORT, 'device_log_segment is immutable: nothing is changed');
END;

CREATE TRIGGER device_log_segment_no_delete
BEFORE DELETE ON device_log_segment
BEGIN
  SELECT RAISE(ABORT, 'device_log_segment is immutable: nothing is deleted');
END;

CREATE INDEX sync_target_identity_mtp ON sync_target_identity (mtp_serial)
  WHERE mtp_serial IS NOT NULL;

CREATE TRIGGER sync_target_identity_mtp_insert
BEFORE INSERT ON sync_target_identity
WHEN (NEW.transport = 'mtp') <> (NEW.mtp_serial IS NOT NULL AND length(NEW.mtp_serial) > 0)
  OR (NEW.transport <> 'mtp' AND (
        NEW.mtp_serial IS NOT NULL
     OR NEW.usb_vid IS NOT NULL
     OR NEW.usb_pid IS NOT NULL))
  OR (NEW.transport = 'mtp' AND (
        NEW.volume_serial IS NOT NULL
     OR NEW.volume_bytes IS NOT NULL
     OR NEW.partition_id IS NOT NULL
     OR NEW.root_pid IS NOT NULL
     OR NEW.relative_path IS NOT NULL
     OR NEW.usb_vid IS NULL))
  OR ((NEW.usb_vid IS NULL) <> (NEW.usb_pid IS NULL))
  OR (NEW.usb_vid IS NOT NULL AND (NEW.usb_vid < 0 OR NEW.usb_vid > 65535))
  OR (NEW.usb_pid IS NOT NULL AND (NEW.usb_pid < 0 OR NEW.usb_pid > 65535))
BEGIN
  SELECT RAISE(ABORT, 'an mtp identity requires mtp_serial and valid usb_vid/usb_pid, with no volume or folder columns');
END;

CREATE TRIGGER sync_target_identity_mtp_update
BEFORE UPDATE ON sync_target_identity
WHEN (NEW.transport = 'mtp') <> (NEW.mtp_serial IS NOT NULL AND length(NEW.mtp_serial) > 0)
  OR (NEW.transport <> 'mtp' AND (
        NEW.mtp_serial IS NOT NULL
     OR NEW.usb_vid IS NOT NULL
     OR NEW.usb_pid IS NOT NULL))
  OR (NEW.transport = 'mtp' AND (
        NEW.volume_serial IS NOT NULL
     OR NEW.volume_bytes IS NOT NULL
     OR NEW.partition_id IS NOT NULL
     OR NEW.root_pid IS NOT NULL
     OR NEW.relative_path IS NOT NULL
     OR NEW.usb_vid IS NULL))
  OR ((NEW.usb_vid IS NULL) <> (NEW.usb_pid IS NULL))
  OR (NEW.usb_vid IS NOT NULL AND (NEW.usb_vid < 0 OR NEW.usb_vid > 65535))
  OR (NEW.usb_pid IS NOT NULL AND (NEW.usb_pid < 0 OR NEW.usb_pid > 65535))
BEGIN
  SELECT RAISE(ABORT, 'an mtp identity requires mtp_serial and valid usb_vid/usb_pid, with no volume or folder columns');
END;

CREATE TABLE "sync_unmanaged" (
  id            INTEGER PRIMARY KEY,
  target_id     INTEGER NOT NULL REFERENCES sync_target(id),
  object_key    TEXT NOT NULL CHECK (length(object_key) > 0),   -- device object key (relative path or persistent object ID)
  display_path  TEXT NOT NULL,                                  -- path or title shown in the UI
  size_bytes    INTEGER NOT NULL CHECK (size_bytes >= 0),
  mtime_ms      INTEGER,
  rev           INTEGER NOT NULL,
  UNIQUE (target_id, object_key)
) STRICT;

CREATE TRIGGER sync_action_retag_insert
BEFORE INSERT ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.appearance_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

CREATE TRIGGER sync_action_retag_update
BEFORE UPDATE ON sync_action
WHEN (NEW.kind = 'retag' AND NEW.state IN ('issued', 'done') AND (
        NEW.expect_old_bytes IS NULL
     OR NEW.appearance_id IS NULL
     OR NEW.source_item_id IS NULL
     OR NEW.projection_key IS NULL
     OR NEW.object_id IS NULL))
  OR ((NEW.carry_play_count IS NULL) <> (NEW.carry_rating IS NULL))
  OR (NEW.carry_play_count IS NOT NULL AND NEW.kind NOT IN ('add', 'replace'))
BEGIN
  SELECT RAISE(ABORT, 'invalid retag or carried-usage columns on sync_action');
END;

CREATE TABLE device_counter_read (
  id              INTEGER PRIMARY KEY,
  endpoint_id     INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_at_ms      INTEGER NOT NULL,
  host_server_id  INTEGER NOT NULL REFERENCES server(id),
  rev             INTEGER NOT NULL
) STRICT;

CREATE INDEX device_counter_read_endpoint ON device_counter_read (endpoint_id, read_at_ms);

CREATE TABLE device_counter_snapshot (
  id              INTEGER PRIMARY KEY,
  endpoint_id     INTEGER NOT NULL REFERENCES history_endpoint(id),
  read_id         INTEGER REFERENCES device_counter_read(id),
  sync_object_id  INTEGER NOT NULL REFERENCES sync_object(id),
  object_key      TEXT NOT NULL CHECK (length(object_key) > 0),
  kind            TEXT NOT NULL CHECK (kind IN ('written', 'read')),
  at_ms           INTEGER NOT NULL,
  play_count      INTEGER NOT NULL CHECK (play_count >= 0),
  rating          INTEGER NOT NULL CHECK (rating BETWEEN 0 AND 65535),
  rev             INTEGER NOT NULL,
  CHECK ((kind = 'read') = (read_id IS NOT NULL))
) STRICT;

CREATE INDEX device_counter_snapshot_key ON device_counter_snapshot (endpoint_id, object_key, id);

CREATE INDEX device_counter_snapshot_object ON device_counter_snapshot (sync_object_id);

CREATE UNIQUE INDEX device_counter_snapshot_read_key ON device_counter_snapshot (read_id, object_key)
  WHERE read_id IS NOT NULL;

CREATE TABLE observation_device_counter (
  observation_id  INTEGER PRIMARY KEY REFERENCES history_observation(id),
  read_id         INTEGER NOT NULL REFERENCES device_counter_read(id),
  snapshot_id     INTEGER NOT NULL REFERENCES device_counter_snapshot(id),
  sync_object_id  INTEGER NOT NULL REFERENCES sync_object(id),
  object_key      TEXT NOT NULL CHECK (length(object_key) > 0),
  play_ordinal    INTEGER NOT NULL CHECK (play_ordinal >= 0),
  not_before_ms   INTEGER NOT NULL,
  not_after_ms    INTEGER NOT NULL,
  rev             INTEGER NOT NULL,
  CHECK (not_after_ms >= not_before_ms)
) STRICT;

CREATE INDEX observation_device_counter_object ON observation_device_counter (sync_object_id);

CREATE TRIGGER device_counter_read_endpoint_kind
BEFORE INSERT ON device_counter_read
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device counter read requires a device_log endpoint');
END;

CREATE TRIGGER device_counter_snapshot_endpoint_kind
BEFORE INSERT ON device_counter_snapshot
WHEN (SELECT kind FROM history_endpoint WHERE id = NEW.endpoint_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot requires a device_log endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_read
BEFORE INSERT ON device_counter_snapshot
WHEN NEW.read_id IS NOT NULL
  AND (SELECT endpoint_id FROM device_counter_read WHERE id = NEW.read_id) IS NOT NEW.endpoint_id
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must share its read''s endpoint');
END;

CREATE TRIGGER device_counter_snapshot_of_its_object
BEFORE INSERT ON device_counter_snapshot
WHEN NOT EXISTS (
  SELECT 1 FROM sync_object so
  JOIN sync_target st ON st.id = so.target_id
  WHERE so.id = NEW.sync_object_id
    AND so.object_key = NEW.object_key
    AND st.endpoint_id = NEW.endpoint_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter snapshot must match its sync_object, target endpoint, and object_key');
END;

CREATE TRIGGER history_endpoint_device_counter_stays
BEFORE UPDATE OF kind ON history_endpoint
WHEN OLD.kind = 'device_log' AND NEW.kind <> 'device_log'
  AND (EXISTS (SELECT 1 FROM device_counter_read WHERE endpoint_id = OLD.id)
       OR EXISTS (SELECT 1 FROM device_counter_snapshot WHERE endpoint_id = OLD.id))
BEGIN
  SELECT RAISE(ABORT, 'an endpoint with device counter reads or snapshots stays a device_log endpoint');
END;

CREATE TRIGGER observation_device_counter_kind
BEFORE INSERT ON observation_device_counter
WHEN (SELECT kind FROM history_observation WHERE id = NEW.observation_id) IS NOT 'device_log'
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter holds the detail of a device_log observation and of nothing else');
END;

CREATE TRIGGER observation_device_counter_of_its_read
BEFORE INSERT ON observation_device_counter
WHEN NOT EXISTS (
  SELECT 1 FROM device_counter_read r
  JOIN device_counter_snapshot s ON s.id = NEW.snapshot_id
  JOIN history_observation o ON o.id = NEW.observation_id
  JOIN sync_object so ON so.id = NEW.sync_object_id
  JOIN sync_target st ON st.id = so.target_id
  WHERE r.id = NEW.read_id
    AND s.read_id = r.id
    AND s.endpoint_id = r.endpoint_id
    AND s.sync_object_id = NEW.sync_object_id
    AND s.object_key = NEW.object_key
    AND so.object_key = NEW.object_key
    AND st.endpoint_id = r.endpoint_id
    AND o.endpoint_id = r.endpoint_id
    AND o.source_item_id = so.source_item_id
)
BEGIN
  SELECT RAISE(ABORT, 'a device counter observation must match its read, snapshot, sync_object, source_item, endpoint, and object_key');
END;

CREATE TRIGGER device_counter_read_no_update
BEFORE UPDATE ON device_counter_read
BEGIN
  SELECT RAISE(ABORT, 'device_counter_read is immutable: nothing is changed');
END;

CREATE TRIGGER device_counter_read_no_delete
BEFORE DELETE ON device_counter_read
BEGIN
  SELECT RAISE(ABORT, 'device_counter_read is immutable: nothing is deleted');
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

CREATE TRIGGER observation_device_counter_no_update
BEFORE UPDATE ON observation_device_counter
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter is immutable: nothing is changed');
END;

CREATE TRIGGER observation_device_counter_no_delete
BEFORE DELETE ON observation_device_counter
BEGIN
  SELECT RAISE(ABORT, 'observation_device_counter is immutable: nothing is deleted');
END;

CREATE TABLE device_skip_choice (
  id             INTEGER PRIMARY KEY,
  target_id      INTEGER NOT NULL REFERENCES sync_target(id) ON DELETE CASCADE,
  action_pid     BLOB NOT NULL CHECK (length(action_pid) = 16),
  sync_object_id INTEGER NOT NULL REFERENCES sync_object(id),
  signature      TEXT NOT NULL CHECK (length(signature) > 0),
  updated_at_ms  INTEGER NOT NULL,
  rev            INTEGER NOT NULL,
  FOREIGN KEY (sync_object_id, target_id) REFERENCES sync_object (id, target_id),
  UNIQUE (target_id, action_pid)
) STRICT;

CREATE INDEX device_skip_choice_target ON device_skip_choice (target_id, updated_at_ms, action_pid);

CREATE TRIGGER sync_object_ends_once
BEFORE UPDATE ON sync_object
WHEN OLD.ended_at_ms IS NOT NULL
  OR NEW.id IS NOT OLD.id
  OR NEW.target_id IS NOT OLD.target_id
  OR NEW.epoch_id IS NOT OLD.epoch_id
  OR NEW.appearance_id IS NOT OLD.appearance_id
  OR NEW.source_item_id IS NOT OLD.source_item_id
  OR NEW.source_revision_id IS NOT OLD.source_revision_id
  OR NEW.object_key IS NOT OLD.object_key
  OR NEW.projection_key IS NOT OLD.projection_key
  OR NEW.size_bytes IS NOT OLD.size_bytes
  OR NEW.sampled_hash IS NOT OLD.sampled_hash
  OR NEW.file_hash IS NOT OLD.file_hash
  OR NEW.written_at_ms IS NOT OLD.written_at_ms
  OR (NEW.ended_at_ms IS NULL AND NEW.last_observed_at_ms IS OLD.last_observed_at_ms)
  OR (NEW.last_observed_at_ms IS NOT OLD.last_observed_at_ms
      AND (NEW.last_observed_at_ms IS NULL
           OR (OLD.last_observed_at_ms IS NOT NULL
               AND NEW.last_observed_at_ms < OLD.last_observed_at_ms)))
BEGIN
  SELECT RAISE(ABORT, 'a sync_object changes only by ending once or advancing last_observed_at_ms');
END;
