# Artwork

A picture that an online service has can stand in for one that an album's own files lack. This guide covers what the hub stores of such pictures, where it keeps their bytes, and what shows them. The rows are in `crates/ritornel-catalog/src/artwork_store.rs` and the cache in `crates/ritornel-catalog/src/covers/pictures.rs`. Which services there are, how each is asked and which cover comes first is in ["Pictures" in `docs/internals/plugins.md`](plugins.md#pictures).

The server asks no service for a cover yet, so nothing writes these rows outside the tests.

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

**An offer that a match found counts only while that match is in force:** the one a listener chose, or else the one that was attached and not refused (`match_in_force`). Undoing a match leaves its rows, and they neither keep a cover nor give it their credit when a refusal or a new answer settles what shows.

**Nothing takes the place of a cover that goes.** That holds for a refused match and for a new answer that is without it. The rows do not say which cover comes next, which is for `CoverPolicy`, nor whether its bytes are held, which is for the cache.

## The picture cache

`cache/pictures/` has the bytes as they were downloaded, each in a file named by its content hash. `picture_cache` in `server.db` has a row for each, with its size, when it was last used, and a hash of its size and pixels as they are shown, by which the same picture from two sources can be known. A picture is held when it has both a file of the right length and a row.

- **Order of writes.** A picture is stored as file, then index row, then library row. It is let go of in the order library, file, index. So the library never names a picture that was not held, and what a crash leaves behind is removed later.
- **Budget.** The pictures that no release shows may take 512 MiB together (`PICTURE_BUDGET`). After each download the ones used last are given room first, and those that do not fit are removed. One that is too large for what is left takes no room from smaller ones. One that shows is never removed and does not count, and neither is one that the caller says is wanted, or the one just downloaded if its offer still waited for it.
- **What goes with a picture.** Its offer waits for a download again. Its scaled copies and colour in `cache/covers/` are deleted, unless a file of the library has the same picture: they may be all that is left to serve while its folder is offline.
- **One lock.** Reading a picture and saying that one shows take it shared, adding and removing take it alone. So none is removed while it is read, or between the check that it is held and the row that shows it.

## Lost pictures

No backup has the cache or its index, so a restored hub has every row and none of the bytes.

- **At start,** before anything is served, `Covers::reconcile_displayed_artwork` compares the pictures that the library names with those that the cache holds. The missing ones are taken from `artwork_display` and their offers wait again, in one write of the library. When none is missing, nothing is written.
- **While running,** a render that finds a picture's file gone, or with other bytes, does the same for that one and answers that there is no such cover. That is a 404 and not a failure.

What the sources said stays in both cases. `ritornel-diff on-demand` expects the write of the first start (["Comparing an on-demand backup" in `docs/internals/cutover.md`](cutover.md#comparing-an-on-demand-backup)).

## Display and devices

**Every read for display** takes `coalesce(release.display_image_id, artwork_display.image_id)`, the album's own art where it has any and else the downloaded cover, unless there is an override, which is taken as it is. These are the lists, album and artist pages and search (`list/rows.rs`, `list/search.rs`), the list of matches (`match_row.rs`), the count of releases with a cover (`stats.rs`), the queue and Now Playing (`catalog.rs` in `ritornel-playback`), and the history reads (`history_heard.rs`, `history_store.rs`). The picture has the `imageId` that clients know already and is served by the same route. `Covers::render` reads the cache after the library's own files.

**Every read for a device** takes `release.display_image_id` alone: planning (`sync/store.rs`), what is on a device (`sync/records.rs`), its plays (`device_log.rs`), and the bytes that are sent (`Catalog::original_cover`), which come from the library's files and never from the cache.

**A change is told as `InvalidationSet::ARTWORK`.** It raises the library's revision and not that of its catalog, so albums are not identified again, and it wakes no device. No `LibraryChange` tells clients of it yet.

## Decisions

- **The cache is outside backups.** Every picture can be downloaded again, and the rows say from where.
- **What shows is not in `release`.** The catalog is made again from the files at any time, and devices are planned from it.
- **BLAKE3 for content and pixels,** as for every other picture, so that the same bytes are one `image` row whichever way they came.
- **The budget leaves out what shows.** Otherwise a large library with many downloaded covers would have no room for any other picture.
- **`seen` leaves out the cover.** One may be downloaded while a listener looks at a match, and is no reason to refuse their decision (["What was seen" in `docs/internals/identification.md`](identification.md#what-was-seen)).

## Known limits

- The replica schema has no `artwork_display`. The lists and the search look for the table and show own art alone on an exported replica (`cover_join` in `list/rows.rs`).
- An album that became part of another keeps its rows under the old `entity`, where nothing reads them.
