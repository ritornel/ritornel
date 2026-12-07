# Cutover

This guide documents how a hub, its satellites, its portable players and its companion clients move from `v0.1` (contract v12, export format 5) to `v0.2` (contract v18, export format 6). `v0.2` starts from empty data directories rather than converting `v0.1` databases: `v0.1` is archived untouched, `v0.2` is built up again from the music folders, Last.fm, Spotify's archive and the listener, and the archived `v0.1` stays ready to be put back.

See [`docs/internals/server.md`](server.md) for the data directory and backups, [`docs/internals/history.md`](history.md) for time zones, Last.fm, Spotify streams and export, [`docs/internals/linking.md`](linking.md) for pairing satellites, and [`docs/internals/playback.md`](playback.md) for portable sync.

## How it works

- **No mixed versions.** `v0.2` sets `MIN_CONTRACT_VERSION` to 18 (`crates/ritornel-contract/src/lib.rs`), above `v0.1`'s contract v12, so a `v0.2` server refuses `v0.1` clients and satellites, and a `v0.1` satellite cannot join a `v0.2` hub ("Hub and satellites" in `docs/internals/linking.md`). The hub, every satellite and every companion client move in one window.
- **No database conversion.** `v0.2` ships one collapsed migration for each database (`crates/ritornel-store/migrations/{library,server}/0001_initial.sql`). A `v0.2` server started on a `v0.1` data directory finds migrations it does not know in the ledger and refuses to open it (`Error::NewerSchema` in `crates/ritornel-store/src/migrate.rs`), so a `v0.1` data directory is never changed by `v0.2`. `v0.2` does not read a `v0.1` export either.
- **What carries over.** The `v0.2` library is scanned again from the same music folders. Listening history comes back from Last.fm (`lastfm.sync`) and from Spotify's extended streaming history (`ritornelctl spotify import`), and loved tracks from Last.fm. Star ratings, time zones, portraits, satellite links and portable players are set up again. Anything only `v0.1` held, such as plays that were never scrobbled, stays in the `v0.1` export and the archived data directories.
- **No duplicate scrobbles.** A new hub has no Last.fm session. Signing in leaves `service_session.scrobble_from_ms` unset, so scrobbling starts off, and `lastfm.setScrobbling` turning it on sets `scrobble_from_ms` to the current time (`coalesce(scrobble_from_ms, now)` in `crates/ritornel-store/src/service_session.rs`). Imported scrobbles and streams are `scrobble_import` and `stream_import` observations, whose derived `play_event` rows have `is_ours = 0` and are never delivered, and plays from before `scrobble_from_ms` are never eligible ("Last.fm" in `docs/internals/history.md`), so nothing already on Last.fm is sent again.

## Archiving v0.1

On the running `v0.1` hub, before anything is stopped:

1. **Let queued listens arrive.** Bring each satellite online and wait until its outbox is empty (`ritornelctl inspect runtime --on <satellite>`). Archive any quarantined listens with `ritornel-server outbox export --quarantined --data-dir <dir>` on the stopped satellite. Attach each portable player once so the hub reads its plays.
2. **Let scrobbles settle.** Wait until `ritornelctl lastfm status` shows nothing `pending` or `sending`, then run `ritornelctl lastfm scrobbling off`. A `v0.1` hub put back later sends nothing until scrobbling is turned on again, and `v0.2` imports from Last.fm only what `v0.1` already sent.
3. **Export the record.** Run `ritornelctl export <folder>` (`history.export`, format 5). It writes a `ritornel-record-<timestamp>/` folder of plain JSON Lines, JSON and CSV that any program can read: every observation, rating, love, delivery and play `v0.1` held.
4. **Take a last backup.** Run `ritornelctl backup` into `v0.1`'s backup folder.
5. **Stop everything and keep it.** Stop the hub and each satellite (`ritornelctl server stop`, and `ritornel-server service uninstall` where one runs as a service). Move each data directory aside, or leave it where it is if `v0.2` gets a new path, rename or make `v0.1`'s backup folder read-only so `v0.2` cannot write to it, and keep the data directories, the last backup, the export and the `v0.1` binaries unchanged for the rollback window.

## Starting v0.2

### Data directories and backups

Each `v0.2` server starts on a new, empty data directory and writes its backups to a new, empty backup folder that no `v0.1` server has used.

A backup folder belongs to one data directory by path, not by library: `ritornel-data-dir.txt` (`OWNER_FILE` in `apps/server/src/backup.rs`) holds the canonical path of the data directory that claimed it ("Backups and pre-migration snapshots" in `docs/internals/server.md`). A `v0.2` data directory at another path is refused `v0.1`'s folder (`backup_place_foreign`). A `v0.2` data directory placed on `v0.1`'s old path (including the default data-directory path) matches `ritornel-data-dir.txt`, so copying `v0.1`'s `config.toml` verbatim into it carries `v0.1`'s `backup_dir` and lets `v0.2` adopt that folder and prune `v0.1`'s backups among its own when trimming to the 30 newest. Write a fresh `config.toml` with a distinct `backup_dir`, and rename or lock `v0.1`'s backup folder against writes at archive time so the two sets of backups stay apart.

On Unix, if the hub reads Last.fm API credentials from `lastfm.env` in its data directory, set the file mode to `0600` (`chmod 600`) before starting the hub: `HeldDir::take` checks secret-file modes on startup and refuses a `lastfm.env` readable by group or others.

### Hub binary

The hub is built with the `lastfm` feature for the Last.fm import and scrobbling, and with `mtp` where it syncs USB MTP players such as the Zune. Both are in `ritornel-server`'s default features. A headless hub built with `--no-default-features` and only `musicbrainz,portable-sync,extra-image-formats`, as CI's minimal hub is, has neither: `lastfm.status` returns `available: false`, and every other Last.fm call answers `unsupported` with the reason `not_built`. A hub that satellites join listens with `--listen private:<port>`.

### Rebuilding the hub

On the new hub, in this order:

1. **Create and scan.** `ritornelctl library create`, then `ritornelctl scan <folder>` for each music folder, and `ritornelctl artists pictures <folder>` for a folder of artist portraits.
2. **Set the listener's time zones.** `ritornelctl history zone add <zone> [--from <YYYY-MM-DD>] [--until <YYYY-MM-DD>]` for each period (`history.setTimeZones`, stored in `listener.zone_periods_json`). `--from` is the first day in the zone and `--until` is the day after the last, so a period that ends on 31 March takes `--until <year>-04-01`. An imported scrobble is dated in the zone the listener was in that day, so `lastfm.sync` refuses with `no_zones` until a zone is set, and Spotify streams no zone covers are listed as problems in the dry run.
3. **Sign in to Last.fm and import.** Give the server `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET`, or a `0600` `lastfm.env` placed in its data directory before starting the hub, then `ritornelctl lastfm signin` and `ritornelctl lastfm sync`. The sync imports the whole history and the loved tracks. Scrobbling stays off.
4. **Import Spotify's history.** `ritornelctl spotify import <archive>` stages the extended streaming history and prints the dry run, and `ritornelctl spotify apply <run>` applies it ("Spotify streams" in `docs/internals/history.md`).
5. **Rate again.** `ritornelctl` has no star-rating subcommand, so restoring star ratings from `v0.1`'s `ratings.jsonl` goes through the desktop app or by calling `library.setRating` directly.
6. **Turn scrobbling on.** `ritornelctl lastfm scrobbling on` binds scrobbling to this machine and data directory and sends only plays from now on.
7. **Take the first backup.** `ritornelctl backup`, into the new backup folder.

### Satellites

Each satellite starts on a new, empty data directory and joins the hub again: `ritornelctl link invite` on the hub (`--role personal` for a satellite that controls playback or writes to the library), then `ritornelctl link join --link-file -` on the satellite ("Hub and satellites" in `docs/internals/linking.md`). `ritornelctl link status` on the hub lists it once it answers.

### Portable players

A player that `v0.1` synced carries `v0.1`'s marker and files, which the new library has no record of. Attached to the `v0.2` hub, it is a new device (`setup = new`) whose first sync must begin again (`ritornelctl devices sync <device> --begin-again`, `check_adopt` in "Portable sync" of `docs/internals/playback.md`). Beginning again plans from no records, so `v0.1`'s files stay on the player as unmanaged files (`ritornelctl devices unmanaged <device>`) and take room. Wipe the player's music folder first, or format it, and sync it whole. Wiping and resyncing replaces the player's `v0.1` marker and files with a `v0.2` epoch, so keep portable players disconnected during the rollback window unless their media is snapshotted beforehand or a fresh resync is acceptable on rollback.

### Companion clients

Clients are updated to contract v18 with the servers. A reverse proxy in front of the hub that passes cover requests matches `/v1/images/*` (`IMAGES` in `crates/ritornel-contract/src/lib.rs`), which replaces `v0.1`'s `/v1/art/*`.

## Verifying backups and restores

A backup is restored by stopping the server, putting the backup's `server.db`, `library.db` and `config.toml` (when present) into an empty data directory, and starting the server on it, as each backup's `README.txt` says. Last.fm API credentials are never in a backup: set `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET`, or place `lastfm.env`, in the restored data directory. A backup copies `library.db` whole, derived tables included (`"includesDerivedTables": true` in its manifest), and copies `server.db` with the tables `schema/tables.toml` marks `backup = false` cleared and scrobbling unbound (`copy_durable_server` in `crates/ritornel-engine/src/backup.rs`, which calls `service_session::unbind_copy`; pre-migration snapshots use `unbind_scrobbling`). A restored server has scrobbling off and bound to no place, and each Last.fm account waits under `scrobbling.held_until_import.<account>` in `library_setting` until its next import ("Copied and restored data directories" and "Last.fm" in `docs/internals/history.md`).

`ritornel-diff restore` (`crates/ritornel-diff`) checks a restore offline. It checks durable-only backups, whose `backup = false` tables are empty or left out. No shipped command produces such a backup today: an on-demand `ritornelctl backup` keeps `library.db` whole (`"includesDerivedTables": true`), so `ritornel-diff restore` cannot pass against it. Such a backup is checked instead by restoring it into a scratch data directory, starting a server on it with `--backup-dir` naming a scratch folder and Last.fm credentials unset, and comparing what that server reports with the source. The tool reads three folders of stopped databases with no `-wal`, `-shm` or `-journal` file beside them:

```text
ritornel-diff restore --source <dir> --backup <dir> --restored <dir> [--expected <dir>] [--format json]
```

- `--source` is a copy of the data directory's databases taken after the server stopped, with nothing written between the backup and the stop. An on-demand backup cannot meet this: the server records it in `server_setting` under `backup.last` after the copy is taken.
- `--backup` is the backup folder.
- `--restored` is a scratch data directory restored from the backup, started once with `--backup-dir` naming a scratch folder and Last.fm credentials unset, then stopped.
- `--expected`, where given, holds the derived tables the restore should rebuild in place of the source's.

For every table `schema/tables.toml` marks `backup = true`, it compares the source with the backup, after applying the backup's own changes (the per-account holds and the unbound scrobbling), and the backup with the restored copy. Tables marked `backup = false` must be empty in the backup or absent from it, and the restored copy's rebuilt derived tables must match the source or `--expected`. A restored data directory has no `credential` file, so its first start revokes the local owner's `session` and issues a new one (`apps/server/src/credential.rs`), and `session` differs from the backup by that rotation. It also checks every input's schema against the shipped migrations and, on Unix, that the backup's and the restored copy's databases are `0600`. It exits 0 only when every check passes, and prints up to twenty mismatched keys per table.

## Rollback

`v0.2` keeps nothing `v0.1` can open, so a rollback puts the archive back rather than carrying `v0.2`'s data over:

1. **Stop playback and drain outboxes.** Stop playback on every satellite and on the hub first (`ritornelctl stop`, using `--on <player>` where needed): an active listen stays open in `observation_outbox` (`next_attempt_at_ms IS NULL`) and does not show up in outbox depth (`outbox_depths` in `crates/ritornel-playback/src/store.rs`) until playback stops and closes it. Keep each satellite online until `ritornelctl inspect runtime --on <satellite>` (and `ritornelctl inspect runtime` on the hub) shows `0 pending`, and note any server reporting `quarantined` rows.
2. **Settle Last.fm deliveries and turn scrobbling off.** Check `ritornelctl lastfm status` on the `v0.2` hub for any `pending`, `sending`, or `unknown` deliveries. Wait until nothing is `pending` or `sending`; an `unknown` delivery got no answer from Last.fm and is confirmed only by a later `ritornelctl lastfm sync` ("Last.fm" in `docs/internals/history.md`), so reconcile or note any `unknown` rows before running `ritornelctl lastfm scrobbling off`.
3. **Export `v0.2`'s record.** Run `ritornelctl export <folder>` (`history.export`, format 6) on the running `v0.2` hub.
4. **Stop `v0.2` and export quarantined listens.** Stop each satellite and the hub (`ritornelctl server stop`), uninstall their services (`ritornel-server service uninstall` where one runs as a service), and—on any stopped server that reported quarantined observations—run `ritornel-server outbox export --quarantined --data-dir <dir>` (which takes the data directory lock and requires the server to be stopped). Move the `v0.2` data directories aside.
5. **Put `v0.1` back.** Reinstall the `v0.1` binaries and clients, move the archived `v0.1` data directories back to their paths, and restore `v0.1`'s backup folder to its original path and permissions (`ritornel-data-dir.txt` still names the hub's path).
6. **Resume.** Start the `v0.1` hub and satellites. Scrobbling is off, as it was left. Plays scrobbled from `v0.2` come back to `v0.1` with `ritornelctl lastfm sync`. Turn scrobbling on once that import has run, and it sends only plays from then on.

Portable players wiped and resynced under `v0.2` carry `v0.2`'s files and a new device epoch and marker that `v0.1`'s library does not recognize, so restoring the `v0.1` hub does not restore the player. Either keep portable players disconnected during the rollback window, snapshot their media and marker beforehand, or plan to wipe and resync them fresh against `v0.1` if rolling back.

## Decisions

- **Start empty instead of converting.** Collapsing the migrations lets `v0.2`'s schema be designed without carrying `v0.1`'s layout, and a `v0.1` data directory that `v0.2` never opens is a rollback that needs no downgrade code.
- **Last.fm and Spotify carry the history.** They hold the listening history outside Ritornel already, and importing them goes through the same paths as any new library, so `v0.2` needs no importer for `v0.1`'s own format.
- **Scrobbling off before archiving, and from now on after.** Settling and turning off `v0.1`'s scrobbling means everything it sent is on Last.fm for `v0.2` to import, and that a `v0.1` put back sends nothing by itself. `scrobble_from_ms` starting at the moment scrobbling is turned on means `v0.2` never sends a play Last.fm already has.
- **A separate backup folder for `v0.2`.** A folder is owned by a data directory's path, so `v0.2` sharing `v0.1`'s would either be refused or prune `v0.1`'s backups as its own.
- **Verify a restore offline.** `ritornel-diff` reads stopped copies with immutable connections and changes nothing, so a backup can be checked on any machine without a running server.
