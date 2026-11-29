# Platforms

Ritornel was built on macOS first. Linux and Windows came early, while the code is still small, so that nothing comes to depend on macOS by accident. This guide covers what runs on each platform today, how OS-specific code is structured, and the decisions behind each port. How playback and the server work are covered in their own guides.

## Platform support

| | macOS | Linux | Windows | Headless hub |
|---|---|---|---|---|
| Server, library, scan, Last.fm | Yes | Yes | Yes | Yes, without Last.fm |
| Sound | CoreAudio | ALSA's `default` device (PipeWire or PulseAudio on a desktop) | WASAPI, shared mode | None (`--output null` plays into nothing) |
| Media keys and Now Playing | Now Playing | MPRIS | System Media Transport Controls | None |
| Background service | launchd user agent | systemd user unit | Task Scheduler task at sign-in | Any service manager running `serve` |
| A hub found by its `.local` name | Bonjour | With Avahi, and nss-mdns on a satellite | Yes | As Linux |
| A hub kept from idle sleep | `caffeinate -i` | `systemd-inhibit --what=idle` | Not yet | As Linux |
| Desktop app | Yes | Wayland or X11 | Yes | None |
| Installed app (`mise run install`) | `/Applications/Ritornel.app` | `~/.local/lib/ritornel`, with a launcher entry and an icon | Not yet | None |
| Light and dark | AppKit's appearance, via GPUI | The desktop portal's `color-scheme`, via GPUI | `UISettings`, via GPUI | None |
| Accent colour | `NSColor.controlAccentColor`, unless Multicolor | The desktop portal's `accent-color` | `UISettings`' accent | None |
| Reduced motion | AppKit's accessibility setting | The desktop portal's `reduced-motion` | `UISettings.AnimationsEnabled` | None |
| Desktop locale | First preferred language from `NSLocale` | `LC_ALL`, then `LANG` | `GetUserDefaultLocaleName` | None |
| App menus | The menu bar | A button in the title bar | A button in the title bar | None |
| Touchpad scrolling that coasts | AppKit's momentum | On Wayland, GTK 4's coast in patched GPUI; not on X11 | Direct Manipulation's inertia | None |
| Data directory | `~/Library/Application Support/Ritornel` | `$XDG_DATA_HOME/ritornel` | `%LOCALAPPDATA%\Ritornel` | As Linux |

The headless hub is the server built for Linux with `--no-default-features --features musicbrainz`: no sound, no media session, no Last.fm, and no system library beyond libc. MusicBrainz is reached over rustls.

A private-network hub discovers external renderers with mDNS and SSDP multicast. The browser and SOAP client use Rust networking code on all platforms, including headless Linux. A loopback-only listener leaves multicast discovery off and probes only the devices in its settings.

The headless player is the server built for Linux with `--no-default-features --features audio-output`: sound through ALSA's `default` device, and no media session or Last.fm. It links `libasound` and libc. It is meant for a small board such as a Raspberry Pi, with `--name` saying what the speakers are called. `scripts/player-footprint.sh` reports its size and its memory at idle on the machine it runs on.

Sound goes through `cpal` everywhere, and media keys go through `souvlaki` on macOS, `zbus` on Linux, and the `windows` crate's WinRT bindings in `ritornel-windows` on Windows.

## Code organization

What differs between systems sits in a `platform` module in each crate that needs one. It has one file per system offering the same plain functions, and no `cfg` of an operating system appears outside it except in tests whose data is system-specific (such as an absolute path or how a process is killed). `apps/desktop/src/platform/mod.rs` is the model. Calls into Win32 live in `crates/ritornel-windows`, the one crate in the main workspace allowed `unsafe`.

## Decisions

### Everywhere

- **Folder lookup uses canonical paths.** `ritornelctl scan` resolves stored roots before comparing them with the requested folder. For playback, `sources.tracks` first matches raw prefixes (ignoring remainders with `..`) so linked files inside a root and offline roots keep their stored paths, and falls back to canonicalizing both sides to handle symlinked roots and Windows verbatim paths.
- **Encoders run at a lower priority.** `lame`, `opusenc` and `flac` run at nice 10 on macOS and Linux, set once each has started, and in the below-normal priority class on Windows, with no console window (their startup `--version` probes also start with no console window on Windows). On Linux that sets the program's first thread, and a thread it starts after takes it on; each of the three works in one thread and waits for its standard input first. An encode goes ahead when its priority cannot be lowered.
- **Reduced motion follows the desktop preference.** The app samples the macOS and Windows settings at most once every two seconds. On Linux it reads the portal asynchronously and watches for changes, so drawing a frame never waits for the session bus. Without a preference, animations stay enabled.
- **Closing the window never stops the music.** Only Quit stops a server the app started, and a server it found running is never stopped. That holds even on Windows and Linux, where closing the last window usually quits an app.
- **One set of menus.** The menus are defined once. macOS shows them in its menu bar. On Linux and Windows they open from a button in the title bar, and the app draws its context menus itself.
- **Shortcuts follow the system.** A shortcut that means the same thing everywhere is written once with GPUI's `secondary-` modifier: `⌘` on macOS and `Ctrl` elsewhere. Quit, Back, and moving through text differ by system, so each system's file sets them.
- **Linking audio is optional.** The server's `audio-output` feature, on by default, is what links an audio library. On Linux that is `libasound`, so a default build needs ALSA's development files (`alsa-lib` or `libasound2-dev`). The hub is built without the feature and needs none. CI's Linux job builds and tests it with `PKG_CONFIG_LIBDIR=/nonexistent`, and `scripts/check-deps.py` fails if `cpal`, ALSA, `zbus`, or `souvlaki` reach the hub's dependency tree.

- **Light and dark come from GPUI; the accent comes from `platform::accents`.** GPUI already reads each system's appearance and reports its changes (`observe_window_appearance`), so the app does not read it a second time. GPUI has no accent, so each system's file reads it and watches for changes until the app ends, sending every reading over a channel. Each starts watching before its first read, so a change between the two is not missed. The app keeps its own accent when there is none, and a failure to read one says nothing. The Settings window's controls, drawn as the system's, then wear `platform::CONTROL_ACCENT`: AppKit's blue on macOS, Windows' default blue, and on Linux the app's fallback of GNOME's default blue, since a desktop whose portal reports no accent names no default.

### macOS

- **Multicolor leaves the app its own accent.** Apple's guidance is that Multicolor lets each app use its own accent. The system writes no `AppleAccentColor` default then, and `controlAccentColor` would report blue, so `platform/mac.rs` reads the colour only when that default is present. Changes arrive as AppKit's `NSSystemColorsDidChangeNotification` on the main queue; the observer is removed when `Accents` is dropped.
- **Local network discovery is declared in `Info.plist`.** macOS gates local network traffic from an app bundle and the server it starts behind Local Network privacy. `apps/desktop/bundle/Info.plist` sets `NSLocalNetworkUsageDescription` so the system prompt explains why Ritornel asks, and lists `_linkplay._tcp` under `NSBonjourServices`.

### Linux

- **The arm64 player is built natively in CI, not cross-compiled.** The `player-arm64` job in `.github/workflows/post-merge.yml` builds and tests the headless player on GitHub's arm64 Linux runner on pushes to `main`, linking ALSA as any Linux machine does. Cross-compiling would need an aarch64 sysroot with ALSA's development files. Every code pull request still lints the `--no-default-features --features audio-output` configuration in the Linux job.
- **Sound goes through ALSA's `default` device, not `cpal`'s PipeWire or PulseAudio hosts.** ALSA needs only `libasound`, and on a desktop with a sound server, `default` routes to that server. The output opens as 32-bit float at the device's own rate and channels, as on macOS.
- **A PipeWire restart is met with a fresh stream.** An ALSA stream opened through PipeWire stops calling back, with no error, when PipeWire restarts under it. While the player is paused or stopped, the stale-output rule ("Audio pipeline" in `docs/internals/playback.md`) closes that stream within about a second, and the idle close lets the device go after 30 s either way, so the next play opens `default` afresh. A stream that stops just before a resume is replaced a second after the resume, once, and plays on. During playback that had been under way, the stall rule still applies: the player pauses after 5 s, and the first play opens a fresh stream.
- **MPRIS is served with `zbus` directly, not through `souvlaki`.** `souvlaki`'s Linux backend wakes every 10 ms while a player is registered, panics when there is no session bus, does not advance reported position between updates, and never emits `Seeked`. The `zbus` implementation avoids all four:
  - it wakes only for a change or a call;
  - with no session bus there is simply no media session, logged only at debug, as on a hub, in a container, or in a login with no desktop;
  - a bus that does not take an update within a second is left, with a warning, and MPRIS stays off until the server starts again or the controls are closed and opened for a followed player, so a bus that has stopped reading holds neither the media session nor the server's stop;
  - it computes position when asked;
  - it emits `Seeked` when the position jumps.

  Each queue entry gets its own track ID so `SetPosition` can refuse a stale one. The bus name is `org.mpris.MediaPlayer2.ritornel`.
- **The background service is a systemd user unit, not a system unit,** for the same reason macOS uses a user agent: the user's session owns the session bus and the sound server. It restarts ten seconds after an unclean exit, matching the launchd agent.
- **The installed app is a folder in `~/.local/lib`, not in the data directory.** `scripts/install.sh` copies the bundle `scripts/desktop.sh app` makes, the app with its server beside it, to `~/.local/lib/ritornel`, staged and swapped in as on macOS. `$XDG_DATA_HOME/ritornel` is the data directory and is never written by an install: on both systems the script replaces only a folder that already holds the app, and stops before writing anything when another folder is in the way. Without the desktop app's libraries, `scripts/desktop.sh app` skips the app and the script installs the programs alone. The launcher entry and the 512-pixel icon go in `$XDG_DATA_HOME/applications` and `$XDG_DATA_HOME/icons/hicolor`, named `dev.ritornel.desktop` after the window's app ID, which is how a launcher, a Wayland compositor (`app_id`), X11 (`WM_CLASS`) and MPRIS (`DesktopEntry`) match the window and the media session to the entry and its icon.
- **A touchpad's scroll on Wayland coasts in a patched copy of GPUI's Linux backend, not in the app.** GPUI ignores Wayland's `axis_stop`, so its scroll events carry no phase and the page stopped dead at the lift. [ritornel/gpui](https://github.com/ritornel/gpui), Ritornel's copy of the published `gpui-pre-linux`, put in its place with `[patch.crates-io]` at a pinned commit, reports the scroll as `Started`, `Moved` and `Ended` and then sends the coast as `Moved` events, one a frame, as macOS sends momentum and Windows inertia. Coasting there moves every scrolling view the same way, GPUI's own lists included, where the app would need a coast in each page. The coast, in the fork's `src/linux/wayland/kinetic.rs`, follows the numbers GTK 4 uses in `GtkScrolledWindow`: the speed over the last 150 ms before the lift, slowing at a rate of 4 a second, a flick that catches a coast adding to it, and stopping on a click, the pointer leaving the window, or fingers resting on the touchpad where the compositor offers the pointer gestures protocol's version 3. The app pins the commit of a `patched/v<version>-<n>` tag there, of the same version as its other `gpui-pre-*` pins, and the fork's README says how a new snapshot gets its own patched branch. A `[patch]` that stops matching the pins is only a warning, so `scripts/desktop.sh check` fails unless Cargo resolves `gpui-pre-linux` for Linux from that repository. X11 has no lift event to start a coast from.
- **The accent is read from the desktop portal with `ashpd`, as GPUI reads the colour scheme.** `org.freedesktop.appearance` `accent-color` is three sRGB doubles; any value outside 0 to 1 means unset (`accent::from_portal`). The listener runs on GPUI's background executor with `ashpd`'s `async-io` backend, the same one GPUI's Linux backend uses, and follows `SettingChanged` until it is dropped. Without a session bus or a portal, or with a portal that has no accent, the read fails quietly.
- **The desktop app starts its server detached,** in its own session and with nothing tied to the app, so the server outlives it. A server the app started carries `RITORNEL_STARTED_BY_APP=1`, so Quit can distinguish it from one the app only found.

### Windows

- **The data directory is `%LOCALAPPDATA%`, not the roaming folder.** A library and its databases do not belong on a network profile.
- **The server stops cleanly** on Ctrl+C or Ctrl+Break, the console closing, signing out or shutting down, and a plain `taskkill` (via a hidden window in `ritornel-windows`).
- **The lock is one byte past the end of `server.lock`,** held exclusively. The PID in the file stays readable, and a client probes the lock with a shared lock on the whole file.
- **File privacy relies on `%LOCALAPPDATA%`, not custom ACLs.** Windows gives each user's `%LOCALAPPDATA%` directory a user-private ACL by default. Ritornel creates directories and files without rewriting DACLs, so everything under the default data directory inherits that protection and a custom `--data-dir` keeps the permissions its owner set. On Unix, where modes are cheap and explicit, Ritornel still creates directories as `0700`, files as `0600`, and refuses to start if a secret file (`credential` or `lastfm.env`) grants group or other access (`mode & 0o077 != 0`), printing a one-line `chmod 600` command to fix it.
- **A finished backup's rename asks to be written through to the disk** (`MoveFileExW` with `MOVEFILE_WRITE_THROUGH`, as `ritornel_windows::file::rename_through`), where Unix syncs the folder that holds it. A folder handle opened for writing can be flushed on NTFS, but that is not promised on every file system a backup may go to, such as a network share, and a flush that failed would discard a backup that is whole. So `sync_dir` does nothing on Windows, and `rename_dir` returns once Windows says the dotted folder has its plain name on the disk. Microsoft states that guarantee plainly only for a move that copies; a rename on one volume relies on the file system, on NTFS its journal, and has not been tested against a cut in power. Each file inside was flushed before. A path too long for its plain form is passed in the `\\?\` form, as the standard library passes it, and the rename never replaces what is at the new name, an empty folder included.
- **The background service is a Task Scheduler task at sign-in, not a Windows service.** A service runs in session 0, away from the user's default audio device and media controls, as a system daemon would on macOS. Each user has a task of their own, `dev.ritornel.server.<user>`, since Task Scheduler's names are the machine's. It starts with the user's sign-in token at normal priority; Task Scheduler's default priority is below normal, which a player cannot have. It runs `conhost.exe --headless`, so no console window opens, and that runs `ritornel-server service run`, the supervisor (`windows_service.rs`). The task's state and definition are read through PowerShell's `Get-ScheduledTask`, which, unlike `schtasks`, tells a missing task from a failed question and names the state in English on any system.
- **The supervisor, not Task Scheduler, starts the server again.** The headless console does not pass on its program's exit code, so Task Scheduler cannot tell a crash from a clean stop. The supervisor runs `serve --owned` and starts it again ten seconds after an exit that was not clean, as the systemd unit does, writing why to `service.log` (inheriting access from the data directory). A clean stop, as by `ritornelctl server stop`, ends it until the next sign-in. Ending the task in Task Scheduler ends only the console, so `service uninstall` and a reinstall ask the supervisor's hidden window, `Ritornel service`, to close instead: it closes the server's input, waits up to 15 seconds for it to stop, and then ends it, as systemd does. `install` returns once the new supervisor has opened its window, which it does once the log directory and `service.log` are ready, and `uninstall` removes the task before it stops the supervisor, so nothing starts it again. A task running in another session, whose window cannot be reached from this one, is refused rather than reported as removed.
- **The media keys and the media flyout come from the System Media Transport Controls, tied to the server's hidden window,** the one that hears `taskkill` and the end of the session. Windows delivers their requests on a thread of its own, so they need neither the main thread nor the runtime, and the controls are let go as the server stops, while the window is still open. Play, pause, stop, next, previous and a position chosen on the flyout's bar reach the player; stop pauses, as on macOS, and a position before the start is ignored.
- **The controls are `ritornel_windows::media`, not `souvlaki`'s Windows backend.** `souvlaki` keeps a field the next track does not have, such as the last album, has no way to clear a cover, and stops the whole update on a cover it cannot load. The wrapper clears what was shown before each track, reads its cover on a thread of its own and shows it only if that track is still the one shown, so a slow disk never holds up the keys, and sends the track's length with each position, so the two always agree. It registers nothing if any step fails. Its only unsafe call is `GetForWindow`, which ties the controls to the window.
- **The desktop app's accent comes from WinRT's `UISettings`,** the same object GPUI reads light and dark from, through the `windows` crate's safe bindings. Its `ColorValuesChanged` event arrives on a thread pool thread and sends a reading from the `UISettings` that raised it; readings are made and sent under one lock, so an older one never follows a newer, and the handler is removed when `Accents` is dropped.
- **`cpal`'s output thread asks for the system's audio scheduling (MMCSS).** WASAPI wakes that thread every device period, about 10 ms, for the next frames, and at normal priority it wakes late whenever every core is busy; one late enough to run through what the device still holds is a dropout, after which the music runs that much later. `cpal`'s `realtime` feature, turned on for Windows only, asks for MMCSS's "Audio" task for the thread, then for time-critical priority, and plays on at normal priority if both are refused. The decode thread stays at normal priority, as its ring holds 500 ms; what a thread at normal priority was kept from running under load is in "Verification".
- **A scan opens folders and files relative to an open folder, as `openat` does on Unix.** Win32 opens only by path, so `ritornel_windows::folder` opens one name relative to a folder's handle with `NtCreateFile`, and lists a folder by its handle (`GetFileInformationByHandleEx` with `FileFullDirectoryInfo`). A folder on the way is opened without following a reparse point and refused if it is a link: a symbolic link, a junction, or another name-surrogate reparse point (`ritornel_windows::file::is_link`). Any other reparse point, such as a cloud file's placeholder, is opened again as what it stands for and must have the same file ID (`ritornel_windows::file::identity`). If it does not, or the volume gives no ID, the scan fails rather than skip it. Only a file or a path that is not there counts as gone (`platform::entry_missing`): an unreachable network path or drive, which the standard library also reports as not found, does not. A file system without reparse points, such as FAT or exFAT, is never asked for a reparse tag.
- **The listen clock is `QueryInterruptTimePrecise`.** It counts through sleep as the tick count does, in 100 ns steps rather than 10 to 16 ms, so back-to-back listens meet.

## Verification

**Linux** (Arch, PipeWire, Hyprland):

- 44.1, 48, and 96 kHz FLAC and 44.1 kHz MP3 play at the right pitch and length, within 0.03 dB of the files.
- Pause, seek, next, previous, end of queue, and gapless joins match the source files.
- Reported position keeps step with what is heard over three minutes.
- Changing the default output moves the stream with no gap.
- MPRIS handles every call and reports the right track and position.
- The desktop app follows the server, and menus, shortcuts, and closing the window while playing were verified in the running app.
- The coast's arithmetic is tested in ritornel/gpui's CI.
- The server uses 2–3% CPU and 28 MB while playing.

**Windows** (Windows 11, Realtek speakers, 48 kHz shared-mode mix):

- The server test suite passes.
- CI runs clippy and the whole workspace's tests on GitHub's `windows-latest` runner, and checks and tests the desktop app there with `scripts/desktop.ps1 check`.
- 44.1, 48, and 96 kHz files play at the right pitch; pause, seek, next, previous, end of queue, and gapless joins (including sample-rate changes) match the source files.
- Reported position runs ~55 ms ahead of what is heard (output latency) without drifting over three minutes.
- How late a thread waiting on a 10 ms period wakes, with every core busy, was measured by a probe that makes no sound (Windows 11, 16 logical processors, 16 and 32 busy threads, a minute each). At normal priority, 586 and 1,870 wakes a minute were more than 10 ms late, the worst by 37.5 ms; in MMCSS's "Audio" and "Pro Audio" tasks and at time-critical priority, none was more than 5 ms late. A thread at normal priority working in 1 ms slices, as the decode thread does but without its reading and decoding, was kept from running for at most 93 ms. Playback through the speakers under that load has not been listened to.
- The desktop app follows the server; the server uses 1–2% of one core and 27 MB while playing.
- The background service installs, runs with no console window at normal priority, starts the server again 10 seconds after it is killed, stops for `ritornelctl server stop`, is replaced while running, and uninstalls at once after an install with nothing left running. A real sign-out and sign-in has not been tried.
- The media controls, driven through Windows' own session manager (`GlobalSystemMediaTransportControlsSessionManager`) on a server playing to `--output null`, show the track, its album, its cover and its length, and clear what the track before had. Play, pause, a position on the bar, and next reach the player, and the controls leave when the server stops. Hardware media keys and the flyout itself have not been tried by hand.

**arm64 Linux** (the headless player in release, on GitHub's Ubuntu 24.04 arm64 runner, measured by `scripts/player-footprint.sh`):

- The engine's and the server's tests pass, the decoding ones bit for bit.
- `ritornel-server` is 18 MiB as built and 13 MiB stripped, and links `libasound` and libc only.
- The server holds 11 MB resident at idle with an empty data directory, 2 MB of it its own memory and the rest its mapped program.

**Not yet verified on hardware:** hardware media keys or desktop media widgets, the systemd service across logout/login, real Bluetooth or HDMI output changes, headphone unplug/device loss on Windows, playback on Windows with every core busy, the headless player on a Raspberry Pi, a USB output unplugged behind PipeWire, which the stall rule ("Audio pipeline" in `docs/internals/playback.md`) is there to catch, and a PipeWire restart while paused, which the stale-output rule there handles.

## Later

- **`cpal`'s native PipeWire host,** if ALSA's `default` device turns out to add latency or resample where PipeWire would not.
- **Exact output,** where the device follows each track's sample rate and bit depth unchanged. The pipeline keeps room for it; each platform needs its own exclusive device path (WASAPI exclusive mode on Windows, ALSA hardware device or PipeWire on Linux).
