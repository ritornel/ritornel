# Identification

Identification decides whether a release that an online service describes is the album that some files hold, so that what the service says about it can be shown with the album. The rules are pure functions in `crates/ritornel-domain/src/identify/`. `crates/ritornel-engine/src/identification.rs` turns what a provider returns into what they read. Nothing in the server calls either yet. See [`docs/internals/plugins.md`](plugins.md), "Credits", for the providers, and [`docs/internals/identity.md`](identity.md) for how files become recordings and releases in the library.

## How it works

```text
identifiers in the files ──► identifiers_to_try ──► a provider's release ──► candidate ──► identify ──► the Candidate that fits, or a Misfit
```

1. `identifiers_to_try` picks the identifiers to look up from those the files carry: by scheme in the policy's order, and in each scheme the one that most files carry first.
2. `candidate` (in the engine) keeps what the test reads of a `ReleaseCredits`: the release's title and its album's, what is noted about the version, the artists' names, and the tracks with their lengths. Headings and data tracks are left out.
3. `identify` tests the candidates scheme by scheme, in the policy's order, and gives the release of the first scheme in which exactly one fits. A scheme in which none fits passes to the next. One in which several fit ends the search. Two identifiers of one release count once.

## The policy

`policy.toml`, beside the rules, holds every number and choice they use, and is built into the program. It is a version and a list of steps. The one kind of step is `file_identifier`, which tries the identifiers in the files. A step says whether it is `on`, whether a release that fits may be attached (`attach`) or only proposed (`ask`), which identifier schemes to try and in what order, and the thresholds of the fit test. The file has a comment for each setting.

`Policy::effective` lays overrides over the shipped policy. They are a table for each step, by its kind, with only the settings that change:

```toml
[file_identifier]
schemes = ["discogs:release"]
fit.titles = 0.95
```

An unknown step or setting, a value of the wrong type or form, or a number out of range is an error, in the file and in an override. `Policy::effective` is the only way to make a `Policy`, and a `Policy` the only source of a `Step`, so the rules never run on settings that were not checked.

`Policy::recorded_version` is what to record with a release that was attached: the shipped version, a hyphen, and the SHA-1 of every setting in force, such as `1-575f…`. It is made from the settings and not from how they were written, so an override that changes nothing gives the shipped value.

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

`identify` adds `NoCandidate`, when there is nothing to test, and `SeveralFit`, when more than one release of a scheme fits. When nothing fits, the reason is that of what came nearest.

- **Likeness** is twice the longest common subsequence of two names, over the length of both. Names are compared by their letters and digits: without case, accents, spaces, a leading "the", or a number in brackets at the end, and with `&` as "and" and `$` as "s".
- **Titles** match when they are 0.8 alike, or when one of more than 4 letters is part of the other. A placeholder such as "Untitled" or "Track 01" matches nothing, on either side.
- **Album names** from the files are compared without what taggers add (a format or a year in brackets, a disc number). The release's titles are compared as they are. Both are compared again without a note in brackets at the end, which counts for a little less.
- **Versions** are read from every name that the files give the album, as it is written. A note such as `(Live 2021)` is not compared as part of the name, and still says that the record is live.
- **A release** fits as a whole. Its tracks on every disc are compared with all the files.
- **Hidden tracks** before a disc's first are compared when there are as many files as tracks with them, and left out otherwise.
- **Various artists** on the release fit files whose album artist says so, or that name more than 2 track artists and more than one for every 3 files.

A fit rests on the `Candidate`, which is what the service said. It can be stored, and `fit` makes the same test again when tags change, without the service.

## Decisions

- **The rules know no provider.** Schemes are words in the policy, and the domain takes a `Candidate` of its own, so `ritornel-domain` does not depend on `ritornel-source`.
- **Lengths are required.** Names and titles are shared by other editions, live records and covers. Lengths tell them apart.
- **Two releases of one scheme that fit are none.** The files name both, and nothing in the test says which they are. A release of a later scheme cannot say either, so it is not asked.
- **Files often carry an identifier of each service.** Both name the album, so the first scheme that settles it is enough.

## Known limits

- Files that are one disc of a larger release do not fit it.
- Files that hold some of a release's hidden tracks and not others do not fit.
- One track without a length keeps a release from fitting. Discogs leaves out many.
- Discogs gives no version note and no title of the album apart from the release's, so for its releases a version is read from the title alone.
- An album of untitled tracks does not fit, because its titles say nothing.
- Names that differ only by a number are alike: `Tin Weather Vol 1` and `Tin Weather Vol 2` pass, and so do `Movement 1` and `Movement 4`. Two such albums fit each other when their lengths agree too.
- Artists credited together are compared by each name and by all of them joined with "&". A file that joins short names with another word, such as "feat.", may not be alike enough.
- A track that Discogs lists in parts is compared part by part, so a file of the whole track does not fit.
