//! The listener's whole history as the History tab draws it: the plays of
//! each month, in layers by the year each artist was first heard ("History
//! tab and Lean back" in docs/internals/desktop.md).
//!
//! Each displayed month includes all counted, non-excluded plays dated
//! in that month. A bound play uses the track credit when available,
//! falling back to the recording. Unbound captures use the queued track
//! and unbound imports use their reported artist. Names ignore case.
//!
//! It reads every counted play once, so it is the heaviest read of
//! history: about a fifth of a second at 250,000 plays (`history_size.rs`).
//! The plays are counted here by day and by credit, as numbers, rather
//! than grouped by name in SQL, which sorted every play by its text and
//! took several times as long. The tab is opened by hand and the page
//! holds what it read, so no rollup is kept for it.

use std::collections::{BTreeMap, HashMap};

use ritornel_contract::{HistoryStream, StreamLayer, TrackId};
use rusqlite::{Connection, OptionalExtension};

use crate::{Error, Id, Today};

/// How many artists a layer names for each month.
const NAMED: usize = 3;

/// Every counted, dated play of the listener `?1`, with the credit of its
/// song when it is bound, and otherwise its first observation's kind and
/// record: the track a listen queued, or the artist an import named.
const PLAYS: &str = "
SELECT pe.local_date_ymd, coalesce(t.display_artist_credit_id, r.display_artist_credit_id),
       po.kind, po.record
FROM play_event pe
LEFT JOIN track t ON t.id = pe.track_id
LEFT JOIN recording r ON r.id = pe.recording_id
LEFT JOIN play_event_observation peo
  ON pe.recording_id IS NULL AND peo.play_event_id = pe.id AND peo.role = 'primary'
LEFT JOIN history_observation po ON po.id = peo.observation_id
WHERE pe.listener_id = ?1 AND pe.counts = 1 AND pe.excluded = 0 AND pe.local_date_ymd IS NOT NULL";

/// What an unbound play's first observation names it by.
#[derive(serde::Deserialize)]
struct Named {
    /// A listen's: the track it queued.
    #[serde(rename = "trackId")]
    track_id: Option<TrackId>,
    /// An import's: the artist it named.
    artist: Option<String>,
}

/// Who a play is credited to, before names are compared.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
enum Credit {
    Library(i64),
    Named(String),
    Nobody,
}

/// One layer as it is gathered: its plays in each month, and in each month
/// its artists with their plays.
type Layering = (Vec<u64>, Vec<Vec<(u64, usize)>>);

/// A month as a number that counts up by one a month.
fn month_of(date: i64) -> i64 {
    (date / 10_000) * 12 + (date / 100 % 100 - 1)
}

/// The plays of each day by each credit, counted from the scan.
fn by_day(connection: &Connection, listener: i64) -> Result<HashMap<(i64, Credit), u64>, Error> {
    let mut statement = connection.prepare(PLAYS)?;
    let mut queued = connection
        .prepare_cached("SELECT display_artist_credit_id FROM track WHERE public_uuid = ?1")?;
    let mut credits: HashMap<TrackId, Option<i64>> = HashMap::new();
    let mut rows = statement.query([listener])?;
    let mut counted: HashMap<(i64, Credit), u64> = HashMap::new();
    while let Some(row) = rows.next()? {
        let day: i64 = row.get(0)?;
        let named = match row.get::<_, Option<String>>(2)?.as_deref() {
            Some("capture" | "scrobble_import" | "stream_import") => {
                crate::history_store::record_of::<Named>(row, 3)?
            }
            _ => Named {
                track_id: None,
                artist: None,
            },
        };
        let library = match (row.get::<_, Option<i64>>(1)?, named.track_id) {
            (Some(credit), _) => Some(credit),
            (None, Some(track)) => match credits.get(&track) {
                Some(credit) => *credit,
                None => {
                    let credit = queued
                        .query_row([track.as_bytes()], |row| row.get(0))
                        .optional()?
                        .flatten();
                    *credits.entry(track).or_insert(credit)
                }
            },
            (None, None) => None,
        };
        let credit = match (library, named.artist) {
            (Some(credit), _) => Credit::Library(credit),
            (None, Some(name)) => Credit::Named(name),
            (None, None) => Credit::Nobody,
        };
        *counted.entry((day, credit)).or_default() += 1;
    }
    Ok(counted)
}

/// The name of each credit of the library that `credits` holds.
fn credit_names(
    connection: &Connection,
    credits: impl Iterator<Item = i64>,
) -> Result<HashMap<i64, String>, Error> {
    let mut statement =
        connection.prepare_cached("SELECT display_text FROM artist_credit WHERE id = ?1")?;
    let mut names = HashMap::new();
    for credit in credits {
        if names.contains_key(&credit) {
            continue;
        }
        let name: Option<String> = statement.query_row([credit], |row| row.get(0)).optional()?;
        names.insert(credit, name.unwrap_or_default());
    }
    Ok(names)
}

fn stream(connection: &Connection, listener: Id, today: Today) -> Result<HistoryStream, Error> {
    let revision: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    let library_revision = u64::try_from(revision).unwrap_or(0);
    let listener: Option<i64> = connection
        .query_row(
            "SELECT id FROM listener WHERE public_uuid = ?1",
            [listener.as_bytes()],
            |row| row.get(0),
        )
        .optional()?;
    let listener = listener.ok_or(Error::NotFound("no such listener"))?;
    let counted = by_day(connection, listener)?;
    let credits = credit_names(
        connection,
        counted.keys().filter_map(|(_, credit)| match credit {
            Credit::Library(credit) => Some(*credit),
            _ => None,
        }),
    )?;

    // Each artist by their name folded, spelled as they were first seen.
    let mut keys: HashMap<String, usize> = HashMap::new();
    let mut names: Vec<String> = Vec::new();
    let mut played: HashMap<(usize, i64), u64> = HashMap::new();
    let mut first: Vec<i64> = Vec::new();
    let mut days: Vec<_> = counted.into_iter().collect();
    // Keep the earliest day's spelling when a name changes case within
    // a month. The first occurrence also fixes the artist's first month.
    days.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    for ((day, credit), plays) in days {
        let month = month_of(day);
        let name = match credit {
            Credit::Library(credit) => credits.get(&credit).cloned().unwrap_or_default(),
            Credit::Named(name) => name,
            Credit::Nobody => String::new(),
        };
        let artist = *keys.entry(name.to_lowercase()).or_insert_with(|| {
            names.push(name);
            first.push(month);
            names.len() - 1
        });
        *played.entry((artist, month)).or_default() += plays;
    }
    let Some(&start) = first.first() else {
        return Ok(HistoryStream {
            from_month: None,
            months: 0,
            total: Vec::new(),
            layers: Vec::new(),
            artists: Vec::new(),
            days_left_out: 0,
            library_revision,
        });
    };
    let end = (i64::from(today.year) * 12 + i64::from(today.month) - 1).max(start);
    let months = usize::try_from(end - start + 1).unwrap_or(0);
    let at = |month: i64| {
        usize::try_from(month - start)
            .ok()
            .filter(|&at| at < months)
    };

    // The layers, by the year each artist was first heard, and in each
    // month the artists of a layer played most.
    let mut total = vec![0; months];
    let mut layers: BTreeMap<i64, Layering> = BTreeMap::new();
    for (&(artist, month), &plays) in &played {
        let (Some(at), Some(&found)) = (at(month), first.get(artist)) else {
            continue;
        };
        let (sums, most) = layers
            .entry(found.div_euclid(12))
            .or_insert_with(|| (vec![0; months], vec![Vec::new(); months]));
        if let (Some(sum), Some(month_total), Some(most)) =
            (sums.get_mut(at), total.get_mut(at), most.get_mut(at))
        {
            *sum += plays;
            *month_total += plays;
            most.push((plays, artist));
        }
    }
    // Only the artists a layer names are sent, each once.
    let mut sent: HashMap<usize, u32> = HashMap::new();
    let mut artists: Vec<String> = Vec::new();
    let layers = layers
        .into_iter()
        .map(|(year, (plays, most))| StreamLayer {
            year: i32::try_from(year).unwrap_or(0),
            plays,
            most: most
                .into_iter()
                .map(|mut month| {
                    month.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
                    month
                        .into_iter()
                        .take(NAMED)
                        .map(|(_, artist)| {
                            *sent.entry(artist).or_insert_with(|| {
                                artists.push(names.get(artist).cloned().unwrap_or_default());
                                u32::try_from(artists.len() - 1).unwrap_or(0)
                            })
                        })
                        .collect()
                })
                .collect(),
        })
        .collect();
    Ok(HistoryStream {
        from_month: Some(format!(
            "{:04}-{:02}",
            start.div_euclid(12),
            start.rem_euclid(12) + 1
        )),
        months: u32::try_from(months).unwrap_or(0),
        total,
        layers,
        artists,
        days_left_out: 0,
        library_revision,
    })
}

impl crate::History<'_> {
    /// `listener`'s whole history as the History tab draws it, up to the
    /// month of `today`.
    pub fn history_stream(&self, listener: Id, today: Today) -> Result<HistoryStream, Error> {
        self.read_snapshot(move |connection| stream(connection, listener, today))
    }
}
