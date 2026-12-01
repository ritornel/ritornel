//! What a satellite's player reads of the library: the hub's, through the
//! link. A track's master is pulled whole from the hub into the satellite's
//! own cache before it plays, and kept there for the next time. The pull is
//! done off the player ([`HubCatalog::fetch`]), which answers meanwhile.
//! See "Hub and satellites" in docs/internals/linking.md.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use ritornel_client::Credential;
use ritornel_contract::methods::{LinkCopiesCall, LinkTracksCall, Method};
use ritornel_contract::{
    ErrorCode, HubCopy, Id, LinkCopies, LinkCopiesParams, LinkTracks, LinkTracksParams,
    MasterPullSample, RpcError, TrackSummary, route,
};
use ritornel_engine::playback::{Catalog, Copy, FileFacts, TrackDisplay};
use ritornel_engine::{Error, SessionToken};
use tracing::{info, warn};

use crate::uplink::Uplink;

/// The most tracks one `link.tracks` asks for.
const TRACKS_PER_CALL: usize = 500;

/// The most uncached track summaries kept in memory for quick local display.
/// Summaries belonging to on-disk cached masters are never evicted by this cap.
const MAX_MEMORY_TRACKS: usize = 4_096;

/// The most the cache of pulled masters holds, in bytes, unless the
/// `cache_size` setting says otherwise. The oldest go first once it holds
/// more.
pub(crate) const DEFAULT_CACHE_BYTES: u64 = 2 << 30;

/// Why a background pull of an appearance failed, so the player can tell a
/// silent hub apart from a missing copy without changing the pull thread's
/// string outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FetchFailure {
    /// The hub could not be reached or dropped the pull mid-transfer.
    Unreachable,
    /// The hub answered that no copy exists, or every copy failed definitively.
    NoCopy,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
struct PersistedCache {
    #[serde(default)]
    copies: HashMap<Id, Vec<HubCopy>>,
    #[serde(default)]
    tracks: HashMap<Id, TrackSummary>,
    /// What each kept master's bytes hash to, by the name of its file.
    #[serde(default)]
    digests: HashMap<String, String>,
    /// The current entry's track, whose summary is kept whether or not its
    /// master is.
    #[serde(default)]
    shown: Option<Id>,
}

#[derive(Debug, Default)]
struct CacheState {
    copies: HashMap<Id, Vec<HubCopy>>,
    tracks: HashMap<Id, TrackSummary>,
    digests: HashMap<String, String>,
    shown: Option<Id>,
    /// The revisions of a master that could not be decoded here, though they
    /// came whole: another copy is tried before one of them.
    undecodable: HashSet<(Id, i64)>,
    listener: Option<Id>,
    fetch_failures: HashMap<Id, FetchFailure>,
}

impl CacheState {
    /// Whether a track's summary is kept however many others there are.
    fn keeps(&self, appearance: &Id) -> bool {
        self.copies.contains_key(appearance) || self.shown.as_ref() == Some(appearance)
    }
}

/// A kept master, as [`HubCache::check`] found it.
enum Checked {
    /// It is the file that was pulled.
    Sound(FileFacts),
    /// It has the right length, and nothing says what it should hold: a build
    /// that kept no digest pulled it.
    Unknown(FileFacts),
}

impl Checked {
    fn facts(self) -> FileFacts {
        match self {
            Self::Sound(facts) | Self::Unknown(facts) => facts,
        }
    }
}

/// What the bytes of the file at `path` hash to.
fn digest_of(path: &Path) -> std::io::Result<String> {
    let mut hasher = blake3::Hasher::new();
    hasher.update_reader(std::fs::File::open(path)?)?;
    Ok(hasher.finalize().to_hex().to_string())
}

/// The name of a kept master's file, which its digest is kept by.
fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Since-boot master-pull and audio-cache statistics kept in memory on a
/// satellite for `inspect.runtime`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct PullMetrics {
    pub(crate) last_pull: Option<MasterPullSample>,
    pub(crate) worst_pull: Option<MasterPullSample>,
    pub(crate) cache_hits: u64,
    pub(crate) cache_misses: u64,
}

/// Offline fallback index of cached masters on disk and their track summaries,
/// persisted beside `cache/audio/` as `cache/audio-index.json`.
///
/// While the hub is online, playback always revalidates copies and metadata
/// against the hub off the player lock (`HubCatalog::fetch`). When the hub is
/// unreachable, this index keeps already-cached masters and their titles
/// playable without network calls.
#[derive(Debug)]
pub(crate) struct HubCache {
    index_path: Option<PathBuf>,
    state: Mutex<CacheState>,
    metrics: Mutex<PullMetrics>,
    /// Serializes writes to `index_path` so concurrent off-lock callers always
    /// publish snapshots in generation order and never race on a temp file.
    persist_lock: Mutex<()>,
    persist_seq: AtomicU64,
}

impl HubCache {
    /// Opens the cached catalog index at `index_path` if present, ignoring a
    /// missing or unreadable file so a corrupt cache never blocks startup.
    pub(crate) fn open(index_path: Option<PathBuf>) -> Self {
        let mut state = CacheState::default();
        if let Some(path) = &index_path {
            match std::fs::read(path) {
                Ok(bytes) => match serde_json::from_slice::<PersistedCache>(&bytes) {
                    Ok(persisted) => {
                        state.copies = persisted.copies;
                        state.tracks = persisted.tracks;
                        state.digests = persisted.digests;
                        state.shown = persisted.shown;
                    }
                    Err(error) => {
                        warn!(%error, path = %path.display(), "the cached audio index could not be read; starting empty");
                    }
                },
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    warn!(%error, path = %path.display(), "the cached audio index could not be opened; starting empty");
                }
            }
        }
        Self {
            index_path,
            state: Mutex::new(state),
            metrics: Mutex::default(),
            persist_lock: Mutex::new(()),
            persist_seq: AtomicU64::new(0),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn record_cache_hit(&self) {
        let mut metrics = self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        metrics.cache_hits = metrics.cache_hits.saturating_add(1);
    }

    pub(crate) fn record_cache_miss(&self) {
        let mut metrics = self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        metrics.cache_misses = metrics.cache_misses.saturating_add(1);
    }

    pub(crate) fn record_pull(&self, bytes: u64, duration_ms: u64) {
        let sample = MasterPullSample { bytes, duration_ms };
        let mut metrics = self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        metrics.last_pull = Some(sample);
        let worse = metrics.worst_pull.as_ref().is_none_or(|worst| {
            (sample.duration_ms, sample.bytes) > (worst.duration_ms, worst.bytes)
        });
        if worse {
            metrics.worst_pull = Some(sample);
        }
    }

    pub(crate) fn pull_metrics(&self) -> PullMetrics {
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Whether a master of `appearance` is kept with the length the hub gave
    /// it. Its bytes are not read.
    fn is_cached(&self, appearance: Id, cache_dir: &Path) -> bool {
        self.kept_file(appearance, cache_dir).is_some()
    }

    /// Where a master of `appearance` is kept, if one is. Its bytes are not
    /// read.
    pub(crate) fn kept_file(&self, appearance: Id, cache_dir: &Path) -> Option<PathBuf> {
        let state = self.lock();
        state.copies.get(&appearance)?.iter().find_map(|copy| {
            let kept = kept_path(cache_dir, copy);
            kept_facts(&kept, copy).map(|_| kept)
        })
    }

    /// A kept master of `appearance` whose bytes are still those that were
    /// pulled, for when the hub cannot be asked. One with no digest to hold it
    /// to is taken as it is. It reads the whole file, so it is never called
    /// with the player held.
    pub(crate) fn cached_copy(&self, appearance: Id, cache_dir: &Path) -> Option<Copy> {
        let copies = self.lock().copies.get(&appearance).cloned()?;
        copies.iter().find_map(|copy| {
            let kept = kept_path(cache_dir, copy);
            let facts = self.check(&kept, copy)?.facts();
            Some(fetched(copy, kept, facts))
        })
    }

    /// Reads a kept master through and holds it to the digest taken when it
    /// was pulled. One that is damaged is removed; a file of another length,
    /// and one that is not there, is none.
    fn check(&self, kept: &Path, copy: &HubCopy) -> Option<Checked> {
        let facts = kept_facts(kept, copy)?;
        let name = file_name(kept);
        let Some(expected) = self.lock().digests.get(&name).cloned() else {
            return Some(Checked::Unknown(facts));
        };
        match digest_of(kept) {
            Ok(digest) if digest == expected => return Some(Checked::Sound(facts)),
            Ok(_) => {
                warn!(path = %kept.display(), "a kept master is damaged, and is let go");
            }
            Err(error) => {
                warn!(%error, path = %kept.display(), "a kept master could not be read, and is let go");
            }
        }
        // Its digest stays until the file is known to be gone, or is replaced
        // by one with its own: one that cannot be removed is never taken for
        // one that has none.
        discard(kept);
        None
    }

    /// Notes that a copy handed to the player would not decode, so that
    /// another is tried before it.
    fn note_undecodable(&self, source_item: Id, revision: i64) {
        self.lock().undecodable.insert((source_item, revision));
    }

    /// Leaves the hub's order of `copies` as it is, but for those that would
    /// not decode here, which are tried again only after the others.
    fn put_undecodable_last(&self, copies: &mut [HubCopy]) {
        let state = self.lock();
        copies.sort_by_key(|copy| {
            state
                .undecodable
                .contains(&(copy.source_item_id, copy.revision))
        });
    }

    /// Keeps the summary of the current entry's track on disk from now on, so
    /// that it is shown as soon as the next run starts.
    pub(crate) fn keep_shown(&self, appearance: Option<Id>) {
        let changed = {
            let mut state = self.lock();
            std::mem::replace(&mut state.shown, appearance) != appearance
        };
        if changed {
            self.persist_latest();
        }
    }

    /// Returns cached display metadata for `appearance`, if known.
    pub(crate) fn track(&self, appearance: Id) -> Option<TrackDisplay> {
        self.lock().tracks.get(&appearance).map(display)
    }

    /// Returns the cached default listener, if known.
    pub(crate) fn listener(&self) -> Option<Id> {
        self.lock().listener
    }

    /// Records the default listener read from the hub.
    pub(crate) fn record_listener(&self, listener: Id) {
        self.lock().listener = Some(listener);
    }

    /// Records the on-disk cached copy for `appearance`, replacing any older
    /// revision list for that appearance, and the digest of a master just
    /// pulled, by its file's name, and persists the on-disk index.
    pub(crate) fn record_cached_copy(
        &self,
        appearance: Id,
        copy: HubCopy,
        digest: Option<(String, String)>,
    ) {
        let changed = {
            let mut state = self.lock();
            let mut differs = false;
            if let Some((name, digest)) = digest {
                differs = state.digests.get(&name) != Some(&digest);
                state.digests.insert(name, digest);
            }
            let desired = vec![copy];
            if state.copies.get(&appearance) != Some(&desired) {
                state.copies.insert(appearance, desired);
                differs = true;
            }
            differs
        };
        if changed {
            self.persist_latest();
        }
    }

    /// Removes any cached copy entry for `appearance` (for example, when the
    /// hub confirms no copies exist).
    pub(crate) fn forget_copies(&self, appearance: Id) {
        let changed = {
            let mut state = self.lock();
            let removed = state.copies.remove(&appearance).is_some();
            if removed {
                trim_uncached_tracks(&mut state);
            }
            removed
        };
        if changed {
            self.persist_latest();
        }
    }

    /// Prunes entries whose audio file is no longer present in `cache_dir` so
    /// `audio-index.json` stays aligned with disk eviction.
    pub(crate) fn prune_missing(&self, cache_dir: &Path) {
        let changed = {
            let mut state = self.lock();
            let mut changed = false;
            state.copies.retain(|_, copies| {
                let before = copies.len();
                copies.retain(|copy| kept_facts(&kept_path(cache_dir, copy), copy).is_some());
                if copies.len() != before {
                    changed = true;
                }
                !copies.is_empty()
            });
            let digests = state.digests.len();
            state
                .digests
                .retain(|name, _| cache_dir.join(name).try_exists().unwrap_or(true));
            changed |= state.digests.len() != digests;
            if changed {
                trim_uncached_tracks(&mut state);
            }
            changed
        };
        if changed {
            self.persist_latest();
        }
    }

    /// Records track summaries read from the hub. Persists to disk only when a
    /// summary belonging to an on-disk cached master changed.
    pub(crate) fn record_tracks(&self, summaries: &[TrackSummary]) {
        let persist = {
            let mut state = self.lock();
            let mut persist = false;
            for summary in summaries {
                let id = summary.appearance_id;
                let differs = state.tracks.get(&id) != Some(summary);
                if differs {
                    state.tracks.insert(id, summary.clone());
                    if state.keeps(&id) {
                        persist = true;
                    }
                }
            }
            trim_uncached_tracks(&mut state);
            persist
        };
        if persist {
            self.persist_latest();
        }
    }

    /// Records why the most recent background pull of `appearance` failed.
    pub(crate) fn record_fetch_failure(&self, appearance: Id, failure: FetchFailure) {
        self.lock().fetch_failures.insert(appearance, failure);
    }

    /// Takes the recorded failure kind for `appearance`, if any.
    pub(crate) fn take_fetch_failure(&self, appearance: Id) -> Option<FetchFailure> {
        self.lock().fetch_failures.remove(&appearance)
    }

    /// Forgets everything known of the hub's library, on disk too: this
    /// server is no longer linked to it.
    pub(crate) fn clear(&self) {
        *self.lock() = CacheState::default();
        *self.metrics.lock().unwrap_or_else(PoisonError::into_inner) = PullMetrics::default();
        self.persist_latest();
    }

    /// Serializes disk writes under `persist_lock`, taking a fresh snapshot of
    /// only on-disk cached masters and their summaries inside the lock so older
    /// writers can never overwrite newer state.
    fn persist_latest(&self) {
        let Some(path) = &self.index_path else {
            return;
        };
        let _guard = self
            .persist_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let persisted = {
            let state = self.lock();
            let tracks = state
                .copies
                .keys()
                .chain(&state.shown)
                .filter_map(|id| state.tracks.get(id).map(|summary| (*id, summary.clone())))
                .collect();
            PersistedCache {
                copies: state.copies.clone(),
                tracks,
                digests: state.digests.clone(),
                shown: state.shown,
            }
        };
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            warn!(%error, path = %parent.display(), "the cache directory could not be created");
            return;
        }
        let Ok(bytes) = serde_json::to_vec(&persisted) else {
            return;
        };
        let seq = self.persist_seq.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("json.{}.{seq}.tmp", std::process::id()));
        let write = (|| -> std::io::Result<()> {
            let mut file = std::fs::File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            Ok(())
        })();
        if let Err(error) = write {
            warn!(%error, path = %temp.display(), "the cached audio index could not be written");
            let _ = std::fs::remove_file(&temp);
            return;
        }
        if let Err(error) = std::fs::rename(&temp, path) {
            warn!(%error, path = %path.display(), "the cached audio index could not be replaced");
            let _ = std::fs::remove_file(&temp);
        }
    }
}

/// Keeps the in-memory track summary map bounded to [`MAX_MEMORY_TRACKS`]
/// uncached entries while never evicting metadata belonging to an on-disk
/// cached master or to the current entry.
fn trim_uncached_tracks(state: &mut CacheState) {
    let uncached = state.tracks.keys().filter(|id| !state.keeps(id)).count();
    if uncached <= MAX_MEMORY_TRACKS {
        return;
    }
    let excess = uncached - MAX_MEMORY_TRACKS;
    let evict: Vec<Id> = state
        .tracks
        .keys()
        .filter(|id| !state.keeps(id))
        .take(excess)
        .copied()
        .collect();
    for id in evict {
        state.tracks.remove(&id);
    }
}

/// The hub's library, as a satellite's player reads it.
#[derive(Debug)]
pub(crate) struct HubCatalog {
    uplink: Arc<Uplink>,
    /// Where pulled masters are kept.
    cache: PathBuf,
    /// Offline fallback index of cached copies and track summaries.
    index: Arc<HubCache>,
}

/// A non-blocking view of [`HubCatalog`] used while the player lock is held:
/// it never asks the hub and reads no master. Every copy is elsewhere, so the
/// pull thread revalidates it with the hub, or checks the one kept while the
/// hub is away, off the player lock.
#[derive(Debug)]
pub(crate) struct LocalHubCatalog {
    cache: PathBuf,
    index: Arc<HubCache>,
}

/// What asking the hub for an appearance's copies came to.
enum Offered {
    Answered(LinkCopies),
    Unreachable(String),
    Failed(Error),
}

/// A call the hub refused or could not be asked, as the player reports it.
fn failed(error: &RpcError) -> Error {
    if error.kind() == ErrorCode::Unavailable {
        Error::HubUnreachable(error.message.clone())
    } else {
        Error::Playback(error.message.clone())
    }
}

/// Where a master is kept once pulled: one file per revision, named so that a
/// decoder that goes by the extension finds it.
fn kept_path(cache: &Path, copy: &HubCopy) -> PathBuf {
    let extension: String = copy
        .extension
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect();
    let name = format!("{}-{}", copy.source_item_id, copy.revision);
    if extension.is_empty() {
        cache.join(name)
    } else {
        cache.join(format!("{name}.{extension}"))
    }
}

/// A kept master's facts, if it is there and as long as the hub says.
fn kept_facts(kept: &Path, copy: &HubCopy) -> Option<FileFacts> {
    facts_of(kept).filter(|facts| facts.size_bytes == copy.size_bytes)
}

/// A copy of the hub's as the player opens it, kept at `kept`.
fn fetched(copy: &HubCopy, kept: PathBuf, facts: FileFacts) -> Copy {
    Copy::fetched(
        copy.source_item_id,
        copy.revision,
        copy.asset_id,
        copy.duration_ms,
        kept,
        facts,
    )
}

/// A track as the hub showed it.
fn display(summary: &TrackSummary) -> TrackDisplay {
    let mut track = TrackDisplay::new(summary.appearance_id);
    track.recording = summary.recording_id;
    track.release = summary.release_id;
    track.title.clone_from(&summary.title);
    track.artist.clone_from(&summary.artist);
    track.album.clone_from(&summary.album);
    track.disc = summary.disc_number.map(i64::from);
    track.track = summary.track_number.map(i64::from);
    track.duration_ms = summary.duration_ms.and_then(|ms| i64::try_from(ms).ok());
    track.art = summary.art_id;
    track.rating = summary.rating.map(i64::from);
    track.loved = summary.loved;
    track
}

/// What a file now is: its size and modification time, as the player
/// checks them.
fn facts_of(path: &Path) -> Option<FileFacts> {
    Some(FileFacts::of(&std::fs::metadata(path).ok()?))
}

impl HubCatalog {
    pub(crate) fn new(uplink: Arc<Uplink>, cache: PathBuf, index: Arc<HubCache>) -> Self {
        Self {
            uplink,
            cache,
            index,
        }
    }

    /// Whether this reads the hub through `uplink`: the link there was when
    /// it was made may have ended, or been made again, since.
    pub(crate) fn is_through(&self, uplink: &Arc<Uplink>) -> bool {
        Arc::ptr_eq(&self.uplink, uplink)
    }

    /// Keeps what was learnt of the hub's library, unless the link it was
    /// learnt through is over.
    fn learn(&self, learn: impl FnOnce(&HubCache)) {
        self.uplink.while_linked(|| learn(&self.index));
    }

    /// Returns a lock-safe local view backed only by [`HubCache`] and local
    /// disk, never issuing hub RPCs.
    pub(crate) fn local(&self) -> LocalHubCatalog {
        LocalHubCatalog {
            cache: self.cache.clone(),
            index: Arc::clone(&self.index),
        }
    }

    fn call<M: Method>(&self, params: &M::Params) -> Result<M::Result, Error> {
        let params = serde_json::to_value(params)?;
        let answer = self
            .uplink
            .call(M::NAME, params)
            .map_err(|error| failed(&error))?;
        Ok(serde_json::from_value(answer)?)
    }

    fn read(&self, params: &LinkTracksParams) -> Result<LinkTracks, Error> {
        self.call::<LinkTracksCall>(params)
    }

    /// Where a master is kept once pulled: one file per revision, named so
    /// that a decoder that goes by the extension finds it.
    fn kept(&self, copy: &HubCopy) -> PathBuf {
        kept_path(&self.cache, copy)
    }

    /// The copies the hub offers of an appearance, best first, distinguishing
    /// a hub that did not answer from a refusal or an empty copy list.
    fn offered(&self, appearance: Id) -> Offered {
        match self.call::<LinkCopiesCall>(&LinkCopiesParams { appearance }) {
            Ok(copies) => Offered::Answered(copies),
            Err(Error::HubUnreachable(why)) => {
                warn!(%why, "a track's copies could not be read from the hub");
                Offered::Unreachable(why)
            }
            Err(error) => {
                warn!(%error, "the hub refused a track's copies");
                Offered::Failed(error)
            }
        }
    }

    /// Pulls the first of the hub's copies of an appearance that can be
    /// pulled into the cache, unless one is kept already, and returns it as
    /// the player opens it. While the hub is known not to answer, a kept one
    /// is returned without asking it again. It may take as long as the master takes to
    /// cross the network, so it is done off the player. Once `cancel` says
    /// so, or its sender has gone, a pull under way ends and its partial
    /// file is removed before this returns.
    pub(crate) fn fetch(
        &self,
        appearance: Id,
        cancel: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Copy, Error> {
        if self.uplink.away()
            && let Some(copy) = self.index.cached_copy(appearance, &self.cache)
        {
            self.index.record_cache_hit();
            return Ok(copy);
        }
        let mut copies = match self.offered(appearance) {
            Offered::Answered(LinkCopies { copies }) => {
                // Revalidate display metadata while the hub is online so
                // retagged titles/albums/artists stay fresh.
                let _ = self.tracks(&[appearance]);
                copies
            }
            Offered::Unreachable(why) => {
                if let Some(copy) = self.index.cached_copy(appearance, &self.cache) {
                    self.index.record_cache_hit();
                    return Ok(copy);
                }
                self.learn(|index| {
                    index.record_fetch_failure(appearance, FetchFailure::Unreachable);
                });
                return Err(Error::HubUnreachable(why));
            }
            Offered::Failed(error) => {
                self.learn(|index| index.record_fetch_failure(appearance, FetchFailure::NoCopy));
                return Err(error);
            }
        };
        if copies.is_empty() {
            self.learn(|index| {
                index.forget_copies(appearance);
                index.record_fetch_failure(appearance, FetchFailure::NoCopy);
            });
            return Err(Error::Playback(
                "the hub has no copy of this track".to_owned(),
            ));
        }
        self.index.put_undecodable_last(&mut copies);
        let mut last = Error::Playback("the hub has no copy of this track".to_owned());
        let mut all_unreachable = true;
        for copy in &copies {
            if *cancel.borrow() {
                return Err(stopping());
            }
            match self.pull(appearance, copy, cancel) {
                Ok(pulled) => {
                    let Pulled {
                        path,
                        facts,
                        digest,
                    } = pulled;
                    self.learn(|index| {
                        index.record_cached_copy(appearance, copy.clone(), digest);
                    });
                    return Ok(fetched(copy, path, facts));
                }
                Err(error) => {
                    if !matches!(error, Error::HubUnreachable(_)) {
                        all_unreachable = false;
                    }
                    last = error;
                }
            }
        }
        // The hub went as it was asked for them.
        if all_unreachable && let Some(copy) = self.index.cached_copy(appearance, &self.cache) {
            self.index.record_cache_hit();
            return Ok(copy);
        }
        let failure = if all_unreachable {
            FetchFailure::Unreachable
        } else {
            FetchFailure::NoCopy
        };
        self.learn(|index| index.record_fetch_failure(appearance, failure));
        Err(last)
    }

    /// The master, pulled from the hub if it is not kept here already. A
    /// pull cut off by the link's token being replaced, which ends what the
    /// old one had open, is made again with the new one.
    fn pull(
        &self,
        appearance: Id,
        copy: &HubCopy,
        cancel: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pulled, Error> {
        let token = self.uplink.token();
        let pulled = self.pull_once(appearance, copy, &token, cancel);
        let now = self.uplink.token();
        if pulled.is_err() && now.hash() != token.hash() && !*cancel.borrow() {
            return self.pull_once(appearance, copy, &now, cancel);
        }
        pulled
    }

    fn pull_once(
        &self,
        appearance: Id,
        copy: &HubCopy,
        token: &SessionToken,
        cancel: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Pulled, Error> {
        let kept = self.kept(copy);
        // Kept already, as it was pulled. A kept master's time is never
        // changed: the player may have it open, and a file whose time changes
        // is one it no longer plays. So the cache lets go of the oldest pulled
        // first.
        if let Some(Checked::Sound(facts)) = self.index.check(&kept, copy) {
            self.index.record_cache_hit();
            return Ok(Pulled {
                path: kept,
                facts,
                digest: None,
            });
        }
        self.index.record_cache_miss();
        let route_to = self.uplink.route().ok_or(Error::HubUnreachable(
            "the link has no route to the hub".to_owned(),
        ))?;
        std::fs::create_dir_all(&self.cache).map_err(Error::Io)?;
        let part = kept.with_extension("part");
        let path = format!(
            "{}/{appearance}/{}/{}",
            route::AUDIO,
            copy.source_item_id,
            copy.revision
        );
        let credential = Credential::new(token.expose());
        let started = std::time::Instant::now();
        let mut cancel = cancel.clone();
        let pulled = self.uplink.block_on(async {
            // Over TLS pinned to the hub's key, as everything of the link is.
            let pull = async {
                let stream = self
                    .uplink
                    .dial(route_to)
                    .await
                    .map_err(|error| (true, error))?;
                ritornel_client::download_over(
                    stream,
                    route_to,
                    &path,
                    &credential,
                    &part,
                    copy.size_bytes,
                )
                .await
                .map_err(|error| {
                    let transient = matches!(error, ritornel_client::Error::Transport(_));
                    (transient, error.to_string())
                })
            };
            tokio::select! {
                pulled = pull => Some(pulled),
                _ = cancel.wait_for(|cancelled| *cancelled) => None,
            }
        });
        // Cancelled, or cut short by the stop: the download, and the file
        // it wrote to, are dropped by now.
        let Some(pulled) = pulled.flatten() else {
            discard(&part);
            return Err(if self.uplink.ended() {
                link_over()
            } else {
                stopping()
            });
        };
        match pulled {
            Ok(bytes) if bytes == copy.size_bytes => {
                // Of what the file holds, so that a kept master is held to
                // what was written.
                let digest = digest_of(&part)
                    .inspect_err(|_| discard(&part))
                    .map_err(Error::Io)?;
                let Some(renamed) = self.uplink.while_linked(|| std::fs::rename(&part, &kept))
                else {
                    discard(&part);
                    return Err(link_over());
                };
                renamed
                    .inspect_err(|_| {
                        discard(&part);
                    })
                    .map_err(Error::Io)?;
                let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                self.index.record_pull(bytes, duration_ms);
                info!(
                    source_item = %copy.source_item_id,
                    bytes,
                    ms = duration_ms,
                    "a master was pulled from the hub"
                );
                Ok(Pulled {
                    facts: facts_of(&kept).ok_or_else(|| {
                        Error::Playback("the master pulled is no longer here".to_owned())
                    })?,
                    digest: Some((file_name(&kept), digest)),
                    path: kept,
                })
            }
            Ok(bytes) => {
                discard(&part);
                Err(Error::Playback(format!(
                    "the hub sent {bytes} bytes of a master of {}",
                    copy.size_bytes
                )))
            }
            Err((true, error)) => {
                discard(&part);
                Err(Error::HubUnreachable(format!(
                    "the master could not be pulled from the hub: {error}"
                )))
            }
            Err((false, error)) => {
                discard(&part);
                Err(Error::Playback(format!(
                    "the master could not be pulled from the hub: {error}"
                )))
            }
        }
    }
}

/// A master kept in the cache, checked or just pulled.
struct Pulled {
    path: PathBuf,
    facts: FileFacts,
    /// Its file's name and what its bytes hash to, where it was just pulled.
    digest: Option<(String, String)>,
}

/// What a pull the server's stop ended says.
fn stopping() -> Error {
    Error::Playback("the server is stopping".to_owned())
}

/// What a pull cut short by its link ending says: nothing is known of the
/// track.
fn link_over() -> Error {
    Error::HubUnreachable("the link to the hub has ended".to_owned())
}

/// Removes a partial download or a cached master that failed to open.
fn discard(path: &Path) {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            warn!(%error, path = %path.display(), "a cached audio file could not be removed");
        }
        _ => {}
    }
}

/// Lets every master kept in `cache` go: they are of a hub this server is
/// no longer linked to.
pub(crate) fn empty(cache: &Path) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if let Err(error) = std::fs::remove_file(&path) {
            warn!(%error, path = %path.display(), "a kept master could not be let go");
        }
    }
}

/// Returns `(entries, total_bytes)` of completed cached audio masters in
/// `cache`, skipping partial `.part` transfers and non-regular entries.
pub(crate) fn cache_usage(cache: &Path) -> (u64, u64) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return (0, 0);
    };
    let mut count = 0_u64;
    let mut bytes = 0_u64;
    for entry in entries.flatten() {
        let path = entry.path();
        if is_partial(&path) {
            continue;
        }
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if !kind.is_file() {
            continue;
        }
        if let Ok(meta) = entry.metadata() {
            count = count.saturating_add(1);
            bytes = bytes.saturating_add(meta.len());
        }
    }
    (count, bytes)
}

/// Lets the oldest masters kept in `cache` go until it holds no more than
/// `limit` bytes. It never lets go of one of `keep`, which the player has
/// open or is about to, nor of one being pulled.
pub(crate) fn trim(cache: &Path, limit: u64, keep: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    let mut kept: Vec<(SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let metadata = entry.metadata().ok().filter(std::fs::Metadata::is_file)?;
            Some((metadata.modified().ok()?, metadata.len(), entry.path()))
        })
        .collect();
    let mut total = kept
        .iter()
        .fold(0_u64, |total, (_, size, _)| total.saturating_add(*size));
    kept.sort();
    for (_, size, path) in kept {
        if total <= limit {
            break;
        }
        if keep.contains(&path) || is_partial(&path) {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        } else {
            warn!(path = %path.display(), "a kept master could not be let go");
        }
    }
}

/// Whether a file of the cache is one being pulled.
fn is_partial(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension == "part")
}

/// Tidies the cache as the server starts, when no pull can be under way:
/// what a pull cut off left is let go, and the cache is brought within
/// `limit`, which may have been lowered since it was filled, sparing `keep`.
pub(crate) fn tidy(cache: &Path, limit: u64, keep: &[PathBuf]) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if is_partial(&path)
            && let Err(error) = std::fs::remove_file(&path)
        {
            warn!(%error, path = %path.display(), "a master cut off as it was pulled could not be let go");
        }
    }
    trim(cache, limit, keep);
}

impl Catalog for HubCatalog {
    /// What a track shows, falling back to cached metadata while the hub does
    /// not answer so what plays from cache keeps its title.
    fn track(&self, appearance: Id) -> Result<Option<TrackDisplay>, Error> {
        match self.tracks(&[appearance]) {
            Ok(tracks) => Ok(tracks.into_iter().flatten().next()),
            Err(error) => {
                warn!(%error, "what a track shows could not be read from the hub");
                Ok(self.index.track(appearance))
            }
        }
    }

    /// Asked a few hundred at a time, so no answer outgrows a frame.
    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<TrackDisplay>>, Error> {
        let mut shown = Vec::with_capacity(appearances.len());
        let mut to_cache = Vec::new();
        for chunk in appearances.chunks(TRACKS_PER_CALL) {
            let read = self.read(&LinkTracksParams {
                appearances: chunk.to_vec(),
                release: None,
            })?;
            if read.tracks.len() != chunk.len() {
                return Err(Error::Playback(
                    "the hub answered for other tracks than were asked".to_owned(),
                ));
            }
            for summary in read.tracks.iter().flatten() {
                to_cache.push(summary.clone());
            }
            shown.extend(read.tracks.iter().map(|track| track.as_ref().map(display)));
        }
        if !to_cache.is_empty() {
            self.learn(|index| index.record_tracks(&to_cache));
        }
        Ok(shown)
    }

    /// Elsewhere until it is [fetched](Self::fetch), which checks one that is
    /// kept.
    fn copies(&self, appearance: Id, server: Id) -> Result<Vec<Copy>, Error> {
        self.local().copies(appearance, server)
    }

    fn first_listener(&self) -> Result<Option<Id>, Error> {
        let listener = self.read(&LinkTracksParams::default())?.listener;
        if let Some(listener) = listener {
            self.learn(|index| index.record_listener(listener));
        }
        Ok(listener)
    }

    fn unknown_appearance(&self, appearances: &[Id]) -> Result<Option<Id>, Error> {
        match self.tracks(appearances) {
            Ok(shown) => Ok(appearances
                .iter()
                .zip(shown.iter())
                .find(|(_, track)| track.is_none())
                .map(|(appearance, _)| *appearance)),
            Err(Error::HubUnreachable(_))
                if appearances
                    .iter()
                    .all(|id| self.index.is_cached(*id, &self.cache)) =>
            {
                Ok(None)
            }
            Err(error) => Err(error),
        }
    }

    fn said_again(&self, track: &mut TrackDisplay) -> Result<(), Error> {
        if let Some(again) = self.track(track.appearance)? {
            track.rating = again.rating;
            track.loved = again.loved;
        }
        Ok(())
    }

    fn release_tracks(&self, release: Id) -> Result<Option<Vec<TrackDisplay>>, Error> {
        let read = self.read(&LinkTracksParams {
            appearances: Vec::new(),
            release: Some(release),
        })?;
        if let Some(tracks) = &read.release {
            self.learn(|index| index.record_tracks(tracks));
        }
        Ok(read
            .release
            .map(|tracks| tracks.iter().map(display).collect()))
    }
}

impl Catalog for LocalHubCatalog {
    fn track(&self, appearance: Id) -> Result<Option<TrackDisplay>, Error> {
        Ok(self.index.track(appearance))
    }

    fn tracks(&self, appearances: &[Id]) -> Result<Vec<Option<TrackDisplay>>, Error> {
        Ok(appearances
            .iter()
            .map(|appearance| self.index.track(*appearance))
            .collect())
    }

    /// Elsewhere, whether or not a master is kept: the pull thread asks the
    /// hub for the current revision, and reads a kept master through before
    /// it is played. Neither is done with the player held.
    fn copies(&self, _appearance: Id, _server: Id) -> Result<Vec<Copy>, Error> {
        Ok(vec![Copy::elsewhere(
            Id::from_bytes([0; 16]),
            0,
            Id::from_bytes([0; 16]),
            0,
        )])
    }

    fn could_not_play(&self, source_item: Id, revision_no: i64) {
        self.index.note_undecodable(source_item, revision_no);
    }

    fn discard_fetched(&self, copy: &Copy) {
        self.could_not_play(copy.source_item(), copy.revision_no());
        if let Some(path) = copy.path(&HashMap::new())
            && path.parent() == Some(self.cache.as_path())
            && facts_of(&path) == Some(copy.facts())
        {
            discard(&path);
        }
    }

    fn first_listener(&self) -> Result<Option<Id>, Error> {
        Ok(self.index.listener())
    }

    fn unknown_appearance(&self, _appearances: &[Id]) -> Result<Option<Id>, Error> {
        Ok(None)
    }

    fn said_again(&self, _track: &mut TrackDisplay) -> Result<(), Error> {
        Ok(())
    }

    fn release_tracks(&self, _release: Id) -> Result<Option<Vec<TrackDisplay>>, Error> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, SystemTime};

    use ritornel_contract::{HubCopy, Id};

    use ritornel_engine::playback::Catalog;

    use super::{Checked, HubCache, LocalHubCatalog, digest_of, file_name, kept_path, tidy, trim};
    use crate::testing::Scratch;

    fn copy(item: u8, size_bytes: u64) -> HubCopy {
        HubCopy {
            source_item_id: Id::from_bytes([item; 16]),
            revision: 1,
            asset_id: Id::from_bytes([item; 16]),
            duration_ms: 1_000,
            size_bytes,
            extension: "flac".to_owned(),
        }
    }

    #[test]
    fn a_kept_master_is_held_to_its_digest_and_let_go_when_it_is_damaged() {
        let scratch = Scratch::new();
        let index = scratch.path().join("audio-index.json");
        let (appearance, copy) = (Id::from_bytes([9; 16]), copy(1, 64));
        let kept = kept_path(scratch.path(), &copy);
        std::fs::write(&kept, [7; 64]).unwrap();
        let cache = HubCache::open(Some(index.clone()));
        cache.record_cached_copy(appearance, copy.clone(), None);
        // With no digest there is nothing to hold it to.
        assert!(matches!(
            cache.check(&kept, &copy),
            Some(Checked::Unknown(_))
        ));
        assert!(cache.cached_copy(appearance, scratch.path()).is_some());

        let digest = (file_name(&kept), digest_of(&kept).unwrap());
        cache.record_cached_copy(appearance, copy.clone(), Some(digest));
        let cache = HubCache::open(Some(index));
        assert!(matches!(cache.check(&kept, &copy), Some(Checked::Sound(_))));

        std::fs::write(&kept, [8; 64]).unwrap();
        assert!(cache.is_cached(appearance, scratch.path()));
        assert!(cache.cached_copy(appearance, scratch.path()).is_none());
        assert!(!kept.exists());
    }

    /// A damaged master in a folder nothing can be removed from stays refused,
    /// though the cache is tidied and its index opened again.
    #[cfg(unix)]
    #[test]
    fn a_damaged_master_that_cannot_be_removed_is_never_played() {
        use std::os::unix::fs::PermissionsExt;

        let scratch = Scratch::new();
        let index = scratch.path().join("audio-index.json");
        let audio = scratch.path().join("audio");
        std::fs::create_dir(&audio).unwrap();
        let (appearance, copy) = (Id::from_bytes([9; 16]), copy(1, 64));
        let kept = kept_path(&audio, &copy);
        std::fs::write(&kept, [7; 64]).unwrap();
        let cache = HubCache::open(Some(index.clone()));
        let digest = (file_name(&kept), digest_of(&kept).unwrap());
        cache.record_cached_copy(appearance, copy.clone(), Some(digest));
        std::fs::write(&kept, [8; 64]).unwrap();

        let allow = |mode| {
            std::fs::set_permissions(&audio, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o500);
        for _ in 0..2 {
            assert!(cache.check(&kept, &copy).is_none());
            assert!(cache.cached_copy(appearance, &audio).is_none());
            cache.prune_missing(&audio);
        }
        let reopened = HubCache::open(Some(index));
        assert!(reopened.cached_copy(appearance, &audio).is_none());
        allow(0o700);

        // Pulled again, it plays.
        std::fs::write(&kept, [7; 64]).unwrap();
        let digest = (file_name(&kept), digest_of(&kept).unwrap());
        cache.record_cached_copy(appearance, copy, Some(digest));
        assert!(cache.cached_copy(appearance, &audio).is_some());
        // Once it is gone, so is what it was held to.
        std::fs::remove_file(&kept).unwrap();
        cache.prune_missing(&audio);
        assert!(cache.lock().digests.is_empty());
    }

    #[test]
    fn a_copy_that_would_not_decode_is_tried_after_the_others() {
        let cache = HubCache::open(None);
        let mut copies = [copy(1, 64), copy(2, 64), copy(3, 64)];
        let order = |copies: &[HubCopy]| -> Vec<u8> {
            copies
                .iter()
                .map(|copy| copy.source_item_id.as_bytes()[0])
                .collect()
        };
        cache.put_undecodable_last(&mut copies);
        assert_eq!(order(&copies), [1, 2, 3]);
        // As the player says of one that failed as it played.
        let local = LocalHubCatalog {
            cache: std::path::PathBuf::new(),
            index: std::sync::Arc::new(cache),
        };
        local.could_not_play(copies[0].source_item_id, 1);
        local.index.put_undecodable_last(&mut copies);
        assert_eq!(order(&copies), [2, 3, 1]);
    }

    #[test]
    fn the_oldest_masters_go_until_the_cache_fits_but_never_one_to_be_kept_or_being_pulled() {
        let scratch = Scratch::new();
        let cache = scratch.path().join("audio");
        std::fs::create_dir_all(&cache).unwrap();
        let start = SystemTime::now() - Duration::from_secs(3_600);
        // Oldest first: one being pulled, three kept, and the one just
        // pulled, each of 100 bytes.
        let names = ["e.part", "a.flac", "b.flac", "c.flac", "d.flac"];
        for (at, name) in names.iter().enumerate() {
            let file = std::fs::File::create(cache.join(name)).unwrap();
            file.set_len(100).unwrap();
            let at = start + Duration::from_secs(60 * u64::try_from(at).unwrap());
            file.set_modified(at).unwrap();
        }
        // The oldest kept plays again, and the newest was just pulled.
        let keep = [cache.join("a.flac"), cache.join("d.flac")];

        let left = || {
            let mut left: Vec<_> = std::fs::read_dir(&cache)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };
        // The two between go, oldest first, and no more than need to.
        trim(&cache, 400, &keep);
        assert_eq!(left(), ["a.flac", "c.flac", "d.flac", "e.part"]);
        trim(&cache, 1, &keep);
        assert_eq!(left(), ["a.flac", "d.flac", "e.part"]);

        // As the server starts, a pull cut off is let go, and a limit
        // lowered since is kept to, sparing what the player is paused on.
        tidy(&cache, 1, &keep[..1]);
        assert_eq!(left(), ["a.flac"]);
    }

    #[test]
    fn hub_cache_prunes_evicted_files_and_persists_cleanly_under_concurrent_writes() {
        use ritornel_contract::{HubCopy, Id};

        let scratch = Scratch::new();
        let cache_dir = scratch.path().join("audio");
        std::fs::create_dir_all(&cache_dir).unwrap();
        let index_path = scratch.path().join("audio-index.json");
        let cache = std::sync::Arc::new(HubCache::open(Some(index_path.clone())));

        std::thread::scope(|scope| {
            for i in 1_u8..=8 {
                let cache = std::sync::Arc::clone(&cache);
                let cache_dir = cache_dir.clone();
                scope.spawn(move || {
                    let appearance = Id::from_bytes([i; 16]);
                    let source_item = Id::from_bytes([i + 100; 16]);
                    let file_path = cache_dir.join(format!("{source_item}-1.flac"));
                    std::fs::write(&file_path, vec![i; 64]).unwrap();
                    cache.record_cached_copy(
                        appearance,
                        HubCopy {
                            source_item_id: source_item,
                            revision: 1,
                            asset_id: Id::from_bytes([i + 200; 16]),
                            duration_ms: 1000,
                            size_bytes: 64,
                            extension: "flac".to_owned(),
                        },
                        None,
                    );
                });
            }
        });

        let reopened = HubCache::open(Some(index_path.clone()));
        for i in 1_u8..=8 {
            assert!(
                reopened
                    .cached_copy(Id::from_bytes([i; 16]), &cache_dir)
                    .is_some()
            );
        }

        // Remove file 1 from disk and prune: index forgets appearance 1 while keeping 2..=8.
        let removed_item = Id::from_bytes([101; 16]);
        std::fs::remove_file(cache_dir.join(format!("{removed_item}-1.flac"))).unwrap();
        reopened.prune_missing(&cache_dir);
        let reopened2 = HubCache::open(Some(index_path));
        assert!(
            reopened2
                .cached_copy(Id::from_bytes([1; 16]), &cache_dir)
                .is_none()
        );
        assert!(
            reopened2
                .cached_copy(Id::from_bytes([2; 16]), &cache_dir)
                .is_some()
        );
    }

    #[test]
    fn hub_cache_caps_only_uncached_track_summaries() {
        use super::MAX_MEMORY_TRACKS;
        use ritornel_contract::{HubCopy, Id, TrackSummary};

        let make_id = |tag: u8, n: usize| {
            let mut bytes = [0u8; 16];
            bytes[0] = tag;
            bytes[8..16].copy_from_slice(&(n as u64).to_be_bytes());
            Id::from_bytes(bytes)
        };
        let make_summary = |id: Id| TrackSummary {
            appearance_id: id,
            recording_id: None,
            release_id: None,
            title: Some("Song".to_owned()),
            artist: None,
            album: None,
            disc_number: None,
            track_number: None,
            duration_ms: Some(1_000),
            art_id: None,
            rating: None,
            loved: false,
        };

        let cache = HubCache::open(None);
        {
            let mut state = cache.lock();
            for i in 0..MAX_MEMORY_TRACKS {
                let id = make_id(1, i);
                state.copies.insert(
                    id,
                    vec![HubCopy {
                        source_item_id: make_id(2, i),
                        revision: 1,
                        asset_id: make_id(3, i),
                        duration_ms: 1_000,
                        size_bytes: 64,
                        extension: "flac".to_owned(),
                    }],
                );
                state.tracks.insert(id, make_summary(id));
            }
        }

        // With MAX_MEMORY_TRACKS cached summaries already present, recording 1
        // new uncached summary must keep it (not evict it immediately).
        let fresh = make_id(9, 0);
        cache.record_tracks(&[make_summary(fresh)]);
        assert!(cache.track(fresh).is_some());

        // Adding MAX_MEMORY_TRACKS more uncached summaries brings uncached to
        // MAX_MEMORY_TRACKS + 1, evicting exactly 1 uncached entry while
        // preserving every cached summary.
        let batch: Vec<_> = (1..=MAX_MEMORY_TRACKS)
            .map(|i| make_summary(make_id(9, i)))
            .collect();
        cache.record_tracks(&batch);
        let state = cache.lock();
        let uncached = state
            .tracks
            .keys()
            .filter(|id| !state.copies.contains_key(id))
            .count();
        assert_eq!(uncached, MAX_MEMORY_TRACKS);
        assert_eq!(state.tracks.len(), MAX_MEMORY_TRACKS * 2);
        for i in 0..MAX_MEMORY_TRACKS {
            assert!(state.tracks.contains_key(&make_id(1, i)));
        }
    }
}
