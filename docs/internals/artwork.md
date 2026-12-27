# Artwork

A picture that an online service has can stand in for one that an album's own files lack. This guide covers how a hub finds a cover, what it stores of such pictures, where it keeps their bytes, and what shows them. The task that looks for them is in `apps/server/src/artwork.rs`, the rows are in `crates/ritornel-catalog/src/artwork_store.rs` and the cache in `crates/ritornel-catalog/src/covers/pictures.rs`. Which services there are, how each is asked and which cover comes first is in ["Pictures" in `docs/internals/plugins.md`](plugins.md#pictures).

## How covers are fetched

One task looks for covers beside the ones that identify albums and fetch credits. It runs only while lookups are on and at least one service may be asked for covers. What is sent to whom, and how to stop it, is in ["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups).

**Which albums.** Those that have neither an embedded picture nor a folder picture, and for which no listener said what shows (`Catalog::covers_wanted`). The one whose page was opened last goes first (`Artwork::look_at`, which `albums.get` calls for an album without a cover), then the most played, then the newest in the library.

**One step at a time.** What is next for an album is worked out from what is stored: its match in force, the stored releases of MusicBrainz and Discogs, its artist and title, and what each service said before. `CoverPolicy::next_step` gives the step (["Which cover comes first" in `docs/internals/plugins.md`](plugins.md#which-cover-comes-first)): ask by a key, download a picture, or have a stored one show. Each answer is stored as it comes, and the album is read again before its next step, so a stop loses no more than the request that was under way. No request is made while a database transaction is open.

- **An album is identified first.** One that is still to be looked up at MusicBrainz is left until that is over (`Catalog::yet_to_identify`), as its match says what to ask by. So its artist and title go to nobody while a match may still make that unnecessary, also for as long as MusicBrainz cannot be reached. Which albums are left is known for one state of the library (`Identifying::pending`). Once that has changed, no unmatched album is searched for until the identifying task has looked again, as one may be new or have other tags.
- **A failure stops the album there.** The key is tried again after an hour, and no other service is asked in its place. A service that gives no usable answer to five requests in a row is left alone for an hour. Credits and covers share that count and that rest (`Trouble`), as Discogs is the same client for both. They take turns to ask a service (`crediting::turn`), and each looks at `Trouble` once it has its turn, so what waited is not sent when the answer before it ends what is asked.
- **A picture that is none is dropped,** and the next one is tried: one that its host does not have, that is too large, or that does not decode.
- **A picture is downloaded once in an hour at most,** also when the cache loses it, so that one that cannot be kept is not downloaded over and over.
- **A late answer is checked.** An answer is stored only if the album still has the names and the match that it had when the service was asked, and no art of its own (`Catalog::store_cover_answer`, in one transaction). A picture that arrives later than such a change is not stored either, and one that turns out to be none leaves its offer as it was. Both are checked in the transaction that would write it.
- **A cover goes with what it was found by.** One that was found by a match, a link or names that the album does not have any more shows no longer. One that a service found before it was switched off, before names were kept from it or before it refused the token stays, and keeps its place in the order: no service that comes after it is asked (`kept_keys`). That is for as long as its rule is on. An offer of such a service that was not downloaded is passed over.
- **A refused Discogs token** ends its pictures too until the server restarts, though none of them is asked for with it.

**What wakes it.** A library change that touches which albums there are, what they are called, their matches or their covers, credits that changed, the end of a scan, and a page that is opened. Nothing is asked while a scan runs. Otherwise it sleeps until a failure or a rest is over, or until a service that had nothing is to be asked again (`not_there_days`).

**It has no job.** `lookups.status` says how far it is (["Lookups status" in `docs/internals/contract.md`](contract.md#lookups-status)), and only the switches stop it, at a restart.

The policy can be changed in `config.toml`. What cannot be used stops the start:

```toml
[artwork.policy]
not_there_days = 7
itunes.barcode.on = false
```

## What is stored

Three tables in `library.db` have it. Each row goes by a subject: what the picture is of (`subject_kind`), its key, and its `entity`, which a rebuild of the catalog keeps. The kinds are an album's cover, an artist's portrait and header, and the portrait of somebody credited, who has no `entity`. Only covers have code so far.

| Table | A row is | Goes when |
|---|---|---|
| `artwork_lookup` | What a source said when it was asked by one key: it has pictures, or none. A source that could not say has no row. | The match that the key came from is refused. Its offers go with it |
| `artwork_offer` | One picture of such an answer: its reference, its address where that is known, its credit, and how far its download is (`pending`, `stored` or `dropped`) | Its lookup goes, or a new answer to the same key is without it |
| `artwork_display` | The downloaded picture that shows for a subject, or that none is to (`override_own`) | No stored offer that counts has its picture any more, or the cache has lost the bytes |

What is wanted and what shows are apart. The first two say what there is to download, and are the same whatever the cache holds. A row of `artwork_display` names a picture only once the cache has a file of the right length for it (`Covers::show_fetched_cover`), and showing what shows already writes nothing.

**An override** (`override_own = 1`) goes before the album's own art: with a picture it is a listener's pick, and without one the album shows none. A cover that is found leaves it as it is, and so do a new answer and a refused match. Nothing writes an override yet.

A picture that was downloaded has an `image` row, as any other has, with its colour. `image.content_hash` is the BLAKE3 of the bytes, so a picture that a file has too is one row. The row goes with the last file, portrait, offer or display that has it.

**A refused match takes its covers with it.** `Catalog::refuse_match` deletes the lookups and offers that were found by the refused release or its album, in the transaction of the refusal. When the cover that shows was one of them, none shows. A picture that the names had found as well stays, and from then on may be another edition's.

**An offer that a match found counts only while that match is in force:** the one a listener chose, or else the one that was attached and not refused (`match_in_force`). Undoing a match, choosing another, withdrawing one whose files have changed, or storing what a new lookup found in its place leaves its rows and takes away the cover that only they found, in the same transaction and also with lookups off. What is left of them neither keeps a cover nor gives it their credit.

**Nothing takes the place of a cover that goes** in the same write. That holds for a refused or undone match and for a new answer that is without it. The rows do not say which cover comes next, which is for `CoverPolicy`, nor whether its bytes are held, which is for the cache. The task is woken and finds the next one.

**An answer goes by the match's release** where there is one, also when it was asked for by the release's album. A refusal names the release, and may not know of an album that only the stored release names.

## The picture cache

`cache/pictures/` has the bytes as they were downloaded, each in a file named by its content hash. `picture_cache` in `server.db` has a row for each, with its size, when it was last used, and a hash of its size and pixels as they are shown, by which the same picture from two sources can be known. A picture is held when it has both a file of the right length and a row.

- **Order of writes.** A picture is stored as file, then index row, then library row. It is let go of in the order library, file, index. So the library never names a picture that was not held, and what a crash leaves behind is removed later.
- **Budget.** The pictures that no release shows may take 512 MiB together (`PICTURE_BUDGET`). After each download the ones used last are given room first, and those that do not fit are removed. One that is too large for what is left takes no room from smaller ones. One that shows is never removed and does not count, and neither is one that the caller says is wanted, or the one just downloaded if its offer still waited for it.
- **What goes with a picture.** Its offer waits for a download again. Its scaled copies and colour in `cache/covers/` are deleted, unless a file of the library has the same picture: they may be all that is left to serve while its folder is offline.
- **One lock.** Reading a picture and saying that one shows take it shared, adding and removing take it alone. So none is removed while it is read, or between the check that it is held and the row that shows it.

## Lost pictures

No backup has the cache or its index, so a restored hub has every row and none of the bytes.

- **At start,** before anything is served, `Covers::reconcile_displayed_artwork` compares the pictures that the library names with those that the cache holds. The missing ones are taken from `artwork_display` and their offers wait again, in one write of the library. When none is missing, nothing is written.
- **While running,** a render that finds a picture's file gone, or with other bytes, does the same for that one and answers that there is no such cover. That is a 404 and not a failure. So does `Covers::show_fetched_cover` for a picture that was stored and is gone before it shows.

What the sources said stays in both cases, so with lookups on only the pictures are asked for again. `ritornel-diff on-demand` expects the write of the first start (["Comparing an on-demand backup" in `docs/internals/cutover.md`](cutover.md#comparing-an-on-demand-backup)).

## Display and devices

**Every read for display** takes `coalesce(release.display_image_id, artwork_display.image_id)`, the album's own art where it has any and else the downloaded cover, unless there is an override, which is taken as it is. These are the lists, album and artist pages and search (`list/rows.rs`, `list/search.rs`), the list of matches (`match_row.rs`), the count of releases with a cover (`stats.rs`), the queue and Now Playing (`catalog.rs` in `ritornel-playback`), and the history reads (`history_heard.rs`, `history_store.rs`). The picture has the `imageId` that clients know already and is served by the same route. `Covers::render` reads the cache after the library's own files.

**Every read for a device** takes `release.display_image_id` alone: planning (`sync/store.rs`), what is on a device (`sync/records.rs`), its plays (`device_log.rs`), and the bytes that are sent (`Catalog::original_cover`), which come from the library's files and never from the cache.

**A change of which cover shows is told as `InvalidationSet::ARTWORK`,** and to clients as the word `artwork` of the `library` event. It raises the library's revision and not that of its catalog, so albums are not identified again, and it wakes no device. What a service said, and a picture that is stored and does not show yet, are told to nobody, as nothing shows them. The song that plays has its cover read again (`artwork::follow`), and a player tells its clients of that as a change of its state.

**Where a cover comes from** is in `coverSource` of `albums.get`: the service, whether it may be another edition's, and the credit line with its link where the service asks for one.

## Decisions

- **The cache is outside backups.** Every picture can be downloaded again, and the rows say from where.
- **What shows is not in `release`.** The catalog is made again from the files at any time, and devices are planned from it.
- **BLAKE3 for content and pixels,** as for every other picture, so that the same bytes are one `image` row whichever way they came.
- **The budget leaves out what shows.** Otherwise a large library with many downloaded covers would have no room for any other picture.
- **No job.** A row in `jobs.list` would be there for as long as albums without art are, and would say less than the counts.
- **`seen` leaves out the cover.** One may be downloaded while a listener looks at a match, and is no reason to refuse their decision (["What was seen" in `docs/internals/identification.md`](identification.md#what-was-seen)).

## Known limits

- A satellite's own player shows a cover that is found while a song plays from the next song on.
- An album whose lookup at MusicBrainz fails each time is not looked for by its names either.
- A picture that was downloaded less than an hour before the cache lost it comes back only once that hour is over, or after a restart.
- An album that became part of another keeps its rows under the old `entity`, where nothing reads them.
