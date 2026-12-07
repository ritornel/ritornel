# Cutover

This guide documents the operator procedure for cutting over a hub, its linked satellites, and companion clients from `v0.1` (contract v12, `library.db` schema 13, `server.db` schema 6) to `v0.2`, verifying migration and restore safety before switching production, and rolling back within the one-week fallback window without sending duplicate scrobbles.

See [`docs/internals/server.md`](server.md) for data-directory layout, backups, jobs, and sync runs, [`docs/internals/schema.md`](schema.md) for the two-database split and table invariants, [`docs/internals/history.md`](history.md) for Last.fm scrobbling, restore holds, and export, and [`docs/internals/linking.md`](linking.md) for satellite pairing and link tokens.

## How it works

Several shipped invariants govern a `v0.1` to `v0.2` transition:

- **Contract floor boundary:** `v0.2` raises `MIN_CONTRACT_VERSION` above `v0.1`'s contract v12 (`contract/version.toml`), so `v0.1` and `v0.2` servers and clients refuse to connect or pair across the boundary ("Hub and satellites" in `docs/internals/linking.md`). The hub, satellites, and companion clients move in one coordinated window.
- **Collapsed `server.db` layout:** `v0.2` collapses `server.db` to 14 `STRICT` tables (`schema/server.sql`), unifying `v0.1`'s `listen_staging` and `outbox` into `observation_outbox`, marking the local owner session with `session.is_local_owner`, and recording open ejects in `command_receipt` rather than `sync_eject_open` ("Two-database split" in `docs/internals/schema.md`).
- **Backup isolation and scrobble safeguards:** `apps/server/src/backup.rs` binds each backup directory to one canonical data directory via `ritornel-data-dir.txt` (`OWNER_FILE`) and refuses writes from any other data directory (`backup_place_foreign` or `backup_place_unclear`). On every backup copy, `unbind_scrobbling` (`crates/ritornel-engine/src/backup.rs`, delegating to `unbind_copy` in `crates/ritornel-store/src/service_session.rs`) clears `service_session.scrobble_from_ms` and sets `lastfm.scrobbling_place = null`, and `hold_sending` (`crates/ritornel-engine/src/delivery_store.rs`) writes per-account `scrobbling.held_until_import.<account>` rows plus the legacy global `scrobbling.held_until_import` key in `library_setting`. Last.fm API credentials (`SCROBL_API_KEY`, `SCROBL_API_SECRET`, or owner-readable `lastfm.env` at mode `0600`) are never copied into backups.

## Pre-cutover drain and scrobble hold

Run these steps in order while `v0.1` is still running. Outward scrobbling must be disabled **before** taking the pre-cutover `v0.1` backup so no delivery is captured mid-flight and resuming the untouched `v0.1` data directory on rollback cannot send automatically.

1. **Stop active playback across the fleet.** Run `ritornelctl players` on the hub and stop every active local, external, and satellite player (`ritornelctl stop --on <player>`) so no new listens open while queues drain.
2. **Drain and stop every satellite.** List every linked satellite on the hub with `ritornelctl link status`. Bring any away satellite online so it flushes to the hub rather than skipping it; for each satellite, verify zero non-terminal jobs (`ritornelctl jobs` on that satellite) and run `ritornelctl inspect runtime --on <satellite>` until `0` pending listens remain, then stop the satellite (`ritornelctl server stop` and disable its OS service with `ritornel-server service uninstall` or the host supervisor). Quarantined listens never retry on their own: if any satellite reports quarantined rows (or could not reach the hub), stop it, archive them with `ritornel-server outbox list --data-dir <dir>` and `ritornel-server outbox export --quarantined --data-dir <dir>`, and clear them with `ritornel-server outbox discard --quarantined --data-dir <dir>` (or `ritornel-server outbox retry --quarantined --data-dir <dir>` and restart once the hub can accept them) before the offline SQL check.
3. **Drain hub deliveries and finish active background work.** On the `v0.1` hub:
   - Run `ritornelctl lastfm status` and `ritornelctl status` until `history_delivery` has `0` `pending` and `0` `sending` rows (recording or resolving any `unknown`, `refused`, or `withdrawn` deliveries).
   - Run `ritornelctl jobs` and confirm zero jobs are `queued`, `running`, or `cancelling` (wait for completion or cancel with `ritornelctl jobs <job-id> --cancel`).
   - Run `ritornelctl devices list` (and `ritornelctl devices get <device>` for attached portable players) and confirm zero open portable sync runs; cleanly eject any mounted portable player with `ritornelctl devices eject <device>` and wait for eject completion.
4. **Disable outward scrobbling on the live `v0.1` hub.** Run `ritornelctl lastfm scrobbling off` (`lastfm.setScrobbling`), which sets `service_session.scrobble_from_ms = NULL` and deletes `lastfm.scrobbling_place` from `server_setting` in the live `v0.1` `server.db`. Confirm `Scrobbling` is `off` and `pending`/`sending` counts remain `0` in `ritornelctl lastfm status`.
5. **Take the pre-cutover `v0.1` backup and stop the hub.** Run `ritornelctl backup` (`server.backup`) to the configured `--backup-dir` (`RITORNEL_BACKUP_DIR` or `backup_dir` in `config.toml`) and confirm the finished `ritornel-backup-<timestamp>/` directory holds `server.db`, `library.db`, `backup.json`, `README.txt`, and `config.toml` (when present). Then stop the `v0.1` hub cleanly (`ritornelctl server stop` and stop its OS service).
6. **Verify quiescence on both the backup copy and the stopped live databases.** Because migration reads the pre-cutover backup while rollback restores the stopped live directories, check **both** with `sqlite3 -readonly` and confirm every count below is `0` and `library_meta.rev` matches between the backup and the stopped hub `library.db` (if anything arrived between backup and stop, restart `v0.1`, re-drain, and take a fresh backup):

```sql
-- Run against backup server.db, stopped v0.1 hub server.db, and each stopped v0.1 satellite server.db:
SELECT COUNT(*) AS active_jobs FROM job WHERE state IN ('queued', 'running', 'cancelling');
SELECT COUNT(*) AS staged_listens FROM listen_staging;
SELECT COUNT(*) AS queued_outbox FROM outbox;
SELECT COUNT(*) AS open_ejects FROM sync_eject_open;

-- Run against backup library.db and stopped v0.1 hub library.db:
SELECT COUNT(*) AS inflight_deliveries FROM history_delivery WHERE state IN ('pending', 'sending');
SELECT COUNT(*) AS open_sync_runs FROM sync_run WHERE ended_at_ms IS NULL;
SELECT rev FROM library_meta WHERE id = 1;
```

## Backup isolation, scratch verification, and restore checks

Never migrate a live `v0.1` data directory in place. Archive the untouched `v0.1` hub data directory, every untouched `v0.1` satellite data directory, the pre-cutover `v0.1` backup, and the `v0.1` binaries and console build for one full week.

- **Scratch isolation:** Copy the pre-cutover `v0.1` backup into a fresh scratch directory and pass an explicit scratch `--data-dir` and scratch `--backup-dir` (or omit `backup_dir` from the scratch `config.toml`) so path-owned `ritornel-data-dir.txt` protection keeps scratch runs separate from production backups ("Backups and pre-migration snapshots" in `docs/internals/server.md`). Leave Last.fm API credentials unset during scratch checks and keep scrobbling off.
- **Two-stage migration parity check:** Import and check the scratch copy before touching production. `ritornel-migrate` (`crates/ritornel-migrate`) writes the `v0.2` databases and leaves the `v0.1` ones as they were. `ritornel-diff` (`crates/ritornel-diff`) reads only stopped snapshots with no `-wal`, `-shm`, or `-journal` file beside them, and exits nonzero when anything fails:
  1. `ritornel-migrate hub --src <v0.1 copy> --dst <v0.2 dir>` imports the hub's `library.db` and `server.db`.
  2. `ritornel-diff hub --stage 1 --v1 <v0.1 copy> --v2 <v0.2 dir>` runs before first start. It compares every durable table of both databases, plus `source_item_facts`, against the `v0.1` rows read directly, and accounts for every `v0.1` column. Every foreign key into the catalog, and every catalog ID inside a curation decision's record, is compared as its entity's public UUID, and the check fails if the reference schema has a catalog foreign key it does not compare that way. It refuses a `v0.1` library that is not at schema 13.
  3. Start the `v0.2` server on the scratch directory with scrobbling off, let first start finish, and stop it. Copy its library without sidecars, for example with `sqlite3 <v0.2 dir>/library.db ".backup <snapshot>/library.db"`.
  4. `ritornel-diff hub --stage 2 --v1 <v0.1 copy> --v2 <snapshot>` compares the `v0.1` library with what first start rebuilt, keyed by public UUID and sharing no code with the importer. Its checks always fail the run: every `v0.1` entity kept with its kind and a row of that kind under the same UUID, and none minted, every `v0.1` redirect kept in `entity_successor` and every successor a single hop, each track's recording, release, disc and number, each release's group, ordered display credits, placements with their owner and review flags, the same set of plays all derived at the current `GROUPER_VERSION` and play rule, each with one primary observation, and current `library_meta` stamps. Its comparisons are drift to sign off, each with how many keys differ and up to twenty of them: display names, sort names, titles, dates, years and `listed`, play details, which observations each play groups and in what role, heard-as names and spellings, `is_ours` against the current domain rule, and successors first start gave to entities `v0.1` had already emptied. An entity is empty when no `v0.1` play, heard name, current assignment, listing or live credit reached it and `v0.2` neither places nor lists it.
- **Offline restore gate:** Start the `v0.2` server on the verified scratch directory with a dedicated scratch `--backup-dir` and scrobbling off, take a fresh `v0.2` backup with `ritornelctl backup`, stop the scratch server, and run the offline restore gate (see [Later](#later)) into a fresh empty scratch directory. Confirm that (1) backup durable state differs from the source only in `hold_sending` and `unbind_scrobbling`, (2) restored durable state matches the backup, (3) rebuilt derived tables and search indexes match the expected post-protection state, (4) missing Last.fm API credentials (`SCROBL_API_KEY`, `SCROBL_API_SECRET`, or `lastfm.env`) warn cleanly in `ritornelctl lastfm status`, and (5) a failed or interrupted restore leaves no partial files in the target directory.

## Companion and fleet rollout ordering

Cut over the branch, companion clients, hub, and satellites in order:

| Order | Component | Action |
|---|---|---|
| 1 | `ritornel` trunk and binaries | Swap `v0.2` onto `main` only after scratch migration parity and offline restore verification pass, then build or pin the matching `v0.2` `ritornel-server`, `ritornelctl`, and desktop packages for every host. |
| 2 | `ritornel/console` and mobile clients | Sync `console`'s `contract/contract.ts`, `contract/contract.version`, and `contract/contract.source` against the swapped `main` commit (`scripts/sync-contract.sh` with `RITORNEL_DIR`/`RITORNEL_REF`) and verify with `scripts/check-contract-source.sh <ritornel-clone> origin/main`. Update `console/Caddyfile`'s `@hub_api` matcher in lockstep if the final `v0.2` contract renames cover routes from `/v1/art/*` to `/v1/images/*` (keeping `/v1/link` and `/v1/audio/*` excluded under `@blocked_api`). Update mobile clients to the matching generated `contract/RitornelContract.swift`. |
| 3 | Hub | Move the untouched `v0.1` hub data directory aside, place the verified `v0.2` data directory (and `lastfm.env` at mode `0600` if used) at the hub path, confirm `ritornel-data-dir.txt` or configure a dedicated `v0.2` `--backup-dir` for the rollback week, install the `v0.2` hub binary/service, and start it with scrobbling still off. |
| 4 | Satellites | Move each untouched `v0.1` satellite data directory aside, install the `v0.2` binary/service, and cut over each satellite via either `server.db` migration or clean re-pair (below). |
| 5 | Live checks and scrobble unhold | Verify browsing, search, playback, Play On, portable devices, and companion clients against the live `v0.2` hub, confirm `ritornelctl backup` succeeds, and then release the scrobble hold (below). |

### Satellite cutover: migrate `server.db` vs. clean re-pair

- **Migrate `server.db` (default when preserving link identity and playback queue):** Once the pre-cutover drain checks pass, convert the stopped `v0.1` satellite `server.db` (schema 6) into a `0600` `v0.2` 14-table `server.db` with `ritornel-migrate satellite --src <v0.1 server.db> --dst <new server.db>`, carrying `server_identity`, `server_setting`, `session` (`is_local_owner`), `hub_link`, `queue_entry`, and `playback_session`. Check it with `ritornel-diff server --v1 <v0.1 server.db> --v2 <new server.db>` before installing it. Start the `v0.2` satellite and verify `ritornelctl link status` shows the hub answering without re-pairing and `ritornelctl inspect runtime` reports `0` pending and `0` quarantined outbox rows.
- **Clean re-pair (playback-only satellites with verified empty outboxes):** Only after confirming `listen_staging` and `outbox` are empty, start the `v0.2` satellite on a fresh empty data directory, mint a single-use invite on the `v0.2` hub (`ritornelctl link invite`, or `ritornelctl link invite --role personal` for interactive control), and join via `ritornelctl link join --link-file -`. Once connected, optionally remove the superseded `v0.1` satellite session on the hub with `ritornelctl link unlink <server>` ("Ending and renewing a link" in `docs/internals/linking.md`).

### Release scrobble hold on `v0.2`

Only after live fleet and companion verification pass:

1. Stop the production hub once its first start has finished, copy its `library.db` without sidecars as on the scratch copy, and run `ritornel-diff hub --stage 2 --v1 <v0.1 backup> --v2 <snapshot>`. Every check must pass, and the drift must match what was signed off on the scratch copy. The scratch run proves the procedure; only this run checks the library the production hub serves. Then start the hub again.
2. Check `ritornelctl lastfm status`; if `Zones` reports `none`, add a time zone with `ritornelctl history zone add` first.
3. Run `ritornelctl lastfm sync` on the `v0.2` hub to reconcile against Last.fm and clear each account's `scrobbling.held_until_import.<account>` hold ("Last.fm" in `docs/internals/history.md`).
4. Confirm `ritornelctl lastfm status` reports API credentials set and no remaining restore hold, then run `ritornelctl lastfm scrobbling on` to bind `lastfm.scrobbling_place` to the `v0.2` hub and set `scrobble_from_ms` to the current timestamp.

## One-week rollback procedure

Keep the untouched `v0.1` hub and satellite data directories, pre-cutover `v0.1` backup, and `v0.1` binaries and console build intact for one full week of daily listening. New `v0.2` listens and curation edits do not back-port automatically to `v0.1`.

1. **Drain `v0.2` queues, disable scrobbling, and export listens before stopping.**
   - Stop active playback across the fleet (`ritornelctl stop --on <player>`).
   - Check `ritornelctl link status`, verify zero non-terminal jobs on each satellite (`ritornelctl jobs`), and wait until every satellite's `observation_outbox` flushes to `0` pending (`ritornelctl inspect runtime --on <satellite>`). If any satellite has quarantined listens, stop it and archive then clear them with `ritornel-server outbox export --quarantined --data-dir <dir>` and `ritornel-server outbox discard --quarantined --data-dir <dir>` (or `retry` once deliverable).
   - On the `v0.2` hub, confirm zero active jobs (`ritornelctl jobs`) and zero open portable sync runs (`ritornelctl devices list`, ejecting any mounted portable player with `ritornelctl devices eject <device>`).
   - If scrobbling was enabled on `v0.2`, wait until the `v0.2` hub's `history_delivery` reaches `0` `pending` and `0` `sending` (`ritornelctl lastfm status`) so pending scrobbles are not abandoned and in-flight sends do not settle `unknown`, then run `ritornelctl lastfm scrobbling off`.
   - Run `ritornelctl export <folder>` (`history.export`) while `v0.2` is still running to write a self-contained `ritornel-record-<timestamp>` archive (`manifest.json`, `observations.jsonl`, `ratings.jsonl`, `deliveries.jsonl`, `runs.jsonl`, `run_streams.jsonl`, `plays.csv`; "Export" in `docs/internals/history.md`).
2. **Stop `v0.2` fleet-wide and verify quiescence.** Stop every `v0.2` satellite, the `v0.2` hub (`ritornelctl server stop` and OS services), and the `v0.2` companion console. Verify `ritornel-server outbox list --data-dir <dir>` is empty and check each stopped `v0.2` database with `sqlite3 -readonly`, then move the `v0.2` hub and satellite data directories aside for inspection rather than deleting them immediately:

   ```sql
   -- On each stopped v0.2 server.db (hub and satellites):
   SELECT COUNT(*) AS active_jobs FROM job WHERE state IN ('queued', 'running', 'cancelling');
   SELECT COUNT(*) AS queued_outbox FROM observation_outbox;
   SELECT COUNT(*) AS open_ejects FROM command_receipt
    WHERE method = 'devices.eject' AND json_extract(result_json, '$.eject') = 'begun';

   -- On the stopped v0.2 hub library.db:
   SELECT COUNT(*) AS inflight_deliveries FROM history_delivery WHERE state IN ('pending', 'sending');
   SELECT COUNT(*) AS open_sync_runs FROM sync_run WHERE ended_at_ms IS NULL;
   ```

3. **Restore untouched `v0.1` binaries, companion build, and data directories.** Reinstall the archived `v0.1` `ritornel-server`, `ritornelctl`, desktop, and `console` builds (restoring the `v0.1` `contract.source` pin and `/v1/art/*` in `console/Caddyfile`), and move the untouched `v0.1` hub and satellite data directories back into place. Confirm `0600` permissions on `server.db`, `library.db`, `credential`, and `lastfm.env`, and verify `ritornel-data-dir.txt` in the hub's backup folder matches the restored path.
4. **Verify scrobble hold before resuming.** Start the `v0.1` hub and check `ritornelctl lastfm status`: `Scrobbling` must be `off` (preserved from the pre-cutover `ritornelctl lastfm scrobbling off`, or enforced by `unbind_scrobbling` and `hold_sending` when restoring from the `v0.1` backup) and `pending`/`sending` counts must be `0`. Start the `v0.1` satellites and confirm `ritornelctl link status` shows every satellite connected and answering.
5. **Restore history continuity and re-enable scrobbling.** If `v0.2` scrobbled plays during the cutover window, run `ritornelctl lastfm sync` on the `v0.1` hub (adding a zone with `ritornelctl history zone add` first if none is set) to import those Last.fm scrobbles into `v0.1` and clear any backup restore hold. Verify `ritornelctl lastfm status` and `ritornelctl status`, then run `ritornelctl lastfm scrobbling on`; because `scrobble_from_ms` was cleared to `NULL`, turning scrobbling on sets `scrobble_from_ms` to the current timestamp (`coalesce(scrobble_from_ms, now)`) so earlier plays are never re-sent.

## Decisions

- **Drain queues and turn scrobbling off before snapshotting `v0.1`.** Clearing `service_session.scrobble_from_ms` and draining `history_delivery` before freezing `v0.1` prevents both mid-flight snapshot races and duplicate scrobbles if the fleet rolls back to untouched `v0.1` directories.
- **Verify quiescence against both the backup copy and the stopped live directories.** Checking only the stopped directory misses writes that landed between `ritornelctl backup` and `ritornelctl server stop`, while checking only the backup misses late satellite listens.
- **Keep `v0.1` and `v0.2` data directories and backup folders separate.** Moving `v0.1` directories aside instead of migrating in place—paired with path-owned `ritornel-data-dir.txt` isolation—keeps scratch verification away from production backups and makes rollback a directory swap.
- **Check parity in two stages around first start.** First start rebuilds the catalog projections and derives every play again, so checking those before it proves nothing. Stage 1 compares what first start keeps, and stage 2 compares the rebuilt library with `v0.1` itself by public UUID, so a mistake in the importer cannot hide by being repeated in the check.
- **Export plain-text history before rollback instead of reverse-migrating.** `v0.2` introduces schema layouts `v0.1` cannot open; running `ritornelctl export` after draining `v0.2` queues preserves every listen, rating, and delivery without downgrade code.

## Later

Durable-only offline restore and any cover-route rename from `/v1/art/*` to `/v1/images/*` are not yet built at this commit; cutover prerequisites are tracked in [#527](https://github.com/ritornel/ritornel/issues/527).
