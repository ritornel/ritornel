# Identification

Identification decides whether a release that an online service describes is the album that some files hold, so that what the service says about it can be shown with the album. The rules are pure functions in `crates/ritornel-domain/src/identify/`. `crates/ritornel-catalog/src/identification.rs` reads what a release of the library is identified by, and `crates/ritornel-engine/src/identification.rs` asks the providers and tries the steps in order. A hub does it in the background (`apps/server/src/identifying.rs`) once online lookups are on, and stores what it decides (`crates/ritornel-catalog/src/identification_store.rs`). As shipped it only suggests albums, and nothing it stores changes the library or what is shown of it. See [`docs/internals/plugins.md`](plugins.md), "Credits" and "Discs", for the providers, [`docs/internals/corrections.md`](corrections.md) for how a disc ID is read from a rip log or CUE sheet, and [`docs/internals/identity.md`](identity.md) for how files become recordings and releases in the library.

## How it works

```text
library ──► Releases::evidence ──► identify (engine), step by step:
              file_identifier   identifiers_to_try ──► CreditSource ──► candidate ──────► identify (domain)
              disc_id           each disc's IDs ─────► DiscSource ────► disc_candidate ──► DiscSearch
              toc               a disc's lengths ────► DiscSource ────► disc_candidate ──► DiscSearch
          ──► Attach, Ask, Tie or Nothing ──► StoredDecision: attached, suggested, tie or nothing
```

1. `Releases` reads the library once, on a connection that writes nothing. `Releases::evidence` gives what one release is identified by: its files in playing order, with the title, artist and length of each, the names they give the album and its artists, the identifiers they carry, and the tables of contents of its discs.
2. `identify` in the engine tries the policy's steps in order. A step that has nothing to look up is passed over. The first that finds one complete match ends the search, and so does a tie (see "Where the search ends").
3. A failure of a provider is an error and no answer. It says which step was asking (`Failed`). The search ends there, because a later step might find what the failed one would have ruled out.
4. When the files alone do not say enough to tell a release by (there are too few, or one has no known length), nothing is asked.
5. When no release is found, the reason tells whether one was asked for (`NoCandidate`) or no step had anything to look up (`NoEvidence`). An identifier that no provider takes is not looked up.

### Where the search ends

A match is complete when every release that a provider might have named was looked at. It is not complete when another that may fit as well was left out. A step's answer decides whether the next one is tried:

- **One complete match, or a tie, ends the search.** The steps after it are not tried, so they can neither replace a match nor turn it into a tie.
- **A match that is not complete is remembered,** and the search goes on. A later step may find a complete one or a tie, which takes its place. Nothing else does.
- **Nothing** leaves it to the next step.

The policy's `outcome` has no part in this. It only says what a complete match is called once the search is over: attached when the step that found it is `attach`, and suggested when it is `ask`. So every mix of the two makes the same lookups and finds the same album and edition. A match that is not complete is always suggested.

### By identifier

`identifiers_to_try` picks the identifiers to look up from those that the files carry and a provider takes (`CreditSource::takes`): by scheme in the policy's order, and in each scheme the one that most files carry first. When there are more than the policy lets it try, a release that fits is only suggested, as one that was not tried may fit too. The domain's `identify` tests the releases that come back scheme by scheme and gives the release of the first scheme in which exactly one fits. A scheme in which none fits passes to the next. One in which several fit is a tie. Two identifiers of one release count once, and it is a failure when the provider gives two accounts of it that differ in what is compared.

### By disc

A disc ID is computed from the layout that a rip log or CUE sheet gives a folder's files. A release's discs are the layouts whose every track is one of that release's files, so two albums in one folder do not share them. A provisional layout, one that no file matches, and one file that holds a whole disc give none. Two layouts are of one disc only when they are of exactly the same files in the same order. The logs and sheets beside those files may differ about where the first track starts, and then the disc has more than one ID: each is asked about, and a release named for any of them has the disc. Two layouts that share files in any other way contradict each other, and the step then has no disc to go by for that release. A layout that has the files in another order than the release plays them is no disc of it either.

`DiscSearch` takes one disc after another, in playing order, with the releases named for it:

1. What identification uses of one edition must be the same in every answer: its album, its titles, version notes and artists' names, its music tracks with their titles and lengths, how they are divided among its media, and its year. When it is not, or when an edition comes without an identifier of its album, the answers contradict each other, which is a failure. Nothing else that a service says of it is compared, such as its country, its formats or the IDs of its recordings.
2. An edition must pass the fit test, as any other.
3. It must have every known disc: the medium that the disc ID names must be the one whose numbered tracks are that disc's files. So each disc is a medium of its own, and a later one than the disc before. The next disc is asked about only while an edition may still be found, or while none is known yet.
4. The editions that are left are grouped by album. Those of one album are its pressings, and the files are that album. Editions of two albums or more are a tie, which attaches nothing.
5. One of them stands for the album. Nothing says that the files are of that very edition: another may have the same discs, and a service need not know them all.

The release that stands for the album is chosen by the policy's `representative`. Its one rule, `earliest`, takes the release of the earliest year, those without a known year last, and of several the one with the lowest identifier. The rule is provisional.

### By table of contents

A disc whose ID the source does not know may be a pressing that nobody has entered. `toc` asks for the releases that have a disc of about the same track lengths, from the same discs as `disc_id`. Many albums have a disc of about the same lengths as another's, so most of what comes back is often other albums, and the fit test decides alone.

- **It runs only when no step before it found a release to test** (`only_without_candidate`). A release that was found and did not fit keeps it from running, and so does a set of which one disc is known. A tie and a complete match end the search before it.
- **The rules are those of `disc_id`.** The answer does not say which medium is close, so any may be. The numbered tracks of one of them must be that disc's files, for each known disc. Pressings are grouped by album, and two albums are a tie.
- **An answer that may be incomplete suggests, and never attaches.** An album that was left out may fit as well as the one that was found, and nobody would see the tie. So a single album that fits is then left to the listener (`ask`), whatever the policy says of the step. Two albums are still a tie, and none is still nothing. The source says whether its answer is complete (`CloseReleases`). MusicBrainz's is only when it counts fewer than 25 releases: it looks for no more than the 25 closest, and no later page has the rest. A higher count would mean that this limit was raised, to one that nobody here knows. Every page is fetched in any case. A page whose count differs from the first's, or that does not begin where the last one ended, is a failure. Of a set, the answer that the release was found in is the one that counts.
- **One answer is often enough.** Every release found is tested against all the discs, whichever disc it was found by. The next disc is asked about only while none fits.

## The policy

`policy.toml`, beside the rules, holds every number and choice they use, and is built into the program. It is a version, the limits of the fit test (`[fit]`), and a list of steps. There are three kinds of step, tried in the order of the list: `file_identifier` tries the identifiers in the files, `disc_id` the IDs of the album's discs, and `toc` their tables of contents. A step says whether it is `on`, whether a release that fits may be attached (`attach`) or only suggested (`ask`, as a match that may not be the only one always is). Every step is shipped as `ask`. `file_identifier` also says which identifier schemes to try and in what order, `disc_id` and `toc` how many files an album needs (3) and which of several pressings stands for it, and `toc` whether it waits for the others to find nothing. The file has a comment for each setting.

**Every step tests by the same limits.** What fits the files does not depend on how it was found, so a release that one step refuses for its fit is refused by every other.

`Policy::effective` lays overrides over the shipped policy. They are a table `fit` for the limits and one for each step, by its kind, with only the settings that change, and `order`, which names every step once and says in which order to try them. A hub takes them from `[identification.policy]` in its `config.toml`:

```toml
[identification.policy]
order = ["disc_id", "file_identifier", "toc"]
fit.titles = 0.95
file_identifier.outcome = "attach"
```

An unknown step or setting, a value of the wrong type or form, or a number out of range is an error, in the file and in an override. A server with such an override does not start, and says what is wrong with it. `Policy::effective` is the only way to make a `Policy`, and a `Policy` the only source of a `Step`, so the rules never run on settings that were not checked.

`Policy::recorded_version` is stored with each decision: the shipped version, a hyphen, and the SHA-1 of every setting in force, such as `5-b431…`. It is made from the settings and not from how they were written, so an override that changes nothing gives the shipped value.

## The fit test

`fit` compares an `Album`, which is what the files say, with a `Candidate`, which is what a service says: a release of an album, or an album that it knows by no release, as a Discogs master may be. Either is compared alike. All of these must hold, with the shipped thresholds:

| Rule | Reason when it fails (`Misfit`) |
|---|---|
| Every file and every track of the release has a known length, hidden tracks too. | `UnknownLength` |
| There are as many tracks as files, and at least one. | `TrackCount` |
| Each file is within 3 seconds of its track. | `Lengths` |
| At least 9 in 10 titles match, in order. | `Titles` |
| An artist's name is at least 0.8 alike. | `Artist` |
| The album's name is at least 0.8 alike to the release's title or its album's. | `Album` |
| The files' names for the album say the same kinds of version (live, acoustic, demo, remix or karaoke) as the release does in its titles and notes, or neither says any. | `Version` |

The steps add `NoEvidence`, when there is nothing to look a release up by, `TooFewFiles`, when an album has fewer than 3 files and only its discs could tell which it is, `NoCandidate`, when none is found to test, `Discs`, when a release that fits does not have each known disc on the medium where its files' tracks are, and `SeveralFit`, when releases that cannot be told apart fit. When nothing fits, the reason is that of what came nearest.

- **Likeness** is twice the longest common subsequence of two names, over the length of both. Names are compared by their letters and digits: without case, accents, spaces, a leading "the", or a number in brackets at the end, and with `&` as "and" and `$` as "s".
- **Titles** match when they are 0.8 alike, or when one of more than 4 letters is part of the other. A placeholder such as "Untitled" or "Track 01" matches nothing, on either side.
- **Album names** from the files are compared without what taggers add (a format or a year in brackets, a disc number). The release's titles are compared as they are. Both are compared again without a note in brackets at the end, which counts for a little less.
- **Versions** are read from every name that the files give the album, as it is written. A note such as `(Live 2021)` is not compared as part of the name, and still says that the record is live.
- **A release** fits as a whole. Its tracks on every disc are compared with all the files.
- **Hidden tracks** before a disc's first are compared when there are as many files as tracks with them, and left out otherwise.
- **Various artists** on the release fit files whose album artist says so, or that name more than 2 track artists and more than one for every 3 files.

A fit rests on the `Candidate`, which is what the service said. It is stored, and `fit` makes the same test again when tags or the policy change, without the service. That shows whether the release may still be found, and not that it is the only one that fits.

## Stored decisions

`release_identification` in `library.db` has one row for each release with a decision. It is keyed by the release's durable `entity`, so a rebuild of the catalog leaves it as it is.

| Column | What reads it |
|---|---|
| `outcome` | The check and `identification.list`: `attached`, `suggested`, `tie` or `nothing`. The last two are stored so that the release is not looked up again. |
| `step`, `reason` | The check, by whether that step is still on, and `identification.list`. Both are open words. |
| `album_scheme`, `album_value` | The check and `identification.list`: the album. They are `NULL` when the step does not tell it, as `file_identifier` does not. |
| `edition_scheme`, `edition_value` | The same, for the release that stands for the album. They are `NULL` when the service knows the album by no release. A match has an album, an edition, or both. |
| `basis_json` | The check: the `Candidate`, without the identifiers that the columns have. `identification.list` shows a match by it (`Candidate::summary`). Only Rust reads into it. |
| `identifying_hash` | The check: a hash of what the release was looked up by, which is the identifiers its files carry and its discs with their tables of contents. |
| `describing_hash` | The check: a hash of what was compared, which is the names, titles, artists and lengths. It is all zeros in a match that was demoted, so that nothing equals it. |
| `policy_version`, `reader_version` | The check, to look the release up again under another policy or another reader of a service's replies. |
| `decided_at_ms` | `identification.list`. |

Schemes, steps and reasons are words, so another service or step needs no other column. `basis_json` has a type of its own (`StoredMatch`) and tests that pin its words, so that what the rules compare can change without making the rows that are there unreadable. A field that is missing or not known does not keep a row from being read, but for a title or the artist.

The table is apart from the listener's own answers. Nothing here is written to `curation_decision`: a proposal's evidence is known by the newest row there, so writing one in the background would make every answer under way stale. Nor is it in `lookup_response`, whose replies are kept for good to correct the library by. A write to it advances `library_meta.rev` and not `catalog_revision`, and tells neither clients nor a device's sync.

`identification.list` gives the decisions to clients, and `ritornelctl identification list` prints them ([`docs/internals/contract.md`](contract.md), "Identification calls"). No event says that one has changed.

### When a decision stands

`check` in the engine compares every decision with the library as it is and with the policy in force. It asks no service, so it is done with lookups off, and in a build that cannot look anything up.

**A match is attached only while nothing has changed that its search went by:** what the release was looked up by, what was compared, and the policy. Once any of these is another, the check does one of these things:

| What it finds | What becomes of the decision |
|---|---|
| Another release ID in the tags, a rip log or CUE sheet that gives another table of contents, or files added or gone | It is withdrawn, however well it still fits. |
| The step that made it is off, or no longer tries the scheme of the identifier it was found by | It is withdrawn. |
| The release that was found no longer fits the files | It is withdrawn. |
| It is a tie or nothing, and names, titles, artists or lengths have changed | It is withdrawn. |
| Anything else has changed, and the match is of the one release ID that the files name | It stays attached. |
| Anything else has changed | A match is demoted: it is a suggestion from then on. A tie or nothing stays. |

A withdrawn decision is deleted. The release is pending in every case, so the next job looks it up afresh and stores what it finds. A demoted match is pending until then, also when the change is undone. Another reader of a service's replies makes a release pending as well, and leaves its decision as it is.

**A match by the files' own ID stands through a new tag.** Another search would look up that ID and no other, find the same release, and attach it. So a match that `file_identifier` made stays attached when the files all together carry exactly one release ID, the step is the first of the policy's and still attaches, and the release still fits by the limits in force. The ID is the one it was looked up by, or the decision would be withdrawn. A file's release tag is read as its first ID. Nothing is asked for this, and it holds with lookups off.

**Every other match has a cost.** With lookups off, or while MusicBrainz cannot be reached, a new tag or a changed policy leaves former attachments as suggestions until the next lookup, though most would be attached again. The check cannot spare them. A second album that did not fit the old name may fit the new one, and then the files are a tie. Only the release that was found is stored, and none that was rejected, so only a search can tell.

A release of which every file is away, as on a drive that is not there, cannot be compared or looked up. The policy counts for it all the same: its decision is withdrawn when its step is off or its scheme not tried, and demoted under any other policy. A decision about a release that is no more is withdrawn, and so is one about a release that was joined to another. A row that cannot be read is logged and counts as no decision, and costs no other release anything.

## The background job

One task in the server (`identifying::run`) looks at the library as the server starts, after a scan, and after any other change to the catalog, such as a correction that the listener confirms. It reads the library in one snapshot (`Catalog::identifiable`), with a `Mark` that says how far the library had come, and checks the decisions. It does not look while a scan runs or the catalog is behind the files. While a job runs, the job does it, between two lookups. So a change counts once the lookup under way has ended, which takes a few seconds and up to some minutes when the service does not answer.

Only when lookups are on and there is new work does it start a job, of the kind `identify`. New work is a pending release that no job has had with the files it has now. So a server with nothing new to look up writes no job. The worker that claims jobs hands it back to the task, and a scan never waits for a service.

1. **Order.** The job takes the pending releases by plays, the most played first, and of those played alike the one added last. It begins after the release that the job before it tried last, and goes round to the start. Releases whose lookups always fail so keep no other waiting. The place is in memory, and a restart begins at the top.
2. **Look up.** Requests have `Priority::Background`, over the client that a listener's lookups use, so they go behind those and keep to one limit with them. A lookup that fails is no decision: the release has what it had, and is pending still.
3. **Store.** Decisions are stored together: once 30 seconds have passed (`STORE_EVERY`) or 200 are made (`STORE_AT`), and when the job ends. The transaction finds the library at the same `Mark`. When the library has changed, it is read again, and each decision is stored only if its own release has the same evidence. The others are made again.

**The end of a job.** It ends once every pending release was tried. It ends as failed after five lookups in a row without a usable answer (`UNANSWERED_IN_A_ROW`), as a service that is down gives none to any. There is no usable answer when the client has tried as often as it does (up to five times for a refusal) and the service cannot be reached, refuses or does not reply in time, or when its reply cannot be read or contradicts itself. That the service has no such disc or release is an answer. Every usable answer starts the count again, also one of several about a release. A release that is decided without a lookup does not, and a table of contents that no disc can have is not looked up.

**What a job leaves.** The job's row stays, and `jobs.get` names each release that a lookup failed for in `failedItems`, with its album and the reason, to a client that may see folders (`folders:manage`), as for any job.

**The next hour.** While any release is pending, the task looks again an hour after a job was started or ended (`RETRY_AFTER`), however it ended, also when it was cancelled before it began or before it had read the library. An hour is long enough for most outages and lost connections, and nobody waits for the answer. When all that is pending is what a job left, the task tries it again itself, with no job (`retry`): an outage of a week leaves one job in the list, and not a hundred. It costs one read of the library, and four lookups when nothing has changed, as it counts the failure it comes after.

- **Once a lookup is answered,** the releases that no lookup was ever begun for are new work, and have a job, with progress to follow and a way to stop it. Those that a lookup had failed for are tried on without one. When one of them succeeds, its decision is all there is to see of it, and the old job still names the release among what failed.
- **New work ends a retry.** What a scan adds meanwhile is no part of what a job left, so it has a job at once, which takes the rest along.
- **What was left is in memory.** The first look after a start takes every pending release for new work.

Any other job that asks a service in the background follows the same rule: a row for new work, and none for trying again.

**What an interrupted job loses.** A job that is cancelled (`jobs.cancel`), and one that the server stops, store what was decided before that. A crash loses the decisions since the last store, which are made again. Nothing is stored about the job's progress but its counters, and the next run of the server takes the job up again. When the end of a job cannot be written, the task tries again each minute (`WRITE_AGAIN_AFTER`) until it is, or the server stops: a job that is still running would keep every other from starting.

## Online lookups

**A hub looks its albums up unless its configuration says not to.** From its first start with this, a new hub, an upgraded one and one put back from a backup alike, it sends MusicBrainz what the steps look a release up by: the release IDs in the files' tags, disc IDs, and the tables of contents of discs. No name, title or path is sent. To stop it:

```toml
[lookups]
enabled = false
```

- **The file decides.** `enabled` is a boolean, on when it is absent, and read as the server starts. Nothing else keeps it, so a copy of a data directory does as the `config.toml` in it says. `identification.list` and `ritornelctl identification lookups` say which it is.
- **Each service has a switch of its own** beside it, on when it is absent. With `musicbrainz = false` MusicBrainz is asked nothing at all: not by the background job, and not by `curation.lookup`, which is refused with the reason `lookups_off`. `enabled` is about what the hub looks up by itself alone.
- **One run can go without.** `ritornel-server serve --no-lookups`, or `RITORNEL_NO_LOOKUPS=1`, wins over the file for that run. Start a scratch server on a copy of a library or a backup with it.
- **With lookups off** no request is sent and no job is started, and decisions are still checked. A job that an earlier run left ends as cancelled.
- **It is not `curation.lookups`,** which allows the disc lookups that a listener asks for, and is off until a call turns it on ([`docs/internals/corrections.md`](corrections.md), "MusicBrainz lookups").
- **No test asks MusicBrainz.** The client of a server built with the test hooks refuses a request whose host is not a loopback address, whatever server it was given, `localhost` included (the `fake` feature of `ritornel-source`). Such a server also has lookups off unless its `config.toml` names a MusicBrainz server, which in a test is a loopback fake. What starts a server in the tests, the scripts and the desktop app's tests passes the switch as well.

## The MusicBrainz server

A hub asks musicbrainz.org unless its `config.toml` names another server, such as a mirror that its listener runs:

```toml
[musicbrainz]
url = "http://mirror.example/ws/2"
pace_ms = 0
```

- **It is for every request:** the background job, the disc lookups that a listener asks for, and the `identify` command. A process makes one client, and the services that ask through it in one place (`services_over`), so there is one limiter and one pace for all of them.
- **`pace_ms` is the least time between the starts of two requests,** 1,100 when it is absent, whichever server is asked. For musicbrainz.org and any host under it, less than 1,000 stops the start, and so does an address with plain `http`. Any other host may be asked as fast as the setting says. The public service is recognised by its name alone: reaching it by an alias or a bare IP address passes for another server, and keeping to its limit is then the operator's responsibility. `ritornel_musicbrainz::Server` holds these rules, and a client can be made from nothing else. Nothing else changes with the address: one request at a time, and the same retries and rests ([`docs/internals/plugins.md`](plugins.md), "The shared client").
- **A server elsewhere may use plain HTTP,** since a mirror on a home network usually has no certificate. Anyone on the network between can then read and change what is sent and answered.
- **A redirect is followed as the server gives it,** within the same server ([`docs/internals/plugins.md`](plugins.md), "The shared client"). MusicBrainz's, for a release that was merged into another, keeps the query. One that drops it leads to a release that cannot be read, which is a failure of that step.
- **An address that cannot be asked stops the start** (`ConfigError::MusicBrainz`), and never falls back to musicbrainz.org. It is an `http` or `https` URL with a host, and with no space, user name, password, query or fragment. One that a parser would have to correct is refused, since the correction can name another host. A build without MusicBrainz checks neither setting but for its type.
- **What is stored does not say which server answered.** A mirror's replies and the decisions made from them count as MusicBrainz's, and changing the address asks nothing again.

## The `identify` command

`ritornel-server identify --data-dir <dir>` tries to identify every release of a library at MusicBrainz and prints a line of JSON for each: the release, the step that decided, the outcome (`attached`, `suggested`, `tie`, `nothing` or `failed`) and its reason, which is `incomplete_answer` for a match that is only suggested because another was not looked at, the album, and the edition. It decides by the function that the background job uses (`Online::identify`), and by the policy and the MusicBrainz server in the directory's `config.toml`, so the two agree. It stores nothing and asks about everything, whether or not lookups are on, so that a test run can score identification. It asks at background priority, and changes nothing in the library. In the data directory it writes the lock file, and SQLite may make or update the `-shm` index beside a database that was left with a pending log. Only a build with the `invent` and `musicbrainz` features has it, which no shipped one is.

## Decisions

- **Lookups are on by default.** Without them a hub finds nothing out, and what is sent names discs and releases, not files. The configuration file is the one place that says otherwise, so what a server does can be read there.
- **It only suggests as shipped.** A listener has no way yet to say that a match is wrong, and one that was attached could then not be got rid of. The policy can be made to attach.
- **A decision is data that can be replaced.** It is what a service said and a rule decided, not what the listener did, so it is never written where their answers are.
- **Only a search attaches.** That a release still fits other tags does not show that no other does. The exception is a release that the files name by their one ID, as a search would look at no other. Storing every release that was rejected would, and is not worth it for a match that the next lookup makes again.
- **A match that may still be right is shown as a suggestion meanwhile.** That is what it is, and it says more than nothing would.
- **A changed policy counts at once.** Turning a step off, or its limits up, is how a listener gets rid of what it found, and that must not wait for a service.
- **A failure has no table of its own.** The release is still pending, which says all that is needed.
- **The rules know no provider.** Schemes are words in the policy, and the domain takes a `Candidate` of its own, so `ritornel-domain` does not depend on `ritornel-source`.
- **One set of limits.** Limits for each step would let a release attach by its disc that its tag was refused by, and nobody could say what fits an album.
- **An album may be known by no release.** Some catalogues know an album only as such, and what is kept of it is enough to compare it by.
- **A single is looked up by its ID alone.** Its files name the release, and the fit test only confirms it: one title, length, artist and name are enough for that. One or two lengths are too little to find a release by.
- **Lengths are required.** Names and titles are shared by other editions, live records and covers. Lengths tell them apart.
- **Two releases of one scheme that fit are none.** The files name both, and nothing in the test says which they are. A release of a later scheme cannot say either, so it is not asked.
- **Pressings of one album are not a tie.** The same disc is often sold as several releases. Which of them the listener has does not change which album it is.
- **Either ID of one disc is enough.** Logs that differ describe the same files, so at most one of their IDs is the disc's. A release need not have them all.
- **Discs are in order.** The files are in playing order and the fit test compares them with the release's tracks in order, so each disc must be a later medium than the one before. That follows from comparing a disc's files with the tracks of the medium that its ID names.
- **A disc without a rip log or CUE sheet does not keep an album from being told.** The other discs and the fit test tell it.
- **A close table of contents attaches only what fits as a whole.** It finds candidates and is no evidence of its own.
- **Answers that differ in what identification uses are a failure.** Taking the first thing said would let the order of a reply decide, and leaving the edition out could hide a tie.
- **Releases by identifier are not grouped by album.** A provider's credits do not say which album a release is an edition of, so two that fit are still a tie.
- **No match says which pressing the files are of.** A tagger may have picked any, and a disc may be on several.
- **Only MusicBrainz's release IDs are tried.** They are the only ones that are read from the files. When another service's are, the first scheme that settles the album is enough, as each names it.

## Known limits

- A match can be neither accepted nor refused, and no other release chosen for an album. No page of a client shows what is stored, and nothing uses it.
- A client is not told when a decision changes.
- Each look reads every file's tags, also when one album has changed, and so does each start of the server once there is a decision or lookups are on.
- A decision is withdrawn whenever a rip log or CUE sheet gives the files another table of contents, also when both are of the same album. With lookups off it does not come back.
- With lookups off, or while MusicBrainz cannot be reached, a new tag or a changed policy leaves former attachments as suggestions until the next lookup, unless the files name the release by their one ID.
- Audio that is replaced by other audio is not noticed when the names, tags, lengths and disc layout stay the same.
- A server from before all this does not start with an `[identification]` section in `config.toml`, nor with a library that has the table. Going back to one takes the section out, and the copy of the library from before the migration.
- What the files say is their tags, with the album's name, artist, release ID and numbering that a correction confirmed by the listener gives them. A name that was edited in the library alone is not used.
- An album of which some files are away, as on a drive that is not there, has its decision withdrawn, unless all of them are.
- A service that fails for one release each time is asked about it each hour.
- Files that are one disc of a larger release do not fit it, also when the disc is known. The rest may be a DVD that was never ripped, whose tracks count as any others. A medium of data tracks alone, or of none, does not count, so the CD beside it fits.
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
