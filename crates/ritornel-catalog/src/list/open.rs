//! Resolving a query into the rows of a list, in order, with its sections.

use std::collections::{HashMap, HashSet};

use ritornel_contract::{
    FILTER_VERSION, Filter, Id, ListKind, Predicate, Query, Section, Shelf, SortKey,
};
use rusqlite::{Connection, Row, params_from_iter, types::Value};

use super::{ListError, Resolved, discography, fold, narrow};
use crate::Error;
use crate::match_state::tiles_in;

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
    /// Whether the hub looks albums up by itself, which the library does not
    /// know, and which tells a release without a match from one that is to have
    /// one.
    pub(super) automatic_lookups: bool,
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
                let only = match predicate {
                    Predicate::PlayedDuring { .. } => Some("listening period"),
                    Predicate::Match { .. } => Some("match state"),
                    _ => None,
                };
                let is_there = |of: &Predicate| of.name() == predicate.name();
                if let Some(only) = only
                    && self.narrow.iter().any(is_there)
                {
                    return Err(ListError::Invalid(format!("a list has one {only}")));
                }
                self.narrow.push(predicate.clone());
            }
        }
        Ok(())
    }

    pub(super) fn of(kind: ListKind, query: &Query) -> Result<Self, ListError> {
        let sorts = query.sort.as_deref().unwrap_or_default();
        let sort = match sorts {
            [] => None,
            [one] => Some(one.key.clone()),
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
        if !kind.is_known() {
            return Err(ListError::Invalid(format!("this server lists no {kind}")));
        }
        let sort = sort.unwrap_or_else(|| kind.sorts().first().cloned().unwrap_or(SortKey::Title));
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
            automatic_lookups: false,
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
        if plan.sort == SortKey::Discography && plan.artist.is_none() {
            return Err(ListError::Invalid(
                "a discography is of one artist: its filter names them".to_owned(),
            ));
        }
        Ok(plan)
    }
}

/// A match changes without the catalog too, but is no part of the history, which
/// may be rebuilt meanwhile.
fn ensure_history_snapshot(connection: &Connection, plan: &Plan) -> Result<(), Error> {
    let reads_history =
        |of: &Predicate| of.reads_mutable_state() && !matches!(of, Predicate::Match { .. });
    if plan.sort == SortKey::Plays || plan.narrow.iter().any(reads_history) {
        ritornel_store::HistorySnapshotToken::take(connection)?;
    }
    Ok(())
}

/// The page and count use the same source and membership condition. Only the
/// page needs the filing order and the value from which to read its sections.
struct Ordered {
    sql: String,
    count_sql: String,
    params: Vec<Value>,
    counts: Option<HashMap<i64, u64>>,
    /// As [`Resolved::shown`].
    shown: HashMap<i64, i64>,
}

pub(super) fn list_sql(
    kind: &ListKind,
    sort: &SortKey,
    appears: bool,
    filtered: bool,
) -> (String, String) {
    // Most rows are listed. Without statistics SQLite can otherwise scan the filing
    // index for a handful of member IDs instead of looking them up by key.
    let (key, source) = match (kind, sort) {
        (ListKind::Artists, _) => ("id", "artist WHERE likely(listed = 1)"),
        (ListKind::Albums, SortKey::Discography) => {
            ("tile_key", "artist_tile_shelf WHERE artist_id = ?")
        }
        (ListKind::Albums, _) => ("tile_key", "release WHERE likely(listed = 1)"),
        // A plan is of a kind this server knows.
        (ListKind::Tracks | ListKind::Unrecognized(_), _) => {
            ("id", "track WHERE likely(listed = 1)")
        }
    };
    let (section, order) = match (kind, sort) {
        (ListKind::Artists, _) => ("filed_name", "filed_name, id"),
        (ListKind::Albums, SortKey::Discography) => (
            "shelf",
            "shelf, (year IS NULL), year DESC, filed_title, tile_key",
        ),
        (ListKind::Albums, SortKey::Title) => {
            ("filed_title", "filed_title, filed_artist, tile_key")
        }
        (ListKind::Albums, SortKey::Year) => (
            "sort_year",
            "(sort_year IS NULL), sort_year DESC, filed_artist, plain_title, tile_key",
        ),
        (ListKind::Albums, SortKey::Added) => (
            "added_at_ms",
            "(added_at_ms IS NULL), added_at_ms DESC, filed_artist,
             (sort_year IS NULL), sort_year, plain_title, tile_key",
        ),
        (ListKind::Albums, SortKey::Plays) => (
            "plays",
            "plays DESC, filed_artist, (sort_year IS NULL), sort_year, plain_title, tile_key",
        ),
        (ListKind::Albums, _) => (
            "filed_artist",
            "filed_artist, (sort_year IS NULL), sort_year, plain_title, tile_key",
        ),
        (ListKind::Tracks, SortKey::Plays) => {
            ("plays", "(plays IS NULL), plays DESC, filed_title, id")
        }
        (ListKind::Tracks, SortKey::Album) => (
            "filed_album_artist",
            "(release_id IS NULL), filed_album_artist, (album_year IS NULL), album_year,
             album_title, release_id,
             (CASE WHEN release_id IS NOT NULL THEN (display_disc_number IS NULL) END),
             (CASE WHEN release_id IS NOT NULL THEN display_disc_number END),
             (CASE WHEN release_id IS NOT NULL THEN (display_track_number IS NULL) END),
             (CASE WHEN release_id IS NOT NULL THEN display_track_number END),
             (CASE WHEN release_id IS NULL THEN filed_title END), id",
        ),
        (ListKind::Tracks | ListKind::Unrecognized(_), _) => ("filed_title", "filed_title, id"),
    };
    // An artist's own records are on every shelf below the records of others,
    // a newer server's among them.
    let own = if !appears && matches!((kind, sort), (ListKind::Albums, SortKey::Discography)) {
        format!(" AND shelf < {}", discography::APPEARS_ON)
    } else {
        String::new()
    };
    let membership = if filtered {
        format!(" AND {key} IN (SELECT value FROM json_each(?))")
    } else {
        String::new()
    };
    (
        format!("SELECT {key}, {section} FROM {source}{own}{membership} ORDER BY {order}"),
        format!("SELECT count(*) FROM {source}{own}{membership}"),
    )
}

/// Production list queries paired with the minimal index each must use.
#[cfg(feature = "test-helpers")]
pub fn hot_list_queries() -> [(&'static str, String); 10] {
    use ListKind::{Albums, Artists, Tracks};
    use SortKey::{Added, Album, Artist, Discography, Name, Plays, Title, Year};
    [
        ("artist_name", Artists, Name),
        ("album_artist", Albums, Artist),
        ("album_title", Albums, Title),
        ("album_year", Albums, Year),
        ("album_added", Albums, Added),
        ("album_plays", Albums, Plays),
        ("discography", Albums, Discography),
        ("track_title", Tracks, Title),
        ("track_album", Tracks, Album),
        ("track_plays", Tracks, Plays),
    ]
    .map(|(index, kind, sort)| (index, list_sql(&kind, &sort, true, false).0))
}

impl Ordered {
    fn new(connection: &Connection, plan: &Plan, now_ms: i64) -> Result<Self, Error> {
        ensure_history_snapshot(connection, plan)?;
        let artist = plan
            .artist
            .map(|id| super::canonical_id(connection, "artist", id))
            .transpose()?
            .flatten();
        let mut members = (plan.artist.is_some() && artist.is_none()).then(HashSet::new);
        let mut intersect = |next: HashSet<i64>| match &mut members {
            None => members = Some(next),
            Some(held) => held.retain(|id| next.contains(id)),
        };
        if let Some(artist) = artist
            && plan.sort != SortKey::Discography
        {
            intersect(narrow::artist_members(
                connection,
                &plan.kind,
                artist,
                plan.appears,
            )?);
        }
        let mut counts = None;
        let mut shown = HashMap::new();
        let mut lifetime = None;
        for predicate in &plan.narrow {
            match predicate {
                Predicate::Plays { at_least, at_most } if plan.kind == ListKind::Artists => {
                    let mut plays = match lifetime.take() {
                        Some(found) => found,
                        None => narrow::artist_plays(connection, None)?,
                    };
                    let min = u64::from(at_least.unwrap_or(0));
                    let max = at_most.map_or(u64::MAX, u64::from);
                    plays.retain(|_, n| (min..=max).contains(n));
                    lifetime = Some(plays);
                }
                Predicate::PlayedDuring {
                    year,
                    month,
                    at_least,
                } => {
                    let min = at_least.unwrap_or(1);
                    let plays = if plan.kind == ListKind::Artists {
                        let dates = narrow::period_bounds(*year, *month);
                        let mut plays = narrow::artist_plays(connection, Some(dates))?;
                        plays.retain(|_, n| *n >= u64::from(min));
                        plays
                    } else {
                        narrow::period_plays(
                            connection,
                            plan.kind == ListKind::Albums,
                            *year,
                            *month,
                            min,
                        )?
                    };
                    intersect(plays.keys().copied().collect());
                    counts = Some(plays);
                }
                Predicate::Match { state } => {
                    let tiles = tiles_in(connection, state, plan.automatic_lookups)?;
                    intersect(tiles.keys().copied().collect());
                    shown = tiles;
                }
                _ => intersect(narrow::members(connection, &plan.kind, predicate, now_ms)?),
            }
        }
        if let Some(plays) = lifetime {
            intersect(plays.keys().copied().collect());
            counts.get_or_insert(plays);
        } else if plan.kind == ListKind::Artists && counts.is_none() && plan.sort == SortKey::Plays
        {
            counts = Some(narrow::artist_plays(connection, None)?);
        }
        if let Some(needle) = &plan.text {
            intersect(narrow::text_members(connection, &plan.kind, needle)?);
        }
        // A period orders by its own counts. Resolve and locate share the
        // same ordering, including the usual deterministic tie-breakers.
        if plan.sort == SortKey::Plays
            && let Some(plays) = &mut counts
        {
            if let Some(keys) = members {
                plays.retain(|key, _| keys.contains(key));
            }
            let (table, key, ties) = if plan.kind == ListKind::Artists {
                ("artist", "id", "filed_name,id")
            } else if plan.kind == ListKind::Albums {
                (
                    "release",
                    "tile_key",
                    "filed_artist,(sort_year IS NULL),sort_year,plain_title,tile_key",
                )
            } else {
                ("track", "id", "filed_title,id")
            };
            let source = format!(
                "FROM (SELECT CAST(key AS INTEGER) AS member,value AS n FROM json_each(?)) p
                JOIN {table} ON {key}=p.member WHERE listed=1"
            );
            return Ok(Self {
                sql: format!("SELECT {key},n {source} ORDER BY n DESC,{ties}"),
                count_sql: format!("SELECT count(*) {source}"),
                params: vec![serde_json::to_string(&plays)?.into()],
                counts,
                shown,
            });
        }
        let (sql, count_sql) = list_sql(&plan.kind, &plan.sort, plan.appears, members.is_some());
        let mut params = Vec::new();
        if plan.sort == SortKey::Discography {
            params.push(artist.into());
        }
        if let Some(keys) = members {
            params.push(serde_json::to_string(&keys)?.into());
        }
        Ok(Self {
            sql,
            count_sql,
            params,
            counts,
            shown,
        })
    }

    fn count(&self, connection: &Connection) -> Result<u64, Error> {
        Ok(connection
            .prepare_cached(&self.count_sql)?
            .query_row(params_from_iter(&self.params), |row| row.get::<_, i64>(0))?
            as u64)
    }

    /// Visits the admitted rows with their zero-based positions and returns their total.
    fn visit(
        &self,
        connection: &Connection,
        mut visit: impl FnMut(u64, &Row<'_>) -> rusqlite::Result<()>,
    ) -> Result<u64, Error> {
        let mut statement = connection.prepare_cached(&self.sql)?;
        let mut rows = statement.query(params_from_iter(&self.params))?;
        let mut total = 0;
        while let Some(row) = rows.next()? {
            visit(total, row)?;
            total += 1;
        }
        Ok(total)
    }
}

fn year_label(row: &Row<'_>) -> rusqlite::Result<String> {
    Ok(row
        .get::<_, Option<i64>>(1)?
        .map_or_else(|| "No year".into(), |y| y.to_string()))
}

/// A row's section: its heading, and in a discography its shelf and the
/// shelf's code. Two shelves this side does not know share a heading and no
/// shelf, so a discography's sections part where the code changes.
fn section(
    row: &Row<'_>,
    sort: &SortKey,
    now_ms: i64,
) -> rusqlite::Result<(String, Option<Shelf>, Option<i64>)> {
    let label = match sort {
        SortKey::Discography => {
            let code = row.get(1)?;
            let shelf = discography::from_rank(code);
            let label = shelf.as_ref().map_or(UNKNOWN_SHELF, Shelf::label);
            return Ok((label.to_owned(), shelf, Some(code)));
        }
        SortKey::Year => year_label(row)?,
        SortKey::Added => row
            .get::<_, Option<i64>>(1)?
            .map_or_else(|| "Earlier".into(), |at| period(at, now_ms)),
        _ => fold::letter(row.get_ref(1)?.as_str_or_null()?.unwrap_or_default()).to_string(),
    };
    Ok((label, None, None))
}

/// The heading of a shelf this side does not know, as [`Shelf::label`] gives
/// an unrecognized one.
const UNKNOWN_SHELF: &str = "Other records";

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
    let total = if window.is_some() && !sections_needed {
        let total = ordered.count(connection)?;
        let start = total.min(offset as u64);
        let take = (total - start).min(limit as u64);
        if take > 0 {
            let sql = format!("{} LIMIT ? OFFSET ?", ordered.sql);
            let bounds = [Value::from(take as i64), Value::from(start as i64)];
            let params = ordered.params.iter().chain(&bounds);
            ids = connection
                .prepare_cached(&sql)?
                .query_map(params_from_iter(params), |row| row.get(0))?
                .collect::<Result<_, _>>()?;
        }
        total
    } else {
        let mut last_code = None;
        ordered.visit(connection, |index, row| {
            if sections_needed {
                let (label, shelf, code) = section(row, &plan.sort, now_ms)?;
                if sections.last().is_none_or(|last| last.label != label) || code != last_code {
                    if let Some(code) = code.filter(|_| shelf.is_none()) {
                        tracing::warn!(
                            code,
                            "a discography holds a shelf this server does not know"
                        );
                    }
                    last_code = code;
                    sections.push(Section {
                        label,
                        shelf,
                        index,
                    });
                }
            }
            if index >= offset as u64 && ids.len() < limit {
                ids.push(row.get(0)?);
            }
            Ok(())
        })?
    };
    let mut counts = ordered.counts;
    if plan.kind == ListKind::Albums
        && counts.is_none()
        && !ids.is_empty()
        && (plan.sort == SortKey::Plays
            || plan
                .narrow
                .iter()
                .any(|p| matches!(p, Predicate::Plays { .. })))
    {
        let mut stmt = connection.prepare_cached(
            "SELECT tile_key,plays FROM release WHERE listed=1 AND tile_key IN
             (SELECT value FROM json_each(?1))",
        )?;
        counts = Some(
            stmt.query_map([serde_json::to_string(&ids)?], |r| {
                Ok((r.get("tile_key")?, r.get::<_, i64>("plays")? as u64))
            })?
            .collect::<Result<_, _>>()?,
        );
    }
    Ok(Resolved {
        catalog_revision,
        library_revision,
        total,
        offset: total.min(offset as u64),
        ids,
        sections,
        counts,
        shown: ordered.shown,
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
    kind: &ListKind,
    id: Id,
    album_group: Option<bool>,
) -> Result<Option<i64>, Error> {
    match (kind, album_group) {
        (ListKind::Artists, _) => super::canonical_id(connection, "artist", id),
        (ListKind::Albums, Some(false)) => {
            Ok(super::canonical_id(connection, "release", id)?.map(|r| -r))
        }
        (ListKind::Albums, _) => super::canonical_id(connection, "release_group", id),
        (ListKind::Tracks, _) => super::canonical_id(connection, "track", id),
        (ListKind::Unrecognized(_), _) => Ok(None),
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
    enum Target {
        Key(i64),
        Prefix(String),
    }
    let target = match target {
        LocateTarget::Key { id, album_group } => {
            key_of(connection, &plan.kind, id, album_group)?.map(Target::Key)
        }
        LocateTarget::Prefix(p) if !p.trim().is_empty() => match plan.sort {
            SortKey::Year => Some(Target::Prefix(p.trim().to_ascii_lowercase())),
            SortKey::Added | SortKey::Discography | SortKey::Plays => None,
            _ => Some(Target::Prefix(fold::filed_text(&p, None))),
        },
        LocateTarget::Prefix(_) => None,
    };
    let mut located = super::Located {
        index: None,
        total: 0,
        catalog_revision,
        library_revision,
    };
    let Some(target) = target else {
        located.total = ordered.count(connection)?;
        return Ok(located);
    };
    located.total = ordered.visit(connection, |position, row| {
        if located.index.is_none() {
            let matches = match &target {
                Target::Key(key) => *key == row.get::<_, i64>(0)?,
                Target::Prefix(prefix) if plan.sort == SortKey::Year => {
                    year_label(row)?.to_ascii_lowercase().starts_with(prefix)
                }
                Target::Prefix(prefix) => row
                    .get_ref(1)?
                    .as_str_or_null()?
                    .is_some_and(|filed| filed >= prefix.as_str()),
            };
            if matches {
                located.index = Some(position);
            }
        }
        Ok(())
    })?;
    Ok(located)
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
               (id, library_uuid, hub_epoch, rev, derived_schema_version, normalizer_version,
                created_at_ms, catalog_revision, projected_catalog_revision)
             VALUES (1, X'11111111111111111111111111111111', 1, 1, 1, 1, 1000, 1, 1);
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
        let unfiltered =
            Plan::from_parts(ListKind::Albums, None, None, Some(SortKey::Year)).unwrap();
        let filtered =
            Plan::from_parts(ListKind::Albums, None, Some(&by_kind), Some(SortKey::Year)).unwrap();

        for q in ["n", "N", "no", "no year", "No year"] {
            assert_eq!(
                locate(&conn, &unfiltered, 2000, LocateTarget::Prefix(q.into()))
                    .unwrap()
                    .index,
                Some(1),
                "unfiltered query {q:?}"
            );
            assert_eq!(
                locate(&conn, &filtered, 2000, LocateTarget::Prefix(q.into()))
                    .unwrap()
                    .index,
                Some(1),
                "filtered query {q:?}"
            );
        }
    }
}
