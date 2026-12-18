//! Who and what each play was of, when there are no files for it: the
//! rows the History lists are read from, `heard_artist` and `heard_album`,
//! and each play's links to them. A play bound to a song is linked to the
//! library's artists and record; any other to its names, and a name is
//! found to be the library's apart from the play, whenever the catalog
//! changes. See "History by artist and album" in docs/internals/history.md.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use ritornel_contract::{
    ArtistId, DEFAULT_HEARD, Heard, HeardAlbum, HeardAlbums, HeardArtist, HeardArtists,
    HeardListParams, HeardOrder, MAX_HEARD, TrackId,
};
use ritornel_domain::history::{PlayDisposition, classify_play};
use ritornel_domain::normalize::{album_key, artist_key, artist_spelling};
use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Id, Today};
use ritornel_store::{HistoryInputs, HistorySnapshotToken};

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

/// How often a row was heard, and its first and last local dates.
type Tally = (u64, Option<i64>, Option<i64>);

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

/// Canonical identity of one `heard_artist` row, shared by `history.stream`
/// and `history.artists`.
#[derive(Debug, Clone)]
pub(crate) struct ResolvedHeardArtist {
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

/// Reads lifetime tallies from a covering index (`ARTIST_TALLIES_ALL` or
/// `ALBUM_TALLIES_ALL`) using `classify_play`, with no SQL `TEMP B-TREE`.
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
        let entry = out.entry(key).or_default();
        match classify_play(true, false, at_ms, local_date, today.now_ms) {
            PlayDisposition::Dated { local_date, .. } => {
                entry.0 += 1;
                entry.1 = Some(entry.1.map_or(local_date, |f| f.min(local_date)));
                entry.2 = Some(entry.2.map_or(local_date, |l| l.max(local_date)));
            }
            PlayDisposition::Undated => entry.0 += 1,
            PlayDisposition::Uncounted => {}
        }
    }
    Ok(out)
}

/// Adds one tally to another, as rows that are one artist or one record.
fn add(into: &mut Tally, (plays, first, last): Tally) {
    into.0 += plays;
    into.1 = [into.1, first].into_iter().flatten().min();
    into.2 = [into.2, last].into_iter().flatten().max();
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
    rows.retain(|row| row.tally.0 > 0);
    let total = rows.len() as u64;
    rows.sort_by(|a, b| {
        let ((plays_a, first_a, last_a), (plays_b, first_b, last_b)) = (a.tally, b.tally);
        let order = match params.order.unwrap_or_default() {
            HeardOrder::Plays => plays_b.cmp(&plays_a),
            // An entry with no date goes last either way.
            HeardOrder::First => first_a
                .is_none()
                .cmp(&first_b.is_none())
                .then(first_a.cmp(&first_b)),
            HeardOrder::Last => last_a
                .is_none()
                .cmp(&last_b.is_none())
                .then(last_b.cmp(&last_a)),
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

fn heard((plays, first, last): Tally) -> Heard {
    Heard {
        plays,
        first_played_date: first.map(crate::history_pages::date),
        last_played_date: last.map(crate::history_pages::date),
    }
}

/// The library revision.
pub(crate) fn revision(connection: &Connection) -> Result<u64, Error> {
    let rev: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get("rev")
        })?;
    Ok(u64::try_from(rev).unwrap_or(0))
}

/// Every artist heard, as asked. The library's artist gathers the rows of
/// their credit and of the name that is theirs, as canonical.
fn artists(
    connection: &Connection,
    listener: i64,
    params: &HeardListParams,
    today: Today,
) -> Result<HeardArtists, Error> {
    let tallies = lifetime_tallies(connection, ARTIST_TALLIES_ALL, listener, today)?;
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
                    tally: (0, None, None),
                });
                add(&mut entry.tally, tally);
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
                heard: heard(entry.tally),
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
    let tallies = lifetime_tallies(connection, ALBUM_TALLIES_ALL, listener, today)?;
    let mut statement = connection.prepare_cached(
        "SELECT h.id, coalesce(h.release_group_id, h.library_group_id), h.name_key, h.name,
                ha.name_key, ha.name, ca.display_name
         FROM heard_album h
         LEFT JOIN heard_artist ha ON ha.id = h.heard_artist_id
         LEFT JOIN entity_successor sa ON sa.entity_id = ha.library_artist_id
         LEFT JOIN artist ca ON ca.id = coalesce(sa.successor_id, ha.library_artist_id)",
    )?;
    let mut rows = statement.query([])?;
    let mut records: BTreeMap<i64, Tally> = BTreeMap::new();
    let mut listed = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        let Some(&tally) = tallies.get(&id) else {
            continue;
        };
        if let Some(group) = row.get::<_, Option<i64>>(1)? {
            add(records.entry(group).or_default(), tally);
            continue;
        }
        // A name under its artist's: the library's artist's name when it is
        // theirs.
        let (artist_key, spelled): (String, String) = (row.get(4)?, row.get(5)?);
        let artist_name = row.get::<_, Option<String>>(6)?.unwrap_or(spelled);
        let (key, name): (String, String) = (row.get(2)?, row.get(3)?);
        listed.push(Listed {
            key: format!("{key}\u{0}{artist_key}"),
            item: HeardAlbum {
                artist_key,
                key,
                artist_name,
                name,
                release_group_id: None,
                heard: Heard::default(),
            },
            tie: -id,
            tally,
        });
    }
    // The library's records, named as the Albums wall names them, under
    // the first artist of their credit.
    if !records.is_empty() {
        let mut record = connection.prepare_cached(
            "SELECT rg.id, rg.public_uuid, shown.display_title, credit.display_text,
                    first.display_name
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
        let ids: Vec<i64> = records.keys().copied().collect();
        let json = serde_json::to_string(&ids)?;
        let mut rows = record.query([json])?;
        while let Some(row) = rows.next()? {
            let group: i64 = row.get(0)?;
            let Some(&tally) = records.get(&group) else {
                continue;
            };
            let id = Id::from_bytes(row.get(1)?);
            let name = row.get::<_, Option<String>>(2)?.unwrap_or_default();
            let artist_name = row.get::<_, Option<String>>(3)?.unwrap_or_default();
            let first: Option<String> = row.get(4)?;
            let artist_key = artist_key(first.as_deref().unwrap_or(&artist_name));
            let key = album_key(&name);
            listed.push(Listed {
                key: format!("{key}\u{0}{artist_key}"),
                item: HeardAlbum {
                    artist_key,
                    key,
                    artist_name,
                    name,
                    release_group_id: Some(id.into()),
                    heard: Heard::default(),
                },
                tie: group,
                tally,
            });
        }
    }
    let (listed, total) = page(listed, params);
    Ok(HeardAlbums {
        albums: listed
            .into_iter()
            .map(|entry| HeardAlbum {
                heard: heard(entry.tally),
                ..entry.item
            })
            .collect(),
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
}

#[cfg(test)]
mod tests;
