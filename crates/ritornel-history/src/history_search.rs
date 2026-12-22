//! `history.search`: finds heard artists, albums, and songs that have at least
//! one counted play in scope matching a text query, returning canonical
//! [`HeardArtist`], [`HeardAlbum`], and [`HeardSong`] rows ordered within each
//! kind with exact normalised name matches first, then plays in scope
//! descending and the standard History tie order.
//!
//! Backed by a lazily built, per-listener in-memory [`HistorySearchIndex`] held
//! on [`ritornel_store::LibraryStore`], invalidated only by commits that can
//! change search inputs and kept warm off the request path once used. Nothing
//! is stored on disk and no migration or extra SQLite index is required.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use ritornel_contract::{
    DEFAULT_HISTORY_SEARCH, Heard, HeardAlbum, HeardArtist, HeardSong, HistorySearchParams,
    HistorySearchResults, HistorySearchTotals, HistorySubject, MAX_HISTORY_SEARCH, TrackId,
};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_domain::normalize::{album_key, artist_key, title_key};
use ritornel_store::{
    HistorySnapshotToken, JobStop, SearchBuildTurn, SearchCacheSlot, SearchIndexStamp,
    SearchSnapshotMeta,
};
use rusqlite::{Connection, InterruptHandle, OptionalExtension};

use crate::answer::{ROOM, wire_bytes};
use crate::history_heard::{
    ALBUM_LIFETIME_BY_IDS, ALBUM_SERIES_BY_IDS, ALBUM_TALLIES_ALL, ARTIST_LIFETIME_BY_IDS,
    ARTIST_NAMES_BY_IDS_BATCH, ARTIST_SERIES_BY_IDS, ARTIST_TALLIES_ALL, AlbumCanonKey,
    CountedFilter, DATED_ARTISTS_RANGE, FastHashMap, FastHashSet, HEARD_ARTIST_BY_ID,
    HeardAlbumTarget, IdMap, LifetimeStats, NO_ARTIST_SLOT, NO_TITLE_KEY, PlayScope,
    ResolvedHeardArtist, SONGS_BOUND_ALL, SONGS_BOUND_PAGE_DETAIL, SONGS_OBS_BY_PLAY,
    SONGS_UNBOUND_ALL, SONGS_UNBOUND_ARTIST_DETAIL, SmallCounts, Tally, best_spelling,
    build_song_albums, cmp_artist_tie, cmp_titled_tie, follow_successor, for_each_counted_play,
    for_each_grouped_play, hydrate_album_art_and_artists, intern_title_key,
    is_unbound_pair_identity, load_artist_images, load_bound_songs_meta, load_entity_successors,
    load_heard_album_targets, load_heard_artists, load_live_recording_ids,
    load_recording_fallback_covers, load_scrobble_subject_keys, obs_title, parse_date_range,
    parse_when, resolve_heard_albums_for_songs, resolve_heard_albums_index,
    resolve_unbound_song_slot, revision, scrobble_subject_title, unbound_artist_subject,
    unbound_song_subject, unowned_album_artists,
};
use crate::{Error, Id, Today};

/// Covering-index range lookup on `play_event_artist_listed` for a bounded set
/// of matching `heard_artist.id`s inside an inclusive local date range.
pub(crate) const SEARCH_ARTIST_DATED_BY_IDS: &str = concat!(
    "SELECT pa.heard_artist_id AS key_id, pa.local_date_ymd AS local_date, ",
    "pa.event_at_ms AS at_ms ",
    "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 ",
    "AND pa.heard_artist_id IN (SELECT value FROM json_each(?2)) ",
    "AND pa.local_date_ymd >= ?3 AND pa.local_date_ymd <= ?4"
);

/// Indexed lookup of `artist_credit_id`s referencing merged `entity_successor`
/// artists (only executed when `entity_successor` is non-empty).
pub(crate) const SEARCH_MERGED_CREDITS_SQL: &str = concat!(
    "SELECT acn.artist_credit_id AS credit_id, acn.artist_id AS artist_id, ",
    "acn.position AS pos ",
    "FROM artist_credit_name acn ",
    "WHERE acn.artist_id IN (SELECT value FROM json_each(?1))"
);

/// Keyed credit-id lookup for played library release groups (only executed
/// during cold index build when `entity_successor` has merged artists).
pub(crate) const SEARCH_GROUP_CREDITS_SQL: &str = concat!(
    "SELECT rg.id AS target_id, shown.display_artist_credit_id AS credit_id ",
    "FROM release_group rg ",
    "LEFT JOIN release shown ON shown.id = coalesce(rg.display_release_id, ",
    "  (SELECT r.id FROM release r WHERE r.release_group_id = rg.id ",
    "     AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id) ",
    "   ORDER BY r.id LIMIT 1)) ",
    "WHERE rg.id IN (SELECT value FROM json_each(?1))"
);

/// Keyed credit-id lookup for played bound recordings (only executed during
/// cold index build when `entity_successor` has merged artists).
pub(crate) const SEARCH_RECORDING_CREDITS_SQL: &str = concat!(
    "SELECT r.id AS target_id, r.display_artist_credit_id AS credit_id ",
    "FROM recording r ",
    "WHERE r.id IN (SELECT value FROM json_each(?1))"
);

const NO_IDX: u32 = u32::MAX;
const AMBIGUOUS_SONG: u32 = u32::MAX - 1;
const AMBIGUOUS_PACKED: u64 = u64::MAX;
const ARTIST_SEEK_HID_LIMIT: usize = 64;

#[inline]
fn pack_song_key(artist_slot: u32, title_key_id: u32) -> u64 {
    (u64::from(artist_slot) << 32) | u64::from(title_key_id)
}

struct SearchQuery {
    /// The words to match, without a leading "the" that others follow: an
    /// artist is keyed without it, and an album or song is found by its
    /// artist's name as the artist is.
    words: Vec<String>,
    artist_exact: String,
    album_exact: String,
    song_exact: String,
}

impl SearchQuery {
    fn parse(raw: &str) -> Self {
        let album_exact = album_key(raw);
        let artist_exact = artist_key(raw);
        let song_exact = title_key(raw);
        let raw_words: Vec<&str> = album_exact.split_whitespace().collect();
        let matched = match raw_words.as_slice() {
            [first, rest @ ..] if *first == "the" && !rest.is_empty() => rest,
            all => all,
        };
        let mut words: Vec<String> = matched.iter().map(|&s| s.to_owned()).collect();
        words.sort_unstable();
        words.dedup();
        Self {
            words,
            artist_exact,
            album_exact,
            song_exact,
        }
    }

    fn is_empty(&self) -> bool {
        self.words.is_empty()
    }
}

/// Compact sorted CSR mapping distinct normalised keys (either individual words
/// for prefix lookup or whole names for exact lookup) to sorted unique `u32`
/// entity indices.
struct KeyPostings {
    key_bytes: String,
    key_offsets: Vec<u32>,
    posting_offsets: Vec<u32>,
    postings: Vec<u32>,
}

struct KeyPostingsBuilder {
    key_ids: FastHashMap<String, u32>,
    keys: Vec<String>,
    pairs: Vec<(u32, u32)>,
}

impl KeyPostingsBuilder {
    fn new() -> Self {
        Self {
            key_ids: FastHashMap::default(),
            keys: Vec::new(),
            pairs: Vec::new(),
        }
    }

    fn add_key(&mut self, entity: u32, key: &str) {
        if key.is_empty() {
            return;
        }
        let kid = match self.key_ids.get(key) {
            Some(&id) => id,
            None => {
                let Ok(id) = u32::try_from(self.keys.len()) else {
                    return;
                };
                self.keys.push(key.to_owned());
                self.key_ids.insert(key.to_owned(), id);
                id
            }
        };
        self.pairs.push((kid, entity));
    }

    fn add_words(&mut self, entity: u32, normalised: &str) {
        for word in normalised.split_whitespace() {
            self.add_key(entity, word);
        }
    }

    fn finish(mut self) -> KeyPostings {
        let len = self.keys.len();
        let mut order: Vec<u32> = (0..len as u32).collect();
        order.sort_unstable_by(|&a, &b| self.keys.get(a as usize).cmp(&self.keys.get(b as usize)));
        let mut remap = vec![0u32; len];
        let mut total_bytes = 0usize;
        for (new_id, &old_id) in order.iter().enumerate() {
            if let Some(slot) = remap.get_mut(old_id as usize) {
                *slot = new_id as u32;
            }
            if let Some(key) = self.keys.get(old_id as usize) {
                total_bytes += key.len();
            }
        }
        let mut key_bytes = String::with_capacity(total_bytes);
        let mut key_offsets = Vec::with_capacity(len + 1);
        key_offsets.push(0);
        for &old_id in &order {
            if let Some(key) = self.keys.get(old_id as usize) {
                key_bytes.push_str(key);
            }
            key_offsets.push(key_bytes.len() as u32);
        }
        for (kid, _) in &mut self.pairs {
            if let Some(&mapped) = remap.get(*kid as usize) {
                *kid = mapped;
            }
        }
        self.pairs.sort_unstable();
        self.pairs.dedup();

        let mut posting_offsets = Vec::with_capacity(len + 1);
        let mut postings = Vec::with_capacity(self.pairs.len());
        let mut cursor = 0usize;
        posting_offsets.push(0);
        for kid in 0..len as u32 {
            while let Some(&(pair_kid, entity)) = self.pairs.get(cursor) {
                if pair_kid != kid {
                    break;
                }
                postings.push(entity);
                cursor += 1;
            }
            posting_offsets.push(postings.len() as u32);
        }
        key_bytes.shrink_to_fit();
        key_offsets.shrink_to_fit();
        posting_offsets.shrink_to_fit();
        postings.shrink_to_fit();
        KeyPostings {
            key_bytes,
            key_offsets,
            posting_offsets,
            postings,
        }
    }
}

impl KeyPostings {
    #[inline]
    fn key_len(&self) -> usize {
        self.key_offsets.len().saturating_sub(1)
    }

    #[inline]
    fn key(&self, idx: usize) -> &str {
        let s = self.key_offsets.get(idx).copied().unwrap_or(0) as usize;
        let e = self.key_offsets.get(idx + 1).copied().unwrap_or(0) as usize;
        self.key_bytes.get(s..e).unwrap_or("")
    }

    fn exact(&self, exact: &str) -> &[u32] {
        let n = self.key_len();
        if n == 0 || exact.is_empty() {
            return &[];
        }
        let pos = partition_point_index(n, |i| self.key(i) < exact);
        if pos < n && self.key(pos) == exact {
            let s = self.posting_offsets.get(pos).copied().unwrap_or(0) as usize;
            let e = self.posting_offsets.get(pos + 1).copied().unwrap_or(0) as usize;
            self.postings.get(s..e).unwrap_or(&[])
        } else {
            &[]
        }
    }

    fn prefix_posting_span(&self, prefix: &str) -> (usize, usize) {
        let n = self.key_len();
        if n == 0 || prefix.is_empty() {
            return (0, 0);
        }
        let lo = partition_point_index(n, |i| self.key(i) < prefix);
        if lo == n || !self.key(lo).starts_with(prefix) {
            return (0, 0);
        }
        let hi = lo + partition_point_index(n - lo, |off| self.key(lo + off).starts_with(prefix));
        (
            self.posting_offsets.get(lo).copied().unwrap_or(0) as usize,
            self.posting_offsets.get(hi).copied().unwrap_or(0) as usize,
        )
    }

    fn match_all(&self, words: &[String], entity_count: usize) -> Option<(Vec<u64>, u64)> {
        if words.is_empty() || entity_count == 0 {
            return None;
        }
        let mut spans: Vec<(usize, usize)> = Vec::with_capacity(words.len());
        for w in words {
            let (s, e) = self.prefix_posting_span(w);
            if s == e {
                return None;
            }
            spans.push((s, e));
        }
        spans.sort_unstable_by_key(|&(s, e)| e - s);
        let bit_words = entity_count.div_ceil(64);
        let mut acc = vec![0u64; bit_words];
        let &(first_s, first_e) = spans.first()?;
        for &e in self.postings.get(first_s..first_e).unwrap_or(&[]) {
            let idx = e as usize;
            if let Some(word) = acc.get_mut(idx >> 6) {
                *word |= 1u64 << (idx & 63);
            }
        }
        if let Some(rest) = spans.get(1..)
            && !rest.is_empty()
        {
            let mut cur = vec![0u64; bit_words];
            for &(s, e) in rest {
                cur.fill(0);
                for &ent in self.postings.get(s..e).unwrap_or(&[]) {
                    let idx = ent as usize;
                    if let Some(word) = cur.get_mut(idx >> 6) {
                        *word |= 1u64 << (idx & 63);
                    }
                }
                let mut any = 0u64;
                for (a, &c) in acc.iter_mut().zip(&cur) {
                    *a &= c;
                    any |= *a;
                }
                if any == 0 {
                    return None;
                }
            }
        }
        let total: u64 = acc.iter().map(|w| u64::from(w.count_ones())).sum();
        (total > 0).then_some((acc, total))
    }

    #[cfg(feature = "test-helpers")]
    fn memory_bytes(&self) -> usize {
        self.key_bytes.capacity()
            + self.key_offsets.capacity() * std::mem::size_of::<u32>()
            + self.posting_offsets.capacity() * std::mem::size_of::<u32>()
            + self.postings.capacity() * std::mem::size_of::<u32>()
    }
}

#[inline]
fn partition_point_index(len: usize, mut pred: impl FnMut(usize) -> bool) -> usize {
    let (mut lo, mut hi) = (0usize, len);
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if pred(mid) {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    lo
}

#[inline]
fn bit_is_set(bits: &[u64], idx: usize) -> bool {
    bits.get(idx >> 6)
        .is_some_and(|&w| (w & (1u64 << (idx & 63))) != 0)
}

/// Flat CSR storage of `Vec<i64>` per indexed entity.
struct IdGroups {
    offsets: Vec<u32>,
    ids: Vec<i64>,
}

impl IdGroups {
    fn from_vecs(groups: impl IntoIterator<Item = Vec<i64>>) -> Self {
        let mut offsets = vec![0u32];
        let mut ids = Vec::new();
        for g in groups {
            ids.extend_from_slice(&g);
            offsets.push(ids.len() as u32);
        }
        offsets.shrink_to_fit();
        ids.shrink_to_fit();
        Self { offsets, ids }
    }

    #[inline]
    fn get(&self, idx: usize) -> &[i64] {
        let s = self.offsets.get(idx).copied().unwrap_or(0) as usize;
        let e = self.offsets.get(idx + 1).copied().unwrap_or(0) as usize;
        self.ids.get(s..e).unwrap_or(&[])
    }

    #[cfg(feature = "test-helpers")]
    fn memory_bytes(&self) -> usize {
        self.offsets.capacity() * std::mem::size_of::<u32>()
            + self.ids.capacity() * std::mem::size_of::<i64>()
    }
}

/// Packed CSR table of distinct `title_key` strings indexed by `title_key_id`.
struct PackedStrings {
    bytes: String,
    offsets: Vec<u32>,
}

impl PackedStrings {
    fn from_vecs(items: &[String]) -> Self {
        let mut bytes = String::with_capacity(items.iter().map(String::len).sum());
        let mut offsets = Vec::with_capacity(items.len() + 1);
        offsets.push(0);
        for s in items {
            bytes.push_str(s);
            offsets.push(bytes.len() as u32);
        }
        Self { bytes, offsets }
    }

    #[inline]
    fn get(&self, idx: u32) -> &str {
        let i = idx as usize;
        let s = self.offsets.get(i).copied().unwrap_or(0) as usize;
        let e = self.offsets.get(i + 1).copied().unwrap_or(0) as usize;
        self.bytes.get(s..e).unwrap_or("")
    }

    #[cfg(feature = "test-helpers")]
    fn memory_bytes(&self) -> usize {
        self.bytes.capacity() + self.offsets.capacity() * std::mem::size_of::<u32>()
    }
}

struct AlbumEntry {
    canon_key: AlbumCanonKey,
    tie_rank: u32,
}

#[derive(Clone, Copy)]
enum SongRef {
    Bound(i64),
    Unbound { artist_slot: u32, title_key_id: u32 },
}

struct SongEntry {
    kind: SongRef,
    tie_rank: u32,
}

struct UnboundCount {
    plays: u64,
    artist_row: Option<(bool, i64)>,
}

/// Lazily built, per-listener in-memory search index for `history.search`.
pub(crate) struct HistorySearchIndex {
    artist_tie_ranks: Vec<u32>,
    artist_hids: IdGroups,
    artist_words: KeyPostings,
    artist_exact: KeyPostings,
    artist_by_ha_id: IdMap<u32>,

    albums: Vec<AlbumEntry>,
    album_hids: IdGroups,
    album_words: KeyPostings,
    album_exact: KeyPostings,
    album_by_hid: IdMap<u32>,

    songs: Vec<SongEntry>,
    song_words: KeyPostings,
    song_exact: KeyPostings,
    song_by_rec_id: IdMap<u32>,
    song_by_item_id: IdMap<u32>,
    ambiguous_pe_to_song: FastHashMap<i64, u32>,
    slot_hids: IdGroups,
    slot_artist_is_unbound: IdMap<bool>,
    title_keys: PackedStrings,
    recording_predecessors: FastHashMap<i64, Vec<i64>>,
}

/// Cancellation trigger for an off-path History search index warm-up build.
///
/// Calling [`cancel`](Self::cancel) sets the flag checked between build stages
/// and interrupts any in-flight SQLite query on the warming connection so
/// shutdown unwinds immediately.
#[derive(Default)]
pub struct SearchWarmCancel {
    cancelled: AtomicBool,
    interrupt: Mutex<Option<InterruptHandle>>,
}

impl std::fmt::Debug for SearchWarmCancel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchWarmCancel")
            .field("cancelled", &self.cancelled.load(Ordering::Relaxed))
            .finish()
    }
}

impl SearchWarmCancel {
    /// Creates an uncancelled trigger.
    pub fn new() -> Self {
        Self::default()
    }

    /// Cancels the build and interrupts any attached SQLite query.
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        if let Ok(guard) = self.interrupt.lock()
            && let Some(handle) = guard.as_ref()
        {
            handle.interrupt();
        }
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    fn attach(&self, connection: &Connection) -> WarmInterruptGuard<'_> {
        let handle = connection.get_interrupt_handle();
        if let Ok(mut guard) = self.interrupt.lock() {
            *guard = Some(handle);
            if self.is_cancelled()
                && let Some(active) = guard.as_ref()
            {
                active.interrupt();
            }
        }
        WarmInterruptGuard(self)
    }
}

struct WarmInterruptGuard<'a>(&'a SearchWarmCancel);

impl Drop for WarmInterruptGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.0.interrupt.lock() {
            *guard = None;
        }
    }
}

fn check_warm_cancelled(cancel: Option<&AtomicBool>) -> Result<(), Error> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(Error::JobStopped(JobStop::Shutdown));
    }
    Ok(())
}

fn map_interrupted(err: Error, cancel: Option<&AtomicBool>) -> Error {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire))
        && matches!(
            &err,
            Error::Sqlite(rusqlite::Error::SqliteFailure(code, _))
                if code.code == rusqlite::ErrorCode::OperationInterrupted
        )
    {
        return Error::JobStopped(JobStop::Shutdown);
    }
    err
}

impl HistorySearchIndex {
    #[cfg(feature = "test-helpers")]
    pub(crate) fn memory_bytes(&self) -> usize {
        self.artist_tie_ranks.capacity() * std::mem::size_of::<u32>()
            + self.artist_hids.memory_bytes()
            + self.artist_words.memory_bytes()
            + self.artist_exact.memory_bytes()
            + self.artist_by_ha_id.memory_bytes()
            + self.albums.capacity() * std::mem::size_of::<AlbumEntry>()
            + self.album_hids.memory_bytes()
            + self.album_words.memory_bytes()
            + self.album_exact.memory_bytes()
            + self.album_by_hid.memory_bytes()
            + self.songs.capacity() * std::mem::size_of::<SongEntry>()
            + self.song_words.memory_bytes()
            + self.song_exact.memory_bytes()
            + self.song_by_rec_id.memory_bytes()
            + self.song_by_item_id.memory_bytes()
            + self.ambiguous_pe_to_song.capacity()
                * (std::mem::size_of::<i64>() + std::mem::size_of::<u32>() + 1)
            + self.slot_hids.memory_bytes()
            + self.slot_artist_is_unbound.memory_bytes()
            + self.title_keys.memory_bytes()
            + self
                .recording_predecessors
                .values()
                .map(|v| v.capacity() * std::mem::size_of::<i64>())
                .sum::<usize>()
    }

    #[inline]
    fn unbound_play_song(&self, pe_id: i64, source_item_id: Option<i64>) -> Option<u32> {
        match source_item_id.and_then(|sid| self.song_by_item_id.get(sid, NO_IDX)) {
            Some(AMBIGUOUS_SONG) | None => self.ambiguous_pe_to_song.get(&pe_id).copied(),
            Some(idx) => Some(idx),
        }
    }

    fn build(
        connection: &Connection,
        listener: i64,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, Error> {
        check_warm_cancelled(cancel)?;

        let heard_artists =
            load_heard_artists(connection).map_err(|e| map_interrupted(e, cancel))?;
        check_warm_cancelled(cancel)?;
        let successors =
            load_entity_successors(connection).map_err(|e| map_interrupted(e, cancel))?;
        let merged_credits = load_merged_credit_artists(connection, &successors)
            .map_err(|e| map_interrupted(e, cancel))?;
        let mut ordered_hids: Vec<i64> = heard_artists.keys().copied().collect();
        ordered_hids.sort_unstable();

        // ---- 1. Artists ----
        check_warm_cancelled(cancel)?;
        let artist_plays = count_keyed_plays(connection, ARTIST_TALLIES_ALL, listener)
            .map_err(|e| map_interrupted(e, cancel))?;
        let mut canon_artists: FastHashMap<i64, (Vec<i64>, u64)> = FastHashMap::default();
        let mut raw_artists: Vec<(Vec<i64>, String, String, i64, u64)> = Vec::new();
        for &hid in &ordered_hids {
            let Some(info) = heard_artists.get(&hid) else {
                continue;
            };
            let plays = artist_plays.get(&hid).copied().unwrap_or(0);
            match info.canonical_artist {
                Some(cid) => {
                    let e = canon_artists.entry(cid).or_default();
                    e.0.push(hid);
                    e.1 += plays;
                }
                None if plays > 0 => {
                    raw_artists.push((vec![hid], info.name.clone(), info.key.clone(), -hid, plays));
                }
                None => {}
            }
        }
        let mut canon_cids: Vec<i64> = canon_artists.keys().copied().collect();
        canon_cids.sort_unstable();
        for cid in canon_cids {
            if let Some((mut hids, plays)) = canon_artists.remove(&cid)
                && plays > 0
            {
                hids.sort_unstable();
                if let Some(info) = hids.first().and_then(|h| heard_artists.get(h)) {
                    raw_artists.push((hids, info.name.clone(), info.key.clone(), cid, plays));
                }
            }
        }
        raw_artists.sort_by(|a, b| {
            Reverse(a.4)
                .cmp(&Reverse(b.4))
                .then_with(|| cmp_artist_tie(&a.2, a.3, &b.2, b.3))
        });
        let artist_tie_ranks = compute_tie_ranks(raw_artists.len(), |i, j| {
            match (raw_artists.get(i), raw_artists.get(j)) {
                (Some(a), Some(b)) => cmp_artist_tie(&a.2, a.3, &b.2, b.3),
                _ => std::cmp::Ordering::Equal,
            }
        });
        let (mut artist_wb, mut artist_eb) = (KeyPostingsBuilder::new(), KeyPostingsBuilder::new());
        let mut artist_hid_pairs: Vec<(i64, u32)> = Vec::new();
        let mut artist_hid_vecs = Vec::with_capacity(raw_artists.len());
        for (idx, (hids, name, key, _, _)) in raw_artists.into_iter().enumerate() {
            let e = idx as u32;
            artist_wb.add_words(e, &key);
            artist_wb.add_words(e, &album_key(&name));
            artist_eb.add_key(e, &key);
            artist_hid_pairs.extend(hids.iter().map(|&h| (h, e)));
            artist_hid_vecs.push(hids);
        }
        let artist_hids = IdGroups::from_vecs(artist_hid_vecs);
        let artist_words = artist_wb.finish();
        let artist_exact = artist_eb.finish();
        let artist_by_ha_id = IdMap::from_pairs(artist_hid_pairs, NO_IDX);

        // ---- 2. Albums ----
        check_warm_cancelled(cancel)?;
        let album_targets =
            load_heard_album_targets(connection).map_err(|e| map_interrupted(e, cancel))?;
        let album_plays = count_keyed_plays(connection, ALBUM_TALLIES_ALL, listener)
            .map_err(|e| map_interrupted(e, cancel))?;
        let mut group_albums: FastHashMap<i64, (Vec<i64>, u64)> = FastHashMap::default();
        let mut unbound_albums: Vec<(i64, u64)> = Vec::new();
        let mut target_hids: Vec<i64> = album_targets.keys().copied().collect();
        target_hids.sort_unstable();
        for hid in target_hids {
            let plays = album_plays.get(&hid).copied().unwrap_or(0);
            let Some(&target) = album_targets.get(&hid) else {
                continue;
            };
            match target {
                HeardAlbumTarget::Group(gid) => {
                    let e = group_albums.entry(gid).or_default();
                    e.0.push(hid);
                    e.1 += plays;
                }
                HeardAlbumTarget::Unbound if plays > 0 => unbound_albums.push((hid, plays)),
                HeardAlbumTarget::Unbound => {}
            }
        }
        let mut rep_hids: BTreeSet<i64> = BTreeSet::new();
        let mut played_gids: Vec<i64> = Vec::new();
        for (&gid, (hids, plays)) in &group_albums {
            if *plays > 0
                && let Some(&first) = hids.first()
            {
                rep_hids.insert(first);
                played_gids.push(gid);
            }
        }
        rep_hids.extend(unbound_albums.iter().map(|&(h, _)| h));
        let album_meta = resolve_heard_albums_index(connection, &rep_hids)?;
        let group_credits = if !merged_credits.is_empty() && !played_gids.is_empty() {
            played_gids.sort_unstable();
            load_id_credits(connection, SEARCH_GROUP_CREDITS_SQL, &played_gids)?
        } else {
            FastHashMap::default()
        };

        struct RawAlbum {
            canon_key: AlbumCanonKey,
            hids: Vec<i64>,
            key: String,
            artist_key: String,
            name: String,
            artist_name: String,
            credit_id: Option<i64>,
            tie: i64,
            plays: u64,
        }
        let mut raw_albums: Vec<RawAlbum> = Vec::with_capacity(rep_hids.len());
        let mut ordered_gids: Vec<i64> = group_albums.keys().copied().collect();
        ordered_gids.sort_unstable();
        for gid in ordered_gids {
            if let Some((mut hids, plays)) = group_albums.remove(&gid)
                && plays > 0
            {
                hids.sort_unstable();
                if let Some(info) = hids.first().and_then(|h| album_meta.get(h)) {
                    raw_albums.push(RawAlbum {
                        canon_key: AlbumCanonKey::Group(gid),
                        hids,
                        key: info.key.clone(),
                        artist_key: info.artist_key.clone(),
                        name: info.name.clone(),
                        artist_name: info.artist_name.clone(),
                        credit_id: group_credits.get(&gid).copied(),
                        tie: gid,
                        plays,
                    });
                }
            }
        }
        for (hid, plays) in unbound_albums {
            if let Some(info) = album_meta.get(&hid) {
                raw_albums.push(RawAlbum {
                    canon_key: AlbumCanonKey::Unbound(hid),
                    hids: vec![hid],
                    key: info.key.clone(),
                    artist_key: info.artist_key.clone(),
                    name: info.name.clone(),
                    artist_name: info.artist_name.clone(),
                    credit_id: None,
                    tie: -hid,
                    plays,
                });
            }
        }
        raw_albums.sort_by(|a, b| {
            Reverse(a.plays).cmp(&Reverse(b.plays)).then_with(|| {
                cmp_titled_tie(&a.key, &a.artist_key, a.tie, &b.key, &b.artist_key, b.tie)
            })
        });
        let album_tie_ranks = compute_tie_ranks(raw_albums.len(), |i, j| {
            match (raw_albums.get(i), raw_albums.get(j)) {
                (Some(a), Some(b)) => {
                    cmp_titled_tie(&a.key, &a.artist_key, a.tie, &b.key, &b.artist_key, b.tie)
                }
                _ => std::cmp::Ordering::Equal,
            }
        });
        let (mut album_wb, mut album_eb) = (KeyPostingsBuilder::new(), KeyPostingsBuilder::new());
        let mut album_hid_pairs: Vec<(i64, u32)> = Vec::new();
        let mut albums = Vec::with_capacity(raw_albums.len());
        let mut album_hid_vecs = Vec::with_capacity(raw_albums.len());
        for (idx, raw) in raw_albums.into_iter().enumerate() {
            let e = idx as u32;
            album_wb.add_words(e, &raw.key);
            album_wb.add_words(e, &album_key(&raw.name));
            album_wb.add_words(e, &raw.artist_key);
            album_wb.add_words(e, &album_key(&raw.artist_name));
            add_merged_credit_words(&mut album_wb, e, raw.credit_id, &merged_credits);
            album_eb.add_key(e, &raw.key);
            album_hid_pairs.extend(raw.hids.iter().map(|&h| (h, e)));
            albums.push(AlbumEntry {
                canon_key: raw.canon_key,
                tie_rank: album_tie_ranks.get(idx).copied().unwrap_or(0),
            });
            album_hid_vecs.push(raw.hids);
        }
        let album_hids = IdGroups::from_vecs(album_hid_vecs);
        let album_words = album_wb.finish();
        let album_exact = album_eb.finish();
        let album_by_hid = IdMap::from_pairs(album_hid_pairs, NO_IDX);

        // ---- 3. Songs ----
        check_warm_cancelled(cancel)?;
        let (row_to_artist_slot, slot_artist_is_unbound, slot_hids) =
            build_artist_slots(&heard_artists, &ordered_hids);

        let mut bound_plays: FastHashMap<i64, u64> = FastHashMap::default();
        {
            let mut stmt = connection
                .prepare_cached(SONGS_BOUND_ALL)
                .map_err(|e| map_interrupted(Error::from(e), cancel))?;
            let c_rec = stmt.column_index("recording_id")?;
            let mut rows = stmt
                .query([listener])
                .map_err(|e| map_interrupted(Error::from(e), cancel))?;
            while let Some(row) = rows
                .next()
                .map_err(|e| map_interrupted(Error::from(e), cancel))?
            {
                let cid = follow_successor(&successors, row.get(c_rec)?);
                *bound_plays.entry(cid).or_default() += 1;
            }
        }
        check_warm_cancelled(cancel)?;
        let mut played_rids: Vec<i64> = bound_plays.keys().copied().collect();
        played_rids.sort_unstable();
        let live_rids = load_live_recording_ids(connection, &played_rids)?;
        played_rids.retain(|rid| live_rids.contains(rid));
        let bound_meta = load_bound_songs_meta(connection, &played_rids)?;
        let rec_credits = if !merged_credits.is_empty() && !played_rids.is_empty() {
            load_id_credits(connection, SEARCH_RECORDING_CREDITS_SQL, &played_rids)?
        } else {
            FastHashMap::default()
        };
        let mut recording_predecessors: FastHashMap<i64, Vec<i64>> = FastHashMap::default();
        let mut pred_ids: Vec<i64> = successors.keys().copied().collect();
        pred_ids.sort_unstable();
        for eid in pred_ids {
            let cid = follow_successor(&successors, eid);
            if bound_meta.contains_key(&cid) {
                recording_predecessors.entry(cid).or_default().push(eid);
            }
        }

        let mut title_keys_vec: Vec<String> = Vec::new();
        let mut key_to_id: FastHashMap<String, u32> = FastHashMap::default();
        let subjects = load_scrobble_subject_keys(connection, &mut title_keys_vec, &mut key_to_id)?;

        let mut unbound_counts: FastHashMap<u64, UnboundCount> =
            FastHashMap::with_capacity_and_hasher(title_keys_vec.len(), Default::default());
        let mut item_song: FastHashMap<i64, u64> = FastHashMap::default();
        let mut fallback_plays: Vec<(i64, Option<i64>, Option<i64>)> = Vec::new();
        check_warm_cancelled(cancel)?;
        {
            let mut stmt = connection
                .prepare_cached(SONGS_UNBOUND_ALL)
                .map_err(|e| map_interrupted(Error::from(e), cancel))?;
            let c_pe = stmt.column_index("pe_id")?;
            let c_item = stmt.column_index("source_item_id")?;
            let c_pa_id = stmt.column_index("pa_id")?;
            let c_ha_id = stmt.column_index("heard_artist_id")?;
            let rows = stmt
                .query([listener])
                .map_err(|e| map_interrupted(Error::from(e), cancel))?;
            for_each_grouped_play(
                rows,
                c_pe,
                c_pa_id,
                c_ha_id,
                |row, pe_id| Ok(Some((pe_id, row.get::<_, Option<i64>>(c_item)?))),
                |(pe_id, item_id), primary_artist| {
                    if let Some(sid) = item_id
                        && let Some(title_key_id) = subjects.get(sid, NO_TITLE_KEY)
                    {
                        let tkey = title_keys_vec
                            .get(title_key_id as usize)
                            .map_or("", String::as_str);
                        if let Some((artist_slot, artist_row)) = resolve_unbound_song_slot(
                            &row_to_artist_slot,
                            &heard_artists,
                            primary_artist,
                            tkey,
                        ) {
                            let packed = pack_song_key(artist_slot, title_key_id);
                            record_unbound_hit(&mut unbound_counts, packed, Some(artist_row));
                            record_item_song(&mut item_song, sid, packed);
                        } else {
                            item_song.insert(sid, AMBIGUOUS_PACKED);
                        }
                    } else {
                        fallback_plays.push((pe_id, item_id, primary_artist));
                    }
                    Ok(())
                },
            )
            .map_err(|e| map_interrupted(e, cancel))?;
        }
        check_warm_cancelled(cancel)?;

        let mut unbound_state = UnboundBuildState {
            title_keys: &mut title_keys_vec,
            key_to_id: &mut key_to_id,
            unbound_counts: &mut unbound_counts,
            item_song: &mut item_song,
        };
        let fallback_pe_songs = resolve_fallback_unbound_plays(
            connection,
            &fallback_plays,
            &row_to_artist_slot,
            &heard_artists,
            &mut unbound_state,
        )?;

        struct RawSong {
            kind: SongRef,
            title_key: String,
            artist_key: String,
            title_raw: Option<String>,
            artist_name: String,
            credit_id: Option<i64>,
            tie: i64,
            plays: u64,
        }
        let mut raw_songs: Vec<RawSong> =
            Vec::with_capacity(played_rids.len() + unbound_counts.len());
        for rid in played_rids {
            if let Some(meta) = bound_meta.get(&rid)
                && let Some(&plays) = bound_plays.get(&rid)
                && plays > 0
            {
                raw_songs.push(RawSong {
                    kind: SongRef::Bound(rid),
                    title_key: meta.title_key.clone(),
                    artist_key: meta.artist_key.clone(),
                    title_raw: Some(meta.title.clone()),
                    artist_name: meta.artist_name.clone(),
                    credit_id: rec_credits.get(&rid).copied(),
                    tie: rid,
                    plays,
                });
            }
        }
        let mut unbound_keys: Vec<u64> = unbound_counts.keys().copied().collect();
        unbound_keys.sort_unstable();
        let empty_artist = ResolvedHeardArtist::default();
        for packed in unbound_keys {
            let Some(acc) = unbound_counts.get(&packed) else {
                continue;
            };
            if acc.plays == 0 {
                continue;
            }
            let artist_slot = (packed >> 32) as u32;
            let title_key_id = (packed & 0xffff_ffff) as u32;
            let artist = acc
                .artist_row
                .and_then(|(_, hid)| heard_artists.get(&hid))
                .unwrap_or(&empty_artist);
            let tkey = title_keys_vec
                .get(title_key_id as usize)
                .cloned()
                .unwrap_or_default();
            if !is_unbound_pair_identity(&artist.key, &tkey) {
                continue;
            }
            raw_songs.push(RawSong {
                kind: SongRef::Unbound {
                    artist_slot,
                    title_key_id,
                },
                title_key: tkey,
                artist_key: artist.key.clone(),
                title_raw: None,
                artist_name: artist.name.clone(),
                credit_id: None,
                tie: -1,
                plays: acc.plays,
            });
        }
        raw_songs.sort_by(|a, b| {
            Reverse(a.plays).cmp(&Reverse(b.plays)).then_with(|| {
                cmp_titled_tie(
                    &a.title_key,
                    &a.artist_key,
                    a.tie,
                    &b.title_key,
                    &b.artist_key,
                    b.tie,
                )
            })
        });
        let song_tie_ranks = compute_tie_ranks(raw_songs.len(), |i, j| {
            match (raw_songs.get(i), raw_songs.get(j)) {
                (Some(a), Some(b)) => cmp_titled_tie(
                    &a.title_key,
                    &a.artist_key,
                    a.tie,
                    &b.title_key,
                    &b.artist_key,
                    b.tie,
                ),
                _ => std::cmp::Ordering::Equal,
            }
        });

        let (mut song_wb, mut song_eb) = (KeyPostingsBuilder::new(), KeyPostingsBuilder::new());
        let mut rec_id_pairs: Vec<(i64, u32)> = Vec::new();
        let mut packed_to_song_idx: FastHashMap<u64, u32> =
            FastHashMap::with_capacity_and_hasher(unbound_counts.len(), Default::default());
        let mut songs = Vec::with_capacity(raw_songs.len());
        for (idx, raw) in raw_songs.into_iter().enumerate() {
            let e = idx as u32;
            song_wb.add_words(e, &raw.title_key);
            if let Some(ref title) = raw.title_raw {
                let norm = album_key(title);
                if norm != raw.title_key {
                    song_wb.add_words(e, &norm);
                }
            }
            song_wb.add_words(e, &raw.artist_key);
            song_wb.add_words(e, &album_key(&raw.artist_name));
            add_merged_credit_words(&mut song_wb, e, raw.credit_id, &merged_credits);
            song_eb.add_key(e, &raw.title_key);
            match raw.kind {
                SongRef::Bound(cid) => {
                    rec_id_pairs.push((cid, e));
                    if let Some(preds) = recording_predecessors.get(&cid) {
                        rec_id_pairs.extend(preds.iter().map(|&p| (p, e)));
                    }
                }
                SongRef::Unbound {
                    artist_slot,
                    title_key_id,
                } => {
                    packed_to_song_idx.insert(pack_song_key(artist_slot, title_key_id), e);
                }
            }
            songs.push(SongEntry {
                kind: raw.kind,
                tie_rank: song_tie_ranks.get(idx).copied().unwrap_or(0),
            });
        }
        let song_words = song_wb.finish();
        let song_exact = song_eb.finish();
        let song_by_rec_id = IdMap::from_pairs(rec_id_pairs, NO_IDX);

        let mut ambiguous_items: FastHashSet<i64> = FastHashSet::default();
        let mut item_pairs: Vec<(i64, u32)> = Vec::with_capacity(item_song.len());
        for (sid, packed) in item_song {
            if packed == AMBIGUOUS_PACKED {
                ambiguous_items.insert(sid);
                item_pairs.push((sid, AMBIGUOUS_SONG));
            } else if let Some(&sidx) = packed_to_song_idx.get(&packed) {
                item_pairs.push((sid, sidx));
            }
        }
        let song_by_item_id = IdMap::from_pairs(item_pairs, NO_IDX);

        let mut ambiguous_pe_to_song: FastHashMap<i64, u32> = FastHashMap::default();
        for (pe_id, sid_opt, packed) in fallback_pe_songs {
            if sid_opt.is_none_or(|sid| ambiguous_items.contains(&sid))
                && let Some(&sidx) = packed_to_song_idx.get(&packed)
            {
                ambiguous_pe_to_song.insert(pe_id, sidx);
            }
        }
        if ambiguous_items
            .iter()
            .any(|&sid| subjects.get(sid, NO_TITLE_KEY).is_some())
        {
            populate_ambiguous_scrobble_pes(
                connection,
                listener,
                &AmbiguousScrobbleCtx {
                    ambiguous_items: &ambiguous_items,
                    subjects: &subjects,
                    title_keys: &title_keys_vec,
                    row_to_artist_slot: &row_to_artist_slot,
                    heard_artists: &heard_artists,
                    packed_to_song_idx: &packed_to_song_idx,
                },
                &mut ambiguous_pe_to_song,
            )?;
        }

        Ok(Self {
            artist_tie_ranks,
            artist_hids,
            artist_words,
            artist_exact,
            artist_by_ha_id,
            albums,
            album_hids,
            album_words,
            album_exact,
            album_by_hid,
            songs,
            song_words,
            song_exact,
            song_by_rec_id,
            song_by_item_id,
            ambiguous_pe_to_song,
            slot_hids,
            slot_artist_is_unbound,
            title_keys: PackedStrings::from_vecs(&title_keys_vec),
            recording_predecessors,
        })
    }
}

fn count_keyed_plays(
    connection: &Connection,
    sql: &str,
    listener: i64,
) -> Result<FastHashMap<i64, u64>, Error> {
    let mut out: FastHashMap<i64, u64> = FastHashMap::default();
    let mut stmt = connection.prepare_cached(sql)?;
    let c_key = stmt.column_index("key_id")?;
    let mut rows = stmt.query([listener])?;
    while let Some(row) = rows.next()? {
        *out.entry(row.get(c_key)?).or_default() += 1;
    }
    Ok(out)
}

fn add_merged_credit_words(
    wb: &mut KeyPostingsBuilder,
    entity: u32,
    credit_id: Option<i64>,
    merged_credits: &FastHashMap<i64, Vec<String>>,
) {
    if let Some(cid) = credit_id
        && let Some(extras) = merged_credits.get(&cid)
    {
        for name in extras {
            wb.add_words(entity, &album_key(name));
        }
    }
}

fn build_artist_slots(
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    ordered_hids: &[i64],
) -> (IdMap<(u32, bool)>, IdMap<bool>, IdGroups) {
    let mut key_to_slot: FastHashMap<&str, u32> =
        FastHashMap::with_capacity_and_hasher(heard_artists.len(), Default::default());
    key_to_slot.insert("", 0);
    let mut next_slot = 1u32;
    let mut slot_pairs = Vec::with_capacity(heard_artists.len());
    let mut unbound_pairs = Vec::with_capacity(heard_artists.len());
    let mut slot_hid_vecs: Vec<Vec<i64>> = vec![Vec::new()];
    for &hid in ordered_hids {
        let Some(info) = heard_artists.get(&hid) else {
            continue;
        };
        let slot = match key_to_slot.get(info.key.as_str()) {
            Some(&slot) => slot,
            None => {
                let slot = next_slot;
                next_slot += 1;
                key_to_slot.insert(info.key.as_str(), slot);
                slot_hid_vecs.push(Vec::new());
                slot
            }
        };
        if let Some(bucket) = slot_hid_vecs.get_mut(slot as usize) {
            bucket.push(hid);
        }
        let is_unbound = info.artist_id.is_none();
        slot_pairs.push((hid, (slot, is_unbound)));
        unbound_pairs.push((hid, is_unbound));
    }
    (
        IdMap::from_pairs(slot_pairs, NO_ARTIST_SLOT),
        IdMap::from_pairs(unbound_pairs, false),
        IdGroups::from_vecs(slot_hid_vecs),
    )
}

struct UnboundBuildState<'a> {
    title_keys: &'a mut Vec<String>,
    key_to_id: &'a mut FastHashMap<String, u32>,
    unbound_counts: &'a mut FastHashMap<u64, UnboundCount>,
    item_song: &'a mut FastHashMap<i64, u64>,
}

fn resolve_fallback_unbound_plays(
    connection: &Connection,
    fallback_plays: &[(i64, Option<i64>, Option<i64>)],
    row_to_artist_slot: &IdMap<(u32, bool)>,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    state: &mut UnboundBuildState<'_>,
) -> Result<Vec<(i64, Option<i64>, u64)>, Error> {
    let mut out = Vec::new();
    if fallback_plays.is_empty() {
        return Ok(out);
    }
    let mut obs_stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
    let c_pe = obs_stmt.column_index("pe_id")?;
    let c_kind = obs_stmt.column_index("obs_kind")?;
    let c_record = obs_stmt.column_index("obs_record")?;
    let mut queued_titles: HashMap<TrackId, Option<String>> = HashMap::new();
    for chunk in fallback_plays.chunks(4_096) {
        let ids: Vec<i64> = chunk.iter().map(|&(pe_id, _, _)| pe_id).collect();
        let by_pe: FastHashMap<i64, (Option<i64>, Option<i64>)> = chunk
            .iter()
            .map(|&(pe_id, item_id, pa)| (pe_id, (item_id, pa)))
            .collect();
        let mut seen: FastHashSet<i64> = FastHashSet::default();
        let mut rows = obs_stmt.query([serde_json::to_string(&ids)?])?;
        while let Some(row) = rows.next()? {
            let pe_id: i64 = row.get(c_pe)?;
            let Some(&(item_id, primary_artist)) = by_pe.get(&pe_id) else {
                continue;
            };
            seen.insert(pe_id);
            let title = row
                .get_ref(c_kind)?
                .as_str()
                .ok()
                .zip(row.get_ref(c_record)?.as_str().ok())
                .map(|(k, r)| obs_title(connection, k, r, &mut queued_titles))
                .transpose()?
                .flatten();
            let Some(tkey) = title.map(|t| title_key(&t)) else {
                if let Some(sid) = item_id {
                    state.item_song.insert(sid, AMBIGUOUS_PACKED);
                }
                continue;
            };
            let Some((artist_slot, artist_row)) =
                resolve_unbound_song_slot(row_to_artist_slot, heard_artists, primary_artist, &tkey)
            else {
                if let Some(sid) = item_id {
                    state.item_song.insert(sid, AMBIGUOUS_PACKED);
                }
                continue;
            };
            let title_key_id = intern_title_key(state.title_keys, state.key_to_id, tkey);
            if title_key_id == NO_TITLE_KEY {
                continue;
            }
            let packed = pack_song_key(artist_slot, title_key_id);
            record_unbound_hit(state.unbound_counts, packed, Some(artist_row));
            if let Some(sid) = item_id {
                record_item_song(state.item_song, sid, packed);
            }
            out.push((pe_id, item_id, packed));
        }
        for &(pe_id, item_id, _) in chunk {
            if !seen.contains(&pe_id)
                && let Some(sid) = item_id
            {
                state.item_song.insert(sid, AMBIGUOUS_PACKED);
            }
        }
    }
    Ok(out)
}

struct AmbiguousScrobbleCtx<'a> {
    ambiguous_items: &'a FastHashSet<i64>,
    subjects: &'a IdMap<u32>,
    title_keys: &'a [String],
    row_to_artist_slot: &'a IdMap<(u32, bool)>,
    heard_artists: &'a HashMap<i64, ResolvedHeardArtist>,
    packed_to_song_idx: &'a FastHashMap<u64, u32>,
}

fn populate_ambiguous_scrobble_pes(
    connection: &Connection,
    listener: i64,
    ctx: &AmbiguousScrobbleCtx<'_>,
    out: &mut FastHashMap<i64, u32>,
) -> Result<(), Error> {
    let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ALL)?;
    let c_pe = stmt.column_index("pe_id")?;
    let c_item = stmt.column_index("source_item_id")?;
    let c_pa_id = stmt.column_index("pa_id")?;
    let c_ha_id = stmt.column_index("heard_artist_id")?;
    let rows = stmt.query([listener])?;
    for_each_grouped_play(
        rows,
        c_pe,
        c_pa_id,
        c_ha_id,
        |row, pe_id| Ok(Some((pe_id, row.get::<_, Option<i64>>(c_item)?))),
        |(pe_id, item_id), primary_artist| {
            if let Some(sid) = item_id
                && ctx.ambiguous_items.contains(&sid)
                && let Some(title_key_id) = ctx.subjects.get(sid, NO_TITLE_KEY)
            {
                let tkey = ctx
                    .title_keys
                    .get(title_key_id as usize)
                    .map_or("", String::as_str);
                if let Some((artist_slot, _)) = resolve_unbound_song_slot(
                    ctx.row_to_artist_slot,
                    ctx.heard_artists,
                    primary_artist,
                    tkey,
                ) && let Some(&sidx) = ctx
                    .packed_to_song_idx
                    .get(&pack_song_key(artist_slot, title_key_id))
                {
                    out.insert(pe_id, sidx);
                }
            }
            Ok(())
        },
    )
}

fn compute_tie_ranks(len: usize, cmp: impl Fn(usize, usize) -> std::cmp::Ordering) -> Vec<u32> {
    let mut order: Vec<usize> = (0..len).collect();
    order.sort_by(|&a, &b| cmp(a, b));
    let mut ranks = vec![0u32; len];
    for (rank, idx) in order.into_iter().enumerate() {
        if let Some(slot) = ranks.get_mut(idx) {
            *slot = rank as u32;
        }
    }
    ranks
}

fn record_unbound_hit(
    counts: &mut FastHashMap<u64, UnboundCount>,
    packed: u64,
    artist_row: Option<(bool, i64)>,
) {
    let entry = counts.entry(packed).or_insert(UnboundCount {
        plays: 0,
        artist_row: None,
    });
    entry.plays += 1;
    if let Some(ar) = artist_row
        && entry.artist_row.is_none_or(|cur| ar < cur)
    {
        entry.artist_row = Some(ar);
    }
}

fn record_item_song(item_song: &mut FastHashMap<i64, u64>, sid: i64, packed: u64) {
    match item_song.get_mut(&sid) {
        Some(existing) if *existing != packed => *existing = AMBIGUOUS_PACKED,
        Some(_) => {}
        None => {
            item_song.insert(sid, packed);
        }
    }
}

fn load_merged_credit_artists(
    connection: &Connection,
    successors: &FastHashMap<i64, i64>,
) -> Result<FastHashMap<i64, Vec<String>>, Error> {
    if successors.is_empty() {
        return Ok(FastHashMap::default());
    }
    let mut old_ids: Vec<i64> = successors.keys().copied().collect();
    old_ids.sort_unstable();
    let mut hits: Vec<(i64, i64, i64)> = Vec::new();
    let mut canon_ids: BTreeSet<i64> = BTreeSet::new();
    {
        let json = serde_json::to_string(&old_ids)?;
        let mut stmt = connection.prepare_cached(SEARCH_MERGED_CREDITS_SQL)?;
        let c_cid = stmt.column_index("credit_id")?;
        let c_aid = stmt.column_index("artist_id")?;
        let c_pos = stmt.column_index("pos")?;
        let mut rows = stmt.query([&json])?;
        while let Some(row) = rows.next()? {
            let canonical = follow_successor(successors, row.get(c_aid)?);
            canon_ids.insert(canonical);
            hits.push((row.get(c_cid)?, row.get(c_pos)?, canonical));
        }
    }
    if hits.is_empty() {
        return Ok(FastHashMap::default());
    }
    let cvec: Vec<i64> = canon_ids.into_iter().collect();
    let cjson = serde_json::to_string(&cvec)?;
    let mut names: FastHashMap<i64, String> = FastHashMap::default();
    {
        let mut stmt = connection.prepare_cached(ARTIST_NAMES_BY_IDS_BATCH)?;
        let c_id = stmt.column_index("aid")?;
        let c_name = stmt.column_index("name")?;
        let mut rows = stmt.query([&cjson])?;
        while let Some(row) = rows.next()? {
            names.insert(row.get(c_id)?, row.get(c_name)?);
        }
    }
    hits.sort_unstable();
    let mut out: FastHashMap<i64, Vec<String>> = FastHashMap::default();
    for (credit_id, _, cid) in hits {
        if let Some(name) = names.get(&cid) {
            let entry = out.entry(credit_id).or_default();
            if !entry.iter().any(|existing| existing == name) {
                entry.push(name.clone());
            }
        }
    }
    Ok(out)
}

fn load_id_credits(
    connection: &Connection,
    sql: &str,
    ids: &[i64],
) -> Result<FastHashMap<i64, i64>, Error> {
    let mut out = FastHashMap::default();
    let mut stmt = connection.prepare_cached(sql)?;
    let c_id = stmt.column_index("target_id")?;
    let c_cid = stmt.column_index("credit_id")?;
    for chunk in ids.chunks(4_096) {
        let json = serde_json::to_string(chunk)?;
        let mut rows = stmt.query([&json])?;
        while let Some(row) = rows.next()? {
            if let Some(credit_id) = row.get::<_, Option<i64>>(c_cid)? {
                out.insert(row.get(c_id)?, credit_id);
            }
        }
    }
    Ok(out)
}

fn pick_all_time_winners(bits: &[u64], exact_ids: &[u32], limit: usize) -> Vec<u32> {
    let mut winners = Vec::with_capacity(limit);
    let mut exact_chosen: Vec<u32> = Vec::new();
    for &e in exact_ids {
        if bit_is_set(bits, e as usize) {
            winners.push(e);
            exact_chosen.push(e);
            if winners.len() == limit {
                return winners;
            }
        }
    }
    for (word_idx, &word) in bits.iter().enumerate() {
        let mut w = word;
        let base = (word_idx * 64) as u32;
        while w != 0 {
            let e = base + w.trailing_zeros();
            w &= w - 1;
            if exact_chosen.binary_search(&e).is_err() {
                winners.push(e);
                if winners.len() == limit {
                    return winners;
                }
            }
        }
    }
    winners
}

fn pick_scoped_winners(
    counts: &[u32],
    active: &[u32],
    exact_ids: &[u32],
    tie_rank_of: impl Fn(u32) -> u32,
    limit: usize,
) -> (Vec<u32>, u64) {
    if active.is_empty() {
        return (Vec::new(), 0);
    }
    let total = active.len() as u64;
    let mut scored: Vec<(bool, Reverse<u32>, u32, u32)> = active
        .iter()
        .map(|&e| {
            let is_exact = exact_ids.binary_search(&e).is_ok();
            let count = counts.get(e as usize).copied().unwrap_or(0);
            (!is_exact, Reverse(count), tie_rank_of(e), e)
        })
        .collect();
    if scored.len() > limit {
        scored.select_nth_unstable(limit);
        scored.truncate(limit);
    }
    scored.sort_unstable();
    (scored.into_iter().map(|(_, _, _, e)| e).collect(), total)
}

#[inline]
fn bump_scoped_count(counts: &mut [u32], active: &mut Vec<u32>, idx: u32) {
    if let Some(slot) = counts.get_mut(idx as usize) {
        if *slot == 0 {
            active.push(idx);
        }
        *slot += 1;
    }
}

fn load_heard_artist_by_id(
    connection: &Connection,
    hid: i64,
) -> Result<Option<ResolvedHeardArtist>, Error> {
    Ok(connection
        .prepare_cached(HEARD_ARTIST_BY_ID)?
        .query_row([hid], |row| {
            let cid: Option<i64> = row.get("cid")?;
            let cuuid: Option<[u8; 16]> = row.get("cuuid")?;
            let cname: Option<String> = row.get("cname")?;
            if let (Some(cid), Some(bytes), Some(name)) = (cid, cuuid, cname) {
                let key = artist_key(&name);
                Ok(Some(ResolvedHeardArtist {
                    canonical_artist: Some(cid),
                    artist_id: Some(Id::from_bytes(bytes).into()),
                    key,
                    name,
                }))
            } else if let (Some(key), Some(name)) = (
                row.get::<_, Option<String>>("nkey")?,
                row.get::<_, Option<String>>("nname")?,
            ) {
                Ok(Some(ResolvedHeardArtist {
                    canonical_artist: None,
                    artist_id: None,
                    key,
                    name,
                }))
            } else {
                Ok(None)
            }
        })
        .optional()?
        .flatten())
}

#[inline]
fn classify_for_hydration(
    filter: CountedFilter,
    at_ms: Option<i64>,
    local_date: Option<i64>,
    dow: Option<i64>,
    hour: Option<i64>,
) -> Option<PlayDisposition> {
    if filter.dated_only() {
        filter.classify_cols(at_ms, local_date, dow, hour)
    } else {
        Some(classify_play(
            true,
            false,
            at_ms,
            local_date,
            filter.today.now_ms,
        ))
    }
}

fn finish_heard(tally: Tally, lt: &LifetimeStats, dated_only: bool) -> Heard {
    let mut heard = tally.into_heard();
    if dated_only {
        lt.apply_to_heard(&mut heard);
    } else {
        heard.lifetime_plays = Some(heard.plays);
        heard.lifetime_first_played_date = heard.first_played_date.clone();
        heard.lifetime_last_played_date = heard.last_played_date.clone();
        heard.last_played_before_scope = None;
    }
    heard
}

/// Shared single-pass hydration of in-scope [`Tally`] and all-time
/// [`LifetimeStats`] for winning artists or albums (`<= 20` winners).
fn hydrate_keyed_tallies(
    connection: &Connection,
    listener: i64,
    sql_pair: (&str, &str),
    hid_to_slot: &FastHashMap<i64, usize>,
    all_hids: &[i64],
    winner_len: usize,
    filter: CountedFilter,
) -> Result<(Vec<Tally>, Vec<LifetimeStats>), Error> {
    let mut tallies: Vec<Tally> = (0..winner_len).map(|_| Tally::default()).collect();
    let mut lifetimes: Vec<LifetimeStats> = vec![LifetimeStats::default(); winner_len];
    let need_when = filter.when.is_some();
    let sql = if need_when { sql_pair.1 } else { sql_pair.0 };
    let json = serde_json::to_string(all_hids)?;
    let mut stmt = connection.prepare_cached(sql)?;
    let c_key = stmt.column_index("key_id")?;
    let c_date = stmt.column_index("local_date")?;
    let c_at = stmt.column_index("at_ms")?;
    let c_dow = need_when
        .then(|| stmt.column_index("local_dow"))
        .transpose()?;
    let c_hour = need_when
        .then(|| stmt.column_index("local_hour"))
        .transpose()?;
    let mut rows = stmt.query((listener, &json))?;
    while let Some(row) = rows.next()? {
        let Some(&slot) = hid_to_slot.get(&row.get::<_, i64>(c_key)?) else {
            continue;
        };
        let at_ms: Option<i64> = row.get(c_at)?;
        let local_date: Option<i64> = row.get(c_date)?;
        let dow = c_dow.map(|c| row.get(c)).transpose()?.flatten();
        let hour = c_hour.map(|c| row.get(c)).transpose()?.flatten();
        if let Some(lt) = lifetimes.get_mut(slot) {
            lt.add_play_raw(
                at_ms,
                local_date,
                filter.from,
                filter.to,
                filter.today.now_ms,
            );
        }
        if let Some(disp) = classify_for_hydration(filter, at_ms, local_date, dow, hour)
            && let Some(tally) = tallies.get_mut(slot)
        {
            tally.add_disposition(disp);
        }
    }
    Ok((tallies, lifetimes))
}

fn hydrate_artist_winners(
    connection: &Connection,
    listener: i64,
    index: &HistorySearchIndex,
    winners: &[u32],
    filter: CountedFilter,
) -> Result<Vec<HeardArtist>, Error> {
    if winners.is_empty() {
        return Ok(Vec::new());
    }
    let mut hid_to_slot: FastHashMap<i64, usize> = FastHashMap::default();
    let mut all_hids: Vec<i64> = Vec::new();
    for (slot, &e) in winners.iter().enumerate() {
        for &hid in index.artist_hids.get(e as usize) {
            hid_to_slot.insert(hid, slot);
            all_hids.push(hid);
        }
    }
    all_hids.sort_unstable();
    let (tallies, lifetimes) = hydrate_keyed_tallies(
        connection,
        listener,
        (ARTIST_LIFETIME_BY_IDS, ARTIST_SERIES_BY_IDS),
        &hid_to_slot,
        &all_hids,
        winners.len(),
        filter,
    )?;

    let mut metas = Vec::with_capacity(winners.len());
    let mut cids = Vec::new();
    for &e in winners {
        let meta = match index.artist_hids.get(e as usize).first().copied() {
            Some(hid) => load_heard_artist_by_id(connection, hid)?,
            None => None,
        };
        if let Some(cid) = meta.as_ref().and_then(|m| m.canonical_artist) {
            cids.push(cid);
        }
        metas.push(meta);
    }
    let images = load_artist_images(connection, &cids)?;
    let dated_only = filter.dated_only();

    Ok(metas
        .into_iter()
        .zip(tallies)
        .zip(lifetimes)
        .filter_map(|((meta, tally), lt)| {
            let info = meta?;
            let img = info.canonical_artist.and_then(|cid| images.get(&cid));
            Some(HeardArtist {
                subject: info.subject(),
                key: info.key,
                name: info.name,
                artist_id: info.artist_id,
                image_id: img.map(|i| i.image_id),
                portrait: img.map(|i| i.portrait),
                dominant_color: img.and_then(|i| i.dominant_color),
                heard: finish_heard(tally, &lt, dated_only),
            })
        })
        .collect())
}

fn hydrate_album_winners(
    connection: &Connection,
    listener: i64,
    index: &HistorySearchIndex,
    winners: &[u32],
    filter: CountedFilter,
) -> Result<Vec<HeardAlbum>, Error> {
    if winners.is_empty() {
        return Ok(Vec::new());
    }
    let mut hid_to_slot: FastHashMap<i64, usize> = FastHashMap::default();
    let mut all_hids: Vec<i64> = Vec::new();
    let mut rep_hids: BTreeSet<i64> = BTreeSet::new();
    let mut page_groups: HashMap<i64, Vec<i64>> = HashMap::new();
    for (slot, &e) in winners.iter().enumerate() {
        let hids = index.album_hids.get(e as usize);
        if let Some(&first) = hids.first() {
            rep_hids.insert(first);
        }
        for &hid in hids {
            hid_to_slot.insert(hid, slot);
            all_hids.push(hid);
        }
        if let Some(AlbumCanonKey::Group(gid)) = index.albums.get(e as usize).map(|a| a.canon_key) {
            page_groups.insert(gid, hids.to_vec());
        }
    }
    all_hids.sort_unstable();
    let (tallies, lifetimes) = hydrate_keyed_tallies(
        connection,
        listener,
        (ALBUM_LIFETIME_BY_IDS, ALBUM_SERIES_BY_IDS),
        &hid_to_slot,
        &all_hids,
        winners.len(),
        filter,
    )?;

    let meta = resolve_heard_albums_index(connection, &rep_hids)?;
    let hydrated = hydrate_album_art_and_artists(connection, listener, &page_groups)?;
    let mut unowned = unowned_album_artists(
        connection,
        listener,
        meta.iter().map(|(&id, info)| (id, info)),
    )?;
    let dated_only = filter.dated_only();

    Ok(winners
        .iter()
        .zip(tallies)
        .zip(lifetimes)
        .filter_map(|((&e, tally), lt)| {
            let rep = *index.album_hids.get(e as usize).first()?;
            let info = meta.get(&rep)?;
            let h = info.canonical_group.and_then(|gid| hydrated.get(&gid));
            Some(HeardAlbum {
                artist_key: info.artist_key.clone(),
                key: info.key.clone(),
                artist_name: info.artist_name.clone(),
                name: info.name.clone(),
                release_group_id: info.release_group_id,
                subject: Some(info.subject()),
                artist_subject: match h {
                    Some(h) => h.artist_subject.clone(),
                    None => unowned.remove(&rep),
                },
                image_id: h.and_then(|h| h.image_id),
                dominant_color: h.and_then(|h| h.dominant_color),
                heard: finish_heard(tally, &lt, dated_only),
            })
        })
        .collect())
}

fn scrobble_title_from_row(
    row: &rusqlite::Row<'_>,
    c_ikind: usize,
    c_pkey: usize,
) -> Result<Option<String>, Error> {
    Ok(
        if row.get_ref(c_ikind)?.as_str().ok() == Some("scrobble_subject") {
            row.get_ref(c_pkey)?
                .as_str()
                .ok()
                .and_then(scrobble_subject_title)
                .map(std::borrow::Cow::into_owned)
        } else {
            None
        },
    )
}

struct SongHydrationState {
    tallies: Vec<Tally>,
    lifetimes: Vec<LifetimeStats>,
    albums: Vec<SmallCounts<i64>>,
    artist_rows: Vec<Option<(bool, i64)>>,
    spellings: Vec<HashMap<String, u64>>,
    fallback_title_pes: Vec<(i64, usize)>,
}

struct UnboundHydrationPlay {
    pe_id: i64,
    slot: usize,
    at_ms: Option<i64>,
    local_date: Option<i64>,
    disp: Option<PlayDisposition>,
    album_id: Option<i64>,
    primary: Option<i64>,
    scrobble_title: Option<String>,
}

impl SongHydrationState {
    fn new(len: usize) -> Self {
        Self {
            tallies: (0..len).map(|_| Tally::default()).collect(),
            lifetimes: vec![LifetimeStats::default(); len],
            albums: (0..len).map(|_| SmallCounts::default()).collect(),
            artist_rows: vec![None; len],
            spellings: (0..len).map(|_| HashMap::new()).collect(),
            fallback_title_pes: Vec::new(),
        }
    }

    fn record_unbound(
        &mut self,
        index: &HistorySearchIndex,
        filter: CountedFilter,
        play: UnboundHydrationPlay,
    ) {
        let slot = play.slot;
        if let Some(lt) = self.lifetimes.get_mut(slot) {
            lt.add_play_raw(
                play.at_ms,
                play.local_date,
                filter.from,
                filter.to,
                filter.today.now_ms,
            );
        }
        if let Some(disp) = play.disp {
            if let Some(tally) = self.tallies.get_mut(slot) {
                tally.add_disposition(disp);
            }
            if let Some(aid) = play.album_id
                && let Some(albums) = self.albums.get_mut(slot)
            {
                albums.add(aid);
            }
            if let Some(pa) = play.primary {
                let is_unbound = index.slot_artist_is_unbound.get(pa, false).unwrap_or(false);
                let cand = (is_unbound, pa);
                if let Some(ar) = self.artist_rows.get_mut(slot)
                    && ar.is_none_or(|cur| cand < cur)
                {
                    *ar = Some(cand);
                }
            }
            if let Some(title) = play.scrobble_title {
                if let Some(sp) = self.spellings.get_mut(slot) {
                    *sp.entry(title).or_default() += 1;
                }
            } else {
                self.fallback_title_pes.push((play.pe_id, slot));
            }
        }
    }
}

fn hydrate_song_winners(
    connection: &Connection,
    listener: i64,
    index: &HistorySearchIndex,
    winners: &[u32],
    filter: CountedFilter,
) -> Result<Vec<HeardSong>, Error> {
    if winners.is_empty() {
        return Ok(Vec::new());
    }
    let mut state = SongHydrationState::new(winners.len());
    let mut bound_rec_to_slot: FastHashMap<i64, usize> = FastHashMap::default();
    let mut bound_cids: Vec<i64> = Vec::new();
    let mut unbound_song_to_slot: FastHashMap<u32, usize> = FastHashMap::default();
    let mut needed_slots: BTreeSet<u32> = BTreeSet::new();
    for (slot, &e) in winners.iter().enumerate() {
        let Some(entry) = index.songs.get(e as usize) else {
            continue;
        };
        match entry.kind {
            SongRef::Bound(cid) => {
                bound_cids.push(cid);
                bound_rec_to_slot.insert(cid, slot);
                if let Some(preds) = index.recording_predecessors.get(&cid) {
                    for &pred in preds {
                        bound_rec_to_slot.insert(pred, slot);
                    }
                }
            }
            SongRef::Unbound { artist_slot, .. } => {
                unbound_song_to_slot.insert(e, slot);
                if artist_slot != 0 {
                    needed_slots.insert(artist_slot);
                }
            }
        }
    }
    let need_when = filter.when.is_some();

    // 1. Bound winners via `SONGS_BOUND_PAGE_DETAIL`.
    if !bound_rec_to_slot.is_empty() {
        let mut query_recs: Vec<i64> = bound_rec_to_slot.keys().copied().collect();
        query_recs.sort_unstable();
        let json = serde_json::to_string(&query_recs)?;
        let mut stmt = connection.prepare_cached(SONGS_BOUND_PAGE_DETAIL)?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_rec = stmt.column_index("recording_id")?;
        let mut rows = stmt.query((listener, &json))?;
        while let Some(row) = rows.next()? {
            let Some(&slot) = bound_rec_to_slot.get(&row.get::<_, i64>(c_rec)?) else {
                continue;
            };
            let at_ms: Option<i64> = row.get(c_at)?;
            let local_date: Option<i64> = row.get(c_date)?;
            let dow = if need_when { row.get(c_dow)? } else { None };
            let hour = if need_when { row.get(c_hour)? } else { None };
            if let Some(lt) = state.lifetimes.get_mut(slot) {
                lt.add_play_raw(
                    at_ms,
                    local_date,
                    filter.from,
                    filter.to,
                    filter.today.now_ms,
                );
            }
            if let Some(disp) = classify_for_hydration(filter, at_ms, local_date, dow, hour) {
                if let Some(tally) = state.tallies.get_mut(slot) {
                    tally.add_disposition(disp);
                }
                if let Some(aid) = row.get::<_, Option<i64>>(c_album)?
                    && let Some(albums) = state.albums.get_mut(slot)
                {
                    albums.add(aid);
                }
            }
        }
    }

    // 2. Unbound winners with artists via `SONGS_UNBOUND_ARTIST_DETAIL`.
    if !needed_slots.is_empty() {
        let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ARTIST_DETAIL)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_item = stmt.column_index("source_item_id")?;
        let c_ikind = stmt.column_index("item_kind")?;
        let c_pkey = stmt.column_index("pkey")?;
        let c_pa_id = stmt.column_index("pa_id")?;
        let c_ha_id = stmt.column_index("heard_artist_id")?;
        let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
        for artist_slot in needed_slots {
            for &hid in index.slot_hids.get(artist_slot as usize) {
                let rows = stmt.query((listener, hid))?;
                for_each_grouped_play(
                    rows,
                    c_pe,
                    c_pa_id,
                    c_ha_id,
                    |row, pe_id| {
                        let Some(song_idx) = index.unbound_play_song(pe_id, row.get(c_item)?)
                        else {
                            return Ok(None);
                        };
                        let Some(&slot) = unbound_song_to_slot.get(&song_idx) else {
                            return Ok(None);
                        };
                        let at_ms: Option<i64> = row.get(c_at)?;
                        let local_date: Option<i64> = row.get(c_date)?;
                        let dow = if need_when { row.get(c_dow)? } else { None };
                        let hour = if need_when { row.get(c_hour)? } else { None };
                        let disp = classify_for_hydration(filter, at_ms, local_date, dow, hour);
                        let scrobble_title = if disp.is_some() {
                            scrobble_title_from_row(row, c_ikind, c_pkey)?
                        } else {
                            None
                        };
                        Ok(Some(UnboundHydrationPlay {
                            pe_id,
                            slot,
                            at_ms,
                            local_date,
                            disp,
                            album_id: row.get(c_album)?,
                            primary: None,
                            scrobble_title,
                        }))
                    },
                    |mut play, primary| {
                        if seen_pe.insert(play.pe_id) {
                            play.primary = primary;
                            state.record_unbound(index, filter, play);
                        }
                        Ok(())
                    },
                )?;
            }
        }
    }

    // 3. Resolve non-`scrobble_subject` title spellings only for winning plays.
    if !state.fallback_title_pes.is_empty() {
        let mut pe_to_slot: FastHashMap<i64, usize> = FastHashMap::default();
        let mut pe_ids: Vec<i64> = Vec::with_capacity(state.fallback_title_pes.len());
        for &(pe_id, slot) in &state.fallback_title_pes {
            pe_to_slot.insert(pe_id, slot);
            pe_ids.push(pe_id);
        }
        pe_ids.sort_unstable();
        pe_ids.dedup();
        let mut stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_kind = stmt.column_index("obs_kind")?;
        let c_rec = stmt.column_index("obs_record")?;
        let mut queued_titles: HashMap<TrackId, Option<String>> = HashMap::new();
        for chunk in pe_ids.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt.query([&json])?;
            while let Some(row) = rows.next()? {
                let Some(&slot) = pe_to_slot.get(&row.get::<_, i64>(c_pe)?) else {
                    continue;
                };
                let (Ok(kind), Ok(raw)) =
                    (row.get_ref(c_kind)?.as_str(), row.get_ref(c_rec)?.as_str())
                else {
                    continue;
                };
                if let Some(title) = obs_title(connection, kind, raw, &mut queued_titles)?
                    && let Some(sp) = state.spellings.get_mut(slot)
                {
                    *sp.entry(title.into_owned()).or_default() += 1;
                }
            }
        }
    }

    // 5. Hydrate recording metadata, album rows, cover art, and unbound artists.
    let bound_meta = load_bound_songs_meta(connection, &bound_cids)?;
    let mut needed_albums: BTreeSet<i64> = BTreeSet::new();
    for counts in &state.albums {
        counts.for_each(|aid, _| {
            needed_albums.insert(aid);
        });
    }
    let album_meta = resolve_heard_albums_for_songs(connection, listener, &needed_albums)?;
    let mut missing_art_rids: Vec<i64> = Vec::new();
    let mut built_albums: Vec<Option<crate::history_heard::BuiltSongAlbums>> =
        Vec::with_capacity(winners.len());
    for (slot, &e) in winners.iter().enumerate() {
        let built = state
            .albums
            .get(slot)
            .map(|a| build_song_albums(a, &album_meta));
        if let Some(SongRef::Bound(cid)) = index.songs.get(e as usize).map(|s| s.kind)
            && built.as_ref().and_then(|b| b.cover).is_none()
        {
            missing_art_rids.push(cid);
        }
        built_albums.push(built);
    }
    let fallback_covers = load_recording_fallback_covers(connection, &missing_art_rids)?;
    let dated_only = filter.dated_only();

    let mut out = Vec::with_capacity(winners.len());
    for (slot, &e) in winners.iter().enumerate() {
        let (Some(tally), Some(lt), Some(song_entry)) = (
            state.tallies.get_mut(slot),
            state.lifetimes.get(slot),
            index.songs.get(e as usize),
        ) else {
            continue;
        };
        let heard = finish_heard(std::mem::take(tally), lt, dated_only);
        let (song_albums, album_count, cover) = built_albums
            .get_mut(slot)
            .and_then(Option::take)
            .map_or((Vec::new(), None, None), |b| {
                (b.albums, b.album_count, b.cover)
            });
        let (mut image_id, mut dominant_color) =
            cover.map_or((None, None), |(img, color)| (Some(img), color));
        match song_entry.kind {
            SongRef::Bound(cid) => {
                let Some(meta) = bound_meta.get(&cid) else {
                    continue;
                };
                if image_id.is_none()
                    && let Some(&(img, color)) = fallback_covers.get(&cid)
                {
                    image_id = Some(img);
                    dominant_color = color;
                }
                let artist_subject = if let Some(id) = meta.artist_id {
                    Some(HistorySubject::artist_id(id))
                } else {
                    unbound_artist_subject(&meta.artist_key)
                };
                out.push(HeardSong {
                    subject: HistorySubject::song_recording(meta.recording_id),
                    artist_subject,
                    title: meta.title.clone(),
                    artist_name: meta.artist_name.clone(),
                    image_id,
                    dominant_color,
                    albums: song_albums,
                    album_count,
                    heard,
                });
            }
            SongRef::Unbound { title_key_id, .. } => {
                let artist = match state.artist_rows.get(slot).copied().flatten() {
                    Some((_, hid)) => load_heard_artist_by_id(connection, hid)?.unwrap_or_default(),
                    None => ResolvedHeardArtist::default(),
                };
                let title = state
                    .spellings
                    .get(slot)
                    .map(best_spelling)
                    .unwrap_or_default();
                let Some(subject) =
                    unbound_song_subject(&artist.key, index.title_keys.get(title_key_id))
                else {
                    continue;
                };
                out.push(HeardSong {
                    subject,
                    artist_subject: artist.subject(),
                    title,
                    artist_name: artist.name,
                    image_id,
                    dominant_color,
                    albums: song_albums,
                    album_count,
                    heard,
                });
            }
        }
    }
    Ok(out)
}

fn read_search_stamp(
    connection: &Connection,
    cache: &SearchCacheSlot,
) -> Result<(SearchIndexStamp, bool), Error> {
    let meta = connection.query_row(
        "SELECT library_uuid, hub_epoch, rev, history_input_revision, projected_catalog_revision
         FROM library_meta WHERE id = 1",
        [],
        |row| {
            Ok(SearchSnapshotMeta {
                library_uuid: row.get("library_uuid")?,
                hub_epoch: row.get("hub_epoch")?,
                rev: row.get("rev")?,
                history_input_revision: row.get("history_input_revision")?,
                projected_catalog_revision: row.get("projected_catalog_revision")?,
            })
        },
    )?;
    Ok(cache.stamp_for_snapshot(meta))
}

struct ScopedAlbumSongQuery<'a> {
    album_bits: Option<&'a [u64]>,
    album_exact: &'a [u32],
    song_bits: Option<&'a [u64]>,
    song_exact: &'a [u32],
}

#[derive(Clone, Copy)]
struct ValidatedSearchRequest {
    limit: u32,
    from: Option<i64>,
    to: Option<i64>,
    when: Option<ritornel_domain::history::WhenFilter>,
}

/// Pure request-only validation for `history.search`, run before any listener,
/// snapshot, or library read.
fn validate_search_request(params: &HistorySearchParams) -> Result<ValidatedSearchRequest, Error> {
    let limit = params.limit.unwrap_or(DEFAULT_HISTORY_SEARCH);
    if limit == 0 || limit > MAX_HISTORY_SEARCH {
        return Err(Error::Invalid(
            "history.search limit must be between 1 and 20",
        ));
    }
    let scope = params.scope.as_ref();
    if scope.and_then(|s| s.subject.as_ref()).is_some() {
        return Err(Error::Invalid(
            "history.search does not accept scope.subject",
        ));
    }
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.time_of_week.as_ref()))?;
    Ok(ValidatedSearchRequest {
        limit,
        from,
        to,
        when,
    })
}

/// Pure request-only validation for `history.search`.
pub fn validate_history_search(params: &HistorySearchParams) -> Result<(), Error> {
    validate_search_request(params).map(|_| ())
}

/// Answers `params` from this snapshot, or `None` when the index must be built
/// first and the caller has no `turn` to.
fn read_search(
    connection: &Connection,
    cache: &SearchCacheSlot,
    listener: Id,
    params: &HistorySearchParams,
    validated: ValidatedSearchRequest,
    today: Today,
    turn: Option<SearchBuildTurn<'_>>,
) -> Result<Option<HistorySearchResults>, Error> {
    let ValidatedSearchRequest {
        limit,
        from,
        to,
        when,
    } = validated;

    let library_revision = revision(connection)?;
    let query = SearchQuery::parse(&params.query);
    if query.is_empty() {
        return Ok(Some(HistorySearchResults {
            artists: Vec::new(),
            albums: Vec::new(),
            songs: Vec::new(),
            totals: HistorySearchTotals::default(),
            library_revision,
        }));
    }

    let listener = crate::history_pages::listener_key(connection, listener)?;
    let (stamp, cacheable) = read_search_stamp(connection, cache)?;
    let built = cache.get_or_build(listener, stamp, cacheable, turn, || {
        HistorySearchIndex::build(connection, listener, None)
    })?;
    let Some(index) = built else {
        return Ok(None);
    };

    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let limit = limit as usize;

    let artist_match = index
        .artist_words
        .match_all(&query.words, index.artist_tie_ranks.len());
    let album_match = index
        .album_words
        .match_all(&query.words, index.albums.len());
    let song_match = index.song_words.match_all(&query.words, index.songs.len());

    let artist_exact = index.artist_exact.exact(&query.artist_exact);
    let album_exact = index.album_exact.exact(&query.album_exact);
    let song_exact = index.song_exact.exact(&query.song_exact);

    let (artist_winners, artist_total, album_winners, album_total, song_winners, song_total) =
        if !filter.dated_only() {
            let (aw, at) = match artist_match {
                Some((ref b, t)) => (pick_all_time_winners(b, artist_exact, limit), t),
                None => (Vec::new(), 0),
            };
            let (alw, alt) = match album_match {
                Some((ref b, t)) => (pick_all_time_winners(b, album_exact, limit), t),
                None => (Vec::new(), 0),
            };
            let (sw, st) = match song_match {
                Some((ref b, t)) => (pick_all_time_winners(b, song_exact, limit), t),
                None => (Vec::new(), 0),
            };
            (aw, at, alw, alt, sw, st)
        } else {
            let (aw, at) = match artist_match {
                Some((ref bits, _)) => count_scoped_artists(
                    connection,
                    listener,
                    &index,
                    bits,
                    artist_exact,
                    filter,
                    limit,
                )?,
                None => (Vec::new(), 0),
            };
            let (alw, alt, sw, st) = if album_match.is_some() || song_match.is_some() {
                count_scoped_albums_and_songs(
                    connection,
                    listener,
                    &index,
                    ScopedAlbumSongQuery {
                        album_bits: album_match.as_ref().map(|(b, _)| b.as_slice()),
                        album_exact,
                        song_bits: song_match.as_ref().map(|(b, _)| b.as_slice()),
                        song_exact,
                    },
                    filter,
                    limit,
                )?
            } else {
                (Vec::new(), 0, Vec::new(), 0)
            };
            (aw, at, alw, alt, sw, st)
        };

    let mut artists =
        hydrate_artist_winners(connection, listener, &index, &artist_winners, filter)?;
    let mut albums = hydrate_album_winners(connection, listener, &index, &album_winners, filter)?;
    let mut songs = hydrate_song_winners(connection, listener, &index, &song_winners, filter)?;
    let mut found = HistorySearchResults {
        totals: HistorySearchTotals {
            artists: artist_total,
            albums: album_total,
            songs: song_total,
        },
        library_revision,
        artists: Vec::new(),
        albums: Vec::new(),
        songs: Vec::new(),
    };
    let sizes = [
        row_sizes(&artists)?,
        row_sizes(&albums)?,
        row_sizes(&songs)?,
    ];
    let fit = rows_of_each_that_fit(&sizes, ROOM.saturating_sub(wire_bytes(&found)?));
    artists.truncate(fit[0]);
    albums.truncate(fit[1]);
    songs.truncate(fit[2]);
    (found.artists, found.albums, found.songs) = (artists, albums, songs);
    Ok(Some(found))
}

fn row_sizes(rows: &[impl serde::Serialize]) -> Result<Vec<usize>, Error> {
    rows.iter().map(wire_bytes).collect()
}

/// How many rows of each kind fit `room` together, by their sizes. The first of
/// each kind are taken in turn, then the second, and so on, so that no kind
/// leaves another out. A kind ends at its first row that does not fit, and only
/// the first row of all is taken whatever its size.
fn rows_of_each_that_fit(sizes: &[Vec<usize>; 3], room: usize) -> [usize; 3] {
    let (mut fit, mut bytes) = ([0; 3], 0);
    for at in 0..sizes.iter().map(Vec::len).max().unwrap_or(0) {
        for (rows, fit) in sizes.iter().zip(&mut fit) {
            // A comma parts a row from the one before.
            let Some(size) = rows.get(at).map(|size| size + usize::from(at > 0)) else {
                continue;
            };
            if *fit == at && (bytes == 0 || bytes + size <= room) {
                *fit += 1;
                bytes += size;
            }
        }
    }
    fit
}

fn count_scoped_artists(
    connection: &Connection,
    listener: i64,
    index: &HistorySearchIndex,
    artist_bits: &[u64],
    artist_exact: &[u32],
    filter: CountedFilter,
    limit: usize,
) -> Result<(Vec<u32>, u64), Error> {
    let mut counts = vec![0u32; index.artist_tie_ranks.len()];
    let mut active: Vec<u32> = Vec::new();
    let mut small_hids: Option<Vec<i64>> = if filter.when.is_none() {
        let mut hids = Vec::new();
        let mut fits = true;
        'outer: for (word_idx, &word) in artist_bits.iter().enumerate() {
            let mut w = word;
            let base = word_idx * 64;
            while w != 0 {
                let tz = w.trailing_zeros() as usize;
                w &= w - 1;
                hids.extend_from_slice(index.artist_hids.get(base + tz));
                if hids.len() > ARTIST_SEEK_HID_LIMIT {
                    fits = false;
                    break 'outer;
                }
            }
        }
        fits.then_some(hids)
    } else {
        None
    };

    let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
    if let Some(ref mut hids) = small_hids {
        hids.sort_unstable();
        let json = serde_json::to_string(hids)?;
        let mut stmt = connection.prepare_cached(SEARCH_ARTIST_DATED_BY_IDS)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let mut rows = stmt.query((listener, &json, lo, hi))?;
        while let Some(row) = rows.next()? {
            if filter
                .classify_cols(row.get(c_at)?, row.get(c_date)?, None, None)
                .is_some()
                && let Some(idx) = index.artist_by_ha_id.get(row.get(c_key)?, NO_IDX)
            {
                bump_scoped_count(&mut counts, &mut active, idx);
            }
        }
    } else {
        let need_when = filter.when.is_some();
        let mut stmt = connection.prepare_cached(DATED_ARTISTS_RANGE)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = need_when
            .then(|| stmt.column_index("local_dow"))
            .transpose()?;
        let c_hour = need_when
            .then(|| stmt.column_index("local_hour"))
            .transpose()?;
        let mut rows = stmt.query((listener, lo, hi))?;
        while let Some(row) = rows.next()? {
            let Some(idx) = index.artist_by_ha_id.get(row.get(c_key)?, NO_IDX) else {
                continue;
            };
            if !bit_is_set(artist_bits, idx as usize) {
                continue;
            }
            let dow = c_dow.map(|c| row.get(c)).transpose()?.flatten();
            let hour = c_hour.map(|c| row.get(c)).transpose()?.flatten();
            if filter
                .classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                .is_some()
            {
                bump_scoped_count(&mut counts, &mut active, idx);
            }
        }
    }

    Ok(pick_scoped_winners(
        &counts,
        &active,
        artist_exact,
        |e| index.artist_tie_ranks.get(e as usize).copied().unwrap_or(0),
        limit,
    ))
}

fn count_scoped_albums_and_songs(
    connection: &Connection,
    listener: i64,
    index: &HistorySearchIndex,
    q: ScopedAlbumSongQuery<'_>,
    filter: CountedFilter,
    limit: usize,
) -> Result<(Vec<u32>, u64, Vec<u32>, u64), Error> {
    let mut album_counts = if q.album_bits.is_some() {
        vec![0u32; index.albums.len()]
    } else {
        Vec::new()
    };
    let mut album_active: Vec<u32> = Vec::new();
    let mut song_counts = if q.song_bits.is_some() {
        vec![0u32; index.songs.len()]
    } else {
        Vec::new()
    };
    let mut song_active: Vec<u32> = Vec::new();

    for_each_counted_play(connection, listener, PlayScope::All, filter, |play| {
        if let Some(abits) = q.album_bits
            && let Some(hid) = play.heard_album_id
            && let Some(aidx) = index.album_by_hid.get(hid, NO_IDX)
            && bit_is_set(abits, aidx as usize)
        {
            bump_scoped_count(&mut album_counts, &mut album_active, aidx);
        }
        if let Some(sbits) = q.song_bits {
            let sidx = match play.recording_id {
                Some(rec_id) => index.song_by_rec_id.get(rec_id, NO_IDX),
                None => index.unbound_play_song(play.id, play.source_item_id),
            };
            if let Some(sidx) = sidx
                && bit_is_set(sbits, sidx as usize)
            {
                bump_scoped_count(&mut song_counts, &mut song_active, sidx);
            }
        }
        Ok(())
    })?;

    let (alw, alt) = if q.album_bits.is_some() {
        pick_scoped_winners(
            &album_counts,
            &album_active,
            q.album_exact,
            |e| index.albums.get(e as usize).map_or(0, |a| a.tie_rank),
            limit,
        )
    } else {
        (Vec::new(), 0)
    };
    let (sw, st) = if q.song_bits.is_some() {
        pick_scoped_winners(
            &song_counts,
            &song_active,
            q.song_exact,
            |e| index.songs.get(e as usize).map_or(0, |s| s.tie_rank),
            limit,
        )
    } else {
        (Vec::new(), 0)
    };
    Ok((alw, alt, sw, st))
}

impl crate::History<'_> {
    /// `history.search`: find heard artists, albums, and songs with at least
    /// one counted play in scope matching `params.query`.
    pub fn history_search(
        &self,
        listener: Id,
        params: HistorySearchParams,
        today: Today,
    ) -> Result<HistorySearchResults, Error> {
        let validated = validate_search_request(&params)?;
        let cache = self.search_cache();
        let read = |turn| {
            self.read_snapshot(|connection| {
                let _whole = HistorySnapshotToken::take(connection)?;
                read_search(
                    connection, &cache, listener, &params, validated, today, turn,
                )
            })
        };
        let mut turn = None;
        loop {
            if let Some(found) = read(turn.take())? {
                return Ok(found);
            }
            // Waited for between snapshots, holding no connection.
            turn = Some(cache.build_turn()?);
        }
    }

    /// Rebuilds the in-memory History search index off the request path for
    /// `listener_key` if missing or stale, under a read-only WAL snapshot and
    /// respecting `cancel` (interrupting SQLite queries on shutdown). Does not
    /// mark `listener_key` as having used search. Returns `true` when a fresh
    /// index was built.
    pub fn warm_search_index_key(
        &self,
        listener_key: i64,
        cancel: &SearchWarmCancel,
    ) -> Result<bool, Error> {
        if cancel.is_cancelled() {
            return Err(Error::JobStopped(JobStop::Shutdown));
        }
        let cache = self.search_cache();
        // Waited for before a connection is taken, as in `history_search`.
        let turn = cache.build_turn()?;
        self.read_snapshot(|connection| {
            let _interrupt = cancel.attach(connection);
            let _whole = HistorySnapshotToken::take(connection)
                .map_err(|e| map_interrupted(e, Some(&cancel.cancelled)))?;
            let (stamp, cacheable) = read_search_stamp(connection, &cache)
                .map_err(|e| map_interrupted(e, Some(&cancel.cancelled)))?;
            let build =
                || HistorySearchIndex::build(connection, listener_key, Some(&cancel.cancelled));
            cache.warm_if_stale(listener_key, stamp, cacheable, turn, build)
        })
    }

    /// Rebuilds the in-memory History search index for `listener` by public ID
    /// (for tests and benchmarks).
    #[cfg(feature = "test-helpers")]
    pub fn warm_search_index(
        &self,
        listener: Id,
        cancel: &SearchWarmCancel,
    ) -> Result<bool, Error> {
        let key = self.read_snapshot(move |connection| {
            crate::history_pages::listener_key(connection, listener)
        })?;
        self.warm_search_index_key(key, cancel)
    }

    /// Reads the current [`SearchIndexStamp`] seen by `history.search` (for tests).
    #[cfg(feature = "test-helpers")]
    pub fn search_index_stamp(&self) -> Result<(SearchIndexStamp, bool), Error> {
        let cache = self.search_cache();
        self.read_snapshot(move |connection| read_search_stamp(connection, &cache))
    }

    /// Approximate heap bytes of the currently cached search index for
    /// `listener`, if built (for benchmarks and tests).
    #[cfg(feature = "test-helpers")]
    pub fn search_index_memory_bytes(&self, listener: Id) -> Result<Option<usize>, Error> {
        let cache = self.search_cache();
        self.read_snapshot(move |connection| {
            let key = crate::history_pages::listener_key(connection, listener)?;
            Ok(cache
                .get_if_present::<HistorySearchIndex>(key)?
                .map(|idx| idx.memory_bytes()))
        })
    }
}

#[cfg(test)]
mod tests;
