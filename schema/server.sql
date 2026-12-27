-- server.db: the schema after every migration, as SQLite keeps it.
-- Generated from crates/ritornel-store/migrations. Do not edit it: change the
-- schema with a new migration, then run `mise run schema`.
--
-- Migrations, each with the SHA-256 recorded when it is applied. A checksum
-- that changes here means a migration that has shipped was edited.
--   0001_initial  53e3c3c9ff63344087fbf7b005326110661c290d26aac6bd5fb82335f4b2a96b
--   0002_server_typed_columns  997f433c9e65f62f4d9334bf6cb106d9cbce3d6568bc77112c353197adb4b242
--   0003_picture_cache  8858a0579759194ecc6fecabd26fc7c537641a4bb47a2e5cada925d073618998
--   0004_provider_state  2e0176e6efcdf14125432a75acb0bc5ee2999c54a9b7897efe3549a70f853dec

CREATE TABLE schema_migration (
  version       INTEGER PRIMARY KEY,
  name          TEXT NOT NULL,
  checksum      BLOB NOT NULL CHECK (length(checksum) = 32),
  applied_at_ms INTEGER NOT NULL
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

CREATE TABLE server_identity (
  id                 INTEGER PRIMARY KEY CHECK (id = 1),
  server_uuid        BLOB NOT NULL CHECK (length(server_uuid) = 16),
  secret_signing_key BLOB NOT NULL CHECK (length(secret_signing_key) = 32),
  public_key         BLOB NOT NULL CHECK (length(public_key) = 32),
  name               TEXT NOT NULL,
  role               TEXT NOT NULL DEFAULT 'unassigned'
                     CHECK (role IN ('unassigned', 'hub', 'satellite')),
  library_uuid       BLOB CHECK (library_uuid IS NULL OR length(library_uuid) = 16),
  created_at_ms      INTEGER NOT NULL
) STRICT;

CREATE TABLE server_setting (
  id         INTEGER PRIMARY KEY,
  key        TEXT NOT NULL UNIQUE,
  value_json TEXT NOT NULL
) STRICT;

CREATE TABLE session (
  id                      INTEGER PRIMARY KEY,
  public_uuid             BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  actor_kind              TEXT NOT NULL CHECK (actor_kind IN ('person', 'agent', 'server')),
  label                   TEXT NOT NULL,
  is_local_owner          INTEGER NOT NULL DEFAULT 0 CHECK (is_local_owner IN (0, 1)),
  role                    TEXT CHECK (
    role IS NULL OR role IN ('owner', 'personal', 'satellite', 'guest', 'monitor')
  ),
  permissions_json        TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(permissions_json)),
  secret_token_hash       BLOB NOT NULL UNIQUE CHECK (length(secret_token_hash) = 32),
  secret_media_token_hash BLOB UNIQUE CHECK (
    secret_media_token_hash IS NULL OR length(secret_media_token_hash) = 32
  ),
  listener_uuid           BLOB CHECK (listener_uuid IS NULL OR length(listener_uuid) = 16),
  peer_server_uuid        BLOB CHECK (peer_server_uuid IS NULL OR length(peer_server_uuid) = 16),
  peer_public_key         BLOB CHECK (peer_public_key IS NULL OR length(peer_public_key) = 32),
  created_at_ms           INTEGER NOT NULL,
  revoked_at_ms           INTEGER, peer_has_player INTEGER NOT NULL DEFAULT 0
  CHECK (peer_has_player IN (0, 1)),
  CHECK ((peer_server_uuid IS NULL) = (peer_public_key IS NULL)),
  CHECK (is_local_owner = 0 OR (actor_kind = 'person' AND peer_server_uuid IS NULL))
) STRICT;

CREATE UNIQUE INDEX session_local_owner_active
  ON session (is_local_owner)
  WHERE is_local_owner = 1 AND revoked_at_ms IS NULL;

CREATE INDEX session_peer_active
  ON session (peer_server_uuid)
  WHERE peer_server_uuid IS NOT NULL AND revoked_at_ms IS NULL;

CREATE TABLE service_session (
  id                   INTEGER PRIMARY KEY,
  service              TEXT NOT NULL UNIQUE CHECK (service IN ('lastfm')),
  service_account_uuid BLOB NOT NULL CHECK (length(service_account_uuid) = 16),
  account_name         TEXT NOT NULL,
  secret_session_key   TEXT NOT NULL,
  subscriber           INTEGER NOT NULL DEFAULT 0 CHECK (subscriber IN (0, 1)),
  signed_in_at_ms      INTEGER NOT NULL,
  scrobble_from_ms     INTEGER,
  sign_in_again        INTEGER NOT NULL DEFAULT 0 CHECK (sign_in_again IN (0, 1))
, scrobbling_place_json TEXT
  CHECK (scrobbling_place_json IS NULL OR json_valid(scrobbling_place_json)), refused_at_ms INTEGER) STRICT;

CREATE TABLE hub_link (
  id              INTEGER PRIMARY KEY CHECK (id = 1),
  hub_server_uuid BLOB NOT NULL CHECK (length(hub_server_uuid) = 16),
  hub_public_key  BLOB NOT NULL CHECK (length(hub_public_key) = 32),
  hub_name        TEXT NOT NULL,
  library_uuid    BLOB NOT NULL CHECK (length(library_uuid) = 16),
  hub_epoch       INTEGER NOT NULL,
  routes_json     TEXT NOT NULL CHECK (json_valid(routes_json)),
  secret_token    TEXT NOT NULL,
  linked_at_ms    INTEGER NOT NULL
) STRICT;

CREATE TABLE root (
  id            INTEGER PRIMARY KEY,
  kind          TEXT NOT NULL DEFAULT 'library' CHECK (kind IN ('library', 'sync')),
  name          TEXT,
  root_uuid     BLOB CHECK (root_uuid IS NULL OR length(root_uuid) = 16),
  abs_path      TEXT NOT NULL,
  created_at_ms INTEGER NOT NULL,
  updated_at_ms INTEGER NOT NULL,
  CHECK (
    (kind = 'library' AND name IS NOT NULL AND length(name) > 0 AND root_uuid IS NULL)
    OR (kind = 'sync' AND root_uuid IS NOT NULL AND name IS NULL AND length(abs_path) > 0)
  )
) STRICT;

CREATE UNIQUE INDEX root_library_name ON root (name) WHERE kind = 'library';

CREATE UNIQUE INDEX root_sync_uuid ON root (root_uuid) WHERE kind = 'sync';

CREATE UNIQUE INDEX root_sync_path ON root (abs_path) WHERE kind = 'sync';

CREATE TABLE command_receipt (
  id                  INTEGER PRIMARY KEY,
  command_uuid        BLOB NOT NULL UNIQUE CHECK (length(command_uuid) = 16),
  request_fingerprint BLOB NOT NULL,
  method              TEXT NOT NULL,
  result_json         TEXT NOT NULL,
  created_at_ms       INTEGER NOT NULL
, retained INTEGER NOT NULL DEFAULT 0
  CHECK (retained IN (0, 1)), job_id INTEGER REFERENCES job(id) ON DELETE SET NULL, player_uuid BLOB
  CHECK (player_uuid IS NULL OR length(player_uuid) = 16), pending_move_json TEXT
  CHECK (pending_move_json IS NULL OR json_valid(pending_move_json))) STRICT;

CREATE INDEX command_receipt_created ON command_receipt (created_at_ms);

CREATE TABLE job (
  id                     INTEGER PRIMARY KEY,
  public_uuid            BLOB NOT NULL UNIQUE CHECK (length(public_uuid) = 16),
  kind                   TEXT NOT NULL,
  dedupe_key             TEXT,
  target_kind            TEXT,
  target_uuid            BLOB CHECK (target_uuid IS NULL OR length(target_uuid) = 16),
  params_json            TEXT NOT NULL,
  state                  TEXT NOT NULL DEFAULT 'queued'
                         CHECK (state IN ('queued', 'running', 'canceling', 'succeeded', 'failed', 'canceled')),
  claimed_boot_uuid      BLOB CHECK (claimed_boot_uuid IS NULL OR length(claimed_boot_uuid) = 16),
  heartbeat_at_ms        INTEGER,
  step                   INTEGER NOT NULL DEFAULT 0,
  checkpoint_json        TEXT,
  cancel_requested_at_ms INTEGER,
  done                   INTEGER NOT NULL DEFAULT 0,
  total                  INTEGER,
  bytes                  INTEGER NOT NULL DEFAULT 0,
  failed_count           INTEGER NOT NULL DEFAULT 0,
  skipped_count          INTEGER NOT NULL DEFAULT 0,
  current_label          TEXT,
  error                  TEXT,
  created_by_session_id  INTEGER REFERENCES session(id),
  created_at_ms          INTEGER NOT NULL,
  started_at_ms          INTEGER,
  finished_at_ms         INTEGER
) STRICT;

CREATE UNIQUE INDEX job_active_dedupe
  ON job (kind, dedupe_key)
  WHERE dedupe_key IS NOT NULL AND state IN ('queued', 'running', 'canceling');

CREATE INDEX job_state_id ON job (state, id);

CREATE TABLE job_item (
  id          INTEGER PRIMARY KEY,
  job_id      INTEGER NOT NULL REFERENCES job(id) ON DELETE CASCADE,
  item_ref    TEXT NOT NULL,
  state       TEXT NOT NULL CHECK (state IN ('succeeded', 'failed', 'skipped')),
  detail_json TEXT
) STRICT;

CREATE INDEX job_item_job ON job_item (job_id);

CREATE TABLE observation_outbox (
  id                       INTEGER PRIMARY KEY,
  observation_uuid         BLOB NOT NULL UNIQUE CHECK (length(observation_uuid) = 16),
  queue_entry_uuid         BLOB CHECK (queue_entry_uuid IS NULL OR length(queue_entry_uuid) = 16),
  listener_uuid            BLOB NOT NULL CHECK (length(listener_uuid) = 16),
  actor_session_id         INTEGER REFERENCES session(id),
  played_on_server_uuid    BLOB NOT NULL CHECK (length(played_on_server_uuid) = 16),
  player_uuid              BLOB NOT NULL CHECK (length(player_uuid) = 16),
  track_uuid               BLOB NOT NULL CHECK (length(track_uuid) = 16),
  audio_asset_uuid         BLOB NOT NULL CHECK (length(audio_asset_uuid) = 16),
  copy_kind                TEXT NOT NULL
                           CHECK (copy_kind IN ('master', 'derived', 'stream_master', 'stream_transcode')),
  output_name              TEXT,
  platform                 TEXT CHECK (
    platform IS NULL OR platform IN ('ios', 'android', 'mac', 'windows', 'linux', 'other')
  ),
  hardware_kind            TEXT CHECK (
    hardware_kind IS NULL OR hardware_kind IN (
      'computer', 'phone', 'tablet', 'watch', 'speaker', 'tv', 'car', 'console', 'group', 'other', 'headphones'
    )
  ),
  via                      TEXT CHECK (
    via IS NULL OR via IN (
      'app', 'web', 'cast', 'connect', 'airplay', 'upnp', 'other', 'local', 'usb', 'bluetooth', 'carplay'
    )
  ),
  source_item_uuid         BLOB NOT NULL CHECK (length(source_item_uuid) = 16),
  source_revision_number   INTEGER NOT NULL CHECK (source_revision_number > 0),
  started_at_ms            INTEGER NOT NULL,
  zone_name                TEXT,
  started_mono_ms          INTEGER NOT NULL,
  boot_uuid                BLOB NOT NULL CHECK (length(boot_uuid) = 16),
  start_reason             TEXT NOT NULL
                           CHECK (start_reason IN ('user_pick', 'auto_advance', 'repeat', 'resume')),
  continues_observation_uuid BLOB CHECK (
    continues_observation_uuid IS NULL OR length(continues_observation_uuid) = 16
  ),
  start_position_ms        INTEGER NOT NULL CHECK (start_position_ms >= 0),
  track_duration_ms        INTEGER NOT NULL CHECK (track_duration_ms >= 0),
  played_ms                INTEGER NOT NULL DEFAULT 0 CHECK (played_ms >= 0),
  heard_ranges_json        TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(heard_ranges_json)),
  heard_ranges_approximate INTEGER NOT NULL DEFAULT 0 CHECK (heard_ranges_approximate IN (0, 1)),
  max_position_ms          INTEGER NOT NULL DEFAULT 0 CHECK (max_position_ms >= 0),
  seek_count               INTEGER NOT NULL DEFAULT 0 CHECK (seek_count >= 0),
  pause_count              INTEGER NOT NULL DEFAULT 0 CHECK (pause_count >= 0),
  context_kind             TEXT NOT NULL
                           CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_uuid             BLOB CHECK (context_uuid IS NULL OR length(context_uuid) = 16),
  shuffle                  INTEGER NOT NULL CHECK (shuffle IN (0, 1)),
  checkpoint_position_ms   INTEGER NOT NULL CHECK (checkpoint_position_ms >= 0),
  checkpoint_at_ms         INTEGER NOT NULL,
  checkpoint_mono_ms       INTEGER,
  end_position_ms          INTEGER CHECK (end_position_ms IS NULL OR end_position_ms >= 0),
  end_reason               TEXT CHECK (
    end_reason IS NULL OR end_reason IN (
      'finished', 'next', 'previous', 'jump', 'replaced', 'removed',
      'stopped', 'error', 'output_lost', 'shutdown', 'crash'
    )
  ),
  ended_at_ms              INTEGER,
  ended_mono_ms            INTEGER,
  attempts                 INTEGER NOT NULL DEFAULT 0 CHECK (attempts >= 0),
  next_attempt_at_ms       INTEGER,
  last_error               TEXT,
  queued_at_ms             INTEGER, target_library_uuid BLOB
  CHECK (target_library_uuid IS NULL OR length(target_library_uuid) = 16), quarantined_at_ms INTEGER, handoff_mono_ms INTEGER, resume_cleared INTEGER NOT NULL DEFAULT 0
  CHECK (resume_cleared IN (0, 1)),
  CHECK (context_uuid IS NULL OR context_kind IN ('album', 'artist')),
  CHECK ((ended_at_ms IS NULL) = (end_reason IS NULL)),
  CHECK ((ended_at_ms IS NULL) = (end_position_ms IS NULL)),
  CHECK (ended_at_ms IS NOT NULL OR ended_mono_ms IS NULL),
  CHECK ((ended_at_ms IS NULL) = (next_attempt_at_ms IS NULL)),
  CHECK ((ended_at_ms IS NULL) = (queued_at_ms IS NULL))
) STRICT;

CREATE UNIQUE INDEX observation_outbox_open
  ON observation_outbox (player_uuid)
  WHERE ended_at_ms IS NULL;

CREATE TABLE queue_entry (
  id                  INTEGER PRIMARY KEY,
  player_uuid         BLOB NOT NULL CHECK (length(player_uuid) = 16),
  public_uuid         BLOB NOT NULL CHECK (length(public_uuid) = 16),
  track_uuid          BLOB NOT NULL CHECK (length(track_uuid) = 16),
  position            INTEGER NOT NULL,
  shuffle_position    INTEGER,
  context_kind        TEXT NOT NULL
                      CHECK (context_kind IN ('manual', 'album', 'artist', 'playlist', 'query', 'agent')),
  context_uuid        BLOB CHECK (context_uuid IS NULL OR length(context_uuid) = 16),
  added_by_session_id INTEGER REFERENCES session(id),
  failed_reason       TEXT,
  added_at_ms         INTEGER NOT NULL,
  CHECK (context_uuid IS NULL OR context_kind IN ('album', 'artist')),
  UNIQUE (player_uuid, public_uuid),
  UNIQUE (player_uuid, id)
) STRICT;

CREATE INDEX queue_entry_player ON queue_entry (player_uuid, position);

CREATE TABLE playback_session (
  id                 INTEGER PRIMARY KEY,
  player_uuid        BLOB NOT NULL UNIQUE CHECK (length(player_uuid) = 16),
  queue_revision     INTEGER NOT NULL DEFAULT 0,
  state_revision     INTEGER NOT NULL DEFAULT 0,
  current_entry_id   INTEGER,
  position_ms        INTEGER NOT NULL DEFAULT 0,
  resume_observation_uuid BLOB CHECK (resume_observation_uuid IS NULL OR length(resume_observation_uuid) = 16),
  volume             REAL NOT NULL DEFAULT 1.0 CHECK (volume BETWEEN 0 AND 1),
  muted              INTEGER NOT NULL DEFAULT 0 CHECK (muted IN (0, 1)),
  shuffle            INTEGER NOT NULL DEFAULT 0 CHECK (shuffle IN (0, 1)),
  repeat             TEXT NOT NULL DEFAULT 'off' CHECK (repeat IN ('off', 'all', 'one')),
  listener_uuid      BLOB CHECK (listener_uuid IS NULL OR length(listener_uuid) = 16),
  updated_at_ms      INTEGER NOT NULL,
  FOREIGN KEY (player_uuid, current_entry_id) REFERENCES queue_entry (player_uuid, id)
) STRICT;

CREATE TABLE transcode_entry (
  id              INTEGER PRIMARY KEY,
  cache_key       TEXT NOT NULL UNIQUE
                  CHECK (length(cache_key) = 64 AND cache_key NOT GLOB '*[^0-9a-f]*'),
  present         INTEGER NOT NULL DEFAULT 1 CHECK (present IN (0, 1)),
  codec           TEXT CHECK (codec IS NULL OR length(codec) > 0),
  size_bytes      INTEGER NOT NULL CHECK (size_bytes > 0),
  file_hash       BLOB CHECK (file_hash IS NULL OR length(file_hash) = 32),
  sampled_hash    BLOB CHECK (sampled_hash IS NULL OR length(sampled_hash) = 32),
  created_at_ms   INTEGER,
  last_used_at_ms INTEGER NOT NULL,
  CHECK (
    (present = 1 AND codec IS NOT NULL AND file_hash IS NOT NULL
      AND sampled_hash IS NOT NULL AND created_at_ms IS NOT NULL)
    OR (present = 0 AND codec IS NULL AND file_hash IS NULL
      AND sampled_hash IS NULL AND created_at_ms IS NULL)
  )
) STRICT;

CREATE INDEX transcode_entry_lru ON transcode_entry (last_used_at_ms, id) WHERE present = 1;

CREATE INDEX transcode_entry_hint_lru ON transcode_entry (last_used_at_ms, id) WHERE present = 0;

CREATE INDEX observation_outbox_due
  ON observation_outbox (next_attempt_at_ms, id)
  WHERE next_attempt_at_ms IS NOT NULL AND quarantined_at_ms IS NULL;

CREATE INDEX command_receipt_retained
  ON command_receipt (method, player_uuid)
  WHERE retained = 1;

CREATE INDEX command_receipt_pending_move
  ON command_receipt (command_uuid)
  WHERE pending_move_json IS NOT NULL;

CREATE TABLE picture_cache (
  content_hash     BLOB PRIMARY KEY CHECK (length(content_hash) = 32),   -- as in `image.content_hash`
  pixel_hash       BLOB NOT NULL CHECK (length(pixel_hash) = 32),   -- of its size and its pixels as they are shown, so that one picture from two sources is known
  mime_type        TEXT NOT NULL CHECK (length(mime_type) > 0),
  width            INTEGER NOT NULL CHECK (width > 0),
  height           INTEGER NOT NULL CHECK (height > 0),
  size_bytes       INTEGER NOT NULL CHECK (size_bytes > 0),
  created_at_ms    INTEGER NOT NULL,
  last_used_at_ms  INTEGER NOT NULL
) STRICT;

CREATE INDEX picture_cache_lru ON picture_cache (last_used_at_ms, content_hash);

CREATE TABLE provider_pause (
  provider TEXT PRIMARY KEY CHECK (length(provider) > 0)
) STRICT;

CREATE TABLE provider_wait (
  bucket TEXT NOT NULL CHECK (length(bucket) > 0),
  cause TEXT NOT NULL CHECK (cause IN ('provider', 'search', 'hub')),
  until_ms INTEGER NOT NULL,
  PRIMARY KEY (bucket, cause)
) STRICT;

CREATE TABLE provider_attempt (
  subject TEXT NOT NULL CHECK (length(subject) > 0),
  provider TEXT NOT NULL CHECK (length(provider) > 0),
  operation TEXT NOT NULL CHECK (length(operation) > 0),
  input_version BLOB NOT NULL CHECK (length(input_version) > 0),
  failed_at_ms INTEGER NOT NULL,
  failure TEXT NOT NULL CHECK (length(failure) > 0),
  retry_at_ms INTEGER NOT NULL CHECK (retry_at_ms >= failed_at_ms),
  PRIMARY KEY (subject, provider, operation, input_version)
) STRICT;
