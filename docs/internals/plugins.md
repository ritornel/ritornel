# Plugins

Optional integrations in Ritornel are compiled-in Rust crates behind narrow traits, toggled by Cargo features on `ritornel-server`. The core server owns the library, identity resolution, listening history, audio playback, and the wire contract (`ARCHITECTURE.md`); plugins extend that core without forcing every build to carry every dependency.

This guide covers the plugin crate boundaries (`crates/ritornel-source`, `crates/ritornel-device`), the shipped Last.fm and MusicBrainz plugins (`crates/ritornel-lastfm`, `crates/ritornel-musicbrainz`), the Rockbox device family (`crates/ritornel-device-rockbox`), and how Cargo features keep the headless hub minimal. See [`docs/internals/server.md`](server.md) for server lifecycle and [`docs/internals/platforms.md`](platforms.md) for headless Linux builds.

## Plugin model

A plugin is a Rust crate compiled into `ritornel-server` behind an optional Cargo feature. Core crates (`ritornel-contract`, `ritornel-domain`, `ritornel-engine`) never depend on any plugin crate, and a plugin crate depends on no workspace crate except `ritornel-source`. `apps/server` is the only crate that wires enabled plugins into the running server.

```text
ritornel-source ◄── ritornel-engine
ritornel-source ◄── ritornel-lastfm ◄── ritornel-server (feature = "lastfm")
ritornel-source ◄── ritornel-musicbrainz ◄── ritornel-server (feature = "musicbrainz")
```

This boundary is checked in CI by `scripts/check-deps.py`:

- `ritornel-source` depends on no other workspace crate, and `ritornel-device` on none but `ritornel-windows`, whose calls it reads a mounted volume with on Windows.
- `ritornel-device-rockbox` depends only on `ritornel-device` among the core's crates and never links `rusqlite`, and `ritornel-engine` never depends on it.
- `ritornel-lastfm` depends only on `ritornel-source` among workspace crates and never links `rusqlite`.
- `ritornel-engine` never depends on `ritornel-lastfm` or `scrobl`.
- `ritornel-musicbrainz` depends only on `ritornel-source` among workspace crates and never links `rusqlite`, and `ritornel-engine` never depends on it or on `reqwest`.
- `ritornel-server --no-default-features --features musicbrainz,portable-sync,extra-image-formats`, the hub, links none of `ritornel-lastfm`, `scrobl`, `souvlaki`, `zbus`, `cpal`, `alsa`, or `alsa-sys`.

## Traits and storage boundary

`crates/ritornel-source` defines the traits and wire-independent data types shared between the core engine and plugins. Two plugin traits exist today:

- **`HistorySource`** (`sync(&self, sink: &mut dyn Sink, full: bool) -> Result<Synced, Error>`) — Reads plays and loved tracks from an external source and delivers them in batches to the core.
- **`Catalogue`** (`name`, `disc(disc_id) -> Question`, `ask(&Question) -> Result<Reply, Error>`) — Asks a catalogue one question and returns its `Reply` exactly as it came: the HTTP status (200, or 404 for a thing it does not know) and the body. It only fetches: the core keeps the reply and reads it itself (see [`docs/internals/corrections.md`](corrections.md), "MusicBrainz lookups").
- **`Sink`** — The handle the core passes into `HistorySource::sync`. It reads the source's last stored cursor (`cursor`), commits a `Batch` of `ImportRecord` values together with a `Span` and new opaque `cursor` in a single transaction (`commit`), reconciles the current `Love` list (`loves`), reports `Progress`, and exposes cancellation (`stopping`).

Plugins do no database storage of their own. A history source parses its external format and passes both the verbatim raw payload (`ImportRecord::payload_json`) and the parsed facts (`source_key`, `played_at_ms`, `TrackText`, `Identifiers`) into `Sink`. The core stores both in `library.db` under the plugin's `history_endpoint` and `source_instance`. Because raw payloads live in `library.db`, history derivation and identity rebuilds never require the plugin to be present or reachable. A catalogue does not parse at all: it hands each reply over as it came, and the core keeps and reads it.

Errors returned across the trait (`ritornel_source::Error`) carry an `ErrorKind` (`Source` or `Sink`) and a single-line log-safe message that never contains credentials.

Traits in `ritornel-source` are treated as unstable until at least two plugins implement them, and those in `ritornel-device` until a family reached over MTP has used them.

## Devices

`crates/ritornel-device` defines what a device family implements and the transport-independent types it shares with the engine, as `ritornel-source` does for a source. Two families implement it: the folder, built into the engine (`sync::FolderDriver`), and Rockbox.

- **`DeviceDriver`** is one family: what it can do and what its devices play (`Description`), whether a mounted `Volume` is one of its devices (`recognises`), and a session on one (`open`). It never mounts anything.
- **`DeviceSession`** is one device held open. It reads a probe, an inventory in pages, named objects (`stat`), a range of a file, its play logs, its storage and its marker. It writes an object from a reader (`put`), deletes one, and writes or removes the marker. It closes with or without ejecting. It keeps nothing. On `Probe`, `log_clock` (`LogClock::Local` or `LogClock::Utc`) reports which clock the device writes its play log in where it keeps one (seeded from the first probe that reports one without overwriting a stored choice), and `clock` (`ClockPair`) reports the host's Unix ms alongside the device's raw clock face value encoded as though UTC, interpreted by the hub using the target's stored `log_clock`.
- **`DeviceDriver::play_lines`** reads the lines of a family's own log from bytes, with no device, so a log that was kept can be read again.
- **`DeviceSession::whole`** reads all of an object, for its digest: what says that a file is the one that was meant, where nothing recorded that it was written.

Three things hold for every write:

- **An `Authority`** names the inventory it stands on, the root, the epoch and the bytes to keep free. A session refuses one whose inventory it did not complete itself.
- **What may be destroyed is shown first.** `delete`, and a `put` that replaces, take the `Signature` (length and sampled digest) of the object that may go. Anything else found there is `DeviceError::Conflict`, and nothing changes.
- **What is published is whole.** A `put` declares the length and digest of what must be there (`Expected`), and publishes nothing when what arrived is not that. One that replaces nothing publishes only where nothing is.

An object is named by an `ObjectKey`: an `ObjectPath` under the storage root, or the persistent 128-bit ID (`ObjectKey::Persistent`) a device assigns on write. Each family declares which kind it uses in `Description::key_kind` (`ObjectKeyKind`), and stored keys are always decoded according to that kind (`ObjectKey::from_storage`) rather than by inspecting the text. An `ObjectPath` cannot lead up or be absolute, and `ObjectPath::under` is the only way to make it a path on the host: it refuses a name that some host reads as another place, such as a Windows drive, stream or device, or as another file, so no such file is ever opened, written or deleted. No verb exposes how a device is reached.

### Mounted volumes

`ritornel_device::mounted` is what every family reached as a mounted volume does the same way. `MountedSession` implements `DeviceSession`, and a family adds only what it knows besides (`Family`: its probe and where its logs are).

- **Through the root it holds.** A session holds its root open, and every use asks first whether that is still the folder at its path: one that was taken away, or that another volume was mounted over, is `Detached`, and nothing under the other is touched. The root is let go before the host ejects.
- **Through no link.** Every path is walked one folder at a time from the root. On macOS and Linux each folder is opened relative to the last without following a link (`openat` with `O_NOFOLLOW`), so what is swapped meanwhile changes nothing. On Windows each folder is held without sharing it for deletion, so that neither it nor one above it can be moved or replaced by a junction while it is used, and a link or a junction is refused. A file is looked at and renamed over or deleted in the one folder that is held. A link is listed in an inventory as something in the way, with no length, and is never read, written through or deleted. So is a name that `ObjectPath::under` refuses, as something that takes its length. Either where the music root or a folder above it would be is all an inventory finds. What is asked for by name under a file or a link is not there.
- **In scope.** Writes stay inside the music root of the inventory they stand on, and inside `.ritornel/`.
- **The marker.** `.ritornel/root.json` (`RootMarker`) names the target, the root, the epoch and the last run that finished. A write is refused unless the marker names its authority's root and epoch. The marker itself is written only for the root and epoch its own text names, and `remove_marker` removes only one that names its authority's, with what was left half written, the `._` file macOS made beside it, by the same magic number as below, `tmp` if it is then empty and the `._` file beside that, and the folder if nothing else is in it. One that is not there is removed already.
- **Publishing.** A file is staged under a new name, `.ritornel/tmp/*.part`, past any an earlier run left, while it is hashed, synced, and its sample read back, then renamed. A rename that refuses an occupied name is used where the system has one, and otherwise the name is looked at first, and on Windows either is written through to the disk: on FAT those are two steps, and Ritornel being the one writer is what closes the gap. A replace looks at the old file's signature again right before it is renamed over. With `delete_first` the old file goes before the new one is staged.
- **Room.** A put that would leave less than the reserve free, its length rounded up to the device's cluster, is refused as `NoSpace`.
- **Sidecars.** No extended attribute is written, and macOS may still make a `._` file beside a file Ritornel wrote or a folder it made, as it does on FAT for the `com.apple.provenance` it adds itself. `clear_sidecars` deletes one only when it is beside a file the caller names, or a folder above that file inside the music root that the inventory did not see, this session's inventory did not see the `._` file, its file or folder is there, and it opens with AppleDouble's own magic number. The inventory saw a name if it saw it in any case or composition (`mounted::folded`, which the planner's paths are told apart by too). What is beside a folder the inventory saw is not looked at, since whoever made the folder may have tagged it. Every other one it looks at, or the inventory saw, is counted and left. A folder is tidied away only once nothing is in it, a `._` file included, and nothing beside it has its sidecar's name without being an AppleDouble, as macOS itself would take either with the folder. The sidecar beside it needs no clearing: macOS removes that as it removes a file or folder, and no other system makes one.
- **Eject** is the host's (`mounted::Eject`), handed to the family when it is made. The server's ejects the whole volume a folder is on ([`docs/internals/platforms.md`](platforms.md), "Everywhere"). A family without one, or a volume that is not removable, answers `Unsupported`.

### The folder

`sync::FolderDriver` is a plain directory, on a server's own disk or a removable volume. `sync::check_folder` refuses one that is, holds or lies inside one of the library's folders, the data directory or another target's folder, by its real path and by what the system says each folder is, and one whose marker names a target that is bound elsewhere. Where a folder is on this machine is in `server.db` (`sync_root`). `sync::find_folder` finds a removable one wherever its volume is mounted, by the volume's serial, size and partition and by its marker, reading that marker through the volume's root and no link, and `sync::root_here` says whether an always-present one is where it was.

### Rockbox

`crates/ritornel-device-rockbox` recognises a mounted volume that has `.rockbox/rockbox-info.txt`, so one record serves Rockbox's own USB mode and Apple's disk mode. What the USB device says of itself (`Volume::usb`) is kept with the probe and recognises nothing. The probe reads `rockbox-info.txt` and `config.cfg`: `play log: off` is `Logging::Off` and the note `logging_off`, and a database that does not update itself is `database_manual`. A setting that is not written is at its default, so a log that is not mentioned is `Unknown`. `Probe::log_clock` is `LogClock::Utc` for hosted builds (`CPU: hosted` in `rockbox-info.txt`), `LogClock::Local` for hardware targets, and `None` when `rockbox-info.txt` cannot be read. Nothing under `.rockbox/` is ever written. The family plays FLAC and MP3, and starts at 5 MB/s.

`playback.log` is `timestamp:elapsed_ms:total_ms:path` (`log::lines`). A line that starts with `#` is a comment wherever it is. A path's volume, such as `/<HDD0>/`, is stripped, and a plain `/Music/…` is taken too. A last line with no line end is left for the next read. Rockbox keeps it at `.rockbox/playback.log`. PodBox writes `.rockbox/library/user/playback.log`, to which it moves Rockbox's once, unless one is there: then both stay, and it writes only its own. One that grows past 511 KB it closes as `playback_0001.log` and on. All of them are read, the numbered ones by their numbers, and one that is there and is no file that can be read fails the read of the player. Which log a file is, the archive tells by what it holds ([`docs/internals/history.md`](history.md), "Device logs"). The probe shows no clock, since nothing Rockbox leaves on the volume does; plays read from one can still be sent outward once the player's `scrobble_plays` switch is turned on ([`docs/internals/history.md`](history.md), "Device logs").

## Shipped crates and Cargo features

| Crate or feature | Role |
|---|---|
| `crates/ritornel-source` | `HistorySource`, `Sink`, `Catalogue`, and data types (`ImportRecord`, `Batch`, `Span`, `Love`, `TrackText`, `Identifiers`, `Progress`, `Synced`, `Question`, `Reply`, `Error`). Zero workspace dependencies. |
| `crates/ritornel-device` | `DeviceDriver`, `DeviceSession`, and data types (`Description`, `ObjectKeyKind`, `Probe`, `Volume`, `Storage`, `Object`, `ObjectKey`, `ObjectPath`, `Signature`, `Expected`, `Authority`, `Put`, `PlayLine`, `RootMarker`, `DeviceError`), and the session every mounted volume shares (`mounted`). No workspace dependency but `ritornel-windows`, on Windows. |
| `crates/ritornel-device-rockbox` | Rockbox as a device family: `RockboxDriver`, its probe and its `playback.log`. Always built into the server, since a mounted volume needs no system library. |
| `crates/ritornel-lastfm` | Last.fm plugin built on `scrobl`. Implements `HistorySource` (`LastfmSource`) for chunked, page-checked history import and loved tracks, plus sign-in (`SignIn`, `Account`), Now Playing, and scrobbling (`scrobble` module). Exposes a `fake` feature providing a loopback mock server for integration tests. |
| `crates/ritornel-musicbrainz` | MusicBrainz as a `Catalogue`, on `reqwest` with rustls and a runtime of its own: a disc ID lookup (`DISC_INCLUDES`, CD stubs off) under the User-Agent `Ritornel/<version> ( https://ritornel.app )`, at most one request a second. Exposes a `fake` feature providing a loopback mock server for tests. |
| `ritornel-server` feature `musicbrainz` | Default-on feature (`dep:ritornel-musicbrainz`) that gives the server a catalogue for `corrections.lookup`. The hub is built with it. Without it, `corrections.lookup` answers `unavailable` with the reason `no_catalogue`. |
| `ritornel-server` feature `lastfm` | Default-on feature (`dep:ritornel-lastfm`) that wires Last.fm sign-in, sync jobs, Now Playing, and scrobbling into `apps/server`. Disabling it removes all Last.fm and `scrobl` code from the binary. |

`Lastfm` inside `ritornel-lastfm` creates its own multi-thread Tokio runtime with one worker thread (`"ritornel-lastfm"`) to drive `scrobl`'s async HTTP client behind synchronous calls, shutting it down in the background on `Drop` so callers can drop it safely from any thread. `Lastfm` syncs only when invoked; scheduling and job lifecycle live in `apps/server`.

Alongside `lastfm` and `musicbrainz`, `ritornel-server` gates `audio-output` and `media-session` as default features so a headless hub (`--no-default-features --features musicbrainz,portable-sync,extra-image-formats`) builds with no audio, D-Bus, or Last.fm dependencies. `ritornel-source` is always built in, since the server holds a catalogue as a `Catalogue` whether or not one is compiled.

## Decisions

- **Compiled-in crates over dynamic libraries or sidecars.** Rust has no stable ABI; dynamically loaded native libraries are unsound across compiler versions, break Tokio thread-local state across library boundaries, and conflict with notarized macOS and mobile signing rules. Separate plugin processes add per-OS binary distribution, IPC versioning, and signing overhead. Compiled-in crates behind traits keep builds portable and simple across macOS, Linux, and Windows.
- **Core never depends on plugins.** Keeping dependencies pointed strictly from plugins and the engine toward `ritornel-source` guarantees optional features can be compiled out cleanly and prevents external service types from leaking into `ritornel-domain` or `ritornel-engine`.
- **Verbatim plus parsed payloads through `Sink`.** Storing each plugin's raw payload alongside extracted fields decouples library durability and rebuilds from plugin code. Records from one plugin stay isolated under its own `history_endpoint` and `source_instance`.
- **Clients on the contract are not plugins.** `ritornelctl`, the desktop app, and any future external script or adapter communicate over the wire contract rather than linking into the server. A future integration that cannot be written in Rust or must run out-of-process can connect as an ordinary contract client without adding a separate plugin host.
- **Accepted trade-offs.** Compiled-in plugins share the server's address space (a panic or fatal failure in a plugin can affect the server process) and adding a new plugin requires rebuilding `ritornel-server`.

## Later

- `Question::kind` and `includes` leave room for questions other than a disc ID, such as a search by name, on the same trait.
- `scripts/check-deps.py` already enforces the one-way isolation pattern for optional crates and `--no-default-features` hub builds so future optional features follow the same boundary.
