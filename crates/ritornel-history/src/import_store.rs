//! Plays another service reported: the account they come from, the import
//! records and their cursor through the one ingest call, the text-only
//! items that name what each was of and their matching to the library, the
//! loved tracks, and the report on how much of it matched. See "Last.fm" in
//! docs/internals/history.md and "Scrobble matching" in
//! docs/internals/identity.md.
//!
//! A service's plays are observations of the account's own history
//! endpoint of kind `import`, each with what the service said of it as its
//! record and the reply it came in kept apart, packed. What a play was of is a `scrobble_subject`
//! source item of the account's source instance, one for each distinct
//! artist, album and title, which binds to a recording only on a confident
//! match ([`ritornel_domain::scrobble`]) and otherwise stays unbound. A love
//! is a `listener_rating` row naming such an item, with no album.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_domain::scrobble::{Appearance, Catalog, Recording, Scrobbled, Verdict};
use ritornel_domain::{ObservationKey, RecordingKey, TrackKey};
use ritornel_source::{Batch, Love, LovesStored, Stored};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};

use crate::history_store::{INGEST_METHOD, SHIFTED_READ, record_of, rederive_new};
use crate::history_streams::IN_FORCE;
use crate::library_store::Write;
use crate::{Client, Error, Id, WriteRequest};
use ritornel_store::HistorySnapshotToken;
use ritornel_store::history_record::{RECORD_VERSION, ScrobbleRecord, pack_raw};
use unicode_normalization::UnicodeNormalization;

/// The services an account can be at.
pub const SERVICES: &[&str] = &["lastfm"];

/// What a write that changes the loved tracks is called.
pub const LOVES_METHOD: &str = "history.loves";

/// What a write that binds scrobbled tracks after the library changed is
/// called.
pub const MATCH_METHOD: &str = "identity.matchScrobbles";

/// A subject item with its text: its row, artist, album and title.
type Subject = (i64, String, Option<String>, String);

/// What a subject is bound to: a recording, and an appearance where one is
/// known.
type Bound = (i64, Option<i64>);

/// What a track shows: its canonical recording's row and ID, its title,
/// artist and album.
type Shown = (
    i64,
    [u8; 16],
    Option<String>,
    Option<String>,
    Option<String>,
);

/// The item kind of what a scrobble names.
const SUBJECT: &str = "scrobble_subject";

/// The rows an account is made of.
#[derive(Debug, Clone, Copy)]
struct Rows {
    endpoint: i64,
    instance: i64,
    listener: i64,
}

fn rows_of(connection: &Connection, account: Id) -> Result<Rows, Error> {
    connection
        .query_row(
            "SELECT endpoint_id, source_id, listener_id FROM service_account
             WHERE public_uuid = ?1",
            [account.as_bytes()],
            |row| {
                Ok(Rows {
                    endpoint: row.get(0)?,
                    instance: row.get(1)?,
                    listener: row.get(2)?,
                })
            },
        )
        .optional()?
        .ok_or(Error::NotFound("no such service account"))
}

test_helper! {
    /// What a scrobbled track is keyed by among its account's items.
    fn provider_key(artist: &str, album: Option<&str>, title: &str) -> String {
        serde_json::to_string(&(artist, album, title)).unwrap_or_default()
    }
}

/// The text a subject's key holds.
fn subject_text(key: &str) -> Option<(String, Option<String>, String)> {
    serde_json::from_str(key).ok()
}

/// The subject item for this text, made if it is new. The second value says
/// whether it was made.
fn subject(
    write: &Write<'_>,
    instance: i64,
    artist: &str,
    album: Option<&str>,
    title: &str,
) -> Result<(i64, bool), Error> {
    let connection = write.connection();
    let key = provider_key(artist, album, title);
    let found: Option<i64> = connection
        .prepare_cached(
            "SELECT id FROM source_item WHERE source_id = ?1 AND item_kind = ?2
               AND provider_key = ?3 AND retired_at_ms IS NULL",
        )?
        .query_row((instance, SUBJECT, &key), |row| row.get(0))
        .optional()?;
    if let Some(found) = found {
        return Ok((found, false));
    }
    connection
        .prepare_cached(
            "INSERT INTO source_item
               (public_uuid, source_id, item_kind, provider_key, first_seen_at_ms, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        )?
        .execute((
            write.new_id()?.as_bytes(),
            instance,
            SUBJECT,
            &key,
            write.now_ms(),
            write.rev(),
        ))?;
    Ok((connection.last_insert_rowid(), true))
}

/// The library as the matcher reads it: every canonical recording a file
/// reaches, with what it and each of its appearances show.
fn catalog(connection: &Connection) -> Result<Catalog, Error> {
    Ok(Catalog::new(catalog_recordings(connection)?))
}

test_helper! {
    /// The recordings of `catalog`.
    fn catalog_recordings(connection: &Connection) -> Result<Vec<Recording>, Error> {
        let mut recordings: BTreeMap<RecordingKey, Recording> = BTreeMap::new();
        let mut statement = connection.prepare(
            "SELECT r.id, r.display_title, ac.display_text FROM recording r
             LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id
             WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Recording {
                recording: RecordingKey::from_raw(row.get(0)?),
                title: row.get(1)?,
                artist: row.get(2)?,
                appearances: Vec::new(),
            })
        })?;
        for recording in rows {
            let recording = recording?;
            recordings.insert(recording.recording, recording);
        }
        // Only what a file reaches: a song or a record whose files were all
        // retagged onto another keeps its rows, and a play is not bound to it.
        const REACHED_TA_SQL: &str = "EXISTS (
            SELECT 1 FROM placement asg
            JOIN source_item si ON si.id = asg.source_item_id
            WHERE asg.track_id = ta.id
              AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
        )";
        let mut statement = connection.prepare(&format!(
            "SELECT ta.id, ta.recording_id, coalesce(sr.successor_id, ta.recording_id),
                    ta.display_title, ac.display_text, rel.display_title
             FROM track ta
             LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
             LEFT JOIN artist_credit ac ON ac.id = ta.display_artist_credit_id
             LEFT JOIN release rel ON rel.id = ta.release_id
             WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)
               AND {REACHED_TA_SQL}"
        ))?;
        let rows = statement.query_map([], |row| {
            Ok((
                RecordingKey::from_raw(row.get::<_, i64>(2)?),
                Appearance {
                    appearance: TrackKey::from_raw(row.get(0)?),
                    recording: RecordingKey::from_raw(row.get(1)?),
                    title: row.get(3)?,
                    artist: row.get(4)?,
                    album: row.get(5)?,
                },
            ))
        })?;
        for row in rows {
            let (canonical, appearance) = row?;
            if let Some(recording) = recordings.get_mut(&canonical) {
                recording.appearances.push(appearance);
            }
        }
        Ok(recordings
            .into_values()
            .filter(|recording| !recording.appearances.is_empty())
            .collect())
    }
}

/// Where the catalog matcher would place a subject.
fn wanted(
    catalog: &Catalog,
    except: &HashSet<RecordingKey>,
    artist: &str,
    album: Option<&str>,
    title: &str,
) -> Option<Bound> {
    match catalog.judge_except(
        Scrobbled {
            artist,
            album,
            title,
        },
        except,
    ) {
        Verdict::Bind {
            recording,
            appearance,
            ..
        } => Some((recording.raw(), appearance.map(TrackKey::raw))),
        Verdict::Doubtful { .. } | Verdict::Absent => None,
    }
}

/// The recordings the owner said each item is not, as the canonical
/// recordings they end at, so that a merge cannot carry a binding past
/// one.
type Exclusions = HashMap<i64, HashSet<RecordingKey>>;

fn exclusions(connection: &Connection) -> Result<Exclusions, Error> {
    let mut succ_stmt = connection.prepare_cached(
        "SELECT entity_id, successor_id FROM entity_successor WHERE kind = 'recording'",
    )?;
    let succ: HashMap<i64, i64> = succ_stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    let mut found: Exclusions = HashMap::new();
    for rec in ritornel_store::active_exclusions(connection)? {
        let canonical = succ
            .get(&rec.recording_id)
            .copied()
            .unwrap_or(rec.recording_id);
        found
            .entry(rec.source_item_id)
            .or_default()
            .insert(RecordingKey::from_raw(canonical));
    }
    Ok(found)
}

/// Whether the binding in force, as the recording and appearance it ends at
/// through redirects, is what is wanted: both the recording its plays count
/// for and the appearance. A binding a merge carries there is kept, so that
/// undoing the merge gives it back. The matcher names a canonical
/// appearance, and that appearance's own recording.
fn holds(
    connection: &Connection,
    now: Option<Bound>,
    wanted: Option<Bound>,
) -> Result<bool, Error> {
    Ok(match (now, wanted) {
        (None, None) => true,
        (Some((recording, appearance)), Some((wanted_recording, wanted_track))) => {
            let canonical: i64 = connection
                .prepare_cached(
                    "SELECT coalesce(
                       (SELECT successor_id FROM entity_successor WHERE entity_id = ?1),
                       ?1
                     )",
                )?
                .query_row([wanted_recording], |row| row.get(0))?;
            recording == canonical && appearance == wanted_track
        }
        _ => false,
    })
}

struct BoundShift {
    old_recording: Option<i64>,
    new_recording: Option<i64>,
}

struct BoundChanges<T> {
    summary: T,
    items: Vec<i64>,
    recs: Vec<i64>,
}

/// Apply the matcher’s verdict unless the owner has pinned this subject.
/// Returns the old and new canonical recording IDs when the binding changed.
fn settle(
    write: &Write<'_>,
    item: i64,
    wanted: Option<Bound>,
) -> Result<Option<BoundShift>, Error> {
    let connection = write.connection();
    let current = connection
        .prepare_cached(
            "SELECT coalesce(r.successor_id, p.recording_id), coalesce(t.successor_id, p.track_id),
                p.by_user
         FROM placement p LEFT JOIN entity_successor r ON r.entity_id = p.recording_id
         LEFT JOIN entity_successor t ON t.entity_id = p.track_id WHERE p.source_item_id = ?1",
        )?
        .query_row([item], |row| {
            Ok(((row.get(0)?, row.get(1)?), row.get::<_, bool>(2)?))
        })
        .optional()?;
    let old_rec = current.map(|((rec, _), _)| rec);
    if current.is_some_and(|(_, pinned)| pinned) || holds(connection, current.map(|c| c.0), wanted)?
    {
        return Ok(None);
    }
    if let Some((recording, track)) = wanted {
        let (release_id, release_group_id): (Option<i64>, Option<i64>) = match track {
            Some(track_id) => connection
                .prepare_cached(
                    "SELECT t.release_id, r.release_group_id
                     FROM track t LEFT JOIN release r ON r.id = t.release_id
                     WHERE t.id = ?1",
                )?
                .query_row([track_id], |row| Ok((row.get(0)?, row.get(1)?)))?,
            None => (None, None),
        };
        connection
            .prepare_cached(
                "INSERT INTO placement
                   (source_item_id, recording_id, track_id, release_id, release_group_id,
                    method, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, 'scrobble_text', ?6)
                 ON CONFLICT(source_item_id) DO UPDATE SET recording_id = excluded.recording_id,
                   track_id = excluded.track_id, release_id = excluded.release_id,
                   release_group_id = excluded.release_group_id, method = excluded.method,
                   by_user = 0, needs_review = 0, across_albums = 0, rev = excluded.rev",
            )?
            .execute((
                item,
                recording,
                track,
                release_id,
                release_group_id,
                write.rev(),
            ))?;
    } else {
        connection
            .prepare_cached("DELETE FROM placement WHERE source_item_id = ?1")?
            .execute([item])?;
    }
    let new_rec: Option<i64> = connection
        .prepare_cached(
            "UPDATE source_item SET current_recording_id =
           coalesce((SELECT successor_id FROM entity_successor WHERE entity_id = ?2), ?2),
           rev = ?3 WHERE id = ?1 RETURNING current_recording_id",
        )?
        .query_row((item, wanted.map(|w| w.0), write.rev()), |row| row.get(0))?;
    crate::history_store::inputs_changed(write)?;
    Ok(Some(BoundShift {
        old_recording: old_rec,
        new_recording: new_rec,
    }))
}

/// Which tracks [`changes`] judges.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Scope {
    /// Every account's scrobbled tracks, and Spotify's tracks.
    Library,
    /// Spotify's tracks alone: what a run of streams applied or undone can
    /// move.
    Spotify,
    /// One account's scrobbled tracks, by its source instance: what its
    /// sync can move.
    Account(i64),
}

/// A track whose binding the matcher would change: its source instance,
/// its item with its text, and what the matcher says of it.
type Change = (i64, i64, Option<Bound>);

/// Every track in scope whose binding in force is not what the matcher
/// says, the owner's own bindings left out. A track of Spotify's that no
/// stream in force names is released, when the matcher bound it.
fn changes(connection: &Connection, scope: Scope) -> Result<Vec<Change>, Error> {
    // Spotify's tracks are judged but for one account's sync.
    let account_only = matches!(scope, Scope::Account(_));
    let mut judged = if account_only {
        Vec::new()
    } else {
        judged_tracks(connection)?
    };
    let instances: Vec<i64> = match scope {
        Scope::Library => connection
            .prepare("SELECT source_id FROM service_account ORDER BY id")?
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?,
        Scope::Spotify => Vec::new(),
        Scope::Account(instance) => vec![instance],
    };
    for instance in instances {
        judged.extend(
            judged_subjects(connection, instance)?
                .into_iter()
                .map(|(subject, now)| (instance, subject, now)),
        );
    }
    let mut found = Vec::new();
    let unnamed = if account_only {
        Vec::new()
    } else {
        unnamed_tracks(connection)?
    };
    for (instance, item, now) in unnamed {
        if now.is_some() {
            found.push((instance, item, None));
        }
    }
    if judged.is_empty() {
        return Ok(found);
    }
    let catalog = catalog(connection)?;
    let except = exclusions(connection)?;
    let none = HashSet::new();
    for (instance, subject, now) in judged {
        let (item, artist, album, title) = &subject;
        let except = except.get(item).unwrap_or(&none);
        let wanted = wanted(&catalog, except, artist, album.as_deref(), title);
        if !holds(connection, now, wanted)? {
            found.push((instance, *item, wanted));
        }
    }
    Ok(found)
}

/// Binds the tracks in scope as the matcher says, in the write, and derives
/// the plays of those that moved again. Returns how many bindings changed,
/// by source instance.
pub(crate) fn match_in(write: &Write<'_>, scope: Scope) -> Result<BTreeMap<i64, usize>, Error> {
    let bound = bind_scope(write, scope)?;
    sync_bound(write, bound.items, bound.recs)?;
    Ok(bound.summary)
}

fn sync_bound(write: &Write<'_>, items: Vec<i64>, recs: Vec<i64>) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    crate::history_store::rebind_items(write, Some(&items))?;
    let inputs = ritornel_store::HistoryInputs {
        source_items: items,
        entities: recs,
        ..Default::default()
    };
    let moved =
        crate::totals::sync_for_catalog_change(write.connection(), write.rev(), Some(&inputs))?;
    write.touch(moved);
    Ok(())
}

fn bind_scope(
    write: &Write<'_>,
    scope: Scope,
) -> Result<BoundChanges<BTreeMap<i64, usize>>, Error> {
    let mut changed: BTreeMap<i64, usize> = BTreeMap::new();
    let mut items = Vec::new();
    let mut recs = BTreeSet::new();
    for (instance, item, outcome) in changes(write.connection(), scope)? {
        if let Some(shift) = settle(write, item, outcome)? {
            *changed.entry(instance).or_default() += 1;
            items.push(item);
            recs.extend(shift.old_recording);
            recs.extend(shift.new_recording);
        }
    }
    Ok(BoundChanges {
        summary: changed,
        items,
        recs: recs.into_iter().collect(),
    })
}

/// Binds the tracks in scope as the matcher says, in the write, and leaves
/// their plays as they are: for a write that derives every play next.
pub(crate) fn bind_in(write: &Write<'_>, scope: Scope) -> Result<BTreeMap<i64, usize>, Error> {
    Ok(bind_scope(write, scope)?.summary)
}

/// Judges these subject items and binds them as the matcher says. Returns
/// how many bindings changed.
fn match_items(write: &Write<'_>, catalog: &Catalog, items: &[Subject]) -> Result<usize, Error> {
    Ok(match_items_scoped(write, catalog, items)?.summary)
}

fn match_items_scoped(
    write: &Write<'_>,
    catalog: &Catalog,
    items: &[Subject],
) -> Result<BoundChanges<usize>, Error> {
    let except = exclusions(write.connection())?;
    let none = HashSet::new();
    let mut changed = 0;
    let mut changed_items = Vec::new();
    let mut recs = BTreeSet::new();
    for (item, artist, album, title) in items {
        let except = except.get(item).unwrap_or(&none);
        let wanted = wanted(catalog, except, artist, album.as_deref(), title);
        if let Some(shift) = settle(write, *item, wanted)? {
            changed += 1;
            changed_items.push(*item);
            recs.extend(shift.old_recording);
            recs.extend(shift.new_recording);
        }
    }
    Ok(BoundChanges {
        summary: changed,
        items: changed_items,
        recs: recs.into_iter().collect(),
    })
}

/// The keys among `keys` that the endpoint has stored.
fn stored_keys(
    connection: &Connection,
    endpoint: i64,
    keys: impl Iterator<Item = impl AsRef<[u8]>>,
) -> Result<HashSet<Vec<u8>>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT 1 FROM history_observation WHERE endpoint_id = ?1 AND external_key = ?2",
    )?;
    let mut found = HashSet::new();
    for key in keys {
        if statement.exists((endpoint, key.as_ref()))? {
            found.insert(key.as_ref().to_vec());
        }
    }
    Ok(found)
}

/// Length in bytes of Last.fm observation source keys (`lfm1` and `lfm2`).
const LFM_KEY_LEN: usize = 32;

fn is_lfm1_key(key: &[u8]) -> bool {
    key.len() == LFM_KEY_LEN && key.starts_with(b"lfm1")
}

fn is_lfm2_key(key: &[u8]) -> bool {
    key.len() == LFM_KEY_LEN && key.starts_with(b"lfm2")
}

fn nfc(text: &str) -> String {
    text.nfc().collect()
}

type NormalizedTrack = (String, Option<String>, String);

fn normalized_track(artist: &str, album: Option<&str>, title: &str) -> NormalizedTrack {
    (nfc(artist), album.map(nfc), nfc(title))
}

/// Legacy `lfm1` observations in a batch's span matched one-for-one to
/// incoming `lfm2` records by exact `(played_at_ms, nfc(artist), nfc(album),
/// nfc(title))`.
#[derive(Debug, Default)]
struct LegacyMatched {
    /// Incoming `lfm2` record keys already represented by stored `lfm1` rows.
    record_keys: HashSet<Vec<u8>>,
    /// Stored `lfm1` keys matched by incoming `lfm2` records.
    stored_keys: HashSet<Vec<u8>>,
}

/// Matches unmatched `lfm2` records in `batch` one-for-one against existing
/// `lfm1` observations in `batch.span` so upgrades from `lfm1` to `lfm2` never
/// double-count existing observations, mark them gone, or mask distinct tracks
/// that previously collided under `lfm1`'s NUL-delimited hash.
fn match_legacy_lfm1(
    connection: &Connection,
    endpoint: i64,
    batch: &Batch,
    held: &HashSet<Vec<u8>>,
    set_aside: &[i64],
    revoking: &[i64],
) -> Result<LegacyMatched, Error> {
    let has_unmatched_lfm2 = batch
        .records
        .iter()
        .any(|record| !held.contains(&record.source_key) && is_lfm2_key(&record.source_key));
    if !has_unmatched_lfm2 {
        return Ok(LegacyMatched::default());
    }
    let exact_keys: HashSet<&[u8]> = batch
        .records
        .iter()
        .map(|record| record.source_key.as_slice())
        .collect();
    struct Candidate {
        observation: i64,
        key: Vec<u8>,
        played_at_ms: i64,
        track: NormalizedTrack,
        set_aside_by: Option<i64>,
    }
    let shifted = crate::history_store::excluded_for(connection, SHIFTED_READ)?;
    let mut statement = connection.prepare_cached(IMPORTS_IN)?;
    let mut rows = statement.query((endpoint, batch.span.from_ms, batch.span.to_ms))?;
    let mut candidates = Vec::new();
    while let Some(row) = rows.next()? {
        let (observation, key): (i64, Vec<u8>) = (row.get("id")?, row.get("external_key")?);
        if !is_lfm1_key(&key)
            || exact_keys.contains(key.as_slice())
            || set_aside.contains(&observation)
        {
            continue;
        }
        let record: ScrobbleRecord = record_of(row, 2)?;
        candidates.push(Candidate {
            observation,
            key,
            played_at_ms: record.played_at_ms,
            track: normalized_track(&record.artist, record.album.as_deref(), &record.title),
            set_aside_by: set_aside_by(connection, observation, &shifted)?,
        });
    }
    drop(rows);
    if candidates.is_empty() {
        return Ok(LegacyMatched::default());
    }
    // Oldest stored observation first for deterministic one-for-one matching.
    candidates.sort_unstable_by_key(|candidate| candidate.observation);
    let active = if candidates.iter().any(|c| c.set_aside_by.is_some()) {
        ritornel_domain::history::active_corrections(&crate::history_store::corrections(
            connection,
        )?)
    } else {
        Default::default()
    };
    let mut by_track: HashMap<(i64, NormalizedTrack), Vec<Vec<u8>>> = HashMap::new();
    for candidate in candidates {
        let excluded_shifted = candidate.set_aside_by.is_some_and(|correction| {
            !revoking.contains(&correction)
                && active.contains(&ObservationKey::from_raw(correction))
        });
        if !excluded_shifted {
            by_track
                .entry((candidate.played_at_ms, candidate.track))
                .or_default()
                .push(candidate.key);
        }
    }
    let mut found = LegacyMatched::default();
    for record in &batch.records {
        if held.contains(&record.source_key) || !is_lfm2_key(&record.source_key) {
            continue;
        }
        let track = normalized_track(
            &record.track.artist,
            record.track.album.as_deref(),
            &record.track.title,
        );
        if let Some(left) = by_track.get_mut(&(record.played_at_ms, track))
            && !left.is_empty()
        {
            let matched_key = left.remove(0);
            found.stored_keys.insert(matched_key);
            found.record_keys.insert(record.source_key.clone());
        }
    }
    Ok(found)
}

/// How many imports the endpoint holds in the batch's span that the batch
/// does not have.
fn gone(
    connection: &Connection,
    endpoint: i64,
    batch: &Batch,
    legacy_stored_keys: &HashSet<Vec<u8>>,
) -> Result<u64, Error> {
    let keys: HashSet<&[u8]> = batch
        .records
        .iter()
        .map(|record| record.source_key.as_slice())
        .chain(legacy_stored_keys.iter().map(Vec::as_slice))
        .collect();
    let mut statement = connection.prepare_cached(
        "SELECT external_key FROM history_observation
         WHERE kind = 'scrobble_import' AND endpoint_id = ?1
           AND played_at_ms >= ?2 AND played_at_ms < ?3",
    )?;
    let held: Vec<Vec<u8>> = statement
        .query_map((endpoint, batch.span.from_ms, batch.span.to_ms), |row| {
            row.get(0)
        })?
        .collect::<Result<_, _>>()?;
    Ok(held
        .iter()
        .filter(|key| !keys.contains(key.as_slice()))
        .count() as u64)
}

/// The newest of `corrections` that targets `observation`.
fn set_aside_by(
    connection: &Connection,
    observation: i64,
    corrections: &BTreeSet<i64>,
) -> Result<Option<i64>, Error> {
    if corrections.is_empty() {
        return Ok(None);
    }
    let mut targeting = connection.prepare_cached(
        "SELECT adjustment_id FROM history_adjustment_target WHERE target_observation_id = ?1",
    )?;
    let by = targeting.query_map([observation], |row| row.get::<_, i64>(0))?;
    let mut newest = None;
    for by in by {
        let by = by?;
        if corrections.contains(&by) {
            newest = newest.max(Some(by));
        }
    }
    Ok(newest)
}

/// What [`relisted`] finds.
#[derive(Debug, Default)]
struct Relisted {
    /// The keys of the batch's records that are imports the library holds.
    keys: HashSet<Vec<u8>>,
    /// How many imports the batch no longer lists by their keys are among
    /// them, which [`gone`] counts.
    replaced: u64,
}

/// The imports of an endpoint in a span.
pub(crate) const IMPORTS_IN: &str = "SELECT id, external_key, record FROM history_observation
    WHERE kind = 'scrobble_import' AND endpoint_id = ?1
      AND played_at_ms >= ?2 AND played_at_ms < ?3";

/// The batch's records that are scrobbles the library holds already under
/// another key, because the source changed what one names after it was
/// stored, as Last.fm does when it fills in an album: a scrobble's key
/// hashes its album. In each second, a record whose key is not `held`,
/// naming the artist and title of an import there that the batch no longer
/// lists, under another album, is that import, one for one, and is not
/// stored again, so one scrobble stays one play. An import that a
/// `shifted_read` correction in force sets aside, or that this full read
/// sets aside (`set_aside`), is not listed because it was never there, and
/// stands for no record.
fn relisted(
    connection: &Connection,
    endpoint: i64,
    batch: &Batch,
    held: &HashSet<Vec<u8>>,
    legacy_stored_keys: &HashSet<Vec<u8>>,
    set_aside: &[i64],
) -> Result<Relisted, Error> {
    type Named = (i64, String, String);
    let keys: HashSet<&[u8]> = batch
        .records
        .iter()
        .map(|record| record.source_key.as_slice())
        .chain(legacy_stored_keys.iter().map(Vec::as_slice))
        .collect();
    struct Unlisted {
        named: Named,
        album: Option<String>,
        set_aside_by: Option<i64>,
    }
    let shifted = crate::history_store::excluded_for(connection, SHIFTED_READ)?;
    let mut statement = connection.prepare_cached(IMPORTS_IN)?;
    let mut rows = statement.query((endpoint, batch.span.from_ms, batch.span.to_ms))?;
    let mut unlisted = Vec::new();
    while let Some(row) = rows.next()? {
        let (observation, key): (i64, Vec<u8>) = (row.get("id")?, row.get("external_key")?);
        if !keys.contains(key.as_slice()) && !set_aside.contains(&observation) {
            let record: ScrobbleRecord = record_of(row, 2)?;
            unlisted.push((
                observation,
                Unlisted {
                    named: (record.played_at_ms, nfc(&record.artist), nfc(&record.title)),
                    album: record.album.as_deref().map(nfc),
                    set_aside_by: set_aside_by(connection, observation, &shifted)?,
                },
            ));
        }
    }
    drop(rows);
    // Oldest stored first, so that one album is taken before another.
    unlisted.sort_unstable_by_key(|(observation, _)| *observation);
    let unlisted: Vec<Unlisted> = unlisted.into_iter().map(|(_, import)| import).collect();
    if unlisted.is_empty() {
        return Ok(Relisted::default());
    }
    // Which corrections stand, as derivation has it: one revoked lets its
    // import count again.
    let active = if unlisted.iter().any(|import| import.set_aside_by.is_some()) {
        ritornel_domain::history::active_corrections(&crate::history_store::corrections(
            connection,
        )?)
    } else {
        Default::default()
    };
    let mut by_name: HashMap<Named, Vec<Option<String>>> = HashMap::new();
    for import in unlisted {
        if import
            .set_aside_by
            .is_none_or(|correction| !active.contains(&ObservationKey::from_raw(correction)))
        {
            by_name.entry(import.named).or_default().push(import.album);
        }
    }
    let mut found = Relisted::default();
    for record in &batch.records {
        if held.contains(&record.source_key) {
            continue;
        }
        let named = (
            record.played_at_ms,
            nfc(&record.track.artist),
            nfc(&record.track.title),
        );
        let record_album = record.track.album.as_deref().map(nfc);
        // The same names and album under a new key is another scrobble of
        // that second, as its place among them says.
        let Some(left) = by_name.get_mut(&named) else {
            continue;
        };
        if let Some(at) = left.iter().position(|album| *album != record_album) {
            left.swap_remove(at);
            found.keys.insert(record.source_key.clone());
            found.replaced += 1;
        }
    }
    Ok(found)
}

test_helper! {
    /// What an import set aside as a duplicate says, in its correction.
    const DUPLICATE_NOTE: &str = "set aside by a full sync: the source lists as many \
         scrobbles in this second as its first read stored, with fewer of this one, as a read \
         whose pages shifted leaves";
}

/// What a revocation of such a correction says, when the source lists the
/// import again.
const LISTED_AGAIN_NOTE: &str = "the source lists this scrobble again";

/// What a full read finds of what an earlier read stored wrong in the
/// batch's span.
#[derive(Debug, Default)]
struct Recheck {
    /// The imports to set aside.
    set_aside: Vec<i64>,
    /// The corrections that set aside an import the source lists again,
    /// to revoke.
    revoke: Vec<i64>,
}

/// Finds, in the batch's span, what an earlier read stored wrong. A read
/// whose pages shifted between requests showed one scrobble of a second
/// twice and another not at all. That is the one shape taken: a second
/// whose first read, the write that first stored imports of it, stored as
/// many as the source lists now, but more of one track and fewer of
/// another. Of the track it stored more of, the imports the source does not
/// list are set aside, never so many that fewer of it count than the
/// source lists. A later read may have
/// stored the one missed since, which changes nothing here. A scrobble
/// deleted at the source, or one added to it later, changes how many the
/// second holds, and is never taken for one. An import whose play holds a
/// listen is never set aside, so that a play of this library's own that an
/// echo joined is never left out; one a stream joined may be, as a scrobble
/// set aside is offered to no stream. One set aside before, even if that was revoked since, is
/// not set aside again. An import set aside so whose key the source lists
/// again has its correction revoked, if it stands.
fn recheck(
    connection: &Connection,
    _whole: &HistorySnapshotToken,
    endpoint: i64,
    batch: &Batch,
) -> Result<Recheck, Error> {
    type Track = NormalizedTrack;
    let keys: HashSet<&[u8]> = batch
        .records
        .iter()
        .map(|record| record.source_key.as_slice())
        .collect();
    // Each second's scrobbles, as the source lists them and as the
    // library holds them, by NFC-normalized track.
    let mut listed: HashMap<i64, HashMap<Track, usize>> = HashMap::new();
    let mut lfm2_listed: HashMap<(i64, Track), usize> = HashMap::new();
    for record in &batch.records {
        let track = normalized_track(
            &record.track.artist,
            record.track.album.as_deref(),
            &record.track.title,
        );
        *listed
            .entry(record.played_at_ms)
            .or_default()
            .entry(track.clone())
            .or_default() += 1;
        if is_lfm2_key(&record.source_key) {
            *lfm2_listed.entry((record.played_at_ms, track)).or_default() += 1;
        }
    }
    struct Held {
        observation: i64,
        rev: i64,
        is_lfm1: bool,
        listed: bool,
        track: Track,
        excluded: bool,
        takeable: bool,
        set_aside_by: Option<i64>,
    }
    let shifted = crate::history_store::excluded_for(connection, SHIFTED_READ)?;
    let mut statement = connection.prepare_cached(
        "SELECT o.id, o.rev, o.external_key, o.record,
                EXISTS (SELECT 1 FROM play_event_observation peo
                        JOIN play_event pe ON pe.id = peo.play_event_id
                        WHERE peo.observation_id = o.id AND pe.excluded = 1
                          AND NOT EXISTS (
                            SELECT 1 FROM play_event_observation primary_of
                            JOIN history_observation p
                              ON p.id = primary_of.observation_id AND p.kind = 'stream_import'
                            WHERE primary_of.play_event_id = pe.id
                              AND primary_of.role = 'primary')),
                NOT EXISTS (SELECT 1 FROM history_adjustment_target t
                            JOIN history_adjustment c ON c.observation_id = t.adjustment_id
                            WHERE t.target_observation_id = o.id AND c.verb = 'exclude')
                AND NOT EXISTS (SELECT 1 FROM play_event_observation mine
                                JOIN play_event_observation other
                                  ON other.play_event_id = mine.play_event_id
                                JOIN history_observation l
                                  ON l.id = other.observation_id AND l.kind = 'capture'
                                WHERE mine.observation_id = o.id)
         FROM history_observation o
         WHERE o.kind = 'scrobble_import' AND o.endpoint_id = ?1
           AND o.played_at_ms >= ?2 AND o.played_at_ms < ?3
         ORDER BY o.id",
    )?;
    let mut rows = statement.query((endpoint, batch.span.from_ms, batch.span.to_ms))?;
    let mut held: BTreeMap<i64, Vec<Held>> = BTreeMap::new();
    let mut exact_lfm2_matched: HashMap<(i64, Track), usize> = HashMap::new();
    while let Some(row) = rows.next()? {
        let key: Vec<u8> = row.get(2)?;
        let record: ScrobbleRecord = record_of(row, 3)?;
        let observation = row.get(0)?;
        let track = normalized_track(&record.artist, record.album.as_deref(), &record.title);
        let exact = keys.contains(key.as_slice());
        if exact && is_lfm2_key(&key) {
            *exact_lfm2_matched
                .entry((record.played_at_ms, track.clone()))
                .or_default() += 1;
        }
        held.entry(record.played_at_ms).or_default().push(Held {
            observation,
            rev: row.get(1)?,
            is_lfm1: is_lfm1_key(&key),
            listed: exact,
            track,
            excluded: row.get(4)?,
            takeable: row.get(5)?,
            set_aside_by: set_aside_by(connection, observation, &shifted)?,
        });
    }
    drop(rows);
    // Which corrections stand, as derivation has it: a revocation that is
    // itself revoked lets its target stand again.
    let active = ritornel_domain::history::active_corrections(&crate::history_store::corrections(
        connection,
    )?);
    // Match unmatched `lfm2` records in each second one-for-one against stored
    // `lfm1` observations (active before set-aside, oldest first) so a full
    // sync recognizes existing `lfm1` rows as listed without revoking a
    // `shifted_read` exclusion unless the source actually lists it again.
    for (&second, imports) in &mut held {
        for pass_set_aside in [false, true] {
            for import in imports.iter_mut() {
                if import.listed || !import.is_lfm1 {
                    continue;
                }
                let is_active_set_aside = import
                    .set_aside_by
                    .is_some_and(|c| active.contains(&ObservationKey::from_raw(c)));
                if is_active_set_aside != pass_set_aside {
                    continue;
                }
                let key = (second, import.track.clone());
                let total_lfm2 = lfm2_listed.get(&key).copied().unwrap_or(0);
                let used = exact_lfm2_matched.entry(key).or_default();
                if *used < total_lfm2 {
                    *used += 1;
                    import.listed = true;
                }
            }
        }
    }
    let mut found = Recheck::default();
    for (second, imports) in &held {
        found.revoke.extend(
            imports
                .iter()
                .filter(|import| import.listed)
                .filter_map(|import| import.set_aside_by)
                .filter(|correction| active.contains(&ObservationKey::from_raw(*correction))),
        );
        let Some(listed) = listed.get(second) else {
            continue;
        };
        let first = imports.iter().map(|import| import.rev).min();
        let first: Vec<&Held> = imports
            .iter()
            .filter(|import| Some(import.rev) == first)
            .collect();
        if first.len() != listed.values().sum::<usize>() {
            continue;
        }
        // How many of each track the first read stored, and how many of
        // those still count.
        let mut stored: BTreeMap<&Track, (usize, usize)> = BTreeMap::new();
        for import in &first {
            let (all, counting) = stored.entry(&import.track).or_default();
            *all += 1;
            *counting += usize::from(!import.excluded);
        }
        for (track, (stored, counting)) in stored {
            let lists = listed.get(track).copied().unwrap_or(0);
            if lists == 0 || stored <= lists || counting <= lists {
                continue;
            }
            found.set_aside.extend(
                first
                    .iter()
                    .filter(|import| &import.track == track && !import.listed && import.takeable)
                    .map(|import| import.observation)
                    .take(counting - lists),
            );
        }
    }
    Ok(found)
}

/// Stores the batch's new records, binds what they name where the matcher
/// is sure, derives their plays and moves the cursor, in the write's
/// transaction. Returns how many were new.
pub(crate) fn ingest_imports(
    write: &Write<'_>,
    account: Id,
    batch: &Batch,
    set_aside: &[i64],
    revoking: &[i64],
    rule: ritornel_domain::history::PlayRule,
) -> Result<u64, Error> {
    let connection = write.connection();
    let rows = rows_of(connection, account)?;
    let mut held = stored_keys(
        connection,
        rows.endpoint,
        batch.records.iter().map(|record| &record.source_key),
    )?;
    let legacy = match_legacy_lfm1(connection, rows.endpoint, batch, &held, set_aside, revoking)?;
    held.extend(legacy.record_keys);
    let relisted = relisted(
        connection,
        rows.endpoint,
        batch,
        &held,
        &legacy.stored_keys,
        set_aside,
    )?;
    held.extend(relisted.keys);
    let mut observations = BTreeSet::new();
    let mut new_items = Vec::new();
    for record in &batch.records {
        if held.contains(&record.source_key) {
            continue;
        }
        let track = &record.track;
        let (item, made) = subject(
            write,
            rows.instance,
            &track.artist,
            track.album.as_deref(),
            &track.title,
        )?;
        if made {
            new_items.push((
                item,
                track.artist.clone(),
                track.album.clone(),
                track.title.clone(),
            ));
        }
        // What the service said goes in the record, and the reply it came
        // in beside it, as it was.
        let said = ScrobbleRecord {
            played_at_ms: record.played_at_ms,
            artist: track.artist.clone(),
            album: track.album.clone(),
            title: track.title.clone(),
            mb_artist_id: record.ids.artist_mbid.clone(),
            mb_release_id: record.ids.album_mbid.clone(),
            mb_recording_id: record.ids.track_mbid.clone(),
        };
        let obs_id = crate::history_store::obs_uuid(connection, rows.endpoint, &record.source_key)?;
        connection
            .prepare_cached(
                "INSERT INTO history_observation
                   (public_uuid, endpoint_id, external_key, kind, source_item_id, listener_id,
                    captured_at_ms, received_at_ms, zone_basis, played_at_ms,
                    ingested_at_revision, record_version, record, rev)
                 VALUES (?1, ?2, ?3, 'scrobble_import', ?4, ?5, ?6, ?6, 'none', ?7, ?8, ?9,
                         ?10, ?8)",
            )?
            .execute(rusqlite::params![
                obs_id,
                rows.endpoint,
                record.source_key,
                item,
                rows.listener,
                write.now_ms(),
                record.played_at_ms,
                write.rev(),
                RECORD_VERSION,
                serde_json::to_string(&said)?,
            ])?;
        let observation = connection.last_insert_rowid();
        connection
            .prepare_cached(
                "INSERT INTO history_observation_raw (observation_id, raw_zstd, rev)
                 VALUES (?1, ?2, ?3)",
            )?
            .execute((
                observation,
                pack_raw(record.payload_json.as_bytes())?,
                write.rev(),
            ))?;
        observations.insert(observation);
    }
    if observations.is_empty() {
        return Ok(0);
    }
    if !new_items.is_empty() {
        match_items(write, &catalog(connection)?, &new_items)?;
    }
    rederive_new(write, &observations, rule)?;
    connection
        .prepare_cached(
            "UPDATE history_endpoint
             SET cursor_json = ?2, cursor_updated_at_ms = ?3, rev = ?4
             WHERE id = ?1",
        )?
        .execute((rows.endpoint, &batch.cursor, write.now_ms(), write.rev()))?;
    Ok(observations.len() as u64)
}

/// One scrobbled track the matcher was not sure of, with how often it was
/// played and what it nearly matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doubtful {
    /// The artist, as the service spells it.
    pub artist: String,
    /// The album.
    pub album: Option<String>,
    /// The title.
    pub title: String,
    /// Its plays.
    pub plays: i64,
    /// Why it was not bound: `several`, `album` or `near`.
    pub doubt: &'static str,
    /// What it nearly matched: title, artist credit.
    pub candidates: Vec<(Option<String>, Option<String>)>,
}

/// How much of an account's history matched the library.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Import records stored.
    pub imported: i64,
    /// Plays derived from them, echoes of our own and scrobbles joined to a
    /// stream not counted.
    pub plays: i64,
    /// Of those, the ones bound to a recording.
    pub matched_plays: i64,
    /// Records that are echoes of plays this library sent.
    pub echoes: i64,
    /// Records joined to a Spotify stream, which speaks for their play.
    pub joined_to_streams: i64,
    /// Distinct tracks the history names.
    pub tracks: i64,
    /// Of those, the ones bound.
    pub matched_tracks: i64,
    /// Tracks the matcher was not sure of, and their plays.
    pub doubtful_tracks: i64,
    /// See `doubtful_tracks`.
    pub doubtful_plays: i64,
    /// Tracks nothing in the library comes close to, and their plays.
    pub absent_tracks: i64,
    /// See `absent_tracks`.
    pub absent_plays: i64,
    /// The doubtful tracks, most played first, as many as were asked for.
    pub doubtful: Vec<Doubtful>,
    /// Tracks loved now, and of those the ones bound.
    pub loved: i64,
    /// See `loved`.
    pub loved_matched: i64,
    /// The earliest and latest play.
    pub first_ms: Option<i64>,
    /// See `first_ms`.
    pub last_ms: Option<i64>,
}

/// One love that reaches a track, by whoever said it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoveRow {
    /// Who said it: the service and account, as `lastfm:name`, or `you`.
    pub by: String,
    /// When.
    pub at_ms: i64,
}

/// One track, as `ritornelctl show` gives it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackDetail {
    /// The appearance.
    pub appearance: Id,
    /// Its recording.
    pub recording: Id,
    /// What it shows.
    pub title: Option<String>,
    /// See `title`.
    pub artist: Option<String>,
    /// See `title`.
    pub album: Option<String>,
    /// Plays of the recording that count and are not excluded, from every
    /// source.
    pub plays: i64,
    /// The latest of them.
    pub last_played_ms: Option<i64>,
    /// The loves in force that reach the recording.
    pub loves: Vec<LoveRow>,
}

impl crate::History<'_> {
    /// The account `name` at `service`, made if the library has none: its
    /// history endpoint and source instance, for the library's first
    /// listener. `client` is who signed in to it.
    pub fn ensure_service_account(
        &self,
        service: &str,
        name: &str,
        client: Option<Client>,
    ) -> Result<Id, Error> {
        if !SERVICES.contains(&service) {
            return Err(Error::Invalid("no such service"));
        }
        let (service, name) = (service.to_owned(), name.to_owned());
        let find = |connection: &Connection, service: &str, name: &str| {
            connection
                .query_row(
                    "SELECT public_uuid FROM service_account
                     WHERE service = ?1 AND account_name = ?2 COLLATE NOCASE",
                    (service, name),
                    |row| row.get::<_, [u8; 16]>(0),
                )
                .optional()
        };
        let (s, n) = (service.clone(), name.clone());
        if let Some(found) = self.read(move |connection| Ok(find(connection, &s, &n)?))? {
            return Ok(Id::from_bytes(found));
        }
        let written = self.write(
            WriteRequest {
                method: "history.addAccount",
                command: None,
                client,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            move |write| {
                let connection = write.connection();
                if let Some(found) = find(connection, &service, &name)? {
                    return Ok(Id::from_bytes(found).to_string());
                }
                let listener: i64 = connection
                    .query_row("SELECT id FROM listener ORDER BY id LIMIT 1", [], |row| {
                        row.get(0)
                    })
                    .optional()?
                    .ok_or(Error::Corrupt("a library with no listener"))?;
                connection.execute(
                    "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
                     VALUES (?1, 'service', ?2, ?3)",
                    (
                        write.new_id()?.as_bytes(),
                        format!("{service}:{name}"),
                        write.rev(),
                    ),
                )?;
                let endpoint = connection.last_insert_rowid();
                connection.execute(
                    "INSERT INTO source (role, public_uuid, kind, name, created_at_ms, rev)
                     VALUES ('items', ?1, ?2, ?3, ?4, ?5)",
                    (
                        write.new_id()?.as_bytes(),
                        &service,
                        &name,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                let instance = connection.last_insert_rowid();
                let account = write.new_id()?;
                connection.execute(
                    "INSERT INTO service_account
                       (public_uuid, service, account_name, listener_id, endpoint_id,
                        source_id, created_at_ms, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        account.as_bytes(),
                        service,
                        name,
                        listener,
                        endpoint,
                        instance,
                        write.now_ms(),
                        write.rev(),
                    ],
                )?;
                Ok(account.to_string())
            },
        )?;
        written
            .result_json
            .parse()
            .map_err(|_| Error::Corrupt("an account's ID"))
    }

    /// How many import records the account's endpoint holds.
    pub fn imported_count(&self, account: Id) -> Result<i64, Error> {
        self.read(move |connection| {
            let rows = rows_of(connection, account)?;
            Ok(connection.query_row(
                "SELECT count(*) FROM history_observation
                 WHERE endpoint_id = ?1 AND kind = 'scrobble_import'",
                [rows.endpoint],
                |row| row.get(0),
            )?)
        })
    }

    /// The cursor the account's last stored batch left.
    pub fn history_cursor(&self, account: Id) -> Result<Option<String>, Error> {
        self.read(move |connection| {
            let rows = rows_of(connection, account)?;
            Ok(connection
                .query_row(
                    "SELECT cursor_json FROM history_endpoint WHERE id = ?1",
                    [rows.endpoint],
                    |row| row.get::<_, Option<String>>(0),
                )
                .optional()?
                .flatten())
        })
    }

    /// Takes in a batch of import records through the one ingest call (see
    /// [`crate::History::ingest`]): every record that is new, the plays
    /// derived from them and the batch's cursor, in one transaction. A
    /// batch with nothing new moves no cursor, and writes nothing unless a
    /// full read finds something to set aside or lift. Of a
    /// `full` read, the same transaction sets aside what an earlier read
    /// stored twice in the batch's span, each with an `exclude` correction
    /// that says [`DUPLICATE_NOTE`], and revokes such a correction whose
    /// import the source lists again ([`recheck`]).
    pub(crate) fn ingest_import_batch(
        &self,
        account: Id,
        batch: &Batch,
        full: bool,
        rule: ritornel_domain::history::PlayRule,
        client: Option<Client>,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Stored, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        // Read first: a batch that is all stored already, with nothing to
        // set aside or lift, writes nothing and takes no library revision.
        let (new, gone, rechecked) = {
            let batch = batch.clone();
            self.read_snapshot(move |connection| {
                let rows = rows_of(connection, account)?;
                let mut held = stored_keys(
                    connection,
                    rows.endpoint,
                    batch.records.iter().map(|record| &record.source_key),
                )?;
                let found = if full {
                    let whole = HistorySnapshotToken::take(connection)?;
                    recheck(connection, &whole, rows.endpoint, &batch)?
                } else {
                    Recheck::default()
                };
                let legacy = match_legacy_lfm1(
                    connection,
                    rows.endpoint,
                    &batch,
                    &held,
                    &found.set_aside,
                    &found.revoke,
                )?;
                held.extend(legacy.record_keys);
                let relisted = relisted(
                    connection,
                    rows.endpoint,
                    &batch,
                    &held,
                    &legacy.stored_keys,
                    &found.set_aside,
                )?;
                let new = batch
                    .records
                    .iter()
                    .filter(|record| {
                        !held.contains(&record.source_key)
                            && !relisted.keys.contains(&record.source_key)
                    })
                    .count();
                // An import the batch lists again under another key is not
                // gone.
                let gone = gone(connection, rows.endpoint, &batch, &legacy.stored_keys)?
                    .saturating_sub(relisted.replaced);
                Ok((new, gone, found.set_aside.len() + found.revoke.len()))
            })?
        };
        if new == 0 && rechecked == 0 {
            return Ok(Stored {
                new: 0,
                gone,
                set_aside: 0,
            });
        }
        let batch = batch.clone();
        let written = self.write_guarded(
            WriteRequest {
                method: INGEST_METHOD,
                command: None,
                client,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            cancel,
            move |write| {
                // Before the new records go in: what the library held is
                // what is compared.
                let found = if full {
                    let whole = HistorySnapshotToken::take(write.connection())?;
                    let endpoint = rows_of(write.connection(), account)?.endpoint;
                    recheck(write.connection(), &whole, endpoint, &batch)?
                } else {
                    Recheck::default()
                };
                let new = ingest_imports(
                    write,
                    account,
                    &batch,
                    &found.set_aside,
                    &found.revoke,
                    rule,
                )?;
                crate::history_store::exclude(
                    write,
                    &found.set_aside,
                    DUPLICATE_NOTE,
                    Some(SHIFTED_READ),
                    rule,
                )?;
                for correction in &found.revoke {
                    crate::history_store::revoke(write, *correction, LISTED_AGAIN_NOTE, rule)?;
                }
                Ok(serde_json::to_string(&(new, found.set_aside.len()))?)
            },
        )?;
        let (new, set_aside): (u64, u64) = serde_json::from_str(&written.result_json)?;
        Ok(Stored {
            new,
            gone,
            set_aside,
        })
    }

    /// Makes the account's loves the list as it stands now: a love row for
    /// each track loved that is not loved here, and a row that clears it
    /// for each loved here that the list no longer has. Nothing is written
    /// when they agree.
    pub fn replace_loves(&self, account: Id, loves: &[Love]) -> Result<LovesStored, Error> {
        self.replace_loves_with(account, loves, None, None)
    }

    /// As [`replace_loves`](Self::replace_loves), for `client`, checking
    /// `cancel` inside `BEGIN IMMEDIATE` before any mutation. A love is the
    /// account's whoever asked for it to be read.
    pub fn replace_loves_guarded(
        &self,
        account: Id,
        loves: &[Love],
        client: Option<Client>,
        cancel: crate::JobCancel,
    ) -> Result<LovesStored, Error> {
        self.replace_loves_with(account, loves, client, Some(cancel))
    }

    fn replace_loves_with(
        &self,
        account: Id,
        loves: &[Love],
        client: Option<Client>,
        cancel: Option<crate::JobCancel>,
    ) -> Result<LovesStored, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let mut wanted: BTreeMap<(String, String), i64> = BTreeMap::new();
        for love in loves {
            wanted
                .entry((love.artist.clone(), love.title.clone()))
                .or_insert(love.loved_at_ms);
        }
        // Read first: loves that agree write nothing and take no revision.
        // What changes is worked out again inside the write, from what is
        // loved as it begins, so that a concurrent replacement is not undone.
        let loved = self.read(move |connection| loved_now(connection, account))?;
        let (new, cleared) = love_changes(&loved, &wanted);
        if new.is_empty() && cleared.is_empty() {
            return Ok(LovesStored {
                loved: wanted.len() as u64,
                new: 0,
                cleared: 0,
            });
        }
        let unchanged = LovesStored {
            loved: wanted.len() as u64,
            new: 0,
            cleared: 0,
        };
        let written = self.write_guarded(
            WriteRequest {
                method: LOVES_METHOD,
                command: None,
                client,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::RATINGS),
            cancel,
            move |write| {
                let connection = write.connection();
                let rows = rows_of(connection, account)?;
                let (new, cleared) = love_changes(&loved_now(connection, account)?, &wanted);
                // A replacement that raced this one made its changes: none
                // is written, and no revision taken.
                if new.is_empty() && cleared.is_empty() {
                    return Err(Error::Unchanged);
                }
                let stored = LovesStored {
                    loved: wanted.len() as u64,
                    new: new.len() as u64,
                    cleared: cleared.len() as u64,
                };
                let mut made = Vec::new();
                let love = |item: i64, cleared: bool, at: i64| -> Result<(), Error> {
                    connection
                        .prepare_cached(
                            "INSERT INTO listener_rating
                               (listener_id, source_item_id, kind, cleared, endpoint_id,
                                rated_at_ms, rev)
                             VALUES (?1, ?2, 'love', ?3, ?4, ?5, ?6)",
                        )?
                        .execute((rows.listener, item, cleared, rows.endpoint, at, write.rev()))?;
                    Ok(())
                };
                let mut touched_items = Vec::with_capacity(new.len() + cleared.len());
                for ((artist, title), at) in &new {
                    let (item, fresh) = subject(write, rows.instance, artist, None, title)?;
                    if fresh {
                        made.push((item, artist.clone(), None, title.clone()));
                    }
                    love(item, false, *at)?;
                    touched_items.push(item);
                }
                for item in &cleared {
                    love(*item, true, write.now_ms())?;
                    touched_items.push(*item);
                }
                if !made.is_empty() {
                    match_items(write, &catalog(connection)?, &made)?;
                }
                crate::totals::sync_for_source_items(
                    connection,
                    write.rev(),
                    rows.listener,
                    &touched_items,
                )?;
                crate::history_store::inputs_changed(write)?;
                Ok(serde_json::to_string(&(
                    stored.loved,
                    stored.new,
                    stored.cleared,
                ))?)
            },
        );
        let written = match written {
            Err(Error::Unchanged) => return Ok(unchanged),
            written => written?,
        };
        let (loved, new, cleared) = serde_json::from_str(&written.result_json)?;
        Ok(LovesStored {
            loved,
            new,
            cleared,
        })
    }

    /// Judges again every track another service named, bound or not, but
    /// those the owner bound: every account's scrobbled tracks, and each of
    /// Spotify's tracks by the names of its newest stream in force. Binds
    /// those the matcher is now sure of, moves or releases a binding that no
    /// longer holds, and derives their plays again, in one write. Run after
    /// a resolve that changed what the library holds; a sync judges its own
    /// account with [`match_library_for`](Self::match_library_for).
    /// Returns how many bindings changed; with none, nothing is written.
    pub fn match_library(&self) -> Result<usize, Error> {
        self.match_library_with(None)
    }

    pub fn match_library_with(&self, cancel: Option<crate::JobCancel>) -> Result<usize, Error> {
        Ok(self.match_scope(Scope::Library, cancel)?.values().sum())
    }

    /// As [`match_library`](Self::match_library), and returns how many of
    /// the bindings that changed are the account's: what its sync says.
    /// Only the account's tracks are judged: a scan and a run of streams
    /// judge the rest of the library when they change it.
    pub fn match_library_for(&self, account: Id) -> Result<usize, Error> {
        self.match_library_for_with(account, None)
    }

    /// As [`match_library_for`](Self::match_library_for), checking `cancel`
    /// inside `BEGIN IMMEDIATE` before any mutation.
    pub fn match_library_for_guarded(
        &self,
        account: Id,
        cancel: crate::JobCancel,
    ) -> Result<usize, Error> {
        self.match_library_for_with(account, Some(cancel))
    }

    fn match_library_for_with(
        &self,
        account: Id,
        cancel: Option<crate::JobCancel>,
    ) -> Result<usize, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let instance = self.read(move |connection| Ok(rows_of(connection, account)?.instance))?;
        Ok(self
            .match_scope(Scope::Account(instance), cancel)?
            .get(&instance)
            .copied()
            .unwrap_or(0))
    }

    /// Matches the tracks in scope, by source instance. Whether anything
    /// differs is read first, so that nothing is written when nothing
    /// does; what is written is judged again inside the write, against what
    /// the library holds then.
    fn match_scope(
        &self,
        scope: Scope,
        cancel: Option<crate::JobCancel>,
    ) -> Result<BTreeMap<i64, usize>, Error> {
        if let Some(cancel) = &cancel {
            cancel.check()?;
        }
        let differ =
            self.read_snapshot(move |connection| Ok(!changes(connection, scope)?.is_empty()))?;
        if !differ {
            return Ok(BTreeMap::new());
        }
        let written = self.write_guarded(
            WriteRequest {
                method: MATCH_METHOD,
                command: None,
                client: None,
            }
            // Bindings moved mark what they move: a second matcher past the
            // same read moves none.
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            cancel,
            move |write| Ok(serde_json::to_string(&match_in(write, scope)?)?),
        )?;
        Ok(serde_json::from_str(&written.result_json)?)
    }

    /// How much of the account's history matched the library, and the
    /// tracks the matcher was not sure of, most played first, at most
    /// `limit` of them.
    pub fn import_report(&self, account: Id, limit: usize) -> Result<ImportReport, Error> {
        self.read(move |connection| report(connection, account, limit))
    }

    /// One track, by its appearance: what it shows, its plays, and the loves
    /// in force that reach its recording.
    pub fn track_detail(&self, appearance: Id) -> Result<Option<TrackDetail>, Error> {
        self.read(move |connection| track_detail(connection, appearance))
    }
}

test_helper! {
    /// Each love item of the endpoint `?1` with its newest love row: the
    /// account's answer for it.
    const LOVED_NOW: &str =
        "SELECT si.id, si.provider_key, lr.cleared FROM listener_rating lr
         JOIN source_item si ON si.id = lr.source_item_id
         WHERE lr.endpoint_id = ?1 AND lr.kind = 'love'
           AND lr.id = (SELECT max(x.id) FROM listener_rating x
                        WHERE x.source_item_id = lr.source_item_id AND x.endpoint_id = ?1
                          AND x.kind = 'love')";
}

/// Loves to record, by artist and title, with when each was loved.
type NewLoves = Vec<((String, String), i64)>;

/// The loves `wanted` adds to those `loved` now, and the loved items it
/// clears.
fn love_changes(
    loved: &HashMap<(String, String), i64>,
    wanted: &BTreeMap<(String, String), i64>,
) -> (NewLoves, Vec<i64>) {
    let new = wanted
        .iter()
        .filter(|(key, _)| !loved.contains_key(*key))
        .map(|(key, at)| (key.clone(), *at))
        .collect();
    let cleared = loved
        .iter()
        .filter(|(key, _)| !wanted.contains_key(*key))
        .map(|(_, item)| *item)
        .collect();
    (new, cleared)
}

/// The account's love items that are loved now, by artist and title: for
/// each item, its newest love row is the account's answer.
fn loved_now(
    connection: &Connection,
    account: Id,
) -> Result<HashMap<(String, String), i64>, Error> {
    let rows = rows_of(connection, account)?;
    let mut statement = connection.prepare(LOVED_NOW)?;
    let found = statement.query_map([rows.endpoint], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, bool>(2)?,
        ))
    })?;
    let mut loved = HashMap::new();
    for row in found {
        let (item, key, cleared) = row?;
        if let (false, Some((artist, _, title))) = (cleared, subject_text(&key)) {
            loved.insert((artist, title), item);
        }
    }
    Ok(loved)
}

/// The account's subject items the matcher judges, which are all but those
/// the owner bound, with their text and the recording and appearance they
/// are bound to now, through redirects.
fn judged_subjects(
    connection: &Connection,
    instance: i64,
) -> Result<Vec<(Subject, Option<Bound>)>, Error> {
    let mut statement = connection.prepare(
        "SELECT si.id, si.provider_key,
                CASE WHEN a.recording_id IS NOT NULL
                     THEN coalesce(sr.successor_id, a.recording_id) END,
                coalesce(sta.successor_id, a.track_id)
         FROM source_item si
         LEFT JOIN placement a ON a.source_item_id = si.id
         LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
         LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
         WHERE si.source_id = ?1 AND si.item_kind = ?2 AND si.retired_at_ms IS NULL
           AND (a.source_item_id IS NULL OR a.by_user = 0)",
    )?;
    let rows = statement.query_map((instance, SUBJECT), |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, Option<i64>>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (item, key, recording, appearance) = row?;
        if let Some((artist, album, title)) = subject_text(&key) {
            found.push((
                (item, artist, album, title),
                recording.map(|recording| (recording, appearance)),
            ));
        }
    }
    Ok(found)
}

/// Each of Spotify's tracks that the owner has not bound and a stream in
/// force names, with its source instance, the names of its newest stream
/// in force, and what it is bound to now. Of two streams that ended at the
/// same moment the names decide, so which archive came first never does.
fn judged_tracks(connection: &Connection) -> Result<Vec<(i64, Subject, Option<Bound>)>, Error> {
    type Rank = (Reverse<i64>, String, String, String, Vec<u8>);
    let mut newest: BTreeMap<i64, (Rank, Option<String>)> = BTreeMap::new();
    let mut statement = connection.prepare(&format!(
        "SELECT o.source_item_id, o.external_key, o.record FROM ({IN_FORCE}) f
         JOIN history_observation o ON o.id = f.observation_id"
    ))?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let stream = crate::stream_import::stored_stream(row, 2)?;
        let album = stream.album.clone().unwrap_or_default();
        let rank = (
            Reverse(stream.ended_at_ms),
            stream.title,
            stream.artist,
            album,
            row.get(1)?,
        );
        let item: i64 = row.get(0)?;
        if newest.get(&item).is_none_or(|(held, _)| rank < *held) {
            newest.insert(item, (rank, stream.album));
        }
    }
    drop(rows);
    let mut judged = connection.prepare_cached(
        "SELECT si.source_id,
                CASE WHEN a.recording_id IS NOT NULL
                     THEN coalesce(sr.successor_id, a.recording_id) END,
                coalesce(sta.successor_id, a.track_id)
           FROM source_item si
           LEFT JOIN placement a ON a.source_item_id = si.id
           LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
           LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
          WHERE si.id = ?1 AND si.item_kind = 'spotify_track' AND si.retired_at_ms IS NULL
            AND (a.source_item_id IS NULL OR a.by_user = 0)",
    )?;
    let mut found = Vec::new();
    for (item, ((_, title, artist, ..), album)) in newest {
        let bound = judged
            .query_row([item], |row| {
                let appearance: Option<i64> = row.get(2)?;
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Option<i64>>(1)?
                        .map(|recording| (recording, appearance)),
                ))
            })
            .optional()?;
        if let Some((instance, bound)) = bound {
            found.push((instance, (item, artist, album, title), bound));
        }
    }
    Ok(found)
}

/// Each of Spotify's tracks that no stream in force names, with its source
/// instance and the binding the matcher gave it, if any.
fn unnamed_tracks(connection: &Connection) -> Result<Vec<(i64, i64, Option<Bound>)>, Error> {
    let mut statement = connection.prepare(&format!(
        "SELECT si.source_id, si.id,
                coalesce(sr.successor_id, a.recording_id),
                coalesce(sta.successor_id, a.track_id)
           FROM source_item si
           JOIN placement a ON a.source_item_id = si.id AND a.by_user = 0
           LEFT JOIN entity_successor sr ON sr.entity_id = a.recording_id
           LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
          WHERE si.item_kind = 'spotify_track' AND si.retired_at_ms IS NULL
            AND si.id NOT IN (SELECT o.source_item_id FROM ({IN_FORCE}) f
                              JOIN history_observation o ON o.id = f.observation_id)"
    ))?;
    let rows = statement.query_map([], |row| {
        let appearance: Option<i64> = row.get(3)?;
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            Some((row.get::<_, i64>(2)?, appearance)),
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// The account's subject items that no assignment binds, with their text.
fn unbound_subjects(connection: &Connection, instance: i64) -> Result<Vec<Subject>, Error> {
    let mut statement = connection.prepare(
        "SELECT si.id, si.provider_key FROM source_item si
         WHERE si.source_id = ?1 AND si.item_kind = ?2 AND si.retired_at_ms IS NULL
           AND NOT EXISTS (SELECT 1 FROM placement a
                           WHERE a.source_item_id = si.id)",
    )?;
    let rows = statement.query_map((instance, SUBJECT), |row| {
        Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (item, key) = row?;
        if let Some((artist, album, title)) = subject_text(&key) {
            found.push((item, artist, album, title));
        }
    }
    Ok(found)
}

fn report(connection: &Connection, account: Id, limit: usize) -> Result<ImportReport, Error> {
    let rows = rows_of(connection, account)?;
    let mut report = ImportReport::default();
    (report.imported, report.first_ms, report.last_ms) = connection.query_row(
        "SELECT count(*), min(played_at_ms), max(played_at_ms) FROM history_observation
         WHERE kind IN ('scrobble_import', 'stream_import') AND endpoint_id = ?1",
        [rows.endpoint],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    (report.plays, report.matched_plays) = connection.query_row(
        "SELECT count(*), count(pe.recording_id) FROM play_event pe
         JOIN play_event_observation peo ON peo.play_event_id = pe.id AND peo.role = 'primary'
         JOIN history_observation o ON o.id = peo.observation_id
         WHERE o.endpoint_id = ?1 AND pe.excluded = 0",
        [rows.endpoint],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    (report.echoes, report.joined_to_streams) = connection.query_row(
        "SELECT count(*) FILTER (WHERE peo.joined_by = 'echo'),
                count(*) FILTER (WHERE peo.joined_by IN ('start', 'during', 'renamed', 'pin'))
         FROM play_event_observation peo
         JOIN history_observation o ON o.id = peo.observation_id
         WHERE o.endpoint_id = ?1 AND peo.role = 'corroborating'",
        [rows.endpoint],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;

    // The plays the account's scrobbles are the primary of, as its plays
    // are counted: not those another record speaks for.
    let mut plays_of: HashMap<i64, i64> = HashMap::new();
    let mut statement = connection.prepare(
        "SELECT o.source_item_id, count(*) FROM history_observation o
         JOIN play_event_observation peo ON peo.observation_id = o.id AND peo.role = 'primary'
         JOIN play_event pe ON pe.id = peo.play_event_id
         WHERE o.endpoint_id = ?1 AND o.kind = 'scrobble_import' AND pe.excluded = 0
         GROUP BY o.source_item_id",
    )?;
    for row in statement.query_map([rows.endpoint], |row| Ok((row.get(0)?, row.get(1)?)))? {
        let (item, plays) = row?;
        plays_of.insert(item, plays);
    }
    // Tracks are the items plays name; an item only a love names is not one.
    let bound: HashSet<i64> = {
        let mut statement = connection.prepare(
            "SELECT si.id FROM source_item si JOIN placement a
               ON a.source_item_id = si.id
             WHERE si.source_id = ?1 AND si.item_kind = ?2",
        )?;
        statement
            .query_map((rows.instance, SUBJECT), |row| row.get(0))?
            .collect::<Result<_, _>>()?
    };
    report.tracks = plays_of.len() as i64;
    report.matched_tracks = plays_of.keys().filter(|item| bound.contains(item)).count() as i64;

    let catalog = catalog(connection)?;
    let except = exclusions(connection)?;
    let none = HashSet::new();
    let shows = |recording: RecordingKey| -> Result<(Option<String>, Option<String>), Error> {
        Ok(connection.query_row(
            "SELECT r.display_title, ac.display_text FROM recording r
             LEFT JOIN artist_credit ac ON ac.id = r.display_artist_credit_id WHERE r.id = ?1",
            [recording.raw()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    };
    let mut doubtful = Vec::new();
    for (item, artist, album, title) in unbound_subjects(connection, rows.instance)? {
        let Some(&plays) = plays_of.get(&item) else {
            continue;
        };
        match catalog.judge_except(
            Scrobbled {
                artist: &artist,
                album: album.as_deref(),
                title: &title,
            },
            except.get(&item).unwrap_or(&none),
        ) {
            Verdict::Doubtful { doubt, candidates } => {
                report.doubtful_tracks += 1;
                report.doubtful_plays += plays;
                doubtful.push(Doubtful {
                    artist,
                    album,
                    title,
                    plays,
                    doubt: doubt.as_str(),
                    candidates: candidates
                        .into_iter()
                        .map(&shows)
                        .collect::<Result<_, _>>()?,
                });
            }
            Verdict::Absent => {
                report.absent_tracks += 1;
                report.absent_plays += plays;
            }
            // Bound at the next match: counted as neither.
            Verdict::Bind { .. } => {}
        }
    }
    doubtful.sort_by(|a, b| {
        b.plays
            .cmp(&a.plays)
            .then_with(|| a.artist.cmp(&b.artist))
            .then_with(|| a.title.cmp(&b.title))
    });
    doubtful.truncate(limit);
    report.doubtful = doubtful;

    let loved = loved_now(connection, account)?;
    report.loved = loved.len() as i64;
    report.loved_matched = loved.values().filter(|item| bound.contains(item)).count() as i64;
    Ok(report)
}

fn track_detail(connection: &Connection, appearance: Id) -> Result<Option<TrackDetail>, Error> {
    let found: Option<Shown> = connection
        .query_row(
            "SELECT rc.id, rc.public_uuid,
                    coalesce(ta.display_title, rc.display_title), ac.display_text,
                    rel.display_title
             FROM track ta
             LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
             JOIN recording rc ON rc.id = coalesce(sr.successor_id, ta.recording_id)
             LEFT JOIN artist_credit ac
               ON ac.id = coalesce(ta.display_artist_credit_id, rc.display_artist_credit_id)
             LEFT JOIN release rel ON rel.id = ta.release_id
             WHERE ta.public_uuid = ?1",
            [appearance.as_bytes()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                ))
            },
        )
        .optional()?;
    let Some((recording, recording_id, title, artist, album)) = found else {
        return Ok(None);
    };
    let (plays, last_played_ms) = connection.query_row(
        "SELECT count(*), max(event_at_ms) FROM play_event
         WHERE listener_id = (SELECT id FROM listener ORDER BY id LIMIT 1)
           AND recording_id = ?1 AND counts = 1 AND excluded = 0",
        [recording],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    // Every love row that reaches the recording, directly or through a
    // source item bound to it; each source's newest row for each item is its
    // answer.
    let mut statement = connection.prepare(
        "SELECT coalesce(sa.service || ':' || sa.account_name, 'you'),
                coalesce(lr.endpoint_id, -1), coalesce(lr.source_item_id, -1),
                lr.cleared, lr.rated_at_ms
         FROM listener_rating lr
         LEFT JOIN placement a ON a.source_item_id = lr.source_item_id
         LEFT JOIN entity_successor sra ON sra.entity_id = a.recording_id
         LEFT JOIN entity_successor srr ON srr.entity_id = lr.recording_id
         LEFT JOIN service_account sa ON sa.endpoint_id = lr.endpoint_id
         WHERE lr.kind = 'love'
           AND coalesce(sra.successor_id, a.recording_id, srr.successor_id, lr.recording_id) = ?1
         ORDER BY lr.id",
    )?;
    let mut newest: BTreeMap<(i64, i64), (String, bool, i64)> = BTreeMap::new();
    for row in statement.query_map([recording], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, i64>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, bool>(3)?,
            row.get::<_, i64>(4)?,
        ))
    })? {
        let (by, endpoint, item, cleared, at) = row?;
        newest.insert((endpoint, item), (by, cleared, at));
    }
    let mut loves: BTreeMap<String, i64> = BTreeMap::new();
    for (by, cleared, at) in newest.into_values() {
        if !cleared {
            let earliest = loves.entry(by).or_insert(at);
            *earliest = (*earliest).min(at);
        }
    }
    Ok(Some(TrackDetail {
        appearance,
        recording: Id::from_bytes(recording_id),
        title,
        artist,
        album,
        plays,
        last_played_ms,
        loves: loves
            .into_iter()
            .map(|(by, at_ms)| LoveRow { by, at_ms })
            .collect(),
    }))
}

#[cfg(feature = "test-helpers")]
pub fn match_account_in_write(write: &Write<'_>, account: Id) -> Result<usize, Error> {
    let connection = write.connection();
    let rows = rows_of(connection, account)?;
    let subjects: Vec<Subject> = judged_subjects(connection, rows.instance)?
        .into_iter()
        .map(|(subject, _)| subject)
        .collect();
    let catalog = catalog(connection)?;
    let bound = match_items_scoped(write, &catalog, &subjects)?;
    sync_bound(write, bound.items, bound.recs)?;
    Ok(bound.summary)
}

#[cfg(feature = "test-helpers")]
pub fn match_subjects_in_write(
    write: &Write<'_>,
    items: &[(i64, String, Option<String>, String)],
) -> Result<usize, Error> {
    let catalog = catalog(write.connection())?;
    let bound = match_items_scoped(write, &catalog, items)?;
    sync_bound(write, bound.items, bound.recs)?;
    Ok(bound.summary)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ritornel_contract::{Platform, PlayedVia, SpotifyStream};
    use ritornel_source::{Batch, Identifiers, ImportRecord, Span, TrackText};
    use ritornel_store::{InvalidationSet, WriteScope};
    use ritornel_store::{LibraryStore, ServerStore, WriteRequest};

    use crate::History;
    use crate::history_store::Observations;
    use crate::testing::{CountingEntropy, FixedClock};

    fn req(method: &'static str) -> WriteRequest {
        WriteRequest {
            method,
            command: None,
            client: None,
        }
    }

    fn seed_test_store() -> (LibraryStore, Arc<AtomicUsize>) {
        let clock = Arc::new(FixedClock::at(1_794_776_400_000));
        let entropy = Arc::new(CountingEntropy::default());
        let servers = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (server, _) = servers.ensure_identity("desk").unwrap();
        let (store, _) = LibraryStore::create_in_memory(
            &server,
            req("library.create"),
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        let hook_calls = Arc::new(AtomicUsize::new(0));
        let hook_counter = Arc::clone(&hook_calls);
        store.on_history_input_change(Arc::new(move |_, _| {
            hook_counter.fetch_add(1, Ordering::Relaxed);
            Ok(())
        }));

        let scoped =
            req("test.seedCatalog").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        store
            .write(scoped, |write| {
                write.connection().execute_batch(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (100, 'artist', randomblob(16), 2),
                            (102, 'release_group', randomblob(16), 2),
                            (103, 'release', randomblob(16), 2),
                            (104, 'recording', randomblob(16), 2),
                            (105, 'track', randomblob(16), 2),
                            (106, 'recording', randomblob(16), 2);
                     INSERT INTO artist (id, public_uuid, display_name, match_name, listed, rev)
                     VALUES (100, randomblob(16), 'Moss Arcade', 'moss arcade', 1, 2);
                     INSERT INTO artist_credit (id, display_text, rev)
                     VALUES (101, 'Moss Arcade', 2);
                     INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, rev)
                     VALUES (101, 0, 100, 'Moss Arcade', 2);
                     INSERT INTO release_group (id, public_uuid, rev)
                     VALUES (102, randomblob(16), 2);
                     INSERT INTO release
                       (id, public_uuid, release_group_id, display_title,
                        display_artist_credit_id, tile_key, listed, plays, rev)
                     VALUES (103, randomblob(16), 102, 'Tin Weather', 101, 102, 1, 0, 2);
                     INSERT INTO recording
                       (id, public_uuid, display_title, display_artist_credit_id, rev)
                     VALUES (104, randomblob(16), 'Paper Kites', 101, 2),
                            (106, randomblob(16), 'Unrelated Song', 101, 2);
                     INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title,
                        display_artist_credit_id, listed, filed_title, plays, rev)
                     VALUES (105, randomblob(16), 104, 103, 'Paper Kites', 101, 1,
                             'paper kites', 0, 2);
                     INSERT INTO source
                       (id, role, public_uuid, server_id, name, kind, created_at_ms, rev)
                     VALUES (1, 'root', randomblob(16), 1, 'lib', 'master', 1, 2);
                     INSERT INTO source_item
                       (id, public_uuid, source_id, item_kind, provider_key,
                        first_seen_at_ms, current_recording_id, rev)
                     VALUES (10, randomblob(16), 1, 'file', 'a.flac', 1, 104, 2);
                     INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (10, 104, 105, 'new', 2);
                     INSERT INTO listener_recording_state
                       (listener_id, recording_id, plays, loved_sources, updated_at_revision, rev)
                     VALUES (1, 106, 5, 0, 2, 2);",
                )?;
                Ok(String::new())
            })
            .unwrap();
        (store, hook_calls)
    }

    #[test]
    fn lastfm_bind_updates_old_and_new_recording_totals_without_commit_hook_sync_all() {
        let (store, hook_calls) = seed_test_store();
        let history = History::new(&store);
        let account = history
            .ensure_service_account("lastfm", "tester", None)
            .unwrap();
        let batch = Batch {
            records: vec![ImportRecord {
                source_key: b"k-1".to_vec(),
                played_at_ms: 1_794_770_000_000,
                track: TrackText {
                    artist: "Moss Arcade".to_owned(),
                    album: Some("Tin Weather".to_owned()),
                    title: "Paper Kites".to_owned(),
                },
                ids: Identifiers::default(),
                payload_json: "{}".to_owned(),
            }],
            span: Span {
                from_ms: 1_794_760_000_000,
                to_ms: 1_794_780_000_000,
            },
            cursor: "{}".to_owned(),
        };
        history
            .ingest(Observations::Imports {
                account,
                batch: &batch,
                full: false,
            })
            .unwrap();
        assert_eq!(hook_calls.load(Ordering::Relaxed), 0);

        // Add replacement recording 107 + exclude old recording 104 for this scrobble subject.
        let scoped =
            req("test.moveTarget").scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE);
        store
            .write(scoped, |write| {
                let conn = write.connection();
                conn.execute_batch(
                    "INSERT INTO entity (id, kind, public_uuid, rev)
                     VALUES (107, 'recording', randomblob(16), 4),
                            (108, 'track', randomblob(16), 4),
                            (109, 'release_group', randomblob(16), 4),
                            (110, 'release', randomblob(16), 4);
                     INSERT INTO release_group (id, public_uuid, rev)
                     VALUES (109, randomblob(16), 4);
                     INSERT INTO release
                       (id, public_uuid, release_group_id, display_title,
                        display_artist_credit_id, tile_key, listed, plays, rev)
                     VALUES (110, randomblob(16), 109, 'Tin Weather', 101, 109, 1, 0, 4);
                     INSERT INTO recording
                       (id, public_uuid, display_title, display_artist_credit_id, rev)
                     VALUES (107, randomblob(16), 'Paper Kites', 101, 4);
                     INSERT INTO track
                       (id, public_uuid, recording_id, release_id, display_title,
                        display_artist_credit_id, listed, filed_title, plays, rev)
                     VALUES (108, randomblob(16), 107, 110, 'Paper Kites', 101, 1,
                             'paper kites', 0, 4);
                     INSERT INTO source_item
                       (id, public_uuid, source_id, item_kind, provider_key,
                        first_seen_at_ms, current_recording_id, rev)
                     VALUES (50, randomblob(16), 1, 'file', 'b.flac', 1, 107, 4);
                     INSERT INTO placement (source_item_id, recording_id, track_id, method, rev)
                     VALUES (50, 107, 108, 'new', 4);",
                )?;
                let subject_id: i64 = conn.query_row(
                    "SELECT id FROM source_item WHERE item_kind = 'scrobble_subject'",
                    [],
                    |r| r.get(0),
                )?;
                conn.execute(
                    "INSERT INTO curation_decision
                       (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                     VALUES (?1, 'exclude', 'actor', 'person',
                             json_object('sourceItemId', ?2, 'recordingId', 104, 'reason', NULL),
                             ?3, ?4)",
                    (
                        write.new_id()?.as_bytes(),
                        subject_id,
                        write.now_ms(),
                        write.rev(),
                    ),
                )?;
                Ok(String::new())
            })
            .unwrap();

        let (before_old_plays, before_old_track_plays, before_new_plays, before_new_track_plays): (
            i64,
            i64,
            i64,
            i64,
        ) = store
            .read(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT plays FROM listener_recording_state WHERE recording_id = 104",
                        [],
                        |r| r.get(0),
                    )?,
                    conn.query_row("SELECT plays FROM track WHERE id = 105", [], |r| r.get(0))?,
                    conn.query_row(
                        "SELECT coalesce((SELECT plays FROM listener_recording_state
                                          WHERE recording_id = 107), 0)",
                        [],
                        |r| r.get(0),
                    )?,
                    conn.query_row("SELECT plays FROM track WHERE id = 108", [], |r| r.get(0))?,
                ))
            })
            .unwrap();
        assert_eq!(
            (
                before_old_plays,
                before_old_track_plays,
                before_new_plays,
                before_new_track_plays
            ),
            (1, 1, 0, 0)
        );

        assert_eq!(history.match_library_for(account).unwrap(), 1);
        assert_eq!(hook_calls.load(Ordering::Relaxed), 0);
        let (old_plays, old_track_plays, new_plays, new_track_plays, unrelated_rev): (
            i64,
            i64,
            i64,
            i64,
            i64,
        ) = store
            .read(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT plays FROM listener_recording_state WHERE recording_id = 104",
                        [],
                        |r| r.get(0),
                    )?,
                    conn.query_row("SELECT plays FROM track WHERE id = 105", [], |r| r.get(0))?,
                    conn.query_row(
                        "SELECT plays FROM listener_recording_state WHERE recording_id = 107",
                        [],
                        |r| r.get(0),
                    )?,
                    conn.query_row("SELECT plays FROM track WHERE id = 108", [], |r| r.get(0))?,
                    conn.query_row(
                        "SELECT updated_at_revision FROM listener_recording_state
                         WHERE recording_id = 106",
                        [],
                        |r| r.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(old_plays, 0);
        assert_eq!(old_track_plays, 0);
        assert_eq!(new_plays, 1);
        assert_eq!(new_track_plays, 1);
        assert_eq!(unrelated_rev, 2);
    }

    #[test]
    fn spotify_apply_undo_skips_commit_hook_sync_all() {
        let (store, hook_calls) = seed_test_store();
        let history = History::new(&store);
        let run = crate::Id::from_bytes([7_u8; 16]);
        let streams = vec![SpotifyStream {
            ended_at_ms: 1_794_771_250_000,
            played_ms: 250_000,
            track_uri: "spotify:track:123".to_owned(),
            title: "Paper Kites".to_owned(),
            artist: "Moss Arcade".to_owned(),
            album: Some("Tin Weather".to_owned()),
            reason_start: None,
            reason_end: None,
            shuffle: Some(false),
            skipped: Some(false),
            offline: Some(false),
            offline_timestamp: None,
            incognito: Some(false),
            platform: Some(Platform::Mac),
            hardware_kind: None,
            via: Some(PlayedVia::App),
        }];
        history
            .apply_streams(req("test.apply"), run, streams, "test".to_owned())
            .unwrap();
        let after_apply: i64 = store
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT plays FROM listener_recording_state WHERE recording_id = 104",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(after_apply, 1);

        history.undo_streams(req("test.undo"), run).unwrap();
        let after_undo: i64 = store
            .read(|conn| {
                Ok(conn.query_row(
                    "SELECT plays FROM listener_recording_state WHERE recording_id = 104",
                    [],
                    |r| r.get(0),
                )?)
            })
            .unwrap();
        assert_eq!(after_undo, 0);
        assert_eq!(hook_calls.load(Ordering::Relaxed), 0);
    }
}
