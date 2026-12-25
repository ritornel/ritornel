# Plugins

Optional integrations in Ritornel are compiled-in Rust crates behind narrow traits, toggled by Cargo features on `ritornel-server`. The core server owns the library, identity resolution, listening history, audio playback, and the wire contract (`ARCHITECTURE.md`); plugins extend that core without forcing every build to carry every dependency.

This guide covers the plugin crate boundaries (`crates/ritornel-source`, `crates/ritornel-device`), the shipped Last.fm and MusicBrainz plugins (`crates/ritornel-lastfm`, `crates/ritornel-musicbrainz`), the Discogs plugin that nothing uses yet (`crates/ritornel-discogs`), the Rockbox and Zune device families (`crates/ritornel-device-rockbox`, `crates/ritornel-device-zune`), and how Cargo features keep the headless hub minimal. See [`docs/internals/server.md`](server.md) for server lifecycle and [`docs/internals/platforms.md`](platforms.md) for headless Linux builds.

## Plugin model

A plugin is a Rust crate compiled into `ritornel-server` behind an optional Cargo feature. Core crates (`ritornel-contract`, `ritornel-domain`, `ritornel-engine`) never depend on any plugin crate, and a plugin crate depends on no workspace crate except `ritornel-source`. `apps/server` is the only crate that wires enabled plugins into the running server.

```text
ritornel-source ◄── ritornel-engine
ritornel-source ◄── ritornel-lastfm ◄── ritornel-server (feature = "lastfm")
ritornel-source ◄── ritornel-musicbrainz ◄── ritornel-server (feature = "musicbrainz")
ritornel-source ◄── ritornel-discogs
```

This boundary is checked in CI by `scripts/check-deps.py`:

- `ritornel-source` depends on no other workspace crate, and `ritornel-device` on none but `ritornel-windows`, whose calls it reads a mounted volume with on Windows.
- `ritornel-device-rockbox` and `ritornel-device-zune` depend only on `ritornel-device` among the core's crates (plus `ritornel-windows` transitively on Windows) and never link `rusqlite`, and `ritornel-engine` never depends on either.
- `ritornel-sync` depends only on `ritornel-device` and the families among workspace crates, `ritornel-engine` never depends on it, and `ritornel-server` depends on none of `ritornel-device`, `ritornel-device-rockbox`, or `ritornel-device-zune` directly.
- `ritornel-lastfm` depends only on `ritornel-source` among workspace crates and never links `rusqlite`.
- `ritornel-engine` never depends on `ritornel-lastfm` or `scrobl`.
- `ritornel-musicbrainz` depends only on `ritornel-source` among workspace crates and never links `rusqlite`, and `ritornel-engine` never depends on it or on `reqwest`.
- `ritornel-discogs` depends only on `ritornel-source` among workspace crates and never links `rusqlite`, and `ritornel-engine` never depends on it.
- `ritornel-server --no-default-features --features musicbrainz,portable-sync,extra-image-formats`, the headless hub, links none of `ritornel-lastfm`, `scrobl`, `ritornel-device-zune`, `mtp-rs`, `mdns-sd`, `souvlaki`, `zbus`, `cpal`, `alsa`, or `alsa-sys`.

## Traits and storage boundary

`crates/ritornel-source` defines the traits and wire-independent data types shared between the core engine and plugins. Four plugin traits exist today:

- **`HistorySource`** (`sync<'a>(&'a self, sink: &'a mut dyn Sink, full: bool) -> BoxFuture<'a, Result<Synced, Error>>`) — Reads plays and loved tracks from an external source and delivers them in batches to the core.
- **`Catalogue`** (`description() -> &'static Description`, `disc(disc_id) -> Question`, `ask<'a>(&'a self, question: &'a Question, priority: Priority) -> BoxFuture<'a, Result<Reply, Error>>`) — Its `Description` gives the stable key its replies are stored under, its display name, and the pace and concurrency it keeps to. `ask` asks a catalogue one question and returns its `Reply`: the HTTP status (200, or 404 for a thing it does not know) and the JSON body (verbatim for a single-page reply, or with paged `releases` merged). `Priority` says whether a listener waits for the answer (`Interactive`) or nobody does (`Background`), and the catalogue sends the first kind first. It only fetches: the core keeps the reply and reads it itself (see [`docs/internals/corrections.md`](corrections.md), "MusicBrainz lookups").
- **`CreditSource`** (`description() -> &'static Description`, `credit_description() -> &'static CreditDescription`, `takes(&self, release: &ExternalId) -> bool`, `release_credits<'a>(&'a self, release: &'a ExternalId, priority: Priority) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>>`) — Says who made one release. It stands apart from `Catalogue`, and a plugin implements either or both. See "Credits" below.
- **`DiscSource`** (`description() -> &'static Description`, `reader_version() -> u32`, `disc_releases<'a>(&'a self, disc_id: &'a str, priority: Priority) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>>`) — Says which releases have a CD, to identify an album by. See "Discs" below.
- **`Sink`** — The handle the core passes into `HistorySource::sync`. It reads the source's last stored cursor (`cursor`), commits a `Batch` of `ImportRecord` values together with a `Span` and new opaque `cursor` in a single transaction (`commit`), reconciles the current `Love` list (`loves`), reports `Progress`, and exposes cancellation (`stopping`).

Plugins do no database storage of their own. A history source parses its external format and passes both the verbatim raw payload (`ImportRecord::payload_json`) and the parsed facts (`external_key`, `played_at_ms`, `TrackText`, `Identifiers`) into `Sink`. The core stores the facts as the observation's record and the raw payload beside it, compressed, in `library.db` under the plugin's `history_endpoint` and `source`. Because both live in `library.db`, history derivation and identity rebuilds never require the plugin to be present or reachable. A catalogue hands each complete JSON reply over without interpreting its fields, and the core keeps and reads it. A credit source and a disc source read their service's replies themselves, because the format is the service's own.

Errors returned across the trait (`ritornel_source::Error`) carry an `ErrorKind` (`Source` or `Sink`) and a single-line log-safe message that never contains credentials. One from a busy service (`Error::busy`) also carries how long it is until the service can be asked again (`retry_after`). A client sends a refused request again a few times by itself (see "The shared client"). After that, whoever asked decides when to ask again.

### The shared client

The `client` feature of `ritornel-source` holds what the clients of web services do alike, so MusicBrainz and Discogs use one implementation. Without the feature the crate has no dependencies. `ritornel-history` and `ritornel-engine` never ask for it, but Cargo builds one `ritornel-source` for all of a server, so in a build with `musicbrainz` they link the one that has it.

- **One limiter for each `Client`.** It keeps to the pace and concurrency in the `Description`, and gives a listener's request its turn before a background one. A `Lookup` of several pages keeps its place in the queue.
- **A service that refuses is left alone.** A 429 or 503 holds every request back for as long as the reply advises: `Retry-After`, or else MusicBrainz's `X-RateLimit-Reset-In` or `X-RateLimit-Reset`. A header that gives a wait of 0 is passed over, so a `Retry-After` of 0 beside a positive `X-RateLimit-Reset-In` means the latter. Without a positive wait in any of them, the rest grows with each refusal in a row by the `backoff` in the `Description`: 2, 4, 8, 16 and 30 seconds for MusicBrainz, and 15, 30 and 60 for Discogs. A refusal with advice counts as one of the row, and an answer ends the row. A rest is never over 300 seconds (`LONGEST_REST`), never shortens one in force, and is up to half a second longer by chance. A reply that says no requests remain (`X-RateLimit-Remaining`, `X-Discogs-Ratelimit-Remaining`) starts a rest too, as soon as its headers are in and whatever becomes of its body.
- **A refused request is sent again, in its turn.** It keeps its priority and goes behind those of the same priority that wait already. It is sent 5 times at most. A listener's never starts later than 20 seconds after it was asked for, whether it was refused, waits for its first turn or is behind a slow request, and it gives up sooner once it is clear that it could not. A 500, 502 or 504, or no reply in 30 seconds, is tried twice, after the same rest as a refusal: what a 500, 502 or 504 advises, or else one that grows. Any other failure is final at once. So one refusal of a later page does not lose the pages before it.
- **An error says what was refused.** It has the status and, where MusicBrainz names the limit that was reached, whose it was, in the client's own words. Nothing from the reply is repeated.
- **Every request goes to one host.** Redirects are not followed. A credential goes in the `Authorization` header, is marked sensitive, and appears in no error or `Debug`.
- **A reply is JSON of a limited size,** with status 200 or 404. It may be sent compressed with gzip (`x-gzip` is the same), and the limit is both on what is sent and on what all of it decompresses to. Anything else is a failure, a reply in another encoding or in more than one included.

Its `fake` feature adds the loopback service that the plugins' tests ask.

Traits in `ritornel-source` are treated as unstable until at least two plugins have used them. Two implement `CreditSource`, and only the developer's `identify` command calls it yet. `ritornel-device` now serves both mounted-volume families and USB MTP families.

### Credits

A `CreditSource` gives a `Description`, as a catalogue does, and a `CreditDescription`:

- **`evidence`:** what its credits are evidence of. `Evidence::Editions` is what editions print, and `Evidence::Recordings` is who made the recordings.
- **`resolves`:** the identifier schemes it can be asked by, with the file tags that carry them.
- **`supplies`:** the schemes of the links it returns.
- **`reader_version`:** the version of how it reads its service's replies. It goes up when the same reply would read differently.

`takes` says whether it can be asked by an identifier: in a scheme that it resolves, and in that scheme's form. `release_credits` has three outcomes:

| Outcome | Value |
|---|---|
| Found | `Ok(Some(ReleaseCredits))` |
| The service has no such release | `Ok(None)` |
| Failure: unreachable, busy, refused or unreadable | `Err(Error)`, with `retry_after` where the service gave it |

`ReleaseCredits` holds what the source says about one release: the edition it is from, its title, its album's title where that is another, notes about which version it is, the artists it is credited to, the artists its album is credited to, its `Pressing` (formats, country and year, in the source's own words), its tracks in order, its credits, its links to other services, and `Details` that nothing reads yet: its barcode, and the format of each of its media in order, `None` for one whose format the source does not state, and its pictures (address, size and whether it is the main one), labels, genres and styles. A source fills in what its reply has: MusicBrainz the barcode and the media, and Discogs the rest and each line of its formats. Each `Track` has a title, a length where known, whether it is an ordinary, hidden pregap or data track or only a heading, and its recording where the source tells recordings apart. Each `Credit` has:

- **A contributor:** the printed name, their own name at the source where that is another, and any `ExternalId`s, which are open `(scheme, value)` pairs such as `musicbrainz:artist`. Two contributors with one name are told apart by them. `placeholder` marks one that the source has for nobody in particular, such as "Traditional". Each reader has a list of its service's (`PLACEHOLDERS`).
- **A class:** an open word to group by. The `class` module holds the shared ones. Another word is valid, and a source uses `other` where it has no class for a role.
- **A role:** the source's own name for what they did, and its qualifiers in the order given. A qualifier has a name, its spelling in this credit where that differs, and any free text given with it. Nothing is put together for display.
- **A scope:** the whole album, or places in the track list. A credit for tracks that cannot be made out has no places, and is never on the whole album.

A source that can list an album's editions gives an `EditionSource` from `editions`, which is `None` by default. `editions_of` takes an album's ID in its `album_scheme` and returns each `Edition`, with its ID and `Pressing`.

Only the developer's `identify` command calls a credit source yet.

#### MusicBrainz

`ritornel-musicbrainz` implements `CreditSource` over the client and the limiter that its `Catalogue` uses, so stopping either stops both. It asks for a release by its MusicBrainz ID in one request (`RELEASE_INCLUDES`), and `read_release` reads the reply with no network and no clock.

- **Credits:** each relationship to an artist on the release, its tracks' recordings or the works they perform is one credit. Those on a recording or a work are on the tracks that hold it. `class_of` maps relationship types to classes, and a type it does not know is kept as `other`. The attribute `executive` makes any credit `business`.
- **Role:** the relationship type, qualified by its attributes.
- **Links:** the Discogs releases and masters linked from the release or its release group, read only from Discogs addresses with an ID that Discogs could be asked by.
- **Album artists and album title:** those of the release group.
- **Version notes:** the group's secondary types, such as `Live`, and the release's disambiguation.

#### Discogs

Discogs answers no request without a credential. `Token::find` takes the listener's personal access token from `RITORNEL_DISCOGS_TOKEN`, or from the file `discogs.token` in the data directory. On Unix the file is refused if its mode gives anybody but its owner any access. On Windows its access rules are not checked: it is as private as the data directory. The default one, in `%LOCALAPPDATA%`, is private to the user. A custom `--data-dir` keeps whatever access it was given, so a token belongs there only if that folder is private. The file must be a regular one, of 1,024 bytes at most. A `Discogs` is made from a `Token`, so without one there is no source to ask, and `NoToken` says why.

Every request goes through one limiter, 1.1 seconds apart, which stays within the 60 a minute that Discogs allows one credential.

- **A release** is one request. `read_release` reads its credits as evidence of an edition.
- **The editions of a master** are read across pages of 100. The first page says how many pages and editions there are. A later page that says otherwise, an edition listed twice, a page of another size, or a total that does not add up is a failure, and so is a list of more than 100 pages. A list in which one edition took the place of another between two requests is not noticed when the total stays the same and none is listed twice.
- **Lines:** the track list includes headings and the names of works with parts, marked `TrackKind::Heading`. Discogs says what each line is (`type_`): a `track`, a `heading`, or an `index`, which names a work and whose parts are lines of their own.
- **Scope:** a credit with tracks is on the lines they name: a track (`A1`, `2-3`), a side (`A`, which is every line at an `A` followed by a digit or a hyphen, such as `A1` or `A-I`), a line (`#3`), a range (`A1 to A4`) or a list of these, with commas or the word `and` between them. A hyphen makes a range only between the positions of two lines, since `1-3` may be a track. A range that ends at a position of several lines cannot be read. A track names its parts (`14` is `14a` and `14b`). A track's own credits are on its line. A credit without tracks is on the whole album.
- **Roles:** the text is split at commas outside brackets, and what the brackets say qualifies the role, so `Guitar [Lead]` is `Guitar` qualified by `Lead`. `KINDS` and `PATTERNS` in `roles.rs` give each role its class. A role that no pattern matches is a `player`.
- **Names** are as printed on the release, without the number Discogs tells artists of one name apart by. An artist with no page there has no ID.
- **Album artists** are the release's own. The reply has no album title or version note.

## Devices

`crates/ritornel-device` defines what a device family implements and the transport-independent types it shares with the engine, as `ritornel-source` does for a source. Three families implement it: the folder, built into the engine (`sync::FolderDriver`), Rockbox (`crates/ritornel-device-rockbox`), and Microsoft Zune (`crates/ritornel-device-zune`).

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

### Rockbox

`crates/ritornel-device-rockbox` recognises a mounted volume that has `.rockbox/rockbox-info.txt`, so one record serves Rockbox's own USB mode and Apple's disk mode. What the USB device says of itself (`Volume::usb`) is kept with the probe and recognises nothing. The probe reads `rockbox-info.txt` and `config.cfg`: `play log: off` is `Logging::Off` and the note `logging_off`, and a database that does not update itself is `database_manual`. A setting that is not written is at its default, so a log that is not mentioned is `Unknown`. `Probe::log_clock` is `LogClock::Utc` for hosted builds (`CPU: hosted` in `rockbox-info.txt`), `LogClock::Local` for hardware targets, and `None` when `rockbox-info.txt` cannot be read. Nothing under `.rockbox/` is ever written. The family plays FLAC and MP3, and starts at 5 MB/s.

`playback.log` is `timestamp:elapsed_ms:total_ms:path` (`log::lines`). A line that starts with `#` is a comment wherever it is. A path's volume, such as `/<HDD0>/`, is stripped, and a plain `/Music/…` is taken too. A last line with no line end is left for the next read. Rockbox keeps it at `.rockbox/playback.log`. PodBox writes `.rockbox/library/user/playback.log`, to which it moves Rockbox's once, unless one is there: then both stay, and it writes only its own. One that grows past 511 KB it closes as `playback_0001.log` and on. All of them are read, the numbered ones by their numbers, and one that is there and is no file that can be read fails the read of the player. Which log a file is, the archive tells by what it holds ([`docs/internals/history.md`](history.md), "Device logs"). The probe shows no clock, since nothing Rockbox leaves on the volume does; plays read from one can still be sent outward once the player's `scrobble_plays` switch is turned on ([`docs/internals/history.md`](history.md), "Device logs").

### Zune

`crates/ritornel-device-zune` implements Microsoft Zune players (`ZuneDriver`, `ZuneSession`) over USB PTP/MTP via `mtp-rs`, without a Tokio runtime (`futures::executor::block_on` drives each synchronous session verb). It recognises `ZUNE_USB_IDS` (`045e:0710` and `045e:063e`), runs the ephemeral MTPZ session handshake using standard 5-line `.mtpz-data` key material (loaded from `RITORNEL_MTPZ_DATA`, the standalone `assets/mtpz-data` file under the default `bundled-mtpz-keys` feature, or `~/.mtpz-data` when built without bundled keys) before reading or writing objects, and exposes USB endpoint listing (`list_mtp_endpoints`) and hotplug watching (`watch_mtp_endpoints`).

- **Identity and inventory.** Tracks are identified by their persistent 128-bit MTP object ID (`ObjectKey::Persistent`, `0xDC41` `PUOID`), never by `ObjectFileName` (which Zune firmware rewrites from track number and title). `inventory` lists MP3 (`0x3009`) objects across primary storage (ignoring `music_root`), invalidates any prior authority before enumeration begins, reads `PUOID`, `ObjectSize`, and `ObjectFileName`, and falls back to `GetObjectInfo` if bulk `ObjectSize` reports zero.
- **Out-of-band metadata and albums.** `Description::metadata_mode` is `MetadataMode::OutOfBand`. `put` verifies authority and storage budget (audio, new album, new artist, and new or changed cover art) before touching USB, streams audio directly from the source reader in fixed-size chunks via `SendObjectPropList` + `SendObject` while checking exact byte length and BLAKE3 digest before sending the final chunk (performing best-effort abort and rollback on mismatch, I/O error, or cancellation; when `delete_first` is set, the replaced object has already been removed before streaming begins, leaving any surviving partial object for the next inventory to settle), verifies readback size, sampled signature, and carried `UseCount`/`Rating` (falling back once to `SetObjectPropValue` if needed and rolling back if usage did not stick), and links the track to a Ritornel-managed `0xBA03` album object inside `put` so committed baselines always carry complete album metadata and `0xDC86` JPEG cover art (retrying transient Zune HD `GeneralError`/`DeviceBusy` responses on `0xDC86` with short bounded backoff while its artwork cache flushes, and re-checking free room against the reserve before recreating any vanished managed album). Managed albums and artists carry a 128-bit `0xDA97` ownership token whose high 64 bits are a non-zero BLAKE3 prefix derived from `Authority::root`; untokened albums (`0`), foreign non-zero GUIDs, and albums from other roots are never indexed or modified. On Zune HD devices advertising `0xB218` (`AbstractArtist`) in `GetDeviceInfo`, tracks and albums link their artist via `0xDAB9` (`ArtistId`) to root-tokened `0xB218` artist objects (matching managed entries by ownership token, reusing untokened or foreign-GUID entries read-only by name without modifying or deleting them, creating a managed `"Unknown Artist"` when none exists so clearing an artist always updates `0xDAB9`, and deferring multi-format unreferenced managed-artist GC to `flush` / `close` across all non-image playback formats). `retag` enforces the same album, artist, and cover space budget before mutating (still allowing zero-growth in-place tag edits when free space is below the reserve, and re-checking space before recreating a vanished album), then updates MP3 properties, album metadata, artist/album links (linking the destination before detaching the old album), and cover art in place without changing `PUOID`, `UseCount`, or `Rating`, with the same post-mutation error discipline as `put`. `remove_marker` inspects every `ritornel-root.json` handle individually and deletes only handles owned by the authorised root and epoch. `clear_partial` is a no-op because Zune MTPZ writes do not use host staging files.
- **Marker and counters.** The root marker is stored as a `0x3000` (`Undefined`) object named `ritornel-root.json` at `parent = 0`, updated atomically by writing and reading back the new handle before deleting older handles (reading selects the highest valid epoch and reports unreadable markers rather than absence; `remove_marker` refuses unreadable or mismatched markers with `NotAuthorized`). `Description::play_source` is `PlaySource::Counters { heart_rating: NonZeroU16::new(ZUNE_RATING_HEART) }` (`8`); `read_usage` returns per-object cumulative `UseCount` (`0xDC91`) and raw `Rating` (`0xDC8A`: `0` unrated, `3` broken heart, `8` heart), falling back to single-property reads if bulk enumeration omits a handle.

### Discs

A `DiscSource` answers which releases have a disc, by its MusicBrainz disc ID. The answer is every such release, as a `DiscRelease`. A source that does not know the disc gives none, and a failure is an `Error`. Nothing in the types is a web service's own, so a catalogue on this machine could answer too, with no request.

Each `DiscRelease` has the release's ID and its album's, by which its other pressings are told from other albums, and the titles, version notes, artists and `Pressing` that `ReleaseCredits` has. Its `Medium`s are all its discs in order, each with its tracks and whether it is the disc asked about. See [`docs/internals/identification.md`](identification.md) for what is made of them.

`ritornel-musicbrainz` sends the disc lookup that its `Catalogue` sends, with every page of a long answer, and nothing for each release. `read_disc` reads the reply with no network and no clock, and `reader_version` goes up when it would read the same reply differently. A reply without a field that it reads is a failure, and never a release that says less, and so is one with a release or an album whose ID is no MusicBrainz ID. IDs are read in lower case. For a disc, as for a release, only MusicBrainz's own `Not Found` means that it has none: any other 404 is a failure. What `ritornel-domain` reads from the same reply for corrections (`read_disc_reply`) is apart from it. Only the developer's `identify` command asks a disc source yet.

## Shipped crates and Cargo features

| Crate or feature | Role |
|---|---|
| `crates/ritornel-source` | `HistorySource`, `Sink`, `Catalogue`, `CreditSource`, `EditionSource`, `DiscSource`, and data types (`ImportRecord`, `Batch`, `Span`, `Love`, `TrackText`, `Identifiers`, `Progress`, `Synced`, `Description`, `Priority`, `Question`, `Reply`, `CreditDescription`, `ReleaseCredits`, `Edition`, `DiscRelease`, `Medium`, `ExternalId`, `Error`). Its `client` feature adds the HTTP client and limiter of the web-service plugins, and `fake` a loopback service for their tests. Zero workspace dependencies. |
| `crates/ritornel-device` | `DeviceDriver`, `DeviceSession`, its capabilities (`MountedStorage`, `ObjectDbStorage`, `PlayLogSource`, `PlayCounterSource`), and data types (`Description`, `ObjectKeyKind`, `MetadataMode`, `PlaySource`, `Attachment`, `MtpEndpoint`, `TrackMetadata`, `CarryUsage`, `ObjectUsage`, `Probe`, `Volume`, `Storage`, `Object`, `ObjectKey`, `ObjectPath`, `Signature`, `Expected`, `Authority`, `Put`, `PlayLine`, `RootMarker`, `DeviceError`), and the session every mounted volume shares (`mounted`). No workspace dependency but `ritornel-windows`, on Windows. |
| `crates/ritornel-device-rockbox` | Rockbox as a device family: `RockboxDriver`, its probe and its `playback.log`. Enabled with `portable-sync` (included in default and headless hub builds), since a mounted volume needs no system library. |
| `crates/ritornel-device-zune` | Microsoft Zune as an MTPZ device family: `ZuneDriver`, `ZuneSession` (`ObjectDbStorage` and `PlayCounterSource`), bundled MTPZ session handshake, out-of-band `0xBA03` album/cover management, and `UseCount`/`Rating` counter reads on `mtp-rs`. |
| `crates/ritornel-sync` | Registers the families a build drives (`families`: Rockbox, and Zune behind its `mtp` feature), Zune's description for a build without it (`zune_description`), USB MTP discovery (`list_mtp_endpoints`, `watch_mtp_endpoints`, behind `mtp`), and `ritornel-device` re-exported as `device` beside `RockboxDriver`, whose description stands in for an unknown family. The server reaches every family through it. |
| `crates/ritornel-lastfm` | Last.fm plugin built on `scrobl`. Implements `HistorySource` (`LastfmSource`) for chunked, page-checked history import and loved tracks, plus sign-in (`SignIn`, `Account`), Now Playing, and scrobbling (`scrobble` module). Exposes a `fake` feature providing a loopback mock server for integration tests. |
| `crates/ritornel-musicbrainz` | MusicBrainz as a `Catalogue`, a `CreditSource` and a `DiscSource`, on `reqwest` with rustls running asynchronously on the caller's Tokio runtime: a disc ID lookup (`DISC_INCLUDES`, CD stubs off) and a release's credits (`RELEASE_INCLUDES`) under the User-Agent `Ritornel/<version> ( https://ritornel.app )`, requests at least 1.1 seconds apart. Exposes a `fake` feature providing a loopback mock server for tests. |
| `crates/ritornel-discogs` | Discogs as a `CreditSource` and `EditionSource`, over the shared client, with the listener's own token. Exposes a `fake` feature providing a loopback mock server for tests. No feature of `ritornel-server` includes it yet. |
| `ritornel-server` feature `musicbrainz` | Default-on feature (`dep:ritornel-musicbrainz`) that gives the server a catalogue for `curation.lookup`. The hub is built with it. Without it, `curation.lookup` answers `unsupported` with the reason `not_built`. |
| `ritornel-server` feature `lastfm` | Default-on feature (`dep:ritornel-lastfm`) that wires Last.fm sign-in, sync jobs, Now Playing, and scrobbling into `apps/server`. Disabling it removes all Last.fm and `scrobl` code from the binary. |
| `ritornel-server` feature `mtp` | Default-on feature (`portable-sync`, `ritornel-sync/mtp`) that wires USB MTP discovery (`SystemMtp`), hotplug watching, and `ZuneDriver` into `apps/server`. Disabling it removes all `ritornel-device-zune` and `mtp-rs` code from the binary. |

`Lastfm` inside `ritornel-lastfm`, `MusicBrainz` inside `ritornel-musicbrainz` and `Discogs` inside `ritornel-discogs` drive their async HTTP clients directly on the caller's Tokio runtime, with no nested runtimes or plugin-owned threads. `Lastfm` syncs only when invoked; scheduling and job lifecycle live in `apps/server`.

Alongside `lastfm`, `mtp`, and `musicbrainz`, `ritornel-server` gates `audio-output`, `media-session`, `portable-sync`, `extra-image-formats`, and `upnp` as default features so a headless hub (`--no-default-features --features musicbrainz,portable-sync,extra-image-formats`) builds with no audio, D-Bus, USB MTP, UPnP/mDNS, or Last.fm dependencies (adding `upnp` restores external network renderers without any system library). `ritornel-source` is always built in, since the server holds a catalogue as a `Catalogue` whether or not one is compiled.

## Decisions

- **Compiled-in crates over dynamic libraries or sidecars.** Rust has no stable ABI; dynamically loaded native libraries are unsound across compiler versions, break Tokio thread-local state across library boundaries, and conflict with notarized macOS and mobile signing rules. Separate plugin processes add per-OS binary distribution, IPC versioning, and signing overhead. Compiled-in crates behind traits keep builds portable and simple across macOS, Linux, and Windows.
- **Core never depends on plugins.** Keeping dependencies pointed strictly from plugins and the engine toward `ritornel-source` guarantees optional features can be compiled out cleanly and prevents external service types from leaking into `ritornel-domain` or `ritornel-engine`.
- **Verbatim plus parsed payloads through `Sink`.** Storing each plugin's raw payload alongside extracted fields decouples library durability and rebuilds from plugin code. Records from one plugin stay isolated under its own `history_endpoint` and `source`.
- **Evidence kind over provider name.** A credit source declares what its credits are evidence of, so how they are weighed never depends on which service they came from.
- **An incomplete reply is a failure.** `read_release` requires the fields its request asks for, the target of each relationship it reads, and as many tracks as each disc says it has. A cut-down reply would otherwise read as a release that credits nobody.
- **Clients on the contract are not plugins.** `ritornelctl`, the desktop app, and any future external script or adapter communicate over the wire contract rather than linking into the server. A future integration that cannot be written in Rust or must run out-of-process can connect as an ordinary contract client without adding a separate plugin host.
- **Accepted trade-offs.** Compiled-in plugins share the server's address space (a panic or fatal failure in a plugin can affect the server process) and adding a new plugin requires rebuilding `ritornel-server`.

## Later

- `Question::kind` and `includes` leave room for questions other than a disc ID, such as a search by name, on the same trait.
- `scripts/check-deps.py` already enforces the one-way isolation pattern for optional crates and `--no-default-features` hub builds so future optional features follow the same boundary.

## Known limits

- The shared client decompresses a reply on the async worker that asked, once all of it is in. The two limits on the reply's size, as it is sent and decompressed, bound how long that takes.
- MusicBrainz relationships between a release group and an artist are not read as credits.
- `read_release` rejects a release with more than 500 recordings, with a message of its own, because MusicBrainz omits their relationships. The release itself may well have credits.
- A credit on the name of a Discogs work with parts is on that line alone, and not on its parts.
- A credit whose Discogs tracks cannot be read has no tracks, and its text is not kept.
