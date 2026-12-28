# Plugins

Optional integrations in Ritornel are compiled-in Rust crates behind narrow traits, toggled by Cargo features on `ritornel-server`. The core server owns the library, identity resolution, listening history, audio playback, and the wire contract (`ARCHITECTURE.md`); plugins extend that core without forcing every build to carry every dependency.

This guide covers the plugin crate boundaries (`crates/ritornel-source`, `crates/ritornel-device`), the shipped Last.fm and MusicBrainz plugins (`crates/ritornel-lastfm`, `crates/ritornel-musicbrainz`), the Discogs plugin (`crates/ritornel-discogs`), the iTunes plugin (`crates/ritornel-itunes`), the sources of artists' pictures (`crates/ritornel-fanarttv`, `crates/ritornel-theaudiodb`, `crates/ritornel-wikimedia`), the stock iPod, Rockbox and Zune device families (`crates/ritornel-device-ipod`, `crates/ritornel-device-rockbox`, `crates/ritornel-device-zune`), and how Cargo features keep the headless hub minimal. See [`docs/internals/server.md`](server.md) for server lifecycle and [`docs/internals/platforms.md`](platforms.md) for headless Linux builds.

## Plugin model

A plugin is a Rust crate compiled into `ritornel-server` behind an optional Cargo feature. Core crates (`ritornel-contract`, `ritornel-domain`, `ritornel-engine`) never depend on any plugin crate, and a plugin crate depends on no workspace crate except `ritornel-source`. `apps/server` is the only crate that wires enabled plugins into the running server.

```text
ritornel-source ◄── ritornel-engine
ritornel-source ◄── ritornel-lastfm ◄── ritornel-server (feature = "lastfm")
ritornel-source ◄── ritornel-musicbrainz ◄── ritornel-server (feature = "musicbrainz")
ritornel-source ◄── ritornel-discogs ◄── ritornel-server (feature = "discogs")
ritornel-source ◄── ritornel-itunes ◄── ritornel-server (feature = "itunes")
ritornel-source ◄── ritornel-fanarttv, ritornel-theaudiodb, ritornel-wikimedia ◄── ritornel-server (feature = "artist-pictures")
```

This boundary is checked in CI by `scripts/check-deps.py`:

- `ritornel-source` depends on no other workspace crate, and `ritornel-device` on none but `ritornel-windows`, whose calls it reads a mounted volume with on Windows.
- `ritornel-device-ipod`, `ritornel-device-rockbox` and `ritornel-device-zune` depend only on `ritornel-device` among the core's crates (plus `ritornel-windows` transitively on Windows) and never link `rusqlite`, and `ritornel-engine` never depends on them.
- `ritornel-sync` depends only on `ritornel-device` and the families among workspace crates, `ritornel-engine` never depends on it, and `ritornel-server` depends on none of `ritornel-device`, `ritornel-device-ipod`, `ritornel-device-rockbox`, or `ritornel-device-zune` directly.
- `ritornel-lastfm` depends only on `ritornel-source` among workspace crates and never links `rusqlite`.
- `ritornel-engine` never depends on `ritornel-lastfm` or `scrobl`.
- `ritornel-musicbrainz` depends only on `ritornel-source` among workspace crates and never links `rusqlite`, and `ritornel-engine` never depends on it or on `reqwest`.
- `ritornel-discogs`, `ritornel-itunes`, `ritornel-fanarttv`, `ritornel-theaudiodb` and `ritornel-wikimedia` each depend only on `ritornel-source` among workspace crates and never link `rusqlite`, and `ritornel-engine` never depends on any of them. `ritornelctl`, `ritornel-client` and the desktop app link none of the last four, and neither does the server built for iOS.
- `ritornel-server --no-default-features --features artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats`, the headless hub, links none of `ritornel-lastfm`, `scrobl`, `ritornel-device-zune`, `mtp-rs`, `mdns-sd`, `souvlaki`, `zbus`, `cpal`, `alsa`, or `alsa-sys`.

### The registry

`Registry` in `apps/server/src/providers.rs` holds the providers as they are set now: the clients, who is asked for what, and the inventory for `providers.list`, with those that are off or lack a credential. They are one `Providers`, which never changes. `providers.set` has another made from the settings that the server started with and what calls have set since (`Setup`), binds each new client to its allowance (`admission::bind`), stores the change, and only then puts it in place of the last (`Registry::prepare` and `Registry::publish`). A client that is there already is used again, with its gate and its rests, also when a provider was switched off for a while. One whose credential was replaced is stopped, which breaks off its requests as held and not as failed, and another is made. A lane that carried one of them out ends, and what it was for is planned again with the providers of then.

**What gives a setting** goes in this order: a flag or variable of the server, `config.toml`, what a call set (`provider_settings` in `crates/ritornel-store/src/provider_state.rs`) and the default. So a call cannot change what the listener wrote down.

MusicBrainz shares one client across manual corrections, identification, credits and artist links. `enabled` and the switch of MusicBrainz hold for all four. Stored links can still identify editions to ask Discogs about while it is off. Discogs shares one client across credits and pictures. The Cover Art Archive has its own client. The album page uses `CREDIT_SOURCES` for names, links and role vocabulary even when the server cannot make a new request.

Last.fm is in the inventory too. Its account, import jobs, Now Playing and scrobble delivery run independently of the switches and pauses.

### What is still needed

`needs` (`crates/ritornel-domain/src/needs.rs`) says what online services are still to be asked, for identification, credits and pictures alike. It is a pure function with no I/O and no clock, of three things:

- **`LibraryFacts`** is what the library holds: the evidence of each release and the decision about it, what was said of each release that an album is matched to and the editions chosen for it, and what is stored of the pictures of each album, artist or person.
- **`Policy`** has the identification policy, the artwork policy of each role, and the moment that the age of an answer is told by.
- **`ProviderFacts`** has those who may be asked by the settings, what each can do, such as which pictures it has, and how its replies are read. Nobody else is asked, and what one said that is not among them still counts. A service that is only paused or waited for is among them.

It gives a set of `Need`: the subject, the key of the provider, the operation and an `InputVersion`.

- **An `InputVersion` is a hash of all that an answer would rest on.** For identification that is the set of files with all that they say, the policy and the reader. For credits it is the release and the reader, and for editions also the stored release that names them. For pictures it is all IDs that the subject goes by, with the key or the picture that is asked for. Those of an artist are the IDs in their tags and in the tags of whoever was joined to them. So a merge or a split of releases changes what they are identified by, and one of artists changes only what their pictures are looked for by.
- **A subject is named by what it is now.** What was joined to another (`entity_successor`) is asked about as the one that is left, once.
- **A complete miss is an answer.** That there is no such release satisfies a need for good, and that a source has no picture for `not_there_days`. What is partial, damaged, or made by another reader or of another input does not.
- **What an earlier shipped policy settled is an answer** (`identify::Policy::keeps_matches_of`), though its recorded version is another. A policy with a listener's overrides decides again.
- **A need stays while it cannot be met.** One that failed or that waits for a service is outstanding all the same.

### The reconciler

One loop in the server (`apps/server/src/reconciler.rs`) has all of it asked. It replaces a queue: what there is to do is worked out again from the library, the settings and what failed whenever any of them changes, so a restart loses nothing but what was under way. It makes no job, as a row in `jobs.list` is for work that somebody asked for. A lookup job that an earlier version left in `server.db` is ended as cancelled and not carried out.

- **Three stages,** [identification](identification.md#how-a-hub-identifies-its-albums), [credits](album-credits.md#how-credits-are-fetched) and [artwork](artwork.md#how-pictures-are-fetched). A commit to the library, a focus, a change of the providers, the end of a scan or an answer wakes those stages whose needs it may change (`Reconciler::wake`), and only they are worked out again.
- **A lane for each service in each stage.** One lane does one thing after another. A service that is slow or left alone keeps no other waiting, and [the shared client](#the-shared-client) decides between the lanes that ask it.
- **A need is checked twice.** Before anything is sent, the lane looks whether it still stands, as another answer may have met it. Before what came is stored, it is checked that the subject still has the same input, in the transaction that writes it or under the lock that the next check takes.
- **Reads are shared.** While a release is on its way, whoever else wants it waits for the same request (`SharedReads`), unless theirs is more urgent. Each makes its own use of the reply. The request ends once nobody waits for it any more, whoever was first. A listener who waits has one of their own, which goes first and is given up after 20 seconds.
- **What failed is tried again in an hour** (`RETRY_AFTER`), after all that did not fail. The failure is kept by the whole `Need` in `provider_attempt`, so a restart asks no sooner, and a subject whose input has changed is asked about at once. The server reads the failures as it opens, before anything is asked. An answer removes the failure, also one that there is nothing. The first of several failures alike is logged as a warning, without what it was about.
- **A service that gives no usable answer to five requests in a row is left alone for an hour,** whoever asked (`Availability`). Every usable answer starts the count again. A pause, a refused credential and a rest that the service asks for stop it as well. All but the refusal survive a restart. What a cooldown stops has not failed, and is asked for when that ends.
- **No album is identified and no picture is looked for while a scan runs,** as the scan has yet to say what there is. Credits go on, as they go by matches that stand.

How far each stage is, and when it goes on, is told by `library.coverage` and `providers.list` (["Coverage" in `docs/internals/contract.md`](contract.md#coverage)).

### Focus

What clients have on screen goes before all that nobody waits for (`apps/server/src/reconciler/focus.rs`). A session says it with `focus` (["Focus" in `docs/internals/contract.md`](contract.md#focus)). All focuses of all sessions count alike, and what they stand for is worked out again whenever a stage plans, as an album may be joined to another since:

- **An album or a release:** its releases are identified, have their credits asked for and a cover looked for, and then the people whom it credits have [portraits](artwork.md#people-that-an-album-credits) looked for. Nobody else has those people looked for.
- **An artist:** their portrait and header are looked for. Where their tags have no MusicBrainz ID, their releases go first as those of an album do, as a match may give the artist an ID.

Requests for it have the priority `InView` at [the shared client](#the-shared-client). What is no longer in focus has that priority for no further request, and a portrait of somebody that only an ended focus was on is not asked for any further. A focus only decides what goes first. It asks for nothing that is not outstanding, and what failed still waits for its hour.

## Traits and storage boundary

`crates/ritornel-source` defines the traits and wire-independent data types shared between the core engine and plugins.

- **`HistorySource`** (`sync<'a>(&'a self, sink: &'a mut dyn Sink, full: bool) -> BoxFuture<'a, Result<Synced, Error>>`) — Reads plays and loved tracks from an external source and delivers them in batches to the core.
- **`Catalogue`** (`description() -> &Description`, `disc(disc_id) -> Question`, `ask<'a>(&'a self, question: &'a Question, priority: Priority) -> BoxFuture<'a, Result<Reply, Error>>`) — Its `Description` gives the stable key its replies are stored under, its display name, and the pace and concurrency in force. `ask` asks a catalogue one question and returns its `Reply`: the HTTP status (200, or 404 for a thing it does not know) and the JSON body (verbatim for a single-page reply, or with paged `releases` merged). `Priority` says whether a listener waits for the answer (`Interactive`) or nobody does (`Background`), and the catalogue sends the first kind first. It only fetches: the core keeps the reply and reads it itself (see [`docs/internals/corrections.md`](corrections.md), "MusicBrainz lookups").
- **`CreditSource`** (`description() -> &Description`, `credit_description() -> &'static CreditDescription`, `takes(&self, release: &ExternalId) -> bool`, `page(&self, release: &ExternalId) -> Option<String>`, `release_credits<'a>(&'a self, release: &'a ExternalId, priority: Priority) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>>`) — Says who made one release. It stands apart from `Catalogue`, and a plugin implements either or both. See "Credits" below.
- **`DiscSource`** (`description() -> &Description`, `reader_version() -> u32`, `page(&self, release: &ExternalId) -> Option<String>`, `disc_releases<'a>(&'a self, disc_id: &'a str, priority: Priority) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>>`, `close_releases<'a>(&'a self, toc: &'a Toc, priority: Priority) -> BoxFuture<'a, Result<CloseReleases, Error>>`) — Says which releases have a CD, to identify an album by. See "Discs" below.
- **`AlbumSource`** (`description() -> &Description`, `takes_album(&self, album: &ExternalId) -> bool`, `page(&self, release: &ExternalId) -> Option<String>`, `search_releases<'a>(&'a self, artist: &'a str, title: &'a str, priority: Priority) -> BoxFuture<'a, Result<Vec<FoundRelease>, Error>>`, `album_releases<'a>(&'a self, album: &'a ExternalId, priority: Priority) -> BoxFuture<'a, Result<Option<AlbumReleases>, Error>>`) — Finds albums by the names of an album and its artist, and gives the editions of one with their tracks, for the `search` step and for a listener who picks an album.
- **`PictureSource`** (`description() -> &Description`, `takes(&self, key: &PictureKey) -> bool`, `offers<'a>(&'a self, key: &'a PictureKey, priority: Priority) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>>`, `offers_in(&self, release: &ReleaseCredits) -> Vec<PictureOffer>`, `download<'a>(&'a self, offer: &'a PictureOffer, priority: Priority) -> BoxFuture<'a, Result<Option<Download>, Error>>`, `needs_refresh(&self, address: &str, is_dropped: bool) -> bool`) — Says which pictures there are of an album or an artist, and downloads one. See "Pictures" below.
- **`SubjectSource`** (`description() -> &Description`, `links<'a>(&'a self, artist: &'a ExternalId, priority: Priority) -> BoxFuture<'a, Result<Option<SubjectLinks>, Error>>`) — Says what an artist is (`SubjectKind`) and their IDs at Wikidata and Discogs, so that others can be asked for pictures of them. MusicBrainz implements it, through the client that all its other lookups use.
- **`Sink`** — The handle the core passes into `HistorySource::sync`. It reads the source's last stored cursor (`cursor`), commits a `Batch` of `ImportRecord` values together with a `Span` and new opaque `cursor` in a single transaction (`commit`), reconciles the current `Love` list (`loves`), reports `Progress`, and exposes cancellation (`stopping`).

Plugins do no database storage of their own. A history source parses its external format and passes both the verbatim raw payload (`ImportRecord::payload_json`) and the parsed facts (`external_key`, `played_at_ms`, `TrackText`, `Identifiers`) into `Sink`. The core stores the facts as the observation's record and the raw payload beside it, compressed, in `library.db` under the plugin's `history_endpoint` and `source`. Because both live in `library.db`, history derivation and identity rebuilds never require the plugin to be present or reachable. A catalogue hands each complete JSON reply over without interpreting its fields, and the core keeps and reads it. A credit source, a disc source and a picture source read their service's replies themselves, because the format is the service's own.

Errors returned across the trait (`ritornel_source::Error`) carry an `ErrorKind` (`Source` or `Sink`) and a single-line log-safe message that never contains credentials. One from a busy service (`Error::busy`) also carries how long it is until the service can be asked again (`retry_after`). A client sends a refused request again a few times by itself (see "The shared client"). After that, whoever asked decides when to ask again.

### The shared client

The `client` feature of `ritornel-source` holds what the clients of web services do alike, so MusicBrainz, the Cover Art Archive, Discogs, iTunes, Fanart.tv, TheAudioDB and Wikimedia use one implementation. Without the feature the crate has no dependencies. `ritornel-history` and `ritornel-engine` never ask for it, but Cargo builds one `ritornel-source` for all of a server, so in a build with `musicbrainz` they link the one that has it.

- **One gate per quota bucket.** Each send competes for a turn, including a page, retry, redirect or picture download. The gate enforces the pace and concurrency in the service description. Explicit requests (`Interactive`) go first, then `InView`, then `Background`, newest request first within a class. After eight other sends, the oldest continuously eligible request gets the next turn. A search waiting on its own cooldown earns no turns while blocked.
- **Admission and cancellation.** Each client checks permission at the send boundary. Dropping a waiting request removes it from the queue. An adapter releases its turn before requesting another page. On the final page the hub counts the decoded result before releasing the turn, so a refused credential or a fifth consecutive failure can stop a queued request.
- **Restart.** The hub reloads provider and search waits and its own circuit deadline independently from `server.db`. The latest applicable deadline wins. Long provider waits return control to [the reconciler](#the-reconciler), which goes on with what else there is. A global pause applies even to providers connected later. Clearing a pause leaves deadlines intact. MusicBrainz quotas follow the configured origin, so an independent mirror can use the same catalog identity without inheriting a wait.
- **A service that refuses is left alone.** A 429 or 503 holds requests in the affected zone back for as long as the reply advises: `Retry-After`, or else MusicBrainz's `X-RateLimit-Reset-In` or `X-RateLimit-Reset`. A header that gives a wait of 0 is passed over, so a `Retry-After` of 0 beside a positive `X-RateLimit-Reset-In` means the latter. Without a positive wait in any of them, the rest grows with each refusal in a row by the `backoff` in the `Description`: 2, 4, 8, 16 and 30 seconds for MusicBrainz and the Cover Art Archive, 15, 30 and 60 for Discogs, and 30, 60 and 120 for iTunes. A refusal with advice counts as one of the row, and an answer ends the row. A reply that is refused for its type, encoding or size is no answer, and leaves the row as it is. A new wait never shortens one in force. The client adds up to half a second of jitter. The total wait is capped at 24 hours. When a wait that applies asks for longer, the client logs a warning and saves the capped deadline so a restart cannot renew the wait. A reset time in a reply that has requests left starts no wait. A reply that says no requests remain (`X-RateLimit-Remaining`, `X-Discogs-Ratelimit-Remaining`) starts a rest too, as soon as its headers are in and whatever becomes of its body.
- **Search has its own cooldown.** MusicBrainz name searches use `Client::join_search`. A refusal with `X-RateLimit-Zone: search`, or one without a zone on a search request, delays searches alone. Only a search answer resets that refusal count. Global and per-address limits still delay every request. All requests share one pace and concurrency limit. While searches wait, the first eligible lookup can go ahead. A listener's search uses the later of the two deadlines for its wait and `retry_after`.
- **A cooldown is no failure of what was asked for.** The client alone decides that a cooldown stops a request, and marks its error once (`Error::is_held`) with the time left in its zone (`Error::retry_after`). That goes for a request that is not sent and for the one whose 429 or 503 began the cooldown. The hub counts the refusal towards its circuit. The reconciler leaves what a held request was for pending, whatever the time left is by then. A request that is refused five times and whose last rest is 20 seconds or less has failed.
- **A refused request is sent again, in its turn.** It retains the priority and recency of the original request. It is sent 5 times at most to one address. A listener's never starts later than 20 seconds after it was asked for, whether it was refused, waits for its first turn or is behind a slow request, and it gives up sooner once it is clear that it could not. A 500, 502 or 504, or no reply in 30 seconds, is tried twice, after the same rest as a refusal: what a 500, 502 or 504 advises, or else one that grows. In the background it is tried once where that rest is longer than 20 seconds. Any other failure is final at once. So one refusal of a later page does not lose the pages before it.
- **An error says what was refused.** One for a 401 or 403 from the service's own address is marked (`Error::is_denied`), as nothing else is worth asking with that credential either. So is a reply that came and cannot be read (`Error::is_unreadable`), as the same reader will not read it later either. It has the status and, where MusicBrainz names the limit that was reached, whose it was, in the client's own words. Nothing from the reply is repeated. A picture that is refused is not marked, as its address may have run out.
- **Every request goes to one origin,** unless the service is known to use other hosts (`Habits::hosts`, see "Downloading a picture"). A redirect (301, 302, 307 or 308) is followed only to the same scheme, host and port, or to such a host, four times at most, each time by a request that waits its turn like any other. Each address has its attempts to itself, so a lookup that is redirected four times, and refused four times at each of the five addresses, is 25 requests. A listener's 20 seconds are for all of them. MusicBrainz answers so for a release that was merged into another. A redirect to anywhere else is a failure, so none leads past the pace of the service it goes to. A credential goes in the `Authorization` header, or in one that the service names (`Client::with_credential`), is marked sensitive, and appears in no error or `Debug`. As TheAudioDB takes its key as a part of the address, no error and no `Debug` shows an address either.
- **A service's habits** (`Habits`) are what it does that others do not: the hosts that hold its pictures, a 403 that means it is busy, a 404 that is a page and not JSON, and JSON that is called `text/javascript`, as Apple's is. MusicBrainz has none of them.
- **A reply is JSON of a limited size,** with status 200 or 404. It is called `application/json`, or `text/javascript` from a service with that habit. From any other service a script is a failure that may pass, with status 404 too, and never word that there is nothing. It may be sent compressed with gzip (`x-gzip` is the same), and the limit is both on what is sent and on what all of it decompresses to. Where `Content-Length` is over the limit, the reply is refused before any of its body is read. Without that header it is refused as soon as more than the limit has come. Anything else is a failure, a reply in another encoding or in more than one included.

Its `fake` feature adds the loopback service that the plugins' tests ask. A client in a build with it fails every request whose host is not a loopback address, before a name is resolved or anything is sent. The server's `test-hooks` feature turns it on (`scripts/check-deps.py`), and no shipped build has it (`scripts/check-shipped-server.py`).

Traits in `ritornel-source` are treated as unstable until at least two plugins have used them. Two implement `CreditSource` and six `PictureSource`. The server asks MusicBrainz to identify albums (["How a hub identifies its albums" in `docs/internals/identification.md`](identification.md#how-a-hub-identifies-its-albums)), and both who made them (["How credits are fetched" in `docs/internals/album-credits.md`](album-credits.md#how-credits-are-fetched)). `ritornel-device` now serves both mounted-volume families and USB MTP families.

### Credentials

`secret::Secret` in `ritornel-source` finds a credential that a listener gives and keeps it out of sight: it has no `Display`, and its `Debug` does not show it. `Secret::find` looks in the environment, then in a file in the data directory, and never on the command line, where other users of the machine could see it. The file must be a regular one, of 1,024 bytes at most. On Unix it is refused if its mode gives anybody but its owner any access. On Windows its access rules are not checked: it is as private as the data directory. The default one, in `%LOCALAPPDATA%`, is private to the user. A custom `--data-dir` keeps whatever access it was given, so a credential belongs there only if that folder is private. A file that cannot be used is an error that names it and never says what is in it.

| Service | Variable | Files, in order | Without any |
|---|---|---|---|
| Discogs, the listener's token | `RITORNEL_DISCOGS_TOKEN` | `discogs.token` | There is no source to ask |
| Fanart.tv, the program's key | `RITORNEL_FANARTTV_KEY` | `fanarttv.key`, `fanarttv.token` | The key that the build was given, else there is no source to ask |
| Fanart.tv, the listener's personal key | `RITORNEL_FANARTTV_CLIENT_KEY` | `fanarttv.client-key` | Only the program's key is sent |
| TheAudioDB | `RITORNEL_THEAUDIODB_KEY` | `theaudiodb.key`, `theaudiodb.token` | The key that the build was given, else the free one |

A build is given a key by the same variable when it is compiled. What the listener gives always goes before it.

**`providers.set` writes a `<provider>.token` file,** and removes it when the credential is cleared (`write_secret` in `apps/server/src/credential.rs`). It is written beside its place and renamed, with mode `0600` on Unix, so it is whole or not there. A listener may write `discogs.token` by hand as well, and a call replaces it. A credential in the environment or in a `.key` file goes first, and is refused a change by a call. No backup has any of these files.

### Credits

A `CreditSource` gives a `Description`, as a catalogue does, and a `CreditDescription`:

- **`evidence`:** what its credits are evidence of. `Evidence::Editions` is what editions print, and `Evidence::Recordings` is who made the recordings.
- **`supplies`:** the schemes of the links it returns.
- **`reader_version`:** the version of how it reads its service's replies. It goes up when the same reply would read differently.

`takes` says whether it can be asked by an identifier: in a scheme that it knows, and in that scheme's form. `page` gives the address of the service's page about a release, for a person to open, and is `None` by default. `release_credits` has three outcomes:

| Outcome | Value |
|---|---|
| Found | `Ok(Some(ReleaseCredits))` |
| The service has no such release | `Ok(None)` |
| Failure: unreachable, busy, refused or unreadable | `Err(Error)`, with `retry_after` where the service gave it |

`ReleaseCredits` holds what the source says about one release: the edition it is from, its title, its album's title where that is another, version notes, which are what the source classifies its album as, a disambiguation, which is what the source tells this very release from others of its title by, the artists it is credited to, the artists its album is credited to, its `Pressing` (formats, country and year, in the source's own words), its tracks in order, its credits, its links to other services, and `Details`, of which only the barcode, the media and the pictures are read yet (see "Pictures"): its barcode, and the format of each of its media in order, `None` for one whose format the source does not state, and its pictures (address, size and whether it is the main one), labels, genres and styles. A source fills in what its reply has: MusicBrainz the barcode and the media, and Discogs the rest and each line of its formats. Each `Track` has a title, a length where known, whether it is an ordinary, hidden pregap or data track or only a heading, and its recording where the source tells recordings apart. Each `Credit` has:

- **A contributor:** the printed name, their own name at the source where that is another, and any `ExternalId`s, which are open `(scheme, value)` pairs such as `musicbrainz:artist`. Two contributors with one name are told apart by them. `placeholder` marks one that the source has for nobody in particular, such as "Traditional". Each reader has a list of its service's (`PLACEHOLDERS`).
- **A class:** an open word to group by. The `class` module holds the shared ones. Another word is valid, and a source uses `other` where it has no class for a role.
- **A role:** the source's own name for what they did, and its qualifiers in the order given. A qualifier has a name, its spelling in this credit where that differs, and any free text given with it. Nothing is put together for display.
- **A scope:** the whole album, or places in the track list. A credit for tracks that cannot be made out has no places, and is never on the whole album.

A source that can list an album's editions gives an `EditionSource` from `editions`, which is `None` by default. `editions_of` takes an album's ID in its `album_scheme` and returns each `Edition`, with its ID and `Pressing`.

The server stores each reply as it is read (["What is stored" in `docs/internals/album-credits.md`](album-credits.md#what-is-stored)), in a format of its own, so the types here may change without what is stored.

#### MusicBrainz

`ritornel-musicbrainz` implements `CreditSource` over the client and the gate that its `Catalogue` uses, so stopping either stops both. It asks for a release by its MusicBrainz ID in one request (`RELEASE_INCLUDES`), and `read_release` reads the reply with no network and no clock.

- **Credits:** each relationship to an artist on the release, its tracks' recordings or the works they perform is one credit. Those on a recording or a work are on the tracks that hold it. `class_of` maps relationship types to classes, and a type it does not know is kept as `other`. The attribute `executive` makes any credit `business`.
- **Role:** the relationship type, qualified by its attributes.
- **Links:** the Discogs releases and masters linked from the release or its release group, read only from Discogs addresses with an ID that Discogs could be asked by.
- **Album artists and album title:** those of the release group.
- **Version notes:** the group's secondary types, such as `Live`.
- **Disambiguation:** the release's own, where it has one.

`SubjectSource::links` asks MusicBrainz about an artist by their MusicBrainz ID, within the same limits. It says what they are (`SubjectKind`: a person, a group, something else, or not stated) and gives their Wikidata item and their number at Discogs, by which those services can be asked for pictures. A link that has ended is passed over, and the first of a kind is taken.

#### Discogs

The server's `discogs` feature builds it in. The pages to ask about are found by MusicBrainz's links, so a server without `musicbrainz` does not ask it. Discogs answers no request without a credential. `Token::find` takes the listener's personal access token (see "Credentials"). A `Discogs` is made from a `Token`, so without one there is no source to ask, and `NoToken` says why.

Every request goes through one gate, 1.1 seconds apart, which stays within the 60 a minute that Discogs allows one credential.

- **A release** is one request. `read_release` reads its credits as evidence of an edition. Discogs leaves out a list that would be empty, such as `extraartists` where only tracks have credits, so a missing one is empty. A reply without what the rest cannot be understood by is a failure: the release's ID, title and track list, the kind and title of a line, and of a credit the artist, the role and the tracks.
- **The editions of a master** are read across pages of 100. The first page says how many pages and editions there are. A later page that says otherwise, an edition listed twice, a page of another size, or a total that does not add up is a failure, and so is a list of more than 100 pages. A list in which one edition took the place of another between two requests is not noticed when the total stays the same and none is listed twice.
- **Lines:** the track list includes headings and the names of works with parts, marked `TrackKind::Heading`. Discogs says what each line is (`type_`): a `track`, a `heading`, or an `index`, which names a work and whose parts are lines of their own.
- **Scope:** a credit with tracks is on the lines they name: a track (`A1`, `2-3`), a side (`A`, which is every line at an `A` followed by a digit or a hyphen, such as `A1` or `A-I`), a line (`#3`), a range (`A1 to A4`) or a list of these, with commas or the word `and` between them. A hyphen makes a range only between the positions of two lines, since `1-3` may be a track. A range that ends at a position of several lines cannot be read. A track names its parts (`14` is `14a` and `14b`). A track's own credits are on its line. A credit without tracks is on the whole album.
- **Roles:** the text is split at commas outside brackets, and what the brackets say qualifies the role, so `Guitar [Lead]` is `Guitar` qualified by `Lead`. `KINDS` and `PATTERNS` in `roles.rs` give each role its class, by the rules that [Ritornel's atlas publishes](https://github.com/ritornel/atlas/blob/main/docs/HUB-SPEC.md) (section 13.5), and a test runs its cases, copied to `fixtures/discogs/roles.json`. A role that no pattern matches is a `player`, as instruments have too many names to list. So the patterns name what is no music: a tuner is `business`, a proofreader and the editor of a book are `pressing`, and a cinematographer is `other`.
- **Names** are as printed on the release, without the number Discogs tells artists of one name apart by. An artist with no page there has no ID.
- **Album artists** are the release's own. The reply has no album title, version note or disambiguation.

### Pictures

A `PictureSource` tells which pictures of an album or an artist its service has. The provider registry says which of them the settings allow, and the reconciler has them asked (["How pictures are fetched" in `docs/internals/artwork.md`](artwork.md#how-pictures-are-fetched)).

A source is asked by a `PictureKey`: an ID, a barcode with the artist and title of its release, or an artist and title alone. `takes` says whether it can be asked by one, and a key that it does not take is refused before anything is sent. What it finds are offers, in the service's own order. None is an answer, and a failure is an `Error`. A source chooses nothing and writes nothing. Each `PictureOffer` has:

- **Its kind** (`PictureKind`): an album's cover (`AlbumCover`), or a portrait (`ArtistPortrait`) or a wide picture (`ArtistHeader`) of an artist. A portrait of somebody credited is an `ArtistPortrait` too, as a source does not know what its picture is for.
- **The key it was found by.** An offer found by a release group or by names may be another edition's cover, and this says so.
- **A reference,** the source's own name for that one picture. A picture that takes the place of another has another reference, so the old one's bytes are never taken for it.
- **An address,** which `download` takes, and the size in pixels where the source states it.
- **A credit,** where the source asks for one: a line, and the page it links to if it has one (`PictureCredit::link`). A cover's credit is stored with or without a link.

| Source | Asked by | Offers | Reference | Size | Credit |
|---|---|---|---|---|---|
| Cover Art Archive (`CoverArtArchive` in `ritornel-musicbrainz`) | The MusicBrainz ID of a release, or of a release group | Every front | The archive's number for it | Not stated | None |
| iTunes (`ITunes` in `ritornel-itunes`) | A barcode, or an artist and title | The cover of each album that agrees | The album's ID and the path of the artwork | Not stated | None |
| Discogs (`Discogs` in `ritornel-discogs`), for a cover | Nothing: `offers_in` reads a release that it told of before | The one that Discogs shows | Its address | Where it is stated | "Data provided by Discogs", linked to the release |
| Discogs, for an artist | The artist's Discogs ID | Every picture as a portrait, the main one first | Its address | Where it is stated | "Data provided by Discogs", linked to the artist |
| Fanart.tv (`FanartTv` in `ritornel-fanarttv`) | The artist's MusicBrainz ID | Portraits and headers, the most liked of each first | The kind and Fanart.tv's number for it | Not stated | None |
| TheAudioDB (`TheAudioDb` in `ritornel-theaudiodb`) | The artist's MusicBrainz ID | One portrait and up to four headers | The path of its address | Not stated | None |
| Wikimedia Commons (`Wikimedia` in `ritornel-wikimedia`) | A Wikidata item, or a file's name | Each file as a portrait, and as a header too where it is wide enough | What it is offered as, and the file's title | That of the copy | The author and the licence, linked to the file's page |

#### Cover Art Archive

It has a client and a gate of its own, at MusicBrainz's pace. The archive answers a list or a picture with a redirect to archive.org, which sends it on to one of its servers, and each of the three requests waits its turn. Only the archive's own words say that it has nothing. Any other 404 is a failure.

- **The address** of an offer is that of the picture as it was uploaded. Where a list has only a copy, of any size, the address is what the upload of that copy would have as a JPEG. A query or a fragment is left out. A front without any address is no offer.
- **A download** tries the copy of 1,200 pixels, then the one of 500, and then the upload (`candidates` in `covers.rs`). The names of the copies are made from the upload's, as many lists leave the larger copy out although the archive has it, and some name a copy that is not there. Only a 404 or a 410 leads to the next. Any other failure ends the download, so an outage never leaves an album with a smaller copy.
- **An older offer** may have the address of a copy. It is asked for again (`PictureSource::needs_refresh`) if that copy has 500 pixels or fewer, or if it was dropped, as the upload may be there. One that was stored from the copy of 1,200 pixels stays.

#### iTunes

Requests are 3.2 seconds apart, as Apple takes about 20 a minute. It refuses with a 403 when there were too many, so that is a rest here and not a refusal of who asks.

- **By barcode:** the 12 or 13 digits. Thirteen that start with a 0 are sent as the twelve after it, as Apple has them. Apple may answer with several editions, and now and then with another album. A result is dropped when neither its artist nor its title is the release's.
- **By names:** every result that is an album is looked at, and is kept only when both its artist and its title agree. An album without either is not searched for.
- **What agrees** (`names.rs`): letters and digits, without case, accents or punctuation. Brackets at the end of a title are left out, from the last one back, while a word in each names an edition (`EDITIONS`), so `Low Tide (Deluxe Edition) [Explicit]` is `Low Tide`, and `Low Tide (Live)` is not. So is what Apple ends the title of a single or an EP with, ` - Single` or ` - EP` (`FORMATS`). A search gives such a result after those whose titles agree without that, as a single often has the title of its album. An artist agrees also where one side is written as it is sorted, `Quill, Ada` for `Ada Quill`. A name with more than one comma is a list: neither it nor what it is compared to is turned around. Nor is a title. A name of signs alone is compared as it is.
- **The address** asks for 1,500 pixels a side. Apple draws the size asked for, and none larger than its own.

#### Discogs

The pictures are those of the release's stored credits (`ReleaseCredits::details`), so no request is made. The offer is the picture that Discogs marks as the main one, or the first where it marks none. Discogs does not say which picture is of the front. The release to read is the one that MusicBrainz links to and that credits found to be the same album (`Choice::linked`, see ["How credits are fetched" in `docs/internals/album-credits.md`](album-credits.md#how-credits-are-fetched)). An album that is linked to a master alone has no such release.

An artist's pictures are asked for by their Discogs ID, which is the only key that `takes` accepts. The credit links to the artist that the reply names, which is another than was asked for where Discogs merged the two, and to the one asked for where the reply names none.

#### Fanart.tv

Requests are a second apart. The program's key goes in the header `api-key`, and the listener's personal one, which gives them new pictures sooner, in `client-key`. A 404 means that it has nothing of the artist. A reply that says that it failed (`status` or `error`) is a failure whatever its HTTP status, and one that is no JSON object cannot be read.

#### TheAudioDB

Requests are 2.1 seconds apart, a little under the 30 a minute that the free key allows. An artist that it does not know is a 200 with `"artists": null`, and a wrong key is a 404 in JSON, which is read as a refused credential. A 404 that is a page, as from a proxy, is a failure that may pass. The key is a part of the address, so it may have only letters, digits, hyphens and underscores.

#### Wikimedia Commons

`Wikimedia` asks Wikidata for the pictures of an item (`P18`) and Commons about each file, five at most. The two clients share one quota bucket with half a second between requests. Neither takes a key.

- **Which files:** those of the preferred rank, or else those of the normal one, and never a deprecated one. A value that cannot be a file's name is passed over before the ranks are compared.
- **Only JPEG and PNG files** are offered, as nothing else decodes. The address is that of a copy 1,280 pixels wide, or of the file itself where it is no wider.
- **A header** is a file at least 1,280 pixels wide and at least 1.3 times as wide as it is high.
- **The credit** is read from the HTML that Commons gives (`credit.rs`), without comments, tags and elements that a page would not show.

#### Which cover comes first

`ArtworkPolicy` (`ritornel-domain`, `artwork/covers.toml`) lists where the cover of an album without art of its own, or with only a small cover, is looked for. The core names no source: a rule is the key of a source and what it is asked by (`KeyKind`), and goes by both. `ArtworkPolicy::effective` can turn a rule off, put them in another order, and change `not_there_days`, by `[artwork.policy]` in `config.toml`. A rule also says whether its source may be asked by a match that is only suggested (`by_suggestion`), and whether it has several fronts of a release (`several_fronts`). Both are of the source, and no setting changes them.

| Rule | Asked by | Needs a match | May be another edition's |
|---|---|---|---|
| `coverartarchive.release` | The matched release | Yes | No |
| `coverartarchive.release_group` | The album that it is an edition of, by the match or else by the stored release | Yes | Yes |
| `itunes.barcode` | The barcode that MusicBrainz has for the matched release | Yes | No |
| `itunes.names` | The album's artist and title in the library | No | Yes |
| `discogs.linked_release` | Nothing: its pictures came with its credits | Yes | No |

`cover_keys` (`ritornel-engine`, `artwork.rs`) gives the keys that an album has for the sources that the settings allow. A key that lacks something, such as a title, or that its source does not take is left out. `ArtworkPolicy::next_step` goes down them and says what to do next: ask, download, wait, or nothing more. [`needs`](#what-is-still-needed) goes by it.

- **The first cover that can be had ends the search,** unless it is small or far from square (["Size and shape of a cover" in `docs/internals/artwork.md`](artwork.md#size-and-shape-of-a-cover)). A key that comes before it and was not asked yet, as when an album is matched later, is still tried, and its cover takes the other's place.
- **A failure is waited for.** A source or a download that fails for now stops the search there. So an archive that is down never sends an album's name to Apple.
- **A picture that can never be used is dropped,** and the next of the same key is tried, then the next key.
- **A source that had nothing is asked again** after `not_there_days`, which is 30. Discogs is not, as nobody asked it.
- **Cassettes come last.** A key that names a release whose every medium is stated to be a cassette comes after every other key, as its covers are cut for another shape. So it is not asked, and nothing of it is downloaded, until the others have nothing to give, and a stored cover of another key ends the search before it. The release is the one that the key names, so this goes for the matched release and its barcode by MusicBrainz's media, and for the linked one by Discogs's. A release group and names are of no one release, and never count as a cassette. Nor does a release with a medium whose format is not stated.
- **A cover that may be another edition's** says so (`KeyKind::is_edition_unsure`), and keeps its place.
- **A match that is refused** takes with it what was found by every key but the names (`KeyKind::depends_on_match`).
- **A suggested match counts as none** unless the settings say otherwise. Then it gives keys to the sources alone that take a suggestion (`takes_suggestion`), which are the two of the archive, and what they find may be another edition's (["Covers of suggested matches" in `docs/internals/artwork.md`](artwork.md#covers-of-suggested-matches)).

**Settings outlive the rules that they were written for.** A rule that `order` does not name comes after those that it does, in the shipped order. So a version with a new rule starts with a listener's old order, and the new one takes the place of none before it. A setting for a rule that this version does not have, as when a source was removed, changes nothing and is named in the log as the server starts (`ArtworkPolicy::dormant`). What is no rule at all still stops the start: one whose name is not a source and a kind of key, one that is named twice, or a value that is none.

What is stored of the answers, and where the pictures are kept, is in [`docs/internals/artwork.md`](artwork.md).

#### Which picture of an artist comes first

Portraits, headers and the portraits of people that an album credits have a policy each, of the same form (`artwork/portraits.toml`, `artwork/headers.toml` and `artwork/people.toml`), which `[artwork.portrait_policy]`, `[artwork.header_policy]` and `[artwork.person_policy]` change. Every rule asks by an ID.

| Rule | Asked by | Portrait | Header | Somebody credited |
|---|---|---|---|---|
| `fanarttv.artist` | The artist's MusicBrainz ID | First, with the next | First | Never |
| `theaudiodb.artist` | The same | First, with the one before | Second | Last |
| `wikimedia.wikidata` | The Wikidata item that MusicBrainz links to | Second | Third | First |
| `discogs.linked_artist` | The Discogs artist that MusicBrainz links to, or that a credit names whom only Discogs knows | Last | Never, as it has none | Second |

- **Rules in `larger_first` that stand next to each other are tried together.** The first picture of each is downloaded, and the one with more pixels goes first. Where neither has more, the order of the rules decides.
- **The rest is as for covers:** a failure is waited for, a picture that cannot be used gives way to the next, and a source that had nothing is asked again after `not_there_days`.

#### Downloading a picture

`Lookup::picture` in the shared client is the one way that a picture is downloaded.

- **From the source's own hosts.** The address, and each redirect from it, has to be over HTTPS at one of the hosts in the source's `Habits`, or below it: `coverartarchive.org` and `archive.org`, `mzstatic.com`, `i.discogs.com`, `assets.fanart.tv`, `theaudiodb.com`, and `upload.wikimedia.org` and `thumb.wikimedia.org`. Anything else is refused before it is asked.
- **Without a credential.** No picture request carries one, wherever it goes. Nor does any other request that is redirected to one of these hosts.
- **At the source's pace.** It takes its turns from the same gate as the source's other requests, rests when they do, and is sent again as they are. Discogs has one gate for credits and pictures.
- **Of 20 MiB at most.** One whose `Content-Length` is larger is refused before any of it is read, and one without that header as soon as more has come.
- **What came is not taken for a picture.** A `Download` does not give its bytes. `Download::decode` does, once they have decoded as a JPEG or a PNG of no more than 8,192 pixels a side and 64 MiB in memory, which is what the library's own covers may have. Decoding takes a while, so it is left to the caller, who can do it off the async workers.

#### Switches

`coverartarchive`, `itunes`, `itunes_names`, `fanarttv`, `theaudiodb` and `wikimedia` stand in `[lookups]` beside `musicbrainz` and `discogs` (["Online lookups" in `docs/internals/identification.md`](identification.md#online-lookups)). Each is on when it is absent. The registry skips the client for a picture source whose switch is off. `itunes_names = false` leaves iTunes there, and it does not take names.

## Devices

`crates/ritornel-device` defines what a device family implements and the transport-independent types it shares with the engine, as `ritornel-source` does for a source. Four kinds of device implement it: the folder, built into the engine (`sync::FolderDriver`), stock iPods (`crates/ritornel-device-ipod`), Rockbox (`crates/ritornel-device-rockbox`), and Microsoft Zune (`crates/ritornel-device-zune`).

- **`DeviceDriver`** is one family: what it can do and what its devices play (`Description`, including `ObjectKeyKind`, `MetadataMode`, and `PlaySource`), whether a mounted `Volume` (`recognises`) or a USB `MtpEndpoint` (`mtp_usb_ids`, `recognises_mtp`) belongs to it, and how to open a session (`open`, `open_mtp`, or transport-neutral `open_attachment` over `Attachment`). It never mounts anything.
- **`DeviceSession`** is one device held open. It reads a probe, an inventory in pages, named objects (`stat`), a range of a file, its storage and its marker. It writes an object from a reader (`put`, optionally carrying `TrackMetadata` and `CarryUsage`), deletes an object, and writes or removes the marker. It closes with or without ejecting. It keeps nothing durable. On `Probe`, `log_clock` (`LogClock::Local` or `LogClock::Utc`) reports which clock the device writes its play log in where it keeps one (seeded from the first probe that reports one without overwriting a stored choice), and `clock` (`ClockPair`) reports the host's Unix ms alongside the device's raw clock face value encoded as though UTC, interpreted by the hub using the target's stored `log_clock`.
- **Capabilities.** What only some devices do is a trait of its own, which a session hands out where it has it (`mounted`, `object_db`, `play_log`, `play_counters`, each `None` by default). By how objects are kept: `MountedStorage` clears the sidecar files a host made beside what a run wrote (`clear_sidecars`), and `ObjectDbStorage` updates out-of-band metadata in place (`retag`). By how plays are reported: `PlayLogSource` reads play logs (`play_logs`, `read_play_log`), and `PlayCounterSource` reads per-object usage counters (`read_usage` returning `ObjectUsage`). So a family implements no verb it cannot carry out.
- **`DeviceDriver::play_lines`** reads the lines of a family's own log from bytes, with no device, so a log that was kept can be read again.
- **`DeviceSession::whole`** reads all of an object, for its digest: what says that a file is the one that was meant, where nothing recorded that it was written.

Three things hold for every write:

- **An `Authority`** names the inventory it stands on, the root, the epoch and the bytes to keep free. A session refuses one whose inventory it did not complete itself.
- **What may be destroyed is shown first.** `delete`, and a `put` that replaces, take the `Signature` (length and sampled digest) of the object that may go. Anything else found there is `DeviceError::Conflict`, and nothing changes.
- **What is published is whole.** A `put` declares the length and digest of what must be there (`Expected`), and publishes nothing when what arrived is not that. One that replaces nothing publishes only where nothing is.

An object is named by an `ObjectKey`: an `ObjectPath` under the storage root, or the persistent 128-bit ID (`ObjectKey::Persistent`) a device assigns on write. Each family declares which kind it uses in `Description::key_kind` (`ObjectKeyKind`), and stored keys are always decoded according to that kind (`ObjectKey::from_storage`) rather than by inspecting the text. An `ObjectPath` cannot lead up or be absolute, and `ObjectPath::under` is the only way to make it a path on the host: it refuses a name that some host reads as another place, such as a Windows drive, stream or device, or as another file, so no such file is ever opened, written or deleted. No verb exposes how a device is reached.

### Mounted volumes

`ritornel_device::mounted` is what every family reached as a mounted volume does the same way. `MountedSession` implements `DeviceSession`, `MountedStorage` and `PlayLogSource`, and a family adds only what it knows besides (`Family`: its probe and where its logs are).

- **Through the root it holds.** A session holds its root open, and every use asks first whether that is still the folder at its path: one that was taken away, or that another volume was mounted over, is `Detached`, and nothing under the other is touched. The root is let go before the host ejects.
- **Through no link.** Every path is walked one folder at a time from the root. On macOS and Linux each folder is opened relative to the last without following a link (`openat` with `O_NOFOLLOW`), so what is swapped meanwhile changes nothing. On Windows each folder is held without sharing it for deletion, so that neither it nor one above it can be moved or replaced by a junction while it is used, and a link or a junction is refused. A file is looked at and renamed over or deleted in the one folder that is held. A link is listed in an inventory as something in the way, with no length, and is never read, written through or deleted. So is a name that `ObjectPath::under` refuses, as something that takes its length. Either where the music root or a folder above it would be is all an inventory finds. What is asked for by name under a file or a link is not there.
- **In scope.** Writes stay inside the music root of the inventory they stand on, and inside `.ritornel/`.
- **The marker.** `.ritornel/root.json` (`RootMarker`) names the target, the root, the epoch and the last run that finished. A write is refused unless the marker names its authority's root and epoch. The marker itself is written only for the root and epoch its own text names, and `remove_marker` removes only one that names its authority's, with what was left half written, the `._` file macOS made beside it, by the same magic number as below, `tmp` if it is then empty and the `._` file beside that, and the folder if nothing else is in it. One that is not there is removed already.
- **Publishing.** A file is staged under a new name, `.ritornel/tmp/*.part`, past any an earlier run left, while it is hashed, synced, and its sample read back, then renamed. A rename that refuses an occupied name is used where the system has one, and otherwise the name is looked at first, and on Windows either is written through to the disk: on FAT those are two steps, and Ritornel being the one writer is what closes the gap. A replace looks at the old file's signature again right before it is renamed over. With `delete_first` the old file goes before the new one is staged.
- **Room.** A put that would leave less than the reserve free, its length rounded up to the device's cluster, is refused as `NoSpace`.
- **Sidecars.** No extended attribute is written, and macOS may still make a `._` file beside a file Ritornel wrote or a folder it made, as it does on FAT for the `com.apple.provenance` it adds itself. `clear_sidecars` deletes one only when it is beside a file the caller names, or a folder above that file inside the music root that the inventory did not see, this session's inventory did not see the `._` file, its file or folder is there, and it opens with AppleDouble's own magic number. The inventory saw a name if it saw it in any case or composition (`mounted::folded`, which the planner's paths are told apart by too). What is beside a folder the inventory saw is not looked at, since whoever made the folder may have tagged it. Every other one it looks at, or the inventory saw, is counted and left. A folder is tidied away only once nothing is in it, a `._` file included, and nothing beside it has its sidecar's name without being an AppleDouble, as macOS itself would take either with the folder. The sidecar beside it needs no clearing: macOS removes that as it removes a file or folder, and no other system makes one.
- **Eject** is the host's (`mounted::Eject`), handed to the family when it is made. The server's ejects the whole volume a folder is on ([`docs/internals/platforms.md`](platforms.md), "Everywhere"). A family without one, or a volume that is not removable, answers `Unsupported`.

### The folder

`sync::FolderDriver` is a plain directory, on a server's own disk or a removable volume. `sync::check_folder` refuses one that is, holds or lies inside one of the library's folders, the data directory or another target's folder, by its real path and by what the system says each folder is, and one whose marker names a target that is bound elsewhere. Where a folder is on this machine is in `server.db` (`root` with `kind = 'sync'`). `sync::find_folder` finds a removable one wherever its volume is mounted, by the volume's serial, size and partition and by its marker, reading that marker through the volume's root and no link.

### Stock iPods

`ritornel-device-ipod` is an experimental driver for mounted players with Apple's binary music database. `model.rs` matches known order numbers in `iPod_Control/Device/SysInfo` for mini 1–2, fourth generation, photo, Video and nano 1–2. Each profile chooses its own icon and cover sizes. Rockbox takes precedence even in disk mode. An unknown model, a shuffle index, a compressed library or a newer library bundle is outside this driver.

**First sync.** Use a disposable player with no iTunesDB, music or artwork. An Apple-created database with zero songs is still an existing database. The driver accepts only its own complete two-section layout, master playlist and per-track paths. An existing catalog retains its initial library ID across sync epochs. A missing or outdated marker requires explicit setup. The old songs remain unmanaged and asking for them again can produce duplicate copies. A track has a persistent 64-bit ID, a separate playlist number and a short path under `iPod_Control/Music`. Replacement gets a fresh ID and path. The music database links each track to the master playlist. The player reads tags from the catalog. MP3 V0 is the initial encoding.

**Writes.** The mounted session checks the inventory, marker, space and signatures. Before copying the first track, the driver publishes an empty catalog so the next inventory can recover if the copy is interrupted. On a blank player, AppleDouble files with both the sidecar name and signature may accompany empty music and artwork folders and stay untouched. It verifies new audio before publishing the updated catalog. Inventory matches folded paths but uses the actual spelling on disk and refuses ambiguous names. A removal or replacement retires old audio only after publishing the new index. Color models use two little-endian RGB565 frames in `.ithmb` files and a track link in `ArtworkDB`. Identical frames share offsets. Retagging keeps the audio and persistent ID. Each catalog is limited to 32 MiB. Space checks at write time include the control files. The plan estimates audio only.

**Listening evidence.** The player records counts by track position. `PlayCounterSource` adds each increment to the corresponding catalog baseline and reports the raw rating. The hub imports undated plays for verified managed files. It neither maps stars to loves nor sends those plays to Last.fm. The `ipod_pending` probe note makes a player with pending counts or on-the-go playlists read-only. The driver checks again before writing. The preview never clears these files.

**Limits.** Only small collections on disposable players are appropriate for this preview. Catalogs are republished per change. Thumbnail storage is append-only. A Video holds at most 419 distinct 200-pixel frames under the 32 MiB limit. Failure between publications can leave unindexed files. A missing indexed audio file prevents a new inventory. Apple firmware compatibility requires a physical playback test.

### Rockbox

`crates/ritornel-device-rockbox` recognises a mounted volume that has `.rockbox/rockbox-info.txt`, so one record serves Rockbox's own USB mode and Apple's disk mode. What the USB device says of itself (`Volume::usb`) is kept with the probe and recognises nothing. The probe reads `rockbox-info.txt` and `config.cfg`: `play log: off` is `Logging::Off` and the note `logging_off`, and a database that does not update itself is `database_manual`. A setting that is not written is at its default, so a log that is not mentioned is `Unknown`. `Probe::log_clock` is `LogClock::Utc` for hosted builds (`CPU: hosted` in `rockbox-info.txt`), `LogClock::Local` for hardware targets, and `None` when `rockbox-info.txt` cannot be read. Nothing under `.rockbox/` is ever written. The family plays FLAC and MP3, and starts at 5 MB/s.

`playback.log` is `timestamp:elapsed_ms:total_ms:path` (`log::lines`). A line that starts with `#` is a comment wherever it is. A path's volume, such as `/<HDD0>/`, is stripped, and a plain `/Music/…` is taken too. A last line with no line end is left for the next read. Rockbox keeps it at `.rockbox/playback.log`. PodBox writes `.rockbox/library/user/playback.log`, to which it moves Rockbox's once, unless one is there: then both stay, and it writes only its own. One that grows past 511 KB it closes as `playback_0001.log` and on. All of them are read, the numbered ones by their numbers, and one that is there and is no file that can be read fails the read of the player. Which log a file is, the archive tells by what it holds ([`docs/internals/history.md`](history.md), "Device logs"). The probe shows no clock, since nothing Rockbox leaves on the volume does; plays read from one can still be sent outward once the player's `scrobble_plays` switch is turned on ([`docs/internals/history.md`](history.md), "Device logs").

### Zune

`crates/ritornel-device-zune` implements Microsoft Zune players (`ZuneDriver`, `ZuneSession`) over USB PTP/MTP via `mtp-rs`, without a Tokio runtime (`futures::executor::block_on` drives each synchronous session verb). It recognises `ZUNE_USB_IDS` (`045e:0710` and `045e:063e`), runs the ephemeral MTPZ session handshake using standard 5-line `.mtpz-data` key material (loaded from `RITORNEL_MTPZ_DATA`, the standalone `assets/mtpz-data` file under the default `bundled-mtpz-keys` feature, or `~/.mtpz-data` when built without bundled keys) before reading or writing objects, and exposes USB endpoint listing (`list_mtp_endpoints`) and hotplug watching (`watch_mtp_endpoints`).

- **Identity and inventory.** Tracks are identified by their persistent 128-bit MTP object ID (`ObjectKey::Persistent`, `0xDC41` `PUOID`), never by `ObjectFileName` (which Zune firmware rewrites from track number and title). `inventory` lists MP3 (`0x3009`) objects across primary storage (ignoring `music_root`), invalidates any prior authority before enumeration begins, reads `PUOID`, `ObjectSize`, and `ObjectFileName`, and falls back to `GetObjectInfo` if bulk `ObjectSize` reports zero.
- **Out-of-band metadata and albums.** `Description::metadata_mode` is `MetadataMode::OutOfBand`. `put` verifies authority and storage budget (audio, new album, new artist, and new or changed cover art) before touching USB, streams audio directly from the source reader in fixed-size chunks via `SendObjectPropList` + `SendObject` while checking exact byte length and BLAKE3 digest before sending the final chunk (performing best-effort abort and rollback on mismatch, I/O error, or cancellation; when `delete_first` is set, the replaced object has already been removed before streaming begins, leaving any surviving partial object for the next inventory to settle), verifies readback size, sampled signature, and carried `UseCount`/`Rating` (falling back once to `SetObjectPropValue` if needed and rolling back if usage did not stick), and links the track to a Ritornel-managed `0xBA03` album object inside `put` so committed baselines always carry complete album metadata and `0xDC86` JPEG cover art (retrying transient Zune HD `GeneralError`/`DeviceBusy` responses on `0xDC86` with short bounded backoff while its artwork cache flushes, and re-checking free room against the reserve before recreating any vanished managed album). Managed albums and artists carry a 128-bit `0xDA97` ownership token whose high 64 bits are a non-zero BLAKE3 prefix derived from `Authority::root`; untokened albums (`0`), foreign non-zero GUIDs, and albums from other roots are never indexed or modified. On Zune HD devices advertising `0xB218` (`AbstractArtist`) in `GetDeviceInfo`, tracks and albums link their artist via `0xDAB9` (`ArtistId`) to root-tokened `0xB218` artist objects (matching managed entries by ownership token, reusing untokened or foreign-GUID entries read-only by name without modifying or deleting them, creating a managed `"Unknown Artist"` when none exists so clearing an artist always updates `0xDAB9`, and deferring multi-format unreferenced managed-artist GC to `flush` / `close` across all non-image playback formats). `retag` enforces the same album, artist, and cover space budget before mutating (still allowing zero-growth in-place tag edits when free space is below the reserve, and re-checking space before recreating a vanished album), then updates MP3 properties, album metadata, artist/album links (linking the destination before detaching the old album), and cover art in place without changing `PUOID`, `UseCount`, or `Rating`, with the same post-mutation error discipline as `put`. `remove_marker` inspects every `ritornel-root.json` handle individually and deletes only handles owned by the authorised root and epoch. `clear_partial` is a no-op because Zune MTPZ writes do not use host staging files.
- **Marker and counters.** The root marker is stored as a `0x3000` (`Undefined`) object named `ritornel-root.json` at `parent = 0`, updated atomically by writing and reading back the new handle before deleting older handles (reading selects the highest valid epoch and reports unreadable markers rather than absence; `remove_marker` refuses unreadable or mismatched markers with `NotAuthorized`). `Description::play_source` is `PlaySource::Counters { heart_rating: NonZeroU16::new(ZUNE_RATING_HEART) }` (`8`); `read_usage` returns per-object cumulative `UseCount` (`0xDC91`) and raw `Rating` (`0xDC8A`: `0` unrated, `3` broken heart, `8` heart), falling back to single-property reads if bulk enumeration omits a handle.

### Discs

A `DiscSource` answers which releases have a disc, by its MusicBrainz disc ID. The answer is every such release, as a `DiscRelease`. A source that does not know the disc gives none, and a failure is an `Error`. `close_releases` asks in the same way for the releases that have a disc of about the same table of contents (`Toc`), and its `CloseReleases` says whether they are all the source has. Only a disc ID means that very disc, so the step that asked keeps the two apart. Nothing in the types is a web service's own, so a catalogue on this machine could answer too, with no request.

Each `DiscRelease` has the release's ID and its album's, by which its other pressings are told from other albums, and the titles, version notes, disambiguation, artists and `Pressing` that `ReleaseCredits` has. Its `Medium`s are all its discs in order, each with its tracks and whether it is the disc asked about. See [`docs/internals/identification.md`](identification.md) for what is made of them.

`ritornel-musicbrainz` sends the disc lookup that its `Catalogue` sends, with every page of a long answer, and nothing for each release. `read_disc` reads the reply with no network and no clock, and `reader_version` goes up when it would read the same reply differently. A reply without a field that it reads is a failure, and never a release that says less, and so is one with a release or an album whose ID is no MusicBrainz ID. IDs are read in lower case. For a disc, as for a release, only MusicBrainz's own `Not Found` means that it has none: any other 404 is a failure. For a table of contents it sends the same lookup with `toc` in place of the ID, over media of every format and without CD stubs. MusicBrainz compares track lengths and can report a `release-count` that grows with the offset. `read_close` reads one page. The client advances by the number returned and accepts only distinct releases, the requested offset and a non-decreasing count. A page may be short, but cannot exceed the page size or count, or be empty with more to fetch. A full page of 25 can reach the count even when more releases follow. The client asks again until a shorter page reaches the count. If the last release fills a page, the next page is empty. If the 100-page or 16 MiB limit cuts the lookup short, the complete pages already read are returned with `complete: false`. An oversized first page or a malformed reply is a failure. A table of contents that no CD can have is refused before anything is sent. What `ritornel-domain` reads from the same reply for corrections (`read_disc_reply`) is apart from it.

An `AlbumSource` makes one request per page. `SearchPage` carries the offset, advertised total and raw hit count so the engine can account for entries without a release group. A search tells of each release (`FoundRelease`) its album, title, artists, year, kinds and number of tracks, and no track. `album_releases` gives editions as `DiscRelease`s, none of whose media is a disc that was asked about, and `AlbumReleases::count` says how many there are in all, as one request may not give every one. MusicBrainz's search is a query of the names as phrases, with every character that its query language uses escaped.

## Shipped crates and Cargo features

| Crate or feature | Role |
|---|---|
| `crates/ritornel-source` | `HistorySource`, `Sink`, `Catalogue`, `CreditSource`, `EditionSource`, `DiscSource`, `AlbumSource`, `PictureSource`, and data types (`ImportRecord`, `Batch`, `Span`, `Love`, `TrackText`, `Identifiers`, `Progress`, `Synced`, `Description`, `Priority`, `Question`, `Reply`, `CreditDescription`, `ReleaseCredits`, `Edition`, `DiscRelease`, `CloseReleases`, `Toc`, `Medium`, `ExternalId`, `SubjectLinks`, `SubjectKind`, `PictureKey`, `PictureKind`, `PictureOffer`, `PictureCredit`, `Download`, `Secret`, `Error`). Its `client` feature adds the HTTP client and gate of the web-service plugins, and `fake` a loopback service for their tests. It depends on no other Ritornel crate. |
| `crates/ritornel-device` | `DeviceDriver`, `DeviceSession`, its capabilities (`MountedStorage`, `ObjectDbStorage`, `PlayLogSource`, `PlayCounterSource`), and data types (`Description`, `ObjectKeyKind`, `MetadataMode`, `PlaySource`, `Attachment`, `MtpEndpoint`, `TrackMetadata`, `CarryUsage`, `ObjectUsage`, `Probe`, `Volume`, `Storage`, `Object`, `ObjectKey`, `ObjectPath`, `Signature`, `Expected`, `Authority`, `Put`, `PlayLine`, `RootMarker`, `DeviceError`), and the session every mounted volume shares (`mounted`). No workspace dependency but `ritornel-windows`, on Windows. |
| `crates/ritornel-device-ipod` | Stock click-wheel profiles and binary catalogs, enabled with `portable-sync`. |
| `crates/ritornel-device-rockbox` | Rockbox as a device family: `RockboxDriver`, its probe and its `playback.log`. Enabled with `portable-sync` (included in default and headless hub builds), since a mounted volume needs no system library. |
| `crates/ritornel-device-zune` | Microsoft Zune as an MTPZ device family: `ZuneDriver`, `ZuneSession` (`ObjectDbStorage` and `PlayCounterSource`), bundled MTPZ session handshake, out-of-band `0xBA03` album/cover management, and `UseCount`/`Rating` counter reads on `mtp-rs`. |
| `crates/ritornel-sync` | Registers the families a build drives (`families`: Rockbox, and Zune behind its `mtp` feature), Zune's description for a build without it (`zune_description`), USB MTP discovery (`list_mtp_endpoints`, `watch_mtp_endpoints`, behind `mtp`), and `ritornel-device` re-exported as `device` beside `RockboxDriver`, whose description stands in for an unknown family. The server reaches every family through it. |
| `crates/ritornel-lastfm` | Last.fm plugin built on `scrobl`. Implements `HistorySource` (`LastfmSource`) for chunked, page-checked history import and loved tracks, plus sign-in (`SignIn`, `Account`), Now Playing, and scrobbling (`scrobble` module). Exposes a `fake` feature providing a loopback mock server for integration tests. |
| `crates/ritornel-musicbrainz` | MusicBrainz as a `Catalogue`, a `CreditSource`, a `DiscSource` and an `AlbumSource`, on `reqwest` with rustls running asynchronously on the caller's Tokio runtime: a disc ID lookup (`DISC_INCLUDES`, CD stubs off) and a release's credits (`RELEASE_INCLUDES`) under the User-Agent `Ritornel/<version> ( https://ritornel.app )`, requests at least 1.1 seconds apart unless the server's settings give another pace. Has the Cover Art Archive too, as a `PictureSource` with a client of its own. Exposes a `fake` feature providing a loopback mock server for tests. |
| `crates/ritornel-discogs` | Discogs as a `CreditSource`, `EditionSource` and `PictureSource`, over the shared client, with the listener's own token. Exposes a `fake` feature providing a loopback mock server for tests. `discogs` in `ritornel-server`, `ritornel-discogs/fake` in its test harness, for the credits of editions. |
| `crates/ritornel-itunes` | Apple's search service as a `PictureSource`, over the shared client. Its `fake` feature keeps a test build's requests on loopback. |
| `crates/ritornel-fanarttv` | Fanart.tv as a `PictureSource` of artists, over the shared client. Its `fake` feature does the same. |
| `crates/ritornel-theaudiodb` | TheAudioDB as a `PictureSource` of artists, over the shared client. Its `fake` feature does the same. |
| `crates/ritornel-wikimedia` | Wikidata and Wikimedia Commons as one `PictureSource` of artists and credited people, over the shared client. Its `fake` feature does the same. |
| `ritornel-server` feature `musicbrainz` | Default-on feature (`dep:ritornel-musicbrainz`) that gives the server a catalogue for `curation.lookup`. The hub is built with it. Without it, `curation.lookup` answers `unsupported` with the reason `not_built`. |
| `ritornel-server` feature `lastfm` | Default-on feature (`dep:ritornel-lastfm`) that wires Last.fm sign-in, sync jobs, Now Playing, and scrobbling into `apps/server`. Disabling it removes all Last.fm and `scrobl` code from the binary. |
| `ritornel-server` feature `itunes` | Default-on feature (`dep:ritornel-itunes`) that adds iTunes to the sources of covers. The hub is built with it. |
| `ritornel-server` feature `artist-pictures` | Default-on feature that adds portraits and headers of artists: `ritornel-fanarttv`, `ritornel-theaudiodb`, `ritornel-wikimedia` and the face detector, `ritornel-crop`. It turns on `musicbrainz`, which has the links. The hub is built with it. Without it nobody is asked for a picture of an artist, Discogs included. |
| `ritornel-server` feature `mtp` | Default-on feature (`portable-sync`, `ritornel-sync/mtp`) that wires USB MTP discovery (`SystemMtp`), hotplug watching, and `ZuneDriver` into `apps/server`. Disabling it removes all `ritornel-device-zune` and `mtp-rs` code from the binary. |

`Lastfm` inside `ritornel-lastfm`, `MusicBrainz` and `CoverArtArchive` inside `ritornel-musicbrainz`, `Discogs` inside `ritornel-discogs`, `ITunes` inside `ritornel-itunes`, `FanartTv` inside `ritornel-fanarttv`, `TheAudioDb` inside `ritornel-theaudiodb` and `Wikimedia` inside `ritornel-wikimedia` drive their async HTTP clients directly on the caller's Tokio runtime, with no nested runtimes or plugin-owned threads. `Lastfm` syncs only when invoked; scheduling and job lifecycle live in `apps/server`.

Alongside `lastfm`, `mtp`, `musicbrainz`, `discogs`, `itunes`, and `artist-pictures`, `ritornel-server` gates `audio-output`, `media-session`, `portable-sync`, `extra-image-formats`, and `upnp` as default features so a headless hub (`--no-default-features --features artist-pictures,musicbrainz,discogs,itunes,portable-sync,extra-image-formats`) builds with no audio, D-Bus, USB MTP, UPnP/mDNS, or Last.fm dependencies (adding `upnp` restores external network renderers without any system library). `ritornel-source` is always built in, since the server holds a catalogue as a `Catalogue` whether or not one is compiled.

## Decisions

- **Compiled-in crates over dynamic libraries or sidecars.** Rust has no stable ABI; dynamically loaded native libraries are unsound across compiler versions, break Tokio thread-local state across library boundaries, and conflict with notarized macOS and mobile signing rules. Separate plugin processes add per-OS binary distribution, IPC versioning, and signing overhead. Compiled-in crates behind traits keep builds portable and simple across macOS, Linux, and Windows.
- **Core never depends on plugins.** Keeping dependencies pointed strictly from plugins and the engine toward `ritornel-source` guarantees optional features can be compiled out cleanly and prevents external service types from leaking into `ritornel-domain` or `ritornel-engine`.
- **Verbatim plus parsed payloads through `Sink`.** Storing each plugin's raw payload alongside extracted fields decouples library durability and rebuilds from plugin code. Records from one plugin stay isolated under its own `history_endpoint` and `source`.
- **Evidence kind over provider name.** A credit source declares what its credits are evidence of, so how they are weighed never depends on which service they came from.
- **An incomplete reply is a failure.** `read_release` requires the fields its request asks for, the target of each relationship it reads, and as many tracks as each disc says it has. A cut-down reply would otherwise read as a release that credits nobody.
- **Clients on the contract are not plugins.** `ritornelctl`, the desktop app, and any future external script or adapter communicate over the wire contract rather than linking into the server. A future integration that cannot be written in Rust or must run out-of-process can connect as an ordinary contract client without adding a separate plugin host.
- **Accepted trade-offs.** Compiled-in plugins share the server's address space (a panic or fatal failure in a plugin can affect the server process) and adding a new plugin requires rebuilding `ritornel-server`.
- **Needs are worked out and not queued.** A stored queue would have to be kept in step with each change of a match, a setting or a file, and could be wrong after a restore. What was asked and failed is all that cannot be worked out again.

## Later

- `Question::kind` and `includes` leave room for questions other than a disc ID, such as a search by name, on the same trait.
- `scripts/check-deps.py` already enforces the one-way isolation pattern for optional crates and `--no-default-features` hub builds so future optional features follow the same boundary.

## Known limits

- A failure that a restart remembers holds its need back for the rest of its hour, also where the listener restarted the server because the network is back.
- An incorrect provider deadline holds requests back for up to 24 hours, also across a restart. There is no operator reset for provider deadlines.
- The shared client decompresses a reply on the async worker that asked, once all of it is in. The two limits on the reply's size, as it is sent and decompressed, bound how long that takes.
- iTunes is asked of its store in the United States alone.
- Where iTunes has a single with an album's title and not the album, a search by names takes the cover of the single.
- Discogs has no name for a picture but its address, which it signs. An address that it signs anew reads as another picture.
- A JPEG that ends early decodes, with the rest of it grey. One that was cut off on the way is a failure all the same where the reply said how long it is.
- MusicBrainz relationships between a release group and an artist are not read as credits.
- `read_release` rejects a release with more than 500 recordings, with a message of its own, because MusicBrainz omits their relationships. The release itself may well have credits.
- A credit on the name of a Discogs work with parts is on that line alone, and not on its parts.
- A credit whose Discogs tracks cannot be read has no tracks, and its text is not kept.
