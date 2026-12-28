//! The bounds a running server keeps: how much it serves at once, and how
//! long it waits. Each is here because without it something outside the
//! server could make it wait or grow for ever.

use std::time::Duration;

/// How many HTTP connections are served at once. A connection costs a file
/// descriptor and memory before any credential is checked, so their number
/// has a bound. One owner's programs need a handful: a page asks for a few
/// covers at a time, and each program makes one request to find the
/// server. A connection that becomes a socket stops counting here and
/// counts as a session.
pub const MAX_CONNECTIONS: usize = 128;

/// How many sessions are open at once, over sockets and in memory. One
/// owner has a session for each window, phone, command and agent. With
/// [`MAX_CONNECTIONS`] it keeps the server well inside the 256 file
/// descriptors a process on macOS gets by default.
pub const MAX_SESSIONS: usize = 64;

/// Maximum number of remote players one client session can watch.
pub(crate) const MAX_FOLLOWED_PLAYERS: usize = 64;

/// How many slow calls (`dispatch::is_slow_call`) one session may run
/// concurrently alongside its ordered calls.
pub(crate) const MAX_SESSION_SLOW_CALLS: usize = 6;

/// How many slow calls (`dispatch::is_slow_call`) may run concurrently across
/// the whole server, including calls detached when a session closes. Keeps
/// slow work well below Tokio's blocking thread pool limit even if clients
/// disconnect and reconnect while slow calls are in flight.
pub(crate) const MAX_SERVER_SLOW_CALLS: usize = 32;

/// How many heavy reads (`dispatch::is_heavy_read`) one session may run beside
/// its ordered calls. The rest wait their turn.
pub(crate) const MAX_SESSION_HEAVY_READS: usize = 2;

/// How many heavy reads may use this server's databases at once. One fewer than
/// the connections a database has for reading, so that they never hold them
/// all: ordered calls, playback, covers and jobs share what is left.
pub(crate) const MAX_SERVER_HEAVY_READS: usize = 3;

/// How many heavy reads of one session may wait. The transport reads no more
/// frames until one of them starts, so a client cannot make the queue grow.
pub(crate) const MAX_WAITING_HEAVY_READS: usize = 32;

/// How long a connection has to send the whole head of a request, counted
/// from when the server starts waiting for one. It is also how long a
/// connection may sit between requests, so one that says nothing is closed
/// after this too. A program on this machine or this network needs
/// milliseconds.
pub const HEADER_WAIT: Duration = Duration::from_secs(10);

/// How long each bounded step of a stop waits before it ends what is left
/// (external player actors, HTTP listener drain, transport/media-target drain,
/// and phase-2 background/local actor teardown). A stop runs up to four of
/// these windows in sequence (20 seconds worst case, while owned-stop callers
/// kill after 15 seconds; docs/internals/server.md, "Shutdown and bounds");
/// calls already started and poisoned-player disposals are waited for without
/// a bound so nothing holding a store handle outlives `close_store`.
pub const STOP_GRACE: Duration = Duration::from_secs(5);

/// How long a socket ticket works for, counted from when it was made. A
/// program asks for one and opens its socket at once, on this machine, so
/// it is used within milliseconds. This is long enough for a program that
/// is slow to start, and short enough that a ticket which leaked is worth
/// nothing by the time anyone reads it.
pub const TICKET_LIFE: Duration = Duration::from_secs(10);

/// The longest a satellite waits for its hub to answer a call. The longest
/// call a client makes through a satellite, such as a history page, takes
/// a fraction of this on a hub, and a client that asks while the hub is
/// away hears so in seconds, not after its own wait runs out.
pub const HUB_CALL_WAIT: Duration = Duration::from_secs(8);

/// A hub gives a player four seconds to answer so a routed call can return
/// within the controlling satellite's eight-second [`HUB_CALL_WAIT`].
pub(crate) const PLAYER_CALL_WAIT: Duration = Duration::from_secs(4);

/// The longest a satellite waits for its hub to look an album's discs up
/// (`curation.lookup`): the hub asks MusicBrainz about each disc in
/// turn, a second apart, each request with a timeout of its own, so a
/// lookup can take far longer than any other call. `identification.choose`
/// waits its turn behind one, and `identification.search` and
/// `identification.editions` each wait for a request of their own.
pub(crate) const HUB_LOOKUP_WAIT: Duration = Duration::from_secs(600);

/// The longest a satellite waits for its hub to eject, forget, or probe
/// formats for a device: a system writes out what is waiting first, and a slow
/// card takes a while.
pub(crate) const HUB_DEVICE_WAIT: Duration = Duration::from_secs(90);

/// The longest a satellite waits for its hub to rewrite listening-history time
/// zones and rebuild derived date indexes (`history.setTimeZones`).
pub(crate) const HUB_REBUILD_WAIT: Duration = Duration::from_secs(120);

/// How long a pre-listen startup phase must run before `preparing.json` is
/// written, matching the desktop app's 250 ms `preparing.json` poll so brief
/// steps are skipped.
pub const PREPARING_DELAY: Duration = Duration::from_millis(250);

/// The bounds one server runs with. [`Default`] is what a server uses. A
/// test makes them small, so that it reaches one without opening a hundred
/// connections or waiting ten seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bounds {
    /// See [`MAX_CONNECTIONS`].
    pub max_connections: usize,
    /// See [`MAX_SESSIONS`].
    pub max_sessions: usize,
    /// See [`HEADER_WAIT`].
    pub header_wait: Duration,
    /// See [`STOP_GRACE`].
    pub stop_grace: Duration,
    /// See [`TICKET_LIFE`].
    pub ticket_life: Duration,
    /// See [`HUB_CALL_WAIT`].
    pub hub_call_wait: Duration,
    /// See [`PREPARING_DELAY`].
    pub preparing_delay: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            max_sessions: MAX_SESSIONS,
            header_wait: HEADER_WAIT,
            stop_grace: STOP_GRACE,
            ticket_life: TICKET_LIFE,
            hub_call_wait: HUB_CALL_WAIT,
            preparing_delay: PREPARING_DELAY,
        }
    }
}
