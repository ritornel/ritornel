# Server

`ritornel-server` is the single process that owns a Ritornel data directory: its SQLite databases, master audio roots, audio output, media session, background jobs, and backups. Every client—the GPUI desktop app, `ritornelctl`, embedded hosts, and remote clients—talks to it over the wire contract. For OS-specific behavior, see [`docs/internals/platforms.md`](platforms.md); for crate boundaries, see [`ARCHITECTURE.md`](../../ARCHITECTURE.md). Wire protocol, schema definitions, linking, transcoding, and playback belong to their own guides.

## Process lifecycle

A local client resolves the data directory in order—`--data-dir`, `RITORNEL_DATA_DIR`, then the platform default (`ritornel_contract::local`)—and checks `server.json`. If the server ID in `server.json` matches the server's public descriptor, the client connects; otherwise a launching client spawns `ritornel-server serve --data-dir <dir>`.

On startup, `ritornel-server` acquires the exclusive OS lock on `server.lock`, reads the migration ledgers of `server.db` and `library.db` and refuses one it does not know or cannot read (such as `Error::NewerSchema` from another release) before it changes anything else in the directory (`check_schema` in `crates/ritornel-engine/src/backup.rs`), verifies Unix permissions on secret files (`credential`, `lastfm.env`), prepares logs and database permissions (`0600` on Unix), loads configuration, initializes daily JSON-line logs under a fresh `boot_id`, opens and migrates `server.db` (and `library.db` on a hub), reconciles interrupted work and requeues resumable jobs left by earlier boots, catches up derived catalog projections, listening history, and unread ReplayGain tags, binds its listener, atomically writes `server.json` (temp file then rename), and prints one ready line to stdout. During pre-listen phases lasting at least the desktop app's 250 ms `preparing.json` poll (`PREPARING_DELAY`, 250 ms in `apps/server/src/bounds.rs`), a background publisher (`apps/server/src/preparing.rs`) atomically writes `preparing.json` via unsynced temp-file rename (`local::PreparingJson`, keeping the coarse `step` for older readers alongside additive `phase`, `done`, and `total` fields for backup, migration, catalog catch-up, history projection, and ReplayGain reading), retires the file if no new phase begins within `PREPARING_DELAY` after a phase completes, and removes it on drop once `server.json` is published; phases shorter than `PREPARING_DELAY` are skipped, and progress counters measure each phase's item-writing loop lock-free without performing I/O inside SQLite transactions. Clients trust `preparing.json` and `server.json` only while `server.lock` is held by the named PID (`ritornel_client::local::preparing`).

By default, the listener tries `127.0.0.1:4747` and falls back to an OS-assigned loopback port if occupied or refused (Windows can refuse reserved Hyper-V/WSL ranges with permission denied). An explicit `--listen` address (`RITORNEL_LISTEN` / `listen` in `config.toml`) binds that exact loopback port or fails (`127.0.0.1:0` requests an ephemeral port). `private:<port>` binds all IPv4 interfaces and closes connections before reading a byte unless the peer is loopback, RFC 1918 / IPv6 ULA private, link-local, or in `100.64.0.0/10` (`Listen::admits`); public addresses are never bound, and `server.json` always records literal `127.0.0.1`.

`ritornelctl` never launches a server. `ritornelctl server stop` stops a local server of any contract version via `SIGTERM` (`/bin/kill` on Unix) or polite `taskkill /PID` (Windows) and waits up to 15 seconds for `server.lock` to clear (`ritornelctl stop` stops playback only).

An embedded host (such as iOS) passes channels from `Server::connect_in_memory(role)` to `ritornel_client::Client::over_memory` on a Tokio runtime, sharing the same dispatcher, permissions, and session bounds as WebSocket clients, and reads JPEG covers via `Server::cover(art, size)`. The server still binds its configured listener at startup. Feature gating (`audio-output`, `media-session`, `transcode`, `portable-sync`, `mtp`, `extra-image-formats`, `upnp`, `lastfm`, `musicbrainz`) controls optional subsystems; a satellite without `portable-sync` still forwards device calls to its hub.

### Owned and detached launches

- **Owned (`--owned`):** The parent holds stdin open; closing stdin triggers clean shutdown so crashed parents do not leave orphan servers.
- **Detached (desktop app on Linux and Windows):** Launched in its own session with `RITORNEL_STARTED_BY_APP=1`. Closing the window never stops playback or jobs; only Quit stops a server the app started, and an already-running server is never stopped by Quit.
- **Bundled server:** Desktop bundles ship `ritornel-server` beside `ritornel-gpui` (`scripts/desktop.sh app` / `scripts/desktop.ps1 app`).

### Background service

`ritornel-server service install [--data-dir <dir>]` installs a user-session service (`launchd` user agent on macOS, `systemd` user unit on Linux, or Task Scheduler sign-in supervisor `service run` on Windows; see `"Windows"` in [`docs/internals/platforms.md`](platforms.md)) so audio output and media keys stay reachable. `service uninstall` and `service status` manage it. `scripts/install.sh` checks for a running user-owned `ritornel-server` across contract versions and prints restart instructions.

### Single-instance lock

Only one server may run per data directory, enforced by an exclusive OS lock on `server.lock` (`flock` on Unix; a one-byte lock past EOF on Windows so the PID remains readable). The OS releases the lock on exit, avoiding stale-PID files. When acquiring the exclusive lock is contended, startup retries for up to 2 seconds while held only by shared client probes, or 100 ms against an exclusive holder (covering transient subprocess inheritance), before exiting with code `3` and naming the holder's PID and endpoint; a client launcher losing the startup race retries discovery from `server.json`.

Exit codes: `0` clean stop, `1` failure, `2` wrong command line, `3` data directory already in use.

### Shutdown and bounds

On `SIGINT`, `SIGTERM`, polite Windows `taskkill /PID` (via `ritornel-windows`), or stdin EOF under `--owned`, `Server::stop` runs three ordered phases:

1. **Ingress:** Stop accepting new HTTP connections (`Listening::close`), signal portable sync and bound satellite hub waits within `STOP_GRACE` (`Core::stop_hub_within`), broadcast shutdown (`Core::begin_shutdown`), close client sessions, stop external players and bound their actors within `STOP_GRACE` before waiting for active poisoned-slot disposals (`Core::wait_disposals`), revoking renderer stream grants, and running HTTP stop-grace drain (`Listening::stop`), then drain transports and stop any active media-target follower within a dedicated `STOP_GRACE` window.
2. **Control and background work:** Give phase-2 background `JoinSet` tasks (`moves`, `hub`, `devices`, `awake`, `sweep`) and local player actor teardown their own fresh `STOP_GRACE` window independent of phase 1 (up to four sequential `STOP_GRACE` windows across phases 1–2, ~20 seconds worst case). Stop the OS media session and join its media-key worker (`ritornel-media-keys`, including on macOS where the platform session thread stays tied to the main run loop) before pausing local playback and flushing closed listens, wait for active poisoned-slot disposals (`Core::wait_disposals`), await external device stops, stop the folder watcher, job worker, portable-sync threads, and scrobbler in order, and wait for already-started RPCs/hub calls (`Core::wait_in_flight`). Because a started call or a poisoned-slot disposal inside `drain_slot` can hold a cloned `ServerStore` handle, both `wait_disposals` and `wait_in_flight` remain unbounded so `close_store` and `HeldDir` (`server.lock`) never release the data directory while a writer is still live; owned-stop callers enforce the 15-second OS kill as the process-level backstop.
3. **Media and storage:** Close `TranscodePool`, checkpoint and truncate both WAL files (`Core::close_store`), and remove `server.json`.

`curation.lookup` and an `identification.choose` that looks a release up serialize MusicBrainz requests while holding the stores lock only to read or commit, and `identification.search` and `identification.editions` hold it only to read; shutdown interrupts active lookups and pacing waits. `link.manage`, `server.backup`, `history.export`, `devices.eject`, and `devices.forget` clone store handles under a brief read lock (`Core::run_with_handles`) rather than holding `Core.stores.read()` across hub dialing, token confirmation, cache cleanup, backup/export disk I/O, or OS eject and device marker I/O; shutdown drains them via `Core::wait_in_flight` before `Core::close_store`. On macOS, `main` runs Tokio on worker threads and keeps the platform run loop on the main thread for media controls, stopping it last.

Runtime bounds (`apps/server/src/bounds.rs`): `MAX_CONNECTIONS = 128`, `MAX_SESSIONS = 64`, `MAX_SESSION_SLOW_CALLS = 6`, `MAX_SERVER_SLOW_CALLS = 32` (including detached calls), `HEADER_WAIT = 10s`, `STOP_GRACE = 5s`, `TICKET_LIFE = 10s`, `HUB_CALL_WAIT = 8s` (`HUB_DEVICE_WAIT = 90s` for `devices.eject`/`devices.forget`/`devices.formats`, `HUB_REBUILD_WAIT = 120s` for `history.setTimeZones`, `HUB_LOOKUP_WAIT = 600s` for `curation.lookup`, `identification.choose`, `identification.search` and `identification.editions`, and no fixed wait for `history.rebuild`, which relies on the uplink WebSocket heartbeat and the stop deadline).

### Server name

A name set via `--name`, `RITORNEL_NAME`, or `name` in `config.toml` (trimmed, 1–100 chars, no control chars) overrides stored and host names at every start. Otherwise the stored name stands, except the first-start `DEFAULT_NAME`, which adopts `platform::computer_name` (a test build stands in for it with `RITORNEL_TEST_COMPUTER_NAME`; see [Testing](#testing)). On startup and rename, a hub reconciles its `library.db` `server` row with `server.db`.

### Keeping a hub awake

A hub's idle-sleep policy lives in `server.db` (`server_setting` `link.awake`, changed via `server.setSettings` / `ritornelctl settings awake`) with three modes (`Awake`):

- **While active** (default, 30 minutes, max 1 week `Awake::MAX_MINUTES`; `0` means only while playing): keeps the machine awake while a linked server or external player plays or has made an active call within the window.
- **Always:** Keeps awake while the server runs.
- **Never:** Defers to OS sleep settings.

`awake::keeps_awake` excludes passive maintenance/polling calls (`server.hello`, `events.subscribe`, `link.ping`, `players.list`) from activity; a playing heartbeat holds for 30 seconds. Only `serve` requests OS sleep inhibition (`platform::stay_awake`), leaving the display free to sleep; tests evaluate the rule without holding OS power locks.

## Data directory

```text
<data-dir>/
  server.lock    exclusive lock held while running; contains the server PID
  server.json    endpoint, PID, server ID, contract version, min contract version
  preparing.json PID, coarse step, phase, and counts while a slow pre-listen phase runs
  credential     local session token, readable only by the OS user
  config.toml    optional startup settings read before opening databases
  server.db      server-local SQLite database (every server)
  library.db     library SQLite database (hub only)
  logs/          daily JSON-line log files
  cache/         covers/, pictures/, transcodes/, and tmp/ for staging
  backups/       pre-migration rollback copy when --backup-dir is unset or unwritable
  imports/       dry-run staged streams, cleared at every start
  discs/         local drive and rip state in builds with the discs feature
    profiles/    drive measurements and overrides keyed by physical drive
    work/        one directory per rip with manifest.json and generations/
    results/     terminal result JSON and retained rip logs
    quarantine/  invalid profiles, damaged work and work for another library
    cache/       drive-offset table and its integrity metadata
```

The data directory must live on a local filesystem (SQLite WAL shared memory and OS locks are unreliable on network shares). Master music folders may live on network mounts; missing, empty, or identity-changed roots are treated as offline so scans skip them without dropping locations.

`HeldDir::take` creates `<data-dir>` (`0700` on Unix), acquires `server.lock`, refuses a `server.db` or `library.db` whose migration ledger this build does not know or cannot read (`check_schema`, which reads a database with no write-ahead log to replay as immutable, and one with a non-empty `-wal`, or with a path that is not UTF-8, in place and read-only, so the database and its log stay as they were and only SQLite's `-shm` index beside a database left with a non-empty `-wal` may be made or updated; a `-wal` that cannot be inspected is refused), clears stale `server.json`/`preparing.json`, checks secret-file modes (`credential`, `lastfm.env`), creates `logs/`, opens/creates `server.db`, and enforces `0600` permissions on `server.db` and `library.db`. Ephemeral directories (`cache/{covers,pictures,transcodes,tmp}/`, `logs/`, `backups/`, `imports/`, `server.lock`, `server.json`, `preparing.json`) do not need backing up; `imports/` is cleared at every start, and cover files are written in `cache/tmp/` and renamed atomically into `cache/covers/` without `sync_all` (readers verify JPEG SOI/EOI markers and the trailing newline on `.color` files, treating truncated files as a miss and replacing them atomically on re-render).

### Backups and pre-migration snapshots

On-demand backups never write inside `<data-dir>` (pre-migration snapshots may fall back to `<data-dir>/backups/`, below). Configure an existing external folder via `--backup-dir`, `RITORNEL_BACKUP_DIR`, or `backup_dir` in `config.toml` (must resolve outside `<data-dir>`). Each backup stages in a dotted temp directory and atomically renames to `ritornel-backup-<UTC-timestamp>/` (adding `-before-migration` or `-2`, `-3`, … on collisions), containing `server.db`, `library.db` (on hubs), `config.toml` (when free of credential references and <=1 MiB), `backup.json` (manifest v1 with IDs, schema/projection versions, `includesDerivedTables`, and SHA-256 digests), and `README.txt`.

- **Online snapshots and safety:** Dedicated read-only SQLite connections snapshot `server.db` and `library.db` sequentially without WAL sidecars while playback continues. On the backup copy, `server.db` clears `transcode_entry` and `picture_cache` (`backup = false` in `schema/tables.toml`), unbinds scrobbling before compacting and verifying; `library.db` requires settled catalog/derived/history state (otherwise returning retryable `library_settling`), retains derived tables (`includesDerivedTables: true`), and writes per-account Last.fm scrobble holds so restored hubs reconcile via import before scrobbling (`docs/internals/history.md`, `"Copied and restored data directories"`). Last.fm API credentials (`RITORNEL_LASTFM_API_KEY`, `RITORNEL_LASTFM_API_SECRET`, their `SCROBL_API_*` fallbacks, `lastfm.env`) and the credentials of the providers (their variables, `<provider>.token` and `<provider>.key` files) are never copied. Because the two files snapshot sequentially, an open listen in `server.db` already finished in `library.db` is reconciled on restore as a conflict with no resume. Paired writes in `apps/server/` route through `Core::writing_both*` (the single paired-write entry point on `Core`, with `Core::backups()` gated to tests), which a backup holds exclusively while it copies, so no backup holds one file's half of it: a root, a new library, a satellite's link and its name, a Last.fm sign-in, an eject, a sync run open (`open_sync_run`), and a sync epoch with the folder it binds. When `sources.add` or `images.import` inserts a new root in `server.db` and the paired `library.db` write fails, it performs a best-effort rollback of the newly inserted root via `ServerStore::remove_root` before releasing `writing_both` and `Stores::registering` (logging a warning if `server.db` itself fails during rollback). A Last.fm sign-in writes its account to `library.db` first, and then checks and keeps its receipt with the session in one `server.db` write, so neither writer waits on the other: a reused command ID is refused with no session or receipt kept, leaving at most the approved account, signed out.
- **Scan checkpoints** use the same entry point. After walking the root or reading a batch, the worker runs `ScanRun::commit`, `ServerStore::add_job_items`, and `ScanRun::save_progress` inside `Core::writing_both` so an online backup never captures `server.db` (job creation, walk totals, failed-file details, or replaced-file verdicts) behind `library.db`. Committed step receipts remain in `library_revision.result_json` rather than being pruned mid-scan.
- **Pruning:** After releasing the database-pair lock, the server keeps the 30 newest validated on-demand backups in its claimed folder, always retaining the just-written backup. Each candidate must match the canonical data-directory path and both `serverId` and `libraryId` of the server and library just backed up. The manifest must contain a valid `serverId` and an explicit `libraryId`. A null `libraryId` matches only a server with no local library, including a linked satellite. Pruning also checks the manifest version, `includesDerivedTables`, the regular-file inventory (allowing regular OS metadata files `.DS_Store`, `Thumbs.db`, and `desktop.ini` matched ASCII case-insensitively alongside `backup.json`, `README.txt`, and the manifest's files; AppleDouble `._*` and other unexpected files remain refused) and 64-hex SHA-256 digests. It refuses non-regular entries, missing required files, and unknown files, and leaves unrelated files, partial folders and backups from other data directories untouched. It deletes expired folders file by file (removing only the validated inventory, including any allowed OS metadata files) with `backup.json` last.
- **Path-owned backup folders (`ritornel-data-dir.txt`):** The first backup claims the folder by atomically creating plain UTF-8 `ritornel-data-dir.txt` (`OWNER_FILE`) holding the canonical `<data-dir>` path (stripping Windows `\\?\`; falling back, for legacy folders, to the earliest backup's `backup.json`, which names its data directory in `canonicalFrom`, or `from` when that is absent). A mismatched or ambiguous folder is never written: on-demand `server.backup` refuses with `backup_place_foreign` or `backup_place_unclear`, while pre-migration snapshots fall back to `<data-dir>/backups/` and record a status warning (refusing to start or migrate if `<data-dir>/backups/` is a symlink or escapes `<data-dir>`). A backup restored to a new path takes over the backup folder by editing line 1 of `ritornel-data-dir.txt` to the new path.
- **Pre-migration snapshots and reuse (`migration-backup.json`):** Before applying pending migrations to a non-empty database, startup copies both databases whole (without requiring settled projections)—falling back to `<data-dir>/backups/` when no `--backup-dir` is set or the configured folder cannot be written—and records `migration-backup.json`. A restart within 24 hours reuses that snapshot if IDs, starting/target schemas, committed server state, and library revision still match; local rollback copies still retry the configured `--backup-dir`. Startup removes the marker once stores open cleanly. `v0.2` does not migrate `v0.1` databases; see [`docs/internals/cutover.md`](cutover.md) for the clean-slate `v0.1`-to-`v0.2` cutover.

## External player discovery and streaming

A private-network hub (or one with `[[external_players]]` entries in `config.toml`) runs `ExternalDiscovery` (`apps/server/src/external/discovery.rs`), browsing `_linkplay._tcp.local.` over mDNS and sending SSDP `MediaRenderer:1` searches on private IPv4 interfaces (accepting WiiM/LinkPlay automatically, hiding multi-room slaves, and keeping unreachable players visible for a 30-second grace window). Satellites and loopback-only hubs never open multicast discovery sockets; loopback hubs still probe configured manual entries.

`StreamTokens` issues in-memory 32-byte capability tokens for `/v1/stream/{token}/{name}` (constant-time lookup, pinned to the renderer's IP for audio, checked against `FileFacts` with HTTP 409 on change, allowing paused transfers across the ordinary write deadline) and serves `cover.jpg` through the cover pipeline for any admitted peer. Releasing a track, IP change, or server stop revokes grants immediately and cuts off active transfers.

## Devices

A hub tends attached portable players and sync folders in `apps/server/src/devices/` (satellites tend none), coordinating engine planning ([`docs/internals/playback.md`](playback.md), `"Portable sync"`), device families ([`docs/internals/plugins.md`](plugins.md), `"Devices"`), and platform volumes ([`docs/internals/platforms.md`](platforms.md), `"Everywhere"`).

- **Threads, claims, and lock order:** `Tending` runs a watcher/re-plan thread (`ritornel-devices`) and a debounced event thread (`ritornel-device-events`, <=1 event per 250 ms per device); each read or sync runs on its own thread. A per-boot in-memory claim (`Device::claim`) serializes `reading`, `syncing`, and `ejecting` (refusing concurrent calls as `busy`), and a run's job ends in `server.db` before its claim is released. Lock order is strictly `Stores::registering` -> `Core::writing_both*` -> `Core::role_transition` -> `Slot::dispose_gate` -> `Slot::player` -> `Core::topology` (cloning `Arc<LibraryStore>` under a brief lock before SQLite work) -> `Core::sessions` / `Uplink::reach` (and, after releasing `Core::topology`, planning -> device state); nothing may take `Core::role_transition` or `Slot::player` while holding `Core::topology`, and `devices.addFolder`, `sources.add`, and `images.import` hold `Stores::registering` so overlapping or competing root registrations serialize.
- **Attaching and reading:** `attach::look` matches mounted volumes (serial/size/partition), MTP USB serials (`unsupported_driver` surfaced without retry spam on wrong Windows drivers), and sync folders; `Devices::forgetting` suppresses rediscovery of forgotten attached devices until disconnected. Live reads are strictly read-only: probe, marker verification, settling `sync_in_doubt`, signing `reads_needed`, ingesting logs (<=64 MiB; larger triggers `log_too_long`) or counters, and recomputing the in-memory preview (`SyncRuntimeState`); an attached device requires a successful live read before a new preview can be saved. `planRevision` advances monotonically in 512-revision CSPRNG-offset blocks backed by `sync.plan_revision_floor` in `server_setting` so revisions stay disjoint across restarts and backup restores. Persistent `skip` conflict choices live in `library.db` (`device_skip_choice`), while transient choices live in memory beside the preview; carrying out a conflict choice ends its `device_object` row in the same transaction so no choice runs twice.

### Sync runs

`devices.sync` validates `planRevision`, adoption, and cut rules, queues a `devices.sync` job, and runs it on a dedicated thread (`run::start_run`):

| Step | Behavior |
|---|---|
| Open & Read | `open_sync_run` (at most one open run per target), live read in the write session, and play ingestion recorded on the run. |
| Plan & Adopt | Recomputes plan against live state, checks `log_too_long`/`begin_again`/`does_not_fit`, atomically consumes matching in-memory preview (`consume_sync_plan`), freezes `sync_action` rows, and records `device_unmanaged` for newly adopted targets (refusals end as `not_started`). |
| Begin again | Baselines pre-existing play logs (`baseline_device_log`), opens a new `device_epoch`, records `root` (`kind = 'sync'`) for folders, and writes the marker. |
| Copy & Finish | Clears `.part` files, issues bounded windows (`SYNC_WINDOW` transfers via `TranscodePool::prepare_window` with adaptive warmer headroom, or 32 removes/retags) after committing `sync_window` expectations (including `CarryUsage` on counter-based replaces and master verification before removes), then flushes, writes `expected_marker` and marker, and records the outcome. |

A failed transfer is settled against actual device state (`settle`); `Detached` ends the run as `cut_off`, out-of-space skips remaining adds, and five consecutive systemic prepare/write failures stop the run (`failed_in_part`). `jobs.cancel` stops cleanly as `stopped`; server stop marks `cut_off`; startup runs `close_open_sync_runs` and `fail_jobs_left` before tending devices because open runs are never resumed. Eject (`capabilities.eject`, mounted volumes only) holds the whole disk (`Core::hold_disk`), records `Eject::Begun`/`Eject::Done` in `command_receipt`, and stamps `device.ejected_at_ms`. `DevicesRun` injects real or test volumes/MTP hosts; a run with `--no-volumes` has neither host, so it watches, lists and syncs none of the machine's own players or cards.

## CD drives

With the `discs` feature, `apps/server/src/discs/` owns the drive snapshots and workers. `discs_store/` keeps profiles and workspaces in `<data-dir>/discs/`. The output folder holds the staged and published albums, so publishing a directory does not require a move across filesystems. The [ripping guide](ripping.md#the-servers-part) describes retry, publication and import.

**Job handoff.** The general runner in `jobs.rs` claims `discs.lookup`, `discs.rip`, `discs.keep`, `discs.calibrate` and `discs.verify`. It hands each to `discs::start_job` on a dedicated thread. This leaves the runner free to process the library scan a published rip waits for. `jobs.cancel` signals the worker or releases the reservation for an unclaimed job.

**Startup recovery.** In `server.rs`, `fail_jobs_left` closes those five kinds of job even in a build without drive support. With the feature enabled, `discs::reconcile_on_startup` opens `DiscsStore`, reconciles profiles and, when a library is present, reconciles its workspaces against committed generations and publication targets. Only then does `requeue_jobs_of_other_runs` requeue other work. Restarting the server cannot replay a drive command against a different disc.

## Transcode cache

See [`docs/internals/transcoding.md`](transcoding.md) for profiles, verification, and download routes.

`TranscodeCache` (`ritornel-transcode`) stores content-addressed audio encodes in `cache/transcodes/<2-hex>/`, keyed by audio hash, encoder build, profile, and DSP inputs; tagged copies are built ephemerally in `cache/tmp/` per transfer and deleted when leases drop. Producers sync into a private `transcode-*.part` folder before publishing under the cache's publication lock and recording byte size and full/sampled BLAKE3 digests in `server.db` (`transcode_entry`, `present = 1`). In-flight pins live in memory (`PinTable`); startup sweeps abandoned staging/transfer folders, unknown codecs, and unindexed files.

LRU eviction runs before publication and on pin release to stay within the byte budget (default 10 GiB, independent of satellite `cacheBudgetBytes`), marking evicted rows `present = 0` to keep size hints for up to 65,536 keys. Each server owns one `TranscodePool` (up to cores - 1 worker threads, min 1) plus a dedicated cache lookup/unpin thread; concurrent waiters share one flight and pin, cancelling and reaping the encoder child only when the last waiter leaves. All file I/O, encoding, tagging, and hashing run outside the publication lock and outside SQLite transactions.

## Storage split

Two WAL-mode SQLite files cannot commit atomically together, so library-portable state lives in `library.db` (catalog, evidence, audio assets, roots, history, ratings, `library_meta`, `server` registry, `library_revision`, portable sync) and machine-local state lives in `server.db` (`server_identity`, local `root` paths, `session`, `hub_link`, `service_session`, per-player `queue_entry`/`playback_session`, `observation_outbox`, `command_receipt`, `job`/`job_item`, `server_setting`, `transcode_entry`, `picture_cache`, `provider_pause`, `provider_wait`, `provider_attempt`). See [`docs/internals/schema.md`](schema.md) for the exhaustive table inventory and `schema/tables.toml` classification.

Before opening `library.db` for writing, startup verifies `library_meta.hub_server_id` and `library_id` on a read-only connection so a refused database is left byte-for-byte untouched. File locations store named roots plus relative paths in `library.db`, while absolute paths live only in each machine's `server.db`.

## SQLite

Both stores open SQLite through `crates/ritornel-store/src/sqlite.rs`:

- **Pinned bundled SQLite:** Links bundled SQLite via pinned `rusqlite` and asserts `SQLITE_VERSION` (`"3.54.1"`) on startup.
- **Serialized writer + lazy reader pool:** Each database has one dedicated `Writer` thread fed by a bounded queue and up to `READERS = 4` lazy `SQLITE_OPEN_READ_ONLY` connections (`Reader`). Every write runs inside `catch_unwind`, rolling back any open transaction on panic (`Error::WriterPanicked`) or exiting non-zero if rollback fails. File-backed writers run `PRAGMA optimize = 0x10012` after migrations on startup, and clean close runs `PRAGMA optimize` and `PRAGMA wal_checkpoint(TRUNCATE)` after readers drain.
- **Pragmas and permissions:** Every connection sets `foreign_keys = ON`, `recursive_triggers = ON`, `busy_timeout = 5000`, `temp_store = MEMORY`, `cache_size = -65536`, a 256-entry prepared statement cache, `SQLITE_OPEN_NO_MUTEX`, and omits `SQLITE_OPEN_URI`. Readers set `query_only = ON` (and `mmap_size` on disk); writers verify migrations before setting `journal_mode = WAL`, `synchronous = FULL`, and `journal_size_limit`. Tables are `STRICT`, `server.db` enforces `0600` on Unix, bulk writes batch (500 files per transaction), and manual inspection uses `sqlite3 -readonly`.
- **Ops isolation (`OpsConnection`):** `ServerStore::ops_table` (`crates/ritornel-store/src/ops.rs`) runs fixed-template `ORDER BY rowid` queries over `ops_public_columns` backed by a `SQLITE_DENY` authorizer generated from `schema/tables.toml` that blocks all five `secret_*` columns, `sqlite_schema`, `PRAGMA`, `ATTACH`, writes, DDL, and non-`count` functions. `LibraryStore::ops_table` likewise hides `library_revision.result_json` from a session without `folders:manage` where the receipt can name a host path (`sources.add`). Without `folders:manage`, both stores also hide every receipt's `request_fingerprint` (`library_revision` and `command_receipt`), since it hashes the params and would confirm a guessed path, and refuse these columns as filters.
- **Typed row decoding:** `crates/ritornel-store/clippy.toml` bans direct `rusqlite::Row::get`/`Row::get_ref`; queries use `sql_row!`/`SelectSpec` or `sql_row::scalar`.

### Migrations

Migrations (`crates/ritornel-store/src/migrate.rs`) are append-only numbered SQL files recorded in `schema_migration` with SHA-256 checksums:

- A shipped migration is never edited; startup refuses databases with mismatched checksums or newer schema versions.
- `server.db` runs numbered migrations under `crates/ritornel-store/migrations/server/` (`0001_initial.sql`, `0002_server_typed_columns.sql`, `0003_picture_cache.sql`, `0004_provider_state.sql`; 18 tables, verified against `schema/tables.toml` by `scripts/check-schema.py`).
- Startup takes a pre-migration snapshot before migrating any non-empty database.
- Every `library.db` base table carries a non-null integer `rev` column except `schema_migration` and virtual `search_text` (verified in `schema_snapshot.rs`).

## Commands, receipts, and revisions

Ritornel uses ordinary SQLite tables with idempotent command receipts and per-transaction revision stamps rather than event sourcing:

- **Library commands (`LibraryStore::write`):** Each mutation carries a client-minted `Command` (`id` + SHA-256 `Fingerprint`). Inside one `library.db` transaction, an exact hit replays the stored result, a fingerprint mismatch fails, and a miss increments `rev`, stamps modified rows, and inserts a permanent `library_revision` row (historical rows whose `result_json` was cleared keep their command identity). Rejected calls write no receipt. The transaction declares its resolver input scope and initial visible domains with `WriteRequest::scoped`. It can add domains with `Write::touch` as it discovers changes. Portable-sync bookkeeping and delivery queue updates leave the resolver current. Re-deriving plays marks `STATS` in the same commit.
- **Server-local commands:** Mutations to `server.db` commit state and `command_receipt` in one transaction (idempotency never spans two files). `prune_receipts` drops server-local receipts older than 30 days on startup and every 256 receipts, preserving receipts with `retained = 1` (covering `link.renew`, pending moves with `pending_move_json`, active handoff take snapshots, and each player's latest `link.handoff.load`) and job receipts whose `job_id` references an active job.
- **Post-commit events:** WebSocket events fire only after commit; reconnecting clients reconcile via library revision rather than assuming lossless delivery.

## Jobs and outbox

- **Outbox (`observation_outbox` in `server.db`):** Combines open listen staging (`ended_at_ms IS NULL`, at most one open row per player via `observation_outbox_open`) with post-close delivery (`next_attempt_at_ms IS NOT NULL`). Finishing a track closes the row and schedules delivery in one transaction. The delivery worker ingests locally into `library.db` or delivers from satellites via `link.observation` (deduplicated by endpoint + source key), removing rows only once the hub has answered (at-least-once delivery), with bounded exponential backoff up to `MAX_BACKOFF_MS` (5 minutes), reschedules transient rows when the hub reconnects (`Core::reschedule_deliveries`), and quarantines permanent payload rejections and staged rows it cannot read by setting `quarantined_at_ms`; a destination's own failure, its corruption included, is retried. `ritornel-server outbox` (`list`, `export`, `retry`, `discard`, taking `server.lock` while stopped) inspects or manages stuck rows.
- **Jobs (`job` in `server.db`):** Background work (scans, imports, Last.fm syncs) runs on a dedicated worker thread (`apps/server/src/jobs.rs`) independent of connected clients, deduplicated by `(kind, dedupe_key)`, claimed under `boot_id`, checkpointing progress roughly every second (`SAVE_EVERY = 1s`). `ServerStore::start_job_upgrading` upgrades queued/running job params atomically (`Error::JobEnding` if canceling). Device sync jobs are claimed here and handed to their own thread ("Sync runs"), and the hub's own online lookups are no jobs (["The reconciler" in `docs/internals/plugins.md`](plugins.md#the-reconciler), ["How credits are fetched" in `docs/internals/album-credits.md`](album-credits.md#how-credits-are-fetched)).
- **No transactions across I/O; crash recovery and cancellation:** Workers perform file and network I/O outside transactions and commit batches under deterministic step command IDs. Startup requeues resumable jobs claimed by older `boot_id`s to resume from checkpoints via command receipts. `jobs.cancel` sets `cancel_requested_at_ms` and updates the active-cancel set before returning; job writes check `JobCancel` inside `BEGIN IMMEDIATE` before mutating, and `ServerStore::finish_job` never turns a canceling job into `succeeded`.
- **An end that cannot be saved:** Nothing else ends a job or a device's sync run, and while one is open no other like it can start. So where the write that ends it fails, as on a full disk, it is made again each second until it is saved or the server stops (`until_saved` in `apps/server/src/jobs.rs`). What a stop leaves, the next start settles.

## Record health

`crates/ritornel-history/src/record_health.rs` surfaces ingestion and scrobbling problems in `ritornelctl status` and Settings: failing outbox deliveries (`failing_deliveries`), failed `lastfm.sync` jobs since the last success (`failing_jobs`), refused Last.fm sessions (`session_refused`), and uncorroborated `unknown`/`withdrawn`/`refused` `history_delivery` rows (`lost_scrobbles`, excluding `unknown` rows queued for resend). `health.dismiss` (`ritornelctl status --dismiss`) stores a monotonic dismissed library revision and the last 64 command IDs in `server_setting` (`health.dismissed`).

## Configuration and logging

Startup options in `apps/server/src/config.rs` take precedence in the order **CLI flag → `RITORNEL_*` environment variable → `config.toml`**, ahead of saved settings and built-in defaults. `config.toml` uses `#[serde(deny_unknown_fields)]` and holds only startup settings:

| Setting | Flag | Env var | Default |
|---|---|---|---|
| Listen address | `--listen` | `RITORNEL_LISTEN` | `127.0.0.1:4747` (fallback: OS port); or `private:<port>` |
| Log level | `--log-level` | `RITORNEL_LOG_LEVEL` | `info` |
| Backup folder | `--backup-dir` | `RITORNEL_BACKUP_DIR` | None (backups disabled until set) |
| Folder for rips | `--rips-dir` | `RITORNEL_RIPS_DIR` | `Ritornel Rips` in the account's `Music` folder (see the [ripping guide](ripping.md)) |
| Server name | `--name` | `RITORNEL_NAME` | None (stored name, or computer name over default) |
| Transcode workers | `--transcode-workers` | `RITORNEL_TRANSCODE_WORKERS` | Available cores minus one, minimum one |
| Transcode cache budget | `--transcode-cache-budget` | `RITORNEL_TRANSCODE_CACHE_BUDGET` | `10 GiB` |
| Named encoder profiles | `--transcode-profiles` | `RITORNEL_TRANSCODE_PROFILES` | Built-in profiles |
| Satellite master cache budget | `--cache-budget` | `RITORNEL_CACHE_BUDGET` | `2 GiB` |
| Player volume curve | `--volume-curve` | `RITORNEL_VOLUME_CURVE` | `cubic` (`cubic` or `log`) |
| Online lookups | `--no-lookups` for one run (`lookups.enabled` in the file) | `RITORNEL_NO_LOOKUPS` | On (`true`) |
| MusicBrainz | None (`lookups.musicbrainz` in the file) | None | On (`true`) |
| Discogs | None (`lookups.discogs` in the file) | None | On (`true`) |
| Cover Art Archive | None (`lookups.coverartarchive` in the file) | None | On (`true`) |
| iTunes | None (`lookups.itunes` in the file) | None | On (`true`) |
| iTunes by artist and title | None (`lookups.itunes_names` in the file) | None | On (`true`) |
| Fanart.tv | None (`lookups.fanarttv` in the file) | None | On (`true`) |
| TheAudioDB | None (`lookups.theaudiodb` in the file) | None | On (`true`) |
| Wikimedia Commons | None (`lookups.wikimedia` in the file) | None | On (`true`) |
| Identification policy | None (`[identification.policy]`) | None | The [shipped policy](identification.md#the-policy) allows guarded attachment by ID, table of contents and name. Each step accepts `outcome = "ask"`. |
| Cover policy | None (`[artwork.policy]`) | None | The shipped policy |
| Covers by suggested matches | None (`artwork.suggested_covers` in the file) | None | Off (`false`) |
| Portrait and header policies | None (`[artwork.portrait_policy]`, `[artwork.header_policy]`) | None | The shipped policies |
| Credited people's portrait policy | None (`[artwork.person_policy]`) | None | The shipped policy |
| MusicBrainz server | None (`musicbrainz.url` in the file) | None | `https://musicbrainz.org/ws/2` |
| MusicBrainz pace | None (`musicbrainz.pace_ms` in the file) | None | `1100` milliseconds |

Only a hub uses the last sixteen. With lookups on, which they are when the file does not say, it sends release IDs from tags, disc IDs, tables of contents, and the titles and artists of albums that those do not settle to MusicBrainz. It then asks who made each album by the ID of the release that it is matched to, and with a token also Discogs, by the IDs of its editions there (["How credits are fetched" in `docs/internals/album-credits.md`](album-credits.md#how-credits-are-fetched)). For an album without art of its own, or with only a small cover, it asks the Cover Art Archive by MusicBrainz IDs, and iTunes by barcode and then by the album's artist and title (["How pictures are fetched" in `docs/internals/artwork.md`](artwork.md#how-pictures-are-fetched)). For portraits and headers of artists it asks MusicBrainz, Fanart.tv, TheAudioDB, Wikidata, Wikimedia Commons and Discogs, by IDs alone (["Portraits and headers"](artwork.md#portraits-and-headers) there). While a client has an album in view, it asks the same services but Fanart.tv about the people in them (["People that an album credits"](artwork.md#people-that-an-album-credits) there). What each does is in ["Online lookups"](identification.md#online-lookups) and ["The MusicBrainz server"](identification.md#the-musicbrainz-server) in `docs/internals/identification.md`.

`--data-dir` / `RITORNEL_DATA_DIR` selects `<data-dir>` before reading `config.toml`; `--output` (`default`, `null`, `none`) selects audio output.

Four switches isolate one run, so that a second server can run beside another on the same machine, such as one rehearsing on a copy of a library. Start such a server with all of them. Each is on with its flag, or with its variable set to `1` or `true` (in any case, such as `TRUE`); `0`, `false` (in any case) or empty leaves it off, and any other value is refused (`ConfigError::Switch`). None is a `config.toml` key or a `server.settings` field.

| Switch | Flag | Env var | Effect |
|---|---|---|---|
| No watch | `--no-watch` | `RITORNEL_NO_WATCH` | Skips automatic folder watching and rescans for this run. The stored watching preference is preserved. |
| No lookups | `--no-lookups` | `RITORNEL_NO_LOOKUPS` | No album is looked up online, nor who made it, nor its cover, whatever `lookups.enabled` in `config.toml` or a call says. What was decided before is checked all the same. |
| No volumes | `--no-volumes` | `RITORNEL_NO_VOLUMES` | No `SystemVolumes` or `SystemMtp` host: the machine's mounted players, cards and USB players are not watched, listed or synced to |
| No media session | `--no-media-session` | `RITORNEL_NO_MEDIA_SESSION` | The player is not shown in Now Playing, MPRIS or the media transport controls, and takes no media keys |

Logs (`apps/server/src/logs.rs`) write daily-rotated JSON lines (`server.YYYY-MM-DD.jsonl`) under `<data-dir>/logs/` with `boot_id` and correlation IDs, never logging secrets. Startup and UTC day rollover keep 14 days (today + 13) and prune oldest closed files to <=100 MiB (always keeping the active file). A panic hook logs payload, thread, location, and backtrace.

### Settings

`server.settings` (`ritornelctl settings`) returns typed server settings (`name`, `awake`, `cacheBudgetBytes`, `listen`, `logLevel`, `backupDir` and optional `ripping` on a hub with CD support) with their `SetBy` provenance (`default`, `file`, `environment`, `flag`, `call`). `server.setSettings` changes `awake` and, on a hub with CD support, `ripping` (committed with its receipt via `ServerStore::change_once`). Satellites answer `server.settings`/`server.setSettings` locally, omit `ripping`, refuse `ripping` changes with `unsupported` (`hub_only`), and both calls are blocked from link sessions. What the hub asks online (`[lookups]` and `[musicbrainz]` in `config.toml`) is not among them: `providers.list` gives it with the same provenance, and `providers.set` changes what neither a flag, a variable nor the file sets (["Providers" in `docs/internals/contract.md`](contract.md#providers)).

**Ripping defaults.** The `[ripping]` section of `config.toml` accepts `output_dir`, `rip_mode`, `output_format`, `flac_compression`, `gap_mode`, `compute_replaygain`, `deemphasize`, `write_cue`, `write_log`, `strict_edges`, `auto_lookup`, `eject_after_rip` and `naming_template`. For each field, the file overrides the saved `server_setting` entry `"discs.ripping"`, which overrides the built-in default. A new rip defaults to secure extraction, FLAC with best compression, appended gaps, ReplayGain, CUE and log output, automatic lookup and automatic naming. De-emphasis, strict edges and automatic eject default to off.

**Output folder.** The first configured value wins in this order — `--rips-dir`, `RITORNEL_RIPS_DIR`, `[ripping]`'s `output_dir`, top-level `rips_dir`, saved `outputDir`, then `Music/Ritornel Rips` under the account's home directory. The path must be absolute. Without `Permission::FoldersManage`, the server omits `ripping.outputDir.value`, retains `setBy` and rejects changes to the path. A caller without that permission can use an existing folder covered by a library source. Creating the folder or registering a source requires the permission.

### Runtime and log diagnostics

- **`ops.runtime` (`ritornelctl ops runtime`):** Gated on `status:read` + `server:manage`. Reads outbox depths under a brief stores lock, then computes bounded `<data-dir>` storage breakdown (never external `backup_dir` or music roots), zero-I/O audio telemetry (`Player::output_runtime`), and satellite cache/link metrics. Passing `serverId` on a hub routes to a satellite over its presence socket (`Core::call_satellite`).
- **`ops.logs` (`ritornelctl ops logs`):** Gated on `status:read` + `server:manage` + `folders:manage` (logs can contain host paths). Reads recent entries in chronological order with default limit 100, max 500, 2 MiB reverse-scan cap, 64 KiB single-entry cap, and 512 KiB response budget (`truncated: true` when capped), supporting `minLevel`, `sinceAtMs`, and hub-to-satellite routing. Both `ops.runtime` and `ops.logs` are excluded from `from_a_link`.

## Build identity

`ritornel-server`, `ritornelctl`, and `ritornel-gpui` run `crates/ritornel-build` from their build scripts to emit `RITORNEL_VERSION_DISPLAY`, `RITORNEL_VERSION_COMMIT`, and `RITORNEL_VERSION_DIRTY`. Clean release tags matching the package version format as `0.2.0`; development builds format as `0.2.0+dev.<distance>.<8-hex>[.dirty]` (omitting distance when unreachable or ambiguous). Sandboxed builds override Git discovery via `RITORNEL_BUILD_COMMIT`, `RITORNEL_BUILD_TAG`, `RITORNEL_BUILD_DISTANCE`, and `RITORNEL_BUILD_DIRTY`. `mise run build-version` verifies workspace/desktop package version parity and exact `v*` tags.

## Workspace and tooling

- **One-way dependencies and budgets:** Enforced by `scripts/check-deps.py` (`mise run deps`) and `scripts/check-budgets.py` (`mise run budgets`); see [`ARCHITECTURE.md`](../../ARCHITECTURE.md).
- **Thin binary over library:** `apps/server` exposes library crate `ritornel-server` beneath minimal `main.rs` so tests run real listeners in-process with injected clocks, entropy, and fake media sessions.
- **Authoritative pins and portable CI:** `rust-toolchain.toml` pins Rust (read by `mise.toml` via `idiomatic_version_file_enable_tools = ["rust"]`); `mise.toml` pins Python, `ffmpeg`, `resvg`, `cargo-deny`, `cargo-hakari`, and `cargo-nextest`. Cross-platform Python checks in `scripts/` run identically on macOS, Linux, and Windows under `mise run check` (`desktop:check` uses `scripts/desktop.sh` or `scripts/desktop.ps1`).
- **Shared test features.** `crates/workspace-hack` gives Cargo the same third-party features across package selections so it can reuse builds. Add `workspace-hack.workspace = true` under `[dev-dependencies]` in each new main workspace member. Run `cargo hakari generate` after dependency changes and check the result with `mise run deps`. Avoid `cargo hakari manage-deps`, which moves the helper into normal dependencies.
- **Package builds.** Select the package when building a shipped binary. A whole-workspace build selects the helper itself and can enable test features. A cold test of one small package can also compile extra dependencies.

## Testing

- **Pure, in-memory, and in-process suites:** `ritornel-domain` runs pure unit/property tests; `ritornel-store`, `ritornel-catalog`, `ritornel-history`, and `ritornel-engine` test against SQLite's shared `memdb` VFS with injected `Clock`/`Entropy`; `apps/server/tests/` tests real listeners in-process and spawns `ritornel-server` for lock, crash, and owned-shutdown cases.
- **Deterministic timing:** Tests wait on events/conditions with backstop deadlines rather than sleeps (`scripts/check-test-sleeps.py` enforces `// sleep:` justifications; rules in [`AGENTS.md`](../../AGENTS.md)). Scratch directories use `tempfile`, and nextest's `ci` profile bounds tests to 5 minutes.
- **Test builds and shipped builds:** Two features of `ritornel-server`, off by default and in every shipped build, are on in every test build through the package's dev-dependency on itself. `test-hooks` reads the `RITORNEL_TEST_*` variables (`serve::apply_test_hooks`: a fast null output, loopback Last.fm, the machine's name, a scan's step size), keeps the crash tests' fail points, which abort the server where a crash would (`fail_point`), and has the MusicBrainz client send nothing beyond loopback. `invent` brings in `ritornel_engine::invent`, the hidden `invent` command and `serve --invent-churn`; `scripts/desktop.sh` builds the server with it for the desktop app's invented library. With `musicbrainz` it also brings the `identify` command, which only reads a library (see [`docs/internals/identification.md`](identification.md)). `invent` fills only a new data directory: it refuses one that has a `server.db` or `library.db`, or either's write-ahead log, once it holds the lock and before anything else there is opened, removed, created or closed to others (`HeldDir::take_if`). `scripts/check-shipped-server.py` (`mise run shipped-server`, and CI on the headless hub and arm64 player) checks that a shipped build holds no `RITORNEL_TEST_` name, refuses `invent` and `identify`, and starts with both isolation switches.
- **Test paths.** Cargo and nextest run each test in its package directory. Read fixtures relative to that directory so test binaries can move between checkouts. Tests that can regenerate snapshots use the runtime `CARGO_MANIFEST_DIR` so a different working directory cannot redirect writes.
- **Snapshots and fixtures:** `mise run schema` and `mise run contract` regenerate `schema/*.sql` and `contract/*`; CI tests fail on drift. `ritornel-diff on-demand` checks a whole-database restore against its stopped source, including the FTS5 index on both copies. See [Comparing an on-demand backup](cutover.md#comparing-an-on-demand-backup).

## Decisions

- **Single server binary owns all live storage and I/O.** Keeping `ritornel-engine` and `rusqlite` out of every client enforces the server boundary at compile time and prevents competing writers.
- **`ritornelctl` never opens SQLite directly.** All ordinary commands go through the running server's contract so locking, receipts, revisions, and live events stay consistent.
- **Device sync runs close at startup and never resume.** Session inventory vanishes with the process; only the last issued window needs settling against the device.
- **Two SQLite files rather than one.** Splitting `library.db` from `server.db` makes libraries portable without carrying machine-local keys, paths, or queues, while keeping atomic transactions within one file.
- **Ordinary tables with receipts and revision stamps, not event sourcing.** Durable domain facts are already append-only with tested rebuilds; a parallel generic event log would duplicate them.
- **`synchronous = FULL` on both WAL databases.** Pays one sync per committed batch so acknowledged writes and staged listens survive power loss.
- **Typed settings with provenance.** Returning named fields and `SetBy` keeps generated contracts and CLI output aligned and distinguishes call-set values from startup overrides.
- **External, path-owned online backups.** Keeping backups outside `<data-dir>` protects them from data-directory loss, read-only connections keep playback running, and `ritornel-data-dir.txt` prevents copied or scratch directories from mixing backups into the source folder.

## Later

- **Hub handoff:** Moving `library.db` between servers using `library_meta`'s hub pointer/epoch and `server` registry.
- **Scheduled backups:** Extending the `--backup-dir` runner to execute on a schedule.
- **HTTP health reporting:** Surfacing `record_health` state on the HTTP health route for unattended hub monitoring.

## Known limits

- The server does not start if `server.db` records a role that disagrees with what is there (a satellite with no hub link, a hub with a hub link, or a server with no role that has a hub link); no shipped call writes such a state, so only a database edited by hand reaches it.
