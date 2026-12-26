//! Who and what each play was of, when there are no files for it: the
//! rows the History lists are read from, `heard_artist` and `heard_album`,
//! and each play's links to them. A play bound to a song is linked to the
//! library's artists and record; any other to its names, and a name is
//! found to be the library's apart from the play, whenever the catalog
//! changes. See "History by artist and album" in docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::hash::Hash;

pub(crate) type FastHashMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;
pub(crate) type FastHashSet<K> = HashSet<K, foldhash::fast::FixedState>;

/// Dense direct-indexed lookup table for positive SQLite row IDs (`0..len`),
/// falling back to a [`FastHashMap`] when IDs are sparse or negative.
pub(crate) enum IdMap<V> {
    Dense(Vec<V>),
    Sparse(FastHashMap<i64, V>),
}

impl<V: Copy + PartialEq> IdMap<V> {
    pub(crate) fn from_pairs(pairs: impl IntoIterator<Item = (i64, V)>, empty: V) -> Self {
        let items: Vec<(i64, V)> = pairs.into_iter().collect();
        let max_id = items.iter().map(|&(id, _)| id).max().unwrap_or(-1);
        let min_id = items.iter().map(|&(id, _)| id).min().unwrap_or(0);
        if min_id >= 0
            && max_id >= 0
            && let Ok(cap) = usize::try_from(max_id + 1)
            && cap <= items.len().saturating_mul(4).max(1_024)
            && cap <= 4_000_000
        {
            let mut vec = vec![empty; cap];
            for (id, val) in items {
                if let Some(slot) = vec.get_mut(id as usize) {
                    *slot = val;
                }
            }
            Self::Dense(vec)
        } else {
            let mut map = FastHashMap::with_capacity_and_hasher(items.len(), Default::default());
            for (id, val) in items {
                map.insert(id, val);
            }
            Self::Sparse(map)
        }
    }

    #[inline]
    pub(crate) fn get(&self, id: i64, empty: V) -> Option<V> {
        match self {
            Self::Dense(vec) => usize::try_from(id)
                .ok()
                .and_then(|idx| vec.get(idx).copied())
                .filter(|&v| v != empty),
            Self::Sparse(map) => map.get(&id).copied(),
        }
    }

    /// Heap bytes occupied by this lookup map.
    #[cfg(feature = "test-helpers")]
    pub(crate) fn memory_bytes(&self) -> usize {
        match self {
            Self::Dense(vec) => vec.capacity() * std::mem::size_of::<V>(),
            Self::Sparse(map) => {
                map.capacity() * (std::mem::size_of::<i64>() + std::mem::size_of::<V>() + 1)
            }
        }
    }
}

use ritornel_contract::{
    ArtistId, CAME_BACK_GAP_YEARS, DEFAULT_HEARD, DominantColor, GONE_QUIET_YEARS, Heard,
    HeardAlbum, HeardAlbums, HeardArtist, HeardArtists, HeardFilter, HeardListParams, HeardOrder,
    HeardSong, HeardSongs, HistorySubject, ImageId, MAX_HEARD, MAX_SERIES_DAYS, MAX_SERIES_LIMIT,
    MAX_SONG_ALBUMS, MAX_SONGS, MAX_SPAN_DAY_HOUR_DAYS, ONLY_THEN_MIN_PLAYS, PeriodPlays,
    ReleaseGroupId, SongAlbum, SpanGranularity, SubjectSummary, TimeOfWeek, TrackId,
};
use ritornel_domain::history::{PlayDisposition, WhenFilter, classify_play};
use ritornel_domain::normalize::{album_key, artist_key, artist_spelling, title_key};
use ritornel_store::{HistoryInputs, HistorySnapshotToken};
use rusqlite::{Connection, OptionalExtension};

use crate::answer::shorten;
use crate::history_pages::ZONES_APART_MS;
use crate::{Error, Id, Today};

const REACHED_RELEASE_SQL: &str = "EXISTS (
  SELECT 1 FROM track y
  JOIN placement asg ON asg.track_id = y.id
  JOIN source_item si ON si.id = asg.source_item_id
  WHERE y.release_id = r.id
    AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = y.id)
    AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
)";

/// The names an import's record gives its play.
#[derive(serde::Deserialize)]
struct Spelled {
    artist: String,
    album: Option<String>,
}

/// The queued track an unbound capture's record names.
#[derive(serde::Deserialize)]
pub(crate) struct QueuedCapture {
    #[serde(default, rename = "trackId")]
    pub(crate) track_id: Option<TrackId>,
}

/// Resolves a queued track UUID to its canonical `(track_id, recording_id)`,
/// following `entity_successor` redirects.
pub(crate) fn resolve_queued_track(
    connection: &Connection,
    track_id: TrackId,
) -> Result<Option<(i64, i64)>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT cta.id AS track_id,
                    coalesce(sr.successor_id, cta.recording_id) AS rec_id
             FROM track ta
             LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
             JOIN track cta ON cta.id = coalesce(sta.successor_id, ta.id)
             LEFT JOIN entity_successor sr ON sr.entity_id = cta.recording_id
             WHERE ta.public_uuid = ?1",
        )?
        .query_row([track_id.as_bytes()], |row| {
            Ok((row.get("track_id")?, row.get("rec_id")?))
        })
        .optional()?)
}

/// Borrowed JSON string wrapper so `Option<BorrowedStr<'a>>` borrows directly
/// from the JSON slice whenever no escape decoding is needed.
#[derive(serde::Deserialize)]
struct BorrowedStr<'a>(#[serde(borrow)] std::borrow::Cow<'a, str>);

/// What an unbound import's record gives for song title.
#[derive(serde::Deserialize)]
struct UnboundNamed<'a> {
    #[serde(borrow)]
    title: Option<BorrowedStr<'a>>,
}

/// Zero-copy extractor for the 3rd element (`title`) of a `scrobble_subject`
/// `provider_key` tuple (`[artist, album, title]`).
#[derive(serde::Deserialize)]
struct SubjectTitle<'a>(
    serde::de::IgnoredAny,
    serde::de::IgnoredAny,
    #[serde(borrow)] std::borrow::Cow<'a, str>,
);

/// Extracts the 3rd element (`title`) of a `scrobble_subject` `provider_key`
/// JSON array (`[artist, album, title]`).
pub(crate) fn scrobble_subject_title(raw: &str) -> Option<std::borrow::Cow<'_, str>> {
    serde_json::from_str::<SubjectTitle<'_>>(raw)
        .ok()
        .map(|SubjectTitle(_, _, t)| t)
}

/// Extracts and normalizes the song title from a `scrobble_subject`
/// `source_item.provider_key` JSON array (`[artist, album, title]`).
pub(crate) fn scrobble_subject_title_key(provider_key: &str) -> Option<String> {
    let title = scrobble_subject_title(provider_key)?;
    let key = title_key(&title);
    (!key.is_empty()).then_some(key)
}

/// Interns a non-empty normalized song `title_key` into `(title_keys, key_to_id)`,
/// returning [`NO_TITLE_KEY`] on overflow.
pub(crate) fn intern_title_key(
    title_keys: &mut Vec<String>,
    key_to_id: &mut FastHashMap<String, u32>,
    tkey: String,
) -> u32 {
    if let Some(&id) = key_to_id.get(&tkey) {
        return id;
    }
    let Ok(id) = u32::try_from(title_keys.len()) else {
        return NO_TITLE_KEY;
    };
    title_keys.push(tkey.clone());
    key_to_id.insert(tkey, id);
    id
}

/// Loads live `scrobble_subject` items across all sources, interning their
/// normalized title keys and returning an [`IdMap`] from `source_item.id` to
/// `title_key_id`.
pub(crate) fn load_scrobble_subject_keys(
    connection: &Connection,
    title_keys: &mut Vec<String>,
    key_to_id: &mut FastHashMap<String, u32>,
) -> Result<IdMap<u32>, Error> {
    let mut sources_stmt = connection.prepare_cached("SELECT id AS sid FROM source")?;
    let c_sid = sources_stmt.column_index("sid")?;
    let sources: Vec<i64> = sources_stmt
        .query_map([], |row| row.get(c_sid))?
        .collect::<Result<_, _>>()?;
    let mut pairs: Vec<(i64, u32)> = Vec::new();
    let mut stmt = connection.prepare_cached(SCROBBLE_SUBJECTS_SQL)?;
    let c_item = stmt.column_index("item_id")?;
    let c_pkey = stmt.column_index("pkey")?;
    for sid in sources {
        let mut rows = stmt.query([sid])?;
        while let Some(row) = rows.next()? {
            let item_id: i64 = row.get(c_item)?;
            let Ok(raw) = row.get_ref(c_pkey)?.as_str() else {
                continue;
            };
            let Some(title) = scrobble_subject_title(raw) else {
                continue;
            };
            let tkey = title_key(&title);
            if tkey.is_empty() {
                continue;
            }
            let kid = intern_title_key(title_keys, key_to_id, tkey);
            if kid != NO_TITLE_KEY {
                pairs.push((item_id, kid));
            }
        }
    }
    Ok(IdMap::from_pairs(pairs, NO_TITLE_KEY))
}

/// What a play's links are worked out from.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ToLink {
    /// The play, and whose it is.
    pub event: i64,
    pub listener: i64,
    /// Its recording and appearance, when it is bound.
    pub recording: Option<i64>,
    pub appearance: Option<i64>,
    /// Its primary observation, whose names it has.
    pub primary: i64,
    /// Whether it counts and is not excluded.
    pub counted: bool,
    /// Its local date, YYYYMMDD, and its instant in UTC.
    pub local_date: Option<i64>,
    pub at_ms: Option<i64>,
}

/// The library's artists a name can be, as canonical, by their name's key:
/// those the Artists list files, those a bound play's song credits, and
/// those credited on a record a play was heard from. So every artist the
/// lists give as the library's is found again by their key, files or not.
pub(crate) fn library_artists(connection: &Connection) -> Result<HashMap<String, Vec<i64>>, Error> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT a.id, a.display_name FROM artist a
         WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = a.id)
           AND a.display_name IS NOT NULL
           AND (a.id IN (
                  SELECT coalesce(sca.successor_id, acn.artist_id) FROM release r
                  JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                  LEFT JOIN entity_successor sca ON sca.entity_id = acn.artist_id
                  WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
                    AND {REACHED_RELEASE_SQL})
                OR a.id IN (
                  SELECT coalesce(sx.successor_id, h.artist_id) FROM heard_artist h
                  LEFT JOIN entity_successor sx ON sx.entity_id = h.artist_id
                  WHERE h.artist_id IS NOT NULL)
                OR a.id IN (
                  SELECT coalesce(sca.successor_id, acn.artist_id) FROM heard_album h
                  JOIN release r ON r.release_group_id = h.release_group_id
                  JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                  LEFT JOIN entity_successor sca ON sca.entity_id = acn.artist_id
                  WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)))"
    ))?;
    let mut by_key: HashMap<String, Vec<i64>> = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        by_key
            .entry(artist_key(&name))
            .or_default()
            .push(row.get(0)?);
    }
    Ok(by_key)
}

/// The one of these, when there is exactly one.
pub(crate) fn only(found: Option<&Vec<i64>>) -> Option<i64> {
    match found.map(Vec::as_slice) {
        Some([one]) => Some(*one),
        _ => None,
    }
}

/// An artist's records with files or that a play was heard from, as each
/// version's title's key and the record.
pub(crate) fn records_of(
    connection: &Connection,
    artist: i64,
) -> Result<Vec<(String, i64)>, Error> {
    let mut statement = connection.prepare_cached(&format!(
        "SELECT DISTINCT r.release_group_id, r.display_title FROM release r
         JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
         LEFT JOIN entity_successor sca ON sca.entity_id = acn.artist_id
         WHERE coalesce(sca.successor_id, acn.artist_id) = ?1
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
           AND r.display_title IS NOT NULL
           AND ({REACHED_RELEASE_SQL} OR r.release_group_id IN (
                  SELECT release_group_id FROM heard_album WHERE release_group_id IS NOT NULL))"
    ))?;
    let records = statement
        .query_map([artist], |row| {
            Ok((album_key(&row.get::<_, String>(1)?), row.get(0)?))
        })?
        .collect::<Result<_, _>>()?;
    Ok(records)
}

/// The record whose title has this key, when exactly one has it.
pub(crate) fn record_named(records: Option<&Vec<(String, i64)>>, key: &str) -> Option<i64> {
    let matched: BTreeSet<i64> = records
        .into_iter()
        .flatten()
        .filter(|(title, _)| title == key)
        .map(|(_, group)| *group)
        .collect();
    match matched.len() {
        1 => matched.first().copied(),
        _ => None,
    }
}

/// What the catalog says names are: the library's artists by key, and each
/// artist's records, read once and kept for every name found.
struct Catalog<'c> {
    connection: &'c Connection,
    library: Option<HashMap<String, Vec<i64>>>,
    records: HashMap<i64, Vec<(String, i64)>>,
}

impl<'c> Catalog<'c> {
    fn new(connection: &'c Connection) -> Self {
        Self {
            connection,
            library: None,
            records: HashMap::new(),
        }
    }

    /// The library's artist an artist's name with this key is.
    fn artist(&mut self, key: &str) -> Result<Option<i64>, Error> {
        if self.library.is_none() {
            self.library = Some(library_artists(self.connection)?);
        }
        Ok(self
            .library
            .as_ref()
            .and_then(|library| only(library.get(key))))
    }

    /// The record of the artist's an album's name with this key is.
    fn record(&mut self, artist: i64, key: &str) -> Result<Option<i64>, Error> {
        if !self.records.contains_key(&artist) {
            self.records
                .insert(artist, records_of(self.connection, artist)?);
        }
        Ok(record_named(self.records.get(&artist), key))
    }
}

/// An artist's name row: its row, its key, and the library's artist it is.
type NameRow = (i64, String, Option<i64>);

/// An album's name row: its row, its artist's name row, its key, and the
/// library's record it is.
type AlbumNameRow = (i64, i64, String, Option<i64>);

/// Finds again what these names are, or every name, by what the catalog
/// holds now, and writes what moved. A name the library's artist has, and
/// an album's name that one of their records has, is theirs. Of names
/// touched, only those and the albums under them are read.
fn find_names(
    connection: &Connection,
    rev: i64,
    catalog: &mut Catalog<'_>,
    only_these: Option<(&BTreeSet<i64>, &BTreeSet<i64>)>,
) -> Result<(), Error> {
    const ARTIST: &str = "SELECT id, name_key, library_artist_id FROM heard_artist
                          WHERE name_key IS NOT NULL";
    const ALBUM: &str = "SELECT id, heard_artist_id, name_key, library_group_id FROM heard_album
                         WHERE name_key IS NOT NULL";
    let artist_row = |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?));
    let album_row =
        |row: &rusqlite::Row<'_>| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?));
    // Every name, or those touched and the albums under them, each looked
    // up by its row.
    let (artists, albums): (Vec<NameRow>, Vec<AlbumNameRow>) = match only_these {
        None => (
            connection
                .prepare_cached(ARTIST)?
                .query_map([], artist_row)?
                .collect::<Result<_, _>>()?,
            connection
                .prepare_cached(ALBUM)?
                .query_map([], album_row)?
                .collect::<Result<_, _>>()?,
        ),
        Some((artists, albums)) => {
            let mut artist = connection.prepare_cached(&format!("{ARTIST} AND id = ?1"))?;
            let mut album = connection.prepare_cached(&format!("{ALBUM} AND id = ?1"))?;
            let mut under =
                connection.prepare_cached(&format!("{ALBUM} AND heard_artist_id = ?1"))?;
            let mut found_albums = BTreeMap::new();
            let mut found_artists = Vec::new();
            for id in artists {
                found_artists.extend(artist.query_row([id], artist_row).optional()?);
                for row in under.query_map([id], album_row)? {
                    let row: (i64, i64, String, Option<i64>) = row?;
                    found_albums.insert(row.0, row);
                }
            }
            for id in albums {
                if let Some(row) = album.query_row([id], album_row).optional()? {
                    found_albums.insert(row.0, row);
                }
            }
            (found_artists, found_albums.into_values().collect())
        }
    };
    for (row, key, was) in artists {
        let is = catalog.artist(&key)?;
        if is != was {
            connection
                .prepare_cached(
                    "UPDATE heard_artist SET library_artist_id = ?2, rev = ?3 WHERE id = ?1",
                )?
                .execute((row, is, rev))?;
        }
    }
    for (row, parent, key, was) in albums {
        // The artist's name it is under, as the library's artist it is now.
        let artist: Option<i64> = connection
            .prepare_cached("SELECT library_artist_id FROM heard_artist WHERE id = ?1")?
            .query_row([parent], |row| row.get(0))
            .optional()?
            .flatten();
        let is = match artist {
            Some(artist) => catalog.record(artist, &key)?,
            None => None,
        };
        if is != was {
            connection
                .prepare_cached(
                    "UPDATE heard_album SET library_group_id = ?2, rev = ?3 WHERE id = ?1",
                )?
                .execute((row, is, rev))?;
        }
    }
    Ok(())
}

/// Links plays to what they were heard as, and tidies the rows it touched
/// when it is done.
pub(crate) struct Linker<'c> {
    connection: &'c Connection,
    rev: i64,
    catalog: Catalog<'c>,
    /// Each credit's artists, as canonical, in order.
    credits: HashMap<i64, Vec<i64>>,
    /// Each appearance's credit and record.
    appearances: HashMap<i64, (Option<i64>, Option<i64>)>,
    /// Each recording's credit.
    recordings: HashMap<i64, Option<i64>>,
    /// The rows made or found, by the library's artist or record, or by
    /// key.
    artist_rows: HashMap<i64, i64>,
    name_rows: HashMap<String, i64>,
    record_rows: HashMap<i64, i64>,
    album_rows: HashMap<(i64, String), i64>,
    artists_touched: BTreeSet<i64>,
    albums_touched: BTreeSet<i64>,
    /// What may have moved of what names are, and the names it moved.
    moved: Moved,
    names: Vec<String>,
    /// Whether anything may have moved, so that every name is found again.
    library_moved: bool,
}

/// What may move what a name is, besides the links of its own plays: the
/// library's artists and records whose row was made or went, and what a
/// change to the catalog says moved, the credits and the releases.
#[derive(Debug, Default, PartialEq, serde::Serialize)]
struct Moved {
    artists: BTreeSet<i64>,
    groups: BTreeSet<i64>,
    credits: Vec<i64>,
    releases: Vec<i64>,
}

/// The names of the library's artists, as canonical, that `?1`, a [`Moved`],
/// names: its artists, and those credited by its credits, on its releases
/// or on a release of its groups.
pub(crate) const NAMES_OF: &str = "SELECT DISTINCT a.display_name FROM artist a
    WHERE a.display_name IS NOT NULL AND a.id IN (
      SELECT coalesce(s.successor_id, m.id) FROM (
        SELECT value AS id FROM json_each(?1, '$.artists')
        UNION SELECT artist_id FROM artist_credit_name WHERE artist_credit_id IN (
          SELECT value FROM json_each(?1, '$.credits')
          UNION SELECT display_artist_credit_id FROM release
          WHERE id IN (SELECT value FROM json_each(?1, '$.releases'))
             OR release_group_id IN (SELECT value FROM json_each(?1, '$.groups')))) m
      LEFT JOIN entity_successor s ON s.entity_id = m.id)";

impl<'c> Linker<'c> {
    pub(crate) fn new(connection: &'c Connection, rev: i64) -> Self {
        Self {
            connection,
            rev,
            catalog: Catalog::new(connection),
            credits: HashMap::new(),
            appearances: HashMap::new(),
            recordings: HashMap::new(),
            artist_rows: HashMap::new(),
            name_rows: HashMap::new(),
            record_rows: HashMap::new(),
            album_rows: HashMap::new(),
            artists_touched: BTreeSet::new(),
            albums_touched: BTreeSet::new(),
            moved: Moved::default(),
            names: Vec::new(),
            library_moved: false,
        }
    }

    /// The artists a credit names, as canonical, in order.
    fn credited(&mut self, credit: i64) -> Result<Vec<i64>, Error> {
        if let Some(artists) = self.credits.get(&credit) {
            return Ok(artists.clone());
        }
        let artists: Vec<i64> = self
            .connection
            .prepare_cached(
                "SELECT coalesce(sca.successor_id, acn.artist_id) FROM artist_credit_name acn
                 LEFT JOIN entity_successor sca ON sca.entity_id = acn.artist_id
                 WHERE acn.artist_credit_id = ?1
                 GROUP BY coalesce(sca.successor_id, acn.artist_id) ORDER BY min(acn.position)",
            )?
            .query_map([credit], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        self.credits.insert(credit, artists.clone());
        Ok(artists)
    }

    /// The credit ID of a bound play's song: the appearance's credit when set,
    /// falling back to the recording's credit.
    fn credit_id_of(
        &mut self,
        recording: i64,
        appearance: Option<i64>,
    ) -> Result<Option<i64>, Error> {
        let credit = match appearance.map(|appearance| self.appearance(appearance)) {
            Some(found) => found?.0,
            None => None,
        };
        match credit {
            Some(credit) => Ok(Some(credit)),
            None => self.recording_credit(recording),
        }
    }

    /// Display text of an `artist_credit`, used only when a credit has no
    /// `artist_credit_name` rows.
    fn credit_display_text(&self, credit: i64) -> Result<Option<String>, Error> {
        Ok(self
            .connection
            .prepare_cached("SELECT display_text FROM artist_credit WHERE id = ?1")?
            .query_row([credit], |row| row.get("display_text"))
            .optional()?
            .flatten())
    }

    /// Resolves `credit` to `heard_artist` row(s): canonical library artists
    /// from `artist_credit_name`, or a name row from `display_text` when the
    /// credit has no artist links.
    fn link_credit(&mut self, credit: i64) -> Result<Vec<(i64, Option<String>)>, Error> {
        let mut out = Vec::new();
        for artist in self.credited(credit)? {
            out.push((self.artist_row(artist)?, None));
        }
        if out.is_empty()
            && let Some(text) = self.credit_display_text(credit)?
        {
            let key = artist_key(&text);
            let spelling = artist_spelling(&text);
            if !key.is_empty() {
                out.push((self.name_row(&key, &spelling)?, Some(spelling)));
            }
        }
        Ok(out)
    }

    /// The expected artist links of a play's song in credit order: canonical
    /// library artists from `artist_credit_name`, or a single `Named`
    /// `(key, spelling)` from `display_text` when the credit has no artist links.
    fn expected_artists_of(
        &mut self,
        recording: i64,
        appearance: Option<i64>,
    ) -> Result<Vec<LinkedArtist>, Error> {
        let Some(credit) = self.credit_id_of(recording, appearance)? else {
            return Ok(Vec::new());
        };
        let artists = self.credited(credit)?;
        if !artists.is_empty() {
            return Ok(artists.into_iter().map(LinkedArtist::Library).collect());
        }
        if let Some(text) = self.credit_display_text(credit)? {
            let key = artist_key(&text);
            if !key.is_empty() {
                return Ok(vec![LinkedArtist::Named(key, artist_spelling(&text))]);
            }
        }
        Ok(Vec::new())
    }

    /// An appearance's credit and the record it is on.
    fn appearance(&mut self, appearance: i64) -> Result<(Option<i64>, Option<i64>), Error> {
        if let Some(found) = self.appearances.get(&appearance) {
            return Ok(*found);
        }
        let found = self
            .connection
            .prepare_cached(
                "SELECT ta.display_artist_credit_id, rc.release_group_id FROM track ta
                 LEFT JOIN entity_successor sr ON sr.entity_id = ta.release_id
                 LEFT JOIN release rc ON rc.id = coalesce(sr.successor_id, ta.release_id)
                 WHERE ta.id = ?1",
            )?
            .query_row([appearance], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
            .unwrap_or((None, None));
        self.appearances.insert(appearance, found);
        Ok(found)
    }

    /// A recording's credit.
    fn recording_credit(&mut self, recording: i64) -> Result<Option<i64>, Error> {
        if let Some(credit) = self.recordings.get(&recording) {
            return Ok(*credit);
        }
        let credit: Option<i64> = self
            .connection
            .prepare_cached("SELECT display_artist_credit_id FROM recording WHERE id = ?1")?
            .query_row([recording], |row| row.get(0))
            .optional()?
            .flatten();
        self.recordings.insert(recording, credit);
        Ok(credit)
    }

    /// The row `select` finds `by` these, or else the one `insert` makes of
    /// `values`, and whether it was made.
    fn row(
        &self,
        select: &str,
        by: impl rusqlite::Params,
        insert: &str,
        values: impl rusqlite::Params,
    ) -> Result<(i64, bool), Error> {
        let found: Option<i64> = self
            .connection
            .prepare_cached(select)?
            .query_row(by, |row| row.get(0))
            .optional()?;
        match found {
            Some(id) => Ok((id, false)),
            None => {
                self.connection.prepare_cached(insert)?.execute(values)?;
                Ok((self.connection.last_insert_rowid(), true))
            }
        }
    }

    fn artist_row(&mut self, artist: i64) -> Result<i64, Error> {
        let id = match self.artist_rows.get(&artist) {
            Some(id) => *id,
            None => {
                let (id, made) = self.row(
                    "SELECT id FROM heard_artist WHERE artist_id = ?1",
                    [artist],
                    "INSERT INTO heard_artist (artist_id, rev) VALUES (?1, ?2)",
                    (artist, self.rev),
                )?;
                self.moved.artists.extend(made.then_some(artist));
                self.artist_rows.insert(artist, id);
                id
            }
        };
        self.artists_touched.insert(id);
        Ok(id)
    }

    fn name_row(&mut self, key: &str, spelling: &str) -> Result<i64, Error> {
        let id = match self.name_rows.get(key) {
            Some(id) => *id,
            None => {
                let (id, _) = self.row(
                    "SELECT id FROM heard_artist WHERE name_key = ?1",
                    [key],
                    "INSERT INTO heard_artist (name_key, name, rev) VALUES (?1, ?2, ?3)",
                    (key, spelling, self.rev),
                )?;
                self.name_rows.insert(key.to_owned(), id);
                id
            }
        };
        self.artists_touched.insert(id);
        Ok(id)
    }

    fn record_row(&mut self, group: i64) -> Result<i64, Error> {
        let id = match self.record_rows.get(&group) {
            Some(id) => *id,
            None => {
                let (id, made) = self.row(
                    "SELECT id FROM heard_album WHERE release_group_id = ?1",
                    [group],
                    "INSERT INTO heard_album (release_group_id, rev) VALUES (?1, ?2)",
                    (group, self.rev),
                )?;
                self.moved.groups.extend(made.then_some(group));
                self.record_rows.insert(group, id);
                id
            }
        };
        self.albums_touched.insert(id);
        Ok(id)
    }

    fn album_row(&mut self, artist: i64, key: &str, spelling: &str) -> Result<i64, Error> {
        let id = match self.album_rows.get(&(artist, key.to_owned())) {
            Some(id) => *id,
            None => {
                let (id, _) = self.row(
                    "SELECT id FROM heard_album WHERE heard_artist_id = ?1 AND name_key = ?2",
                    (artist, key),
                    "INSERT INTO heard_album (heard_artist_id, name_key, name, rev)
                     VALUES (?1, ?2, ?3, ?4)",
                    (artist, key, spelling, self.rev),
                )?;
                self.album_rows.insert((artist, key.to_owned()), id);
                id
            }
        };
        self.albums_touched.insert(id);
        Ok(id)
    }

    /// Links one play to the artists and the album it was heard as.
    pub(crate) fn link(&mut self, play: &ToLink) -> Result<(), Error> {
        let mut artists: Vec<(i64, Option<String>)> = Vec::new();
        let mut album: Option<(i64, Option<String>)> = None;
        if let Some(recording) = play.recording {
            if let Some(credit) = self.credit_id_of(recording, play.appearance)? {
                artists = self.link_credit(credit)?;
            }
            if let Some(appearance) = play.appearance
                && let Some(group) = self.appearance(appearance)?.1
            {
                album = Some((self.record_row(group)?, None));
            }
        }

        // What it was not bound to, it has by its queued track (for an unbound
        // capture) or by its names (for an import).
        if artists.is_empty() || album.is_none() {
            let obs: Option<(String, String)> = self
                .connection
                .prepare_cached(
                    "SELECT kind, record FROM history_observation
                     WHERE id = ?1 AND kind IN ('capture', 'scrobble_import', 'stream_import')",
                )?
                .query_row([play.primary], |row| {
                    Ok((row.get("kind")?, row.get("record")?))
                })
                .optional()?;
            match obs
                .as_ref()
                .map(|(kind, rec)| (kind.as_str(), rec.as_str()))
            {
                Some(("capture", raw)) if play.recording.is_none() && play.counted => {
                    let QueuedCapture { track_id } = serde_json::from_str(raw)?;
                    if let Some(track_id) = track_id
                        && let Some((track_id, rec_id)) =
                            resolve_queued_track(self.connection, track_id)?
                    {
                        if artists.is_empty()
                            && let Some(credit) = self.credit_id_of(rec_id, Some(track_id))?
                        {
                            artists = self.link_credit(credit)?;
                        }
                        if album.is_none()
                            && let Some(group) = self.appearance(track_id)?.1
                        {
                            album = Some((self.record_row(group)?, None));
                        }
                    }
                }
                Some(("scrobble_import" | "stream_import", raw)) => {
                    let Spelled {
                        artist: artist_name,
                        album: album_name,
                    } = serde_json::from_str(raw)?;
                    let key = artist_key(&artist_name);
                    let artist_name = artist_spelling(&artist_name);
                    let album_name = album_name
                        .filter(|_| album.is_none())
                        .map(|name| (album_key(&name), name))
                        .filter(|(key, _)| !key.is_empty());
                    if !key.is_empty() && (artists.is_empty() || album_name.is_some()) {
                        let named = self.name_row(&key, &artist_name)?;
                        if let Some((album_key, album_name)) = album_name {
                            album = Some((
                                self.album_row(named, &album_key, &album_name)?,
                                Some(album_name),
                            ));
                        }
                        if artists.is_empty() {
                            artists.push((named, Some(artist_name)));
                        }
                    }
                }
                _ => {}
            }
        }

        for (row, spelling) in artists {
            self.connection
                .prepare_cached(
                    "INSERT OR IGNORE INTO play_event_artist
                       (heard_artist_id, play_event_id, listener_id, counted, local_date_ymd,
                        event_at_ms, spelling, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?
                .execute((
                    row,
                    play.event,
                    play.listener,
                    play.counted,
                    play.local_date,
                    play.at_ms,
                    spelling,
                    self.rev,
                ))?;
        }
        if let Some((row, spelling)) = album {
            self.connection
                .prepare_cached(
                    "UPDATE play_event
                     SET heard_album_id = ?1, album_spelling = ?2
                     WHERE id = ?3",
                )?
                .execute((row, spelling, play.event))?;
        }
        Ok(())
    }

    /// Drops the links of these plays, before the plays are dropped.
    pub(crate) fn unlink(&mut self, plays: &BTreeSet<i64>) -> Result<(), Error> {
        for play in plays {
            let artists: Vec<i64> = self
                .connection
                .prepare_cached(
                    "DELETE FROM play_event_artist WHERE play_event_id = ?1
                     RETURNING heard_artist_id",
                )?
                .query_map([play], |row| row.get(0))?
                .collect::<Result<_, _>>()?;
            self.artists_touched.extend(artists);
            let album: Option<i64> = self
                .connection
                .prepare_cached("SELECT heard_album_id FROM play_event WHERE id = ?1")?
                .query_row([play], |row| row.get(0))?;
            if let Some(album) = album {
                self.connection
                    .prepare_cached(
                        "UPDATE play_event SET heard_album_id = NULL, album_spelling = NULL
                         WHERE id = ?1",
                    )?
                    .execute([play])?;
                self.albums_touched.insert(album);
            }
        }
        Ok(())
    }

    /// Tidies the rows it touched: a row nothing links to any more goes; a
    /// name is spelled as its counted plays spell it most, or its others
    /// when none counts; and a name made is found to be the library's or
    /// not, as is every name with the key of an artist a row of the
    /// library's that came or went may make a name.
    pub(crate) fn finish(mut self) -> Result<bool, Error> {
        let mut names_changed = false;
        let mut parents = Vec::new();
        for album in &self.albums_touched {
            // An album's name that goes leaves its artist's name to be
            // tidied too, which may have held only it.
            let gone: Option<(Option<i64>, Option<i64>)> = self
                .connection
                .prepare_cached(
                    "DELETE FROM heard_album WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM play_event WHERE heard_album_id = ?1)
                     RETURNING heard_artist_id, release_group_id",
                )?
                .query_row([album], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if let Some((parent, group)) = gone {
                names_changed = true;
                self.moved.groups.extend(group);
                parents.extend(parent);
            } else if self.is_name("heard_album", *album)? {
                let updated = self
                    .connection
                    .prepare_cached(
                        "UPDATE heard_album SET name = spelled.spelling, rev = ?2
                         FROM (SELECT album_spelling AS spelling FROM play_event
                               WHERE heard_album_id = ?1 AND album_spelling IS NOT NULL
                               GROUP BY album_spelling
                               ORDER BY sum(CASE WHEN counts = 1 AND excluded = 0
                                            THEN 1 ELSE 0 END) DESC,
                                        count(*) DESC, album_spelling
                               LIMIT 1) spelled
                         WHERE id = ?1 AND name IS NOT spelled.spelling",
                    )?
                    .execute((album, self.rev))?;
                names_changed |= updated > 0;
            }
        }
        self.artists_touched.extend(parents);
        for artist in &self.artists_touched {
            let gone: Option<Option<i64>> = self
                .connection
                .prepare_cached(
                    "DELETE FROM heard_artist WHERE id = ?1
                       AND NOT EXISTS (SELECT 1 FROM play_event_artist WHERE heard_artist_id = ?1)
                       AND NOT EXISTS (SELECT 1 FROM heard_album WHERE heard_artist_id = ?1)
                     RETURNING artist_id",
                )?
                .query_row([artist], |row| row.get(0))
                .optional()?;
            if let Some(library) = gone {
                names_changed = true;
                self.moved.artists.extend(library);
            } else if self.is_name("heard_artist", *artist)? {
                let updated = self
                    .connection
                    .prepare_cached(
                        "UPDATE heard_artist SET name = spelled.spelling, rev = ?2
                         FROM (SELECT spelling FROM play_event_artist
                               WHERE heard_artist_id = ?1 AND spelling IS NOT NULL
                               GROUP BY spelling
                               ORDER BY sum(counted) DESC, count(*) DESC, spelling
                               LIMIT 1) spelled
                         WHERE id = ?1 AND name IS NOT spelled.spelling",
                    )?
                    .execute((artist, self.rev))?;
                names_changed |= updated > 0;
            }
        }
        if self.library_moved {
            let before = self.connection.total_changes();
            find_names(self.connection, self.rev, &mut self.catalog, None)?;
            return Ok(names_changed || self.connection.total_changes() > before);
        }
        // A name with the key of an artist that may now be the library's,
        // or no longer, is found again, with the albums under it.
        if self.moved != Moved::default() {
            let moved = serde_json::to_string(&self.moved)?;
            let mut statement = self.connection.prepare_cached(NAMES_OF)?;
            for name in statement.query_map([moved], |row| row.get(0))? {
                self.names.push(name?);
            }
        }
        let mut named = self
            .connection
            .prepare_cached("SELECT id FROM heard_artist WHERE name_key = ?1")?;
        let mut artists = self.artists_touched;
        for name in &self.names {
            let row = named.query_row([artist_key(name)], |row| row.get::<_, i64>(0));
            artists.extend(row.optional()?);
        }
        let these = Some((&artists, &self.albums_touched));
        let before = self.connection.total_changes();
        find_names(self.connection, self.rev, &mut self.catalog, these)?;
        Ok(names_changed || self.connection.total_changes() > before)
    }

    /// Whether a row of `table` is a name's, which is spelled, rather than
    /// the library's, which is not.
    fn is_name(&self, table: &str, id: i64) -> Result<bool, Error> {
        Ok(self
            .connection
            .prepare_cached(&format!(
                "SELECT name_key IS NOT NULL FROM {table} WHERE id = ?1"
            ))?
            .query_row([id], |row| row.get(0))
            .optional()?
            .unwrap_or(false))
    }
}

/// Drops every link and row, before every play is derived again.
pub(crate) fn clear(connection: &Connection) -> Result<(), Error> {
    connection.execute_batch(
        "UPDATE play_event SET heard_album_id = NULL, album_spelling = NULL
         WHERE heard_album_id IS NOT NULL OR album_spelling IS NOT NULL;
         DELETE FROM play_event_artist;
         DELETE FROM heard_album; DELETE FROM heard_artist;",
    )?;
    Ok(())
}

/// The plays of a file placed on one of the entities `?1` names, read
/// through redirects: a recording, an appearance, or a release one of its
/// appearances is on.
const PLAYS_OF: &str = "AND pe.id IN (
    WITH e(id) AS (SELECT value FROM json_each(?1)
                   UNION SELECT entity_id FROM entity_successor
                   WHERE successor_id IN (SELECT value FROM json_each(?1))),
         t(id) AS (SELECT id FROM e UNION SELECT id FROM track WHERE release_id IN e),
         hit(id) AS (SELECT id FROM t
                     UNION SELECT entity_id FROM entity_successor WHERE successor_id IN t)
    SELECT x.play_event_id FROM placement a
    JOIN history_observation y ON y.source_item_id = a.source_item_id
    JOIN play_event_observation x ON x.observation_id = y.id
    WHERE a.recording_id IN hit OR a.track_id IN hit)";

/// What a change to the catalog moves of what plays were heard as, in its
/// write: a bound play whose song's credit or record is no longer what it
/// is linked to is linked again, counted unbound captures are checked via
/// `play_event_counted` (`recording_id IS NULL`) against their queued track's
/// current credit and record, and names are found again. With `inputs`, bound
/// plays are scoped to the entities they name and only the names with the keys
/// of the artists they touch are re-matched; without, every play and name is
/// checked. A play whose binding moved is derived again before this, and
/// linked with it; un-excluding a play re-derives and relinks it too.
pub(crate) fn catalog_changed(
    connection: &Connection,
    rev: i64,
    inputs: Option<&HistoryInputs>,
) -> Result<bool, Error> {
    let before = connection.total_changes();
    let mut linker = Linker::new(connection, rev);
    // Each bound play, or those of the entities that changed.
    let bound = match inputs {
        None => bound_plays(connection, None)?,
        Some(inputs) if inputs.entities.is_empty() => Vec::new(),
        Some(inputs) => {
            // A play a correction that stands binds is found by no file's
            // placement.
            let corrected = crate::history_store::has_active_recording_overrides(connection)?;
            let entities = serde_json::to_string(&inputs.entities)?;
            bound_plays(connection, (!corrected).then_some(entities.as_str()))?
        }
    };
    let mut stale = BTreeSet::new();
    let mut moved = Vec::new();
    for (play, artists, record) in bound {
        let Some(recording) = play.recording else {
            continue;
        };
        let linked = parse_linked_artists(artists.as_deref());
        let mut credited = linker.expected_artists_of(recording, play.appearance)?;
        if credited.is_empty() && !linked.is_empty() {
            credited = import_fallback_artists(connection, play.primary)?;
        }
        let heard_from = match play.appearance {
            Some(appearance) => linker.appearance(appearance)?.1,
            None => None,
        };
        if linked != credited || record != heard_from {
            stale.insert(play.event);
            moved.push(play);
        }
    }
    // Counted unbound captures also link via their queued track; keep them in
    // sync with catalog credit, release-group, and successor changes without
    // scanning bound captures.
    if inputs.is_none_or(|i| !i.entities.is_empty()) {
        for (play, artists, record, raw) in unbound_capture_plays(connection)? {
            let QueuedCapture { track_id } = serde_json::from_str(&raw)?;
            let (credited, heard_from) = match track_id
                .map(|tid| resolve_queued_track(connection, tid))
                .transpose()?
                .flatten()
            {
                Some((track_id, rec_id)) => (
                    linker.expected_artists_of(rec_id, Some(track_id))?,
                    linker.appearance(track_id)?.1,
                ),
                None => (Vec::new(), None),
            };
            let linked = parse_linked_artists(artists.as_deref());
            if linked != credited || record != heard_from {
                stale.insert(play.event);
                moved.push(play);
            }
        }
    }
    linker.unlink(&stale)?;
    for play in &moved {
        linker.link(play)?;
    }
    // The names with the key of an artist renamed, or credited on a release
    // whose title, credit, record or reach changed, now or before, are found
    // again, and the albums under them; without inputs, every name.
    match inputs {
        Some(inputs) => {
            linker.moved.credits.clone_from(&inputs.credits);
            linker.moved.releases.clone_from(&inputs.entities);
            linker.names.clone_from(&inputs.names);
        }
        None => linker.library_moved = true,
    }
    let _ = linker.finish()?;
    Ok(connection.total_changes() > before)
}

/// An artist linked to a play in `play_event_artist`, either canonical by
/// `artist_id` or display-text/import-only by `(name_key, artist_spelling)`.
#[derive(Debug, PartialEq, Eq)]
enum LinkedArtist {
    Library(i64),
    Named(String, String),
}

/// For a bound import whose song credit yielded no artists, mirrors
/// [`Linker::link`]'s fallback to the import's spelled artist so
/// `catalog_changed` does not churn on settled fallback links.
fn import_fallback_artists(
    connection: &Connection,
    observation_id: i64,
) -> Result<Vec<LinkedArtist>, Error> {
    let raw: Option<String> = connection
        .prepare_cached(
            "SELECT record FROM history_observation
             WHERE id = ?1 AND kind IN ('scrobble_import', 'stream_import')",
        )?
        .query_row([observation_id], |row| row.get("record"))
        .optional()?;
    let Some(raw) = raw else {
        return Ok(Vec::new());
    };
    let Spelled { artist, .. } = serde_json::from_str(&raw)?;
    let key = artist_key(&artist);
    if key.is_empty() {
        return Ok(Vec::new());
    }
    Ok(vec![LinkedArtist::Named(key, artist_spelling(&artist))])
}

/// Parses `\x1f`-separated `"link_id\x1e('a'<artist_id>|'n'<key>\x1d<spelling>)"`
/// rows and returns linked artists ordered by `play_event_artist.id` without a
/// SQL temp B-tree.
fn parse_linked_artists(artists: Option<&str>) -> Vec<LinkedArtist> {
    let mut pairs: Vec<(i64, LinkedArtist)> = artists
        .into_iter()
        .flat_map(|s| s.split('\x1f'))
        .filter_map(|pair| {
            let (link_id, rest) = pair.split_once('\x1e')?;
            let link_id = link_id.parse().ok()?;
            let linked = if let Some(id) = rest.strip_prefix('a') {
                LinkedArtist::Library(id.parse().ok()?)
            } else {
                let (key, spelling) = rest.strip_prefix('n')?.split_once('\x1d')?;
                LinkedArtist::Named(key.to_owned(), spelling.to_owned())
            };
            Some((link_id, linked))
        })
        .collect();
    pairs.sort_unstable_by_key(|(link_id, _)| *link_id);
    pairs.into_iter().map(|(_, linked)| linked).collect()
}

/// A bound play, with the artists it is linked to (in credit order) and record.
type BoundPlay = (ToLink, Option<String>, Option<i64>);

/// An unbound capture play with its stored artist links, album link, and raw JSON record.
type UnboundCapturePlay = (ToLink, Option<String>, Option<i64>, String);

/// Indexed lookup of counted unbound capture plays for listener `?1` in
/// `catalog_changed`, seeking `play_event_counted` on `recording_id IS NULL`
/// so bound captures are skipped completely.
pub(crate) const UNBOUND_CAPTURE_PLAYS_SQL: &str = "
SELECT pe.id, pe.listener_id, pe.recording_id, pe.track_id, peo.observation_id,
       pe.counts = 1 AND pe.excluded = 0, pe.local_date_ymd, pe.event_at_ms,
       (SELECT group_concat(
            pa.id || char(30)
            || coalesce(
                'a' || h.artist_id,
                'n' || coalesce(h.name_key, '') || char(29) || coalesce(pa.spelling, '')
            ),
            char(31)
        ) FROM play_event_artist pa
        JOIN heard_artist h ON h.id = pa.heard_artist_id
        WHERE pa.play_event_id = pe.id),
       (SELECT h.release_group_id FROM heard_album h WHERE h.id = pe.heard_album_id),
       o.record
FROM play_event pe INDEXED BY play_event_counted
CROSS JOIN play_event_observation peo
  ON peo.play_event_id = pe.id AND peo.role = 'primary'
CROSS JOIN history_observation o
  ON o.id = peo.observation_id AND o.kind = 'capture'
WHERE pe.listener_id = ?1 AND pe.recording_id IS NULL
  AND pe.counts = 1 AND pe.excluded = 0";

fn unbound_capture_plays(connection: &Connection) -> Result<Vec<UnboundCapturePlay>, Error> {
    let listeners: Vec<i64> = connection
        .prepare_cached("SELECT id FROM listener")?
        .query_map([], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    let mut statement = connection.prepare_cached(UNBOUND_CAPTURE_PLAYS_SQL)?;
    let mut out = Vec::new();
    for listener in listeners {
        let rows = statement.query_map([listener], |row| {
            Ok((
                ToLink {
                    event: row.get(0)?,
                    listener: row.get(1)?,
                    recording: row.get(2)?,
                    appearance: row.get(3)?,
                    primary: row.get(4)?,
                    counted: row.get(5)?,
                    local_date: row.get(6)?,
                    at_ms: row.get(7)?,
                },
                row.get(8)?,
                row.get(9)?,
                row.get(10)?,
            ))
        })?;
        for row in rows {
            out.push(row?);
        }
    }
    Ok(out)
}

/// Each bound play, or those `only` keeps of [`PLAYS_OF`].
fn bound_plays(connection: &Connection, only: Option<&str>) -> Result<Vec<BoundPlay>, Error> {
    let mut statement = connection.prepare_cached(&bound_plays_sql(only.is_some()))?;
    let bound = statement
        .query_map(rusqlite::params_from_iter(only), |row| {
            Ok((
                ToLink {
                    event: row.get(0)?,
                    listener: row.get(1)?,
                    recording: row.get(2)?,
                    appearance: row.get(3)?,
                    primary: row.get(4)?,
                    counted: row.get(5)?,
                    local_date: row.get(6)?,
                    at_ms: row.get(7)?,
                },
                row.get(8)?,
                row.get(9)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    Ok(bound)
}

/// What [`bound_plays`] asks, of the plays of the entities `?1` alone when
/// `scoped`.
pub(crate) fn bound_plays_sql(scoped: bool) -> String {
    format!(
        "SELECT pe.id, pe.listener_id, pe.recording_id, pe.track_id, peo.observation_id,
                pe.counts = 1 AND pe.excluded = 0, pe.local_date_ymd, pe.event_at_ms,
                (SELECT group_concat(
                     pa.id || char(30)
                     || coalesce(
                         'a' || h.artist_id,
                         'n' || coalesce(h.name_key, '')
                             || char(29) || coalesce(pa.spelling, '')
                     ),
                     char(31)
                 ) FROM play_event_artist pa
                 JOIN heard_artist h ON h.id = pa.heard_artist_id
                 WHERE pa.play_event_id = pe.id),
                (SELECT h.release_group_id FROM heard_album h WHERE h.id = pe.heard_album_id)
         FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
         WHERE pe.recording_id IS NOT NULL {}",
        if scoped { PLAYS_OF } else { "" }
    )
}

/// Makes every row the History lists from what its links say, as a rebuild
/// leaves them: a row nothing links to goes, a name is spelled as its plays
/// spell it most, as [`Linker::finish`] does for the rows it touched, and
/// every name is found again by what the catalog holds now.
pub(crate) fn mend(connection: &Connection, rev: i64) -> Result<(), Error> {
    // Albums first, whose going may leave their artist's name unlinked.
    connection.execute_batch(
        "DELETE FROM heard_album
         WHERE NOT EXISTS (SELECT 1 FROM play_event WHERE heard_album_id = heard_album.id);
         DELETE FROM heard_artist
         WHERE NOT EXISTS (SELECT 1 FROM play_event_artist WHERE heard_artist_id = heard_artist.id)
           AND NOT EXISTS (SELECT 1 FROM heard_album WHERE heard_artist_id = heard_artist.id);",
    )?;
    connection
        .prepare_cached(
            "UPDATE heard_artist SET name = spelled.spelling, rev = ?1
             FROM (SELECT heard_artist_id AS id, spelling,
                          row_number() OVER (
                            PARTITION BY heard_artist_id
                            ORDER BY sum(counted) DESC, count(*) DESC, spelling) AS place
                   FROM play_event_artist WHERE spelling IS NOT NULL
                   GROUP BY heard_artist_id, spelling) spelled
             WHERE spelled.id = heard_artist.id AND spelled.place = 1
               AND heard_artist.name_key IS NOT NULL
               AND heard_artist.name IS NOT spelled.spelling",
        )?
        .execute([rev])?;
    connection
        .prepare_cached(
            "UPDATE heard_album SET name = spelled.spelling, rev = ?1
             FROM (SELECT heard_album_id AS id, album_spelling AS spelling,
                          row_number() OVER (
                            PARTITION BY heard_album_id
                            ORDER BY sum(CASE WHEN counts = 1 AND excluded = 0
                                         THEN 1 ELSE 0 END) DESC,
                                     count(*) DESC, album_spelling) AS place
                   FROM play_event
                   WHERE heard_album_id IS NOT NULL AND album_spelling IS NOT NULL
                   GROUP BY heard_album_id, album_spelling) spelled
             WHERE spelled.id = heard_album.id AND spelled.place = 1
               AND heard_album.name_key IS NOT NULL
               AND heard_album.name IS NOT spelled.spelling",
        )?
        .execute([rev])?;
    find_names(connection, rev, &mut Catalog::new(connection), None)
}

/// Finds every name again by what the catalog holds now: after a file is
/// retired, which can leave an artist or a record of the library without
/// one, in the write that retires it, which moves what history reads.
pub fn find_names_again(connection: &Connection, rev: i64) -> Result<bool, Error> {
    connection
        .prepare_cached("UPDATE library_meta SET history_input_revision = ?1 WHERE id = 1")?
        .execute([rev])?;
    let before = connection.total_changes();
    find_names(connection, rev, &mut Catalog::new(connection), None)?;
    Ok(connection.total_changes() > before)
}

macro_rules! counted_plays_sql {
    ($from:literal, $where_clause:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
            "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
            "pe.utc_offset_minutes AS utc_offset_minutes, ",
            "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id, ",
            "pe.source_item_id AS source_item_id ",
            $from,
            " WHERE ",
            $where_clause
        )
    };
}

/// Covering-index scan of all counted artist links for one listener, ordered
/// by `(heard_artist_id, local_date_ymd)` directly from `play_event_artist_listed`.
pub(crate) const ARTIST_TALLIES_ALL: &str = concat!(
    "SELECT heard_artist_id AS key_id, local_date_ymd AS local_date, event_at_ms AS at_ms ",
    "FROM play_event_artist WHERE listener_id = ?1 AND counted = 1 ",
    "ORDER BY heard_artist_id, local_date_ymd"
);

/// Covering-index scan of all counted album links for one listener, ordered
/// by `(heard_album_id, local_date_ymd)` directly from `play_event_album_listed`.
pub(crate) const ALBUM_TALLIES_ALL: &str = concat!(
    "SELECT heard_album_id AS key_id, local_date_ymd AS local_date, event_at_ms AS at_ms ",
    "FROM play_event WHERE listener_id = ?1 AND counts = 1 AND excluded = 0 ",
    "AND heard_album_id IS NOT NULL ",
    "ORDER BY heard_album_id, local_date_ymd"
);

/// Counted, dated plays of one listener inside an inclusive `YYYYMMDD` range,
/// seeking `counted_date (listener_id, local_date_ymd)`.
pub(crate) const DATED_PLAYS_RANGE: &str = counted_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 \
     AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd >= ?2 AND pe.local_date_ymd <= ?3"
);

/// Batched predecessor lookup for a set of canonical entity IDs, using
/// `entity_successor_successor`.
pub(crate) const ARTIST_PREDECESSORS_BATCH: &str = concat!(
    "SELECT entity_id AS eid, successor_id AS sid ",
    "FROM entity_successor ",
    "WHERE successor_id IN (SELECT value FROM json_each(?1))"
);

/// Batched library artist display-name lookup by primary key.
pub(crate) const ARTIST_NAMES_BY_IDS_BATCH: &str = concat!(
    "SELECT id AS aid, display_name AS name ",
    "FROM artist ",
    "WHERE id IN (SELECT value FROM json_each(?1))"
);

/// Batched `heard_artist` lookup by library `artist_id`, seeking the unique
/// index `sqlite_autoindex_heard_artist_1`.
pub(crate) const HEARD_ARTISTS_BY_IDS_BATCH: &str = concat!(
    "SELECT h.id AS hid, coalesce(sa.successor_id, h.artist_id) AS cid ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = h.artist_id ",
    "WHERE h.artist_id IN (SELECT value FROM json_each(?1))"
);

/// Batched `heard_artist` lookup by normalized `name_key`, seeking the unique
/// partial index `heard_artist_name`.
pub(crate) const HEARD_ARTISTS_BY_KEYS_BATCH: &str = concat!(
    "SELECT h.id AS hid, h.name_key AS nkey, ",
    "coalesce(sa.successor_id, h.library_artist_id) AS cid ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = h.library_artist_id ",
    "WHERE h.name_key IN (SELECT value FROM json_each(?1))"
);

/// Single-key `heard_artist` lookup by normalized `name_key`, seeking
/// `heard_artist_name`.
pub(crate) const HEARD_ARTIST_BY_NAME_KEY: &str = concat!(
    "SELECT h.id AS hid, coalesce(sa.successor_id, h.library_artist_id) AS cid ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = h.library_artist_id ",
    "WHERE h.name_key = ?1"
);

/// Library-linked `heard_artist` rows (`artist_id > 0`), seeking
/// `sqlite_autoindex_heard_artist_1` without scanning unbound artist rows.
pub(crate) const HEARD_LIBRARY_ARTISTS: &str = concat!(
    "SELECT h.id AS hid, ca.id AS cid, ca.display_name AS cname ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = h.artist_id ",
    "LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, h.artist_id) ",
    "WHERE h.artist_id > 0"
);

/// Point lookup of one `heard_artist` row's canonical artist key by primary
/// key (`INTEGER PRIMARY KEY`).
pub(crate) const HEARD_ARTIST_KEY_BY_ID: &str = concat!(
    "SELECT h.name_key AS nkey, ca.display_name AS cname ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = coalesce(h.artist_id, h.library_artist_id) ",
    "LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, h.artist_id, h.library_artist_id) ",
    "WHERE h.id = ?1"
);

/// Merged predecessor recording IDs for a canonical recording, covering-index
/// seek on `entity_successor_successor`.
pub(crate) const RECORDING_PREDECESSORS: &str = concat!(
    "SELECT entity_id AS eid ",
    "FROM entity_successor ",
    "WHERE successor_id = ?1 AND kind = 'recording'"
);

/// Page-scoped artwork and primary-artist lookup for library release groups
/// returned by `history.albums`, `history.span`, and `SongAlbum.artistSubject`.
pub(crate) const ALBUM_PAGE_ART_AND_ARTIST: &str = concat!(
    "SELECT rg.id AS gid, rg.public_uuid AS guuid, shown.display_title AS title, ",
    "first.id AS first_cid, first.public_uuid AS first_uuid, ",
    "first.display_name AS first_artist, credit.display_text AS credit_text, ",
    "img.public_uuid AS img_uuid, img.dominant_color AS img_color ",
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
    "LEFT JOIN artwork_display ad ",
    "  ON ad.subject_kind = 'album_cover' AND ad.entity_id = shown.id ",
    "LEFT JOIN image img ON img.id = CASE WHEN ad.override_own = 1 THEN ad.image_id ",
    "  ELSE coalesce(shown.display_image_id, ad.image_id) END ",
    "WHERE rg.id IN (SELECT value FROM json_each(?1))"
);

/// Keyed lookup of bound `heard_album` rows for a batch of canonical library
/// `release_group.id`s via `heard_album`'s unique `release_group_id` index.
pub(crate) const HEARD_ALBUMS_BY_GROUPS: &str = concat!(
    "SELECT id AS hid, release_group_id AS gid ",
    "FROM heard_album ",
    "WHERE release_group_id IN (SELECT value FROM json_each(?1))"
);

/// Keyed lookup of an unlinked `heard_album` row by `(artist_key, album_key)`,
/// seeking `heard_artist_name` then `heard_album_name`.
pub(crate) const HEARD_ALBUM_BY_KEYS: &str = concat!(
    "SELECT h.id AS hid ",
    "FROM heard_artist ha ",
    "JOIN heard_album h ON h.heard_artist_id = ha.id ",
    "WHERE ha.name_key = ?1 AND h.name_key = ?2 ",
    "AND h.release_group_id IS NULL AND h.library_group_id IS NULL"
);

/// Keyed check of live `recording.id`s for a small set (`<= 256` IDs), seeking
/// `recording`'s primary key.
pub(crate) const LIVE_RECORDINGS_BY_IDS: &str =
    "SELECT id FROM recording WHERE id IN (SELECT value FROM json_each(?1))";

/// Deliberate primary-key scan of `recording` when validating > 256 canonical
/// recording IDs at once (faster than thousands of B-tree seeks).
pub(crate) const LIVE_RECORDINGS_ALL: &str = "SELECT id FROM recording";

/// Indexed lookup of `[not_before_ms, not_after_ms]` windows on undated
/// (`event_at_ms IS NULL`) counted artist plays via `play_event_recent`.
pub(crate) const UNDATED_ARTIST_BOUNDS: &str = concat!(
    "SELECT pa.heard_artist_id AS key_id, pe.not_before_ms AS nb, pe.not_after_ms AS na ",
    "FROM play_event pe INDEXED BY play_event_recent ",
    "JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Indexed lookup of `[not_before_ms, not_after_ms]` windows on undated
/// (`event_at_ms IS NULL`) counted album plays via `play_event_recent`.
pub(crate) const UNDATED_ALBUM_BOUNDS: &str = concat!(
    "SELECT pe.heard_album_id AS key_id, pe.not_before_ms AS nb, pe.not_after_ms AS na ",
    "FROM play_event pe INDEXED BY play_event_recent ",
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0 AND pe.heard_album_id IS NOT NULL"
);

/// Indexed lookup of `[not_before_ms, not_after_ms]` windows on undated
/// (`event_at_ms IS NULL`) counted song plays via `play_event_recent`.
pub(crate) const UNDATED_SONG_BOUNDS: &str = concat!(
    "SELECT pe.id AS pe_id, pe.recording_id AS recording_id, ",
    "pe.source_item_id AS source_item_id, ",
    "pe.not_before_ms AS nb, pe.not_after_ms AS na, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM play_event pe INDEXED BY play_event_recent ",
    "LEFT JOIN play_event_artist pa ON pe.recording_id IS NULL AND pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.event_at_ms IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Keyed lookup of the `heard_album` row named `(heard_artist_id, name_key)`
/// via `heard_album_name`, only when it is linked to the canonical release
/// group `?3`: a namesake that is not has no plays on that record.
pub(crate) const HEARD_ALBUM_BY_ARTIST_AND_KEY: &str = concat!(
    "SELECT h.id AS hid ",
    "FROM heard_album h ",
    "LEFT JOIN entity_successor sg ",
    "  ON sg.entity_id = coalesce(h.release_group_id, h.library_group_id) ",
    "WHERE h.heard_artist_id = ?1 AND h.name_key = ?2 ",
    "AND coalesce(sg.successor_id, h.release_group_id, h.library_group_id) = ?3"
);

/// Keyed fallback lookup of a bound recording's earliest listed library album
/// and cover when it has no album-linked plays, seeking `track_recording`.
pub(crate) const RECORDING_FALLBACK_ALBUM_BY_ID: &str = concat!(
    "SELECT r.sort_year AS sort_year, r.id AS rel_id, ",
    "crg.public_uuid AS guuid, coalesce(shown.display_title, r.display_title) AS title, ",
    "img.public_uuid AS img_uuid, img.dominant_color AS color ",
    "FROM track t ",
    "JOIN release r ON r.id = t.release_id AND likely(r.listed = 1) ",
    "JOIN release_group rg ON rg.id = r.release_group_id ",
    "LEFT JOIN entity_successor sg ON sg.entity_id = rg.id ",
    "LEFT JOIN release_group crg ON crg.id = coalesce(sg.successor_id, rg.id) ",
    "LEFT JOIN release shown ON shown.id = coalesce(crg.display_release_id, r.id) ",
    "LEFT JOIN artwork_display ad ",
    "  ON ad.subject_kind = 'album_cover' AND ad.entity_id = shown.id ",
    "LEFT JOIN artwork_display rad ",
    "  ON rad.subject_kind = 'album_cover' AND rad.entity_id = r.id ",
    "LEFT JOIN image img ON img.id = CASE WHEN ad.override_own = 1 THEN ad.image_id ",
    "  ELSE coalesce(shown.display_image_id, ",
    "    CASE WHEN rad.override_own = 1 THEN rad.image_id ELSE r.display_image_id END, ",
    "    ad.image_id, rad.image_id) END ",
    "WHERE t.recording_id = ?1"
);

/// Checks whether `listener` has at least one counted play of `heard_album_id`
/// crediting `heard_artist_id`, seeking `play_event_album_listed` and
/// `sqlite_autoindex_play_event_artist_1`.
pub(crate) const ALBUM_ARTIST_HAS_PLAY: &str = concat!(
    "SELECT 1 ",
    "FROM play_event pe INDEXED BY play_event_album_listed ",
    "JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.heard_album_id = ?2 AND pa.heard_artist_id = ?3 ",
    "LIMIT 1"
);

/// Every counted play of one listener (dated and undated), seeking
/// `play_event_counted`.
pub(crate) const COUNTED_PLAYS_ALL: &str = counted_plays_sql!(
    "FROM play_event pe INDEXED BY play_event_counted",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
);

/// Bound counted plays of one listener (dated and undated), seeking
/// `play_event_counted` without joining observations or artist links.
pub(crate) const SONGS_BOUND_ALL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.recording_id IS NOT NULL"
);

/// Variant of [`SONGS_BOUND_ALL`] that also reads `pe.local_hour` for
/// `history.span(by: "hour", top: { kind: "songs" })`.
pub(crate) const SONGS_BOUND_ALL_HOUR: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.recording_id IS NOT NULL"
);

/// Unbound counted plays of one listener (dated and undated), reading
/// `play_event` via `play_event_counted` and `play_event_artist` via its
/// covering index without touching `play_event_observation` or
/// `history_observation`. Rows for the same `pe.id` arrive consecutively so
/// multi-artist plays resolve minimum `pa.id` in Rust.
pub(crate) const SONGS_UNBOUND_ALL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.recording_id IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Variant of [`SONGS_UNBOUND_ALL`] that also reads `pe.local_hour` for
/// `history.span(by: "hour", top: { kind: "songs" })`.
pub(crate) const SONGS_UNBOUND_ALL_HOUR: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.utc_offset_minutes AS utc_offset_minutes, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.recording_id IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Variant of [`SONGS_BOUND_ALL`] that also reads `pe.local_dow` and
/// `pe.local_hour` when `scope.timeOfWeek` or hourly series are requested on the
/// two-pass song path.
pub(crate) const SONGS_BOUND_ALL_WHEN: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
    "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.recording_id IS NOT NULL"
);

/// Variant of [`SONGS_UNBOUND_ALL`] that also reads `pe.local_dow` and
/// `pe.local_hour` when `scope.timeOfWeek` or hourly series are requested on the
/// two-pass song path.
pub(crate) const SONGS_UNBOUND_ALL_WHEN: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "pa.id AS pa_id, pa.heard_artist_id AS heard_artist_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "LEFT JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.recording_id IS NULL ",
    "AND pe.counts = 1 AND pe.excluded = 0"
);

/// Covering-index scan of live `scrobble_subject` source items for one source,
/// whose `provider_key` holds the exact `[artist, album, title]` tuple.
pub(crate) const SCROBBLE_SUBJECTS_SQL: &str = concat!(
    "SELECT id AS item_id, provider_key AS pkey ",
    "FROM source_item ",
    "WHERE source_id = ?1 AND item_kind = 'scrobble_subject' AND retired_at_ms IS NULL"
);

/// Batched primary-observation lookup for unbound plays that are not
/// `scrobble_subject` items (Spotify streams, unbound captures, or itemless
/// plays).
pub(crate) const SONGS_OBS_BY_PLAY: &str = concat!(
    "SELECT peo.play_event_id AS pe_id, o.kind AS obs_kind, o.record AS obs_record ",
    "FROM play_event_observation peo ",
    "CROSS JOIN history_observation o ON o.id = peo.observation_id ",
    "WHERE peo.play_event_id IN (SELECT value FROM json_each(?1)) ",
    "AND peo.role = 'primary'"
);

/// Page-only detail lookup for winning bound songs in `history.songs` and
/// `history.neighbors`, seeking `play_event_counted` only for the target
/// recordings.
pub(crate) const SONGS_BOUND_PAGE_DETAIL: &str = concat!(
    "SELECT pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.local_dow AS local_dow, ",
    "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id ",
    "FROM play_event pe INDEXED BY play_event_counted ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.recording_id IN (SELECT value FROM json_each(?2))"
);

/// Page-only detail lookup for winning unbound songs in `history.songs` and
/// `history.neighbors`, seeking `play_event_artist_listed` only for the target
/// artists.
pub(crate) const SONGS_UNBOUND_ARTIST_DETAIL: &str = concat!(
    "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
    "pe.local_hour AS local_hour, pe.local_dow AS local_dow, ",
    "pe.heard_album_id AS heard_album_id, pe.source_item_id AS source_item_id, ",
    "si.item_kind AS item_kind, si.provider_key AS pkey, ",
    "pa2.id AS pa_id, pa2.heard_artist_id AS heard_artist_id ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "LEFT JOIN source_item si ON si.id = pe.source_item_id ",
    "LEFT JOIN play_event_artist pa2 ON pa2.play_event_id = pe.id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 ",
    "AND pe.recording_id IS NULL"
);

/// Covering-index lifetime / non-hour series lookup for a small set of
/// `heard_artist` IDs via `play_event_artist_listed`.
pub(crate) const ARTIST_LIFETIME_BY_IDS: &str = concat!(
    "SELECT pa.heard_artist_id AS key_id, pa.local_date_ymd AS local_date, ",
    "pa.event_at_ms AS at_ms ",
    "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 ",
    "AND pa.heard_artist_id IN (SELECT value FROM json_each(?2))"
);

/// Per-row series lookup for `heard_artist` IDs when `when` or `hour` requires
/// `play_event.local_dow` / `local_hour`, seeking `play_event_artist_listed`.
pub(crate) const ARTIST_SERIES_BY_IDS: &str = concat!(
    "SELECT pa.heard_artist_id AS key_id, pa.local_date_ymd AS local_date, ",
    "pa.event_at_ms AS at_ms, pe.local_dow AS local_dow, pe.local_hour AS local_hour ",
    "FROM play_event_artist pa INDEXED BY play_event_artist_listed ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 1 ",
    "AND pa.heard_artist_id IN (SELECT value FROM json_each(?2))"
);

/// Covering-index lifetime / non-hour series lookup for a small set of
/// `heard_album` IDs via `play_event_album_listed`.
pub(crate) const ALBUM_LIFETIME_BY_IDS: &str = concat!(
    "SELECT pe.heard_album_id AS key_id, pe.local_date_ymd AS local_date, ",
    "pe.event_at_ms AS at_ms ",
    "FROM play_event pe INDEXED BY play_event_album_listed ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.heard_album_id IN (SELECT value FROM json_each(?2))"
);

/// Per-row series lookup for `heard_album` IDs when `when` or `hour` requires
/// `play_event.local_dow` / `local_hour`, seeking `play_event_album_listed`.
pub(crate) const ALBUM_SERIES_BY_IDS: &str = concat!(
    "SELECT pe.heard_album_id AS key_id, pe.local_date_ymd AS local_date, ",
    "pe.event_at_ms AS at_ms, pe.local_dow AS local_dow, pe.local_hour AS local_hour ",
    "FROM play_event pe INDEXED BY play_event_album_listed ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.heard_album_id IN (SELECT value FROM json_each(?2))"
);

/// Batched `source_item.provider_key` lookup by primary key for page-only
/// spelling resolution in all-time `history.songs`.
pub(crate) const SCROBBLE_SUBJECTS_BY_IDS: &str = concat!(
    "SELECT id AS item_id, provider_key AS pkey ",
    "FROM source_item ",
    "WHERE id IN (SELECT value FROM json_each(?1))"
);

/// Shared SQL for filtered `history.songs` queries, joining unbound plays'
/// primary observation and resolving primary artist via SQLite's bare-column
/// `min(pa.id)` guarantee (`(min(pa.id) * 0) + pa.heard_artist_id`) over
/// `sqlite_autoindex_play_event_artist_1` (unlike `ORDER BY pa.id LIMIT 1`,
/// which would sort by artist and require a `TEMP B-TREE`).
macro_rules! songs_plays_sql {
    ($from:literal, $where:literal) => {
        concat!(
            "SELECT pe.id AS pe_id, pe.local_date_ymd AS local_date, pe.event_at_ms AS at_ms, ",
            "pe.local_dow AS local_dow, pe.local_hour AS local_hour, ",
            "pe.utc_offset_minutes AS utc_offset_minutes, ",
            "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id, ",
            "o.kind AS obs_kind, o.record AS obs_record, ",
            "CASE WHEN pe.recording_id IS NULL THEN ",
            "  (SELECT (min(pa2.id) * 0) + pa2.heard_artist_id FROM play_event_artist pa2 ",
            "   WHERE pa2.play_event_id = pe.id) END AS primary_artist ",
            $from,
            " LEFT JOIN play_event_observation peo ",
            "  ON pe.recording_id IS NULL AND peo.play_event_id = pe.id AND peo.role = 'primary' ",
            "LEFT JOIN history_observation o ",
            "  ON pe.recording_id IS NULL AND o.id = peo.observation_id ",
            "WHERE ",
            $where
        )
    };
}

/// Dated counted plays of one listener for `history.songs`, joining unbound
/// plays' primary observation and primary artist in one pass via `counted_date`.
pub(crate) const SONGS_DATED_ALL: &str = songs_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 \
     AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd >= ?2 AND pe.local_date_ymd <= ?3"
);

/// Artist-scoped counted plays for `history.songs` (dated and undated), joining
/// unbound plays' primary observation and primary artist in one pass.
pub(crate) const SONGS_ARTIST_ALL: &str = songs_plays_sql!(
    "FROM play_event_artist pa CROSS JOIN play_event pe ON pe.id = pa.play_event_id",
    "pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2"
);

/// Artist-scoped dated counted plays for `history.songs`, joining unbound plays'
/// primary observation and primary artist in one pass.
pub(crate) const SONGS_ARTIST_DATED: &str = songs_plays_sql!(
    "FROM play_event_artist pa CROSS JOIN play_event pe ON pe.id = pa.play_event_id",
    "pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 \
     AND pa.local_date_ymd >= ?3 AND pa.local_date_ymd <= ?4"
);

/// Album-scoped counted plays for `history.songs` (dated and undated), joining
/// unbound plays' primary observation and primary artist in one pass via
/// `play_event_album_listed`.
pub(crate) const SONGS_ALBUM_ALL: &str = songs_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.heard_album_id = ?2"
);

/// Album-scoped dated counted plays for `history.songs`, joining unbound plays'
/// primary observation and primary artist in one pass via
/// `play_event_album_listed`.
pub(crate) const SONGS_ALBUM_DATED: &str = songs_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.heard_album_id = ?2 \
     AND pe.local_date_ymd >= ?3 AND pe.local_date_ymd <= ?4"
);

/// Counted plays linked to one `heard_artist_id` (dated and undated), seeking
/// `play_event_artist_listed`.
pub(crate) const ARTIST_SCOPED_PLAYS_ALL: &str = counted_plays_sql!(
    "FROM play_event_artist pa CROSS JOIN play_event pe ON pe.id = pa.play_event_id",
    "pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2"
);

/// Counted, dated plays linked to one `heard_artist_id` within an inclusive
/// `YYYYMMDD` range, seeking `play_event_artist_listed`.
pub(crate) const ARTIST_SCOPED_PLAYS_DATED: &str = counted_plays_sql!(
    "FROM play_event_artist pa CROSS JOIN play_event pe ON pe.id = pa.play_event_id",
    "pa.listener_id = ?1 AND pa.counted = 1 AND pa.heard_artist_id = ?2 \
     AND pa.local_date_ymd >= ?3 AND pa.local_date_ymd <= ?4"
);

/// Counted plays linked to one `heard_album_id` (dated and undated), seeking
/// `play_event_album_listed`.
pub(crate) const ALBUM_SCOPED_PLAYS_ALL: &str = counted_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.heard_album_id = ?2"
);

/// Counted, dated plays linked to one `heard_album_id` within an inclusive
/// `YYYYMMDD` range, seeking `play_event_album_listed`.
pub(crate) const ALBUM_SCOPED_PLAYS_DATED: &str = counted_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.heard_album_id = ?2 \
     AND pe.local_date_ymd >= ?3 AND pe.local_date_ymd <= ?4"
);

/// Counted plays of one canonical recording, seeking `play_event_counted`.
pub(crate) const RECORDING_SCOPED_PLAYS: &str = counted_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.recording_id = ?2"
);

/// Counted, dated artist links of one listener inside an inclusive `YYYYMMDD`
/// range, driving from `counted_date` into `play_event_artist`'s covering index.
pub(crate) const DATED_ARTISTS_RANGE: &str = concat!(
    "SELECT pa.heard_artist_id AS key_id, pe.local_date_ymd AS local_date, ",
    "pe.event_at_ms AS at_ms, pe.local_dow AS local_dow, pe.local_hour AS local_hour ",
    "FROM play_event pe CROSS JOIN play_event_artist pa ON pa.play_event_id = pe.id ",
    "WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 ",
    "AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd >= ?2 AND pe.local_date_ymd <= ?3"
);

/// Shelf code for `Shelf::AppearsOn` in `artist_tile_shelf` (matching
/// `ritornel-catalog`'s `discography::APPEARS_ON`): `shelf < 1000` selects an
/// artist's own records.
const ARTIST_SHELF_APPEARS_ON: i64 = 1000;

/// Batched portrait lookup for a page of canonical library `artist.id`s, as
/// `artists.list` has them. One that a listener wants none for has a row without a
/// picture.
pub(crate) const ARTIST_PORTRAITS_BY_IDS: &str = "SELECT a.id AS aid, \
    p.public_uuid AS img_uuid, p.dominant_color AS color \
    FROM artist a \
    LEFT JOIN artwork_display ad \
      ON ad.subject_kind = 'artist_portrait' AND ad.entity_id = a.id \
    LEFT JOIN artist_image ap ON ap.artist_id = a.id AND ap.kind = 'portrait' \
    LEFT JOIN image p ON p.id = CASE WHEN ad.override_own = 1 THEN ad.image_id \
      ELSE coalesce(ap.image_id, ad.image_id) END \
    WHERE a.id IN (SELECT value FROM json_each(?1)) \
      AND (p.id IS NOT NULL OR ad.override_own = 1)";

/// Batched fallback cover lookup for library `artist.id`s without a portrait,
/// matching `artists.list` (earliest listed own record with a cover).
pub(crate) const ARTIST_FALLBACK_COVERS_BY_IDS: &str = "SELECT s.artist_id AS aid, \
    r.id AS rid, r.sort_year AS sort_year, r.plain_title AS title_key, \
    p.public_uuid AS img_uuid, p.dominant_color AS color \
    FROM artist_tile_shelf s \
    JOIN release r ON r.tile_key = s.tile_key AND likely(r.listed = 1) \
    LEFT JOIN artwork_display ad ON ad.subject_kind = 'album_cover' AND ad.entity_id = r.id \
    JOIN image p ON p.id = CASE WHEN ad.override_own = 1 THEN ad.image_id \
      ELSE coalesce(r.display_image_id, ad.image_id) END \
    WHERE s.artist_id IN (SELECT value FROM json_each(?1)) AND s.shelf < 1000";

/// Batched fallback cover lookup for bound recordings whose played albums had
/// no cover, picking the earliest listed release holding each recording.
pub(crate) const RECORDING_FALLBACK_COVERS_BY_IDS: &str = "SELECT t.recording_id AS rid, \
    r.sort_year AS sort_year, r.id AS rel_id, \
    p.public_uuid AS img_uuid, p.dominant_color AS color \
    FROM track t \
    JOIN release r ON r.id = t.release_id AND likely(r.listed = 1) \
    LEFT JOIN artwork_display ad ON ad.subject_kind = 'album_cover' AND ad.entity_id = r.id \
    JOIN image p ON p.id = CASE WHEN ad.override_own = 1 THEN ad.image_id \
      ELSE coalesce(r.display_image_id, ad.image_id) END \
    WHERE t.recording_id IN (SELECT value FROM json_each(?1))";

/// Decodes the stored `image.dominant_color` packed integer (`(hue << 8) | sat`)
/// without decoding any image bytes.
pub(crate) fn decode_dominant_color(raw: Option<i64>) -> Option<DominantColor> {
    let v = raw?;
    let hue = u16::try_from(v >> 8).ok()?;
    let saturation = u8::try_from(v & 255).ok()?;
    Some(DominantColor { hue, saturation })
}

/// Page-scoped artwork resolved for a library artist (portrait or earliest own
/// listed record cover).
pub(crate) struct ArtistImage {
    pub(crate) image_id: ImageId,
    pub(crate) portrait: bool,
    pub(crate) dominant_color: Option<DominantColor>,
}

/// Loads portraits (falling back to earliest own listed record cover) for only
/// the given canonical library `artist.id`s.
pub(crate) fn load_artist_images(
    connection: &Connection,
    artist_ids: &[i64],
) -> Result<HashMap<i64, ArtistImage>, Error> {
    if artist_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut out: HashMap<i64, ArtistImage> = HashMap::with_capacity(artist_ids.len());
    let json = serde_json::to_string(artist_ids)?;
    let mut stmt = connection.prepare_cached(ARTIST_PORTRAITS_BY_IDS)?;
    let mut rows = stmt.query([json])?;
    let mut without = HashSet::new();
    while let Some(row) = rows.next()? {
        let aid: i64 = row.get("aid")?;
        let Some(image) = row.get("img_uuid")? else {
            without.insert(aid);
            continue;
        };
        let image_id: ImageId = Id::from_bytes(image).into();
        let dominant_color = decode_dominant_color(row.get("color")?);
        out.insert(
            aid,
            ArtistImage {
                image_id,
                portrait: true,
                dominant_color,
            },
        );
    }
    let missing: Vec<i64> = artist_ids
        .iter()
        .copied()
        .filter(|id| !out.contains_key(id) && !without.contains(id))
        .collect();
    if !missing.is_empty() {
        debug_assert_eq!(ARTIST_SHELF_APPEARS_ON, 1000);
        let mjson = serde_json::to_string(&missing)?;
        let mut best = HashMap::with_capacity(missing.len());
        let mut stmt = connection.prepare_cached(ARTIST_FALLBACK_COVERS_BY_IDS)?;
        let mut rows = stmt.query([mjson])?;
        while let Some(row) = rows.next()? {
            let aid: i64 = row.get("aid")?;
            let rid: i64 = row.get("rid")?;
            let sort_year = row.get::<_, Option<i64>>("sort_year")?.unwrap_or(i64::MAX);
            let title_key: Option<String> = row.get("title_key")?;
            let image_id: ImageId = Id::from_bytes(row.get("img_uuid")?).into();
            let color = decode_dominant_color(row.get("color")?);
            let replace = match best.get(&aid) {
                None => true,
                Some((by, bt, br, _, _)) => (sort_year, &title_key, rid) < (*by, bt, *br),
            };
            if replace {
                best.insert(aid, (sort_year, title_key, rid, image_id, color));
            }
        }
        for (aid, (_, _, _, image_id, dominant_color)) in best {
            out.insert(
                aid,
                ArtistImage {
                    image_id,
                    portrait: false,
                    dominant_color,
                },
            );
        }
    }
    Ok(out)
}

/// Loads fallback cover art for bound recordings from their earliest listed
/// release with a cover.
pub(crate) fn load_recording_fallback_covers(
    connection: &Connection,
    recording_ids: &[i64],
) -> Result<HashMap<i64, (ImageId, Option<DominantColor>)>, Error> {
    if recording_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json = serde_json::to_string(recording_ids)?;
    let mut best: HashMap<i64, (i64, i64, ImageId, Option<DominantColor>)> =
        HashMap::with_capacity(recording_ids.len());
    let mut stmt = connection.prepare_cached(RECORDING_FALLBACK_COVERS_BY_IDS)?;
    let mut rows = stmt.query([json])?;
    while let Some(row) = rows.next()? {
        let rid: i64 = row.get("rid")?;
        let sort_year = row.get::<_, Option<i64>>("sort_year")?.unwrap_or(i64::MAX);
        let rel_id: i64 = row.get("rel_id")?;
        let image_id: ImageId = Id::from_bytes(row.get("img_uuid")?).into();
        let color = decode_dominant_color(row.get("color")?);
        let replace = match best.get(&rid) {
            None => true,
            Some((by, br, _, _)) => (sort_year, rel_id) < (*by, *br),
        };
        if replace {
            best.insert(rid, (sort_year, rel_id, image_id, color));
        }
    }
    Ok(best
        .into_iter()
        .map(|(rid, (_, _, img, color))| (rid, (img, color)))
        .collect())
}

/// Covering-index lookup of `heard_artist_id`s linked to one play.
pub(crate) const PLAY_ARTISTS_LOOKUP: &str = concat!(
    "SELECT heard_artist_id AS artist_row, id AS link_id ",
    "FROM play_event_artist WHERE play_event_id = ?1"
);

/// Parses a strict `YYYY-MM-DD` calendar date into `YYYYMMDD`.
pub(crate) fn parse_date(text: &str) -> Result<i64, Error> {
    let b = text.as_bytes();
    if b.len() != 10
        || b.get(4) != Some(&b'-')
        || b.get(7) != Some(&b'-')
        || !b
            .iter()
            .enumerate()
            .all(|(i, c)| i == 4 || i == 7 || c.is_ascii_digit())
    {
        return Err(Error::Invalid("a date must be written YYYY-MM-DD"));
    }
    let d: jiff::civil::Date = text
        .parse()
        .map_err(|_| Error::Invalid("that calendar date does not exist"))?;
    if d.year() < 1 {
        return Err(Error::Invalid("a date year must be between 0001 and 9999"));
    }
    Ok(i64::from(d.year()) * 10_000 + i64::from(d.month()) * 100 + i64::from(d.day()))
}

/// Parses optional `fromDate` and `toDate` bounds, rejecting `fromDate > toDate`.
pub(crate) fn parse_date_range(
    from: Option<&str>,
    to: Option<&str>,
) -> Result<(Option<i64>, Option<i64>), Error> {
    let (from, to) = (
        from.map(parse_date).transpose()?,
        to.map(parse_date).transpose()?,
    );
    if let (Some(f), Some(t)) = (from, to)
        && f > t
    {
        return Err(Error::Invalid("fromDate must not be after toDate"));
    }
    Ok((from, to))
}

/// Validates and converts a wire [`TimeOfWeek`] into a domain [`WhenFilter`].
pub(crate) fn parse_when(when: Option<&TimeOfWeek>) -> Result<Option<WhenFilter>, Error> {
    let Some(when) = when else { return Ok(None) };
    let mut weekday_mask = 0_u8;
    if let Some(days) = &when.weekdays {
        if days.is_empty() {
            return Err(Error::Invalid("weekdays must not be empty when given"));
        }
        for day in days {
            weekday_mask |= 1_u8 << day.to_dow();
        }
    }
    let hours = match (when.from_hour, when.to_hour) {
        (Some(f), Some(t)) if f < 24 && t < 24 => Some((f, t)),
        (Some(_), Some(_)) => return Err(Error::Invalid("hours must be between 0 and 23")),
        (Some(_), None) | (None, Some(_)) => {
            return Err(Error::Invalid("give both fromHour and toHour, or neither"));
        }
        (None, None) => None,
    };
    Ok(
        (weekday_mask != 0 || hours.is_some()).then_some(WhenFilter {
            weekday_mask,
            hours,
        }),
    )
}

/// Canonical identity of one `heard_artist` row, shared across `history.stream`,
/// `history.artists`, `history.songs`, and `history.span`.
#[derive(Debug, Clone, Default)]
pub(crate) struct ResolvedHeardArtist {
    /// Canonical library artist row ID, if this row belongs to a library artist.
    pub(crate) canonical_artist: Option<i64>,
    pub(crate) artist_id: Option<ArtistId>,
    pub(crate) key: String,
    pub(crate) name: String,
}

/// Whether an unbound artist key identifies an artist subject in History.
/// Empty keys cannot be addressed by `scope.subject` and are never emitted.
#[inline]
pub(crate) fn is_unbound_artist_identity(key: &str) -> bool {
    !key.is_empty()
}

/// Canonical `HistorySubject` for an unbound artist, or `None` when its key is
/// empty.
#[inline]
pub(crate) fn unbound_artist_subject(key: &str) -> Option<HistorySubject> {
    is_unbound_artist_identity(key).then(|| HistorySubject::artist_key(key.to_owned()))
}

/// Whether an unbound album's or song's `(artist_key, title_key)` pair
/// identifies a subject in History. Plays with an empty artist key or empty
/// title/album key remain in listening totals (`history.stream`,
/// `history.span`, `history.plays`, `history.sessions`, `history.session`),
/// while the entity is omitted as a subject everywhere (`history.albums`,
/// `history.songs`, `history.search`, `history.neighbors`, `history.span` top
/// items and subject-bearing layers, and `PlayedTrack.*Subject`).
#[inline]
pub(crate) fn is_unbound_pair_identity(artist_key: &str, title_key: &str) -> bool {
    !artist_key.is_empty() && !title_key.is_empty()
}

/// Canonical `HistorySubject` for an unbound song, or `None` when either key
/// is empty.
#[inline]
pub(crate) fn unbound_song_subject(artist_key: &str, title_key: &str) -> Option<HistorySubject> {
    is_unbound_pair_identity(artist_key, title_key)
        .then(|| HistorySubject::song_keys(artist_key.to_owned(), title_key.to_owned()))
}

/// Resolves an unbound play's `(artist_slot, artist_row)` only when its
/// `(artist_key, title_key)` satisfies [`is_unbound_pair_identity`].
#[inline]
pub(crate) fn resolve_unbound_song_slot(
    row_to_artist_slot: &IdMap<(u32, bool)>,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    primary_artist: Option<i64>,
    title_key: &str,
) -> Option<(u32, (bool, i64))> {
    let hid = primary_artist?;
    let (slot, is_unbound) = row_to_artist_slot.get(hid, NO_ARTIST_SLOT)?;
    let artist_key = heard_artists.get(&hid).map_or("", |info| info.key.as_str());
    is_unbound_pair_identity(artist_key, title_key).then_some((slot, (is_unbound, hid)))
}

/// Canonical tie-break order for artists across `history.artists`,
/// `history.span(top: { kind: "artists" })`, and `history.search`: normalised
/// artist key ascending, then canonical tie ID ascending (`artist.id` for
/// library artists, `-heard_artist.id` for unbound artists).
#[inline]
pub(crate) fn cmp_artist_tie(
    a_key: &str,
    a_tie: i64,
    b_key: &str,
    b_tie: i64,
) -> std::cmp::Ordering {
    a_key.cmp(b_key).then_with(|| a_tie.cmp(&b_tie))
}

/// Canonical tie-break order for albums and songs across `history.albums`,
/// `history.songs`, `history.neighbors`, `history.span(top: { kind: "albums" |
/// "songs" })`, and `history.search`: normalised title/album key ascending,
/// then normalised artist key ascending, then canonical tie ID ascending
/// (`release_group.id` / `recording.id` for library entities,
/// `-heard_album.id` / `-1` for unbound entities).
#[inline]
pub(crate) fn cmp_titled_tie(
    a_title_key: &str,
    a_artist_key: &str,
    a_tie: i64,
    b_title_key: &str,
    b_artist_key: &str,
    b_tie: i64,
) -> std::cmp::Ordering {
    a_title_key
        .cmp(b_title_key)
        .then_with(|| a_artist_key.cmp(b_artist_key))
        .then_with(|| a_tie.cmp(&b_tie))
}

impl ResolvedHeardArtist {
    /// Canonical History reference (library `artistId` when linked, else `key`).
    pub(crate) fn subject(&self) -> Option<HistorySubject> {
        if let Some(id) = self.artist_id {
            Some(HistorySubject::artist_id(id))
        } else {
            unbound_artist_subject(&self.key)
        }
    }
}

/// Loads every `heard_artist` row mapped to its canonical library artist (if
/// any) or unbound name identity.
pub(crate) fn load_heard_artists(
    connection: &Connection,
) -> Result<HashMap<i64, ResolvedHeardArtist>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT h.id AS hid, ca.id AS cid, ca.public_uuid AS cuuid,
                ca.display_name AS cname, h.name_key AS nkey, h.name AS nname
         FROM heard_artist h
         LEFT JOIN entity_successor sa ON sa.entity_id = coalesce(h.artist_id, h.library_artist_id)
         LEFT JOIN artist ca
           ON ca.id = coalesce(sa.successor_id, h.artist_id, h.library_artist_id)",
    )?;
    let c_hid = statement.column_index("hid")?;
    let c_cid = statement.column_index("cid")?;
    let c_cuuid = statement.column_index("cuuid")?;
    let c_cname = statement.column_index("cname")?;
    let c_nkey = statement.column_index("nkey")?;
    let c_nname = statement.column_index("nname")?;
    let mut out = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let hid: i64 = row.get(c_hid)?;
        let cid: Option<i64> = row.get(c_cid)?;
        let resolved = match cid {
            Some(cid) => {
                let name = row.get::<_, Option<String>>(c_cname)?.unwrap_or_default();
                let key = artist_key(&name);
                ResolvedHeardArtist {
                    canonical_artist: Some(cid),
                    artist_id: Some(Id::from_bytes(row.get(c_cuuid)?).into()),
                    key,
                    name,
                }
            }
            None => {
                let (Some(key), Some(name)) = (
                    row.get::<_, Option<String>>(c_nkey)?,
                    row.get::<_, Option<String>>(c_nname)?,
                ) else {
                    continue;
                };
                if !is_unbound_artist_identity(&key) {
                    continue;
                }
                ResolvedHeardArtist {
                    canonical_artist: None,
                    artist_id: None,
                    key,
                    name,
                }
            }
        };
        out.insert(hid, resolved);
    }
    Ok(out)
}

/// Resolves a library artist UUID to its canonical `artist.id`.
pub(crate) fn canonical_artist_by_uuid(
    connection: &Connection,
    artist: Id,
) -> Result<Option<i64>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT coalesce(s.successor_id, a.id) AS cid FROM artist a
             LEFT JOIN entity_successor s ON s.entity_id = a.id
             WHERE a.public_uuid = ?1",
        )?
        .query_row([artist.as_bytes()], |row| row.get("cid"))
        .optional()?)
}

/// Resolves a library album ref to its canonical `release_group.id`.
pub(crate) fn canonical_group_by_ref(
    connection: &Connection,
    album: ritornel_contract::AlbumRef,
) -> Result<Option<i64>, Error> {
    let (sql, bytes) = match album {
        ritornel_contract::AlbumRef::ReleaseGroup { id } => (
            "SELECT coalesce(s.successor_id, g.id) AS gid FROM release_group g
             LEFT JOIN entity_successor s ON s.entity_id = g.id WHERE g.public_uuid = ?1",
            *id.as_bytes(),
        ),
        ritornel_contract::AlbumRef::Release { id } => (
            "SELECT coalesce(sg.successor_id, c.release_group_id) AS gid FROM release r
             LEFT JOIN entity_successor s ON s.entity_id = r.id
             JOIN release c ON c.id = coalesce(s.successor_id, r.id)
             LEFT JOIN entity_successor sg ON sg.entity_id = c.release_group_id
             WHERE r.public_uuid = ?1",
            *id.as_bytes(),
        ),
    };
    Ok(connection
        .prepare_cached(sql)?
        .query_row([bytes.as_slice()], |row| row.get("gid"))
        .optional()?)
}

/// Streams SQL rows joined to `play_event_artist`, grouping consecutive rows
/// that share the same `pe_id` and resolving the primary `heard_artist_id` as
/// the one with the lowest `pa_id`. `build` runs once per distinct `pe_id`
/// (returning `Ok(None)` skips the play and any remaining artist rows for it);
/// `on_play` receives each built payload paired with its winning primary
/// `heard_artist_id`.
pub(crate) fn for_each_grouped_play<T>(
    mut rows: rusqlite::Rows<'_>,
    c_pe: usize,
    c_pa_id: usize,
    c_ha_id: usize,
    mut build: impl FnMut(&rusqlite::Row<'_>, i64) -> Result<Option<T>, Error>,
    mut on_play: impl FnMut(T, Option<i64>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut pending: Option<(i64, T)> = None;
    let mut best_pa: Option<(i64, i64)> = None;
    let mut skip_pe: Option<i64> = None;
    while let Some(row) = rows.next()? {
        let pe_id: i64 = row.get(c_pe)?;
        if skip_pe == Some(pe_id) {
            continue;
        }
        let pa_pair = match (
            row.get::<_, Option<i64>>(c_pa_id)?,
            row.get::<_, Option<i64>>(c_ha_id)?,
        ) {
            (Some(pid), Some(hid)) => Some((pid, hid)),
            _ => None,
        };
        if pending.as_ref().is_some_and(|(cur_pe, _)| *cur_pe == pe_id) {
            if let Some(pair) = pa_pair
                && best_pa.is_none_or(|best| pair.0 < best.0)
            {
                best_pa = Some(pair);
            }
            continue;
        }
        if let Some((_, done)) = pending.take() {
            on_play(done, best_pa.take().map(|(_, hid)| hid))?;
        }
        if let Some(item) = build(row, pe_id)? {
            skip_pe = None;
            (pending, best_pa) = (Some((pe_id, item)), pa_pair);
        } else {
            skip_pe = Some(pe_id);
        }
    }
    if let Some((_, done)) = pending.take() {
        on_play(done, best_pa.take().map(|(_, hid)| hid))?;
    }
    Ok(())
}

/// Resolves an artist reference (`artistId` or `key`, never both) into all
/// matching `heard_artist.id` rows using indexed lookups rather than scanning
/// `heard_artist`. A `key` subject always names the unlinked `heard_artist`
/// row with that key and never resolves to a namesake library artist.
pub(crate) fn resolve_artist_heard_ids(
    connection: &Connection,
    artist_id: Option<ArtistId>,
    key: Option<&str>,
) -> Result<Option<Vec<i64>>, Error> {
    let cid = match (artist_id, key) {
        (Some(id), None) => canonical_artist_by_uuid(connection, id.into())?,
        (None, Some(key)) => {
            return Ok(connection
                .prepare_cached(HEARD_ARTIST_BY_NAME_KEY)?
                .query_row([key], |row| {
                    Ok((row.get::<_, i64>("hid")?, row.get::<_, Option<i64>>("cid")?))
                })
                .optional()?
                .and_then(|(hid, linked_cid)| linked_cid.is_none().then(|| vec![hid])));
        }
        _ => {
            return Err(Error::Invalid(
                "name the artist by its ID or by its key, and not both",
            ));
        }
    };
    let Some(cid) = cid else { return Ok(None) };
    let mut ids = load_heard_artist_ids_for_canonical(connection, &[cid])?
        .remove(&cid)
        .unwrap_or_default();
    ids.sort_unstable();
    Ok(Some(ids))
}

/// Resolves an album reference (`AlbumRef` or `(artist_key, key)`) into all
/// matching `heard_album.id` rows. A `(artist_key, key)` subject always names
/// the unlinked `heard_album` row with those keys and never resolves to a
/// namesake library release group.
pub(crate) fn resolve_album_heard_ids(
    connection: &Connection,
    album: Option<ritornel_contract::AlbumRef>,
    artist_key_in: Option<&str>,
    key_in: Option<&str>,
) -> Result<Option<Vec<i64>>, Error> {
    let gid = match (album, artist_key_in, key_in) {
        (Some(album), None, None) => canonical_group_by_ref(connection, album)?,
        (None, Some(akey), Some(key)) => {
            let row: Option<i64> = connection
                .prepare_cached(HEARD_ALBUM_BY_KEYS)?
                .query_row([akey, key], |row| row.get("hid"))
                .optional()?;
            return Ok(row.map(|id| vec![id]));
        }
        _ => {
            return Err(Error::Invalid(
                "name the album by its ref, or by its artist's key and its own",
            ));
        }
    };
    let Some(gid) = gid else { return Ok(None) };
    let mut stmt = connection.prepare_cached(
        "SELECT h.id AS hid FROM heard_album h
         LEFT JOIN entity_successor sg
           ON sg.entity_id = coalesce(h.release_group_id, h.library_group_id)
         WHERE coalesce(sg.successor_id, h.release_group_id, h.library_group_id) = ?1",
    )?;
    Ok(Some(
        stmt.query_map([gid], |row| row.get("hid"))?
            .collect::<Result<_, _>>()?,
    ))
}

/// Returns canonical recording `cid` together with every merged predecessor
/// recording ID whose `entity_successor.successor_id = cid`.
pub(crate) fn recording_family(connection: &Connection, cid: i64) -> Result<Vec<i64>, Error> {
    let mut ids = vec![cid];
    let mut stmt = connection.prepare_cached(RECORDING_PREDECESSORS)?;
    for eid in stmt.query_map([cid], |row| row.get::<_, i64>("eid"))? {
        ids.push(eid?);
    }
    Ok(ids)
}

/// Resolves a `RecordingId` to its canonical `recording.id`.
pub(crate) fn resolve_recording_id(
    connection: &Connection,
    recording: ritornel_contract::RecordingId,
) -> Result<Option<i64>, Error> {
    Ok(connection
        .prepare_cached(
            "SELECT coalesce(s.successor_id, r.id) AS cid FROM recording r
             LEFT JOIN entity_successor s ON s.entity_id = r.id
             WHERE r.public_uuid = ?1",
        )?
        .query_row([recording.as_bytes()], |row| row.get("cid"))
        .optional()?)
}

/// Resolves all `heard_artist.id` rows belonging to each canonical library
/// `artist.id` in `canonical_ids` without scanning `heard_artist`.
pub(crate) fn load_heard_artist_ids_for_canonical(
    connection: &Connection,
    canonical_ids: &[i64],
) -> Result<HashMap<i64, Vec<i64>>, Error> {
    let mut out: HashMap<i64, Vec<i64>> = HashMap::new();
    if canonical_ids.is_empty() {
        return Ok(out);
    }
    let canon_set: HashSet<i64> = canonical_ids.iter().copied().collect();
    let canon_vec: Vec<i64> = canon_set.iter().copied().collect();
    let canon_json = serde_json::to_string(&canon_vec)?;

    let mut all_ids: BTreeSet<i64> = canon_vec.iter().copied().collect();
    {
        let mut pred_stmt = connection.prepare_cached(ARTIST_PREDECESSORS_BATCH)?;
        let mut rows = pred_stmt.query([&canon_json])?;
        while let Some(row) = rows.next()? {
            all_ids.insert(row.get("eid")?);
        }
    }
    let all_vec: Vec<i64> = all_ids.into_iter().collect();
    let all_json = serde_json::to_string(&all_vec)?;

    let mut seen: HashMap<i64, HashSet<i64>> = HashMap::new();
    {
        let mut by_id = connection.prepare_cached(HEARD_ARTISTS_BY_IDS_BATCH)?;
        let mut rows = by_id.query([&all_json])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get("hid")?;
            let cid: i64 = row.get("cid")?;
            if canon_set.contains(&cid) && seen.entry(cid).or_default().insert(hid) {
                out.entry(cid).or_default().push(hid);
            }
        }
    }

    let mut name_keys: BTreeSet<String> = BTreeSet::new();
    {
        let mut names_stmt = connection.prepare_cached(ARTIST_NAMES_BY_IDS_BATCH)?;
        let mut rows = names_stmt.query([&all_json])?;
        while let Some(row) = rows.next()? {
            if let Some(name) = row.get::<_, Option<String>>("name")? {
                let key = artist_key(&name);
                if !key.is_empty() {
                    name_keys.insert(key);
                }
            }
        }
    }
    if !name_keys.is_empty() {
        let keys_vec: Vec<String> = name_keys.into_iter().collect();
        let keys_json = serde_json::to_string(&keys_vec)?;
        let mut by_key = connection.prepare_cached(HEARD_ARTISTS_BY_KEYS_BATCH)?;
        let mut rows = by_key.query([&keys_json])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get("hid")?;
            if let Some(cid) = row.get::<_, Option<i64>>("cid")?
                && canon_set.contains(&cid)
                && seen.entry(cid).or_default().insert(hid)
            {
                out.entry(cid).or_default().push(hid);
            }
        }
    }
    Ok(out)
}

/// Resolved subject for all scoped History reads (`history.artists`,
/// `history.albums`, `history.songs`, `history.span`, and `history.plays`).
pub(crate) enum ResolvedSubject {
    /// A valid subject (existing library entity or well-formed opaque key)
    /// that currently has no matching `heard_*` rows: every read answers empty.
    Empty,
    Artists(Vec<i64>),
    Albums(Vec<i64>),
    Recording(i64),
    UnboundSong {
        artists: Vec<i64>,
        title_key: String,
    },
}

/// Validates and resolves a [`HistorySubject`] uniformly across every History
/// read:
/// - malformed subjects (both ID and key, neither, or empty keys) return
///   `Error::Invalid`;
/// - library IDs (`artistId`, `ref`, `recordingId`) that do not exist in the
///   library return `Error::NotFound`;
/// - existing library entities and well-formed opaque keys with no matching
///   `heard_*` rows return `Ok(ResolvedSubject::Empty)`.
pub(crate) fn resolve_subject(
    connection: &Connection,
    subject: &HistorySubject,
) -> Result<ResolvedSubject, Error> {
    match subject {
        HistorySubject::Artist {
            artist_id: Some(id),
            key: None,
        } => {
            let Some(ids) = resolve_artist_heard_ids(connection, Some(*id), None)? else {
                return Err(Error::NotFound("no such artist"));
            };
            if ids.is_empty() {
                Ok(ResolvedSubject::Empty)
            } else {
                Ok(ResolvedSubject::Artists(ids))
            }
        }
        HistorySubject::Artist {
            artist_id: None,
            key: Some(key),
        } => {
            if !is_unbound_artist_identity(key) {
                return Err(Error::Invalid("artist key must not be empty"));
            }
            match resolve_artist_heard_ids(connection, None, Some(key))? {
                Some(ids) if !ids.is_empty() => Ok(ResolvedSubject::Artists(ids)),
                _ => Ok(ResolvedSubject::Empty),
            }
        }
        HistorySubject::Artist { .. } => Err(Error::Invalid(
            "name the artist by its ID or by its key, and not both",
        )),
        HistorySubject::Album {
            album: Some(album),
            artist_key: None,
            key: None,
        } => {
            let Some(ids) = resolve_album_heard_ids(connection, Some(*album), None, None)? else {
                return Err(Error::NotFound("no such album"));
            };
            if ids.is_empty() {
                Ok(ResolvedSubject::Empty)
            } else {
                Ok(ResolvedSubject::Albums(ids))
            }
        }
        HistorySubject::Album {
            album: None,
            artist_key: Some(akey),
            key: Some(key),
        } => {
            if !is_unbound_pair_identity(akey, key) {
                return Err(Error::Invalid("album keys must not be empty"));
            }
            match resolve_album_heard_ids(connection, None, Some(akey), Some(key))? {
                Some(ids) if !ids.is_empty() => Ok(ResolvedSubject::Albums(ids)),
                _ => Ok(ResolvedSubject::Empty),
            }
        }
        HistorySubject::Album { .. } => Err(Error::Invalid(
            "name the album by its ref, or by its artist's key and its own",
        )),
        HistorySubject::Song {
            recording_id: Some(rec_id),
            artist_key: None,
            title_key: None,
        } => match resolve_recording_id(connection, *rec_id)? {
            Some(cid) => Ok(ResolvedSubject::Recording(cid)),
            None => Err(Error::NotFound("no such recording")),
        },
        HistorySubject::Song {
            recording_id: None,
            artist_key: Some(akey),
            title_key: Some(tkey),
        } => {
            if !is_unbound_pair_identity(akey, tkey) {
                return Err(Error::Invalid("song keys must not be empty"));
            }
            let mut artists: BTreeSet<i64> = BTreeSet::new();
            let mut matching_cids: BTreeSet<i64> = BTreeSet::new();
            if let Some((hid, cid_opt)) = connection
                .prepare_cached(HEARD_ARTIST_BY_NAME_KEY)?
                .query_row([akey.as_str()], |row| {
                    Ok((row.get::<_, i64>("hid")?, row.get::<_, Option<i64>>("cid")?))
                })
                .optional()?
            {
                match cid_opt {
                    Some(cid) => {
                        if let Some(cname) = connection
                            .prepare_cached(
                                "SELECT display_name AS cname FROM artist WHERE id = ?1",
                            )?
                            .query_row([cid], |row| row.get::<_, Option<String>>("cname"))
                            .optional()?
                            .flatten()
                            && artist_key(&cname) == *akey
                        {
                            matching_cids.insert(cid);
                        }
                    }
                    None => {
                        artists.insert(hid);
                    }
                }
            }
            {
                let mut stmt = connection.prepare_cached(HEARD_LIBRARY_ARTISTS)?;
                let c_cid = stmt.column_index("cid")?;
                let c_cname = stmt.column_index("cname")?;
                let mut rows = stmt.query([])?;
                while let Some(row) = rows.next()? {
                    if let (Some(cid), Some(cname)) = (
                        row.get::<_, Option<i64>>(c_cid)?,
                        row.get::<_, Option<String>>(c_cname)?,
                    ) && artist_key(&cname) == *akey
                    {
                        matching_cids.insert(cid);
                    }
                }
            }
            if !matching_cids.is_empty() {
                let cids: Vec<i64> = matching_cids.into_iter().collect();
                for ids in load_heard_artist_ids_for_canonical(connection, &cids)?.into_values() {
                    artists.extend(ids);
                }
            }
            let artists: Vec<i64> = artists.into_iter().collect();
            if artists.is_empty() {
                return Ok(ResolvedSubject::Empty);
            }
            Ok(ResolvedSubject::UnboundSong {
                artists,
                title_key: tkey.clone(),
            })
        }
        HistorySubject::Song { .. } => Err(Error::Invalid(
            "name the song by its recordingId, or by its artistKey and titleKey",
        )),
    }
}

/// Keyed lookup of one `heard_artist` row and its canonical library artist.
pub(crate) const HEARD_ARTIST_BY_ID: &str = concat!(
    "SELECT h.id AS hid, h.name_key AS nkey, h.name AS nname, ",
    "ca.id AS cid, ca.public_uuid AS cuuid, ca.display_name AS cname ",
    "FROM heard_artist h ",
    "LEFT JOIN entity_successor sa ON sa.entity_id = coalesce(h.artist_id, h.library_artist_id) ",
    "LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, h.artist_id, h.library_artist_id) ",
    "WHERE h.id = ?1"
);

/// Earliest listed library album and cover for a bound recording, used as a
/// fallback when the recording has no album-linked plays.
struct FallbackAlbum {
    guuid: ReleaseGroupId,
    title: String,
    img: Option<ImageId>,
    color: Option<DominantColor>,
}

fn fallback_recording_album(
    connection: &Connection,
    cid: i64,
) -> Result<Option<FallbackAlbum>, Error> {
    let mut stmt = connection.prepare_cached(RECORDING_FALLBACK_ALBUM_BY_ID)?;
    let mut rows = stmt.query([cid])?;
    let mut best: Option<(i64, i64, FallbackAlbum)> = None;
    while let Some(row) = rows.next()? {
        let sort_year = row.get::<_, Option<i64>>("sort_year")?.unwrap_or(i64::MAX);
        let rel_id: i64 = row.get("rel_id")?;
        let guuid: ReleaseGroupId = Id::from_bytes(row.get("guuid")?).into();
        let title = row.get::<_, Option<String>>("title")?.unwrap_or_default();
        let img: Option<ImageId> = row
            .get::<_, Option<[u8; 16]>>("img_uuid")?
            .map(|b| Id::from_bytes(b).into());
        let color = img.and_then(|_| decode_dominant_color(row.get("color").ok().flatten()));
        if best
            .as_ref()
            .is_none_or(|(by, br, _)| (sort_year, rel_id) < (*by, *br))
        {
            best = Some((
                sort_year,
                rel_id,
                FallbackAlbum {
                    guuid,
                    title,
                    img,
                    color,
                },
            ));
        }
    }
    Ok(best.map(|(_, _, fb)| fb))
}

/// Describes a resolved `HistorySubject` for `HistorySpan.about`.
///
/// For artists, resolves via keyed lookups (`artist` / `HEARD_ARTIST_BY_ID` /
/// `load_artist_images`). For played albums and songs, reuses a one-row ranked
/// read of the subject itself so `about` always agrees with `history.albums`
/// and `history.songs` (an unbound song walks its artist's unbound plays via
/// `SONGS_ARTIST_ALL`). With no counted play, a library entity or a heard album
/// is looked up by its key, and an unbound song is named by its plays that do
/// not count ([`uncounted_song`]).
///
/// Returns `Ok(None)` only when an opaque key subject names nothing heard.
pub(crate) fn describe_subject(
    connection: &Connection,
    listener: i64,
    subject: &HistorySubject,
    resolved: &ResolvedSubject,
    today: Today,
) -> Result<Option<SubjectSummary>, Error> {
    match subject {
        HistorySubject::Artist { artist_id, key } => {
            let cid = match (*artist_id, key.as_deref()) {
                (Some(id), None) => canonical_artist_by_uuid(connection, id.into())?,
                (None, Some(k)) => {
                    let Some((hid, None)) = connection
                        .prepare_cached(HEARD_ARTIST_BY_NAME_KEY)?
                        .query_row([k], |row| {
                            Ok((row.get::<_, i64>("hid")?, row.get::<_, Option<i64>>("cid")?))
                        })
                        .optional()?
                    else {
                        return Ok(None);
                    };
                    let Some((Some(nkey), Some(name))) = connection
                        .prepare_cached(HEARD_ARTIST_BY_ID)?
                        .query_row([hid], |row| {
                            Ok((
                                row.get::<_, Option<String>>("nkey")?,
                                row.get::<_, Option<String>>("nname")?,
                            ))
                        })
                        .optional()?
                    else {
                        return Ok(None);
                    };
                    return Ok(Some(SubjectSummary {
                        subject: Some(HistorySubject::artist_key(nkey)),
                        name,
                        artist_name: None,
                        artist_subject: None,
                        album_name: None,
                        album_subject: None,
                        image_id: None,
                        portrait: None,
                        dominant_color: None,
                    }));
                }
                _ => return Ok(None),
            };
            let Some(cid) = cid else {
                return Ok(None);
            };
            let Some((uuid, name)) = connection
                .prepare_cached(
                    "SELECT public_uuid AS auuid, display_name AS aname FROM artist WHERE id = ?1",
                )?
                .query_row([cid], |row| {
                    let id: ArtistId = Id::from_bytes(row.get("auuid")?).into();
                    let name: String = row.get("aname")?;
                    Ok((id, name))
                })
                .optional()?
            else {
                return Ok(None);
            };
            let img = load_artist_images(connection, &[cid])?.remove(&cid);
            Ok(Some(SubjectSummary {
                subject: Some(HistorySubject::artist_id(uuid)),
                name,
                artist_name: None,
                artist_subject: None,
                album_name: None,
                album_subject: None,
                image_id: img.as_ref().map(|i| i.image_id),
                portrait: img.as_ref().map(|i| i.portrait),
                dominant_color: img.and_then(|i| i.dominant_color),
            }))
        }
        HistorySubject::Album {
            album,
            artist_key: akey,
            key,
        } => {
            if let Some(row) = album_for_subject(connection, listener, resolved, today)? {
                return Ok(Some(SubjectSummary {
                    subject: Some(row.subject.unwrap_or_else(|| subject.clone())),
                    name: row.name,
                    artist_name: (!row.artist_name.is_empty()).then_some(row.artist_name),
                    artist_subject: row.artist_subject,
                    album_name: None,
                    album_subject: None,
                    image_id: row.image_id,
                    portrait: None,
                    dominant_color: row.dominant_color,
                }));
            }
            // Zero-play fallback for a valid library release group or heard row.
            let mut hids = match resolved {
                ResolvedSubject::Albums(ids) => ids.clone(),
                _ => Vec::new(),
            };
            let gid = match (*album, akey.as_deref(), key.as_deref()) {
                (Some(a), None, None) => canonical_group_by_ref(connection, a)?,
                (None, Some(_), Some(_)) if !hids.is_empty() => {
                    let id_set: BTreeSet<i64> = hids.iter().copied().collect();
                    let meta = resolve_heard_albums_meta(connection, &id_set)?;
                    if let Some(gid) = meta
                        .iter()
                        .filter_map(|(&hid, m)| m.canonical_group.map(|g| (hid, g)))
                        .min_by_key(|&(hid, _)| hid)
                        .map(|(_, g)| g)
                    {
                        Some(gid)
                    } else if let Some((_, info)) = meta.iter().min_by_key(|&(&hid, _)| hid) {
                        return Ok(Some(SubjectSummary {
                            subject: Some(info.subject()),
                            name: info.name.clone(),
                            artist_name: (!info.artist_name.is_empty())
                                .then(|| info.artist_name.clone()),
                            artist_subject: None,
                            album_name: None,
                            album_subject: None,
                            image_id: None,
                            portrait: None,
                            dominant_color: None,
                        }));
                    } else {
                        None
                    }
                }
                _ => return Ok(None),
            };
            let Some(gid) = gid else {
                return Ok(None);
            };
            if hids.is_empty() {
                let gjson = serde_json::to_string(&[gid])?;
                let mut stmt = connection.prepare_cached(HEARD_ALBUMS_BY_GROUPS)?;
                let mut rows = stmt.query([&gjson])?;
                while let Some(row) = rows.next()? {
                    hids.push(row.get("hid")?);
                }
            }
            let mut group_hids = HashMap::with_capacity(1);
            group_hids.insert(gid, hids);
            let Some(h) =
                hydrate_album_art_and_artists(connection, listener, &group_hids)?.remove(&gid)
            else {
                return Ok(None);
            };
            Ok(Some(SubjectSummary {
                subject: Some(HistorySubject::album_group(h.release_group_id)),
                name: h.name,
                artist_name: (!h.artist_name.is_empty()).then_some(h.artist_name),
                artist_subject: h.artist_subject,
                album_name: None,
                album_subject: None,
                image_id: h.image_id,
                portrait: None,
                dominant_color: h.dominant_color,
            }))
        }
        HistorySubject::Song { recording_id, .. } => {
            if let Some(song) = song_for_subject(connection, listener, resolved, today)? {
                let primary = song.albums.first();
                let mut album_name = primary.map(|a| a.name.clone());
                let mut album_subject = primary.map(|a| a.subject.clone());
                let mut image_id = song.image_id;
                let mut dominant_color = song.dominant_color;
                if let ResolvedSubject::Recording(cid) = *resolved
                    && album_name.is_none()
                    && let Some(fb) = fallback_recording_album(connection, cid)?
                {
                    album_name = Some(fb.title);
                    album_subject = Some(HistorySubject::album_group(fb.guuid));
                    if image_id.is_none() && fb.img.is_some() {
                        image_id = fb.img;
                        dominant_color = fb.color;
                    }
                }
                return Ok(Some(SubjectSummary {
                    subject: Some(song.subject),
                    name: song.title,
                    artist_name: (!song.artist_name.is_empty()).then_some(song.artist_name),
                    artist_subject: song.artist_subject,
                    album_name,
                    album_subject,
                    image_id,
                    portrait: None,
                    dominant_color,
                }));
            }
            if let ResolvedSubject::UnboundSong { artists, title_key } = resolved {
                return uncounted_song(connection, listener, subject, artists, title_key);
            }
            // Zero-play catalog fallback for valid library recordings.
            if recording_id.is_none() {
                return Ok(None);
            }
            let ResolvedSubject::Recording(cid) = *resolved else {
                return Ok(None);
            };
            let Some(meta) = load_bound_songs_meta(connection, &[cid])?.remove(&cid) else {
                return Ok(None);
            };
            let artist_subject = meta.artist_id.map(HistorySubject::artist_id).or_else(|| {
                (!meta.artist_key.is_empty())
                    .then(|| HistorySubject::artist_key(meta.artist_key.clone()))
            });
            let (mut album_name, mut album_subject, mut image_id, mut dominant_color) =
                (None, None, None, None);
            if let Some(fb) = fallback_recording_album(connection, cid)? {
                album_name = Some(fb.title);
                album_subject = Some(HistorySubject::album_group(fb.guuid));
                image_id = fb.img;
                dominant_color = fb.color;
            }
            if image_id.is_none()
                && let Some((img, color)) =
                    load_recording_fallback_covers(connection, &[cid])?.remove(&cid)
            {
                image_id = Some(img);
                dominant_color = color;
            }
            Ok(Some(SubjectSummary {
                subject: Some(HistorySubject::song_recording(meta.recording_id)),
                name: meta.title,
                artist_name: (!meta.artist_name.is_empty()).then_some(meta.artist_name),
                artist_subject,
                album_name,
                album_subject,
                image_id,
                portrait: None,
                dominant_color,
            }))
        }
    }
}

/// Plays that do not count, credited to one `heard_artist` row and bound to no
/// recording, seeking `play_event_artist_listed`.
pub(crate) const UNCOUNTED_UNBOUND_BY_ARTIST: &str = concat!(
    "SELECT pe.id AS pe_id, pe.heard_album_id AS album ",
    "FROM play_event_artist pa ",
    "CROSS JOIN play_event pe ON pe.id = pa.play_event_id ",
    "WHERE pa.listener_id = ?1 AND pa.counted = 0 AND pa.heard_artist_id = ?2 ",
    "AND pe.recording_id IS NULL"
);

/// Describes an unbound song that has no counted play, such as one that was
/// only ever skipped, by the plays it has. The play log names it as a subject.
fn uncounted_song(
    connection: &Connection,
    listener: i64,
    subject: &HistorySubject,
    artists: &[i64],
    title_key: &str,
) -> Result<Option<SubjectSummary>, Error> {
    let mut resolver = UnboundSongResolver::default();
    let mut spellings: HashMap<String, u64> = HashMap::new();
    let mut albums: SmallCounts<i64> = SmallCounts::default();
    let mut artist_row = None;
    let mut plays = connection.prepare_cached(UNCOUNTED_UNBOUND_BY_ARTIST)?;
    for artist in artists {
        let mut rows = plays.query((listener, artist))?;
        while let Some(row) = rows.next()? {
            let play = row.get("pe_id")?;
            let Some((title, key)) = resolver.title(connection, play)? else {
                continue;
            };
            // A play is of the song of its first-credited artist alone.
            if key != title_key || primary_artist_row(connection, play)? != Some(*artist) {
                continue;
            }
            *spellings.entry(title).or_default() += 1;
            artist_row.get_or_insert(*artist);
            if let Some(album) = row.get("album")? {
                albums.add(album);
            }
        }
    }
    let Some(artist_row) = artist_row else {
        return Ok(None);
    };
    let mut album_ids = BTreeSet::new();
    albums.for_each(|id, _| {
        album_ids.insert(id);
    });
    let built = build_song_albums(&albums, &resolve_heard_albums_meta(connection, &album_ids)?);
    let album = built.albums.into_iter().next();
    let artist = SongInterner::for_artist_ids(connection, artists)?
        .heard_artists
        .remove(&artist_row);
    Ok(Some(SubjectSummary {
        subject: Some(subject.clone()),
        name: best_spelling(&spellings),
        artist_subject: artist.as_ref().and_then(ResolvedHeardArtist::subject),
        artist_name: artist.map(|artist| artist.name),
        album_subject: album.as_ref().map(|album| album.subject.clone()),
        album_name: album.map(|album| album.name),
        image_id: built.cover.map(|(image, _)| image),
        portrait: None,
        dominant_color: built.cover.and_then(|(_, color)| color),
    }))
}

/// Resolves a display title from an observation's `(kind, record)` JSON,
/// borrowing directly when no escape decoding is needed and caching queued
/// capture track lookups in `queued_cache`.
pub(crate) fn obs_title<'a>(
    connection: &Connection,
    kind: &str,
    raw: &'a str,
    queued_cache: &mut HashMap<TrackId, Option<String>>,
) -> Result<Option<std::borrow::Cow<'a, str>>, Error> {
    match kind {
        "scrobble_import" | "stream_import" => Ok(serde_json::from_str::<UnboundNamed<'a>>(raw)
            .ok()
            .and_then(|n| n.title.map(|s| s.0))),
        "capture" => {
            let Ok(QueuedCapture {
                track_id: Some(track_id),
            }) = serde_json::from_str(raw)
            else {
                return Ok(None);
            };
            if let Some(cached) = queued_cache.get(&track_id) {
                return Ok(cached.clone().map(std::borrow::Cow::Owned));
            }
            let title: Option<String> = connection
                .prepare_cached(
                    "SELECT coalesce(cta.display_title, cr.display_title) AS title
                     FROM track ta
                     LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
                     JOIN track cta ON cta.id = coalesce(sta.successor_id, ta.id)
                     LEFT JOIN entity_successor sr ON sr.entity_id = cta.recording_id
                     LEFT JOIN recording cr ON cr.id = coalesce(sr.successor_id, cta.recording_id)
                     WHERE ta.public_uuid = ?1",
                )?
                .query_row([track_id.as_bytes()], |row| row.get("title"))
                .optional()?
                .flatten();
            queued_cache.insert(track_id, title.clone());
            Ok(title.map(std::borrow::Cow::Owned))
        }
        _ => Ok(None),
    }
}

/// Resolves an unbound play's display title from its primary observation
/// (capture queued track or import record).
pub(crate) fn unbound_play_title(
    connection: &Connection,
    play_event_id: i64,
    queued_cache: &mut HashMap<TrackId, Option<String>>,
) -> Result<Option<String>, Error> {
    let obs: Option<(String, String)> = connection
        .prepare_cached(
            "SELECT o.kind AS kind, o.record AS record
             FROM play_event_observation peo
             JOIN history_observation o ON o.id = peo.observation_id
             WHERE peo.play_event_id = ?1 AND peo.role = 'primary'",
        )?
        .query_row([play_event_id], |row| {
            Ok((row.get("kind")?, row.get("record")?))
        })
        .optional()?;
    let Some((kind, raw)) = obs else {
        return Ok(None);
    };
    Ok(obs_title(connection, &kind, &raw, queued_cache)?.map(std::borrow::Cow::into_owned))
}

/// Compact set of distinct local `YYYYMMDD` dates avoiding heap allocation
/// for items heard on up to four distinct days.
pub(crate) enum SmallDays {
    Inline { days: [i32; 4], len: u8 },
    Many(FastHashSet<i32>),
}

impl Default for SmallDays {
    #[inline]
    fn default() -> Self {
        Self::Inline {
            days: [0; 4],
            len: 0,
        }
    }
}

impl SmallDays {
    #[inline]
    pub(crate) fn insert(&mut self, day: i64) {
        let day = i32::try_from(day).unwrap_or(0);
        match self {
            Self::Inline { days, len } => {
                let n = usize::from(*len);
                if days.get(..n).is_some_and(|slice| slice.contains(&day)) {
                    return;
                }
                if let Some(slot) = days.get_mut(n) {
                    *slot = day;
                    *len += 1;
                } else {
                    let mut set = FastHashSet::with_capacity_and_hasher(8, Default::default());
                    for &d in days.iter() {
                        set.insert(d);
                    }
                    set.insert(day);
                    *self = Self::Many(set);
                }
            }
            Self::Many(set) => {
                set.insert(day);
            }
        }
    }

    fn extend(&mut self, other: Self) {
        match other {
            Self::Inline { days, len } => {
                if let Some(slice) = days.get(..usize::from(len)) {
                    for &d in slice {
                        self.insert(i64::from(d));
                    }
                }
            }
            Self::Many(set) => {
                for day in set {
                    self.insert(i64::from(day));
                }
            }
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Inline { len, .. } => usize::from(*len),
            Self::Many(set) => set.len(),
        }
    }
}

/// Compact tally holding pre-counted `days` without a `HashSet`, used when
/// streaming sorted covering indexes or merging pre-counted runs.
#[derive(Default, Clone, Copy)]
struct CompactTally {
    plays: u64,
    dated_plays: u64,
    days: u64,
    first: Option<i64>,
    last: Option<i64>,
}

impl CompactTally {
    fn from_tally(t: &Tally) -> Self {
        Self {
            plays: t.plays,
            dated_plays: t.dated_plays,
            days: t.days.len() as u64,
            first: t.first,
            last: t.last,
        }
    }

    fn rank(self, order: HeardOrder) -> TallyRank {
        match order {
            HeardOrder::Plays => TallyRank::Plays(std::cmp::Reverse(self.plays)),
            HeardOrder::Days => TallyRank::Days(
                std::cmp::Reverse(usize::try_from(self.days).unwrap_or(usize::MAX)),
                std::cmp::Reverse(self.plays),
            ),
            HeardOrder::First => TallyRank::First(self.first.is_none(), self.first),
            HeardOrder::Last => TallyRank::Last(self.last.is_none(), std::cmp::Reverse(self.last)),
        }
    }

    fn into_heard(self) -> Heard {
        Heard {
            plays: self.plays,
            first_played_date: self.first.map(crate::history_pages::date),
            last_played_date: self.last.map(crate::history_pages::date),
            days: Some(self.days),
            lifetime_plays: None,
            lifetime_first_played_date: None,
            lifetime_last_played_date: None,
            last_played_before_scope: None,
            series: None,
        }
    }
}

/// How often an item was heard, its distinct listening days, and its first and
/// last local dates.
#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) plays: u64,
    pub(crate) dated_plays: u64,
    pub(crate) first: Option<i64>,
    pub(crate) last: Option<i64>,
    pub(crate) days: SmallDays,
}

impl Tally {
    pub(crate) fn add_dated(&mut self, local_date: i64) {
        self.plays += 1;
        self.dated_plays += 1;
        self.first = Some(self.first.map_or(local_date, |f| f.min(local_date)));
        self.last = Some(self.last.map_or(local_date, |l| l.max(local_date)));
        self.days.insert(local_date);
    }

    pub(crate) fn add_undated(&mut self) {
        self.plays += 1;
    }

    pub(crate) fn add_disposition(&mut self, disposition: PlayDisposition) {
        match disposition {
            PlayDisposition::Dated { local_date, .. } => self.add_dated(local_date),
            PlayDisposition::Undated => self.add_undated(),
            PlayDisposition::Uncounted => {}
        }
    }

    fn merge(&mut self, other: Tally) {
        self.plays += other.plays;
        self.dated_plays += other.dated_plays;
        self.first = [self.first, other.first].into_iter().flatten().min();
        self.last = [self.last, other.last].into_iter().flatten().max();
        self.days.extend(other.days);
    }

    pub(crate) fn into_heard(self) -> Heard {
        Heard {
            plays: self.plays,
            first_played_date: self.first.map(crate::history_pages::date),
            last_played_date: self.last.map(crate::history_pages::date),
            days: Some(self.days.len() as u64),
            lifetime_plays: None,
            lifetime_first_played_date: None,
            lifetime_last_played_date: None,
            last_played_before_scope: None,
            series: None,
        }
    }
}

/// Signed calendar days between two `YYYYMMDD` local dates (`to - from`).
pub(crate) fn calendar_days_between(from: i64, to: i64) -> Option<i64> {
    let to_date = |ymd: i64| -> Option<jiff::civil::Date> {
        jiff::civil::Date::new(
            i16::try_from(ymd / 10_000).ok()?,
            i8::try_from((ymd / 100) % 100).ok()?,
            i8::try_from(ymd % 100).ok()?,
        )
        .ok()
    };
    let start = to_date(from)?;
    let end = to_date(to)?;
    Some(i64::from(start.until(end).ok()?.get_days()))
}

/// Whether `by` reads `local_hour` (`hour` or `day_hour`).
#[inline]
pub(crate) const fn span_needs_hour(by: SpanGranularity) -> bool {
    matches!(by, SpanGranularity::Hour | SpanGranularity::DayHour)
}

/// Bucket integer key matching `history.span`'s granularity rules.
#[inline]
pub(crate) fn span_bucket_key(
    local_date: i64,
    local_hour: Option<i64>,
    by: SpanGranularity,
) -> Option<i64> {
    match by {
        SpanGranularity::Year => Some(local_date / 10_000),
        SpanGranularity::Month => Some(local_date / 100),
        SpanGranularity::Day => Some(local_date),
        SpanGranularity::DayHour => local_hour
            .filter(|&h| (0..24).contains(&h))
            .map(|h| local_date * 100 + h),
        SpanGranularity::Hour => local_hour.filter(|&h| (0..24).contains(&h)),
    }
}

/// Formats a numeric bucket key from [`span_bucket_key`] to its wire string.
pub(crate) fn format_span_period(key: i64, by: SpanGranularity) -> String {
    match by {
        SpanGranularity::Year => format!("{key:04}"),
        SpanGranularity::Month => format!("{:04}-{:02}", key / 100, key % 100),
        SpanGranularity::Day => crate::history_pages::date(key),
        SpanGranularity::DayHour => {
            format!("{}T{:02}", crate::history_pages::date(key / 100), key % 100)
        }
        SpanGranularity::Hour => format!("{key:02}"),
    }
}

/// Converts a map of numeric bucket counts into ascending [`PeriodPlays`].
fn build_period_plays(counts: &FastHashMap<i64, u64>, by: SpanGranularity) -> Vec<PeriodPlays> {
    let mut entries: Vec<(i64, u64)> = counts.iter().map(|(&k, &v)| (k, v)).collect();
    entries.sort_unstable_by_key(|&(k, _)| k);
    entries
        .into_iter()
        .map(|(k, plays)| PeriodPlays {
            period: format_span_period(k, by),
            plays,
        })
        .collect()
}

/// Adds `years` calendar years to a `YYYYMMDD` local date (29 February plus a
/// non-leap number of years yields 28 February).
pub(crate) fn add_calendar_years(ymd: i64, years: i32) -> Option<i64> {
    let date = jiff::civil::Date::new(
        i16::try_from(ymd / 10_000).ok()?,
        i8::try_from((ymd / 100) % 100).ok()?,
        i8::try_from(ymd % 100).ok()?,
    )
    .ok()?;
    let next = date.checked_add(jiff::Span::new().years(years)).ok()?;
    Some(i64::from(next.year()) * 10_000 + i64::from(next.month()) * 100 + i64::from(next.day()))
}

fn prev_calendar_day(ymd: i64) -> Option<i64> {
    let date = jiff::civil::Date::new(
        i16::try_from(ymd / 10_000).ok()?,
        i8::try_from((ymd / 100) % 100).ok()?,
        i8::try_from(ymd % 100).ok()?,
    )
    .ok()?;
    let prev = date.yesterday().ok()?;
    Some(i64::from(prev.year()) * 10_000 + i64::from(prev.month()) * 100 + i64::from(prev.day()))
}

fn utc_ymd_of_ms(ms: i64) -> Option<i64> {
    let ts = jiff::Timestamp::from_millisecond(ms).ok()?;
    let d = jiff::tz::Offset::UTC.to_datetime(ts).date();
    Some(i64::from(d.year()) * 10_000 + i64::from(d.month()) * 100 + i64::from(d.day()))
}

const NONE_YMD: i32 = i32::MIN;
const FLAG_FUTURE: u8 = 1 << 0;
const FLAG_SAW_NULL_AT: u8 = 1 << 1;
const FLAG_OPEN_LO: u8 = 1 << 2;
const FLAG_OPEN_HI: u8 = 1 << 3;
const FLAG_UNDATED_RESOLVED: u8 = 1 << 4;

#[inline]
fn ymd_opt(v: i32) -> Option<i64> {
    (v != NONE_YMD).then_some(i64::from(v))
}

#[inline]
fn ymd_i32(d: i64) -> i32 {
    i32::try_from(d).unwrap_or(NONE_YMD)
}

#[inline]
fn min_ymd(cur: i32, val: i32) -> i32 {
    if val == NONE_YMD {
        cur
    } else if cur == NONE_YMD || val < cur {
        val
    } else {
        cur
    }
}

#[inline]
fn max_ymd(cur: i32, val: i32) -> i32 {
    if val == NONE_YMD {
        cur
    } else if cur == NONE_YMD || val > cur {
        val
    } else {
        cur
    }
}

/// Lifetime counted-play summary of one artist, album, or song, independent of
/// `scope` (except `last_before_scope`, `first_in_date_range`,
/// `in_date_range_plays`, and unknown-date interval bounds, which are evaluated
/// against the scope's date bounds when present).
#[derive(Debug, Clone, Copy)]
pub(crate) struct LifetimeStats {
    pub(crate) plays: u64,
    pub(crate) dated_plays: u64,
    pub(crate) in_date_range_plays: u64,
    first: i32,
    last: i32,
    last_before_scope: i32,
    first_in_date_range: i32,
    min_unknown_lo: i32,
    max_unknown_hi: i32,
    max_before_only_hi: i32,
    min_in_only_lo: i32,
    flags: u8,
    straddle_from_count: u8,
}

impl Default for LifetimeStats {
    fn default() -> Self {
        Self {
            plays: 0,
            dated_plays: 0,
            in_date_range_plays: 0,
            first: NONE_YMD,
            last: NONE_YMD,
            last_before_scope: NONE_YMD,
            first_in_date_range: NONE_YMD,
            min_unknown_lo: NONE_YMD,
            max_unknown_hi: NONE_YMD,
            max_before_only_hi: NONE_YMD,
            min_in_only_lo: NONE_YMD,
            flags: 0,
            straddle_from_count: 0,
        }
    }
}

impl LifetimeStats {
    #[inline]
    pub(crate) fn needs_undated_bounds(&self) -> bool {
        (self.flags & FLAG_SAW_NULL_AT) != 0 && (self.flags & FLAG_UNDATED_RESOLVED) == 0
    }

    #[inline]
    fn mark_undated_resolved(&mut self) {
        self.flags |= FLAG_UNDATED_RESOLVED;
    }

    /// Records one counted play from `(event_at_ms, local_date_ymd)`.
    /// Zoneless timed plays (`at_ms <= now_ms, local_date = None`) immediately
    /// record their `± ZONES_APART_MS` calendar interval; undated/counter plays
    /// (`at_ms = None`) set `FLAG_SAW_NULL_AT` (clearing `FLAG_UNDATED_RESOLVED`)
    /// so [`filter_bounds`] lazily folds `[not_before_ms, not_after_ms]` before
    /// [`matches_heard_filter`] evaluates a filter.
    #[inline]
    pub(crate) fn add_play_raw(
        &mut self,
        at_ms: Option<i64>,
        local_date: Option<i64>,
        from: Option<i64>,
        to: Option<i64>,
        now_ms: i64,
    ) {
        self.plays += 1;
        let Some(at) = at_ms else {
            self.flags = (self.flags | FLAG_SAW_NULL_AT) & !FLAG_UNDATED_RESOLVED;
            return;
        };
        if at > now_ms {
            self.flags |= FLAG_FUTURE;
            return;
        }
        let Some(local_date) = local_date else {
            self.add_unknown_window(Some(at), Some(at), from, to);
            return;
        };
        self.dated_plays += 1;
        let d = ymd_i32(local_date);
        self.first = min_ymd(self.first, d);
        self.last = max_ymd(self.last, d);
        if let Some(from_d) = from
            && local_date < from_d
        {
            self.last_before_scope = max_ymd(self.last_before_scope, d);
        }
        let in_range = from.is_none_or(|f| local_date >= f) && to.is_none_or(|t| local_date <= t);
        if in_range {
            self.in_date_range_plays += 1;
            self.first_in_date_range = min_ymd(self.first_in_date_range, d);
        }
    }

    /// Folds an unknown-local-date play's instant window `[lo_ms, hi_ms]`
    /// (widened by `± ZONES_APART_MS` into a calendar-date interval) without
    /// incrementing `plays`.
    #[inline]
    pub(crate) fn add_unknown_window(
        &mut self,
        lo_ms: Option<i64>,
        hi_ms: Option<i64>,
        from: Option<i64>,
        to: Option<i64>,
    ) {
        let lo_ymd = lo_ms.and_then(|ms| utc_ymd_of_ms(ms.saturating_sub(ZONES_APART_MS)));
        let hi_ymd = hi_ms.and_then(|ms| utc_ymd_of_ms(ms.saturating_add(ZONES_APART_MS)));
        match lo_ymd {
            Some(l) => self.min_unknown_lo = min_ymd(self.min_unknown_lo, ymd_i32(l)),
            None => self.flags |= FLAG_OPEN_LO,
        }
        match hi_ymd {
            Some(h) => self.max_unknown_hi = max_ymd(self.max_unknown_hi, ymd_i32(h)),
            None => self.flags |= FLAG_OPEN_HI,
        }
        if let Some(f) = from {
            if let Some(h) = hi_ymd
                && h < f
            {
                self.max_before_only_hi = max_ymd(self.max_before_only_hi, ymd_i32(h));
            } else if lo_ymd.is_none_or(|l| l < f) {
                self.straddle_from_count = self.straddle_from_count.saturating_add(1).min(2);
            } else if let Some(l) = lo_ymd
                && to.is_none_or(|t| l <= t)
            {
                self.min_in_only_lo = min_ymd(self.min_in_only_lo, ymd_i32(l));
            }
        }
    }

    /// Merges another partial [`LifetimeStats`] (e.g. another `heard_artist` or
    /// `heard_album` row of the same canonical entity) into `self`.
    #[inline]
    pub(crate) fn merge(&mut self, other: Self) {
        self.plays += other.plays;
        self.dated_plays += other.dated_plays;
        self.in_date_range_plays += other.in_date_range_plays;
        self.first = min_ymd(self.first, other.first);
        self.last = max_ymd(self.last, other.last);
        self.last_before_scope = max_ymd(self.last_before_scope, other.last_before_scope);
        self.first_in_date_range = min_ymd(self.first_in_date_range, other.first_in_date_range);
        self.min_unknown_lo = min_ymd(self.min_unknown_lo, other.min_unknown_lo);
        self.max_unknown_hi = max_ymd(self.max_unknown_hi, other.max_unknown_hi);
        self.max_before_only_hi = max_ymd(self.max_before_only_hi, other.max_before_only_hi);
        self.min_in_only_lo = min_ymd(self.min_in_only_lo, other.min_in_only_lo);
        let both_resolved = !self.needs_undated_bounds() && !other.needs_undated_bounds();
        self.flags = (self.flags | other.flags) & !FLAG_UNDATED_RESOLVED;
        if (self.flags & FLAG_SAW_NULL_AT) != 0 && both_resolved {
            self.flags |= FLAG_UNDATED_RESOLVED;
        }
        self.straddle_from_count = self
            .straddle_from_count
            .saturating_add(other.straddle_from_count)
            .min(2);
    }

    pub(crate) fn apply_to_heard(&self, heard: &mut Heard) {
        heard.lifetime_plays = Some(self.plays);
        heard.lifetime_first_played_date = ymd_opt(self.first).map(crate::history_pages::date);
        heard.lifetime_last_played_date = ymd_opt(self.last).map(crate::history_pages::date);
        heard.last_played_before_scope =
            ymd_opt(self.last_before_scope).map(crate::history_pages::date);
    }
}

/// Evaluates [`HeardFilter`] against one entity's [`LifetimeStats`].
///
/// Future-stamped plays always exclude the entity. Zoneless timed plays carry
/// their instant ± 26 h and undated counter plays carry their
/// `[not_before_ms, not_after_ms]` window ± 26 h; an entity is excluded only
/// when an unknown-date interval could change the answer:
/// - `new`: requires `fromDate`; earliest dated play falls in `from..=to`, and
///   every unknown-date interval starts on or after `fromDate`.
/// - `came_back`: requires `fromDate` (refuses `timeOfWeek`); has a play strictly
///   before `fromDate` and inside `from..=to`, and no unknown-date interval
///   falls in the gap or can move either end across the [`CAME_BACK_GAP_YEARS`]
///   (1) calendar-year line.
/// - `only_then`: requires `fromDate` or `toDate`; at least
///   [`ONLY_THEN_MIN_PLAYS`] (3) lifetime plays, with every dated play and
///   unknown-date interval lying inside `from..=to`.
/// - `gone_quiet`: allowed with any scope; every dated play and unknown-date
///   interval ends at least [`GONE_QUIET_YEARS`] (5) calendar years before
///   `today_date`.
///
/// Private proof-token module guaranteeing [`matches_heard_filter`] cannot be
/// called before undated counter-play windows (`UNDATED_*_BOUNDS`) have been
/// folded into the corresponding [`LifetimeStats`] maps.
pub(crate) mod filter_bounds {
    use std::hash::Hash;

    use rusqlite::Connection;

    use super::{
        FastHashMap, LifetimeStats, UNDATED_SONG_BOUNDS, apply_undated_keyed_bounds,
        follow_successor, for_each_grouped_play,
    };
    use crate::Error;

    /// Zero-sized witness proving counter-play windows were folded (or confirmed
    /// absent) for the [`LifetimeStats`] passed to [`super::matches_heard_filter`].
    #[derive(Debug, Clone, Copy)]
    pub(crate) struct FilterBoundsLoaded(());

    impl FilterBoundsLoaded {
        #[cfg(test)]
        pub(crate) fn for_unit_test() -> Self {
            Self(())
        }
    }

    pub(super) trait HasLifetimeStats {
        fn lifetime(&self) -> &LifetimeStats;
        fn lifetime_mut(&mut self) -> &mut LifetimeStats;
    }

    impl HasLifetimeStats for LifetimeStats {
        #[inline]
        fn lifetime(&self) -> &LifetimeStats {
            self
        }

        #[inline]
        fn lifetime_mut(&mut self) -> &mut LifetimeStats {
            self
        }
    }

    /// Folds `sql` (`UNDATED_ARTIST_BOUNDS` or `UNDATED_ALBUM_BOUNDS`) into
    /// `stats` whenever any entry saw an `event_at_ms IS NULL` play, then marks
    /// all entries resolved and returns a [`FilterBoundsLoaded`] token.
    pub(super) fn ensure_keyed<K: Eq + Hash + Copy>(
        connection: &Connection,
        sql: &str,
        listener: i64,
        from: Option<i64>,
        to: Option<i64>,
        map_hid: impl Fn(i64) -> Option<K>,
        stats: &mut FastHashMap<K, LifetimeStats>,
    ) -> Result<FilterBoundsLoaded, Error> {
        if stats.values().any(LifetimeStats::needs_undated_bounds) {
            apply_undated_keyed_bounds(connection, sql, listener, from, to, map_hid, stats)?;
            for lt in stats.values_mut() {
                lt.mark_undated_resolved();
            }
        }
        Ok(FilterBoundsLoaded(()))
    }

    /// Folds [`UNDATED_SONG_BOUNDS`] into `bound` and `unbound` whenever any
    /// entry saw an `event_at_ms IS NULL` play, then marks all entries resolved
    /// and returns a [`FilterBoundsLoaded`] token.
    pub(super) fn ensure_songs<B, UK, U>(
        connection: &Connection,
        listener: i64,
        date_bounds: (Option<i64>, Option<i64>),
        successors: Option<&FastHashMap<i64, i64>>,
        bound: &mut FastHashMap<i64, B>,
        unbound: &mut FastHashMap<UK, U>,
        mut resolve_unbound: impl FnMut(i64, Option<i64>, Option<i64>) -> Result<Option<UK>, Error>,
    ) -> Result<FilterBoundsLoaded, Error>
    where
        B: HasLifetimeStats,
        UK: Eq + Hash,
        U: HasLifetimeStats,
    {
        let (from, to) = date_bounds;
        let need_bounds = bound.values().any(|v| v.lifetime().needs_undated_bounds())
            || unbound
                .values()
                .any(|v| v.lifetime().needs_undated_bounds());
        if need_bounds {
            let mut stmt = connection.prepare_cached(UNDATED_SONG_BOUNDS)?;
            let c_pe = stmt.column_index("pe_id")?;
            let c_rec = stmt.column_index("recording_id")?;
            let c_item = stmt.column_index("source_item_id")?;
            let c_nb = stmt.column_index("nb")?;
            let c_na = stmt.column_index("na")?;
            let c_pa_id = stmt.column_index("pa_id")?;
            let c_ha_id = stmt.column_index("heard_artist_id")?;
            let rows = stmt.query([listener])?;
            for_each_grouped_play(
                rows,
                c_pe,
                c_pa_id,
                c_ha_id,
                |row, pe_id| {
                    Ok(Some((
                        pe_id,
                        row.get::<_, Option<i64>>(c_rec)?,
                        row.get::<_, Option<i64>>(c_item)?,
                        row.get::<_, Option<i64>>(c_nb)?,
                        row.get::<_, Option<i64>>(c_na)?,
                    )))
                },
                |(pe_id, rec_opt, item_opt, nb, na), primary_hid| {
                    if let Some(rec) = rec_opt {
                        if let Some(succ) = successors {
                            let cid = follow_successor(succ, rec);
                            if let Some(entry) = bound.get_mut(&cid) {
                                entry.lifetime_mut().add_unknown_window(nb, na, from, to);
                            }
                        }
                    } else if let Some(uk) = resolve_unbound(pe_id, item_opt, primary_hid)?
                        && let Some(entry) = unbound.get_mut(&uk)
                    {
                        entry.lifetime_mut().add_unknown_window(nb, na, from, to);
                    }
                    Ok(())
                },
            )?;
            for entry in bound.values_mut() {
                entry.lifetime_mut().mark_undated_resolved();
            }
            for entry in unbound.values_mut() {
                entry.lifetime_mut().mark_undated_resolved();
            }
        }
        Ok(FilterBoundsLoaded(()))
    }
}

pub(crate) fn matches_heard_filter(
    filter: HeardFilter,
    stats: &LifetimeStats,
    from: Option<i64>,
    to: Option<i64>,
    today_date: i64,
    _bounds: filter_bounds::FilterBoundsLoaded,
) -> bool {
    if stats.plays == 0 || (stats.flags & FLAG_FUTURE) != 0 || stats.needs_undated_bounds() {
        return false;
    }
    let open_lo = (stats.flags & FLAG_OPEN_LO) != 0;
    let open_hi = (stats.flags & FLAG_OPEN_HI) != 0;
    match filter {
        HeardFilter::New => {
            let (Some(from_d), Some(first)) = (from, ymd_opt(stats.first)) else {
                return false;
            };
            first >= from_d
                && to.is_none_or(|t| first <= t)
                && !open_lo
                && ymd_opt(stats.min_unknown_lo).is_none_or(|l| l >= from_d)
        }
        HeardFilter::CameBack => {
            let (Some(from_d), Some(first_in)) = (from, ymd_opt(stats.first_in_date_range)) else {
                return false;
            };
            if stats.straddle_from_count >= 2 {
                return false;
            }
            let Some(b_non) = ymd_opt(max_ymd(stats.last_before_scope, stats.max_before_only_hi))
            else {
                return false;
            };
            let f_non =
                ymd_opt(min_ymd(ymd_i32(first_in), stats.min_in_only_lo)).unwrap_or(first_in);
            let years = i32::try_from(CAME_BACK_GAP_YEARS).unwrap_or(1);
            if stats.straddle_from_count == 0 {
                add_calendar_years(b_non, years).is_some_and(|need| need <= f_non)
            } else {
                let Some(day_before) = prev_calendar_day(from_d) else {
                    return false;
                };
                add_calendar_years(day_before, years).is_some_and(|need| need <= f_non)
                    && add_calendar_years(b_non, years).is_some_and(|need| need <= from_d)
            }
        }
        HeardFilter::OnlyThen => {
            if from.is_none() && to.is_none() {
                return false;
            }
            if stats.plays < ONLY_THEN_MIN_PLAYS || stats.in_date_range_plays != stats.dated_plays {
                return false;
            }
            if let Some(f) = from
                && (open_lo || ymd_opt(stats.min_unknown_lo).is_some_and(|l| l < f))
            {
                return false;
            }
            if let Some(t) = to
                && (open_hi || ymd_opt(stats.max_unknown_hi).is_some_and(|h| h > t))
            {
                return false;
            }
            true
        }
        HeardFilter::GoneQuiet => {
            if open_hi {
                return false;
            }
            let years = i32::try_from(GONE_QUIET_YEARS).unwrap_or(5);
            let latest = ymd_opt(max_ymd(stats.last, stats.max_unknown_hi));
            latest.is_some_and(|l| {
                add_calendar_years(l, years).is_some_and(|need| need <= today_date)
            })
        }
    }
}

/// Request-only guard validation for `filter` and `seriesBy` on
/// [`HeardListParams`]. Always runs before subject resolution so invalid
/// requests fail regardless of data.
fn validate_heard_list_params(
    params: &HeardListParams,
    from: Option<i64>,
    to: Option<i64>,
) -> Result<(), Error> {
    if let Some(filter) = params.filter {
        match filter {
            HeardFilter::New => {
                if from.is_none() {
                    return Err(Error::Invalid("filter 'new' requires scope.fromDate"));
                }
            }
            HeardFilter::CameBack => {
                if from.is_none() {
                    return Err(Error::Invalid("filter 'came_back' requires scope.fromDate"));
                }
                if params
                    .scope
                    .as_ref()
                    .and_then(|s| s.time_of_week.as_ref())
                    .is_some()
                {
                    return Err(Error::Invalid(
                        "filter 'came_back' cannot be combined with scope.timeOfWeek",
                    ));
                }
            }
            HeardFilter::OnlyThen => {
                if from.is_none() && to.is_none() {
                    return Err(Error::Invalid(
                        "filter 'only_then' requires scope.fromDate or scope.toDate",
                    ));
                }
            }
            HeardFilter::GoneQuiet => {}
        }
    }
    if let Some(by) = params.series_by {
        let requested_limit = params.limit.unwrap_or(DEFAULT_HEARD);
        if requested_limit > MAX_SERIES_LIMIT {
            return Err(Error::Invalid("seriesBy limit exceeds maximum of 100"));
        }
        if by == SpanGranularity::Day {
            let span_ok = match (from, to) {
                (Some(f), Some(t)) => calendar_days_between(f, t)
                    .is_some_and(|d| d >= 0 && d < i64::from(MAX_SERIES_DAYS)),
                _ => false,
            };
            if !span_ok {
                return Err(Error::Invalid(concat!(
                    "seriesBy 'day' requires scope.fromDate and scope.toDate ",
                    "spanning at most 366 calendar days"
                )));
            }
        } else if by == SpanGranularity::DayHour {
            let span_ok = match (from, to) {
                (Some(f), Some(t)) => calendar_days_between(f, t)
                    .is_some_and(|d| d >= 0 && d < i64::from(MAX_SPAN_DAY_HOUR_DAYS)),
                _ => false,
            };
            if !span_ok {
                return Err(Error::Invalid(concat!(
                    "seriesBy 'day_hour' requires scope.fromDate and scope.toDate ",
                    "spanning at most 64 calendar days"
                )));
            }
        }
    }
    Ok(())
}

/// Streams a covering index ordered by `(key_id, local_date_ymd)`
/// (`ARTIST_TALLIES_ALL` or `ALBUM_TALLIES_ALL`), counting distinct days in
/// O(1) registers for every single-row key, collecting `SmallDays` only for
/// keys in `needs_days`, and accumulating [`LifetimeStats`] (with zoneless
/// intervals) in the same pass.
fn stream_sorted_tallies(
    connection: &Connection,
    sql: &str,
    listener: i64,
    bounds: (Option<i64>, Option<i64>),
    today: Today,
    needs_days: &FastHashSet<i64>,
    mut on_key: impl FnMut(i64, CompactTally, LifetimeStats, Option<SmallDays>),
) -> Result<(), Error> {
    let (from, to) = bounds;
    let mut statement = connection.prepare_cached(sql)?;
    let c_key = statement.column_index("key_id")?;
    let c_date = statement.column_index("local_date")?;
    let c_at = statement.column_index("at_ms")?;
    let mut rows = statement.query([listener])?;
    let mut cur_key: Option<i64> = None;
    let mut tally = CompactTally::default();
    let mut lifetime = LifetimeStats::default();
    let mut prev_date: i64 = i64::MIN;
    let mut cur_days: Option<SmallDays> = None;
    while let Some(row) = rows.next()? {
        let key: i64 = row.get(c_key)?;
        if cur_key != Some(key) {
            if let Some(prev) = cur_key
                && tally.plays > 0
            {
                on_key(prev, tally, lifetime, cur_days.take());
            }
            cur_key = Some(key);
            tally = CompactTally::default();
            lifetime = LifetimeStats::default();
            prev_date = i64::MIN;
            cur_days = needs_days.contains(&key).then(SmallDays::default);
        }
        let at_ms: Option<i64> = row.get(c_at)?;
        let local_date: Option<i64> = row.get(c_date)?;
        lifetime.add_play_raw(at_ms, local_date, from, to, today.now_ms);
        match classify_play(true, false, at_ms, local_date, today.now_ms) {
            PlayDisposition::Dated { local_date, .. } => {
                tally.plays += 1;
                tally.dated_plays += 1;
                if tally.first.is_none() || tally.first.is_some_and(|f| local_date < f) {
                    tally.first = Some(local_date);
                }
                if tally.last.is_none() || tally.last.is_some_and(|l| local_date > l) {
                    tally.last = Some(local_date);
                }
                if local_date != prev_date {
                    tally.days += 1;
                    prev_date = local_date;
                }
                if let Some(set) = &mut cur_days {
                    set.insert(local_date);
                }
            }
            PlayDisposition::Undated => tally.plays += 1,
            PlayDisposition::Uncounted => {}
        }
    }
    if let Some(prev) = cur_key
        && tally.plays > 0
    {
        on_key(prev, tally, lifetime, cur_days.take());
    }
    Ok(())
}

/// Partitions `(TallyRank, T)` candidates by primary [`HeardOrder`] rank and
/// retains only those inside `[offset, offset + limit)` plus any ties at either
/// boundary, returning `(window, strictly_before, total)`.
fn select_ranked_window<T>(
    mut candidates: Vec<(TallyRank, T)>,
    offset: usize,
    limit: usize,
) -> (Vec<T>, usize, u64) {
    let total = candidates.len() as u64;
    if limit == 0 || offset >= candidates.len() {
        return (Vec::new(), 0, total);
    }
    let end = (offset + limit).min(candidates.len());
    let (_, lo_entry, right) = candidates.select_nth_unstable_by_key(offset, |(rank, _)| *rank);
    let lo_rank = lo_entry.0;
    let hi_rank = if end == offset + 1 {
        lo_rank
    } else {
        let (_, hi_entry, _) =
            right.select_nth_unstable_by_key(end - offset - 2, |(rank, _)| *rank);
        hi_entry.0
    };
    let strictly_before = candidates.iter().filter(|(r, _)| *r < lo_rank).count();
    let window = candidates
        .into_iter()
        .filter_map(|(r, item)| (lo_rank <= r && r <= hi_rank).then_some(item))
        .collect();
    (window, strictly_before, total)
}

/// Scope for [`for_each_counted_play`].
pub(crate) enum PlayScope<'a> {
    All,
    Artists(&'a [i64]),
    Albums(&'a [i64]),
    Recording(i64),
}

/// One candidate counted play yielded by [`for_each_counted_play`].
pub(crate) struct CountedPlay {
    pub(crate) id: i64,
    pub(crate) disposition: PlayDisposition,
    pub(crate) local_hour: Option<i64>,
    pub(crate) utc_offset_minutes: Option<i32>,
    pub(crate) heard_album_id: Option<i64>,
    pub(crate) recording_id: Option<i64>,
    pub(crate) source_item_id: Option<i64>,
}

/// Filter parameters for [`for_each_counted_play`].
#[derive(Clone, Copy)]
pub(crate) struct CountedFilter {
    pub(crate) from: Option<i64>,
    pub(crate) to: Option<i64>,
    pub(crate) when: Option<WhenFilter>,
    pub(crate) today: Today,
}

impl CountedFilter {
    pub(crate) fn dated_only(self) -> bool {
        self.from.is_some() || self.to.is_some() || self.when.is_some()
    }

    pub(crate) fn classify_row(
        self,
        row: &rusqlite::Row<'_>,
    ) -> Result<Option<PlayDisposition>, Error> {
        let (dow, hour) = if self.when.is_some() {
            (row.get("local_dow")?, row.get("local_hour")?)
        } else {
            (None, None)
        };
        Ok(self.classify_cols(row.get("at_ms")?, row.get("local_date")?, dow, hour))
    }

    #[inline]
    pub(crate) fn classify_cols(
        self,
        at_ms: Option<i64>,
        local_date: Option<i64>,
        local_dow: Option<i64>,
        local_hour: Option<i64>,
    ) -> Option<PlayDisposition> {
        let disposition = classify_play(true, false, at_ms, local_date, self.today.now_ms);
        if self.dated_only() {
            let PlayDisposition::Dated { local_date, .. } = disposition else {
                return None;
            };
            if self.from.is_some_and(|f| local_date < f) || self.to.is_some_and(|t| local_date > t)
            {
                return None;
            }
            if let Some(when) = self.when
                && !when.matches(local_dow, local_hour)
            {
                return None;
            }
        }
        Some(disposition)
    }
}

/// Column indices resolved once per statement for `counted_plays_sql!` queries.
struct CountedCols {
    pe_id: usize,
    local_date: usize,
    at_ms: usize,
    local_dow: usize,
    local_hour: usize,
    utc_offset_minutes: usize,
    heard_album_id: usize,
    recording_id: usize,
    source_item_id: usize,
}

impl CountedCols {
    fn from_stmt(stmt: &rusqlite::Statement<'_>) -> Result<Self, Error> {
        Ok(Self {
            pe_id: stmt.column_index("pe_id")?,
            local_date: stmt.column_index("local_date")?,
            at_ms: stmt.column_index("at_ms")?,
            local_dow: stmt.column_index("local_dow")?,
            local_hour: stmt.column_index("local_hour")?,
            utc_offset_minutes: stmt.column_index("utc_offset_minutes")?,
            heard_album_id: stmt.column_index("heard_album_id")?,
            recording_id: stmt.column_index("recording_id")?,
            source_item_id: stmt.column_index("source_item_id")?,
        })
    }
}

/// Streams counted plays matching `scope` and `filter` through indexed seeks.
pub(crate) fn for_each_counted_play(
    connection: &Connection,
    listener: i64,
    scope: PlayScope<'_>,
    filter: CountedFilter,
    mut on_play: impl FnMut(CountedPlay) -> Result<(), Error>,
) -> Result<(), Error> {
    let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
    let mut drain = |cols: &CountedCols,
                     mut rows: rusqlite::Rows<'_>,
                     mut seen: Option<&mut FastHashSet<i64>>|
     -> Result<(), Error> {
        while let Some(row) = rows.next()? {
            let id: i64 = row.get(cols.pe_id)?;
            if seen.as_deref_mut().is_some_and(|s| !s.insert(id)) {
                continue;
            }
            let local_hour: Option<i64> = row.get(cols.local_hour)?;
            let local_dow: Option<i64> = if filter.when.is_some() {
                row.get(cols.local_dow)?
            } else {
                None
            };
            let Some(disposition) = filter.classify_cols(
                row.get(cols.at_ms)?,
                row.get(cols.local_date)?,
                local_dow,
                local_hour,
            ) else {
                continue;
            };
            on_play(CountedPlay {
                id,
                disposition,
                local_hour,
                utc_offset_minutes: row.get(cols.utc_offset_minutes)?,
                heard_album_id: row.get(cols.heard_album_id)?,
                recording_id: row.get(cols.recording_id)?,
                source_item_id: row.get(cols.source_item_id)?,
            })?;
        }
        Ok(())
    };
    match scope {
        PlayScope::All => {
            if filter.dated_only() {
                let mut stmt = connection.prepare_cached(DATED_PLAYS_RANGE)?;
                let cols = CountedCols::from_stmt(&stmt)?;
                drain(&cols, stmt.query((listener, lo, hi))?, None)?;
            } else {
                let mut stmt = connection.prepare_cached(COUNTED_PLAYS_ALL)?;
                let cols = CountedCols::from_stmt(&stmt)?;
                drain(&cols, stmt.query([listener])?, None)?;
            }
        }
        PlayScope::Artists(ids) | PlayScope::Albums(ids) => {
            let is_artist = matches!(scope, PlayScope::Artists(_));
            let mut seen = FastHashSet::default();
            let sql = match (is_artist, filter.dated_only()) {
                (true, true) => ARTIST_SCOPED_PLAYS_DATED,
                (true, false) => ARTIST_SCOPED_PLAYS_ALL,
                (false, true) => ALBUM_SCOPED_PLAYS_DATED,
                (false, false) => ALBUM_SCOPED_PLAYS_ALL,
            };
            let mut stmt = connection.prepare_cached(sql)?;
            let cols = CountedCols::from_stmt(&stmt)?;
            for &hid in ids {
                let rows = if filter.dated_only() {
                    stmt.query((listener, hid, lo, hi))?
                } else {
                    stmt.query((listener, hid))?
                };
                drain(&cols, rows, is_artist.then_some(&mut seen))?;
            }
        }
        PlayScope::Recording(cid) => {
            let rec_ids = recording_family(connection, cid)?;
            let mut stmt = connection.prepare_cached(RECORDING_SCOPED_PLAYS)?;
            let cols = CountedCols::from_stmt(&stmt)?;
            for rid in rec_ids {
                drain(&cols, stmt.query((listener, rid))?, None)?;
            }
        }
    }
    Ok(())
}

/// Resolves a recording ID through `entity_successor`, caching hits in `cache`.
pub(crate) fn canonical_recording(
    connection: &Connection,
    cache: &mut HashMap<i64, i64>,
    rec: i64,
) -> Result<i64, Error> {
    if let Some(&cid) = cache.get(&rec) {
        return Ok(cid);
    }
    let cid = connection
        .prepare_cached("SELECT successor_id AS sid FROM entity_successor WHERE entity_id = ?1")?
        .query_row([rec], |row| row.get("sid"))
        .optional()?
        .unwrap_or(rec);
    cache.insert(rec, cid);
    Ok(cid)
}

/// Resolved identity of one unbound play's song (normalized title + primary artist).
pub(crate) struct UnboundSongInfo {
    pub(crate) title_key: String,
    pub(crate) raw_title: String,
    pub(crate) artist_key: String,
}

/// Lazily cached resolver for unbound play titles and primary artists, shared
/// across `history.songs`, `history.span`, and `history.plays`.
#[derive(Default)]
pub(crate) struct UnboundSongResolver {
    queued_titles: HashMap<TrackId, Option<String>>,
    artist_keys: HashMap<i64, String>,
}

impl UnboundSongResolver {
    /// Returns `(raw_title, title_key)` for an unbound play, or `None` if it
    /// has no non-empty title.
    pub(crate) fn title(
        &mut self,
        connection: &Connection,
        play_id: i64,
    ) -> Result<Option<(String, String)>, Error> {
        let Some(raw) = unbound_play_title(connection, play_id, &mut self.queued_titles)? else {
            return Ok(None);
        };
        let tkey = title_key(&raw);
        Ok((!tkey.is_empty()).then_some((raw, tkey)))
    }

    /// Whether `play_id` belongs to the unbound song `(artists, title_key)` by
    /// matching both normalized title and primary credited artist, mirroring
    /// how `history.songs` groups unbound plays.
    pub(crate) fn matches_subject(
        &mut self,
        connection: &Connection,
        play_id: i64,
        artists: &[i64],
        title_key: &str,
    ) -> Result<bool, Error> {
        let Some((_, key)) = self.title(connection, play_id)? else {
            return Ok(false);
        };
        if key != title_key {
            return Ok(false);
        }
        Ok(primary_artist_row(connection, play_id)?.is_some_and(|row| artists.contains(&row)))
    }

    /// Resolves an unbound play's title and primary artist identity using
    /// keyed primary-key lookups rather than scanning `heard_artist`.
    pub(crate) fn resolve(
        &mut self,
        connection: &Connection,
        play_id: i64,
    ) -> Result<Option<UnboundSongInfo>, Error> {
        let Some((raw_title, title_key)) = self.title(connection, play_id)? else {
            return Ok(None);
        };
        let artist_key = match primary_artist_row(connection, play_id)? {
            Some(row) => {
                if let Some(cached) = self.artist_keys.get(&row) {
                    cached.clone()
                } else {
                    let resolved = connection
                        .prepare_cached(HEARD_ARTIST_KEY_BY_ID)?
                        .query_row([row], |r| {
                            Ok((
                                r.get::<_, Option<String>>("nkey")?,
                                r.get::<_, Option<String>>("cname")?,
                            ))
                        })
                        .optional()?
                        .map(|(nkey, cname)| match cname {
                            Some(name) => artist_key(&name),
                            None => nkey.unwrap_or_default(),
                        })
                        .unwrap_or_default();
                    self.artist_keys.insert(row, resolved.clone());
                    resolved
                }
            }
            None => String::new(),
        };
        Ok(Some(UnboundSongInfo {
            title_key,
            raw_title,
            artist_key,
        }))
    }
}

/// First-credited `heard_artist_id` (lowest `play_event_artist.id`) for `play_id`.
pub(crate) fn primary_artist_row(
    connection: &Connection,
    play_id: i64,
) -> Result<Option<i64>, Error> {
    let mut stmt = connection.prepare_cached(PLAY_ARTISTS_LOOKUP)?;
    let mut links = stmt.query([play_id])?;
    let mut primary: Option<(i64, i64)> = None;
    while let Some(link) = links.next()? {
        let pair = (link.get("link_id")?, link.get("artist_row")?);
        if primary.is_none_or(|best| pair.0 < best.0) {
            primary = Some(pair);
        }
    }
    Ok(primary.map(|(_, row)| row))
}

/// Picks the most-played spelling from `(title, count)` pairs, breaking ties
/// alphabetically.
fn pick_best_spelling<'a>(iter: impl IntoIterator<Item = (&'a str, u64)>) -> String {
    let mut best: Option<(&'a str, u64)> = None;
    for (title, count) in iter {
        if best.is_none_or(|(bt, bc)| count > bc || (count == bc && title < bt)) {
            best = Some((title, count));
        }
    }
    best.map(|(t, _)| t.to_owned()).unwrap_or_default()
}

/// Most-played spelling, breaking ties alphabetically.
pub(crate) fn best_spelling(spellings: &HashMap<String, u64>) -> String {
    pick_best_spelling(
        spellings
            .iter()
            .map(|(title, &count)| (title.as_str(), count)),
    )
}

/// What a History list holds of one entry as it is ordered: its tally, the
/// key it is ordered by after that, and a number that tells two apart.
struct Listed<T> {
    item: T,
    title_key: String,
    artist_key: String,
    tie: i64,
    tally: Tally,
}

/// Primary-order rank key shared by [`page`] and [`select_ranked_window`] so
/// top-K selection and final page ordering can never drift apart.
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd)]
enum TallyRank {
    Plays(std::cmp::Reverse<u64>),
    Days(std::cmp::Reverse<usize>, std::cmp::Reverse<u64>),
    // An entry with no date goes last either way.
    First(bool, Option<i64>),
    Last(bool, std::cmp::Reverse<Option<i64>>),
}

impl TallyRank {
    fn of(tally: &Tally, order: HeardOrder) -> Self {
        match order {
            HeardOrder::Plays => Self::Plays(std::cmp::Reverse(tally.plays)),
            HeardOrder::Days => Self::Days(
                std::cmp::Reverse(tally.days.len()),
                std::cmp::Reverse(tally.plays),
            ),
            HeardOrder::First => Self::First(tally.first.is_none(), tally.first),
            HeardOrder::Last => Self::Last(tally.last.is_none(), std::cmp::Reverse(tally.last)),
        }
    }
}

/// Orders the entries as asked, keeps the page asked for, and says how
/// many entries there are with a play that counts.
fn page<T>(mut rows: Vec<Listed<T>>, params: &HeardListParams) -> (Vec<Listed<T>>, u64) {
    rows.retain(|row| row.tally.plays > 0);
    let total = rows.len() as u64;
    let order = params.order.unwrap_or_default();
    rows.sort_by(|a, b| {
        TallyRank::of(&a.tally, order)
            .cmp(&TallyRank::of(&b.tally, order))
            .then_with(|| {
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
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_HEARD) as usize;
    let rows = rows
        .into_iter()
        .skip(params.offset.unwrap_or(0) as usize)
        .take(limit)
        .collect();
    (rows, total)
}

/// The library revision.
pub(crate) fn revision(connection: &Connection) -> Result<u64, Error> {
    let rev: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get("rev")
        })?;
    Ok(u64::try_from(rev).unwrap_or(0))
}

/// Resolved metadata for a `heard_album` row (library record or unbound name).
#[derive(Clone)]
pub(crate) struct ResolvedAlbum {
    pub(crate) canonical_group: Option<i64>,
    pub(crate) release_group_id: Option<ReleaseGroupId>,
    /// For an album that is not in the library, the row of the artist it is
    /// under, and the library's artist that is, as canonical.
    pub(crate) heard_artist_id: Option<i64>,
    pub(crate) canonical_artist: Option<i64>,
    /// The album's artist, whether or not they have a play on it. An answer
    /// takes it only once checked, from [`hydrate_album_art_and_artists`] for a
    /// library album and [`unowned_album_artists`] for another.
    pub(crate) artist_subject: Option<HistorySubject>,
    pub(crate) artist_key: String,
    pub(crate) key: String,
    pub(crate) artist_name: String,
    pub(crate) name: String,
    pub(crate) image_id: Option<ImageId>,
    pub(crate) dominant_color: Option<DominantColor>,
}

impl ResolvedAlbum {
    /// Canonical History reference (library `ref` when linked, else `(artistKey, key)`).
    pub(crate) fn subject(&self) -> HistorySubject {
        match self.release_group_id {
            Some(id) => HistorySubject::album_group(id),
            None => HistorySubject::album_keys(self.artist_key.clone(), self.key.clone()),
        }
    }
}

/// Page-hydrated artwork and verified credited artist for one library
/// `release_group`.
pub(crate) struct AlbumPageHydration {
    pub(crate) release_group_id: ReleaseGroupId,
    pub(crate) name: String,
    pub(crate) artist_name: String,
    pub(crate) image_id: Option<ImageId>,
    pub(crate) dominant_color: Option<DominantColor>,
    pub(crate) artist_subject: Option<HistorySubject>,
}

/// Hydrates a set of `heard_album.id`s for a page of songs, applying the exact
/// `HeardAlbum.artistSubject` verification (`hydrate_album_art_and_artists` and
/// `unowned_album_artists`) to every album on the page.
pub(crate) fn resolve_heard_albums_for_songs(
    connection: &Connection,
    listener: i64,
    heard_album_ids: &BTreeSet<i64>,
) -> Result<HashMap<i64, ResolvedAlbum>, Error> {
    let mut meta = resolve_heard_albums_meta(connection, heard_album_ids)?;
    let mut group_hids: HashMap<i64, Vec<i64>> = HashMap::new();
    for (&hid, info) in &meta {
        if let Some(gid) = info.canonical_group {
            group_hids.entry(gid).or_default().push(hid);
        }
    }
    if !group_hids.is_empty() {
        let gids: Vec<i64> = group_hids.keys().copied().collect();
        let gjson = serde_json::to_string(&gids)?;
        let mut stmt = connection.prepare_cached(HEARD_ALBUMS_BY_GROUPS)?;
        let mut rows = stmt.query([&gjson])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get("hid")?;
            let gid: i64 = row.get("gid")?;
            let list = group_hids.entry(gid).or_default();
            if !list.contains(&hid) {
                list.push(hid);
            }
        }
        let hydrated = hydrate_album_art_and_artists(connection, listener, &group_hids)?;
        for info in meta.values_mut() {
            if let Some(gid) = info.canonical_group
                && let Some(h) = hydrated.get(&gid)
            {
                info.artist_subject = h.artist_subject.clone();
                if !h.artist_name.is_empty() {
                    info.artist_name = h.artist_name.clone();
                }
            }
        }
    }
    let mut unowned = unowned_album_artists(
        connection,
        listener,
        meta.iter().map(|(&id, info)| (id, info)),
    )?;
    for (id, info) in &mut meta {
        if info.canonical_group.is_none() {
            info.artist_subject = unowned.remove(id);
        }
    }
    Ok(meta)
}

/// Hydrates a set of `heard_album.id`s into their resolved library or unbound
/// identities for sorting/merging without joining `image` or decoding colours.
pub(crate) fn resolve_heard_albums_index(
    connection: &Connection,
    heard_album_ids: &BTreeSet<i64>,
) -> Result<HashMap<i64, ResolvedAlbum>, Error> {
    resolve_heard_albums_inner(connection, heard_album_ids, false)
}

/// Hydrates a set of `heard_album.id`s into their resolved library or unbound
/// identities including cover art and stored colour (used by already
/// page-scoped callers: `history.songs`, `history.plays`, and `history.span`
/// series).
pub(crate) fn resolve_heard_albums_meta(
    connection: &Connection,
    heard_album_ids: &BTreeSet<i64>,
) -> Result<HashMap<i64, ResolvedAlbum>, Error> {
    resolve_heard_albums_inner(connection, heard_album_ids, true)
}

fn resolve_heard_albums_inner(
    connection: &Connection,
    heard_album_ids: &BTreeSet<i64>,
    with_art: bool,
) -> Result<HashMap<i64, ResolvedAlbum>, Error> {
    if heard_album_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json = serde_json::to_string(&heard_album_ids.iter().copied().collect::<Vec<_>>())?;
    let mut stmt = connection.prepare_cached(
        "SELECT h.id AS hid,
                coalesce(sg.successor_id, h.release_group_id, h.library_group_id) AS gid,
                h.heard_artist_id AS ha_id,
                h.name_key AS nkey, h.name AS nname,
                ha.name_key AS akey, ha.name AS aname,
                ca.id AS cid, ca.public_uuid AS cuuid, ca.display_name AS cname
         FROM heard_album h
         LEFT JOIN entity_successor sg
           ON sg.entity_id = coalesce(h.release_group_id, h.library_group_id)
         LEFT JOIN heard_artist ha ON ha.id = h.heard_artist_id
         LEFT JOIN entity_successor sa ON sa.entity_id = ha.library_artist_id
         LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, ha.library_artist_id)
         WHERE h.id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut group_links: Vec<(i64, i64)> = Vec::new();
    let mut groups: BTreeSet<i64> = BTreeSet::new();
    let mut out: HashMap<i64, ResolvedAlbum> = HashMap::new();
    let mut rows = stmt.query([json])?;
    while let Some(row) = rows.next()? {
        let hid: i64 = row.get("hid")?;
        if let Some(gid) = row.get::<_, Option<i64>>("gid")? {
            group_links.push((hid, gid));
            groups.insert(gid);
            continue;
        }
        let ha_id: Option<i64> = row.get("ha_id")?;
        let akey: String = row.get::<_, Option<String>>("akey")?.unwrap_or_default();
        let spelled: String = row.get::<_, Option<String>>("aname")?.unwrap_or_default();
        let artist_name = row.get::<_, Option<String>>("cname")?.unwrap_or(spelled);
        let artist_id: Option<ArtistId> = row
            .get::<_, Option<[u8; 16]>>("cuuid")?
            .map(|b| Id::from_bytes(b).into());
        let artist_subject = if let Some(id) = artist_id {
            Some(HistorySubject::artist_id(id))
        } else {
            unbound_artist_subject(&akey)
        };
        let key: String = row.get::<_, Option<String>>("nkey")?.unwrap_or_default();
        let name: String = row.get::<_, Option<String>>("nname")?.unwrap_or_default();
        if !is_unbound_pair_identity(&akey, &key) {
            continue;
        }
        out.insert(
            hid,
            ResolvedAlbum {
                canonical_group: None,
                release_group_id: None,
                heard_artist_id: ha_id,
                canonical_artist: row.get("cid")?,
                artist_subject,
                artist_key: akey,
                key,
                artist_name,
                name,
                image_id: None,
                dominant_color: None,
            },
        );
    }
    if !groups.is_empty() {
        let sql = if with_art {
            "SELECT rg.id AS gid, rg.public_uuid AS guuid, shown.display_title AS title,
                    credit.display_text AS credit_text,
                    first.public_uuid AS first_uuid, first.display_name AS first_artist,
                    img.public_uuid AS img_uuid, img.dominant_color AS img_color
             FROM release_group rg
             LEFT JOIN release shown ON shown.id = coalesce(rg.display_release_id,
               (SELECT r.id FROM release r WHERE r.release_group_id = rg.id
                  AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
                ORDER BY r.id LIMIT 1))
             LEFT JOIN artist_credit credit ON credit.id = shown.display_artist_credit_id
             LEFT JOIN artist first ON first.id = (
               SELECT coalesce(sa.successor_id, acn.artist_id) FROM artist_credit_name acn
               LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
               WHERE acn.artist_credit_id = shown.display_artist_credit_id
               ORDER BY acn.position LIMIT 1)
             LEFT JOIN artwork_display ad
               ON ad.subject_kind = 'album_cover' AND ad.entity_id = shown.id
             LEFT JOIN image img ON img.id = CASE WHEN ad.override_own = 1 THEN ad.image_id
               ELSE coalesce(shown.display_image_id, ad.image_id) END
             WHERE rg.id IN (SELECT value FROM json_each(?1))"
        } else {
            "SELECT rg.id AS gid, rg.public_uuid AS guuid, shown.display_title AS title,
                    credit.display_text AS credit_text,
                    NULL AS first_uuid, first.display_name AS first_artist,
                    NULL AS img_uuid, NULL AS img_color
             FROM release_group rg
             LEFT JOIN release shown ON shown.id = coalesce(rg.display_release_id,
               (SELECT r.id FROM release r WHERE r.release_group_id = rg.id
                  AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
                ORDER BY r.id LIMIT 1))
             LEFT JOIN artist_credit credit ON credit.id = shown.display_artist_credit_id
             LEFT JOIN artist first ON first.id = (
               SELECT coalesce(sa.successor_id, acn.artist_id) FROM artist_credit_name acn
               LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
               WHERE acn.artist_credit_id = shown.display_artist_credit_id
               ORDER BY acn.position LIMIT 1)
             WHERE rg.id IN (SELECT value FROM json_each(?1))"
        };
        let mut record = connection.prepare_cached(sql)?;
        let gjson = serde_json::to_string(&groups.iter().copied().collect::<Vec<_>>())?;
        let mut by_group: HashMap<i64, ResolvedAlbum> = HashMap::new();
        let mut grows = record.query([gjson])?;
        while let Some(row) = grows.next()? {
            let gid: i64 = row.get("gid")?;
            let id = Id::from_bytes(row.get("guuid")?).into();
            let name = row.get::<_, Option<String>>("title")?.unwrap_or_default();
            let artist_name = row
                .get::<_, Option<String>>("credit_text")?
                .unwrap_or_default();
            let first: Option<String> = row.get("first_artist")?;
            let first_id: Option<ArtistId> = row
                .get::<_, Option<[u8; 16]>>("first_uuid")?
                .map(|b| Id::from_bytes(b).into());
            let akey = artist_key(first.as_deref().unwrap_or(&artist_name));
            let artist_subject = if !with_art {
                None
            } else if let Some(aid) = first_id {
                Some(HistorySubject::artist_id(aid))
            } else if !akey.is_empty() {
                Some(HistorySubject::artist_key(akey.clone()))
            } else {
                None
            };
            let key = album_key(&name);
            let image_id: Option<ImageId> = row
                .get::<_, Option<[u8; 16]>>("img_uuid")?
                .map(|b| Id::from_bytes(b).into());
            let dominant_color =
                image_id.and_then(|_| decode_dominant_color(row.get("img_color").ok().flatten()));
            by_group.insert(
                gid,
                ResolvedAlbum {
                    canonical_group: Some(gid),
                    release_group_id: Some(id),
                    heard_artist_id: None,
                    canonical_artist: None,
                    artist_subject,
                    artist_key: akey,
                    key,
                    artist_name,
                    name,
                    image_id,
                    dominant_color,
                },
            );
        }
        for (hid, gid) in group_links {
            if let Some(resolved) = by_group.get(&gid) {
                out.insert(hid, resolved.clone());
            }
        }
    }
    Ok(out)
}

/// Hydrates page-scoped cover art, stored dominant colour, and verified
/// credited `artistSubject` for the library release groups on a returned page
/// of `history.albums` or winning buckets of `history.span(top: { kind: "albums" })`.
///
/// For a library album, `artistSubject` is emitted only when the album's
/// first-credited artist actually has at least one counted play on that album
/// for `listener`; compilations and re-credited records whose album artist has
/// no plays on them omit `artistSubject` while keeping `artistName` and
/// `subject`.
pub(crate) fn hydrate_album_art_and_artists(
    connection: &Connection,
    listener: i64,
    group_hids: &HashMap<i64, Vec<i64>>,
) -> Result<HashMap<i64, AlbumPageHydration>, Error> {
    if group_hids.is_empty() {
        return Ok(HashMap::new());
    }
    let gids: Vec<i64> = group_hids.keys().copied().collect();
    let gjson = serde_json::to_string(&gids)?;
    struct RawGroup {
        gid: i64,
        release_group_id: ReleaseGroupId,
        name: String,
        artist_name: String,
        first_cid: Option<i64>,
        first_uuid: Option<ArtistId>,
        fallback_key: String,
        image_id: Option<ImageId>,
        dominant_color: Option<DominantColor>,
    }
    let mut raw_groups: Vec<RawGroup> = Vec::with_capacity(gids.len());
    let mut cids_needed: BTreeSet<i64> = BTreeSet::new();
    let mut keys_needed: BTreeSet<String> = BTreeSet::new();
    {
        let mut stmt = connection.prepare_cached(ALBUM_PAGE_ART_AND_ARTIST)?;
        let mut rows = stmt.query([&gjson])?;
        while let Some(row) = rows.next()? {
            let gid: i64 = row.get("gid")?;
            let release_group_id: ReleaseGroupId = Id::from_bytes(row.get("guuid")?).into();
            let name = row.get::<_, Option<String>>("title")?.unwrap_or_default();
            let first_cid: Option<i64> = row.get("first_cid")?;
            let first_uuid: Option<ArtistId> = row
                .get::<_, Option<[u8; 16]>>("first_uuid")?
                .map(|b| Id::from_bytes(b).into());
            let first_artist: Option<String> = row.get("first_artist")?;
            let credit_text = row
                .get::<_, Option<String>>("credit_text")?
                .unwrap_or_default();
            let fallback_key = if first_cid.is_none() {
                artist_key(first_artist.as_deref().unwrap_or(&credit_text))
            } else {
                String::new()
            };
            if let Some(cid) = first_cid {
                cids_needed.insert(cid);
            } else if !fallback_key.is_empty() {
                keys_needed.insert(fallback_key.clone());
            }
            let image_id: Option<ImageId> = row
                .get::<_, Option<[u8; 16]>>("img_uuid")?
                .map(|b| Id::from_bytes(b).into());
            let dominant_color =
                image_id.and_then(|_| decode_dominant_color(row.get("img_color").ok().flatten()));
            raw_groups.push(RawGroup {
                gid,
                release_group_id,
                name,
                artist_name: credit_text,
                first_cid,
                first_uuid,
                fallback_key,
                image_id,
                dominant_color,
            });
        }
    }

    let cid_vec: Vec<i64> = cids_needed.into_iter().collect();
    let ha_by_cid = load_heard_artist_ids_for_canonical(connection, &cid_vec)?;
    let mut ha_by_key: HashMap<String, i64> = HashMap::new();
    if !keys_needed.is_empty() {
        let keys_vec: Vec<String> = keys_needed.into_iter().collect();
        let keys_json = serde_json::to_string(&keys_vec)?;
        let mut stmt = connection.prepare_cached(HEARD_ARTISTS_BY_KEYS_BATCH)?;
        let mut rows = stmt.query([&keys_json])?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get("hid")?;
            let nkey: String = row.get("nkey")?;
            ha_by_key.insert(nkey, hid);
        }
    }

    let mut has_play_stmt = connection.prepare_cached(ALBUM_ARTIST_HAS_PLAY)?;
    let mut by_artist_key_stmt = connection.prepare_cached(HEARD_ALBUM_BY_ARTIST_AND_KEY)?;
    let mut out: HashMap<i64, AlbumPageHydration> = HashMap::with_capacity(raw_groups.len());
    for g in raw_groups {
        let album_hids = group_hids.get(&g.gid).map_or(&[][..], Vec::as_slice);
        let artist_subject = if let (Some(cid), Some(aid)) = (g.first_cid, g.first_uuid) {
            let ha_ids = ha_by_cid.get(&cid).map_or(&[][..], Vec::as_slice);
            let mut found = false;
            'check_cid: for &album_hid in album_hids {
                for &artist_hid in ha_ids {
                    if has_play_stmt
                        .query_row((listener, album_hid, artist_hid), |_| Ok(()))
                        .optional()?
                        .is_some()
                    {
                        found = true;
                        break 'check_cid;
                    }
                }
            }
            if !found && !album_hids.is_empty() {
                let akey = album_key(&g.name);
                if !akey.is_empty() {
                    for &artist_hid in ha_ids {
                        if let Some(extra_hid) = by_artist_key_stmt
                            .query_row((artist_hid, akey.as_str(), g.gid), |row| {
                                row.get::<_, i64>("hid")
                            })
                            .optional()?
                            && !album_hids.contains(&extra_hid)
                            && has_play_stmt
                                .query_row((listener, extra_hid, artist_hid), |_| Ok(()))
                                .optional()?
                                .is_some()
                        {
                            found = true;
                            break;
                        }
                    }
                }
            }
            found.then(|| HistorySubject::artist_id(aid))
        } else if let Some(&artist_hid) = (!g.fallback_key.is_empty())
            .then(|| ha_by_key.get(&g.fallback_key))
            .flatten()
        {
            let mut found = false;
            for &album_hid in album_hids {
                if has_play_stmt
                    .query_row((listener, album_hid, artist_hid), |_| Ok(()))
                    .optional()?
                    .is_some()
                {
                    found = true;
                    break;
                }
            }
            found.then(|| HistorySubject::artist_key(g.fallback_key))
        } else {
            None
        };
        out.insert(
            g.gid,
            AlbumPageHydration {
                release_group_id: g.release_group_id,
                name: g.name,
                artist_name: g.artist_name,
                image_id: g.image_id,
                dominant_color: g.dominant_color,
                artist_subject,
            },
        );
    }
    Ok(out)
}

/// The artist of each of these albums that is not in the library, by the
/// album's `heard_album.id`, where that artist has a counted play on it for
/// `listener`. The name an album is under may have none: a play can be bound to
/// a song that credits someone else.
pub(crate) fn unowned_album_artists<'a>(
    connection: &Connection,
    listener: i64,
    albums: impl IntoIterator<Item = (i64, &'a ResolvedAlbum)>,
) -> Result<HashMap<i64, HistorySubject>, Error> {
    let albums: Vec<(i64, &ResolvedAlbum)> = albums
        .into_iter()
        .filter(|(_, info)| info.canonical_group.is_none())
        .collect();
    let canonical: Vec<i64> = albums
        .iter()
        .filter_map(|(_, info)| info.canonical_artist)
        .collect();
    let rows_of = load_heard_artist_ids_for_canonical(connection, &canonical)?;
    let mut has_play = connection.prepare_cached(ALBUM_ARTIST_HAS_PLAY)?;
    let mut out = HashMap::with_capacity(albums.len());
    for (album, info) in albums {
        let Some(subject) = &info.artist_subject else {
            continue;
        };
        let linked = info.canonical_artist.and_then(|id| rows_of.get(&id));
        for artist in info
            .heard_artist_id
            .iter()
            .chain(linked.into_iter().flatten())
        {
            if has_play.exists((listener, album, artist))? {
                out.insert(album, subject.clone());
                break;
            }
        }
    }
    Ok(out)
}

/// Parsed list scope: counted-play date/when filter and optional resolved subject.
struct HeardScope {
    filter: CountedFilter,
    subject: Option<ResolvedSubject>,
}

/// Request-only shape validation for [`HistorySubject`], independent of
/// library or listener state. Existence of library IDs stays in
/// [`resolve_subject`] inside a snapshot.
pub(crate) fn validate_subject_shape(subject: &HistorySubject) -> Result<(), Error> {
    match subject {
        HistorySubject::Artist {
            artist_id: Some(_),
            key: None,
        } => Ok(()),
        HistorySubject::Artist {
            artist_id: None,
            key: Some(key),
        } => {
            if !is_unbound_artist_identity(key) {
                return Err(Error::Invalid("artist key must not be empty"));
            }
            Ok(())
        }
        HistorySubject::Artist { .. } => Err(Error::Invalid(
            "name the artist by its ID or by its key, and not both",
        )),
        HistorySubject::Album {
            album: Some(_),
            artist_key: None,
            key: None,
        } => Ok(()),
        HistorySubject::Album {
            album: None,
            artist_key: Some(akey),
            key: Some(key),
        } => {
            if !is_unbound_pair_identity(akey, key) {
                return Err(Error::Invalid("album keys must not be empty"));
            }
            Ok(())
        }
        HistorySubject::Album { .. } => Err(Error::Invalid(
            "name the album by its ref, or by its artist's key and its own",
        )),
        HistorySubject::Song {
            recording_id: Some(_),
            artist_key: None,
            title_key: None,
        } => Ok(()),
        HistorySubject::Song {
            recording_id: None,
            artist_key: Some(akey),
            title_key: Some(tkey),
        } => {
            if !is_unbound_pair_identity(akey, tkey) {
                return Err(Error::Invalid("song keys must not be empty"));
            }
            Ok(())
        }
        HistorySubject::Song { .. } => Err(Error::Invalid(
            "name the song by its recordingId, or by its artistKey and titleKey",
        )),
    }
}

/// Request-only validated fields for a [`HeardListParams`] read.
struct ValidatedHeardRequest {
    from: Option<i64>,
    to: Option<i64>,
    when: Option<WhenFilter>,
}

/// Pure request-only validation for `history.artists`, `history.albums`, and
/// `history.songs`, run before any listener, snapshot, or library read.
fn validate_heard_list_request(
    params: &HeardListParams,
    check_song_limit: bool,
) -> Result<ValidatedHeardRequest, Error> {
    if check_song_limit
        && let Some(limit) = params.limit
        && (limit == 0 || limit > MAX_SONGS)
    {
        return Err(Error::Invalid("limit must be between 1 and 500"));
    }
    let scope = params.scope.as_ref();
    let (from, to) = parse_date_range(
        scope.and_then(|s| s.from_date.as_deref()),
        scope.and_then(|s| s.to_date.as_deref()),
    )?;
    let when = parse_when(scope.and_then(|s| s.time_of_week.as_ref()))?;
    validate_heard_list_params(params, from, to)?;
    if let Some(subject) = scope.and_then(|s| s.subject.as_ref()) {
        validate_subject_shape(subject)?;
    }
    Ok(ValidatedHeardRequest { from, to, when })
}

/// Pure request-only validation for `history.artists`. Accepts every request
/// valid on pre-v20 (`scope`, `filter`, and `seriesBy` absent) unconditionally.
pub fn validate_history_artists(params: &HeardListParams) -> Result<(), Error> {
    validate_heard_list_request(params, false).map(|_| ())
}

/// Pure request-only validation for `history.albums`. Accepts every request
/// valid on pre-v20 (`scope`, `filter`, and `seriesBy` absent) unconditionally.
pub fn validate_history_albums(params: &HeardListParams) -> Result<(), Error> {
    validate_heard_list_request(params, false).map(|_| ())
}

/// Pure request-only validation for `history.songs`.
pub fn validate_history_songs(params: &HeardListParams) -> Result<(), Error> {
    validate_heard_list_request(params, true).map(|_| ())
}

/// Resolves an already-validated [`HeardListParams`] against the snapshot;
/// returns `Ok(None)` when the valid subject matched no heard rows (empty list)
/// and propagates `Error::NotFound` for missing library IDs.
fn resolve_heard_scope(
    connection: &Connection,
    params: &HeardListParams,
    validated: ValidatedHeardRequest,
    today: Today,
) -> Result<Option<HeardScope>, Error> {
    let subject = match params.scope.as_ref().and_then(|s| s.subject.as_ref()) {
        None => None,
        Some(subject) => match resolve_subject(connection, subject)? {
            ResolvedSubject::Empty => return Ok(None),
            resolved => Some(resolved),
        },
    };
    Ok(Some(HeardScope {
        filter: CountedFilter {
            from: validated.from,
            to: validated.to,
            when: validated.when,
            today,
        },
        subject,
    }))
}

/// Streams counted plays matching `subject` and `filter`.
fn for_each_subject_play(
    connection: &Connection,
    listener: i64,
    subject: Option<&ResolvedSubject>,
    filter: CountedFilter,
    mut on_play: impl FnMut(CountedPlay) -> Result<(), Error>,
) -> Result<(), Error> {
    match subject {
        Some(ResolvedSubject::Empty) => Ok(()),
        None => for_each_counted_play(connection, listener, PlayScope::All, filter, on_play),
        Some(ResolvedSubject::Artists(ids)) => for_each_counted_play(
            connection,
            listener,
            PlayScope::Artists(ids),
            filter,
            on_play,
        ),
        Some(ResolvedSubject::Albums(ids)) => for_each_counted_play(
            connection,
            listener,
            PlayScope::Albums(ids),
            filter,
            on_play,
        ),
        Some(ResolvedSubject::Recording(cid)) => for_each_counted_play(
            connection,
            listener,
            PlayScope::Recording(*cid),
            filter,
            on_play,
        ),
        Some(ResolvedSubject::UnboundSong { artists, title_key }) => {
            let mut unbound = UnboundSongResolver::default();
            for_each_counted_play(
                connection,
                listener,
                PlayScope::Artists(artists),
                filter,
                |play| {
                    if play.recording_id.is_some() {
                        return Ok(());
                    }
                    if unbound.matches_subject(connection, play.id, artists, title_key)? {
                        on_play(play)?;
                    }
                    Ok(())
                },
            )
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum ArtistCanonKey {
    Canonical(i64),
    Named(i64),
}

pub(crate) fn artist_canon_key(hid: i64, info: &ResolvedHeardArtist) -> ArtistCanonKey {
    match info.canonical_artist {
        Some(cid) => ArtistCanonKey::Canonical(cid),
        None => ArtistCanonKey::Named(hid),
    }
}

/// Lazily folds `[not_before_ms, not_after_ms]` windows on undated
/// (`event_at_ms IS NULL`) plays into `stats` using the indexed
/// `UNDATED_*_BOUNDS` query (only called when [`LifetimeStats::needs_undated_bounds`]).
fn apply_undated_keyed_bounds<K: Eq + Hash + Copy>(
    connection: &Connection,
    sql: &str,
    listener: i64,
    from: Option<i64>,
    to: Option<i64>,
    map_hid: impl Fn(i64) -> Option<K>,
    stats: &mut FastHashMap<K, LifetimeStats>,
) -> Result<(), Error> {
    let mut stmt = connection.prepare_cached(sql)?;
    let c_key = stmt.column_index("key_id")?;
    let c_nb = stmt.column_index("nb")?;
    let c_na = stmt.column_index("na")?;
    let mut rows = stmt.query([listener])?;
    while let Some(row) = rows.next()? {
        let hid: i64 = row.get(c_key)?;
        if let Some(key) = map_hid(hid)
            && let Some(lt) = stats.get_mut(&key)
        {
            lt.add_unknown_window(row.get(c_nb)?, row.get(c_na)?, from, to);
        }
    }
    Ok(())
}

/// SQL statements for [`load_keyed_lifetime_stats`].
struct KeyedLifetimeSql {
    by_ids: &'static str,
    all: &'static str,
    undated: &'static str,
}

/// Shared lifetime-stats loader for canonical artist or album keys: uses an
/// indexed `IN` seek (`sql.by_ids`) up to 256 rows and shares
/// [`stream_sorted_tallies`] (`sql.all`) above 256 rows, lazily folding
/// undated counter windows via `sql.undated` only when any play had
/// `event_at_ms IS NULL`.
fn load_keyed_lifetime_stats<K: Eq + Hash + Copy>(
    connection: &Connection,
    listener: i64,
    hid_to_key: &FastHashMap<i64, K>,
    bounds: (Option<i64>, Option<i64>),
    today: Today,
    sql: KeyedLifetimeSql,
) -> Result<
    (
        FastHashMap<K, LifetimeStats>,
        filter_bounds::FilterBoundsLoaded,
    ),
    Error,
> {
    let (from, to) = bounds;
    let mut out: FastHashMap<K, LifetimeStats> = FastHashMap::default();
    if hid_to_key.is_empty() {
        let token = filter_bounds::ensure_keyed(
            connection,
            sql.undated,
            listener,
            from,
            to,
            |hid| hid_to_key.get(&hid).copied(),
            &mut out,
        )?;
        return Ok((out, token));
    }
    if hid_to_key.len() <= 256 {
        let hids: Vec<i64> = hid_to_key.keys().copied().collect();
        let json = serde_json::to_string(&hids)?;
        let mut stmt = connection.prepare_cached(sql.by_ids)?;
        let c_key = stmt.column_index("key_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let mut rows = stmt.query((listener, &json))?;
        while let Some(row) = rows.next()? {
            let hid: i64 = row.get(c_key)?;
            let Some(&key) = hid_to_key.get(&hid) else {
                continue;
            };
            let entry = out.entry(key).or_default();
            entry.add_play_raw(row.get(c_at)?, row.get(c_date)?, from, to, today.now_ms);
        }
    } else {
        let empty = FastHashSet::default();
        stream_sorted_tallies(
            connection,
            sql.all,
            listener,
            bounds,
            today,
            &empty,
            |hid, _, lt, _| {
                if let Some(&key) = hid_to_key.get(&hid) {
                    out.entry(key).or_default().merge(lt);
                }
            },
        )?;
    }
    let token = filter_bounds::ensure_keyed(
        connection,
        sql.undated,
        listener,
        from,
        to,
        |hid| hid_to_key.get(&hid).copied(),
        &mut out,
    )?;
    Ok((out, token))
}

/// Shared per-row [`PeriodPlays`] series loader for canonical artist or album
/// pages (`history.artists` and `history.albums`).
fn load_keyed_series<K: Eq + Hash + Copy>(
    connection: &Connection,
    listener: i64,
    page_keys: &[K],
    scope: (Option<&ResolvedSubject>, CountedFilter, SpanGranularity),
    sql: (&str, &str),
    build_hid_to_slot: impl FnOnce(&FastHashMap<K, usize>) -> FastHashMap<i64, usize>,
    mut on_subject_play: impl FnMut(
        &CountedPlay,
        &FastHashMap<K, usize>,
        &mut [FastHashMap<i64, u64>],
        i64,
    ) -> Result<(), Error>,
) -> Result<Vec<Vec<PeriodPlays>>, Error> {
    let (subject, filter, by) = scope;
    let (sql_simple, sql_with_when) = sql;
    let mut counts: Vec<FastHashMap<i64, u64>> = (0..page_keys.len())
        .map(|_| FastHashMap::default())
        .collect();
    if page_keys.is_empty() {
        return Ok(Vec::new());
    }
    let key_to_slot: FastHashMap<K, usize> = page_keys
        .iter()
        .enumerate()
        .map(|(idx, &k)| (k, idx))
        .collect();
    if let Some(subject) = subject {
        for_each_subject_play(connection, listener, Some(subject), filter, |play| {
            let PlayDisposition::Dated { local_date, .. } = play.disposition else {
                return Ok(());
            };
            let Some(bucket) = span_bucket_key(local_date, play.local_hour, by) else {
                return Ok(());
            };
            on_subject_play(&play, &key_to_slot, &mut counts, bucket)
        })?;
    } else {
        let hid_to_slot = build_hid_to_slot(&key_to_slot);
        if !hid_to_slot.is_empty() {
            let hids: Vec<i64> = hid_to_slot.keys().copied().collect();
            let json = serde_json::to_string(&hids)?;
            let need_cols = filter.when.is_some() || span_needs_hour(by);
            let sql = if need_cols { sql_with_when } else { sql_simple };
            let mut stmt = connection.prepare_cached(sql)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = need_cols
                .then(|| stmt.column_index("local_dow"))
                .transpose()?;
            let c_hour = need_cols
                .then(|| stmt.column_index("local_hour"))
                .transpose()?;
            let mut rows = stmt.query((listener, &json))?;
            while let Some(row) = rows.next()? {
                let hid: i64 = row.get(c_key)?;
                let Some(&slot) = hid_to_slot.get(&hid) else {
                    continue;
                };
                let dow = c_dow.map(|c| row.get(c)).transpose()?.flatten();
                let hour = c_hour.map(|c| row.get(c)).transpose()?.flatten();
                let Some(PlayDisposition::Dated { local_date, .. }) =
                    filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                else {
                    continue;
                };
                if let Some(bucket) = span_bucket_key(local_date, hour, by)
                    && let Some(map) = counts.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }
        }
    }
    Ok(counts
        .iter()
        .map(|map| build_period_plays(map, by))
        .collect())
}

/// Loads all-time [`LifetimeStats`] for a set of canonical artists.
fn load_artist_lifetime_stats(
    connection: &Connection,
    listener: i64,
    resolved: &HashMap<i64, ResolvedHeardArtist>,
    targets: &FastHashSet<ArtistCanonKey>,
    from: Option<i64>,
    to: Option<i64>,
    today: Today,
) -> Result<
    (
        FastHashMap<ArtistCanonKey, LifetimeStats>,
        filter_bounds::FilterBoundsLoaded,
    ),
    Error,
> {
    let mut hid_to_key: FastHashMap<i64, ArtistCanonKey> = FastHashMap::default();
    if !targets.is_empty() {
        for (&hid, info) in resolved {
            let key = artist_canon_key(hid, info);
            if targets.contains(&key) {
                hid_to_key.insert(hid, key);
            }
        }
    }
    load_keyed_lifetime_stats(
        connection,
        listener,
        &hid_to_key,
        (from, to),
        today,
        KeyedLifetimeSql {
            by_ids: ARTIST_LIFETIME_BY_IDS,
            all: ARTIST_TALLIES_ALL,
            undated: UNDATED_ARTIST_BOUNDS,
        },
    )
}

/// Computes per-row [`PeriodPlays`] series only for the returned artist page.
fn load_artist_series(
    connection: &Connection,
    listener: i64,
    resolved: &HashMap<i64, ResolvedHeardArtist>,
    page_keys: &[ArtistCanonKey],
    subject: Option<&ResolvedSubject>,
    filter: CountedFilter,
    by: SpanGranularity,
) -> Result<Vec<Vec<PeriodPlays>>, Error> {
    load_keyed_series(
        connection,
        listener,
        page_keys,
        (subject, filter, by),
        (ARTIST_LIFETIME_BY_IDS, ARTIST_SERIES_BY_IDS),
        |key_to_slot| {
            let mut hid_to_slot = FastHashMap::default();
            for (&hid, info) in resolved {
                if let Some(&slot) = key_to_slot.get(&artist_canon_key(hid, info)) {
                    hid_to_slot.insert(hid, slot);
                }
            }
            hid_to_slot
        },
        |play, key_to_slot, counts, bucket| {
            let mut stmt = connection.prepare_cached(PLAY_ARTISTS_LOOKUP)?;
            let c_row = stmt.column_index("artist_row")?;
            let mut rows = stmt.query([play.id])?;
            while let Some(row) = rows.next()? {
                let ha_id: i64 = row.get(c_row)?;
                if let Some(info) = resolved.get(&ha_id)
                    && let Some(&slot) = key_to_slot.get(&artist_canon_key(ha_id, info))
                    && let Some(map) = counts.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }
            Ok(())
        },
    )
}

/// Every artist heard, as asked. The library's artist gathers the rows of
/// their credit and of the name that is theirs, as canonical.
fn artists(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    validated: ValidatedHeardRequest,
    today: Today,
) -> Result<HeardArtists, Error> {
    let Some(HeardScope { filter, subject }) =
        resolve_heard_scope(connection, params, validated, today)?
    else {
        return Ok(HeardArtists {
            artists: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    let order = params.order.unwrap_or_default();
    let offset = params.offset.unwrap_or(0) as usize;
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_HEARD) as usize;
    let resolved = load_heard_artists(connection)?;
    let is_all_time = subject.is_none() && !filter.dated_only();

    enum ArtistEntry {
        Canonical {
            cid: i64,
            hid: i64,
            tally: CompactTally,
        },
        Named {
            hid: i64,
            tally: CompactTally,
        },
    }

    impl ArtistEntry {
        fn canon_key(&self) -> ArtistCanonKey {
            match *self {
                Self::Canonical { cid, .. } => ArtistCanonKey::Canonical(cid),
                Self::Named { hid, .. } => ArtistCanonKey::Named(hid),
            }
        }
    }

    let mut candidates: Vec<(TallyRank, ArtistEntry)> = Vec::new();
    let mut preloaded_lifetime: Option<FastHashMap<ArtistCanonKey, LifetimeStats>> = None;
    if is_all_time {
        let mut canon_counts: FastHashMap<i64, u32> = FastHashMap::default();
        for info in resolved.values() {
            if let Some(cid) = info.canonical_artist {
                *canon_counts.entry(cid).or_default() += 1;
            }
        }
        let mut needs_days: FastHashSet<i64> = FastHashSet::default();
        for (&hid, info) in &resolved {
            if let Some(cid) = info.canonical_artist
                && canon_counts.get(&cid).copied().unwrap_or(0) > 1
            {
                needs_days.insert(hid);
            }
        }
        let mut merged_canon: FastHashMap<i64, (i64, Tally)> = FastHashMap::default();
        let mut all_lifetime: Option<FastHashMap<ArtistCanonKey, LifetimeStats>> =
            params.filter.map(|_| FastHashMap::default());
        stream_sorted_tallies(
            connection,
            ARTIST_TALLIES_ALL,
            listener,
            (None, None),
            today,
            &needs_days,
            |hid, tally, lt, days| {
                let Some(info) = resolved.get(&hid) else {
                    return;
                };
                if let Some(map) = &mut all_lifetime {
                    map.entry(artist_canon_key(hid, info))
                        .or_default()
                        .merge(lt);
                }
                match info.canonical_artist {
                    Some(cid) if canon_counts.get(&cid).copied().unwrap_or(0) > 1 => {
                        let part = Tally {
                            plays: tally.plays,
                            dated_plays: tally.dated_plays,
                            first: tally.first,
                            last: tally.last,
                            days: days.unwrap_or_default(),
                        };
                        let entry = merged_canon
                            .entry(cid)
                            .or_insert_with(|| (hid, Tally::default()));
                        entry.1.merge(part);
                    }
                    Some(cid) => {
                        candidates.push((
                            tally.rank(order),
                            ArtistEntry::Canonical { cid, hid, tally },
                        ));
                    }
                    None => {
                        candidates.push((tally.rank(order), ArtistEntry::Named { hid, tally }));
                    }
                }
            },
        )?;
        for (cid, (hid, tally)) in merged_canon {
            if tally.plays > 0 {
                let ct = CompactTally::from_tally(&tally);
                candidates.push((
                    ct.rank(order),
                    ArtistEntry::Canonical {
                        cid,
                        hid,
                        tally: ct,
                    },
                ));
            }
        }
        if let (Some(list_filter), Some(mut stats)) = (params.filter, all_lifetime) {
            let bounds = filter_bounds::ensure_keyed(
                connection,
                UNDATED_ARTIST_BOUNDS,
                listener,
                None,
                None,
                |hid| resolved.get(&hid).map(|info| artist_canon_key(hid, info)),
                &mut stats,
            )?;
            candidates.retain(|(_, entry)| {
                stats.get(&entry.canon_key()).is_some_and(|lt| {
                    matches_heard_filter(list_filter, lt, None, None, today.date, bounds)
                })
            });
        }
    } else {
        let tallies: FastHashMap<i64, Tally> = if let Some(subject) = subject.as_ref() {
            let mut by_artist: FastHashMap<i64, Tally> = FastHashMap::default();
            for_each_subject_play(connection, listener, Some(subject), filter, |play| {
                let mut stmt = connection.prepare_cached(PLAY_ARTISTS_LOOKUP)?;
                let c_row = stmt.column_index("artist_row")?;
                let mut rows = stmt.query([play.id])?;
                while let Some(row) = rows.next()? {
                    let ha_id: i64 = row.get(c_row)?;
                    by_artist
                        .entry(ha_id)
                        .or_default()
                        .add_disposition(play.disposition);
                }
                Ok(())
            })?;
            by_artist
        } else {
            let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
            let mut stmt = connection.prepare_cached(DATED_ARTISTS_RANGE)?;
            let c_key = stmt.column_index("key_id")?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_hour = stmt.column_index("local_hour")?;
            let mut rows = stmt.query((listener, lo, hi))?;
            let mut by_artist: FastHashMap<i64, Tally> = FastHashMap::default();
            let need_when = filter.when.is_some();
            while let Some(row) = rows.next()? {
                let (dow, hour) = if need_when {
                    (row.get(c_dow)?, row.get(c_hour)?)
                } else {
                    (None, None)
                };
                if let Some(disposition) =
                    filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                {
                    let ha_id: i64 = row.get(c_key)?;
                    by_artist
                        .entry(ha_id)
                        .or_default()
                        .add_disposition(disposition);
                }
            }
            by_artist
        };
        let mut library: FastHashMap<i64, (i64, Tally)> = FastHashMap::default();
        for (hid, tally) in tallies {
            if tally.plays == 0 {
                continue;
            }
            let Some(info) = resolved.get(&hid) else {
                continue;
            };
            match info.canonical_artist {
                Some(cid) => {
                    let entry = library
                        .entry(cid)
                        .or_insert_with(|| (hid, Tally::default()));
                    if hid < entry.0 {
                        entry.0 = hid;
                    }
                    entry.1.merge(tally);
                }
                None => {
                    let ct = CompactTally::from_tally(&tally);
                    candidates.push((ct.rank(order), ArtistEntry::Named { hid, tally: ct }));
                }
            }
        }
        for (cid, (hid, tally)) in library {
            if tally.plays > 0 {
                let ct = CompactTally::from_tally(&tally);
                candidates.push((
                    ct.rank(order),
                    ArtistEntry::Canonical {
                        cid,
                        hid,
                        tally: ct,
                    },
                ));
            }
        }
        if let Some(list_filter) = params.filter {
            let targets: FastHashSet<ArtistCanonKey> =
                candidates.iter().map(|(_, e)| e.canon_key()).collect();
            let (stats, bounds) = load_artist_lifetime_stats(
                connection,
                listener,
                &resolved,
                &targets,
                filter.from,
                filter.to,
                today,
            )?;
            candidates.retain(|(_, entry)| {
                stats.get(&entry.canon_key()).is_some_and(|lt| {
                    matches_heard_filter(
                        list_filter,
                        lt,
                        filter.from,
                        filter.to,
                        today.date,
                        bounds,
                    )
                })
            });
            preloaded_lifetime = Some(stats);
        }
    }

    let (window, strictly_before, total) = select_ranked_window(candidates, offset, limit);
    if window.is_empty() {
        return Ok(HeardArtists {
            artists: Vec::new(),
            total,
            library_revision: revision(connection)?,
        });
    }
    struct ArtistWindowRow {
        canon_key: ArtistCanonKey,
        canonical: Option<i64>,
        key: String,
        tie: i64,
        tally: CompactTally,
        item: HeardArtist,
    }
    let mut rows: Vec<ArtistWindowRow> = Vec::with_capacity(window.len());
    for entry in window {
        let canon_key = entry.canon_key();
        let (canonical, hid, tie, tally) = match entry {
            ArtistEntry::Canonical { cid, hid, tally } => (Some(cid), hid, cid, tally),
            ArtistEntry::Named { hid, tally } => (None, hid, -hid, tally),
        };
        let Some(info) = resolved.get(&hid) else {
            continue;
        };
        rows.push(ArtistWindowRow {
            canon_key,
            canonical,
            key: info.key.clone(),
            tie,
            tally,
            item: HeardArtist {
                key: info.key.clone(),
                name: info.name.clone(),
                artist_id: info.artist_id,
                subject: info.subject(),
                image_id: None,
                portrait: None,
                dominant_color: None,
                heard: tally.into_heard(),
            },
        });
    }
    rows.sort_by(|a, b| {
        a.tally
            .rank(order)
            .cmp(&b.tally.rank(order))
            .then_with(|| cmp_artist_tie(&a.key, a.tie, &b.key, b.tie))
    });
    let mut page_rows: Vec<ArtistWindowRow> = rows
        .into_iter()
        .skip(offset - strictly_before)
        .take(limit)
        .collect();
    if is_all_time {
        for row in &mut page_rows {
            row.item.heard.lifetime_plays = Some(row.tally.plays);
            row.item.heard.lifetime_first_played_date = row.item.heard.first_played_date.clone();
            row.item.heard.lifetime_last_played_date = row.item.heard.last_played_date.clone();
            row.item.heard.last_played_before_scope = None;
        }
    } else {
        let stats = match preloaded_lifetime {
            Some(s) => s,
            None => {
                let page_targets: FastHashSet<ArtistCanonKey> =
                    page_rows.iter().map(|r| r.canon_key).collect();
                load_artist_lifetime_stats(
                    connection,
                    listener,
                    &resolved,
                    &page_targets,
                    filter.from,
                    filter.to,
                    today,
                )?
                .0
            }
        };
        for row in &mut page_rows {
            if let Some(lt) = stats.get(&row.canon_key) {
                lt.apply_to_heard(&mut row.item.heard);
            }
        }
    }
    if let Some(by) = params.series_by {
        let page_keys: Vec<ArtistCanonKey> = page_rows.iter().map(|r| r.canon_key).collect();
        let all_series = load_artist_series(
            connection,
            listener,
            &resolved,
            &page_keys,
            subject.as_ref(),
            filter,
            by,
        )?;
        for (row, series) in page_rows.iter_mut().zip(all_series) {
            row.item.heard.series = Some(series);
        }
    }
    let page_artist_ids: Vec<i64> = page_rows.iter().filter_map(|r| r.canonical).collect();
    let images = load_artist_images(connection, &page_artist_ids)?;
    Ok(HeardArtists {
        artists: page_rows
            .into_iter()
            .map(|mut row| {
                if let Some(img) = row.canonical.and_then(|cid| images.get(&cid)) {
                    row.item.image_id = Some(img.image_id);
                    row.item.portrait = Some(img.portrait);
                    row.item.dominant_color = img.dominant_color;
                }
                row.item
            })
            .collect(),
        total,
        library_revision: revision(connection)?,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeardAlbumTarget {
    Group(i64),
    Unbound,
}

/// Loads every valid `heard_album.id` mapped to either its canonical
/// `release_group.id` or `Unbound`, skipping rows whose `release_group_id` /
/// `library_group_id` points at a missing `release_group` row (or whose unbound
/// `heard_artist_id` is dangling) so dangling entries are excluded before
/// ranking and `total` computation.
pub(crate) fn load_heard_album_targets(
    connection: &Connection,
) -> Result<FastHashMap<i64, HeardAlbumTarget>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT h.id AS hid,
                coalesce(h.release_group_id, h.library_group_id) AS wanted_gid,
                g.id AS gid,
                h.heard_artist_id AS ha_id,
                a.id AS existing_ha,
                h.name_key AS nkey,
                a.name_key AS akey
         FROM heard_album h
         LEFT JOIN entity_successor sg
           ON sg.entity_id = coalesce(h.release_group_id, h.library_group_id)
         LEFT JOIN release_group g
           ON g.id = coalesce(sg.successor_id, h.release_group_id, h.library_group_id)
         LEFT JOIN heard_artist a ON a.id = h.heard_artist_id",
    )?;
    let c_hid = stmt.column_index("hid")?;
    let c_wanted = stmt.column_index("wanted_gid")?;
    let c_gid = stmt.column_index("gid")?;
    let c_ha = stmt.column_index("ha_id")?;
    let c_ex_ha = stmt.column_index("existing_ha")?;
    let c_nkey = stmt.column_index("nkey")?;
    let c_akey = stmt.column_index("akey")?;
    let mut rows = stmt.query([])?;
    let mut targets: FastHashMap<i64, HeardAlbumTarget> = FastHashMap::default();
    while let Some(row) = rows.next()? {
        let hid: i64 = row.get(c_hid)?;
        let wanted_gid: Option<i64> = row.get(c_wanted)?;
        let gid: Option<i64> = row.get(c_gid)?;
        if let Some(gid) = gid {
            targets.insert(hid, HeardAlbumTarget::Group(gid));
        } else if wanted_gid.is_none() {
            let ha_id: Option<i64> = row.get(c_ha)?;
            let existing_ha: Option<i64> = row.get(c_ex_ha)?;
            let nkey: String = row.get::<_, Option<String>>(c_nkey)?.unwrap_or_default();
            let akey: String = row.get::<_, Option<String>>(c_akey)?.unwrap_or_default();
            if (ha_id.is_none() || existing_ha.is_some()) && is_unbound_pair_identity(&akey, &nkey)
            {
                targets.insert(hid, HeardAlbumTarget::Unbound);
            }
        }
    }
    Ok(targets)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum AlbumCanonKey {
    Group(i64),
    Unbound(i64),
}

/// Loads all-time [`LifetimeStats`] for a set of canonical albums (gathering
/// every `heard_album` row linked to a target release group).
fn load_album_lifetime_stats(
    connection: &Connection,
    listener: i64,
    album_targets: &FastHashMap<i64, HeardAlbumTarget>,
    targets: &FastHashSet<AlbumCanonKey>,
    from: Option<i64>,
    to: Option<i64>,
    today: Today,
) -> Result<
    (
        FastHashMap<AlbumCanonKey, LifetimeStats>,
        filter_bounds::FilterBoundsLoaded,
    ),
    Error,
> {
    let mut hid_to_key: FastHashMap<i64, AlbumCanonKey> = FastHashMap::default();
    if !targets.is_empty() {
        for (&hid, &target) in album_targets {
            if let HeardAlbumTarget::Group(gid) = target {
                let key = AlbumCanonKey::Group(gid);
                if targets.contains(&key) {
                    hid_to_key.insert(hid, key);
                }
            }
        }
        for &key in targets {
            if let AlbumCanonKey::Unbound(hid) = key {
                hid_to_key.insert(hid, key);
            }
        }
    }
    load_keyed_lifetime_stats(
        connection,
        listener,
        &hid_to_key,
        (from, to),
        today,
        KeyedLifetimeSql {
            by_ids: ALBUM_LIFETIME_BY_IDS,
            all: ALBUM_TALLIES_ALL,
            undated: UNDATED_ALBUM_BOUNDS,
        },
    )
}

/// Computes per-row [`PeriodPlays`] series only for the returned album page.
fn load_album_series(
    connection: &Connection,
    listener: i64,
    album_targets: &FastHashMap<i64, HeardAlbumTarget>,
    page_keys: &[AlbumCanonKey],
    subject: Option<&ResolvedSubject>,
    filter: CountedFilter,
    by: SpanGranularity,
) -> Result<Vec<Vec<PeriodPlays>>, Error> {
    load_keyed_series(
        connection,
        listener,
        page_keys,
        (subject, filter, by),
        (ALBUM_LIFETIME_BY_IDS, ALBUM_SERIES_BY_IDS),
        |key_to_slot| {
            let mut hid_to_slot = FastHashMap::default();
            for (&hid, &target) in album_targets {
                if let HeardAlbumTarget::Group(gid) = target
                    && let Some(&slot) = key_to_slot.get(&AlbumCanonKey::Group(gid))
                {
                    hid_to_slot.insert(hid, slot);
                }
            }
            for (slot, &key) in page_keys.iter().enumerate() {
                if let AlbumCanonKey::Unbound(hid) = key {
                    hid_to_slot.insert(hid, slot);
                }
            }
            hid_to_slot
        },
        |play, key_to_slot, counts, bucket| {
            let Some(aid) = play.heard_album_id else {
                return Ok(());
            };
            let key = match album_targets.get(&aid).copied() {
                Some(HeardAlbumTarget::Group(gid)) => AlbumCanonKey::Group(gid),
                Some(HeardAlbumTarget::Unbound) => AlbumCanonKey::Unbound(aid),
                None => return Ok(()),
            };
            if let Some(&slot) = key_to_slot.get(&key)
                && let Some(map) = counts.get_mut(slot)
            {
                *map.entry(bucket).or_default() += 1;
            }
            Ok(())
        },
    )
}

/// Every album heard, as asked. The library's record gathers the rows of
/// plays heard from it and of the names that are it.
fn albums(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    validated: ValidatedHeardRequest,
    today: Today,
) -> Result<HeardAlbums, Error> {
    let Some(HeardScope { filter, subject }) =
        resolve_heard_scope(connection, params, validated, today)?
    else {
        return Ok(HeardAlbums {
            albums: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    let order = params.order.unwrap_or_default();
    let offset = params.offset.unwrap_or(0) as usize;
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_HEARD) as usize;
    let album_targets = match subject.as_ref() {
        Some(ResolvedSubject::Albums(ids)) => {
            let id_set: BTreeSet<i64> = ids.iter().copied().collect();
            let meta = resolve_heard_albums_index(connection, &id_set)?;
            meta.into_iter()
                .map(|(hid, info)| {
                    let target = match info.canonical_group {
                        Some(gid) => HeardAlbumTarget::Group(gid),
                        None => HeardAlbumTarget::Unbound,
                    };
                    (hid, target)
                })
                .collect()
        }
        _ => load_heard_album_targets(connection)?,
    };
    let is_all_time = !filter.dated_only() && subject.is_none();

    enum AlbumCandidate {
        Group {
            gid: i64,
            hids: Vec<i64>,
            tally: CompactTally,
        },
        Unbound {
            hid: i64,
            tally: CompactTally,
        },
    }

    impl AlbumCandidate {
        fn canon_key(&self) -> AlbumCanonKey {
            match *self {
                Self::Group { gid, .. } => AlbumCanonKey::Group(gid),
                Self::Unbound { hid, .. } => AlbumCanonKey::Unbound(hid),
            }
        }
    }

    let mut candidates: Vec<(TallyRank, AlbumCandidate)> = Vec::new();
    let mut preloaded_lifetime: Option<FastHashMap<AlbumCanonKey, LifetimeStats>> = None;
    if is_all_time {
        let mut group_counts: FastHashMap<i64, u32> = FastHashMap::default();
        for &target in album_targets.values() {
            if let HeardAlbumTarget::Group(gid) = target {
                *group_counts.entry(gid).or_default() += 1;
            }
        }
        let mut needs_days: FastHashSet<i64> = FastHashSet::default();
        for (&hid, &target) in &album_targets {
            if let HeardAlbumTarget::Group(gid) = target
                && group_counts.get(&gid).copied().unwrap_or(0) > 1
            {
                needs_days.insert(hid);
            }
        }
        let mut merged_groups: FastHashMap<i64, (Vec<i64>, Tally)> = FastHashMap::default();
        let mut all_lifetime: Option<FastHashMap<AlbumCanonKey, LifetimeStats>> =
            params.filter.map(|_| FastHashMap::default());
        stream_sorted_tallies(
            connection,
            ALBUM_TALLIES_ALL,
            listener,
            (None, None),
            today,
            &needs_days,
            |hid, tally, lt, days| {
                let Some(target) = album_targets.get(&hid).copied() else {
                    return;
                };
                if let Some(map) = &mut all_lifetime {
                    let key = match target {
                        HeardAlbumTarget::Group(gid) => AlbumCanonKey::Group(gid),
                        HeardAlbumTarget::Unbound => AlbumCanonKey::Unbound(hid),
                    };
                    map.entry(key).or_default().merge(lt);
                }
                match target {
                    HeardAlbumTarget::Group(gid)
                        if group_counts.get(&gid).copied().unwrap_or(0) > 1 =>
                    {
                        let part = Tally {
                            plays: tally.plays,
                            dated_plays: tally.dated_plays,
                            first: tally.first,
                            last: tally.last,
                            days: days.unwrap_or_default(),
                        };
                        let entry = merged_groups
                            .entry(gid)
                            .or_insert_with(|| (Vec::new(), Tally::default()));
                        entry.0.push(hid);
                        entry.1.merge(part);
                    }
                    HeardAlbumTarget::Group(gid) => {
                        candidates.push((
                            tally.rank(order),
                            AlbumCandidate::Group {
                                gid,
                                hids: vec![hid],
                                tally,
                            },
                        ));
                    }
                    HeardAlbumTarget::Unbound => {
                        candidates
                            .push((tally.rank(order), AlbumCandidate::Unbound { hid, tally }));
                    }
                }
            },
        )?;
        for (gid, (mut hids, tally)) in merged_groups {
            if tally.plays > 0 {
                hids.sort_unstable();
                let ct = CompactTally::from_tally(&tally);
                candidates.push((
                    ct.rank(order),
                    AlbumCandidate::Group {
                        gid,
                        hids,
                        tally: ct,
                    },
                ));
            }
        }
        if let (Some(list_filter), Some(mut stats)) = (params.filter, all_lifetime) {
            let bounds = filter_bounds::ensure_keyed(
                connection,
                UNDATED_ALBUM_BOUNDS,
                listener,
                None,
                None,
                |hid| {
                    album_targets.get(&hid).copied().map(|t| match t {
                        HeardAlbumTarget::Group(gid) => AlbumCanonKey::Group(gid),
                        HeardAlbumTarget::Unbound => AlbumCanonKey::Unbound(hid),
                    })
                },
                &mut stats,
            )?;
            candidates.retain(|(_, entry)| {
                stats.get(&entry.canon_key()).is_some_and(|lt| {
                    matches_heard_filter(list_filter, lt, None, None, today.date, bounds)
                })
            });
        }
    } else {
        let mut by_album: FastHashMap<i64, Tally> = FastHashMap::default();
        for_each_subject_play(connection, listener, subject.as_ref(), filter, |play| {
            if let Some(album_id) = play.heard_album_id {
                by_album
                    .entry(album_id)
                    .or_default()
                    .add_disposition(play.disposition);
            }
            Ok(())
        })?;
        let mut merged_groups: FastHashMap<i64, (Vec<i64>, Tally)> = FastHashMap::default();
        for (hid, tally) in by_album {
            if tally.plays == 0 {
                continue;
            }
            match album_targets.get(&hid).copied() {
                Some(HeardAlbumTarget::Group(gid)) => {
                    let entry = merged_groups
                        .entry(gid)
                        .or_insert_with(|| (Vec::new(), Tally::default()));
                    entry.0.push(hid);
                    entry.1.merge(tally);
                }
                Some(HeardAlbumTarget::Unbound) => {
                    let ct = CompactTally::from_tally(&tally);
                    candidates.push((ct.rank(order), AlbumCandidate::Unbound { hid, tally: ct }));
                }
                None => {}
            }
        }
        for (gid, (mut hids, tally)) in merged_groups {
            if tally.plays > 0 {
                hids.sort_unstable();
                let ct = CompactTally::from_tally(&tally);
                candidates.push((
                    ct.rank(order),
                    AlbumCandidate::Group {
                        gid,
                        hids,
                        tally: ct,
                    },
                ));
            }
        }
        if let Some(list_filter) = params.filter {
            let targets: FastHashSet<AlbumCanonKey> =
                candidates.iter().map(|(_, e)| e.canon_key()).collect();
            let (stats, bounds) = load_album_lifetime_stats(
                connection,
                listener,
                &album_targets,
                &targets,
                filter.from,
                filter.to,
                today,
            )?;
            candidates.retain(|(_, entry)| {
                stats.get(&entry.canon_key()).is_some_and(|lt| {
                    matches_heard_filter(
                        list_filter,
                        lt,
                        filter.from,
                        filter.to,
                        today.date,
                        bounds,
                    )
                })
            });
            preloaded_lifetime = Some(stats);
        }
    }

    let (window, strictly_before, total) = select_ranked_window(candidates, offset, limit);
    if window.is_empty() {
        return Ok(HeardAlbums {
            albums: Vec::new(),
            total,
            library_revision: revision(connection)?,
        });
    }
    let mut window_hids: BTreeSet<i64> = BTreeSet::new();
    for entry in &window {
        match entry {
            AlbumCandidate::Group { hids, .. } => {
                if let Some(&first) = hids.first() {
                    window_hids.insert(first);
                }
            }
            AlbumCandidate::Unbound { hid, .. } => {
                window_hids.insert(*hid);
            }
        }
    }
    let meta = resolve_heard_albums_index(connection, &window_hids)?;
    struct AlbumWindowRow {
        canon_key: AlbumCanonKey,
        gid: Option<i64>,
        hids: Vec<i64>,
        key: String,
        artist_key: String,
        tie: i64,
        tally: CompactTally,
        item: HeardAlbum,
    }
    let mut rows: Vec<AlbumWindowRow> = Vec::with_capacity(window.len());
    for entry in window {
        let canon_key = entry.canon_key();
        let (gid, hids, lookup_hid, tie, tally) = match entry {
            AlbumCandidate::Group { gid, hids, tally } => {
                let Some(&first) = hids.first() else {
                    continue;
                };
                (Some(gid), hids, first, gid, tally)
            }
            AlbumCandidate::Unbound { hid, tally } => (None, vec![hid], hid, -hid, tally),
        };
        let Some(info) = meta.get(&lookup_hid) else {
            continue;
        };
        rows.push(AlbumWindowRow {
            canon_key,
            gid,
            hids,
            key: info.key.clone(),
            artist_key: info.artist_key.clone(),
            tie,
            tally,
            item: HeardAlbum {
                artist_key: info.artist_key.clone(),
                key: info.key.clone(),
                artist_name: info.artist_name.clone(),
                name: info.name.clone(),
                release_group_id: info.release_group_id,
                subject: Some(info.subject()),
                artist_subject: None,
                image_id: None,
                dominant_color: None,
                heard: tally.into_heard(),
            },
        });
    }
    rows.sort_by(|a, b| {
        a.tally.rank(order).cmp(&b.tally.rank(order)).then_with(|| {
            cmp_titled_tie(&a.key, &a.artist_key, a.tie, &b.key, &b.artist_key, b.tie)
        })
    });
    let mut page_rows: Vec<AlbumWindowRow> = rows
        .into_iter()
        .skip(offset - strictly_before)
        .take(limit)
        .collect();
    if is_all_time {
        for row in &mut page_rows {
            row.item.heard.lifetime_plays = Some(row.tally.plays);
            row.item.heard.lifetime_first_played_date = row.item.heard.first_played_date.clone();
            row.item.heard.lifetime_last_played_date = row.item.heard.last_played_date.clone();
            row.item.heard.last_played_before_scope = None;
        }
    } else {
        let stats = match preloaded_lifetime {
            Some(s) => s,
            None => {
                let page_targets: FastHashSet<AlbumCanonKey> =
                    page_rows.iter().map(|r| r.canon_key).collect();
                load_album_lifetime_stats(
                    connection,
                    listener,
                    &album_targets,
                    &page_targets,
                    filter.from,
                    filter.to,
                    today,
                )?
                .0
            }
        };
        for row in &mut page_rows {
            if let Some(lt) = stats.get(&row.canon_key) {
                lt.apply_to_heard(&mut row.item.heard);
            }
        }
    }
    if let Some(by) = params.series_by {
        let page_keys: Vec<AlbumCanonKey> = page_rows.iter().map(|r| r.canon_key).collect();
        let all_series = load_album_series(
            connection,
            listener,
            &album_targets,
            &page_keys,
            subject.as_ref(),
            filter,
            by,
        )?;
        for (row, series) in page_rows.iter_mut().zip(all_series) {
            row.item.heard.series = Some(series);
        }
    }
    let mut page_groups: HashMap<i64, Vec<i64>> = HashMap::new();
    for row in &page_rows {
        if let Some(gid) = row.gid {
            page_groups.insert(gid, row.hids.clone());
        }
    }
    let hydrated = hydrate_album_art_and_artists(connection, listener, &page_groups)?;
    let mut unowned = unowned_album_artists(
        connection,
        listener,
        page_rows
            .iter()
            .filter(|row| row.gid.is_none())
            .flat_map(|row| &row.hids)
            .filter_map(|id| Some((*id, meta.get(id)?))),
    )?;
    Ok(HeardAlbums {
        albums: page_rows
            .into_iter()
            .map(|mut row| {
                if let Some(h) = row.gid.and_then(|id| hydrated.get(&id)) {
                    row.item.image_id = h.image_id;
                    row.item.dominant_color = h.dominant_color;
                    row.item.artist_subject = h.artist_subject.clone();
                } else {
                    row.item.artist_subject = row.hids.iter().find_map(|id| unowned.remove(id));
                }
                row.item
            })
            .collect(),
        total,
        library_revision: revision(connection)?,
    })
}

/// One-row ranked album read for `describe_subject`, returning the album's
/// `HeardAlbum` row when it has at least one counted all-time play.
fn album_for_subject(
    connection: &Connection,
    listener: i64,
    resolved: &ResolvedSubject,
    today: Today,
) -> Result<Option<HeardAlbum>, Error> {
    let ResolvedSubject::Albums(ids) = resolved else {
        return Ok(None);
    };
    if ids.is_empty() {
        return Ok(None);
    }
    let id_set: BTreeSet<i64> = ids.iter().copied().collect();
    let meta = resolve_heard_albums_index(connection, &id_set)?;
    let filter = CountedFilter {
        from: None,
        to: None,
        when: None,
        today,
    };
    let mut by_album: FastHashMap<i64, Tally> = FastHashMap::default();
    for_each_counted_play(
        connection,
        listener,
        PlayScope::Albums(ids),
        filter,
        |play| {
            if let Some(hid) = play.heard_album_id {
                by_album
                    .entry(hid)
                    .or_default()
                    .add_disposition(play.disposition);
            }
            Ok(())
        },
    )?;
    if by_album.is_empty() {
        return Ok(None);
    }
    let mut best_group: Option<(i64, Vec<i64>, Tally)> = None;
    let mut best_unbound: Option<(i64, Tally)> = None;
    for (hid, tally) in by_album {
        if tally.plays == 0 {
            continue;
        }
        let Some(info) = meta.get(&hid) else {
            continue;
        };
        if let Some(gid) = info.canonical_group {
            let entry = best_group.get_or_insert_with(|| (gid, Vec::new(), Tally::default()));
            entry.1.push(hid);
            entry.2.merge(tally);
        } else if best_unbound.as_ref().is_none_or(|(cur, _)| hid < *cur) {
            best_unbound = Some((hid, tally));
        }
    }
    if let Some((gid, mut hids, tally)) = best_group {
        hids.sort_unstable();
        let mut group_hids = HashMap::with_capacity(1);
        group_hids.insert(gid, hids);
        let Some(h) =
            hydrate_album_art_and_artists(connection, listener, &group_hids)?.remove(&gid)
        else {
            return Ok(None);
        };
        return Ok(Some(HeardAlbum {
            artist_key: artist_key(&h.artist_name),
            key: album_key(&h.name),
            artist_name: h.artist_name,
            name: h.name,
            release_group_id: Some(h.release_group_id),
            subject: Some(HistorySubject::album_group(h.release_group_id)),
            artist_subject: h.artist_subject,
            image_id: h.image_id,
            dominant_color: h.dominant_color,
            heard: tally.into_heard(),
        }));
    }
    let Some((hid, tally)) = best_unbound else {
        return Ok(None);
    };
    let Some(info) = meta.get(&hid) else {
        return Ok(None);
    };
    let artist_subject = unowned_album_artists(connection, listener, [(hid, info)])?.remove(&hid);
    Ok(Some(HeardAlbum {
        artist_key: info.artist_key.clone(),
        key: info.key.clone(),
        artist_name: info.artist_name.clone(),
        name: info.name.clone(),
        release_group_id: None,
        subject: Some(info.subject()),
        artist_subject,
        image_id: None,
        dominant_color: None,
        heard: tally.into_heard(),
    }))
}

/// Compact count map avoiding heap allocation when an item has a single entry.
#[derive(Default)]
pub(crate) enum SmallCounts<K: Eq + std::hash::Hash + Copy> {
    #[default]
    Empty,
    One(K, u64),
    Many(HashMap<K, u64>),
}

impl<K: Eq + std::hash::Hash + Copy> SmallCounts<K> {
    pub(crate) fn add(&mut self, key: K) {
        match self {
            Self::Empty => *self = Self::One(key, 1),
            Self::One(k, n) if *k == key => *n += 1,
            Self::One(k, n) => {
                let mut map = HashMap::with_capacity(4);
                map.insert(*k, *n);
                map.insert(key, 1);
                *self = Self::Many(map);
            }
            Self::Many(map) => *map.entry(key).or_default() += 1,
        }
    }

    pub(crate) fn for_each(&self, mut f: impl FnMut(K, u64)) {
        match self {
            Self::Empty => {}
            Self::One(k, n) => f(*k, *n),
            Self::Many(map) => {
                for (&k, &n) in map {
                    f(k, n);
                }
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct BoundSongAcc {
    pub(crate) tally: Tally,
    pub(crate) albums: SmallCounts<i64>,
}

#[derive(Default)]
pub(crate) struct UnboundSongAcc {
    pub(crate) tally: Tally,
    pub(crate) albums: SmallCounts<i64>,
    pub(crate) spellings: SmallCounts<usize>,
    /// Representative contributing `heard_artist.id` for this song bucket as
    /// `(is_unbound, hid)` (minimum wins), so artist metadata comes only from
    /// plays that actually contributed to this song and never leaks from an
    /// unrelated namesake or depends on scan order.
    pub(crate) artist_row: Option<(bool, i64)>,
}

/// Song identity emitted by [`for_each_song_play`] for one counted play.
/// Interned unbound song identity streamed to [`SongPlaySink::on_unbound`].
#[derive(Clone, Copy)]
pub(crate) struct UnboundSongPlay {
    pub(crate) artist_slot: usize,
    pub(crate) artist_row: Option<(bool, i64)>,
    pub(crate) raw_title_id: usize,
    pub(crate) title_key_id: usize,
}

/// Infallible monomorphized sink for [`for_each_song_play`] so `history.songs`
/// and `history.span(top: { kind: "songs" })` share the scan with zero per-play
/// closure/Result overhead and skip decoding `local_hour` when unneeded.
pub(crate) trait SongPlaySink {
    const NEED_HOUR: bool;
    const NEED_OFFSET: bool;

    fn on_bound(
        &mut self,
        disposition: PlayDisposition,
        local_hour: Option<i64>,
        utc_offset_minutes: Option<i32>,
        heard_album_id: Option<i64>,
        cid: i64,
    );

    fn on_unbound(
        &mut self,
        disposition: PlayDisposition,
        local_hour: Option<i64>,
        utc_offset_minutes: Option<i32>,
        heard_album_id: Option<i64>,
        song: UnboundSongPlay,
    );

    fn on_unresolved(
        &mut self,
        disposition: PlayDisposition,
        local_hour: Option<i64>,
        utc_offset_minutes: Option<i32>,
        heard_album_id: Option<i64>,
    );
}

/// Unhydrated song candidate held until after top-K selection.
pub(crate) enum SongCandidate {
    Bound {
        rid: i64,
        acc: BoundSongAcc,
    },
    Unbound {
        title_key_id: usize,
        acc: UnboundSongAcc,
    },
}

/// Loads `entity_successor` once so `songs` resolves canonical recordings in
/// memory instead of running one point query per recording.
pub(crate) fn load_entity_successors(
    connection: &Connection,
) -> Result<FastHashMap<i64, i64>, Error> {
    let mut stmt = connection
        .prepare_cached("SELECT entity_id AS eid, successor_id AS sid FROM entity_successor")?;
    let c_eid = stmt.column_index("eid")?;
    let c_sid = stmt.column_index("sid")?;
    let mut rows = stmt.query([])?;
    let mut map = FastHashMap::default();
    while let Some(row) = rows.next()? {
        map.insert(row.get(c_eid)?, row.get(c_sid)?);
    }
    Ok(map)
}

#[inline]
pub(crate) fn follow_successor(map: &FastHashMap<i64, i64>, mut id: i64) -> i64 {
    for _ in 0..16 {
        match map.get(&id).copied() {
            Some(next) if next != id => id = next,
            _ => break,
        }
    }
    id
}

/// Hydrated library recording metadata for `history.songs` and `history.span`.
pub(crate) struct BoundSongMeta {
    pub(crate) recording_id: ritornel_contract::RecordingId,
    pub(crate) title: String,
    pub(crate) artist_name: String,
    pub(crate) artist_id: Option<ArtistId>,
    pub(crate) artist_key: String,
    pub(crate) title_key: String,
}

/// Bounded, sorted [`SongAlbum`] slice and optional overflow total for a
/// [`HeardSong`] row (shared by `history.songs`, `history.neighbors`, and
/// `history.search`).
pub(crate) struct BuiltSongAlbums {
    pub(crate) albums: Vec<SongAlbum>,
    pub(crate) album_count: Option<u64>,
    pub(crate) cover: Option<(ImageId, Option<DominantColor>)>,
}

/// Converts per-`heard_album_id` play counts into merged, sorted
/// [`SongAlbum`]s capped at [`MAX_SONG_ALBUMS`] (10) under the shared album
/// tie order, recording `album_count` only when albums were left out.
pub(crate) fn build_song_albums(
    counts: &SmallCounts<i64>,
    meta: &HashMap<i64, ResolvedAlbum>,
) -> BuiltSongAlbums {
    struct Entry {
        key: String,
        artist_key: String,
        tie: i64,
        album: SongAlbum,
    }
    let mut by_group: BTreeMap<i64, Entry> = BTreeMap::new();
    let mut out: Vec<Entry> = Vec::new();
    counts.for_each(|ha_id, plays| {
        let Some(info) = meta.get(&ha_id) else {
            return;
        };
        if let Some(group) = info.canonical_group {
            by_group
                .entry(group)
                .or_insert_with(|| Entry {
                    key: info.key.clone(),
                    artist_key: info.artist_key.clone(),
                    tie: group,
                    album: SongAlbum {
                        subject: info.subject(),
                        artist_subject: info.artist_subject.clone(),
                        artist_name: (!info.artist_name.is_empty())
                            .then(|| info.artist_name.clone()),
                        name: info.name.clone(),
                        image_id: info.image_id,
                        dominant_color: info.dominant_color,
                        plays: 0,
                    },
                })
                .album
                .plays += plays;
        } else {
            out.push(Entry {
                key: info.key.clone(),
                artist_key: info.artist_key.clone(),
                tie: -ha_id,
                album: SongAlbum {
                    subject: info.subject(),
                    artist_subject: info.artist_subject.clone(),
                    artist_name: (!info.artist_name.is_empty()).then(|| info.artist_name.clone()),
                    name: info.name.clone(),
                    image_id: info.image_id,
                    dominant_color: info.dominant_color,
                    plays,
                },
            });
        }
    });
    out.extend(by_group.into_values());
    out.sort_by(|a, b| {
        b.album.plays.cmp(&a.album.plays).then_with(|| {
            cmp_titled_tie(&a.key, &a.artist_key, a.tie, &b.key, &b.artist_key, b.tie)
        })
    });
    let cover = out
        .iter()
        .find_map(|e| e.album.image_id.map(|img| (img, e.album.dominant_color)));
    let total = out.len() as u64;
    let cap = MAX_SONG_ALBUMS as usize;
    let album_count = (total > u64::from(MAX_SONG_ALBUMS)).then_some(total);
    out.truncate(cap);
    BuiltSongAlbums {
        albums: out.into_iter().map(|e| e.album).collect(),
        album_count,
        cover,
    }
}

/// Sentinel value for missing entries in [`IdMap<(u32, bool)>`].
pub(crate) const NO_ARTIST_SLOT: (u32, bool) = (u32::MAX, false);

/// Sentinel value for missing entries in [`IdMap<u32>`].
pub(crate) const NO_TITLE_KEY: u32 = u32::MAX;

/// Sentinel value for missing entries in [`IdMap<(u32, u32)>`].
const NO_TITLE_PAIR: (u32, u32) = (u32::MAX, u32::MAX);

/// Interner for unbound song titles and primary artist keys shared by
/// `history.songs` and `history.span(top: { kind: "songs" })`, avoiding repeated
/// Unicode normalization and per-play `String` allocations.
pub(crate) struct SongInterner {
    pub(crate) heard_artists: HashMap<i64, ResolvedHeardArtist>,
    row_to_artist_slot: IdMap<(u32, bool)>,
    pub(crate) raw_titles: Vec<String>,
    pub(crate) title_keys: Vec<String>,
    raw_to_ids: FastHashMap<String, Option<(usize, usize)>>,
    key_to_id: FastHashMap<String, usize>,
    queued_titles: HashMap<TrackId, Option<String>>,
}

impl SongInterner {
    pub(crate) fn new(connection: &Connection) -> Result<Self, Error> {
        let heard_artists = load_heard_artists(connection)?;
        Ok(Self::from_heard_artists(heard_artists))
    }

    pub(crate) fn empty() -> Self {
        Self::from_heard_artists(HashMap::new())
    }

    /// Loads only the requested `heard_artist` IDs via keyed PK lookups
    /// (`HEARD_ARTIST_BY_ID`) instead of scanning the full `heard_artist` table.
    pub(crate) fn for_artist_ids(connection: &Connection, ids: &[i64]) -> Result<Self, Error> {
        let mut map = HashMap::with_capacity(ids.len());
        let mut stmt = connection.prepare_cached(HEARD_ARTIST_BY_ID)?;
        for &hid in ids {
            if let Some(info) = stmt
                .query_row([hid], |row| {
                    let cuuid: Option<[u8; 16]> = row.get("cuuid")?;
                    let cname: Option<String> = row.get("cname")?;
                    if let (Some(bytes), Some(name)) = (cuuid, cname) {
                        let key = artist_key(&name);
                        Ok(Some(ResolvedHeardArtist {
                            canonical_artist: None,
                            artist_id: Some(Id::from_bytes(bytes).into()),
                            key,
                            name,
                        }))
                    } else if let (Some(key), Some(name)) = (
                        row.get::<_, Option<String>>("nkey")?,
                        row.get::<_, Option<String>>("nname")?,
                    ) {
                        if !is_unbound_artist_identity(&key) {
                            return Ok(None);
                        }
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
                .flatten()
            {
                map.insert(hid, info);
            }
        }
        Ok(Self::from_heard_artists(map))
    }

    pub(crate) fn from_heard_artists(heard_artists: HashMap<i64, ResolvedHeardArtist>) -> Self {
        let mut key_to_slot: FastHashMap<&str, u32> =
            FastHashMap::with_capacity_and_hasher(heard_artists.len(), Default::default());
        key_to_slot.insert("", 0);
        let mut next_slot = 1u32;
        let mut pairs = Vec::with_capacity(heard_artists.len());
        let mut ordered_artists: Vec<(i64, &ResolvedHeardArtist)> = heard_artists
            .iter()
            .map(|(&hid, info)| (hid, info))
            .collect();
        ordered_artists.sort_unstable_by_key(|&(hid, _)| hid);
        for (hid, info) in ordered_artists {
            let slot = match key_to_slot.get(info.key.as_str()) {
                Some(&slot) => slot,
                None => {
                    let slot = next_slot;
                    next_slot += 1;
                    key_to_slot.insert(info.key.as_str(), slot);
                    slot
                }
            };
            pairs.push((hid, (slot, info.artist_id.is_none())));
        }
        let row_to_artist_slot = IdMap::from_pairs(pairs, NO_ARTIST_SLOT);
        Self {
            heard_artists,
            row_to_artist_slot,
            raw_titles: Vec::new(),
            title_keys: Vec::new(),
            raw_to_ids: FastHashMap::default(),
            key_to_id: FastHashMap::default(),
            queued_titles: HashMap::new(),
        }
    }

    #[inline]
    pub(crate) fn artist_ref(&self, primary_artist: Option<i64>) -> (usize, Option<(bool, i64)>) {
        match primary_artist.and_then(|hid| {
            self.row_to_artist_slot
                .get(hid, NO_ARTIST_SLOT)
                .map(|(slot, is_unbound)| (slot as usize, (is_unbound, hid)))
        }) {
            Some((slot, row)) => (slot, Some(row)),
            None => (0, None),
        }
    }

    /// Builds an [`UnboundSongPlay`] only when the play's primary artist key
    /// and title key satisfy [`is_unbound_pair_identity`].
    #[inline]
    pub(crate) fn unbound_song_play(
        &self,
        primary_artist: Option<i64>,
        raw_title_id: usize,
        title_key_id: usize,
    ) -> Option<UnboundSongPlay> {
        let (artist_slot, artist_row) = self.artist_ref(primary_artist);
        let artist_key = artist_row
            .and_then(|(_, hid)| self.heard_artists.get(&hid))
            .map_or("", |info| info.key.as_str());
        let tkey = self.title_keys.get(title_key_id).map_or("", String::as_str);
        is_unbound_pair_identity(artist_key, tkey).then_some(UnboundSongPlay {
            artist_slot,
            artist_row,
            raw_title_id,
            title_key_id,
        })
    }

    pub(crate) fn intern_title(&mut self, raw: &str) -> Option<(usize, usize)> {
        if let Some(&cached) = self.raw_to_ids.get(raw) {
            return cached;
        }
        let tkey = title_key(raw);
        let ids = if tkey.is_empty() {
            None
        } else {
            let key_id = match self.key_to_id.get(&tkey) {
                Some(&id) => id,
                None => {
                    let id = self.title_keys.len();
                    self.title_keys.push(tkey.clone());
                    self.key_to_id.insert(tkey, id);
                    id
                }
            };
            let raw_id = self.raw_titles.len();
            self.raw_titles.push(raw.to_owned());
            Some((raw_id, key_id))
        };
        self.raw_to_ids.insert(raw.to_owned(), ids);
        ids
    }

    fn resolve_obs_row(
        &mut self,
        connection: &Connection,
        row: &rusqlite::Row<'_>,
        cols: &ObsCols,
    ) -> Result<Option<(usize, usize)>, Error> {
        let Ok(kind) = row.get_ref(cols.kind)?.as_str() else {
            return Ok(None);
        };
        let Ok(raw) = row.get_ref(cols.record)?.as_str() else {
            return Ok(None);
        };
        let Some(title) = obs_title(connection, kind, raw, &mut self.queued_titles)? else {
            return Ok(None);
        };
        Ok(self.intern_title(&title))
    }

    fn load_scrobble_subjects(
        &mut self,
        connection: &Connection,
    ) -> Result<IdMap<(u32, u32)>, Error> {
        let mut sources_stmt = connection.prepare_cached("SELECT id AS sid FROM source")?;
        let c_sid = sources_stmt.column_index("sid")?;
        let sources: Vec<i64> = sources_stmt
            .query_map([], |row| row.get(c_sid))?
            .collect::<Result<_, _>>()?;
        let mut pairs: Vec<(i64, (u32, u32))> = Vec::new();
        let mut stmt = connection.prepare_cached(SCROBBLE_SUBJECTS_SQL)?;
        let c_item = stmt.column_index("item_id")?;
        let c_pkey = stmt.column_index("pkey")?;
        for sid in sources {
            let mut rows = stmt.query([sid])?;
            while let Some(row) = rows.next()? {
                let item_id: i64 = row.get(c_item)?;
                if let Some((raw_id, key_id)) = row
                    .get_ref(c_pkey)?
                    .as_str()
                    .ok()
                    .and_then(scrobble_subject_title)
                    .and_then(|title| self.intern_title(&title))
                    && let (Ok(r), Ok(k)) = (u32::try_from(raw_id), u32::try_from(key_id))
                {
                    pairs.push((item_id, (r, k)));
                }
            }
        }
        Ok(IdMap::from_pairs(pairs, NO_TITLE_PAIR))
    }

    pub(crate) fn best_spelling(&self, counts: &SmallCounts<usize>) -> String {
        let mut pairs: Vec<(&str, u64)> = Vec::new();
        counts.for_each(|raw_id, count| {
            if let Some(title) = self.raw_titles.get(raw_id).map(String::as_str) {
                pairs.push((title, count));
            }
        });
        pick_best_spelling(pairs)
    }
}

/// Named column indices resolved once per prepared statement for reading
/// observation kind and record without per-row column-name lookups.
struct ObsCols {
    kind: usize,
    record: usize,
}

/// Pending play being streamed from `SONGS_UNBOUND_ALL` while any duplicate
/// `play_event_artist` rows for the same `pe_id` resolve the lowest `pa.id`.
struct PendingUnbound {
    pe_id: i64,
    at_ms: Option<i64>,
    local_date: Option<i64>,
    disposition: Option<PlayDisposition>,
    local_hour: Option<i64>,
    utc_offset_minutes: Option<i32>,
    heard_album_id: Option<i64>,
    source_item_id: Option<i64>,
    primary_artist: Option<i64>,
}

/// Hydrates recording metadata only for the given canonical recording IDs.
pub(crate) fn load_bound_songs_meta(
    connection: &Connection,
    bound_ids: &[i64],
) -> Result<HashMap<i64, BoundSongMeta>, Error> {
    let mut bound_meta: HashMap<i64, BoundSongMeta> = HashMap::with_capacity(bound_ids.len());
    if bound_ids.is_empty() {
        return Ok(bound_meta);
    }
    let mut stmt = connection.prepare_cached(
        "SELECT r.id AS rid, r.public_uuid AS ruuid, r.display_title AS title,
                ac.display_text AS artist_text, first.public_uuid AS first_uuid,
                first.display_name AS first_name
         FROM recording r
         LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
         LEFT JOIN artist first ON first.id = (
           SELECT coalesce(sa.successor_id, acn.artist_id) FROM artist_credit_name acn
           LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
           WHERE acn.artist_credit_id = r.display_artist_credit_id
           ORDER BY acn.position LIMIT 1)
         WHERE r.id IN (SELECT value FROM json_each(?1))",
    )?;
    let mut rows = stmt.query([serde_json::to_string(bound_ids)?])?;
    while let Some(row) = rows.next()? {
        let rid: i64 = row.get("rid")?;
        let title = row.get::<_, Option<String>>("title")?.unwrap_or_default();
        let artist_name = row
            .get::<_, Option<String>>("artist_text")?
            .unwrap_or_default();
        let first_name: Option<String> = row.get("first_name")?;
        bound_meta.insert(
            rid,
            BoundSongMeta {
                recording_id: Id::from_bytes(row.get("ruuid")?).into(),
                artist_key: artist_key(first_name.as_deref().unwrap_or(&artist_name)),
                title_key: title_key(&title),
                title,
                artist_name,
                artist_id: row
                    .get::<_, Option<[u8; 16]>>("first_uuid")?
                    .map(|b| Id::from_bytes(b).into()),
            },
        );
    }
    Ok(bound_meta)
}

/// Streams unfiltered lifetime plays for song aggregation using
/// `SONGS_BOUND_ALL`, `SONGS_UNBOUND_ALL`, `SCROBBLE_SUBJECTS_SQL`, and
/// batched `SONGS_OBS_BY_PLAY` fallback for non-`scrobble_subject` plays.
fn scan_lifetime_songs<S: SongPlaySink>(
    connection: &Connection,
    listener: i64,
    today: Today,
    successors: &FastHashMap<i64, i64>,
    interner: &mut SongInterner,
    sink: &mut S,
) -> Result<(), Error> {
    let bound_sql = if S::NEED_HOUR {
        SONGS_BOUND_ALL_HOUR
    } else {
        SONGS_BOUND_ALL
    };
    let mut bound_stmt = connection.prepare_cached(bound_sql)?;
    let c_date = bound_stmt.column_index("local_date")?;
    let c_at = bound_stmt.column_index("at_ms")?;
    let c_hour = if S::NEED_HOUR {
        Some(bound_stmt.column_index("local_hour")?)
    } else {
        None
    };
    let c_offset = if S::NEED_OFFSET {
        Some(bound_stmt.column_index("utc_offset_minutes")?)
    } else {
        None
    };
    let c_album = bound_stmt.column_index("heard_album_id")?;
    let c_rec = bound_stmt.column_index("recording_id")?;
    let mut rows = bound_stmt.query([listener])?;
    while let Some(row) = rows.next()? {
        let disposition =
            classify_play(true, false, row.get(c_at)?, row.get(c_date)?, today.now_ms);
        let rec: i64 = row.get(c_rec)?;
        let cid = successors.get(&rec).copied().unwrap_or(rec);
        let local_hour = match c_hour {
            Some(c) => row.get(c)?,
            None => None,
        };
        let utc_offset_minutes = match c_offset {
            Some(c) => row.get(c)?,
            None => None,
        };
        sink.on_bound(
            disposition,
            local_hour,
            utc_offset_minutes,
            row.get(c_album)?,
            cid,
        );
    }

    let subjects = interner.load_scrobble_subjects(connection)?;
    let unbound_sql = if S::NEED_HOUR {
        SONGS_UNBOUND_ALL_HOUR
    } else {
        SONGS_UNBOUND_ALL
    };
    let mut unbound_stmt = connection.prepare_cached(unbound_sql)?;
    let c_pe = unbound_stmt.column_index("pe_id")?;
    let c_date = unbound_stmt.column_index("local_date")?;
    let c_at = unbound_stmt.column_index("at_ms")?;
    let c_hour = if S::NEED_HOUR {
        Some(unbound_stmt.column_index("local_hour")?)
    } else {
        None
    };
    let c_offset = if S::NEED_OFFSET {
        Some(unbound_stmt.column_index("utc_offset_minutes")?)
    } else {
        None
    };
    let c_album = unbound_stmt.column_index("heard_album_id")?;
    let c_item = unbound_stmt.column_index("source_item_id")?;
    let c_pa_id = unbound_stmt.column_index("pa_id")?;
    let c_ha_id = unbound_stmt.column_index("heard_artist_id")?;
    let rows = unbound_stmt.query([listener])?;
    let mut fallback_plays: Vec<PendingUnbound> = Vec::new();
    for_each_grouped_play(
        rows,
        c_pe,
        c_pa_id,
        c_ha_id,
        |row, pe_id| {
            let at_ms: Option<i64> = row.get(c_at)?;
            let local_date: Option<i64> = row.get(c_date)?;
            let disposition = classify_play(true, false, at_ms, local_date, today.now_ms);
            let local_hour = match c_hour {
                Some(c) => row.get(c)?,
                None => None,
            };
            let utc_offset_minutes = match c_offset {
                Some(c) => row.get(c)?,
                None => None,
            };
            Ok(Some(PendingUnbound {
                pe_id,
                at_ms,
                local_date,
                disposition: Some(disposition),
                local_hour,
                utc_offset_minutes,
                heard_album_id: row.get(c_album)?,
                source_item_id: row.get(c_item)?,
                primary_artist: None,
            }))
        },
        |mut done, primary_artist| {
            done.primary_artist = primary_artist;
            if let Some(sid) = done.source_item_id
                && let Some((raw_title_id, title_key_id)) = subjects.get(sid, NO_TITLE_PAIR)
            {
                let disp = done.disposition.unwrap_or(PlayDisposition::Uncounted);
                if let Some(song) = interner.unbound_song_play(
                    done.primary_artist,
                    raw_title_id as usize,
                    title_key_id as usize,
                ) {
                    sink.on_unbound(
                        disp,
                        done.local_hour,
                        done.utc_offset_minutes,
                        done.heard_album_id,
                        song,
                    );
                } else {
                    sink.on_unresolved(
                        disp,
                        done.local_hour,
                        done.utc_offset_minutes,
                        done.heard_album_id,
                    );
                }
            } else {
                fallback_plays.push(done);
            }
            Ok(())
        },
    )?;

    if !fallback_plays.is_empty() {
        let mut obs_stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
        let c_pe_obs = obs_stmt.column_index("pe_id")?;
        let obs_cols = ObsCols {
            kind: obs_stmt.column_index("obs_kind")?,
            record: obs_stmt.column_index("obs_record")?,
        };
        for chunk in fallback_plays.chunks(4_096) {
            let ids: Vec<i64> = chunk.iter().map(|p| p.pe_id).collect();
            let by_pe: HashMap<i64, &PendingUnbound> = chunk.iter().map(|p| (p.pe_id, p)).collect();
            let mut handled: HashSet<i64> = HashSet::with_capacity(chunk.len());
            let mut obs_rows = obs_stmt.query([serde_json::to_string(&ids)?])?;
            while let Some(row) = obs_rows.next()? {
                let pe_id: i64 = row.get(c_pe_obs)?;
                let Some(play) = by_pe.get(&pe_id) else {
                    continue;
                };
                handled.insert(pe_id);
                let disp = play.disposition.unwrap_or(PlayDisposition::Uncounted);
                if let Some((raw_title_id, title_key_id)) =
                    interner.resolve_obs_row(connection, row, &obs_cols)?
                    && let Some(song) =
                        interner.unbound_song_play(play.primary_artist, raw_title_id, title_key_id)
                {
                    sink.on_unbound(
                        disp,
                        play.local_hour,
                        play.utc_offset_minutes,
                        play.heard_album_id,
                        song,
                    );
                } else {
                    sink.on_unresolved(
                        disp,
                        play.local_hour,
                        play.utc_offset_minutes,
                        play.heard_album_id,
                    );
                }
            }
            for play in chunk {
                if !handled.contains(&play.pe_id) {
                    sink.on_unresolved(
                        play.disposition.unwrap_or(PlayDisposition::Uncounted),
                        play.local_hour,
                        play.utc_offset_minutes,
                        play.heard_album_id,
                    );
                }
            }
        }
    }
    Ok(())
}

/// Streams every counted play in `(subject, filter)` together with its resolved
/// song identity (canonical recording ID or interned unbound song), shared by
/// `history.songs` and `history.span(top: { kind: "songs" })`.
pub(crate) fn for_each_song_play<S: SongPlaySink>(
    connection: &Connection,
    listener: i64,
    subject: Option<&ResolvedSubject>,
    filter: CountedFilter,
    interner: &mut SongInterner,
    sink: &mut S,
) -> Result<(), Error> {
    if matches!(subject, Some(ResolvedSubject::Empty)) {
        return Ok(());
    }
    if let Some(ResolvedSubject::Recording(cid)) = subject {
        return for_each_counted_play(
            connection,
            listener,
            PlayScope::Recording(*cid),
            filter,
            |play| {
                sink.on_bound(
                    play.disposition,
                    play.local_hour,
                    play.utc_offset_minutes,
                    play.heard_album_id,
                    *cid,
                );
                Ok(())
            },
        );
    }
    let successors = load_entity_successors(connection)?;
    if subject.is_none() && !filter.dated_only() {
        return scan_lifetime_songs(
            connection,
            listener,
            filter.today,
            &successors,
            interner,
            sink,
        );
    }
    let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
    let sql = match (subject, filter.dated_only()) {
        (None, _) => SONGS_DATED_ALL,
        (Some(ResolvedSubject::Artists(_) | ResolvedSubject::UnboundSong { .. }), true) => {
            SONGS_ARTIST_DATED
        }
        (Some(ResolvedSubject::Artists(_) | ResolvedSubject::UnboundSong { .. }), false) => {
            SONGS_ARTIST_ALL
        }
        (Some(ResolvedSubject::Albums(_)), true) => SONGS_ALBUM_DATED,
        (Some(ResolvedSubject::Albums(_)), false) => SONGS_ALBUM_ALL,
        (Some(ResolvedSubject::Recording(_) | ResolvedSubject::Empty), _) => unreachable!(),
    };
    let unbound_filter = match subject {
        Some(ResolvedSubject::UnboundSong { artists, title_key }) => {
            Some((artists.as_slice(), title_key.as_str()))
        }
        _ => None,
    };
    let mut stmt = connection.prepare_cached(sql)?;
    let c_pe = stmt.column_index("pe_id")?;
    let c_hour = if S::NEED_HOUR {
        Some(stmt.column_index("local_hour")?)
    } else {
        None
    };
    let c_offset = if S::NEED_OFFSET {
        Some(stmt.column_index("utc_offset_minutes")?)
    } else {
        None
    };
    let c_album = stmt.column_index("heard_album_id")?;
    let c_rec = stmt.column_index("recording_id")?;
    let obs_cols = ObsCols {
        kind: stmt.column_index("obs_kind")?,
        record: stmt.column_index("obs_record")?,
    };
    let c_primary = stmt.column_index("primary_artist")?;
    let mut drain = |mut rows: rusqlite::Rows<'_>,
                     mut seen: Option<&mut HashSet<i64>>|
     -> Result<(), Error> {
        while let Some(row) = rows.next()? {
            if let Some(seen) = seen.as_deref_mut()
                && !seen.insert(row.get(c_pe)?)
            {
                continue;
            }
            let Some(disposition) = filter.classify_row(row)? else {
                continue;
            };
            let local_hour: Option<i64> = match c_hour {
                Some(c) => row.get(c)?,
                None => None,
            };
            let utc_offset_minutes: Option<i32> = match c_offset {
                Some(c) => row.get(c)?,
                None => None,
            };
            let heard_album_id: Option<i64> = row.get(c_album)?;
            let rec: Option<i64> = row.get(c_rec)?;
            if let Some((allowed_artists, want_title)) = unbound_filter {
                if rec.is_some() {
                    continue;
                }
                let primary: Option<i64> = row.get(c_primary)?;
                if !primary.is_some_and(|p| allowed_artists.contains(&p)) {
                    continue;
                }
                if let Some((raw_title_id, title_key_id)) =
                    interner.resolve_obs_row(connection, row, &obs_cols)?
                    && interner.title_keys.get(title_key_id).map(String::as_str) == Some(want_title)
                    && let Some(song) =
                        interner.unbound_song_play(primary, raw_title_id, title_key_id)
                {
                    sink.on_unbound(
                        disposition,
                        local_hour,
                        utc_offset_minutes,
                        heard_album_id,
                        song,
                    );
                }
            } else if let Some(rec) = rec {
                let cid = successors.get(&rec).copied().unwrap_or(rec);
                sink.on_bound(
                    disposition,
                    local_hour,
                    utc_offset_minutes,
                    heard_album_id,
                    cid,
                );
            } else if let Some((raw_title_id, title_key_id)) =
                interner.resolve_obs_row(connection, row, &obs_cols)?
                && let Some(song) =
                    interner.unbound_song_play(row.get(c_primary)?, raw_title_id, title_key_id)
            {
                sink.on_unbound(
                    disposition,
                    local_hour,
                    utc_offset_minutes,
                    heard_album_id,
                    song,
                );
            } else {
                sink.on_unresolved(disposition, local_hour, utc_offset_minutes, heard_album_id);
            }
        }
        Ok(())
    };
    match subject {
        None => drain(stmt.query((listener, lo, hi))?, None)?,
        Some(ResolvedSubject::Artists(ids) | ResolvedSubject::UnboundSong { artists: ids, .. }) => {
            let mut seen = HashSet::new();
            for &hid in ids {
                let rows = if filter.dated_only() {
                    stmt.query((listener, hid, lo, hi))?
                } else {
                    stmt.query((listener, hid))?
                };
                drain(rows, Some(&mut seen))?;
            }
        }
        Some(ResolvedSubject::Albums(ids)) => {
            for &hid in ids {
                let rows = if filter.dated_only() {
                    stmt.query((listener, hid, lo, hi))?
                } else {
                    stmt.query((listener, hid))?
                };
                drain(rows, None)?;
            }
        }
        Some(ResolvedSubject::Recording(_) | ResolvedSubject::Empty) => unreachable!(),
    }
    Ok(())
}

struct SongsListSink {
    bound: HashMap<i64, BoundSongAcc>,
    unbound: HashMap<(usize, usize), UnboundSongAcc>,
}

impl SongPlaySink for SongsListSink {
    const NEED_HOUR: bool = false;
    const NEED_OFFSET: bool = false;

    #[inline]
    fn on_bound(
        &mut self,
        disposition: PlayDisposition,
        _local_hour: Option<i64>,
        _utc_offset_minutes: Option<i32>,
        heard_album_id: Option<i64>,
        cid: i64,
    ) {
        let entry = self.bound.entry(cid).or_default();
        entry.tally.add_disposition(disposition);
        if let Some(id) = heard_album_id {
            entry.albums.add(id);
        }
    }

    #[inline]
    fn on_unbound(
        &mut self,
        disposition: PlayDisposition,
        _local_hour: Option<i64>,
        _utc_offset_minutes: Option<i32>,
        heard_album_id: Option<i64>,
        song: UnboundSongPlay,
    ) {
        let entry = self
            .unbound
            .entry((song.artist_slot, song.title_key_id))
            .or_default();
        if let Some(ar) = song.artist_row
            && entry.artist_row.is_none_or(|cur| ar < cur)
        {
            entry.artist_row = Some(ar);
        }
        entry.spellings.add(song.raw_title_id);
        entry.tally.add_disposition(disposition);
        if let Some(id) = heard_album_id {
            entry.albums.add(id);
        }
    }

    #[inline]
    fn on_unresolved(
        &mut self,
        _disposition: PlayDisposition,
        _local_hour: Option<i64>,
        _utc_offset_minutes: Option<i32>,
        _heard_album_id: Option<i64>,
    ) {
    }
}

/// Minimal tally for pass-1 ranking of all-time `history.songs`, skipping
/// `SmallDays` allocations completely unless `order == HeardOrder::Days`.
#[derive(Default)]
struct LightSongTally {
    plays: u64,
    dated_plays: u64,
    first: Option<i64>,
    last: Option<i64>,
    days: Option<SmallDays>,
}

impl LightSongTally {
    #[inline]
    fn add(&mut self, disposition: PlayDisposition, track_days: bool) {
        match disposition {
            PlayDisposition::Dated { local_date, .. } => {
                self.plays += 1;
                self.dated_plays += 1;
                if self.first.is_none() || self.first.is_some_and(|f| local_date < f) {
                    self.first = Some(local_date);
                }
                if self.last.is_none() || self.last.is_some_and(|l| local_date > l) {
                    self.last = Some(local_date);
                }
                if track_days {
                    self.days
                        .get_or_insert_with(SmallDays::default)
                        .insert(local_date);
                }
            }
            PlayDisposition::Undated => self.plays += 1,
            PlayDisposition::Uncounted => {}
        }
    }

    #[inline]
    fn rank(&self, order: HeardOrder) -> TallyRank {
        match order {
            HeardOrder::Plays => TallyRank::Plays(std::cmp::Reverse(self.plays)),
            HeardOrder::Days => TallyRank::Days(
                std::cmp::Reverse(self.days.as_ref().map_or(0, SmallDays::len)),
                std::cmp::Reverse(self.plays),
            ),
            HeardOrder::First => TallyRank::First(self.first.is_none(), self.first),
            HeardOrder::Last => TallyRank::Last(self.last.is_none(), std::cmp::Reverse(self.last)),
        }
    }
}

#[derive(Default)]
struct LightBoundSong {
    tally: LightSongTally,
    lifetime: LifetimeStats,
}

impl filter_bounds::HasLifetimeStats for LightBoundSong {
    #[inline]
    fn lifetime(&self) -> &LifetimeStats {
        &self.lifetime
    }

    #[inline]
    fn lifetime_mut(&mut self) -> &mut LifetimeStats {
        &mut self.lifetime
    }
}

#[derive(Default)]
struct LightUnboundSong {
    tally: LightSongTally,
    lifetime: LifetimeStats,
    artist_row: Option<(bool, i64)>,
}

impl filter_bounds::HasLifetimeStats for LightUnboundSong {
    #[inline]
    fn lifetime(&self) -> &LifetimeStats {
        &self.lifetime
    }

    #[inline]
    fn lifetime_mut(&mut self) -> &mut LifetimeStats {
        &mut self.lifetime
    }
}

struct FallbackSongHit {
    key: u64,
    disposition: PlayDisposition,
    local_hour: Option<i64>,
    heard_album_id: Option<i64>,
    raw_title: String,
}

#[inline]
fn pack_song_key(artist_slot: u32, title_key_id: u32) -> u64 {
    (u64::from(artist_slot) << 32) | u64::from(title_key_id)
}

/// Filters a set of canonical recording IDs to those currently present in
/// `recording`, so dangling `recording_id` references (e.g. derived-catalog
/// rows removed with foreign keys off) are dropped before ranking and `total`.
pub(crate) fn load_live_recording_ids(
    connection: &Connection,
    rids: &[i64],
) -> Result<FastHashSet<i64>, Error> {
    let mut live: FastHashSet<i64> = FastHashSet::default();
    if rids.is_empty() {
        return Ok(live);
    }
    if rids.len() <= 256 {
        let json = serde_json::to_string(rids)?;
        let mut stmt = connection.prepare_cached(LIVE_RECORDINGS_BY_IDS)?;
        let mut rows = stmt.query([&json])?;
        while let Some(row) = rows.next()? {
            live.insert(row.get(0)?);
        }
    } else {
        let mut stmt = connection.prepare_cached(LIVE_RECORDINGS_ALL)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            live.insert(row.get(0)?);
        }
    }
    Ok(live)
}

/// Fast two-pass unscoped `history.songs` path (`scope.subject == None` and
/// either All time or `params.filter.is_some()`):
/// 1. Pass 1 scans `SONGS_BOUND_ALL*` and `SONGS_UNBOUND_ALL*` once, updating
///    both in-scope `LightSongTally` and all-time [`LifetimeStats`] without
///    allocating per-song album maps, spelling maps, raw-title tables, or
///    (when `order != Days`) distinct-day sets, evaluates any [`HeardFilter`],
///    and selects only the requested page.
/// 2. Pass 2 hydrates `days`, `albums`, `series`, and best title `spellings`
///    only for the returned page via indexed seeks (`SONGS_BOUND_PAGE_DETAIL`,
///    `SONGS_UNBOUND_ARTIST_DETAIL`, and `SCROBBLE_SUBJECTS_BY_IDS`), reusing
///    pass 1's `subjects` table and `slot_to_hids`.
fn songs_two_pass(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    filter: CountedFilter,
    today: Today,
) -> Result<HeardSongs, Error> {
    let order = params.order.unwrap_or_default();
    let offset = params.offset.unwrap_or(0) as usize;
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_SONGS) as usize;
    let track_days = order == HeardOrder::Days;
    let dated_scope = filter.dated_only();
    let need_when = filter.when.is_some();
    let need_hour_series = params.series_by.is_some_and(span_needs_hour);
    let need_cols = need_when || need_hour_series;

    let heard_artists = load_heard_artists(connection)?;
    let mut key_to_slot: FastHashMap<&str, u32> =
        FastHashMap::with_capacity_and_hasher(heard_artists.len(), Default::default());
    key_to_slot.insert("", 0);
    let mut next_slot = 1u32;
    let mut artist_pairs = Vec::with_capacity(heard_artists.len());
    let mut slot_to_hids: Vec<Vec<i64>> = vec![Vec::new()];
    let mut ordered_artists: Vec<(i64, &ResolvedHeardArtist)> = heard_artists
        .iter()
        .map(|(&hid, info)| (hid, info))
        .collect();
    ordered_artists.sort_unstable_by_key(|&(hid, _)| hid);
    for (hid, info) in ordered_artists {
        let slot = match key_to_slot.get(info.key.as_str()) {
            Some(&slot) => slot,
            None => {
                let slot = next_slot;
                next_slot += 1;
                key_to_slot.insert(info.key.as_str(), slot);
                slot_to_hids.push(Vec::new());
                slot
            }
        };
        if let Some(list) = slot_to_hids.get_mut(slot as usize) {
            list.push(hid);
        }
        artist_pairs.push((hid, (slot, info.artist_id.is_none())));
    }
    let row_to_artist_slot = IdMap::from_pairs(artist_pairs, NO_ARTIST_SLOT);
    let successors = load_entity_successors(connection)?;

    let classify_scope = |at_ms: Option<i64>,
                          local_date: Option<i64>,
                          dow: Option<i64>,
                          hour: Option<i64>|
     -> Option<PlayDisposition> {
        if dated_scope {
            filter.classify_cols(at_ms, local_date, dow, hour)
        } else {
            Some(classify_play(true, false, at_ms, local_date, today.now_ms))
        }
    };

    // Pass 1a: Bound songs via `SONGS_BOUND_ALL*`.
    let mut bound: FastHashMap<i64, LightBoundSong> = FastHashMap::default();
    {
        let sql = if need_when {
            SONGS_BOUND_ALL_WHEN
        } else {
            SONGS_BOUND_ALL
        };
        let mut stmt = connection.prepare_cached(sql)?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = need_when
            .then(|| stmt.column_index("local_dow"))
            .transpose()?;
        let c_hour = need_when
            .then(|| stmt.column_index("local_hour"))
            .transpose()?;
        let c_rec = stmt.column_index("recording_id")?;
        let mut rows = stmt.query([listener])?;
        while let Some(row) = rows.next()? {
            let at_ms: Option<i64> = row.get(c_at)?;
            let local_date: Option<i64> = row.get(c_date)?;
            let dow = c_dow.map(|c| row.get(c)).transpose()?.flatten();
            let hour = c_hour.map(|c| row.get(c)).transpose()?.flatten();
            let rec: i64 = row.get(c_rec)?;
            let cid = successors.get(&rec).copied().unwrap_or(rec);
            let entry = bound.entry(cid).or_default();
            entry
                .lifetime
                .add_play_raw(at_ms, local_date, filter.from, filter.to, today.now_ms);
            if let Some(disp) = classify_scope(at_ms, local_date, dow, hour) {
                entry.tally.add(disp, track_days);
            }
        }
    }

    // Pass 1b: Map live `scrobble_subject` source items -> `title_key_id: u32`.
    let mut title_keys: Vec<String> = Vec::new();
    let mut key_to_id: FastHashMap<String, u32> = FastHashMap::default();
    let subjects = load_scrobble_subject_keys(connection, &mut title_keys, &mut key_to_id)?;

    // Pass 1c: Unbound songs via `SONGS_UNBOUND_ALL*` with shared grouping.
    let mut unbound: FastHashMap<u64, LightUnboundSong> =
        FastHashMap::with_capacity_and_hasher(title_keys.len(), Default::default());
    let mut fallback_plays: Vec<PendingUnbound> = Vec::new();
    {
        let sql = if need_when {
            SONGS_UNBOUND_ALL_WHEN
        } else if need_hour_series {
            SONGS_UNBOUND_ALL_HOUR
        } else {
            SONGS_UNBOUND_ALL
        };
        let mut stmt = connection.prepare_cached(sql)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = need_when
            .then(|| stmt.column_index("local_dow"))
            .transpose()?;
        let c_hour = need_cols
            .then(|| stmt.column_index("local_hour"))
            .transpose()?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_item = stmt.column_index("source_item_id")?;
        let c_pa_id = stmt.column_index("pa_id")?;
        let c_ha_id = stmt.column_index("heard_artist_id")?;
        let rows = stmt.query([listener])?;
        for_each_grouped_play(
            rows,
            c_pe,
            c_pa_id,
            c_ha_id,
            |row, pe_id| {
                let at_ms: Option<i64> = row.get(c_at)?;
                let local_date: Option<i64> = row.get(c_date)?;
                let dow = c_dow.map(|c| row.get(c)).transpose()?.flatten();
                let local_hour = c_hour.map(|c| row.get(c)).transpose()?.flatten();
                let disposition = classify_scope(at_ms, local_date, dow, local_hour);
                Ok(Some(PendingUnbound {
                    pe_id,
                    at_ms,
                    local_date,
                    disposition,
                    local_hour,
                    utc_offset_minutes: None,
                    heard_album_id: row.get(c_album)?,
                    source_item_id: row.get(c_item)?,
                    primary_artist: None,
                }))
            },
            |mut done, primary_artist| {
                done.primary_artist = primary_artist;
                if let Some(sid) = done.source_item_id
                    && let Some(title_key_id) = subjects.get(sid, NO_TITLE_KEY)
                {
                    let tkey = title_keys
                        .get(title_key_id as usize)
                        .map_or("", String::as_str);
                    let Some((artist_slot, artist_row)) = resolve_unbound_song_slot(
                        &row_to_artist_slot,
                        &heard_artists,
                        done.primary_artist,
                        tkey,
                    ) else {
                        return Ok(());
                    };
                    let key = pack_song_key(artist_slot, title_key_id);
                    let entry = unbound.entry(key).or_default();
                    entry.lifetime.add_play_raw(
                        done.at_ms,
                        done.local_date,
                        filter.from,
                        filter.to,
                        today.now_ms,
                    );
                    if let Some(disp) = done.disposition {
                        if entry.artist_row.is_none_or(|cur| artist_row < cur) {
                            entry.artist_row = Some(artist_row);
                        }
                        entry.tally.add(disp, track_days);
                    }
                } else {
                    fallback_plays.push(done);
                }
                Ok(())
            },
        )?;
    }

    // Pass 1d: Non-`scrobble_subject` unbound plays.
    let mut fallback_hits: Vec<FallbackSongHit> = Vec::new();
    if !fallback_plays.is_empty() {
        let mut obs_stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
        let c_pe_obs = obs_stmt.column_index("pe_id")?;
        let c_kind = obs_stmt.column_index("obs_kind")?;
        let c_record = obs_stmt.column_index("obs_record")?;
        let mut queued_titles: HashMap<TrackId, Option<String>> = HashMap::new();
        for chunk in fallback_plays.chunks(4_096) {
            let ids: Vec<i64> = chunk.iter().map(|p| p.pe_id).collect();
            let by_pe: FastHashMap<i64, &PendingUnbound> =
                chunk.iter().map(|p| (p.pe_id, p)).collect();
            let mut obs_rows = obs_stmt.query([serde_json::to_string(&ids)?])?;
            while let Some(row) = obs_rows.next()? {
                let pe_id: i64 = row.get(c_pe_obs)?;
                let Some(play) = by_pe.get(&pe_id) else {
                    continue;
                };
                let (Ok(kind), Ok(raw)) = (
                    row.get_ref(c_kind)?.as_str(),
                    row.get_ref(c_record)?.as_str(),
                ) else {
                    continue;
                };
                let Some(title) = obs_title(connection, kind, raw, &mut queued_titles)? else {
                    continue;
                };
                let tkey = title_key(&title);
                let Some((artist_slot, artist_row)) = resolve_unbound_song_slot(
                    &row_to_artist_slot,
                    &heard_artists,
                    play.primary_artist,
                    &tkey,
                ) else {
                    continue;
                };
                let title_key_id = intern_title_key(&mut title_keys, &mut key_to_id, tkey);
                if title_key_id == NO_TITLE_KEY {
                    continue;
                }
                let key = pack_song_key(artist_slot, title_key_id);
                let entry = unbound.entry(key).or_default();
                entry.lifetime.add_play_raw(
                    play.at_ms,
                    play.local_date,
                    filter.from,
                    filter.to,
                    today.now_ms,
                );
                if let Some(disp) = play.disposition {
                    if entry.artist_row.is_none_or(|cur| artist_row < cur) {
                        entry.artist_row = Some(artist_row);
                    }
                    entry.tally.add(disp, track_days);
                    fallback_hits.push(FallbackSongHit {
                        key,
                        disposition: disp,
                        local_hour: play.local_hour,
                        heard_album_id: play.heard_album_id,
                        raw_title: title.into_owned(),
                    });
                }
            }
        }
    }

    // Lazily fold undated counter windows only when a filter is active.
    let active_filter = match params.filter {
        Some(lf) => {
            let mut resolver = UnboundSongResolver::default();
            let bounds = filter_bounds::ensure_songs(
                connection,
                listener,
                (filter.from, filter.to),
                Some(&successors),
                &mut bound,
                &mut unbound,
                |pe_id, item_opt, primary_hid| {
                    let title_key_id =
                        match item_opt.and_then(|sid| subjects.get(sid, NO_TITLE_KEY)) {
                            Some(kid) => Some(kid),
                            None => resolver
                                .title(connection, pe_id)?
                                .and_then(|(_, tk)| key_to_id.get(&tk).copied()),
                        };
                    Ok(title_key_id.map(|kid| {
                        let artist_slot = primary_hid
                            .and_then(|hid| row_to_artist_slot.get(hid, NO_ARTIST_SLOT))
                            .map_or(0, |(s, _)| s);
                        pack_song_key(artist_slot, kid)
                    }))
                },
            )?;
            Some((lf, bounds))
        }
        None => None,
    };

    // Select only `[offset, offset + limit)` + boundary ties.
    enum LightCandidate {
        Bound {
            rid: i64,
            acc: LightBoundSong,
        },
        Unbound {
            key: u64,
            artist_slot: u32,
            title_key_id: u32,
            acc: LightUnboundSong,
        },
    }
    let bound_rids_all: Vec<i64> = bound.keys().copied().collect();
    let live_recordings = load_live_recording_ids(connection, &bound_rids_all)?;
    let mut candidates: Vec<(TallyRank, LightCandidate)> =
        Vec::with_capacity(bound.len() + unbound.len());
    for (rid, acc) in bound {
        if acc.tally.plays > 0
            && live_recordings.contains(&rid)
            && active_filter.is_none_or(|(lf, bounds)| {
                matches_heard_filter(
                    lf,
                    &acc.lifetime,
                    filter.from,
                    filter.to,
                    today.date,
                    bounds,
                )
            })
        {
            candidates.push((acc.tally.rank(order), LightCandidate::Bound { rid, acc }));
        }
    }
    for (key, acc) in unbound {
        if acc.tally.plays > 0
            && active_filter.is_none_or(|(lf, bounds)| {
                matches_heard_filter(
                    lf,
                    &acc.lifetime,
                    filter.from,
                    filter.to,
                    today.date,
                    bounds,
                )
            })
        {
            let artist_slot = (key >> 32) as u32;
            let title_key_id = (key & 0xffff_ffff) as u32;
            candidates.push((
                acc.tally.rank(order),
                LightCandidate::Unbound {
                    key,
                    artist_slot,
                    title_key_id,
                    acc,
                },
            ));
        }
    }
    let (window, strictly_before, total) = select_ranked_window(candidates, offset, limit);
    if window.is_empty() {
        return Ok(HeardSongs {
            songs: Vec::new(),
            total,
            library_revision: revision(connection)?,
        });
    }

    // Resolve tie-break keys only for the tiny window, sort, and slice to page.
    let bound_ids: Vec<i64> = window
        .iter()
        .filter_map(|c| match c {
            LightCandidate::Bound { rid, .. } => Some(*rid),
            LightCandidate::Unbound { .. } => None,
        })
        .collect();
    let bound_meta = load_bound_songs_meta(connection, &bound_ids)?;
    let empty_artist = ResolvedHeardArtist::default();
    enum PageSlotKind {
        Bound(i64),
        Unbound { key: u64, artist_slot: u32 },
    }
    struct SongWindowRow {
        rank: TallyRank,
        title_key: String,
        artist_key: String,
        tie: i64,
        kind: PageSlotKind,
        tally: LightSongTally,
        lifetime: LifetimeStats,
        item: HeardSong,
    }
    let mut window_rows: Vec<SongWindowRow> = Vec::with_capacity(window.len());
    for candidate in window {
        match candidate {
            LightCandidate::Bound { rid, acc } => {
                let Some(meta) = bound_meta.get(&rid) else {
                    continue;
                };
                let artist = if let Some(id) = meta.artist_id {
                    Some(HistorySubject::artist_id(id))
                } else {
                    unbound_artist_subject(&meta.artist_key)
                };
                window_rows.push(SongWindowRow {
                    rank: acc.tally.rank(order),
                    title_key: meta.title_key.clone(),
                    artist_key: meta.artist_key.clone(),
                    tie: rid,
                    kind: PageSlotKind::Bound(rid),
                    tally: acc.tally,
                    lifetime: acc.lifetime,
                    item: HeardSong {
                        subject: HistorySubject::song_recording(meta.recording_id),
                        artist_subject: artist,
                        title: meta.title.clone(),
                        artist_name: meta.artist_name.clone(),
                        image_id: None,
                        dominant_color: None,
                        albums: Vec::new(),
                        album_count: None,
                        heard: Heard::default(),
                    },
                });
            }
            LightCandidate::Unbound {
                key,
                artist_slot,
                title_key_id,
                acc,
            } => {
                let artist = acc
                    .artist_row
                    .and_then(|(_, hid)| heard_artists.get(&hid))
                    .unwrap_or(&empty_artist);
                let tkey = title_keys
                    .get(title_key_id as usize)
                    .cloned()
                    .unwrap_or_default();
                let Some(subject) = unbound_song_subject(&artist.key, &tkey) else {
                    continue;
                };
                window_rows.push(SongWindowRow {
                    rank: acc.tally.rank(order),
                    title_key: tkey,
                    artist_key: artist.key.clone(),
                    tie: -1,
                    kind: PageSlotKind::Unbound { key, artist_slot },
                    tally: acc.tally,
                    lifetime: acc.lifetime,
                    item: HeardSong {
                        subject,
                        artist_subject: artist.subject(),
                        title: String::new(),
                        artist_name: artist.name.clone(),
                        image_id: None,
                        dominant_color: None,
                        albums: Vec::new(),
                        album_count: None,
                        heard: Heard::default(),
                    },
                });
            }
        }
    }
    window_rows.sort_by(|a, b| {
        a.rank.cmp(&b.rank).then_with(|| {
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
    let mut page_rows: Vec<SongWindowRow> = window_rows
        .into_iter()
        .skip(offset - strictly_before)
        .take(limit)
        .collect();

    // Pass 2: Hydrate `days`, `albums`, `series`, and best `title` spelling
    // ONLY for the returned page. Kept inline rather than delegating to
    // `load_song_series` so it reuses pass 1's `subjects` IdMap and
    // `slot_to_hids` without re-loading `heard_artist` or re-parsing
    // `scrobble_subject` JSON on the 250k hot path.
    let mut page_bound_idx: FastHashMap<i64, usize> = FastHashMap::default();
    let mut page_unbound_idx: FastHashMap<u64, usize> = FastHashMap::default();
    let mut needed_artist_slots: BTreeSet<u32> = BTreeSet::new();
    for (idx, row) in page_rows.iter().enumerate() {
        match row.kind {
            PageSlotKind::Bound(cid) => {
                page_bound_idx.insert(cid, idx);
            }
            PageSlotKind::Unbound { key, artist_slot } => {
                page_unbound_idx.insert(key, idx);
                if artist_slot > 0 {
                    needed_artist_slots.insert(artist_slot);
                }
            }
        }
    }
    let mut page_albums: Vec<SmallCounts<i64>> = (0..page_rows.len())
        .map(|_| SmallCounts::default())
        .collect();
    let mut page_days: Vec<SmallDays> =
        (0..page_rows.len()).map(|_| SmallDays::default()).collect();
    let mut page_item_counts: Vec<SmallCounts<i64>> = (0..page_rows.len())
        .map(|_| SmallCounts::default())
        .collect();
    let mut page_fallback_spellings: Vec<HashMap<String, u64>> =
        (0..page_rows.len()).map(|_| HashMap::new()).collect();
    let series_by = params.series_by;
    let mut page_series: Vec<FastHashMap<i64, u64>> = if series_by.is_some() {
        (0..page_rows.len())
            .map(|_| FastHashMap::default())
            .collect()
    } else {
        Vec::new()
    };

    // Pass 2a: Bound page songs via `SONGS_BOUND_PAGE_DETAIL`.
    if !page_bound_idx.is_empty() {
        let mut query_recs: BTreeSet<i64> = page_bound_idx.keys().copied().collect();
        for &eid in successors.keys() {
            let cid = follow_successor(&successors, eid);
            if page_bound_idx.contains_key(&cid) {
                query_recs.insert(eid);
            }
        }
        let rec_vec: Vec<i64> = query_recs.into_iter().collect();
        let rec_json = serde_json::to_string(&rec_vec)?;
        let mut stmt = connection.prepare_cached(SONGS_BOUND_PAGE_DETAIL)?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_rec = stmt.column_index("recording_id")?;
        let mut rows = stmt.query((listener, &rec_json))?;
        while let Some(row) = rows.next()? {
            let dow = if need_when { row.get(c_dow)? } else { None };
            let hour = if need_cols { row.get(c_hour)? } else { None };
            let Some(disposition) = classify_scope(row.get(c_at)?, row.get(c_date)?, dow, hour)
            else {
                continue;
            };
            if matches!(disposition, PlayDisposition::Uncounted) {
                continue;
            }
            let rec: i64 = row.get(c_rec)?;
            let cid = follow_successor(&successors, rec);
            let Some(&slot) = page_bound_idx.get(&cid) else {
                continue;
            };
            if let PlayDisposition::Dated { local_date, .. } = disposition {
                if !track_days && let Some(d) = page_days.get_mut(slot) {
                    d.insert(local_date);
                }
                if let Some(by) = series_by
                    && let Some(bucket) = span_bucket_key(local_date, hour, by)
                    && let Some(map) = page_series.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }
            if let Some(aid) = row.get::<_, Option<i64>>(c_album)?
                && let Some(a) = page_albums.get_mut(slot)
            {
                a.add(aid);
            }
        }
    }

    // Pass 2b: Unbound page songs via `SONGS_UNBOUND_ARTIST_DETAIL`.
    // Stays inline on Pass 1's already-loaded `subjects` `IdMap` and
    // `slot_to_hids` rather than calling `walk_unbound_song_artists`, avoiding
    // re-loading `heard_artist` or re-parsing `scrobble_subject` JSON on the
    // 250k hot path while sharing `for_each_grouped_play`.
    if !needed_artist_slots.is_empty() {
        let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ARTIST_DETAIL)?;
        let c_pe = stmt.column_index("pe_id")?;
        let c_date = stmt.column_index("local_date")?;
        let c_at = stmt.column_index("at_ms")?;
        let c_dow = stmt.column_index("local_dow")?;
        let c_hour = stmt.column_index("local_hour")?;
        let c_album = stmt.column_index("heard_album_id")?;
        let c_item = stmt.column_index("source_item_id")?;
        let c_pa_id = stmt.column_index("pa_id")?;
        let c_ha_id = stmt.column_index("heard_artist_id")?;
        let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
        for artist_slot in needed_artist_slots {
            let hids = slot_to_hids
                .get(artist_slot as usize)
                .map_or(&[][..], Vec::as_slice);
            for &hid in hids {
                let rows = stmt.query((listener, hid))?;
                for_each_grouped_play(
                    rows,
                    c_pe,
                    c_pa_id,
                    c_ha_id,
                    |row, pe_id| {
                        let dow = if need_when { row.get(c_dow)? } else { None };
                        let local_hour = if need_cols { row.get(c_hour)? } else { None };
                        let Some(disposition) =
                            classify_scope(row.get(c_at)?, row.get(c_date)?, dow, local_hour)
                        else {
                            return Ok(None);
                        };
                        if matches!(disposition, PlayDisposition::Uncounted) {
                            return Ok(None);
                        }
                        Ok(Some((
                            pe_id,
                            disposition,
                            local_hour,
                            row.get::<_, Option<i64>>(c_album)?,
                            row.get::<_, Option<i64>>(c_item)?,
                        )))
                    },
                    |(pe_id, disposition, local_hour, heard_album_id, source_item_id),
                     primary_hid| {
                        let primary_slot = primary_hid
                            .and_then(|phid| row_to_artist_slot.get(phid, NO_ARTIST_SLOT))
                            .map_or(0, |(s, _)| s);
                        if primary_slot != artist_slot || !seen_pe.insert(pe_id) {
                            return Ok(());
                        }
                        let Some(sid) = source_item_id else {
                            return Ok(());
                        };
                        let Some(title_key_id) = subjects.get(sid, NO_TITLE_KEY) else {
                            return Ok(());
                        };
                        let key = pack_song_key(primary_slot, title_key_id);
                        let Some(&slot) = page_unbound_idx.get(&key) else {
                            return Ok(());
                        };
                        if let PlayDisposition::Dated { local_date, .. } = disposition {
                            if !track_days && let Some(d) = page_days.get_mut(slot) {
                                d.insert(local_date);
                            }
                            if let Some(by) = series_by
                                && let Some(bucket) = span_bucket_key(local_date, local_hour, by)
                                && let Some(map) = page_series.get_mut(slot)
                            {
                                *map.entry(bucket).or_default() += 1;
                            }
                        }
                        if let Some(aid) = heard_album_id
                            && let Some(a) = page_albums.get_mut(slot)
                        {
                            a.add(aid);
                        }
                        if let Some(ic) = page_item_counts.get_mut(slot) {
                            ic.add(sid);
                        }
                        Ok(())
                    },
                )?;
            }
        }
    }

    // Fold any non-scrobble-subject fallback plays that belong to songs on the
    // returned page.
    for hit in fallback_hits {
        if matches!(hit.disposition, PlayDisposition::Uncounted) {
            continue;
        }
        let Some(&slot) = page_unbound_idx.get(&hit.key) else {
            continue;
        };
        if let PlayDisposition::Dated { local_date, .. } = hit.disposition {
            if !track_days && let Some(d) = page_days.get_mut(slot) {
                d.insert(local_date);
            }
            if let Some(by) = series_by
                && let Some(bucket) = span_bucket_key(local_date, hit.local_hour, by)
                && let Some(map) = page_series.get_mut(slot)
            {
                *map.entry(bucket).or_default() += 1;
            }
        }
        if let Some(aid) = hit.heard_album_id
            && let Some(a) = page_albums.get_mut(slot)
        {
            a.add(aid);
        }
        if let Some(sp) = page_fallback_spellings.get_mut(slot) {
            *sp.entry(hit.raw_title).or_default() += 1;
        }
    }

    // Resolve raw title spellings ONLY for the winning page's `source_item_id`s.
    let mut item_ids: BTreeSet<i64> = BTreeSet::new();
    for counts in &page_item_counts {
        counts.for_each(|sid, _| {
            item_ids.insert(sid);
        });
    }
    let mut item_titles: FastHashMap<i64, String> = FastHashMap::default();
    if !item_ids.is_empty() {
        let id_vec: Vec<i64> = item_ids.into_iter().collect();
        let json = serde_json::to_string(&id_vec)?;
        let mut stmt = connection.prepare_cached(SCROBBLE_SUBJECTS_BY_IDS)?;
        let c_item = stmt.column_index("item_id")?;
        let c_pkey = stmt.column_index("pkey")?;
        let mut rows = stmt.query([&json])?;
        while let Some(row) = rows.next()? {
            let sid: i64 = row.get(c_item)?;
            if let Some(title) = row
                .get_ref(c_pkey)?
                .as_str()
                .ok()
                .and_then(scrobble_subject_title)
            {
                item_titles.insert(sid, title.into_owned());
            }
        }
    }

    // Hydrate page album metadata and recording fallback covers.
    let mut page_album_ids: BTreeSet<i64> = BTreeSet::new();
    for counts in &page_albums {
        counts.for_each(|aid, _| {
            page_album_ids.insert(aid);
        });
    }
    let album_meta = resolve_heard_albums_for_songs(connection, listener, &page_album_ids)?;
    let mut fallback_rids: Vec<i64> = Vec::new();
    for (idx, row) in page_rows.iter_mut().enumerate() {
        if let PageSlotKind::Unbound { .. } = row.kind {
            let mut spellings = page_fallback_spellings
                .get_mut(idx)
                .map(std::mem::take)
                .unwrap_or_default();
            if let Some(ic) = page_item_counts.get(idx) {
                ic.for_each(|sid, n| {
                    if let Some(title) = item_titles.get(&sid) {
                        *spellings.entry(title.clone()).or_default() += n;
                    }
                });
            }
            row.item.title = best_spelling(&spellings);
        }
        let mut cover = None;
        if let Some(ac) = page_albums.get(idx) {
            let built = build_song_albums(ac, &album_meta);
            row.item.albums = built.albums;
            row.item.album_count = built.album_count;
            cover = built.cover;
        }
        if let Some((img, color)) = cover {
            row.item.image_id = Some(img);
            row.item.dominant_color = color;
        } else if let PageSlotKind::Bound(cid) = row.kind {
            fallback_rids.push(cid);
        }
        let days_count = if track_days {
            row.tally.days.as_ref().map_or(0, SmallDays::len) as u64
        } else {
            page_days.get(idx).map_or(0, SmallDays::len) as u64
        };
        let first_date = row.tally.first.map(crate::history_pages::date);
        let last_date = row.tally.last.map(crate::history_pages::date);
        let series = series_by.map(|by| {
            page_series
                .get(idx)
                .map(|m| build_period_plays(m, by))
                .unwrap_or_default()
        });
        row.item.heard = Heard {
            plays: row.tally.plays,
            first_played_date: first_date,
            last_played_date: last_date,
            days: Some(days_count),
            lifetime_plays: None,
            lifetime_first_played_date: None,
            lifetime_last_played_date: None,
            last_played_before_scope: None,
            series,
        };
        row.lifetime.apply_to_heard(&mut row.item.heard);
    }
    if !fallback_rids.is_empty() {
        let fallback_covers = load_recording_fallback_covers(connection, &fallback_rids)?;
        for row in &mut page_rows {
            if row.item.image_id.is_none()
                && let PageSlotKind::Bound(cid) = row.kind
                && let Some((img, color)) = fallback_covers.get(&cid)
            {
                row.item.image_id = Some(*img);
                row.item.dominant_color = *color;
            }
        }
    }
    Ok(HeardSongs {
        songs: page_rows.into_iter().map(|r| r.item).collect(),
        total,
        library_revision: revision(connection)?,
    })
}

pub(crate) type SongLifetimeMaps = (
    FastHashMap<i64, LifetimeStats>,
    FastHashMap<(String, String), LifetimeStats>,
);

/// Walks `SONGS_UNBOUND_ARTIST_DETAIL` for a small set of `heard_artist` IDs,
/// grouping duplicate artist links via [`for_each_grouped_play`], filtering to
/// plays whose primary artist is in `target_artists`, deduplicating by `pe_id`,
/// and resolving each play's normalized title key (`scrobble_subject` fast path
/// with `UnboundSongResolver` fallback). Shared by [`load_song_lifetime_stats`]
/// and [`load_song_series`].
fn walk_unbound_song_artists(
    connection: &Connection,
    listener: i64,
    heard_artists: &HashMap<i64, ResolvedHeardArtist>,
    target_artists: &FastHashSet<&str>,
    target_hids: &[i64],
    need_cols: bool,
    mut on_play: impl FnMut(
        Option<i64>,
        Option<i64>,
        Option<i64>,
        Option<i64>,
        &str,
        String,
    ) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ARTIST_DETAIL)?;
    let c_pe = stmt.column_index("pe_id")?;
    let c_date = stmt.column_index("local_date")?;
    let c_at = stmt.column_index("at_ms")?;
    let c_dow = stmt.column_index("local_dow")?;
    let c_hour = stmt.column_index("local_hour")?;
    let c_ikind = stmt.column_index("item_kind")?;
    let c_pkey = stmt.column_index("pkey")?;
    let c_pa_id = stmt.column_index("pa_id")?;
    let c_ha_id = stmt.column_index("heard_artist_id")?;
    let mut seen_pe: FastHashSet<i64> = FastHashSet::default();
    let mut resolver = UnboundSongResolver::default();
    for &hid in target_hids {
        let rows = stmt.query((listener, hid))?;
        for_each_grouped_play(
            rows,
            c_pe,
            c_pa_id,
            c_ha_id,
            |row, pe_id| {
                let at_ms: Option<i64> = row.get(c_at)?;
                let local_date: Option<i64> = row.get(c_date)?;
                let (dow, hour) = if need_cols {
                    (row.get(c_dow)?, row.get(c_hour)?)
                } else {
                    (None, None)
                };
                let scrobble_tkey =
                    if row.get_ref(c_ikind)?.as_str().ok() == Some("scrobble_subject") {
                        row.get_ref(c_pkey)?
                            .as_str()
                            .ok()
                            .and_then(scrobble_subject_title_key)
                    } else {
                        None
                    };
                Ok(Some((pe_id, at_ms, local_date, dow, hour, scrobble_tkey)))
            },
            |(pe_id, at_ms, local_date, dow, hour, scrobble_tkey), primary_hid| {
                let ak = primary_hid
                    .and_then(|phid| heard_artists.get(&phid))
                    .map_or("", |info| info.key.as_str());
                if !target_artists.contains(ak) || !seen_pe.insert(pe_id) {
                    return Ok(());
                }
                let tkey = match scrobble_tkey {
                    Some(k) => Some(k),
                    None => resolver
                        .title(connection, pe_id)?
                        .map(|(_, k)| k)
                        .filter(|k| !k.is_empty()),
                };
                if let Some(tkey) = tkey {
                    on_play(at_ms, local_date, dow, hour, ak, tkey)?;
                }
                Ok(())
            },
        )?;
    }
    Ok(())
}

/// Loads all-time [`LifetimeStats`] for a set of bound recordings (following
/// `entity_successor` predecessors) and unbound `(artist_key, title_key)` songs,
/// lazily folding undated counter windows via `UNDATED_SONG_BOUNDS` only when
/// any target song has an `event_at_ms IS NULL` play.
pub(crate) fn load_song_lifetime_stats(
    connection: &Connection,
    listener: i64,
    bound_rids: &FastHashSet<i64>,
    unbound_keys: &FastHashSet<(String, String)>,
    from: Option<i64>,
    to: Option<i64>,
    today: Today,
) -> Result<(SongLifetimeMaps, filter_bounds::FilterBoundsLoaded), Error> {
    let mut bound_out: FastHashMap<i64, LifetimeStats> = FastHashMap::default();
    let mut unbound_out: FastHashMap<(String, String), LifetimeStats> = FastHashMap::default();
    let successors = if !bound_rids.is_empty() {
        Some(load_entity_successors(connection)?)
    } else {
        None
    };

    if let Some(successors) = &successors {
        let mut query_recs: BTreeSet<i64> = bound_rids.iter().copied().collect();
        for &eid in successors.keys() {
            let cid = follow_successor(successors, eid);
            if bound_rids.contains(&cid) {
                query_recs.insert(eid);
            }
        }
        let mut record_row = |rec: i64, at_ms: Option<i64>, local_date: Option<i64>| {
            let cid = follow_successor(successors, rec);
            if !bound_rids.contains(&cid) {
                return;
            }
            let entry = bound_out.entry(cid).or_default();
            entry.add_play_raw(at_ms, local_date, from, to, today.now_ms);
        };
        if query_recs.len() <= 512 {
            let rec_vec: Vec<i64> = query_recs.into_iter().collect();
            let rec_json = serde_json::to_string(&rec_vec)?;
            let mut stmt = connection.prepare_cached(SONGS_BOUND_PAGE_DETAIL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_rec = stmt.column_index("recording_id")?;
            let mut rows = stmt.query((listener, &rec_json))?;
            while let Some(row) = rows.next()? {
                record_row(row.get(c_rec)?, row.get(c_at)?, row.get(c_date)?);
            }
        } else {
            let mut stmt = connection.prepare_cached(SONGS_BOUND_ALL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_rec = stmt.column_index("recording_id")?;
            let mut rows = stmt.query([listener])?;
            while let Some(row) = rows.next()? {
                record_row(row.get(c_rec)?, row.get(c_at)?, row.get(c_date)?);
            }
        }
    }

    let heard_artists = if !unbound_keys.is_empty() {
        Some(load_heard_artists(connection)?)
    } else {
        None
    };

    if let Some(heard_artists) = &heard_artists {
        let mut target_artists: FastHashSet<&str> = FastHashSet::default();
        for (ak, _) in unbound_keys {
            target_artists.insert(ak.as_str());
        }
        let mut target_hids: Vec<i64> = heard_artists
            .iter()
            .filter_map(|(&hid, info)| target_artists.contains(info.key.as_str()).then_some(hid))
            .collect();
        target_hids.sort_unstable();

        if target_hids.len() <= 128 {
            walk_unbound_song_artists(
                connection,
                listener,
                heard_artists,
                &target_artists,
                &target_hids,
                false,
                |at_ms, local_date, _, _, ak, tkey| {
                    let key = (ak.to_owned(), tkey);
                    if unbound_keys.contains(&key) {
                        let entry = unbound_out.entry(key).or_default();
                        entry.add_play_raw(at_ms, local_date, from, to, today.now_ms);
                    }
                    Ok(())
                },
            )?;
        } else {
            // Large candidate set: single pass over `SONGS_UNBOUND_ALL`,
            // filtering to `target_artists` before title resolution.
            let mut target_titles: FastHashSet<&str> = FastHashSet::default();
            let mut target_by_artist: FastHashMap<&str, FastHashSet<&str>> = FastHashMap::default();
            for (ak, tk) in unbound_keys {
                target_titles.insert(tk.as_str());
                target_by_artist
                    .entry(ak.as_str())
                    .or_default()
                    .insert(tk.as_str());
            }
            let mut scrobble_keys: FastHashMap<i64, String> = FastHashMap::default();
            let mut scrobble_skipped: FastHashSet<i64> = FastHashSet::default();
            {
                let mut sources_stmt = connection.prepare_cached("SELECT id AS sid FROM source")?;
                let c_sid = sources_stmt.column_index("sid")?;
                let sources: Vec<i64> = sources_stmt
                    .query_map([], |row| row.get(c_sid))?
                    .collect::<Result<_, _>>()?;
                let mut stmt = connection.prepare_cached(SCROBBLE_SUBJECTS_SQL)?;
                let c_item = stmt.column_index("item_id")?;
                let c_pkey = stmt.column_index("pkey")?;
                for sid in sources {
                    let mut rows = stmt.query([sid])?;
                    while let Some(row) = rows.next()? {
                        let item_id: i64 = row.get(c_item)?;
                        if let Some(tkey) = row
                            .get_ref(c_pkey)?
                            .as_str()
                            .ok()
                            .and_then(scrobble_subject_title_key)
                        {
                            if target_titles.contains(tkey.as_str()) {
                                scrobble_keys.insert(item_id, tkey);
                            } else {
                                scrobble_skipped.insert(item_id);
                            }
                        }
                    }
                }
            }
            let mut fallback: Vec<(i64, String, Option<i64>, Option<i64>)> = Vec::new();
            {
                let mut stmt = connection.prepare_cached(SONGS_UNBOUND_ALL)?;
                let c_pe = stmt.column_index("pe_id")?;
                let c_date = stmt.column_index("local_date")?;
                let c_at = stmt.column_index("at_ms")?;
                let c_item = stmt.column_index("source_item_id")?;
                let c_pa_id = stmt.column_index("pa_id")?;
                let c_ha_id = stmt.column_index("heard_artist_id")?;
                let rows = stmt.query([listener])?;
                for_each_grouped_play(
                    rows,
                    c_pe,
                    c_pa_id,
                    c_ha_id,
                    |row, pe_id| {
                        Ok(Some((
                            pe_id,
                            row.get::<_, Option<i64>>(c_at)?,
                            row.get::<_, Option<i64>>(c_date)?,
                            row.get::<_, Option<i64>>(c_item)?,
                        )))
                    },
                    |(pe_id, at_ms, local_date, source_item_id), primary_hid| {
                        let ak = primary_hid
                            .and_then(|phid| heard_artists.get(&phid))
                            .map_or("", |info| info.key.as_str());
                        if !target_artists.contains(ak) {
                            return Ok(());
                        }
                        if let Some(sid) = source_item_id {
                            if let Some(tkey) = scrobble_keys.get(&sid) {
                                if target_by_artist
                                    .get(ak)
                                    .is_some_and(|ts| ts.contains(tkey.as_str()))
                                {
                                    let entry = unbound_out
                                        .entry((ak.to_owned(), tkey.clone()))
                                        .or_default();
                                    entry.add_play_raw(at_ms, local_date, from, to, today.now_ms);
                                }
                            } else if !scrobble_skipped.contains(&sid) {
                                fallback.push((pe_id, ak.to_owned(), at_ms, local_date));
                            }
                        } else {
                            fallback.push((pe_id, ak.to_owned(), at_ms, local_date));
                        }
                        Ok(())
                    },
                )?;
            }
            if !fallback.is_empty() {
                let mut obs_stmt = connection.prepare_cached(SONGS_OBS_BY_PLAY)?;
                let c_pe_obs = obs_stmt.column_index("pe_id")?;
                let c_kind = obs_stmt.column_index("obs_kind")?;
                let c_record = obs_stmt.column_index("obs_record")?;
                let mut queued_titles: HashMap<TrackId, Option<String>> = HashMap::new();
                for chunk in fallback.chunks(4_096) {
                    let ids: Vec<i64> = chunk.iter().map(|(id, _, _, _)| *id).collect();
                    let by_pe: FastHashMap<i64, (&str, Option<i64>, Option<i64>)> = chunk
                        .iter()
                        .map(|(id, ak, at, d)| (*id, (ak.as_str(), *at, *d)))
                        .collect();
                    let mut obs_rows = obs_stmt.query([serde_json::to_string(&ids)?])?;
                    while let Some(row) = obs_rows.next()? {
                        let pe_id: i64 = row.get(c_pe_obs)?;
                        let Some(&(ak, at_ms, local_date)) = by_pe.get(&pe_id) else {
                            continue;
                        };
                        let (Ok(kind), Ok(raw)) = (
                            row.get_ref(c_kind)?.as_str(),
                            row.get_ref(c_record)?.as_str(),
                        ) else {
                            continue;
                        };
                        let Some(title) = obs_title(connection, kind, raw, &mut queued_titles)?
                        else {
                            continue;
                        };
                        let tkey = title_key(&title);
                        if tkey.is_empty() {
                            continue;
                        }
                        let key = (ak.to_owned(), tkey);
                        if unbound_keys.contains(&key) {
                            let entry = unbound_out.entry(key).or_default();
                            entry.add_play_raw(at_ms, local_date, from, to, today.now_ms);
                        }
                    }
                }
            }
        }
    }

    let mut resolver = UnboundSongResolver::default();
    let bounds = filter_bounds::ensure_songs(
        connection,
        listener,
        (from, to),
        successors.as_ref(),
        &mut bound_out,
        &mut unbound_out,
        |pe_id, _, primary_hid| {
            let Some(ha_map) = &heard_artists else {
                return Ok(None);
            };
            let ak = primary_hid
                .and_then(|phid| ha_map.get(&phid))
                .map_or("", |info| info.key.as_str());
            Ok(resolver
                .title(connection, pe_id)?
                .map(|(_, tkey)| (ak.to_owned(), tkey)))
        },
    )?;

    Ok(((bound_out, unbound_out), bounds))
}

/// Computes per-row [`PeriodPlays`] series only for the returned song page in
/// scoped `history.songs` (sharing [`walk_unbound_song_artists`] with
/// [`load_song_lifetime_stats`]).
fn load_song_series(
    connection: &Connection,
    listener: i64,
    page: &[(Option<i64>, HeardSong)],
    subject: Option<&ResolvedSubject>,
    filter: CountedFilter,
    by: SpanGranularity,
) -> Result<Vec<Vec<PeriodPlays>>, Error> {
    let mut counts: Vec<FastHashMap<i64, u64>> =
        (0..page.len()).map(|_| FastHashMap::default()).collect();
    if page.is_empty() {
        return Ok(Vec::new());
    }
    let mut bound_slots: FastHashMap<i64, usize> = FastHashMap::default();
    let mut unbound_slots: FastHashMap<(String, String), usize> = FastHashMap::default();
    for (idx, (rid, item)) in page.iter().enumerate() {
        if let Some(cid) = rid {
            bound_slots.insert(*cid, idx);
        } else if let HistorySubject::Song {
            artist_key: Some(ak),
            title_key: Some(tk),
            ..
        } = &item.subject
        {
            unbound_slots.insert((ak.clone(), tk.clone()), idx);
        }
    }

    if subject.is_some() {
        struct SongSeriesSink<'a> {
            by: SpanGranularity,
            bound_slots: &'a FastHashMap<i64, usize>,
            unbound_slots: &'a FastHashMap<(usize, usize), usize>,
            counts: &'a mut [FastHashMap<i64, u64>],
        }
        impl SongPlaySink for SongSeriesSink<'_> {
            const NEED_HOUR: bool = true;
            const NEED_OFFSET: bool = false;

            fn on_bound(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
                _: Option<i32>,
                _: Option<i64>,
                cid: i64,
            ) {
                if let PlayDisposition::Dated { local_date, .. } = disposition
                    && let Some(&slot) = self.bound_slots.get(&cid)
                    && let Some(bucket) = span_bucket_key(local_date, local_hour, self.by)
                    && let Some(map) = self.counts.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }

            fn on_unbound(
                &mut self,
                disposition: PlayDisposition,
                local_hour: Option<i64>,
                _: Option<i32>,
                _: Option<i64>,
                song: UnboundSongPlay,
            ) {
                if let PlayDisposition::Dated { local_date, .. } = disposition
                    && let Some(&slot) = self
                        .unbound_slots
                        .get(&(song.artist_slot, song.title_key_id))
                    && let Some(bucket) = span_bucket_key(local_date, local_hour, self.by)
                    && let Some(map) = self.counts.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }

            fn on_unresolved(
                &mut self,
                _: PlayDisposition,
                _: Option<i64>,
                _: Option<i32>,
                _: Option<i64>,
            ) {
            }
        }
        let mut interner = SongInterner::new(connection)?;
        let mut interned_unbound: FastHashMap<(usize, usize), usize> = FastHashMap::default();
        if !unbound_slots.is_empty() {
            let mut key_to_aslot: FastHashMap<&str, usize> = FastHashMap::default();
            key_to_aslot.insert("", 0);
            for (&hid, info) in &interner.heard_artists {
                if let Some((slot, _)) = interner.row_to_artist_slot.get(hid, NO_ARTIST_SLOT) {
                    key_to_aslot.insert(info.key.as_str(), slot as usize);
                }
            }
            for ((ak, tk), &slot) in &unbound_slots {
                let Some(&aslot) = key_to_aslot.get(ak.as_str()) else {
                    continue;
                };
                let tkey_id = match interner.key_to_id.get(tk) {
                    Some(&id) => id,
                    None => {
                        let id = interner.title_keys.len();
                        interner.title_keys.push(tk.clone());
                        interner.key_to_id.insert(tk.clone(), id);
                        id
                    }
                };
                interned_unbound.insert((aslot, tkey_id), slot);
            }
        }
        let mut sink = SongSeriesSink {
            by,
            bound_slots: &bound_slots,
            unbound_slots: &interned_unbound,
            counts: &mut counts,
        };
        for_each_song_play(
            connection,
            listener,
            subject,
            filter,
            &mut interner,
            &mut sink,
        )?;
    } else {
        let need_cols = filter.when.is_some() || span_needs_hour(by);
        if !bound_slots.is_empty() {
            let successors = load_entity_successors(connection)?;
            let mut query_recs: BTreeSet<i64> = bound_slots.keys().copied().collect();
            for &eid in successors.keys() {
                let cid = follow_successor(&successors, eid);
                if bound_slots.contains_key(&cid) {
                    query_recs.insert(eid);
                }
            }
            let rec_vec: Vec<i64> = query_recs.into_iter().collect();
            let rec_json = serde_json::to_string(&rec_vec)?;
            let mut stmt = connection.prepare_cached(SONGS_BOUND_PAGE_DETAIL)?;
            let c_date = stmt.column_index("local_date")?;
            let c_at = stmt.column_index("at_ms")?;
            let c_hour = stmt.column_index("local_hour")?;
            let c_dow = stmt.column_index("local_dow")?;
            let c_rec = stmt.column_index("recording_id")?;
            let mut rows = stmt.query((listener, &rec_json))?;
            while let Some(row) = rows.next()? {
                let rec: i64 = row.get(c_rec)?;
                let cid = follow_successor(&successors, rec);
                let Some(&slot) = bound_slots.get(&cid) else {
                    continue;
                };
                let (dow, hour) = if need_cols {
                    (row.get(c_dow)?, row.get(c_hour)?)
                } else {
                    (None, None)
                };
                let Some(PlayDisposition::Dated { local_date, .. }) =
                    filter.classify_cols(row.get(c_at)?, row.get(c_date)?, dow, hour)
                else {
                    continue;
                };
                if let Some(bucket) = span_bucket_key(local_date, hour, by)
                    && let Some(map) = counts.get_mut(slot)
                {
                    *map.entry(bucket).or_default() += 1;
                }
            }
        }
        if !unbound_slots.is_empty() {
            let heard_artists = load_heard_artists(connection)?;
            let mut target_artists: FastHashSet<&str> = FastHashSet::default();
            for (ak, _) in unbound_slots.keys() {
                target_artists.insert(ak.as_str());
            }
            let mut target_hids: Vec<i64> = heard_artists
                .iter()
                .filter_map(|(&hid, info)| {
                    target_artists.contains(info.key.as_str()).then_some(hid)
                })
                .collect();
            target_hids.sort_unstable();
            walk_unbound_song_artists(
                connection,
                listener,
                &heard_artists,
                &target_artists,
                &target_hids,
                need_cols,
                |at_ms, local_date, dow, hour, ak, tkey| {
                    let Some(PlayDisposition::Dated { local_date, .. }) =
                        filter.classify_cols(at_ms, local_date, dow, hour)
                    else {
                        return Ok(());
                    };
                    if let Some(&slot) = unbound_slots.get(&(ak.to_owned(), tkey))
                        && let Some(bucket) = span_bucket_key(local_date, hour, by)
                        && let Some(map) = counts.get_mut(slot)
                    {
                        *map.entry(bucket).or_default() += 1;
                    }
                    Ok(())
                },
            )?;
        }
    }

    Ok(counts
        .iter()
        .map(|map| build_period_plays(map, by))
        .collect())
}

/// Applies preloaded or page-scoped [`LifetimeStats`] to a page of hydrated
/// `(Option<recording_id>, HeardSong)` rows.
pub(crate) fn apply_song_lifetime_stats(
    rows: &mut [(Option<i64>, HeardSong)],
    bound_stats: &FastHashMap<i64, LifetimeStats>,
    unbound_stats: &FastHashMap<(String, String), LifetimeStats>,
) {
    for (rid, item) in rows {
        if let Some(cid) = rid {
            if let Some(lt) = bound_stats.get(cid) {
                lt.apply_to_heard(&mut item.heard);
            }
        } else if let HistorySubject::Song {
            artist_key: Some(ak),
            title_key: Some(tk),
            ..
        } = &item.subject
            && let Some(lt) = unbound_stats.get(&(ak.clone(), tk.clone()))
        {
            lt.apply_to_heard(&mut item.heard);
        }
    }
}

/// Every song heard in the queried period, ranked by recording when bound or
/// by `(artistKey, titleKey)` when unbound, with every album it was heard on.
/// One-row ranked song read for `describe_subject`, returning the song's
/// `HeardSong` row (sharing `for_each_song_play` and `hydrate_song_window`)
/// when it has at least one counted all-time play.
fn song_for_subject(
    connection: &Connection,
    listener: i64,
    resolved: &ResolvedSubject,
    today: Today,
) -> Result<Option<HeardSong>, Error> {
    let mut interner = match resolved {
        ResolvedSubject::Recording(_) => SongInterner::empty(),
        ResolvedSubject::UnboundSong { artists, .. } => {
            SongInterner::for_artist_ids(connection, artists)?
        }
        _ => return Ok(None),
    };
    let filter = CountedFilter {
        from: None,
        to: None,
        when: None,
        today,
    };
    let mut sink = SongsListSink {
        bound: HashMap::new(),
        unbound: HashMap::new(),
    };
    for_each_song_play(
        connection,
        listener,
        Some(resolved),
        filter,
        &mut interner,
        &mut sink,
    )?;
    let mut candidates = Vec::new();
    for (rid, acc) in sink.bound {
        if acc.tally.plays > 0 {
            candidates.push(SongCandidate::Bound { rid, acc });
        }
    }
    for ((_, title_key_id), acc) in sink.unbound {
        if acc.tally.plays > 0 {
            candidates.push(SongCandidate::Unbound { title_key_id, acc });
        }
    }
    if candidates.is_empty() {
        return Ok(None);
    }
    let rows = hydrate_song_window(connection, listener, candidates, &interner, None, 0, 1)?;
    Ok(rows.into_iter().next().map(|(_, song)| song))
}

fn songs(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    validated: ValidatedHeardRequest,
    today: Today,
) -> Result<HeardSongs, Error> {
    let Some(HeardScope { filter, subject }) =
        resolve_heard_scope(connection, params, validated, today)?
    else {
        return Ok(HeardSongs {
            songs: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    if subject.is_none() && (!filter.dated_only() || params.filter.is_some()) {
        return songs_two_pass(connection, listener, params, filter, today);
    }
    let mut interner = SongInterner::new(connection)?;
    let mut sink = SongsListSink {
        bound: HashMap::new(),
        unbound: HashMap::new(),
    };
    for_each_song_play(
        connection,
        listener,
        subject.as_ref(),
        filter,
        &mut interner,
        &mut sink,
    )?;

    let mut preloaded_lifetime: Option<SongLifetimeMaps> = None;
    if let Some(list_filter) = params.filter {
        let bound_rids: FastHashSet<i64> = sink
            .bound
            .iter()
            .filter_map(|(&rid, acc)| (acc.tally.plays > 0).then_some(rid))
            .collect();
        let mut unbound_keys: FastHashSet<(String, String)> = FastHashSet::default();
        for (&(_, title_key_id), acc) in &sink.unbound {
            if acc.tally.plays == 0 {
                continue;
            }
            let ak = acc
                .artist_row
                .and_then(|(_, hid)| interner.heard_artists.get(&hid))
                .map_or("", |info| info.key.as_str());
            let tk = interner
                .title_keys
                .get(title_key_id)
                .map_or("", String::as_str);
            unbound_keys.insert((ak.to_owned(), tk.to_owned()));
        }
        let ((b_stats, u_stats), bounds) = load_song_lifetime_stats(
            connection,
            listener,
            &bound_rids,
            &unbound_keys,
            filter.from,
            filter.to,
            today,
        )?;
        sink.bound.retain(|rid, acc| {
            acc.tally.plays > 0
                && b_stats.get(rid).is_some_and(|lt| {
                    matches_heard_filter(
                        list_filter,
                        lt,
                        filter.from,
                        filter.to,
                        today.date,
                        bounds,
                    )
                })
        });
        sink.unbound.retain(|&(_, title_key_id), acc| {
            if acc.tally.plays == 0 {
                return false;
            }
            let ak = acc
                .artist_row
                .and_then(|(_, hid)| interner.heard_artists.get(&hid))
                .map_or("", |info| info.key.as_str());
            let tk = interner
                .title_keys
                .get(title_key_id)
                .map_or("", String::as_str);
            u_stats
                .get(&(ak.to_owned(), tk.to_owned()))
                .is_some_and(|lt| {
                    matches_heard_filter(
                        list_filter,
                        lt,
                        filter.from,
                        filter.to,
                        today.date,
                        bounds,
                    )
                })
        });
        preloaded_lifetime = Some((b_stats, u_stats));
    }

    if !sink.bound.is_empty() {
        let bound_ids: Vec<i64> = sink.bound.keys().copied().collect();
        let live_recordings = load_live_recording_ids(connection, &bound_ids)?;
        sink.bound.retain(|rid, _| live_recordings.contains(rid));
    }

    let order = params.order.unwrap_or_default();
    let offset = params.offset.unwrap_or(0) as usize;
    let limit = params.limit.unwrap_or(DEFAULT_HEARD).min(MAX_SONGS) as usize;
    let (window, strictly_before, total) =
        select_song_candidates(sink.bound, sink.unbound, order, offset, limit);
    if window.is_empty() {
        return Ok(HeardSongs {
            songs: Vec::new(),
            total,
            library_revision: revision(connection)?,
        });
    }
    let mut rows = hydrate_song_window(
        connection,
        listener,
        window,
        &interner,
        params.order,
        offset - strictly_before,
        limit,
    )?;
    let (b_stats, u_stats) = match preloaded_lifetime {
        Some(stats) => stats,
        None => {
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
            load_song_lifetime_stats(
                connection,
                listener,
                &bound_rids,
                &unbound_keys,
                filter.from,
                filter.to,
                today,
            )?
            .0
        }
    };
    apply_song_lifetime_stats(&mut rows, &b_stats, &u_stats);
    if let Some(by) = params.series_by {
        let all_series =
            load_song_series(connection, listener, &rows, subject.as_ref(), filter, by)?;
        for ((_, item), series) in rows.iter_mut().zip(all_series) {
            item.heard.series = Some(series);
        }
    }
    Ok(HeardSongs {
        songs: rows.into_iter().map(|(_, item)| item).collect(),
        total,
        library_revision: revision(connection)?,
    })
}

/// Converts bound/unbound song maps into ranked candidates and selects the
/// requested window via [`select_ranked_window`].
pub(crate) fn select_song_candidates(
    bound: HashMap<i64, BoundSongAcc>,
    unbound: HashMap<(usize, usize), UnboundSongAcc>,
    order: HeardOrder,
    offset: usize,
    limit: usize,
) -> (Vec<SongCandidate>, usize, u64) {
    let mut candidates: Vec<(TallyRank, SongCandidate)> =
        Vec::with_capacity(bound.len() + unbound.len());
    for (rid, acc) in bound {
        if acc.tally.plays > 0 {
            candidates.push((
                TallyRank::of(&acc.tally, order),
                SongCandidate::Bound { rid, acc },
            ));
        }
    }
    for ((_, title_key_id), acc) in unbound {
        if acc.tally.plays > 0 {
            candidates.push((
                TallyRank::of(&acc.tally, order),
                SongCandidate::Unbound { title_key_id, acc },
            ));
        }
    }
    select_ranked_window(candidates, offset, limit)
}

/// Hydrates recording, artist, spelling, and album metadata for only the
/// selected song window and slices the exact requested page, retaining each
/// bound song's canonical `recording.id`.
pub(crate) fn hydrate_song_window(
    connection: &Connection,
    listener: i64,
    window: Vec<SongCandidate>,
    interner: &SongInterner,
    order: Option<HeardOrder>,
    window_offset: usize,
    limit: usize,
) -> Result<Vec<(Option<i64>, HeardSong)>, Error> {
    let bound_ids: Vec<i64> = window
        .iter()
        .filter_map(|c| match c {
            SongCandidate::Bound { rid, .. } => Some(*rid),
            SongCandidate::Unbound { .. } => None,
        })
        .collect();
    let bound_meta = load_bound_songs_meta(connection, &bound_ids)?;
    let empty_artist = ResolvedHeardArtist::default();
    let mut listed = Vec::with_capacity(window.len());
    for candidate in window {
        match candidate {
            SongCandidate::Bound { rid, acc } => {
                // `play_event.recording_id` and `entity_successor` target
                // existing `recording(id)` rows, so `total` stays exact.
                let Some(meta) = bound_meta.get(&rid) else {
                    continue;
                };
                let artist = if let Some(id) = meta.artist_id {
                    Some(HistorySubject::artist_id(id))
                } else {
                    unbound_artist_subject(&meta.artist_key)
                };
                listed.push(Listed {
                    title_key: meta.title_key.clone(),
                    artist_key: meta.artist_key.clone(),
                    tie: rid,
                    tally: acc.tally,
                    item: (
                        Some(rid),
                        HeardSong {
                            subject: HistorySubject::song_recording(meta.recording_id),
                            artist_subject: artist,
                            title: meta.title.clone(),
                            artist_name: meta.artist_name.clone(),
                            image_id: None,
                            dominant_color: None,
                            albums: Vec::new(),
                            album_count: None,
                            heard: Heard::default(),
                        },
                        acc.albums,
                    ),
                });
            }
            SongCandidate::Unbound { title_key_id, acc } => {
                let artist = acc
                    .artist_row
                    .and_then(|(_, hid)| interner.heard_artists.get(&hid))
                    .unwrap_or(&empty_artist);
                let tkey = interner
                    .title_keys
                    .get(title_key_id)
                    .cloned()
                    .unwrap_or_default();
                let Some(subject) = unbound_song_subject(&artist.key, &tkey) else {
                    continue;
                };
                listed.push(Listed {
                    title_key: tkey,
                    artist_key: artist.key.clone(),
                    tie: -1,
                    tally: acc.tally,
                    item: (
                        None,
                        HeardSong {
                            subject,
                            artist_subject: artist.subject(),
                            title: interner.best_spelling(&acc.spellings),
                            artist_name: artist.name.clone(),
                            image_id: None,
                            dominant_color: None,
                            albums: Vec::new(),
                            album_count: None,
                            heard: Heard::default(),
                        },
                        acc.albums,
                    ),
                });
            }
        }
    }
    let window_params = HeardListParams {
        order,
        offset: Some(u32::try_from(window_offset).unwrap_or(0)),
        limit: Some(u32::try_from(limit).unwrap_or(MAX_HEARD)),
        ..HeardListParams::default()
    };
    let (paged, _) = page(listed, &window_params);
    let mut page_album_ids: BTreeSet<i64> = BTreeSet::new();
    for entry in &paged {
        entry.item.2.for_each(|aid, _| {
            page_album_ids.insert(aid);
        });
    }
    let album_meta = resolve_heard_albums_for_songs(connection, listener, &page_album_ids)?;
    let mut rows: Vec<(Option<i64>, HeardSong)> = paged
        .into_iter()
        .map(|entry| {
            let (rid, mut item, album_counts) = entry.item;
            let built = build_song_albums(&album_counts, &album_meta);
            item.albums = built.albums;
            item.album_count = built.album_count;
            if let Some((img, color)) = built.cover {
                item.image_id = Some(img);
                item.dominant_color = color;
            }
            item.heard = entry.tally.into_heard();
            (rid, item)
        })
        .collect();
    let fallback_rids: Vec<i64> = rows
        .iter()
        .filter_map(|(rid, item)| item.image_id.is_none().then_some(*rid).flatten())
        .collect();
    let fallback_covers = load_recording_fallback_covers(connection, &fallback_rids)?;
    for (rid, item) in &mut rows {
        if item.image_id.is_none()
            && let Some((img, color)) = rid.and_then(|id| fallback_covers.get(&id))
        {
            item.image_id = Some(*img);
            item.dominant_color = *color;
        }
    }
    Ok(rows)
}

impl crate::History<'_> {
    /// `history.artists`: every artist `listener` heard, with files or not,
    /// read `today`.
    pub fn heard_artists(
        &self,
        listener: Id,
        params: HeardListParams,
        today: Today,
    ) -> Result<HeardArtists, Error> {
        let validated = validate_heard_list_request(&params, false)?;
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            let mut found = artists(connection, listener, &params, validated, today)?;
            shorten(&mut found)?;
            Ok(found)
        })
    }

    /// `history.albums`: every album `listener` heard, with files or not,
    /// read `today`.
    pub fn heard_albums(
        &self,
        listener: Id,
        params: HeardListParams,
        today: Today,
    ) -> Result<HeardAlbums, Error> {
        let validated = validate_heard_list_request(&params, false)?;
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            let mut found = albums(connection, listener, &params, validated, today)?;
            shorten(&mut found)?;
            Ok(found)
        })
    }

    /// `history.songs`: every song `listener` heard, ranked by recording when
    /// bound or by `(artistKey, titleKey)` when unbound, read `today`.
    pub fn heard_songs(
        &self,
        listener: Id,
        params: HeardListParams,
        today: Today,
    ) -> Result<HeardSongs, Error> {
        let validated = validate_heard_list_request(&params, true)?;
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            let mut found = songs(connection, listener, &params, validated, today)?;
            shorten(&mut found)?;
            Ok(found)
        })
    }
}

#[cfg(test)]
mod tests;
