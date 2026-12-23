# Identification

Identification decides whether a release that an online service describes is the album that some files hold, so that what the service says about it can be shown with the album. The rules are pure functions in `crates/ritornel-domain/src/identify/`. `crates/ritornel-catalog/src/identification.rs` reads what a release of the library is identified by, and `crates/ritornel-engine/src/identification.rs` asks the providers and tries the steps in order. Nothing is stored, and the running server does not identify anything yet: only a developer's command does (see "The `identify` command"). See [`docs/internals/plugins.md`](plugins.md), "Credits" and "Discs", for the providers, [`docs/internals/corrections.md`](corrections.md) for how a disc ID is read from a rip log or CUE sheet, and [`docs/internals/identity.md`](identity.md) for how files become recordings and releases in the library.

## How it works

```text
library ──► Releases::evidence ──► identify (engine), step by step:
              file_identifier   identifiers_to_try ──► CreditSource ──► candidate ──────► identify (domain)
              disc_id           each disc's IDs ─────► DiscSource ────► disc_candidate ──► DiscSearch
              toc               a disc's lengths ────► DiscSource ────► disc_candidate ──► DiscSearch
          ──► Attach, Ask, Tie or Nothing
```

1. `Releases` reads the library once, on a connection that writes nothing. `Releases::evidence` gives what one release is identified by: its files in playing order, with the title, artist and length of each, the names they give the album and its artists, the identifiers they carry, and the tables of contents of its discs.
2. `identify` in the engine tries the policy's steps in order. A step with nothing to go by is passed over. The first that may attach a release that fits ends the search, and so does a tie.
3. A failure of a provider is an error and no answer. It says which step was asking (`Failed`). The search ends there, because a later step might attach what the failed one would have ruled out.
4. When the files alone do not say enough to tell a release by (there are too few, or one has no known length), nothing is asked.
5. When no release is found, the reason tells whether one was asked for (`NoCandidate`) or no step had anything to go by (`NoEvidence`). An identifier that no provider takes is nothing to go by.

### By identifier

`identifiers_to_try` picks the identifiers to look up from those that the files carry and a provider takes (`CreditSource::takes`): by scheme in the policy's order, and in each scheme the one that most files carry first. When there are more than the policy lets it try, a release that fits is only asked about, as one that was not tried may fit too. The domain's `identify` tests the releases that come back scheme by scheme and gives the release of the first scheme in which exactly one fits. A scheme in which none fits passes to the next. One in which several fit is a tie. Two identifiers of one release count once, and it is a failure when the provider gives two accounts of it that differ.

### By disc

A disc ID is computed from the layout that a rip log or CUE sheet gives a folder's files. A release's discs are the layouts whose every track is one of that release's files, so two albums in one folder do not share them. A provisional layout, one that no file matches, and one file that holds a whole disc give none. Two layouts are of one disc only when they are of exactly the same files in the same order. The logs and sheets beside those files may differ about where the first track starts, and then the disc has more than one ID: each is asked about, and a release named for any of them has the disc. Two layouts that share files in any other way contradict each other, and the step then has no disc to go by for that release. A layout that has the files in another order than the release plays them is no disc of it either.

`DiscSearch` takes one disc after another, in playing order, with the releases named for it:

1. What identification uses of one edition must be the same in every answer: its album, its titles, version notes and artists' names, its music tracks with their titles and lengths, how they are divided among its media, and its year. When it is not, or when an edition comes without an identifier of its album, the answers cannot be gone by, which is a failure. Nothing else that a service says of it is compared, such as its country, its formats or the IDs of its recordings.
2. An edition must pass the fit test, as any other.
3. It must have every known disc: the medium that the disc ID names must be the one whose numbered tracks are that disc's files. So each disc is a medium of its own, and a later one than the disc before. The next disc is asked about only while an edition may still be found, or while none is known yet.
4. The editions that are left are grouped by album. Those of one album are its pressings, and the files are that album. Editions of two albums or more are a tie, which attaches nothing.
5. One of them stands for the album. The files are known to be of that very edition (`owned`) only when no other is left and every disc of the album is known, as shown by its rip log or CUE sheet.

The release that stands for the album is chosen by the policy's `representative`. Its one rule, `earliest`, takes the release of the earliest year, those without a known year last, and of several the one with the lowest identifier. The rule is provisional.

### By table of contents

A disc whose ID the source does not know may be a pressing that nobody has entered. `toc` asks for the releases that have a disc of about the same track lengths, from the same discs as `disc_id`. Many albums have a disc of about the same lengths as another's, so most of what comes back is often other albums, and the fit test decides alone.

- **It runs only when no step before it found a release to test** (`only_without_candidate`). A release that was found and did not fit keeps it from running, and so does a set of which one disc is known. A tie and a release that was attached end the search before it.
- **The rules are those of `disc_id`.** The answer does not say which medium is close, so any may be. The numbered tracks of one of them must be that disc's files, for each known disc. Pressings are grouped by album, and two albums are a tie.
- **An answer that may be incomplete suggests, and never attaches.** An album that was left out may fit as well as the one that was found, and nobody would see the tie. So a single album that fits is then left to the listener (`ask`), whatever the policy says of the step. Two albums are still a tie, and none is still nothing. The source says whether its answer is complete (`CloseReleases`). MusicBrainz's is only when it counts fewer than 25 releases: it looks for no more than the 25 closest, and no later page has the rest. A higher count would mean that this limit was raised, to one that nobody here knows. Every page is fetched in any case. A page whose count differs from the first's, or that does not begin where the last one ended, is a failure. Of a set, the answer that the release was found in is the one that counts.
- **The edition is never owned.** Only a disc ID shows that it is that very disc.
- **One answer is often enough.** Every release found is tested against all the discs, whichever disc it was found by. The next disc is asked about only while none fits.

## The policy

`policy.toml`, beside the rules, holds every number and choice they use, and is built into the program. It is a version and a list of steps. There are three kinds of step: `file_identifier` tries the identifiers in the files, `disc_id` the IDs of the album's discs, and `toc` their tables of contents. A step says whether it is `on`, whether a release that fits may be attached (`attach`) or only proposed (`ask`, as a match that may not be the only one always is), and the thresholds of the fit test. `file_identifier` also says which identifier schemes to try and in what order, `disc_id` and `toc` which of several pressings stands for the album, and `toc` whether it waits for the others to find nothing. The file has a comment for each setting.

`Policy::effective` lays overrides over the shipped policy. They are a table for each step, by its kind, with only the settings that change:

```toml
[file_identifier]
schemes = ["discogs:release"]
fit.titles = 0.95
```

An unknown step or setting, a value of the wrong type or form, or a number out of range is an error, in the file and in an override. `Policy::effective` is the only way to make a `Policy`, and a `Policy` the only source of a `Step`, so the rules never run on settings that were not checked.

`Policy::recorded_version` is what to record with a release that was attached: the shipped version, a hyphen, and the SHA-1 of every setting in force, such as `4-a94d…`. It is made from the settings and not from how they were written, so an override that changes nothing gives the shipped value.

## The fit test

`fit` compares an `Album`, which is what the files say, with a `Candidate`. All of these must hold, with the shipped thresholds:

| Rule | Reason when it fails (`Misfit`) |
|---|---|
| There are at least 3 files. | `TooFewFiles` |
| Every file and every track of the release has a known length, hidden tracks too. | `UnknownLength` |
| There are as many tracks as files. | `TrackCount` |
| Each file is within 3 seconds of its track. | `Lengths` |
| At least 9 in 10 titles match, in order. | `Titles` |
| An artist's name is at least 0.8 alike. | `Artist` |
| The album's name is at least 0.8 alike to the release's title or its album's. | `Album` |
| The files' names for the album say the same kinds of version (live, acoustic, demo, remix or karaoke) as the release does in its titles and notes, or neither says any. | `Version` |

The steps add `NoEvidence`, when there is nothing to look a release up by, `NoCandidate`, when none is found to test, `Discs`, when a release that fits does not have each known disc on the medium where its files' tracks are, and `SeveralFit`, when releases that cannot be told apart fit. When nothing fits, the reason is that of what came nearest.

- **Likeness** is twice the longest common subsequence of two names, over the length of both. Names are compared by their letters and digits: without case, accents, spaces, a leading "the", or a number in brackets at the end, and with `&` as "and" and `$` as "s".
- **Titles** match when they are 0.8 alike, or when one of more than 4 letters is part of the other. A placeholder such as "Untitled" or "Track 01" matches nothing, on either side.
- **Album names** from the files are compared without what taggers add (a format or a year in brackets, a disc number). The release's titles are compared as they are. Both are compared again without a note in brackets at the end, which counts for a little less.
- **Versions** are read from every name that the files give the album, as it is written. A note such as `(Live 2021)` is not compared as part of the name, and still says that the record is live.
- **A release** fits as a whole. Its tracks on every disc are compared with all the files.
- **Hidden tracks** before a disc's first are compared when there are as many files as tracks with them, and left out otherwise.
- **Various artists** on the release fit files whose album artist says so, or that name more than 2 track artists and more than one for every 3 files.

A fit rests on the `Candidate`, which is what the service said. It can be stored, and `fit` makes the same test again when tags change, without the service.

## The `identify` command

`ritornel-server identify --data-dir <dir>` tries to identify every release of a library at MusicBrainz and prints a line of JSON for each: the release, the step that decided, the outcome (`attached`, `asked`, `tie`, `nothing` or `failed`) and its reason, which is `incomplete_answer` for a match that was asked about because another was not looked at, the album, the edition, and whether it is owned. It exists so that a test run can score identification before there is anywhere to store a match and a background job to look for them. It asks at background priority, and changes nothing in the library. In the data directory it writes the lock file, and SQLite may make or update the `-shm` index beside a database that was left with a pending log. Only a build with the `invent` and `musicbrainz` features has it, which no shipped one is.

## Decisions

- **The rules know no provider.** Schemes are words in the policy, and the domain takes a `Candidate` of its own, so `ritornel-domain` does not depend on `ritornel-source`.
- **Lengths are required.** Names and titles are shared by other editions, live records and covers. Lengths tell them apart.
- **Two releases of one scheme that fit are none.** The files name both, and nothing in the test says which they are. A release of a later scheme cannot say either, so it is not asked.
- **Pressings of one album are not a tie.** The same disc is often sold as several releases. Which of them the listener has does not change which album it is.
- **Either ID of one disc is enough.** Logs that differ describe the same files, so at most one of their IDs is the disc's. A release need not have them all.
- **Discs are in order.** The files are in playing order and the fit test compares them with the release's tracks in order, so each disc must be a later medium than the one before. That follows from comparing a disc's files with the tracks of the medium that its ID names.
- **A disc without a rip log or CUE sheet does not keep an album from being told.** The other discs and the fit test tell it. It does keep an edition from being owned, as another set may differ in just that disc.
- **A close table of contents attaches only what fits as a whole.** It finds candidates and is no evidence of its own.
- **Answers that differ in what identification uses are a failure.** Taking the first thing said would let the order of a reply decide, and leaving the edition out could hide a tie.
- **Releases by identifier are not grouped by album.** A provider's credits do not say which album a release is an edition of, so two that fit are still a tie.
- **An identifier in the files does not show which edition is owned.** A tagger may have picked any pressing, and no other was looked at.
- **Files often carry an identifier of each service.** Both name the album, so the first scheme that settles it is enough.

## Known limits

- Files that are one disc of a larger release do not fit it, also when the disc is known. The rest may be a DVD that was never ripped, whose tracks count as any others. A medium of data tracks alone, or of none, does not count, so the CD beside it fits and can be owned.
- An edition counts as owned when no other fits, so files of one disc of a larger set count as the edition that is that disc alone.
- Rip logs of which two share some files, such as one of a compilation made from two discs, leave their album without known discs.
- Of two disc IDs for one disc, one may be another album's. When releases of both albums fit, that is a tie.
- Files without track numbers are in the library in the order they were found, which is by name within one scan, with those of a later scan after them. They have no known disc unless that is the disc's order.
- Two discs in one folder whose files have no disc numbers take turns track by track. Each rip log then has its files in order but not next to each other, so its disc is looked up and no release fits.
- Files whose discs are numbered in another order than the release's do not fit it.
- Two pressings of one album that the files' tags both name are a tie, as `file_identifier` does not group releases by album. A match by that step names no album.
- One file that holds a whole disc is not split into tracks by the scan, so its release has too few files.
- Files without an album tag are on no release of the library, so nothing is looked up for them.
- An album with two copies of a track in one release has more files than tracks.
- A release without a rip log or CUE sheet is not looked up by its files' lengths. That would take a table of contents made up from them, which is good to a few sectors and never gives a disc ID, and a rule for which files are one disc.
- A disc for which MusicBrainz counts 25 close releases or more, as for much-released albums, only suggests an album by its table of contents.
- A set of which only some discs are known by their IDs is not looked up by its tables of contents.
- MusicBrainz finds no disc of 80 minutes or more by its table of contents, nor one with a track of unknown length.
- An album whose tags give a shortened name does not fit a release with the fuller name, even when a CUE sheet beside the files has the fuller one.
- There is no search by name.
- Files that hold some of a release's hidden tracks and not others do not fit.
- One track without a length keeps a release from fitting. Discogs leaves out many.
- Discogs gives no version note and no title of the album apart from the release's, so for its releases a version is read from the title alone.
- An album of untitled tracks does not fit, because its titles say nothing.
- Names that differ only by a number are alike: `Tin Weather Vol 1` and `Tin Weather Vol 2` pass, and so do `Movement 1` and `Movement 4`. Two such albums fit each other when their lengths agree too.
- Artists credited together are compared by each name and by all of them joined with "&". A file that joins short names with another word, such as "feat.", may not be alike enough.
- A track that Discogs lists in parts is compared part by part, so a file of the whole track does not fit.
