# Server

`ritornel-server` is the single process that owns a Ritornel data directory: its SQLite databases, master audio roots, audio output, media session, background jobs, and backups. Every client—the GPUI desktop app and `ritornelctl`—talks to it over the local contract. For OS-specific behavior, see [`docs/internals/platforms.md`](platforms.md); for workspace crate boundaries, see [`ARCHITECTURE.md`](../../ARCHITECTURE.md). Wire protocol, linking, and playback belong to their own guides.

## Process lifecycle

A local client resolves the data directory in order—`--data-dir`, `RITORNEL_DATA_DIR`, then the platform default (`ritornel_contract::local`)—and checks `server.json`:

1. Read `server.json` and request the server's public descriptor. If the server ID in `server.json` matches the descriptor, connect and stop here.
2. Otherwise spawn `ritornel-server serve --data-dir <dir>` (when the client is allowed to launch a server).
3. On startup, the server takes the exclusive OS lock on `server.lock` first, checks secret-file permissions on Unix (`credential` and `lastfm.env`), creates the log directory and prepares database file permissions, loads configuration, initializes daily JSON-line logs under a fresh `boot_id`, opens and migrates `server.db` (and `library.db` on a hub), requeues jobs left by any earlier boot ID, binds its listener, atomically writes `server.json` (temp file then rename), and prints one ready line to standard output. While a step before listening takes more than a moment (the copy before a migration, the migration, or deriving history again under a new play rule), it says which in `preparing.json` (`local::PreparingJson`: its PID and the step), written the same way and removed once `server.json` is written (`preparing::Steps`). A client believes it, as it does `server.json`, only while the lock is held by the PID it names (`ritornel_client::local::preparing`); the desktop shows it in place of "Not connected".

By default the server tries `127.0.0.1:4747` and falls back to an OS-assigned loopback port if that one is taken or refused: Windows refuses a port in a reserved range, such as Hyper-V's or WSL's, with permission denied rather than address in use. An explicit `--listen` address (or `RITORNEL_LISTEN` / `listen` in `config.toml`) binds that exact loopback port or fails startup (`127.0.0.1:0` asks the OS for an ephemeral port). `private:<port>` binds every IPv4 interface on that port and closes, before reading a byte, any connection whose peer is not loopback, private (RFC 1918 or IPv6 unique-local), link-local, or in the shared address space `100.64.0.0/10` that tailnets use (`Listen::admits`); it logs a warning that clients other than satellites, which use TLS, travel as plain HTTP. No other address can be named, so a public address is never bound. `server.json` records literal `127.0.0.1` in either mode, never `localhost`.

`ritornelctl` only finds a running server; if none answers, it exits with an error rather than starting one that would die when the command finishes. `ritornelctl server stop` stops the server on a data directory as the system does at shutdown, and waits up to 15 seconds for it to let the lock go (`local::stop` in `ritornel-client`). It sends SIGTERM through `/bin/kill` on Unix, and a polite `taskkill /PID` from the system's own folder on Windows. So it reaches only a server on this machine, and the system lets only the server's own user, or an administrator, ask. It asks a server of any contract version alike, so an old server can be stopped before it is replaced. A server already gone, or one started in its place, as by an open desktop app, counts as stopped. A server still stopping when the wait ends is a failure, so a script does not go on to find it there. `ritornelctl stop` only stops playback.

### Embedded clients

An app that holds a `Server` passes the channels from `Server::connect_in_memory(role)` to `ritornel_client::Client::over_memory` and greets the server as usual. Opening the session and polling a cover request both require a Tokio runtime. RPCs and events use the same dispatcher, permissions and session bounds as WebSocket clients. For artwork, the trusted host calls `Server::cover(art_id, size)` directly. It gets JPEG bytes from the same cache, local render queue or satellite uplink as the HTTP route. The server still binds its configured listener at startup.

The default `portable-sync` feature builds the portable-device workers and volume drivers. A satellite can forward device calls to its hub with this feature disabled. It advertises `devices` until the hub answers hello, then follows the capability in the hub’s descriptor. A hub built without it omits the devices capability. If its library already contains registered devices, adding a source needs a build that can check for overlapping folders. The default `extra-image-formats` feature adds BMP, GIF and WebP decoding to JPEG and PNG.

### Owned and detached launches

- **Owned (`--owned`):** The parent holds the server's standard-input pipe open; when stdin closes, the server shuts down cleanly so a crashed parent does not leave an orphan holding the lock.
- **Detached (desktop app on Linux and Windows):** The desktop app launches `ritornel-server` detached in its own session with `RITORNEL_STARTED_BY_APP=1` so closing a window never stops playback, while Quit can distinguish a server the app started from one it merely found.
- **Window closed vs. Quit:** Closing the desktop window never stops the server, playback, or jobs. Only Quit stops a server the app started; a server the app found already running (such as the background service or one started by hand) is never stopped by Quit.
- **Bundled server:** The desktop app bundle ships `ritornel-server` beside the desktop binary (`scripts/desktop.sh app` / `scripts/desktop.ps1 app`). A development checkout without a bundled server beside it only attaches to a running server unless started via `scripts/desktop.sh run` (or `scripts/desktop.ps1 run`).

### Background service

`ritornel-server service install [--data-dir <dir>]` registers the binary as a user-session service—a `launchd` user agent on macOS, a `systemd` user unit on Linux, or a Task Scheduler task at sign-in on Windows, which runs a supervisor (`service run`) that restarts the server ("Windows" in docs/internals/platforms.md)—so it runs inside the user's login session where audio output and media keys are reachable, and restarts after an unclean exit. `service uninstall` stops and removes it, and `service status` reports whether it is installed and running. When the background service is active, the desktop app attaches to it and starts no server of its own.

On macOS and Linux, `scripts/install.sh` checks for a running `ritornel-server` process owned by the installing user and prints restart instructions. The process check works across contract versions. If `pgrep` is unavailable, the installer asks the server for its status with the installed client.

### Single-instance lock

Only one server may run on a data directory at a time, enforced by an exclusive OS lock on `server.lock` held for the lifetime of the process (on Unix via `flock`; on Windows via an exclusive one-byte lock past EOF so the PID stays readable). Because the OS releases the lock on process exit, there is no stale-PID cleanup. Startup retries a contended lock for up to two seconds while it can be shared. An exclusive holder gets a shorter grace period (100 ms) because a concurrent subprocess spawn can briefly retain a stopped server’s lock. If a server still holds the directory, startup exits with code `3` and names its PID and endpoint; a client launcher that loses a startup race retries discovery from `server.json`.

Exit codes: `0` clean stop, `1` failure, `2` wrong command line, `3` data directory already in use.

### Shutdown and bounds

On `SIGINT`, `SIGTERM`, a polite Windows stop (`taskkill /PID` via the hidden window in `ritornel-windows`), or stdin EOF under `--owned`, the server closes its external players, which revokes their stream grants and tells their devices to stop within the same grace, stops accepting new requests, pauses playback and persists position, lets in-flight requests and transports drain up to `STOP_GRACE` (5 seconds, spent at most twice; callers that stop an owned server kill it after 15 seconds), gives a satellite's hub the same grace from the start of the stop (`Core::stop_hub_within`: every wait on the hub, those already waiting included and those on a link a join still under way makes, ends by then, and no call is made after it), checkpoints and truncates both WAL files, removes `server.json`, and exits. On macOS, `main` starts the Tokio runtime on worker threads and runs the platform main run loop on the main thread so the media session works; shutdown stops that run loop last.

`corrections.lookup` serializes lookups while taking the stores lock only to read the local library or commit the replies. Shutdown interrupts MusicBrainz requests and their pacing wait. A lookup returning after the stores close receives `unavailable`.

Runtime bounds (`apps/server/src/bounds.rs`) keep resource usage bounded: `MAX_CONNECTIONS = 128` concurrent HTTP connections, `MAX_SESSIONS = 64` open WebSocket/in-memory sessions, `MAX_SESSION_SLOW_CALLS = 6` concurrent slow calls per session and `MAX_SERVER_SLOW_CALLS = 32` across the server (including calls detached when a session closes; see ["Transport-neutral dispatcher" in `docs/internals/contract.md`](contract.md#transport-neutral-dispatcher)), `HEADER_WAIT = 10s`, `STOP_GRACE = 5s`, `TICKET_LIFE = 10s` for single-use socket tickets, and `HUB_CALL_WAIT = 8s`, the longest a satellite waits for its hub to answer a call, except `devices.eject` / `devices.forget` (`HUB_DEVICE_WAIT = 90s`) and `corrections.lookup`, which asks MusicBrainz about each of an album's discs in turn and waits up to `HUB_LOOKUP_WAIT = 600s`.

### Server name

A server is named after its computer (`platform::computer_name`), so a hub's satellites and a satellite's hub say which machine each is: the computer name on macOS, `PRETTY_HOSTNAME` in `/etc/machine-info` or else the hostname on Linux, and on Windows the DNS host name in the case it was set (`ritornel_windows::name`), or else `COMPUTERNAME`, which Windows upper-cases and cuts to 15 characters. A server still carrying the first-start name `DEFAULT_NAME` takes its computer's name at start, and so does one still carrying the name an older build took from the computer (`platform::legacy_computer_name`): on Windows, `COMPUTERNAME`, as `STUDIO-PC` for a machine set up as `Studio-PC`. Any other name was chosen, and is kept (`takes_computer_name`); a name chosen to equal the old one exactly cannot be told apart from it. A hub lists a satellite by the name it last said hello under, so a satellite renamed this way is listed by its new name once it connects again. A hub's own row in the library's registry (`server` in `library.db`) follows its name in `server.db`, at start and on a rename while it runs (`library::keep_registry_name`); the two files cannot commit together, so a row left behind by a crash between them, or by a write that failed, is put right at the next start or rename. `RITORNEL_TEST_COMPUTER_NAME` stands in for the computer's name in tests.

A name given in the settings (`--name`, `RITORNEL_NAME`, or `name` in `config.toml`) wins over the computer's name and the stored name at every start (`Server::start_run`), so a headless machine is called what a person calls its speakers rather than its hostname. It is trimmed and must be 1 to `MAX_CLIENT_TEXT` (100) characters with no control characters. Without one, the stored name stands, including the last one a setting gave, and a server still called `DEFAULT_NAME`, or the name an older build took from the computer, takes its computer's name, as above.

### Keeping a hub awake

A sleeping hub is one its satellites cannot reach, but a satellite or a player stays linked for good, so being linked is not reason enough to keep a machine awake. When a hub keeps its machine from idle sleep is a setting of the server's own, kept in `server.db` (`server_setting` row `link.awake`) so it follows the server, and set with `server.setSettings` (`ritornelctl settings awake`; see "Settings" below). It is one of three modes (`Awake`):

- **While active**, the default, for 30 minutes: while a linked server plays, or has made a call within the minutes given, and while an external player of the hub plays or has within them. The window is at most a week (`Awake::MAX_MINUTES`), and zero means while one plays only. A stored setting that cannot be read, or is out of range, gives way to the default with a warning in the log.
- **Always**, for as long as the server runs.
- **Never**: the machine sleeps as its own settings say.

`awake::keeps_awake` in `apps/server/src/awake.rs` is the rule. Every call on a link session counts as activity except passive maintenance and polling calls (`awake::is_activity`): `server.hello` and `events.subscribe`, which a satellite makes whenever its connection comes back, `link.ping`, which it sends every ten seconds to say whether it plays, and `players.list`, which clients poll passively. A word that it plays holds for 30 seconds. An external player counts from the command or tick that starts it to the one that stops it (`Activity::sounds`), as the device fetches its audio from the hub, and the window runs from then, so a player paused at the device can be played on. The hub asks the system (`platform::stay_awake`) when the rule first holds, and lets go when it no longer does. It checks on each call, when an external player starts or stops, once a minute, and when the setting changes. The display may still sleep. Only `serve` asks the system (`Run::keep_awake`): a server a test runs in its own process follows the rule but holds nothing, so tests leave the machine's power settings alone. Where the system refuses, or has no way to ask, the server logs a warning, runs on, and asks again a minute later at the soonest. [`platforms.md`](platforms.md) says how each system is asked, and `link.status` says the setting and whether the machine is kept awake now.

## Data directory

```text
<data-dir>/
  server.lock    exclusive lock held while running; contains the server PID
  server.json    endpoint, PID, server ID, contract version; rewritten at each start
  preparing.json PID and step, while a slow step runs before the server listens
  credential     local session token, readable only by the OS user
  config.toml    optional settings needed before a database opens
  server.db      server-local SQLite database (every server)
  library.db     library SQLite database (hub only)
  logs/          daily JSON-line log files
  cache/         covers/, transcodes/, and tmp/ for staging
  backups/       pre-migration rollback copy, created only when no backup folder is configured or it cannot be written
  imports/       runs of streams staged for a dry run, owner-only, removed at every start
```

The data directory must sit on a local filesystem because SQLite WAL shared memory and OS file locks are unreliable on network shares. Master music folders may live on local disks or network mounts; a root that is missing, empty, has no filesystem identity, or whose identity changes during a walk or before a write is treated as offline rather than empty so scans skip it without dropping locations.

`HeldDir::take` creates the data directory if missing (`0700` on Unix; inheriting `%LOCALAPPDATA%` permissions on Windows), acquires `server.lock`, removes any stale `server.json` or `preparing.json`, checks secret files (`credential`, `lastfm.env`) on Unix, creates `logs/`, creates `server.db` if missing, and tightens modes (`0600` on Unix) on `server.db` and `library.db` (protecting restored databases that may arrive world-readable). Service setup (`DataDir::prepare_logs`) creates only the log directory so it never touches databases before the server holds the lock.

Cover files are written in `cache/tmp/`, synced, and renamed into `cache/covers/`. Cover art bytes remain in the audio/folder files and are extracted into `cache/covers/` on demand; nothing in `cache/`, `logs/`, `backups/`, `imports/`, `server.json`, `preparing.json`, or `server.lock` needs to be backed up.

### Backups and pre-migration snapshots

Backups are never written inside the data directory, so losing the data directory does not also lose its backups. Configure an external directory via `--backup-dir`, `RITORNEL_BACKUP_DIR`, or `backup_dir` in `config.toml`; the directory must already exist and must resolve outside `<data-dir>`.

Each backup—taken on demand (`ritornelctl backup` / `server.backup`) or automatically before a database migration—writes into a dotted temporary folder inside `<backup-dir>` and renames it to `ritornel-backup-<UTC-timestamp>/` (with a `-before-migration` suffix for pre-migration copies and `-2`, `-3`, … on same-second collisions) only once every file is complete:

```text
<backup-dir>/
  ritornel-data-dir.txt   the data directory whose backups this folder holds, on its first line
  ritornel-backup-YYYY-MM-DD-HHMMSS/
    server.db     consistent copy of server.db
    library.db    consistent copy of library.db (on a hub)
    config.toml   copy of config.toml, if present
    backup.json   manifest (version 1): timestamp, reason, data directory, server and library IDs, schemas, files
    README.txt    plain-text restore instructions, naming the data directory and the server and library IDs
```

Each database copy runs `VACUUM INTO` on its own read-only SQLite connection (`crates/ritornel-engine/src/backup.rs`), followed by `sync_all()` and `PRAGMA quick_check`. Because it runs beside the writer, playback and recording continue while a backup runs, and the output is a single self-contained file with no WAL sidecar. The two databases are copied sequentially rather than at a single cross-file instant, so a listen open in the copy of `server.db` can be finished in the copy of `library.db`: a restored hub keeps the finished record, records its own copy of that listen as a conflict, and continues it with no resume, so what is played next is a play of its own. `README.txt` records the data directory the backup came from. When the backed-up library has a Last.fm account, the backup writes a per-account hold on the copy so scrobbling for each account waits for an import after restore (after draining local staged/outbox listens) and plays accepted after the backup are reconciled instead of sent twice. When the backed-up server scrobbles, the copy of `server.db` has scrobbling turned off and bound to no place, so a server started on it sends nothing until the owner turns it on again, and a copy of a data directory does the same at its first start (`docs/internals/history.md`, "Copied and restored data directories"). If a migration runs with no `--backup-dir` configured, or the configured folder cannot be written, the server still saves a pre-migration rollback copy inside `<data-dir>/backups/` (explicitly distinguished from a backup in `ritornelctl status`). Before a migration, the server and library IDs are read from the databases on read-only connections (`recorded_id` in `crates/ritornel-engine/src/backup.rs`), so pre-migration copies name them as on-demand backups do; a database that is missing, empty or lacks the row records none, and a read that fails leaves the ID out without stopping the migration.

After a pre-migration snapshot finishes, startup atomically records its location, timestamp, database IDs, starting schemas and target schemas in `migration-backup.json` in the data directory. A restart reuses the snapshot if these match and the folder still contains its manifest and the required database copies. Reuse also checks the committed server state and library revision and expires after 24 hours by the server clock. A retry with a local rollback copy tries the configured backup folder again. The migration runs again and reports its own error if it fails. An interrupted copy leaves no marker for the partial folder. If the recorded snapshot is missing or either database has advanced to a different migration state, startup takes a fresh snapshot. Once the stores open successfully, startup removes the marker. A failure to clear it is logged as a warning.

A backup folder holds the backups of one data directory. A copy of a data directory (`cp -R`, or a restore into a scratch folder) carries `config.toml`, and with it `backup_dir`, and its databases carry the same server and library IDs as the original, so only the data directory's path tells them apart. Before the first backup into a folder, the server claims it by creating `ritornel-data-dir.txt` there (`OWNER_FILE` in `apps/server/src/backup.rs`) with the data directory's resolved path on its first line. The file is written whole and synced under a dotted name, then given its name only if nothing has it (a hard link on Unix, a rename without replace on Windows), so no reader finds it half written and none is written over; on a disk without hard links, such as FAT or exFAT, it is created in place, still only if it is not there. If another server created it first, the folder is this one's only if the file names it. If that first backup fails, the file is removed and the folder is left unclaimed. Paths are compared as the system resolves them at the time (links followed, `.` and `..` removed), so a data directory reached through a link, or a recorded path such as `/var/…` that resolves to `/private/var/…`, is the same data directory. On Windows the path is written and shown without the `\\?\` prefix `canonicalize` adds, where it means the same without it.

The file must be a plain file (not a link, even a dangling one, nor a folder) in UTF-8, and its first line, after an optional byte-order mark and with `\r\n` endings allowed, must be an absolute path. A folder that older versions wrote to without the file belongs to the `from` data directory of its earliest `ritornel-backup-*/backup.json`, ordered by `takenAtMs` with the folder name breaking ties. Whenever the owner is in doubt, the folder is written to by no one, and the refusal says how to settle it: when the file is not as described or cannot be read, when the folder cannot be listed, when a `ritornel-backup-*` entry's details cannot be read (a link that leads nowhere, for example), when any `ritornel-backup-*` folder's `backup.json` cannot be read, is not JSON, or lacks `takenAtMs` or an absolute `from`, or when the earliest backups were taken at the same moment from different data directories.

A server whose data directory is not the folder's owner, or cannot tell whose it is, writes nothing there, whether the folder comes from `--backup-dir`, `RITORNEL_BACKUP_DIR` or `backup_dir` in `config.toml`:

- **Before a migration**, the copy goes to `<data-dir>/backups/` instead. The server logs a warning and records a failure that `ritornelctl status` shows, naming the folder, the data directory that owns it, and how to give this data directory a folder of its own. If `<data-dir>/backups/` is a link, even one that leads nowhere, or resolves outside the data directory, nothing is written through it and the migration does not run, so the server does not start.
- **On demand**, `server.backup` (`ritornelctl backup`) is refused with `reason: backup_place_foreign` (another data directory's folder) or `backup_place_unclear` (no owner can be told, so the folder is no one's to write to), naming the folder and how to settle it.

A backup restored into the data directory it was taken from, with the same backup folder setting, goes on writing to the same folder. One restored to a new path that replaces the old one takes the folder over when the new path is put on the first line of `ritornel-data-dir.txt`; `README.txt` in every backup says so.

## External player discovery and streaming

A hub serving the private network, or one given devices in its settings, starts `ExternalDiscovery` in `apps/server/src/external/discovery.rs`. On the private network it browses `_linkplay._tcp.local.` over mDNS and sends SSDP searches for `MediaRenderer:1` on each private IPv4 interface. mDNS uses the advertised port, with a second probe on port 49152 if the connection fails. Each candidate supplies a UPnP description. Automatic discovery accepts WiiM and LinkPlay devices, and the registry hides multi-room slaves. A UUIDv5 derived from the normalized UDN identifies a player across renames and address changes. Subscribers receive changed snapshots, including reachability, input source, volume, mute and fixed-volume status. An unreachable entry remains visible for a 30-second grace period. Controls can use its last known endpoint during that window. If the address identifies another player, the registry withdraws the old binding immediately. Discovery keeps probing a resolved mDNS address until the service is removed, even if the player has expired from the list. A reachable manually configured address takes precedence over other aliases.

For a renderer beyond multicast reach, add a `[[external_players]]` table to `config.toml` with a LAN `host` and optional `port` (default 49152), or a plain-HTTP description `url`. Manual entries also support renderers whose model and manufacturer names omit WiiM or LinkPlay. A satellite or a loopback-only hub does not open discovery sockets. A loopback-only hub probes the devices in its settings all the same, and can play to one on its own machine. `follow_devices` in `apps/server/src/dispatch/external.rs` takes up each snapshot: it renames the history endpoint of a player whose device has a new name, sends `players` when a row changed, and takes up a move that waited for a device.

`StreamTokens` grants access to a single track and its cover while the renderer holds the track loaded or queued. Each grant contains 32 random bytes and lives in memory. The listener compares the 64 lowercase hex digits in `/v1/stream/{token}/{name}` against live grants in constant time. Audio requests must come from the renderer's IP address. An authorized track GET can pause and resume across the listener's ordinary write deadline. Revoking the grant ends a paused transfer. The listener checks the open file against the scan's `FileFacts` before serving GET, HEAD or a byte range, with the file's media type and DLNA streaming headers. A file that changed receives HTTP 409. A connected UDP socket selects the hub address reachable on the route to each renderer. A restored player subscribes by ID before discovery completes. A clean stop revokes every grant as its first step ("Shutdown and bounds" above). If a device reports the current URI at a new address, the hub revokes its old grants and issues fresh ones pinned to the new peer.

A companion app can request `cover.jpg` with the same grant from any address the listener admits. This serves the release's 768-pixel JPEG through the existing cover pipeline. Releasing a track revokes its audio and artwork together and cuts off an outstanding audio transfer. Shutdown revokes every grant.

## Devices

The hub syncs the players and folders attached to it (`apps/server/src/devices/`). The engine plans ([`docs/internals/playback.md`](playback.md), "Portable sync"), a device family reaches the hardware ([`docs/internals/plugins.md`](plugins.md), "Devices"), the machine's volumes come from the `platform` module ([`docs/internals/platforms.md`](platforms.md), "Everywhere"), and the calls are in [`docs/internals/contract.md`](contract.md), "Devices". A satellite tends no device of its own.

### Threads and claims

`Tending` starts two threads. `ritornel-devices` looks at what is attached when the host says a volume came or went and every 30 seconds, and plans again once the library has been still for 2 seconds, or after 30 seconds of changes. `ritornel-device-events` sends each device's `devices` event, at most one every 250 ms, with every change since the last. Each read and each run of a device has a thread of its own, which a stop waits for, so a sync of hours holds up neither a scan nor another device.

A device does one thing at a time. A thread claims it (`Device::claim`) for `reading`, `syncing` or `ejecting`, and lets it go only when it has stopped writing, so `devices.sync`, `devices.eject` and `devices.forget` are refused as `busy` until then. The claim is held in memory by this boot: there is no lease in either database. A run's job ends in `server.db` before its claim is let go, and `start_job_of_its_own` never answers one sync with another's job. Settings that change under a claim are planned for before it is let go (`State::unplanned`). Locks are taken in the order databases, planning, state. A session is its thread's own and ends with the read, the run or the eject it was opened for: a session holds its device's root open, and a volume held open cannot be ejected by the person whose it is.

### Attaching

`attach::look` matches every volume and folder to the targets the library knows. A player is known by its family and its volume's serial, size and partition, and one never seen gets a `sync_target` row whose `setup` is `new`. A volume without a serial is not kept. A removable folder is found by `find_folder`, or by its volume and path where its marker is gone, and its place in `sync_root` follows the mount. An always-present folder is where `sync_root` has it; where that is nothing, or the folder is another server's, the device has the problem `root_unbound` until `devices.addFolder` is given a folder whose marker names it. A forgotten player that is still attached is not new again until it has been away, which `Devices::forgetting` says of every volume it is known by before the library is told, so that no look finds it new, the first one included.

`devices.addFolder` and `sources.add` hold one lock (`Stores::registering`), from their receipt to their write, so that of two folders that overlap one is refused. Every call that writes both files takes its locks in one order: `Stores::registering`, `Backups::writing_both`, the library. Neither takes a folder that is, holds or lies inside a library folder, an always-present folder of a device's, or the root of a player or card that is attached (`folders_overlap`), and a folder whose marker names a player is no folder device. On macOS, `devices.addFolder` also refuses a folder on a removable volume that Finder hides. What is attached is asked once of the volumes there are, and only then of what a look found, so a card that no look has found yet, or that is mounted elsewhere since, counts.

A device that comes is read (`read::read`), and nothing on it is written:

1. Its probe, its storage, its marker and its inventory, and its logs where its plays are read or it needs adopting (`setup = new` or unverified marker). A log is read as long as it was when it was listed, a block at a time, and one over 64 MiB is not read: the device says `log_too_long`, and no sync of it begins or goes on while its plays are wanted or while adoption must baseline the log. A read that is given up stops between two blocks.
2. Its probe and its room are kept, and `sync_marker` says what the marker is to the record. Where the record is of this storage, each action of `sync_in_doubt` is checked on the device (by key when known before write, or by content against unrecorded inventory objects for device-assigned persistent keys) and `sync_settle` settles what the last run left.
3. The hub stats and signs the keys named by `reads_needed`. The planner and log reader use the same inventory and signatures to identify files that changed on the device.
4. Each log is ingested when the target is set up, its marker verifies this storage (`!state.needs_adopting()`), and play reading is enabled. A log line that would match a changed file is archived as unmatched. A target awaiting adoption keeps its pre-existing log for the first sync to baseline. The hub then plans the next sync.

An attached device needs a successful live read before a new preview can be saved. After a failed read, library and settings changes leave a consumed preview absent until a successful read or detachment. During shutdown the hub signals its device workers before joining them. A mounted inventory checks for cancellation during directory enumeration, including the walk that supplies its first page.

The preview is kept in `server.db` (`sync_plan`, `sync_plan_action`), and its `AUTOINCREMENT` `id` is `planRevision`: unchanged-fingerprint saves update in place, while changed saves, `devices.resolve`, and run consumption delete the row so the next save advances `planRevision`. Last-known `room` and per-rule `wanted` counts are cached alongside in `sync_target_cache` so `devices.get` stays steady while no `sync_plan` row exists (during runs and post-run reads). A device that is away is planned from its records (`Seen::as_recorded`). Choices on conflicts are kept beside it in `sync_choice`: they outlive a plan, and each counts only while the device's file is the one it was made on and the `sync_object` row it is of is open. Carrying a choice out ends that row in the transaction that records it as done, so no choice is carried out twice, whatever else in its run failed and wherever the server stopped.

A read starts a sync by itself where the settings ask for one (`onConnect` as a removable device is attached, `onLibraryChange` as the library changes), the target is set up, its marker needs no beginning again, and `breakers` finds nothing. A folder synced on a library change is read again first, since others write to it.

### Sync runs

`devices.sync` checks the plan's revision, `check_adopt` and the cut, queues a `devices.sync` job and answers with the run, whose ID is made from the job's (`step_command`). The job worker claims it and hands it to a thread of its own (`run::start_run`), once the run is its device's (`Device::starting`), so that a job that fails at once lets go of the device. The run checks all of it again on what it reads.

| Step | What is done |
|---|---|
| Open | `open_sync_run`, under a command ID made from the job's. A second open run of a target is refused. |
| Read | A read as above, in the session the run writes in. Each log ingestion records the new line count on the open run in the same transaction, including when preflight subsequently refuses the plan. |
| Plan | The plan is recomputed in memory against live state; preflight checks `log_too_long`, `begin_again`, and `does_not_fit`, then atomically deletes `sync_plan` matching `(target_pid, plan_revision, inputs_hash)` (`consume_sync_plan`) while upserting `sync_target_cache`. Refusals end the run as `not_started` without overwriting `last_sync`. A target that is new is set up now that its plan stands, with its unmanaged files recorded (`sync_unmanaged`) before anything on it changes, and the actions are frozen into `sync_action`. |
| Begin again | With `beginAgain`: any pre-existing play log is baselined as raw bytes with zero observations regardless of `readPlays` (`baseline_device_log`), then the old epoch ends with every record in it and a new one begins in the library, then the marker is written. A folder's new root is expected in `server.db` first (`expect_sync_root`), by which `sync_folder` finds the folder if the server stops before it is bound. |
| Copy | `clear_partial`, then `sync_close` for what the plan ends, then each window. |
| Finish | `flush`, `clear_sidecars`, the marker's text recorded as `expected_marker`, the marker, the outcome. |

A window is at most `SYNC_WINDOW` transfers, made by `TranscodePool::prepare_window`, or 32 removes. `sync_window` records what became of the window before and marks this one `issued`, with what each action may destroy and what it must leave, in one transaction; the device is asked only then. As its window is made and again just before each remove, `sync_master` looks for its master: a file whose master cannot be reached or is another file is kept, and one whose master is gone is a conflict unless a person chose.

A sync keeps enough encodes running to feed device writes while leaving workers available for other devices and server work. It compares the audio still to encode with the time to write the next files, two per pool worker, including cached and passthrough files. It starts with the target’s saved `write_bps` or the driver default and uses this run’s measured rate after at least 8 MiB of timed writes.

One warmer keeps a rolling queue of uncached tracks, two copy windows plus two tracks per budgeted worker. It admits the next encode as soon as a slot opens, including while the current window is being written. Each window extends the queue past the last track already submitted. If a later window reaches a pending encode, the runner adds one worker of headroom to its estimate for the rest of the run, up to the pool size. Reducing the budget lets active encodes finish.

A verb that fails is not taken at its word: the paths it was about are looked at and `settle` says what became of the action. A file is read whole there only where its signature is the one that was meant. `Detached`, or a path that cannot be read, leaves the window issued and ends the run as `cut_off`. An add that finds no room leaves the adds after it, those of its own window too, so that the last of what is wanted goes without. Five systemic prepare or device write failures in a row end the run. An unreadable or changed master, an audio format the encoder cannot accept, and a path conflict leave the count alone. Each completed action, including a removal, resets it. A run that came to its end with anything not done is `failed_in_part`; its job succeeds and its marker names it, which `sync_marker` takes for a run that finished. A run that came to its end takes the place of the rows of the runs before it, but for what is in doubt and for a conflict on a file that is still recorded and that it has no conflict of its own for: that file is signed again before every plan.

- **Stop** (`jobs.cancel`): the put under way is given up and its `.part` deleted, what was not asked for is recorded as not done, and the run closes as `stopped`.
- **Server stop:** the same, as `cut_off`, with the job failed.
- **Server start:** before a device is tended or a job is claimed, `close_open_sync_runs` closes every open run, `stopped` if its job was asked to stop and `cut_off` otherwise, and `fail_jobs_left` ends every sync's job that has not ended.
- **Eject** claims the disk (`Core::hold_disk`) with every device on it: until it is over, no device on that disk is found or claimed, one that a look finds meanwhile included, and a look that began before it was over says nothing is there. Where the disk of any attached device cannot be told, one that is not listed just now included, it is refused as `disk_unknown`. It then closes the session with `Close::Eject` and answers once the host has. The command's receipt in `server.db` is written first and says that it was begun, in which boot and at which arrival of the device (`Eject`), and what it came to takes its place and stays. A command that was cut short is done where the device is away when it is sent again; where it is attached and may have come again since, it is refused as `attached_again`, from then on.
- **Forget** ends the epoch and the records in the library, then removes the marker of a device that is attached.

`DevicesRun` is how a server reaches devices. `serve` gives it the machine's volumes (`SystemVolumes`), unless `RITORNEL_TEST_NO_VOLUMES` is set, as the tests that start the program set it. Integration tests give it volumes of their own and a `RunHook`, which holds a run at a `RunPoint` or ends it there as a crash would.

## Transcode cache

See [Transcoding](transcoding.md) for profile configuration, verification commands and download routes.

`TranscodeCache` keeps encodes in `cache/transcodes/`. Each file lives under the first two hex digits of its BLAKE3 key, which identifies the audio hash scheme and digest, encoder build, profile, and applied DSP inputs. A tagged copy is not kept: it is made for one transfer, in a folder of its own under `cache/tmp/`, and goes when the transfer and the last of its readers have ("Prepared transfers" in [Transcoding](transcoding.md)). Changing the title or cover reuses the encoded audio. The `cache/packaged/` folder that earlier versions kept copies in is removed when the cache opens, at every start until it is gone.

A producer works in a private `transcode-*.part` directory under `cache/tmp/`. It finishes and syncs the file before the cache writer renames it and records its exact byte count, full BLAKE3 digest and sampled digest. The sample covers up to one MiB at each end, hashing overlapping bytes only once. The index and pins live in `server.db`. Opening the cache under the data-directory lock removes abandoned staging and transfer folders and pins from previous runs, forgets missing files and encodes in a codec this version does not know (removing their files by key), and removes unindexed files left by an interrupted publication.

A hit updates the index and acquires the caller’s pin in one transaction. The cache leaves file modification times alone. Room is made before an encode is published, by removing unpinned encodes in least-recently-used order, so the cache stands over its byte budget (10 GiB by default) only by the encodes in use at that moment. Releasing a pin retries eviction. The byte budget applies separately from `cacheBytes`, which covers pulled masters. The cache keeps the last measured size for up to 65,536 recently evicted keys.

Each server owns one `TranscodePool`. Its dedicated threads start on demand, up to one fewer than the available cores, with a minimum of one. `encode_batch` and `prepare` admit work as threads become available, and `encode_batch_limited` has no more of its batch under way at once than its caller says. Workers check a master against its scanned file facts and pipe decoded PCM straight into the encoder. Another track can encode while a copy of a completed one is being tagged. The cache serializes pin changes, renames and eviction with a publication lock. Master reads, encoding, tagging and hashing run concurrently outside that lock, and all file operations run outside SQLite transactions.

Concurrent requests for one key await a shared result. Each caller can cancel its job or drop its wait. The last waiter to leave signals the worker to stop and the encoder supervisor kills and reaps its child. A retry waits for that attempt to leave the key before taking a worker. `encode_batch` hands over what came of each item as it is known, and one that fails says nothing of the others. An encode is held until what was handed over is dropped. A separate cache thread handles lookups and deferred pin releases while all encoder workers are busy. Callers sharing a flight share its pin until the last lease drops.

## Storage split

Two WAL-mode SQLite files cannot commit atomically together, so state lives in the file whose transaction must commit it: everything that follows a library to another machine lives in `library.db`, and everything describing this specific machine lives in `server.db`.

| State | File | Why |
|---|---|---|
| Catalog, evidence, audio assets, roots, history, ratings, rebuildable projections and FTS search index | `library.db` | Library scope; projections commit in the same transaction as their sources |
| `library_meta` (library ID, hub server ID, epoch, revision counter) | `library.db` | Identifies the library and the single server allowed to write it |
| `server` (registry of known servers) | `library.db` | Referenced by roots, history endpoints, and the hub pointer |
| `library_revision` and `library_command` | `library.db` | Revision log and command idempotency receipts must commit with the library write |
| Library settings (policy/rule versions, metadata source ranks) | `library.db` | Must follow the library if moved to another hub |
| `server_identity` (this server's UUIDv7 and Ed25519 key), local role record, local root paths (`root`) | `server.db` | Machine-local identity and filesystem paths |
| Client `session` rows, `service_session` tokens | `server.db` | Local authentication and external-service credentials |
| Each player's queue, session and `listen_staging` rows, by `player_pid` | `server.db` | Machine-local playback state |
| `command_receipt` (server-local commands), `job`, `outbox`, `server_setting` | `server.db` | Local durable work and delivery queue |
| `transcode_entry`, `transcode_pin`, `transcode_size` | `server.db` | Local transcode cache index, in-flight pins, and size estimates |
| `sync_plan`, `sync_plan_action`, `sync_target_cache`, `sync_choice`, `sync_eject`, `sync_eject_open`, `sync_root` | `server.db` | Local sync previews, cached room/rule totals, conflict choices, eject state, and folder path bindings |

`library.db` records the server ID allowed to write it (`library_meta`). Startup verifies the hub pointer and library ID on a read-only connection before opening `library.db` for writing, so a refused library is left byte-for-byte untouched—neither switching journal mode nor running migrations. Every file location is stored as a named root plus a relative path, while the root's absolute path lives only in that server's `server.db`.

## SQLite

Both stores open SQLite through `crates/ritornel-engine/src/sqlite.rs`:

- **Pinned bundled SQLite.** `ritornel-engine` links the bundled SQLite from its pinned `rusqlite` and asserts `SQLITE_VERSION` (`"3.54.1"`) at startup, refusing to open under any other version (well above the 3.51.3 floor that fixed SQLite's WAL-reset bug).
- **One writer thread per database.** Each database has exactly one read-write connection owned by a dedicated writer thread (`Writer`). Writes run as closures sent to that thread, ordering mutations without application locks. On clean close, after readers close, the writer runs `PRAGMA wal_checkpoint(TRUNCATE)`.
- **Read-only reader pool.** Each database keeps `READERS = 4` `SQLITE_OPEN_READ_ONLY` connections (`Reader`) so concurrent UI queries (list windows, cover lookups) run beside the writer without blocking each other.
- **Connection pragmas.** Every connection sets `foreign_keys = ON`, `busy_timeout = 5000`, and `temp_store = MEMORY`, sets `SQLITE_OPEN_NO_MUTEX` (each connection is used from one thread or behind a `Mutex`), and leaves out `SQLITE_OPEN_URI` so file paths are never interpreted as URIs. A file-backed writer checks the recorded migration versions and checksums before changing the journal mode. File-backed write connections require `journal_mode = WAL` and set `synchronous = FULL` so acknowledged commits survive power loss. Tables are `STRICT`.
- **Batched writes.** Bulk operations such as scans commit in batches (500 files per transaction) so `synchronous = FULL` pays one sync per batch rather than per row.
- **External inspection.** Nothing else opens either database for writing while the server runs; manual inspection uses `sqlite3 -readonly`.

### Migrations

Migrations (`crates/ritornel-engine/src/migrate.rs`) are append-only numbered SQL files applied in order on the writer connection and recorded in `schema_migration` with each file's SHA-256 checksum.

- A migration on `main` is never edited: startup refuses a database if any applied migration's checksum differs, or if the database's schema version is newer than the binary understands. Because shipped migration files are immutable, historical doc-path comments inside them stay frozen as written.
- `0005_multi_player` (`server.db`) gave every queue entry, session and staged listen to the server's own player, whose ID is the server's. A queue or session with no `server_identity` row to give it to stops the migration with nothing changed.
- Before applying pending migrations to a non-empty database, the server takes a pre-migration snapshot (to `--backup-dir` if configured, otherwise `<data-dir>/backups/`).
- Every table in `library.db` carries a `rev` column (verified by test in `schema_snapshot.rs`), except `schema_migration` and the rebuildable FTS5 `search_text` table.

## Commands, receipts, and revisions

Ritornel uses ordinary SQLite tables with idempotent command receipts, an outbox, and a per-transaction revision counter—not an event-sourced log.

- **Library commands (`LibraryStore::write`):** Every state-changing library command carries a client-minted `Command` (`id` + SHA-256 `Fingerprint` of method name and parameters). Inside one `library.db` transaction, the writer checks `library_command`: an exact hit replays the stored result without mutating state; the same ID with a different fingerprint is rejected; a miss advances the library revision counter, stamps the new `rev` on every inserted or modified row, logs a `library_revision` audit row, and writes the `library_command` receipt. Rejected calls write no receipt.
- **Server-local commands:** Mutations to `server.db` (such as queue edits) write their state change and `command_receipt` in one `server.db` transaction. Idempotency never spans two files. `prune_receipts` removes server-local receipts older than 30 days by the server wall clock after both stores finish startup migrations and after every 256 new receipts. After pruning, retrying the command can apply it again. Receipts for active jobs, a hub’s pending moves and the source’s retained queue snapshot survive until that work finishes. Each player keeps the receipt of the latest handoff loaded into it, named in `server_setting` as `handoff.load.<player>`, because an offline hub can return and ask whether that load arrived. The hub resolves a pending load before sending another to that player.
- **Events are post-commit hints:** Change notifications emitted over WebSocket are sent only after commit. A reconnecting client compares its last seen library revision against the server's and refreshes state rather than trusting event delivery.

## Jobs and outbox

- **Outbox (`outbox` in `server.db`):** Side effects run after commit from an outbox keyed by `(kind, dedupe_key)`. When playback finishes a track, one `server.db` transaction saves the listen and queues a `history.ingest` outbox row. The delivery worker ingests it into `library.db` (unique on endpoint + source key, so retries are harmless) and retries with bounded exponential backoff up to `MAX_BACKOFF_MS` (5 minutes). On a satellite the same worker delivers to the hub with `link.listen` over the satellite's own hub connection with the same 5-minute backoff ceiling, reschedules transient rows off async worker threads when the hub transitions from unreachable back to answering (`Core::reschedule_deliveries`), quarantines permanently rejected listens (`QUARANTINED_AT_MS`, stopping retries while keeping record health visible), and removes rows only once the hub has answered; a full pass of 100 makes the next pass due at once. `ritornel-server outbox` (`list`, `export`, `retry`, `discard`, taking the data directory lock while the server is stopped) provides a local escape hatch to inspect, export as JSONL, retry, or discard stuck or quarantined outbox listens. Once a stop's grace for the hub has run out, a pass ends before its next listen and leaves the rest staged and due for the next run; one whose answer was cut short is sent again then, and the hub, keyed on the listen's ID, takes it once.
- **Jobs (`job` in `server.db`):** Long-running work (such as library scans and Last.fm syncs) runs on a dedicated worker thread (`apps/server/src/jobs.rs`) independent of any connected client. Active jobs are deduplicated by `(kind, dedupe_key)`, claimed under the server's `boot_id`, and save progress counters about once per second (`SAVE_EVERY = 1s`). A command that asks more of an active job than it does (`ServerStore::start_job_upgrading`, as a full Last.fm sync asked for during an incremental one) rewrites the job's params: a queued job is claimed with them, and a running one that would succeed under the params it ran with is left running and runs again under the new ones (`ServerStore::finish_succeeded_job`), the check and the end in one transaction. One asked of a job being cancelled is refused (`Error::JobEnding`) before any receipt is kept.
- **A sync of a device is the one job that does not run on the worker's thread:** it is claimed there and carried out on its own ("Sync runs" above), and it is never resumed.
- **No transactions across I/O:** The worker reads files or talks to external services without holding a database transaction, then commits each batch with a deterministic command ID derived from the job ID and step number.
- **Crash recovery and cancellation:** On startup, any job still claimed under a previous `boot_id` is requeued and resumes from its checkpoint; an already-committed batch is skipped via its command receipt, and a scan reads that step's counters back from the receipt, which its commit wrote, so none are lost when the crash came before the checkpoint was saved (`docs/internals/identity.md`, "Scanning and audio hashing"). Cancellation sets `cancel_requested_at_ms` and updates the server's active-cancel set after `cancel_job` commits and before it returns; each job write checks its `JobCancel` handle inside `BEGIN IMMEDIATE` before mutating the library (and a dry run checks it under the staging lock before writing `report.json`), so a cancel acknowledged before a write begins rolls back with nothing written. Once a transaction passes that check it commits atomically; committed steps remain, and `ServerStore::finish_job` never turns a cancelling job into `succeeded`.

## Record health

`crates/ritornel-engine/src/record_health.rs` reports whether listening history ingestion or scrobbling is failing, surfaced through `ritornelctl status` and Settings:

- **Failing deliveries (`failing_deliveries`):** `history.ingest` outbox rows that have failed at least once (earliest timestamp, count, latest error).
- **Failing import jobs (`failing_jobs`):** Failed `lastfm.sync` jobs for an account since its last succeeded job (cleared as soon as a subsequent import succeeds).
- **Refused service session (`session_refused`):** When Last.fm has refused the stored session key, recorded from the first refusal until a new sign-in.
- **Lost scrobbles (`lost_scrobbles`):** `history_delivery` rows in `unknown`, `withdrawn`, or `refused` state after the active dismissal revision whose play was not subsequently corroborated by an imported echo from the same account, other than `unknown` ones an import found missing, which wait to be sent again to the account signed in and scrobbling.
- **Monotonic dismissal (`record.dismiss` / `ritornelctl status --dismiss`):** Stores the dismissed library revision and the last 64 command IDs in `server_setting` (`record.dismissed`). A dismissal never moves backwards and ignores replayed command IDs so late retries cannot hide newer problems.

## Configuration and logging

Settings resolve in order: **CLI flag → `RITORNEL_*` environment variable → `config.toml` → default** (`apps/server/src/config.rs`).

`config.toml` holds only what the server needs as it starts (`#[serde(deny_unknown_fields)]` rejects unknown keys so typos fail loudly):

| Setting | Flag | Env var | Default |
|---|---|---|---|
| Listen address | `--listen` | `RITORNEL_LISTEN` | `127.0.0.1:4747` (fallback: OS port); or `private:<port>` |
| Log level | `--log-level` | `RITORNEL_LOG_LEVEL` | `info` |
| Backup folder | `--backup-dir` | `RITORNEL_BACKUP_DIR` | None (backups disabled until set) |
| Server name | `--name` | `RITORNEL_NAME` | None (the stored name, or the computer's in place of the default) |
| Transcode workers | `--transcode-workers` | `RITORNEL_TRANSCODE_WORKERS` | Available cores minus one, minimum one |
| Transcode cache budget | `--transcode-cache-size` | `RITORNEL_TRANSCODE_CACHE_SIZE` | `10 GiB` |
| Named encoder profiles | `--transcode-profiles` | `RITORNEL_TRANSCODE_PROFILES` | Built-in profiles |
| Cache of masters a satellite pulls | `--cache-size` | `RITORNEL_CACHE_SIZE` | `2 GiB` |
| Player volume curve (`cubic` or `log`) | `--volume-curve` | `RITORNEL_VOLUME_CURVE` | `cubic` |

The name setting is described under "Server name" above.

### Settings

`server.settings` reports the settings of the server called, each as a `Setting`: its value and `setBy`, what gave it (`SetBy`: `default`, `file` for `config.toml`, `environment`, `flag`, or `call`). It covers the name, the stay-awake policy (`awake`), the cache size (`cacheBytes`), where it is set to listen (`ListenOn`: the network and the port it is set to take, not the one the system picked), the log level and the backup folder (`ServerSettings` in `crates/ritornel-contract/src/settings.rs`, answered in `apps/server/src/dispatch/settings.rs`). `ritornelctl settings` prints it.

- **Where a start-up setting came from is kept.** `config::resolve` records each setting's `Origin` in `Origins`, which `serve` hands the run (`Run::origins`). A setting nothing gave is the default. The name a server already had, or took from its computer, is reported as the default when no setting gives it at this start.
- **Only the stay-awake policy is changed by a call.** `server.setSettings` takes the settings to change, each optional, and refuses one that names none. The change and its receipt are written in one `server.db` transaction (`ServerStore::change_once`), the same command sent again changes nothing, and the server follows the new policy at once. A policy a call stored is reported as `call`, even when it equals the default. The other settings are given as the server starts and hold until it starts again.
- **Each server answers its own.** A satellite answers both calls itself and never forwards them, so they read and change the satellite's settings. Both are kept from a link session, so a satellite can neither read nor change its hub's.
- **A library has settings too.** `library.settings` and `library.setSettings` take the same shape for the library's own settings, kept with the library on its hub, so a satellite forwards both. Its one setting so far is `lookups`, whether MusicBrainz may be asked about its discs, one album or folder at a time when `corrections.lookup` asks (["MusicBrainz lookups" in `docs/internals/corrections.md`](corrections.md#musicbrainz-lookups)).

`--data-dir` / `RITORNEL_DATA_DIR` selects the data directory before `config.toml` is read, and `--output` (`default`, `null`, `none`) selects the audio output mode. All other persistent settings live in `library.db` (library-wide) or `server.db` (machine-local).

Logs (`apps/server/src/logs.rs`) write daily-rotated JSON lines under `<data-dir>/logs/`, stamped with `boot_id` and correlation IDs where applicable, without logging secrets. `ritornelctl status` reports server/contract/SQLite/schema versions, role, library revision, free disk space, advertised hub routes when listening privately, any coarse windowed `audioProblem` note, log path, backup configuration, watch state, and record health.

At startup and on the first log entry of each new UTC day, the server prunes `server.YYYY-MM-DD.jsonl` files. It keeps the current day and the previous 13 days, then removes the oldest closed files until server logs occupy at most 100 MiB. The active file is kept even if it exceeds the limit. After logging starts, a panic records its payload, thread, source location and backtrace in the server log and on standard error.

### Runtime and log diagnostics

- **On-demand runtime snapshot (`inspect.runtime` / `ritornelctl inspect runtime`):** Answered in `apps/server/src/dispatch/inspect.rs` (`status:read`, `server:manage`), holding the `stores` lock only briefly to read outbox depths so filesystem walks never hold it. Returns monotonic process uptime, version, contract version, outbox depths (`pending`, `ready`, `quarantined` from `ServerStore::outbox_depths`), bounded data-directory storage breakdown (`StorageStatus`: `availableBytes`, `totalBytes`, `libraryDbBytes`, `serverDbBytes`, `cacheBytes`, `localBackupsBytes` covering `<data-dir>/backups` only—never an external `backup_dir` or music roots—`logsBytes`, and `truncated`), an optional audio section combining `AudioTelemetry` (`apps/server/src/playback.rs`) with an in-memory, zero-I/O read from `Player::output_runtime` (since-boot counts and last-seen timestamps for `underruns`, `underrunFrames`, `lateCallbacks`, `streamErrors`, `badPackets`, and `droppedCallbackEvents`, active output spec and ring fill when open, and `problem`), and on satellites an optional link section from `HubCache::pull_metrics` and `Uplink::metrics` (last and worst master-pull bytes and duration, playback cache hits/misses, cached audio entries/bytes, link reconnect count, and last `link.ping` RTT). On a hub, passing `serverId` (or `--on <machine>` in `ritornelctl`) routes the call to the named satellite over its presence socket (`Core::call_satellite`) without holding the stores lock.
- **Bounded remote log tail (`server.logs` / `ritornelctl logs`):** Reads recent structured entries from `server.YYYY-MM-DD.jsonl` (`logs::tail` in `apps/server/src/logs.rs`, gated on `status:read`, `server:manage`, and `folders:manage` because logs can contain host paths) and returns them in chronological order (oldest to newest). Enforces a default limit of 100, a maximum of 500, a 2 MiB reverse-read scan cap, a 64 KiB single-entry cap (skipping oversized entries with `truncated: true` so they cannot hide older lines), and a 512 KiB response payload budget (`truncated: true` when capped or on read errors), with optional `minLevel`, `sinceMs` (stopping cleanly without false truncation), and hub-to-satellite `serverId` routing. Missing or empty `logs/` directories return an empty list. Both `inspect.runtime` and `server.logs` are excluded from `from_a_link`, so a satellite's link session cannot read hub logs or runtime diagnostics.

## Build identity

The server, `ritornelctl`, and the desktop app each run `crates/ritornel-build` from their Cargo build script. A clean checkout tagged `v0.1.0` reports `0.1.0` when that is the package version. Three commits later it reports, for example, `0.1.0+dev.3.a1b2c3d4`. SemVer build metadata does not affect version precedence. Tracked edits append `.dirty`, including on the tag itself (`0.1.0+dev.0.a1b2c3d4.dirty`). Untracked files do not count.

A development build omits the distance if the package tag is missing or unreachable, if a shallow checkout cannot supply full history, or if any other `v*` tag points at HEAD. The commit is the first eight lowercase hex digits of the SHA, or `unknown` if the SHA is unavailable or invalid.

For sandboxed builds, a nonempty `RITORNEL_BUILD_COMMIT` supplies the SHA and disables Git discovery. `RITORNEL_BUILD_TAG` names the release tag, and `RITORNEL_BUILD_DISTANCE` gives the number of commits since that tag. A matching tag with no distance means an exact tag. A commit alone gives `0.1.0+dev.a1b2c3d4`. Set `RITORNEL_BUILD_DIRTY` to `1` for tracked edits or `0` for a clean tree (the default). With an empty or unset commit, Git supplies all inputs.

The helper emits `RITORNEL_VERSION_DISPLAY`, `RITORNEL_VERSION_COMMIT`, and `RITORNEL_VERSION_DIRTY` (`0` or `1`). The display version appears in both command-line programs' `--version`, the server's startup log, `server.hello` from each client or satellite, the backup manifest's `serverVersion`, and the desktop About panel. The server reports it in `server.status`, which supplies the server version shown by clients. Last.fm and MusicBrainz HTTP user agents and the Spotify import reader identifier use the plain package version.

Cargo watches all four build inputs. When Git supplies the inputs, Cargo also watches the worktree's HEAD reflog and the common repository's packed refs and tags directory when they exist. Editing a tracked file alone can leave the cached dirty flag stale. Fresh builds read the current tree, and install or CI scripts can pass explicit build inputs for a reproducible stamp. `mise run build-version`, part of `mise run check`, requires the root workspace and desktop package versions to match and checks every exact `v*` tag against that version.

## Workspace and tooling

- **One-way dependencies:** Enforced by `scripts/check-deps.py` in `mise run deps` (see [`ARCHITECTURE.md`](../../ARCHITECTURE.md)).
- **Thin binary over library:** `apps/server` exposes a library crate (`ritornel-server`) beneath a minimal `main.rs`, allowing integration and contract tests to run a real listener in-process with injected clocks, entropy, and fake media sessions.
- **Authoritative toolchain pins:** `rust-toolchain.toml` pins the Rust toolchain; `mise.toml` enables `idiomatic_version_file_enable_tools = ["rust"]` so `mise` reads `rust-toolchain.toml` without overriding it, and pins `python`, `conda:ffmpeg`, `aqua:EmbarkStudios/cargo-deny` and `aqua:nextest-rs/nextest/cargo-nextest`.
- **One `mise run check` on every system:** The checks that are not Cargo's (`scripts/check-deps.py`, `scripts/check-test-sleeps.py`, `scripts/check-build-version.py`, `scripts/check-contract.py` with its own test `scripts/check-contract-tests.py`, and `scripts/check-docs.py`) are Python scripts run with the Python `mise.toml` pins, so `mise run check` runs the same code on macOS, Linux and Windows, where `mise` runs tasks through `cmd.exe`. Only `desktop:check` has a Windows form of its own (`run_windows`, `scripts/desktop.ps1`), since building the desktop app differs there. The scripts read files and Git's output as UTF-8 and report paths with `/` on every system.

## Testing

- **In-memory engine & pure domain tests:** `ritornel-domain` runs pure unit and property tests with no I/O; `ritornel-engine` opens `ServerStore` and `LibraryStore` in SQLite's shared `memdb` VFS with injected `Clock` and `Entropy`.
- **In-process contract & process tests:** `apps/server/tests/` exercises the real HTTP/WebSocket listener in-process and spawns the real `ritornel-server` binary to test lock contention, crash/kill recovery, and owned shutdown.
- **Tests that do not depend on timing:** a test waits on an event or a condition, with a deadline only as a backstop; the rules are in `AGENTS.md`, and `scripts/check-test-sleeps.py` (`mise run sleeps`) fails a sleep in test code that has no `// sleep:` comment saying why no event will do. Scratch folders come from `tempfile`, and nextest's `ci` profile ends a test still running after five minutes, so a stuck test fails with its output.
- **Schema & contract snapshots:** `mise run schema` and `mise run contract` regenerate `schema/{library,server}.sql` and `contract/contract.{ts,json}`; tests in `mise run test` fail if either snapshot drifts. Saved database dumps under `crates/ritornel-engine/saved/` test forward migrations.

The GitHub Actions workflows that run these checks are described in the comments of `.github/workflows/` and summarised in [`CONTRIBUTING.md`](../../CONTRIBUTING.md).

## Decisions

- **Single server binary owns all storage and I/O.** Keeping `ritornel-engine` and `rusqlite` out of every client enforces the server boundary at compile time and prevents competing writers.
- **`ritornelctl` never opens SQLite directly.** All ordinary commands go through the running server's contract so locking, receipts, revisions, and live events stay consistent.
- **A run of a device is closed at every start and never resumed.** What it stood on, an inventory of a session, is gone with the process. What it left is one window, which the device itself settles.
- **Two SQLite files rather than one.** Separating `library.db` from `server.db` lets a library move cleanly between machines without carrying machine-local keys, paths, or queues, while keeping every atomic transaction inside one file.
- **Ordinary tables with receipts and revision stamps, not event sourcing.** Durable domain facts are already stored as append-only evidence with tested rebuilds; a parallel generic event log would duplicate existing append-only evidence.
- **`synchronous = FULL` on both WAL databases.** Pays one sync per committed batch so acknowledged writes and staged listens survive power loss.
- **Typed settings, each with what gave it.** `server.settings` answers with a struct of named settings rather than a bag of keys, so `contract.ts` and `ritornelctl settings` carry every setting the day it is added, and a person can tell a value they chose from one a start-up setting forces.
- **Backups live outside `<data-dir>` and run beside the writer.** Putting backups on a separate path prevents losing the backup with the data directory, and running `VACUUM INTO` on a separate read-only connection keeps playback uninterrupted.
- **A backup folder belongs to one data directory, known by its path.** A copy of a data directory has the same settings and the same server and library IDs as the original, so keying the folder by ID would let a scratch copy mix its backups, including automatic pre-migration ones, into the original's. The path is the one thing a copy cannot share, and a plain text file holding it gives a moved or restored data directory a one-line way to take its folder over.

## Later

- **Hub handoff:** Moving `library.db` to another server using the `library_meta` hub pointer/epoch and `server` registry already in the schema.
- **Scheduled backups and retention pruning:** Extending the `--backup-dir` backup runner to run on a schedule and prune older backup folders.
- **HTTP health reporting:** Surfacing `record_health` state on the existing HTTP health route for unattended hub monitoring.
