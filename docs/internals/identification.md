# Identification

Identification decides whether a release that an online service describes is the album that some files hold, so that what the service says about it can be shown with the album. The rules are pure functions in `crates/ritornel-domain/src/identify/`. `crates/ritornel-catalog/src/identification.rs` reads what a release of the library is identified by, and `crates/ritornel-engine/src/identification.rs` asks the providers and tries the steps in order. A hub does it by itself (`apps/server/src/identifying.rs`) once online lookups are on, and stores what it decides (`crates/ritornel-catalog/src/identification_store.rs`). The hub can attach an album by ID, table of contents or name. A listener can choose or refuse a match (`crates/ritornel-catalog/src/match_decisions.rs`), or pick another from what MusicBrainz has (`crates/ritornel-engine/src/match_candidates.rs`). Nothing it stores changes the library. What a release is matched to joins artists and albums in the catalog (["Reconciliation" in `docs/internals/identity.md`](identity.md#reconciliation)). See [`docs/internals/plugins.md`](plugins.md), "Credits" and "Discs", for the providers, [`docs/internals/corrections.md`](corrections.md) for how a disc ID is read from a rip log or CUE sheet, and [`docs/internals/identity.md`](identity.md) for how files become recordings and releases in the library.

## How it works

```text
library ──► Releases::evidence ──► identify (engine), step by step:
              file_identifier   identifiers_to_try ──► CreditSource ──► candidate ──────► identify (domain)
              disc_id           each disc's IDs ─────► DiscSource ────► disc_candidate ──► DiscSearch
              toc               a disc's lengths ────► DiscSource ────► disc_candidate ──► DiscSearch
              search            SearchTerms ─────────► AlbumSource ───► disc_candidate ──► DiscSearch
          ──► Attach, Ask, Tie or Nothing ──► StoredDecision: attached, suggested, tie or nothing
```

1. `Releases` reads the library once, on a connection that writes nothing. `Releases::evidence` gives what one release is identified by: its files in playing order, with the title, artist and length of each, the names they give the album and its artists, the identifiers they carry, and the tables of contents of its discs.
2. `identify` in the engine tries the policy's steps in order. A step that has nothing to look up is passed over. The first that attaches a match that fits exactly ends the search, and so does a tie of such (see "Where the search ends").
3. A provider failure stops the lookup. `Failed` identifies the step that asked. The reconciler retries after the provider recovers, including when a cooldown interrupts a check for rival albums.
4. When the files alone do not say enough to tell a release by (there are too few, or one has no known length), nothing is asked.
5. When no release is found, the reason tells whether one was asked for (`NoCandidate`) or no step had anything to look up (`NoEvidence`). An identifier that no provider takes is not looked up.

### Copies of a track

A release can have several files on one track of the library, as when an album is there as a rip and as a download. They are taken for one file when they agree: the same disc and track number, the same title and the same artist, as those are compared, and lengths within 100 ms of each other (`are_copies`). The numbers are each file's own (`file_numbers`): what its tags say now, with their corrections, or the disc that its album's title or its folder implies. A file without a disc number counts as on disc 1. The number that the library shows for the track is not enough, because a file that is tagged as another disc or track and scanned again may stay on the track it was on. That file has the title, artist and length of the first copy in the library and the release IDs of all of them. The names and artists of the album are counted over every copy. A disc is known when a layout places a copy of each of its tracks, and the logs beside two copies are of one disc.

**It is all or nothing.** When the copies of any one track differ, or have no track number, every file of the release counts alone. Nothing then says which copy the album has, so none is picked, and the release fits only an album with as many tracks as files.

**A copy that agrees and says nothing new changes no decision,** whether it is added or removed. Copies agree by what is compared, though, and `describing_hash` is of the words, lengths and disc numbers as they are. So when the first copy goes and the next one has another capital letter, is 40 ms longer or names a disc where the first did not, the hash is another. The check then treats that as any new tag ("When a decision stands" below): a match made by the files’ one release ID or a still-valid exact-disc waiver stays attached, and any other is a suggestion until the next lookup makes it again. A copy that brings a release ID, a name of the album or a disc of its own changes the evidence as well. What a listener is shown, chooses for and refuses is about every file all the same.

### Where the search ends

A match is complete when every release that a provider might have named was looked at. It is not complete when another that may fit as well was left out. How well it fits is its tier: `Exact`, `Near` or `Part`, the best first ("The fit test" below). A match is attached when it is complete, its automatic checks pass and the step that found it is `attach`, and is a suggestion otherwise. What a step finds decides whether the next one is tried:

- **One `Exact` match that is attached, or a tie of `Exact` ones, ends the search.** The steps after it are not tried, so they can neither replace a match nor turn it into a tie.
- **A suggestion leaves later ID and disc steps open.** Under a custom order, a later step can still attach the album or find another that fits as well.
- **Any other match or tie is remembered,** and the search goes on. A later answer takes its place only when its tier is strictly better. So an `Exact` match by a disc ID replaces a `Near` one by a tag, and a `Part` does not. A looser answer never replaces a better one, not even an attachment a suggestion of its own album.
- **What a later step finds beside a suggestion** depends on the album, where both fit alike. The same album leaves the suggestion as it is, unless the later step attaches it, or suggests it completely where the first was not complete. Another album makes a tie of the two, whether or not either is complete, as nothing tells which of them the files are. A later tie takes the place of the suggestion when it has that album, as when the files name two of its pressings, and has the suggestion added when it does not. So a tie always has two releases or more.
- **Only `Nothing` reaches the fallback name search.** An attachment, a tie or a suggestion skips `search`, even for a partial match or an incomplete answer. The listener can still search by name in the candidate picker.
- **The best tier wins before ties are counted,** within a step and across steps. Two releases that fit alike are a tie only when none fits better. A tie counts as complete, and gives way and takes the place of others by its tier as a match does.
- **Nothing** leaves it to the next step.

**A release that the listener refused, or one of an album they refused, is left out of every answer** before it is tested, whichever step named it. An ID in the files that was itself refused is not looked up: its service may have joined it to a release of another album since, which the files do not name. So it makes no tie, and does not keep the table of contents from being tried. When nothing else is found, the reason is `refused` rather than why the others did not fit.

### By identifier

`identifiers_to_try` picks the identifiers to look up from those that the files carry and a provider takes (`CreditSource::takes`): by scheme in the policy's order, and in each scheme the one that most files carry first. When there are more than the policy lets it try, a release that fits is only suggested, as one that was not tried may fit too. The domain's `identify` tests the releases that come back and keeps those of the best tier. Of these it gives the release of the first scheme that has any, when it is the only one there. Several of that scheme are a tie. Two identifiers of one release count once, and it is a failure when the provider gives two accounts of it that differ in what is compared.

### By disc

A disc ID is computed from the layout that a rip log or CUE sheet gives a folder's files. A release's discs are the layouts whose every track is one of that release's files, so two albums in one folder do not share them. A provisional layout, one that no file matches, and one file that holds a whole disc give none. Two layouts are of one disc only when they are of exactly the same files, or of copies of them, in the same order. The logs and sheets beside those files may differ about where the first track starts, and then the disc has more than one ID: each is asked about, and a release named for any of them has the disc. Two layouts that share files in any other way contradict each other, and the step then has no disc to go by for that release. A layout that has the files in another order than the release plays them is no disc of it either.

**A disc whose files lack their gaps is only ever suggested** (`Disc::gapless`). A log may have the whole disc and its files not, and lengths that are only about right may be another disc's. Such a disc is known only where no other layout has any of its files exactly. Its ID and its lengths are looked up as any other's, but a match by it is not complete, so it is left to the listener, with the reason `missing_gaps`, whatever the policy says of the step. An album with one such disc of several is treated so as a whole.

`DiscSearch` takes one disc after another, in playing order, with the releases named for it:

1. What identification uses of one edition must be the same in every answer: its album, its titles, version notes, disambiguation and artists' names, its music tracks with their titles, credits and lengths, its barcode, formats and non-audio media, how they are divided among its media, and its year. When it is not, or when an edition comes without an identifier of its album, the answers contradict each other, which is a failure. Nothing else that a service says of it is compared, such as its country or the IDs of its recordings.
2. An edition must pass the fit test, as any other, or some of its media must (step 4).
3. It must have every known disc: the medium that the disc ID names must be the one whose numbered tracks are that disc's files. So each disc is a medium of its own, and a later one than the disc before. With a possible name search ahead, every usable disc ID is checked so a later disc can still contradict an album found by name.
4. An edition that does not fit as a whole may still fit by its media, as a CD does whose set has a DVD that was never ripped. Each disc's files must fit the medium that its ID names, alone, each medium must be a later one than the one before, and together the media must fit the album, with each disc's files on its own medium. So the known discs hold every file, but for a hidden one, and none takes turns with another. An ID may be of several media, and the first choice of them that fits counts. Media that are all of the release are no part of it: only step 3 says whether they fit. This is a `Part`. The match has the tracks of those media and no others, so that `fit` can test what is stored again, and beside them how many tracks the whole edition has (`Candidate::edition_track_count`), which is what is shown. While only some discs were asked about, the edition stays open (`DiscSearch::is_open`) as long as it has a later medium for the next.
5. The editions of the best tier are grouped by album. Those of one album are its pressings, and the files are that album. Editions of two albums or more are a tie, which attaches nothing.
6. One of them stands for the album. Nothing says that the files are of that very edition: another may have the same discs, and a service need not know them all.

**The album is the match.** A representative edition supplies the credits, artist IDs and cover. The automatic match summary omits the country and format because another pressing can fit just as well. Among equally fitting pressings of one album, the hub prefers one that passes the automatic checks. A disc layout favours physical editions over downloads. With a rip log, the hub prefers a CD and then a matching CUE `CATALOG` barcode. A code of all zeros carries no information. The `earliest` rule breaks remaining ties by earliest known year and then lowest identifier.

**Missing audio needs confirmation.** A `Part` that leaves out media can attach only when every omitted medium is known to be non-audio, such as a bonus video DVD. An unknown format or a DVD-Audio disc requires confirmation. A hidden track alone does not imply a missing disc. Such a match by a disc's ID is suggested for `part_of_set`, unless the disc lacks its gaps, which goes first. When the other discs are in the library too, the catalog can put them together (["Disc sets" in `docs/internals/identity.md`](identity.md#disc-sets)).

**At least one disc must have two or more tracks.** Single tracks on unrelated albums can have matching lengths. Once a disc meets that threshold the hub checks every disc ID, including a one-track companion disc. When the usual fit fails, `DiscSearch::relaxed` can waive the service’s track lengths for a `Near` match. Exact disc IDs must account for every numbered file and every medium one to one, in order, with the gaps intact. Two of the artist, album and ordered track title checks must pass. Either the album name or an explicit album artist must agree. Track artists alone and `Various Artists` cannot substitute for that album credit. Conflicting positive version words rule out the waiver.

Before attaching such a match the hub checks for another album that fits strictly. A rival in the disc replies already settles this question and saves a name search. Otherwise the hub reads one search page and at most the first edition page of each of three other alike albums. A fitting rival or an incomplete listing leaves the match for review. A request failure leaves the lookup pending. Disabling name searches also disables the waiver.

### By table of contents

A disc whose ID the source does not know may be a pressing that nobody has entered. `toc` asks for the releases that have a disc of about the same track lengths, from the same discs as `disc_id`. Many albums have a disc of about the same lengths as another's, so most of what comes back is often other albums, and the fit test decides alone.

- **It runs only when no step before it found a release to test** (`only_without_candidate`). A release that was found and did not fit keeps it from running, and so does a set of which one disc is known. An `Exact` match or tie ends the search before it, and a looser one keeps it out too, as a release was found.
- **The rules are those of `disc_id`, but only an `Exact` fit counts,** and no part of a release. The answer does not say which medium is close, so any may be. The numbered tracks of one of them must be that disc's files, for each known disc. Pressings are grouped by album, and two albums are a tie.
- **An answer that may be incomplete suggests, and never attaches.** An album that was left out may fit as well as the one that was found, and nobody would see the tie. So a single album that fits is then left to the listener (`ask`), whatever the policy says of the step. Two albums are still a tie, and none is still nothing. The source says whether its answer is complete (`CloseReleases`). MusicBrainz can count up to 25 releases ahead of the requested offset. The count may grow on later pages. A lookup follows the count by the number of releases actually returned, even on short pages. When all 25 releases ahead of the offset arrive, the lookup asks for another page. The answer is complete when a page reaches the reported count with fewer than 25 releases, including an empty page at that count. If the page or byte limit stops the lookup sooner, the answer is incomplete. A decreasing count, a wrong offset, a repeated release or a page that cannot advance towards the count is a failure. For a set, every disc reply must be complete.
- **Every disc can name a rival.** The hub collects replies for all the discs before choosing. It tests each release against every known disc.

### By name

`search` is the fallback when no earlier step finds a match or a tie. It also runs when an ID names a release that fails the fit test. `SearchTerms` uses the album title without what taggers add or a final note in brackets. The search needs both a title and an artist.

An explicit `ALBUMARTIST` of `Various Artists` takes precedence. Otherwise the search uses the tagged album artist. When the files name more than 2 different track artists and more than one for every 3 files, the album artist tags must agree and more than half the files must credit that artist first. A credit such as `Moss Arcade feat. Fern Depot` or `Moss Arcade & Fern Depot` counts for `Moss Arcade`. This keeps a label, DJ or stray tag from directing a compilation search to the wrong artist.

Without a usable album artist, the search uses the credit shared by every track. If credits differ, it tries again without featured guests (`feat.`, `ft.` or `featuring`). Album and track artist names use `key` to compare spellings, ignoring differences such as accents, capitals and spacing. The search uses the most common spelling. If no artist is shared, it falls back to `Various Artists` only above both thresholds.

The engine reads up to **two search pages, six albums and twelve edition pages in total**. `albums_found` ranks groups by matching names, track count and likeness. The engine opens groups matching both names first. If one album fits, only larger multi-disc sets by the same artist can still challenge it. Other groups sharing just the album title or artist use the remaining budget only after a miss. Their editions can supply a second matching name through track titles. A group credit can even complete an exact match. Such a match still needs review (`search_details`) because the search hit alone lacked a matching name. `search.max_albums` can lower the album limit.

`SearchPage` counts raw hits before grouping and refusals. Search and edition pages advance from offset zero by the number returned. An automatic attachment requires a stable advertised total and every hit accounted for. Reaching a fixed budget or dropping a hit without a release group leaves a fit as a suggestion and settles a miss as `Nothing`. Repeating the same requests cannot extend the budget. A wrong offset, moving total, repeated hit or missing edition in the strict search prevents attachment and leaves a miss pending for a retry. The hub discards a missing or inconsistent group opened only for review. It keeps the other candidates and the strict search’s coverage.

**A search needs four files to attach.** Three can still produce a suggestion. An automatic match must fit exactly, agree with the albums named by each disc ID and put each known disc on one medium. The files’ disc numbers must agree with the division into media (`Policy::limits_by_numbers`). A second fitting album makes a tie. If the same search also finds a multi-disc set by the artist containing this disc, the listener decides which album it is.

### Automatic checks for names and tables of contents

Automatic attachment by either step requires an exact fit. A table of contents also needs the gaps intact. A download-only edition of a CD rip stays a suggestion. `Candidate::text_conflict` applies three further checks to both steps.

- **Versions.** Check every track, including those outside the required share of matching titles. A version named on one side alone needs support from the other album’s name or notes. Conflicting versions also prevent attachment. The checks include language markers such as `-JP ver.-`, clean edits and re-recordings.
- **Various Artists.** At least 90% of paired files must agree with their tracks’ artist credits. When file and track counts agree this includes hidden tracks. Missing credits count against that share.
- **Classical performances.** When at least half the numbered titles have movement or catalogue markers, the files must name a credited performer. The check uses the album title, `ALBUMARTIST`, `ARTIST`, `PERFORMER` and `CONDUCTOR`. Composer tags and the semicolon separating composers from players in a classical release credit help distinguish their roles. Without either, the check treats the leading credit as a possible composer unless a performance tag or ensemble name identifies a player. The check recognises composer names in filing order, initials and surnames. A player can appear on both album and track credits. A track-only credit needs evidence of a performer or ensemble. Naming only the composer leaves the performance for review.

### Review after a miss

When no step finds a match or tie, `Pool::review` compares eligible candidates across steps. A broken page sequence in the strict search still leaves the lookup pending. A refusal removes a candidate before this pass. An exact disc lookup must account for the discs in order. A suggestion always waits for the listener.

| Difference | Evidence required |
|---|---|
| `artist`, `album` or `titles` | Two of the three name checks pass and every length agrees. The reason names the failed check. |
| `unknown_length` | MusicBrainz lacks lengths. All known lengths and the three names agree. |
| `lengths` | At least 75% of lengths agree within 3 seconds, none differ by more than 30 seconds and at least 95% of titles agree. The artist and album match. |
| `album_type` | Only the release group’s classification adds a version. The release’s own title and notes agree. |
| `short_release` | One or two files need the entire numbered program, all titles, lengths and both names. A strict three-file search match also asks because attachment needs four. |
| `part_of_set` | At least three files fit complete consecutive media of a set. A match by disc ID that lacks other discs of audio has the same reason, and is a part of a release where this is all of one. |
| `track_count` | One to three tracks occur on one side only. All tracks on the shorter side, at least four, agree in order by title and length. |

Version conflicts, including one-sided markers, differing compilation track artists and an unconfirmed classical performer block relaxed names and lengths. These checks also apply to the matching media of a set and to the tracks aligned across a count difference. The aligned tracks must preserve disc boundaries. A conflicting CD ID or a download-only edition for a CD rip rules out a further difference. If the tracks of a one- or two-file rip fit and only the CD evidence blocks review, the saved rejection identifies the CD ID conflict (`disc_conflict`) or the format (`download_only`). Equal counts take precedence over a partial set or track count difference. At the best level each album contributes one pressing, by earliest year and then identifier. Equal-level albums tie even when different checks failed.

If no candidate qualifies, `Candidate::distance` ranks rejections by the number of name, pairing, title and length discrepancies, then by unmatched tracks and largest absolute time difference. The saved difference uses the same sign as the comparison. For example, “Track 2 · +51 s” means the file runs 51 seconds longer than the candidate’s track. If track comparisons alone pass, the reason can still identify a version, track artist or performer conflict. An unknown length on an unpaired hidden track has no file number to show. A lookup without a candidate has no such detail.

## The policy

The built-in `policy.toml` lists four steps in order. Each has an `on` switch and an `outcome` of `attach` (the default) or `ask`. The automatic checks apply even with `attach`. The `file_identifier` step lists identifier schemes in order. The other steps set a minimum file count for lookup (2 for `disc_id`, 3 for `toc` and ordinary `search`, with the short-release exception for name searches) and a representative rule. The `toc` step can wait for earlier steps to find no candidate. The `search` step limits how many albums it opens.

**Every step has the same numbers, and an ID is given some room.** `Step::limits` lets a release that `file_identifier` or `disc_id` found fit less than exactly, by the numbers in `[fit.named]`. `toc`, `search` and the candidate picker use the strict test. A direct credit link between editions uses only the length allowances from `[fit.named]` (`Policy::link_limits`).

| Setting of `[fit.named]` | As shipped | What it allows |
|---|---|---|
| `length_tolerance_ms` | 8000 | How far a file's length may be from its track's. It is never less than `fit.length_tolerance_ms`. |
| `free_last_length_from` | 3 | The last track may be of any length on a release of at least this many tracks, or on a medium of as many that is compared alone. |

`Policy::effective` lays overrides over the shipped policy. They are a table `fit` for the limits and one for each step, by its kind, with only the settings that change, and `order`, which names every step once and says in which order to try them. `search` may be left out of it and is then the last, so an order from before there was one still holds. A hub takes them from `[identification.policy]` in its `config.toml`:

```toml
[identification.policy]
order = ["disc_id", "file_identifier", "toc"]
fit.titles = 0.95
file_identifier.outcome = "attach"
```

An unknown step or setting, a value of the wrong type or form, or a number out of range is an error, in the file and in an override. A server with such an override does not start, and says what is wrong with it. `Policy::effective` is the only way to make a `Policy`, and a `Policy` the only source of a `Step`, so the rules never run on settings that were not checked.

`Policy::recorded_version` is stored with each decision: the shipped version, a hyphen, and the SHA-1 of every setting in force, such as `10-c3a5…`. It is made from the settings and not from how they were written, so an override that changes nothing gives the shipped value.

**Policy 10 includes the disc rules of Policy 9 and the name search rules.** `Policy::keeps_matches_of` recognises only the recorded settings of shipped versions 6, 7 and 8. Overrides that change settings trigger a new decision. Listener choices and refusals stand.

| Earlier decision | What the hub does |
|---|---|
| Attached whole album or tie | Keep it with unchanged evidence. A whole multi-disc match without stored media stays attached pending a fresh lookup. |
| Attached subset of a set | Check the omitted media before retaining it. When audio is missing or the stored row cannot establish what was omitted, demote it even offline and look it up again when possible. If nothing else speaks against it, its reason is `part_of_set`. So it is for a suggestion of policy 10 from before there was that reason, which is looked up again too. |
| Suggestion, including `toc` | Check it again. A complete guarded match can now attach. |
| Nothing | Try again under the new policy. |

The second MusicBrainz disc reader supplies additional evidence for these new checks. That reader change alone leaves qualifying earlier decisions in force. Other reader changes still request a fresh lookup.

## The fit test

`fit` compares an `Album`, which is what the files say, with a `Candidate`, which is what a service says: a release of an album, or an album that it knows by no release, as a Discogs master may be. Either is compared alike. A release fits in one of three tiers (`Fit`), or in none:

| Tier | What it takes |
|---|---|
| `Exact` | The strict test: every rule in the table below. |
| `Near` | The looser test, for a release that an ID names. Every file has its track. |
| `Part` | The looser test, with something left over: a hidden file that the release does not list, or other media of a set. |

All of these must hold for an `Exact` fit, with the shipped thresholds:

| Rule | Reason when it fails (`Misfit`) |
|---|---|
| Every file and every track of the release has a known length, hidden tracks too. | `UnknownLength` |
| There are as many tracks as files, and at least one. | `TrackCount` |
| Each file is within 3 seconds of its track. | `Lengths` |
| At least 9 in 10 titles match, in order. Two that each say a kind of version that the other side does not, such as `(Instrumental)` and `(A Cappella)`, never do. | `Titles` |
| An artist's name is at least 0.8 alike. | `Artist` |
| The album's name is at least 0.8 alike to the release's title or its album's. | `Album` |
| The files' names for the album say the same kinds of version (live, acoustic, demo, remix, karaoke, instrumental or a cappella) as the release does in its titles, its disambiguation and its version notes, or neither says any. | `Version` |

**The looser test** changes these rules and no other, and only for `file_identifier` and `disc_id`. It is tried where the strict one fails:

| Rule | What is allowed |
|---|---|
| Unknown lengths | A track whose length the service does not know is not compared by it. Each file's own length is needed still. |
| Lengths | A file may be 8 seconds from its track. The last track of three or more may be of any length, for the silence and the hidden track that some pressings end with. |
| Placeholders | Two placeholders in the same place match when they are the same, but for zeros before a number: `[untitled]` and `Untitled`, or `Track 01` and `Track 1`. An empty title matches nothing still. |
| Versions | A kind that only the version notes say need not be in the files' names, as the notes are of the album as a whole: MusicBrainz's are its release group's secondary types. The lengths then have to tell, so each track compared, the last one too, must have a known length within the 8 seconds. A kind that a title or the disambiguation of the release says must be in the files' names, and a kind that the files say must be somewhere on the release. |
| Titles | These are stricter here. A track's title that says a kind of version, such as `(Live)`, does not match one that does not, unless the other side says it of the album, or the two lengths are known and within 3 seconds. The lengths tell only what one side leaves out. |
| Hidden files | When the files still do not fit, those numbered 0 (`File::hidden`) and the release's hidden tracks are left out of the comparison. It is a `Near` when the release lists at least as many hidden tracks, and a `Part` when it does not. |

**`rank` puts releases in order** for whoever has to choose among them: by the tier, then those that do not fit by what came nearest, then by the earliest known year and the lowest identifier. A step picks among its best tier by it, and a tie lists its releases so.

The steps add `NoEvidence`, when there is nothing to look a release up by, `TooFewFiles`, when there are fewer files than the step requires, `NoCandidate`, when none is found to test, `Discs`, when a release that fits does not have each known disc on the medium where its files' tracks are, or is divided among other discs than the files' numbers say, and `Refused`, when the listener refused a release that was named. A miss with a candidate records the failed check and the closest release. Releases that fit and cannot be told apart are no misfit but a tie (`Unmatched::Tie`), which carries up to ten of them (`MOST_TIED`): each that fits by identifier, or one for each album by disc.

- **Likeness** is twice the longest common subsequence of two names, over the length of both. Names are compared by their letters and digits: without case, accents, spaces, a leading "the", or a number in brackets at the end, and with `&` as "and" and `$` as "s". A title of a track or an album that has no letter or digit, such as `!`, is compared by its symbols, and is like nothing but the same ones.
- **Titles** match when they are 0.8 alike, or when one of more than 4 letters is part of the other. A placeholder such as "Untitled" or "Track 01" matches nothing, on either side, in the strict test.
- **Album names** from the files are compared without what taggers add (a format or a year in brackets, a disc number). The release's titles are compared as they are. Both are compared again without a note in brackets at the end, which counts for a little less.
- **Versions** are read from every name that the files give the album, as it is written. A release's disambiguation is what its service tells it from others of its title by, such as `acoustic re-recording`. It is of that very release, so it counts as a title does. A note such as `(Live 2021)` is not compared as part of the name, and still says that the record is live.
- **A release** fits as a whole. Its tracks on every disc are compared with all the files. Only media that disc IDs name can stand for it ("By disc" above).
- **Hidden tracks** before a disc's first are compared when there are as many files as tracks with them, and left out otherwise.
- **Hidden files** are those numbered 0, by `file_numbers`: by their tags, or by the start of their names when the tags have no number ([`docs/internals/identity.md`](identity.md), "Tag extraction"). So is the file that a rip log or CUE sheet shows, by a layout that is not provisional and has the tracks' files exactly, to be the audio before the first track ([`docs/internals/corrections.md`](corrections.md), "Reading a layout"), also when it is tagged as track 1 beside the real one: it counts as track 0 of that disc and goes right before its first file, whether or not it names a disc. A disc whose files lack their gaps tells no such file, as hiding one could make the files fit a release that their own ID names, and attach it. A file that is on another release than the disc's first track is left as it is. A track number that a correction gave a file stands. Being hidden is in `describing_hash` only for an album that has one, so the hashes of every other are what they were.
- **An artist** is compared by the name that the release credits and by their own name at the service, where that is another.
- **Various artists** on a release fit when the search uses `Various Artists`, whether tagged or inferred (see "By name"). When the search uses a shared lead artist, the fit test compares that name alongside the original credits.

A fit rests on the `Candidate`, which is what the service said. It is stored, and `fit` makes the same test again, by the limits of the step that found it, when tags or the policy change, without the service. That shows whether the release may still be found, and not that it is the only one that fits.

## The comparison

`compare`, beside the fit test, puts the files next to the tracks of one release, for a person to see what fits and what does not. It decides nothing. It gives the reason why the release does not fit, by the same `fit`, and a row for each file and each track:

- **Pairs are those of the fit test.** Where the release does not fit, the numbered files and tracks are paired in order or by their numbers, whichever makes more titles and lengths agree, and in order where both make as many. So a missing file moves none of the others. Where several files have one number, such as the audio before the first track tagged as track 1, the one most like the track of that number goes beside it, by its title and then its length, or the first of those alike, and the others are alone. A file that the release has no place for is alone in its row, and so is a track that no file holds.
- **Hidden files** go beside the hidden tracks of their disc, where the release lists any, and are alone where it does not. In a release that does not fit they are set apart before the others are paired, also when there are as many files as tracks: a hidden file that the release does not list would otherwise move every other by one.
- **Discs.** `Candidate::media` has how many of the tracks are on each medium. A part of a set keeps a 0 for each medium that is not the files', so the place of a medium says which disc it is. Without it, every track is on disc 1, and files on several discs are paired with them in order. The files have their own disc and track numbers (`File::disc`, `File::number`), of which the disc is in `describing_hash` and the number in no hash.
- **A title differs** by the rule that the fit test goes by. The same words, or the same placeholder, never do.
- **A length differs** when file and track are further apart than the limits in force allow: 3 seconds, or 8 for a match by an ID. This is said of each row by itself. So the last track of a release that an ID names may be marked although the release fits, as the fit test lets that one be of any length. When either length is not known there is no difference to tell, and none is claimed.

### What the hub holds

`identification.compare` gives the comparison with what is held, and asks no service (`Catalog::held_matches`):

| What the row shows | What is compared |
|---|---|
| A match | The stored `Candidate`, by the limits of the step that found it. |
| A new tie or a saved rejection | The tracks stored with each candidate. |
| A choice, or a tie from an older hub | Each release, by what its service said of it when it was asked who made it (`credit_document`). Without such a document the release is given without rows. |
| No saved candidate | The releases that the files' own IDs name, where such a document is there, the one that came nearest first. Each is told by the ID that its service gives it now, so one that the files name by an old ID and by the current one is there once. One that was refused is left out, by the ID in the files, its own or its album's. |

With them it gives what a client explains the row by (`MatchComparisons`): the `step` and the `reason` of the decision, as on the row, the artist that the files name (`localArtist`, by `SearchTerms`), and whether a rip log or CUE sheet shows that files of the release are the tracks of a CD (`localHasDiscLayout`). So a suggestion in which nothing differs can say that it is only one for an `incomplete_answer`, and files of a CD can be told from an edition on vinyl.

An album that was only looked up by its discs or its names and fitted nothing has no comparison, as what was rejected is not stored. The documents keep neither the media of a release nor which of its notes are its own, so such a comparison has all its tracks on disc 1.

### Reading one release

A comparison, a search and a choice that is looked up need the evidence of one release. `Releases::read_of` reads it without the rest of the library, by the same code as for all of them, and gives the same `Evidence` with the same hashes. `one_release.rs` finds what else that turns on:

- **The folders of its files**, with every file in them, for the layouts of its discs. A layout also goes by the sidecars and the presence of music in the folder above and in those inside.
- **The folders beside one that names a disc**, such as `CD1`. The rule that makes such folders the discs of one album looks at all that are in the same folder.
- **Files anywhere whose album title is the same and names a disc**, such as "(Disc 2)". One with a tag for another disc takes that meaning from the title. They are found by looking through the stored tags, which is the one case that reads a whole table, and is passed over when no title in reach names a disc.

### The candidate picker

A listener who looks for another album goes in two steps, each with one request to MusicBrainz, and one for each further page of editions, before all background work:

1. **The album.** `identification.search` searches by the names in the files, or by those that the listener gives, and orders the albums as the `search` step does (`albums_found`).
2. **The edition.** `identification.editions` lists the editions of an album, each compared with the files by the strict test. `rank` orders them, so one that fits goes first and one whose lengths are not known last. Where every file says which disc it is on, an edition that is divided otherwise has the reason `discs` (`Policy::limits_by_numbers`). `identification.choose` and the `search` step go by the same test, and so do the check and the comparison of a match that the step found. When there are as many files as tracks with the hidden ones, all of them are counted on each disc, and only the numbered ones otherwise. Editions with the same track list are one: the same titles as names are compared, the same lengths in whole seconds, on the same media. The best of them stands for the others, unless the release's match is one of them, chosen, attached or suggested. Then that does, so that a client can mark the group as the current one. A group has the rank and the `misfit` of the one that stands for it. A match that does not fit comes after an edition that does, even where a twin of it fits: lengths may differ within a second, and disambiguations are not compared.

**Editions come in pages.** MusicBrainz gives 25 at a time, and fewer when they have many tracks, so the next page begins after as many as were given (`AlbumReleases::after`) and not 25 further on. `nextOffset` says where, until MusicBrainz's count is reached. A page that is of another place than was asked for, or that is empty before the end, is a failure, as following it would never end. Order and grouping are those of each page by itself.

**An answer is 512 KiB at most** (`MOST_BYTES`), that of `identification.compare` too. Each comparison first has room for what tells the candidate, its `pressings` and its `misfit`. That is little beside the limit, so a page of 25 editions has them all, and `nextOffset` passes over none. The `rows` then go to the first comparisons that there is room for. One whose rows do not fit, as of an edition far down a page for a set of many files, or of one with a thousand tracks and long titles, is given without any: a part of them would look like the whole. Only an answer without room for the comparisons themselves ends early, and `more` counts the rest.

`identification.choose` with the mode `look_up` then takes the edition, whether it fits or not. So an album with a file more than the release has can be matched, and the file stays as it is. Choosing another edition is no refusal: the old one can be found or chosen again. Neither step stores anything, and an album that was refused is still found, as the listener may have changed their mind.

## Stored decisions

`release_identification` in `library.db` has one row for each release with a decision. It is keyed by the release's durable `entity`, so a rebuild of the catalog leaves it as it is.

| Column | What reads it |
|---|---|
| `outcome` | The check and `identification.list`: `attached`, `suggested`, `tie` or `nothing`. The last two are stored so that the release is not looked up again. |
| `step`, `reason` | The check, by whether that step is still on, and `identification.list`. Both are open words. |
| `album_scheme`, `album_value` | `identification.list`, and the check of a match against a refusal: the album. They are `NULL` when the service does not tell it. |
| `edition_scheme`, `edition_value` | The same, and the check: the release that stands for the album. They are `NULL` when the service knows the album by no release. A match has an album, an edition, or both. |
| `basis_json` | The check: the `Candidate`, without the identifiers that the columns have. `identification.list` shows a match by it (`Candidate::summary`), and `identification.compare` its tracks. Only Rust reads into it. |
| `tied_json` | Each candidate’s `Summary` with its comparison basis. Older entries have the summary alone. |
| `near_json` | A `nothing` row can keep one rejected release, its basis and a concrete difference. Earlier rows start with `NULL`. SQLite checks the outcome and JSON object. Rust reads the typed fields and checks for an identifier, basis and nonempty difference. |
| `identifying_hash` | The check: a hash of what the release was looked up by, which is the identifiers its files carry and its discs with their tables of contents, and of the releases and albums that were refused for its files. |
| `describing_hash` | The check: a hash of what was compared, which is the names, titles, artists and lengths, the disc of each file, performance and composer tags, rip log presence and CUE barcodes. Policies before version 10 lack the last three kinds of evidence. Policies before version 8 also had no discs in it, so what one of them decided is checked by the hash without them (`Evidence::hashes_for`). It is all zeros in a match that was demoted, so that nothing equals it. |
| `policy_version`, `reader_version` | The check, to look the release up again under another policy or another reader of a service's replies. |
| `decided_at_ms` | `identification.list`. |

Schemes, steps and reasons are words, so another service or step needs no other column. `basis_json` has a type of its own (`StoredMatch`) and tests that pin its words, so that what the rules compare can change without making the rows that are there unreadable. A field that is missing or not known does not keep a row from being read, but for a title or the artist.

The table is apart from what the listener decides ("Decisions by hand" below) and from their other answers. The hub by itself writes nothing to `curation_decision`: a proposal's evidence is known by the newest row there, so a row written in the background would make every answer under way stale. Nor is it in `lookup_response`, whose replies are kept for good to correct the library by. A write to it advances `library_meta.rev` and not `catalog_revision`.

**Every write that changes a decision is told to clients** as a `library` event of the one word `identification`: each batch of what the hub decided, what the check withdraws or demotes, and each decision by hand. Nothing else the library shows changes with it, so no page needs to be read again, no list but one that is filtered by the match state, and no device's sync is planned again.

`identification.list` gives the decisions to clients, and `ritornelctl identification list` prints them. `ritornelctl identification compare <release>` shows saved track lists beside the files ([`docs/internals/contract.md`](contract.md), "Identification calls").

### Match state

Each release is in one of four states, for a client to group and filter by. The hub decides it in one place (`crates/ritornel-catalog/src/match_state.rs`), for the rows of `identification.list` and `albums.credits` and for the `match` filter of `albums.list` alike:

| State | When |
|---|---|
| `matched` | The outcome is `attached` or `chosen`. |
| `review` | It is `suggested` or `tie`. |
| `looking` | Nothing is decided, lookups are on, and there is a file for each track of the release. That is what the hub looks up next, so after a check these are the undecided releases that `library.coverage` counts as outstanding. |
| `unmatched` | It is `nothing`, or nothing is decided and the hub does not look: lookups are off, or a file is missing. |

An undecided release has the outcome `pending`. `identification.list` leaves it out unless a listener decided something about its files, or it is asked for: by its ID, or with all others by the outcome `pending`. Those are the releases that a tile stands for, so one that has no files any more is not among them, and `library.coverage` does not count it either.

A lookup that failed leaves a release undecided, so it is `looking` until one is answered. One that is decided and due to be looked up again keeps the state of its decision. A tile of `albums.list` that stands for several releases is in the state of each of them. In a list filtered by a state it shows a release that is in it: the one that it shows by itself if that is, or else the first of the others in the order that the shown one is chosen in. The tile keeps its place in the list, which goes by the one that it shows by itself. The filter goes by a decision's outcome without reading the match itself, so for as long as a stored match cannot be read, until the next check, the filter has the release as decided and its row has it as undecided.

### When a decision stands

`check` in the engine compares every decision with the library as it is and with the policy in force. It asks no service, so it is done with lookups off, and in a build that cannot look anything up.

**A match is attached only while nothing has changed that its search went by:** what the release was looked up by, what was compared, and the policy. Once any of these is another, the check does one of these things:

| What it finds | What becomes of the decision |
|---|---|
| Another release ID in the tags, a rip log or CUE sheet that gives another table of contents, files added or gone other than copies that add nothing, or a refusal made or undone | It is withdrawn, however well it still fits. |
| The listener chose the release's album | It is withdrawn, and nothing is looked up. |
| The step that made it is off, or no longer tries the scheme of the identifier it was found by | It is withdrawn. |
| The release that was found no longer fits the files | It is withdrawn. |
| It is a tie or nothing, and names, titles, artists, lengths or disc numbers have changed | It is withdrawn. |
| Anything else has changed, and the match is of the one release ID that the files name | It stays attached. |
| It is a tie, and the evidence or the policy is another in any way | It is withdrawn. Nothing is kept that its releases could be compared by. |
| Anything else has changed | A match is demoted: it is a suggestion from then on. Nothing stays nothing. |

A withdrawn decision is deleted. The release is pending in every case, so the hub looks it up afresh and stores what it finds. A demoted match is pending until then, also when the change is undone. Another reader of a service's replies makes a release pending as well, and leaves its decision as it is.

**A match by the files' own ID stands through a new tag.** Another search would look up that ID and no other, find the same release, and attach it. So a match that `file_identifier` made stays attached when the files all together carry exactly one release ID, the step is the first of the policy's and still attaches, and the release still fits by the limits in force. A release that fits less than exactly has to have no disc beside it as well, because `disc_id` would then be tried too and might find a better one. It has to have been found by the policy in force too, as a match from before version 7 has what its release says of itself among the notes that the looser test excuses. The ID is the one it was looked up by, or the decision would be withdrawn. A file's release tag is read as its first ID. Nothing is asked for this, and it holds with lookups off.

**A stored disc length waiver survives a retag** when the policy, identifying evidence and exact disc coverage still hold and the new names pass the same relaxed test. `might_find` and `is_named` both check the stored waiver, so an offline check can keep the attachment without asking MusicBrainz again.

**Every other match has a cost.** With lookups off, or while MusicBrainz cannot be reached, a new tag or a changed policy leaves former attachments as suggestions until the next lookup, though most would be attached again. The check cannot spare them. A second album that did not fit the old name may fit the new one, and then the files are a tie. Only the release that was found is stored, and none that was rejected, so only a search can tell.

**A release that misses a file is left as it is.** It has a track of which the last scan found no file, as when a disc of it is on a drive that is not there. What the other files say is not what the album is, so it is not looked up, and keeps the decision that it has. The policy counts for it all the same: the decision is withdrawn when its step is off or its scheme not tried, or when it is a tie, and demoted under any other policy. An album that was ripped again has a file for each of its tracks, though those of the old rip stay missing for good, so it is identified as any other.

A decision about a release that is no more is withdrawn, and so is one about a release that was joined to another. A row that cannot be read is logged and counts as no decision, and costs no other release anything.

## Decisions by hand

A listener can accept a release's match, say that it is not this album, name another release, and undo any of these. Each is a row of `curation_decision`, the ledger of the listener's other answers ([`docs/internals/corrections.md`](corrections.md), "Answers"), so it has an actor, is never changed, and is undone by a `withdraw` row. The kinds are `match_choice` and `match_refusal`.

| In the record | What it is for |
|---|---|
| `items` | The files it was said about: every file of the release that is not retired, by its `source_item` row, a missing one included. |
| `releaseId` | The library's release that had them then, by its `entity` row. Nothing goes by it. It is there so that another rule could, as no row can be written again. |
| `edition`, `album` | The release at the service and its album, as scheme and value. `album` is left out where the service does not tell it, and `edition` where it knows the album by no release. |
| `title`, `artist`, `year`, `country`, `formats`, `trackCount`, `link` | To show, as they were. Each may be left out. |

`Record` is a type of its own, and tests pin the JSON of both kinds: what a client is shown of a match can change, and rows that are in a listener's ledger cannot.

**They go by files, as the ledger's other answers do.** A release can be joined to another or split when files are tagged again, and its ID then says little about which files were meant. `by_hand` finds the release that each file is on now:

- **A choice is in force while one release has exactly its files.** Otherwise it is dormant: the release is looked up as any other, and `identification.list` gives the choice with each release that has some of its files. It is in force again once they are together. **It never stands against a later refusal** of the same release or album, and is dormant until that is undone. A new choice undoes every older one that shares a file with it, in the same write. A release without files takes neither a choice nor a refusal (`invalid`).
- **A refusal counts for every release that has any of its files.** It blocks the release and its album, by every step.

**A choice ends the search.** `identifiable` leaves the release out, so the hub does not look it up. The choice deletes its row in `release_identification`, and one that was stored while the choice was dormant is withdrawn by the check. A lookup that was under way stores nothing: its `Mark` holds the ledger's newest row, but for those about covers, so it reads the library again and finds the release gone from it.

**A refusal is part of the evidence.** `Evidence::refused` holds what was refused for the release's files, and the steps pass over it. It is in `identifying_hash` too, so making or undoing one has every release that it is about looked up again. Until the check has run, a match that is refused is neither listed nor there to accept (`ByHand::found`). `Catalog::refuse_match` is the one place that writes a refusal, and all that goes with a refused match goes in its transaction, the covers found by it among them (["What is stored" in `docs/internals/artwork.md`](artwork.md#what-is-stored)).

### What was seen

**A listener can only act on exactly what they were shown.** Each row of `identification.list` has a value, `seen`, which `identification.choose` and `identification.refuse` send back. The transaction that keeps the decision makes the value again of the release as it is then, by the same function (`MatchRow::seen`), and answers `plan_stale` when it is another. For a release that was looked up, that is once the lookup has returned. There is no other test of whether anything is out of date, and no value that matches more than one state.

`seen` is a BLAKE3 digest of a whole `MatchRow`, so a field that is added there is compared as well. Only the cover is not, as one may be downloaded while the listener looks:

- the release's row, and how the library shows it: title, artist and year;
- each of its files in playing order: its `source_item` and path, its track, the disc and track number, whether it is missing, the revision that its tags and its audio were last read as, and the listener's answers that correct its tags;
- what its discs are told by, for each folder that has a file of it: the other files in that folder, and the rip logs and CUE sheets in it, in the folder above and in those inside it;
- what was found in the background, whole: outcome, step, reason, the `Candidate` or the releases of a tie, the evidence and the versions it was made by, and when;
- the choice, the dormant choices and the refusals that stand, also those that a row does not list.

**These are what the evidence is made from, and not the evidence.** Which files a log describes is worked out from the whole library at once, and takes a read of every file's tags. What it is worked out from is close to the release and quick to read, and the evidence is the same as long as that is. So a page reads what is about its own rows (`RowReader`), also right after a scan that changed every release. A file of another album in the same folder counts, as a log might be of it.

While the catalog has yet to show the last change to the library, no write takes any value.

- **A missing file stops the hub, and not the listener.** A row says how many of the release's tracks are missing, and `seen` covers which files those are. So a listener can choose, refuse and undo as ever, and a named release is compared with the files that are there. The hub makes no match from a part of a release, so there is none that would be accepted for the whole.
- **What is chosen cannot be chosen again.** That is a `conflict` with the reason `already_chosen`. So each success has a receipt, and a command that wrote nothing is an error.

- **Accepting asks nobody.** `identification.choose` with the mode `accept` takes the match that the row shows, or one release of a tie, with lookups off too. A rejected release is never offered for acceptance or refusal. It is named by its `edition`, or by its `album` where the service knows it by no release. One that the row does not show is `invalid`, and never looked up.
- **A named release need not fit.** With the mode `look_up`, a `musicbrainz:release` is looked up once, over the shared client and before a waiting background lookup, and must exist. The answer says why it does not fit, by the same test as `identification.editions`.
- **A command that was carried out is answered from its receipt** before anything else is looked at. So it writes nothing, not even what the catalog has yet to show.
- **The catalog is not made again.** The writes have the scope `CurationOnly` and do not advance `catalog_revision`.
- **Undoing one has its files looked up again.** The undo deletes what was found in the background about every release that they are on, since it may be from before the decision and of other files. So with lookups off there is no match until they are on, and a cover that only an undone match found shows no longer (["What is stored" in `docs/internals/artwork.md`](artwork.md#what-is-stored)).

`ritornelctl identification accept`, `refuse`, `replace` and `undo` make the calls. The first two take the ID that the listener saw at the service, and send the `seen` of the row as it is then. When that row no longer shows the ID, they change nothing and say so. The list has the last ten refusals of each release, and `list --release <release>` the others, with the ID to undo each by.

## How a hub identifies its albums

Identification is a stage of [the reconciler](plugins.md#the-reconciler) (`apps/server/src/identifying.rs`). It has no job, and a scan never waits for a service. The hub looks at the library as the server starts, after a scan, and after any other change to the catalog, such as a correction that the listener confirms. It reads the library in one snapshot (`Catalog::identifiable`), with a `Mark` that says how far the library had come, and checks the decisions. It does not look while a scan runs or the catalog is behind the files. What the last check found is used again while the `Mark` stays the same.

What is pending is told by [`needs`](plugins.md#what-is-still-needed), from the evidence of each release and what was decided of it (`ReleaseFacts`, `DecisionFacts`).

1. **Order.** The releases [in view](plugins.md#focus) go first, then those that have not failed, then those that have, so that releases whose lookups always fail keep no other waiting for long. Of those that failed in this run, the one that failed longest ago is next. Earlier failures all carry the time of the start. Among those that are still alike, the ones without a cover go first, as nobody is asked for a cover [before its album is identified](artwork.md#how-pictures-are-fetched), then the most played, then the one added last.

   Without a cover is one on the wall that shows none, or only a small one of its own (`IS_ARTLESS`). An album whose cover was found, or for which a listener chose one or none, counts as one that has it. This is read with the rest (`Catalog::identifiable`), and not again before the `Mark` changes. So one whose cover the check takes away with its match, or whose cover a listener chooses, keeps its place until then.
2. **Look up.** Requests have `Priority::Background`, or `InView` for a release [in focus](plugins.md#focus), which is looked at again before each. They go over the client that a listener's lookups use, so they share its pace and give priority to eligible listener requests. MusicBrainz searches also share a separate search cooldown. A lookup that fails is no decision: the release has what it had, and is pending still. What was said of its releases is stored for [credits](album-credits.md#how-credits-are-fetched) all the same.
3. **Check once more.** A decision counts only if the release still has the evidence that it was made of, and no listener has said meanwhile what the release is.
4. **Store.** Decisions are stored together: once 30 seconds have passed (`STORE_EVERY`), also while a lookup is under way, or 200 are made (`STORE_AT`), once nothing more can be asked now, and as the server stops. The transaction finds the library at the same `Mark`. When the library has changed, it is read again, and each decision is stored only if its own release has the same evidence. The others are made again. An album whose credits somebody reads has its decision stored before the answer. Where the library has changed that goes by the album alone (`Catalog::store_decision`): its files are all there and say the same, and no listener has chosen its album, also while a scan runs or the catalog has yet to show what it stored. Decisions that cannot be stored are kept, and are tried again after 30 seconds, or once there is another or the library was checked again. Where the write itself fails nothing more is looked up for an hour, whatever wakes the stage.

**An album that is opened is up to date.** `albums.credits` and `identification.list` for one release store what was decided of it before they read it (`identifying::settle`), and what is decided of a release [in view](plugins.md#focus) is stored at once. Reading asks nothing, and puts nothing first. So nobody reads that an album waits to be looked up when it was.

**The cause of an incomplete reply matters.** A miss from an incomplete table of contents or inconsistent search pages leaves the release pending. A name search that simply used its allowance settles the release until its evidence or policy changes.

**Failures and waits** are those of every stage (["The reconciler" in `docs/internals/plugins.md`](plugins.md#the-reconciler)). There is no usable answer when the client has tried as often as it does (up to five times for a refusal) and the service cannot be reached, refuses or does not reply in time, or when its reply cannot be read or contradicts itself. That the service has no such disc or release is an answer. A search cooldown leaves other requests free to run. A release that is decided without a lookup says nothing of the service, and a table of contents that no disc can have is not looked up.

**How far it is** is told by `library.coverage` (["Coverage" in `docs/internals/contract.md`](contract.md#coverage)). Each check keeps the pending releases with the hashes of their evidence for it, so that the call reads no tags.

**What a stop loses.** A server that stops in order stores what was decided. A crash loses the decisions since the last store, which are made again.

## Online lookups

**A hub looks up its albums by default.** From its first start with this, a new hub, an upgraded one and one put back from a backup alike, it sends MusicBrainz what the steps look a release up by: the release IDs in the files' tags, disc IDs, the tables of contents of discs, and, when checking a disc length waiver or when none of these finds a match or a tie, its title and the name of its artist, and then the IDs of the albums found. No title of a track, no file name and no path is sent. To skip the automatic search by name at MusicBrainz, set `search.on = false` under `[identification.policy]`. Apple has a separate switch for cover searches by name, described below. To stop all automatic lookups:

```toml
[lookups]
enabled = false
```

What a hub sends by itself, and to whom:

| Service | What is sent | For which albums | Switch |
|---|---|---|---|
| MusicBrainz | Release IDs from tags, disc IDs, tables of contents, and the ID of the matched release | All | `musicbrainz` |
| MusicBrainz | **Album title and artist**, then the release group IDs returned by the search | Disc length waiver checks and albums still undecided after the earlier steps | `musicbrainz` and `search.on` under `[identification.policy]` |
| Discogs | The IDs of releases and masters there, with the listener's token. Its picture host is sent the address of a picture, without the token | Matched ones | `discogs` |
| Cover Art Archive | The MusicBrainz IDs of the matched release and its album. The archive's hosts are sent the addresses of its pictures | Matched ones without art of their own, or with only a cover of fewer than 300 pixels. With `suggested_covers` in `[artwork]`, also those with a suggested match | `coverartarchive` |
| iTunes (Apple) | The barcode that MusicBrainz has for the matched release | The same matched ones, once the archive has nothing or only a small cover | `itunes` |
| iTunes (Apple) | **The album's artist and title, as the library shows them** | Those without art of their own, or with only such a small cover, that nothing before found a cover for, or only a small one, matched or not | `itunes_names`, and `itunes` for both |
| MusicBrainz | The MusicBrainz IDs of artists | Not albums: the artists of the library | `musicbrainz` |
| Fanart.tv, TheAudioDB | The MusicBrainz ID of an artist, and the key that the service is asked with | Artists | `fanarttv`, `theaudiodb` |
| Wikidata, Wikimedia Commons | The Wikidata item that MusicBrainz links an artist to, and the names of its files | Artists for whom the two before have too little | `wikimedia` |
| Discogs | The Discogs number that MusicBrainz links an artist to, with the token | Artists without a portrait by then | `discogs` |
| MusicBrainz, Wikidata, Wikimedia Commons, Discogs, TheAudioDB | The same IDs of the people that an album credits, or the Discogs number in the credit | Those whose credits a client reads | As above |

A listener can also search MusicBrainz by title and artist with `identification.search` and send a release group ID with `identification.editions`.

When a listener has the covers of one album looked for (`artwork.look`), what the rows of the Cover Art Archive and iTunes say is sent holds for that album whether it has art or not, and whatever was found before (["The chooser" in `docs/internals/artwork.md`](artwork.md#the-chooser)).

Each request carries a User-Agent that names Ritornel and its version. To keep names from Apple and leave the rest as it is:

```toml
[lookups]
itunes_names = false
```

- **The file goes first, and then a call.** `enabled` is a boolean. What `config.toml` says holds until the file is changed and the server started again. Where it says nothing, `providers.set` and `ritornelctl providers set` change it, at once and until they change it again, and it is on until then. What a call set is in `server.db`. `providers.list` says which it is and what set it, for each service. `identification.list` and `ritornelctl identification lookups` say it of identification alone.
- **Each service has a switch of its own** beside it, which goes by the same rules. With `musicbrainz = false` MusicBrainz is asked nothing at all: not by the hub itself, and not by `curation.lookup`, `identification.search` or `identification.editions`, which are refused with the reason `lookups_off`. With `discogs = false` nothing is sent to Discogs, with a token or without. `enabled = false` does the same for every service, whoever asks. `identification.choose` with the mode `look_up` is refused for the same reason. With `coverartarchive = false` and `itunes = false` those two are asked for no cover, and with `itunes_names = false` Apple is asked by barcode alone (["How pictures are fetched" in `docs/internals/artwork.md`](artwork.md#how-pictures-are-fetched)). `fanarttv`, `theaudiodb` and `wikimedia` are asked about artists, and never by name. What a service found before stays, and no other is asked in its place.
- **One run can go without.** `ritornel-server serve --no-lookups`, or `RITORNEL_NO_LOOKUPS=1`, wins over the file and over calls for that run. Start a scratch server on a copy of a library or a backup with it.
- **It counts for album credits too.** What is asked about who made an album, at MusicBrainz and at Discogs, goes by the same settings and the same switch (["How credits are fetched" in `docs/internals/album-credits.md`](album-credits.md#how-credits-are-fetched)).
- **It counts for covers too,** the download of a picture included. A cover that was downloaded still shows with lookups off.
- **With lookups off** the hub sends no request, and decisions are still checked. A listener can compare, accept or refuse a match, but cannot search for another or look one up by ID.
- **No test asks MusicBrainz.** The client of a server built with the test hooks refuses a request whose host is not a loopback address, whatever server it was given, `localhost` included (the `fake` feature of `ritornel-source`). Such a server also has lookups off unless its `config.toml` names a MusicBrainz server, which in a test is a loopback fake. What starts a server in the tests, the scripts and the desktop app's tests passes the switch as well.

## The MusicBrainz server

A hub asks musicbrainz.org unless its `config.toml` names another server, such as a mirror that its listener runs:

```toml
[musicbrainz]
url = "http://mirror.example/ws/2"
pace_ms = 0
```

- **The same server handles every request.** The hub's own lookups, the listener's and the `identify` command all use the configured server, including for searches by album and artist name. The services share one client per process (`services_over`). Searches share its pace and also observe the search quota.
- **`pace_ms` is the least time between the starts of two requests,** 1,100 when it is absent, whichever server is asked. For musicbrainz.org and any host under it, less than 1,000 stops the start, and so does an address with plain `http`. Any other host may be asked as fast as the setting says. The public service is recognised by its name alone: reaching it by an alias or a bare IP address passes for another server, and keeping to its limit is then the operator's responsibility. `ritornel_musicbrainz::Server` holds these rules, and a client can be made from nothing else. Nothing else changes with the address: one request at a time, and the same retries and rests ([`docs/internals/plugins.md`](plugins.md), "The shared client").
- **A server elsewhere may use plain HTTP,** since a mirror on a home network usually has no certificate. Anyone on the network between can then read and change what is sent and answered.
- **A redirect is followed as the server gives it,** within the same server ([`docs/internals/plugins.md`](plugins.md), "The shared client"). MusicBrainz's, for a release that was merged into another, keeps the query. One that drops it leads to a release that cannot be read, which is a failure of that step.
- **An address that cannot be asked stops the start** (`ConfigError::MusicBrainz`), and never falls back to musicbrainz.org. It is an `http` or `https` URL with a host, and with no space, user name, password, query or fragment. One that a parser would have to correct is refused, since the correction can name another host. A build without MusicBrainz checks neither setting but for its type.
- **Mirrors share a catalog.** Changing the address leaves MusicBrainz replies and identification decisions in place.
- **Failed lookups follow the configured origin.** A restart on the same scheme, host and port preserves retry deadlines, even if the path changes. At startup the hub clears MusicBrainz failures from other origins and older failures saved without an origin. A new mirror can retry immediately. Quota waits stay with each origin, so switching back still respects its quota. The hub uses the same BLAKE3 hash of the origin in the `provider_wait` bucket and the `provider_attempt` input version. Neither key stores the address. Diagnostics still name `musicbrainz`.

## The `identify` command

`ritornel-server identify --data-dir <dir>` tries to identify every release of a library at MusicBrainz and prints a line of JSON for each: the release, the step that decided, the outcome (`attached`, `suggested`, `tie`, `nothing`, `failed` or `skipped`) and its reason, which is `incomplete_answer` for a match that is only suggested because another was not looked at, the album, and the edition. No release is left out: one with a track whose file is not there is `skipped` for `missing_files`. It decides by the function that a hub uses (`Online::identify`), and by the policy and the MusicBrainz server in the directory's `config.toml`, so the two agree. It passes over what a listener refused, and takes no notice of what they chose, which it is not there to score. It stores nothing and asks about everything, whether or not lookups are on, so that a test run can score identification. It asks at background priority, and changes nothing in the library. In the data directory it writes the lock file, and SQLite may make or update the `-shm` index beside a database that was left with a pending log. Only a build with the `invent` and `musicbrainz` features has it, which no shipped one is.

## Decisions

- **Lookups are on by default.** Without them a hub finds nothing out, and what is sent names discs, releases and albums, not files. The configuration file is the one place that says otherwise, so what a server does can be read there.
- **The iTunes search by name is on by default, with a switch of its own.** It is the only way to a cover for an album that has no match. It comes after every way that sends an ID, except for the picture of a linked release, and waits until the album was looked up.
- **Every automatic attachment identifies an album.** The edition is a representative. A listener can refuse the match or choose a particular edition.
- **A policy upgrade reuses only proven matches and ties.** Each decision records its settings so that the hub can distinguish a shipped policy from an override.
- **A rule can change without a new policy version.** Comparing artists by their own names and titles of symbols did. A new version would find the albums that only such a rule kept from a match, but it would also search again for every album that has one. Another release may fit by its artist's own name now, and make a tie of a match that is right. So what is stored stays as it is, matches and failures alike, until the album's evidence, the policy or a reader version changes.
- **A suggestion skips the fallback search.** The hub saves the search quota for albums with no match and disc matches that require a rival check.
- **The version of how a search is read is not recorded.** It would be a part of `reader_version`, and adding it would have every album looked up again that needs no search.
- **What a listener decides is in the ledger.** It cannot be made again from a service, so it is kept as their other answers are, and never where the background writes.
- **A choice waits rather than follow part of its files.** A listener who chose an album for ten files has not said what five of them are. A refusal is the other way round: files that are not of an album are not of it in any company.
- **A decision is data that can be replaced.** It is what a service said and a rule decided, not what the listener did, so it is never written where their answers are.
- **Retagging can change the best match.** A match can survive without another lookup when the files still name one release or support a stored exact-disc length waiver.
- **A match that may still be right is shown as a suggestion meanwhile.** That is what it is, and it says more than nothing would.
- **A changed policy counts at once.** Turning a step off, or its limits up, is how a listener gets rid of what it found, and that must not wait for a service.
- **A failed lookup leaves the release pending.** The reconciler keeps the retry deadline in `server.db`.
- **The rules know no provider.** Schemes are words in the policy, and the domain takes a `Candidate` of its own, so `ritornel-domain` does not depend on `ritornel-source`.
- **One set of limits, and one looser test for an ID.** Numbers for each step would let a release attach by its disc that its tag was refused by, and nobody could say what fits an album. What differs is whether an ID names the release. It is then evidence of its own, and a small difference between two databases is a likelier reason than another album.
- **Tiers rather than one looser test.** Loosening the test alone would make ties of pressings and albums that the strict one tells apart. A looser fit is only used where nothing fits better, so it never takes the place of an exact one.
- **A whole release goes before a part of another.** One disc can be sold alone and in a box. The files are the box only when nothing else has that disc.
- **A note about the version is weaker than a title.** A release group that is typed as live or as a remix often has a title that does not say so, and neither do the files. Lengths then have to tell the record from its studio twin, so all of them must be known.
- **An album may be known by no release.** Some catalogues know an album only as such, and what is kept of it is enough to compare it by.
- **A single is looked up by its ID alone.** Its files name the release, and the fit test only confirms it: one title, length, artist and name are enough for that. One or two lengths are too little to find a release by.
- **Lengths are required of the files, and of any release that no ID names.** Names and titles are shared by other editions, live records and covers. Lengths tell them apart. With an ID, a length that the service lacks is no evidence against the release.
- **Two releases of one scheme that fit are none.** The files name both, and nothing in the test says which they are. A release of a later scheme cannot say either, so it is not asked.
- **Pressings of one album are not a tie.** The same disc is often sold as several releases. Which of them the listener has does not change which album it is.
- **Either ID of one disc is enough.** Logs that differ describe the same files, so at most one of their IDs is the disc's. A release need not have them all.
- **Discs are in order.** The files are in playing order and the fit test compares them with the release's tracks in order, so each disc must be a later medium than the one before. That follows from comparing a disc's files with the tracks of the medium that its ID names.
- **A disc without a rip log or CUE sheet does not keep an album from being told.** The other discs and the fit test tell it.
- **A close table of contents attaches only what fits as a whole.** It finds candidates and is no evidence of its own.
- **Answers that differ in what identification uses are a failure.** Taking the first thing said would let the order of a reply decide, and leaving the edition out could hide a tie.
- **Releases by identifier are not grouped by album.** The files name both, and which of them they are is for the listener to say, so two that fit are a tie, of one album too.
- **No match says which pressing the files are of.** A tagger may have picked any, and a disc may be on several.
- **Only MusicBrainz's release IDs are tried.** They are the only ones that are read from the files. When another service's are, the first scheme that settles the album is enough, as each names it.

## Known limits

- An album that misses a track for good, as when it was deleted, is not looked up by the hub. A listener can still say which album it is.
- A decision by hand makes a `curation.apply` that was planned before it stale, as any answer does.
- A release that is chosen is not compared again when its files' tags change.
- Each look reads every file's tags, also when one album has changed, and so does each start of the server once there is a decision or lookups are on.
- A decision is withdrawn whenever a rip log or CUE sheet gives the files another table of contents, also when both are of the same album. With lookups off it does not come back.
- With lookups off, or while MusicBrainz cannot be reached, a new tag or a changed policy leaves former attachments as suggestions until the next lookup, unless the files name the release by their one ID. A match that another policy made also has to fit them exactly.
- Audio that is replaced by other audio is not noticed when the names, tags, lengths and disc layout stay the same.
- A server from before all this does not start with an `[identification]` section in `config.toml`, nor with a library that has the table. Going back to one takes the section out, and the copy of the library from before the migration.
- What the files say is their tags, with the album's name, artist, release ID and numbering that a correction confirmed by the listener gives them. A name that was edited in the library alone is not used.
- A row lists the last ten dormant choices and the last ten refusals, and says how many more there are. The older ones are listed once some of those are undone.
- Names of more than 200 characters are cut where they are shown, and in what a decision records.
- A service that fails for one release each time is asked about it each hour. So is one that has more releases than are listed, where none of those fits, and such an album is not looked for by its names for a cover either.
- A disc whose files lack more than 8 seconds at the end of a track, or of which a file is no whole number of sectors, is not known.
- When several logs fit the same files without their gaps, each disc ID is asked about, but only the first table of contents is sent to find releases close to it.
- A hidden file tagged as track 1 counts as a second first track unless a rip log or CUE sheet has its length and those of the disc's tracks to the sector.
- Files that are one disc of a larger release fit it only when a rip log or CUE sheet gives the disc's ID and the service knows it. The release ID in their tags alone is not enough, as it does not say which medium they are. A medium of data tracks alone, or of none, does not count, so the CD beside it fits.
- A set in which a disc other than the last ends with silence or a hidden track that the release does not count does not fit, as only the last track may be of any length.
- An album with a file numbered 0 has another `describing_hash` than it had before policy version 7. A match by its disc becomes a suggestion until the next lookup, and `nothing` is withdrawn.
- Rip logs of which two share some files, such as one of a compilation made from two discs, leave their album without known discs.
- Of two disc IDs for one disc, one may be another album's. When releases of both albums fit, that is a tie.
- Files without track numbers are in the library in the order they were found, which is by name within one scan, with those of a later scan after them. They have no known disc unless that is the disc's order.
- Two discs in one folder whose files have no disc numbers take turns track by track. Each rip log then has its files in order but not next to each other, so its disc is looked up and no release fits.
- Files whose discs are numbered in another order than the release's do not fit it.
- Two pressings of one album that the files' tags both name are a tie, as `file_identifier` does not group releases by album.
- One file that holds a whole disc is not split into tracks by the scan, so its release has too few files.
- Files without an album tag are on no release of the library, so nothing is looked up for them.
- An album with two copies of a track that differ in disc or track number, title, artist or length, or that have no track number, has more files than tracks.
- A copy without a disc number and one that says disc 1 are taken as one only where the library has them on one track. It puts new files that differ so on two tracks, and the album then has more files than tracks.
- Two lossless copies of a track in one folder leave its rip log without a file for each track, so the disc is not known. Copies in folders of their own do not.
- Two copies whose logs divide the tracks into discs in different ways leave their album without known discs.
- An artist whose name has no letter or digit is like no other, not even itself.
- A release without a rip log or CUE sheet is not looked up by its files' lengths. That would take a table of contents made up from them, which is good to a few sectors and never gives a disc ID, and a rule for which files are one disc.
- A set of which only some discs are known by their IDs is not looked up by its tables of contents.
- MusicBrainz finds no disc of 80 minutes or more by its table of contents, nor one with a track of unknown length.
- An album whose tags give a shortened name does not fit a release with the fuller name, even when a CUE sheet beside the files has the fuller one.
- `search` runs by default when no earlier step finds a match or a tie, and finds only one that fits exactly. An album whose tags spell its title or its artist quite otherwise than MusicBrainz does is not found.
- The interactive picker shows one page of up to 100 search hits. Automatic searches can read two pages.
- Two pressings with one track list that are on different pages of `identification.editions` are given twice. The last editions of a page that is too large have no track rows, though each is there and can be chosen.
- MusicBrainz's search leaves out what kinds of album one is beside its primary type, so `identification.search` seldom says that an album is live.
- `identification.compare`, `identification.search` and `identification.editions` look through the stored tags of the whole library for a release whose album title names a disc ("Reading one release").
- Files that hold some of a release's hidden tracks and not others do not fit.
- A match that was stored before a release's disambiguation was kept apart has it among its version notes, where the looser test may excuse it when a tag changes. A lookup puts it right.
- A disambiguation that says how an edition was mixed, such as `remixed and remastered`, counts as a version. Files that do not say so do not fit that edition, and may fit another of the album by their discs.
- One track without a length keeps a release from fitting exactly, so also from being suggested by its table of contents. Discogs leaves out many.
- Discogs gives no version note and no title of the album apart from the release's, so for its releases a version is read from the title alone.
- An album of untitled tracks fits only a release that an ID names and that has the same placeholders. Where the service has no lengths either, the names, the number of tracks and the ID are all there is to tell it by.
- Names that differ only by a number are alike: `Tin Weather Vol 1` and `Tin Weather Vol 2` pass, and so do `Movement 1` and `Movement 4`. Two such albums fit each other when their lengths agree too.
- Artists credited together are compared by each name and by all of them joined with "&". A file that joins short names with another word, such as "feat.", may not be alike enough.
- A track that Discogs lists in parts is compared part by part, so a file of the whole track does not fit.
