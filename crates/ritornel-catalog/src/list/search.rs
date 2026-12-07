//! `library.search`: the few artists, records and songs whose names match
//! what was typed, ranked as a person would want them under the search
//! field. See `ritornel_contract::SearchResults` for the rule.
//!
//! Every kind is matched by its own name only: an artist's records are one
//! click from the artist, and a record that matched by its artist would
//! crowd out one that matched by its title.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use ritornel_contract::{Id, ListKind, SearchResults, SongFound};
use rusqlite::Connection;

use super::{CHUNK, fold, for_each_in, placeholders, rows};
use crate::{Catalog, Error};

/// What was typed, read for matching.
struct Typed {
    /// Its words, folded, one space apart: "ac dc".
    spaced: String,
    /// The same after a space, to find it at the start of a later word.
    later: String,
    /// The same with no spaces, so that "acdc" finds "AC/DC".
    squashed: String,
    /// Folded as it is, for a name with no letter or digit, such as "!!!".
    bare: String,
}

/// How well a name matches: lower is better.
type Tier = u8;
const IS: Tier = 0;
const STARTS: Tier = 1;
const WORD: Tier = 2;

impl Typed {
    fn of(text: &str) -> Self {
        let spaced = fold::spaced(text);
        Self {
            later: format!(" {spaced}"),
            squashed: spaced.replace(' ', ""),
            spaced,
            bare: fold::needle(text),
        }
    }

    fn is_empty(&self) -> bool {
        self.bare.is_empty()
    }

    /// How well `name` matches: it is what was typed, it starts with it, or
    /// it has a word that starts with it. `None` when it does none of these.
    fn tier(&self, name: &str) -> Option<Tier> {
        let whole = |rest: &str| if rest.is_empty() { IS } else { STARTS };
        if name.is_ascii() && !self.spaced.is_empty() {
            return self.ascii_tier(name.as_bytes());
        }
        if self.spaced.is_empty() {
            return fold::needle(name)
                .strip_prefix(self.bare.as_str())
                .map(whole);
        }
        let spaced = fold::spaced(name);
        if let Some(rest) = spaced.strip_prefix(self.spaced.as_str()) {
            return Some(whole(rest));
        }
        // Squashed only when the first letters agree: this runs over every
        // title in the library.
        if spaced.as_bytes().first() == self.squashed.as_bytes().first() {
            let squashed = spaced.replace(' ', "");
            if let Some(rest) = squashed.strip_prefix(self.squashed.as_str()) {
                return Some(whole(rest));
            }
        }
        spaced.contains(self.later.as_str()).then_some(WORD)
    }

    /// [`Typed::tier`] for a name in ASCII, which most are, without making
    /// a string: it runs over every title in the library.
    fn ascii_tier(&self, name: &[u8]) -> Option<Tier> {
        let words = || {
            name.split(|byte| !byte.is_ascii_alphanumeric())
                .filter(|word| !word.is_empty())
        };
        let whole = |rest: bool| if rest { STARTS } else { IS };
        let spaced = self.spaced.as_bytes();
        if let Some(rest) = after(spaced_bytes(words()), spaced) {
            return Some(whole(rest));
        }
        let squashed = words().flat_map(|word| word.iter().map(u8::to_ascii_lowercase));
        if let Some(rest) = after(squashed, self.squashed.as_bytes()) {
            return Some(whole(rest));
        }
        (1..words().count())
            .any(|skip| after(spaced_bytes(words().skip(skip)), spaced).is_some())
            .then_some(WORD)
    }
}

/// Words lower-cased, one space between.
fn spaced_bytes<'a>(words: impl Iterator<Item = &'a [u8]>) -> impl Iterator<Item = u8> {
    words.enumerate().flat_map(|(at, word)| {
        (at > 0)
            .then_some(b' ')
            .into_iter()
            .chain(word.iter().map(u8::to_ascii_lowercase))
    })
}

/// Whether `bytes` start with `prefix`: `None` if not, or whether more
/// follows.
fn after(mut bytes: impl Iterator<Item = u8>, prefix: &[u8]) -> Option<bool> {
    for expected in prefix {
        if bytes.next()? != *expected {
            return None;
        }
    }
    Some(bytes.next().is_some())
}

/// One match, before it is ranked.
struct Found {
    key: i64,
    tier: Tier,
    /// What it is filed under, for the order within a tier.
    filed: String,
    plays: u64,
}

/// The matches in the tiers that fill `limit`: the best tier, and the next
/// while there are fewer than `limit`. Only these are worth counting plays
/// for.
fn needed(mut found: Vec<Found>, limit: usize) -> Vec<Found> {
    found.sort_by_key(|each| each.tier);
    if let Some(last) = found.get(limit.saturating_sub(1)) {
        let tier = last.tier;
        let cut = found.partition_point(|each| each.tier <= tier);
        found.truncate(cut);
    }
    found
}

/// The keys of a kind's best matches, best first, and how well the best
/// of them matched.
struct Ranked {
    keys: Vec<i64>,
    best: Option<Tier>,
}

/// Best first: by tier, the most played, then as the walls file them.
fn rank(mut found: Vec<Found>, limit: usize) -> Ranked {
    found.sort_by(|a, b| {
        a.tier
            .cmp(&b.tier)
            .then(b.plays.cmp(&a.plays))
            .then_with(|| by_name(&a.filed, &b.filed))
            .then(a.key.cmp(&b.key))
    });
    Ranked {
        best: found.first().map(|each| each.tier),
        keys: found.into_iter().take(limit).map(|each| each.key).collect(),
    }
}

fn by_name(a: &str, b: &str) -> Ordering {
    fold::rank(a).cmp(&fold::rank(b)).then_with(|| a.cmp(b))
}

/// The listener's plays that count, by recording.
fn plays_of(connection: &Connection, recordings: &[i64]) -> Result<HashMap<i64, u64>, Error> {
    let mut plays = HashMap::new();
    let listener: Option<i64> =
        connection.query_row("SELECT min(id) FROM listener", [], |row| row.get(0))?;
    let Some(listener) = listener else {
        return Ok(plays);
    };
    let mut each = |row: &rusqlite::Row<'_>| -> Result<(), rusqlite::Error> {
        let count: i64 = row.get(1)?;
        plays.insert(row.get(0)?, u64::try_from(count).unwrap_or(0));
        Ok(())
    };
    let counted = "SELECT recording_id, plays FROM listener_recording_state
                   WHERE listener_id = ?1 AND plays > 0";
    if recordings.len() > 4 * CHUNK {
        // Most of the history: one pass over its index.
        let mut statement = connection.prepare(counted)?;
        let mut rows = statement.query([listener])?;
        while let Some(row) = rows.next()? {
            each(row)?;
        }
        return Ok(plays);
    }
    for chunk in recordings.chunks(CHUNK) {
        let sql = format!(
            "{counted} AND recording_id IN ({})",
            placeholders(chunk.len())
        );
        let mut statement = connection.prepare(&sql)?;
        let parameters = std::iter::once(listener).chain(chunk.iter().copied());
        let mut rows = statement.query(rusqlite::params_from_iter(parameters))?;
        while let Some(row) = rows.next()? {
            each(row)?;
        }
    }
    Ok(plays)
}

/// Adds to each match the plays of the recordings `pairs` gives it, as
/// (match key, recording).
fn add_plays(
    connection: &Connection,
    found: &mut [Found],
    mut pairs: Vec<(i64, i64)>,
) -> Result<(), Error> {
    pairs.sort_unstable();
    pairs.dedup();
    let mut recordings: Vec<i64> = pairs.iter().map(|(_, recording)| *recording).collect();
    recordings.sort_unstable();
    recordings.dedup();
    let plays = plays_of(connection, &recordings)?;
    let mut sums: HashMap<i64, u64> = HashMap::new();
    for (key, recording) in &pairs {
        *sums.entry(*key).or_default() += plays.get(recording).copied().unwrap_or(0);
    }
    for each in found {
        each.plays = sums.get(&each.key).copied().unwrap_or(0);
    }
    Ok(())
}

fn artists(connection: &Connection, typed: &Typed, limit: usize) -> Result<Ranked, Error> {
    let mut statement = connection.prepare(
        "SELECT a.id, a.display_name, a.display_sort_name
         FROM artist a
         WHERE a.listed = 1",
    )?;
    let mut found = Vec::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let name: Option<String> = row.get(1)?;
        let sort_name: Option<String> = row.get(2)?;
        let name = name.unwrap_or_default();
        let filed = fold::sort_text(&name, sort_name.as_deref());
        // "beatles" is The Beatles exactly, and "marchetti" starts the name
        // Ilse Marchetti is filed under.
        let tier = [
            typed.tier(&name),
            typed.tier(&fold::sort_text(&name, None)),
            typed.tier(&filed),
        ]
        .into_iter()
        .flatten()
        .min();
        if let Some(tier) = tier {
            found.push(Found {
                key: row.get(0)?,
                tier,
                filed,
                plays: 0,
            });
        }
    }
    let mut found = needed(found, limit);
    let keys: Vec<i64> = found.iter().map(|each| each.key).collect();
    let mut pairs = Vec::new();
    for_each_in(
        connection,
        // In this order, by `release_display_artist_credit` and
        // `track_release`: left to itself SQLite reads every song.
        "SELECT coalesce(sa.successor_id, acn.artist_id),
                coalesce(srec.successor_id, ta.recording_id)
         FROM artist_credit_name acn
         LEFT JOIN entity_successor sa ON sa.entity_id = acn.artist_id
         CROSS JOIN release r ON r.display_artist_credit_id = acn.artist_credit_id
         CROSS JOIN track ta ON ta.release_id = r.id
         LEFT JOIN entity_successor srec ON srec.entity_id = ta.recording_id
         WHERE coalesce(sa.successor_id, acn.artist_id) IN ({})
           AND r.tile_key IS NOT NULL
           AND ta.filed_title IS NOT NULL",
        &keys,
        |row| {
            pairs.push((row.get(0)?, row.get(1)?));
            Ok(())
        },
    )?;
    add_plays(connection, &mut found, pairs)?;
    Ok(rank(found, limit))
}

fn albums(connection: &Connection, typed: &Typed, limit: usize) -> Result<Ranked, Error> {
    let mut statement = connection.prepare(
        "SELECT r.tile_key, r.display_title, r.plays
         FROM release r
         WHERE r.listed = 1",
    )?;
    let mut found = Vec::new();
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let title = text(row.get_ref(1)?);
        if let Some(tier) = typed.tier(title) {
            let plays: i64 = row.get(2)?;
            found.push(Found {
                key: row.get(0)?,
                tier,
                filed: fold::sort_text(title, None),
                plays: u64::try_from(plays).unwrap_or(0),
            });
        }
    }
    Ok(rank(needed(found, limit), limit))
}

/// A song kept for its recording.
struct Kept {
    tier: Tier,
    loose: bool,
    key: i64,
    title: String,
}

/// A column's text where it is read, without copying it. Empty for a null.
fn text(value: rusqlite::types::ValueRef<'_>) -> &str {
    match value {
        rusqlite::types::ValueRef::Text(bytes) => std::str::from_utf8(bytes).unwrap_or_default(),
        _ => "",
    }
}

const SQL_SONG_SHORT_FTS_SCAN: &str = "SELECT rowid, title FROM search_text";

const SQL_SONG_PREFIX_RANGE: &str = "SELECT t.id, t.display_title FROM track t
     WHERE t.listed IN (0, 1) AND t.filed_title >= ?1 AND t.filed_title < ?2";

const SQL_SONG_FTS_MATCH: &str = "SELECT t.id, t.display_title
     FROM search_text st
     JOIN track t ON t.id = st.rowid
     WHERE st.title MATCH ?1 AND t.filed_title IS NOT NULL";

enum SongCandidateQuery {
    ShortFts,
    Prefix(String, String),
    Fts(String),
}

fn prefix_range_for(word: &str) -> (String, String) {
    let base = if word.starts_with(|c: char| c.is_ascii_lowercase()) {
        word.to_owned()
    } else {
        format!("~{word}")
    };
    let mut chars: Vec<char> = base.chars().collect();
    let mut upper = base.clone();
    while let Some(last) = chars.pop() {
        if let Some(next) = char::from_u32(last as u32 + 1) {
            chars.push(next);
            upper = chars.into_iter().collect();
            break;
        }
    }
    if upper == base {
        upper.push(char::MAX);
    }
    (base, upper)
}

fn song_candidate_queries(typed: &Typed) -> Vec<SongCandidateQuery> {
    if typed.spaced.is_empty() {
        return vec![SongCandidateQuery::ShortFts];
    }
    let words: Vec<&str> = typed.spaced.split(' ').filter(|w| !w.is_empty()).collect();
    let fts_terms: Vec<String> = words
        .iter()
        .filter(|w| w.chars().count() >= 3)
        .map(|w| format!("\"{}\"", w.replace('"', "\"\"")))
        .collect();
    let mut out = Vec::new();
    if typed.spaced.chars().count() < 3 || fts_terms.is_empty() {
        let mut prefixes = vec![];
        if typed.spaced.chars().count() >= 3
            && let Some(&first) = words.first()
        {
            if first.chars().count() >= 2 {
                prefixes.push(first.to_owned());
            } else {
                prefixes.extend([format!("{first} "), typed.squashed.clone()]);
            }
        } else {
            prefixes.push(typed.squashed.clone());
        }
        out.extend(prefixes.into_iter().map(|p| {
            let (lo, hi) = prefix_range_for(&p);
            SongCandidateQuery::Prefix(lo, hi)
        }));
        // Multi-word all-short queries like "AC/DC" ("ac dc") and "An Ox"
        // cannot use trigram FTS, so include `ShortFts` alongside prefix
        // probes for word-tier and punctuation-split matches.
        out.push(SongCandidateQuery::ShortFts);
    } else {
        out.push(SongCandidateQuery::Fts(fts_terms.join(" OR ")));
        // Squashed titles like "A.B.C.", "Don't Stop", or "The Wall" (filed
        // under "wall") may miss word-0 FTS; probe `track_title` 1-char leads.
        let mut leads: Vec<char> = typed.squashed.chars().next().into_iter().collect();
        let first_word = words.first().copied().unwrap_or("");
        for rest in ["the ", "an ", "a "]
            .into_iter()
            .filter_map(|p| typed.spaced.strip_prefix(p))
            .chain(
                ["the", "an", "a"]
                    .into_iter()
                    .filter_map(|p| first_word.strip_prefix(p)),
            )
            .chain(
                ["the", "an", "a"]
                    .into_iter()
                    .filter_map(|p| typed.squashed.strip_prefix(p)),
            )
        {
            if let Some(ch) = rest.trim_start().chars().next()
                && !leads.contains(&ch)
            {
                leads.push(ch);
            }
        }
        out.extend(leads.into_iter().map(|ch| {
            let (lo, hi) = prefix_range_for(&ch.to_string());
            SongCandidateQuery::Prefix(lo, hi)
        }));
    }
    out
}

/// Production `library.search` SQL statements executed for `text`.
#[cfg(feature = "test-helpers")]
pub fn song_search_sql_for(text: &str) -> Vec<&'static str> {
    song_candidate_queries(&Typed::of(text))
        .into_iter()
        .map(|q| match q {
            SongCandidateQuery::ShortFts => SQL_SONG_SHORT_FTS_SCAN,
            SongCandidateQuery::Prefix(..) => SQL_SONG_PREFIX_RANGE,
            SongCandidateQuery::Fts(..) => SQL_SONG_FTS_MATCH,
        })
        .collect()
}

fn resolve_song_tiers(
    connection: &Connection,
    candidates: &mut [(i64, Tier, String)],
    kept_map: &mut HashMap<i64, Kept>,
    limit: usize,
) -> Result<(), Error> {
    candidates.sort_by_key(|(_, tier, _)| *tier);
    let mut rest = &*candidates;
    while let Some((_, tier, _)) = rest.first() {
        let end = rest.partition_point(|(_, each, _)| each == tier);
        let (these, after) = rest.split_at(end);
        rest = after;
        let keys: Vec<_> = these.iter().map(|(key, _, _)| *key).collect();
        let live = live_songs(connection, &keys)?;
        for (key, tier, title) in these {
            let Some(&(recording, loose)) = live.get(key) else {
                continue;
            };
            let better = kept_map
                .get(&recording)
                .is_none_or(|kept| (*tier, loose, *key) < (kept.tier, kept.loose, kept.key));
            if better {
                let kept = Kept {
                    tier: *tier,
                    loose,
                    key: *key,
                    title: title.clone(),
                };
                kept_map.insert(recording, kept);
            }
        }
        if kept_map.len() >= limit {
            break;
        }
    }
    Ok(())
}

fn collect_song_candidates(
    connection: &Connection,
    query: &SongCandidateQuery,
    typed: &Typed,
    seen: &mut HashSet<i64>,
    titled: &mut Vec<(i64, Tier, String)>,
) -> Result<(), Error> {
    let mut stmt = match query {
        SongCandidateQuery::ShortFts => connection.prepare_cached(SQL_SONG_SHORT_FTS_SCAN)?,
        SongCandidateQuery::Prefix(..) => connection.prepare_cached(SQL_SONG_PREFIX_RANGE)?,
        SongCandidateQuery::Fts(..) => connection.prepare_cached(SQL_SONG_FTS_MATCH)?,
    };
    let mut rows = match query {
        SongCandidateQuery::ShortFts => stmt.query([])?,
        SongCandidateQuery::Prefix(lo, hi) => stmt.query((lo, hi))?,
        SongCandidateQuery::Fts(expr) => stmt.query([expr])?,
    };
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(0)?;
        if seen.insert(id)
            && let title = text(row.get_ref(1)?)
            && let Some(tier) = typed.tier(title)
        {
            titled.push((id, tier, title.to_owned()));
        }
    }
    Ok(())
}

fn songs(connection: &Connection, typed: &Typed, limit: usize) -> Result<Ranked, Error> {
    // Narrow candidates via `track_title` range / `search_text` FTS5 index,
    // then rank with Rust tiers without scanning `track`.
    let mut seen: HashSet<i64> = HashSet::new();
    let mut titled = Vec::new();
    let mut by_recording: HashMap<i64, Kept> = HashMap::new();
    for query in &song_candidate_queries(typed) {
        collect_song_candidates(connection, query, typed, &mut seen, &mut titled)?;
    }
    resolve_song_tiers(connection, &mut titled, &mut by_recording, limit)?;

    // A tier at a time, until there are enough: the live appearances, by
    // their recording. A song on several records is listed once: on a
    // record rather than loose, and then the first that came into the
    // library.
    let mut found: Vec<Found> = by_recording
        .values()
        .map(|k| Found {
            key: k.key,
            tier: k.tier,
            filed: fold::sort_text(&k.title, None),
            plays: 0,
        })
        .collect();
    let pairs: Vec<(i64, i64)> = by_recording.iter().map(|(&r, k)| (k.key, r)).collect();
    add_plays(connection, &mut found, pairs)?;
    Ok(rank(found, limit))
}

/// The live appearances among these, with their recording and whether
/// each is loose, on no record.
fn live_songs(connection: &Connection, keys: &[i64]) -> Result<HashMap<i64, (i64, bool)>, Error> {
    let mut live: HashMap<i64, (i64, bool)> = HashMap::with_capacity(keys.len());
    let mut each = |row: &rusqlite::Row<'_>| -> Result<(), rusqlite::Error> {
        live.insert(row.get(0)?, (row.get(1)?, row.get(2)?));
        Ok(())
    };
    let columns = "SELECT ta.id, coalesce(sr.successor_id, ta.recording_id), ta.release_id IS NULL
         FROM track ta
         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
         WHERE ta.filed_title IS NOT NULL";
    for_each_in(
        connection,
        &format!("{columns} AND ta.id IN ({{}})"),
        keys,
        &mut each,
    )?;
    Ok(live)
}

impl Catalog {
    /// The best `limit` artists, records and songs of each kind whose names
    /// match `text`, read in one transaction.
    pub fn search(&self, text: &str, limit: usize) -> Result<SearchResults, Error> {
        let typed = Typed::of(text);
        self.read_snapshot(move |connection| search(connection, &typed, limit))
    }

    /// Runs [`Catalog::search`] directly against any `library.db` or `catalog.db`
    /// replica connection.
    pub fn search_connection(
        connection: &Connection,
        text: &str,
        limit: usize,
    ) -> Result<SearchResults, Error> {
        let typed = Typed::of(text);
        if connection.is_autocommit() {
            let tx = rusqlite::Transaction::new_unchecked(
                connection,
                rusqlite::TransactionBehavior::Deferred,
            )?;
            return search(&tx, &typed, limit);
        }
        search(connection, &typed, limit)
    }
}

fn search(connection: &Connection, typed: &Typed, limit: usize) -> Result<SearchResults, Error> {
    let (library_revision, catalog_revision) = ritornel_store::list_catalog_revisions(connection)?;
    let mut results = SearchResults {
        artists: Vec::new(),
        albums: Vec::new(),
        songs: Vec::new(),
        top: None,
        library_revision,
        catalog_revision,
    };
    if typed.is_empty() || limit == 0 {
        return Ok(results);
    }
    let artists = artists(connection, typed, limit)?;
    let albums = albums(connection, typed, limit)?;
    let songs = songs(connection, typed, limit)?;
    // The kind with the best match, artists first among equals.
    results.top = [
        (artists.best, ListKind::Artists),
        (albums.best, ListKind::Albums),
        (songs.best, ListKind::Songs),
    ]
    .into_iter()
    .filter_map(|(best, kind)| Some((best?, kind)))
    .min_by_key(|(best, _)| *best)
    .map(|(_, kind)| kind);
    results.artists = rows::artists(connection, &artists.keys)?
        .into_iter()
        .flatten()
        .collect();
    results.albums = rows::albums(connection, &albums.keys)?
        .into_iter()
        .flatten()
        .collect();
    let mut covers: HashMap<i64, Id> = HashMap::new();
    for_each_in(
        connection,
        "SELECT ta.id, p.public_uuid FROM track ta
         JOIN release r ON r.id = ta.release_id
         JOIN image p ON p.id = r.display_image_id
         WHERE ta.id IN ({})",
        &songs.keys,
        |row| {
            covers.insert(row.get(0)?, Id::from_bytes(row.get(1)?));
            Ok(())
        },
    )?;
    for (key, maybe_song) in songs.keys.iter().zip(rows::songs(connection, &songs.keys)?) {
        let Some(song) = maybe_song else { continue };
        results.songs.push(SongFound {
            song,
            image_id: covers.get(key).copied().map(Into::into),
        });
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_is_what_was_typed_starts_with_it_or_has_a_word_that_does() {
        let typed = Typed::of("Pine");
        assert_eq!(typed.tier("Pine"), Some(IS));
        assert_eq!(typed.tier("Pinegrove"), Some(STARTS));
        assert_eq!(typed.tier("The Pines"), Some(WORD));
        assert_eq!(typed.tier("Happiness"), None);
        // Case, accents and the punctuation between words do not count.
        assert_eq!(Typed::of("boa").tier("Bôa"), Some(IS));
        assert_eq!(
            Typed::of("soren dun").tier("Søren Dunmore Ensemble"),
            Some(STARTS)
        );
        assert_eq!(Typed::of("acdc").tier("AC/DC"), Some(IS));
        assert_eq!(Typed::of("ac/dc").tier("AC/DC"), Some(IS));
        assert_eq!(
            Typed::of("dark side").tier("The Dark Side of the Moon"),
            Some(WORD)
        );
        // A name of no letter or digit is found as it is written.
        assert_eq!(Typed::of("!!!").tier("!!!"), Some(IS));
        assert!(Typed::of("  ").is_empty());
    }

    #[test]
    fn the_same_play_counts_once_for_each_result_that_includes_its_recording() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE listener(id); INSERT INTO listener VALUES(1);
            CREATE TABLE listener_recording_state(listener_id, recording_id, plays);
            INSERT INTO listener_recording_state VALUES(1, 7, 1);",
        )
        .unwrap();
        let mut matches: Vec<_> = [1, 2]
            .map(|key| Found {
                key,
                tier: IS,
                filed: String::new(),
                plays: 0,
            })
            .into();
        add_plays(&db, &mut matches, vec![(1, 7), (1, 7), (2, 7)]).unwrap();
        assert_eq!([matches[0].plays, matches[1].plays], [1, 1]);
    }

    #[test]
    fn only_the_tiers_that_fill_the_limit_are_kept() {
        let found = |tiers: &[Tier]| -> Vec<Found> {
            tiers
                .iter()
                .enumerate()
                .map(|(key, tier)| Found {
                    key: i64::try_from(key).unwrap(),
                    tier: *tier,
                    filed: String::new(),
                    plays: 0,
                })
                .collect()
        };
        let tiers = |kept: Vec<Found>| kept.iter().map(|each| each.tier).collect::<Vec<_>>();
        assert_eq!(tiers(needed(found(&[2, 1, 2, 0]), 2)), [0, 1]);
        assert_eq!(tiers(needed(found(&[2, 1, 2, 0]), 3)), [0, 1, 2, 2]);
        assert_eq!(tiers(needed(found(&[1, 1, 1]), 2)), [1, 1, 1]);
        assert_eq!(tiers(needed(found(&[2]), 5)), [2]);
    }

    #[test]
    fn rows_songs_preserves_index_alignment_across_missing_keys() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE listener (id INTEGER PRIMARY KEY);
             INSERT INTO listener VALUES (1);
             CREATE TABLE entity_successor (entity_id INTEGER PRIMARY KEY, successor_id INTEGER);
             CREATE TABLE artist_credit (id INTEGER PRIMARY KEY, display_text TEXT NOT NULL);
             CREATE TABLE artist_credit_name (
                 artist_credit_id INTEGER, artist_id INTEGER, position INTEGER
             );
             CREATE TABLE artist (id INTEGER PRIMARY KEY, public_uuid BLOB NOT NULL);
             CREATE TABLE recording (id INTEGER PRIMARY KEY, public_uuid BLOB NOT NULL);
             INSERT INTO recording VALUES (10, zeroblob(16));
             CREATE TABLE image (id INTEGER PRIMARY KEY, public_uuid BLOB NOT NULL);
             INSERT INTO image VALUES (50, X'22222222222222222222222222222222');
             CREATE TABLE release (
                 id INTEGER PRIMARY KEY, public_uuid BLOB NOT NULL,
                 display_title TEXT, display_year INTEGER, display_image_id INTEGER
             );
             INSERT INTO release VALUES (20, zeroblob(16), 'Night', 1999, 50);
             CREATE TABLE track (
                 id INTEGER PRIMARY KEY, public_uuid BLOB NOT NULL, recording_id INTEGER,
                 release_id INTEGER, display_title TEXT, filed_title TEXT,
                 display_artist_credit_id INTEGER, display_disc_number INTEGER,
                 display_track_number INTEGER, display_duration_ms INTEGER,
                 display_added_at_ms INTEGER
             );
             INSERT INTO track VALUES (
                 2, X'11111111111111111111111111111111', 10, 20, 'Alive', 'alive',
                 NULL, 1, 1, 1000, 1000
             );
             CREATE TABLE source (
                 id INTEGER PRIMARY KEY, root_id INTEGER, server_id INTEGER, kind TEXT
             );
             CREATE TABLE server (id INTEGER PRIMARY KEY, public_uuid BLOB);
             CREATE TABLE audio_asset (
                 id INTEGER PRIMARY KEY, codec TEXT, lossless INTEGER,
                 bit_depth INTEGER, sample_rate_hz INTEGER, bitrate_kbps INTEGER
             );
             CREATE TABLE source_item (
                 id INTEGER PRIMARY KEY, source_instance_id INTEGER, item_kind TEXT,
                 current_revision_id INTEGER, retired_at_ms INTEGER, missing_since_ms INTEGER
             );
             INSERT INTO source_item VALUES (1, 1, 'file', 1, NULL, NULL);
             CREATE TABLE source_item_revision (id INTEGER PRIMARY KEY, audio_asset_id INTEGER);
             CREATE TABLE placement (
                 source_item_id INTEGER, recording_id INTEGER, track_id INTEGER
             );
             INSERT INTO placement VALUES (1, 10, 2);
             CREATE TABLE listener_recording_state (
                 listener_id INTEGER, recording_id INTEGER, plays INTEGER,
                 last_played_at_ms INTEGER, rating INTEGER, loved INTEGER
             );",
        )
        .unwrap();
        // Key 1 is missing/retired; key 2 is live. `rows::songs` must align `None` at index 0
        // and `Some(track 2)` at index 1 so zipping with `songs.keys` keeps covers aligned.
        let keys = [1_i64, 2_i64];
        let songs = rows::songs(&db, &keys).unwrap();
        assert_eq!(songs.len(), 2);
        assert!(songs[0].is_none());
        let second = songs[1].as_ref().expect("live song at index 1");
        assert_eq!(Id::from(second.track_id), Id::from_bytes([0x11; 16]));
    }
}
