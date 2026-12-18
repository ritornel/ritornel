# Ritornel

A music player for a collection you own.

Ritornel reads the music files you have, plays them, and keeps a record of everything you listen to. That record stays on your machine, and the app uses it to show you your own history: when you found a record, the years you played it most, what you were listening to on this day.

It is a server and its clients. `ritornel-server` owns the library, the player and the history. The desktop app and the command-line client, `ritornelctl`, talk to it over a local socket, and other servers can link to it across a network. All of it is written in Rust, and the desktop app is drawn with [GPUI](https://www.gpui.rs).

## Where it stands

Ritornel is early. Its author uses it every day and no one else does yet. There are no published builds and nothing to download: to try it, you build it. Anything may change without notice, the database format included.

What works today:

- **A library from your folders.** A scan reads FLAC, ALAC, AAC, MP3, Ogg Vorbis, Opus, WAV and AIFF files, works out which files are the same recording, and then watches the folders for changes.
- **Playback.** Gapless, with ReplayGain, shuffle and repeat, a queue, the media keys and the system's Now Playing. The server can also play to UPnP/DLNA renderers it finds on the network.
- **A desktop app.** Walls of artists and albums, a page for each artist and album, search, a queue, a full-window view of what is playing, a page for your listening history, a page for synced players and folders, and a picker to move playback to another player.
- **A listening history.** Every play is kept locally. A Last.fm history and a Spotify data archive can be imported, plays can be scrobbled with a Last.fm API key of your own, and the history can be exported to a folder.
- **Hubs and satellites.** One server holds the library as its hub. Other servers link to it over TLS pinned to the hub's key, on the local network or a tailnet, play its music from a local cache, and send their listens back to it.
- **Portable sync.** Saved selections of albums or songs sync to Rockbox players, Microsoft Zune players and plain folders, and the plays those players record are read back into the history.
- **Corrections from MusicBrainz.** A scan keeps the CUE sheets and rip logs beside your files. Once you allow lookups, `ritornelctl curation` asks MusicBrainz about the discs of a folder or album, one at a time, and lets you accept, refuse or undo the album and edition fixes it proposes.

The server and the desktop app run on macOS, Linux and Windows, each with the system's own sound output, media keys and background service. `mise run install` installs them on macOS and Linux; Windows has no install yet. Linux also builds a headless hub with no sound, and a headless player for a small board such as a Raspberry Pi. For iOS, the server builds as a player an app runs in process. [`docs/internals/platforms.md`](docs/internals/platforms.md) says what runs where.

Planned:

- Correction lookups for the whole library at once
- Today and Playlists views in the desktop app
- An install for Windows
- Moving the hub role to another server

## Building it

You need [mise](https://mise.jdx.dev), which installs everything else at the versions this repository pins, and on a Mac Xcode's command-line tools. On Linux the server needs ALSA's development files and the desktop app those of fontconfig, xcb and xkbcommon; [`AGENTS.md`](AGENTS.md) names the packages.

```sh
mise trust
mise install
mise run check         # everything CI runs
mise run desktop:run   # the app on an invented library of 8,600 albums
mise run install       # a release build, installed for everyday use
```

`mise run desktop:run` touches no music or library of yours: it makes a library of invented artists and albums in `apps/desktop/.invented` and serves it silently on a port of its own. It does share the installed app's remembered view settings, such as which wall is open. The invented library has no audio. `scripts/desktop.sh tones` runs the app on a small one that plays.

`mise run install` puts `ritornel-server` and `ritornelctl` in `~/.local/bin` and `Ritornel.app` in `/Applications`. The app starts its own server and keeps its data in `~/Library/Application Support/Ritornel`. On Linux the app and its server go in `~/.local/lib/ritornel`, with a launcher entry so that Ritornel appears among the system's apps, and the data is in `~/.local/share/ritornel` by default. Without the desktop app's libraries it installs the programs alone. To add music, open Settings › Library in the app and add the folder your music is in: the first folder makes the library, in that data folder, and the music folder is only ever read. Or run `ritornelctl library create` and then `ritornelctl scan <folder>`.

## Last.fm

Importing a history and scrobbling need a Last.fm API key of your own, which you can ask for at [last.fm/api](https://www.last.fm/api/account/create). Put the key and its secret in a file named `lastfm.env` in the data directory, readable by you alone:

```sh
RITORNEL_LASTFM_API_KEY=your key
RITORNEL_LASTFM_API_SECRET=your secret
```

The server reads the file when it starts, so start it again: quit and reopen the app, or restart a server you run yourself. Then sign in from the app's Settings, or with `ritornelctl lastfm signin`.

## What is where

The programs are in `apps/` (`ritornel-server`, `ritornelctl` and the desktop app, a Cargo workspace of its own) and the libraries they share are in `crates/`. [`ARCHITECTURE.md`](ARCHITECTURE.md) maps each crate, the dependency rules, the invariants and the vocabulary, and lists the subsystem guides in `docs/internals/`. `contract/` and `schema/` hold the wire contract and the database schemas, generated from the Rust and the migrations, and `fixtures/` holds small invented files for the tests. [`AGENTS.md`](AGENTS.md) has the commands and the rules, for people and for coding agents.

## Contributing

See [`CONTRIBUTING.md`](CONTRIBUTING.md). In short: open an issue before a large change.

## Licence

MIT. See [`LICENSE`](LICENSE). A few files are adapted from WebKit and from Zed, and the desktop app bundles Inter Tight under the SIL Open Font License 1.1; [`LICENSES/README.md`](LICENSES/README.md) lists them with their notices.
