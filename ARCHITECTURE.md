# Ritornel Architecture

Ritornel is a local-first music player built around a single server binary (`ritornel-server`) and thin clients. A running `ritornel-server` owns live databases, audio playback, and listening history; every client—the GPUI desktop app, `ritornelctl`, embedded hosts, and remote clients—talks to it over one wire contract.

## Shape

```text
local / embedded clients                hub (ritornel-server)
desktop app (GPUI) ──┐                   ├── library.db  (catalog, evidence, history, sync)
ritornelctl        ──┼─ loopback WS/HTTP ┼── server.db   (identity, sessions, playback, jobs, outbox)
embedded host (iOS) ─┘  (or in-memory)   └── audio output, media session, external renderers, portable sync (optional)
                                         ▲
remote clients ── private-network TLS ───┤  (JSON-RPC over WS + HTTP media/art/stream; ticket/media tokens)
                                         │
satellites (ritornel-server) ────────────┘  (pinned Ed25519 TLS: forwarded library RPCs, presence socket,
  ├── server.db  (identity, hub_link,        pulled masters/covers, link.observation listen delivery)
  │               playback, jobs, outbox)
  ├── cache/     (pulled masters, covers, audio-index.json)
  └── local audio output & media session (optional)
```

Every client uses the same JSON-RPC and HTTP contract (`ritornel-contract`). The desktop app connects to an existing local server or launches a bundled `ritornel-server` as a separate process; an embedded host (such as an `aarch64-apple-ios` app) connects over in-memory channels (`Server::connect_in_memory`) through the same dispatcher, permissions, and session bounds. No client has an in-process shortcut into the storage layer or engine.

A **hub** is the single `ritornel-server` allowed to write a `library.db` (enforced by `library_meta.hub_server_id`). A **satellite** is a `ritornel-server` with no `library.db` of its own: it holds its own `server.db`, local player, queue, and listen outbox, forwards library calls to its hub over Ed25519-pinned TLS 1.3 (RFC 7250 raw public keys), maintains a presence socket for remote player control and diagnostics, caches pulled masters and track summaries locally, and delivers closed listens via `link.observation`. Remote clients connect over `private:<port>` with the same pinned TLS transport, using single-use WebSocket tickets (`POST /v1/ticket`) and session-scoped media tokens (`GET /v1/images/…`).

`ritornel-server` supports trimmed feature profiles:

- **Headless Linux hub** (`--no-default-features --features artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats`): no audio output, media session, Last.fm, UPnP/DLNA discovery, or system library beyond libc.
- **Headless Linux player** (`--no-default-features --features audio-output`): ALSA playback without media session, Last.fm, portable sync, transcode, or extra image formats.
- **Embedded iOS player** (`aarch64-apple-ios`, `--no-default-features --features audio-output`): Core Audio playback and in-memory client transport without portable sync, transcode, UPnP, or extra image formats.

## Workspace and dependency direction

The main Cargo workspace (`Cargo.toml`) holds 27 shipped library crates, 2 shipped binaries (`ritornel-server`, `ritornelctl`), 1 unshipped offline tool (`ritornel-diff`), and 3 unshipped test helpers (`ritornel-conformance-server`, `ritornel-playback-alloc-test`, `workspace-hack`). The desktop app (`apps/desktop`) is an excluded Cargo workspace of 3 members (`ritornel-desktop-gpui`, `ritornel-ui`, and the unshipped `ritornel-ui-gallery`) so the server and headless hub build without GPUI or any desktop library. Every crate across both workspaces is registered in [`budgets.toml`](budgets.toml).

| Path | Role |
|---|---|
| `crates/ritornel-build` | Build-script dependency for all three shipped binaries (`ritornel-server`, `ritornelctl`, `ritornel-desktop-gpui`). Computes display versions from release tags or explicit build inputs. |
| `crates/ritornel-contract` | Every RPC call, event, permission, route, and wire type, defined once (`methods.rs`). Generates `contract/contract.ts`, `contract/contract.json`, `contract/RitornelContract.swift`, and `contract/contract.version`. |
| `crates/ritornel-domain` | Pure logic: tag extraction, normalization, recording resolution, catalog projection, history derivation, scrobble matching, copy selection, whether an online release is an album's, the merge of album credits, and which cover is looked for first. No I/O, clock, or SQLite. |
| `crates/ritornel-audio` | Probes audio streams, hashes audio packets, preserves raw tags, reads playback gain, decodes/resamples PCM streams with `FileFacts`, and decodes/scales cover artwork. |
| `crates/ritornel-store` | Pure-SQLite storage layer: connection pools, migrations, typed row decoding (`sql_row!`/`SelectSpec`), `ServerStore`, `LibraryStore`, jobs, links, service sessions, ops authorizer (`OpsConnection`), replica snapshot export (`replica.rs`), and `InvalidationSet`. No async runtime, audio, or networking. |
| `crates/ritornel-catalog` | Scanning, artwork, ReplayGain persistence, list queries, lookup, curation, statistics, and the resident catalog resolver. |
| `crates/ritornel-history` | Listening history, external imports, scrobble delivery, portable play logs and counters, ratings, export, and record health over `ritornel-store`. No async runtime, audio, networking, or `ritornel-engine` dependency. |
| `crates/ritornel-playback` | `Player` state machine, queue/session persistence, listen staging/outbox, timekeeping, audio decoding/resampling, and output pipeline (`cpal` behind `audio-output`). No `ritornel-engine`, `ritornel-catalog`, `ritornel-history`, or networking. |
| `crates/ritornel-transcode` | Encoder profiles and probing, content-addressed derivative disk cache, worker pool, and ephemeral transfer packaging over `ritornel-store`, `ritornel-audio`, `ritornel-domain`, and `ritornel-contract`. No `ritornel-engine`, device crates, or platform audio dependency. |
| `crates/ritornel-engine` | Backups, portable sync planning, database inspection, test fixtures, and wiring between catalog, history, transcode, playback, and stores. No networking or audio output. |
| `crates/ritornel-client` | Shared Rust client: server discovery/launch, TLS/loopback/in-memory transports, and typed contract calls. |
| `crates/ritornel-source` | Traits and wire-independent types for optional external-source plugins (`HistorySource`, `Sink`, `Catalogue`, `CreditSource`, `EditionSource`, `DiscSource`, `AlbumSource`, `PictureSource`, `SubjectSource`, `ReleaseDetailsSource`). It also finds and hides a listener's credentials (`secret::Secret`). Its `client` feature adds the rate-limited HTTP client that web-service plugins share. |
| `crates/ritornel-device` | Traits and transport-independent types for synced portable players and folders (`DeviceDriver`, `DeviceSession`, `MountedStorage`, `ObjectDbStorage`, `PlayLogSource`, `PlayCounterSource`) plus the shared mounted-volume session. |
| `crates/ritornel-device-rockbox` | Rockbox portable-player driver implementing `ritornel-device`. |
| `crates/ritornel-device-zune` | Microsoft Zune MTPZ driver implementing `ritornel-device`. |
| `crates/ritornel-sync` | Portable sync registry: registers compiled-in device families (Zune behind `mtp`) and re-exports `ritornel-device`, so `ritornel-server` names no family directly. |
| `crates/ritornel-lastfm` | Last.fm plugin implementing `ritornel-source` behind the server's `lastfm` feature. |
| `crates/ritornel-musicbrainz` | MusicBrainz plugin implementing `ritornel-source`'s `Catalogue`, `CreditSource`, `DiscSource`, `AlbumSource`, `SubjectSource` and `ReleaseDetailsSource`, with the Cover Art Archive as a `PictureSource`, behind the server's `musicbrainz` feature. |
| `crates/ritornel-discogs` | Discogs plugin implementing `ritornel-source`'s `CreditSource`, `EditionSource`, `PictureSource` and `ReleaseDetailsSource` with the listener's own token. |
| `crates/ritornel-itunes` | iTunes plugin implementing `ritornel-source`'s `PictureSource` behind the server's `itunes` feature. |
| `crates/ritornel-fanarttv` | Fanart.tv plugin implementing `ritornel-source`'s `PictureSource` for artists. Behind the server's `artist-pictures` feature. |
| `crates/ritornel-theaudiodb` | TheAudioDB plugin implementing `ritornel-source`'s `PictureSource` for artists. Behind the server's `artist-pictures` feature. |
| `crates/ritornel-wikimedia` | Wikimedia Commons plugin implementing `ritornel-source`'s `PictureSource` for artists and credited people, by their Wikidata item or a file's name. Behind the server's `artist-pictures` feature. |
| `crates/ritornel-crop` | Finds the faces in a picture with a bundled model (YuNet, run by `rten`), and says where to cut its portrait and header. It recognises nobody. No I/O, system library, or workspace dependency. Behind the server's `artist-pictures` feature. |
| `crates/ritornel-windows` | Safe wrappers around the Win32 and WinRT calls the standard library cannot make (byte-range locks, file identity, relative folder traversal, durable renames, interrupt clock, machine GUID/name, locale, hidden shutdown window, and System Media Transport Controls behind `media`). Empty on non-Windows. |
| `crates/ritornel-cdrom` | Safe interface to optical drives on macOS, Linux and Windows. Isolates native calls for drive identity and capabilities, disc metadata, signed sector reads, speed control and eject. |
| `crates/ritornel-rip` | Drive calibration, audio CD extraction and retry, AccurateRip and CTDB checks, repair, metadata lookup through source traits, audio analysis, FLAC and WAV output, CUE sheets, logs and directory verification. |
| `crates/ritornel-diff` | Unshipped offline tool (`shipped = false`): checks on stopped, sidecar-free database copies that a restore from a backup put back every durable row and that rebuilt projections match. |
| `crates/ritornel-conformance-server` | Unshipped test-only synthetic peer harness (`shipped = false`) for mixed-version contract tests against `ritornel-server` and `ritornel-client`. Never linked by shipped crates. |
| `crates/ritornel-playback-alloc-test` | Unshipped test-only crate (`shipped = false`) with a `#[global_allocator]` counting allocator verifying zero heap allocations and deallocations in the real-time audio callback. |
| `crates/workspace-hack` | Shares third-party dependency features across test builds. Every other main workspace member uses it only as a dev-dependency. |
| `apps/server` | `ritornel-server`: HTTP/WS/TLS listener, auth/sessions, hub/satellite uplink, per-player async `PlayerActor` tasks, job runner, file watcher, UPnP/DLNA external player discovery/streaming, portable-device tending, media keys/Now Playing, and platform service integration. With the `discs` feature, `discs` runs drive jobs and imports saved albums. `discs_store` persists profiles, rip generations and publication state. |
| `apps/ritornelctl` | Command-line client over `ritornel-client`. Never opens SQLite directly. |
| `apps/desktop` | GPUI desktop app (`ritornel-desktop-gpui`, binary `ritornel-gpui`), built on `ritornel-client`, `ritornel-contract`, and `ritornel-ui`. |
| `apps/desktop/crates/ritornel-ui` | Shared GPUI palettes, text, icons, controls, accessibility, focus, and elastic scrolling. Free of client, contract, storage, and domain dependencies. |
| `apps/desktop/crates/ritornel-ui-gallery` | Unshipped interactive gallery and scripted screenshots of `ritornel-ui` controls. Links only the UI crate and GPUI. |

Dependencies point strictly one way, enforced by `scripts/check-deps.py` in CI:

```text
ritornel-contract ◄── ritornel-domain ◄── ritornel-audio ◄── ritornel-catalog ◄── ritornel-engine ◄── ritornel-server
ritornel-contract ◄── ritornel-store  ◄── ritornel-catalog, ritornel-history, ritornel-transcode, ritornel-playback, ritornel-engine
ritornel-domain   ◄── ritornel-catalog, ritornel-history, ritornel-transcode, ritornel-playback, ritornel-engine
ritornel-audio    ◄── ritornel-transcode, ritornel-playback
ritornel-history  ◄── ritornel-engine
ritornel-transcode, ritornel-playback ◄── ritornel-engine (optional), ritornel-server
ritornel-store    ◄── ritornel-diff
ritornel-contract ◄── ritornel-client ◄── ritornelctl, ritornel-desktop-gpui, ritornel-server
ritornel-ui       ◄── ritornel-desktop-gpui
ritornel-source   ◄── ritornel-history, ritornel-engine, ritornel-server
ritornel-source   ◄── ritornel-lastfm, ritornel-musicbrainz, ritornel-discogs, ritornel-itunes,
                      ritornel-fanarttv, ritornel-theaudiodb, ritornel-wikimedia ◄── ritornel-server (optional)
ritornel-source   ◄── ritornel-fanarttv, ritornel-theaudiodb, ritornel-wikimedia
ritornel-device   ◄── ritornel-history (optional), ritornel-engine (optional)
ritornel-device   ◄── ritornel-device-rockbox ◄── ritornel-sync ◄── ritornel-server (optional)
ritornel-device   ◄── ritornel-device-zune    ◄── ritornel-sync (optional)
ritornel-crop     ◄── ritornel-server (optional; no workspace dependency)
ritornel-cdrom, ritornel-domain, ritornel-source ◄── ritornel-rip ◄── ritornel-server (optional)
```

Key boundary rules:

- No client (`ritornel-client`, `ritornelctl`, `ritornel-desktop-gpui`, `ritornel-ui`) links `ritornel-engine`, `ritornel-playback`, `ritornel-catalog`, `ritornel-history`, `ritornel-transcode`, `ritornel-store`, `ritornel-audio`, `ritornel-crop`, or `rusqlite`. `ritornel-ui` also forbids `ritornel-client`. `ritornel-client`, `ritornelctl` and `ritornel-desktop-gpui` link no source of pictures either (`ritornel-itunes`, `ritornel-fanarttv`, `ritornel-theaudiodb`, `ritornel-wikimedia`).
- `ritornel-audio` depends directly only on `ritornel-domain` and (behind `confinement`, on Windows) `ritornel-windows`. It has no SQLite, async runtime, or platform audio dependency.
- `ritornel-store` depends directly only on `ritornel-contract` among workspace crates (`scripts/check-deps.py` caps its workspace dependencies to `ritornel-domain` and `ritornel-contract`). It has no async runtime (`tokio`), audio, or network dependency.
- `ritornel-catalog` and `ritornel-history` never depend on each other; both sit over `ritornel-store`, `ritornel-domain`, and `ritornel-contract`.
- `ritornel-history` never depends on `ritornel-engine`, `ritornel-audio`, `tokio`, platform audio, or networking.
- `ritornel-transcode` depends only on `ritornel-store`, `ritornel-audio`, `ritornel-domain`, and `ritornel-contract` among workspace crates.
- `ritornel-playback` never depends on `ritornel-engine`, `ritornel-catalog`, `ritornel-history`, `ritornel-source`, `ritornel-transcode`, device crates, or HTTP/mDNS networking.
- `ritornel-domain` does no I/O and never links `rusqlite`.
- `ritornel-crop` depends on no other workspace crate, and `ritornel-engine` never depends on it. Neither `ritornel-server` built without features nor the embedded iOS player links it.
- Neither `ritornel-engine` nor any shipped crate links `ritornel-conformance-server` or `ritornel-diff`.
- `ritornel-engine` never depends on any plugin or device-family crate (`ritornel-lastfm`, `ritornel-musicbrainz`, `ritornel-discogs`, `ritornel-itunes`, `ritornel-fanarttv`, `ritornel-theaudiodb`, `ritornel-wikimedia`, `ritornel-device-rockbox` in normal dependencies, `ritornel-device-zune`, `ritornel-sync`, `scrobl`, `reqwest`). Among workspace crates, a plugin depends only on `ritornel-source` and a device family depends only on `ritornel-device` (plus `ritornel-windows` on Windows), with no `rusqlite`. `ritornel-server` reaches portable device families solely through `ritornel-sync` (never declaring `ritornel-device*` in any `apps/server/Cargo.toml` dependency table).
- Every shipped crate in the main workspace forbids `unsafe_code` except `ritornel-windows` and `ritornel-cdrom` (where `unsafe_op_in_unsafe_fn` and `clippy::undocumented_unsafe_blocks` are denied). Unshipped `ritornel-playback-alloc-test` sets `unsafe_code = "deny"` for its counting global allocator integration test. In `apps/desktop`, `ritornel-ui` forbids `unsafe_code`, while `ritornel-desktop-gpui` sets `unsafe_code = "deny"` with scoped allows inside `apps/desktop/src/platform/`.
- OS-specific behavior sits in a `platform` module per crate (one file per OS behind identical plain functions); outside `platform` modules, OS `cfg` is kept to platform-specific tests, target/feature wiring (such as audio backends in `ritornel-playback` or macOS swipe helpers in `apps/desktop`), and `ritornel-windows`. See [`docs/internals/platforms.md`](docs/internals/platforms.md).

## Core invariants

- **Servers own live data; offline tools operate on stopped data or copies.** Only a running `ritornel-server` opens live SQLite databases, audio files, or audio output devices, holding an exclusive OS lock on `server.lock`. The offline `ritornel-diff` tool and stopped-server maintenance commands (`ritornel-server outbox`, `ritornel-server credential rotate`) operate only on stopped data directories or sidecar-free copies.
- **Two SQLite databases plus a replica schema.** `library.db` (66 base tables + 1 FTS5 virtual table, 0 views) holds the library (catalog, evidence, file locations, listening history, ratings, portable sync); `server.db` (18 base tables) holds machine-local state (server identity, sessions, hub link, persisted playback queues, jobs, listen staging/outbox, transcode and picture cache indexes). Keeping them separate lets a library move cleanly between machines. A third schema, `schema/replica.sql` (17 base tables + 1 FTS5 virtual table), defines the read-only catalog snapshot exported by `crates/ritornel-store/src/replica.rs` for future satellite catalog replication; offline satellite browsing does not ship yet—satellites forward library reads to the hub while caching pulled masters and track summaries.
- **Durable vs. rebuildable.** Raw source payloads, curation decisions, raw history observations, ratings, and corrections are durable and never overwritten in place. Extracted claims, displayed metadata, FTS search indexes, and derived play events are rebuildable projections confined by SQLite authorizers during rebuilds.
- **Domain decides; SQL selects and sums.** What evidence means (tag extraction, normalization, which recording a file resolves to, which listens make a play, what a scrobble matches, which copy plays) is decided by pure functions in `ritornel-domain`: the store feeds them rows and writes what they return. SQL in `ritornel-store`, `ritornel-catalog`, and `ritornel-history` works only over what was stored: it filters, searches, orders, and pages lists, reads current state from append-only rows, and keeps totals. Where two SQL paths must give the same answer (the hub's `library.db` and the catalog replica answering a list search, or incremental history totals and a full rebuild), a test holds them together (see "Invariants and checks").
- **Current placement and append-only history.** A source item has at most one current placement. Changing its recording or track rebinds listening history in the same transaction. Raw observations remain append-only and retain their source item.
- **Hands-off files.** Ritornel reads music files and never modifies, renames, or deletes them.
- **Migrations are immutable.** A shipped migration (one on `main`) is never edited; schema changes add a new migration file and regenerate `schema/*.sql` (`mise run schema`).
- **Schema and contract snapshots stay in sync.** `schema/library.sql`, `schema/server.sql`, `contract/contract.ts`, `contract/contract.json`, `contract/RitornelContract.swift`, and `contract/contract.version` are generated from code (`mise run schema`, `mise run contract`), while `schema/replica.sql` is written by hand and embedded via `include_str!` (`REPLICA_SCHEMA`). Table classification and compatibility metadata live in `schema/tables.toml` and `contract/version.toml`, and all snapshots are verified in `mise run check`.
- **Whole-DB backup and restore verification.** Backups write outside `<data-dir>` with SHA-256 manifests and scrobble holds. `ritornel-diff on-demand` compares a stopped source with the first clean stop of its whole-database restore. `ritornel-diff restore` checks durable-only backups (see [`docs/internals/server.md`](docs/internals/server.md) and [`docs/internals/cutover.md`](docs/internals/cutover.md)).

## Invariants and checks

| Invariant | Enforced by | Notes |
|---|---|---|
| One-way crate dependencies and feature isolation (clients, headless hub, bare server, iOS) | `scripts/check-deps.py` | Covers main workspace and `apps/desktop`. |
| Shared test features | `mise run deps` | Checks each member’s dev-dependency and compares the helper manifest with Hakari’s output. |
| Crate registration, shipped LOC, lint exemptions, table/RPC/dependency caps | `scripts/check-budgets.py` | Enforced against `budgets.toml`; test code is excluded from LOC and exemption caps. |
| Crates awaiting Clippy migration, positional SQLite reads outside `ritornel-store`, and lock-poison recovery | `scripts/check-budgets.py` | Lower each workspace cap in `budgets.toml` as debt is removed. The Rust call counts cover shipped, non-test code. |
| Shipped servers hold no test hooks, fail points or `invent` (`test-hooks` and `invent` features are off by default, on in every test build), and `invent` fills only a new data directory | `scripts/check-shipped-server.py`, `apps/server/src/invent.rs::refuses_data_dir_holding_a_server_or_library_and_leaves_it_alone` | `mise run shipped-server` builds the default server; CI checks the headless hub and the arm64 player's release build, and starts each with `--no-volumes --no-media-session`. |
| Binary size ceilings (arm64 headless player and `ritornelctl`) | `scripts/player-footprint.sh` | Checked against `[binaries]` in `budgets.toml` in `.github/workflows/post-merge.yml` (not PR CI). |
| Per-crate Clippy ban parity (no shadowed `.clippy.toml`, layer bans) | `scripts/check-clippy-config.py` | Compares strict crates against `clippy.template.toml`. The legacy list is shared with the budget check. |
| `unsafe_code` forbidden in shipped main-workspace crates (except `ritornel-windows` and `ritornel-cdrom`) | `mise run clippy-config` | `scripts/check-clippy-config.py` checks inherited and per-crate lint levels against the root manifest. `ritornel-windows`, `ritornel-cdrom`, `apps/desktop/src/platform/`, and unshipped `ritornel-playback-alloc-test` carry scoped `unsafe`. |
| No production SQL JSON extraction; exhaustive `schema/tables.toml` classification | `scripts/check-schema.py` | Legacy exception: `crates/ritornel-engine/`. |
| Committed SQL schema snapshots (`library`, `server`, `replica`) and `rev` column coverage | `crates/ritornel-engine/src/schema_snapshot.rs::server_schema_matches_the_committed_snapshot`, `crates/ritornel-engine/src/schema_snapshot.rs::library_schema_matches_the_committed_snapshot`, `crates/ritornel-engine/src/schema_snapshot.rs::replica_schema_matches_the_committed_snapshot`, `crates/ritornel-engine/src/schema_snapshot.rs::every_library_table_carries_the_revision_it_last_changed_at` | `library.sql` and `server.sql` are regenerated with `mise run schema` (`schema_migration` and virtual `search_text` are the only `library.db` `rev` exemptions); `schema/replica.sql` is written by hand and embedded via `include_str!` (`REPLICA_SCHEMA`), and `replica_schema_matches_the_committed_snapshot` pins its table/view count and `rev` exemptions. |
| Append-only immutable tables (`BEFORE UPDATE`/`DELETE` under `recursive_triggers` and static `REPLACE` ban) | `crates/ritornel-engine/src/schema_snapshot.rs::every_durable_immutable_table_rejects_update_delete_and_replace_under_recursive_triggers`, `crates/ritornel-engine/src/history_tests/history_store_tests.rs::no_statement_replaces_a_row_of_a_table_that_keeps_its_rows` | Covers all 14 `library.db` and 1 `server.db` `durable_immutable` tables. |
| Immutable shipped migrations and checksum verification | `crates/ritornel-store/src/migrate.rs::a_shipped_migration_that_changed_is_refused` | Applied checksums in `schema_migration` are checked before journal-mode or schema changes. |
| Pinned bundled SQLite version, connection pragmas, and panic rollback | `crates/ritornel-store/src/sqlite.rs::the_bundled_sqlite_is_the_one_asserted`, `crates/ritornel-store/src/sqlite.rs::a_file_is_opened_with_the_settings_the_notes_ask_for`, `crates/ritornel-store/src/sqlite.rs::panic_in_transaction_rolls_back` | Pins bundled SQLite (`3.54.1`) with `WAL`, `synchronous = FULL`, `foreign_keys = ON`, and `recursive_triggers = ON`. |
| Single-writer hub guard and exclusive data-directory lock | `crates/ritornel-store/src/library_store.rs::a_library_whose_pointer_names_another_server_or_none_is_not_opened_for_writing`, `apps/server/src/lock.rs::a_second_lock_is_refused_and_names_the_holder` | Hub check runs read-only before opening `library.db` for writing; `server.lock` prevents concurrent servers. |
| Ops table read isolation (secret columns denied by SQLite authorizer) | `crates/ritornel-store/src/ops.rs::blocks_all_five_secret_columns`, `crates/ritornel-store/src/ops.rs::blocks_catalog_pragma_attach_writes_and_functions` | Compiled allowlist from `schema/tables.toml` with fixed `ORDER BY rowid` queries. |
| Derived projection write confinement (authorizer blocks durable tables) | `crates/ritornel-store/src/library_store.rs::authorizer_blocks_every_durable_and_history_table_and_allows_derived_catalog`, `crates/ritornel-store/src/library_store.rs::history_projection_authorizer_permits_only_derived_history` | Enforced via SQLite authorizer during catalog and history rebuilds. |
| Every read for display takes a downloaded cover where an album has none of its own or only a small one, and no device plan does | `crates/ritornel-engine/src/history_tests/fetched_covers_tests.rs::every_read_for_display_takes_a_fetched_cover`, `crates/ritornel-engine/src/history_tests/fetched_covers_tests.rs::every_read_for_display_takes_a_fetched_cover_over_small_art`, `crates/ritornel-engine/src/sync/tests/whole.rs::fetched_cover_changes_no_plan` | Compares every answer with the same pictures as own art and as downloaded covers. |
| Hub and catalog replica answer short and accent-folded list searches identically | `crates/ritornel-engine/src/list_tests.rs::hub_and_catalog_replica_answer_short_and_folded_searches_identically` | Compares `LibraryStore::search` over `library.db` with `Catalog::search_connection` over a replica exported from it. |
| Incremental history totals match a full rebuild | `crates/ritornel-engine/src/list_tests.rs::incremental_totals_match_full_history_rebuild_across_writes_and_curation` | Compares `listener_recording_state` and totals kept incrementally through a rating and curation writes with what `history.rebuild` derives. |
| Generated contract snapshots (`contract.ts`, `contract.json`, `RitornelContract.swift`, `contract.version`) and version policy | `scripts/check-contract.py`, `crates/ritornel-contract/src/typescript.rs::the_committed_typescript_is_what_the_contract_generates`, `crates/ritornel-contract/src/typescript.rs::the_version_file_is_this_builds_version_and_wire`, `crates/ritornel-contract/src/json_schema.rs::the_committed_json_schema_is_what_the_contract_generates`, `crates/ritornel-contract/src/tests/swift.rs::swift_contract_matches_in_both_orders` | Regenerated with `mise run contract`; checked against trunk merge-base and `contract/version.toml`. |
| Mixed-version contract negotiation and additive wire tolerance | `crates/ritornel-conformance-server/tests/mixed_version.rs::current_satellite_joins_floor_compatible_hub_with_capability_degradation`, `crates/ritornel-conformance-server/tests/mixed_version.rs::current_satellite_joins_newer_hub_with_additive_wire_tolerance`, `crates/ritornel-conformance-server/tests/mixed_version.rs::strict_deny_unknown_fields_enforced_against_real_hub` | Uses synthetic peers; live older-floor binary testing is deferred while `MIN_CONTRACT_VERSION == CONTRACT_VERSION`. |
| Transport and credential gating (TLS required for link tokens and off-loopback owner auth) | `apps/server/src/listener/auth_tests.rs::rejects_owner_credential`, `apps/server/src/listener/auth_tests.rs::revokes_link_credential` | Link tokens seen over plain HTTP are revoked immediately. |
| Real-time audio callback heap-allocation ban | `crates/ritornel-playback-alloc-test/tests/callback_zero_alloc.rs::audio_callback_does_zero_heap_allocations_across_full_lifecycle` | Counting `#[global_allocator]` checks zero heap allocations and deallocations in the callback; it does not check locks or syscalls. |
| Backup/restore verification | `crates/ritornel-diff/tests/offline.rs::restore_accepts_protected_backup`, `crates/ritornel-diff/tests/offline.rs::restore_accepts_durable_only_backup`, `apps/server/tests/integration/restore_diff.rs::on_demand_restore_matches_documented_allowances` | Offline verification of durable-only backups and the first start of a whole-database on-demand restore. |
| Replica snapshot export fails closed during pending rebuilds | `crates/ritornel-store/src/replica.rs::export_catalog_replica_refuses_mid_rebuild`, `crates/ritornel-store/src/replica.rs::export_catalog_replica_refuses_unprojected_library` | Covers snapshot export only; offline satellite browsing is not shipped. |
| Test timing hygiene, doc citations, build versions, commit trailers, and licences/advisories | `scripts/check-test-sleeps.py`, `scripts/check-docs.py`, `scripts/check-build-version.py`, `scripts/check-commit-trailers.py`, `mise run licenses` | Run as part of `mise run check`. |
| Hands-off master audio files (never modify, rename, or delete user music files) | `apps/server/tests/integration/devices/hands_off.rs::music_root_is_byte_identical_after_every_operation`, manual review | Compares every path, kind, size, permission, modification time, and SHA-256 under a music root before and after a scan, metadata and curation edits with sidecars, an online backup, a history export, and a folder sync; read-only opens and code review cover other paths. |
| OS-specific code confined to per-crate `platform` modules | Prose / manual review | Enforced by code review; see `docs/internals/platforms.md`. |
| Invented test data only (no real library or listening history committed) | Prose / manual review | Enforced by code review; see `CONTRIBUTING.md`. |

## Vocabulary

| Term | Meaning |
|---|---|
| **Server** | The `ritornel-server` process that owns databases, files, and audio output on one machine. |
| **Hub** | The single server allowed to write a library database (identified by `hub_server_id` and `hub_epoch` in `library_meta`). |
| **Satellite** | A `ritornel-server` linked to a hub over pinned TLS: it plays locally, forwards library calls to the hub, caches pulled masters/covers, and delivers listens via its outbox. |
| **Client** | A program (`ritornel-desktop-gpui`, `ritornelctl`, embedded host, or remote client) talking to a server through the contract. |
| **Contract** | The single schema of JSON-RPC calls, events, and HTTP media endpoints defined in `ritornel-contract`. |
| **Core** | What every server installation includes: library/store boundary, identity, history, playback, and the contract. |
| **Plugin** | An optional crate compiled behind a Cargo feature and trait (such as `ritornel-lastfm` behind `ritornel-source`). |
| **Recording** | One musical performance or mix. Remasters share a recording; remixes do not. |
| **Release / Release group** | A release is an album as published; a release group gathers editions of the same album. |
| **Track** (formerly track appearance) | A recording at a specific position on a release (or without a release for loose files). |
| **Source item** | One item reported by a source (a scanned file or an imported scrobble), with its raw payload kept by revision. |
| **Audio asset** | One distinct encoded audio stream, keyed by an audio-only BLAKE3 hash so retagging does not change identity. |
| **Listen** | A raw playback observation recorded by Ritornel's player (duration, ranges heard, start/end reason, context). |
| **Play event** | A derived, deduplicated play bound to a recording and judged by a versioned play rule. |
| **Catalog replica** | A read-only derived SQLite snapshot matching `schema/replica.sql` exported from `library.db` for future satellite replication. |

## Subsystem guides

Detailed guides for shipped subsystems live under `docs/internals/`:

- [`docs/internals/server.md`](docs/internals/server.md) — server lifecycle, data directory, backups, SQLite rules, receipts, jobs, record health, and testing.
- [`docs/internals/platforms.md`](docs/internals/platforms.md) — macOS, Linux, Windows, headless hub/player, and embedded iOS support, OS boundaries, and platform decisions.
- [`docs/internals/contract.md`](docs/internals/contract.md) — wire schema, TypeScript/JSON/Swift generation, HTTP routes and tickets, JSON-RPC framing, list views, events, commands, and cover media.
- [`docs/internals/schema.md`](docs/internals/schema.md) — two-database split, replica schema, durable vs. rebuildable tables, immutability triggers, ratings, revision stamping, and migrations.
- [`docs/internals/plugins.md`](docs/internals/plugins.md) — compiled-in plugin boundary (`ritornel-source`), `ritornel-lastfm`, `ritornel-musicbrainz`, `ritornel-discogs`, `ritornel-itunes`, `ritornel-fanarttv`, `ritornel-theaudiodb`, `ritornel-wikimedia`, device families (`ritornel-device`, the folder, `ritornel-device-rockbox`, `ritornel-device-zune`), and Cargo feature gating.
- [`docs/internals/playback.md`](docs/internals/playback.md) — audio pipeline, gapless transitions, copy selection, persisted queue, frame-counted listen recording, OS media sessions, and portable sync planning.
- [`docs/internals/history.md`](docs/internals/history.md) — immutable observations, play derivation, monotonic timekeeping, indexed queries, play logs and counters from portable players, Last.fm sync/scrobbling, and portable export.
- [`docs/internals/corrections.md`](docs/internals/corrections.md) — sidecars kept with audio, CD layouts and disc IDs, MusicBrainz lookups that a listener asks for, album/edition proposals, and curation decisions.
- [`docs/internals/identity.md`](docs/internals/identity.md) — read-only scanning, audio-only hashing, folder watching, normalization, recording resolution, catalog projection, and scrobble matching.
- [`docs/internals/identification.md`](docs/internals/identification.md) — whether a release an online service describes is the album some files hold: the policy file, its steps and the fit test, the stored decisions, how a hub identifies its albums, and when online lookups are on.
- [`docs/internals/album-credits.md`](docs/internals/album-credits.md) — the merge of what online sources say about who made an album: evidence, classes, scope, and people.
- [`docs/internals/artwork.md`](docs/internals/artwork.md) — covers, and portraits and headers of artists, from online services: how they are fetched and cropped, how a listener chooses another, what is stored of them, the picture cache, lost pictures, and why devices get none.
- [`docs/internals/transcoding.md`](docs/internals/transcoding.md) — encoder profiles, cached encodes, tagged copies made for one transfer, scanned ReplayGain, verification commands, and link-session downloads.
- [`docs/internals/ripping.md`](docs/internals/ripping.md) — CD drives on each system, how a disc is read, checked and repaired, the album a rip makes, and the `discs.*` states.
- [`docs/internals/linking.md`](docs/internals/linking.md) — server identity, hub write guard, local credentials, sessions, tickets, media tokens, TLS transport bounds, and hub/satellite linking.
- [`docs/internals/desktop.md`](docs/internals/desktop.md) — GPUI desktop workspace, server discovery, frame and whole-page navigation, virtualized walls and cover loading, History/Lean back views, queue, Settings, and offscreen testing.
- [`docs/internals/cutover.md`](docs/internals/cutover.md) — `v0.1` to `v0.2` operator cutover runbook: archiving `v0.1` untouched, starting `v0.2` from empty data directories (no database migration), and rebuilding the library and history (roll forward only).
