//! Watching the hub's folders, so that new, changed, moved and removed
//! files reach the library without a scan by hand, and new or changed
//! artist pictures without an import by hand. See "Watching" in
//! docs/internals/identity.md.
//!
//! One async task watches every music root and picture folder through the
//! system: FSEvents on macOS, inotify on Linux, and ReadDirectoryChangesW on
//! Windows. Once a folder's changes settle it queues the ordinary scan job for
//! a music root, which reads only what changed and writes nothing when nothing
//! did, or runs a picture folder's re-import on Tokio's blocking pool so the
//! watcher keeps hearing events and queueing scans. A timer rescans as well,
//! for folders the system says nothing about, such as a network share, and for
//! what changed while the hub was not running. Only the hub watches: it is
//! the library's one writer.

use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ritornel_contract::{AutoRun, AutoTrigger, Id, JobState, WatchState, WatchedKind};
use ritornel_engine::folder_id;
use tokio::sync::mpsc::error::{TryRecvError, TrySendError};
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{error, info, warn};

use crate::dispatch::{Core, lock};

/// How long a folder's changes must have stopped before it is rescanned:
/// long enough for a copy of an album to finish, short enough to feel
/// prompt.
pub(crate) const QUIET: Duration = Duration::from_secs(4);

/// The longest a rescan waits while changes keep coming.
pub(crate) const LONGEST: Duration = Duration::from_secs(60);

/// How long after the last scan of a root ended the timer scans it again.
pub(crate) const RESCAN_EVERY: Duration = Duration::from_secs(6 * 60 * 60);

/// How long after the last scan of a root ended the hub, starting, scans
/// it again: what changed while it was not running is not seen otherwise.
pub(crate) const RESCAN_AT_START_AFTER: Duration = Duration::from_secs(60 * 60);

/// The longest the thread sleeps: how late the timer may be, and how often
/// a folder that went offline is looked for.
const IDLE: Duration = Duration::from_secs(60);

/// How many signals wait for the thread at most, and how many it takes in
/// before it acts on them. What finds the channel full is not kept: every
/// folder is rescanned instead.
pub(crate) const SIGNALS: usize = 4096;

/// A moment, by two clocks. The wall clock's time is what the status shows.
/// The monotonic one never runs back, as the wall clock does when it is
/// set, so it is what a folder's changes settle by, and what says whether a
/// running scan began after them: a clock set back never holds a rescan up,
/// nor passes a change over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Now {
    /// Unix milliseconds.
    pub(crate) wall_ms: i64,
    /// Milliseconds since this run was told how it watches.
    pub(crate) mono_ms: i64,
}

/// How this run watches.
#[derive(Debug, Clone)]
pub struct WatchRun {
    /// Whether this run watches at all. `serve` does; a server in a test
    /// does not unless it asks.
    pub on: bool,
    /// How long changes must have stopped before a rescan.
    pub quiet: Duration,
    /// The longest a rescan waits while changes keep coming.
    pub longest: Duration,
    /// For tests: no system watcher, and events come only from what the
    /// test hands in.
    pub injected: bool,
}

impl Default for WatchRun {
    fn default() -> Self {
        Self {
            on: false,
            quiet: QUIET,
            longest: LONGEST,
            injected: false,
        }
    }
}

impl WatchRun {
    /// Watching on, as `serve` runs.
    pub fn on() -> Self {
        Self {
            on: true,
            ..Self::default()
        }
    }
}

/// What reaches the watching thread.
#[derive(Debug)]
pub(crate) enum Signal {
    /// Something changed at these paths.
    Changed(Vec<PathBuf>),
    /// The system lost track of changes at or above these paths, or
    /// anywhere if it names none.
    Lost(Vec<PathBuf>, String),
    /// The system could not watch these paths, and says why. One inside a
    /// folder, such as a link that loops or a folder that cannot be read,
    /// leaves the rest of it watched, and would fail again if watched afresh.
    Unwatched(Vec<PathBuf>, String),
    /// Look again: the folders, the role or the setting may have changed,
    /// a scan or an import may have ended, or the server is stopping.
    Wake,
}

/// Where signals are sent to the watcher task. A signal that finds the
/// channel full is dropped and noted, so that no sender ever waits on the
/// task and what waits for it stays bounded.
#[derive(Debug, Clone)]
pub(crate) struct Signals {
    sender: Sender<Signal>,
    dropped: Arc<AtomicBool>,
}

impl Signals {
    fn new() -> (Self, Receiver<Signal>) {
        let (sender, receiver) = mpsc::channel(SIGNALS);
        let dropped = Arc::new(AtomicBool::new(false));
        (Self { sender, dropped }, receiver)
    }

    fn send(&self, signal: Signal) {
        // The task has gone only if the server is stopping.
        if let Err(TrySendError::Full(_)) = self.sender.try_send(signal) {
            self.dropped.store(true, Ordering::SeqCst);
            // Should the task have emptied the channel before the drop was
            // noted, this wakes it to take the note in.
            let _ = self.sender.try_send(Signal::Wake);
        }
    }
}

/// Takes in what reached the watcher task: the first signal, waiting up to
/// `wait` for it, then those already there, no more than `most` in all
/// ([`SIGNALS`] on the task), so that a storm of changes never keeps the task
/// from acting on what it heard. Whether any signal was dropped since the last
/// time comes with them. `None` once no one can send.
///
/// Cancel-safe: the only suspension point is the initial `recv()`, after which
/// buffered signals are drained synchronously.
async fn receive(
    receiver: &mut Receiver<Signal>,
    dropped: &AtomicBool,
    wait: Duration,
    most: usize,
) -> Option<(Vec<Signal>, bool)> {
    let first = if wait.is_zero() {
        match receiver.try_recv() {
            Ok(signal) => Some(signal),
            Err(TryRecvError::Empty) => None,
            Err(TryRecvError::Disconnected) => return None,
        }
    } else {
        match tokio::time::timeout(wait, receiver.recv()).await {
            Ok(Some(signal)) => Some(signal),
            Ok(None) => return None,
            Err(_) => None,
        }
    };
    let mut taken: Vec<Signal> = first.into_iter().collect();
    while taken.len() < most {
        let Ok(signal) = receiver.try_recv() else {
            break;
        };
        taken.push(signal);
    }
    Some((taken, dropped.swap(false, Ordering::SeqCst)))
}

/// What a folder is known by: its name, and whether it holds pictures. A
/// picture folder may have a music root's name, as when they are one
/// folder.
pub(crate) type Key = (String, bool);

/// A folder the hub watches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Folder {
    /// The root's name.
    pub(crate) name: String,
    pub(crate) path: PathBuf,
    /// A music root's source, or `None` for a picture folder.
    pub(crate) source: Option<Id>,
}

impl Folder {
    pub(crate) fn key(&self) -> Key {
        (self.name.clone(), self.source.is_none())
    }

    fn kind(&self) -> WatchedKind {
        match self.source {
            Some(_) => WatchedKind::Music,
            None => WatchedKind::Images,
        }
    }
}

/// Where the events come from.
pub(crate) trait Backend: Send {
    /// Starts watching a folder and everything under it. An error says
    /// why events are not available for it.
    fn watch(&mut self, path: &Path) -> Result<(), String>;
    fn unwatch(&mut self, path: &Path);
}

/// The system's watcher.
struct Native(notify::RecommendedWatcher);

impl Native {
    fn start(signals: Signals) -> Result<Self, String> {
        let handler = move |event| {
            if let Some(signal) = heard(event) {
                signals.send(signal);
            }
        };
        notify::recommended_watcher(handler)
            .map(Self)
            .map_err(|error| error.to_string())
    }
}

/// What the system's watcher said, as a signal, or `None` for a read.
fn heard(event: notify::Result<notify::Event>) -> Option<Signal> {
    use notify::event::{AccessKind, AccessMode, EventKind};
    Some(match event {
        Ok(event) if event.need_rescan() => {
            Signal::Lost(event.paths, "events were dropped".to_owned())
        }
        // Reads are not changes: the scan and the player open files all the
        // time.
        Ok(event)
            if matches!(event.kind, EventKind::Access(kind)
                if kind != AccessKind::Close(AccessMode::Write)) =>
        {
            return None;
        }
        Ok(event) => Signal::Changed(event.paths),
        // Out of watches for a folder made inside a root, and for whatever
        // else is made there: the root is watched afresh, which says so.
        Err(error) if matches!(error.kind, notify::ErrorKind::MaxFilesWatch) => {
            let why = error.to_string();
            Signal::Lost(error.paths, why)
        }
        Err(error) => {
            let why = error.to_string();
            Signal::Unwatched(error.paths, why)
        }
    })
}

impl Backend for Native {
    fn watch(&mut self, path: &Path) -> Result<(), String> {
        use notify::Watcher as _;
        self.0
            .watch(path, notify::RecursiveMode::Recursive)
            .map_err(|error| error.to_string())
    }

    fn unwatch(&mut self, path: &Path) {
        use notify::Watcher as _;
        // A folder that has gone may have taken its watch with it.
        let _ = self.0.unwatch(path);
    }
}

/// No watcher: every folder is watched, and nothing is ever said.
struct Silent;

impl Backend for Silent {
    fn watch(&mut self, _: &Path) -> Result<(), String> {
        Ok(())
    }

    fn unwatch(&mut self, _: &Path) {}
}

/// Where the system cannot watch: every folder is polled.
struct Unavailable(String);

impl Backend for Unavailable {
    fn watch(&mut self, _: &Path) -> Result<(), String> {
        Err(self.0.clone())
    }

    fn unwatch(&mut self, _: &Path) {}
}

fn ms(duration: Duration) -> i64 {
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

/// What an asked picture import is known by: which watching epoch asked for
/// it, and its number within that epoch. Both together survive watching being
/// turned off and back on, so a stale ask or answer never matches a newer one.
pub(crate) type ImportId = (u64, u64);

/// A folder as the thread keeps it.
#[derive(Debug)]
struct Watched {
    folder: Folder,
    /// The path with its links resolved, as FSEvents reports it.
    real: PathBuf,
    state: WatchState,
    detail: Option<String>,
    /// The first change not yet taken in, by the wall clock, for the status;
    /// the first and the last by the monotonic one; and what the first was.
    first_ms: Option<i64>,
    first_mono_ms: Option<i64>,
    last_mono_ms: Option<i64>,
    trigger: AutoTrigger,
    /// A rescan or an import is running that started before the changes:
    /// they wait for it to end.
    busy: bool,
    /// The picture folder's import asked for and not yet ended.
    importing: Option<ImportId>,
    /// The last import of a picture folder, which is no job.
    imported: Option<AutoRun>,
    /// When the folder was first found, by the monotonic clock. The timer
    /// leaves a new one alone a moment, as whoever added it may be about to
    /// scan it.
    seen_mono_ms: i64,
    /// Which folder was watched: its device and inode (on Windows, its
    /// volume and file index). A disk mounted again
    /// is another folder at the same path, and its old watch hears nothing.
    id: Option<(u64, u64)>,
    /// The system lost track of it: it is watched afresh at the next look.
    rearm: bool,
}

/// The system's watches: one for each path, however many folders share it,
/// and how many do. A music root may be a picture folder too, and the
/// system keeps one watch for a path, which one folder's unwatching would
/// take from the other.
struct Registry {
    backend: Box<dyn Backend>,
    held: BTreeMap<PathBuf, usize>,
}

impl Registry {
    /// Watches `path` for one more folder. `afresh` puts a new watch in
    /// place of the system's, which may have stopped hearing.
    fn watch(&mut self, path: &Path, afresh: bool) -> Result<(), String> {
        let held = self.held.get(path).copied().unwrap_or(0);
        if held == 0 || afresh {
            if held > 0 {
                self.backend.unwatch(path);
            }
            if let Err(why) = self.backend.watch(path) {
                self.held.remove(path);
                return Err(why);
            }
        }
        self.held.insert(path.to_owned(), held + 1);
        Ok(())
    }

    /// Lets go of `path` for one folder: the system's watch goes with the
    /// last, in which case this returns `true`.
    fn unwatch(&mut self, path: &Path) -> bool {
        match self.held.get_mut(path) {
            Some(held) if *held > 1 => {
                *held -= 1;
                false
            }
            Some(_) => {
                self.held.remove(path);
                self.backend.unwatch(path);
                true
            }
            None => false,
        }
    }
}

/// Watches a folder that is there, or says why it cannot be. `afresh`, as
/// in [`Registry::watch`].
fn arm(registry: &mut Registry, watched: &mut Watched, afresh: bool) {
    watched.real =
        std::fs::canonicalize(&watched.folder.path).unwrap_or_else(|_| watched.folder.path.clone());
    watched.id = folder_id(&watched.folder.path);
    watched.rearm = false;
    match registry.watch(&watched.folder.path, afresh) {
        Ok(()) => (watched.state, watched.detail) = (WatchState::Watching, None),
        Err(why) => {
            warn!(
                root = %watched.folder.name,
                error = %why,
                "a folder cannot be watched, and is rescanned on a timer alone"
            );
            (watched.state, watched.detail) = (WatchState::Polling, Some(why));
        }
    }
}

impl Watched {
    fn mark(&mut self, now: Now, trigger: AutoTrigger) {
        if self.first_ms.is_none() || trigger == AutoTrigger::Lost {
            self.trigger = trigger;
        }
        self.first_ms.get_or_insert(now.wall_ms);
        self.first_mono_ms.get_or_insert(now.mono_ms);
        self.last_mono_ms = Some(now.mono_ms);
    }

    fn clear(&mut self) {
        (self.first_ms, self.busy) = (None, false);
        (self.first_mono_ms, self.last_mono_ms) = (None, None);
    }

    /// Whether `path` is this folder itself.
    fn is_root(&self, path: &Path) -> bool {
        path == self.folder.path || path == self.real
    }

    /// Whether `path` is strictly inside this folder.
    fn is_ancestor_of(&self, path: &Path) -> bool {
        [&self.folder.path, &self.real]
            .iter()
            .any(|root| path.starts_with(root) && path != root.as_path())
    }

    /// Whether `path` is a folder this one is inside: one removed, moved or
    /// mounted over takes this one with it.
    fn below(&self, path: &Path) -> bool {
        !path.as_os_str().is_empty()
            && [&self.folder.path, &self.real]
                .iter()
                .any(|root| root.starts_with(path) && root.as_path() != path)
    }

    /// Whether `path`, under this folder, is something a walk reads: a
    /// hidden name anywhere on the way is not.
    fn covers(&self, path: &Path) -> bool {
        [&self.folder.path, &self.real].iter().any(|root| {
            path.strip_prefix(root).is_ok_and(|rest| {
                !rest.components().any(|part| {
                    ritornel_engine::is_hidden_name(&part.as_os_str().to_string_lossy())
                })
            })
        })
    }
}

/// What the watching thread knows: the folders, and the changes each has
/// not yet taken in. It decides when; [`tick`] acts.
pub(crate) struct Watch {
    registry: Registry,
    folders: BTreeMap<Key, Watched>,
    /// Imports asked for and not yet handed to the thread that imports.
    imports: Vec<(ImportId, Folder, AutoTrigger)>,
    epoch: u64,
    next_import: u64,
    quiet_ms: i64,
    longest_ms: i64,
    /// Whether the hub's start has been looked at.
    started: bool,
    /// Where changes are never the library's: the server's own data
    /// directory, which it writes all the time, should it be in a root.
    skip: Vec<PathBuf>,
}

impl std::fmt::Debug for Watch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Watch")
            .field("folders", &self.folders)
            .finish_non_exhaustive()
    }
}

impl Watch {
    #[cfg(test)]
    pub(crate) fn new(backend: Box<dyn Backend>, run: &WatchRun) -> Self {
        Self::in_epoch(backend, run, 0)
    }

    fn in_epoch(backend: Box<dyn Backend>, run: &WatchRun, epoch: u64) -> Self {
        Self {
            registry: Registry {
                backend,
                held: BTreeMap::new(),
            },
            folders: BTreeMap::new(),
            imports: Vec::new(),
            epoch,
            next_import: 0,
            quiet_ms: ms(run.quiet),
            longest_ms: ms(run.longest),
            started: false,
            skip: Vec::new(),
        }
    }

    /// Takes no change under `path` for one.
    pub(crate) fn skip(&mut self, path: &Path) {
        self.skip.push(path.to_owned());
        if let Ok(real) = std::fs::canonicalize(path) {
            self.skip.push(real);
        }
    }

    /// Rearms a watched folder in place, propagating a failed replacement to
    /// any sibling folder sharing the same path.
    fn rearm_folder(&mut self, key: &Key) {
        let Some(watched) = self.folders.get_mut(key) else {
            return;
        };
        if watched.state == WatchState::Watching {
            self.registry.unwatch(&watched.folder.path);
        }
        arm(&mut self.registry, watched, true);
        if watched.state == WatchState::Polling
            && !self.registry.held.contains_key(&watched.folder.path)
        {
            let (path, detail) = (watched.folder.path.clone(), watched.detail.clone());
            // Replacing a shared path's system watch failed, so any sibling
            // folder at that path has no watch left either.
            for sibling in self.folders.values_mut() {
                if sibling.folder.path == path && sibling.state == WatchState::Watching {
                    (sibling.state, sibling.detail) = (WatchState::Polling, detail.clone());
                }
            }
        }
    }

    /// Takes the folders as they now are: watches new ones, forgets gone
    /// ones, and notices one that went offline or came back.
    pub(crate) fn refresh(&mut self, found: Vec<Folder>, now: Now) {
        let keys: Vec<Key> = found.iter().map(Folder::key).collect();
        let gone: Vec<Key> = self
            .folders
            .keys()
            .filter(|key| !keys.contains(key))
            .cloned()
            .collect();
        let mut unwatched_early = Vec::new();
        for key in gone {
            if let Some(watched) = self.folders.remove(&key)
                && watched.state == WatchState::Watching
                && self.registry.unwatch(&watched.folder.path)
            {
                unwatched_early.push(watched.folder.path);
                unwatched_early.push(watched.real);
            }
        }
        // Unwatching a child path on inotify can remove its descriptors from
        // a recursive parent watch too, so any watched ancestor is rearmed.
        if !unwatched_early.is_empty() {
            for watched in self.folders.values_mut() {
                if watched.state == WatchState::Watching
                    && unwatched_early
                        .iter()
                        .any(|child| watched.is_ancestor_of(child))
                {
                    watched.rearm = true;
                }
            }
        }
        let mut unwatched_late = Vec::new();
        for folder in found {
            let key = folder.key();
            let fresh = self
                .folders
                .get(&key)
                .is_none_or(|watched| watched.folder != folder);
            if fresh {
                if let Some(old) = self.folders.remove(&key)
                    && old.state == WatchState::Watching
                    && self.registry.unwatch(&old.folder.path)
                {
                    unwatched_late.push(old.folder.path);
                    unwatched_late.push(old.real);
                }
                self.folders.insert(
                    key.clone(),
                    Watched {
                        real: folder.path.clone(),
                        folder: folder.clone(),
                        state: WatchState::Offline,
                        detail: None,
                        first_ms: None,
                        first_mono_ms: None,
                        last_mono_ms: None,
                        trigger: AutoTrigger::Change,
                        busy: false,
                        importing: None,
                        imported: None,
                        seen_mono_ms: now.mono_ms,
                        id: None,
                        rearm: false,
                    },
                );
            }
            let Some(watched) = self.folders.get_mut(&key) else {
                continue;
            };
            let present = watched.folder.path.is_dir();
            match (watched.state.clone(), present) {
                (WatchState::Offline, true) => {
                    arm(&mut self.registry, watched, false);
                    // A folder that is back may have changed while it was
                    // away. One that is new is the timer's.
                    if !fresh {
                        info!(root = %watched.folder.name, "a folder that was offline is back");
                        watched.mark(now, AutoTrigger::Returned);
                    }
                }
                (WatchState::Watching | WatchState::Polling, false) => {
                    if watched.state == WatchState::Watching
                        && self.registry.unwatch(&watched.folder.path)
                    {
                        unwatched_late.push(watched.folder.path.clone());
                        unwatched_late.push(watched.real.clone());
                    }
                    info!(
                        root = %watched.folder.name,
                        "a folder is offline: nothing in it is taken to be gone"
                    );
                    (watched.state, watched.detail) = (WatchState::Offline, None);
                    watched.clear();
                }
                (WatchState::Watching | WatchState::Polling, true) => {
                    let other = folder_id(&watched.folder.path) != watched.id;
                    let needs_rearm = other || watched.rearm;
                    if needs_rearm {
                        self.rearm_folder(&key);
                        if let Some(watched) = self.folders.get(&key)
                            && watched.state == WatchState::Polling
                            && !self.registry.held.contains_key(&watched.folder.path)
                        {
                            unwatched_late.push(watched.folder.path.clone());
                            unwatched_late.push(watched.real.clone());
                        }
                    }
                    if other && let Some(watched) = self.folders.get_mut(&key) {
                        info!(
                            root = %watched.folder.name,
                            "a folder is another folder now, as a disk mounted again is: it is watched afresh"
                        );
                        watched.mark(now, AutoTrigger::Returned);
                    }
                }
                // This server holds only the states it knows.
                (WatchState::Offline, false) | (WatchState::Unrecognized(_), _) => {}
            }
        }
        if !unwatched_late.is_empty() {
            let ancestors: Vec<Key> = self
                .folders
                .iter()
                .filter(|(_, watched)| {
                    watched.state == WatchState::Watching
                        && unwatched_late
                            .iter()
                            .any(|child| watched.is_ancestor_of(child))
                })
                .map(|(key, _)| key.clone())
                .collect();
            for key in ancestors {
                self.rearm_folder(&key);
            }
        }
    }

    /// Takes in what the system said. It returns whether the folders
    /// should be looked at again: the system lost track of one, or one may
    /// have gone with a folder it is inside.
    pub(crate) fn signal(&mut self, signal: Signal, now: Now) -> bool {
        match signal {
            Signal::Changed(paths) => {
                let mut look = false;
                let skipped = |path: &PathBuf| self.skip.iter().any(|skip| path.starts_with(skip));
                // Skipped by either name, a change is left out.
                let paths: Vec<PathBuf> = paths
                    .into_iter()
                    .map(|path| self.spellings(path))
                    .filter(|names| !names.iter().any(skipped))
                    .flatten()
                    .collect();
                for path in paths {
                    // A picture folder may be inside a music root: both.
                    for watched in self.folders.values_mut() {
                        if watched.below(&path) {
                            look = true;
                            if watched.state != WatchState::Offline {
                                // Its watch may have gone with it.
                                watched.rearm = true;
                                watched.mark(now, AutoTrigger::Change);
                            }
                        } else if watched.is_root(&path) {
                            look = true;
                            if watched.state != WatchState::Offline {
                                watched.mark(now, AutoTrigger::Change);
                            }
                        } else if watched.state != WatchState::Offline && watched.covers(&path) {
                            watched.mark(now, AutoTrigger::Change);
                        }
                    }
                }
                look
            }
            Signal::Lost(paths, why) => {
                let paths: Vec<PathBuf> =
                    paths.into_iter().flat_map(|p| self.spellings(p)).collect();
                self.lost(&paths, &why, now)
            }
            Signal::Unwatched(paths, why) => {
                let paths: Vec<PathBuf> =
                    paths.into_iter().flat_map(|p| self.spellings(p)).collect();
                // Only inside a folder, and no folder's root or above one, by either name.
                let part = |path: &PathBuf| {
                    let folders = || self.folders.values();
                    folders().any(|watched| watched.is_ancestor_of(path))
                        && !folders().any(|watched| watched.is_root(path) || watched.below(path))
                };
                if paths.is_empty() || !paths.iter().all(part) {
                    return self.lost(&paths, &why, now);
                }
                warn!(
                    paths = ?paths,
                    error = %why,
                    "part of a folder cannot be watched: changes there wait for a rescan"
                );
                false
            }
            Signal::Wake => true,
        }
    }

    /// Takes in that the system lost track of changes at or above `paths`, both names of each
    /// already, or anywhere if they are none: the folders are watched afresh and rescanned.
    fn lost(&mut self, paths: &[PathBuf], why: &str, now: Now) -> bool {
        warn!(
            paths = ?paths,
            error = %why,
            "the system lost track of changes: the folder is rescanned"
        );
        // A path at or under a folder, or above it.
        let lost = |watched: &Watched| {
            paths.is_empty()
                || paths.iter().any(|path| {
                    path.starts_with(&watched.folder.path)
                        || path.starts_with(&watched.real)
                        || watched.below(path)
                })
        };
        // One offline is looked for anyway, and marked when it is back.
        let folders = self.folders.values_mut();
        for watched in
            folders.filter(|watched| watched.state != WatchState::Offline && lost(watched))
        {
            watched.rearm = true;
            watched.mark(now, AutoTrigger::Lost);
        }
        true
    }

    /// `path`, and where it leads when the most specific folder it is inside was given through
    /// a link: `notify` names a path under that folder, as the folder was given.
    fn spellings(&self, path: PathBuf) -> Vec<PathBuf> {
        let resolved = self
            .folders
            .values()
            .filter_map(|watched| Some((watched, path.strip_prefix(&watched.folder.path).ok()?)))
            .max_by_key(|(watched, _)| watched.folder.path.components().count())
            .filter(|(watched, _)| watched.real != watched.folder.path)
            .map(|(watched, rest)| watched.real.join(rest));
        std::iter::once(path).chain(resolved).collect()
    }

    /// Takes in that the import `id` of the picture folder `key` ended, or
    /// was not run. A stale answer from an earlier instance of the folder is
    /// ignored.
    pub(crate) fn imported(&mut self, key: &Key, id: ImportId, run: Option<AutoRun>) {
        if let Some(watched) = self.folders.get_mut(key)
            && watched.importing == Some(id)
        {
            (watched.importing, watched.busy) = (None, false);
            watched.imported = run.or(watched.imported.take());
        }
    }

    /// Asks for a picture folder to be imported, tagging the ask so a stale
    /// answer cannot clear a newer one.
    fn ask_import(&mut self, key: &Key, folder: Folder, trigger: AutoTrigger) {
        self.next_import += 1;
        let id = (self.epoch, self.next_import);
        if let Some(watched) = self.folders.get_mut(key) {
            watched.importing = Some(id);
        }
        self.imports.push((id, folder, trigger));
    }

    /// The imports asked for since this was last asked, for the thread that
    /// imports.
    pub(crate) fn take_imports(&mut self) -> Vec<(ImportId, Folder, AutoTrigger)> {
        std::mem::take(&mut self.imports)
    }

    /// The folders whose changes have settled, by the monotonic clock's
    /// `now_ms`: quiet for long enough, or changing for longer than a
    /// rescan waits.
    pub(crate) fn settled(&self, now_ms: i64) -> Vec<Key> {
        self.folders
            .values()
            .filter(|watched| watched.state != WatchState::Offline)
            .filter(
                |watched| match (watched.first_mono_ms, watched.last_mono_ms) {
                    (Some(first), Some(last)) => {
                        now_ms - last >= self.quiet_ms || now_ms - first >= self.longest_ms
                    }
                    _ => false,
                },
            )
            .map(|watched| watched.folder.key())
            .collect()
    }

    /// How long after the monotonic clock's `now_ms` a folder's changes
    /// settle: the thread sleeps no longer. A folder waiting on a running
    /// scan or import is woken when it ends.
    fn next_wait(&self, now_ms: i64) -> Option<Duration> {
        self.folders
            .values()
            .filter(|watched| !watched.busy && watched.state != WatchState::Offline)
            .filter_map(|watched| {
                let due = (watched.last_mono_ms? + self.quiet_ms)
                    .min(watched.first_mono_ms? + self.longest_ms);
                Some(Duration::from_millis(
                    u64::try_from(due - now_ms).unwrap_or(0),
                ))
            })
            .min()
    }

    /// What the status shows of each folder. A music root's last
    /// automatic scan is read from its job.
    pub(crate) fn shown(&self) -> Vec<Shown> {
        self.folders
            .values()
            .map(|watched| Shown {
                name: watched.folder.name.clone(),
                kind: watched.folder.kind(),
                state: watched.state.clone(),
                detail: watched.detail.clone(),
                pending_since: watched.first_ms,
                imported: watched.imported.clone(),
            })
            .collect()
    }
}

/// A folder as the status shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) name: String,
    pub(crate) kind: WatchedKind,
    pub(crate) state: WatchState,
    pub(crate) detail: Option<String>,
    pub(crate) pending_since: Option<i64>,
    pub(crate) imported: Option<AutoRun>,
}

/// What asking for an automatic rescan came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Rescan {
    /// A scan was queued: this job.
    Started(Id),
    /// A scan that will see the changes is queued or running, and counts.
    Joined,
    /// A scan is running that started before the changes: they wait for
    /// it to end.
    Busy,
    /// The last scan ended too recently for the timer.
    NotDue,
    /// One could not be queued.
    Failed(String),
}

/// One look by the thread: rescans what has settled, asks for picture
/// folders that changed to be imported, and rescans what the timer says is
/// due. The first look is the hub's start.
pub(crate) fn tick(core: &Core, watch: &mut Watch, now: Now) {
    let start = !watch.started;
    watch.started = true;
    for key in watch.settled(now.mono_ms) {
        let Some(watched) = watch.folders.get_mut(&key) else {
            continue;
        };
        let (folder, trigger) = (watched.folder.clone(), watched.trigger.clone());
        let name = &folder.name;
        match folder.source {
            Some(source) => {
                match core.auto_scan(name, source, trigger.clone(), watched.last_mono_ms) {
                    Rescan::Busy => watched.busy = true,
                    Rescan::Failed(why) => {
                        // The timer tries again.
                        warn!(root = %name, error = %why, "a rescan could not be queued");
                        watched.clear();
                    }
                    done => {
                        log(name, &trigger, &done);
                        watched.clear();
                    }
                }
            }
            // An import that started before the changes: they wait for it.
            None if watched.importing.is_some() => watched.busy = true,
            None => {
                watched.clear();
                watch.ask_import(&key, folder, trigger);
            }
        }
    }
    let (trigger, after) = if start {
        (AutoTrigger::Start, RESCAN_AT_START_AFTER)
    } else {
        (AutoTrigger::Timer, RESCAN_EVERY)
    };
    let quiet_ms = watch.quiet_ms;
    let mut due_imports = Vec::new();
    for (key, watched) in &watch.folders {
        if watched.state == WatchState::Offline
            || watched.first_ms.is_some()
            || watched.importing.is_some()
            || !start && now.mono_ms.saturating_sub(watched.seen_mono_ms) < quiet_ms
        {
            continue;
        }
        let folder = watched.folder.clone();
        match folder.source {
            Some(source) => {
                let done = core.scan_if_stale(&folder.name, source, trigger.clone(), ms(after));
                log(&folder.name, &trigger, &done);
            }
            // An import that changes nothing writes nothing, so a picture
            // folder is looked at when the hub starts whatever its age.
            None => {
                let due = watched.imported.as_ref().is_none_or(|last| {
                    !(0..ms(RESCAN_EVERY)).contains(&now.wall_ms.saturating_sub(last.started_at_ms))
                });
                if due {
                    due_imports.push((key.clone(), folder));
                }
            }
        }
    }
    for (key, folder) in due_imports {
        watch.ask_import(&key, folder, trigger.clone());
    }
}

fn log(root: &str, trigger: &AutoTrigger, done: &Rescan) {
    match done {
        Rescan::Started(job_id) => info!(
            root,
            %trigger,
            job_id = %job_id,
            "a rescan starts on its own"
        ),
        Rescan::Failed(why) => warn!(root, error = %why, "a rescan could not be queued"),
        Rescan::Joined | Rescan::Busy | Rescan::NotDue => {}
    }
}

/// What every session shares of watching: how this run watches, what wakes
/// the thread, and what it last found.
#[derive(Debug)]
pub(crate) struct Watching {
    run: WatchRun,
    signals: Signals,
    receiver: Mutex<Option<Receiver<Signal>>>,
    shown: Mutex<(Option<String>, Vec<Shown>)>,
    /// What this run's monotonic times are counted from.
    began: Instant,
    /// The last scan claimed, and when, by the monotonic clock: before its
    /// walk. One worker runs scans, one at a time.
    claimed: Mutex<Option<(Id, i64)>>,
    /// Incremented whenever watching is turned off, so a fast off/on toggle
    /// between watcher passes still rotates the watch epoch and invalidates
    /// earlier picture imports.
    disabled_generation: AtomicU64,
}

impl Watching {
    pub(crate) fn new(run: WatchRun) -> Self {
        let (signals, receiver) = Signals::new();
        Self {
            run,
            signals,
            receiver: Mutex::new(Some(receiver)),
            shown: Mutex::new((None, Vec::new())),
            began: Instant::now(),
            claimed: Mutex::new(None),
            disabled_generation: AtomicU64::new(0),
        }
    }

    pub(crate) fn note_disabled(&self) {
        self.disabled_generation.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn disabled_generation(&self) -> u64 {
        self.disabled_generation.load(Ordering::SeqCst)
    }

    /// The monotonic clock's time, in milliseconds.
    pub(crate) fn mono_ms(&self) -> i64 {
        ms(self.began.elapsed())
    }

    /// Takes in that the job `scan` was claimed at `mono_ms`, and has yet to
    /// walk its folder.
    pub(crate) fn scan_claimed(&self, scan: Id, mono_ms: i64) {
        *lock(&self.claimed) = Some((scan, mono_ms));
    }

    /// Whether the running job `scan` is known to have been claimed after
    /// `mono_ms`, and so to see what changed by then.
    pub(crate) fn claimed_after(&self, scan: Id, mono_ms: i64) -> bool {
        lock(&self.claimed).is_some_and(|(job, at)| job == scan && at > mono_ms)
    }

    pub(crate) fn run(&self) -> &WatchRun {
        &self.run
    }

    /// Hands the thread a signal. A test hands in events this way.
    pub(crate) fn send(&self, signal: Signal) {
        self.signals.send(signal);
    }

    /// What the thread last found: why it is off, or each folder.
    pub(crate) fn shown(&self) -> (Option<String>, Vec<Shown>) {
        lock(&self.shown).clone()
    }

    fn show(&self, off: Option<String>, folders: Vec<Shown>) {
        *lock(&self.shown) = (off, folders);
    }
}

/// The async task that watches the hub's folders and dispatches picture
/// folder imports off Tokio's async workers.
#[derive(Debug)]
pub(crate) struct Watcher {
    core: Arc<Core>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

pub(crate) const WATCHER_PANIC_STATUS: &str =
    "the folder watcher stopped unexpectedly; restart the server to watch again";

impl Watcher {
    /// Starts the watcher task on the current Tokio runtime, on a run that
    /// watches.
    pub(crate) fn start(core: Arc<Core>) -> Self {
        let (stop, stop_rx) = watch::channel(false);
        let receiver = core
            .watching()
            .and_then(|watching| lock(&watching.receiver).take().filter(|_| watching.run.on));
        let task = receiver.map(|receiver| {
            let core = Arc::clone(&core);
            tokio::spawn(async move { watch(core, receiver, stop_rx).await })
        });
        Self { core, stop, task }
    }

    /// Stops the watcher task and waits for it and any in-flight picture
    /// import to finish.
    pub(crate) async fn stop(mut self) {
        self.signal();
        if let Some(task) = self.task.take()
            && let Err(error) = task.await
            && error.is_panic()
            && self
                .core
                .watching()
                .is_none_or(|watching| watching.shown().0.as_deref() != Some(WATCHER_PANIC_STATUS))
        {
            error!(%error, "the folder watcher task panicked");
        }
    }

    fn signal(&self) {
        let _ = self.stop.send(true);
        self.core.wake_watch();
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.signal();
    }
}

fn backend(run: &WatchRun, signals: Signals) -> Box<dyn Backend> {
    if run.injected {
        return Box::new(Silent);
    }
    match Native::start(signals) {
        Ok(native) => Box::new(native),
        Err(why) => {
            warn!(error = %why, "the system cannot watch folders here: they are rescanned on a timer alone");
            Box::new(Unavailable(why))
        }
    }
}

/// Mutable state carried across blocking watch passes.
struct WatchPass {
    state: Option<Watch>,
    /// The folders are read again when woken, and at least every minute.
    look: bool,
    looked_ms: i64,
    /// Last observed `Watching::disabled_generation`, so a fast off/on toggle
    /// between passes tears down and rotates the epoch.
    seen_disabled: u64,
}

type ImportAsk = (ImportId, Folder, AutoTrigger);
type ImportDone = (Key, ImportId, Option<AutoRun>);

struct ActiveImport {
    key: Key,
    id: ImportId,
    trigger: AutoTrigger,
    started_at: i64,
    handle: JoinHandle<Option<AutoRun>>,
}

struct PassResult {
    pass: WatchPass,
    asks: Vec<ImportAsk>,
    wait: Duration,
}

impl WatchPass {
    fn apply(&mut self, core: &Core, batch: Vec<Signal>, overflowed: bool) -> bool {
        let Some(watching) = core.watching() else {
            return false;
        };
        let at = Now {
            wall_ms: core.now_ms(),
            mono_ms: watching.mono_ms(),
        };
        // Events that come while watching is off are dropped: the timer covers
        // them when it is turned on again. Waking, or the system losing track,
        // has the folders looked at again either way.
        for signal in batch {
            self.look |= match self.state.as_mut() {
                Some(watch) => watch.signal(signal, at),
                None => matches!(signal, Signal::Wake | Signal::Lost(..)),
            };
        }
        // What the dropped signals said is not known: it may have been a wake
        // or that the system lost track, so the folders are looked at again
        // and, when watching is on, watched afresh and rescanned.
        if overflowed {
            self.look = true;
            if let Some(watch) = self.state.as_mut() {
                let why = "too many changes came at once to hear each".to_owned();
                self.look |= watch.signal(Signal::Lost(Vec::new(), why), at);
            }
        }
        true
    }
}

/// Runs one blocking watch pass (store queries, filesystem checks, scan
/// queueing, and status update) off Tokio's async workers.
fn run_pass(
    core: &Core,
    mut pass: WatchPass,
    finished: Vec<ImportDone>,
    epoch: &AtomicU64,
) -> PassResult {
    let Some(watching) = core.watching() else {
        return PassResult {
            pass,
            asks: Vec::new(),
            wait: IDLE,
        };
    };
    let now = || Now {
        wall_ms: core.now_ms(),
        mono_ms: watching.mono_ms(),
    };
    let disabled_gen = watching.disabled_generation();
    if disabled_gen != pass.seen_disabled {
        pass.seen_disabled = disabled_gen;
        if pass.state.take().is_some() {
            epoch.fetch_add(1, Ordering::SeqCst);
        }
    }
    let at = now();
    match core.watch_off() {
        Some(why) => {
            if pass.state.take().is_some() {
                epoch.fetch_add(1, Ordering::SeqCst);
                info!(why = %why, "stopped watching the library's folders");
            }
            watching.show(Some(why), Vec::new());
            PassResult {
                pass,
                asks: Vec::new(),
                wait: IDLE,
            }
        }
        None => {
            let watch = pass.state.get_or_insert_with(|| {
                info!("watching the library's folders");
                pass.look = true;
                let epoch = epoch.fetch_add(1, Ordering::SeqCst) + 1;
                let mut watch = Watch::in_epoch(
                    backend(&watching.run, watching.signals.clone()),
                    &watching.run,
                    epoch,
                );
                watch.skip(core.data_dir());
                watch
            });
            for (key, id, run) in finished {
                watch.imported(&key, id, run);
            }
            if pass.look || at.mono_ms.saturating_sub(pass.looked_ms) >= ms(IDLE) {
                if let Some(found) = core.watched_folders() {
                    watch.refresh(found, at);
                }
                (pass.look, pass.looked_ms) = (false, at.mono_ms);
            }
            tick(core, watch, at);
            let asks = watch.take_imports();
            watching.show(None, watch.shown());
            let wait = watch
                .next_wait(now().mono_ms)
                .map_or(IDLE, |wait| wait.min(IDLE));
            PassResult { pass, asks, wait }
        }
    }
}

async fn next_import(
    active: &mut Option<ActiveImport>,
) -> Result<Option<AutoRun>, tokio::task::JoinError> {
    match active {
        Some(active) => (&mut active.handle).await,
        None => std::future::pending().await,
    }
}

fn spawn_import(
    core: Arc<Core>,
    epoch: Arc<AtomicU64>,
    stop: watch::Receiver<bool>,
    expected_disabled: u64,
    id: ImportId,
    folder: Folder,
    trigger: AutoTrigger,
) -> ActiveImport {
    let (key, started_at, asked) = (folder.key(), core.now_ms(), trigger.clone());
    let handle = tokio::task::spawn_blocking(move || {
        (!*stop.borrow()
            && epoch.load(Ordering::SeqCst) == id.0
            && core
                .watching()
                .is_some_and(|w| w.disabled_generation() == expected_disabled)
            && core.watch_off().is_none())
        .then(|| core.auto_import(&folder, asked))
    });
    ActiveImport {
        key,
        id,
        trigger,
        started_at,
        handle,
    }
}

async fn watch(core: Arc<Core>, mut signals: Receiver<Signal>, mut stop: watch::Receiver<bool>) {
    let Some((dropped, seen_disabled)) = core
        .watching()
        .map(|w| (Arc::clone(&w.signals.dropped), w.disabled_generation()))
    else {
        return;
    };
    let epoch = Arc::new(AtomicU64::new(0));
    let mut pass = WatchPass {
        state: None,
        look: true,
        looked_ms: i64::MIN,
        seen_disabled,
    };
    let mut pending_imports: VecDeque<ImportAsk> = VecDeque::new();
    let mut finished_imports: Vec<ImportDone> = Vec::new();
    let mut active_import: Option<ActiveImport> = None;

    while !*stop.borrow() {
        let (pass_core, pass_epoch, pass_done) = (
            Arc::clone(&core),
            Arc::clone(&epoch),
            std::mem::take(&mut finished_imports),
        );
        let result = match tokio::task::spawn_blocking(move || {
            run_pass(&pass_core, pass, pass_done, &pass_epoch)
        })
        .await
        {
            Ok(result) => result,
            Err(error) => {
                if error.is_panic() {
                    if let Some(watching) = core.watching() {
                        watching.show(Some(WATCHER_PANIC_STATUS.to_owned()), Vec::new());
                    }
                    error!(%error, "the folder watcher pass panicked");
                }
                if let Some(active) = active_import {
                    let _ = active.handle.await;
                }
                if error.is_panic() {
                    std::panic::resume_unwind(error.into_panic());
                }
                return;
            }
        };
        pass = result.pass;
        if *stop.borrow() {
            break;
        }

        if pass.state.is_none() {
            pending_imports.clear();
        } else {
            pending_imports.extend(result.asks);
            let current_epoch = epoch.load(Ordering::SeqCst);
            let expected_disabled = pass.seen_disabled;
            while active_import.is_none() {
                let Some((id, folder, trigger)) = pending_imports.pop_front() else {
                    break;
                };
                if id.0 != current_epoch {
                    continue;
                }
                active_import = Some(spawn_import(
                    Arc::clone(&core),
                    Arc::clone(&epoch),
                    stop.clone(),
                    expected_disabled,
                    id,
                    folder,
                    trigger,
                ));
            }
        }

        tokio::select! {
            biased;
            _ = stop.wait_for(|stopped| *stopped) => break,
            done = next_import(&mut active_import), if active_import.is_some() => {
                if let Some(active) = active_import.take() {
                    let run = match done {
                        Ok(run) => run,
                        Err(error) => {
                            warn!(root = %active.key.0, %error, "a picture folder import task failed");
                            Some(imported(active.trigger, active.started_at, core.now_ms(), false))
                        }
                    };
                    finished_imports.push((active.key, active.id, run));
                }
                pass.look = true;
            }
            batch = receive(&mut signals, &dropped, result.wait, SIGNALS) => match batch {
                Some((batch, overflowed)) => {
                    if !pass.apply(&core, batch, overflowed) {
                        break;
                    }
                }
                None => break,
            },
        }
    }

    if let Some(state) = pass.state {
        let _ = tokio::task::spawn_blocking(move || drop(state)).await;
    }
    if let Some(active) = active_import {
        let _ = active.handle.await;
    }
}

/// An automatic run as the status shows it, from the job that is its
/// rescan. A trigger this server does not know was never stored by it, and
/// is refused.
pub(crate) fn auto_run(job: &ritornel_engine::Job) -> Result<AutoRun, ritornel_engine::Error> {
    #[derive(serde::Deserialize)]
    struct Params {
        trigger: AutoTrigger,
    }
    let params = serde_json::from_str::<Params>(&job.params_json).map_err(|_| {
        ritornel_engine::Error::Corrupt("an automatic rescan's params are not a trigger's")
    })?;
    if !params.trigger.is_known() {
        return Err(ritornel_engine::Error::Corrupt(
            "an automatic rescan's trigger is one this server does not know",
        ));
    }
    Ok(AutoRun {
        trigger: params.trigger,
        started_at_ms: job.started_at_ms.unwrap_or(job.created_at_ms),
        finished_at_ms: job.finished_at_ms,
        state: job.state,
        job_id: Some(job.public_id.into()),
    })
}

/// An import as the status shows it.
pub(crate) fn imported(trigger: AutoTrigger, started_at: i64, now_ms: i64, ok: bool) -> AutoRun {
    AutoRun {
        trigger,
        started_at_ms: started_at,
        finished_at_ms: Some(now_ms),
        state: if ok {
            JobState::Succeeded
        } else {
            JobState::Failed
        },
        job_id: None,
    }
}

#[cfg(test)]
mod tests;
