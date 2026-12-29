# Cutover

This guide documents how a hub, its satellites, its portable players and its companion clients move from `v0.1` (contract v12, export format 5) to `v0.2` (contract v18, export format 6). `v0.2` starts from empty data directories rather than converting `v0.1` databases: `v0.1` is archived untouched, and `v0.2` is built up again from the music folders, Last.fm, Spotify's archive and the listener. The cutover only rolls forward: the archive is a permanent record of what only `v0.1` held, not a way back to `v0.1`.

See [`docs/internals/server.md`](server.md) for the data directory and backups, [`docs/internals/history.md`](history.md) for time zones, Last.fm, Spotify streams and export, [`docs/internals/linking.md`](linking.md) for pairing satellites, and [`docs/internals/playback.md`](playback.md) for portable sync.

## How it works

- **No mixed versions.** `v0.2` sets `MIN_CONTRACT_VERSION` to 18 (`crates/ritornel-contract/src/lib.rs`), above `v0.1`'s contract v12, so a `v0.2` server refuses `v0.1` clients and satellites, and a `v0.1` satellite cannot join a `v0.2` hub ("Hub and satellites" in `docs/internals/linking.md`). The hub, every satellite and every companion client move in one window.
- **No database conversion.** `v0.2` starts each database from its clean-slate initial migration (`crates/ritornel-store/migrations/{library,server}/0001_initial.sql`) plus subsequent `v0.2` migrations. A `v0.2` server started on a `v0.1` data directory finds migrations it does not know in the ledger and refuses to start (`Error::NewerSchema` in `crates/ritornel-store/src/migrate.rs`). It reads each ledger as soon as it holds the directory's lock, before it tidies `server.json` or `preparing.json`, reads `config.toml`, opens a log, takes a pre-migration backup or changes a file's permissions (`check_schema` in `crates/ritornel-engine/src/backup.rs`, called from `HeldDir::take`), so the refused directory is left as it was but for its `server.lock` file and, where a database was left with a non-empty `-wal`, SQLite's `-shm` index beside it. `v0.2` does not read a `v0.1` export either.
- **What carries over.** The `v0.2` library is scanned again from the same music folders. Listening history comes back from Last.fm (`lastfm.sync`) and from Spotify's extended streaming history (`ritornelctl spotify import`), and loved tracks from Last.fm. Star ratings, time zones, portraits, satellite links and portable players are set up again. Anything only `v0.1` held, such as plays that were never scrobbled, stays in the `v0.1` export and the archived data directories.
- **No duplicate scrobbles.** A new hub has no Last.fm session. Signing in leaves `service_session.scrobble_from_ms` unset, so scrobbling starts off, and `lastfm.setScrobbling` turning it on sets `scrobble_from_ms` to the current time (`coalesce(scrobble_from_ms, now)` in `crates/ritornel-store/src/service_session.rs`). Imported scrobbles and streams are `scrobble_import` and `stream_import` observations, whose derived `play_event` rows have `is_ours = 0` and are never delivered, and plays from before `scrobble_from_ms` are never eligible ("Last.fm" in `docs/internals/history.md`), so nothing already on Last.fm is sent again.

## Pre-cutover rehearsal

- Rebuild every binary you will deploy from the same release commit. Earlier v18 development builds are stale. On each server's target platform, run `python3 scripts/check-shipped-server.py <server-binary>`. It checks for test hooks and `invent` controls, verifies that help lists `--no-volumes`, `--no-media-session`, `--no-watch` and `--no-lookups`, and starts the server on loopback to check that it answers `GET /v1/descriptor` and shuts down cleanly. On each desktop target, run `python3 scripts/check-shipped-server.py --desktop <desktop-binary>` to verify that the executable contains no test controls.
- Rehearse with the verified release server in an empty scratch directory. Start it with `ritornel-server serve --data-dir <scratch> --no-volumes --no-media-session --no-watch --no-lookups --listen 127.0.0.1:0 --output none`.
- Run `ritornelctl ops` with the CLI from the same release as the hub it diagnoses. Diagnostic commands are guaranteed only at the same contract version.

## Archiving v0.1

On the running `v0.1` hub, before anything is stopped:

1. **Let queued listens arrive.** Stop playback on every satellite and on the hub first (`ritornelctl stop`, using `--on <player>` where needed): an open listen enters the outbox only when playback stops and closes it. Bring each satellite online and wait until `ritornelctl inspect runtime --on <satellite>` (and `ritornelctl inspect runtime` on the hub) shows `0 pending`, and note any server reporting `quarantined` listens for step 5. Attach each portable player whose setup is `ready` and whose `readPlays` setting is on once, so the hub reads its plays; attaching any other player reads none.
2. **Let scrobbles settle.** Wait until `ritornelctl lastfm status` shows nothing `pending` or `sending`, then run `ritornelctl lastfm scrobbling off`, so that `v0.2` imports from Last.fm everything `v0.1` sent.
3. **Export the record.** Run `ritornelctl export <folder>` (`history.export`, format 5). It writes a `ritornel-record-<timestamp>/` folder of plain JSON Lines, JSON and CSV that any program can read: every observation, rating, love, delivery and play `v0.1` held.
4. **Take a last backup.** Run `ritornelctl backup` into `v0.1`'s backup folder.
5. **Stop everything and keep it.** Stop the hub and each satellite (`ritornelctl server stop`, and `ritornel-server service uninstall` where one runs as a service). On each stopped server that reported quarantined listens, archive them with `ritornel-server outbox export --quarantined --data-dir <dir> > <file>`. Move each data directory aside: the desktop app opened from its icon uses the default data directory, and a `v0.1` directory left there makes every `v0.2` start fail until it is moved. Rename or make `v0.1`'s backup folder read-only so `v0.2` cannot write to it, and keep the data directories, the last backup and the export unchanged as the record of what only `v0.1` held.

## Starting v0.2

### Data directories and backups

Each `v0.2` server starts on a new, empty data directory and writes its backups to a new, empty backup folder that no `v0.1` server has used.

Start each server with `ritornel-server serve --data-dir <new-data-dir> --listen <address> --backup-dir <new-backup-dir>`, or, for one run as a service (`ritornel-server service install --data-dir <new-data-dir>`), with the `listen` and `backup_dir` keys in the new data directory's `config.toml`. The backup folder is an absolute path outside the data directory. The server starts without it, but it must exist by the first backup: the server does not create it, and a backup into a folder that is not there fails. Where the new data directory is not the default, each `ritornelctl` command against the `v0.2` hub below needs `--data-dir <new-data-dir>` or `RITORNEL_DATA_DIR`.

A service definition or `config.toml` carried over from `v0.1` takes the renamed cache settings: `--cache-budget` and `--transcode-cache-budget`, `RITORNEL_CACHE_BUDGET` and `RITORNEL_TRANSCODE_CACHE_BUDGET`, and `cache_budget` and `transcode_cache_budget`. A server started with `--cache-size` or `--transcode-cache-size` refuses it as an unknown argument, one whose environment still sets `RITORNEL_CACHE_SIZE` or `RITORNEL_TRANSCODE_CACHE_SIZE` refuses to start, and one whose `config.toml` holds `cache_size` or `transcode_cache_size` refuses it as an unknown key.

The first line of `ritornel-data-dir.txt` records the canonical path of the data directory that claimed the backup folder. A new hub at a different path is refused the folder (`backup_place_foreign`). A new hub at the same path can write there if it inherits the backup setting. Retention counts only validated on-demand backups with matching `serverId` and `libraryId`. A missing or null `serverId`, or a missing `libraryId` key, makes the backup ineligible. An explicit `libraryId: null` matches only a server with no local library. Backups from `v0.1` already lack the required `includesDerivedTables`, `canonicalFrom` and `digests` fields. A fresh `config.toml` and a distinct backup folder keep the `v0.1` archive separate. See "Backups and pre-migration snapshots" in `docs/internals/server.md`.

### Hub binary

The hub is built with the `lastfm` feature for the Last.fm import and scrobbling, and with `mtp` where it syncs USB MTP players such as the Zune. Both are in `ritornel-server`'s default features. A headless hub built with `--no-default-features` and only `artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats`, as CI's minimal hub is, has neither: `lastfm.status` returns `available: false`, and every other Last.fm call answers `unsupported` with the reason `not_built`. A hub that satellites join listens with `--listen private:<port>`.

### Rebuilding the hub

On the new hub, in this order:

1. **Create and scan.** `ritornelctl library create`, then `ritornelctl scan <folder>` for each music folder, and `ritornelctl images import <folder>` for a folder of artist portraits.
2. **Set the listener's time zones.** `ritornelctl history time-zones add <zone> [--from <YYYY-MM-DD>] [--until <YYYY-MM-DD>]` for each period (`history.setTimeZones`, stored in `listener.zone_periods_json`). `--from` is the first day in the zone and `--until` is the day after the last, so a period that ends on 31 March takes `--until <year>-04-01`. An imported scrobble is dated in the zone the listener was in that day, so `lastfm.sync` refuses with `no_time_zones` until a zone is set, and Spotify streams no zone covers are listed as problems in the dry run.
3. **Sign in to Last.fm and import.** Give the server `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET`, or a `0600` `lastfm.env` in its data directory (group or other access is refused on Unix whenever the file exists). The hub reads them only as it starts, so restart it after writing `lastfm.env` or setting the variables. Then run `ritornelctl lastfm signin` and `ritornelctl lastfm sync`. The sync imports the whole history and the loved tracks. Scrobbling stays off.
4. **Import Spotify's history.** `ritornelctl spotify import <archive>` stages the extended streaming history and prints the dry run, and `ritornelctl spotify apply <run>` applies it ("Spotify streams" in `docs/internals/history.md`).
5. **Rate again.** Star ratings are set again from a client, such as the desktop app (`library.setRating`); `ritornelctl` has no rating command. The `v0.1` export's `ratings.jsonl` lists them.
6. **Turn scrobbling on.** `ritornelctl lastfm scrobbling on` binds scrobbling to this machine and data directory and sends only plays from now on.
7. **Take the first backup.** `ritornelctl backup`, into the new backup folder.
8. **Check the first day.** After the first day on the new release, verify that `a write scoped to leave the catalog alone, changed it: rolled back` appears nowhere in the hub's log.

### Satellites

Each satellite starts on a new, empty data directory and joins the hub again: `ritornelctl link invite` on the hub (`--role personal` for a satellite that controls playback or writes to the library), then `ritornelctl link join --link-file -` on the satellite ("Hub and satellites" in `docs/internals/linking.md`). `ritornelctl link status` on the hub lists it once it answers.

### Portable players

A player that `v0.1` synced carries `v0.1`'s marker and files, which the new library has no record of. Attached to the `v0.2` hub, it is a new device (`setup = new`) whose first sync must begin again (`ritornelctl devices sync <device> --begin-again`, `check_adopt` in "Portable sync" of `docs/internals/playback.md`). Beginning again plans from no records, so `v0.1`'s files stay on the player as unmanaged files (`ritornelctl devices unmanaged <device>`) and take room. Wipe the player's music folder first, or format it, and sync it whole.

### Companion clients

Clients are updated to contract v18 with the servers. The browser console cannot sign in to a `v0.2` hub until console sign-in lands ([#439](https://github.com/ritornel/ritornel/issues/439)), so it cannot manage the hub during the cutover. A reverse proxy in front of the hub that passes cover requests matches `/v1/images/*` (`IMAGES` in `crates/ritornel-contract/src/lib.rs`), which replaces `v0.1`'s `/v1/art/*`.

## Verifying backups and restores

A backup is restored by stopping the server, putting the backup's `server.db`, `library.db` and `config.toml` (when present) into an empty data directory, and starting the server on it, as each backup's `README.txt` says. Last.fm API credentials are never in a backup: set `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET`, or place `lastfm.env`, in the restored data directory. A backup copies `library.db` whole, derived tables included (`"includesDerivedTables": true` in its manifest), and copies `server.db` with the tables `schema/tables.toml` marks `backup = false` cleared and scrobbling unbound (`copy_durable_server` in `crates/ritornel-engine/src/backup.rs`, which calls `service_session::unbind_copy`; pre-migration snapshots use `unbind_scrobbling`). A restored server has scrobbling off and bound to no place, and each Last.fm account waits under `scrobbling.held_until_import.<account>` in `library_setting` until its next import ("Copied and restored data directories" and "Last.fm" in `docs/internals/history.md`).

`ritornel-diff restore` (`crates/ritornel-diff`) checks a restore offline. It checks durable-only backups, whose `backup = false` tables are empty or left out. No shipped command produces such a backup today: an on-demand `ritornelctl backup` keeps `library.db` whole (`"includesDerivedTables": true`), so `ritornel-diff restore` cannot pass against it. Use `ritornel-diff on-demand` for that format, as described below. The tool reads three folders of stopped databases with no `-wal`, `-shm` or `-journal` file beside them:

```text
ritornel-diff restore --source <dir> --backup <dir> --restored <dir> [--expected <dir>] [--format json]
```

- `--source` is a copy of the data directory's databases taken after the server stopped, with nothing written between the backup and the stop. An on-demand backup cannot meet this: the server records it in `server_setting` under `backup.last` after the copy is taken.
- `--backup` is the backup folder.
- `--restored` is a scratch data directory restored from the backup, started once with `--backup-dir <scratch-folder> --no-volumes --no-media-session --no-watch --no-lookups --listen 127.0.0.1:0 --output none` and Last.fm credentials unset, then stopped.
- `--expected`, where given, holds the derived tables the restore should rebuild in place of the source's.

For every table `schema/tables.toml` marks `backup = true`, it compares the source with the backup, after applying the backup's own changes (the per-account holds and the unbound scrobbling), and the backup with the restored copy. Tables marked `backup = false` must be empty in the backup or absent from it, and the restored copy's rebuilt derived tables must match the source or `--expected`. A restored data directory has no `credential` file, so its first start revokes the local owner's `session` and issues a new one (`apps/server/src/credential.rs`), and `session` differs from the backup by that rotation. It also checks every input's schema against the shipped migrations and, on Unix, that the backup's and the restored copy's databases are `0600`. It exits 0 only when every check passes, and prints up to twenty mismatched keys per table.

### Comparing an on-demand backup

An on-demand `ritornelctl backup` is verified by comparing the hub it was taken from with a restored copy of it. The comparison holds only under these conditions:

- Let queued scans and the source's colour fill finish (`image.dominant_color` filled for every live picture with a measurable dominant colour). A restored copy runs the background colour fill on its one start, so taking the backup before the source's colour fill has finished (or from a pre-upgrade hub with unfilled colours) causes `ritornel-diff on-demand` to report mismatches in `library.image`, `library_meta`, and `library_revision`. The source hub is idle when the backup is taken: nothing is playing, no job is running, and nothing waits in `observation_outbox`. It is stopped cleanly after the backup and before the comparison, and nothing is written to it in between but the backup's own record: its `backup.last`, and the clearing of any earlier `backup.failed`.
- The source has looked for artists, albums and disc sets to join since the last change to its files, matches or corrections (["What the matches say" in `docs/internals/identity.md`](identity.md#what-the-matches-say)). It notes this in `library_setting` under `identity.reconciled`. The query below gives 1 for `has_looked` on its `library.db` when the note is of the library as it is, and it can be asked while the hub runs. It also gives the release and the match policy that the note was made by, which the hub has to run now: `program` is its version, and after a change of `[identification.policy]` the note counts only once `policy` differs from what it was before the hub started again. With another answer, or with none where the library has files, the hub has yet to look. A large library takes minutes, and a hub without lookups may not look by itself, as `ritornelctl curation stop-asking` wakes nothing: a restart has it look. A copy that was backed up before that looks on its one start, which `ritornel-diff on-demand` reports as mismatches in `library.library_setting`, `library_meta` and `library_revision` (a `library.reconcile` row). The same comes of another release of the program, and of another `[identification.policy]`: put the source's `config.toml` beside the restored databases where it changes that.
- The backup's `server.db` and `library.db` are restored into an empty scratch data directory, with no `credential` file. A server is started on it once with `--backup-dir <scratch-folder> --no-volumes --no-media-session --no-watch --no-lookups --listen 127.0.0.1:0 --output none` and Last.fm credentials unset, allowed to finish projecting (`catalog_revision` equal to `projected_catalog_revision` and `history_rebuild_pending` 0 in `library_meta`), and stopped cleanly.

The query for the note of the source hub:

```sql
SELECT json_extract(note.value_json, '$.catalog') = json_array(meta.catalog_revision,
         coalesce((SELECT rev FROM library_setting WHERE key = 'identity.versions'), 0))
   AND json_extract(note.value_json, '$.evidence') = json_array(
         (SELECT count(*) FROM release_identification),
         (SELECT coalesce(max(rev), 0) FROM release_identification),
         (SELECT count(*) FROM credit_document WHERE source = 'musicbrainz'),
         (SELECT coalesce(max(rev), 0) FROM credit_document WHERE source = 'musicbrainz'),
         (SELECT coalesce(max(id), 0) FROM curation_decision),
         (SELECT coalesce(max(rev), 0) FROM sidecar),
         meta.projected_catalog_revision) AS has_looked,
       json_extract(note.value_json, '$.program') AS program,
       json_extract(note.value_json, '$.policy') AS policy
FROM library_meta meta JOIN library_setting note ON note.key = 'identity.reconciled';
```

Run the verifier after both servers stop.

```sh
ritornel-diff on-demand --source ./stopped-source --restored ./stopped-restore
```

Add `--format json` for a machine-readable report. The command refuses directories with SQLite `-wal`, `-shm` or `-journal` sidecars and checks both schemas against the shipped migrations and `schema/tables.toml`. It compares every `backup = true` table in both databases, every derived library table, and `SELECT rowid, * FROM search_text`. It checks SQLite integrity and foreign keys on both sides, then copies the source server database and both libraries into a temporary directory. The scratch `server.db` contains the server signing key and any Last.fm session key. On Unix the temporary directory under `$TMPDIR` (or the system default) has mode `0700`. The verifier removes it on exit, but `kill -9` can leave it on disk. On each library copy it runs `INSERT INTO search_text(search_text) VALUES('integrity-check')` to check the full-text index against its stored text.

The report counts the rows that differ for each allowance observed. All other compared rows, including generated columns, must match exactly. A failed check gives a nonzero exit status.

| Table | What may differ in the restored copy |
|---|---|
| `server.service_session` | `scrobble_from_ms` and `scrobbling_place_json` are `NULL`. No other column changes (`service_session::unbind_copy` marks `scrobbling_place_json = 'null'` in the backup copy, which startup clears). |
| `server.server_setting` | On a hub's first backup, `backup.last` is present only in the source; on a repeated backup, the restored copy holds the earlier backup's `backup.last` and the source the new one. A `backup.failed` row that the backup cleared is present only in the restored copy. |
| `server.session` | The copied local-owner row gains `revoked_at_ms`, and exactly one new local-owner row is added (`apps/server/src/credential.rs`). |
| `server.command_receipt` | A receipt may be missing if `ritornel_store::jobs::prune_receipts` could have deleted it at startup. Every retained receipt must match in full. |
| `library.library_setting` | Each service account has one `scrobbling.held_until_import.<account>` row: created, or with its `sinceMs` and `rev` stamped again when the source already held one (its `takenAtMs` stays the earlier time). Any `scrobbling.restored.<account>` row is absent. |
| `library.artwork_display` | Every row that names a picture is gone: no backup has the downloaded pictures. The row of the files' own cover that a listener chose is as it was. That of a cover that a listener picked stays, without its picture and with the time and revision of the write that did it, unless a file that is there or an artist's portrait is the same one. |
| `library.artwork_lookup` | The row that says which picture the cache has for a cover that a listener picked is gone (`key_kind` is `picked`), unless a file that is there or an artist's portrait is the same one. |
| `library.artwork_offer` | Each row that was `stored` is `pending`, without its picture and with the time and revision of the write that did it. That of a cover that a listener picked is gone with its lookup, or stays with it as it was. |
| `library.image` | A picture that only downloaded covers had is gone, also one that a listener picked. |
| `library.library_meta` | `rev` is higher by 1 when the library named a downloaded picture, and by 1 when it has at least one service account. No other column changes. |
| `library.library_revision` | One `history.deliver` row is added when the library has at least one service account, and after it one `library.artwork` row when it named a downloaded picture. |

The restored server issues the owner credential, opens the library, then prunes receipts older than 30 days. It keeps link renewals, receipts referenced by handoff or move markers, and receipts for queued, running or canceling jobs. The server records no prune time. The verifier allows up to five minutes after the new owner session's `created_at_ms` for the library to open. A receipt that expires later still has to be present, however long after the restore the comparison runs.

`hold_sending` writes the holds and removes the post-restore windows in the backup's copy without touching `history_delivery` or adding a revision of its own; marks to send again are cleared per account (`unmark_restored`) when `release_hold` lifts that account's hold. The restored server's first start stamps the holds in one write (`opened_restored`), which is the first added revision. The one after it takes away the downloaded covers (["Lost pictures" in `docs/internals/artwork.md`](artwork.md#lost-pictures)). `restore_diff` in `apps/server/tests/integration/restore_diff.rs` builds a hub with two Last.fm accounts, scrobbling on, accepted and re-marked deliveries, a dormant hold, a post-restore window, a receipt that expires before the restore, an earlier backup, a failed one after it and a downloaded cover, and checks this list exactly.

## Decisions

- **Start empty instead of converting.** Collapsing the migrations lets `v0.2`'s schema be designed without carrying `v0.1`'s layout, and `v0.2` needs no code to read or convert a `v0.1` database.
- **Roll forward only.** There is no way back to `v0.1` once `v0.2` runs. The archive is kept as a record of what only `v0.1` held, and a `v0.2` server pointed at an archived `v0.1` data directory by mistake refuses it and leaves it as it was.
- **Last.fm and Spotify carry the history.** They hold the listening history outside Ritornel already, and importing them goes through the same paths as any new library, so `v0.2` needs no importer for `v0.1`'s own format.
- **Scrobbling off before archiving, and from now on after.** Settling and turning off `v0.1`'s scrobbling means everything it sent is on Last.fm for `v0.2` to import, and that an archived `v0.1` started by mistake sends nothing. `scrobble_from_ms` starting at the moment scrobbling is turned on means `v0.2` never sends a play Last.fm already has.
- **A separate backup folder for `v0.2`.** A new hub at the old data-directory path can still add backups to the archived folder. A distinct folder keeps the `v0.1` archive intact.
- **Verify a restore offline.** `ritornel-diff` reads stopped copies with immutable connections and changes nothing, so a backup can be checked on any machine without a running server.
