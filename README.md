# Ritornel

A music player for a collection you own. ([ritornel.app](https://ritornel.app))

Ritornel is the open-source, cross-platform music player I've always wished existed—built for people who own a library of music files and want a fast, modern player that respects their collection and remembers their listening life.

It starts with fast, gapless playback for large lossless libraries, then pairs it with a permanent local record of everything you listen to (including history imported from Last.fm and Spotify). That history shows up quietly across the app: when you first heard a record, the years an artist meant the most, what you were listening to on this day, and filtering your library by how you actually listen. There is no account, no cloud, and no lock-in—your history exports to plain JSON Lines, JSON, and CSV files.

## How it works

- **A server and its clients.** `ritornel-server` owns the library, playback, queues, and listening history. The native desktop app (built with [GPUI](https://www.gpui.rs)), the command-line client (`ritornelctl`), and remote or embedded clients all talk to it over one shared contract. Closing the desktop window never stops the music.
- **One computer or many.** On a single machine, there is no server to set up—the desktop app bundles `ritornel-server` and runs it for you. Across multiple machines, one server acts as your **hub** (holding the library and history) while other computers, a headless player on a Raspberry Pi, or an embedded iOS player link to it as **satellites** over a local network or tailnet. Satellites play from a local cache and send every listen back to the hub; from the hub or any client with playback permission, you can also control or hand off playback across linked players and UPnP/DLNA network speakers.
- **Hands-off without permission.** Ritornel never modifies, renames, or deletes your source music folders without permission. Today it is strictly read-only on those folders, keeping recording identity and metadata fixes in its own library. Opt-in tools to fix tags or reorganize files are likely in the future, never behind your back.

The server, CLI, and desktop app are written in Rust. See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the crate map, storage model, and wire contract.

## What works today

Ritornel is early and incomplete, with no published builds yet—to try it, you build from source, and things (including the database format) may still change without notice. What is already built is solid, and I use it every day:

- **Library and identity.** Scans FLAC, ALAC, AAC, MP3, Ogg Vorbis, Ogg Opus, WAV, and AIFF folders read-only, matches the same recording across formats or editions while preserving identity across retagging and unambiguous moves, reads artwork and ReplayGain, and watches folders for changes.
- **Playback.** Gapless playback with ReplayGain, shuffle, repeat, a persisted queue, native audio output, and OS media keys and Now Playing.
- **Desktop app and CLI.** Artists and Albums in grid or list views, a Songs list, and inline filters (listening history everywhere, plus release year, release type, date added, and ratings on Albums and Songs). Artist and album pages with yearly play counts, search, a drag-and-drop Up next queue, star ratings, full-window Now Playing (Lean back), History with On this day, Devices for synced players, and a player picker—following OS light/dark appearance, accent colour, and reduced motion. `ritornelctl` drives the whole server from the terminal.
- **Listening history.** Records every play locally alongside star ratings, imports Last.fm history/loved tracks and Spotify extended streaming history, scrobbles to Last.fm with your own API key, exports to plain JSON Lines, JSON, and CSV files, and takes local backups without stopping playback.
- **Portable sync.** Syncs rule-based selections of albums, artists, or songs to Rockbox players (FLAC or MP3, reading back play logs), Microsoft Zune players over USB (MP3, reading back play counters and hearts), and separately chosen plain folders (FLAC, MP3, or Opus by profile), with optional on-demand transcoding.
- **CD ripping.** Rips audio CDs to FLAC or WAV in a folder of their own, on the computer the library is on, with each track checked against other people's rips through AccurateRip and CTDB, and damage repaired from CTDB where it can be.
- **MusicBrainz curation.** Scans read CUE sheets, rip logs, and AccurateRip reports beside your audio. `ritornelctl curation lookup <folder>` (or `--album <release>`) looks up one folder or album at a time, and `ritornelctl curation` previews, confirms, declines, keeps apart, or undoes album and edition fixes without touching your files.

Runs on macOS, Linux (Wayland and X11), and Windows, each with native audio output, media keys, Now Playing, and a background service. Linux also builds a trimmed headless hub (no audio or desktop dependencies) and a headless player for small boards like a Raspberry Pi, and `ritornel-server` builds for iOS as an embedded in-process player. [`docs/internals/platforms.md`](docs/internals/platforms.md) details what runs where.

Planned:

- Today and Playlists views in the desktop app
- Offline catalog browsing on satellites
- Correction lookups for the whole library at once
- Packaged releases and a Windows installer
- Moving the hub role to another server

## Building and running

You need [mise](https://mise.jdx.dev), which installs the pinned Rust toolchain and build tools. Platform prerequisites:

- **macOS:** Xcode Command Line Tools (full Xcode with the Metal toolchain also precompiles Metal shaders and compiles the macOS 26 app icon).
- **Linux:** ALSA development files for the default server build, plus `pkg-config` and the development files for `fontconfig`, `xcb`, `xkbcommon`, and `xkbcommon-x11` for the desktop app; [`AGENTS.md`](AGENTS.md) lists the Arch and Debian/Ubuntu packages. A headless hub build needs none of them.
- **Windows:** PowerShell 7+ (`pwsh`) and the MSVC build tools.

Optional: `lame`, `opusenc`, or `flac` on `PATH` for on-demand transcoding (used by portable sync and `ritornelctl transcode`; lossless passthrough needs no external encoder).

```sh
mise trust
mise install
mise run check         # local equivalent of pull-request CI
mise run desktop:run   # the app on an invented library of over 8,600 albums
mise run install       # a release build, installed for everyday use (macOS and Linux)
```

`mise run desktop:run` never touches a real library: it generates over 8,600 invented albums in `apps/desktop/.invented` and serves them silently on a local port (it does share the app's remembered local view settings). The invented library has no audio; `scripts/desktop.sh tones` (`pwsh -File scripts/desktop.ps1 tones` on Windows) runs the app against a small generated library with playable tracks. Playback is silent.

Where installs and data live:

- **macOS:** `mise run install` puts `ritornel-server` and `ritornelctl` in `~/.local/bin` and `Ritornel.app` in `/Applications`. Data lives in `~/Library/Application Support/Ritornel`.
- **Linux:** `mise run install` puts `ritornel-server` and `ritornelctl` in `~/.local/bin`, and the desktop app with its bundled server in `~/.local/lib/ritornel` (with a launcher entry and icons in `$XDG_DATA_HOME`); without the desktop libraries, it installs the CLI programs alone. Data lives in `$XDG_DATA_HOME/ritornel` (`~/.local/share/ritornel` by default).
- **Windows:** `mise run desktop:app` builds the app and bundled server in `apps\desktop\target\release\bundle\Ritornel`. Data lives in `%LOCALAPPDATA%\Ritornel`.

To add music, open **Settings › Library** in the desktop app and add a music folder—the first folder creates the library, and your music folder is only ever read. From the command line (with the desktop app or `ritornel-server serve` running), run `ritornelctl library create` and then `ritornelctl scan <folder>`.

## MusicBrainz

From its first start, a hub looks its albums up at [MusicBrainz](https://musicbrainz.org) in the background to find out which release each is. Upgrading an existing hub starts it too. It sends the MusicBrainz release IDs in your files' tags, and the disc IDs and track lengths (tables of contents) of discs that a rip log or CUE sheet describes. To check a disc match with different track lengths or find an album that none of these settles, it also sends the album's title and the name of its artist. It sends no file name or path. The hub attaches the album when the evidence agrees and leaves uncertain matches for you to review. The edition stands for the album. Matching leaves your files and their tags alone.

For each album that is matched to a release, the hub also asks MusicBrainz who made it, by that release's ID. With a Discogs token of your own it asks [Discogs](https://www.discogs.com) too, by the IDs of the Discogs pages that MusicBrainz links to and of up to eight editions of the album. Discogs is sent those IDs and your token, and nothing about your files. Without a token nothing is sent to it. What was fetched stays in the library, and counts for an album for as long as its match stands, with lookups on or off.

For an album that has no picture in its files or its folder, the hub looks for a cover. It asks the [Cover Art Archive](https://coverartarchive.org) by the album's MusicBrainz IDs, then Apple's iTunes by the release's barcode, and then **iTunes by the album's artist and title**, which is on unless you turn it off. With a Discogs token the picture of the linked Discogs release comes last. A cover that is found shows wherever the album does, and is never written into your files or sent to a portable player. `ritornelctl album cover` lists the covers of one album and lets you choose. Its `look` asks all of these services about that album, whether it has a picture or not. `ritornelctl coverage` shows how far all of this is. To send no artist or title to Apple, run `ritornelctl providers set itunes --search-by-names off`. `ritornelctl providers set itunes --enabled off` turns iTunes off altogether.

For an artist the hub looks for a portrait, unless your picture folder has one, and for a wide picture to go across their page. It asks [Fanart.tv](https://fanart.tv), [TheAudioDB](https://www.theaudiodb.com), [Wikimedia Commons](https://commons.wikimedia.org) (through Wikidata) and, with a token, Discogs. **They are asked by ID alone:** the artist's MusicBrainz ID from your tags, and the Wikidata and Discogs IDs that MusicBrainz links to it. An artist's name is never sent, and one without a MusicBrainz ID is not asked about. The hub crops a portrait around the face when it finds exactly one. It finds where a face is and not whose, on your own machine. `ritornelctl artist portrait` and `ritornelctl artist header` list what was found and let you choose another, or none. Fanart.tv is asked only with a key, unless your build came with one.

`ritornelctl identification list` shows what was found. If a match is wrong, `ritornelctl identification refuse <release> <id>`, with the two IDs that the list shows, removes it, and its album is not found for those files again. `replace <release> <musicbrainz-release-id>` names the right release, `accept <release> <id>` keeps a match, and `undo <decision>` takes back any of these.

`ritornelctl providers list` shows every service, whether it is on and what keeps it from being asked. The app has the same under Settings, Lookups. `ritornelctl providers set --enabled off` stops all of them, `ritornelctl providers set discogs --enabled off` stops one, and `--pause on` holds off for a while. A change holds at once.

What `config.toml` in the data directory says goes first, and is read as the server starts:

```toml
[lookups]
enabled = false
```

`musicbrainz`, `discogs`, `coverartarchive`, `itunes`, `itunes_names`, `fanarttv`, `theaudiodb` and `wikimedia` in the same section are the switches of each. `ritornel-server serve --no-lookups` leaves everything off for one run, such as one on a copy of a library.

A hub can ask your own MusicBrainz mirror instead, for every lookup:

```toml
[musicbrainz]
url = "http://mirror.example/ws/2"
pace_ms = 0
```

`pace_ms` is the least time between two requests, in milliseconds. It is 1100 unless you set it, and less than 1000 is refused for musicbrainz.org. That service is recognised by its name, so if you reach it by another name or a bare IP address, keeping to its limit is up to you. A mirror may use plain `http`, but anyone on the network between it and the hub can then read and change what is sent, so keep it to a network you trust.

`ritornelctl album credits <release>` shows who made an album, with each service's state and the pages that the credits are from. Only while an album is open in the app does the hub look for portraits of the people in its credits, at Wikimedia Commons, then Discogs, then TheAudioDB, by their MusicBrainz or Discogs ID and never by name. A studio or a label gets none. The command prints the credits that the portraits require as well.

### Tokens and keys

Make a personal access token in [your Discogs settings](https://www.discogs.com/settings/developers) and set it in the app under Settings, Lookups, or with `ritornelctl providers set discogs --credential-file <file>`, where `-` reads it from the standard input. The server keeps it in `discogs.token` in the data directory, readable only by you, and in no backup. You can also write that file yourself (`chmod 600` on Unix) or set `RITORNEL_DISCOGS_TOKEN` in the server's environment before it starts. The keys of Fanart.tv and TheAudioDB are set the same way, as `fanarttv` and `theaudiodb`.

## Last.fm

Importing a history and scrobbling require a Last.fm API key of your own from [last.fm/api](https://www.last.fm/api/account/create). Put the key and secret in `lastfm.env` in the data directory, readable only by you (`chmod 600` on Unix):

```text
RITORNEL_LASTFM_API_KEY=your-key
RITORNEL_LASTFM_API_SECRET=your-secret
```

You can also pass the same two variables in the server's environment. Restart the server after writing `lastfm.env` (quit and reopen the app, or restart a server you run yourself), then sign in from **Settings › Last.fm** or with `ritornelctl lastfm signin`. Once your listening time zone is set (in **Settings › Last.fm** or with `ritornelctl history time-zones add <zone>`), imports run automatically—use **Import Now** or `ritornelctl lastfm sync` to start one right away. Scrobbling stays off until you enable **Scrobble what you play** in Settings or run `ritornelctl lastfm scrobbling on`.

## Repository layout

- `apps/` — `ritornel-server`, `ritornelctl`, and the GPUI desktop app (`apps/desktop`, its own Cargo workspace with `ritornel-ui` and the standalone UI control gallery `ritornel-ui-gallery`).
- `crates/` — shared libraries for the contract, domain logic, audio, storage, catalog, history, playback, transcoding, engine, client, plugins, and portable device drivers.
- `contract/` and `schema/` — generated client wire contracts (TypeScript, JSON Schema, Swift) and SQLite schemas.
- `docs/internals/` and `fixtures/` — architecture guides for shipped subsystems and small invented test files.

[`ARCHITECTURE.md`](ARCHITECTURE.md) maps every crate, the one-way dependency rules, the CI-checked invariants, the vocabulary, and the subsystem guides in `docs/internals/`. [`AGENTS.md`](AGENTS.md) has the workspace commands and repository rules, for people and for coding agents.

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md). In short: open an issue before a large change.

## Licence

MIT. See [`LICENSE`](LICENSE). A few files are adapted from WebKit and Zed, and the desktop app bundles Inter Tight under the SIL Open Font License 1.1; [`LICENSES/README.md`](LICENSES/README.md) lists them with their notices.
