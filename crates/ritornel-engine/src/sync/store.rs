//! What a plan is made from, read from the library, and what the last run left
//! written back to it.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

use ritornel_contract::{
    DeviceFormat, DeviceHow, DeviceRole, DeviceUnit, DeviceWhenFull, Format, ListKind, Query,
    SyncActionErrorCode,
};
use ritornel_device::{
    Description, Digest, Expected, MetadataMode, ObjectKey, ObjectKeyKind, ObjectPath, PlaySource,
    Signature, Token,
};
use ritornel_domain::payload::lossless;
use ritornel_domain::selection::Candidate;
use rusqlite::{Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};

use super::estimate::{FileSize, MasterFacts, NominalRatio, around, nominal_bytes};
use super::names::Names;
use super::plan::{
    Baseline, EndReason, Made, Master, Settings, Track, Unmade, canonical, signature_text,
};
use super::policy::{Policy, codec};
use super::preview::RowDetail;
use super::recover::{
    Found, Issued, IssuedKind, KnownRun, MarkerState, Settled, marker_state, settle,
};
use super::subset::{Rule, Unit, claim};
use ritornel_store::{InvalidationSet, ScopedWriteRequest, WriteScope};

use crate::library_store::Write;
use crate::list::{ListError, WITH_MERGED, row_keys, row_tracks};
use crate::transcode::{
    AudioAsset, Codec, GainTags, Mp3, Profile, ProjectionKey, RitornelId, Sent, SourceChoice,
    SourceCopy, Tags, Target, choose_source, out_of_band_projection_key, projection_key,
};
use crate::{Error, Id, LibraryStore, ServerStore, WriteRequest};
use ritornel_playback::FileFacts;

/// What a write of a sync's records is called. It changes nothing the library
/// shows.
pub(crate) const SYNC_METHOD: &str = "devices.record";

/// A source's query, as it is stored: what its list is of, its order, and its
/// filter with the version it was written in.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedQuery {
    /// What the list is of.
    pub list: ListKind,
    /// Which rows, and in what order.
    pub query: Query,
}

impl SavedQuery {
    /// The query as it is stored. A word this server does not know is
    /// refused, never stored.
    pub(crate) fn json(&self) -> Result<String, Error> {
        if self
            .query
            .filter
            .as_ref()
            .is_some_and(|f| f.predicate.list_only())
        {
            return Err(Error::Invalid(
                "this filter cannot be saved in device rules",
            ));
        }
        if !self.list.is_known() || !self.query.is_known() {
            return Err(Error::Corrupt(
                "a saved query holds a word this server does not know",
            ));
        }
        Ok(serde_json::to_string(self)?)
    }
}

/// A target's settings, as a plan needs them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSettings {
    /// Its format.
    pub format: DeviceFormat,
    /// The longest side of an embedded picture.
    pub cover_px: Option<u32>,
    /// Whether an MP3 also ends in an ID3v1 tag.
    pub id3v1: bool,
    /// The folder its files are under. `None` for the storage itself.
    pub music_root: Option<ObjectPath>,
    /// What is kept free, what it may hold, and what happens when it is full.
    pub room: Settings,
    /// The write speed last measured.
    pub write_bps: Option<u64>,
}

/// Where a master is.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Place {
    /// The root it is in, by name, where that is this server's.
    root: Option<String>,
    rel_path: String,
    /// What the scan recorded of its file.
    facts: FileFacts,
}

/// What a wanted track is written from.
#[derive(Debug, Clone)]
struct Recipe {
    place: Place,
    asset: AudioAsset,
    facts: FileFacts,
    gain: GainTags,
    sent: Sent,
    tags: Tags,
    art: Option<Id>,
    album: Option<Id>,
    duration_ms: u32,
}

/// Out-of-band track metadata and cover reference for a wanted track, available
/// without reading the audio master file on disk.
#[derive(Debug, Clone)]
pub struct TrackMetadataRecipe {
    /// Display tags (already masked for the device's metadata mode).
    pub tags: Tags,
    /// Cover picture ID when covers are enabled and the album has one.
    pub art: Option<Id>,
    /// Canonical release ID used to correlate tracks of one album on device.
    pub album: Option<Id>,
    /// Audio duration in milliseconds.
    pub duration_ms: u32,
}

/// What [`super::Plan::of`] is given of the library, and what its actions are
/// carried out with.
#[derive(Debug)]
pub struct SyncInputs {
    /// The library's revision.
    pub revision: i64,
    /// The target's settings.
    pub settings: SyncSettings,
    /// The open epoch: its number and its root.
    pub epoch: Option<(u64, Token)>,
    /// What is wanted, in claim order.
    pub units: Vec<Unit>,
    /// Every track of it, by its appearance's row.
    pub tracks: HashMap<i64, Track>,
    /// What was recorded as written.
    pub baselines: Vec<Baseline>,
    /// The files an earlier run found to be other than recorded, by key: they
    /// are signed before a plan is made.
    pub doubted: BTreeSet<ObjectKey>,
    recipes: HashMap<i64, Recipe>,
    places: HashMap<i64, Vec<Place>>,
    roots: HashMap<String, PathBuf>,
}

impl SyncInputs {
    /// Whether what a wanted or recorded appearance is made from is there
    /// now. It looks at the files and opens none. Nothing was read of any
    /// other, so it is never said to be gone.
    pub fn master(&self, appearance: i64) -> Master {
        self.places
            .get(&appearance)
            .map_or(Master::Unreachable, |places| state_of(places, &self.roots))
    }

    /// The records a plan stands on, for a device whose marker says this of
    /// it: none where it begins again, since nothing on it is known then.
    pub fn baselines_for(&self, state: MarkerState) -> &[Baseline] {
        if state.needs_adopting() {
            &[]
        } else {
            &self.baselines
        }
    }

    /// What a wanted track's file is written from: its master, how it is
    /// sent, its tags, and the picture that goes with it. `None` for one
    /// with no file to write, or whose master this server has no folder for.
    pub fn recipe(
        &self,
        appearance: i64,
    ) -> Option<(crate::transcode::Master, Sent, Tags, Option<Id>)> {
        let recipe = self.recipes.get(&appearance)?;
        let root = self.roots.get(recipe.place.root.as_ref()?)?;
        crate::walk::confined(root, &recipe.place.rel_path).then(|| {
            (
                crate::transcode::Master {
                    path: crate::walk::under(root, &recipe.place.rel_path),
                    asset: recipe.asset,
                    facts: recipe.facts,
                    gain: Some(recipe.gain),
                },
                recipe.sent,
                recipe.tags.clone(),
                recipe.art,
            )
        })
    }

    /// Out-of-band track metadata, cover art reference, release ID, and
    /// duration for `appearance`, without requiring the audio master on disk.
    pub fn metadata(&self, appearance: i64) -> Option<TrackMetadataRecipe> {
        let recipe = self.recipes.get(&appearance)?;
        Some(TrackMetadataRecipe {
            tags: recipe.tags.clone(),
            art: recipe.art,
            album: recipe.album,
            duration_ms: recipe.duration_ms,
        })
    }
}

/// The files that the song ?1 is made from, by its own rows and those of what
/// was merged into it. The last line would do alone, but by no index.
/// Statistics of a library that was tiny or empty would have SQLite go through
/// every file: `CROSS JOIN` keeps the order, and `NOT INDEXED` looks each file
/// up by its row ID.
const MASTERS_NOW: &str = "
    SELECT s.public_uuid = ?2, lr.name, si.provider_key, si.size_bytes, si.mtime_ms
    FROM track asked
    LEFT JOIN entity_successor s_asked ON s_asked.entity_id = asked.id
    JOIN placement a ON a.track_id IN (
      SELECT coalesce(s_asked.successor_id, asked.id)
      UNION ALL SELECT entity_id FROM entity_successor
                WHERE successor_id = coalesce(s_asked.successor_id, asked.id))
    LEFT JOIN entity_successor sa ON sa.entity_id = a.track_id
    CROSS JOIN source_item si NOT INDEXED
      ON si.id = a.source_item_id AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
    JOIN source_item_revision sr ON sr.id = si.current_revision_id
                                AND sr.audio_asset_id IS NOT NULL
    JOIN source src ON src.id = si.source_id
    JOIN source lr ON lr.id = src.root_id AND lr.kind = 'master'
    JOIN server s ON s.id = lr.server_id
    WHERE asked.public_uuid = ?1
      AND coalesce(sa.successor_id, a.track_id)
        = coalesce(s_asked.successor_id, asked.id)";

/// Whether any of these places has its file now, as it was scanned.
fn state_of(places: &[Place], roots: &HashMap<String, PathBuf>) -> Master {
    let mut away = false;
    for place in places {
        let Some(root) = place.root.as_ref().and_then(|root| roots.get(root)) else {
            away = true;
            continue;
        };
        let found = std::fs::metadata(crate::walk::under(root, &place.rel_path));
        match found {
            // A folder that has become a link is not followed to one.
            _ if !crate::walk::confined(root, &place.rel_path) => away = true,
            Ok(found) if found.is_file() && FileFacts::of(&found) == place.facts => {
                return Master::Here;
            }
            // Cut short or written over since the scan, it may hold another
            // song or none. It is not the master until a scan says so.
            Ok(found) if found.is_file() => away = true,
            // Its root is there, and it is not in it.
            Err(gone) if gone.kind() == std::io::ErrorKind::NotFound && root.is_dir() => {}
            Ok(_) => {}
            Err(_) => away = true,
        }
    }
    if away {
        Master::Unreachable
    } else {
        Master::Gone
    }
}

/// One copy of a track, as the library has it.
struct CopyRow {
    candidate: Candidate,
    codec: String,
    container: Option<String>,
    place: Place,
    asset: AudioAsset,
    facts: FileFacts,
    gain: Option<GainTags>,
    item: Id,
    revision: i64,
    duration_ms: u64,
}

/// What the scan recorded of a file, from its size and its time. One that the
/// scan left without them matches no file.
fn facts(size: Option<i64>, mtime_ms: Option<i64>) -> FileFacts {
    FileFacts {
        size_bytes: size
            .and_then(|size| u64::try_from(size).ok())
            .unwrap_or(u64::MAX),
        mtime_ms: mtime_ms.unwrap_or(i64::MIN),
    }
}

/// Every copy of these appearances: those in this server's roots with where
/// they are, and another server's as away. Each has a list, if an empty one,
/// so that one with none was not asked for.
fn copies(
    connection: &Connection,
    server: Id,
    appearances: &[i64],
) -> Result<HashMap<i64, Vec<CopyRow>>, Error> {
    // `CROSS JOIN` keeps the sources inside, so that the appearances are
    // looked up once and not once for each root.
    let mut statement = connection.prepare(&format!(
        "SELECT coalesce(sta.successor_id, a.track_id), si.id, aa.id, aa.lossless,
                aa.sample_rate_hz, aa.bit_depth, aa.bitrate_kbps,
                si.missing_since_ms IS NOT NULL, aa.codec,
                sr.container, s.public_uuid = ?2, lr.name,
                si.provider_key, aa.hash_scheme, aa.audio_hash, si.size_bytes, si.mtime_ms,
                coalesce(rg.gain_read, 0), rg.track_gain_db, rg.track_peak, rg.album_gain_db,
                rg.album_peak, si.public_uuid, sr.id, aa.duration_ms
         FROM placement a
         LEFT JOIN entity_successor sta ON sta.entity_id = a.track_id
         JOIN source_item si ON si.id = a.source_item_id
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         CROSS JOIN source src ON src.id = si.source_id
         CROSS JOIN source lr ON lr.id = src.root_id AND lr.kind = 'master'
         JOIN server s ON s.id = lr.server_id
         LEFT JOIN source_item_facts rg ON rg.revision_id = sr.id
         WHERE a.track_id IN {WITH_MERGED}
           AND si.retired_at_ms IS NULL
           AND si.item_kind = 'file'"
    ))?;
    let asked = serde_json::to_string(appearances)?;
    let rows = statement.query_map((asked, server.as_bytes()), |row| {
        let ours: bool = row.get(10)?;
        let codec: String = row.get(8)?;
        let facts = facts(row.get(15)?, row.get(16)?);
        let read: bool = row.get(17)?;
        Ok((
            row.get::<_, i64>(0)?,
            CopyRow {
                candidate: Candidate {
                    source_item: ritornel_domain::SourceItemKey::from_raw(row.get(1)?),
                    asset: ritornel_domain::AudioAssetKey::from_raw(row.get(2)?),
                    // By the codec as well: an asset scanned under an earlier
                    // rule keeps what that said of it.
                    lossless: row.get::<_, bool>(3)? && lossless(&codec),
                    sample_rate_hz: row.get(4)?,
                    bit_depth: row.get(5)?,
                    bitrate_kbps: row.get(6)?,
                    missing: row.get::<_, bool>(7)? || !ours,
                },
                codec,
                container: row.get(9)?,
                place: Place {
                    root: ours.then(|| row.get(11)).transpose()?,
                    rel_path: row.get(12)?,
                    facts,
                },
                asset: AudioAsset {
                    scheme: row.get(13)?,
                    hash: row.get::<_, [u8; 32]>(14)?.into(),
                },
                facts,
                gain: if read {
                    Some(crate::replay_gain::columns(row, 18)?)
                } else {
                    None
                },
                item: Id::from_bytes(row.get(22)?),
                revision: row.get(23)?,
                duration_ms: u64::try_from(row.get::<_, i64>(24)?).unwrap_or(0),
            },
        ))
    })?;
    let mut found: HashMap<i64, Vec<CopyRow>> =
        appearances.iter().map(|one| (*one, Vec::new())).collect();
    for row in rows {
        let (appearance, copy) = row?;
        if let Some(copies) = found.get_mut(&appearance) {
            copies.push(copy);
        }
    }
    Ok(found)
}

/// What a track shows, which its file is named and tagged with.
pub(super) struct Shown {
    id: Id,
    /// Its album's row.
    pub(super) release: Option<i64>,
    album: Option<Id>,
    pub(super) title: Option<String>,
    pub(super) artist: Option<String>,
    pub(super) album_title: Option<String>,
    pub(super) album_artist: Option<String>,
    disc: Option<u32>,
    several_discs: bool,
    track: Option<u32>,
    year: Option<u16>,
    pub(super) art: Option<(Id, blake3::Hash)>,
}

/// What each of these appearances shows. One that was merged into another, or
/// whose recording has no row, shows nothing, and one with no entry was not
/// asked for.
pub(super) fn shown(
    connection: &Connection,
    appearances: &[i64],
) -> Result<HashMap<i64, Option<Shown>>, Error> {
    let mut statement = connection.prepare(
        "SELECT ta.id, ta.public_uuid, rel.public_uuid,
                coalesce(ta.display_title, rec.display_title),
                ac.display_text, rel.display_title, rac.display_text, ta.display_disc_number,
                ta.display_track_number, rel.display_year, pic.public_uuid, pic.content_hash,
                coalesce(discs.several, 0), rel.id
         FROM track ta
         LEFT JOIN entity_successor sr ON sr.entity_id = ta.recording_id
         JOIN recording rec ON rec.id = coalesce(sr.successor_id, ta.recording_id)
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, ta.release_id)
         LEFT JOIN artist_credit ac
           ON ac.id = coalesce(ta.display_artist_credit_id, rec.display_artist_credit_id)
         LEFT JOIN artist_credit rac ON rac.id = rel.display_artist_credit_id
         LEFT JOIN image pic ON pic.id = rel.display_image_id
         LEFT JOIN (SELECT release_id, count(DISTINCT display_disc_number) > 1 AS several
                    FROM track other
                    WHERE release_id IN (SELECT release_id FROM track
                                         WHERE id IN (SELECT value FROM json_each(?1)))
                      AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = other.id)
                    GROUP BY release_id) discs ON discs.release_id = ta.release_id
         WHERE ta.id IN (SELECT value FROM json_each(?1))
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ta.id)",
    )?;
    let number = |row: &Row<'_>, at: usize| -> rusqlite::Result<Option<u32>> {
        Ok(row
            .get::<_, Option<i64>>(at)?
            .and_then(|n| u32::try_from(n).ok()))
    };
    let rows = statement.query_map([serde_json::to_string(appearances)?], |row| {
        let art: Option<[u8; 16]> = row.get(10)?;
        let hash: Option<Vec<u8>> = row.get(11)?;
        Ok((
            row.get::<_, i64>(0)?,
            Shown {
                id: Id::from_bytes(row.get(1)?),
                album: row.get::<_, Option<[u8; 16]>>(2)?.map(Id::from_bytes),
                title: row.get(3)?,
                artist: row.get(4)?,
                album_title: row.get(5)?,
                album_artist: row.get(6)?,
                disc: number(row, 7)?,
                track: number(row, 8)?,
                year: number(row, 9)?.and_then(|year| u16::try_from(year).ok()),
                art: art.zip(hash).map(|(art, hash)| {
                    let hash = <[u8; 32]>::try_from(hash.as_slice())
                        .map_or_else(|_| blake3::hash(&hash), blake3::Hash::from_bytes);
                    (Id::from_bytes(art), hash)
                }),
                several_discs: row.get(12)?,
                release: row.get(13)?,
            },
        ))
    })?;
    let mut found: HashMap<i64, Option<Shown>> =
        appearances.iter().map(|one| (*one, None)).collect();
    for row in rows {
        let (appearance, shown) = row?;
        found.insert(appearance, Some(shown));
    }
    Ok(found)
}

fn settings(connection: &Connection, target: i64) -> Result<SyncSettings, Error> {
    let unsigned = |row: &Row<'_>, at: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row
            .get::<_, Option<i64>>(at)?
            .and_then(|n| u64::try_from(n).ok()))
    };
    let (format, settings) = connection.query_row(
        "SELECT format_json, cover_px, id3v1, music_root, reserve_bytes, limit_bytes, when_full,
                write_bps
         FROM device WHERE id = ?1",
        [target],
        |row| {
            let format: String = row.get(0)?;
            let when_full: String = row.get(6)?;
            Ok((
                format,
                (
                    unsigned(row, 1)?.and_then(|px| u32::try_from(px).ok()),
                    row.get(2)?,
                    row.get(3)?,
                    Settings {
                        reserve_bytes: unsigned(row, 4)?,
                        limit_bytes: unsigned(row, 5)?,
                        when_full: if when_full == "fill" {
                            DeviceWhenFull::Fill
                        } else {
                            DeviceWhenFull::Ask
                        },
                    },
                    unsigned(row, 7)?,
                ),
            ))
        },
    )?;
    let (cover_px, id3v1, music_root, room, write_bps): (_, _, String, _, _) = settings;
    let music_root = match music_root.as_str() {
        "" => None,
        root => {
            Some(ObjectPath::new(root).ok_or(Error::Corrupt("a device's music root is no path"))?)
        }
    };
    Ok(SyncSettings {
        format: serde_json::from_str(&format)?,
        cover_px,
        id3v1,
        music_root,
        room,
        write_bps,
    })
}

type StoredRule = (Id, DeviceRole, DeviceUnit, SavedQuery, Option<usize>);

/// A target's rules as they are stored: the ID of each, its role, its unit, its
/// query, and how many rows it takes.
fn stored_rules(connection: &Connection, target: i64) -> Result<Vec<StoredRule>, Error> {
    type Stored = (Id, String, String, String, Option<i64>);
    let mut statement = connection.prepare(
        "SELECT public_uuid, role, unit, query_json, row_limit FROM sync_rule
         WHERE device_id = ?1 ORDER BY position",
    )?;
    let stored: Vec<Stored> = statement
        .query_map([target], |row| {
            Ok((
                Id::from_bytes(row.get(0)?),
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    stored
        .into_iter()
        .map(|(id, role, unit, query, limit)| {
            let role = match role.as_str() {
                "always" => DeviceRole::Always,
                "exclude" => DeviceRole::Exclude,
                _ => DeviceRole::InOrder,
            };
            let unit = if unit == "albums" {
                DeviceUnit::Albums
            } else {
                DeviceUnit::Tracks
            };
            let limit = limit.and_then(|limit| usize::try_from(limit).ok());
            Ok((id, role, unit, serde_json::from_str(&query)?, limit))
        })
        .collect()
}

fn rules(connection: &Connection, target: i64, now_ms: i64) -> Result<Vec<Rule>, ListError> {
    let mut rules = Vec::new();
    for (id, role, unit, saved, limit) in stored_rules(connection, target)? {
        let rows = row_tracks(connection, saved.list, &saved.query, limit, now_ms)?;
        rules.push(Rule {
            id,
            role,
            unit,
            rows,
        });
    }
    Ok(rules)
}

/// Which of these songs a target's rules want, asked of each song by its own
/// row: whether a rule names it, or the album it is on. All it has in common
/// with [`rules`] is how a rule is stored, and which rows a query lists.
fn asked_for(
    connection: &Connection,
    target: i64,
    now_ms: i64,
    songs: &[i64],
) -> Result<HashSet<i64>, ListError> {
    let mut album = connection.prepare(
        "SELECT r.tile_key FROM track ta
         LEFT JOIN entity_successor srel ON srel.entity_id = ta.release_id
         JOIN release r ON r.id = coalesce(srel.successor_id, ta.release_id)
         WHERE ta.id = ?1 AND ta.filed_title IS NOT NULL AND r.listed = 1",
    )?;
    let (mut wanted, mut excluded) = (HashSet::new(), HashSet::new());
    for (_, role, _, saved, limit) in stored_rules(connection, target)? {
        let rows = row_keys(connection, &saved.list, &saved.query, limit, now_ms)?;
        let rows: HashSet<i64> = rows.into_iter().collect();
        let named = match role {
            DeviceRole::Exclude => &mut excluded,
            _ => &mut wanted,
        };
        for song in songs {
            let key: Option<i64> = match saved.list {
                ListKind::Tracks => Some(*song),
                _ => album
                    .query_row([song], |row| row.get(0))
                    .optional()?
                    .flatten(),
            };
            if key.is_some_and(|key| rows.contains(&key)) {
                named.insert(*song);
            }
        }
    }
    Ok(&wanted - &excluded)
}

fn signature(bytes: i64, sampled: [u8; 32]) -> Signature {
    Signature {
        bytes: u64::try_from(bytes).unwrap_or(0),
        sampled: Digest(sampled),
    }
}

fn baselines(
    connection: &Connection,
    target: i64,
    key_kind: ObjectKeyKind,
) -> Result<Vec<Baseline>, Error> {
    let mut statement = connection.prepare(
        "SELECT so.id, now.id, now.public_uuid, rel.public_uuid, so.object_key, so.projection_key,
                so.size_bytes, so.sampled_hash
         FROM device_object so
         JOIN device_epoch e ON e.id = so.epoch_id AND e.ended_at_ms IS NULL
         LEFT JOIN entity_successor sta ON sta.entity_id = so.track_id
         JOIN track now ON now.id = coalesce(sta.successor_id, so.track_id)
         LEFT JOIN entity_successor srel ON srel.entity_id = now.release_id
         LEFT JOIN release rel ON rel.id = coalesce(srel.successor_id, now.release_id)
         WHERE so.device_id = ?1 AND so.ended_at_ms IS NULL ORDER BY so.object_key",
    )?;
    let rows = statement.query_map([target], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, i64>(1)?,
            Id::from_bytes(row.get(2)?),
            row.get::<_, Option<[u8; 16]>>(3)?.map(Id::from_bytes),
            row.get::<_, String>(4)?,
            ProjectionKey::from_bytes(row.get(5)?),
            signature(row.get(6)?, row.get(7)?),
        ))
    })?;
    let mut found = Vec::new();
    for row in rows {
        let (object, appearance, id, album, raw_key, key, signature) = row?;
        let object_key = ObjectKey::from_storage(key_kind, &raw_key)
            .ok_or(Error::Corrupt("a recorded sync object has an invalid key"))?;
        found.push(Baseline {
            object,
            appearance,
            id,
            album,
            object_key,
            key,
            signature,
        });
    }
    Ok(found)
}

/// The keys of a target that a run found to hold something else than was
/// recorded, and that nothing has settled since.
fn doubted(
    connection: &Connection,
    target: i64,
    key_kind: ObjectKeyKind,
) -> Result<BTreeSet<ObjectKey>, Error> {
    let mut statement = connection.prepare(
        "SELECT coalesce(so.object_key, a.object_key) FROM sync_action a
         LEFT JOIN device_object so ON so.id = a.object_id
         WHERE a.device_id = ?1 AND a.state = 'conflict'
           AND coalesce(so.object_key, a.object_key) IS NOT NULL",
    )?;
    let raw: Vec<String> = statement
        .query_map([target], |row| row.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(raw
        .into_iter()
        .filter_map(|text| ObjectKey::from_storage(key_kind, &text))
        .collect())
}

pub(super) fn epoch(
    connection: &Connection,
    target: i64,
) -> Result<Option<(i64, u64, Token)>, Error> {
    Ok(connection
        .query_row(
            "SELECT id, number, root_uuid FROM device_epoch
             WHERE device_id = ?1 AND ended_at_ms IS NULL",
            [target],
            |row| {
                Ok((
                    row.get(0)?,
                    u64::try_from(row.get::<_, i64>(1)?).unwrap_or(0),
                    Token(row.get(2)?),
                ))
            },
        )
        .optional()?)
}

pub(super) fn target_row(connection: &Connection, target: Id) -> Result<i64, Error> {
    connection
        .query_row(
            "SELECT id FROM device WHERE public_uuid = ?1",
            [target.as_bytes()],
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("no such device"))
}

/// The bitrate a lossy format is shown with.
fn kbps(target: Target) -> Option<u32> {
    match target {
        Target::Mp3 { mode: Mp3::V0 } => Some(245),
        Target::Mp3 { mode: Mp3::V2 } => Some(190),
        Target::Mp3 {
            mode: Mp3::Cbr(kbps),
        } => Some(u32::from(kbps)),
        Target::Opus { bitrate_kbps, .. } => Some(u32::from(bitrate_kbps)),
        Target::Flac {} => None,
    }
}

fn master_format(copy: &CopyRow) -> Format {
    let number = |n: Option<i64>| n.and_then(|n| u32::try_from(n).ok());
    Format {
        codec: copy.codec.clone(),
        lossless: copy.candidate.lossless,
        bit_depth: number(copy.candidate.bit_depth),
        sample_rate_hz: number(Some(copy.candidate.sample_rate_hz)).unwrap_or(0),
        bitrate_kbps: number(copy.candidate.bitrate_kbps).filter(|_| !copy.candidate.lossless),
    }
}

fn encoded_format(profile: Profile, from: &Format) -> Format {
    let lossless = matches!(profile.target, Target::Flac {});
    Format {
        codec: codec(profile.target).extension().to_owned(),
        lossless,
        // A depth that is not known is brought down to the ceiling.
        bit_depth: match (from.bit_depth, profile.dsp.max_bits.map(u32::from)) {
            (Some(bits), Some(max)) => Some(bits.min(max)),
            (bits, max) => bits.or(max),
        }
        .filter(|_| lossless),
        sample_rate_hz: profile
            .dsp
            .max_rate_hz
            .map_or(from.sample_rate_hz, |max| max.min(from.sample_rate_hz)),
        bitrate_kbps: kbps(profile.target),
    }
}

/// What is known of an encode: its length, and whether it is in the cache.
pub type KnownEncode = Option<(u64, bool)>;

/// A track whose source was chosen, before its size is worked out.
struct Chosen<'a> {
    appearance: i64,
    copy: &'a CopyRow,
    codec: Codec,
    sent: Sent,
    how: DeviceHow,
    key: ProjectionKey,
    known: KnownEncode,
}

/// What a file's length is worked out from.
struct Estimates<'a> {
    ratios: HashMap<String, NominalRatio>,
    written: HashMap<i64, Vec<&'a Baseline>>,
    cover_px: Option<u32>,
    metadata_mode: MetadataMode,
}

impl Estimates<'_> {
    fn facts(copy: &CopyRow) -> MasterFacts {
        MasterFacts {
            bytes: copy.facts.size_bytes,
            duration_ms: copy.duration_ms,
            rate_hz: copy.candidate.sample_rate_hz,
            bits: copy.candidate.bit_depth,
        }
    }

    fn learn(&mut self, chosen: &Chosen<'_>) -> Result<(), Error> {
        if let (Sent::Encoded(profile), Some((real, _))) = (chosen.sent, chosen.known) {
            self.ratios
                .entry(profile.canonical_json().map_err(Error::Io)?)
                .or_default()
                .learn(real, nominal_bytes(Self::facts(chosen.copy), profile));
        }
        Ok(())
    }

    /// The best that is known of a file's length: what it came to when it was
    /// written, what its encode came to, its master's where that is sent, or
    /// its nominal length as this library's encodes have really come to.
    fn size(&self, chosen: &Chosen<'_>) -> Result<FileSize, Error> {
        let exact = |bytes| FileSize { bytes, exact: true };
        let written = self.written.get(&chosen.appearance);
        if let Some(baseline) =
            written.and_then(|written| canonical(written.iter().copied(), Some(&chosen.key)))
            && baseline.key.same_audio(&chosen.key)
        {
            return Ok(FileSize {
                bytes: baseline.signature.bytes,
                // Out-of-band tags/cover do not change the audio file's bytes;
                // embedded tags or pictures come to another length.
                exact: self.metadata_mode == MetadataMode::OutOfBand || baseline.key == chosen.key,
            });
        }
        let around = around(self.cover_px);
        Ok(match (chosen.sent, chosen.known) {
            (Sent::AsIs(_), _) => exact(chosen.copy.facts.size_bytes),
            // Its audio is known, and what is written around it is not yet.
            (Sent::Encoded(_), Some((bytes, _))) => FileSize {
                bytes: bytes + around,
                exact: false,
            },
            (Sent::Encoded(profile), None) => {
                let nominal = nominal_bytes(Self::facts(chosen.copy), profile);
                let ratio = self
                    .ratios
                    .get(&profile.canonical_json().map_err(Error::Io)?)
                    .copied()
                    .unwrap_or_default();
                FileSize {
                    bytes: ratio.correct(nominal) + around,
                    exact: false,
                }
            }
        })
    }
}

fn tags(shown: &Shown, gain: GainTags, library: Id, item: Id) -> Tags {
    Tags {
        title: shown.title.clone(),
        artist: shown.artist.clone(),
        album: shown.album_title.clone(),
        album_artist: shown.album_artist.clone(),
        track: shown.track,
        disc: shown.disc,
        year: shown.year,
        genre: None,
        replay_gain: gain,
        id: Some(RitornelId {
            library,
            source_item: item,
            appearance: shown.id,
        }),
    }
}

fn names(shown: &Shown) -> Names {
    Names {
        album_artist: shown.album_artist.clone().or_else(|| shown.artist.clone()),
        album: shown.album_title.clone(),
        title: shown.title.clone(),
        disc: shown.disc.filter(|_| shown.several_discs),
        track: shown.track,
    }
}

/// Why there is no plan where what was read for one cannot be trusted to have
/// every song the rules want: a song left out may be removed.
fn not_certain() -> ListError {
    tracing::warn!("no sync is planned: what was read may leave out songs the rules want");
    ListError::Invalid("it is not certain which songs its rules want: nothing is synced".to_owned())
}

struct BuiltTracks {
    tracks: HashMap<i64, Track>,
    recipes: HashMap<i64, Recipe>,
}

fn build_tracks(
    read: &Read,
    settings: &SyncSettings,
    library: Id,
    plays: &[&str],
    metadata_mode: MetadataMode,
    known: &impl Fn(Profile, AudioAsset, GainTags) -> Result<KnownEncode, Error>,
) -> Result<BuiltTracks, ListError> {
    let policy =
        Policy::of(&settings.format, plays).map_err(|bad| ListError::Invalid(bad.to_string()))?;
    let mut estimates = Estimates {
        ratios: HashMap::new(),
        written: HashMap::new(),
        cover_px: match metadata_mode {
            MetadataMode::Embedded => settings.cover_px,
            MetadataMode::OutOfBand => None,
        },
        metadata_mode,
    };
    for baseline in &read.baselines {
        estimates
            .written
            .entry(baseline.appearance)
            .or_default()
            .push(baseline);
    }
    let mut chosen = Vec::new();
    let mut tracks = HashMap::new();
    let mut recipes = HashMap::new();
    for appearance in read.units.iter().flat_map(|unit| &unit.tracks).copied() {
        let Some(shown) = read.shown.get(&appearance).ok_or_else(not_certain)? else {
            continue;
        };
        let track = |file| Track {
            appearance,
            id: shown.id,
            album: shown.album,
            names: names(shown),
            file,
        };
        let rows = read.copies.get(&appearance).ok_or_else(not_certain)?;
        let offered: Vec<SourceCopy<'_>> = rows
            .iter()
            .map(|copy| SourceCopy {
                candidate: &copy.candidate,
                codec: &copy.codec,
                container: copy.container.as_deref(),
            })
            .collect();
        let accepts = |codec: Codec| plays.contains(&codec.extension());
        let choice = choose_source(&offered, policy.profile(), accepts).map_err(Error::Io)?;
        let (candidate, pass) = match choice {
            SourceChoice::PassThrough(candidate, codec) => (candidate, Some(codec)),
            SourceChoice::Encode(candidate) => (candidate, None),
            SourceChoice::Blocked(why) => {
                use ritornel_contract::transcode::TranscodeBlocked;
                let why = match why {
                    TranscodeBlocked::NoFormat => Unmade::NoFormat,
                    _ => Unmade::NoMaster,
                };
                tracks.insert(appearance, track(Err(why)));
                continue;
            }
        };
        let copy = rows
            .iter()
            .find(|copy| copy.candidate == *candidate)
            .ok_or(Error::Corrupt("a source was chosen from no copy"))?;
        let gain = match (copy.gain, metadata_mode) {
            // A figure that came later would change the tags it is sent with.
            (None, MetadataMode::Embedded) => {
                return Err(ListError::Engine(Error::ReplayGainUnread));
            }
            (gain, _) => gain.unwrap_or_default(),
        };
        let (sent, how, codec) = match pass {
            Some(codec) => (Sent::AsIs(codec), DeviceHow::AsIs, codec),
            None => {
                let (sent, how) =
                    policy.encoded(&copy.codec, candidate.sample_rate_hz, candidate.bit_depth);
                (sent, how, codec(policy.profile().target))
            }
        };
        let mut tags = tags(shown, gain, library, copy.item);
        let picture = shown.art.map(|(_, hash)| hash).zip(settings.cover_px);
        let key = match metadata_mode {
            MetadataMode::Embedded => {
                let id3v1 = settings.id3v1 && codec == Codec::Mp3;
                projection_key(copy.asset, sent, &tags, picture, id3v1)
            }
            MetadataMode::OutOfBand => {
                // Out-of-band MTP metadata carries title, artist, album,
                // album_artist, track, genre, album identity, and cover art;
                // mask out fields the device ignores so edits to them never
                // cause spurious retags.
                tags.disc = None;
                tags.year = None;
                tags.replay_gain = GainTags::default();
                out_of_band_projection_key(copy.asset, sent, &tags, picture, shown.album)
            }
        }
        .map_err(Error::Io)?;
        let known = match sent {
            Sent::AsIs(_) => None,
            Sent::Encoded(profile) => known(profile, copy.asset, gain)?,
        };
        recipes.insert(
            appearance,
            Recipe {
                place: copy.place.clone(),
                asset: copy.asset,
                facts: copy.facts,
                gain,
                sent,
                tags,
                art: shown
                    .art
                    .map(|(art, _)| art)
                    .filter(|_| settings.cover_px.is_some()),
                album: shown.album,
                duration_ms: u32::try_from(copy.duration_ms).unwrap_or(u32::MAX),
            },
        );
        let one = Chosen {
            appearance,
            copy,
            codec,
            sent,
            how,
            key,
            known,
        };
        estimates.learn(&one)?;
        chosen.push((one, track(Err(Unmade::NoMaster))));
    }
    for (one, mut track) in chosen {
        let from = master_format(one.copy);
        track.file = Ok(Made {
            key: one.key,
            codec: one.codec,
            how: one.how,
            size: estimates.size(&one)?,
            encode_ms: match (one.sent, one.known) {
                (Sent::AsIs(_), _) | (_, Some((_, true))) => 0,
                // At least something, so that it is one to be made.
                _ => one.copy.duration_ms.max(1),
            },
            item: one.copy.candidate.source_item.raw(),
            revision: one.copy.revision,
            to: match one.sent {
                Sent::AsIs(_) => from.clone(),
                Sent::Encoded(profile) => encoded_format(profile, &from),
            },
            from,
        });
        tracks.insert(one.appearance, track);
    }
    Ok(BuiltTracks { tracks, recipes })
}

/// One library snapshot of a target's sync inputs, reusable across several
/// candidate formats so only one format's [`SyncInputs`] lives in memory at a
/// time.
pub struct SyncSnapshot {
    library: Id,
    metadata_mode: MetadataMode,
    read: Read,
    places: HashMap<i64, Vec<Place>>,
    roots: HashMap<String, PathBuf>,
}

impl std::fmt::Debug for SyncSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SyncSnapshot")
            .field("library", &self.library)
            .field("revision", &self.read.revision)
            .field("units", &self.read.units.len())
            .field("baselines", &self.read.baselines.len())
            .finish()
    }
}

impl SyncSnapshot {
    /// What was recorded as written on the device in this snapshot.
    pub fn baselines(&self) -> &[Baseline] {
        &self.read.baselines
    }

    /// Builds [`SyncInputs`] for one candidate `format` from this snapshot.
    pub fn inputs_for(
        &self,
        plays: &[&str],
        format: DeviceFormat,
        known: impl Fn(Profile, AudioAsset, GainTags) -> Result<KnownEncode, Error>,
    ) -> Result<SyncInputs, ListError> {
        let mut settings = self.read.settings.clone();
        settings.format = format;
        let BuiltTracks { tracks, recipes } = build_tracks(
            &self.read,
            &settings,
            self.library,
            plays,
            self.metadata_mode,
            &known,
        )?;
        Ok(SyncInputs {
            revision: self.read.revision,
            settings,
            epoch: self.read.epoch,
            units: self.read.units.clone(),
            tracks,
            baselines: self.read.baselines.clone(),
            doubted: self.read.doubted.clone(),
            recipes,
            places: self.places.clone(),
            roots: self.roots.clone(),
        })
    }
}

fn places_of(copies: &HashMap<i64, Vec<CopyRow>>) -> HashMap<i64, Vec<Place>> {
    copies
        .iter()
        .map(|(&appearance, rows)| {
            (
                appearance,
                rows.iter().map(|copy| copy.place.clone()).collect(),
            )
        })
        .collect()
}

impl LibraryStore {
    /// As [`sync_inputs_in`](Self::sync_inputs_in), in the target's own
    /// format.
    #[cfg(test)]
    pub fn sync_inputs(
        &self,
        target: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
        device: &Description,
        known: impl Fn(Profile, AudioAsset, GainTags) -> Result<KnownEncode, Error>,
    ) -> Result<SyncInputs, ListError> {
        self.sync_inputs_in(target, server, roots, device, None, known)
    }

    /// Which current source claims each appearance for `target`, in claim
    /// order (`always` before `rule`, after `leave_out` exclusions). If any
    /// saved rule query is invalid, returns an empty map so tracks degrade
    /// cleanly to the unclaimed group instead of misattributing across rules.
    pub fn sync_rule_claims(&self, target: Id) -> Result<HashMap<i64, Id>, Error> {
        let now_ms = self.clock_now_ms();
        let found = self.read_snapshot(move |connection| {
            let row = target_row(connection, target)?;
            Ok(rules(connection, row, now_ms))
        })?;
        let found = match found {
            Ok(rules) => rules,
            Err(
                ListError::Invalid(_)
                | ListError::PageTooLarge
                | ListError::NotFound(_)
                | ListError::Unsupported(_),
            ) => {
                return Ok(HashMap::new());
            }
            Err(ListError::Engine(error)) => return Err(error),
        };
        let units = claim(&found);
        let mut claims = HashMap::new();
        for unit in units {
            for track in unit.tracks {
                claims.entry(track).or_insert(unit.rule);
            }
        }
        Ok(claims)
    }

    /// What a plan of `target` is made from: what its rules want now, each
    /// track's file as it would be written, and what was written before.
    /// Every key and every tag is worked out from the library, so no file is
    /// opened. `device` names what the device plays and how its keys are
    /// stored, `roots` are this server's, `format` is one to plan in other
    /// than the target's own, and `known` says what is known of an encode of
    /// a master in a profile.
    pub fn sync_inputs_in(
        &self,
        target: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
        device: &Description,
        format: Option<DeviceFormat>,
        known: impl Fn(Profile, AudioAsset, GainTags) -> Result<KnownEncode, Error>,
    ) -> Result<SyncInputs, ListError> {
        let snapshot = self.sync_snapshot(target, server, roots, device)?;
        let format = format.unwrap_or(snapshot.read.settings.format);
        snapshot.inputs_for(&device.plays, format, known)
    }

    /// Reads one library snapshot of `target` to evaluate several candidate
    /// formats without re-querying SQLite or holding every format's
    /// [`SyncInputs`] in memory at once.
    pub fn sync_snapshot(
        &self,
        target: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
        device: &Description,
    ) -> Result<SyncSnapshot, ListError> {
        let now_ms = self.clock_now_ms();
        let library = self.library_id();
        let key_kind = device.key_kind;
        let read = self.read_snapshot(move |connection| {
            // A query that is wrong is an answer, not a failed read.
            Ok(read_inputs(connection, target, server, key_kind, now_ms))
        })??;
        let places = places_of(&read.copies);
        Ok(SyncSnapshot {
            library,
            metadata_mode: device.metadata_mode,
            read,
            places,
            roots: roots.clone(),
        })
    }

    /// Whether what `appearance` is made from is in the library and on disk
    /// now. It is asked just before a file is removed: a master can go while
    /// its folder stays, and the last scan would not know.
    pub fn sync_master(
        &self,
        appearance: Id,
        server: Id,
        roots: &HashMap<String, PathBuf>,
    ) -> Result<Master, Error> {
        let places = self.read(move |connection| {
            let mut statement = connection.prepare_cached(MASTERS_NOW)?;
            let rows = statement.query_map((appearance.as_bytes(), server.as_bytes()), |row| {
                let ours: bool = row.get(0)?;
                Ok(Place {
                    root: ours.then(|| row.get(1)).transpose()?,
                    rel_path: row.get(2)?,
                    facts: facts(row.get(3)?, row.get(4)?),
                })
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })?;
        Ok(state_of(&places, roots))
    }

    /// What the marker on a target's device says of what is recorded, and
    /// where it names a run that crashed as it finished, records that run
    /// complete, or failed in part where any of its actions failed.
    pub fn sync_marker(&self, target: Id, marker: Option<&str>) -> Result<MarkerState, Error> {
        let state = self.marker_now(target, marker)?;
        let (MarkerState::Finished(run), Some(text)) = (state, marker) else {
            return Ok(state);
        };
        let text = text.to_owned();
        // What was read may have ended since, by the run's own say: it is
        // made complete only as it was read, in the transaction that does
        // so. A run that ended so is left as it is.
        let written = self.write(request(), move |write| {
            let changed = write.connection().execute(
                "UPDATE sync_run
                 SET outcome = CASE WHEN actions_failed > 0 OR EXISTS (
                       SELECT 1 FROM sync_action a
                       WHERE a.run_id = sync_run.id
                         AND (a.state = 'failed'
                              OR (a.state = 'conflict'
                                  AND a.kind IN ('add', 'replace', 'retag', 'remove'))
                              OR (a.state = 'skipped'
                                  AND a.kind IN ('add', 'replace', 'retag', 'remove')
                                  AND coalesce(a.error_code, '') <> 'skip_retags')))
                     THEN 'failed_in_part' ELSE 'complete' END,
                     error_code = NULL,
                     error_detail = NULL,
                     ended_at_ms = coalesce(ended_at_ms, ?2), rev = ?3
                 WHERE public_uuid = ?1 AND expected_marker = ?4
                   AND coalesce(outcome, '') NOT IN ('complete', 'failed_in_part')",
                (run.0, write.now_ms(), write.rev(), &text),
            )?;
            Ok(changed.to_string())
        })?;
        if written.result_json == "1" {
            Ok(state)
        } else {
            self.marker_now(target, marker)
        }
    }

    /// What the marker says of what is recorded now, written nowhere.
    fn marker_now(&self, target: Id, marker: Option<&str>) -> Result<MarkerState, Error> {
        let text = marker.map(str::to_owned);
        self.read(move |connection| {
            let row = target_row(connection, target)?;
            let epoch = epoch(connection, row)?.map(|(_, number, root)| (number, root));
            let mut failed = None;
            let state = marker_state(Token(*target.as_bytes()), epoch, text.as_deref(), |run| {
                let found = connection
                    .query_row(
                        "SELECT outcome, expected_marker FROM sync_run
                             WHERE device_id = ?1 AND public_uuid = ?2",
                        (row, run.0),
                        |found| {
                            Ok(KnownRun {
                                finished: matches!(
                                    found.get::<_, Option<String>>(0)?.as_deref(),
                                    Some("complete" | "failed_in_part")
                                ),
                                expected_marker: found.get(1)?,
                            })
                        },
                    )
                    .optional();
                match found {
                    Ok(found) => found,
                    Err(error) => {
                        failed = Some(error);
                        None
                    }
                }
            });
            match failed {
                Some(error) => Err(error.into()),
                None => Ok(state),
            }
        })
    }

    /// Every action of a target whose run has ended and that nothing says the
    /// end of: what the device shows settles them.
    pub fn sync_in_doubt(&self, target: Id, key_kind: ObjectKeyKind) -> Result<Vec<Doubt>, Error> {
        self.read(move |connection| {
            let row = target_row(connection, target)?;
            let mut doubts = Vec::new();
            for action in issued(connection, row, None)? {
                let (target, old_key) = if action.epoch_open {
                    let target =
                        if matches!(action.issued.kind, IssuedKind::Remove | IssuedKind::Retag) {
                            DoubtTarget::None
                        } else if key_kind == ObjectKeyKind::Persistent
                            && action.object_key.is_none()
                        {
                            let expected = action.issued.expect_new.ok_or(Error::Corrupt(
                                "an issued write is missing its expected digest",
                            ))?;
                            let exclude_keys = action
                                .exclude_keys
                                .iter()
                                .map(|text| {
                                    ObjectKey::from_storage(ObjectKeyKind::Persistent, text).ok_or(
                                        Error::Corrupt(
                                            "sync action holds an invalid excluded persistent key",
                                        ),
                                    )
                                })
                                .collect::<Result<Vec<_>, _>>()?;
                            DoubtTarget::ByContent {
                                expected,
                                exclude_keys,
                            }
                        } else {
                            let key = action
                                .object_key
                                .as_deref()
                                .and_then(|key| ObjectKey::from_storage(key_kind, key))
                                .ok_or(Error::Corrupt(
                                    "sync action holds a key that does not match its device kind",
                                ))?;
                            DoubtTarget::Key(key)
                        };
                    let old_key = match action.old_key.as_deref() {
                        Some(text) => Some(ObjectKey::from_storage(key_kind, text).ok_or(
                            Error::Corrupt(
                                "sync object holds a key that does not match its device kind",
                            ),
                        )?),
                        None if action.issued.kind != IssuedKind::Add => {
                            return Err(Error::Corrupt(
                                "issued remove or replace action has no previous object key",
                            ));
                        }
                        None => None,
                    };
                    (target, old_key)
                } else {
                    (DoubtTarget::None, None)
                };
                doubts.push(Doubt {
                    row: action.row,
                    target,
                    old_key,
                });
            }
            Ok(doubts)
        })
    }

    /// Settles every action in doubt of a target by what its device shows:
    /// each action of [`Self::sync_in_doubt`] with what was found on the
    /// device, read whole, or with none. What was done gets its record, as of
    /// when it was asked for; what was not is for the next plan; and what is
    /// neither is a conflict, and nothing is touched.
    pub fn sync_settle(
        &self,
        target: Id,
        key_kind: ObjectKeyKind,
        play_source: PlaySource,
        found: Vec<DoubtFound>,
    ) -> Result<SettledRun, Error> {
        if self.sync_in_doubt(target, key_kind)?.is_empty() {
            return Ok(SettledRun::default());
        }
        let by_row: HashMap<i64, DoubtFound> =
            found.into_iter().map(|one| (one.row, one)).collect();
        let written = self.write(request(), move |write| {
            let row = target_row(write.connection(), target)?;
            let mut settled = SettledRun::default();
            let mut runs = BTreeSet::new();
            for action in issued(write.connection(), row, None)? {
                let entry = by_row.get(&action.row).ok_or(Error::Invalid(
                    "what is at a key in doubt was not looked at",
                ))?;
                let shown = Found {
                    new: entry.new.as_ref().map(|(_, expected)| *expected),
                    old: entry.old,
                };
                runs.insert(action.run);
                action.record(
                    write,
                    RecordOutcome {
                        settled: settle(&action.issued, shown),
                        written_key: entry.new.as_ref().map(|(key, _)| key),
                        metadata_unverified: entry.metadata_unverified,
                        key_kind,
                        play_source,
                    },
                    &mut settled,
                )?;
            }
            for run_row in runs {
                recompute_actions_failed(write.connection(), run_row, write.rev())?;
            }
            Ok(serde_json::to_string(&(
                settled.done,
                settled.not_done,
                settled.conflicts,
            ))?)
        })?;
        let (done, not_done, conflicts) = serde_json::from_str(&written.result_json)?;
        Ok(SettledRun {
            done,
            not_done,
            conflicts,
        })
    }

    /// What was recorded as written to a target, and the keys an earlier run
    /// found to hold something else: what a read of its device asks for and
    /// signs.
    pub fn sync_recorded(
        &self,
        target: Id,
        key_kind: ObjectKeyKind,
    ) -> Result<(Vec<Baseline>, BTreeSet<ObjectKey>), Error> {
        self.read_snapshot(move |connection| {
            let row = target_row(connection, target)?;
            Ok((
                baselines(connection, row, key_kind)?,
                doubted(connection, row, key_kind)?,
            ))
        })
    }

    /// Ends records of a target that no action on its device goes with: what
    /// is gone from it, and what is no longer managed.
    pub fn sync_close(&self, target: Id, closing: Vec<super::plan::Closing>) -> Result<(), Error> {
        if closing.is_empty() {
            return Ok(());
        }
        self.write(request(), move |write| {
            let row = target_row(write.connection(), target)?;
            for one in &closing {
                end(write, row, one.object, one.reason, write.now_ms())?;
            }
            Ok(String::new())
        })?;
        Ok(())
    }

    /// Returns carried `(play_count, rating)` for a retry `Add` in the current
    /// open epoch when the appearance's previous `Replace` was cut off after
    /// deleting its old object (`Settled::OldGone`), or when an earlier retry
    /// `Add` carrying those values failed before completing.
    pub fn pending_replace_carry(
        &self,
        target: Id,
        appearance: Id,
    ) -> Result<Option<(u32, u16)>, Error> {
        struct PendingCarryRow {
            kind: String,
            state: String,
            error_code: Option<String>,
            play_count: Option<i64>,
            rating: Option<i64>,
            end_reason: Option<String>,
        }

        self.read_snapshot(move |connection| {
            let row = connection
                .query_row(
                    "SELECT sa.kind, sa.state, sa.error_code,
                                sa.carry_play_count, sa.carry_raw_device_rating, so.end_reason
                         FROM sync_action sa
                         JOIN sync_run sr ON sr.id = sa.run_id
                         JOIN device st ON st.id = sr.device_id
                         JOIN device_epoch se
                           ON se.id = sr.epoch_id
                          AND se.device_id = st.id
                          AND se.ended_at_ms IS NULL
                         LEFT JOIN entity_successor s_sa ON s_sa.entity_id = sa.track_id
                         JOIN track wanted ON wanted.public_uuid = ?2
                         LEFT JOIN entity_successor s_w ON s_w.entity_id = wanted.id
                         LEFT JOIN device_object so ON so.id = sa.object_id
                         WHERE st.public_uuid = ?1
                           AND sa.track_id IS NOT NULL
                           AND coalesce(s_sa.successor_id, sa.track_id)
                             = coalesce(s_w.successor_id, wanted.id)
                           AND sa.kind IN ('add', 'replace', 'remove')
                           AND sa.state IN ('done', 'failed')
                           AND NOT (
                               sa.kind = 'add'
                               AND sa.state = 'failed'
                               AND sa.issued_at_ms IS NULL
                           )
                         ORDER BY sa.id DESC
                         LIMIT 1",
                    (target.as_bytes(), appearance.as_bytes()),
                    |row| {
                        Ok(PendingCarryRow {
                            kind: row.get(0)?,
                            state: row.get(1)?,
                            error_code: row.get(2)?,
                            play_count: row.get(3)?,
                            rating: row.get(4)?,
                            end_reason: row.get(5)?,
                        })
                    },
                )
                .optional()?;
            let Some(row) = row else {
                return Ok(None);
            };
            // A code this server does not know may stand for a cut off, and the
            // values are kept nowhere else.
            let cut_off = matches!(
                row.error_code.as_deref().map(SyncActionErrorCode::parse),
                Some(SyncActionErrorCode::CutOff | SyncActionErrorCode::Unrecognized(_))
            );
            let retryable = match row.kind.as_str() {
                "replace" => {
                    row.state == "failed" && cut_off && row.end_reason.as_deref() == Some("missing")
                }
                "add" => row.state == "failed",
                _ => false,
            };
            if !retryable {
                return Ok(None);
            }
            Ok(row
                .play_count
                .and_then(|count| u32::try_from(count).ok())
                .zip(row.rating.and_then(|value| u16::try_from(value).ok())))
        })
    }
}

/// How an in-doubt action's destination is looked up on the device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DoubtTarget {
    /// Nothing to look up (closed epoch or removal).
    None,
    /// Known key on the device (path-keyed write, or already-recorded key).
    Key(ObjectKey),
    /// Device-assigned persistent-key write whose key was not recorded before
    /// the write ended: match by whole-file content against unrecorded objects
    /// excluding `exclude_keys`.
    ByContent {
        /// What the written object must be.
        expected: Expected,
        /// Pre-existing keys of matching byte length present before write,
        /// which recovery must never claim.
        exclude_keys: Vec<ObjectKey>,
    },
}

/// One action left in doubt by an ended run, with what the reader looks up on
/// the device to settle it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doubt {
    /// Its row in `sync_action`.
    pub row: i64,
    /// How to look up the written object, when any.
    pub target: DoubtTarget,
    /// The key of the object it was to replace or remove, when any.
    pub old_key: Option<ObjectKey>,
}

/// What the device showed for one action in [`Doubt`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoubtFound {
    /// Its row in `sync_action`, matching [`Doubt::row`].
    pub row: i64,
    /// What was found for the new object: its key on the device and its
    /// whole-file digest.
    pub new: Option<(ObjectKey, Expected)>,
    /// Whether `new` was matched by content bytes alone, without proving
    /// out-of-band metadata or cover writes completed. When true, the recorded
    /// baseline zeroes the tags and cover parts of its `ProjectionKey`.
    pub metadata_unverified: bool,
    /// What was found at `old_key`, read whole.
    pub old: Option<Expected>,
}

/// What settling a run's actions came to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SettledRun {
    /// Those that were done.
    pub done: u64,
    /// Those that were not, which the next plan takes up.
    pub not_done: u64,
    /// Those whose paths hold something else.
    pub conflicts: u64,
}

pub(super) fn request() -> ScopedWriteRequest {
    WriteRequest {
        method: SYNC_METHOD,
        command: None,
        client: None,
    }
    .scoped(WriteScope::NonCatalog, InvalidationSet::NONE)
    .search_when_marked()
}

/// A count or a length as SQLite holds it.
pub(super) fn sql_bytes(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// Ends the record of a file on a device at `at_ms`, or when it began if that
/// is later, and gives the moment. A lifetime is from when its file was
/// written up to when it ended, that moment not included: the file that took
/// its place begins there.
fn end(
    write: &Write<'_>,
    target: i64,
    object: i64,
    reason: EndReason,
    at_ms: i64,
) -> Result<i64, Error> {
    let connection = write.connection();
    connection
        .prepare_cached(
            "UPDATE device_object SET ended_at_ms = max(written_at_ms, ?3), end_reason = ?4,
              rev = ?5
             WHERE id = ?1 AND device_id = ?2 AND ended_at_ms IS NULL",
        )?
        .execute((object, target, at_ms, reason.as_str(), write.rev()))?;
    Ok(connection
        .prepare_cached("SELECT ended_at_ms FROM device_object WHERE id = ?1 AND device_id = ?2")?
        .query_row((object, target), |row| row.get(0))?)
}

/// Recomputes `sync_run.actions_failed` from its `sync_action` rows.
pub(super) fn recompute_actions_failed(
    connection: &Connection,
    run_row: i64,
    rev: i64,
) -> Result<(), Error> {
    connection.execute(
        "UPDATE sync_run
         SET actions_failed = (SELECT count(*) FROM sync_action
                               WHERE run_id = ?1 AND kind IN ('add', 'replace', 'retag', 'remove')
                                 AND state IN ('failed', 'conflict')), rev = ?2
         WHERE id = ?1",
        [run_row, rev],
    )?;
    Ok(())
}

/// What is written to `sync_action` and `device_object` when settling one
/// [`InDoubt`] action.
pub(super) struct RecordOutcome<'a> {
    pub(super) settled: Settled,
    pub(super) written_key: Option<&'a ObjectKey>,
    pub(super) metadata_unverified: bool,
    pub(super) key_kind: ObjectKeyKind,
    pub(super) play_source: PlaySource,
}

/// An action that was issued, as it was frozen.
pub(super) struct InDoubt {
    pub(super) row: i64,
    pub(super) ordinal: i64,
    run: i64,
    target: i64,
    epoch: Option<i64>,
    epoch_open: bool,
    appearance: Option<i64>,
    object: Option<i64>,
    object_key: Option<String>,
    old_key: Option<String>,
    exclude_keys: Vec<String>,
    key: Option<[u8; 32]>,
    issued_at_ms: i64,
    planned_bytes: u64,
    /// The master it was made from, and the revision of it.
    source: Option<(i64, i64)>,
    /// Carried `(play_count, rating)` for a `Replace` on a counter-based player.
    carry: Option<(u32, u16)>,
    issued: Issued,
}

/// The issued actions of a target: of its runs that have ended, or of the
/// one given.
pub(super) fn issued(
    connection: &Connection,
    target: i64,
    run: Option<i64>,
) -> Result<Vec<InDoubt>, Error> {
    let mut statement = connection.prepare(
        "SELECT a.id, a.run_id, r.epoch_id, e.id IS NOT NULL AND e.ended_at_ms IS NULL, a.kind,
                a.track_id, a.object_id, a.object_key, so.object_key, a.projection_key,
                a.expect_old_bytes, a.expect_old_sampled, a.expect_new_bytes,
                a.expect_new_sampled, a.expect_new_hash, a.issued_at_ms, a.source_item_id,
                a.source_revision_id, a.ordinal, a.bytes, a.detail_json,
                a.carry_play_count, a.carry_raw_device_rating
         FROM sync_action a
         JOIN sync_run r ON r.id = a.run_id
          AND CASE WHEN ?2 IS NULL THEN r.ended_at_ms IS NOT NULL ELSE r.id = ?2 END
         LEFT JOIN device_epoch e ON e.id = r.epoch_id
         LEFT JOIN device_object so ON so.id = a.object_id
         WHERE a.device_id = ?1 AND a.state = 'issued' ORDER BY a.id",
    )?;
    let pair = |row: &Row<'_>, at: usize| -> rusqlite::Result<Option<Signature>> {
        let bytes: Option<i64> = row.get(at)?;
        let sampled: Option<[u8; 32]> = row.get(at + 1)?;
        Ok(bytes
            .zip(sampled)
            .map(|(bytes, sampled)| signature(bytes, sampled)))
    };
    let rows = statement.query_map((target, run), |row| {
        let kind: String = row.get(4)?;
        let object_key: Option<String> = row.get(7)?;
        let old_key: Option<String> = row.get(8)?;
        let item: Option<i64> = row.get(16)?;
        let revision: Option<i64> = row.get(17)?;
        let detail_json: String = row.get(20)?;
        let carry_play_count: Option<i64> = row.get(21)?;
        let carry_raw_device_rating: Option<i64> = row.get(22)?;
        let carry = carry_play_count
            .and_then(|count| u32::try_from(count).ok())
            .zip(carry_raw_device_rating.and_then(|rating| u16::try_from(rating).ok()));
        let kind = match kind.as_str() {
            "replace" => IssuedKind::Replace,
            "retag" => IssuedKind::Retag,
            "remove" => IssuedKind::Remove,
            _ => IssuedKind::Add,
        };
        Ok((
            InDoubt {
                row: row.get(0)?,
                ordinal: row.get(18)?,
                run: row.get(1)?,
                target,
                epoch: row.get(2)?,
                epoch_open: row.get(3)?,
                appearance: row.get(5)?,
                object: row.get(6)?,
                key: row.get(9)?,
                issued: Issued {
                    kind,
                    same_key: old_key.is_none() || old_key == object_key,
                    expect_old: pair(row, 10)?,
                    expect_new: pair(row, 12)?.zip(row.get::<_, Option<[u8; 32]>>(14)?).map(
                        |(signature, digest)| Expected {
                            signature,
                            digest: Digest(digest),
                        },
                    ),
                },
                // A remove or retag names what it acts on.
                old_key: old_key.or_else(|| object_key.clone().filter(|_| kind != IssuedKind::Add)),
                object_key,
                exclude_keys: Vec::new(),
                issued_at_ms: row.get(15)?,
                planned_bytes: u64::try_from(row.get::<_, i64>(19)?).unwrap_or(0),
                source: item.zip(revision),
                carry,
            },
            detail_json,
        ))
    })?;
    let mut found = Vec::new();
    for entry in rows {
        let (mut action, detail_json) = entry?;
        let detail: RowDetail = serde_json::from_str(&detail_json)?;
        action.exclude_keys = detail.exclude_keys;
        found.push(action);
    }
    Ok(found)
}

impl InDoubt {
    pub(super) fn record(
        &self,
        write: &Write<'_>,
        outcome: RecordOutcome<'_>,
        sum: &mut SettledRun,
    ) -> Result<(), Error> {
        let mut recorded_key = None;
        let (state, code, detail) = match outcome.settled {
            // Storage that was made anew holds nothing of that run.
            _ if !self.epoch_open => {
                sum.not_done += 1;
                ("skipped", Some("epoch_ended"), None)
            }
            Settled::Done { old_remains } => {
                sum.done += 1;
                recorded_key = self.record_done(write, old_remains, &outcome)?;
                ("done", None, None)
            }
            Settled::NotDone => {
                sum.not_done += 1;
                ("skipped", Some("cut_off"), None)
            }
            Settled::OldGone => {
                sum.not_done += 1;
                if let Some(object) = self.object {
                    end(
                        write,
                        self.target,
                        object,
                        EndReason::Missing,
                        self.issued_at_ms,
                    )?;
                }
                ("failed", Some("cut_off"), None)
            }
            Settled::Conflict(found) => {
                sum.conflicts += 1;
                (
                    "conflict",
                    Some("changed_on_device"),
                    found.map(|found| signature_text(&found)),
                )
            }
        };
        write.connection().execute(
            "UPDATE sync_action
             SET state = ?2, error_code = ?3, error_detail = ?4, ended_at_ms = ?5, rev = ?6,
                 object_key = coalesce(?7, object_key)
             WHERE id = ?1",
            (
                self.row,
                state,
                code,
                detail,
                write.now_ms(),
                write.rev(),
                recorded_key,
            ),
        )?;
        Ok(())
    }

    fn record_done(
        &self,
        write: &Write<'_>,
        old_remains: bool,
        outcome: &RecordOutcome<'_>,
    ) -> Result<Option<String>, Error> {
        let connection = write.connection();
        // The old file went and the new one came at one moment, and no play
        // is of both. It is when they were asked for: the new one may have
        // been there, and played, from then on.
        let mut at_ms = self.issued_at_ms;
        if let Some(object) = self.object.filter(|_| !old_remains) {
            let reason = match self.issued.kind {
                IssuedKind::Remove => EndReason::Removed,
                _ => EndReason::Replaced,
            };
            at_ms = end(write, self.target, object, reason, at_ms)?;
        }
        let mut bytes = 0;
        let mut recorded_key = None;
        if self.issued.kind == IssuedKind::Retag {
            let (Some(old_object), Some(key), Some((item, revision))) =
                (self.object, self.key, self.source)
            else {
                return Err(Error::Corrupt(
                    "a retag action was issued without its object, key, or source",
                ));
            };
            let (object_key, size_bytes, sampled_hash, file_hash, observed_at_ms): (
                String,
                i64,
                [u8; 32],
                [u8; 32],
                Option<i64>,
            ) = connection.query_row(
                "SELECT object_key, size_bytes, sampled_hash, file_hash, last_observed_at_ms
                 FROM device_object
                 WHERE id = ?1 AND device_id = ?2",
                (old_object, self.target),
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )?;
            let projection_key = ProjectionKey::from_bytes(key);
            connection.execute(
                "INSERT INTO device_object
                   (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    written_at_ms, last_observed_at_ms, rev, replaces_object_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                rusqlite::params![
                    self.target,
                    self.epoch,
                    self.appearance,
                    item,
                    revision,
                    &object_key,
                    projection_key.as_bytes(),
                    size_bytes,
                    sampled_hash,
                    file_hash,
                    at_ms,
                    observed_at_ms,
                    write.rev(),
                    self.object,
                ],
            )?;
            recorded_key = Some(object_key);
        } else if self.issued.kind != IssuedKind::Remove {
            let (Some(new), Some(key), Some((item, revision))) =
                (self.issued.expect_new, self.key, self.source)
            else {
                return Err(Error::Corrupt("an action was issued with nothing to leave"));
            };
            let object_key = match outcome.written_key {
                Some(key) if key.kind() == outcome.key_kind => key.to_storage(),
                Some(_) => {
                    return Err(Error::Corrupt(
                        "a written object key is not of this device's kind",
                    ));
                }
                None => self
                    .object_key
                    .as_deref()
                    .filter(|key| ObjectKey::from_storage(outcome.key_kind, key).is_some())
                    .ok_or(Error::Corrupt("a written object has no device key"))?
                    .to_owned(),
            };
            let projection_key = ProjectionKey::from_bytes(key);
            let projection_key = if outcome.metadata_unverified {
                projection_key.without_metadata()
            } else {
                projection_key
            };
            bytes = new.signature.bytes;
            connection.execute(
                "INSERT INTO device_object
                   (device_id, epoch_id, track_id, source_item_id, source_revision_id,
                    object_key, projection_key, size_bytes, sampled_hash, file_hash,
                    written_at_ms, rev, replaces_object_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                rusqlite::params![
                    self.target,
                    self.epoch,
                    self.appearance,
                    item,
                    revision,
                    &object_key,
                    projection_key.as_bytes(),
                    i64::try_from(new.signature.bytes).unwrap_or(i64::MAX),
                    new.signature.sampled.0,
                    new.digest.0,
                    at_ms,
                    write.rev(),
                    self.object,
                ],
            )?;
            let new_object_id = connection.last_insert_rowid();
            if outcome.play_source.is_counters() {
                ritornel_history::seed_written_snapshot(
                    write,
                    self.target,
                    new_object_id,
                    &object_key,
                    at_ms,
                    self.carry,
                )?;
            }
            recorded_key = Some(object_key);
        }
        let delta_total = if matches!(self.issued.kind, IssuedKind::Remove | IssuedKind::Retag) {
            0_i64
        } else {
            i64::try_from(bytes)
                .unwrap_or(i64::MAX)
                .saturating_sub(i64::try_from(self.planned_bytes).unwrap_or(i64::MAX))
        };
        connection.execute(
            "UPDATE sync_run SET actions_done = actions_done + 1, bytes_done = bytes_done + ?2,
                    bytes_total = max(0, bytes_total + ?3), rev = ?4
             WHERE id = ?1",
            (
                self.run,
                i64::try_from(bytes).unwrap_or(i64::MAX),
                delta_total,
                write.rev(),
            ),
        )?;
        Ok(recorded_key)
    }
}

/// What [`LibraryStore::sync_inputs_in`] reads in one transaction.
struct Read {
    revision: i64,
    settings: SyncSettings,
    epoch: Option<(u64, Token)>,
    units: Vec<Unit>,
    baselines: Vec<Baseline>,
    doubted: BTreeSet<ObjectKey>,
    copies: HashMap<i64, Vec<CopyRow>>,
    shown: HashMap<i64, Option<Shown>>,
}

fn read_inputs(
    connection: &Connection,
    target: Id,
    server: Id,
    key_kind: ObjectKeyKind,
    now_ms: i64,
) -> Result<Read, ListError> {
    let row = target_row(connection, target)?;
    let revision: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    let units = claim(&rules(connection, row, now_ms)?);
    let baselines = baselines(connection, row, key_kind)?;
    let wanted: Vec<i64> = units
        .iter()
        .flat_map(|unit| &unit.tracks)
        .copied()
        .collect();
    // What is on the device and wanted no more is removed only while its
    // master is there, so its copies are read as well.
    let held = baselines.iter().map(|baseline| baseline.appearance);
    let placed: Vec<i64> = wanted.iter().copied().chain(held).collect();
    let read = Read {
        revision,
        settings: settings(connection, row)?,
        epoch: epoch(connection, row)?.map(|(_, number, root)| (number, root)),
        doubted: doubted(connection, row, key_kind)?,
        copies: copies(connection, server, &placed)?,
        shown: shown(connection, &wanted)?,
        units,
        baselines,
    };
    check_read(connection, row, now_ms, &read)?;
    Ok(read)
}

/// Refuses a plan where a song asked about by itself says other than `read`: one
/// on the device that no rule claims, which would be removed, and that the rules
/// want, or one with no copy, whose file on the device would stay and take the
/// room of another, and of which the library has a file.
fn check_read(
    connection: &Connection,
    target: i64,
    now_ms: i64,
    read: &Read,
) -> Result<(), ListError> {
    let claimed: HashSet<i64> = read
        .units
        .iter()
        .flat_map(|unit| &unit.tracks)
        .copied()
        .collect();
    let held = read.baselines.iter().map(|baseline| baseline.appearance);
    let unclaimed: Vec<i64> = held.filter(|song| !claimed.contains(song)).collect();
    if !unclaimed.is_empty() && !asked_for(connection, target, now_ms, &unclaimed)?.is_empty() {
        return Err(not_certain());
    }
    // A copy is what it is for `copies`: a file that is not retired and whose
    // last scan could read it, whether or not it can be reached now.
    let mut file = connection.prepare(
        "SELECT 1 FROM placement a
         JOIN source_item si ON si.id = a.source_item_id
         JOIN source_item_revision sr ON sr.id = si.current_revision_id
         JOIN source src ON src.id = si.source_id
         JOIN source lr ON lr.id = src.root_id AND lr.kind = 'master'
         WHERE (a.track_id = ?1 OR a.track_id IN
                 (SELECT entity_id FROM entity_successor WHERE successor_id = ?1))
           AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ?1)
           AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
           AND sr.audio_asset_id IS NOT NULL",
    )?;
    for (song, copies) in &read.copies {
        if copies.is_empty() && file.exists([song])? {
            return Err(not_certain());
        }
    }
    Ok(())
}

/// A folder target whose root is about to be another.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Moving {
    from: Id,
    to: Id,
}

pub(super) fn moving_key(target: Id) -> String {
    format!("sync.moving.{target}")
}

impl ServerStore {
    /// Where the folder target with this root is on this machine.
    pub fn sync_root(&self, root: Token) -> Result<Option<PathBuf>, Error> {
        self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT abs_path FROM root WHERE kind = 'sync' AND root_uuid = ?1",
                    [root.0],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
                .map(PathBuf::from))
        })
    }

    /// Every folder target on this machine, with its root.
    #[cfg(test)]
    pub fn sync_roots(&self) -> Result<Vec<(Token, PathBuf)>, Error> {
        self.read(|db| {
            let mut statement =
                db.prepare("SELECT root_uuid, abs_path FROM root WHERE kind = 'sync' ORDER BY id")?;
            let rows = statement.query_map([], |row| {
                Ok((Token(row.get(0)?), PathBuf::from(row.get::<_, String>(1)?)))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
    }

    /// Binds a folder target's root to where it is on this machine, in place
    /// of where it was. Another root that was bound to that folder is bound
    /// to none.
    pub fn bind_sync_root(&self, root: Token, path: &std::path::Path) -> Result<(), Error> {
        let path = path
            .to_str()
            .ok_or(Error::Invalid("the folder's path is not UTF-8"))?
            .to_owned();
        self.transact(move |tx, now, _| {
            tx.execute(
                "DELETE FROM root WHERE kind = 'sync' AND abs_path = ?1 AND root_uuid <> ?2",
                (&path, root.0),
            )?;
            tx.execute(
                "INSERT INTO root (kind, root_uuid, abs_path, created_at_ms, updated_at_ms)
                 VALUES ('sync', ?1, ?2, ?3, ?3)
                 ON CONFLICT (root_uuid) WHERE kind = 'sync' DO UPDATE
                 SET abs_path = excluded.abs_path, updated_at_ms = excluded.updated_at_ms",
                (root.0, &path, now),
            )?;
            Ok(())
        })
    }

    /// Says that a folder target which is bound by the root `from` is about to
    /// be given the root `to`, by which the library knows it from then on.
    /// The library is another file: whichever of the two a crash leaves it
    /// with, [`sync_folder`](Self::sync_folder) finds the folder by it.
    pub fn expect_sync_root(&self, target: Id, from: Token, to: Token) -> Result<(), Error> {
        let moving = serde_json::to_string(&Moving {
            from: Id::from_bytes(from.0),
            to: Id::from_bytes(to.0),
        })?;
        self.transact(move |tx, _, _| {
            tx.execute(
                "INSERT INTO server_setting (key, value_json) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json",
                (moving_key(target), &moving),
            )?;
            Ok(())
        })
    }

    /// Where a folder target with this root is on this machine. One that was
    /// given the root as a server stopped is bound by it first.
    pub fn sync_folder(&self, target: Id, root: Token) -> Result<Option<PathBuf>, Error> {
        if let Some(path) = self.sync_root(root)? {
            return Ok(Some(path));
        }
        let moving: Option<String> = self.read(|db| {
            Ok(db
                .query_row(
                    "SELECT value_json FROM server_setting WHERE key = ?1",
                    [moving_key(target)],
                    |row| row.get(0),
                )
                .optional()?)
        })?;
        let Some(moving) = moving else {
            return Ok(None);
        };
        let moving: Moving = serde_json::from_str(&moving)?;
        if *moving.to.as_bytes() != root.0 {
            return Ok(None);
        }
        let from = Token(*moving.from.as_bytes());
        let path = self.sync_root(from)?;
        if let Some(path) = &path {
            self.bind_sync_root(root, path)?;
        }
        Ok(path)
    }

    /// Forgets where a folder target was on this machine.
    pub fn unbind_sync_root(&self, root: Token) -> Result<(), Error> {
        self.transact(move |tx, _, _| {
            tx.execute(
                "DELETE FROM root WHERE kind = 'sync' AND root_uuid = ?1",
                [root.0],
            )?;
            Ok(())
        })
    }
}

/// Plans against those made from a read of the whole library.
#[cfg(test)]
mod whole_library_tests;

#[cfg(test)]
mod saved_filter_tests {
    use super::*;
    use ritornel_contract::{FILTER_VERSION, Filter, Predicate};
    #[test]
    fn stored_rules_reject_nested_list_only_filters() {
        for predicate in [
            Predicate::Plays {
                at_least: Some(1),
                at_most: None,
            },
            Predicate::PlayedDuring {
                year: 2021,
                month: None,
                at_least: None,
            },
            Predicate::Released {
                from_year: 2000,
                through_year: 2009,
            },
        ] {
            let saved = SavedQuery {
                list: ListKind::Albums,
                query: Query {
                    filter: Some(Filter {
                        version: FILTER_VERSION,
                        predicate: Predicate::All {
                            of: vec![predicate],
                        },
                    }),
                    ..Query::default()
                },
            };
            assert!(matches!(saved.json(), Err(Error::Invalid(_))));
        }
    }
}
