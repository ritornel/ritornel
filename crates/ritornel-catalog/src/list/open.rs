//! Resolving a query into the rows of a list, in order, with its sections.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use ritornel_contract::{
    FILTER_VERSION, Filter, Id, ListKind, Predicate, Query, Section, Shelf, SortKey,
};
use rusqlite::{Connection, OptionalExtension};

use super::{ListError, Resolved, discography, fold, narrow};
use crate::Error;

/// A query, checked against what its kind of list takes.
#[derive(Debug, Clone)]
pub(super) struct Plan {
    kind: ListKind,
    sort: SortKey,
    /// What was typed, folded. `None` when nothing was.
    text: Option<String>,
    /// The artist a filter names.
    artist: Option<Id>,
    /// Whether the records of others that the artist is credited on a song
    /// of are in it too ([`Predicate::WithArtist`]).
    appears: bool,
    /// Whether it is only songs on no record ([`Predicate::NoRecord`]).
    no_record: bool,
    /// What else every row must satisfy.
    narrow: Vec<Predicate>,
}

impl Plan {
    fn gather(&mut self, predicate: &Predicate) -> Result<(), ListError> {
        if !self.kind.predicates().contains(&predicate.name()) {
            return Err(ListError::Invalid(format!(
                "a list of {:?} takes no {:?} filter",
                self.kind,
                predicate.name()
            )));
        }
        let mut name = |artist: Id, appears: bool| {
            if self.artist.is_some() {
                return Err(ListError::Invalid(
                    "a filter names at most one artist".to_owned(),
                ));
            }
            self.artist = Some(artist);
            self.appears = appears;
            Ok(())
        };
        match predicate {
            Predicate::ByArtist { artist_id } => name((*artist_id).into(), false)?,
            Predicate::WithArtist { artist_id } => name((*artist_id).into(), true)?,
            Predicate::NoRecord => self.no_record = true,
            Predicate::All { of } => of.iter().try_for_each(|each| self.gather(each))?,
            _ => {
                narrow::check(predicate)?;
                self.narrow.push(predicate.clone());
            }
        }
        Ok(())
    }

    fn is_indexed(&self, artist: Option<i64>) -> bool {
        self.text.is_none()
            && match (self.kind, self.sort, artist) {
                (ListKind::Artists, _, _) => true,
                (ListKind::Albums, SortKey::Discography, Some(_)) => self.narrow.is_empty(),
                (ListKind::Albums, _, None) => self.narrow.is_empty(),
                (ListKind::Songs, _, None) => self.narrow.is_empty() && !self.no_record,
                _ => false,
            }
    }

    pub(super) fn of(kind: ListKind, query: &Query) -> Result<Self, ListError> {
        let sorts = query.sort.as_deref().unwrap_or_default();
        let sort = match sorts {
            [] => None,
            [one] => Some(one.key),
            _ => {
                return Err(ListError::Invalid(
                    "a list takes one order in this version".to_owned(),
                ));
            }
        };
        Self::from_parts(kind, query.text.as_deref(), query.filter.as_ref(), sort)
    }

    pub(super) fn from_parts(
        kind: ListKind,
        text: Option<&str>,
        filter: Option<&Filter>,
        sort: Option<SortKey>,
    ) -> Result<Self, ListError> {
        let sort = sort.unwrap_or_else(|| kind.sorts().first().copied().unwrap_or(SortKey::Title));
        if !kind.sorts().contains(&sort) {
            return Err(ListError::Invalid(format!(
                "a list of {kind:?} cannot be ordered by {sort:?}"
            )));
        }
        let mut plan = Self {
            kind,
            sort,
            text: text.map(fold::needle).filter(|needle| !needle.is_empty()),
            artist: None,
            appears: false,
            no_record: false,
            narrow: Vec::new(),
        };
        match filter {
            None => {}
            Some(filter) if filter.version != FILTER_VERSION => {
                return Err(ListError::Unsupported(format!(
                    "this server reads filters of version {FILTER_VERSION}"
                )));
            }
            Some(filter) => plan.gather(&filter.predicate)?,
        }
        if sort == SortKey::Discography && plan.artist.is_none() {
            return Err(ListError::Invalid(
                "a discography is of one artist: its filter names them".to_owned(),
            ));
        }
        Ok(plan)
    }
}

fn ensure_history_snapshot(connection: &Connection, plan: &Plan) -> Result<(), Error> {
    if plan.sort == SortKey::Plays
        || plan.narrow.iter().any(|p| {
            matches!(
                p,
                Predicate::PlayedWithin { .. } | Predicate::RatedAtLeast { .. }
            )
        })
    {
        ritornel_store::HistorySnapshotToken::take(connection)?;
    }
    Ok(())
}

/// Resolves a plan inside an active read snapshot, pushing `offset`/`limit`
/// down to SQLite on indexed paths when `window` is `Some` and skipping section
/// construction whenever `include_sections` is false.
pub(super) fn resolve(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<Resolved, Error> {
    let (library_revision, catalog_revision) = ritornel_store::list_catalog_revisions(connection)?;
    ensure_history_snapshot(connection, plan)?;
    let ((total, offset, ids), sections) = match plan.kind {
        ListKind::Artists => artists(connection, plan, window, include_sections)?,
        ListKind::Albums => albums(connection, plan, now_ms, window, include_sections)?,
        ListKind::Songs => songs(connection, plan, now_ms, window, include_sections)?,
    };
    Ok(Resolved {
        catalog_revision,
        library_revision,
        total,
        offset,
        ids,
        sections,
    })
}

/// The canonical key of the artist with this public ID, if there is one.
fn artist_key(connection: &Connection, artist: Id) -> Result<Option<i64>, Error> {
    super::canonical_id(connection, "artist", artist)
}

/// Sections from a list in order: a new one wherever the label changes.
fn sections<T>(items: &[T], label: impl Fn(&T) -> String) -> Vec<Section> {
    let mut sections: Vec<Section> = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let label = label(item);
        if sections.last().map(|last| &last.label) != Some(&label) {
            sections.push(Section {
                label,
                index: index as u64,
                shelf: None,
            });
        }
    }
    sections
}

// ---------------------------------------------------------------- artists

const SQL_ARTIST_NAME_SECTIONS: &str =
    "SELECT a.id, a.filed_name FROM artist a WHERE a.listed = 1 ORDER BY a.filed_name, a.id";

const SQL_ARTIST_NAME: &str = "SELECT a.id, a.display_name, a.display_sort_name, a.filed_name
     FROM artist a WHERE a.listed = 1 ORDER BY a.filed_name, a.id";

const SQL_DISCOGRAPHY_APPEARS: &str = "SELECT s.tile_key, s.shelf FROM artist_tile_shelf s
     WHERE s.artist_id = ?1
     ORDER BY s.shelf, (s.year IS NULL), s.year DESC, s.filed_title, s.tile_key";

const SQL_DISCOGRAPHY_OWN: &str = "SELECT s.tile_key, s.shelf FROM artist_tile_shelf s
     WHERE s.artist_id = ?1 AND s.shelf < 4
     ORDER BY s.shelf, (s.year IS NULL), s.year DESC, s.filed_title, s.tile_key";

const SQL_ALBUM_TITLE: &str = "SELECT r.tile_key, r.filed_title FROM release r
     WHERE r.listed = 1 ORDER BY r.filed_title, r.filed_artist, r.tile_key";

const SQL_ALBUM_YEAR: &str = "SELECT r.tile_key, r.sort_year FROM release r WHERE r.listed = 1
     ORDER BY (r.sort_year IS NULL), r.sort_year DESC, r.filed_artist, r.plain_title, r.tile_key";

const SQL_ALBUM_ADDED: &str = "SELECT r.tile_key, r.added_at_ms FROM release r WHERE r.listed = 1
     ORDER BY (r.added_at_ms IS NULL), r.added_at_ms DESC, r.filed_artist,
              (r.sort_year IS NULL), r.sort_year, r.plain_title, r.tile_key";

const SQL_ALBUM_PLAYS: &str = "SELECT r.tile_key FROM release r WHERE r.listed = 1
     ORDER BY r.plays DESC, r.filed_artist,
              (r.sort_year IS NULL), r.sort_year, r.plain_title, r.tile_key";

const SQL_ALBUM_ARTIST: &str = "SELECT r.tile_key, r.filed_artist FROM release r WHERE r.listed = 1
     ORDER BY r.filed_artist, (r.sort_year IS NULL), r.sort_year, r.plain_title, r.tile_key";

const SQL_TRACK_PLAYS: &str = "SELECT t.id FROM track t WHERE t.listed = 1
     ORDER BY (t.plays IS NULL), t.plays DESC, t.filed_title, t.id";

const SQL_TRACK_ALBUM: &str = "SELECT t.id, t.filed_album_artist FROM track t WHERE t.listed = 1
     ORDER BY (t.release_id IS NULL), t.filed_album_artist, (t.album_year IS NULL), t.album_year,
              t.album_title, t.release_id,
              (CASE WHEN t.release_id IS NOT NULL THEN (t.display_disc_number IS NULL) END),
              (CASE WHEN t.release_id IS NOT NULL THEN t.display_disc_number END),
              (CASE WHEN t.release_id IS NOT NULL THEN (t.display_track_number IS NULL) END),
              (CASE WHEN t.release_id IS NOT NULL THEN t.display_track_number END),
              (CASE WHEN t.release_id IS NULL THEN t.filed_title END), t.id";

const SQL_TRACK_TITLE: &str =
    "SELECT t.id, t.filed_title FROM track t WHERE t.listed = 1 ORDER BY t.filed_title, t.id";

/// Production list queries paired with the minimal index each must use.
#[cfg(feature = "test-helpers")]
pub const HOT_LIST_QUERIES: [(&str, &str); 10] = [
    ("artist_name", SQL_ARTIST_NAME_SECTIONS),
    ("album_artist", SQL_ALBUM_ARTIST),
    ("album_title", SQL_ALBUM_TITLE),
    ("album_year", SQL_ALBUM_YEAR),
    ("album_added", SQL_ALBUM_ADDED),
    ("album_plays", SQL_ALBUM_PLAYS),
    ("discography", SQL_DISCOGRAPHY_APPEARS),
    ("track_title", SQL_TRACK_TITLE),
    ("track_album", SQL_TRACK_ALBUM),
    ("track_plays", SQL_TRACK_PLAYS),
];

type PageIds = (u64, u64, Vec<i64>);

fn slice_window(all: Vec<i64>, window: Option<(usize, usize)>) -> PageIds {
    let total = all.len();
    let Some((offset, limit)) = window else {
        return (total as u64, 0, all);
    };
    let start = offset.min(total);
    let end = start.saturating_add(limit).min(total);
    (
        total as u64,
        start as u64,
        all.get(start..end).unwrap_or_default().to_vec(),
    )
}

type SectionFn = fn(&rusqlite::Row<'_>, i64) -> rusqlite::Result<(String, Option<Shelf>)>;

fn artists(
    connection: &Connection,
    plan: &Plan,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<(PageIds, Vec<Section>), Error> {
    if plan.text.is_none() {
        return indexed_query(connection, plan, None, 0, window, include_sections);
    }
    let needle = plan.text.as_deref().unwrap_or_default();
    let mut statement = connection.prepare(SQL_ARTIST_NAME)?;
    let mut ids = Vec::new();
    let mut keys = Vec::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: Option<String> = row.get(1)?;
        let sort_name: Option<String> = row.get(2)?;
        let name = name.unwrap_or_default();
        if !fold::matches(&name, needle)
            && !sort_name
                .as_deref()
                .is_some_and(|sort_name| fold::matches(sort_name, needle))
        {
            continue;
        }
        ids.push(row.get(0)?);
        if include_sections {
            keys.push(row.get::<_, Option<String>>(3)?.unwrap_or_default());
        }
    }
    let sections = if include_sections {
        sections(&keys, |key| fold::letter(key).to_string())
    } else {
        Vec::new()
    };
    Ok((slice_window(ids, window), sections))
}

fn count_rows(connection: &Connection, sql: &str, artist: Option<i64>) -> Result<usize, Error> {
    let n = connection
        .prepare_cached(sql)?
        .query_row(rusqlite::params_from_iter(artist), |r| r.get::<_, i64>(0))?;
    Ok(usize::try_from(n).unwrap_or(0))
}

fn count_sql(kind: ListKind, sort: SortKey, appears: bool) -> &'static str {
    match (kind, sort) {
        (ListKind::Artists, _) => "SELECT count(*) FROM artist WHERE listed = 1",
        (ListKind::Albums, SortKey::Discography) if appears => {
            "SELECT count(*) FROM artist_tile_shelf WHERE artist_id = ?1"
        }
        (ListKind::Albums, SortKey::Discography) => {
            "SELECT count(*) FROM artist_tile_shelf WHERE artist_id = ?1 AND shelf < 4"
        }
        (ListKind::Albums, _) => "SELECT count(*) FROM release WHERE listed = 1",
        (ListKind::Songs, _) => "SELECT count(*) FROM track WHERE listed = 1",
    }
}

fn indexed_query(
    connection: &Connection,
    plan: &Plan,
    artist: Option<i64>,
    now_ms: i64,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<(PageIds, Vec<Section>), Error> {
    let sec_year: SectionFn = |r, _| {
        Ok((
            r.get::<_, Option<i64>>(1)?
                .map_or_else(|| "No year".into(), |y| y.to_string()),
            None,
        ))
    };
    let sec_added: SectionFn = |r, now| {
        Ok((
            r.get::<_, Option<i64>>(1)?
                .map_or_else(|| "Earlier".into(), |v| period(v, now)),
            None,
        ))
    };
    let sec_shelf: SectionFn = |row, _| {
        let idx = usize::try_from(row.get::<_, i64>(1)?).unwrap_or(0);
        let shelf = Shelf::ALL.get(idx).copied().unwrap_or(Shelf::Albums);
        Ok((shelf.label().to_owned(), Some(shelf)))
    };
    let (sql, sec): (&str, Option<SectionFn>) = match (plan.kind, plan.sort) {
        (ListKind::Albums, SortKey::Discography) => (
            if plan.appears {
                SQL_DISCOGRAPHY_APPEARS
            } else {
                SQL_DISCOGRAPHY_OWN
            },
            Some(sec_shelf),
        ),
        (ListKind::Albums, SortKey::Title) => (SQL_ALBUM_TITLE, Some(letter_row)),
        (ListKind::Albums, SortKey::Year) => (SQL_ALBUM_YEAR, Some(sec_year)),
        (ListKind::Albums, SortKey::Added) => (SQL_ALBUM_ADDED, Some(sec_added)),
        (ListKind::Albums, SortKey::Plays) => (SQL_ALBUM_PLAYS, None),
        (ListKind::Albums, _) => (SQL_ALBUM_ARTIST, Some(letter_row)),
        (ListKind::Songs, SortKey::Plays) => (SQL_TRACK_PLAYS, None),
        (ListKind::Songs, SortKey::Album) => (SQL_TRACK_ALBUM, Some(letter_row)),
        (ListKind::Songs, _) => (SQL_TRACK_TITLE, Some(letter_row)),
        (ListKind::Artists, _) => (SQL_ARTIST_NAME_SECTIONS, Some(letter_row)),
    };
    let section_of = include_sections.then_some(sec).flatten();
    if let (Some((offset, limit)), None) = (window, section_of) {
        let total = count_rows(
            connection,
            count_sql(plan.kind, plan.sort, plan.appears),
            artist,
        )?;
        let start = offset.min(total);
        let take = limit.min(total.saturating_sub(start));
        let mut ids = Vec::with_capacity(take);
        if take > 0 {
            let mut stmt = connection.prepare_cached(&format!("{sql} LIMIT ? OFFSET ?"))?;
            let params = artist.into_iter().chain([take as i64, start as i64]);
            let mut rows = stmt.query(rusqlite::params_from_iter(params))?;
            while let Some(row) = rows.next()? {
                ids.push(row.get(0)?);
            }
        }
        return Ok(((total as u64, start as u64, ids), Vec::new()));
    }
    let mut stmt = connection.prepare_cached(sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(artist))?;
    let (mut total, mut ids, mut out_sections) = (
        0_usize,
        Vec::with_capacity(window.map_or(0, |(_, l)| l)),
        Vec::new(),
    );
    while let Some(row) = rows.next()? {
        if let Some(label_fn) = section_of {
            let (label, shelf) = label_fn(row, now_ms)?;
            if out_sections.last().map(|s: &Section| &s.label) != Some(&label) {
                out_sections.push(Section {
                    label,
                    index: total as u64,
                    shelf,
                });
            }
        }
        if window.is_none_or(|(off, lim)| total >= off && ids.len() < lim) {
            ids.push(row.get(0)?);
        }
        total += 1;
    }
    let start = window.map_or(0, |(off, _)| off.min(total));
    Ok(((total as u64, start as u64, ids), out_sections))
}

fn shelf_sections<T>(items: &[T], shelf: impl Fn(&T) -> Shelf) -> Vec<Section> {
    let mut out = sections(items, |item| shelf(item).label().to_owned());
    for section in &mut out {
        section.shelf = Shelf::ALL
            .iter()
            .copied()
            .find(|s| s.label() == section.label);
    }
    out
}

fn letter_row(row: &rusqlite::Row<'_>, _: i64) -> rusqlite::Result<(String, Option<Shelf>)> {
    let text = row.get::<_, Option<String>>(1)?.unwrap_or_default();
    Ok((fold::letter(&text).to_string(), None))
}

/// Filed names in order: A to Z, then `#`.
fn by_name(a: &str, b: &str) -> Ordering {
    fold::rank(a).cmp(&fold::rank(b)).then_with(|| a.cmp(b))
}

#[cfg(feature = "test-helpers")]
pub fn by_name_for_tests(a: &str, b: &str) -> Ordering {
    by_name(a, b)
}

/// Filed names in order, for the discography's order of titles.
pub(super) fn by_name_for_order(a: &str, b: &str) -> Ordering {
    by_name(a, b)
}

// ---------------------------------------------------------------- albums

/// One live release, with what ordering and filing need.
#[derive(Debug, Clone)]
pub(super) struct Release {
    pub(super) id: i64,
    pub(super) group: i64,
    pub(super) expanded: bool,
    pub(super) display_release: Option<i64>,
    pub(super) first_year: Option<i64>,
    pub(super) year: Option<i64>,
    pub(super) title: String,
    pub(super) credit: String,
    /// Whether the credit names the artist a filter asks for.
    by_artist: bool,
    /// What it is filed under by artist.
    pub(super) artist_key: String,
    /// What it is filed under by title.
    pub(super) title_key: String,
    /// Its group's primary type, as stored.
    pub(super) primary: Option<String>,
    /// Its group's marks, as stored: a JSON array.
    pub(super) marks: Option<String>,
}

impl Release {
    fn tile_key(&self) -> i64 {
        if self.expanded { -self.id } else { self.group }
    }
}

/// Live releases a file reaches, with their group and what each is filed
/// under. `?1` is the artist a filter asks for, or null.
const RELEASES: &str = "SELECT r.id, r.release_group_id, rg.presentation, rg.display_release_id,
        rg.display_first_year, r.display_year, r.display_title, ac.display_text,
        (SELECT a.display_sort_name
           FROM artist_credit_name acn JOIN artist a ON a.id = acn.artist_id
          WHERE acn.artist_credit_id = r.display_artist_credit_id
          ORDER BY acn.position LIMIT 1),
        (SELECT count(*) FROM artist_credit_name acn
          WHERE acn.artist_credit_id = r.display_artist_credit_id),
        ?1 IS NULL OR EXISTS (
          SELECT 1 FROM artist_credit_name acn
          LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
           WHERE acn.artist_credit_id = r.display_artist_credit_id
             AND coalesce(sa.successor_id, acn.artist_id) = ?1),
        rg.display_primary_type, rg.display_secondary_types_json
 FROM release r
 JOIN release_group rg ON rg.id = r.release_group_id
 LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
 WHERE r.tile_key IS NOT NULL";

/// Every live release with its group and what it is filed under.
pub(super) fn releases(
    connection: &Connection,
    artist: Option<i64>,
) -> Result<Vec<Release>, Error> {
    let mut statement = connection.prepare(RELEASES)?;
    let mut releases = Vec::new();
    let mut rows = statement.query([artist])?;
    while let Some(row) = rows.next()? {
        releases.push(release(row)?);
    }
    Ok(releases)
}

/// The live releases of the groups that the releases with these keys are
/// in: every version of each, and nothing else.
pub(super) fn releases_of_groups(
    connection: &Connection,
    keys: &[i64],
) -> Result<Vec<Release>, Error> {
    releases_of_groups_by(connection, keys, None)
}

/// As [`releases_of_groups`], each saying whether its credit names the
/// artist with the key `artist`.
fn releases_of_groups_by(
    connection: &Connection,
    keys: &[i64],
    artist: Option<i64>,
) -> Result<Vec<Release>, Error> {
    let mut groups = Vec::new();
    super::for_each_in(
        connection,
        "SELECT DISTINCT release_group_id FROM release WHERE id IN ({})",
        keys,
        |row| {
            groups.push(row.get(0)?);
            Ok(())
        },
    )?;
    groups.sort_unstable();
    groups.dedup();
    let mut releases = Vec::new();
    for chunk in groups.chunks(super::CHUNK) {
        let sql = format!(
            "{RELEASES} AND r.release_group_id IN ({})",
            super::placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        // The artist, if any, then the groups.
        let mut parameters: Vec<Option<i64>> = Vec::with_capacity(chunk.len() + 1);
        parameters.push(artist);
        parameters.extend(chunk.iter().map(|group| Some(*group)));
        let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
        while let Some(row) = rows.next()? {
            releases.push(release(row)?);
        }
    }
    Ok(releases)
}

/// One row of [`RELEASES`].
fn release(row: &rusqlite::Row<'_>) -> Result<Release, Error> {
    let presentation: Option<String> = row.get(2)?;
    let title: Option<String> = row.get(6)?;
    let credit: Option<String> = row.get(7)?;
    let first_sort_name: Option<String> = row.get(8)?;
    let names: i64 = row.get(9)?;
    let (title, credit) = (title.unwrap_or_default(), credit.unwrap_or_default());
    // A sort name speaks for one artist. A credit of several is filed as it
    // is written.
    let sort_name = first_sort_name.filter(|_| names == 1);
    Ok(Release {
        id: row.get(0)?,
        group: row.get(1)?,
        expanded: presentation.as_deref() == Some("expanded"),
        display_release: row.get(3)?,
        first_year: row.get(4)?,
        year: row.get(5)?,
        artist_key: fold::sort_text(&credit, sort_name.as_deref()),
        title_key: fold::sort_text(&title, None),
        by_artist: row.get(10)?,
        primary: row.get(11)?,
        marks: row.get(12)?,
        title,
        credit,
    })
}

/// The live releases whose own credit names the artist with this key: the
/// credits that name them, from `artist_credit_name` (a small table, read
/// whole), and the releases of those credits by
/// `release_display_artist_credit`.
fn releases_by(connection: &Connection, artist: i64) -> Result<Vec<i64>, Error> {
    Ok(connection
        .prepare(
            "SELECT r.id FROM release r
             WHERE r.tile_key IS NOT NULL
               AND r.display_artist_credit_id IN (
                 SELECT acn.artist_credit_id
                 FROM artist_credit_name acn
                 LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
                 WHERE coalesce(sa.successor_id, acn.artist_id) = ?1)",
        )?
        .query_map([artist], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The live releases that have a song whose credit names the artist with
/// this key. There is no index on a song's credit, so this reads every
/// song: measured at 100,000 records in the report of the pages' work.
fn releases_crediting(connection: &Connection, artist: i64) -> Result<HashSet<i64>, Error> {
    Ok(connection
        .prepare(
            "SELECT DISTINCT ta.release_id FROM track ta
             WHERE ta.filed_title IS NOT NULL
               AND ta.release_id IS NOT NULL
               AND ta.display_artist_credit_id IN (
                 SELECT acn.artist_credit_id
                 FROM artist_credit_name acn
                 LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
                 WHERE coalesce(sa.successor_id, acn.artist_id) = ?1)",
        )?
        .query_map([artist], |r| r.get(0))?
        .collect::<Result<_, _>>()?)
}

/// The shelf a record goes on in the discography of the artist a list is
/// filtered by: see [`discography::shelf`].
pub(super) fn shelf_of(release: &Release) -> Shelf {
    discography::shelf(
        discography::record_type(release.primary.as_deref()),
        &discography::marks(release.marks.as_deref()),
        release.by_artist,
    )
}

/// One tile of the Albums list: its key, and the release it shows.
#[derive(Debug, Clone, Copy)]
pub(super) struct Tile {
    /// A group shown as one tile is its key; a release of a group shown
    /// expanded is its key negated.
    pub(super) key: i64,
    /// The release it shows, by its index in the releases.
    pub(super) shown: usize,
    /// The year it first came out, for a group shown as one tile, or the
    /// release's own.
    pub(super) year: Option<i64>,
}

/// The tiles the releases make: one for each group shown collapsed, which
/// is the library's default, showing the release the group is set to
/// show, and one for each release of a group shown expanded.
pub(super) fn tiles(releases: &[Release]) -> Vec<Tile> {
    let mut groups: HashMap<i64, Vec<usize>> = HashMap::new();
    for (index, release) in releases.iter().enumerate() {
        groups.entry(release.group).or_default().push(index);
    }
    let mut tiles = Vec::with_capacity(groups.len());
    for (group, members) in groups {
        let Some(first) = members.first().and_then(|index| releases.get(*index)) else {
            continue;
        };
        if first.expanded {
            for index in members {
                if let Some(release) = releases.get(index) {
                    tiles.push(Tile {
                        key: -release.id,
                        shown: index,
                        year: release.year,
                    });
                }
            }
            continue;
        }
        let shown = shown_of(releases, &members, first.display_release);
        let year = releases
            .get(shown)
            .and_then(|release| release.first_year.or(release.year));
        tiles.push(Tile {
            key: group,
            shown,
            year,
        });
    }
    tiles
}

/// The release a collapsed group shows: the one the group is set to show
/// if it is live, or else the oldest.
fn shown_of(releases: &[Release], members: &[usize], display: Option<i64>) -> usize {
    let display = display.and_then(|display| {
        members.iter().copied().find(|index| {
            releases
                .get(*index)
                .is_some_and(|release| release.id == display)
        })
    });
    display
        .or_else(|| {
            members
                .iter()
                .copied()
                .min_by_key(|index| releases.get(*index).map(|release| release.id))
        })
        .unwrap_or_default()
}

/// When each release came into the library: the oldest of its tracks.
fn added(connection: &Connection) -> Result<HashMap<i64, i64>, Error> {
    let mut statement = connection.prepare(
        "SELECT release_id, min(display_added_at_ms) FROM track
         WHERE release_id IS NOT NULL AND filed_title IS NOT NULL
         GROUP BY release_id",
    )?;
    let mut added = HashMap::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        if let Some(at) = row.get::<_, Option<i64>>(1)? {
            added.insert(row.get(0)?, at);
        }
    }
    Ok(added)
}

/// Years newest first, and no year last.
fn newest_first(a: Option<i64>, b: Option<i64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => b.cmp(&a),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Years oldest first, and no year last.
fn oldest_first(a: Option<i64>, b: Option<i64>) -> Ordering {
    match (a, b) {
        (Some(a), Some(b)) => a.cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// The order of records by artist: the artist as a name is filed, then the
/// year it first came out, oldest first, then the title.
fn by_artist(a: &Release, a_year: Option<i64>, b: &Release, b_year: Option<i64>) -> Ordering {
    by_name(&a.artist_key, &b.artist_key)
        .then_with(|| oldest_first(a_year, b_year))
        .then_with(|| a.title_key.cmp(&b.title_key))
}

fn albums(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<(PageIds, Vec<Section>), Error> {
    let artist = match plan.artist {
        Some(artist) => match artist_key(connection, artist)? {
            Some(key) => Some(key),
            // An artist the library does not have has no records.
            None => return Ok(((0, 0, Vec::new()), Vec::new())),
        },
        None => None,
    };
    if plan.is_indexed(artist) {
        return indexed_query(connection, plan, artist, now_ms, window, include_sections);
    }
    // An artist's records are found by their credits, and then every
    // version of each, rather than by reading every release there is;
    // with the records of others they are credited on a song of, the
    // groups of the releases that credit them so.
    let mut appears_in: HashSet<i64> = HashSet::new();
    let releases = match artist {
        Some(artist) => {
            let mut keys = releases_by(connection, artist)?;
            let crediting = if plan.appears {
                releases_crediting(connection, artist)?
            } else {
                HashSet::new()
            };
            keys.extend(crediting.iter().copied());
            let releases = releases_of_groups_by(connection, &keys, Some(artist))?;
            for release in &releases {
                if crediting.contains(&release.id) {
                    appears_in.insert(release.tile_key());
                }
            }
            releases
        }
        None => releases(connection, None)?,
    };
    let wants_added = plan.sort == SortKey::Added
        || plan
            .narrow
            .iter()
            .any(|p| matches!(p, Predicate::AddedWithin { .. }));
    let added = if wants_added {
        added(connection)?
    } else {
        HashMap::new()
    };
    // A group's tracks came in when its oldest version did.
    let mut group_added: HashMap<i64, i64> = HashMap::new();
    for release in &releases {
        if let Some(at) = added.get(&release.id) {
            let key = release.tile_key();
            let entry = group_added.entry(key).or_insert(*at);
            *entry = (*entry).min(*at);
        }
    }
    // The releases each tile stands for.
    let mut stands_for: HashMap<i64, Vec<i64>> = HashMap::new();
    if !plan.narrow.is_empty() || plan.sort == SortKey::Plays {
        for release in &releases {
            stands_for
                .entry(release.tile_key())
                .or_default()
                .push(release.id);
        }
    }
    let released_as = |key: i64| stands_for.get(&key).map_or(&[][..], Vec::as_slice);
    let narrow = plan
        .narrow
        .iter()
        .map(|predicate| narrow::Records::of(connection, predicate, now_ms))
        .collect::<Result<Vec<_>, _>>()?;
    let mut tiles: Vec<Tile> = tiles(&releases)
        .into_iter()
        .filter(|tile| {
            let Some(release) = releases.get(tile.shown) else {
                return false;
            };
            (release.by_artist || appears_in.contains(&tile.key))
                && plan.text.as_ref().is_none_or(|needle| {
                    fold::matches(&release.title, needle) || fold::matches(&release.credit, needle)
                })
                && narrow.iter().all(|one| {
                    one.holds(&narrow::Record {
                        group: release.group,
                        shown: release.id,
                        releases: released_as(tile.key),
                        kind: release.primary.as_deref(),
                        added: group_added.get(&tile.key).copied(),
                    })
                })
        })
        .collect();
    let shown = |tile: &Tile| releases.get(tile.shown);
    // A recording on two versions of a record is played once.
    let mut played: HashMap<i64, u64> = HashMap::new();
    if plan.sort == SortKey::Plays {
        let plays = narrow::plays(connection)?;
        let on = narrow::played_on(connection, &plays)?;
        for tile in &tiles {
            let recordings: HashSet<i64> = released_as(tile.key)
                .iter()
                .filter_map(|release| on.get(release))
                .flatten()
                .copied()
                .collect();
            let count = recordings.iter().filter_map(|one| plays.get(one)).sum();
            played.insert(tile.key, count);
        }
    }
    // The shelf of each record, for a discography.
    let mut shelves: HashMap<i64, Shelf> = HashMap::new();
    if plan.sort == SortKey::Discography {
        shelves.extend(
            tiles
                .iter()
                .filter_map(|t| Some((t.key, shelf_of(shown(t)?)))),
        );
    }
    let shelf = |tile: &Tile| shelves.get(&tile.key).copied().unwrap_or(Shelf::Albums);
    tiles.sort_by(|a, b| {
        let (Some(ra), Some(rb)) = (shown(a), shown(b)) else {
            return a.key.cmp(&b.key);
        };
        let order = match plan.sort {
            SortKey::Discography => shelf(a).cmp(&shelf(b)).then_with(|| {
                discography::newest_first(a.year, &ra.title_key, b.year, &rb.title_key)
            }),
            SortKey::Title => by_name(&ra.title_key, &rb.title_key)
                .then_with(|| by_name(&ra.artist_key, &rb.artist_key)),
            SortKey::Plays => played
                .get(&b.key)
                .cmp(&played.get(&a.key))
                .then_with(|| by_artist(ra, a.year, rb, b.year)),
            SortKey::Year => {
                newest_first(a.year, b.year).then_with(|| by_artist(ra, a.year, rb, b.year))
            }
            SortKey::Added => newest_first(
                group_added.get(&a.key).copied(),
                group_added.get(&b.key).copied(),
            )
            .then_with(|| by_artist(ra, a.year, rb, b.year)),
            _ => by_artist(ra, a.year, rb, b.year),
        };
        order.then(a.key.cmp(&b.key))
    });
    let letter = |key: Option<&str>| key.map_or('#', fold::letter).to_string();
    let sections = if include_sections {
        match plan.sort {
            SortKey::Plays => Vec::new(),
            SortKey::Discography => shelf_sections(&tiles, shelf),
            SortKey::Title => sections(&tiles, |t| letter(shown(t).map(|r| r.title_key.as_str()))),
            SortKey::Year => sections(&tiles, |t| {
                t.year.map_or_else(|| "No year".into(), |y| y.to_string())
            }),
            SortKey::Added => sections(&tiles, |t| {
                group_added
                    .get(&t.key)
                    .map_or_else(|| "Earlier".into(), |at| period(*at, now_ms))
            }),
            _ => sections(&tiles, |t| letter(shown(t).map(|r| r.artist_key.as_str()))),
        }
    } else {
        Vec::new()
    };
    let ids = tiles.iter().map(|tile| tile.key).collect();
    Ok((slice_window(ids, window), sections))
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// The stretch of time an instant falls in, as a heading puts it, from
/// `now_ms`: this week, the last few weeks, a month of this year, or a
/// year. Months and years are counted in UTC.
pub(super) fn period(at_ms: i64, now_ms: i64) -> String {
    const DAY_MS: i64 = 86_400_000;
    let days = now_ms.saturating_sub(at_ms) / DAY_MS;
    if days < 7 {
        return "This week".to_owned();
    }
    if days < 31 {
        return "The last few weeks".to_owned();
    }
    let (year, month) = year_month(at_ms);
    if year == year_month(now_ms).0 {
        let month = usize::try_from(month - 1).unwrap_or_default();
        return MONTHS.get(month).copied().unwrap_or("Earlier").to_owned();
    }
    year.to_string()
}

/// The UTC year and month (1 to 12) of an instant.
fn year_month(at_ms: i64) -> (i64, i64) {
    // Howard Hinnant's days_from_civil, inverted.
    let days = at_ms.div_euclid(86_400_000) + 719_468;
    let era = days.div_euclid(146_097);
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    (year, month)
}

// ---------------------------------------------------------------- songs

struct Song {
    id: i64,
    release: Option<i64>,
    recording: i64,
    title_key: String,
    disc: Option<i64>,
    track: Option<i64>,
    by_artist: bool,
}

/// Appearances whose title, artist or album matches what was typed, by
/// their keys: through the text index for three characters or more, and
/// for fewer by reading the index's text and matching the start of a word.
fn matching(connection: &Connection, needle: &str) -> Result<HashSet<i64>, Error> {
    let mut found = HashSet::new();
    if needle.chars().count() >= 3 {
        let phrase = format!("\"{}\"", needle.replace('"', "\"\""));
        let mut statement =
            connection.prepare("SELECT rowid FROM search_text WHERE search_text MATCH ?1")?;
        let mut rows = statement.query([phrase])?;
        while let Some(row) = rows.next()? {
            found.insert(row.get(0)?);
        }
    } else {
        let mut statement =
            connection.prepare("SELECT rowid, title, artist, album FROM search_text")?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            let mut any = false;
            for column in 1..=3 {
                let text: Option<String> = row.get(column)?;
                if text.is_some_and(|text| fold::matches(&text, needle)) {
                    any = true;
                    break;
                }
            }
            if any {
                found.insert(row.get(0)?);
            }
        }
    }
    Ok(found)
}

/// Above this many matches, every appearance is read and the matches kept,
/// which is quicker than looking each one up; the same for the records the
/// matches are on. On 1.36 million tracks, looking 40,000 songs up by key
/// was about twice as quick as reading every one.
const LOOK_UP_AT_MOST: usize = 200_000;

fn songs(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<(PageIds, Vec<Section>), Error> {
    let artist = match plan.artist {
        Some(artist) => match artist_key(connection, artist)? {
            Some(key) => Some(key),
            None => return Ok(((0, 0, Vec::new()), Vec::new())),
        },
        None => None,
    };
    if plan.is_indexed(artist) {
        return indexed_query(connection, plan, None, 0, window, include_sections);
    }
    let mut matched = match &plan.text {
        Some(needle) => Some(matching(connection, needle)?),
        None => None,
    };
    if let Some(narrowed) = narrow::songs_of(connection, &plan.narrow, now_ms)? {
        matched = Some(match matched {
            Some(text) => &text & &narrowed,
            None => narrowed,
        });
    }
    let all = "SELECT ta.id, ta.release_id, coalesce(sr.successor_id, ta.recording_id),
                      ta.display_title, ta.display_disc_number, ta.display_track_number,
                      ?1 IS NULL OR EXISTS (
                        SELECT 1 FROM artist_credit_name acn
                        LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
                         WHERE acn.artist_credit_id = ta.display_artist_credit_id
                           AND coalesce(sa.successor_id, acn.artist_id) = ?1)
               FROM track ta
               LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
               WHERE ta.filed_title IS NOT NULL";
    // Songs on no record are found by `track_release`.
    let loose = format!("{all} AND ta.release_id IS NULL");
    let columns = if plan.no_record { loose.as_str() } else { all };
    let read = |row: &rusqlite::Row<'_>| -> Result<Song, rusqlite::Error> {
        let title: Option<String> = row.get(3)?;
        Ok(Song {
            id: row.get(0)?,
            release: row.get(1)?,
            recording: row.get(2)?,
            title_key: fold::sort_text(title.as_deref().unwrap_or_default(), None),
            disc: row.get(4)?,
            track: row.get(5)?,
            by_artist: row.get(6)?,
        })
    };
    let mut songs = Vec::new();
    match &matched {
        Some(matched) if matched.len() <= LOOK_UP_AT_MOST => {
            let keys: Vec<i64> = matched.iter().copied().collect();
            // The artist goes in as the first parameter of each chunk.
            for chunk in keys.chunks(super::CHUNK) {
                let sql = format!(
                    "{columns} AND ta.id IN ({})",
                    super::placeholders(chunk.len())
                );
                let mut statement = connection.prepare(&sql)?;
                let mut parameters: Vec<Option<i64>> = Vec::with_capacity(chunk.len() + 1);
                parameters.push(artist);
                parameters.extend(chunk.iter().map(|key| Some(*key)));
                let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
                while let Some(row) = rows.next()? {
                    songs.push(read(row)?);
                }
            }
        }
        _ => {
            let mut statement = connection.prepare(columns)?;
            let mut rows = statement.query([artist])?;
            while let Some(row) = rows.next()? {
                // A row that does not match is passed over before its title
                // is folded.
                let id: i64 = row.get(0)?;
                if matched.as_ref().is_none_or(|matched| matched.contains(&id)) {
                    songs.push(read(row)?);
                }
            }
        }
    }
    songs.retain(|song| song.by_artist);

    // In a group shown as one tile, a song on another version is hidden
    // where the version the group shows has the same recording. That needs
    // every version of the groups the songs are on: for a search or a
    // filter, only those groups are read.
    let mut on: Vec<i64> = songs.iter().filter_map(|song| song.release).collect();
    on.sort_unstable();
    on.dedup();
    let releases = if (matched.is_some() || artist.is_some() || plan.no_record)
        && on.len() <= LOOK_UP_AT_MOST
    {
        releases_of_groups(connection, &on)?
    } else {
        releases(connection, None)?
    };
    let tiles = tiles(&releases);
    let mut shown_by_group: HashMap<i64, i64> = HashMap::new();
    for tile in &tiles {
        if tile.key > 0
            && let Some(release) = releases.get(tile.shown)
        {
            shown_by_group.insert(tile.key, release.id);
        }
    }
    let release_index: HashMap<i64, usize> = releases
        .iter()
        .enumerate()
        .map(|(index, release)| (release.id, index))
        .collect();
    let mut on_shown: HashSet<(i64, i64)> = HashSet::new();
    for song in &songs {
        if let Some(release) = song.release.and_then(|id| release_index.get(&id))
            && let Some(release) = releases.get(*release)
            && shown_by_group.get(&release.group) == Some(&release.id)
        {
            on_shown.insert((release.group, song.recording));
        }
    }
    // A hidden song is only hidden if the shown version's copy of it is in
    // the list: with a filter or a search it may not be, and then this one
    // stands in for it.
    songs.retain(|song| {
        let Some(release) = song
            .release
            .and_then(|id| release_index.get(&id))
            .and_then(|index| releases.get(*index))
        else {
            return true;
        };
        if release.expanded || shown_by_group.get(&release.group) == Some(&release.id) {
            return true;
        }
        !on_shown.contains(&(release.group, song.recording))
    });

    let album_of = |song: &Song| {
        song.release
            .and_then(|id| release_index.get(&id))
            .and_then(|index| releases.get(*index))
    };
    let year_of = |r: &Release| {
        if r.expanded {
            r.year
        } else {
            r.first_year.or(r.year)
        }
    };
    match plan.sort {
        SortKey::Plays => {
            let plays = narrow::plays(connection)?;
            songs.sort_by(|a, b| {
                plays
                    .get(&b.recording)
                    .cmp(&plays.get(&a.recording))
                    .then_with(|| by_name(&a.title_key, &b.title_key))
                    .then(a.id.cmp(&b.id))
            });
        }
        SortKey::Album => songs.sort_by(|a, b| {
            let order = match (album_of(a), album_of(b)) {
                (Some(ra), Some(rb)) => by_artist(ra, year_of(ra), rb, year_of(rb))
                    .then(ra.id.cmp(&rb.id))
                    .then_with(|| oldest_first(a.disc, b.disc))
                    .then_with(|| oldest_first(a.track, b.track)),
                // A song on no record comes after every record.
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => by_name(&a.title_key, &b.title_key),
            };
            order.then(a.id.cmp(&b.id))
        }),
        _ => songs.sort_by(|a, b| by_name(&a.title_key, &b.title_key).then(a.id.cmp(&b.id))),
    }
    let sections = if include_sections {
        match plan.sort {
            SortKey::Plays => Vec::new(),
            SortKey::Album => sections(&songs, |song| {
                album_of(song)
                    .map_or('#', |release| fold::letter(&release.artist_key))
                    .to_string()
            }),
            _ => sections(&songs, |song| fold::letter(&song.title_key).to_string()),
        }
    } else {
        Vec::new()
    };
    let ids = songs.iter().map(|song| song.id).collect();
    Ok((slice_window(ids, window), sections))
}

// ---------------------------------------------------------------- locating

/// The key a row is held by in a list of `kind`, from its public ID.
pub(super) fn key_of(
    connection: &Connection,
    kind: ListKind,
    id: Id,
    album_group: Option<bool>,
) -> Result<Option<i64>, Error> {
    match (kind, album_group) {
        (ListKind::Artists, _) => super::canonical_id(connection, "artist", id),
        (ListKind::Albums, Some(false)) => {
            Ok(super::canonical_id(connection, "release", id)?.map(|r| -r))
        }
        (ListKind::Albums, _) => super::canonical_id(connection, "release_group", id),
        (ListKind::Songs, _) => super::canonical_id(connection, "track", id),
    }
}

enum Filed {
    Name(String),
    /// A song without an album sorts after all named albums.
    Loose,
    /// The row was removed after the view opened.
    Gone,
}

/// What one row of a list is filed under in its order, for type-to-find.
fn filed_under(
    connection: &Connection,
    kind: ListKind,
    sort: SortKey,
    key: i64,
) -> Result<Filed, Error> {
    let unfile = |s: String| Filed::Name(s.strip_prefix('~').unwrap_or(&s).to_owned());
    let (sql, param): (String, i64) = match (kind, sort) {
        (ListKind::Artists, _) => ("SELECT filed_name FROM artist WHERE id = ?1".into(), key),
        (ListKind::Songs, SortKey::Title) => {
            ("SELECT filed_title FROM track WHERE id = ?1".into(), key)
        }
        (ListKind::Songs, _) => {
            return Ok(
                match connection
                    .query_row(
                        "SELECT release_id, filed_album_artist FROM track WHERE id = ?1",
                        [key],
                        |r| Ok((r.get::<_, Option<i64>>(0)?, r.get::<_, Option<String>>(1)?)),
                    )
                    .optional()?
                {
                    Some((None, _)) => Filed::Loose,
                    Some((Some(_), Some(s))) => unfile(s),
                    _ => Filed::Gone,
                },
            );
        }
        (ListKind::Albums, _) => {
            let col = if sort == SortKey::Title {
                "filed_title"
            } else {
                "filed_artist"
            };
            if key < 0 {
                (format!("SELECT {col} FROM release WHERE id = ?1"), -key)
            } else {
                (
                    format!("SELECT {col} FROM release WHERE tile_key = ?1 AND listed = 1"),
                    key,
                )
            }
        }
    };
    Ok(connection
        .query_row(&sql, [param], |r| r.get::<_, Option<String>>(0))
        .optional()?
        .flatten()
        .map_or(Filed::Gone, unfile))
}

pub(super) enum LocateTarget {
    Key { id: Id, album_group: Option<bool> },
    Prefix(String),
}

use rusqlite::types::Value;

fn parse_col(s: &str) -> (&str, bool, Option<&str>) {
    match s {
        "D" => (
            "(CASE WHEN t.release_id IS NOT NULL THEN t.display_disc_number END)",
            false,
            Some("(CASE WHEN t.release_id IS NOT NULL THEN (t.display_disc_number IS NULL) END)"),
        ),
        "T" => (
            "(CASE WHEN t.release_id IS NOT NULL THEN t.display_track_number END)",
            false,
            Some("(CASE WHEN t.release_id IS NOT NULL THEN (t.display_track_number IS NULL) END)"),
        ),
        raw => {
            let desc = raw.starts_with('-');
            let raw = raw.trim_start_matches('-');
            let opt = raw.ends_with('?');
            (raw.trim_end_matches('?'), desc, opt.then_some(""))
        }
    }
}

fn before_clause(
    cols: &[(&str, bool, Option<&str>)],
    vals: &[Value],
    params: &mut Vec<Value>,
) -> String {
    let mut tail = "0".to_owned();
    for (i, ((col, desc, is_null), val)) in cols.iter().zip(vals).enumerate().rev() {
        if i + 1 == cols.len() {
            params.push(val.clone());
            tail = format!("{col} < ?{}", params.len());
            continue;
        }
        let null = is_null.map(|s| {
            if s.is_empty() {
                format!("({col} IS NULL)")
            } else {
                s.into()
            }
        });
        if matches!(val, Value::Null) {
            let n = null.as_deref().unwrap_or("0");
            tail = format!("({n} = 0 OR ({n} = 1 AND {tail}))");
            continue;
        }
        params.push(val.clone());
        let p = params.len();
        let (op, eq) = if *desc { (">", ">=") } else { ("<", "<=") };
        let cmp = format!("({col} {eq} ?{p} AND ({col} {op} ?{p} OR ({col} = ?{p} AND {tail})))");
        tail = null.map_or(cmp.clone(), |n| format!("({n} = 0 AND {cmp})"));
    }
    tail
}

fn scalar_u64(
    conn: &Connection,
    sql: &str,
    p: impl rusqlite::Params,
) -> Result<Option<u64>, Error> {
    Ok(conn
        .prepare_cached(sql)?
        .query_row(p, |r| Ok(u64::try_from(r.get::<_, i64>(0)?).unwrap_or(0)))
        .optional()?)
}

fn locate_indexed_prefix(
    conn: &Connection,
    plan: &Plan,
    prefix: &str,
) -> Result<Option<u64>, Error> {
    let t = prefix.trim();
    if t.is_empty() {
        return Ok(None);
    }
    if plan.sort == SortKey::Year {
        if "no year".starts_with(&t.to_ascii_lowercase()) {
            return scalar_u64(
                conn,
                "SELECT (SELECT count(*) FROM release WHERE listed = 1
                   AND (sort_year IS NULL) = 0)
                 WHERE EXISTS(SELECT 1 FROM release WHERE listed = 1
                   AND (sort_year IS NULL) = 1)",
                [],
            );
        }
        // 21 chars covers every signed i64 without hitting SQLite's LIKE pattern limit.
        if t.len() > 21 || !t.bytes().all(|b| b.is_ascii_digit() || b == b'-') {
            return Ok(None);
        }
        return scalar_u64(
            conn,
            "SELECT (SELECT count(*) FROM release WHERE listed = 1 AND (sort_year IS NULL) = 0 \
             AND sort_year > (SELECT max(sort_year) FROM release WHERE listed = 1 \
             AND (sort_year IS NULL) = 0 AND CAST(sort_year AS TEXT) LIKE ?1)) \
             WHERE EXISTS(SELECT 1 FROM release WHERE listed = 1 AND (sort_year IS NULL) = 0 \
             AND CAST(sort_year AS TEXT) LIKE ?1)",
            [format!("{t}%")],
        );
    }
    let Some(sql) = locate_prefix_sql(plan) else {
        return Ok(None);
    };
    let key = fold::filed_text(prefix, None);
    scalar_u64(conn, &sql, [&key])
}

fn locate_prefix_sql(plan: &Plan) -> Option<String> {
    let (cond, col) = match (plan.kind, plan.sort) {
        (ListKind::Artists, _) => ("FROM artist WHERE listed = 1", "filed_name"),
        (ListKind::Albums, SortKey::Title) => ("FROM release WHERE listed = 1", "filed_title"),
        (ListKind::Albums, SortKey::Artist) => ("FROM release WHERE listed = 1", "filed_artist"),
        (ListKind::Songs, SortKey::Album) => (
            "FROM track WHERE listed = 1 AND (release_id IS NULL) = 0",
            "filed_album_artist",
        ),
        (ListKind::Songs, SortKey::Title) => ("FROM track WHERE listed = 1", "filed_title"),
        _ => return None,
    };
    Some(format!(
        "SELECT (SELECT count(*) {cond} AND {col} < ?1)
         WHERE EXISTS(SELECT 1 {cond} AND {col} >= ?1)"
    ))
}

type KeyQueries = (String, Vec<Value>, String, Vec<Value>, u64);

fn locate_key_queries(
    conn: &Connection,
    plan: &Plan,
    artist: Option<i64>,
    key: i64,
) -> Result<Option<KeyQueries>, Error> {
    let mut params: Vec<Value> = Vec::new();
    let mut extra = 0_u64;
    let (base, id_cond, spec): (&str, &str, &str) = match (plan.kind, plan.sort, artist) {
        (ListKind::Artists, _, _) => (
            "FROM artist a WHERE a.listed = 1",
            "a.id = ?1",
            "a.filed_name,a.id",
        ),
        (ListKind::Albums, SortKey::Discography, Some(aid)) => {
            params.push(aid.into());
            let base = if plan.appears {
                "FROM artist_tile_shelf s WHERE s.artist_id = ?1"
            } else {
                "FROM artist_tile_shelf s WHERE s.artist_id = ?1 AND s.shelf < 4"
            };
            (
                base,
                "s.tile_key = ?2",
                "s.shelf,-s.year?,s.filed_title,s.tile_key",
            )
        }
        (ListKind::Albums, sort, _) => (
            "FROM release r WHERE r.listed = 1",
            "r.tile_key = ?1",
            match sort {
                SortKey::Title => "r.filed_title,r.filed_artist,r.tile_key",
                SortKey::Year => "-r.sort_year?,r.filed_artist,r.plain_title,r.tile_key",
                SortKey::Added => {
                    "-r.added_at_ms?,r.filed_artist,r.sort_year?,r.plain_title,r.tile_key"
                }
                SortKey::Plays => "-r.plays,r.filed_artist,r.sort_year?,r.plain_title,r.tile_key",
                _ => "r.filed_artist,r.sort_year?,r.plain_title,r.tile_key",
            },
        ),
        (ListKind::Songs, SortKey::Album, _) => {
            match conn
                .prepare_cached("SELECT release_id FROM track WHERE id = ?1 AND listed = 1")?
                .query_row([key], |r| r.get::<_, Option<i64>>(0))
                .optional()?
            {
                None => return Ok(None),
                Some(Some(_)) => (
                    "FROM track t WHERE t.listed = 1 AND (t.release_id IS NULL) = 0",
                    "t.id = ?1",
                    "t.filed_album_artist,t.album_year?,t.album_title,t.release_id,D,T,t.id",
                ),
                Some(None) => {
                    extra = count_rows(
                        conn,
                        "SELECT count(*) FROM track WHERE listed = 1 AND (release_id IS NULL) = 0",
                        None,
                    )? as u64;
                    (
                        "FROM track t WHERE t.listed = 1 AND (t.release_id IS NULL) = 1",
                        "t.id = ?1",
                        "(CASE WHEN t.release_id IS NULL THEN t.filed_title END),t.id",
                    )
                }
            }
        }
        (ListKind::Songs, sort, _) => (
            "FROM track t WHERE t.listed = 1",
            "t.id = ?1",
            if sort == SortKey::Plays {
                "-t.plays?,t.filed_title,t.id"
            } else {
                "t.filed_title,t.id"
            },
        ),
    };
    let cols: Vec<_> = spec.split(',').map(parse_col).collect();
    let sel: Vec<&str> = cols.iter().map(|c| c.0).collect();
    let row_sql = format!("SELECT {} {base} AND {id_cond}", sel.join(", "));
    let row_params: Vec<Value> = params.iter().cloned().chain([key.into()]).collect();
    let mut stmt = conn.prepare_cached(&row_sql)?;
    let mut rows = stmt.query(rusqlite::params_from_iter(&row_params))?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let vals = (0..cols.len())
        .map(|i| row.get(i))
        .collect::<Result<Vec<Value>, _>>()?;
    let rank_base = if plan.sort == SortKey::Discography {
        base.replacen("WHERE", "INDEXED BY discography WHERE", 1)
    } else {
        base.to_owned()
    };
    let rank_sql = format!(
        "SELECT count(*) {rank_base} AND {}",
        before_clause(&cols, &vals, &mut params)
    );
    Ok(Some((row_sql, row_params, rank_sql, params, extra)))
}

fn locate_indexed_key(
    conn: &Connection,
    plan: &Plan,
    artist: Option<i64>,
    key: i64,
) -> Result<Option<u64>, Error> {
    let Some((_, _, rank_sql, params, extra)) = locate_key_queries(conn, plan, artist, key)? else {
        return Ok(None);
    };
    Ok(scalar_u64(conn, &rank_sql, rusqlite::params_from_iter(params))?.map(|n| extra + n))
}

pub(super) fn locate(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    target: LocateTarget,
) -> Result<super::Located, Error> {
    ensure_history_snapshot(connection, plan)?;
    let (library_revision, catalog_revision) = ritornel_store::list_catalog_revisions(connection)?;
    let artist = match plan.artist.map(|a| artist_key(connection, a)).transpose()? {
        Some(None) => {
            return Ok(super::Located {
                index: None,
                total: 0,
                catalog_revision,
                library_revision,
            });
        }
        other => other.flatten(),
    };
    let (index, total) = if plan.is_indexed(artist) {
        let total = count_rows(
            connection,
            count_sql(plan.kind, plan.sort, plan.appears),
            artist,
        )? as u64;
        let idx = match target {
            LocateTarget::Prefix(_) if total == 0 => None,
            LocateTarget::Prefix(ref p) => locate_indexed_prefix(connection, plan, p)?,
            LocateTarget::Key { id, album_group } => {
                key_of(connection, plan.kind, id, album_group)?
                    .map(|k| locate_indexed_key(connection, plan, artist, k))
                    .transpose()?
                    .flatten()
            }
        };
        (idx, total)
    } else {
        let want_sections = matches!(target, LocateTarget::Prefix(_)) && plan.sort == SortKey::Year;
        let resolved = resolve(connection, plan, now_ms, None, want_sections)?;
        let idx = match target {
            LocateTarget::Prefix(ref p) => locate_prefix(connection, plan, &resolved, p)?,
            LocateTarget::Key { id, album_group } => {
                key_of(connection, plan.kind, id, album_group)?
                    .and_then(|k| resolved.ids.iter().position(|x| *x == k))
                    .map(|i| i as u64)
            }
        };
        (idx, resolved.total)
    };
    Ok(super::Located {
        index,
        total,
        catalog_revision,
        library_revision,
    })
}

/// The first row filed at or after `prefix`, found by halving.
pub(super) fn locate_prefix(
    connection: &Connection,
    plan: &Plan,
    resolved: &Resolved,
    prefix: &str,
) -> Result<Option<u64>, Error> {
    let typed = prefix.trim();
    if typed.is_empty()
        || matches!(
            plan.sort,
            SortKey::Added | SortKey::Discography | SortKey::Plays
        )
        || resolved.ids.is_empty()
    {
        return Ok(None);
    }
    if plan.sort == SortKey::Year {
        let q = typed.to_ascii_lowercase();
        return Ok(resolved
            .sections
            .iter()
            .find(|s| s.label.to_ascii_lowercase().starts_with(&q))
            .map(|s| s.index));
    }
    let target = fold::sort_text(prefix, None);
    let (mut low, mut high, mut found) = (0, resolved.ids.len(), None);
    while low < high {
        let middle = low + (high - low) / 2;
        let mut next_name = None;
        for (at, &key) in resolved.ids.iter().enumerate().take(high).skip(middle) {
            match filed_under(connection, plan.kind, plan.sort, key)? {
                Filed::Gone => {}
                Filed::Name(name) => {
                    next_name = Some((at, name));
                    break;
                }
                Filed::Loose => break,
            }
        }
        if let Some((at, name)) = next_name {
            if by_name(&name, &target) == Ordering::Less {
                low = at + 1;
                continue;
            }
            found = Some(at as u64);
        }
        high = middle;
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_is_this_week_the_last_few_weeks_a_month_or_a_year() {
        // 15 November 2026, at noon UTC.
        let now = 1_794_744_000_000;
        let day = 86_400_000;
        assert_eq!(period(now - 2 * day, now), "This week");
        assert_eq!(period(now - 20 * day, now), "The last few weeks");
        assert_eq!(period(now - 60 * day, now), "September");
        assert_eq!(period(now - 400 * day, now), "2025");
        assert_eq!(year_month(0), (1970, 1));
        assert_eq!(year_month(951_782_400_000), (2000, 2));
        assert_eq!(year_month(951_868_800_000), (2000, 3));
    }

    #[test]
    fn locate_indexed_uses_covering_indexes() {
        let seed = "
             INSERT INTO entity (id, kind, public_uuid, rev) VALUES
               (1, 'artist', X'01010101010101010101010101010101', 1),
               (2, 'release_group', X'02020202020202020202020202020202', 1),
               (3, 'release', X'03030303030303030303030303030303', 1),
               (4, 'recording', X'04040404040404040404040404040404', 1),
               (5, 'track', X'05050505050505050505050505050505', 1),
               (6, 'track', X'06060606060606060606060606060606', 1);
             INSERT INTO artist (id, public_uuid, display_name, listed, filed_name, rev)
             VALUES (1, X'01010101010101010101010101010101', 'Alpha', 1, 'alpha', 1);
             INSERT INTO release_group (id, public_uuid, rev)
             VALUES (2, X'02020202020202020202020202020202', 1);
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, listed, filed_artist,
                filed_title, plain_title, sort_year, added_at_ms, plays, rev)
             VALUES
               (3, X'03030303030303030303030303030303', 2, 2, 1, 'alpha',
                'record', 'record', 2020, 1000, 5, 1);
             INSERT INTO artist_tile_shelf
               (artist_id, tile_key, shelf, year, filed_title, rev)
             VALUES
               (1, 2, 0, 2020, 'record', 1),
               (1, 12, 0, 2021, 'alpha', 1),
               (1, 13, 1, 2019, 'beta', 1),
               (1, 14, 4, 2018, 'guest', 1);
             INSERT INTO recording (id, public_uuid, rev)
             VALUES (4, X'04040404040404040404040404040404', 1);
             INSERT INTO track
               (id, public_uuid, recording_id, release_id, listed, filed_title,
                filed_album_artist, album_year, album_title, display_disc_number,
                display_track_number, plays, rev)
             VALUES
               (5, X'05050505050505050505050505050505', 4, 3, 1, 'song',
                'alpha', 2020, 'record', 1, 1, 5, 1),
               (6, X'06060606060606060606060606060606', 4, NULL, 1, 'loose',
                NULL, NULL, NULL, NULL, NULL, NULL, 1);
             ANALYZE;";

        let aid = ritornel_contract::ArtistId::from(Id::from_bytes([1; 16]));
        let plan_of =
            |kind, sort, filter| Plan::from_parts(kind, None, filter, Some(sort)).unwrap();
        let by_artist = Filter {
            version: FILTER_VERSION,
            predicate: Predicate::ByArtist { artist_id: aid },
        };
        let with_artist = Filter {
            version: FILTER_VERSION,
            predicate: Predicate::WithArtist { artist_id: aid },
        };

        let hub_ddl: String = include_str!("../../../../schema/library.sql")
            .lines()
            .filter(|l| !l.starts_with("CREATE TABLE 'search_text_"))
            .collect::<Vec<_>>()
            .join("\n");
        for (schema_name, ddl) in [
            ("hub", hub_ddl.as_str()),
            ("replica", ritornel_store::REPLICA_SCHEMA),
        ] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(ddl).unwrap();
            conn.execute_batch(seed).unwrap();

            let explain = |sql: &str, params: &[Value]| -> String {
                let eqp = format!("EXPLAIN QUERY PLAN {sql}");
                let mut stmt = conn.prepare(&eqp).unwrap();
                let mut rows = stmt.query(rusqlite::params_from_iter(params)).unwrap();
                let mut lines = Vec::new();
                while let Some(r) = rows.next().unwrap() {
                    lines.push(r.get::<_, String>(3).unwrap());
                }
                lines.join(" | ")
            };

            let cases = [
                (
                    "artist_name",
                    plan_of(ListKind::Artists, SortKey::Name, None),
                    None,
                    1_i64,
                ),
                (
                    "discography_own",
                    plan_of(ListKind::Albums, SortKey::Discography, Some(&by_artist)),
                    Some(1),
                    2,
                ),
                (
                    "discography_appears",
                    plan_of(ListKind::Albums, SortKey::Discography, Some(&with_artist)),
                    Some(1),
                    2,
                ),
                (
                    "album_artist",
                    plan_of(ListKind::Albums, SortKey::Artist, None),
                    None,
                    2,
                ),
                (
                    "album_title",
                    plan_of(ListKind::Albums, SortKey::Title, None),
                    None,
                    2,
                ),
                (
                    "album_year",
                    plan_of(ListKind::Albums, SortKey::Year, None),
                    None,
                    2,
                ),
                (
                    "album_added",
                    plan_of(ListKind::Albums, SortKey::Added, None),
                    None,
                    2,
                ),
                (
                    "album_plays",
                    plan_of(ListKind::Albums, SortKey::Plays, None),
                    None,
                    2,
                ),
                (
                    "track_title",
                    plan_of(ListKind::Songs, SortKey::Title, None),
                    None,
                    5,
                ),
                (
                    "track_plays",
                    plan_of(ListKind::Songs, SortKey::Plays, None),
                    None,
                    5,
                ),
                (
                    "track_album_rel",
                    plan_of(ListKind::Songs, SortKey::Album, None),
                    None,
                    5,
                ),
                (
                    "track_album_loose",
                    plan_of(ListKind::Songs, SortKey::Album, None),
                    None,
                    6,
                ),
            ];

            for (name, plan, artist, key) in cases {
                let (row_sql, row_params, rank_sql, rank_params, _) =
                    locate_key_queries(&conn, &plan, artist, key)
                        .unwrap()
                        .unwrap();
                let row_plan = explain(&row_sql, &row_params);
                assert!(
                    row_plan.contains("SEARCH")
                        && !row_plan.contains("SCAN")
                        && !row_plan.contains("TEMP B-TREE"),
                    "{schema_name}/{name} point lookup:\n  sql: {row_sql}\n  plan: {row_plan}"
                );
                let rank_plan = explain(&rank_sql, &rank_params);
                assert!(
                    rank_plan.contains("USING COVERING INDEX")
                        && !rank_plan.contains("TEMP B-TREE"),
                    "{schema_name}/{name} rank query:\n  sql: {rank_sql}\n  plan: {rank_plan}"
                );
                if plan.sort == SortKey::Discography {
                    assert!(
                        row_plan.contains("(artist_id=? AND tile_key=?)"),
                        "{schema_name}/{name} PK:\n  sql: {row_sql}\n  plan: {row_plan}"
                    );
                    assert!(
                        rank_plan.contains("USING COVERING INDEX discography"),
                        "{schema_name}/{name} discog:\n  sql: {rank_sql}\n  plan: {rank_plan}"
                    );
                }
            }

            for (name, kind, sort) in [
                ("prefix_artist", ListKind::Artists, SortKey::Name),
                ("prefix_album_title", ListKind::Albums, SortKey::Title),
                ("prefix_album_artist", ListKind::Albums, SortKey::Artist),
                ("prefix_track_album", ListKind::Songs, SortKey::Album),
                ("prefix_track_title", ListKind::Songs, SortKey::Title),
            ] {
                let sql = locate_prefix_sql(&plan_of(kind, sort, None)).unwrap();
                let plan = explain(&sql, &[Value::Text("a".to_owned())]);
                assert!(
                    plan.contains("USING COVERING INDEX"),
                    "{schema_name}/{name} did not use covering index:\n  sql: {sql}\n  plan: {plan}"
                );
            }

            let huge = "9".repeat(50_000);
            assert_eq!(
                locate_indexed_prefix(
                    &conn,
                    &plan_of(ListKind::Albums, SortKey::Year, None),
                    &huge
                )
                .unwrap(),
                None
            );
        }
    }

    #[test]
    fn locate_year_no_year_is_case_insensitive() {
        let conn = Connection::open_in_memory().unwrap();
        let ddl: String = include_str!("../../../../schema/library.sql")
            .lines()
            .filter(|l| !l.starts_with("CREATE TABLE 'search_text_"))
            .collect::<Vec<_>>()
            .join("\n");
        conn.execute_batch(&ddl).unwrap();
        conn.execute_batch(
            "INSERT INTO library_meta
               (id, library_uuid, hub_epoch, rev, created_at_ms,
                catalog_revision, projected_catalog_revision)
             VALUES (1, X'11111111111111111111111111111111', 1, 1, 1000, 1, 1);
             INSERT INTO entity (id, kind, public_uuid, rev) VALUES
               (1, 'artist', X'01010101010101010101010101010101', 1),
               (2, 'release_group', X'02020202020202020202020202020202', 1),
               (3, 'release', X'03030303030303030303030303030303', 1),
               (4, 'release_group', X'04040404040404040404040404040404', 1),
               (5, 'release', X'05050505050505050505050505050505', 1);
             INSERT INTO artist (id, public_uuid, display_name, listed, filed_name, rev)
             VALUES (1, X'01010101010101010101010101010101', 'Alpha', 1, 'alpha', 1);
             INSERT INTO release_group
               (id, public_uuid, display_first_year, display_primary_type, rev)
             VALUES
               (2, X'02020202020202020202020202020202', 2020, 'album', 1),
               (4, X'04040404040404040404040404040404', NULL, 'album', 1);
             INSERT INTO release
               (id, public_uuid, release_group_id, tile_key, listed, filed_artist,
                filed_title, plain_title, display_year, sort_year, added_at_ms, plays, rev)
             VALUES
               (3, X'03030303030303030303030303030303', 2, 2, 1, 'alpha',
                'dated', 'dated', 2020, 2020, 1000, 0, 1),
               (5, X'05050505050505050505050505050505', 4, 4, 1, 'alpha',
                'undated', 'undated', NULL, NULL, 1000, 0, 1);",
        )
        .unwrap();

        let by_kind = Filter {
            version: FILTER_VERSION,
            predicate: Predicate::OfKind {
                kind: ritornel_contract::RecordType::Album,
            },
        };
        let indexed = Plan::from_parts(ListKind::Albums, None, None, Some(SortKey::Year)).unwrap();
        let resolved =
            Plan::from_parts(ListKind::Albums, None, Some(&by_kind), Some(SortKey::Year)).unwrap();

        for q in ["n", "N", "no", "no year", "No year"] {
            assert_eq!(
                locate(&conn, &indexed, 2000, LocateTarget::Prefix(q.into()))
                    .unwrap()
                    .index,
                Some(1),
                "indexed query {q:?}"
            );
            assert_eq!(
                locate(&conn, &resolved, 2000, LocateTarget::Prefix(q.into()))
                    .unwrap()
                    .index,
                Some(1),
                "resolved query {q:?}"
            );
        }
    }
}
