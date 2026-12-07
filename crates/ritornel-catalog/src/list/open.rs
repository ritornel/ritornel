//! Resolving a query into the rows of a list, in order, with its sections.

use std::collections::HashSet;

use ritornel_contract::{
    FILTER_VERSION, Filter, Id, ListKind, Predicate, Query, Section, Shelf, SortKey,
};
use rusqlite::{Connection, Row};

use super::{ListError, Resolved, fold, narrow};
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
            Predicate::All { of } => of.iter().try_for_each(|each| self.gather(each))?,
            _ => {
                narrow::check(predicate)?;
                self.narrow.push(predicate.clone());
            }
        }
        Ok(())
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

const SQL_ARTIST_NAME: &str =
    "SELECT a.id, a.filed_name FROM artist a WHERE a.listed = 1 ORDER BY a.filed_name, a.id";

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
    ("artist_name", SQL_ARTIST_NAME),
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

/// A list's indexed order and the members its filters admit in this snapshot.
struct Ordered {
    sql: &'static str,
    // Only discography binds an artist. A missing artist binds SQL NULL.
    artist: Option<Option<i64>>,
    members: Option<HashSet<i64>>,
}

impl Ordered {
    fn new(connection: &Connection, plan: &Plan, now_ms: i64) -> Result<Self, Error> {
        ensure_history_snapshot(connection, plan)?;
        let artist = plan
            .artist
            .map(|id| super::canonical_id(connection, "artist", id))
            .transpose()?;
        let sql = match (plan.kind, plan.sort) {
            (ListKind::Artists, _) => SQL_ARTIST_NAME,
            (ListKind::Albums, SortKey::Discography) if plan.appears => SQL_DISCOGRAPHY_APPEARS,
            (ListKind::Albums, SortKey::Discography) => SQL_DISCOGRAPHY_OWN,
            (ListKind::Albums, SortKey::Title) => SQL_ALBUM_TITLE,
            (ListKind::Albums, SortKey::Year) => SQL_ALBUM_YEAR,
            (ListKind::Albums, SortKey::Added) => SQL_ALBUM_ADDED,
            (ListKind::Albums, SortKey::Plays) => SQL_ALBUM_PLAYS,
            (ListKind::Albums, _) => SQL_ALBUM_ARTIST,
            (ListKind::Songs, SortKey::Plays) => SQL_TRACK_PLAYS,
            (ListKind::Songs, SortKey::Album) => SQL_TRACK_ALBUM,
            (ListKind::Songs, _) => SQL_TRACK_TITLE,
        };
        let mut members = None;
        let mut intersect = |next: HashSet<i64>| match &mut members {
            None => members = Some(next),
            Some(held) => held.retain(|id| next.contains(id)),
        };
        if let Some(artist) = artist
            && plan.sort != SortKey::Discography
        {
            intersect(narrow::artist_members(
                connection,
                plan.kind,
                artist,
                plan.appears,
            )?);
        }
        for predicate in &plan.narrow {
            intersect(narrow::members(connection, plan.kind, predicate, now_ms)?);
        }
        if let Some(needle) = &plan.text {
            intersect(narrow::text_members(connection, plan.kind, needle)?);
        }
        Ok(Self {
            sql,
            artist: artist.filter(|_| plan.sort == SortKey::Discography),
            members,
        })
    }

    /// Visits the admitted rows with their zero-based positions and returns their total.
    fn visit(
        &self,
        connection: &Connection,
        mut visit: impl FnMut(u64, i64, &Row<'_>) -> rusqlite::Result<()>,
    ) -> Result<u64, Error> {
        if self.members.as_ref().is_some_and(HashSet::is_empty) {
            return Ok(0);
        }
        let mut statement = connection.prepare_cached(self.sql)?;
        let mut rows = statement.query(rusqlite::params_from_iter(self.artist))?;
        let mut total = 0;
        while let Some(row) = rows.next()? {
            let id = row.get(0)?;
            if self
                .members
                .as_ref()
                .is_none_or(|members| members.contains(&id))
            {
                visit(total, id, row)?;
                total += 1;
            }
        }
        Ok(total)
    }
}

fn year_label(row: &Row<'_>) -> rusqlite::Result<String> {
    Ok(row
        .get::<_, Option<i64>>(1)?
        .map_or_else(|| "No year".into(), |y| y.to_string()))
}

fn section(row: &Row<'_>, sort: SortKey, now_ms: i64) -> rusqlite::Result<(String, Option<Shelf>)> {
    let label = match sort {
        SortKey::Discography => {
            let shelf = Shelf::ALL
                .get(row.get::<_, u8>(1)? as usize)
                .copied()
                .unwrap_or(Shelf::Albums);
            return Ok((shelf.label().to_owned(), Some(shelf)));
        }
        SortKey::Year => year_label(row)?,
        SortKey::Added => row
            .get::<_, Option<i64>>(1)?
            .map_or_else(|| "Earlier".into(), |at| period(at, now_ms)),
        _ => fold::letter(row.get_ref(1)?.as_str_or_null()?.unwrap_or_default()).to_string(),
    };
    Ok((label, None))
}

pub(super) fn resolve(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    window: Option<(usize, usize)>,
    include_sections: bool,
) -> Result<Resolved, Error> {
    let (library_revision, catalog_revision) = ritornel_store::list_catalog_revisions(connection)?;
    let ordered = Ordered::new(connection, plan, now_ms)?;
    let (offset, limit) = window.unwrap_or((0, usize::MAX));
    let sections_needed = include_sections && plan.sort != SortKey::Plays;
    let mut ids = Vec::new();
    let mut sections: Vec<Section> = Vec::new();
    let total = if window.is_some() && ordered.members.is_none() && !sections_needed {
        let count = count_sql(plan.kind, plan.sort, plan.appears);
        let total: u64 = connection
            .prepare_cached(count)?
            .query_row(rusqlite::params_from_iter(ordered.artist), |row| {
                row.get::<_, i64>(0)
            })? as u64;
        let start = total.min(offset as u64);
        let take = (total - start).min(limit as u64);
        if take > 0 {
            let sql = format!("{} LIMIT ? OFFSET ?", ordered.sql);
            let params = ordered
                .artist
                .into_iter()
                .chain([Some(take as i64), Some(start as i64)]);
            ids = connection
                .prepare_cached(&sql)?
                .query_map(rusqlite::params_from_iter(params), |row| row.get(0))?
                .collect::<Result<_, _>>()?;
        }
        total
    } else {
        ordered.visit(connection, |index, id, row| {
            if sections_needed {
                let (label, shelf) = section(row, plan.sort, now_ms)?;
                if sections.last().is_none_or(|last| last.label != label) {
                    sections.push(Section {
                        label,
                        shelf,
                        index,
                    });
                }
            }
            if index >= offset as u64 && ids.len() < limit {
                ids.push(id);
            }
            Ok(())
        })?
    };
    Ok(Resolved {
        catalog_revision,
        library_revision,
        total,
        offset: total.min(offset as u64),
        ids,
        sections,
    })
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

pub(super) enum LocateTarget {
    Key { id: Id, album_group: Option<bool> },
    Prefix(String),
}

pub(super) fn locate(
    connection: &Connection,
    plan: &Plan,
    now_ms: i64,
    target: LocateTarget,
) -> Result<super::Located, Error> {
    let (library_revision, catalog_revision) = ritornel_store::list_catalog_revisions(connection)?;
    let ordered = Ordered::new(connection, plan, now_ms)?;
    let mut index = None;
    let key = match &target {
        LocateTarget::Key { id, album_group } => key_of(connection, plan.kind, *id, *album_group)?,
        _ => None,
    };
    let prefix = match &target {
        LocateTarget::Prefix(p) if !p.trim().is_empty() => match plan.sort {
            SortKey::Year => Some(p.trim().to_ascii_lowercase()),
            SortKey::Added | SortKey::Discography | SortKey::Plays => None,
            _ => Some(fold::filed_text(p, None)),
        },
        _ => None,
    };
    let total = ordered.visit(connection, |position, id, row| {
        if index.is_none() {
            let matches = if let Some(prefix) = &prefix {
                if plan.sort == SortKey::Year {
                    year_label(row)?.to_ascii_lowercase().starts_with(prefix)
                } else {
                    row.get_ref(1)?
                        .as_str_or_null()?
                        .is_some_and(|filed| filed >= prefix.as_str())
                }
            } else {
                key == Some(id)
            };
            if matches {
                index = Some(position);
            }
        }
        Ok(())
    })?;
    Ok(super::Located {
        index,
        total,
        catalog_revision,
        library_revision,
    })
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
