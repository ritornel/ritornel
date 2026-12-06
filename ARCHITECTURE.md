# Ritornel Architecture

Ritornel is a local-first music player built as a server and its clients. `ritornel-server` owns the library database, the audio pipeline, and the listening history; every client—the GPUI desktop app and `ritornelctl`—talks to it over a single local contract.

## Shape

```text
clients                          server
desktop app (GPUI) ──┐
                     ├─ contract (JSON-RPC over WS + HTTP media) ─► ritornel-server
ritornelctl        ──┘                                                ├── library.db (catalog, evidence, history)
                                                                      ├── server.db  (identity, playback, jobs, outbox)
                                                                      └── audio output & media session (optional)
```

Every client uses the same wire contract. The desktop app starts a bundled `ritornel-server` as a separate process (or connects to one already running) and has no in-process shortcut into the engine or database.

The server can also be built with MusicBrainz, portable sync and the full set of image formats (`--no-default-features --features musicbrainz,portable-sync,extra-image-formats`) as a headless Linux hub: no audio output, no media session, no Last.fm plugin, and no system library beyond libc. `library.db` and `server.db` already include a server identity, hub pointer/epoch, server registry, and delivery outbox so a library can be owned by one server while listens originate elsewhere.

## Workspace and dependency direction

The main Cargo workspace (`Cargo.toml`) holds the library crates, two binaries, and the unshipped `ritornel-migrate` tool. The desktop app (`apps/desktop`) is an excluded Cargo workspace of its own so the server and headless hub build without GPUI or any desktop library.

| Path | Role |
|---|---|
| `crates/ritornel-build` | Build-script dependency for all three binaries. Computes their display version from release tags or explicit build inputs. |
| `crates/ritornel-contract` | Every RPC call, event, and wire type, defined once (`methods.rs`). Generates `contract/contract.ts` and `contract/contract.json`. |
| `crates/ritornel-domain` | Pure logic: tag extraction, normalization, recording resolution, catalog projection, history derivation, scrobble matching, and copy selection. No I/O, clock, or SQLite. |
| `crates/ritornel-audio` | Probes audio streams, hashes packets, preserves raw tags, reads playback gain, decodes/resamples PCM streams with `FileFacts`, and decodes/scales cover artwork. |
| `crates/ritornel-store` | Pure-SQLite storage layer: connection pools, migrations, typed row decoding (`sql_row!`/`SelectSpec`), `ServerStore`, `LibraryStore`, jobs, links, service sessions, and `InvalidationSet`. No async runtime, audio, or networking. |
| `crates/ritornel-catalog` | Scanning, artwork, ReplayGain persistence, list queries, lookup, curation, statistics, and the resident catalog resolver. |
| `crates/ritornel-history` | Listening history, external imports, scrobble delivery, portable play logs and counters, ratings, export, and record health over `ritornel-store`. No async runtime, audio, networking, or `ritornel-engine` dependency. |
| `crates/ritornel-playback` | Player actor, queue/session persistence, listen staging/outbox, timekeeping, audio decoding/resampling, and output pipeline (`cpal` behind `audio-output`). No `ritornel-engine`, `ritornel-catalog`, `ritornel-history`, or networking. |
| `crates/ritornel-transcode` | Encoder profiles and probing, content-addressed derivative disk cache, worker pool, and ephemeral transfer packaging over `ritornel-store`, `ritornel-audio`, `ritornel-domain`, and `ritornel-contract`. No `ritornel-engine`, device crates, or platform audio dependency. |
| `crates/ritornel-engine` | Backups, portable sync, and wiring between the catalog, history, transcode, playback, and stores. No networking or audio output. |
| `crates/ritornel-client` | Shared Rust client: server discovery/launch and typed contract calls. |
| `crates/ritornel-source` | Traits and wire-independent types for optional external-source plugins (`HistorySource`, `Sink`, `Catalogue`). |
| `crates/ritornel-device` | Traits and transport-independent types for the portable players and folders a library is synced to (`DeviceDriver`, `DeviceSession`, and the capabilities a session hands out: `MountedStorage` or `ObjectDbStorage`, `PlayLogSource` or `PlayCounterSource`), and the session every mounted volume shares. |
| `crates/ritornel-device-rockbox` | Players running Rockbox as a device family, implementing `ritornel-device`. |
| `crates/ritornel-device-zune` | Microsoft Zune players over MTPZ as a device family, implementing `ritornel-device`. |
| `crates/ritornel-sync` | Portable sync: registers the device families a build drives (Zune behind its `mtp` feature) and re-exports `ritornel-device`, so the server names no family. |
| `crates/ritornel-lastfm` | Last.fm plugin implementing `ritornel-source` behind the server's `lastfm` feature. |
| `crates/ritornel-musicbrainz` | MusicBrainz plugin implementing `ritornel-source`'s `Catalogue` behind the server's `musicbrainz` feature. |
| `crates/ritornel-migrate` | `ritornel-migrate`, a tool that is not shipped: imports a stopped v0.1 install's databases into new v0.2 ones without changing the old ones, refusing what it cannot carry over whole and accounting for every row it reads. |
| `crates/ritornel-windows` | Safe wrappers around the few Win32 calls the standard library cannot make (byte-range locks, file identity, interrupt clock, hidden shutdown window, and, with its `media` feature, the system media transport controls). Empty on non-Windows. |
| `crates/ritornel-conformance-server` | Unshipped test-only synthetic peer fixture (`shipped = false`) for mixed-version contract tests against `ritornel-server` and `ritornel-client`. Never linked by shipped crates. |
| `apps/server` | `ritornel-server`: socket listener, auth/sessions, job runner, file watcher, media keys/Now Playing, and platform service integration. |
| `apps/ritornelctl` | Command-line client over `ritornel-client`. |
| `apps/desktop` | GPUI desktop app (`ritornel-desktop-gpui`), built on `ritornel-client` and `ritornel-contract`. |

Dependencies point strictly one way, enforced by `scripts/check-deps.py` in CI:

```text
ritornel-contract ◄── ritornel-domain ◄── ritornel-audio ◄── ritornel-catalog ◄── ritornel-engine ◄── ritornel-server
ritornel-contract ◄── ritornel-domain ◄── ritornel-store ◄── ritornel-history ◄── ritornel-engine ◄── ritornel-server
ritornel-store    ◄── ritornel-catalog, ritornel-migrate
ritornel-store, ritornel-audio ◄── ritornel-transcode ◄── ritornel-engine, ritornel-server
ritornel-store, ritornel-audio ◄── ritornel-playback ◄── ritornel-engine, ritornel-server
ritornel-contract ◄── ritornel-client ◄── ritornelctl, ritornel-desktop-gpui
ritornel-source   ◄── ritornel-history, ritornel-engine
ritornel-device   ◄── ritornel-history (optional feature), ritornel-engine (optional feature)
ritornel-device   ◄── ritornel-device-rockbox ◄── ritornel-sync ◄── ritornel-server (optional feature)
ritornel-device   ◄── ritornel-device-zune ◄── ritornel-sync (optional feature)
ritornel-source   ◄── ritornel-lastfm ◄── ritornel-server (optional feature)
ritornel-source   ◄── ritornel-musicbrainz ◄── ritornel-server (optional feature)
```

Key boundary rules:

- No client (`ritornel-client`, `ritornelctl`, `ritornel-desktop-gpui`) links `ritornel-engine`, `ritornel-playback`, `ritornel-catalog`, `ritornel-history`, `ritornel-transcode`, `ritornel-store`, `ritornel-audio`, or `rusqlite`.
- `ritornel-audio` depends directly on `ritornel-domain` for payload types and (behind its `confinement` feature, on Windows) `ritornel-windows` for handle-relative folder traversal. It has no SQLite, async runtime, or platform audio dependency.
- `ritornel-store` depends only on `ritornel-domain` and `ritornel-contract` among workspace crates. It has no async runtime (`tokio`), audio, or network dependency.
- `ritornel-catalog` and `ritornel-history` read ratings through `ritornel-store`. Neither depends on the other. The engine supplies the scanner with history matching and name reconciliation at library open.
- `ritornel-history` depends only on `ritornel-store`, `ritornel-domain`, `ritornel-contract`, `ritornel-source`, and (behind `portable-sync`) `ritornel-device` among workspace crates. It never depends on `ritornel-engine`, async runtimes (`tokio`), audio, or networking.
- `ritornel-transcode` depends only on `ritornel-store`, `ritornel-audio`, `ritornel-domain`, and `ritornel-contract` among workspace crates, with no `ritornel-engine`, device crates, or platform audio dependency.
- `ritornel-domain` does no I/O and never links `rusqlite`.
- The core engine never depends on any plugin crate (`ritornel-lastfm`, `ritornel-musicbrainz`, `ritornel-device-rockbox`, `ritornel-device-zune`, `scrobl`, `reqwest`), and among workspace crates a plugin depends only on `ritornel-source`, and a device family only on `ritornel-device` (plus `ritornel-windows` transitively on Windows).
- `ritornel-server` never depends directly on `ritornel-device`, `ritornel-device-rockbox`, or `ritornel-device-zune`: it reaches them through `ritornel-sync`, which depends on nothing else among workspace crates and which the engine never depends on.
- Every crate in the main workspace forbids `unsafe_code` except `ritornel-windows`.
- OS-specific code sits in a `platform` module per crate (one file per OS behind identical plain functions); no OS `cfg` appears outside it except in platform-specific tests. See [`docs/internals/platforms.md`](docs/internals/platforms.md).

## Core invariants

- **Servers own real resources.** Only `ritornel-server` touches SQLite databases, audio files, or audio output devices. One server holds an exclusive lock on a data directory at a time.
- **Two SQLite databases.** `library.db` holds the library (catalog, evidence, file locations, listening history, ratings); `server.db` holds server-local state (server identity, sessions, persisted playback queue, jobs, listen staging, outbox). Keeping them separate lets a library move cleanly between machines.
- **Durable vs. rebuildable.** Raw source payloads, owner curation decisions, raw history observations, ratings, and corrections are durable and never overwritten in place. Extracted claims, displayed metadata, FTS search indexes, and derived play events are rebuildable projections.
- **Current placement and append-only history.** A source item has at most one placement. A change to its recording or track rebinds listening history in the same transaction. Raw observations retain their source item.
- **Hands-off files.** Ritornel reads music files and never modifies, renames, or deletes them.
- **Migrations are immutable.** Once a numbered migration lands on `main`, it is never edited; schema changes add a new migration file and regenerate `schema/*.sql` (`mise run schema`).
- **Generated snapshots stay in sync.** `schema/library.sql`, `schema/server.sql`, `contract/contract.ts`, and `contract/contract.json` are generated from code and verified by tests in `mise run check`.

## Vocabulary

| Term | Meaning |
|---|---|
| **Server** | The `ritornel-server` process that owns databases, files, and audio output on one machine. |
| **Hub** | The single server allowed to write a library database (identified by a hub pointer and epoch in `library.db`). |
| **Client** | A program (`ritornel-desktop-gpui`, `ritornelctl`) talking to one server through the contract. |
| **Contract** | The single schema of JSON-RPC calls, events, and HTTP media endpoints defined in `ritornel-contract`. |
| **Core** | What every server installation includes: library, identity, history, playback, and the contract. |
| **Plugin** | An optional crate compiled behind a Cargo feature and trait (such as `ritornel-lastfm` behind `ritornel-source`). |
| **Recording** | One musical performance or mix. Remasters share a recording; remixes do not. |
| **Release / Release group** | A release is an album as published; a release group gathers editions of the same album. |
| **Track appearance** | A recording at a specific position on a release (or without a release for loose files). |
| **Source item** | One item reported by a source (a scanned file or an imported scrobble), with its raw payload kept by revision. |
| **Audio asset** | One distinct encoded audio stream, keyed by an audio-only BLAKE3 hash so retagging does not change identity. |
| **Listen** | A raw playback observation recorded by Ritornel's player (duration, ranges heard, start/end reason, context). |
| **Play event** | A derived, deduplicated play bound to a recording and judged by a versioned play rule. |

## Subsystem guides

Detailed guides for shipped subsystems live under `docs/internals/`:

- [`docs/internals/server.md`](docs/internals/server.md) — server lifecycle, data directory, backups, SQLite rules, receipts, jobs, record health, and testing.
- [`docs/internals/platforms.md`](docs/internals/platforms.md) — macOS, Linux, Windows, and headless hub support, OS boundaries, and platform decisions.
- [`docs/internals/contract.md`](docs/internals/contract.md) — wire schema, TypeScript generation, HTTP routes and tickets, JSON-RPC framing, list views, events, commands, and cover media.
- [`docs/internals/schema.md`](docs/internals/schema.md) — two-database split, durable vs. rebuildable tables, immutability triggers, ratings, revision stamping, and migrations.
- [`docs/internals/plugins.md`](docs/internals/plugins.md) — compiled-in plugin boundary (`ritornel-source`), `ritornel-lastfm`, `ritornel-musicbrainz`, device families (`ritornel-device`, the folder, `ritornel-device-rockbox`, `ritornel-device-zune`), and Cargo feature gating.
- [`docs/internals/playback.md`](docs/internals/playback.md) — audio pipeline, gapless transitions, copy selection, persisted queue, frame-counted listen recording, OS media sessions, and how a portable sync is planned.
- [`docs/internals/history.md`](docs/internals/history.md) — immutable observations, play derivation, monotonic timekeeping, indexed queries, play logs read from portable players, Last.fm sync/scrobbling, and portable export.
- [`docs/internals/corrections.md`](docs/internals/corrections.md) — sidecars kept with the audio, CD layouts and disc IDs read from them, MusicBrainz lookups behind the library's switch, the album and edition proposals worked out from them, and the answers that say yes or no to one, keep two albums apart, or undo another.
- [`docs/internals/identity.md`](docs/internals/identity.md) — read-only scanning, audio-only hashing, folder watching, normalization, recording resolution, catalog projection, and scrobble matching.
- [`docs/internals/transcoding.md`](docs/internals/transcoding.md) — encoder profiles, cached encodes, tagged copies made for one transfer, scanned ReplayGain, verification commands and link-session downloads.
- [`docs/internals/linking.md`](docs/internals/linking.md) — server identity, hub write guard, local owner credentials, sessions, tickets, media tokens, and listener transport bounds.
- [`docs/internals/desktop.md`](docs/internals/desktop.md) — GPUI desktop workspace, server discovery, frame and whole-page navigation, virtualized walls and cover loading, History/Lean back views, queue, Settings, and offscreen testing.
- [`docs/internals/cutover.md`](docs/internals/cutover.md) — `v0.1` to `v0.2` operator cutover runbook: pre-cutover drain, scrobble hold, scratch migration and offline restore verification, companion and fleet rollout ordering, and one-week rollback.
