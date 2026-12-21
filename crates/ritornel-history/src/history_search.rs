//! `history.search`: finds heard artists, albums, and songs that have at least
//! one counted play in scope matching a text query, returning canonical
//! [`HeardArtist`], [`HeardAlbum`], and [`HeardSong`] rows ordered within each
//! kind by plays in scope descending.

use std::cmp::Reverse;
use std::collections::{BTreeSet, HashMap};

use ritornel_contract::{
    ArtistId, DEFAULT_HISTORY_SEARCH, HeardAlbum, HeardArtist, HeardOrder, HeardSong,
    HistorySearchParams, HistorySearchResults, HistorySubject, MAX_HISTORY_SEARCH, ReleaseGroupId,
    TrackId,
};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_domain::normalize::{album_key, artist_key};
use rusqlite::Connection;

use crate::history_heard::{
    ALBUM_LIFETIME_BY_IDS, ALBUM_SERIES_BY_IDS, ALBUM_TALLIES_ALL, ARTIST_LIFETIME_BY_IDS,
    ARTIST_SERIES_BY_IDS, ARTIST_TALLIES_ALL, AlbumCanonKey, ArtistCanonKey, BoundSongAcc,
    CountedFilter, DATED_ARTISTS_RANGE, FastHashMap, FastHashSet, HeardAlbumTarget,
    ResolvedHeardArtist, SCROBBLE_SUBJECTS_SQL, SONGS_BOUND_ALL, SONGS_BOUND_PAGE_DETAIL,
    SONGS_DATED_ALL, SONGS_OBS_BY_PLAY, SONGS_UNBOUND_ALL, SongInterner, Tally, UnboundSongAcc,
    artist_canon_key, follow_successor, for_each_counted_play, hydrate_album_art_and_artists,
    hydrate_song_window, load_album_lifetime_stats, load_artist_images, load_artist_lifetime_stats,
    load_entity_successors, load_heard_artists, load_song_lifetime_stats, obs_title,
    parse_date_range, parse_when, revision, scrobble_subject_artist_and_title,
    select_song_candidates,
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

/// Covering-index range lookup on `play_event_album_listed` for a bounded set
/// of matching `heard_album.id`s inside an inclusive local date range.
pub(crate) const SEARCH_ALBUM_DATED_BY_IDS: &str = concat!(
    "SELECT pe.heard_album_id AS key_id, pe.local_date_ymd AS local_date, ",
    "pe.event_at_ms AS at_ms ",
    "FROM play_event pe INDEXED BY play_event_album_listed ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.heard_album_id IN (SELECT value FROM json_each(?2)) ",
    "AND pe.local_date_ymd >= ?3 AND pe.local_date_ymd <= ?4"
);

/// Deliberate full scan of `heard_album` for candidate text matching (typically
/// tens of thousands of small rows; avoids scanning `play_event` for non-matches).
pub(crate) const SEARCH_HEARD_ALBUMS_SQL: &str = concat!(
    "SELECT h.id AS hid, ",
    "coalesce(h.release_group_id, h.library_group_id) AS wanted_gid, ",
    "coalesce(sg.successor_id, h.release_group_id, h.library_group_id) AS gid, ",
    "h.heard_artist_id AS ha_id, h.name_key AS nkey, h.name AS nname ",
    "FROM heard_album h ",
    "LEFT JOIN entity_successor sg ",
    "  ON sg.entity_id = coalesce(h.release_group_id, h.library_group_id)"
);

/// Keyed metadata lookup for library `release_group` rows referenced by
/// `heard_album` during `history.search` candidate matching.
pub(crate) const SEARCH_LIBRARY_ALBUMS_SQL: &str = concat!(
    "SELECT rg.id AS gid, rg.public_uuid AS guuid, shown.display_title AS title, ",
    "credit.display_text AS credit_text, first.display_name AS first_artist ",
    "FROM release_group rg ",
    "LEFT JOIN release shown ON shown.id = coalesce(rg.display_release_id, ",
    "  (SELECT r.id FROM release r WHERE r.release_group_id = rg.id ",
    "     AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id) ",
    "   ORDER BY r.id LIMIT 1)) ",
    "LEFT JOIN artist_credit credit ON credit.id = shown.display_artist_credit_id ",
    "LEFT JOIN artist first ON first.id = ( ",
    "  SELECT coalesce(sa.successor_id, acn.artist_id) FROM artist_credit_name acn ",
    "  LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id ",
    "  WHERE acn.artist_credit_id = shown.display_artist_credit_id ",
    "  ORDER BY acn.position LIMIT 1) ",
    "WHERE rg.id IN (SELECT value FROM json_each(?1))"
);

/// Deliberate full scan of `recording` for bound song candidate text matching.
pub(crate) const SEARCH_RECORDINGS_SQL: &str = concat!(
    "SELECT r.id AS rid, r.display_title AS title, ",
    "credit.display_text AS artist_name, first.display_name AS first_artist ",
    "FROM recording r ",
    "LEFT JOIN artist_credit credit ON credit.id = r.display_artist_credit_id ",
    "LEFT JOIN artist first ON first.id = ( ",
    "  SELECT coalesce(sa.successor_id, acn.artist_id) FROM artist_credit_name acn ",
    "  LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id ",
    "  WHERE acn.artist_credit_id = r.display_artist_credit_id ",
    "  ORDER BY acn.position LIMIT 1)"
);

/// Covering-index scan of live `spotify_track` source items for one source.
pub(crate) const SEARCH_SPOTIFY_ITEMS_SQL: &str = concat!(
    "SELECT id AS item_id ",
    "FROM source_item ",
    "WHERE source_id = ?1 AND item_kind = 'spotify_track' AND retired_at_ms IS NULL"
);

/// Indexed scan of live unbound `file` source items for one source (seeks
/// `source_item_live_key` on `(source_id, item_kind)`).
pub(crate) const SEARCH_UNBOUND_FILE_ITEMS_SQL: &str = concat!(
    "SELECT id AS item_id ",
    "FROM source_item ",
    "WHERE source_id = ?1 AND item_kind = 'file' AND retired_at_ms IS NULL ",
    "AND current_recording_id IS NULL"
);

/// Indexed lookup of one observation for a non-`scrobble_subject` source item
/// via `history_observation_source_item`.
pub(crate) const SEARCH_SAMPLE_OBS_BY_ITEM: &str = concat!(
    "SELECT o.kind AS obs_kind, o.record AS obs_record ",
    "FROM history_observation o INDEXED BY history_observation_source_item ",
    "WHERE o.source_item_id = ?1 AND o.kind IN ('stream_import', 'capture') ",
    "LIMIT 1"
);

/// Indexed lookup of itemless unbound observations (`source_item_id IS NULL`)
/// via `history_observation_source_item`.
pub(crate) const SEARCH_ITEMLESS_OBS_SQL: &str = concat!(
    "SELECT o.id AS obs_id, o.kind AS obs_kind, o.record AS obs_record ",
    "FROM history_observation o INDEXED BY history_observation_source_item ",
    "WHERE o.source_item_id IS NULL ",
    "AND o.kind IN ('capture', 'scrobble_import', 'stream_import')"
);

/// Indexed lookup of unbound counted plays for a bounded batch of matching
/// `source_item.id`s via `history_observation_source_item` and
/// `play_event_observation_observation`.
pub(crate) const SEARCH_UNBOUND_PLAYS_BY_ITEMS: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.local_dow AS local_dow, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "o.kind AS obs_kind, o.record AS obs_record, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM history_observation o INDEXED BY history_observation_source_item ",
    "CROSS JOIN play_event_observation peo INDEXED BY play_event_observation_observation ",
    "  ON peo.observation_id = o.id AND peo.role = 'primary' ",
    "CROSS JOIN play_event pe ON pe.id = peo.play_event_id ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE o.source_item_id IN (SELECT value FROM json_each(?2)) ",
    "AND pe.listener_id = ?1 AND pe.recording_id IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Indexed lookup of unbound counted plays for itemless observations via
/// `play_event_observation_observation`.
pub(crate) const SEARCH_UNBOUND_PLAYS_BY_OBS: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.local_dow AS local_dow, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "o.kind AS obs_kind, o.record AS obs_record, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM play_event_observation peo INDEXED BY play_event_observation_observation ",
    "CROSS JOIN history_observation o ON o.id = peo.observation_id ",
    "CROSS JOIN play_event pe ON pe.id = peo.play_event_id ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE peo.observation_id IN (SELECT value FROM json_each(?2)) ",
    "AND peo.role = 'primary' ",
    "AND pe.listener_id = ?1 AND pe.recording_id IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Threshold above which artist/album/bound-song matching switches from batched
/// `IN` index seeks to a single covering scan filtered in memory.
const SEEK_ID_LIMIT: usize = 512;

/// Threshold above which unbound-song matching switches from batched
/// `history_observation_source_item` seeks to a single `SONGS_UNBOUND_ALL` /
/// `SONGS_DATED_ALL` scan filtered in memory.
const SEEK_UNBOUND_ITEM_LIMIT: usize = 1_500;

/// Parsed, normalised search query.
pub(crate) struct SearchQuery {
    words: Vec<String>,
    /// When the query starts with `"the "` followed by another word, the
    /// remaining words (matching `artist_key`'s leading-`"the "` rule).
    artist_words: Option<Vec<String>>,
}

impl SearchQuery {
    pub(crate) fn parse(raw: &str) -> Self {
        let norm = album_key(raw);
        let words: Vec<String> = norm.split_whitespace().map(str::to_owned).collect();
        let artist_words = if words.len() >= 2 && words[0] == "the" {
            Some(words[1..].to_vec())
        } else {
            None
        };
        Self {
            words,
            artist_words,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.words.is_empty()
    }

    /// Matches an artist by its display name and normalised `artist_key`.
    pub(crate) fn matches_artist(&self, name: &str, akey: &str) -> bool {
        if self
            .words
            .iter()
            .all(|w| key_has_word_prefix(akey, w) || text_has_word_prefix(name, w))
        {
            return true;
        }
        if let Some(ref aw) = self.artist_words {
            return aw
                .iter()
                .all(|w| key_has_word_prefix(akey, w) || text_has_word_prefix(name, w));
        }
        false
    }

    /// Matches an album or song when every query word is a prefix of a word of
    /// its title (or pre-normalised `title_key`) or its artist name (or
    /// pre-normalised `artist_key`).
    pub(crate) fn matches_named(
        &self,
        title: &str,
        tkey: &str,
        artist_name: &str,
        akey: &str,
    ) -> bool {
        self.words.iter().all(|w| {
            (!tkey.is_empty() && key_has_word_prefix(tkey, w))
                || text_has_word_prefix(title, w)
                || (!akey.is_empty() && key_has_word_prefix(akey, w))
                || text_has_word_prefix(artist_name, w)
        })
    }
}

/// Checks whether a pre-normalised space-separated key has a word starting with
/// `prefix`.
#[inline]
fn key_has_word_prefix(key: &str, prefix: &str) -> bool {
    !key.is_empty() && key.split(' ').any(|w| w.starts_with(prefix))
}

/// ASCII subset of `normalize::parts_words` (kept identical to
/// `ritornel_domain::normalize::ascii_parts_words`).
#[inline]
fn ascii_parts_words(b: u8) -> bool {
    matches!(
        b,
        b'-' | b'/'
            | b'\\'
            | b'|'
            | b'+'
            | b','
            | b';'
            | b':'
            | b'_'
            | b'~'
            | b'('
            | b')'
            | b'['
            | b']'
            | b'{'
            | b'}'
    )
}

/// Zero-allocation ASCII fast path for [`text_has_word_prefix`], returning
/// `None` when `text` must fall back to full `album_key(text)`.
fn ascii_word_has_prefix(text: &str, prefix: &[u8]) -> Option<bool> {
    if !text.is_ascii() || prefix.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut has_alnum = false;
    for &b in bytes {
        if (b < 0x20 && !matches!(b, b'\t' | b'\n' | b'\r'))
            || matches!(b, b'+' | b'<' | b'=' | b'>' | b'$')
        {
            return None;
        }
        if b.is_ascii_alphanumeric() {
            has_alnum = true;
        }
    }
    if !has_alnum {
        return None;
    }
    let mut in_word = false;
    let mut matched = 0usize;
    let mut still_ok = true;
    for &b in bytes {
        if b.is_ascii_alphanumeric() {
            if !in_word {
                in_word = true;
                matched = 0;
                still_ok = true;
            }
            if still_ok {
                if b.to_ascii_lowercase() == prefix[matched] {
                    matched += 1;
                    if matched == prefix.len() {
                        return Some(true);
                    }
                } else {
                    still_ok = false;
                }
            }
        } else if b == b'&' {
            in_word = false;
            if prefix.len() <= 3 && b"and".starts_with(prefix) {
                return Some(true);
            }
        } else if b.is_ascii_whitespace() || ascii_parts_words(b) {
            in_word = false;
        }
    }
    Some(false)
}

/// Returns whether `album_key(text)` contains a whitespace-separated word
/// starting with `prefix` (where `prefix` is already normalised).
pub(crate) fn text_has_word_prefix(text: &str, prefix: &str) -> bool {
    if text.is_empty() || prefix.is_empty() {
        return false;
    }
    if let Some(hit) = ascii_word_has_prefix(text, prefix.as_bytes()) {
        return hit;
    }
    let norm = album_key(text);
    key_has_word_prefix(&norm, prefix)
}

/// Extracts optional `(artist, title)` from a `stream_import` or
/// `scrobble_import` observation JSON record.
#[derive(serde::Deserialize)]
struct ObsArtistTitle<'a> {
    #[serde(borrow, default)]
    artist: Option<std::borrow::Cow<'a, str>>,
    #[serde(borrow, default)]
    title: Option<std::borrow::Cow<'a, str>>,
}

fn obs_artist_and_title<'a>(
    connection: &Connection,
    kind: &str,
    raw: &'a str,
    queued_cache: &mut HashMap<TrackId, Option<String>>,
) -> Result<
    (
        Option<std::borrow::Cow<'a, str>>,
        Option<std::borrow::Cow<'a, str>>,
    ),
    Error,
> {
    match kind {
        "scrobble_import" | "stream_import" => {
            let parsed = serde_json::from_str::<ObsArtistTitle<'a>>(raw).ok();
            match parsed {
                Some(p) => Ok((p.artist, p.title)),
                None => Ok((None, None)),
            }
        }
        "capture" => {
            let title = obs_title(connection, kind, raw, queued_cache)?;
            Ok((None, title))
        }
        _ => Ok((None, None)),
    }
}

fn search_artists(
    connection: &Connection,
    listener: i64,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    query: &SearchQuery,
    filter: CountedFilter,
    limit: usize,
) -> Result<Vec<HeardArtist>, Error> {
    struct ArtistCandidate {
        canon_key: ArtistCanonKey,
        artist_id: Option<ArtistId>,
        canonical_artist: Option<i64>,
        key: String,
        name: String,
        tie: i64,
        hids: Vec<i64>,
    }

    let mut ordered_hids: Vec<i64> = heard_artists.keys().copied().collect();
    ordered_hids.sort_unstable();

    let mut by_canon: FastHashMap<ArtistCanonKey, usize> = FastHashMap::default();
    let mut candidates: Vec<ArtistCandidate> = Vec::new();
    for hid in ordered_hids {
        let info = &heard_artists[&hid];
        let ckey = artist_canon_key(hid, info);
        if let Some(&idx) = by_canon.get(&ckey) {
            candidates[idx].hids.push(hid);
        } else {
            let idx = candidates.len();
            by_canon.insert(ckey, idx);
            let tie = info.canonical_artist.unwrap_or(-hid);
            candidates.push(ArtistCandidate {
                canon_key: ckey,
                artist_id: info.artist_id,
                canonical_artist: info.canonical_artist,
                key: info.key.clone(),
                name: info.name.clone(),
                tie,
                hids: vec![hid],
            });
        }
    }

    let mut matching_hid_to_idx: FastHashMap<i64, usize> = FastHashMap::default();
    for (idx, cand) in candidates.iter().enumerate() {
        if query.matches_artist(&cand.name, &cand.key) {
            for &hid in &cand.hids {
                matching_hid_to_idx.insert(hid, idx);
            }
        }
    }
    if matching_hid_to_idx.is_empty() {
        return Ok(Vec::new());
    }

    let mut tallies: FastHashMap<usize, Tally> = FastHashMap::default();
    if matching_hid_to_idx.len() <= SEEK_ID_LIMIT {
        let mut hids: Vec<i64> = matching_hid_to_idx.keys().copied().collect();
        hids.sort_unstable();
        let json = serde_json::to_string(&hids)?;
        if !filter.dated_only() {
            let mut stmt = connection.prepare_cached(ARTIST_LIFETIME_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let mut rows = stmt.query((listener, &json))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                let disp = classify_play(
                    true,
                    false,
                    row.get(c_at)?,
                    row.get(c_date)?,
                    filter.today.now_ms,
                );
                tallies.entry(idx).or_default().add_disposition(disp);
            }
        } else if filter.when.is_none() {
            let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
            let mut stmt = connection.prepare_cached(SEARCH_ARTIST_DATED_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let mut rows = stmt.query((listener, &json, lo, hi))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                if let Some(disp) =
                    filter.classify_cols(row.get(c_at)?, row.get(c_date)?, None, None)
                {
                    tallies.entry(idx).or_default().add_disposition(disp);
                }
            }
        } else {
            let mut stmt = connection.prepare_cached(ARTIST_SERIES_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_hour = stmt.column_index("local_hour")?;
            let mut rows = stmt.query((listener, &json))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                if let Some(disp) = filter.classify_cols(
                    row.get(c_at)?,
                    row.get(c_date)?,
                    row.get(c_dow)?,
                    row.get(c_hour)?,
                ) {
                    tallies.entry(idx).or_default().add_disposition(disp);
                }
            }
        }
    } else if !filter.dated_only() {
        let mut stmt = connection.prepare_cached(ARTIST_TALLIES_ALL)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let mut rows = stmt.query([listener])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get(c_key)?;
            let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                continue;
            };
            let disp = classify_play(
                true,
                false,
                row.get(c_at)?,
                row.get(c_date)?,
                filter.today.now_ms,
            );
            tallies.entry(idx).or_default().add_disposition(disp);
        }
    } else {
        let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
        let mut stmt = connection.prepare_cached(DATED_ARTISTS_RANGE)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let need_when = filter.when.is_some();
        let mut rows = stmt.query((listener, lo, hi))?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get(c_key)?;
            let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                continue;
            };
            let dow = if need_when { row.get(c_dow)? } else { None };
            let hour = if need_when { row.get(c_hour)? } else { None };
            if let Some(disp) = filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour) {
                tallies.entry(idx).or_default().add_disposition(disp);
            }
        }
    }

    let mut ranked: Vec<(usize, Tally)> =
        tallies.into_iter().filter(|(_, t)| t.plays > 0).collect();
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    ranked.sort_by(|(ia, ta), (ib, tb)| {
        let (ca, cb) = (&candidates[*ia], &candidates[*ib]);
        Reverse(ta.plays)
            .cmp(&Reverse(tb.plays))
            .then_with(|| ca.key.cmp(&cb.key))
            .then_with(|| ca.tie.cmp(&cb.tie))
    });
    ranked.truncate(limit);

    let targets: FastHashSet<ArtistCanonKey> = ranked
        .iter()
        .map(|(idx, _)| candidates[*idx].canon_key)
        .collect();
    let lifetime = if !filter.dated_only() {
        None
    } else {
        Some(load_artist_lifetime_stats(
            connection,
            listener,
            heard_artists,
            &targets,
            filter.from,
            filter.to,
            filter.today,
        )?)
    };
    let cids: Vec<i64> = ranked
        .iter()
        .filter_map(|(idx, _)| candidates[*idx].canonical_artist)
        .collect();
    let images = load_artist_images(connection, &cids)?;

    Ok(ranked
        .into_iter()
        .map(|(idx, tally)| {
            let cand = &candidates[idx];
            let img = cand.canonical_artist.and_then(|cid| images.get(&cid));
            let subject = match cand.artist_id {
                Some(id) => Some(HistorySubject::artist_id(id)),
                None if !cand.key.is_empty() => Some(HistorySubject::artist_key(cand.key.clone())),
                None => None,
            };
            let mut heard = tally.into_heard();
            if let Some(ref lt_map) = lifetime {
                if let Some(lt) = lt_map.get(&cand.canon_key) {
                    lt.apply_to_heard(&mut heard);
                }
            } else {
                heard.lifetime_plays = Some(heard.plays);
                heard.lifetime_first_played_date = heard.first_played_date.clone();
                heard.lifetime_last_played_date = heard.last_played_date.clone();
            }
            HeardArtist {
                key: cand.key.clone(),
                name: cand.name.clone(),
                artist_id: cand.artist_id,
                subject,
                image_id: img.map(|i| i.image_id),
                portrait: img.map(|i| i.portrait),
                dominant_color: img.and_then(|i| i.dominant_color),
                heard,
            }
        })
        .collect())
}

fn search_albums(
    connection: &Connection,
    listener: i64,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    query: &SearchQuery,
    filter: CountedFilter,
    limit: usize,
) -> Result<Vec<HeardAlbum>, Error> {
    struct RawAlbum {
        hid: i64,
        wanted_gid: Option<i64>,
        gid: Option<i64>,
        ha_id: Option<i64>,
        nkey: Option<String>,
        nname: Option<String>,
    }
    let mut raw_albums: Vec<RawAlbum> = Vec::new();
    let mut group_ids: BTreeSet<i64> = BTreeSet::new();
    {
        let mut stmt = connection.prepare_cached(SEARCH_HEARD_ALBUMS_SQL)?;
        let c_hid = stmt.column_index("hid")?;
        let c_wgid = stmt.column_index("wanted_gid")?;
        let c_gid = stmt.column_index("gid")?;
        let c_ha = stmt.column_index("ha_id")?;
        let c_nkey = stmt.column_index("nkey")?;
        let c_nname = stmt.column_index("nname")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let gid: Option<i64> = row.get(c_gid)?;
            if let Some(g) = gid {
                group_ids.insert(g);
            }
            raw_albums.push(RawAlbum {
                hid: row.get(c_hid)?,
                wanted_gid: row.get(c_wgid)?,
                gid,
                ha_id: row.get(c_ha)?,
                nkey: row.get(c_nkey)?,
                nname: row.get(c_nname)?,
            });
        }
    }
    raw_albums.sort_unstable_by_key(|r| r.hid);

    struct LibGroupMeta {
        release_group_id: ReleaseGroupId,
        name: String,
        key: String,
        artist_name: String,
        artist_key: String,
    }
    let mut lib_groups: FastHashMap<i64, LibGroupMeta> = FastHashMap::default();
    if !group_ids.is_empty() {
        let gvec: Vec<i64> = group_ids.into_iter().collect();
        let gjson = serde_json::to_string(&gvec)?;
        let mut stmt = connection.prepare_cached(SEARCH_LIBRARY_ALBUMS_SQL)?;
        let c_gid = stmt.column_index("gid")?;
        let c_guuid = stmt.column_index("guuid")?;
        let c_title = stmt.column_index("title")?;
        let c_credit = stmt.column_index("credit_text")?;
        let c_first = stmt.column_index("first_artist")?;
        let mut rows = stmt.query([&gjson])?;
        while let Some(row) = rows.next()? {
            let gid: i64 = row.get(c_gid)?;
            let release_group_id: ReleaseGroupId = Id::from_bytes(row.get(c_guuid)?).into();
            let name = row.get::<_, Option<String>>(c_title)?.unwrap_or_default();
            let artist_name = row.get::<_, Option<String>>(c_credit)?.unwrap_or_default();
            let first: Option<String> = row.get(c_first)?;
            let akey = artist_key(first.as_deref().unwrap_or(&artist_name));
            let key = album_key(&name);
            lib_groups.insert(
                gid,
                LibGroupMeta {
                    release_group_id,
                    name,
                    key,
                    artist_name,
                    artist_key: akey,
                },
            );
        }
    }

    struct AlbumCandidate {
        canon_key: AlbumCanonKey,
        gid: Option<i64>,
        release_group_id: Option<ReleaseGroupId>,
        artist_key: String,
        key: String,
        artist_name: String,
        name: String,
        artist_subject: Option<HistorySubject>,
        tie: i64,
        hids: Vec<i64>,
    }

    let mut album_targets: FastHashMap<i64, HeardAlbumTarget> = FastHashMap::default();
    let mut by_canon: FastHashMap<AlbumCanonKey, usize> = FastHashMap::default();
    let mut candidates: Vec<AlbumCandidate> = Vec::new();
    for raw in raw_albums {
        if let Some(gid) = raw.gid {
            let Some(meta) = lib_groups.get(&gid) else {
                // Dangling release_group reference: skip before counting.
                continue;
            };
            album_targets.insert(raw.hid, HeardAlbumTarget::Group(gid));
            let ckey = AlbumCanonKey::Group(gid);
            if let Some(&idx) = by_canon.get(&ckey) {
                candidates[idx].hids.push(raw.hid);
            } else {
                let idx = candidates.len();
                by_canon.insert(ckey, idx);
                candidates.push(AlbumCandidate {
                    canon_key: ckey,
                    gid: Some(gid),
                    release_group_id: Some(meta.release_group_id),
                    artist_key: meta.artist_key.clone(),
                    key: meta.key.clone(),
                    artist_name: meta.artist_name.clone(),
                    name: meta.name.clone(),
                    artist_subject: None,
                    tie: gid,
                    hids: vec![raw.hid],
                });
            }
        } else if raw.wanted_gid.is_none() {
            let Some(ha_id) = raw.ha_id else {
                continue;
            };
            let Some(artist) = heard_artists.get(&ha_id) else {
                continue;
            };
            let (Some(nkey), Some(nname)) = (raw.nkey, raw.nname) else {
                continue;
            };
            album_targets.insert(raw.hid, HeardAlbumTarget::Unbound);
            let ckey = AlbumCanonKey::Unbound(raw.hid);
            let idx = candidates.len();
            by_canon.insert(ckey, idx);
            candidates.push(AlbumCandidate {
                canon_key: ckey,
                gid: None,
                release_group_id: None,
                artist_key: artist.key.clone(),
                key: nkey,
                artist_name: artist.name.clone(),
                name: nname,
                artist_subject: artist.subject(),
                tie: -raw.hid,
                hids: vec![raw.hid],
            });
        }
    }

    let mut matching_hid_to_idx: FastHashMap<i64, usize> = FastHashMap::default();
    for (idx, cand) in candidates.iter().enumerate() {
        if query.matches_named(&cand.name, &cand.key, &cand.artist_name, &cand.artist_key) {
            for &hid in &cand.hids {
                matching_hid_to_idx.insert(hid, idx);
            }
        }
    }
    if matching_hid_to_idx.is_empty() {
        return Ok(Vec::new());
    }

    let mut tallies: FastHashMap<usize, Tally> = FastHashMap::default();
    if matching_hid_to_idx.len() <= SEEK_ID_LIMIT {
        let mut hids: Vec<i64> = matching_hid_to_idx.keys().copied().collect();
        hids.sort_unstable();
        let json = serde_json::to_string(&hids)?;
        if !filter.dated_only() {
            let mut stmt = connection.prepare_cached(ALBUM_LIFETIME_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let mut rows = stmt.query((listener, &json))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                let disp = classify_play(
                    true,
                    false,
                    row.get(c_at)?,
                    row.get(c_date)?,
                    filter.today.now_ms,
                );
                tallies.entry(idx).or_default().add_disposition(disp);
            }
        } else if filter.when.is_none() {
            let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
            let mut stmt = connection.prepare_cached(SEARCH_ALBUM_DATED_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let mut rows = stmt.query((listener, &json, lo, hi))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                if let Some(disp) =
                    filter.classify_cols(row.get(c_at)?, row.get(c_date)?, None, None)
                {
                    tallies.entry(idx).or_default().add_disposition(disp);
                }
            }
        } else {
            let mut stmt = connection.prepare_cached(ALBUM_SERIES_BY_IDS)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_hour = stmt.column_index("local_hour")?;
            let mut rows = stmt.query((listener, &json))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                    continue;
                };
                if let Some(disp) = filter.classify_cols(
                    row.get(c_at)?,
                    row.get(c_date)?,
                    row.get(c_dow)?,
                    row.get(c_hour)?,
                ) {
                    tallies.entry(idx).or_default().add_disposition(disp);
                }
            }
        }
    } else if !filter.dated_only() {
        let mut stmt = connection.prepare_cached(ALBUM_TALLIES_ALL)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let mut rows = stmt.query([listener])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get(c_key)?;
            let Some(&idx) = matching_hid_to_idx.get(&hid) else {
                continue;
            };
            let disp = classify_play(
                true,
                false,
                row.get(c_at)?,
                row.get(c_date)?,
                filter.today.now_ms,
            );
            tallies.entry(idx).or_default().add_disposition(disp);
        }
    } else {
        for_each_counted_play(
            connection,
            listener,
            crate::history_heard::PlayScope::All,
            filter,
            |play| {
                if let Some(hid) = play.heard_album_id
                    && let Some(&idx) = matching_hid_to_idx.get(&hid)
                {
                    tallies
                        .entry(idx)
                        .or_default()
                        .add_disposition(play.disposition);
                }
                Ok(())
            },
        )?;
    }

    let mut ranked: Vec<(usize, Tally)> =
        tallies.into_iter().filter(|(_, t)| t.plays > 0).collect();
    if ranked.is_empty() {
        return Ok(Vec::new());
    }
    ranked.sort_by(|(ia, ta), (ib, tb)| {
        let (ca, cb) = (&candidates[*ia], &candidates[*ib]);
        Reverse(ta.plays)
            .cmp(&Reverse(tb.plays))
            .then_with(|| ca.key.cmp(&cb.key))
            .then_with(|| ca.artist_key.cmp(&cb.artist_key))
            .then_with(|| ca.tie.cmp(&cb.tie))
    });
    ranked.truncate(limit);

    let targets: FastHashSet<AlbumCanonKey> = ranked
        .iter()
        .map(|(idx, _)| candidates[*idx].canon_key)
        .collect();
    let lifetime = if !filter.dated_only() {
        None
    } else {
        Some(load_album_lifetime_stats(
            connection,
            listener,
            &album_targets,
            &targets,
            filter.from,
            filter.to,
            filter.today,
        )?)
    };
    let mut page_groups: HashMap<i64, Vec<i64>> = HashMap::new();
    for &(idx, _) in &ranked {
        if let Some(gid) = candidates[idx].gid {
            page_groups.insert(gid, candidates[idx].hids.clone());
        }
    }
    let hydrated = hydrate_album_art_and_artists(connection, listener, &page_groups)?;

    Ok(ranked
        .into_iter()
        .map(|(idx, tally)| {
            let cand = &candidates[idx];
            let h = cand.gid.and_then(|gid| hydrated.get(&gid));
            let subject = match cand.release_group_id {
                Some(id) => Some(HistorySubject::album_group(id)),
                None => Some(HistorySubject::album_keys(
                    cand.artist_key.clone(),
                    cand.key.clone(),
                )),
            };
            let artist_subject = match h {
                Some(h) => h.artist_subject.clone(),
                None => cand.artist_subject.clone(),
            };
            let mut heard = tally.into_heard();
            if let Some(ref lt_map) = lifetime {
                if let Some(lt) = lt_map.get(&cand.canon_key) {
                    lt.apply_to_heard(&mut heard);
                }
            } else {
                heard.lifetime_plays = Some(heard.plays);
                heard.lifetime_first_played_date = heard.first_played_date.clone();
                heard.lifetime_last_played_date = heard.last_played_date.clone();
            }
            HeardAlbum {
                artist_key: cand.artist_key.clone(),
                key: cand.key.clone(),
                artist_name: cand.artist_name.clone(),
                name: cand.name.clone(),
                release_group_id: cand.release_group_id,
                subject,
                artist_subject,
                image_id: h.and_then(|h| h.image_id),
                dominant_color: h.and_then(|h| h.dominant_color),
                heard,
            }
        })
        .collect())
}

fn search_songs(
    connection: &Connection,
    listener: i64,
    heard_artists: HashMap<i64, ResolvedHeardArtist>,
    query: &SearchQuery,
    filter: CountedFilter,
    limit: usize,
) -> Result<Vec<HeardSong>, Error> {
    // Build artist-key -> canonical (name, key) lookup from already-loaded
    // `heard_artists` (deterministically ordered by hid) so renamed/merged
    // artists on scrobble_subject rows match under their canonical names too.
    let mut artist_by_key: FastHashMap<String, (String, String)> = FastHashMap::default();
    {
        let mut hids: Vec<i64> = heard_artists.keys().copied().collect();
        hids.sort_unstable();
        for hid in hids {
            let info = &heard_artists[&hid];
            if !info.key.is_empty() {
                artist_by_key
                    .entry(info.key.clone())
                    .or_insert_with(|| (info.name.clone(), info.key.clone()));
            }
        }
    }

    // 1. Bound recordings candidate scan (`recording`, skipping merged
    //    predecessors and expanding matching canonical IDs to their family).
    let successors = load_entity_successors(connection)?;
    let mut matching_canon_recs: FastHashSet<i64> = FastHashSet::default();
    {
        let mut stmt = connection.prepare_cached(SEARCH_RECORDINGS_SQL)?;
        let c_rid = stmt.column_index("rid")?;
        let c_title = stmt.column_index("title")?;
        let c_artist = stmt.column_index("artist_name")?;
        let c_first = stmt.column_index("first_artist")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let rid: i64 = row.get(c_rid)?;
            if successors.contains_key(&rid) {
                continue;
            }
            let title = row.get_ref(c_title)?.as_str().unwrap_or("");
            let artist_name = row.get_ref(c_artist)?.as_str().unwrap_or("");
            let first = row.get_ref(c_first)?.as_str().unwrap_or("");
            if query.matches_named(title, "", artist_name, "")
                || (!first.is_empty()
                    && first != artist_name
                    && query.matches_named(title, "", first, ""))
            {
                matching_canon_recs.insert(rid);
            }
        }
    }

    let mut bound: HashMap<i64, BoundSongAcc> = HashMap::new();
    if !matching_canon_recs.is_empty() {
        let mut query_rids: BTreeSet<i64> = matching_canon_recs.iter().copied().collect();
        for &eid in successors.keys() {
            let cid = follow_successor(&successors, eid);
            if matching_canon_recs.contains(&cid) {
                query_rids.insert(eid);
            }
        }
        if query_rids.len() <= SEEK_ID_LIMIT {
            let rvec: Vec<i64> = query_rids.into_iter().collect();
            let rjson = serde_json::to_string(&rvec)?;
            let mut stmt = connection.prepare_cached(SONGS_BOUND_PAGE_DETAIL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_hour = stmt.column_index("local_hour")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_rec = stmt.column_index("recording_id")?;
            let need_when = filter.when.is_some();
            let mut rows = stmt.query((listener, &rjson))?;
            while let Some(row) = rows.next()? {
                let rec: i64 = row.get(c_rec)?;
                let cid = follow_successor(&successors, rec);
                if !matching_canon_recs.contains(&cid) {
                    continue;
                }
                let dow = if need_when { row.get(c_dow)? } else { None };
                let hour = if need_when { row.get(c_hour)? } else { None };
                let Some(disp) = filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                else {
                    continue;
                };
                let acc = bound.entry(cid).or_default();
                acc.tally.add_disposition(disp);
                if let Some(aid) = row.get::<_, Option<i64>>(c_album)? {
                    acc.albums.add(aid);
                }
            }
        } else if !filter.dated_only() {
            let mut stmt = connection.prepare_cached(SONGS_BOUND_ALL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_rec = stmt.column_index("recording_id")?;
            let mut rows = stmt.query([listener])?;
            while let Some(row) = rows.next()? {
                let rec: i64 = row.get(c_rec)?;
                let cid = follow_successor(&successors, rec);
                if !matching_canon_recs.contains(&cid) {
                    continue;
                }
                let disp = classify_play(
                    true,
                    false,
                    row.get(c_at)?,
                    row.get(c_date)?,
                    filter.today.now_ms,
                );
                let acc = bound.entry(cid).or_default();
                acc.tally.add_disposition(disp);
                if let Some(aid) = row.get::<_, Option<i64>>(c_album)? {
                    acc.albums.add(aid);
                }
            }
        } else {
            for_each_counted_play(
                connection,
                listener,
                crate::history_heard::PlayScope::All,
                filter,
                |play| {
                    if let Some(rec) = play.recording_id {
                        let cid = follow_successor(&successors, rec);
                        if matching_canon_recs.contains(&cid) {
                            let acc = bound.entry(cid).or_default();
                            acc.tally.add_disposition(play.disposition);
                            if let Some(aid) = play.heard_album_id {
                                acc.albums.add(aid);
                            }
                        }
                    }
                    Ok(())
                },
            )?;
        }
    }

    // 2. Unbound songs candidate scan:
    //    (a) `scrobble_subject` via covering index `source_item_live_key`
    //    (b) `spotify_track` & unbound `file` items via `source_item_live_key`
    //    (c) itemless unbound observations via `history_observation_source_item`
    let sources: Vec<i64> = {
        let mut stmt = connection.prepare_cached("SELECT id AS sid FROM source")?;
        let c_sid = stmt.column_index("sid")?;
        stmt.query_map([], |row| row.get(c_sid))?
            .collect::<Result<_, _>>()?
    };

    let mut matching_scrobble_items: FastHashMap<i64, String> = FastHashMap::default();
    let mut matching_other_items: FastHashSet<i64> = FastHashSet::default();
    let mut matching_itemless_obs: Vec<i64> = Vec::new();
    let mut queued_cache: HashMap<TrackId, Option<String>> = HashMap::new();

    {
        let mut scrobble_stmt = connection.prepare_cached(SCROBBLE_SUBJECTS_SQL)?;
        let c_item = scrobble_stmt.column_index("item_id")?;
        let c_pkey = scrobble_stmt.column_index("pkey")?;
        let mut spotify_stmt = connection.prepare_cached(SEARCH_SPOTIFY_ITEMS_SQL)?;
        let c_sp_item = spotify_stmt.column_index("item_id")?;
        let mut file_stmt = connection.prepare_cached(SEARCH_UNBOUND_FILE_ITEMS_SQL)?;
        let c_f_item = file_stmt.column_index("item_id")?;
        let mut sample_stmt = connection.prepare_cached(SEARCH_SAMPLE_OBS_BY_ITEM)?;
        let c_skind = sample_stmt.column_index("obs_kind")?;
        let c_srec = sample_stmt.column_index("obs_record")?;

        for sid in sources {
            {
                let mut rows = scrobble_stmt.query([sid])?;
                while let Some(row) = rows.next()? {
                    let item_id: i64 = row.get(c_item)?;
                    let Ok(pkey) = row.get_ref(c_pkey)?.as_str() else {
                        continue;
                    };
                    let Some((raw_artist, raw_title)) = scrobble_subject_artist_and_title(pkey)
                    else {
                        continue;
                    };
                    if raw_title.is_empty() {
                        continue;
                    }
                    let raw_akey = artist_key(&raw_artist);
                    let matched = if let Some((cname, ckey)) = artist_by_key.get(&raw_akey) {
                        query.matches_named(&raw_title, "", cname, ckey)
                            || query.matches_named(&raw_title, "", &raw_artist, &raw_akey)
                    } else {
                        query.matches_named(&raw_title, "", &raw_artist, &raw_akey)
                    };
                    if matched {
                        matching_scrobble_items.insert(item_id, raw_title.into_owned());
                    }
                }
            }
            // Non-scrobble unbound items (`spotify_track`, unbound `file`).
            let mut non_scrobble_ids: Vec<i64> = Vec::new();
            {
                let mut rows = spotify_stmt.query([sid])?;
                while let Some(row) = rows.next()? {
                    non_scrobble_ids.push(row.get(c_sp_item)?);
                }
            }
            {
                let mut rows = file_stmt.query([sid])?;
                while let Some(row) = rows.next()? {
                    non_scrobble_ids.push(row.get(c_f_item)?);
                }
            }
            for item_id in non_scrobble_ids {
                let mut srows = sample_stmt.query([item_id])?;
                if let Some(srow) = srows.next()? {
                    let kind = srow.get_ref(c_skind)?.as_str().unwrap_or("");
                    let rec = srow.get_ref(c_srec)?.as_str().unwrap_or("");
                    let (obs_artist, obs_t) =
                        obs_artist_and_title(connection, kind, rec, &mut queued_cache)?;
                    if let Some(title) = obs_t {
                        let a_str = obs_artist.as_deref().unwrap_or("");
                        let raw_akey = if a_str.is_empty() {
                            String::new()
                        } else {
                            artist_key(a_str)
                        };
                        let matched = if kind == "capture" {
                            // Queued capture tracks may have a library artist
                            // not in the capture JSON; admit if title matches
                            // OR check artist on play hydration below.
                            true
                        } else if let Some((cname, ckey)) = artist_by_key.get(&raw_akey) {
                            query.matches_named(&title, "", cname, ckey)
                                || query.matches_named(&title, "", a_str, &raw_akey)
                        } else {
                            query.matches_named(&title, "", a_str, &raw_akey)
                        };
                        if matched {
                            matching_other_items.insert(item_id);
                        }
                    }
                }
            }
        }
    }

    // Itemless unbound observations (`source_item_id IS NULL`).
    {
        let mut stmt = connection.prepare_cached(SEARCH_ITEMLESS_OBS_SQL)?;
        let c_oid = stmt.column_index("obs_id")?;
        let c_kind = stmt.column_index("obs_kind")?;
        let c_rec = stmt.column_index("obs_record")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let oid: i64 = row.get(c_oid)?;
            let kind = row.get_ref(c_kind)?.as_str().unwrap_or("");
            let rec = row.get_ref(c_rec)?.as_str().unwrap_or("");
            let (obs_artist, obs_t) =
                obs_artist_and_title(connection, kind, rec, &mut queued_cache)?;
            if let Some(title) = obs_t {
                let a_str = obs_artist.as_deref().unwrap_or("");
                let raw_akey = if a_str.is_empty() {
                    String::new()
                } else {
                    artist_key(a_str)
                };
                let matched = if kind == "capture" {
                    true
                } else if let Some((cname, ckey)) = artist_by_key.get(&raw_akey) {
                    query.matches_named(&title, "", cname, ckey)
                        || query.matches_named(&title, "", a_str, &raw_akey)
                } else {
                    query.matches_named(&title, "", a_str, &raw_akey)
                };
                if matched {
                    matching_itemless_obs.push(oid);
                }
            }
        }
    }

    let mut interner = SongInterner::from_heard_artists(heard_artists);
    let mut unbound: HashMap<(usize, usize), UnboundSongAcc> = HashMap::new();
    let total_matching_items = matching_scrobble_items.len() + matching_other_items.len();

    let tally_unbound_play = |interner: &mut SongInterner,
                              unbound: &mut HashMap<(usize, usize), UnboundSongAcc>,
                              disp: PlayDisposition,
                              album_id: Option<i64>,
                              primary_artist: Option<i64>,
                              raw_title: &str| {
        let (artist_slot, artist_row) = interner.artist_ref(primary_artist);
        let Some((raw_id, tkey_id)) = interner.intern_title(raw_title) else {
            return;
        };
        let (artist_name, akey) = artist_row
            .and_then(|(_, hid)| interner.heard_artists.get(&hid))
            .map_or(("", ""), |a| (a.name.as_str(), a.key.as_str()));
        let tkey = interner.title_keys[tkey_id].as_str();
        if !query.matches_named(raw_title, tkey, artist_name, akey) {
            return;
        }
        let acc = unbound.entry((artist_slot, tkey_id)).or_default();
        acc.tally.add_disposition(disp);
        if let Some(ar) = artist_row
            && acc.artist_row.is_none_or(|cur| ar < cur)
        {
            acc.artist_row = Some(ar);
        }
        acc.spellings.add(raw_id);
        if let Some(aid) = album_id {
            acc.albums.add(aid);
        }
    };

    if total_matching_items > 0 {
        if total_matching_items <= SEEK_UNBOUND_ITEM_LIMIT {
            let mut item_ids: Vec<i64> = matching_scrobble_items
                .keys()
                .chain(matching_other_items.iter())
                .copied()
                .collect();
            item_ids.sort_unstable();
            item_ids.dedup();
            let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
            let mut stmt = connection.prepare_cached(SEARCH_UNBOUND_PLAYS_BY_ITEMS)?;
            let c_pe = stmt.column_index("pe_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_hour = stmt.column_index("local_hour")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_item = stmt.column_index("source_item_id")?;
            let c_kind = stmt.column_index("obs_kind")?;
            let c_rec = stmt.column_index("obs_record")?;
            let c_paid = stmt.column_index("pa_id")?;
            let c_haid = stmt.column_index("heard_artist_id")?;
            let need_when = filter.when.is_some();

            for chunk in item_ids.chunks(500) {
                let json = serde_json::to_string(chunk)?;
                let mut rows = stmt.query((listener, &json))?;
                let mut cur: Option<(
                    i64,
                    PlayDisposition,
                    Option<i64>,
                    Option<i64>,
                    Option<String>,
                    Option<(i64, i64)>,
                )> = None;
                let mut flush = |entry: (
                    i64,
                    PlayDisposition,
                    Option<i64>,
                    Option<i64>,
                    Option<String>,
                    Option<(i64, i64)>,
                )| {
                    let (pe_id, disp, album_id, item_id, obs_t, primary) = entry;
                    if !seen_pe.insert(pe_id) {
                        return;
                    }
                    let title = item_id
                        .and_then(|id| matching_scrobble_items.get(&id).map(String::as_str))
                        .or(obs_t.as_deref());
                    if let Some(raw_title) = title {
                        tally_unbound_play(
                            &mut interner,
                            &mut unbound,
                            disp,
                            album_id,
                            primary.map(|(_, h)| h),
                            raw_title,
                        );
                    }
                };
                while let Some(row) = rows.next()? {
                    let pe_id: i64 = row.get(c_pe)?;
                    let pa_pair = match (
                        row.get::<_, Option<i64>>(c_paid)?,
                        row.get::<_, Option<i64>>(c_haid)?,
                    ) {
                        (Some(p), Some(h)) => Some((p, h)),
                        _ => None,
                    };
                    if let Some(ref mut e) = cur
                        && e.0 == pe_id
                    {
                        if let Some(pair) = pa_pair
                            && e.5.is_none_or(|p| pair.0 < p.0)
                        {
                            e.5 = Some(pair);
                        }
                        continue;
                    }
                    if let Some(prev) = cur.take() {
                        flush(prev);
                    }
                    let dow = if need_when { row.get(c_dow)? } else { None };
                    let hour = if need_when { row.get(c_hour)? } else { None };
                    let Some(disp) =
                        filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                    else {
                        continue;
                    };
                    let item_id: Option<i64> = row.get(c_item)?;
                    let obs_t =
                        if item_id.is_some_and(|id| matching_scrobble_items.contains_key(&id)) {
                            None
                        } else {
                            let kind = row.get_ref(c_kind)?.as_str().unwrap_or("");
                            let rec = row.get_ref(c_rec)?.as_str().unwrap_or("");
                            obs_title(connection, kind, rec, &mut queued_cache)?
                                .map(std::borrow::Cow::into_owned)
                        };
                    cur = Some((pe_id, disp, row.get(c_album)?, item_id, obs_t, pa_pair));
                }
                if let Some(prev) = cur.take() {
                    flush(prev);
                }
            }
        } else if !filter.dated_only() {
            // Broad query (e.g. single-character): single covering pass over
            // `SONGS_UNBOUND_ALL`, filtering to matching `source_item_id`s.
            let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ALL)?;
            let c_pe = stmt.column_index("pe_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_item = stmt.column_index("source_item_id")?;
            let c_paid = stmt.column_index("pa_id")?;
            let c_haid = stmt.column_index("heard_artist_id")?;
            let mut rows = stmt.query([listener])?;
            let mut cur: Option<(
                i64,
                PlayDisposition,
                Option<i64>,
                Option<i64>,
                Option<(i64, i64)>,
            )> = None;
            let mut fallback: Vec<(i64, PlayDisposition, Option<i64>, Option<i64>)> = Vec::new();
            let mut flush = |entry: (
                i64,
                PlayDisposition,
                Option<i64>,
                Option<i64>,
                Option<(i64, i64)>,
            )| {
                let (pe_id, disp, album_id, item_id, primary) = entry;
                if let Some(id) = item_id {
                    if let Some(raw_title) = matching_scrobble_items.get(&id) {
                        tally_unbound_play(
                            &mut interner,
                            &mut unbound,
                            disp,
                            album_id,
                            primary.map(|(_, h)| h),
                            raw_title,
                        );
                    } else if matching_other_items.contains(&id) {
                        fallback.push((pe_id, disp, album_id, primary.map(|(_, h)| h)));
                    }
                }
            };
            while let Some(row) = rows.next()? {
                let pe_id: i64 = row.get(c_pe)?;
                let pa_pair = match (
                    row.get::<_, Option<i64>>(c_paid)?,
                    row.get::<_, Option<i64>>(c_haid)?,
                ) {
                    (Some(p), Some(h)) => Some((p, h)),
                    _ => None,
                };
                if let Some(ref mut e) = cur
                    && e.0 == pe_id
                {
                    if let Some(pair) = pa_pair
                        && e.4.is_none_or(|p| pair.0 < p.0)
                    {
                        e.4 = Some(pair);
                    }
                    continue;
                }
                if let Some(prev) = cur.take() {
                    flush(prev);
                }
                let disp = classify_play(
                    true,
                    false,
                    row.get(c_at)?,
                    row.get(c_date)?,
                    filter.today.now_ms,
                );
                cur = Some((pe_id, disp, row.get(c_album)?, row.get(c_item)?, pa_pair));
            }
            if let Some(prev) = cur.take() {
                flush(prev);
            }
            if !fallback.is_empty() {
                let by_pe: HashMap<i64, (PlayDisposition, Option<i64>, Option<i64>)> = fallback
                    .iter()
                    .map(|&(pe_id, disp, aid, pa)| (pe_id, (disp, aid, pa)))
                    .collect();
                let mut pe_ids: Vec<i64> = by_pe.keys().copied().collect();
                pe_ids.sort_unstable();
                let mut obs_stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
                let c_pe = obs_stmt.column_index("pe_id")?;
                let c_kind = obs_stmt.column_index("obs_kind")?;
                let c_rec = obs_stmt.column_index("obs_record")?;
                for chunk in pe_ids.chunks(500) {
                    let json = serde_json::to_string(chunk)?;
                    let mut orows = obs_stmt.query([&json])?;
                    while let Some(row) = orows.next()? {
                        let pe_id: i64 = row.get(c_pe)?;
                        let kind = row.get_ref(c_kind)?.as_str().unwrap_or("");
                        let rec = row.get_ref(c_rec)?.as_str().unwrap_or("");
                        if let Some(title) = obs_title(connection, kind, rec, &mut queued_cache)?
                            && let Some(&(disp, album_id, primary_artist)) = by_pe.get(&pe_id)
                        {
                            tally_unbound_play(
                                &mut interner,
                                &mut unbound,
                                disp,
                                album_id,
                                primary_artist,
                                &title,
                            );
                        }
                    }
                }
            }
        } else {
            // Broad dated query: stream `SONGS_DATED_ALL` inside date range.
            let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
            let mut stmt = connection.prepare_cached(SONGS_DATED_ALL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_hour = stmt.column_index("local_hour")?;
            let c_album = stmt.column_index("heard_album_id")?;
            let c_rec = stmt.column_index("recording_id")?;
            let c_kind = stmt.column_index("obs_kind")?;
            let c_orecord = stmt.column_index("obs_record")?;
            let c_pa = stmt.column_index("primary_artist")?;
            let need_when = filter.when.is_some();
            let mut rows = stmt.query((listener, lo, hi))?;
            while let Some(row) = rows.next()? {
                if row.get::<_, Option<i64>>(c_rec)?.is_some() {
                    continue;
                }
                let dow = if need_when { row.get(c_dow)? } else { None };
                let hour = if need_when { row.get(c_hour)? } else { None };
                let Some(disp) = filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                else {
                    continue;
                };
                let kind = row.get_ref(c_kind)?.as_str().unwrap_or("");
                let rec = row.get_ref(c_orecord)?.as_str().unwrap_or("");
                if let Some(title) = obs_title(connection, kind, rec, &mut queued_cache)? {
                    tally_unbound_play(
                        &mut interner,
                        &mut unbound,
                        disp,
                        row.get(c_album)?,
                        row.get(c_pa)?,
                        &title,
                    );
                }
            }
        }
    }

    if !matching_itemless_obs.is_empty() {
        matching_itemless_obs.sort_unstable();
        matching_itemless_obs.dedup();
        let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
        let mut stmt = connection.prepare_cached(SEARCH_UNBOUND_PLAYS_BY_OBS)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_kind = stmt.column_index("obs_kind")?;
        let c_rec = stmt.column_index("obs_record")?;
        let c_paid = stmt.column_index("pa_id")?;
        let c_haid = stmt.column_index("heard_artist_id")?;
        let need_when = filter.when.is_some();
        for chunk in matching_itemless_obs.chunks(500) {
            let json = serde_json::to_string(chunk)?;
            let mut rows = stmt.query((listener, &json))?;
            let mut cur: Option<(
                i64,
                PlayDisposition,
                Option<i64>,
                Option<String>,
                Option<(i64, i64)>,
            )> = None;
            let mut flush = |entry: (
                i64,
                PlayDisposition,
                Option<i64>,
                Option<String>,
                Option<(i64, i64)>,
            )| {
                let (pe_id, disp, album_id, title, primary) = entry;
                if !seen_pe.insert(pe_id) {
                    return;
                }
                if let Some(raw_title) = title {
                    tally_unbound_play(
                        &mut interner,
                        &mut unbound,
                        disp,
                        album_id,
                        primary.map(|(_, h)| h),
                        &raw_title,
                    );
                }
            };
            while let Some(row) = rows.next()? {
                let pe_id: i64 = row.get(c_pe)?;
                let pa_pair = match (
                    row.get::<_, Option<i64>>(c_paid)?,
                    row.get::<_, Option<i64>>(c_haid)?,
                ) {
                    (Some(p), Some(h)) => Some((p, h)),
                    _ => None,
                };
                if let Some(ref mut e) = cur
                    && e.0 == pe_id
                {
                    if let Some(pair) = pa_pair
                        && e.4.is_none_or(|p| pair.0 < p.0)
                    {
                        e.4 = Some(pair);
                    }
                    continue;
                }
                if let Some(prev) = cur.take() {
                    flush(prev);
                }
                let dow = if need_when { row.get(c_dow)? } else { None };
                let hour = if need_when { row.get(c_hour)? } else { None };
                let Some(disp) = filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                else {
                    continue;
                };
                let kind = row.get_ref(c_kind)?.as_str().unwrap_or("");
                let rec = row.get_ref(c_rec)?.as_str().unwrap_or("");
                let title = obs_title(connection, kind, rec, &mut queued_cache)?
                    .map(std::borrow::Cow::into_owned);
                cur = Some((pe_id, disp, row.get(c_album)?, title, pa_pair));
            }
            if let Some(prev) = cur.take() {
                flush(prev);
            }
        }
    }

    let (window, strictly_before, _total) =
        select_song_candidates(bound, unbound, HeardOrder::Plays, 0, limit);
    if window.is_empty() {
        return Ok(Vec::new());
    }
    let mut rows = hydrate_song_window(
        connection,
        listener,
        window,
        &interner,
        Some(HeardOrder::Plays),
        0usize.saturating_sub(strictly_before),
        limit,
    )?;

    if !filter.dated_only() {
        for (_, item) in &mut rows {
            item.heard.lifetime_plays = Some(item.heard.plays);
            item.heard.lifetime_first_played_date = item.heard.first_played_date.clone();
            item.heard.lifetime_last_played_date = item.heard.last_played_date.clone();
        }
    } else {
        let mut bound_rids: FastHashSet<i64> = FastHashSet::default();
        let mut unbound_keys: FastHashSet<(String, String)> = FastHashSet::default();
        for (rid, item) in &rows {
            if let Some(cid) = rid {
                bound_rids.insert(*cid);
            } else if let HistorySubject::Song {
                artist_key: Some(ak),
                title_key: Some(tk),
                ..
            } = &item.subject
            {
                unbound_keys.insert((ak.clone(), tk.clone()));
            }
        }
        let (bound_lt, unbound_lt) = load_song_lifetime_stats(
            connection,
            listener,
            &bound_rids,
            &unbound_keys,
            filter.from,
            filter.to,
            filter.today,
        )?;
        for (rid, item) in &mut rows {
            let stats = if let Some(cid) = rid {
                bound_lt.get(cid)
            } else if let HistorySubject::Song {
                artist_key: Some(ak),
                title_key: Some(tk),
                ..
            } = &item.subject
            {
                unbound_lt.get(&(ak.clone(), tk.clone()))
            } else {
                None
            };
            if let Some(lt) = stats {
                lt.apply_to_heard(&mut item.heard);
            }
        }
    }

    Ok(rows.into_iter().map(|(_, item)| item).collect())
}

fn read_search(
    connection: &Connection,
    listener: Id,
    params: &HistorySearchParams,
    today: Today,
) -> Result<HistorySearchResults, Error> {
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
    let when = parse_when(scope.and_then(|s| s.when.as_ref()))?;

    let library_revision = revision(connection)?;
    let query = SearchQuery::parse(&params.query);
    if query.is_empty() {
        return Ok(HistorySearchResults {
            artists: Vec::new(),
            albums: Vec::new(),
            songs: Vec::new(),
            library_revision,
        });
    }

    let listener = crate::history_pages::listener_key(connection, listener)?;
    let filter = CountedFilter {
        from,
        to,
        when,
        today,
    };
    let limit = limit as usize;

    let heard_artists = load_heard_artists(connection)?;
    let artists = search_artists(connection, listener, &heard_artists, &query, filter, limit)?;
    let albums = search_albums(connection, listener, &heard_artists, &query, filter, limit)?;
    let songs = search_songs(connection, listener, heard_artists, &query, filter, limit)?;

    Ok(HistorySearchResults {
        artists,
        albums,
        songs,
        library_revision,
    })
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
        self.read_snapshot(move |connection| read_search(connection, listener, &params, today))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fast_path_matches_album_key_for_tricky_inputs() {
        let texts = [
            "",
            "   ",
            "!!!",
            "Moss Arcade",
            "The Pines",
            "AC/DC",
            "R.E.M.",
            "Don't Stop",
            "Simon & Garfunkel",
            "Rock & Roll",
            "Night Drives +",
            "Café & Tea",
            "Björk",
            "X",
            "20/20 Vision",
            "Re-Recorded (2024)",
            "A$AP",
        ];
        let prefixes = [
            "a", "ac", "and", "bjo", "caf", "dc", "don", "dont", "gar", "m", "mos", "nig", "pin",
            "r", "re", "rem", "the", "x", "20", "!!!",
        ];
        for text in texts {
            let norm = album_key(text);
            for prefix in prefixes {
                let expected = !norm.is_empty() && norm.split(' ').any(|w| w.starts_with(prefix));
                let actual = text_has_word_prefix(text, prefix);
                assert_eq!(
                    actual, expected,
                    "mismatch for text={text:?} prefix={prefix:?} norm={norm:?}"
                );
            }
        }
    }
}
