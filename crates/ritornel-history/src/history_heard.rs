//! Who and what each play was of, when there are no files for it: the
//! rows the History lists are read from, `heard_artist` and `heard_album`,
//! and each play's links to them. A play bound to a song is linked to the
//! library's artists and record; any other to its names, and a name is
//! found to be the library's apart from the play, whenever the catalog
//! changes. See "History by artist and album" in docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{
    ArtistId, DEFAULT_HEARD, Heard, HeardAlbum, HeardAlbums, HeardArtist, HeardArtists,
    HeardListParams, HeardOrder, HeardSong, HeardSongs, HistoryWhen, MAX_HEARD, SongAlbum, TrackId,
};
use ritornel_domain::history::{PlayDisposition, WhenFilter, classify_play};
use ritornel_domain::normalize::{album_key, artist_key, artist_spelling, title_key};
use ritornel_store::{HistoryInputs, HistorySnapshotToken};
use rusqlite::{Connection, OptionalExtension};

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

/// What an unbound import's record gives for song title.
#[derive(serde::Deserialize)]
struct UnboundNamed {
    title: Option<String>,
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
    pub(crate) fn finish(mut self) -> Result<(), Error> {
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
                self.moved.groups.extend(group);
                parents.extend(parent);
            } else if self.is_name("heard_album", *album)? {
                self.connection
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
                self.moved.artists.extend(library);
            } else if self.is_name("heard_artist", *artist)? {
                self.connection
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
            }
        }
        if self.library_moved {
            return find_names(self.connection, self.rev, &mut self.catalog, None);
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
        find_names(self.connection, self.rev, &mut self.catalog, these)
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
    linker.finish()?;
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
            "pe.heard_album_id AS heard_album_id, pe.recording_id AS recording_id ",
            $from,
            " WHERE ",
            $where_clause
        )
    };
}

/// Covering-index scan of all counted artist links for one listener.
pub(crate) const ARTIST_TALLIES_ALL: &str = concat!(
    "SELECT heard_artist_id AS key_id, local_date_ymd AS local_date, event_at_ms AS at_ms ",
    "FROM play_event_artist WHERE listener_id = ?1 AND counted = 1"
);

/// Covering-index scan of all counted album links for one listener.
pub(crate) const ALBUM_TALLIES_ALL: &str = concat!(
    "SELECT heard_album_id AS key_id, local_date_ymd AS local_date, event_at_ms AS at_ms ",
    "FROM play_event WHERE listener_id = ?1 AND counts = 1 AND excluded = 0 ",
    "AND heard_album_id IS NOT NULL"
);

/// Counted, dated plays of one listener inside an inclusive `YYYYMMDD` range,
/// seeking `counted_date (listener_id, local_date_ymd)`.
pub(crate) const DATED_PLAYS_RANGE: &str = counted_plays_sql!(
    "FROM play_event pe",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 \
     AND pe.local_date_ymd IS NOT NULL AND pe.local_date_ymd >= ?2 AND pe.local_date_ymd <= ?3"
);

/// Every counted play of one listener (dated and undated), seeking
/// `play_event_counted`.
pub(crate) const COUNTED_PLAYS_ALL: &str = counted_plays_sql!(
    "FROM play_event pe INDEXED BY play_event_counted",
    "pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0"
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

/// Validates and converts a wire [`HistoryWhen`] into a domain [`WhenFilter`].
pub(crate) fn parse_when(when: Option<&HistoryWhen>) -> Result<Option<WhenFilter>, Error> {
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
#[derive(Debug, Clone)]
pub(crate) struct ResolvedHeardArtist {
    /// Canonical library artist row ID, if this row belongs to a library artist.
    pub(crate) canonical_artist: Option<i64>,
    pub(crate) artist_id: Option<ArtistId>,
    pub(crate) key: String,
    pub(crate) name: String,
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
    let mut out = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let hid: i64 = row.get("hid")?;
        let cid: Option<i64> = row.get("cid")?;
        let resolved = match cid {
            Some(cid) => {
                let name = row.get::<_, Option<String>>("cname")?.unwrap_or_default();
                let key = artist_key(&name);
                ResolvedHeardArtist {
                    canonical_artist: Some(cid),
                    artist_id: Some(Id::from_bytes(row.get("cuuid")?).into()),
                    key,
                    name,
                }
            }
            None => ResolvedHeardArtist {
                canonical_artist: None,
                artist_id: None,
                key: row.get("nkey")?,
                name: row.get("nname")?,
            },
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

/// Resolves an artist reference (`artistId` or `key`, never both) into all
/// matching `heard_artist.id` rows.
pub(crate) fn resolve_artist_heard_ids(
    connection: &Connection,
    artist_id: Option<ArtistId>,
    key: Option<&str>,
) -> Result<Option<Vec<i64>>, Error> {
    let cid = match (artist_id, key) {
        (Some(id), None) => canonical_artist_by_uuid(connection, id.into())?,
        (None, Some(key)) => match only(library_artists(connection)?.get(key)) {
            Some(cid) => Some(cid),
            None => {
                let row: Option<i64> = connection
                    .prepare_cached("SELECT id AS hid FROM heard_artist WHERE name_key = ?1")?
                    .query_row([key], |row| row.get("hid"))
                    .optional()?;
                return Ok(row.map(|id| vec![id]));
            }
        },
        _ => {
            return Err(Error::Invalid(
                "name the artist by its ID or by its key, and not both",
            ));
        }
    };
    let Some(cid) = cid else { return Ok(None) };
    let mut stmt = connection.prepare_cached(
        "SELECT h.id AS hid FROM heard_artist h
         LEFT JOIN entity_successor sa ON sa.entity_id = coalesce(h.artist_id, h.library_artist_id)
         WHERE coalesce(sa.successor_id, h.artist_id, h.library_artist_id) = ?1",
    )?;
    Ok(Some(
        stmt.query_map([cid], |row| row.get("hid"))?
            .collect::<Result<_, _>>()?,
    ))
}

/// Resolves an album reference (`AlbumRef` or `(artist_key, key)`) into all
/// matching `heard_album.id` rows.
pub(crate) fn resolve_album_heard_ids(
    connection: &Connection,
    album: Option<ritornel_contract::AlbumRef>,
    artist_key_in: Option<&str>,
    key_in: Option<&str>,
) -> Result<Option<Vec<i64>>, Error> {
    let gid = match (album, artist_key_in, key_in) {
        (Some(album), None, None) => canonical_group_by_ref(connection, album)?,
        (None, Some(akey), Some(key)) => {
            let artist = only(library_artists(connection)?.get(akey));
            if let Some(artist) = artist
                && let Some(gid) = record_named(Some(&records_of(connection, artist)?), key)
            {
                Some(gid)
            } else {
                let row: Option<i64> = connection
                    .prepare_cached(
                        "SELECT h.id AS hid FROM heard_album h
                         JOIN heard_artist ha ON ha.id = h.heard_artist_id
                         WHERE ha.name_key = ?1 AND h.name_key = ?2",
                    )?
                    .query_row([akey, key], |row| row.get("hid"))
                    .optional()?;
                return Ok(row.map(|id| vec![id]));
            }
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

/// Resolved subject for `history.span` and `history.plays`.
pub(crate) enum ResolvedSubject {
    Artists(Vec<i64>),
    Albums(Vec<i64>),
    Recording(i64),
    UnboundSong {
        artists: Vec<i64>,
        title_key: String,
    },
}

/// Validates and resolves a [`ritornel_contract::HistorySubject`] into its
/// database row IDs, returning `Error::NotFound` or `Error::Invalid` on miss.
pub(crate) fn resolve_subject(
    connection: &Connection,
    subject: &ritornel_contract::HistorySubject,
) -> Result<ResolvedSubject, Error> {
    match subject {
        ritornel_contract::HistorySubject::Artist { artist_id, key } => {
            let ids = resolve_artist_heard_ids(connection, *artist_id, key.as_deref())?
                .ok_or(Error::NotFound("no such artist was heard"))?;
            Ok(ResolvedSubject::Artists(ids))
        }
        ritornel_contract::HistorySubject::Album {
            album,
            artist_key,
            key,
        } => {
            let ids =
                resolve_album_heard_ids(connection, *album, artist_key.as_deref(), key.as_deref())?
                    .ok_or(Error::NotFound("no such album was heard"))?;
            Ok(ResolvedSubject::Albums(ids))
        }
        ritornel_contract::HistorySubject::Song {
            recording_id: Some(rec_id),
            artist_key: None,
            title_key: None,
        } => {
            let cid = resolve_recording_id(connection, *rec_id)?
                .ok_or(Error::NotFound("no such recording"))?;
            Ok(ResolvedSubject::Recording(cid))
        }
        ritornel_contract::HistorySubject::Song {
            recording_id: None,
            artist_key: Some(akey),
            title_key: Some(tkey),
        } => {
            let mut artists: Vec<i64> = load_heard_artists(connection)?
                .into_iter()
                .filter_map(|(hid, info)| (info.key == *akey).then_some(hid))
                .collect();
            artists.sort_unstable();
            if artists.is_empty() {
                return Err(Error::NotFound("no such song was heard"));
            }
            Ok(ResolvedSubject::UnboundSong {
                artists,
                title_key: tkey.clone(),
            })
        }
        ritornel_contract::HistorySubject::Song { .. } => Err(Error::Invalid(
            "name the song by its recordingId, or by its artistKey and titleKey",
        )),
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
    match kind.as_str() {
        "scrobble_import" | "stream_import" => Ok(serde_json::from_str::<UnboundNamed>(&raw)
            .ok()
            .and_then(|n| n.title)),
        "capture" => {
            let Ok(QueuedCapture {
                track_id: Some(track_id),
            }) = serde_json::from_str(&raw)
            else {
                return Ok(None);
            };
            if let Some(cached) = queued_cache.get(&track_id) {
                return Ok(cached.clone());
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
            Ok(title)
        }
        _ => Ok(None),
    }
}

/// How often an item was heard, its distinct listening days, and its first and
/// last local dates.
#[derive(Default)]
pub(crate) struct Tally {
    pub(crate) plays: u64,
    pub(crate) first: Option<i64>,
    pub(crate) last: Option<i64>,
    pub(crate) days: HashSet<i64>,
}

impl Tally {
    pub(crate) fn add_dated(&mut self, local_date: i64) {
        self.plays += 1;
        self.first = Some(self.first.map_or(local_date, |f| f.min(local_date)));
        self.last = Some(self.last.map_or(local_date, |l| l.max(local_date)));
        self.days.insert(local_date);
    }

    pub(crate) fn add_undated(&mut self) {
        self.plays += 1;
    }

    fn add_disposition(&mut self, disposition: PlayDisposition) {
        match disposition {
            PlayDisposition::Dated { local_date, .. } => self.add_dated(local_date),
            PlayDisposition::Undated => self.add_undated(),
            PlayDisposition::Uncounted => {}
        }
    }

    fn merge(&mut self, other: Tally) {
        self.plays += other.plays;
        self.first = [self.first, other.first].into_iter().flatten().min();
        self.last = [self.last, other.last].into_iter().flatten().max();
        self.days.extend(other.days);
    }

    fn into_heard(self) -> Heard {
        Heard {
            plays: self.plays,
            first_played_date: self.first.map(crate::history_pages::date),
            last_played_date: self.last.map(crate::history_pages::date),
            days: Some(self.days.len() as u64),
        }
    }
}

/// Reads lifetime tallies from a covering index (`ARTIST_TALLIES_ALL` or
/// `ALBUM_TALLIES_ALL`) without a SQL `TEMP B-TREE`.
fn lifetime_tallies(
    connection: &Connection,
    sql: &str,
    listener: i64,
    today: Today,
) -> Result<HashMap<i64, Tally>, Error> {
    let mut statement = connection.prepare_cached(sql)?;
    let mut rows = statement.query([listener])?;
    let mut out: HashMap<i64, Tally> = HashMap::new();
    while let Some(row) = rows.next()? {
        let key: i64 = row.get("key_id")?;
        let local_date: Option<i64> = row.get("local_date")?;
        let at_ms: Option<i64> = row.get("at_ms")?;
        let disposition = classify_play(true, false, at_ms, local_date, today.now_ms);
        out.entry(key).or_default().add_disposition(disposition);
    }
    Ok(out)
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
    pub(crate) heard_album_id: Option<i64>,
    pub(crate) recording_id: Option<i64>,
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

    fn classify_row(self, row: &rusqlite::Row<'_>) -> Result<Option<PlayDisposition>, Error> {
        let disposition = classify_play(
            true,
            false,
            row.get("at_ms")?,
            row.get("local_date")?,
            self.today.now_ms,
        );
        if self.dated_only() {
            let PlayDisposition::Dated { local_date, .. } = disposition else {
                return Ok(None);
            };
            if self.from.is_some_and(|f| local_date < f) || self.to.is_some_and(|t| local_date > t)
            {
                return Ok(None);
            }
            if let Some(when) = self.when
                && !when.matches(row.get("local_dow")?, row.get("local_hour")?)
            {
                return Ok(None);
            }
        }
        Ok(Some(disposition))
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
    let mut drain =
        |mut rows: rusqlite::Rows<'_>, mut seen: Option<&mut HashSet<i64>>| -> Result<(), Error> {
            while let Some(row) = rows.next()? {
                let id: i64 = row.get("pe_id")?;
                if seen.as_deref_mut().is_some_and(|s| !s.insert(id)) {
                    continue;
                }
                let Some(disposition) = filter.classify_row(row)? else {
                    continue;
                };
                on_play(CountedPlay {
                    id,
                    disposition,
                    heard_album_id: row.get("heard_album_id")?,
                    recording_id: row.get("recording_id")?,
                })?;
            }
            Ok(())
        };
    match scope {
        PlayScope::All => {
            if filter.dated_only() {
                let mut stmt = connection.prepare_cached(DATED_PLAYS_RANGE)?;
                drain(stmt.query((listener, lo, hi))?, None)?;
            } else {
                let mut stmt = connection.prepare_cached(COUNTED_PLAYS_ALL)?;
                drain(stmt.query([listener])?, None)?;
            }
        }
        PlayScope::Artists(ids) | PlayScope::Albums(ids) => {
            let is_artist = matches!(scope, PlayScope::Artists(_));
            let mut seen = HashSet::new();
            let sql = match (is_artist, filter.dated_only()) {
                (true, true) => ARTIST_SCOPED_PLAYS_DATED,
                (true, false) => ARTIST_SCOPED_PLAYS_ALL,
                (false, true) => ALBUM_SCOPED_PLAYS_DATED,
                (false, false) => ALBUM_SCOPED_PLAYS_ALL,
            };
            let mut stmt = connection.prepare_cached(sql)?;
            for &hid in ids {
                let rows = if filter.dated_only() {
                    stmt.query((listener, hid, lo, hi))?
                } else {
                    stmt.query((listener, hid))?
                };
                drain(rows, is_artist.then_some(&mut seen))?;
            }
        }
        PlayScope::Recording(cid) => {
            let mut stmt = connection.prepare_cached(RECORDING_SCOPED_PLAYS)?;
            drain(stmt.query((listener, cid))?, None)?;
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
    pub(crate) artist_name: String,
    pub(crate) artist_id: Option<ArtistId>,
}

/// Lazily cached resolver for unbound play titles and primary artists, shared
/// across `history.songs`, `history.span`, and `history.plays`.
#[derive(Default)]
pub(crate) struct UnboundSongResolver {
    queued_titles: HashMap<TrackId, Option<String>>,
    heard_artists: Option<HashMap<i64, ResolvedHeardArtist>>,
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

    /// Resolves an unbound play's title and primary artist identity.
    pub(crate) fn resolve(
        &mut self,
        connection: &Connection,
        play_id: i64,
    ) -> Result<Option<UnboundSongInfo>, Error> {
        let Some((raw_title, title_key)) = self.title(connection, play_id)? else {
            return Ok(None);
        };
        if self.heard_artists.is_none() {
            self.heard_artists = Some(load_heard_artists(connection)?);
        }
        let info = primary_artist_row(connection, play_id)?
            .and_then(|row| self.heard_artists.as_ref().and_then(|m| m.get(&row)));
        let (artist_key, artist_name, artist_id) = info.map_or_else(
            || (String::new(), String::new(), None),
            |i| (i.key.clone(), i.name.clone(), i.artist_id),
        );
        Ok(Some(UnboundSongInfo {
            title_key,
            raw_title,
            artist_key,
            artist_name,
            artist_id,
        }))
    }
}

/// First-credited `heard_artist_id` (lowest `play_event_artist.id`) for `play_id`.
fn primary_artist_row(connection: &Connection, play_id: i64) -> Result<Option<i64>, Error> {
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

/// Most-played spelling, breaking ties alphabetically.
pub(crate) fn best_spelling(spellings: &HashMap<String, u64>) -> String {
    spellings
        .iter()
        .max_by(|(ta, ca), (tb, cb)| ca.cmp(cb).then_with(|| tb.cmp(ta)))
        .map(|(title, _)| title.clone())
        .unwrap_or_default()
}

/// What a History list holds of one entry as it is ordered: its tally, the
/// key it is ordered by after that, and a number that tells two apart.
struct Listed<T> {
    item: T,
    key: String,
    tie: i64,
    tally: Tally,
}

/// Orders the entries as asked, keeps the page asked for, and says how
/// many entries there are with a play that counts.
fn page<T>(mut rows: Vec<Listed<T>>, params: &HeardListParams) -> (Vec<Listed<T>>, u64) {
    rows.retain(|row| row.tally.plays > 0);
    let total = rows.len() as u64;
    rows.sort_by(|a, b| {
        let order = match params.order.unwrap_or_default() {
            HeardOrder::Plays => b.tally.plays.cmp(&a.tally.plays),
            HeardOrder::Days => b
                .tally
                .days
                .len()
                .cmp(&a.tally.days.len())
                .then(b.tally.plays.cmp(&a.tally.plays)),
            // An entry with no date goes last either way.
            HeardOrder::First => a
                .tally
                .first
                .is_none()
                .cmp(&b.tally.first.is_none())
                .then(a.tally.first.cmp(&b.tally.first)),
            HeardOrder::Last => a
                .tally
                .last
                .is_none()
                .cmp(&b.tally.last.is_none())
                .then(b.tally.last.cmp(&a.tally.last)),
        };
        order
            .then_with(|| a.key.cmp(&b.key))
            .then(a.tie.cmp(&b.tie))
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
    pub(crate) release_group_id: Option<ritornel_contract::ReleaseGroupId>,
    pub(crate) artist_key: String,
    pub(crate) key: String,
    pub(crate) artist_name: String,
    pub(crate) name: String,
}

/// Hydrates a set of `heard_album.id`s into their resolved library or unbound
/// identities (sharing one query path across `history.albums`, `history.songs`,
/// and `history.span`).
pub(crate) fn resolve_heard_albums_meta(
    connection: &Connection,
    heard_album_ids: &BTreeSet<i64>,
) -> Result<HashMap<i64, ResolvedAlbum>, Error> {
    if heard_album_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let json = serde_json::to_string(&heard_album_ids.iter().copied().collect::<Vec<_>>())?;
    let mut stmt = connection.prepare_cached(
        "SELECT h.id AS hid,
                coalesce(sg.successor_id, h.release_group_id, h.library_group_id) AS gid,
                h.name_key AS nkey, h.name AS nname,
                ha.name_key AS akey, ha.name AS aname, ca.display_name AS cname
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
        let akey: String = row.get("akey")?;
        let spelled: String = row.get("aname")?;
        let artist_name = row.get::<_, Option<String>>("cname")?.unwrap_or(spelled);
        let key: String = row.get("nkey")?;
        let name: String = row.get("nname")?;
        out.insert(
            hid,
            ResolvedAlbum {
                canonical_group: None,
                release_group_id: None,
                artist_key: akey,
                key,
                artist_name,
                name,
            },
        );
    }
    if !groups.is_empty() {
        let mut record = connection.prepare_cached(
            "SELECT rg.id AS gid, rg.public_uuid AS guuid, shown.display_title AS title,
                    credit.display_text AS credit_text, first.display_name AS first_artist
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
             WHERE rg.id IN (SELECT value FROM json_each(?1))",
        )?;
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
            let akey = artist_key(first.as_deref().unwrap_or(&artist_name));
            let key = album_key(&name);
            by_group.insert(
                gid,
                ResolvedAlbum {
                    canonical_group: Some(gid),
                    release_group_id: Some(id),
                    artist_key: akey,
                    key,
                    artist_name,
                    name,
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

/// Parsed list filter and optional matched `heard_artist.id` list.
struct HeardScope {
    filter: CountedFilter,
    artist_ids: Option<Vec<i64>>,
}

/// Parses list filters and resolves any `artist` filter; returns `Ok(None)`
/// when the named artist matched no `heard_artist` rows (empty list).
fn parse_heard_scope(
    connection: &Connection,
    params: &HeardListParams,
    today: Today,
) -> Result<Option<HeardScope>, Error> {
    let (from, to) = parse_date_range(params.from_date.as_deref(), params.to_date.as_deref())?;
    let when = parse_when(params.when.as_ref())?;
    let artist_ids = match params.artist.as_ref() {
        None => None,
        Some(a) => match resolve_artist_heard_ids(connection, a.artist_id, a.key.as_deref())? {
            Some(ids) if !ids.is_empty() => Some(ids),
            _ => return Ok(None),
        },
    };
    Ok(Some(HeardScope {
        filter: CountedFilter {
            from,
            to,
            when,
            today,
        },
        artist_ids,
    }))
}

/// Every artist heard, as asked. The library's artist gathers the rows of
/// their credit and of the name that is theirs, as canonical.
fn artists(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    today: Today,
) -> Result<HeardArtists, Error> {
    let Some(HeardScope { filter, artist_ids }) = parse_heard_scope(connection, params, today)?
    else {
        return Ok(HeardArtists {
            artists: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    let tallies: HashMap<i64, Tally> = if let Some(ids) = artist_ids {
        let mut tally = Tally::default();
        for_each_counted_play(
            connection,
            listener,
            PlayScope::Artists(&ids),
            filter,
            |play| {
                tally.add_disposition(play.disposition);
                Ok(())
            },
        )?;
        let mut out = HashMap::new();
        if tally.plays > 0
            && let Some(&first_id) = ids.first()
        {
            out.insert(first_id, tally);
        }
        out
    } else if !filter.dated_only() {
        lifetime_tallies(connection, ARTIST_TALLIES_ALL, listener, today)?
    } else {
        let (lo, hi) = (filter.from.unwrap_or(0), filter.to.unwrap_or(99_999_999));
        let mut stmt = connection.prepare_cached(DATED_ARTISTS_RANGE)?;
        let mut rows = stmt.query((listener, lo, hi))?;
        let mut by_artist: HashMap<i64, Tally> = HashMap::new();
        while let Some(row) = rows.next()? {
            if let Some(disposition) = filter.classify_row(row)? {
                let ha_id: i64 = row.get("key_id")?;
                by_artist
                    .entry(ha_id)
                    .or_default()
                    .add_disposition(disposition);
            }
        }
        by_artist
    };
    let resolved = load_heard_artists(connection)?;
    let mut library: BTreeMap<i64, Listed<HeardArtist>> = BTreeMap::new();
    let mut named = Vec::new();
    for (id, tally) in tallies {
        let Some(info) = resolved.get(&id) else {
            continue;
        };
        let item = HeardArtist {
            key: info.key.clone(),
            name: info.name.clone(),
            artist_id: info.artist_id,
            heard: Heard::default(),
        };
        match info.canonical_artist {
            Some(canonical) => {
                let entry = library.entry(canonical).or_insert_with(|| Listed {
                    item,
                    key: info.key.clone(),
                    tie: canonical,
                    tally: Tally::default(),
                });
                entry.tally.merge(tally);
            }
            None => named.push(Listed {
                item,
                key: info.key.clone(),
                tie: -id,
                tally,
            }),
        }
    }
    let (listed, total) = page(library.into_values().chain(named).collect(), params);
    Ok(HeardArtists {
        artists: listed
            .into_iter()
            .map(|entry| HeardArtist {
                heard: entry.tally.into_heard(),
                ..entry.item
            })
            .collect(),
        total,
        library_revision: revision(connection)?,
    })
}

/// Every album heard, as asked. The library's record gathers the rows of
/// plays heard from it and of the names that are it.
fn albums(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    today: Today,
) -> Result<HeardAlbums, Error> {
    let Some(HeardScope { filter, artist_ids }) = parse_heard_scope(connection, params, today)?
    else {
        return Ok(HeardAlbums {
            albums: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    let tallies: HashMap<i64, Tally> = if !filter.dated_only() && artist_ids.is_none() {
        lifetime_tallies(connection, ALBUM_TALLIES_ALL, listener, today)?
    } else {
        let mut by_album: HashMap<i64, Tally> = HashMap::new();
        let scope = artist_ids
            .as_deref()
            .map_or(PlayScope::All, PlayScope::Artists);
        for_each_counted_play(connection, listener, scope, filter, |play| {
            if let Some(album_id) = play.heard_album_id {
                by_album
                    .entry(album_id)
                    .or_default()
                    .add_disposition(play.disposition);
            }
            Ok(())
        })?;
        by_album
    };
    let album_ids: BTreeSet<i64> = tallies.keys().copied().collect();
    let meta = resolve_heard_albums_meta(connection, &album_ids)?;
    let mut records: BTreeMap<i64, Listed<HeardAlbum>> = BTreeMap::new();
    let mut listed = Vec::new();
    for (id, tally) in tallies {
        let Some(info) = meta.get(&id) else {
            continue;
        };
        let key = format!("{}\u{0}{}", info.key, info.artist_key);
        let item = HeardAlbum {
            artist_key: info.artist_key.clone(),
            key: info.key.clone(),
            artist_name: info.artist_name.clone(),
            name: info.name.clone(),
            release_group_id: info.release_group_id,
            heard: Heard::default(),
        };
        match info.canonical_group {
            Some(group) => {
                let entry = records.entry(group).or_insert_with(|| Listed {
                    key,
                    item,
                    tie: group,
                    tally: Tally::default(),
                });
                entry.tally.merge(tally);
            }
            None => listed.push(Listed {
                key,
                item,
                tie: -id,
                tally,
            }),
        }
    }
    listed.extend(records.into_values());
    let (listed, total) = page(listed, params);
    Ok(HeardAlbums {
        albums: listed
            .into_iter()
            .map(|entry| HeardAlbum {
                heard: entry.tally.into_heard(),
                ..entry.item
            })
            .collect(),
        total,
        library_revision: revision(connection)?,
    })
}

/// Key under which plays merge into one song row in `history.songs`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SongBucketKey {
    Bound(i64),
    Unbound(String, String),
}

#[derive(Default)]
struct SongAccumulator {
    tally: Tally,
    albums: HashMap<i64, u64>,
    spellings: HashMap<String, u64>,
    artist_name: String,
    artist_id: Option<ArtistId>,
}

/// Hydrated library recording metadata for `history.songs`.
struct BoundSongMeta {
    recording_id: ritornel_contract::RecordingId,
    title: String,
    artist_name: String,
    artist_id: Option<ArtistId>,
    artist_key: String,
    title_key: String,
}

/// Converts per-`heard_album_id` play counts into merged, sorted [`SongAlbum`]s.
fn build_song_albums(
    counts: &HashMap<i64, u64>,
    meta: &HashMap<i64, ResolvedAlbum>,
) -> Vec<SongAlbum> {
    let mut by_group: BTreeMap<i64, SongAlbum> = BTreeMap::new();
    let mut out: Vec<SongAlbum> = Vec::new();
    for (&ha_id, &plays) in counts {
        let Some(info) = meta.get(&ha_id) else {
            continue;
        };
        if let Some(group) = info.canonical_group {
            by_group
                .entry(group)
                .or_insert_with(|| SongAlbum {
                    name: info.name.clone(),
                    release_group_id: info.release_group_id,
                    artist_key: info.artist_key.clone(),
                    key: info.key.clone(),
                    plays: 0,
                })
                .plays += plays;
        } else {
            out.push(SongAlbum {
                name: info.name.clone(),
                release_group_id: None,
                artist_key: info.artist_key.clone(),
                key: info.key.clone(),
                plays,
            });
        }
    }
    out.extend(by_group.into_values());
    out.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.key.cmp(&b.key))
    });
    out
}

/// Every song heard in the queried period, ranked by recording when bound or
/// by `(artistKey, titleKey)` when unbound, with every album it was heard on.
fn songs(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    today: Today,
) -> Result<HeardSongs, Error> {
    let Some(HeardScope { filter, artist_ids }) = parse_heard_scope(connection, params, today)?
    else {
        return Ok(HeardSongs {
            songs: Vec::new(),
            total: 0,
            library_revision: revision(connection)?,
        });
    };
    let mut rec_cache: HashMap<i64, i64> = HashMap::new();
    let mut unbound = UnboundSongResolver::default();
    let mut acc: HashMap<SongBucketKey, SongAccumulator> = HashMap::new();
    let scope = artist_ids
        .as_deref()
        .map_or(PlayScope::All, PlayScope::Artists);

    for_each_counted_play(connection, listener, scope, filter, |play| {
        let (key, raw_title, unbound_artist) = if let Some(rec) = play.recording_id {
            (
                SongBucketKey::Bound(canonical_recording(connection, &mut rec_cache, rec)?),
                None,
                None,
            )
        } else {
            let Some(info) = unbound.resolve(connection, play.id)? else {
                return Ok(());
            };
            (
                SongBucketKey::Unbound(info.artist_key, info.title_key),
                Some(info.raw_title),
                Some((info.artist_name, info.artist_id)),
            )
        };
        let entry = acc.entry(key).or_insert_with(|| {
            let (artist_name, artist_id) = unbound_artist.unwrap_or_default();
            SongAccumulator {
                artist_name,
                artist_id,
                ..SongAccumulator::default()
            }
        });
        if let Some(raw) = raw_title {
            *entry.spellings.entry(raw).or_default() += 1;
        }
        entry.tally.add_disposition(play.disposition);
        if let Some(album_id) = play.heard_album_id {
            *entry.albums.entry(album_id).or_default() += 1;
        }
        Ok(())
    })?;

    let bound_ids: Vec<i64> = acc
        .keys()
        .filter_map(|k| match k {
            SongBucketKey::Bound(id) => Some(*id),
            SongBucketKey::Unbound(..) => None,
        })
        .collect();
    let mut bound_meta: HashMap<i64, BoundSongMeta> = HashMap::new();
    if !bound_ids.is_empty() {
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
        let mut rows = stmt.query([serde_json::to_string(&bound_ids)?])?;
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
    }

    let mut listed: Vec<Listed<(HeardSong, HashMap<i64, u64>)>> = Vec::with_capacity(acc.len());
    for (key, song) in acc {
        let (sort_key, tie, item) = match key {
            SongBucketKey::Bound(rid) => {
                let Some(meta) = bound_meta.get(&rid) else {
                    continue;
                };
                (
                    format!("{}\u{0}{}", meta.title_key, meta.artist_key),
                    rid,
                    HeardSong {
                        recording_id: Some(meta.recording_id),
                        artist_id: meta.artist_id,
                        artist_key: meta.artist_key.clone(),
                        title_key: meta.title_key.clone(),
                        title: meta.title.clone(),
                        artist_name: meta.artist_name.clone(),
                        albums: Vec::new(),
                        heard: Heard::default(),
                    },
                )
            }
            SongBucketKey::Unbound(akey, tkey) => (
                format!("{tkey}\u{0}{akey}"),
                -1,
                HeardSong {
                    recording_id: None,
                    artist_id: song.artist_id,
                    artist_key: akey,
                    title_key: tkey,
                    title: best_spelling(&song.spellings),
                    artist_name: song.artist_name,
                    albums: Vec::new(),
                    heard: Heard::default(),
                },
            ),
        };
        listed.push(Listed {
            key: sort_key,
            tie,
            tally: song.tally,
            item: (item, song.albums),
        });
    }
    let (paged, total) = page(listed, params);
    let page_album_ids: BTreeSet<i64> = paged
        .iter()
        .flat_map(|entry| entry.item.1.keys().copied())
        .collect();
    let album_meta = resolve_heard_albums_meta(connection, &page_album_ids)?;
    let songs = paged
        .into_iter()
        .map(|entry| {
            let (mut item, album_counts) = entry.item;
            item.albums = build_song_albums(&album_counts, &album_meta);
            item.heard = entry.tally.into_heard();
            item
        })
        .collect();
    Ok(HeardSongs {
        songs,
        total,
        library_revision: revision(connection)?,
    })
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
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            artists(connection, listener, &params, today)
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
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            albums(connection, listener, &params, today)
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
        self.read_snapshot(move |connection| {
            let _whole = HistorySnapshotToken::take(connection)?;
            let listener = crate::history_pages::listener_key(connection, listener)?;
            songs(connection, listener, &params, today)
        })
    }
}

#[cfg(test)]
mod tests;
