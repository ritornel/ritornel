# Verifying backups and restores

This guide documents how a backup is restored, and how `ritornel-diff` checks a restored copy against what it was taken from. See [`docs/internals/server.md`](server.md) for how backups are taken and [`docs/internals/history.md`](history.md) for what a restore does to scrobbling.

A backup is restored by stopping the server, putting the backup's `server.db`, `library.db` and `config.toml` (when present) into an empty data directory, and starting the server on it, as each backup's `README.txt` says. Last.fm API credentials and the providers' tokens and keys are never in a backup. For Last.fm, set `RITORNEL_LASTFM_API_KEY` and `RITORNEL_LASTFM_API_SECRET`, or place `lastfm.env` in the restored data directory. A backup copies `library.db` whole, derived tables included (`"includesDerivedTables": true` in its manifest), and copies `server.db` with the tables `schema/tables.toml` marks `backup = false` cleared and scrobbling unbound (`copy_durable_server` in `crates/ritornel-engine/src/backup.rs`, which calls `service_session::unbind_copy`; pre-migration snapshots use `unbind_scrobbling`). A restored server has scrobbling off and bound to no place, and each Last.fm account waits under `scrobbling.held_until_import.<account>` in `library_setting` until its next import ("Copied and restored data directories" and "Last.fm" in `docs/internals/history.md`).

## Comparing an on-demand backup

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
         coalesce((SELECT d.id FROM curation_decision d
                   LEFT JOIN curation_decision w ON w.id = d.withdraws_id
                   WHERE coalesce(w.kind, d.kind) NOT IN ('cover_choice', 'picture_choice')
                   ORDER BY d.id DESC LIMIT 1), 0),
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

## Checking a durable-only backup

`ritornel-diff restore` (`crates/ritornel-diff`) checks a restore offline. It checks durable-only backups, whose `backup = false` tables are empty or left out. No shipped command produces such a backup today: an on-demand `ritornelctl backup` keeps `library.db` whole (`"includesDerivedTables": true`), so `ritornel-diff restore` cannot pass against it. Use `ritornel-diff on-demand` for that format, as described above. The tool reads three folders of stopped databases with no `-wal`, `-shm` or `-journal` file beside them:

```text
ritornel-diff restore --source <dir> --backup <dir> --restored <dir> [--expected <dir>] [--format json]
```

- `--source` is a copy of the data directory's databases taken after the server stopped, with nothing written between the backup and the stop. An on-demand backup cannot meet this: the server records it in `server_setting` under `backup.last` after the copy is taken.
- `--backup` is the backup folder.
- `--restored` is a scratch data directory restored from the backup, started once with `--backup-dir <scratch-folder> --no-volumes --no-media-session --no-watch --no-lookups --listen 127.0.0.1:0 --output none` and Last.fm credentials unset, then stopped.
- `--expected`, where given, holds the derived tables the restore should rebuild in place of the source's.

For every table `schema/tables.toml` marks `backup = true`, it compares the source with the backup, after applying the backup's own changes (the per-account holds and the unbound scrobbling), and the backup with the restored copy. Tables marked `backup = false` must be empty in the backup or absent from it, and the restored copy's rebuilt derived tables must match the source or `--expected`. A restored data directory has no `credential` file, so its first start revokes the local owner's `session` and issues a new one (`apps/server/src/credential.rs`), and `session` differs from the backup by that rotation. It also checks every input's schema against the shipped migrations and, on Unix, that the backup's and the restored copy's databases are `0600`. It exits 0 only when every check passes, and prints up to twenty mismatched keys per table.

## Decisions

- **Verify a restore offline.** `ritornel-diff` reads stopped copies with immutable connections and changes nothing, so a backup can be checked on any machine without a running server.
