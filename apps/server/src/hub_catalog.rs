//! What a satellite's player reads of the library: the hub's, through the
//! link. A track's master is pulled whole from the hub into the satellite's
//! own cache before it plays, and kept there for the next time. The pull is
//! done off the player ([`HubCatalog::fetch`]), which answers meanwhile.
//! See "Hub and satellites" in docs/internals/linking.md.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::SystemTime;

use ritornel_contract::methods::{LinkCopiesCall, LinkTracksCall, Method};
use ritornel_contract::{
    ErrorCode, HubCopy, Id, LinkCopies, LinkCopiesParams, LinkTracks, LinkTracksParams, RpcError,
    TrackSummary, route,
};
use ritornel_engine::Error;
use ritornel_engine::playback::{Catalog, Copy, FileFacts, TrackDisplay};
use tracing::{info, warn};

use crate::uplink::Uplink;

/// The most tracks one `link.tracks` asks for.
const TRACKS_PER_CALL: usize = 500;

/// The most entries persisted in the cached copy/metadata index.
const MAX_INDEX_ENTRIES: usize = 4_096;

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
}

#[derive(Debug, Default)]
struct CacheState {
    copies: HashMap<Id, Vec<HubCopy>>,
    tracks: HashMap<Id, TrackSummary>,
    listener: Option<Id>,
    fetch_failures: HashMap<Id, FetchFailure>,
}

/// What a satellite remembers locally of the hub's catalog: known copies and
/// track summaries persisted beside `cache/audio/`, plus transient pull
/// outcomes. Used so the player never holds its lock across hub RPCs and can
/// keep playing cached masters while the hub is silent.
#[derive(Debug)]
pub(crate) struct HubCache {
    index_path: Option<PathBuf>,
    state: Mutex<CacheState>,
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
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Returns a cached master on disk for `appearance`, if one is known and
    /// its size still matches what the hub advertised.
    pub(crate) fn cached_copy(&self, appearance: Id, cache_dir: &Path) -> Option<Copy> {
        let copies = {
            let state = self.lock();
            state.copies.get(&appearance).cloned()?
        };
        for copy in &copies {
            let kept = kept_path(cache_dir, copy);
            if let Some(facts) = facts_of(&kept).filter(|facts| facts.size_bytes == copy.size_bytes)
            {
                return Some(Copy::fetched(
                    copy.source_item_id,
                    copy.revision,
                    copy.asset_id,
                    copy.duration_ms,
                    kept,
                    facts,
                ));
            }
        }
        None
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

    /// Records the copies the hub offered for `appearance`, persisting
    /// non-empty lists to disk so cached masters remain playable after restart.
    pub(crate) fn record_copies(&self, appearance: Id, copies: Vec<HubCopy>) {
        let snapshot = {
            let mut state = self.lock();
            let changed = if copies.is_empty() {
                state.copies.remove(&appearance).is_some()
            } else {
                let prev = state.copies.get(&appearance);
                let differs = prev != Some(&copies);
                if differs {
                    if state.copies.len() >= MAX_INDEX_ENTRIES
                        && !state.copies.contains_key(&appearance)
                        && let Some(evict) = state.copies.keys().next().copied()
                    {
                        state.copies.remove(&evict);
                    }
                    state.copies.insert(appearance, copies);
                }
                differs
            };
            changed.then(|| PersistedCache {
                copies: state.copies.clone(),
                tracks: state.tracks.clone(),
            })
        };
        if let Some(persisted) = snapshot {
            self.persist(&persisted);
        }
    }

    /// Records track summaries read from the hub.
    pub(crate) fn record_tracks(&self, summaries: &[TrackSummary]) {
        let snapshot = {
            let mut state = self.lock();
            let mut changed = false;
            for summary in summaries {
                let differs = state.tracks.get(&summary.appearance_id) != Some(summary);
                if differs {
                    if state.tracks.len() >= MAX_INDEX_ENTRIES
                        && !state.tracks.contains_key(&summary.appearance_id)
                        && let Some(evict) = state.tracks.keys().next().copied()
                    {
                        state.tracks.remove(&evict);
                    }
                    state.tracks.insert(summary.appearance_id, summary.clone());
                    changed = true;
                }
            }
            changed.then(|| PersistedCache {
                copies: state.copies.clone(),
                tracks: state.tracks.clone(),
            })
        };
        if let Some(persisted) = snapshot {
            self.persist(&persisted);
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

    fn persist(&self, persisted: &PersistedCache) {
        let Some(path) = &self.index_path else {
            return;
        };
        if let Some(parent) = path.parent()
            && let Err(error) = std::fs::create_dir_all(parent)
        {
            warn!(%error, path = %parent.display(), "the cache directory could not be created");
            return;
        }
        let Ok(bytes) = serde_json::to_vec(persisted) else {
            return;
        };
        let temp = path.with_extension("json.tmp");
        if let Err(error) = std::fs::write(&temp, &bytes) {
            warn!(%error, path = %temp.display(), "the cached audio index could not be written");
            return;
        }
        if let Err(error) = std::fs::rename(&temp, path) {
            warn!(%error, path = %path.display(), "the cached audio index could not be replaced");
            let _ = std::fs::remove_file(&temp);
        }
    }
}

/// The hub's library, as a satellite's player reads it.
#[derive(Debug)]
pub(crate) struct HubCatalog {
    uplink: Arc<Uplink>,
    /// Where pulled masters are kept.
    cache: PathBuf,
    /// Local index of cached copies and track summaries.
    index: Arc<HubCache>,
}

/// A non-blocking view of [`HubCatalog`] used while the player lock is held:
/// serves cached masters and metadata strictly from memory and local disk
/// without ever issuing a network RPC to the hub.
#[derive(Debug)]
pub(crate) struct LocalHubCatalog {
    cache: PathBuf,
    index: Arc<HubCache>,
}

/// What asking the hub for an appearance's copies came to.
enum Offered {
    Answered(LinkCopies),
    Unreachable(String),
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
    /// a hub that did not answer from one that answered with no copies.
    fn offered(&self, appearance: Id) -> Offered {
        match self.call::<LinkCopiesCall>(&LinkCopiesParams { appearance }) {
            Ok(copies) => Offered::Answered(copies),
            Err(error) => {
                warn!(%error, "a track's copies could not be read from the hub");
                Offered::Unreachable(error.to_string())
            }
        }
    }

    /// Pulls the first of the hub's copies of an appearance that can be
    /// pulled into the cache, unless one is kept already, and returns it as
    /// the player opens it. It may take as long as the master takes to
    /// cross the network, so it is done off the player. Once `cancel` says
    /// so, or its sender has gone, a pull under way ends and its partial
    /// file is removed before this returns.
    pub(crate) fn fetch(
        &self,
        appearance: Id,
        cancel: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<Copy, Error> {
        let copies = match self.offered(appearance) {
            Offered::Answered(LinkCopies { copies }) => {
                self.index.record_copies(appearance, copies.clone());
                if self.index.track(appearance).is_none() {
                    let _ = self.tracks(&[appearance]);
                }
                copies
            }
            Offered::Unreachable(why) => {
                if let Some(copy) = self.index.cached_copy(appearance, &self.cache) {
                    return Ok(copy);
                }
                self.index
                    .record_fetch_failure(appearance, FetchFailure::Unreachable);
                return Err(Error::HubUnreachable(why));
            }
        };
        if copies.is_empty() {
            self.index
                .record_fetch_failure(appearance, FetchFailure::NoCopy);
            return Err(Error::Playback(
                "the hub has no copy of this track".to_owned(),
            ));
        }
        let mut last = Error::Playback("the hub has no copy of this track".to_owned());
        let mut all_unreachable = true;
        for copy in &copies {
            if *cancel.borrow() {
                return Err(stopping());
            }
            match self.pull(appearance, copy, cancel) {
                Ok(path) => {
                    let Some(facts) = facts_of(&path) else {
                        all_unreachable = false;
                        continue;
                    };
                    return Ok(Copy::fetched(
                        copy.source_item_id,
                        copy.revision,
                        copy.asset_id,
                        copy.duration_ms,
                        path,
                        facts,
                    ));
                }
                Err(error) => {
                    if !matches!(error, Error::HubUnreachable(_)) {
                        all_unreachable = false;
                    }
                    last = error;
                }
            }
        }
        self.index.record_fetch_failure(
            appearance,
            if all_unreachable {
                FetchFailure::Unreachable
            } else {
                FetchFailure::NoCopy
            },
        );
        Err(last)
    }

    /// The master, pulled from the hub if it is not kept here already.
    fn pull(
        &self,
        appearance: Id,
        copy: &HubCopy,
        cancel: &tokio::sync::watch::Receiver<bool>,
    ) -> Result<PathBuf, Error> {
        let kept = self.kept(copy);
        // Kept already. A kept master's time is never changed: the player
        // may have it open, and a file whose time changes is one it no
        // longer plays. So the cache lets go of the oldest pulled first.
        if facts_of(&kept).is_some_and(|facts| facts.size_bytes == copy.size_bytes) {
            return Ok(kept);
        }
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
        let credential = self.uplink.credential();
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
            return Err(stopping());
        };
        match pulled {
            Ok(bytes) if bytes == copy.size_bytes => {
                std::fs::rename(&part, &kept)
                    .inspect_err(|_| {
                        discard(&part);
                    })
                    .map_err(Error::Io)?;
                info!(
                    source_item = %copy.source_item_id,
                    bytes,
                    ms = started.elapsed().as_millis(),
                    "a master was pulled from the hub"
                );
                Ok(kept)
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

/// What a pull the server's stop ended says.
fn stopping() -> Error {
    Error::Playback("the server is stopping".to_owned())
}

/// Removes what a pull that did not finish wrote. One that cannot be
/// removed is said in the log: the next start removes it, as it does
/// what a crash leaves.
fn discard(part: &Path) {
    match std::fs::remove_file(part) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            warn!(%error, path = %part.display(), "a partial master could not be removed");
        }
        _ => {}
    }
}

/// Lets the oldest masters kept in `cache` go until it holds no more than
/// `limit` bytes. It never lets go of `keep`, the one just pulled, nor of
/// the newest other, which is playing or about to, nor of one being
/// pulled.
pub(crate) fn trim(cache: &Path, limit: u64, keep: Option<&Path>) {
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
    let pulling = |path: &Path| {
        path.extension()
            .is_some_and(|extension| extension == "part")
    };
    let newest = kept
        .iter()
        .rev()
        .find(|(_, _, path)| Some(path.as_path()) != keep && !pulling(path))
        .map(|(_, _, path)| path.clone());
    for (_, size, path) in kept {
        if Some(path.as_path()) == keep || Some(&path) == newest.as_ref() || pulling(&path) {
            continue;
        }
        if total <= limit {
            break;
        }
        if std::fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(size);
        } else {
            warn!(path = %path.display(), "a kept master could not be let go");
        }
    }
}

/// Tidies the cache as the server starts, when no pull can be under way:
/// what a pull cut off left is let go, and the cache is brought within
/// `limit`, which may have been lowered since it was filled.
pub(crate) fn tidy(cache: &Path, limit: u64) {
    let Ok(entries) = std::fs::read_dir(cache) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path
            .extension()
            .is_some_and(|extension| extension == "part")
            && let Err(error) = std::fs::remove_file(&path)
        {
            warn!(%error, path = %path.display(), "a master cut off as it was pulled could not be let go");
        }
    }
    trim(cache, limit, None);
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
            self.index.record_tracks(&to_cache);
        }
        Ok(shown)
    }

    /// The first of the hub's copies that is kept here, or, where none
    /// is, the first as one to be fetched. The hub has chosen their order.
    /// While the hub does not answer, a cached master already on disk still
    /// plays; otherwise returns [`Error::HubUnreachable`] so the player does
    /// not mistake hub silence for a missing track.
    fn copies(&self, appearance: Id, _server: Id) -> Result<Vec<Copy>, Error> {
        let copies = match self.offered(appearance) {
            Offered::Answered(LinkCopies { copies }) => {
                self.index.record_copies(appearance, copies.clone());
                copies
            }
            Offered::Unreachable(why) => {
                if let Some(copy) = self.index.cached_copy(appearance, &self.cache) {
                    return Ok(vec![copy]);
                }
                return Err(Error::HubUnreachable(why));
            }
        };
        for copy in &copies {
            let kept = self.kept(copy);
            if let Some(facts) = facts_of(&kept).filter(|facts| facts.size_bytes == copy.size_bytes)
            {
                return Ok(vec![Copy::fetched(
                    copy.source_item_id,
                    copy.revision,
                    copy.asset_id,
                    copy.duration_ms,
                    kept,
                    facts,
                )]);
            }
        }
        Ok(copies
            .first()
            .map(|copy| {
                Copy::elsewhere(
                    copy.source_item_id,
                    copy.revision,
                    copy.asset_id,
                    copy.duration_ms,
                )
            })
            .into_iter()
            .collect())
    }

    fn first_listener(&self) -> Result<Option<Id>, Error> {
        let listener = self.read(&LinkTracksParams::default())?.listener;
        if let Some(listener) = listener {
            self.index.record_listener(listener);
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
                    .all(|id| self.index.cached_copy(*id, &self.cache).is_some()) =>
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
            self.index.record_tracks(tracks);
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

    fn copies(&self, appearance: Id, _server: Id) -> Result<Vec<Copy>, Error> {
        if let Some(copy) = self.index.cached_copy(appearance, &self.cache) {
            return Ok(vec![copy]);
        }
        // Not cached on disk: hand off to the background puller, which asks
        // the hub off the player lock and distinguishes hub silence from a
        // definitive empty copy list.
        Ok(vec![Copy::elsewhere(
            Id::from_bytes([0; 16]),
            0,
            Id::from_bytes([0; 16]),
            0,
        )])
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

    use super::{tidy, trim};
    use crate::testing::Scratch;

    #[test]
    fn the_oldest_masters_go_until_the_cache_fits_but_never_the_newest_two_or_one_being_pulled() {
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
        // The one just pulled is the oldest of all, as a file whose time was
        // set by a clock that was wrong could be.
        let keep = cache.join("d.flac");
        std::fs::File::options()
            .append(true)
            .open(&keep)
            .unwrap()
            .set_modified(start - Duration::from_secs(60))
            .unwrap();

        let left = || {
            let mut left: Vec<_> = std::fs::read_dir(&cache)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            left.sort();
            left
        };
        // The newest besides it, which plays, stays too, and so does the
        // one being pulled.
        trim(&cache, 300, Some(&keep));
        assert_eq!(left(), ["c.flac", "d.flac", "e.part"]);
        // A cache already within its limit loses nothing.
        trim(&cache, 300, Some(&keep));
        assert_eq!(left(), ["c.flac", "d.flac", "e.part"]);

        // As the server starts, a pull cut off is let go, and a limit
        // lowered since is kept to, sparing the newest.
        tidy(&cache, 100);
        assert_eq!(left(), ["c.flac"]);
    }
}
