# Schema

Ritornel stores all persistent state in two SQLite databases opened and migrated by `crates/ritornel-store` (and extended by `crates/ritornel-engine`): `library.db` and `server.db`. The authoritative table, index, trigger, and view definitions live in the generated snapshots [`schema/library.sql`](../../schema/library.sql) and [`schema/server.sql`](../../schema/server.sql), produced directly from `crates/ritornel-engine/migrations/library/` and `crates/ritornel-store/migrations/server/` and checked in CI by `schema_snapshot.rs`. Every `server.db` table is also classified in [`schema/tables.toml`](../../schema/tables.toml) and verified against `schema/server.sql` by `scripts/check-schema.py`.

This guide documents the cross-cutting rules behind those schemas: why state is split across two files, which tables are durable versus rebuildable, how immutability and ratings work, and how revisions and migrations are enforced. See [`docs/internals/server.md`](server.md) for SQLite connection pragmas, backups, and write serialization.

## Two-database split

Keeping library state and machine-local server state in separate databases allows a library (`library.db`) to move between machines without carrying host-specific paths, credentials, playback queues, or active jobs.

### `library.db`

Holds everything that belongs to the music library itself:

- **Ownership and bookkeeping:** `schema_migration`, `server`, `library_meta` (singleton row holding `library_id`, `hub_server_id`, `hub_epoch`, and the current `rev`), `library_revision`, `library_command`, `library_setting`.
- **Catalog entities:** `artist`, `artist_credit`, `artist_credit_name`, `recording`, `release_group`, `release`, `track_appearance`, plus `artist_key`, `picture`, `revision_picture`, `picture_folder`, `artist_picture`, and the FTS5 virtual table `search_text`.
- **Sources, evidence, and identity:** `metadata_source`, `library_root`, `source_instance`, `source_item`, `source_item_revision`, `identifier_claim`, `metadata_claim`, `metadata_edit`, `identity_decision`, `assignment`, `identity_exclusion`, `alias_observation`, `audio_asset`, `revision_replay_gain`, and view `asset_location`.
- **Corrections evidence:** `sidecar`, `sidecar_revision`, `evidence_disc`, `evidence_disc_item`, `lookup_response`, `evidence_claim`, `proposal`, `proposal_item`, `proposal_candidate`, `proposal_evidence`, `answer`, `answer_value`, `answer_redirect`, `answer_join`, `answer_dependency`, `answer_rule`, `answer_rule_item` (see [`docs/internals/corrections.md`](corrections.md)).
- **Portable sync:** `sync_target` (including `ejected_at_ms`), `sync_target_identity`, `sync_target_epoch`, `sync_rule`, `sync_object` (including `last_observed_at_ms`), `sync_unmanaged`, `sync_run`, `sync_action`, `device_skip_choice`, `device_log_read`, `device_log_segment`, `device_counter_read`, `device_counter_snapshot` (see ["Portable sync"](#portable-sync)).
- **Listening history and taste:** `listener`, `history_endpoint`, `service_account`, `history_observation`, `observation_listen`, `observation_import`, `observation_import_stream`, `observation_device_log`, `observation_device_counter`, `observation_correction`, `correction_target`, `correction_recording`, `listener_zone_period`, `listener_rating`, `history_ingest_conflict`, `history_cursor`, `history_delivery`, `import_run`, `import_run_event`, `import_run_stream`, `stream_device`, `play_event`, `play_event_observation`, `heard_artist`, `heard_album`, `play_event_artist`, `play_event_album`, and view `play_effective`. A `history_delivery` row records the server that last took the scrobble to be sent (`sent_by_server_id`, set when it is taken to `sending`); today that is always the hub. A row taken before this was kept has a NULL sender and `attempts > 0`, and was sent by the hub `library_meta` names. A `history_endpoint` of kind `player` is one player's, by `player_pid` (unique index `history_endpoint_player`, and the triggers `history_endpoint_player_named` and `history_endpoint_player_stays_named`, which refuse one that names no player).

### `server.db`

Holds everything private to one `ritornel-server` installation across 14 `STRICT` tables (file mode `0600` on Unix), exhaustively classified in [`schema/tables.toml`](../../schema/tables.toml):

- **Identity and access:** `schema_migration` (append-only, guarded by `_no_update` and `_no_delete` triggers), `server_identity` (singleton row holding `server_uuid`, Ed25519 `public_key` and `secret_signing_key`, display name, role, and `library_uuid`), `server_setting`, `session` (holds `secret_token_hash`, `secret_media_token_hash`, `actor_kind`, optional `role`, and `permissions_json`; the local owner credential always authenticates as `owner`, while on a hub a satellite's link session records `peer_server_uuid`, the `peer_public_key` it proved when it joined, and its granted permissions).
- **Hub link:** `hub_link`, on a satellite only: a singleton row with the hub's UUID and pinned public key, its name, the library UUID and hub epoch at joining, the routes to try in order, and the link session's `secret_token` in plain text (see ["Link tokens" in `docs/internals/linking.md`](linking.md#link-tokens)).
- **Local paths and receipts:** `root` (maps logical `library_root.name` values when `kind = 'library'` and folder sync targets when `kind = 'sync'` to absolute filesystem paths on this machine), `command_receipt` (server-local command idempotency receipts, including in-flight eject device sets).
- **Background work:** `job`, `job_item`.
- **Playback, outbox, and external sessions:** `queue_entry`, `playback_session` (a row for each player that has been used), `observation_outbox` (combines open listen staging, at most one open row per player via `observation_outbox_open`, with post-close delivery scheduling and quarantine), `service_session` (stores external service session secrets in `secret_session_key`). The first three name their player in `player_uuid`, which for the server's own is the server's UUID; a queue entry's UUID is unique in its player's queue, and a composite foreign key keeps a session on one of its own player's entries.
- **Transcode cache:** `transcode_entry` indexes completed encodes (`present = 1`) and retains the last exact byte count for up to 65,536 recently evicted keys (`present = 0`). In-flight transcode pins and portable-sync plan previews live in process memory rather than `server.db`. See [the transcode cache](server.md#transcode-cache).

Every column holding a private key, token, or external credential is prefixed `secret_` (`server_identity.secret_signing_key`, `session.secret_token_hash`, `session.secret_media_token_hash`, `hub_link.secret_token`, `service_session.secret_session_key`). Read-only ops table browsing (`ServerStore::ops_table` in `crates/ritornel-store/src/ops.rs`) uses a private ops connection running fixed-template `ORDER BY rowid` queries over explicit `ops_public_columns` (preventing covering-index sort-order leaks) backed by a SQLite `SQLITE_DENY` allowlist compiled from `schema/tables.toml` that blocks all `secret_*` columns, `sqlite_schema`, `PRAGMA`, `ATTACH`, writes, DDL, and non-`count` functions.

## Durable and rebuildable tables

Tables in `library.db` fall into two classes:

| Class | Tables | Rule |
|---|---|---|
| **Durable** | `library_meta`, `server`, `library_revision`, `library_command`, `library_setting`, `metadata_source`, `library_root`, `source_instance`, `source_item` (identity & lifecycle), `source_item_revision`, `sidecar`, `sidecar_revision`, `lookup_response`, `answer`, `answer_value`, `answer_redirect`, `answer_join`, `answer_dependency`, `answer_rule`, `answer_rule_item`, `audio_asset`, `picture`, `revision_picture`, `picture_folder`, `metadata_edit`, `identity_decision`, `assignment`, `identity_exclusion`, `alias_observation`, entity identity & redirect/choice rows in `artist`, `artist_credit`, `artist_credit_name`, `recording`, `release_group`, `release`, `track_appearance`, plus `listener`, `history_endpoint`, `service_account`, `history_observation`, `observation_listen`, `observation_import`, `observation_import_stream`, `observation_correction`, `correction_target`, `correction_recording`, `listener_zone_period`, `listener_rating`, `history_ingest_conflict`, `history_cursor`, `history_delivery`, `import_run`, `import_run_event`, `import_run_stream`, `stream_device` (what a stream played on, which a later reader says again), `sync_target`, `sync_target_identity`, `sync_target_epoch`, `sync_rule`, `sync_object`, `sync_run`, `sync_action`, `device_skip_choice`, `device_log_read`, `device_log_segment`, `observation_device_log`, `device_counter_read`, `device_counter_snapshot`, `observation_device_counter` | Source of truth. Never dropped or recomputed by a rebuild. |
| **Rebuildable** | `revision_replay_gain`, `sync_unmanaged` (replaced by the next inventory), `identifier_claim`, `metadata_claim`, `evidence_disc`, `evidence_disc_item`, `evidence_claim`, `proposal`, `proposal_item`, `proposal_candidate`, `proposal_evidence`, `artist_key` (derived rows; owner-pinned keys carry `decision_id`), `artist_picture` (rebuilt by re-importing its picture folder), `search_text`, `play_event`, `play_event_observation`, `heard_artist`, `heard_album`, `play_event_artist`, `play_event_album`, plus cached display/canonical columns on `artist`, `recording`, `release_group`, `release`, `track_appearance`, `source_item.current_recording_id`, and views `asset_location` and `play_effective` | Derived projections that can be recomputed from durable tables (or re-imported from folders for `artist_picture`) without re-reading audio files or external services. |

A few entity tables mix durable owner choices with cached display columns on the same row: `release_group` keeps durable `presentation` and `preferred_release_id` beside derived `display_*` fields, and `release` keeps durable `chosen_release_group_id` beside derived `release_group_id` and `display_*` fields.

## Portable sync

The state of every player and folder the library is synced to lives in `library.db`, so that it follows the library and one transaction covers a file's baseline and the action that earned it. Folder path bindings on the host live in `server.db`'s `root` (`kind = 'sync'`), while the preview of the next plan and transient non-skip choices live in process memory (`SyncRuntimeState`). Migrations `0012_portable_sync`, `0013_mtp_zune_sync`, and `0014_device_skip_choice` (library) define and extend the library tables. How a plan is made from them is in [`docs/internals/playback.md`](playback.md), "Portable sync", and what is read into the log and counter tables in [`docs/internals/history.md`](history.md), "Device logs" and "Device counters". A run and its actions are written by the hub as it carries them out ([`docs/internals/server.md`](server.md), "Sync runs"). `sync_object.projection_key` is four digests side by side, of the audio, the format, the tags and the picture, so that two keys say what changed.

| Table | Holds |
|---|---|
| `sync_target` | A player or folder from the first time it is seen, with its policy by value (including `log_clock`, `'local'` or `'utc'`, required whenever `endpoint_id` is set, `rules_revision`, and clean-eject timestamp `ejected_at_ms`). Forgetting marks it and never deletes it. |
| `sync_target_identity` | How one transport knows it again: a volume's serial, size and partition, a folder's opaque root ID, or an MTP player's `mtp_serial`, `usb_vid`, and `usb_pid` (`transport = 'mtp'`). |
| `sync_target_epoch` | One lifetime of its storage, with the root ID its marker names. At most one is open. |
| `sync_rule` | What it holds: a saved list query, with a limit of rows beside it. |
| `sync_object` | One lifetime of a file Ritornel wrote and verified, plus `last_observed_at_ms` (updated monotonically while live when a counter read confirms the object is present). Identity and write fields stay immutable and it ends at most once (`sync_object_ends_once`, `sync_object_no_delete`), so a key's past holders stay known. |
| `device_skip_choice` | Persistent `skip` conflict choice unique on `(target_id, action_uuid)` with a composite foreign key `(sync_object_id, target_id)` and observed file `signature`, following the library across machines and invalidated automatically if the file's signature changes or its `sync_object` ends. |
| `sync_unmanaged` | Files on the device that Ritornel did not write, from the last inventory, keyed by `(target_id, object_key)` with a `display_path` for presentation. |
| `sync_run` | One run. At most one is open for a target (`sync_run_open`). `expected_marker` is recorded before the marker is written; `last_step` records how far it progressed; `'not_started'` marks preflight refusals without replacing `lastSync`. |
| `sync_action` | One frozen action. A row cannot be `issued` or `done` without what it may destroy (`expect_old_*`), what it must leave (`expect_new_*`, omitted for `remove` and zero-byte `retag`), and an `object_key` (a path or persistent key, or `pending:<action_id>` while a device-assigned write is in flight, overwritten with the assigned key on completion; pre-run matching-size keys to exclude from content recovery live in `detail_json`). Counter-based replaces (and retry adds after an interrupted delete-first replace) also record `carry_play_count` and `carry_rating` before `put` so crash recovery preserves the carried baseline. |
| `device_log_read`, `device_log_segment` | Each read of a play log with its raw clock reading (`device_clock_ms`, `host_clock_ms`), `host_zone`, and the bytes it added, verbatim. Both are immutable; clock agreement is derived rather than frozen on the read. |
| `observation_device_log` | The detail of a `history_observation` of kind `device_log`: one line, the read that brought it, and the `sync_object` lifetime matched at ingest. |
| `device_counter_read`, `device_counter_snapshot` | Each usage-counter read on a counter-based player (`device_log` endpoint) and the immutable verbatim `(play_count, rating)` snapshots for live managed objects (`kind = 'written'` when Ritornel writes or replaces an object, `kind = 'read'` when a reconnect observes a changed counter or rating). |
| `observation_device_counter` | The detail of a `history_observation` of kind `device_log` from a counter-based player: one play-count delta (`play_ordinal`, zero-based from the prior count), its `[not_before_ms, not_after_ms]` observation window, its read, snapshot, and matching `sync_object` lifetime. Immutable. |

`revision_replay_gain` is the ReplayGain of one `source_item_revision`. A revision is immutable, so what is read of it is a row beside it: no row is a revision not yet read, and a row of `NULL`s is one read and found to have none.

## Immutability and append-only tables

SQLite `BEFORE UPDATE` and `BEFORE DELETE` triggers enforce append-only history and identity invariants inside the database itself:

- **`source_item_revision`** (`source_item_revision_no_update`, `source_item_revision_no_delete`) — Raw file/source snapshots are immutable once stored; re-reading a changed item inserts a new `revision_no`.
- **`sidecar_revision`** (`sidecar_revision_no_update`, `sidecar_revision_no_delete`, `sidecar_revision_no_replace`) — The bytes of a rip log, CUE sheet or checksum report as a scan read them are immutable once stored.
- **`lookup_response`** (`lookup_response_no_update`, `lookup_response_no_delete`, `lookup_response_no_replace`) — A catalogue's reply is kept as it came and never changed.
- **`answer`** (`answer_no_update`, `answer_no_delete`, `answer_no_replace`) and **`answer_value`** (`answer_value_withdrawn_once`, `answer_value_no_delete`, `answer_value_no_replace`) and **`answer_redirect`**, **`answer_join`**, **`answer_dependency`** and **`answer_rule_item`** (each `_no_update`, `_no_delete`, `_no_replace`), and **`answer_rule`** (`answer_rule_withdrawn_once`, `answer_rule_written_in_force`, `answer_rule_no_delete`, `answer_rule_no_replace`) — The ledger of answers is append-only; a value changes only by being withdrawn, once, by the undo of the answer that wrote it.
- **`assignment`** (`assignment_no_rebind`, `assignment_no_delete`) — Insert-only binding from a `source_item` to a `recording` (and optional `track_appearance`). Only `superseded_at_ms` and `superseded_by_id` may transition from `NULL` once when a new row replaces it. Partial unique index `assignment_current` guarantees at most one active assignment per `source_item_id`, and a composite foreign key `(appearance_id, recording_id)` ensures an assignment's appearance belongs to its recording.
- **`identity_decision`** (`identity_decision_no_update`, `identity_decision_no_delete`) — Immutable audit log of every `bind`, `unbind`, `merge`, and `unmerge` decision, with method, versions, score, evidence JSON, and actor.
- **`history_observation` and its detail tables** (`observation_listen`, `observation_import`, `observation_import_stream`, `observation_device_log`, `observation_device_counter`, `observation_correction`, `correction_target`, `correction_recording`) — Every table has `no_update` and `no_delete` triggers, plus `BEFORE INSERT` triggers confirming the parent `history_observation.kind` matches the detail table (`listen`, `import` for both import tables, `device_log` for both device-log and device-counter tables, `correction`) and `correction_recording` matches `verb = 'set_recording'`. History rows are never edited; corrections append a new observation or revoke a prior correction.
- **Import runs** (`import_run`, `import_run_stream`, `import_run_event`) — A run and the streams it held never change; its ledger only grows, and its newest row says whether it is in force ("Spotify streams" in `docs/internals/history.md`).
- **`sync_object`** (`sync_object_ends_once`, `sync_object_no_delete`), **device logs** (`device_log_read`, `device_log_segment`), and **device counters** (`device_counter_read`, `device_counter_snapshot`, each `_no_update` and `_no_delete`) — What was written to a device, and what was read from it, stay as they were recorded ("Portable sync").
- **Entity redirects** — `artist`, `recording`, `release`, and `track_appearance` support reversible merges via `redirect_to_id` and cached `canonical_id`, checked by `CHECK ((redirect_to_id IS NULL) = (canonical_id = id))`. Durable references store the row originally named and resolve through `canonical_id` on read, so undoing a merge restores original ownership.

Every SQLite connection enables `PRAGMA recursive_triggers = ON`, so `INSERT OR REPLACE` and `UPDATE OR REPLACE` fire `BEFORE DELETE` triggers on any row replaced in place at runtime. As a second line of defense, `sidecar_revision`, `lookup_response`, and the answer tables also carry a `_no_replace` trigger, and the test `no_statement_replaces_a_row_of_a_table_that_keeps_its_rows` (`history_store/tests.rs`) fails on any `REPLACE INTO` or `UPDATE OR REPLACE` targeting a table with a `_no_delete` trigger and no `_no_replace` trigger.

## Attribution

`library_revision` records the client each write was made for: the session's public ID (`client_session_pid`, an ID in the handling server's `server.db`) and its `subject_kind` (`client_kind`), both `NULL` for the server's own work. Tables that record who said a row repeat the two on the row, as `WriteRequest::actor` gives them:

| Table | `actor_kind` |
| --- | --- |
| `metadata_edit`, `identity_exclusion` | `person`, `agent`, `server` |
| `listener_rating` | `person`, `agent`, `server` (or `NULL` for external service loves) |
| `identity_decision` | `resolver`, `person`, `agent`, `server` |
| `answer` | `person`, `agent`, `server`, `rule` |

- **`server` is a linked server.** It is the kind of a satellite's link session, so what a satellite's clients say at the hub is attributed to the satellite ("Local credentials, sessions, and tokens" in `docs/internals/linking.md`). Migration `0010_actor_attribution` added it, and left rows written before it as they were.
- **Session alone.** `observation_correction.actor_session_pid` and `import_run.session_pid` hold only the session. Its kind is the `client_kind` of the `library_revision` their `rev` names. `observation_listen.actor_session_pid` is the session, at the server that played it, that queued the track.
- **No client.** A write with no client that records an actor is a person's, with no session.

## Zone revision

`listener.zones_rev` is the library revision that last set the listener's zones, 0 until one does. Clearing the zones is a set too and leaves no `listener_zone_period` row, so the revision is kept on the listener. `0010_actor_attribution` filled it with the newest `rev` of each listener's periods. `history.setZones` compares it with `expectedRevision` ("Local dates and zone periods" in `docs/internals/history.md`).

## Ratings and loves

Listener ratings and service-reported loves live in `listener_rating`, enforced as append-only by `listener_rating_no_update` and `listener_rating_no_delete`:

- **Two distinct kinds.** `kind` is `'rating'` or `'love'`. A love is never converted into stars, and stars are never converted into a love.
- **Scale and clearing.** Ratings use integers `0..=100` (`MAX_RATING = 100` in `ritornel-contract`), ten per half star. Clearing a rating or un-loving a track inserts a new row with `cleared = 1` and `value = NULL` (`CHECK ((kind = 'rating' AND cleared = 0) = (value IS NOT NULL))`).
- **Subject and source.** Ratings entered in Ritornel set `recording_id` and `actor_kind` (`endpoint_id` and `source_item_id` are `NULL`). Loves imported from an external service (such as Last.fm) set `endpoint_id` and `source_item_id` (`recording_id` and `actor_kind` are `NULL`) and reach recordings through the source item's current `assignment`.
- **Reading current state (`ritornel-engine/src/ratings.rs`).** Rows are folded in `id` order per canonical recording (`recording.canonical_id`). The newest local `'rating'` row across a canonical recording (including any recordings merged into it) wins; `cleared = 1` clears the stars. A recording is `loved` if at least one `(source, subject)` pair's newest `'love'` row has `cleared = 0`. Because each row stores the originally named `recording_id`, undoing a recording merge restores each recording's own rating history.

## Revision stamping and migrations

- **Every library table carries `rev INTEGER NOT NULL`.** Each write transaction in `LibraryStore` increments `library_meta.rev`, inserts a `library_revision` row, and stamps every inserted or updated row with that revision. `schema_snapshot::every_library_table_carries_the_revision_it_last_changed_at` enforces this in CI with exactly two exemptions: `schema_migration` (maintained by the migration runner outside library revisions) and `search_text` (an FTS5 virtual table and its SQLite shadow tables).
- **Strict typing and public IDs.** Every regular table is declared `STRICT`. External public IDs are 16-byte `BLOB`s (`CHECK (length(...) = 16)`), generated as UUIDv7 except `play_event.public_id`, which is deterministically derived from its earliest observation so rebuilds preserve stable play IDs. Internal joins use `INTEGER PRIMARY KEY` rowids that never leave the server.
- **Immutable checksummed migrations.** Migrations under `crates/ritornel-engine/migrations/library/` and `crates/ritornel-store/migrations/server/` are embedded into the binary and recorded in `schema_migration` with their SHA-256 checksum. Editing a shipped migration causes startup and `schema_snapshot` tests to fail. A changed `CHECK` is a table made again: `0010_actor_attribution` copies each table aside, drops it and makes it under its own name, since renaming onto a name that another table's trigger reads is refused while that table is gone. Schema changes add a new numbered migration and regenerate `schema/library.sql` and `schema/server.sql` with `mise run schema`.
- **Closed states and open vocabularies.** A closed state machine or fixed policy choice, such as `sync_action.state`, `sync_run.outcome`, or `sync_target.log_clock`, lists its values in `CHECK (... IN (...))`. A vocabulary that grows, such as a codec (`transcode_entry.codec`), a transport (`sync_target_identity.transport`), a kind (`sync_target.kind`, `sync_action.kind`) or a purpose (`sync_target.folder_purpose`), checks only that its text is not empty. Rust and the contract hold the known values: code validates a value before it writes one, and expects to read one it does not know, since an earlier version can open a database that holds a later value. A `CHECK` may still name a value to say what its rows must hold, as `sync_target` does for `'player'`.

## Decisions

- **Authoritative schema snapshots in `schema/*.sql`.** Checking the exact `sqlite_schema` output of running all migrations from scratch keeps a readable single-file reference in Git while guaranteeing it never drifts from the migration files.
- **History and external loves bind to `source_item`, not `recording`.** Binding durable external records to `source_item_id` ensures that fixing a file's identity or re-matching scrobbles rebinds history and loves automatically on rebuild without mutating historical rows.
- **Triggers guard the record at the database layer.** Enforcing immutability on `source_item_revision`, `assignment`, `identity_decision`, `history_observation`, and `listener_rating` inside SQLite prevents accidental in-place updates from any code path or future migration.
- **Open vocabularies are validated in Rust.** A `CHECK` cannot be changed in place, so a listed vocabulary would make every new value a rebuild of its table. A check for non-empty text takes a new codec or transport with no migration.

## Later

The current schema already carries columns and tables reserved for planned capabilities whose engine or RPC surfaces are not yet complete:

- `library_meta.hub_epoch` (alongside the already-enforced `hub_server_id` write guard) prepares for transferring hub ownership across servers.
- `library_root.kind = 'cache'`, `manage_tags`, and `manage_layout` prepare for synced caches and opt-in file management (today every root is `'master'` and read-only).
- `observation_correction`, `correction_target`, and `correction_recording` define the durable correction schema (including `set_recording`), awaiting interactive correction commands and UI.
