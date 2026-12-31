# Artwork

A picture that an online service has can stand in for one that an album's own files or an artist's picture folder lack, and for a cover of the files that is small. This guide covers how a hub finds covers, portraits and headers of artists, and portraits of the people that an album credits, how it crops all but the covers, how a listener chooses another, what is stored of such pictures, where their bytes are kept, and what shows them. What looks for them is in `apps/server/src/artwork.rs`, the rows are in `crates/ritornel-catalog/src/artwork_store.rs`, the choices in `crates/ritornel-catalog/src/artwork_decisions.rs`, the crops in `apps/server/src/artwork/crop.rs` and the cache in `crates/ritornel-catalog/src/covers/pictures.rs`. Which services there are, how each is asked and which picture comes first is in ["Pictures" in `docs/internals/plugins.md`](plugins.md#pictures).

A picture has one of four roles (`ArtworkRole`): the cover of an album, the portrait or the header of an artist, or the portrait of somebody that an album credits. All share the stage of the reconciler, the tables and the cache, and the first three also the choices and the calls. What is said of covers below holds for the others too, but for ["Portraits and headers"](#portraits-and-headers) and ["People that an album credits"](#people-that-an-album-credits).

## Local covers

For each file, the resolver prefers an embedded front cover, then a folder image, then another embedded picture. It skips images with no bytes, no positive dimensions or an unsupported media type. The scanner reads the type and dimensions from the image header. If the header lacks dimensions, it uses the bounded decode that measures colour or, for a picture with a stored colour, the stored dimensions. `ScanColors` shares the result across tracks by content hash, including failures and grey pictures. If no file supplies a usable picture, the album can get a cover online.

`local_art.rs` checks names case-insensitively before the scan opens any image. It considers JPEG, PNG, GIF, WebP and BMP files. The following rules run in order.

- **Standard names beside the audio** are `cover`, `folder` and `front`. Any decoded size qualifies.
- **Descriptive names** contain the words `front`, `cover`, `album art` or `albumart`. A change from lower to upper case also separates words, as in `FrontCover`.
- **Album names** match the normalized folder name or the title in `Artist - Album`.
- A direct **`Artwork` subfolder** can hold any of those names.
- **Disc folders** such as `CD1`, `CD1 - Live`, `Disc One` and `Disk 2` also use those names in the parent folder, then in its `Artwork` folder.

Within each folder, standard names come before descriptive names, then album names. Within a name class, JPEG and PNG come first, then GIF, WebP and BMP, in path order within each group. Except for standard names beside the audio, both sides must be at least 300 pixels and the shorter side at least 85% of the longer. Words for other artwork, such as `back`, `disc`, `booklet` and `thumb`, rule out a match. A lone image still needs a matching name.

The [scan](identity.md#scanning-and-audio-hashing) keeps file names, sizes and modification times even for candidates rejected by size or shape, so the next scan can skip them. `revision_image.file_name` is relative to the audio folder. `local_art::path` resolves a single leading `../` only for a disc folder and allows at most one `Artwork` directory below that level. Scanning and serving follow a file link only for a standard name beside the audio. Neither follows directory links below the root.

## How pictures are fetched

Pictures are a stage of [the reconciler](plugins.md#the-reconciler). Nobody is asked for them but while lookups are on and at least one service may be asked for pictures. What is sent to whom, and how to stop it, is in ["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups).

**Which albums.** Those that have no usable local cover, or only [a small one](#a-small-cover-of-the-files), and for which no listener said what shows (`Catalog::artwork_wanted`). Those of an album that is [in view](plugins.md#focus) go first, then the most played, then the newest in the library. Covers, portraits and headers take turns, so that none waits until all the others are done.

**One step at a time.** What is next for an album is worked out from what is stored: its match in force, the stored releases of MusicBrainz and Discogs, its artist and title, and what each service said before. `ArtworkPolicy::next_step` gives the step (["Which cover comes first" in `docs/internals/plugins.md`](plugins.md#which-cover-comes-first)): ask by a key, download a picture, or have a stored one show. Which cover ends the search is in ["Size and shape of a cover"](#size-and-shape-of-a-cover). Each answer is stored as it comes, and the album is read again before its next step, so a stop loses no more than the request that was under way. [`needs`](plugins.md#what-is-still-needed) goes by the same step (`PictureFacts::step`). Each service is asked beside the others, and for one thing after another. No request is made while a database transaction is open.

- **An album is identified first.** One that is still to be looked up at MusicBrainz is left until that is over (`Catalog::yet_to_identify`), as its match says what to ask by. So its artist and title go to nobody while a match may still make that unnecessary, also for as long as MusicBrainz cannot be reached. Which albums are left is known for one state of the library (`Identifying::pending`). Once that has changed, no unmatched album is searched for until the library has been checked again, as one may be new or have other tags. An album with only a suggested match waits as well. A listener who opens the chooser waits for none of this: every service is asked at once, also by the names ([The chooser](#the-chooser)).
- **A failure stops the album there.** What failed, a key or one picture, is tried again after an hour, and no other service is asked in its place. A failed download counts for that picture alone: where the archive's first front can show already, the next ones are still tried. A picture that is stored already shows meanwhile, if nothing else does. A service that gives no usable answer to five requests in a row is left alone for an hour. All stages share that count and that rest (`Availability`), as Discogs and MusicBrainz are the same clients for all. All ask through [the shared gate](plugins.md#the-shared-client), which looks at it before each send, so what waited is not sent when the answer before it ends what is asked. A request that a service's cooldown holds back, or that began the cooldown, is no failure: it is asked again when the cooldown ends.
- **A picture that is none is dropped,** and the next one is tried: one that its host does not have, that is too large, that does not decode, that cannot be cropped, or that lacks a required face. Each rejection is logged with its structured `RejectionReason` (`AssetNotFound`, `TooLarge`, `UnreadableReply`, `DecodeFailed`, `CropRejected`, `NoFaceDetected`, `PrimaryNoFace`) while `artwork_offer.status` remains `dropped`.
- **One picture is one download.** A service that tells of a picture by two keys, as the archive does by a release and by its album, is asked for it once: whatever came of that counts for every offer of the album with the same source, reference and address.
- **A source is asked again for an offer that it would not tell of any more** (`PictureSource::needs_refresh`), such as one that an older reader stored with the address of a small copy. Where that fails, what is stored shows until the source is asked again after an hour. Only the offers up to the first that was not dropped count, as that one is looked at first. An offer that comes back with another address waits for its picture again, so the album is without that cover until the new one is downloaded, unless another key found the old one too. A new picture takes the place of the old one by its ID (`ShownPicture`), as both have the same source and reference.
- **A picture is downloaded once in an hour at most,** also when the cache loses it, so that one that cannot be kept is not downloaded over and over.
- **A late answer is checked.** An answer is stored only if the album still has the names and the match that it had when the service was asked, and as much art of its own: none, a small cover, or one that is not small (`Catalog::store_artwork_answer`, in one transaction). A picture that arrives later than such a change is not stored either, and one that turns out to be none leaves its offer as it was. What a listener chooses meanwhile is no such change. Both are checked in the transaction that would write it.
- **A cover goes with what it was found by.** One that was found by a match, a link or names that the album does not have any more shows no longer. One that a service found before it was switched off, before names were kept from it or before it refused the token stays, and keeps its place in the order: no service that comes after it is asked (`kept_keys`). That is for as long as its rule is on. An offer of such a service that was not downloaded is passed over.
- **A refused token or key** ends the pictures of that service until the server restarts. No picture is downloaded with one.

**When it is looked at again.** After a library change that touches which albums there are, what they are called, their matches or their covers, or the portraits of a picture folder, credits that changed, the end of a scan, and a page that is opened. Nothing is asked while a scan runs. Otherwise once a failure or a rest is over, or once a service that had nothing is to be asked again (`not_there_days`).

**A cover that a listener picked** and that the cache does not have goes before all albums ([The listener's choice](#the-listeners-choice)).

`library.coverage` says how far it is (["Coverage" in `docs/internals/contract.md`](contract.md#coverage)), and the shared gate checks pauses and deadlines at each send.

The policy can be changed in `config.toml`. What cannot be used stops the start:

```toml
[artwork]
suggested_covers = true

[artwork.policy]
not_there_days = 7
itunes.barcode.on = false

[artwork.portrait_policy]
larger_first = []

[artwork.header_policy]
theaudiodb.artist.on = false

[artwork.person_policy]
discogs.linked_artist.on = false
```

### Size and shape of a cover

The first cover in the order is not always one to end the search with. `ArtworkPolicy` judges the cover of an album by its width and height (`artwork/search.rs` in `ritornel-domain`). Portraits and headers have a separate [minimum size after cropping](#crops).

| A cover | What becomes of it |
|---|---|
| Whose shorter side is less than 0.72 of the longer one, such as an unfolded sleeve or the card of a cassette | It never shows by itself. The search goes on as if it were not there. It stays in the chooser, where a listener can pick it. One that an earlier version had show goes once the search has ended |
| Whose longer side has fewer than 300 pixels | The search goes on, through the other offers of the key and all later rules, for one of 500 pixels or more. The first such cover shows. Where there is none, the one with the longest side does |
| Of a source with several fronts of a release (`several_fronts`), which is the Cover Art Archive, whose shorter side is less than 0.90 of the longer one: a scan with the spine or a band, or a clean front of a digipak | Up to three more fronts of the same key are looked at, the next ones in the archive's order. The first that is nearly square (0.94 or more) shows in its place, unless it has fewer than 500 pixels where the other has 500 or more, or fewer than 300. If none is, the first one stays |
| Of any other size, or of none that is known | It ends the search |

- **Only a small cover leads to later rules.** One of 300 pixels ends the search, though a later rule may have a larger one.
- **A small cover shows while a later service is waited for,** after a failure or while the service rests.
- **Four fronts of a key are looked at,** from the first that may show. One that was dropped counts too, so a release with dozens of broken fronts is not gone through. Until one may show, there is no limit.
- **When looking for a straighter alternative to an askew front,** the search skips a front that is temporarily unavailable, even if its size is known.
- **The size outlives the picture.** It is kept with the offer. A cover that lost to another and that the cache has let go of is not downloaded again to find that out, and one whose source states its size is judged before it is downloaded.

### A small cover of the files

A cover that an album's files have is small when its longer side has fewer than 300 pixels (`MIN_OWN_COVER_PX`, `OwnArt::of_cover`). One of 300 x 272 is not, and neither is one whose size is not known. Those are left as they are, and nobody is asked for another unless a listener [looks for one](#the-chooser).

- **A small one is looked past.** The album has covers looked for as one without any does. The first in the order that is neither misshapen nor small itself shows in its place, with its credit.
- **It never gives way to another small one** (`ArtworkPolicy::next_step`). Where no service has a better cover, it stays, and what was found is in the chooser alone. One of a known small size is not even downloaded.
- **It is not touched.** `release.display_image_id` names it as before. So it shows until a better one is there, again once the cache has lost that one, and on a device always.
- **A cover that was fetched first goes** once the files have a small one of their own, if it is misshapen or small itself. That is in the transaction of the scan, also with lookups off, and at start (`clear_unfit_over_own`). None that is either is shown in the place of a small one later (`may_show`).
- **A listener can keep it.** That is [a choice](#the-listeners-choice) (`own`), as it would not show without one.

### Covers of suggested matches

A suggested match is no match, and nobody is asked for covers by it unless `suggested_covers` is on in `[artwork]`. It is off by default. The setting is read at start and given to the library (`LibraryStore::with_suggested_covers`), so that what is looked for, what is stored and what shows go by the same match, with lookups off too (`cover_match`).

With it on, an album that has a suggestion which was not refused, and no match chosen by hand, has its covers looked for by that:

- **Only a source whose rule says so is asked by it** (`by_suggestion`, `takes_suggestion`). That is the Cover Art Archive alone, by the release and by its album. Another source that takes the same IDs is not let in by the setting. Credits are not fetched for a suggestion, so there is no barcode and no linked release to go by, and what is stored of those from an earlier match does not count. The album's names are used as for any other.
- **Whatever it finds may be another edition's** (`edition_unsure`), also by the release's own ID.
- **What shows follows the decision in its transaction** (`settle`). Accepting the suggestion keeps the cover, and one that was found by the release may not be another edition's from then on. Refusing it, choosing another release, or a new lookup that finds anything else takes the cover away. It stays only if the same source also offered that picture, under the same name, by something that the album still goes by. An offer of the same picture from another source, or under another name, does not keep it. A match that is demoted to a suggestion keeps what the archive has, and is unsure from then on.
- **A start with the setting off** takes away every cover that only a suggestion found. What a listener picked stays.

## Portraits and headers

An artist has a portrait, which clients show in a circle, and a header, which goes across the top of their page. What differs from covers:

**Whom they are wanted for.** The artists of the Artists list who have a MusicBrainz ID. A portrait is only wanted where the picture folder has none, and neither where a listener said what shows. An ID that stands for nobody in particular, such as that of Various Artists, counts as none (`is_placeholder`).

**Where the ID comes from.** A valid MusicBrainz artist ID in the file tags takes precedence, including a tag from an artist merged into this one. Without a valid tag, a placeholder tag on the artist or a predecessor rules out deriving an ID. Otherwise `artist_ids.rs` looks at the releases still in the library that credit the artist as an album artist (`release.display_artist_credit_id` and `artist_credit_name`). A track appearance alone supplies no ID. Only an attached or listener-chosen MusicBrainz release with stored credits counts. A suggestion never counts, even with `suggested_covers` on.

- When the library and the release each credit one artist, the release artist's ID counts even if the names differ.
- When either credit names several artists, the local name must match the credited name or the artist's own name after `normalize`. The release supplies an ID only if the matching artists with usable IDs agree.
- A placeholder name such as Various Artists gets no derived ID. When the library credits just one artist, a placeholder ID or a contributor marked as a placeholder on the release rules out an ID from another release. Malformed IDs supply no evidence. All releases that supply an ID must agree.

The engine reads only the release artists from each stored document in one pass (`credit_format::read_artists`). The catalog reads the needed documents in a batch for each list of wanted pictures. The derived ID is only for artwork. It changes neither the library's artist keys nor picture folder matching.

**When the ID changes.** A match decision or new release credits recheck both pictures in the same transaction. An automatic picture that depended on a lost ID stops showing immediately. Pictures are looked at again as soon as the release is stored, even when the next credits event is not due yet.

**Nobody is asked by name.** What leaves the hub is an artist's MusicBrainz ID, the Wikidata item or the Discogs number that MusicBrainz links it to, and the names of the files that Wikidata answers with. An artist without an ID is asked about nowhere. Their portrait can still come from a picture folder, and be hidden.

**MusicBrainz is asked first,** what the artist is and what they link to (`SubjectSource::links`). That is one request for each artist. The answer is stored as a document about their ID in `credit_document`, beside those about releases, in a form of its own (`artist_links.rs`). Until it is there nobody else is asked, as it decides who can be, and what is a portrait. It is asked for again after `not_there_days` where a link is missing and no picture was found. The answer about a group has its members too, with the years that they were in it, by which an album's page knows who leads it (["On the page" in `docs/internals/album-credits.md`](album-credits.md#on-the-page)). An answer that was stored before members were kept is read as before. While lookups are on, a group with such an answer is asked about once more (`needs_lineup_refresh`), after its pictures are settled and with what shows left as it is. Nobody else is asked again for that. With `musicbrainz = false` it is not asked: the others are then asked by the MusicBrainz ID alone, and nothing is known of what the artist is.

**One answer is for both.** Fanart.tv, TheAudioDB and Wikimedia Commons tell of portraits and headers in the same reply, which is stored for each. So is that a service could not say.

**The larger portrait goes first** between Fanart.tv and TheAudioDB. The hub downloads the first usable portrait from each and compares the number of pixels in the finished squares. The first available portrait shows while the other service answers.

**What shows** is, for a portrait, the listener's choice, or else the one in the picture folder (theirs, or that of a row that redirects to them), or else the one that was downloaded. An artist without any has the cover of a record in the lists, but not one whose portrait a listener turned off. For a header it is the choice, or else the one that was downloaded. Without one a client draws the page from the portrait.

### Crops

The hub cuts both out of the picture as it was downloaded, at its full size and turned as its EXIF says (`Cropper`, with `ritornel-crop`). It does so on a blocking thread with no store held. The first artist picture, including a group portrait, initializes the shared face detector. A build without `artist-pictures` cannot, so it asks nobody for a picture of an artist and downloads none, not even one that a listener picked.

- **A group always keeps the full short side.** The detector helps position the square for a band, choir or orchestra. A single visible member never sets the zoom. Without any faces the hub centres the square.
- **A lone face sets the zoom** for a person or an artist of unknown or other kind. A face counts from a score of 0.6. The hub compares the longest edges of the detected faces in pixels. A face scoring at least 0.8 (`FRAMING_THRESHOLD`) rules out weaker detections only if it measures at least 40% of the largest detected face. In that case only faces scoring at least 0.8 guide the crop. For a known person the hub also ignores faces smaller than 40% of the largest detected face. With exactly one qualifying face the square spans 2.5 estimated face sizes, at least 224 pixels (`MIN_PORTRAIT_SIDE`) and at most the short side. Two or more qualifying faces keep the full short side.
- **A full-size square moves along the longer side** to include the qualifying faces. Groups use all faces scoring at least 0.6. On a wide picture the hub centres the faces horizontally. On a tall picture it leaves 60% of the spare space above them, as for a header. If the faces cannot all fit, it follows the tallest face and prefers the uppermost on a tie. The square stays within the picture.
- **An automatic portrait needs a face** even for a known person. Only groups are exempt. The hub drops an offer that fails this check and tries the next. A listener can still pick a picture without a face. If they undo the choice, the face check applies again.
- **A header** uses the widest 3:1 band that fits. The hub places it around the vertical span of all detected faces, with 60% of the spare space above them for hair. When the faces cannot all fit, it frames the tallest face, preferring the uppermost on a tie. If that face is taller than the band, the hub centres the band on it. Without faces the band starts 10% of the way down the available travel.
- **An automatic crop needs at least 112 pixels on its shorter side** (`MIN_ARTIST_SIDE`). A smaller portrait or header stays in the chooser and the search continues. A listener's choice takes precedence at any size.
- **A crop is a picture of its own.** It has its own bytes, `image` row and colour. The hub writes PNG input as PNG and everything else as JPEG at quality 92. The cache keeps only the crop. The offer retains the original dimensions for a pending download. Once stored, the dimensions in `image` determine eligibility and ranking.
- **The EXIF software tag records the crop rule** (`CROP_RULE_VERSION = 2`). Changing it gives the new file its own content hash. At startup, `Covers::old_crops` reads the header of each distinct cached image with a downloadable automatic offer. It remembers the IDs of older crops in memory.
- **An older crop stays visible during refresh.** Only the automatic search treats its offer as pending, and only for an enabled source and rule. Portraits of credited people are refreshed when their album comes into view. A reused portrait refreshes through the artist or credit that supplied it, without a second lookup for the same picture. An unavailable service, a missing original or a restart with lookups off leaves the old picture in place. If the source reports the original missing, the hub skips that address until restart. Once the hub evaluates the original, it switches the offer and display in one transaction. If the new portrait fails the face check or the crop is too small, the old automatic picture stops showing and the search continues. A listener's pick keeps its display and cached bytes even when an automatic offer shared them.
- **Nobody is recognised.** The detector says where faces are. That is used for the crop and stored nowhere.

A header is served up to 2,048 pixels wide, the largest of `IMAGE_SIZES`.

## People that an album credits

An entry of `albums.credits` has a portrait where one is known. It is found, cropped and kept as an artist's is. What differs:

**Only while the album is in view.** `albums.credits` attaches the portraits that are stored, read from the same state of the library as the credits (`Catalog::credits_snapshot`), and has nobody looked for. Neither does a start, a scan, a match or credits that arrive. While a client has the album [in view](plugins.md#focus), those whom its page credits and who have no portrait or an older crop of their own are looked for (`people_in_view`), in the order of the page and 256 at most (`MAX_PEOPLE`). They go after the album's own cover and before all other pictures that are looked for by themselves. Whoever is not found by the time the album leaves the screen is looked for when it is in view again.

**Who may have one** (`Entry::may_have_portrait` in the domain, `person_in` in `credit_page.rs`):

- Somebody whom a service credits by an ID. A credit with only a name gets none, and neither does an ID that is malformed or stands for nobody in particular. Where such an ID is MusicBrainz's, a Discogs ID that the entry has by name does not take its place.
- Not a company or organization. An entry whose every role is a company's gets none, and nothing is asked about it (`is_company_role`): what was done at a place, as `Recorded At` and `Mastered At` say, what a label, a plant or whoever holds a right does, as in `Pressed By`, `Published By`, `Distribution` and `Copyright`, and whatever calls itself a company or a society, as `Management Company` and `Rights Society` do. Roles such as `Booking` and `Management` are not banned, as most people credited under them are individuals. Names that are unmistakably a URL or email address are filtered everywhere, while legal-entity and organization suffixes (`LLC`, `Inc.`, `Ltd.`, `GmbH`, `Records`, `Management`, `Agency`, `Studios`, `Publishing`, `Entertainment`, `Group`, `Design`, etc.) are filtered only on untyped (non-MusicBrainz) `Business` and `Artwork` credits (`is_company_name` in `company.rs`) so bands and MusicBrainz-identified artists with industry words keep full portrait eligibility.
- Where they have a MusicBrainz ID, MusicBrainz is asked what they are, as for an artist, and one answer is for both. A person needs a face in the picture. A group, orchestra or choir can have a portrait without one. An artist explicitly identified as another kind gets none, and no picture is asked for. A portrait from before that was known, such as one that was found with MusicBrainz switched off, is not shown from then on, and its row goes with the answer (`Catalog::store_artist_document`), also where that was asked for about an artist of the library. Whoever has a portrait is not asked about for its sake.
- Where nothing says what they are, only a picture with a face is a portrait: somebody whom only Discogs knows, whom MusicBrainz gives no kind, or with MusicBrainz switched off, whatever it said before. As a lookup-time filter, an untyped Discogs-only credit appearing solely under `Artwork` or `Business` on the in-view album requires a detected face on the primary candidate image and stops without downloading secondary candidates if that image has none (if the same subject already earned a face-validated portrait from a creative credit on another album, that stored portrait is reused across albums).

**By which ID and reuse.** The MusicBrainz ID where there is one, and else the Discogs ID of the credit (`PersonId`). It is the subject's key, with its scheme. Reading credited portraits (`person_portraits`) checks `may_have` first, then reuses an existing library artist portrait (honouring listener `override_own` picks and explicit hides, picture-folder portraits, downloaded `artist_portrait` rows, and attribution) matched by verified MusicBrainz ID or an unambiguous verified MusicBrainz -> Discogs link, before falling back to `person_portrait` rows (including a shown MusicBrainz `person_portrait` for an unambiguously verified Discogs link). When a library artist's portrait is explicitly hidden (`override_own = 1` with no image) or a subject's verified MusicBrainz kind forbids a portrait (`!may_have`), `person_portraits` suppresses the person so neither a cached `person_portrait` nor a follow-up lookup is used.

**A pair by name is not followed.** The page may join an entry from MusicBrainz with one from Discogs because they have one name. That holds for the one album and proves nothing (["People" in `docs/internals/album-credits.md`](album-credits.md#people)), while a portrait is kept for every album. So Discogs is then asked by the ID that MusicBrainz links to, and not by the one on the page. What MusicBrainz says of somebody here, their link and whether they are a group, is also what the page goes by the next time that it is read.

**The order** is Wikimedia Commons and Discogs (["Which picture of an artist comes first" in `docs/internals/plugins.md`](plugins.md#which-picture-of-an-artist-comes-first)). TheAudioDB is not asked for credited people.

**No choice, no chooser and no counts.** `artwork.offers` is not about them, and `library.coverage` counts none, as nobody is wanted before an album is in view.

**Credit.** `portraitSources` of the answer has the credits that the portraits in it require, each line with its link once, in the order of the page. A portrait from a source that asks for none, such as a reused picture-folder or Fanart.tv library artist portrait, shows without an entry there.

## The chooser

A listener can see every cover that there is for an album, also for one with art of its own, and choose one. The same goes for the portrait and the header of an artist. `artwork.offers`, `artwork.look`, `artwork.choose` and `artwork.undo` are the calls (["Choosing a picture" in `docs/internals/contract.md`](contract.md#choosing-a-picture)), and `ritornelctl album cover`, `ritornelctl artist portrait` and `ritornelctl artist header` make them.

**One picture is one tile** (`artwork_tiles::tiles`). The files' own art, or the portrait in the picture folder, is the first and is never joined with another. It is the automatic one unless it is a small cover, also while that shows because nothing better was found: picking it is then a choice. Of an artist each is shown as it is cropped. The offers follow in the order of `ArtworkPolicy::in_order`. Those whose pictures have the same size and pixels (`picture_cache.pixel_hash`) are one tile, which names every source once. The first offer in the order stands for the tile: its picture is shown, and picking the tile picks it. Pictures that only look alike stay apart, as do offers that were not downloaded, whose pixels nobody knows. Where two of those are the picked picture, the first is the chosen one, and it has the picture that shows if a file has the same. An offer that was dropped has no tile, and neither has one that was found by what the album is not any more. A picked cover that is offered no longer has a tile of its own at the end.

**`artwork.look` asks everybody** (`artwork/look.rs`). It has lanes of its own beside [the reconciler](plugins.md#the-reconciler), as what it asks for is no need: a listener wants all that there is, also what the policy would never ask for, and once more what failed. Its answers and failures are stored as the others are. The hub by itself stops at the first cover and passes over an album that has art. A look asks by every key that has no answer, or one that is too old, and downloads every picture that was offered, so that its size is the picture's own and the same picture is known as such.

- **It goes before the background task,** which waits until no look is under way and sends nothing that it had planned before. Each service is asked for one thing after another, and the services at the same time. Explicit looks have `Priority::Interactive`. The automatic task uses `Priority::InView` for the current page.
- **It keeps to the same limits:** the shared quota, service waits and credential checks. It tries again what failed for this album within the hour, once.
- **A second look at the same album joins the first.** What is under way or stored by then is not asked for again, and what failed is tried once more.
- **What an artist links to is asked for first.** The services that are asked by it, or whose pictures are judged by it, follow in the same look. Every key is `asking` until it was said, also where it was known before and is only asked for again.
- **It asks for a picture once,** whether it was picked, offered by one key or by two (`Tried`).
- **It says how far it is.** Each step sends a `library` event with the word `artwork_offers`, which is sent for nothing else and changes nothing that shows. Looking is over once neither a key of `artwork.offers` nor its `pickState` is `asking`. A lane stores each answer before it marks the step as tried. The chooser reads lane progress before it reads the library, so it cannot report a completed download alongside an older tile that still lacks the picture.

It sends an album's artist and title to Apple also when the album has a match or art, unless `itunes_names` is off.

## The listener's choice

A choice is a row of `curation_decision` of the kind `cover_choice`, written as a match chosen by hand is (["Decisions by hand" in `docs/internals/identification.md`](identification.md#decisions-by-hand)). A test pins its JSON.

| In the record | What it is for |
|---|---|
| `items` | The files it was said about: every file of the release that is not retired, by its `source_item` row |
| `releaseId` | The release that had them then. No choice is found by it |
| `choice` | `picture`, `own` for the small cover of the files, or `none` for no cover |
| `over` | The hash of the files' own art that it was made over. Left out where they had none |
| `source`, `asset`, `address` | The service, its own name for the picture, and where that is. They are enough to download it again with no offer left. `address` may be left out |
| `credit`, `link`, `editionUnsure` | What is shown with it |
| `hash`, `width`, `height`, `foundBy` | The bytes that were picked, and what found them. Each may be left out |

**It is in force while one release has exactly its files, and their own art is what it was made over.** Otherwise it waits, and is in force again once both are as they were. So it follows its files through a retag, and a `cover.jpg` that is saved after a pick shows in its place, until it is removed. A new choice withdraws every older one that shares a file with it, in the same write.

**Of an artist** a choice is a row of the kind `picture_choice`. It has the same fields for the picture, and in place of the files `artist`, the ID that it goes by, and `role`, which is `artist_portrait` or `artist_header`. The ID is the MusicBrainz ID, or the one that the library has for an artist without any (`ritornel:artist`). A choice by MusicBrainz ID applies to every listed artist with that ID, including one identified through release credits. If the credits cease to identify an artist, the choice waits for that ID to return. A choice by the library's own ID follows that artist through a merge. A picture in the picture folder does not replace a choice. If a local choice and a choice by MusicBrainz ID come to apply to the same picture, the newer choice wins. Automatic withdraws every choice in force for that picture in one write.

**What shows is projected** into `artwork_display`, as a row with `override_own = 1` (`project_choices`): in the transaction of every choice, in that of every catalog projection (`ProjectedHook`), as a scan may have changed the files or their art, and at start (`project_shown`).

- **The files' own cover** is in the row with `own` as its source and its reference, which no service has as its key. No answer credits it to anybody, and the cache does not count it among its pictures. So it outlasts a restore and a lost cache as the files' art does.
- **Nothing replaces a pick.** While the cache does not have its bytes, the row names no picture and the album shows none. It is downloaded by what the record says, whether its match stands and its offer is there or not. The hub fetches a shared pick once per decision. A listener can retry it from any alias with `artwork.look`. A service that cannot be reached is tried again after an hour, also by a server that was started since. One that has the picture no more is not asked again in this run, unless a listener looks. `pickState` of `artwork.offers` says what is in the way.
- **A pick may outlive its address or its service.** One whose record has no `address`, or whose `source` this version does not know, shows for as long as the cache or a file has its bytes. After that nobody is asked for it and its `pickState` is `not_there`. The choice still stands, with its credit, and undoing it works as ever.
- **The cache keeps what was picked,** also while the choice waits. Which picture that is stands in an offer of its own, with the `key_kind` `picked` and the ID of the choice as its key (`PICKED`), for as long as the choice stands and the cache or a file has the bytes. So a pick finds its picture again also when its record has no hash and its offer is gone. That offer is no tile, and no automatic cover rests on it. A choice that stands without one, in force or not, gets it back at start and after an undo if the cache has the bytes in its record (`Covers::show_held_picks`). An offer of the same cover has it from then on too. One of an artist waits for a download of its own, as neither the size of the whole picture nor whether it has a face is known.
- **A picture is had from the cache or from a file as it is now.** An `image` row that only an earlier revision of a file still has does not count (`HAS_A_FILE`).
- **A refused or replaced match** leaves a cover choice in force. An offer that goes away leaves the choice in force for any picture.
- **It is no evidence.** The mark that says whether albums are to be identified again passes over the rows of both kinds (`evidence_key`).

**Going back to the automatic cover** withdraws the choice. So does picking the files' own art, unless that is a small cover: this is a choice of its own (`own`), also while nothing better was found, and has no more covers looked for. Where the files have no art or a small cover, the first downloaded cover in the order that may show does so from the same write on, also with lookups off.

**Undo puts back what an act changed.** It withdraws a new choice and restores all choices the action withdrew, oldest first. This also restores the choices withdrawn together by Automatic. It is refused as `plan_stale` once another choice was made for any of the files, also for one that only a choice to be put back was about. What was found since is no reason to refuse it. A pick that is put back shows from the cache if that still has the bytes in its record, also when it waits first or the server stops right after the undo, and is downloaded otherwise.

**A listener acts on what they were shown.** `seen` stands for the release, its files, its names and match, their own art, the offers with their pictures, the choices that share a file, the picture of a pick in force, and the tiles with their sources (`ArtworkChoices::seen`, `Tiles::seen`). The write of a choice compares it in its transaction, all but the tiles, which are worked out from the rest.

## What is stored

Three tables in `library.db` have it. Each row goes by a subject: what the picture is of (`subject_kind`), its key, and its `entity`, which a rebuild of the catalog keeps. The kinds are an album's cover, an artist's portrait and header, and the portrait of somebody credited, who has no `entity` and goes by their ID at a service, such as `discogs:artist:72`.

| Table | A row is | Goes when |
|---|---|---|
| `artwork_lookup` | What a source said when it was asked by one key: it has pictures, or none. A source that could not say has no row. An answer about an artist names their MusicBrainz ID as its match, and counts while they have that. One about somebody credited names the ID that they go by. | The match that the key came from is refused. Its offers go with it |
| `artwork_offer` | One picture of such an answer: its reference, its address where that is known, its credit, and how far its download is (`pending`, `stored` or `dropped`) | Its lookup goes, or a new answer to the same key is without it. That of a pick goes with its choice, or once the cache has lost the picture and no file has it |
| `artwork_display` | The downloaded picture that shows for a subject, or that a listener chose what does (`override_own`) | No stored offer that counts has its picture any more, the cache has lost the bytes, or it is misshapen or small and the files have got a small cover since. An override goes only with its choice |

What is wanted and what shows are apart. The first two say what there is to download, and are the same whatever the cache holds. A row of `artwork_display` names a picture only once the cache has a file of the right length for it (`Covers::show_fetched_picture`), and showing what shows already writes nothing.

**An override** (`override_own = 1`) goes before the album's own art: with a picture it is a listener's pick or the files' small cover, and without one the album shows none. A cover that is found leaves it as it is, and so do a new answer and a refused match. What writes it is [the listener's choice](#the-listeners-choice).

A picture that was downloaded has an `image` row, as any other has, with its colour. `image.content_hash` is the BLAKE3 of the bytes, so a picture that a file has too is one row. The row goes with the last file, portrait, offer or display that has it, and so with the choice that alone had it.

**A refused match takes its covers with it.** `Catalog::refuse_match` deletes the lookups and offers that were found by the refused release or its album, in the transaction of the refusal. When the cover that shows was one of them, none shows. A picture that the names had found as well stays, and from then on may be another edition's.

**An offer that a match found counts only while that match is in force:** the one a listener chose, or else the one that was attached and not refused, or was suggested where [the settings have that count](#covers-of-suggested-matches) (`cover_match`). Undoing a match, choosing another, withdrawing one whose files have changed, or storing what a new lookup found in its place leaves its rows and takes away the cover that only they found, in the same transaction and also with lookups off. What is left of them neither keeps a cover nor gives it their credit.

**Nothing takes the place of a cover that goes** in the same write. That holds for a refused or undone match and for a new answer that is without it. The rows do not say which cover comes next, which is for `ArtworkPolicy`, nor whether its bytes are held, which is for the cache. The stage is woken and finds the next one.

**An answer goes by the match's release** where there is one, also when it was asked for by the release's album. A refusal names the release, and may not know of an album that only the stored release names.

## The picture cache

`cache/pictures/` has the bytes as they were downloaded, each in a file named by its content hash. `picture_cache` in `server.db` has a row for each, with its size, when it was last used, and a hash of its size and pixels as they are shown, by which the same picture from two sources can be known. A picture is held when it has both a file of the right length and a row.

- **Order of writes.** A picture is stored as file, then index row, then library row. It is let go of in the order library, file, index. So the library never names a picture that was not held, and what a crash leaves behind is removed later.
- **Budget.** The pictures that no release shows may take 512 MiB together (`PICTURE_BUDGET`). After each download the ones used last are given room first, and those that do not fit are removed. One that is too large for what is left takes no room from smaller ones. One that shows or that a listener picked is never removed and does not count, and neither is the one just downloaded if its offer still waited for it.
- **What goes with a picture.** Its offer waits for a download again. Its scaled copies and colour in `cache/covers/` are deleted, unless a file of the library has the same picture: they may be all that is left to serve while its folder is offline.
- **One lock.** Reading a picture and saying that one shows take it shared, adding and removing take it alone. So none is removed while it is read, or between the check that it is held and the row that shows it.

## Lost pictures

No backup has the cache or its index, so a restored hub has every row and none of the bytes.

- **At start,** before anything is served, `Covers::reconcile_displayed_artwork` compares the pictures that the library names with those that the cache holds. The missing ones are taken from `artwork_display` and their offers wait again, in one write of the library. The row of a picked cover stays, without its picture, unless a file that is there or an artist's portrait is the same one, which is served from there. Its `picked` offer stays too, as the record may not say which bytes were picked. After that the covers of suggested matches follow the setting. A restored hub shows none by then, so that adds no write. When none is missing, no cover goes with the setting and every pick has the picture that the cache has for it, nothing is written.
- **While running,** a render that finds a picture's file gone, or with other bytes, does the same for that one and answers that there is no such cover. That is a 404 and not a failure. So does `Covers::show_fetched_picture` for a picture that was stored and is gone before it shows.

What the sources said stays in both cases, so with lookups on only the pictures are asked for again. `ritornel-diff on-demand` expects the write of the first start (["Comparing an on-demand backup" in `docs/internals/cutover.md`](cutover.md#comparing-an-on-demand-backup)).

## Display and devices

**An artist's portrait** is read as ["Portraits and headers"](#portraits-and-headers) says by the Artists list, the artist's page and search (`list/rows.rs`), and by the reads of the history that show artists (`history_heard.rs`). Their header is only on their page. A satellite's copy of the library has what the hub has. The portraits beside the songs of a device come from the picture folder alone.

**Every read for display of a cover** takes the first of these that there is: an override, as it is, the album's own art unless it is small, the downloaded cover, and the small art. The SQL for it is `shown_cover!` in `ritornel-store` (`cover.rs`), and `small_own_cover!` there says which art is small. These are the lists, album and artist pages and search (`list/rows.rs`, `list/search.rs`), the list of matches (`match_row.rs`), the count of releases with a cover (`stats.rs`), the queue and Now Playing (`catalog.rs` in `ritornel-playback`), and the history reads (`history_heard.rs`, `history_store.rs`). The picture has the `imageId` that clients know already and is served by the same route. `Covers::render` reads the cache after the library's own files.

**Every read for a device** takes `release.display_image_id` alone: planning (`sync/store.rs`), what is on a device (`sync/records.rs`), its plays (`device_log.rs`), and the bytes that are sent (`Catalog::original_cover`), which come from the library's files and never from the cache.

**A change of which album cover, artist portrait, or artist header shows is told as `InvalidationSet::ARTWORK`,** and to clients as the word `artwork` of the `library` event. A change of which credited person's portrait (`person_portrait`) shows is told as `InvalidationSet::CREDITS`, and to clients as the word `credits` of the `library` event. Both raise the library's revision and not that of its catalog, so albums are not identified again, neither wakes a device, and both wake `Stage::Artwork` (so a lost cached portrait is re-downloaded while its album stays in focus). `InvalidationSet::ARTWORK` also updates `provider_hints` and has the song that plays read its cover again (`artwork::follow`), so a player tells its clients of that as a change of its state; `InvalidationSet::CREDITS` does neither, because only `albums.credits` shows `person_portrait` rows. What a service said while nobody looked, and a picture that is stored and does not show yet, are told to nobody. What it said to a listener who looks is told as `artwork_offers`, which raises no revision and wakes nothing in the server.

**Where a cover comes from** is in `coverSource` of `albums.get`, which is there only while a downloaded one shows: the service, whether it may be another edition's, and the credit line with its link where the service asks for one. Those of an artist are in `portraitSource` and `headerSource` of `artists.get`, and `portraitSources` of `albums.credits` has the credits that the portraits of the people in it require.

## Decisions

- **The cache is outside backups.** Every picture can be downloaded again, and the rows say from where.
- **What shows is not in `release`.** The catalog is made again from the files at any time, and devices are planned from it.
- **BLAKE3 for content and pixels,** as for every other picture, so that the same bytes are one `image` row whichever way they came.
- **The budget leaves out what shows.** Otherwise a large library with many downloaded covers would have no room for any other picture.
- **A misshapen cover is not dropped.** It may be all that there is of an album, and is the listener's to pick.
- **A cover of the files from 300 pixels on is left alone.** It was put there by somebody, and looks well enough in a list. Whoever wants a larger one can choose it.
- **Suggested matches are off.** The cover of another album is worse than none, and a suggestion is what the hub is not sure of.
- **No job.** A row in `jobs.list` would be there for as long as albums without art are, and would say less than the counts.
- **A choice goes by files and by their art,** and not by the release, which a retag replaces. The later word counts: a picture that the listener puts beside the files after a pick is one.
- **A choice for an artist goes by their ID alone.** A picture folder is filled by a tool as often as by a listener, so a picture that it puts there later does not replace what the listener picked here.
- **The hub crops, and not the client.** Faces are found once, in the whole picture, and every client shows the same. A crop from the scaled copy would be too small for a large circle.
- **People are looked for on demand.** An album credits dozens, and a library many thousands, most of whom nobody looks at.
- **The faces are found in `apps/server`.** The catalog, which the iOS player is built with, has no model and no inference engine.
- **A pick is for display.** Devices are sent the art of the files, whatever shows here.
- **`seen` of a match leaves out the cover.** One may be downloaded while a listener looks at a match, and is no reason to refuse their decision (["What was seen" in `docs/internals/identification.md`](identification.md#what-was-seen)).

## Known limits

- An album with only a small cover does not go first once its page is opened, as one without any does.
- A satellite's own player shows a cover that is found while a song plays from the next song on.
- An album whose lookup at MusicBrainz fails each time is not looked for by its names either.
- An offer with a new address loses its picture before the new one is there, unless another key found that too, so a service that fails between the two leaves the album without that cover for an hour or more.
- An older offer is asked about again only while nobody looks, so an album with art of its own or a choice of the listener's keeps the small copies in its chooser.
- A picture that was downloaded less than an hour before the cache lost it comes back only once that hour is over, or after a restart.
- An album that became part of another keeps its rows under the old `entity`, where nothing reads them.
- With lookups off, an album whose choice stops being in force through a scan shows no downloaded cover until lookups are on: only the reconciler and the listener's own acts have the automatic one show.
- A service that serves other bytes for a picked picture is believed.
- An album whose only cover from the archive is small has its artist and title sent to Apple, unless `itunes_names` is off.
- A large front of the archive that comes after four others of its key is not found where one of those can show.
- A cover that was picked while its match was only suggested says that it may be another edition's also once that is accepted, as its record is not written again.
- If MusicBrainz later identifies an unknown artist as a group, an existing version 2 portrait keeps its framing until the original is downloaded again.
- A portrait that was dropped for want of a face, while nothing was known of the artist, stays dropped once MusicBrainz says what they are.
- The portrait of somebody credited stays after the last album that credits them is gone, and counts as one that shows.
- Somebody whom only Discogs knows and whose pictures there have no face has each of them downloaded once, to find that out (except untyped credits appearing solely under `Artwork` or `Business`, which stop after the primary picture).
- A portrait already stored from a mismatched Wikidata item stays until that key is looked up again.
- The credit of a picture from Wikimedia Commons is stored as it was read. One from before its author was cleaned is cleaned each time that a call gives it (`clean_credit` in `apps/server/src/dispatch/artwork.rs`), and the stored line stays until that key is looked up again.
- A group whose portrait is a folder's or a listener's choice, and whose header is a choice, is not looked for, so an answer without its members stays.
- An artist who became part of another keeps their rows under the old `entity`, where nothing reads them. A choice by MusicBrainz ID follows.
- A pick that was made before its picture was downloaded, was replaced after its offer had gone and is put back is downloaded again, as its record does not say which bytes it was.
