//! Resident dirty-cluster catalog resolver (`ResolverTask`) and in-RAM
//! corrections evidence/proposal cache.
//!
//! Durable scan and curation writes advance `library_meta.catalog_revision` and
//! release the SQLite writer lock before waking `ResolverTask`. The resident
//! worker syncs committed durable changes into RAM, resolves only the affected
//! Graph B clusters (falling back to a full pass when required for exact
//! parity), and commits derived catalog rows through
//! [`ritornel_store::LibraryStore::commit_catalog_projection`] under its
//! Condition 3 `SQLITE_DENY` authorizer.
//!
//! Disc layouts and album proposals are derived on demand in RAM from durable
//! `sidecar`, `lookup_response`, `source_item`, and `curation_decision` rows —
//! zero SQLite claim, evidence, or proposal tables remain.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, RwLock, mpsc};
use std::time::{Duration, Instant};

use ritornel_contract::{
    AlbumShape, Choice, CorrectionsSummary, Disc, DiscFile, DiscList, DiscsParams, FileValue,
    LayoutMethod, PreviewShown, Proposal, ProposalCandidate, ProposalChange, ProposalEvidence,
    ProposalList,
};
use ritornel_domain::graph::{ClusterCommitState, ClusterIndex, DirtyScope};
use ritornel_domain::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, EntityKey, ImageKey, RecordingKey, ReleaseGroupKey,
    ReleaseKey, SidecarRevisionKey, SourceItemKey, TrackKey,
};
use ritornel_domain::layout::{self, AudioFile, Folder, Sidecar};
use ritornel_domain::library::{
    ArtistKeyKind, Current, Evidence, ExistingArtistKey, ExistingCredit, ExistingGroup,
    ExistingRelease, Item, Kind, Library, Method, Ref, Resolution, Successor,
};
use ritornel_domain::normalize::normalize;
use ritornel_domain::payload::Payload;
use ritornel_domain::propose::{self, DiscLayout, FolderDiscs, ReplyRelease, propose};
use ritornel_domain::values::{self, Value};
use ritornel_domain::{
    CATALOG_VERSION, Claim, EXTRACTOR_VERSION, Facts, NORMALIZER_VERSION, Policy, RESOLVER_VERSION,
    Source, extract,
};
use ritornel_store::{
    AllocatedEntity, BindingRecord, CatalogDurableDelta, CatalogProjection, InvalidationSet,
};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::lookup_store::parse_disc_reply;
use crate::scan_store::VERSIONS_SETTING;
use crate::walk::folder_of;
use crate::{Error, Id, LibraryStore, WriteRequest, Written};

/// Method name recorded in `library_revision` for background catalog projection commits.
pub const CATALOG_PROJECT_METHOD: &str = "catalog.project";

/// Default timeout interactive writers wait for `ResolverTask` to project.
const INTERACTIVE_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

type Text = Option<String>;
/// Cached display columns of a `release_group` row:
/// `(primary_type, secondary_types_json, first_date, first_year,
///   display_release_id, presentation)`.
type GroupShown = (Text, String, Text, Option<i64>, Option<ReleaseKey>, Text);
/// Cached display columns of a `release` row:
/// `(release_group_id, title, artist_credit_id, date, year, picture_id)`.
type ReleaseShown = (
    ReleaseGroupKey,
    Text,
    Option<CreditKey>,
    Text,
    Option<i64>,
    Option<ImageKey>,
);
/// Cached display columns of a `track_appearance` row:
/// `(title, artist_credit_id, disc_number, track_number, duration_ms, added_at_ms)`.
type AppearanceShown = (
    Text,
    Option<CreditKey>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// Library and catalog projection watermarks from `library_meta`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Watermarks {
    pub(crate) rev: i64,
    pub(crate) catalog_rev: i64,
    pub(crate) projected_catalog_rev: i64,
}

/// Reads `(rev, catalog_revision, projected_catalog_revision)` from `library_meta`.
pub(crate) fn watermarks(connection: &Connection) -> Result<Watermarks, Error> {
    Ok(connection.query_row(
        "SELECT rev, catalog_revision, projected_catalog_revision
         FROM library_meta WHERE id = 1",
        [],
        |r| {
            Ok(Watermarks {
                rev: r.get(0)?,
                catalog_rev: r.get(1)?,
                projected_catalog_rev: r.get(2)?,
            })
        },
    )?)
}

/// What a resolution wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Resolved {
    pub assignments: u64,
    pub recordings: u64,
    pub releases: u64,
    pub displayed: u64,
}

/// Outcome of waiting for `ResolverTask` to project up to a target `catalog_revision`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProjectionWait {
    pub projected: bool,
    pub projected_catalog_revision: i64,
    pub resolved: Resolved,
}

impl ProjectionWait {
    fn of(projected: bool, projected_catalog_revision: i64, resolved: Resolved) -> Self {
        Self {
            projected,
            projected_catalog_revision,
            resolved,
        }
    }
}

/// Outcome of an interactive durable write followed by waiting for catalog projection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectedWrite {
    pub written: Written,
    pub projected: bool,
    pub projected_catalog_revision: i64,
}

/// Hint telling `ResolverTask` which Graph B seeds changed on a durable write.
#[derive(Debug, Clone, Default)]
pub(crate) enum DirtyHint {
    Items(Vec<SourceItemKey>),
    Entities(Vec<(Kind, EntityKey)>),
    #[default]
    All,
}

/// One value stored in `curation_decision.record`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct StoredValue {
    pub(crate) item: i64,
    pub(crate) field: String,
    pub(crate) ordinal: u32,
    pub(crate) value: Option<String>,
    pub(crate) origin: String,
}

impl StoredValue {
    pub(crate) fn value(&self) -> Option<Value> {
        Some(Value {
            item: SourceItemKey::from_raw(self.item),
            field: values::field(&self.field)?,
            ordinal: self.ordinal,
            value: self.value.clone(),
            origin: values::Origin::named(&self.origin)?,
        })
    }

    pub(crate) fn from_value(value: &Value) -> Self {
        Self {
            item: value.item.raw(),
            field: value.field.to_owned(),
            ordinal: value.ordinal,
            value: value.value.clone(),
            origin: value.origin.name().to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct FactsUpsert {
    revision_id: i64,
    claims_json: String,
    has_mbid: bool,
    has_original_date_year: bool,
}

fn has_year_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 4
        && matches!(bytes.first(), Some(b'1' | b'2'))
        && bytes
            .get(1..4)
            .is_some_and(|r| r.iter().all(u8::is_ascii_digit))
}

fn facts_upsert(revision_id: i64, claims: &[Claim]) -> Result<FactsUpsert, Error> {
    let has_mbid = claims
        .iter()
        .any(|c| c.identifier && c.name.starts_with("mb_"));
    let has_original_date_year = claims
        .iter()
        .any(|c| !c.identifier && c.name == "original_date" && has_year_prefix(&c.value));
    Ok(FactsUpsert {
        revision_id,
        claims_json: serde_json::to_string(claims)?,
        has_mbid,
        has_original_date_year,
    })
}

fn extract_claims_from_payload(payload_json: &str) -> Result<Vec<Claim>, Error> {
    if payload_json.trim() == "{}" {
        return Ok(Vec::new());
    }
    let payload: Payload = serde_json::from_str(payload_json)?;
    Ok(extract(&payload))
}

/// Reads extracted claims for `revision_id` from `source_item_facts`, falling
/// back to extracting from `source_item_revision.payload_json` if stale/missing.
pub(crate) fn claims_for_revision(
    connection: &Connection,
    revision_id: i64,
) -> Result<Vec<Claim>, Error> {
    let cached: Option<(i64, String)> = connection
        .prepare_cached(
            "SELECT extractor_version, claims_json FROM source_item_facts WHERE revision_id = ?1",
        )?
        .query_row([revision_id], |row| Ok((row.get(0)?, row.get(1)?)))
        .optional()?;
    if let Some((ver, ref json)) = cached
        && ver == EXTRACTOR_VERSION
    {
        return Ok(serde_json::from_str(json)?);
    }
    let payload: Option<String> = connection
        .prepare_cached("SELECT payload_json FROM source_item_revision WHERE id = ?1")?
        .query_row([revision_id], |row| row.get(0))
        .optional()?;
    match payload {
        Some(json) if json.trim() == "{}" => match cached {
            Some((_, saved)) => Ok(serde_json::from_str(&saved)?),
            None => Ok(Vec::new()),
        },
        Some(json) => extract_claims_from_payload(&json),
        None => Ok(Vec::new()),
    }
}

/// Runs a parameterless SQL query and decodes every row with `read`.
pub(crate) fn rows<T>(
    connection: &Connection,
    sql: &str,
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, Error> {
    let mut stmt = connection.prepare(sql)?;
    Ok(stmt.query_map([], read)?.collect::<Result<_, _>>()?)
}

/// The MusicBrainz ID each artist row owns in `artist_key`.
pub(crate) fn artist_mbids(connection: &Connection) -> Result<HashMap<i64, String>, Error> {
    let mut mbids = HashMap::new();
    for (artist, mbid) in rows(
        connection,
        "SELECT artist_id, key_value FROM artist_key WHERE key_kind = 'mbid' ORDER BY id",
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )? {
        mbids.entry(artist).or_insert(mbid);
    }
    Ok(mbids)
}

pub(crate) fn unsigned(number: i64) -> u64 {
    u64::try_from(number).unwrap_or(0)
}

/// The library's current revision (`library_meta.rev`).
pub(crate) fn revision(connection: &Connection) -> Result<u64, Error> {
    let rev: i64 = connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |r| {
        r.get(0)
    })?;
    Ok(unsigned(rev))
}

/// Sets a library setting at revision `rev`.
pub(crate) fn set_setting(
    connection: &Connection,
    key: &str,
    value: &str,
    rev: i64,
) -> Result<(), Error> {
    connection.execute(
        "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
         ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
        (key, value, rev),
    )?;
    Ok(())
}

pub(crate) fn method(text: &str) -> Option<LayoutMethod> {
    Some(match text {
        "log" => LayoutMethod::Log,
        "cue" => LayoutMethod::Cue,
        "renamed_cue" => LayoutMethod::RenamedCue,
        "accuraterip" => LayoutMethod::AccurateRip,
        "cddb" => LayoutMethod::Cddb,
        _ => return None,
    })
}

/// Whether answers or choices said together disagree about a file.
pub(crate) fn disagree(said: &[Vec<Value>]) -> bool {
    type Said<'a> = Vec<(u32, &'a Option<String>)>;
    let mut given: HashMap<(SourceItemKey, &str), Said<'_>> = HashMap::new();
    for one in said {
        let mut fields: BTreeMap<(SourceItemKey, &str), Said<'_>> = BTreeMap::new();
        for value in one {
            fields
                .entry((value.item, value.field))
                .or_default()
                .push((value.ordinal, &value.value));
        }
        for (field, mut values) in fields {
            values.sort_unstable();
            if given
                .insert(field, values.clone())
                .is_some_and(|had| had != values)
            {
                return true;
            }
        }
    }
    false
}

/// An album's shape as the contract shows it.
pub(crate) fn album_shape(shape: values::AlbumShape) -> AlbumShape {
    AlbumShape {
        title: shape.title,
        artist: shape.artist,
        primary_type: shape.primary_type,
        first_year: shape.first_year.and_then(|y| u32::try_from(y).ok()),
        releases: shape.releases,
        discs: shape.discs,
        songs: shape.songs,
    }
}

/// Public ID, root name, and path for a specific set of source item IDs.
pub(crate) fn paths_of(
    connection: &Connection,
    items: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, (Id, String, String)>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT si.public_id, src.name, si.provider_key
         FROM source_item si JOIN source_instance src ON src.id = si.source_instance_id
         WHERE si.id = ?1",
    )?;
    let mut out = HashMap::new();
    for item in items {
        if let Some((id, root, path)) = stmt
            .query_row([item], |r| {
                Ok((r.get::<_, [u8; 16]>(0)?, r.get(1)?, r.get(2)?))
            })
            .optional()?
        {
            out.insert(item, (Id::from_bytes(id), root, path));
        }
    }
    Ok(out)
}

/// One value as the contract shows it, with what the file says now when known.
pub(crate) fn file_value(
    paths: &HashMap<i64, (Id, String, String)>,
    item: i64,
    field: String,
    ordinal: u32,
    value: Option<String>,
    now: Option<String>,
) -> FileValue {
    let (file_id, root, path) = paths
        .get(&item)
        .cloned()
        .unwrap_or_else(|| (Id::from_bytes([0; 16]), String::new(), String::new()));
    FileValue {
        file_id,
        root,
        path,
        field,
        ordinal,
        value,
        now,
    }
}

/// What a file says now for one value of one field, as the catalog reads it.
pub(crate) fn now_of(facts: &Facts, field: &str, ordinal: u32) -> Option<String> {
    let at = |values: &Vec<String>| values.get(usize::try_from(ordinal).ok()?).cloned();
    let one = |value: Option<String>| value.filter(|_| ordinal == 0);
    match field {
        "album" => one(facts.album.clone()),
        "album_artist" => at(&facts.album_artist),
        "mb_album_artist" => at(&facts.album_artist_mbids),
        "disc_number" => one(facts.disc.map(|d| d.to_string())),
        "mb_release_group" => one(facts.release_group_mbid.clone()),
        "primary_type" => one(facts.primary_type.clone()),
        "original_date" => one(facts.original_date.clone()),
        "mb_release" => one(facts.release_mbid.clone()),
        "track_number" => one(facts.track.map(|t| t.to_string())),
        _ => None,
    }
}

/// How many values a file says for a field.
pub(crate) fn values_of(facts: &Facts, field: &str) -> u32 {
    let count = |values: &Vec<String>| u32::try_from(values.len()).unwrap_or(u32::MAX);
    match field {
        "album_artist" => count(&facts.album_artist),
        "mb_album_artist" => count(&facts.album_artist_mbids),
        _ => u32::from(now_of(facts, field, 0).is_some()),
    }
}

fn year(date: Option<&str>) -> Option<u32> {
    date?.get(..4)?.parse().ok()
}

fn versions(resolver: i64) -> String {
    format!(
        "{{\"extractor\":{EXTRACTOR_VERSION},\"resolver\":{resolver},\
         \"normalizer\":{NORMALIZER_VERSION},\"catalog\":{CATALOG_VERSION}}}"
    )
}

#[derive(Serialize)]
struct StoredEvidence<'a> {
    #[serde(flatten)]
    evidence: &'a Evidence,
    #[serde(skip_serializing_if = "Option::is_none")]
    withheld: Option<StoredWithheld>,
}

#[derive(Serialize)]
struct StoredWithheld {
    cause: &'static str,
    item: i64,
    recording: Option<i64>,
}

/// What the derived catalog rows show now, for [`Plan`] to diff against.
#[derive(Debug, Default, Clone)]
pub(crate) struct Shown {
    artists: HashMap<ArtistIdKey, (Text, Text, Text)>,
    recordings: HashMap<RecordingKey, (Text, Option<CreditKey>)>,
    groups: HashMap<ReleaseGroupKey, GroupShown>,
    releases: HashMap<ReleaseKey, ReleaseShown>,
    appearances: HashMap<TrackKey, AppearanceShown>,
    pub(crate) successors: HashMap<EntityKey, EntityKey>,
    live_members: HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>,
    unrecorded_empties: HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>,
    search: HashMap<TrackKey, (String, String, String)>,
    versions: Text,
    revision: i64,
    pub(crate) catalog_revision: i64,
    projected_catalog_revision: i64,
}

type EntityMembers = HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>;

/// Loads live and unrecorded-empty entity membership keyed by `(Kind, EntityKey)`.
fn load_entity_members(
    connection: &Connection,
    emptied: &HashMap<(Kind, EntityKey), (i64, Vec<SourceItemKey>)>,
) -> Result<(EntityMembers, EntityMembers), Error> {
    let mut live: EntityMembers = HashMap::new();
    let mut unrecorded: HashMap<(Kind, EntityKey), (i64, BTreeSet<SourceItemKey>)> = HashMap::new();
    let mut retired = Vec::new();
    for (item, retired_at, slots) in rows(
        connection,
        "SELECT a.source_item_id, si.retired_at_ms, a.recording_id, a.appearance_id,
                ta.release_id, rel.release_group_id
         FROM assignment a
         JOIN source_item si ON si.id = a.source_item_id
         LEFT JOIN track_appearance ta ON ta.id = a.appearance_id
         LEFT JOIN release rel ON rel.id = ta.release_id
         WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                row.get::<_, Option<i64>>(1)?,
                [
                    Some((Kind::Recording, EntityKey::from_raw(row.get(2)?))),
                    row.get::<_, Option<i64>>(3)?
                        .map(|id| (Kind::TrackAppearance, EntityKey::from_raw(id))),
                    row.get::<_, Option<i64>>(4)?
                        .map(|id| (Kind::Release, EntityKey::from_raw(id))),
                    row.get::<_, Option<i64>>(5)?
                        .map(|id| (Kind::ReleaseGroup, EntityKey::from_raw(id))),
                ],
            ))
        },
    )? {
        if let Some(at) = retired_at {
            retired.push((item, at, slots));
        } else {
            for key in slots.into_iter().flatten() {
                live.entry(key).or_default().insert(item);
            }
        }
    }
    for (item, retired_at, slots) in retired {
        for key in slots.into_iter().flatten() {
            if live.contains_key(&key) || emptied.contains_key(&key) {
                continue;
            }
            let entry = unrecorded
                .entry(key)
                .or_insert_with(|| (retired_at, BTreeSet::new()));
            if retired_at > entry.0 {
                entry.0 = retired_at;
                entry.1.clear();
            }
            if retired_at == entry.0 {
                entry.1.insert(item);
            }
        }
    }
    Ok((
        live,
        unrecorded.into_iter().map(|(k, (_, s))| (k, s)).collect(),
    ))
}

/// Shared item + cover + facts loader for both full hydration (`since = None`)
/// and incremental durable sync (`since = Some(rev)`).
fn load_items(
    connection: &Connection,
    since: Option<i64>,
    cached_facts: Option<&HashMap<i64, (i64, String)>>,
    pending_facts: &mut Vec<FactsUpsert>,
) -> Result<Vec<Item>, Error> {
    let mut item_stmt = connection.prepare_cached(
        "SELECT si.id, si.source_instance_id, si.provider_key, si.current_revision_id,
                sr.audio_asset_id, coalesce(aa.lossless, 0),
                si.retired_at_ms IS NOT NULL, si.first_seen_at_ms
         FROM source_item si
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         WHERE si.item_kind = 'file' AND (?1 IS NULL OR si.rev > ?1 OR sr.rev > ?1)
         ORDER BY si.first_seen_at_ms, si.id",
    )?;
    let raw_items: Vec<_> = item_stmt
        .query_map([since], |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<i64>>(4)?.map(AudioAssetKey::from_raw),
                row.get::<_, bool>(5)?,
                row.get::<_, bool>(6)?,
                row.get::<_, i64>(7)?,
            ))
        })?
        .collect::<Result<_, _>>()?;
    drop(item_stmt);
    if raw_items.is_empty() {
        return Ok(Vec::new());
    }

    let mut covers: HashMap<SourceItemKey, (u8, ImageKey)> = HashMap::new();
    let mut cover_stmt = connection.prepare_cached(
        "SELECT si.id, rp.picture_id, rp.source_kind = 'embedded', rp.picture_type
         FROM revision_picture rp
         JOIN source_item si ON si.current_revision_id = rp.revision_id
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         WHERE si.item_kind = 'file' AND (?1 IS NULL OR si.rev > ?1 OR sr.rev > ?1)
         ORDER BY si.id, rp.position",
    )?;
    for row in cover_stmt.query_map([since], |row| {
        Ok((
            SourceItemKey::from_raw(row.get(0)?),
            ImageKey::from_raw(row.get(1)?),
            row.get::<_, bool>(2)?,
            row.get::<_, Option<i64>>(3)?,
        ))
    })? {
        let (item, picture, embedded, kind) = row?;
        let rank = match (embedded, kind) {
            (true, Some(3)) => 0,
            (false, _) => 1,
            (true, _) => 2,
        };
        let slot = covers.entry(item).or_insert((rank, picture));
        if rank < slot.0 {
            *slot = (rank, picture);
        }
    }
    drop(cover_stmt);

    let mut facts_stmt = connection.prepare_cached(
        "SELECT extractor_version, claims_json FROM source_item_facts WHERE revision_id = ?1",
    )?;
    let mut payload_stmt =
        connection.prepare_cached("SELECT payload_json FROM source_item_revision WHERE id = ?1")?;
    let mut items = Vec::with_capacity(raw_items.len());
    for (id, source, path, rev_id, audio, lossless, retired, first_seen_ms) in raw_items {
        let facts = match rev_id {
            Some(rev_id) => {
                let cached = match cached_facts {
                    Some(map) => map.get(&rev_id).cloned(),
                    None => facts_stmt
                        .query_row([rev_id], |r| {
                            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                        })
                        .optional()?,
                };
                if let Some((ver, json)) = &cached
                    && *ver == EXTRACTOR_VERSION
                {
                    let claims: Vec<Claim> = serde_json::from_str(json)?;
                    Facts::from_claims(&claims)
                } else {
                    let json: String = payload_stmt.query_row([rev_id], |r| r.get(0))?;
                    let claims = if json.trim() == "{}" {
                        match &cached {
                            Some((_, saved)) => serde_json::from_str(saved)?,
                            None => Vec::new(),
                        }
                    } else {
                        extract_claims_from_payload(&json)?
                    };
                    pending_facts.push(facts_upsert(rev_id, &claims)?);
                    Facts::from_claims(&claims)
                }
            }
            None => Facts::default(),
        };
        items.push(Item {
            id,
            folder: format!("{source}/{}", folder_of(&path)),
            audio,
            lossless,
            retired,
            first_seen_ms,
            cover: covers.get(&id).map(|(_, p)| *p),
            facts,
            held: Vec::new(),
            current: None,
        });
    }
    Ok(items)
}

fn load_raw_curation(connection: &Connection) -> Result<Vec<(i64, String, String)>, Error> {
    rows(
        connection,
        "SELECT d.id, d.kind, d.record FROM curation_decision d
         WHERE d.kind <> 'withdraw'
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id ASC",
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
}

struct LoadedSnapshot {
    library: Library,
    shown: Shown,
    base_facts: HashMap<SourceItemKey, Facts>,
    pending_facts: Vec<FactsUpsert>,
    raw_curation: Vec<(i64, String, String)>,
}

/// Reads the library and derived catalog state in one read transaction.
pub(crate) fn load_in(connection: &Connection) -> Result<(Library, Shown), Error> {
    let loaded = load_snapshot(connection)?;
    Ok((loaded.library, loaded.shown))
}

fn load_snapshot(connection: &Connection) -> Result<LoadedSnapshot, Error> {
    let mut library = Library::default();
    let mut shown = Shown::default();
    let mut pending_facts = Vec::new();

    let cached_facts: HashMap<i64, (i64, String)> = rows(
        connection,
        "SELECT revision_id, extractor_version, claims_json FROM source_item_facts",
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (r.get::<_, i64>(1)?, r.get::<_, String>(2)?),
            ))
        },
    )?
    .into_iter()
    .collect();

    let mut current: HashMap<SourceItemKey, Current> = HashMap::new();
    for (item, recording, appearance, method, actor, needs_review, across_albums) in rows(
        connection,
        "SELECT a.source_item_id, a.recording_id, a.appearance_id, d.method, d.actor_kind,
                d.needs_review, json_extract(d.evidence_json, '$.across_albums') IS NOT NULL
         FROM assignment a JOIN identity_decision d ON d.id = a.decision_id
         JOIN source_item si ON si.id = a.source_item_id
         WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'",
        |r| {
            Ok((
                SourceItemKey::from_raw(r.get(0)?),
                RecordingKey::from_raw(r.get(1)?),
                r.get::<_, Option<i64>>(2)?.map(TrackKey::from_raw),
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, bool>(5)?,
                r.get::<_, bool>(6)?,
            ))
        },
    )? {
        current.insert(
            item,
            Current {
                recording,
                appearance,
                method: Method::parse(&method).ok_or(Error::Corrupt("a decision's method"))?,
                by_user: actor != "resolver",
                needs_review,
                across_albums,
            },
        );
    }

    library.items = load_items(connection, None, Some(&cached_facts), &mut pending_facts)?;
    let mut base_facts = HashMap::with_capacity(library.items.len());
    for item in &mut library.items {
        item.current = current.get(&item.id).copied();
        base_facts.insert(item.id, item.facts.clone());
    }

    for (id, title, credit) in rows(
        connection,
        "SELECT id, display_title, display_artist_credit_id FROM recording",
        |r| {
            Ok((
                RecordingKey::from_raw(r.get(0)?),
                r.get(1)?,
                r.get::<_, Option<i64>>(2)?.map(CreditKey::from_raw),
            ))
        },
    )? {
        shown.recordings.insert(id, (title, credit));
    }
    for (id, rec, rel, disp) in rows(
        connection,
        "SELECT id, recording_id, release_id, display_title, display_artist_credit_id,
                display_disc_number, display_track_number, display_duration_ms, display_added_at_ms
         FROM track_appearance",
        |r| {
            Ok((
                TrackKey::from_raw(r.get(0)?),
                RecordingKey::from_raw(r.get(1)?),
                r.get::<_, Option<i64>>(2)?.map(ReleaseKey::from_raw),
                (
                    r.get(3)?,
                    r.get::<_, Option<i64>>(4)?.map(CreditKey::from_raw),
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ),
            ))
        },
    )? {
        library.appearances.insert(id, (rec, rel));
        shown.appearances.insert(id, disp);
    }
    for (id, group, disp) in rows(
        connection,
        "SELECT id, release_group_id, display_title, display_artist_credit_id,
                display_date, display_year, display_picture_id
         FROM release",
        |r| {
            let group = ReleaseGroupKey::from_raw(r.get(1)?);
            Ok((
                ReleaseKey::from_raw(r.get(0)?),
                group,
                (
                    group,
                    r.get(2)?,
                    r.get::<_, Option<i64>>(3)?.map(CreditKey::from_raw),
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, Option<i64>>(6)?.map(ImageKey::from_raw),
                ),
            ))
        },
    )? {
        library.releases.insert(
            id,
            ExistingRelease {
                chosen_group: None,
                group,
            },
        );
        shown.releases.insert(id, disp);
    }
    for (id, disp) in rows(
        connection,
        "SELECT id, display_primary_type, display_secondary_types_json, display_first_date,
                display_first_year, display_release_id, presentation
         FROM release_group",
        |r| {
            Ok((
                ReleaseGroupKey::from_raw(r.get(0)?),
                (
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, Option<i64>>(5)?.map(ReleaseKey::from_raw),
                    r.get(6)?,
                ),
            ))
        },
    )? {
        library.groups.insert(id, ExistingGroup::default());
        shown.groups.insert(id, disp);
    }

    library.artist_keys_by = connection
        .query_row(
            "SELECT json_extract(value_json, '$.normalizer') FROM library_setting WHERE key = ?1",
            [VERSIONS_SETTING],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .filter(|v| *v != NORMALIZER_VERSION);
    for (id, n, s, m) in rows(
        connection,
        "SELECT id, display_name, display_sort_name, match_name FROM artist ORDER BY id",
        |r| {
            Ok((
                ArtistIdKey::from_raw(r.get(0)?),
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
            ))
        },
    )? {
        shown.artists.insert(id, (n, s, m));
    }
    for (kind, value, artist, normalizer_version) in rows(
        connection,
        "SELECT key_kind, key_value, artist_id, normalizer_version FROM artist_key ORDER BY id",
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                ArtistIdKey::from_raw(r.get(2)?),
                r.get::<_, Option<i64>>(3)?,
            ))
        },
    )? {
        let kind = ArtistKeyKind::parse(&kind).ok_or(Error::Corrupt("an artist key's kind"))?;
        library.artist_keys.push(ExistingArtistKey {
            kind,
            value,
            artist,
            normalizer_version,
        });
    }

    let mut credits: HashMap<CreditKey, ExistingCredit> = rows(
        connection,
        "SELECT id, display_text FROM artist_credit",
        |r| {
            let id = CreditKey::from_raw(r.get(0)?);
            Ok((
                id,
                ExistingCredit {
                    id,
                    text: r.get(1)?,
                    names: Vec::new(),
                },
            ))
        },
    )?
    .into_iter()
    .collect();
    for (credit, artist, name, join) in rows(
        connection,
        "SELECT artist_credit_id, artist_id, credited_name, join_phrase
         FROM artist_credit_name ORDER BY artist_credit_id, position",
        |r| {
            Ok((
                CreditKey::from_raw(r.get(0)?),
                ArtistIdKey::from_raw(r.get(1)?),
                r.get(2)?,
                r.get(3)?,
            ))
        },
    )? {
        if let Some(c) = credits.get_mut(&credit) {
            c.names.push((artist, name, join));
        }
    }
    library.credits = credits.into_values().collect();
    library.credits.sort_by_key(|c| c.id);

    for (entity, kind, item) in rows(
        connection,
        "SELECT m.entity_id, e.kind, m.source_item_id
         FROM entity_origin_memory m JOIN entity e ON e.id = m.entity_id
         ORDER BY m.entity_id, m.source_item_id",
        |r| {
            Ok((
                EntityKey::from_raw(r.get(0)?),
                r.get::<_, String>(1)?,
                SourceItemKey::from_raw(r.get(2)?),
            ))
        },
    )? {
        if let Some(kind) = Kind::parse_entity_kind(&kind) {
            library
                .origin_memory
                .entry((kind, entity))
                .or_default()
                .push(item);
        }
    }
    for (entity, kind, item, rev) in rows(
        connection,
        "SELECT m.entity_id, e.kind, m.source_item_id, m.rev
         FROM entity_emptied_memory m JOIN entity e ON e.id = m.entity_id
         ORDER BY m.entity_id, m.source_item_id",
        |r| {
            Ok((
                EntityKey::from_raw(r.get(0)?),
                r.get::<_, String>(1)?,
                SourceItemKey::from_raw(r.get(2)?),
                r.get::<_, i64>(3)?,
            ))
        },
    )? {
        if let Some(kind) = Kind::parse_entity_kind(&kind) {
            let entry = library
                .emptied_memory
                .entry((kind, entity))
                .or_insert_with(|| (rev, Vec::new()));
            entry.0 = entry.0.max(rev);
            entry.1.push(item);
        }
    }
    let (live_members, unrecorded_empties) =
        load_entity_members(connection, &library.emptied_memory)?;
    shown.live_members = live_members;
    shown.unrecorded_empties = unrecorded_empties;

    for (e, s) in rows(
        connection,
        "SELECT entity_id, successor_id FROM entity_successor",
        |r| {
            Ok((
                EntityKey::from_raw(r.get(0)?),
                EntityKey::from_raw(r.get(1)?),
            ))
        },
    )? {
        shown.successors.insert(e, s);
    }

    let raw_curation = load_raw_curation(connection)?;
    crate::curation_store::apply_active_decision_rows(
        &mut library,
        raw_curation.clone(),
        &HashSet::new(),
    )?;

    for (row, t, a, b) in rows(
        connection,
        "SELECT rowid, title, artist, album FROM search_text",
        |r| {
            Ok((
                TrackKey::from_raw(r.get(0)?),
                r.get::<_, Text>(1)?,
                r.get::<_, Text>(2)?,
                r.get::<_, Text>(3)?,
            ))
        },
    )? {
        shown.search.insert(
            row,
            (
                t.unwrap_or_default(),
                a.unwrap_or_default(),
                b.unwrap_or_default(),
            ),
        );
    }
    let wm = watermarks(connection)?;
    shown.revision = wm.rev;
    shown.catalog_revision = wm.catalog_rev;
    shown.projected_catalog_revision = wm.projected_catalog_rev;
    shown.versions = connection
        .query_row(
            "SELECT value_json FROM library_setting WHERE key = ?1",
            [VERSIONS_SETTING],
            |r| r.get(0),
        )
        .optional()?;
    Ok(LoadedSnapshot {
        library,
        shown,
        base_facts,
        pending_facts,
        raw_curation,
    })
}

fn same_ref<T: Copy + Eq>(wanted: Option<Ref<T>>, held: Option<T>) -> bool {
    match wanted {
        None => held.is_none(),
        Some(Ref::Row(row)) => held == Some(row),
        Some(Ref::New(_)) => false,
    }
}

/// Diff between a [`Resolution`] (full or dirty-cluster subset) and [`Shown`].
#[derive(Debug)]
pub(crate) struct Plan {
    resolution: Resolution,
    scope: DirtyScope,
    item_retired: Vec<bool>,
    existing_appearances: HashMap<TrackKey, (RecordingKey, Option<ReleaseKey>)>,
    existing_release_groups: HashMap<ReleaseKey, ReleaseGroupKey>,
    facts_upserts: Vec<FactsUpsert>,
    wipe_display: bool,
    artists: Vec<bool>,
    recordings: Vec<bool>,
    groups: Vec<bool>,
    group_shows: Vec<bool>,
    releases: Vec<bool>,
    appearances: Vec<bool>,
    search: Vec<Option<(String, String, String)>>,
    unsearchable: Vec<TrackKey>,
    rekeyed: Vec<(ArtistIdKey, Option<String>)>,
    artist_key_writes: Vec<(usize, ArtistKeyKind, String)>,
    stale_artist_key_deletes: Vec<(ArtistIdKey, String)>,
    successors_changed: bool,
    old_successors_in_scope: HashMap<EntityKey, EntityKey>,
    before_live: EntityMembers,
    emptied_entities: HashSet<(Kind, EntityKey)>,
    unrecorded_empties: EntityMembers,
    versions: bool,
    resolver: i64,
    #[cfg(test)]
    catalog_revision: i64,
}

/// Concrete IDs emitted by Phase 2 so resident RAM advances only after commit.
struct CommittedPatch {
    resolved: Resolved,
    resolution: Resolution,
    scope: DirtyScope,
    artist_rows: Vec<i64>,
    credit_rows: Vec<i64>,
    recording_rows: Vec<i64>,
    group_rows: Vec<i64>,
    release_rows: Vec<i64>,
    appearance_rows: Vec<i64>,
    search_updates: Vec<(TrackKey, (String, String, String))>,
    unsearchable: Vec<TrackKey>,
    resolved_successors: BTreeMap<i64, (&'static str, i64)>,
    after_live: EntityMembers,
    rekeyed: Vec<(ArtistIdKey, Option<String>)>,
    wipe_display: bool,
}

impl Plan {
    /// Builds a full-library plan (used by dry runs and full resolves).
    pub(crate) fn new(
        resolution: Resolution,
        library: &Library,
        shown: &Shown,
        resolver: i64,
    ) -> Self {
        Self::for_scope(
            resolution,
            DirtyScope {
                full: true,
                items: library.items.iter().map(|i| i.id).collect(),
                entities: HashSet::new(),
                appearances: HashSet::new(),
            },
            library,
            shown,
            None,
            resolver,
            (Vec::new(), false),
        )
    }

    pub(crate) fn changes_shown_for_scope(
        resolution: Resolution,
        scope: DirtyScope,
        library: &Library,
        shown: &Shown,
        resolver: i64,
    ) -> bool {
        Self::for_scope(
            resolution,
            scope,
            library,
            shown,
            None,
            resolver,
            (Vec::new(), false),
        )
        .changes_shown()
    }

    pub(crate) fn resolution(&self) -> &Resolution {
        &self.resolution
    }

    fn for_scope(
        resolution: Resolution,
        scope: DirtyScope,
        library: &Library,
        shown: &Shown,
        index: Option<&ClusterIndex>,
        resolver: i64,
        (facts_upserts, wipe_display): (Vec<FactsUpsert>, bool),
    ) -> Self {
        let credit = |at: Option<usize>| at.and_then(|i| resolution.credits.get(i)).map(|c| c.r);
        let release = |at: Option<usize>| at.and_then(|i| resolution.releases.get(i)).map(|r| r.r);

        let artists = resolution
            .artists
            .iter()
            .map(|o| {
                wipe_display
                    || o.r.row().and_then(|r| shown.artists.get(&r))
                        != Some(&(
                            Some(o.name.clone()),
                            Some(o.sort_name.clone()),
                            Some(o.match_name.clone()),
                        ))
            })
            .collect();
        let recordings = resolution
            .recordings
            .iter()
            .map(|o| match o.r.row().and_then(|r| shown.recordings.get(&r)) {
                Some((t, c)) => {
                    o.projected
                        && (wipe_display || *t != o.title || !same_ref(credit(o.credit), *c))
                }
                None => true,
            })
            .collect();
        let (mut groups, mut group_shows) = (Vec::new(), Vec::new());
        for o in &resolution.groups {
            let marks =
                serde_json::to_string(&o.secondary_types).unwrap_or_else(|_| "[]".to_owned());
            match (!wipe_display)
                .then(|| o.r.row().and_then(|r| shown.groups.get(&r)))
                .flatten()
            {
                Some((k, m, d, y, s, p)) => {
                    groups.push(
                        *k != o.primary_type
                            || *m != marks
                            || *d != o.first_date
                            || *y != o.first_year
                            || *p != o.presentation,
                    );
                    group_shows.push(!same_ref(release(o.display_release), *s));
                }
                None => {
                    groups.push(true);
                    group_shows.push(o.display_release.is_some());
                }
            }
        }
        let releases = resolution
            .releases
            .iter()
            .map(|o| {
                if wipe_display {
                    return true;
                }
                let grp = resolution.groups.get(o.group).map(|g| g.r);
                match o.r.row().and_then(|r| shown.releases.get(&r)) {
                    Some((hg, t, c, d, y, p)) => {
                        !same_ref(grp, Some(*hg))
                            || *t != o.title
                            || !same_ref(credit(o.credit), *c)
                            || *d != o.date
                            || *y != o.year
                            || *p != o.picture
                    }
                    None => true,
                }
            })
            .collect();
        let (mut appearances, mut search) = (Vec::new(), Vec::new());
        let fold = crate::list::fold::fold;
        for o in &resolution.appearances {
            let held = o.r.row().and_then(|r| shown.appearances.get(&r));
            appearances.push(
                wipe_display
                    || match held {
                        Some((t, c, d, tr, dur, add)) => {
                            *t != o.title
                                || !same_ref(credit(o.credit), *c)
                                || *d != o.disc
                                || *tr != o.track
                                || *dur != o.duration_ms
                                || *add != o.added_at_ms
                        }
                        None => true,
                    },
            );
            let text = (
                fold(o.title.as_deref().unwrap_or_default()),
                o.credit
                    .and_then(|i| resolution.credits.get(i))
                    .map(|c| fold(&c.text))
                    .unwrap_or_default(),
                o.release
                    .and_then(|i| resolution.releases.get(i))
                    .and_then(|r| r.title.as_deref())
                    .map(fold)
                    .unwrap_or_default(),
            );
            let indexed = (!wipe_display)
                .then(|| o.r.row().and_then(|r| shown.search.get(&r)))
                .flatten();
            search.push((indexed != Some(&text)).then_some(text));
        }

        let bound: HashSet<TrackKey> = resolution
            .items
            .iter()
            .filter_map(|i| i.appearance.and_then(Ref::row))
            .collect();
        let mut unsearchable: Vec<TrackKey> = if wipe_display {
            Vec::new()
        } else if scope.full {
            shown
                .search
                .keys()
                .filter(|r| !bound.contains(r))
                .copied()
                .collect()
        } else {
            scope
                .appearances
                .iter()
                .filter(|r| shown.search.contains_key(r) && !bound.contains(r))
                .copied()
                .collect()
        };
        unsearchable.sort_unstable();

        let old_successors_in_scope: HashMap<EntityKey, EntityKey> = if scope.full {
            shown.successors.clone()
        } else {
            scope
                .entities
                .iter()
                .filter_map(|&(_, e)| shown.successors.get(&e).map(|&s| (e, s)))
                .collect()
        };
        let successors_changed = resolution.successors.len() != old_successors_in_scope.len()
            || resolution.successors.iter().any(|s| match s.successor {
                Ref::Row(target) => old_successors_in_scope.get(&s.entity) != Some(&target),
                Ref::New(_) => true,
            });

        let mut artist_key_writes = Vec::new();
        let mut stale_artist_key_deletes = Vec::new();
        let mut reached_keyed = HashSet::new();
        if scope.full {
            let existing_keys: HashMap<(ArtistKeyKind, &str), (ArtistIdKey, Option<i64>)> = library
                .artist_keys
                .iter()
                .map(|e| ((e.kind, e.value.as_str()), (e.artist, e.normalizer_version)))
                .collect();
            for (idx, out) in resolution.artists.iter().enumerate() {
                let Some((kind, value)) = &out.key else {
                    continue;
                };
                if value.is_empty() {
                    continue;
                }
                let expected_ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
                let already = out.r.row().is_some_and(|r| {
                    existing_keys.get(&(*kind, value.as_str())) == Some(&(r, expected_ver))
                });
                if !already {
                    artist_key_writes.push((idx, *kind, value.clone()));
                }
                if let Ref::Row(row) = out.r {
                    reached_keyed.insert(row);
                }
            }
        } else {
            for (idx, out) in resolution.artists.iter().enumerate() {
                let Some((kind, value)) = &out.key else {
                    continue;
                };
                if value.is_empty() {
                    continue;
                }
                let expected_ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
                let already = out.r.row().is_some_and(|r| {
                    library.artist_keys.iter().any(|e| {
                        e.kind == *kind
                            && e.value == *value
                            && e.artist == r
                            && e.normalizer_version == expected_ver
                    })
                });
                if !already {
                    artist_key_writes.push((idx, *kind, value.clone()));
                }
            }
        }
        let mut rekeyed = Vec::new();
        if scope.full {
            for e in &library.artist_keys {
                if e.kind == ArtistKeyKind::Name
                    && reached_keyed.contains(&e.artist)
                    && e.normalizer_version != Some(NORMALIZER_VERSION)
                {
                    stale_artist_key_deletes.push((e.artist, e.value.clone()));
                }
            }
            if library.artist_keys.iter().any(|e| {
                e.kind == ArtistKeyKind::Name && e.normalizer_version != Some(NORMALIZER_VERSION)
            }) {
                let mut held: HashSet<&str> = resolution
                    .artists
                    .iter()
                    .filter(|o| o.key.is_some())
                    .map(|o| o.match_name.as_str())
                    .chain(library.artist_keys.iter().filter_map(|e| {
                        (e.kind == ArtistKeyKind::Name
                            && e.normalizer_version == Some(NORMALIZER_VERSION))
                        .then_some(e.value.as_str())
                    }))
                    .collect();
                let edited: HashSet<ArtistIdKey> = library
                    .edits
                    .iter()
                    .filter(|e| e.kind == Kind::Artist && e.field == "name")
                    .map(|e| ArtistIdKey::from_raw(e.entity.raw()))
                    .collect();
                let left: Vec<_> = library
                    .artist_keys
                    .iter()
                    .filter(|e| {
                        e.kind == ArtistKeyKind::Name
                            && !reached_keyed.contains(&e.artist)
                            && e.normalizer_version != Some(NORMALIZER_VERSION)
                    })
                    .map(|e| {
                        let ver = e.normalizer_version.or(library.artist_keys_by);
                        let name = shown
                            .artists
                            .get(&e.artist)
                            .and_then(|(n, _, _)| n.as_deref())
                            .filter(|n| {
                                !edited.contains(&e.artist)
                                    && ver
                                        .and_then(|v| {
                                            ritornel_domain::normalize::normalize_by(v, n)
                                        })
                                        .as_ref()
                                        == Some(&e.value)
                            });
                        (e.artist, &e.value, name.map(normalize))
                    })
                    .collect();
                let mut wanted: HashMap<&str, usize> = HashMap::new();
                for (_, _, key) in &left {
                    if let Some(k) = key {
                        *wanted.entry(k.as_str()).or_default() += 1;
                    }
                }
                for (row, stored, key) in &left {
                    stale_artist_key_deletes.push((*row, (*stored).clone()));
                    let key = key.as_ref().filter(|k| {
                        !k.is_empty()
                            && !held.contains(k.as_str())
                            && wanted.get(k.as_str()) == Some(&1)
                    });
                    if let Some(k) = key {
                        held.insert(k.as_str());
                    }
                    rekeyed.push((*row, key.cloned()));
                }
            }
        }

        let item_retired = match index {
            Some(idx) if !scope.full => resolution
                .items
                .iter()
                .map(|o| {
                    idx.item_pos(o.item)
                        .and_then(|pos| library.items.get(pos))
                        .is_some_and(|it| it.retired)
                })
                .collect(),
            _ => {
                let retired_by_id: HashMap<SourceItemKey, bool> =
                    library.items.iter().map(|i| (i.id, i.retired)).collect();
                resolution
                    .items
                    .iter()
                    .map(|o| retired_by_id.get(&o.item).copied().unwrap_or(false))
                    .collect()
            }
        };
        let (
            before_live,
            emptied_entities,
            unrecorded_empties,
            existing_appearances,
            existing_release_groups,
        ) = if scope.full {
            (
                shown.live_members.clone(),
                library.emptied_memory.keys().copied().collect(),
                shown.unrecorded_empties.clone(),
                library.appearances.clone(),
                library
                    .releases
                    .iter()
                    .map(|(&r, e)| (r, e.group))
                    .collect(),
            )
        } else {
            let before_live = scope
                .entities
                .iter()
                .filter_map(|&k| shown.live_members.get(&k).map(|v| (k, v.clone())))
                .collect();
            let emptied_entities = scope
                .entities
                .iter()
                .copied()
                .filter(|k| library.emptied_memory.contains_key(k))
                .collect();
            let unrecorded_empties = scope
                .entities
                .iter()
                .filter_map(|&k| shown.unrecorded_empties.get(&k).map(|v| (k, v.clone())))
                .collect();
            let existing_appearances = scope
                .appearances
                .iter()
                .filter_map(|&a| library.appearances.get(&a).map(|&v| (a, v)))
                .collect();
            let existing_release_groups = scope
                .entities
                .iter()
                .filter(|&&(k, _)| k == Kind::Release)
                .map(|&(_, e)| ReleaseKey::from_raw(e.raw()))
                .filter_map(|r| library.releases.get(&r).map(|e| (r, e.group)))
                .collect();
            (
                before_live,
                emptied_entities,
                unrecorded_empties,
                existing_appearances,
                existing_release_groups,
            )
        };

        let mut plan = Self {
            resolution,
            scope,
            item_retired,
            existing_appearances,
            existing_release_groups,
            facts_upserts,
            wipe_display,
            artists,
            recordings,
            groups,
            group_shows,
            releases,
            appearances,
            search,
            unsearchable,
            rekeyed,
            artist_key_writes,
            stale_artist_key_deletes,
            successors_changed,
            old_successors_in_scope,
            before_live,
            emptied_entities,
            unrecorded_empties,
            versions: false,
            resolver,
            #[cfg(test)]
            catalog_revision: shown.catalog_revision,
        };
        let stale = shown
            .versions
            .as_ref()
            .is_some_and(|s| *s != versions(resolver));
        plan.versions = stale || (shown.versions.is_none() && !plan.is_empty());
        plan
    }

    pub(crate) fn is_empty(&self) -> bool {
        !self.changes_shown()
            && !self.wipe_display
            && self.facts_upserts.is_empty()
            && !self.versions
            && self.unrecorded_empties.is_empty()
            && self.rekeyed.is_empty()
            && self.artist_key_writes.is_empty()
            && self.stale_artist_key_deletes.is_empty()
    }

    pub(crate) fn changes_shown(&self) -> bool {
        let any = |flags: &[bool]| flags.iter().any(|f| *f);
        self.successors_changed
            || self.resolution.items.iter().any(|i| i.changed)
            || self.resolution.credits.iter().any(|c| c.r.row().is_none())
            || any(&self.artists)
            || any(&self.recordings)
            || any(&self.groups)
            || any(&self.group_shows)
            || any(&self.releases)
            || any(&self.appearances)
            || self.search.iter().any(Option::is_some)
            || !self.unsearchable.is_empty()
    }

    fn new_entities(&self) -> Vec<&'static str> {
        fn count_new<T, K: Copy>(list: &[T], r: impl Fn(&T) -> Ref<K>) -> usize {
            list.iter().filter(|o| r(o).row().is_none()).count()
        }
        let r = &self.resolution;
        [
            (Kind::Artist, count_new(&r.artists, |o| o.r)),
            (Kind::Recording, count_new(&r.recordings, |o| o.r)),
            (Kind::ReleaseGroup, count_new(&r.groups, |o| o.r)),
            (Kind::Release, count_new(&r.releases, |o| o.r)),
            (Kind::TrackAppearance, count_new(&r.appearances, |o| o.r)),
        ]
        .into_iter()
        .flat_map(|(k, n)| std::iter::repeat_n(k.entity_kind(), n))
        .collect()
    }
    /// Executes Phase 2 SQL under the Condition 3 `SQLITE_DENY` authorizer and
    /// builds the typed [`CatalogDurableDelta`] for store-owned Phase 3 commit.
    fn project(
        self,
        projection: &CatalogProjection<'_>,
        allocated: &[AllocatedEntity],
    ) -> Result<(CommittedPatch, CatalogDurableDelta), Error> {
        let (conn, rev) = (projection.connection(), projection.rev());
        let changes_shown = self.changes_shown();
        let mut done = Resolved::default();
        let mut created_entities: Vec<(Kind, EntityKey)> = Vec::new();
        let mut created_any = false;
        let mut alloc_cursor = 0usize;
        let missing = || Error::Corrupt("a resolution that names an entry it does not have");
        let mut next_alloc = || -> Result<AllocatedEntity, Error> {
            let entry = allocated.get(alloc_cursor).copied().ok_or_else(missing)?;
            alloc_cursor += 1;
            Ok(entry)
        };

        if !self.facts_upserts.is_empty() {
            let mut stmt = conn.prepare_cached(
                "INSERT INTO source_item_facts
                   (revision_id, extractor_version, claims_json, has_mbid,
                    has_original_date_year, rev)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (revision_id) DO UPDATE SET
                   extractor_version = excluded.extractor_version,
                   claims_json = excluded.claims_json,
                   has_mbid = excluded.has_mbid,
                   has_original_date_year = excluded.has_original_date_year,
                   rev = excluded.rev",
            )?;
            for f in &self.facts_upserts {
                stmt.execute((
                    f.revision_id,
                    EXTRACTOR_VERSION,
                    &f.claims_json,
                    f.has_mbid,
                    f.has_original_date_year,
                    rev,
                ))?;
            }
        }

        if self.wipe_display {
            wipe_live_display(conn, rev)?;
        }

        let res = &self.resolution;
        let mut artist_rows = Vec::with_capacity(res.artists.len());
        for (o, &dirty) in res.artists.iter().zip(&self.artists) {
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE artist SET display_name = ?2, display_sort_name = ?3,
                                    match_name = ?4, rev = ?5 WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            &o.name,
                            &o.sort_name,
                            &o.match_name,
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO artist (id, public_id, display_name, display_sort_name,
                                match_name, rev) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.name,
                        &o.sort_name,
                        &o.match_name,
                        rev,
                    ))?;
                    created_any = true;
                    e.id
                }
            };
            artist_rows.push(row);
        }
        for (row, key) in &self.rekeyed {
            conn.prepare_cached("UPDATE artist SET match_name = ?2, rev = ?3 WHERE id = ?1")?
                .execute((row.raw(), key, rev))?;
        }

        let mut credit_rows = Vec::with_capacity(res.credits.len());
        for o in &res.credits {
            let row = match o.r {
                Ref::Row(r) => r.raw(),
                Ref::New(_) => {
                    conn.prepare_cached(
                        "INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)",
                    )?
                    .execute((&o.text, rev))?;
                    let id = conn.last_insert_rowid();
                    let mut ins = conn.prepare_cached(
                        "INSERT INTO artist_credit_name
                           (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    )?;
                    for (pos, (artist, name, join)) in o.names.iter().enumerate() {
                        ins.execute((
                            id,
                            pos as i64,
                            artist_rows.get(*artist).ok_or_else(missing)?,
                            name,
                            join,
                            rev,
                        ))?;
                    }
                    id
                }
            };
            credit_rows.push(row);
        }
        let credit = |at: Option<usize>| {
            at.map(|i| credit_rows.get(i).copied().ok_or_else(missing))
                .transpose()
        };

        let mut recording_rows = Vec::with_capacity(res.recordings.len());
        for (o, &dirty) in res.recordings.iter().zip(&self.recordings) {
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE recording SET display_title = ?2, display_artist_credit_id = ?3,
                                    rev = ?4 WHERE id = ?1",
                        )?
                        .execute((r.raw(), &o.title, credit(o.credit)?, rev))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO recording (id, public_id, display_title,
                                display_artist_credit_id, rev) VALUES (?1, ?2, ?3, ?4, ?5)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.title,
                        credit(o.credit)?,
                        rev,
                    ))?;
                    created_entities.push((Kind::Recording, EntityKey::from_raw(e.id)));
                    created_any = true;
                    done.recordings += 1;
                    e.id
                }
            };
            recording_rows.push(row);
        }
        let recording = |r: Ref<RecordingKey>| match r {
            Ref::Row(row) => Ok(row.raw()),
            Ref::New(at) => recording_rows.get(at).copied().ok_or_else(missing),
        };

        let mut group_rows = Vec::with_capacity(res.groups.len());
        for (o, &dirty) in res.groups.iter().zip(&self.groups) {
            let marks = serde_json::to_string(&o.secondary_types)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE release_group SET display_primary_type = ?2,
                                    display_secondary_types_json = ?3, display_first_date = ?4,
                                    display_first_year = ?5, presentation = ?6, rev = ?7
                             WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            &o.primary_type,
                            &marks,
                            &o.first_date,
                            o.first_year,
                            &o.presentation,
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO release_group (id, public_id, display_primary_type,
                                display_secondary_types_json, display_first_date,
                                display_first_year, presentation, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        &o.primary_type,
                        &marks,
                        &o.first_date,
                        o.first_year,
                        &o.presentation,
                        rev,
                    ))?;
                    created_entities.push((Kind::ReleaseGroup, EntityKey::from_raw(e.id)));
                    created_any = true;
                    e.id
                }
            };
            group_rows.push(row);
        }

        let mut release_rows = Vec::with_capacity(res.releases.len());
        let mut release_group_of_rel = HashMap::new();
        for (o, &dirty) in res.releases.iter().zip(&self.releases) {
            let group = group_rows.get(o.group).copied().ok_or_else(missing)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE release SET release_group_id = ?2, display_title = ?3,
                                    display_artist_credit_id = ?4, display_date = ?5,
                                    display_year = ?6, display_picture_id = ?7, rev = ?8
                             WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            group,
                            &o.title,
                            credit(o.credit)?,
                            &o.date,
                            o.year,
                            o.picture.map(ImageKey::raw),
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO release (id, public_id, release_group_id, display_title,
                                display_artist_credit_id, display_date, display_year,
                                display_picture_id, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        group,
                        &o.title,
                        credit(o.credit)?,
                        &o.date,
                        o.year,
                        o.picture.map(ImageKey::raw),
                        rev,
                    ))?;
                    created_entities.push((Kind::Release, EntityKey::from_raw(e.id)));
                    created_any = true;
                    done.releases += 1;
                    e.id
                }
            };
            release_group_of_rel.insert(row, group);
            release_rows.push(row);
        }
        let release = |at: Option<usize>| {
            at.map(|i| release_rows.get(i).copied().ok_or_else(missing))
                .transpose()
        };
        for ((o, &row), &dirty) in res.groups.iter().zip(&group_rows).zip(&self.group_shows) {
            if dirty {
                conn.prepare_cached(
                    "UPDATE release_group SET display_release_id = ?2, rev = ?3 WHERE id = ?1",
                )?
                .execute((row, release(o.display_release)?, rev))?;
            }
        }

        let mut appearance_rows = Vec::with_capacity(res.appearances.len());
        let mut release_of_app = HashMap::new();
        let mut search_updates = Vec::new();
        for ((o, &dirty), search) in res
            .appearances
            .iter()
            .zip(&self.appearances)
            .zip(&self.search)
        {
            let rel_id = release(o.release)?;
            let row = match o.r {
                Ref::Row(r) => {
                    if dirty {
                        conn.prepare_cached(
                            "UPDATE track_appearance SET display_title = ?2,
                                    display_artist_credit_id = ?3, display_disc_number = ?4,
                                    display_track_number = ?5, display_duration_ms = ?6,
                                    display_added_at_ms = ?7, rev = ?8 WHERE id = ?1",
                        )?
                        .execute((
                            r.raw(),
                            &o.title,
                            credit(o.credit)?,
                            o.disc,
                            o.track,
                            o.duration_ms,
                            o.added_at_ms,
                            rev,
                        ))?;
                        done.displayed += 1;
                    }
                    r.raw()
                }
                Ref::New(_) => {
                    let e = next_alloc()?;
                    conn.prepare_cached(
                        "INSERT INTO track_appearance (id, public_id, recording_id, release_id,
                                display_title, display_artist_credit_id, display_disc_number,
                                display_track_number, display_duration_ms, display_added_at_ms, rev)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                    )?
                    .execute((
                        e.id,
                        e.public_id.as_bytes(),
                        recording(o.recording)?,
                        rel_id,
                        &o.title,
                        credit(o.credit)?,
                        o.disc,
                        o.track,
                        o.duration_ms,
                        o.added_at_ms,
                        rev,
                    ))?;
                    created_entities.push((Kind::TrackAppearance, EntityKey::from_raw(e.id)));
                    created_any = true;
                    e.id
                }
            };
            if let Some(text) = search {
                conn.prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                    .execute([row])?;
                conn.prepare_cached(
                    "INSERT INTO search_text (rowid, title, artist, album) VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute((row, &text.0, &text.1, &text.2))?;
                search_updates.push((TrackKey::from_raw(row), text.clone()));
            }
            release_of_app.insert(row, rel_id);
            appearance_rows.push(row);
        }
        for row in &self.unsearchable {
            conn.prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                .execute([row.raw()])?;
        }

        let mut resolved_successors: BTreeMap<i64, (&'static str, i64)> = BTreeMap::new();
        for Successor {
            kind,
            entity,
            successor,
        } in &res.successors
        {
            let target = match *successor {
                Ref::Row(r) => r.raw(),
                Ref::New(idx) => {
                    let list = match kind {
                        Kind::Artist => &artist_rows,
                        Kind::Recording => &recording_rows,
                        Kind::ReleaseGroup => &group_rows,
                        Kind::Release => &release_rows,
                        Kind::TrackAppearance => &appearance_rows,
                    };
                    list.get(idx).copied().ok_or_else(missing)?
                }
            };
            if target != entity.raw() {
                resolved_successors.insert(entity.raw(), (kind.entity_kind(), target));
            }
        }
        if self.successors_changed {
            let mut del =
                conn.prepare_cached("DELETE FROM entity_successor WHERE entity_id = ?1")?;
            for (&entity, &old_target) in &self.old_successors_in_scope {
                let keep = resolved_successors
                    .get(&entity.raw())
                    .is_some_and(|&(_, t)| t == old_target.raw());
                if !keep {
                    del.execute([entity.raw()])?;
                }
            }
            let mut ins = conn.prepare_cached(
                "INSERT OR REPLACE INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (&entity, &(kind, target)) in &resolved_successors {
                if self
                    .old_successors_in_scope
                    .get(&EntityKey::from_raw(entity))
                    .copied()
                    .map(EntityKey::raw)
                    != Some(target)
                {
                    ins.execute((entity, kind, target, rev))?;
                }
            }
        }

        let mut artist_key_inserts = Vec::new();
        for (idx, kind, value) in &self.artist_key_writes {
            let row = artist_rows.get(*idx).copied().ok_or_else(missing)?;
            let ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
            artist_key_inserts.push((kind.as_str(), value.clone(), row, ver));
        }
        for (row, key) in &self.rekeyed {
            if let Some(key) = key {
                artist_key_inserts.push(("name", key.clone(), row.raw(), Some(NORMALIZER_VERSION)));
            }
        }

        let mut bindings = Vec::new();
        for out in res.items.iter().filter(|o| o.changed) {
            let (Some(bound), Some(decision)) = (out.recording, &out.decision) else {
                continue;
            };
            let bound = recording(bound)?;
            let withheld = decision
                .evidence
                .withheld
                .as_ref()
                .map(|w| {
                    Ok::<_, Error>(StoredWithheld {
                        cause: w.cause.as_str(),
                        item: w.item.raw(),
                        recording: w.recording.map(&recording).transpose()?,
                    })
                })
                .transpose()?;
            let appearance_id = match out.appearance {
                Some(Ref::Row(r)) => Some(r.raw()),
                Some(Ref::New(at)) => Some(appearance_rows.get(at).copied().ok_or_else(missing)?),
                None => None,
            };
            let effective_recording_id = resolved_successors.get(&bound).map_or(bound, |(_, t)| *t);
            bindings.push(BindingRecord {
                source_item_id: out.item.raw(),
                recording_id: bound,
                effective_recording_id,
                appearance_id,
                method: decision.method.as_str(),
                resolver_version: self.resolver,
                normalizer_version: NORMALIZER_VERSION,
                score: Some(decision.score),
                runner_up_gap: decision.runner_up_gap,
                penalty_vector_json: decision
                    .penalties
                    .as_ref()
                    .map(serde_json::to_string)
                    .transpose()?,
                evidence_json: serde_json::to_string(&StoredEvidence {
                    evidence: &decision.evidence,
                    withheld,
                })?,
                needs_review: decision.needs_review,
                across_albums: decision.evidence.across_albums.is_some(),
            });
            done.assignments += 1;
        }

        let mut after_live: EntityMembers = HashMap::new();
        for (out, &retired) in res.items.iter().zip(&self.item_retired) {
            if retired {
                continue;
            }
            if let Some(rec_ref) = out.recording {
                after_live
                    .entry((Kind::Recording, EntityKey::from_raw(recording(rec_ref)?)))
                    .or_default()
                    .insert(out.item);
            }
            if let Some(app_ref) = out.appearance {
                let app_id = match app_ref {
                    Ref::Row(r) => r.raw(),
                    Ref::New(at) => appearance_rows.get(at).copied().ok_or_else(missing)?,
                };
                after_live
                    .entry((Kind::TrackAppearance, EntityKey::from_raw(app_id)))
                    .or_default()
                    .insert(out.item);
                let rel_id = release_of_app.get(&app_id).copied().unwrap_or_else(|| {
                    self.existing_appearances
                        .get(&TrackKey::from_raw(app_id))
                        .and_then(|(_, r)| r.map(ReleaseKey::raw))
                });
                if let Some(rel_id) = rel_id {
                    after_live
                        .entry((Kind::Release, EntityKey::from_raw(rel_id)))
                        .or_default()
                        .insert(out.item);
                    let grp_id = release_group_of_rel.get(&rel_id).copied().or_else(|| {
                        self.existing_release_groups
                            .get(&ReleaseKey::from_raw(rel_id))
                            .copied()
                            .map(ReleaseGroupKey::raw)
                    });
                    if let Some(grp_id) = grp_id {
                        after_live
                            .entry((Kind::ReleaseGroup, EntityKey::from_raw(grp_id)))
                            .or_default()
                            .insert(out.item);
                    }
                }
            }
        }

        let mut origin_memory_inserts = Vec::new();
        for &(kind, entity) in &created_entities {
            for &item in after_live.get(&(kind, entity)).into_iter().flatten() {
                origin_memory_inserts.push((kind.entity_kind(), entity.raw(), item.raw()));
            }
        }
        let mut emptied_memory_deletes: Vec<(&'static str, i64)> = self
            .emptied_entities
            .iter()
            .copied()
            .filter(|k| after_live.contains_key(k))
            .map(|(k, e)| (k.entity_kind(), e.raw()))
            .collect();
        let mut emptied_memory_inserts = Vec::new();
        for (&key, departed, replace) in self
            .before_live
            .iter()
            .filter(|(k, d)| !after_live.contains_key(*k) && !d.is_empty())
            .map(|(k, d)| (k, d, true))
            .chain(
                self.unrecorded_empties
                    .iter()
                    .filter(|(k, d)| {
                        !after_live.contains_key(*k)
                            && !self.before_live.contains_key(*k)
                            && !d.is_empty()
                    })
                    .map(|(k, d)| (k, d, false)),
            )
        {
            if replace {
                emptied_memory_deletes.push((key.0.entity_kind(), key.1.raw()));
            }
            for &item in departed {
                emptied_memory_inserts.push((key.0.entity_kind(), key.1.raw(), item.raw()));
            }
        }

        let mut touched = InvalidationSet::NONE;
        if done.assignments > 0
            || created_any
            || self.successors_changed
            || !self.unsearchable.is_empty()
        {
            touched |= InvalidationSet::MEMBERSHIP;
        }
        if done.displayed > 0
            || self.search.iter().any(Option::is_some)
            || self.group_shows.iter().any(|&d| d)
            || self.wipe_display
        {
            touched |= InvalidationSet::METADATA;
        }

        let stale_artist_key_deletes: Vec<(i64, String)> = self
            .stale_artist_key_deletes
            .iter()
            .map(|(id, v)| (id.raw(), v.clone()))
            .collect();
        let versions_json = self.versions.then(|| versions(self.resolver));
        let delta = CatalogDurableDelta {
            stale_artist_key_deletes,
            artist_key_inserts,
            bindings,
            align_source_items: self.successors_changed,
            origin_memory_inserts,
            emptied_memory_deletes,
            emptied_memory_inserts,
            versions_json,
            touched,
            history_input_changed: changes_shown || self.wipe_display,
            result_json: serde_json::to_string(&done)?,
        };
        let patch = CommittedPatch {
            resolved: done,
            resolution: self.resolution,
            scope: self.scope,
            artist_rows,
            credit_rows,
            recording_rows,
            group_rows,
            release_rows,
            appearance_rows,
            search_updates,
            unsearchable: self.unsearchable,
            resolved_successors,
            after_live,
            rekeyed: self.rekeyed,
            wipe_display: self.wipe_display,
        };
        Ok((patch, delta))
    }
}

/// Clears derived display columns on live catalog rows and `search_text`
/// inside the Condition 3 authorizer (`rebuild_display`).
fn wipe_live_display(conn: &Connection, rev: i64) -> Result<(), Error> {
    let live_apps = "SELECT a.appearance_id FROM assignment a
        JOIN source_item si ON si.id = a.source_item_id
        JOIN source_item_revision sr ON sr.id = si.current_revision_id
        WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'
          AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
          AND a.appearance_id IS NOT NULL";
    let live_rels = format!(
        "SELECT ta.release_id FROM track_appearance ta
         WHERE ta.id IN ({live_apps}) AND ta.release_id IS NOT NULL
         UNION
         SELECT s.successor_id FROM track_appearance ta
         JOIN entity_successor s ON s.entity_id = ta.release_id WHERE ta.id IN ({live_apps})"
    );
    let live_credits = format!(
        "SELECT ta.display_artist_credit_id FROM track_appearance ta WHERE ta.id IN ({live_apps})
         UNION
         SELECT rel.display_artist_credit_id FROM release rel WHERE rel.id IN ({live_rels})"
    );
    for sql in [
        format!(
            "UPDATE artist SET display_name = NULL, display_sort_name = NULL,
                    match_name = NULL, rev = ?1
             WHERE id IN (
               SELECT acn.artist_id FROM artist_credit_name acn
               WHERE acn.artist_credit_id IN ({live_credits})
               UNION
               SELECT s.successor_id FROM entity_successor s
               JOIN artist_credit_name acn ON acn.artist_id = s.entity_id
               WHERE acn.artist_credit_id IN ({live_credits})
             )"
        ),
        "UPDATE recording SET display_title = NULL, display_artist_credit_id = NULL, rev = ?1
         WHERE EXISTS (
           SELECT 1 FROM assignment a JOIN source_item si ON si.id = a.source_item_id
           JOIN source_item_revision sr ON sr.id = si.current_revision_id
           LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
           WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'
             AND si.retired_at_ms IS NULL AND sr.audio_asset_id IS NOT NULL
             AND coalesce(s.successor_id, a.recording_id) = recording.id
         )"
        .to_owned(),
        format!(
            "UPDATE release_group SET display_primary_type = NULL,
                    display_secondary_types_json = '[]', display_first_date = NULL,
                    display_first_year = NULL, display_release_id = NULL,
                    presentation = NULL, rev = ?1
             WHERE id IN (SELECT release_group_id FROM release WHERE id IN ({live_rels}))"
        ),
        format!(
            "UPDATE release SET display_title = NULL, display_artist_credit_id = NULL,
                    display_date = NULL, display_year = NULL, display_picture_id = NULL, rev = ?1
             WHERE id IN ({live_rels})"
        ),
        format!(
            "UPDATE track_appearance SET display_title = NULL, display_artist_credit_id = NULL,
                    display_disc_number = NULL, display_track_number = NULL,
                    display_duration_ms = NULL, display_added_at_ms = NULL, rev = ?1
             WHERE id IN ({live_apps})"
        ),
    ] {
        conn.execute(&sql, [rev])?;
    }
    conn.execute("DELETE FROM search_text", [])?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Resident catalog state & dedicated worker thread (`ResolverTask`)
// ---------------------------------------------------------------------------

pub(crate) struct ResidentCatalog {
    pub(crate) library: Library,
    pub(crate) shown: Shown,
    pub(crate) base_facts: HashMap<SourceItemKey, Facts>,
    pending_facts: Vec<FactsUpsert>,
    pub(crate) raw_curation: Vec<(i64, String, String)>,
    pub(crate) index: ClusterIndex,
    hydrated_rev: i64,
    projected_catalog_rev: i64,
}

enum SyncDelta {
    Rehydrate,
    Unchanged {
        cat_rev: i64,
        proj_rev: i64,
    },
    Incremental {
        rev: i64,
        cat_rev: i64,
        proj_rev: i64,
        item_updates: Vec<Item>,
        new_facts: Vec<FactsUpsert>,
        new_decisions: Option<Vec<(i64, String, String)>>,
    },
}

/// Resets answer-ledger curation (`confirm`, `decline`, `stop_asking`,
/// `keep_apart`) on a scoped `Library` slice, omitting decision IDs in `undone`.
pub(crate) fn reset_answers_for_undo(
    library: &mut Library,
    base_facts: &HashMap<SourceItemKey, Facts>,
    raw_curation: &[(i64, String, String)],
    undone: &HashSet<i64>,
) -> Result<(), Error> {
    for item in &mut library.items {
        if let Some(base) = base_facts.get(&item.id) {
            item.facts = base.clone();
        }
        item.held.clear();
    }
    library.answer_joins.clear();
    library.noes = Default::default();
    let answer_rows: Vec<(i64, String, String)> = raw_curation
        .iter()
        .filter(|(_, k, _)| {
            matches!(
                k.as_str(),
                "confirm" | "decline" | "stop_asking" | "keep_apart"
            )
        })
        .cloned()
        .collect();
    crate::curation_store::apply_active_decision_rows(library, answer_rows, undone)
}

impl ResidentCatalog {
    fn from_loaded(loaded: LoadedSnapshot, index: ClusterIndex) -> Self {
        let hydrated_rev = loaded.shown.revision;
        let projected_catalog_rev = loaded.shown.projected_catalog_revision;
        Self {
            library: loaded.library,
            shown: loaded.shown,
            base_facts: loaded.base_facts,
            pending_facts: loaded.pending_facts,
            raw_curation: loaded.raw_curation,
            index,
            hydrated_rev,
            projected_catalog_rev,
        }
    }

    fn hydrate_unseeded(
        store: &ritornel_store::LibraryStore,
        policy: &Policy,
    ) -> Result<Self, Error> {
        let loaded = store.read_snapshot(load_snapshot)?;
        let index = ClusterIndex::from_coupling(&loaded.library, policy);
        Ok(Self::from_loaded(loaded, index))
    }

    fn hydrate_seeded(
        store: &ritornel_store::LibraryStore,
        policy: &Policy,
    ) -> Result<Self, Error> {
        let loaded = store.read_snapshot(load_snapshot)?;
        let (index, _) = ClusterIndex::build(&loaded.library, policy);
        Ok(Self::from_loaded(loaded, index))
    }

    /// Current canonical release row ID for a live item, directly from resident state.
    pub(crate) fn canonical_release_of(&self, item: &Item) -> Option<i64> {
        if item.retired {
            return None;
        }
        let app = item.current?.appearance?;
        let rel = self.library.appearances.get(&app)?.1?;
        let key = EntityKey::from_raw(rel.raw());
        Some(
            self.shown
                .successors
                .get(&key)
                .copied()
                .map_or(rel.raw(), EntityKey::raw),
        )
    }

    fn reset_and_apply_curation(&mut self) -> Result<(), Error> {
        for item in &mut self.library.items {
            if !item.held.is_empty() {
                if let Some(base) = self.base_facts.get(&item.id) {
                    item.facts = base.clone();
                }
                item.held.clear();
            }
        }
        self.library.edits.clear();
        self.library.exclusions.clear();
        self.library.aliases.clear();
        self.library.artist_merges.clear();
        self.library.recording_merges.clear();
        self.library.release_merges.clear();
        self.library.track_merges.clear();
        self.library.answer_joins.clear();
        self.library.noes = Default::default();
        for rel in self.library.releases.values_mut() {
            rel.chosen_group = None;
        }
        for grp in self.library.groups.values_mut() {
            grp.presentation = None;
            grp.preferred_release = None;
        }
        crate::curation_store::apply_active_decision_rows(
            &mut self.library,
            self.raw_curation.clone(),
            &HashSet::new(),
        )
    }

    /// Incrementally syncs committed durable writes since `self.hydrated_rev`.
    fn sync_durable(
        &mut self,
        store: &ritornel_store::LibraryStore,
        policy: &Policy,
    ) -> Result<(i64, i64, Vec<SourceItemKey>, bool), Error> {
        let (since, expected_proj) = (self.hydrated_rev, self.projected_catalog_rev);
        let expected_versions = self.shown.versions.clone();
        let (check_external, check_items, check_curation) = store.write_revs_since(since);
        let synced = store.read_snapshot(move |conn| {
            let wm = watermarks(conn)?;
            if wm.projected_catalog_rev != expected_proj {
                return Ok(SyncDelta::Rehydrate);
            }
            if wm.rev == since {
                return Ok(SyncDelta::Unchanged {
                    cat_rev: wm.catalog_rev,
                    proj_rev: wm.projected_catalog_rev,
                });
            }
            if check_external {
                let stored_versions: Text = conn
                    .query_row(
                        "SELECT value_json FROM library_setting WHERE key = ?1",
                        [VERSIONS_SETTING],
                        |r| r.get(0),
                    )
                    .optional()?;
                if stored_versions != expected_versions {
                    return Ok(SyncDelta::Rehydrate);
                }
                let external_mutation: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM assignment WHERE rev > ?1)
                         OR EXISTS (SELECT 1 FROM artist_key WHERE rev > ?1)
                         OR EXISTS (SELECT 1 FROM entity_successor WHERE rev > ?1)
                         OR EXISTS (SELECT 1 FROM entity_origin_memory WHERE rev > ?1)
                         OR EXISTS (SELECT 1 FROM entity_emptied_memory WHERE rev > ?1)
                         OR EXISTS (SELECT 1 FROM source_item_facts WHERE rev > ?1)",
                    [since],
                    |r| r.get(0),
                )?;
                if external_mutation {
                    return Ok(SyncDelta::Rehydrate);
                }
            }
            let mut new_facts = Vec::new();
            let item_updates = if check_items {
                load_items(conn, Some(since), None, &mut new_facts)?
            } else {
                Vec::new()
            };
            let new_decisions = if check_curation {
                let curation_changed: bool = conn.query_row(
                    "SELECT EXISTS (SELECT 1 FROM curation_decision WHERE rev > ?1)",
                    [since],
                    |r| r.get(0),
                )?;
                curation_changed
                    .then(|| load_raw_curation(conn))
                    .transpose()?
            } else {
                None
            };
            Ok(SyncDelta::Incremental {
                rev: wm.rev,
                cat_rev: wm.catalog_rev,
                proj_rev: wm.projected_catalog_rev,
                item_updates,
                new_facts,
                new_decisions,
            })
        })?;

        match synced {
            SyncDelta::Rehydrate => {
                *self = Self::hydrate_unseeded(store, policy)?;
                Ok((
                    self.shown.catalog_revision,
                    self.shown.projected_catalog_revision,
                    Vec::new(),
                    true,
                ))
            }
            SyncDelta::Unchanged { cat_rev, proj_rev } => {
                Ok((cat_rev, proj_rev, Vec::new(), false))
            }
            SyncDelta::Incremental {
                rev,
                cat_rev,
                proj_rev,
                item_updates,
                new_facts,
                new_decisions,
            } => {
                let mut seeds = Vec::new();
                let mut needs_full = false;
                if !item_updates.is_empty() {
                    let mut resorted = false;
                    let mut changed_ids = Vec::with_capacity(item_updates.len());
                    for upd in item_updates {
                        changed_ids.push(upd.id);
                        self.base_facts.insert(upd.id, upd.facts.clone());
                        if let Some(idx) = self.index.item_pos(upd.id) {
                            if let Some(slot) = self.library.items.get_mut(idx) {
                                let current = slot.current;
                                *slot = Item { current, ..upd };
                            }
                        } else {
                            self.library.items.push(upd);
                            resorted = true;
                        }
                    }
                    if resorted {
                        self.library
                            .items
                            .sort_by_key(|it| (it.first_seen_ms, it.id));
                        self.index.refresh_positions(&self.library);
                    }
                    let old_neighbors =
                        self.index
                            .reindex_items(&self.library, policy, &changed_ids);
                    seeds.extend(changed_ids);
                    seeds.extend(old_neighbors);
                }
                self.pending_facts.extend(new_facts);

                let curation_changed = new_decisions.is_some();
                if let Some(decisions) = new_decisions {
                    self.raw_curation = decisions;
                }
                if curation_changed || (!seeds.is_empty() && !self.raw_curation.is_empty()) {
                    let prev_aliases = self.library.aliases.clone();
                    let prev_artist_merges = self.library.artist_merges.clone();
                    let prev_facts: HashMap<_, _> = self
                        .library
                        .items
                        .iter()
                        .filter(|it| !it.held.is_empty())
                        .map(|it| (it.id, (it.facts.clone(), it.held.clone())))
                        .collect();
                    self.reset_and_apply_curation()?;
                    let fact_changed: Vec<SourceItemKey> = self
                        .library
                        .items
                        .iter()
                        .filter(|it| match prev_facts.get(&it.id) {
                            Some((f, h)) => *f != it.facts || *h != it.held,
                            None => !it.held.is_empty(),
                        })
                        .map(|it| it.id)
                        .collect();
                    if !fact_changed.is_empty() {
                        let old = self
                            .index
                            .reindex_items(&self.library, policy, &fact_changed);
                        seeds.extend(fact_changed);
                        seeds.extend(old);
                    }
                    if curation_changed
                        && (self.library.artist_merges != prev_artist_merges
                            || self.library.aliases != prev_aliases)
                    {
                        needs_full = true;
                    }
                }

                self.hydrated_rev = rev;
                self.shown.revision = rev;
                self.shown.catalog_revision = cat_rev;
                self.shown.projected_catalog_revision = proj_rev;
                Ok((cat_rev, proj_rev, seeds, needs_full))
            }
        }
    }

    /// Advances resident RAM **only after** `commit_catalog_projection` commits.
    fn apply_committed(
        &mut self,
        policy: &Policy,
        committed_rev: i64,
        projected_catalog_rev: i64,
        patch: CommittedPatch,
        delta: CatalogDurableDelta,
        commit_state: ClusterCommitState,
    ) {
        let res = &patch.resolution;
        if patch.wipe_display {
            self.shown.search.clear();
        }
        for (o, &id) in res.artists.iter().zip(&patch.artist_rows) {
            self.shown.artists.insert(
                ArtistIdKey::from_raw(id),
                (
                    Some(o.name.clone()),
                    Some(o.sort_name.clone()),
                    Some(o.match_name.clone()),
                ),
            );
        }
        for (row, key) in &patch.rekeyed {
            if let Some(entry) = self.shown.artists.get_mut(row) {
                entry.2 = key.clone();
            }
        }
        for (artist_id, old_val) in &delta.stale_artist_key_deletes {
            let aid = ArtistIdKey::from_raw(*artist_id);
            self.library.artist_keys.retain(|e| {
                !(e.kind == ArtistKeyKind::Name && e.artist == aid && e.value == *old_val)
            });
        }
        for (kind_str, val, artist_id, normalizer_version) in &delta.artist_key_inserts {
            if let Some(kind) = ArtistKeyKind::parse(kind_str) {
                self.library.artist_keys.push(ExistingArtistKey {
                    kind,
                    value: val.clone(),
                    artist: ArtistIdKey::from_raw(*artist_id),
                    normalizer_version: *normalizer_version,
                });
            }
        }
        if patch.scope.full {
            self.library.artist_keys_by = None;
        }

        for (o, &id) in res.credits.iter().zip(&patch.credit_rows) {
            if o.r.row().is_none() {
                let names = o
                    .names
                    .iter()
                    .filter_map(|(i, n, j)| {
                        Some((
                            ArtistIdKey::from_raw(*patch.artist_rows.get(*i)?),
                            n.clone(),
                            j.clone(),
                        ))
                    })
                    .collect();
                self.library.credits.push(ExistingCredit {
                    id: CreditKey::from_raw(id),
                    text: o.text.clone(),
                    names,
                });
            }
        }
        let credit_key = |at: Option<usize>| {
            at.and_then(|i| patch.credit_rows.get(i).copied())
                .map(CreditKey::from_raw)
        };
        let release_key = |at: Option<usize>| {
            at.and_then(|i| patch.release_rows.get(i).copied())
                .map(ReleaseKey::from_raw)
        };

        for (o, &id) in res.recordings.iter().zip(&patch.recording_rows) {
            if o.r.row().is_none() || o.projected {
                self.shown.recordings.insert(
                    RecordingKey::from_raw(id),
                    (o.title.clone(), credit_key(o.credit)),
                );
            }
        }
        for (o, &id) in res.groups.iter().zip(&patch.group_rows) {
            let gid = ReleaseGroupKey::from_raw(id);
            let marks =
                serde_json::to_string(&o.secondary_types).unwrap_or_else(|_| "[]".to_owned());
            self.shown.groups.insert(
                gid,
                (
                    o.primary_type.clone(),
                    marks,
                    o.first_date.clone(),
                    o.first_year,
                    release_key(o.display_release),
                    o.presentation.clone(),
                ),
            );
            self.library.groups.entry(gid).or_default();
        }
        for (o, &id) in res.releases.iter().zip(&patch.release_rows) {
            let rid = ReleaseKey::from_raw(id);
            if let Some(&gid_raw) = patch.group_rows.get(o.group) {
                let gid = ReleaseGroupKey::from_raw(gid_raw);
                self.shown.releases.insert(
                    rid,
                    (
                        gid,
                        o.title.clone(),
                        credit_key(o.credit),
                        o.date.clone(),
                        o.year,
                        o.picture,
                    ),
                );
                self.library
                    .releases
                    .entry(rid)
                    .and_modify(|e| e.group = gid)
                    .or_insert(ExistingRelease {
                        chosen_group: None,
                        group: gid,
                    });
            }
        }
        for (o, &id) in res.appearances.iter().zip(&patch.appearance_rows) {
            let tid = TrackKey::from_raw(id);
            let rec_id = match o.recording {
                Ref::Row(r) => r,
                Ref::New(i) => {
                    RecordingKey::from_raw(patch.recording_rows.get(i).copied().unwrap_or_default())
                }
            };
            self.library
                .appearances
                .insert(tid, (rec_id, release_key(o.release)));
            self.shown.appearances.insert(
                tid,
                (
                    o.title.clone(),
                    credit_key(o.credit),
                    o.disc,
                    o.track,
                    o.duration_ms,
                    o.added_at_ms,
                ),
            );
        }
        self.shown.search.extend(patch.search_updates);
        for row in patch.unsearchable {
            self.shown.search.remove(&row);
        }

        if delta.align_source_items {
            if patch.scope.full {
                self.shown.successors.clear();
            } else {
                for &(_, entity) in &patch.scope.entities {
                    self.shown.successors.remove(&entity);
                }
            }
            for (&entity, &(_, target)) in &patch.resolved_successors {
                self.shown
                    .successors
                    .insert(EntityKey::from_raw(entity), EntityKey::from_raw(target));
            }
        }
        for b in &delta.bindings {
            if let Some(idx) = self
                .index
                .item_pos(SourceItemKey::from_raw(b.source_item_id))
                && let Some(item) = self.library.items.get_mut(idx)
                && let Some(method) = Method::parse(b.method)
            {
                item.current = Some(Current {
                    recording: RecordingKey::from_raw(b.recording_id),
                    appearance: b.appearance_id.map(TrackKey::from_raw),
                    method,
                    by_user: false,
                    needs_review: b.needs_review,
                    across_albums: b.across_albums,
                });
            }
        }

        if patch.scope.full {
            self.shown.live_members = patch.after_live;
            self.shown.unrecorded_empties.clear();
        } else {
            for &key in &patch.scope.entities {
                self.shown.live_members.remove(&key);
                self.shown.unrecorded_empties.remove(&key);
            }
            self.shown.live_members.extend(patch.after_live);
        }
        let mut new_memory = Vec::new();
        for (kind_str, entity_raw, item_raw) in delta.origin_memory_inserts {
            if let Some(kind) = Kind::parse_entity_kind(kind_str) {
                let (entity, item) = (
                    EntityKey::from_raw(entity_raw),
                    SourceItemKey::from_raw(item_raw),
                );
                let entry = self
                    .library
                    .origin_memory
                    .entry((kind, entity))
                    .or_default();
                if !entry.contains(&item) {
                    entry.push(item);
                }
                new_memory.push((kind, entity, item));
            }
        }
        for (kind_str, entity_raw) in delta.emptied_memory_deletes {
            if let Some(kind) = Kind::parse_entity_kind(kind_str) {
                self.library
                    .emptied_memory
                    .remove(&(kind, EntityKey::from_raw(entity_raw)));
            }
        }
        for (kind_str, entity_raw, item_raw) in delta.emptied_memory_inserts {
            if let Some(kind) = Kind::parse_entity_kind(kind_str) {
                let (entity, item) = (
                    EntityKey::from_raw(entity_raw),
                    SourceItemKey::from_raw(item_raw),
                );
                let entry = self
                    .library
                    .emptied_memory
                    .entry((kind, entity))
                    .or_insert_with(|| (committed_rev, Vec::new()));
                entry.0 = entry.0.max(committed_rev);
                if !entry.1.contains(&item) {
                    entry.1.push(item);
                }
                new_memory.push((kind, entity, item));
            }
        }
        if let Some(v) = delta.versions_json {
            self.shown.versions = Some(v);
        }
        self.pending_facts.clear();
        self.hydrated_rev = committed_rev;
        self.projected_catalog_rev = projected_catalog_rev;
        self.shown.revision = committed_rev;
        self.shown.projected_catalog_revision = projected_catalog_rev;
        self.index.apply_committed(
            &self.library,
            policy,
            &patch.scope,
            commit_state,
            &new_memory,
        );
    }
}

enum ExplicitMode {
    Resolve,
    RebuildDisplay,
}

struct ExplicitJob {
    request: WriteRequest,
    cancel: Option<crate::JobCancel>,
    mode: ExplicitMode,
    reply: mpsc::SyncSender<Result<Option<(Written, Resolved)>, Error>>,
}

#[cfg(test)]
#[derive(Default)]
struct TestHooks {
    fail_next_projections: usize,
    pause_gate: Option<(mpsc::SyncSender<()>, mpsc::Receiver<()>)>,
    last_pass_was_full: Option<bool>,
    last_pass_items: usize,
    stale_retries: usize,
}

#[derive(Default)]
struct Control {
    shutdown: bool,
    requested_catalog_rev: i64,
    dirty_items: BTreeSet<SourceItemKey>,
    dirty_entities: BTreeSet<(Kind, EntityKey)>,
    dirty_all: bool,
    explicit: VecDeque<ExplicitJob>,
    projected_catalog_rev: i64,
    cycle: u64,
    last_cycle_failed: bool,
    last_resolved: Resolved,
    #[cfg(test)]
    test_hooks: TestHooks,
}

impl Control {
    fn take_dirty(&mut self) -> (Vec<SourceItemKey>, Vec<(Kind, EntityKey)>, bool) {
        (
            std::mem::take(&mut self.dirty_items).into_iter().collect(),
            std::mem::take(&mut self.dirty_entities)
                .into_iter()
                .collect(),
            std::mem::replace(&mut self.dirty_all, false),
        )
    }
}

struct ResolverShared {
    store: Arc<ritornel_store::LibraryStore>,
    resident: Mutex<Option<ResidentCatalog>>,
    control: Mutex<Control>,
    wake_worker: Condvar,
    wake_waiters: Condvar,
    evidence_cache: RwLock<Option<Arc<EvidenceCache>>>,
}

impl ResolverShared {
    fn ctrl(&self) -> MutexGuard<'_, Control> {
        self.control.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn resident(&self) -> MutexGuard<'_, Option<ResidentCatalog>> {
        self.resident.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Handle owning the resident `"catalog-resolver"` worker thread and in-RAM evidence cache.
pub(crate) struct ResolverHandle {
    shared: Arc<ResolverShared>,
    worker: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl std::fmt::Debug for ResolverHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResolverHandle").finish_non_exhaustive()
    }
}

impl ResolverHandle {
    pub(crate) fn start(store: Arc<ritornel_store::LibraryStore>) -> Self {
        let wm = store.read(watermarks).unwrap_or_default();
        let shared = Arc::new(ResolverShared {
            store,
            resident: Mutex::new(None),
            control: Mutex::new(Control {
                requested_catalog_rev: wm.catalog_rev,
                projected_catalog_rev: wm.projected_catalog_rev,
                dirty_all: wm.projected_catalog_rev < wm.catalog_rev,
                ..Control::default()
            }),
            wake_worker: Condvar::new(),
            wake_waiters: Condvar::new(),
            evidence_cache: RwLock::new(None),
        });
        let worker_shared = Arc::clone(&shared);
        let handle = std::thread::Builder::new()
            .name("catalog-resolver".to_owned())
            .spawn(move || resolver_worker_loop(worker_shared))
            .ok();
        Self {
            shared,
            worker: Mutex::new(handle),
        }
    }

    pub(crate) fn shutdown(&self) {
        {
            let mut ctrl = self.shared.ctrl();
            ctrl.shutdown = true;
            self.shared.wake_worker.notify_all();
            self.shared.wake_waiters.notify_all();
        }
        if let Some(handle) = self
            .worker
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            let _ = handle.join();
        }
    }

    /// Runs `work` against the synced, seeded resident catalog without reloading
    /// or re-resolving the full library from SQLite.
    pub(crate) fn with_resident<T>(
        &self,
        work: impl FnOnce(&ResidentCatalog) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let policy = Policy::current();
        let mut guard = self.shared.resident();
        match guard.as_mut() {
            None => {
                *guard = Some(ResidentCatalog::hydrate_seeded(
                    &self.shared.store,
                    &policy,
                )?);
            }
            Some(state) => {
                let _ = state.sync_durable(&self.shared.store, &policy)?;
                if !state.index.is_seeded() {
                    let full = state
                        .index
                        .resolve_dirty(&state.library, &policy, &[], &[], true);
                    state.index.seed_from_full(full.commit_state);
                }
            }
        }
        let Some(state) = guard.as_ref() else {
            return Err(Error::Corrupt("resident catalog missing after hydrate"));
        };
        work(state)
    }

    #[cfg(test)]
    pub(crate) fn clear_evidence_cache(&self) {
        if let Ok(mut guard) = self.shared.evidence_cache.write() {
            *guard = None;
        }
    }

    pub(crate) fn request_and_wait(
        &self,
        target_catalog_rev: i64,
        hint: DirtyHint,
        timeout: Duration,
    ) -> ProjectionWait {
        let mut ctrl = self.shared.ctrl();
        match hint {
            DirtyHint::Items(items) => ctrl.dirty_items.extend(items),
            DirtyHint::Entities(entities) => ctrl.dirty_entities.extend(entities),
            DirtyHint::All => ctrl.dirty_all = true,
        }
        ctrl.requested_catalog_rev = ctrl.requested_catalog_rev.max(target_catalog_rev);
        if ctrl.projected_catalog_rev >= target_catalog_rev {
            return ProjectionWait::of(true, ctrl.projected_catalog_rev, ctrl.last_resolved);
        }
        if ctrl.shutdown {
            return ProjectionWait::of(false, ctrl.projected_catalog_rev, Resolved::default());
        }
        ctrl.last_cycle_failed = false;
        let start_cycle = ctrl.cycle;
        self.shared.wake_worker.notify_one();
        let deadline = Instant::now() + timeout;
        loop {
            if ctrl.projected_catalog_rev >= target_catalog_rev {
                return ProjectionWait::of(true, ctrl.projected_catalog_rev, ctrl.last_resolved);
            }
            if ctrl.shutdown || (ctrl.cycle > start_cycle && ctrl.last_cycle_failed) {
                return ProjectionWait::of(false, ctrl.projected_catalog_rev, Resolved::default());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return ProjectionWait::of(false, ctrl.projected_catalog_rev, Resolved::default());
            };
            let (guard, waited) = self
                .shared
                .wake_waiters
                .wait_timeout(ctrl, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            ctrl = guard;
            if waited.timed_out() && ctrl.projected_catalog_rev < target_catalog_rev {
                return ProjectionWait::of(false, ctrl.projected_catalog_rev, Resolved::default());
            }
        }
    }

    fn run_explicit(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
        mode: ExplicitMode,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        let (reply, rx) = mpsc::sync_channel(1);
        {
            let mut ctrl = self.shared.ctrl();
            if ctrl.shutdown {
                return Err(Error::WriterStopped);
            }
            ctrl.explicit.push_back(ExplicitJob {
                request,
                cancel,
                mode,
                reply,
            });
            self.shared.wake_worker.notify_one();
        }
        rx.recv().map_err(|_| Error::WriterStopped)?
    }

    pub(crate) fn evidence(&self) -> Result<(u64, Arc<EvidenceCache>), Error> {
        let (rev, key) = self.shared.store.read(evidence_key)?;
        if let Ok(guard) = self.shared.evidence_cache.read()
            && let Some(cache) = guard.as_ref()
            && cache.key == key
        {
            return Ok((unsigned(rev), Arc::clone(cache)));
        }
        let built = Arc::new(build_evidence_cache(self, key)?);
        if let Ok(mut guard) = self.shared.evidence_cache.write() {
            *guard = Some(Arc::clone(&built));
        }
        Ok((unsigned(rev), built))
    }

    #[cfg(test)]
    pub(crate) fn fail_next_projections(&self, count: usize) {
        self.shared.ctrl().test_hooks.fail_next_projections = count;
    }

    #[cfg(test)]
    pub(crate) fn install_pause_gate(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        let (entered_tx, entered_rx) = mpsc::sync_channel(1);
        let (release_tx, release_rx) = mpsc::sync_channel(1);
        self.shared.ctrl().test_hooks.pause_gate = Some((entered_tx, release_rx));
        (entered_rx, release_tx)
    }

    #[cfg(test)]
    pub(crate) fn last_pass_stats(&self) -> (Option<bool>, usize, usize) {
        let h = &self.shared.ctrl().test_hooks;
        (h.last_pass_was_full, h.last_pass_items, h.stale_retries)
    }
}

impl Drop for ResolverHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct CycleJob {
    request: WriteRequest,
    cancel: Option<crate::JobCancel>,
    seed_items: Vec<SourceItemKey>,
    seed_entities: Vec<(Kind, EntityKey)>,
    force_full: bool,
    wipe_display: bool,
    explicit: bool,
}

fn resolver_worker_loop(shared: Arc<ResolverShared>) {
    let policy = Policy::current();
    loop {
        let (explicit, seed_items, seed_entities, force_full) = {
            let mut ctrl = shared.ctrl();
            loop {
                if ctrl.shutdown {
                    while let Some(job) = ctrl.explicit.pop_front() {
                        let _ = job.reply.send(Err(Error::WriterStopped));
                    }
                    shared.wake_waiters.notify_all();
                    return;
                }
                if let Some(job) = ctrl.explicit.pop_front() {
                    let (items, entities, all) = ctrl.take_dirty();
                    break (Some(job), items, entities, all);
                }
                if ctrl.requested_catalog_rev > ctrl.projected_catalog_rev
                    && !ctrl.last_cycle_failed
                {
                    let (items, entities, all) = ctrl.take_dirty();
                    break (None, items, entities, all);
                }
                ctrl = shared
                    .wake_worker
                    .wait(ctrl)
                    .unwrap_or_else(PoisonError::into_inner);
            }
        };

        #[cfg(test)]
        {
            let gate = shared.ctrl().test_hooks.pause_gate.take();
            if let Some((entered, release)) = gate {
                let _ = entered.send(());
                let _ = release.recv();
                if shared.ctrl().shutdown {
                    if let Some(job) = explicit {
                        let _ = job.reply.send(Err(Error::WriterStopped));
                    }
                    shared.wake_waiters.notify_all();
                    return;
                }
            }
            let fail = {
                let mut ctrl = shared.ctrl();
                if ctrl.test_hooks.fail_next_projections > 0 {
                    ctrl.test_hooks.fail_next_projections -= 1;
                    true
                } else {
                    false
                }
            };
            if fail {
                if let Some(job) = explicit {
                    let _ = job.reply.send(Err(Error::FailPoint));
                }
                let mut ctrl = shared.ctrl();
                ctrl.cycle += 1;
                ctrl.last_cycle_failed = true;
                ctrl.dirty_all = true;
                shared.wake_waiters.notify_all();
                continue;
            }
        }

        let (reply, job) = match explicit {
            Some(job) => {
                let wipe = matches!(job.mode, ExplicitMode::RebuildDisplay);
                (
                    Some(job.reply),
                    CycleJob {
                        request: job.request,
                        cancel: job.cancel,
                        seed_items,
                        seed_entities,
                        force_full: force_full || wipe,
                        wipe_display: wipe,
                        explicit: true,
                    },
                )
            }
            None => (
                None,
                CycleJob {
                    request: WriteRequest {
                        method: CATALOG_PROJECT_METHOD,
                        command: None,
                        client: None,
                    },
                    cancel: None,
                    seed_items,
                    seed_entities,
                    force_full,
                    wipe_display: false,
                    explicit: false,
                },
            ),
        };
        let (result, new_proj_rev) = {
            let mut resident = shared.resident();
            let res = run_projection_cycle(&shared, &mut resident, &policy, job);
            let proj = resident.as_ref().map(|r| r.projected_catalog_rev);
            (res, proj)
        };
        {
            let mut ctrl = shared.ctrl();
            ctrl.cycle += 1;
            match &result {
                Ok(outcome) => {
                    if let Some(proj) = new_proj_rev {
                        ctrl.projected_catalog_rev = proj;
                    }
                    ctrl.last_cycle_failed = false;
                    ctrl.last_resolved = outcome.as_ref().map_or(Resolved::default(), |(_, r)| *r);
                }
                Err(err) => {
                    if reply.is_none() {
                        tracing::error!(%err, "background catalog projection failed");
                    }
                    ctrl.last_cycle_failed = true;
                    ctrl.dirty_all = true;
                }
            }
            shared.wake_waiters.notify_all();
        }
        if let Some(tx) = reply {
            let _ = tx.send(result);
        }
    }
}

fn run_projection_cycle(
    shared: &ResolverShared,
    resident: &mut Option<ResidentCatalog>,
    policy: &Policy,
    mut job: CycleJob,
) -> Result<Option<(Written, Resolved)>, Error> {
    let mut tries = 0usize;
    loop {
        if let Some(cancel) = &job.cancel {
            cancel.check()?;
        }
        let (target_cat_rev, db_proj_rev) = match resident.as_mut() {
            None => {
                let hydrated = ResidentCatalog::hydrate_unseeded(&shared.store, policy)?;
                let pair = (
                    hydrated.shown.catalog_revision,
                    hydrated.shown.projected_catalog_revision,
                );
                *resident = Some(hydrated);
                pair
            }
            Some(state) => {
                let (cat_rev, proj_rev, synced_seeds, needs_full) =
                    state.sync_durable(&shared.store, policy)?;
                job.seed_items.extend(synced_seeds);
                job.force_full |= needs_full;
                (cat_rev, proj_rev)
            }
        };
        let Some(state) = resident.as_mut() else {
            return Err(Error::Corrupt("resident catalog missing after hydrate"));
        };
        let versions_stale = state
            .shown
            .versions
            .as_ref()
            .is_some_and(|v| *v != versions(policy.version));
        let behind = db_proj_rev < target_cat_rev;
        let has_unbound = state
            .library
            .items
            .iter()
            .any(|it| !it.retired && it.audio.is_some() && it.current.is_none());
        if !job.wipe_display
            && !behind
            && !versions_stale
            && !has_unbound
            && state.pending_facts.is_empty()
            && !job.explicit
        {
            return Ok(None);
        }

        let resolved = state.index.resolve_dirty(
            &state.library,
            policy,
            &job.seed_items,
            &job.seed_entities,
            job.force_full || job.wipe_display || versions_stale || !state.pending_facts.is_empty(),
        );
        #[cfg(test)]
        {
            let mut ctrl = shared.ctrl();
            ctrl.test_hooks.last_pass_was_full = Some(resolved.scope.full);
            ctrl.test_hooks.last_pass_items = resolved.scope.items.len();
        }
        let plan = Plan::for_scope(
            resolved.resolution,
            resolved.scope,
            &state.library,
            &state.shown,
            Some(&state.index),
            policy.version,
            (state.pending_facts.clone(), job.wipe_display),
        );
        if plan.is_empty() && !behind && !job.wipe_display {
            if !state.index.is_seeded() {
                state.index.seed_from_full(resolved.commit_state);
            }
            return Ok(None);
        }
        let new_entities = plan.new_entities();
        match shared.store.commit_catalog_projection(
            job.request,
            target_cat_rev,
            new_entities,
            job.cancel.clone(),
            move |projection, allocated| plan.project(projection, allocated),
        ) {
            Ok(commit) => {
                if let (Some(patch), Some(delta)) = (commit.output, commit.delta) {
                    let done = patch.resolved;
                    state.apply_committed(
                        policy,
                        commit.written.revision,
                        commit.projected_catalog_revision,
                        patch,
                        delta,
                        resolved.commit_state,
                    );
                    return Ok(Some((commit.written, done)));
                }
                *resident = None;
                let done: Resolved = serde_json::from_str(&commit.written.result_json)?;
                return Ok(Some((commit.written, done)));
            }
            Err(Error::PlanStale) if tries < 5 => {
                tries += 1;
                let mut ctrl = shared.ctrl();
                #[cfg(test)]
                {
                    ctrl.test_hooks.stale_retries += 1;
                }
                let (items, entities, all) = ctrl.take_dirty();
                job.seed_items.extend(items);
                job.seed_entities.extend(entities);
                job.force_full |= all;
            }
            Err(err) => return Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// In-RAM disc layout and album proposal cache
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct InRamDisc {
    pub(crate) source: i64,
    pub(crate) root: String,
    pub(crate) folder: String,
    pub(crate) disc_id: String,
    pub(crate) offsets: Vec<u64>,
    pub(crate) lead_out: u64,
    pub(crate) found_ways: Vec<(String, i64)>,
    pub(crate) provisional: bool,
    pub(crate) whole_file: bool,
    pub(crate) items: Vec<(u32, i64)>,
}

#[derive(Debug, Clone)]
pub(crate) struct CachedProposal {
    pub(crate) id: Id,
    pub(crate) group_id: Id,
    pub(crate) source: i64,
    pub(crate) root: String,
    pub(crate) folder: String,
    pub(crate) files: Vec<String>,
    pub(crate) proposal: propose::Proposal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EvidenceKey {
    catalog_rev: i64,
    projected_catalog_rev: i64,
    sidecar_rev: i64,
    lookup_id: i64,
    decision_id: i64,
}

fn evidence_key(connection: &Connection) -> Result<(i64, EvidenceKey), Error> {
    Ok(connection.query_row(
        "SELECT m.rev, m.catalog_revision, m.projected_catalog_revision,
                coalesce((SELECT max(rev) FROM sidecar), 0),
                coalesce((SELECT max(id) FROM lookup_response), 0),
                coalesce((SELECT max(id) FROM curation_decision), 0)
         FROM library_meta m WHERE m.id = 1",
        [],
        |r| {
            Ok((
                r.get(0)?,
                EvidenceKey {
                    catalog_rev: r.get(1)?,
                    projected_catalog_rev: r.get(2)?,
                    sidecar_rev: r.get(3)?,
                    lookup_id: r.get(4)?,
                    decision_id: r.get(5)?,
                },
            ))
        },
    )?)
}

#[derive(Debug)]
pub(crate) struct EvidenceCache {
    key: EvidenceKey,
    pub(crate) folders_with_audio: HashSet<(i64, String)>,
    pub(crate) discs: Vec<InRamDisc>,
    pub(crate) proposals: Vec<CachedProposal>,
    pub(crate) reply_meta: HashMap<i64, (i64, u32)>,
    pub(crate) paths: HashMap<i64, (Id, String, String)>,
}

type ReplyMap = HashMap<String, Vec<ReplyRelease>>;
type ReplyMetaMap = HashMap<i64, (i64, u32)>;

fn current_replies(connection: &Connection) -> Result<(ReplyMap, ReplyMetaMap), Error> {
    let mut replies: HashMap<String, Vec<ReplyRelease>> = HashMap::new();
    let mut meta: HashMap<i64, (i64, u32)> = HashMap::new();
    for (reply_id, key, status, body, received_at_ms) in rows(
        connection,
        "SELECT id, request_key, status, body, received_at_ms FROM lookup_response
         WHERE id IN (
           SELECT max(id) FROM lookup_response
           WHERE catalogue = 'musicbrainz' AND request_kind = 'disc'
           GROUP BY request_key
         )",
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, u16>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
            ))
        },
    )? {
        let (parsed, count) = parse_disc_reply(reply_id, &key, status, &body);
        meta.insert(reply_id, (received_at_ms, count));
        replies.entry(key).or_default().extend(parsed);
    }
    Ok((replies, meta))
}

fn build_evidence_cache(handle: &ResolverHandle, key: EvidenceKey) -> Result<EvidenceCache, Error> {
    let (source_names, public_ids, replies, reply_meta, mut cache, discs) =
        handle.shared.store.read_snapshot(move |connection| {
            let source_names: HashMap<i64, String> =
                rows(connection, "SELECT id, name FROM source_instance", |r| {
                    Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                })?
                .into_iter()
                .collect();
            let has_sidecars: bool = connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM sidecar WHERE missing_since_ms IS NULL)",
                [],
                |r| r.get(0),
            )?;

            let mut folders_with_audio = HashSet::new();
            let mut item_paths = HashMap::new();
            let mut public_ids = HashMap::new();
            let mut folders: BTreeMap<i64, BTreeMap<String, Vec<AudioFile>>> = BTreeMap::new();
            for (item, pid, source, path, rev_id, present, duration, rate, channels, lossless) in
                rows(
                    connection,
                    "SELECT si.id, si.public_id, si.source_instance_id, si.provider_key,
                            si.current_revision_id, si.missing_since_ms IS NULL,
                            aa.duration_ms, aa.sample_rate_hz, aa.channel_layout, aa.lossless
                     FROM source_item si
                     LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
                     ORDER BY si.source_instance_id, si.provider_key",
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, [u8; 16]>(1)?,
                            r.get::<_, i64>(2)?,
                            r.get::<_, String>(3)?,
                            r.get::<_, Option<i64>>(4)?,
                            r.get::<_, bool>(5)?,
                            r.get::<_, Option<i64>>(6)?,
                            r.get::<_, Option<i64>>(7)?,
                            r.get::<_, Option<String>>(8)?,
                            r.get::<_, Option<bool>>(9)?,
                        ))
                    },
                )?
            {
                let root = source_names.get(&source).cloned().unwrap_or_default();
                if present {
                    folders_with_audio.insert((source, folder_of(&path).to_owned()));
                }
                public_ids.insert(SourceItemKey::from_raw(item), pid);
                item_paths.insert(item, (Id::from_bytes(pid), root, path.clone()));
                if !has_sidecars {
                    continue;
                }
                let (track, title) = match rev_id {
                    Some(id) => {
                        let mut best_track: Option<(u32, String)> = None;
                        let mut best_title: Option<(u32, String)> = None;
                        for c in claims_for_revision(connection, id)? {
                            if c.identifier || c.source != Source::FileTags {
                                continue;
                            }
                            if c.name == "track_number"
                                && best_track.as_ref().is_none_or(|(o, _)| c.ordinal < *o)
                            {
                                best_track = Some((c.ordinal, c.value));
                            } else if c.name == "title"
                                && best_title.as_ref().is_none_or(|(o, _)| c.ordinal < *o)
                            {
                                best_title = Some((c.ordinal, c.value));
                            }
                        }
                        (
                            best_track.and_then(|(_, v)| v.parse().ok()),
                            best_title.map(|(_, v)| v),
                        )
                    }
                    None => (None, None),
                };
                let sectors = match (duration, rate, channels.as_deref(), lossless) {
                    (Some(d), Some(r), Some("stereo"), Some(l)) => {
                        layout::sectors(unsigned(d), u32::try_from(r).unwrap_or(0), 2, l)
                    }
                    _ => None,
                };
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                folders
                    .entry(source)
                    .or_default()
                    .entry(folder_of(&path).to_owned())
                    .or_default()
                    .push(AudioFile {
                        item: SourceItemKey::from_raw(item),
                        name,
                        track,
                        title,
                        sectors,
                    });
            }

            let cache = EvidenceCache {
                key,
                folders_with_audio,
                discs: Vec::new(),
                proposals: Vec::new(),
                reply_meta: HashMap::new(),
                paths: item_paths,
            };
            if !has_sidecars {
                return Ok((
                    source_names,
                    public_ids,
                    HashMap::new(),
                    HashMap::new(),
                    cache,
                    Vec::new(),
                ));
            }

            let mut sidecars: BTreeMap<i64, BTreeMap<String, Vec<Sidecar>>> = BTreeMap::new();
            for (source, path, rev_id, bytes) in rows(
                connection,
                "SELECT s.source_instance_id, s.rel_path, r.id, r.content
                 FROM sidecar s JOIN sidecar_revision r ON r.id = s.current_revision_id
                 WHERE s.missing_since_ms IS NULL ORDER BY s.source_instance_id, s.rel_path",
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, Vec<u8>>(3)?,
                    ))
                },
            )? {
                let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
                sidecars
                    .entry(source)
                    .or_default()
                    .entry(folder_of(&path).to_owned())
                    .or_default()
                    .push(Sidecar {
                        revision: SidecarRevisionKey::from_raw(rev_id),
                        name,
                        bytes,
                    });
            }

            let mut discs = Vec::new();
            for (source, by_folder) in folders {
                let Some(found_sidecars) = sidecars.get(&source) else {
                    continue;
                };
                let root = source_names.get(&source).cloned().unwrap_or_default();
                let folder_list: Vec<Folder> = by_folder
                    .into_iter()
                    .map(|(path, files)| Folder { path, files })
                    .collect();
                for folder in layout::layouts(&folder_list, found_sidecars) {
                    for found in folder.layouts {
                        let items = match found.whole_file {
                            Some(item) => vec![(0, item.raw())],
                            None => (1u32..)
                                .zip(found.tracks.iter().copied().map(SourceItemKey::raw))
                                .collect(),
                        };
                        discs.push(InRamDisc {
                            source,
                            root: root.clone(),
                            folder: folder.folder.clone(),
                            disc_id: found.disc_id,
                            offsets: found.toc.starts,
                            lead_out: found.toc.lead_out,
                            found_ways: found
                                .found
                                .iter()
                                .map(|(m, r)| (m.as_str().to_owned(), r.raw()))
                                .collect(),
                            provisional: found.provisional,
                            whole_file: found.whole_file.is_some(),
                            items,
                        });
                    }
                }
            }
            discs.sort_by(|a, b| {
                a.root
                    .cmp(&b.root)
                    .then_with(|| a.folder.cmp(&b.folder))
                    .then_with(|| a.disc_id.cmp(&b.disc_id))
                    .then(a.source.cmp(&b.source))
            });
            let (replies, reply_meta) = if discs.is_empty() {
                (HashMap::new(), HashMap::new())
            } else {
                current_replies(connection)?
            };
            Ok((source_names, public_ids, replies, reply_meta, cache, discs))
        })?;
    if discs.is_empty() {
        return Ok(cache);
    }

    let mut ordered_discs: Vec<&InRamDisc> = discs.iter().collect();
    ordered_discs.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then_with(|| a.folder.cmp(&b.folder))
            .then_with(|| a.disc_id.cmp(&b.disc_id))
    });
    let mut found_by_disc: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    for disc in &ordered_discs {
        let ways: Vec<_> = disc
            .found_ways
            .iter()
            .map(|(m, r)| serde_json::json!({ "method": m, "sidecarRevisionId": r }))
            .collect();
        found_by_disc
            .entry(disc.disc_id.as_str())
            .or_default()
            .push(format!(
                "{}/{}: {}",
                disc.source,
                disc.folder,
                serde_json::to_string(&ways)?
            ));
    }
    let found_str: HashMap<&str, String> = found_by_disc
        .into_iter()
        .map(|(id, w)| (id, w.join("\n")))
        .collect();
    let mut layouts_by_folder: BTreeMap<String, Vec<DiscLayout>> = BTreeMap::new();
    for disc in &ordered_discs {
        layouts_by_folder
            .entry(format!("{}/{}", disc.source, disc.folder))
            .or_default()
            .push(DiscLayout {
                disc_id: disc.disc_id.clone(),
                provisional: disc.provisional,
                found: found_str
                    .get(disc.disc_id.as_str())
                    .cloned()
                    .unwrap_or_default(),
                items: disc
                    .items
                    .iter()
                    .map(|&(_, id)| SourceItemKey::from_raw(id))
                    .collect(),
                positions: disc.items.iter().map(|&(p, _)| p).collect(),
            });
    }
    let folder_discs: Vec<FolderDiscs> = layouts_by_folder
        .into_iter()
        .map(|(folder, layouts)| FolderDiscs { folder, layouts })
        .collect();
    let derived = handle.with_resident(|res| {
        Ok(propose(
            &res.library,
            &folder_discs,
            &replies,
            &public_ids,
            &Policy::current(),
        ))
    })?;

    let mut proposals: Vec<CachedProposal> = derived
        .into_iter()
        .map(|mut prop| {
            let (src_str, folder) = prop.folder.split_once('/').unwrap_or((&prop.folder, ""));
            let source: i64 = src_str.parse().unwrap_or_default();
            let root = source_names.get(&source).cloned().unwrap_or_default();
            let group_pid = public_ids.get(&prop.group).copied().unwrap_or_default();
            let group_id = Id::from_bytes(propose::proposal_id("album", Some(&group_pid)));
            prop.items.sort_unstable();
            let mut files: Vec<String> = prop
                .items
                .iter()
                .filter_map(|id| cache.paths.get(&id.raw()).map(|(_, _, p)| p.clone()))
                .collect();
            files.sort();
            CachedProposal {
                id: Id::from_bytes(prop.id),
                group_id,
                source,
                root,
                folder: folder.to_owned(),
                files,
                proposal: prop,
            }
        })
        .collect();
    proposals.sort_by(|a, b| {
        a.group_id
            .as_bytes()
            .cmp(b.group_id.as_bytes())
            .then_with(|| a.root.cmp(&b.root))
            .then_with(|| a.folder.cmp(&b.folder))
    });
    cache.discs = discs;
    cache.proposals = proposals;
    cache.reply_meta = reply_meta;
    Ok(cache)
}

fn wire_change(change: propose::Change) -> ProposalChange {
    match change {
        propose::Change::Moves => ProposalChange::Moves,
        propose::Change::Gains => ProposalChange::Gains,
        propose::Change::Knows => ProposalChange::Knows,
    }
}

fn wire_proposal(cache: &EvidenceCache, cached: &CachedProposal, whole: bool) -> Proposal {
    let prop = &cached.proposal;
    let rests_on = if whole {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for r in &prop.rests_on {
            if !seen.insert((r.disc_id.as_str(), r.reply)) {
                continue;
            }
            let (replied_at_ms, releases) = cache
                .reply_meta
                .get(&r.reply.raw())
                .copied()
                .unwrap_or((0, 0));
            let mut methods: Vec<LayoutMethod> = cache
                .discs
                .iter()
                .filter(|d| d.disc_id == r.disc_id)
                .max_by_key(|d| d.source == cached.source && d.folder == cached.folder)
                .into_iter()
                .flat_map(|d| d.found_ways.iter().filter_map(|(m, _)| method(m)))
                .collect();
            methods.dedup();
            out.push(ProposalEvidence {
                disc_id: r.disc_id.clone(),
                methods,
                releases,
                replied_at_ms: unsigned(replied_at_ms),
            });
        }
        out.sort_by(|a, b| a.disc_id.cmp(&b.disc_id));
        out
    } else {
        Vec::new()
    };
    Proposal {
        proposal_id: cached.id,
        kind: prop.kind.to_owned(),
        group_id: cached.group_id,
        root: cached.root.clone(),
        folder: cached.folder.clone(),
        file_count: u32::try_from(prop.items.len()).unwrap_or(u32::MAX),
        candidates: prop
            .candidates
            .iter()
            .map(|c| ProposalCandidate {
                release_group: c.release_group.clone(),
                release: c.release.clone(),
                country: c.country.clone(),
                media: c.media,
                title: c.title.clone(),
                artist: c.artist.clone(),
                primary_type: c.primary_type.clone(),
                first_year: year(c.first_date.as_deref()),
                releases: c.releases,
                change: wire_change(c.change),
                values: if whole {
                    c.values
                        .iter()
                        .map(|v| {
                            file_value(
                                &cache.paths,
                                v.item.raw(),
                                v.field.to_owned(),
                                v.ordinal,
                                v.value.clone(),
                                None,
                            )
                        })
                        .collect()
                } else {
                    Vec::new()
                },
            })
            .collect(),
        fingerprint: prop.fingerprint.clone(),
        files: if whole {
            cached.files.clone()
        } else {
            Vec::new()
        },
        rests_on,
    }
}

// ---------------------------------------------------------------------------
// `LibraryStore` catalog & corrections read/resolve methods
// ---------------------------------------------------------------------------

impl LibraryStore {
    pub(crate) fn load(&self) -> Result<(Library, Shown), Error> {
        self.read_snapshot(load_in)
    }

    pub(crate) fn needs_resolving(&self) -> Result<bool, Error> {
        self.read_snapshot(|conn| {
            let wm = watermarks(conn)?;
            if wm.projected_catalog_rev < wm.catalog_rev {
                return Ok(true);
            }
            let stored: Text = conn
                .query_row(
                    "SELECT value_json FROM library_setting WHERE key = ?1",
                    [VERSIONS_SETTING],
                    |r| r.get(0),
                )
                .optional()?;
            if stored.is_some_and(|v| v != versions(RESOLVER_VERSION)) {
                return Ok(true);
            }
            Ok(conn.query_row(
                "SELECT EXISTS (
                   SELECT 1 FROM source_item si
                   JOIN source_item_revision sr ON sr.id = si.current_revision_id
                   LEFT JOIN source_item_facts f ON f.revision_id = sr.id
                   WHERE si.item_kind = 'file'
                     AND (f.revision_id IS NULL OR f.extractor_version <> ?1)
                 ) OR EXISTS (
                   SELECT 1 FROM source_item si
                   JOIN source_item_revision sr ON sr.id = si.current_revision_id
                   WHERE sr.audio_asset_id IS NOT NULL AND si.retired_at_ms IS NULL
                     AND si.current_recording_id IS NULL
                 )",
                [EXTRACTOR_VERSION],
                |r| r.get(0),
            )?)
        })
    }

    pub fn resolve(&self, request: WriteRequest) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolve_with(request, None)
    }

    pub(crate) fn resolve_with(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolver()
            .run_explicit(request, cancel, ExplicitMode::Resolve)
    }

    pub fn rebuild_display(&self, request: WriteRequest) -> Result<(Written, Resolved), Error> {
        self.resolver()
            .run_explicit(request, None, ExplicitMode::RebuildDisplay)?
            .ok_or(Error::Unchanged)
    }

    pub fn catch_up_catalog(&self) -> Result<ProjectionWait, Error> {
        let wm = self.read(watermarks)?;
        if wm.projected_catalog_rev >= wm.catalog_rev && !self.needs_resolving()? {
            return Ok(ProjectionWait::of(
                true,
                wm.projected_catalog_rev,
                Resolved::default(),
            ));
        }
        Ok(self.resolver().request_and_wait(
            wm.catalog_rev,
            DirtyHint::All,
            INTERACTIVE_WAIT_TIMEOUT,
        ))
    }

    pub(crate) fn wait_for_projection(
        &self,
        target_catalog_rev: i64,
        hint: DirtyHint,
    ) -> ProjectionWait {
        self.resolver()
            .request_and_wait(target_catalog_rev, hint, INTERACTIVE_WAIT_TIMEOUT)
    }

    pub fn discs(&self, params: &DiscsParams) -> Result<DiscList, Error> {
        let (library_revision, cache) = self.resolver().evidence()?;
        let wanted = |path: &str| params.folder.as_deref().is_none_or(|f| f == path);
        let with_audio: HashSet<&(i64, String)> = cache
            .folders_with_audio
            .iter()
            .filter(|(_, p)| wanted(p))
            .collect();
        let mut laid_out = HashSet::new();
        let mut discs = Vec::new();
        for disc in cache.discs.iter().filter(|d| wanted(&d.folder)) {
            let mut methods: Vec<LayoutMethod> = disc
                .found_ways
                .iter()
                .filter_map(|(m, _)| method(m))
                .collect();
            methods.dedup();
            let tracks = u32::try_from(disc.offsets.len()).unwrap_or(u32::MAX);
            if !disc.provisional && with_audio.contains(&(disc.source, disc.folder.clone())) {
                laid_out.insert((disc.source, disc.folder.clone()));
            }
            let files = if params.folder.is_some() {
                disc.items
                    .iter()
                    .filter_map(|&(position, id)| {
                        let (_, _, path) = cache.paths.get(&id)?;
                        Some(DiscFile {
                            position,
                            path: path.clone(),
                        })
                    })
                    .collect()
            } else {
                Vec::new()
            };
            let placed = u32::try_from(disc.items.len()).unwrap_or(u32::MAX);
            discs.push(Disc {
                root: disc.root.clone(),
                folder: disc.folder.clone(),
                disc_id: disc.disc_id.clone(),
                tracks,
                sectors: disc.lead_out,
                methods,
                provisional: disc.provisional,
                whole_file: disc.whole_file,
                matched: disc.whole_file || (placed > 0 && placed == tracks),
                files,
            });
        }
        Ok(DiscList {
            library_revision,
            folders: with_audio.len() as u64,
            with_layout: laid_out.len() as u64,
            discs,
        })
    }

    pub fn corrections_summary(&self) -> Result<CorrectionsSummary, Error> {
        let lookups = self.lookups_enabled()?;
        let (library_revision, cache) = self.resolver().evidence()?;
        let groups: HashSet<Id> = cache.proposals.iter().map(|p| p.group_id).collect();
        let (mut moves, mut gains, mut knows) = (0u64, 0u64, 0u64);
        for cached in &cache.proposals {
            if let Some(first) = cached.proposal.candidates.first() {
                match first.change {
                    propose::Change::Moves => moves += 1,
                    propose::Change::Gains => gains += 1,
                    propose::Change::Knows => knows += 1,
                }
            }
        }
        Ok(CorrectionsSummary {
            library_revision,
            lookups,
            open: cache.proposals.len() as u64,
            groups: groups.len() as u64,
            moves,
            gains,
            knows,
        })
    }

    pub fn proposals(&self) -> Result<ProposalList, Error> {
        let (library_revision, cache) = self.resolver().evidence()?;
        Ok(ProposalList {
            library_revision,
            proposals: cache
                .proposals
                .iter()
                .map(|p| wire_proposal(&cache, p, false))
                .collect(),
        })
    }

    pub fn proposal(&self, id: Id) -> Result<(u64, Proposal), Error> {
        let (library_revision, cache) = self.resolver().evidence()?;
        let found = cache
            .proposals
            .iter()
            .find(|p| p.id == id)
            .ok_or(Error::NotFound("no such proposal"))?;
        Ok((library_revision, wire_proposal(&cache, found, true)))
    }

    pub fn preview(&self, choices: &[Choice]) -> Result<PreviewShown, Error> {
        let (library_revision, cache) = self.resolver().evidence()?;
        let mut each = Vec::new();
        let mut joining = Vec::new();
        let mut seen = HashSet::new();
        for choice in choices {
            if !seen.insert(choice.proposal_id) {
                return Err(Error::Invalid(
                    "a proposal is chosen once, with one candidate",
                ));
            }
            let cached = cache
                .proposals
                .iter()
                .find(|p| p.id == choice.proposal_id)
                .ok_or(Error::NotFound("no such proposal"))?;
            let cand = cached
                .proposal
                .candidates
                .iter()
                .find(|c| {
                    choice
                        .release_group
                        .as_deref()
                        .is_none_or(|rg| c.release_group == rg)
                        && choice
                            .release
                            .as_deref()
                            .is_none_or(|rel| c.release.as_deref() == Some(rel))
                })
                .ok_or(Error::NotFound("no such candidate"))?;
            joining.push((
                cached.proposal.items.clone(),
                cand.onto.clone(),
                cand.release_group.clone(),
            ));
            each.push(cand.values.clone());
        }
        if disagree(&each) {
            return Err(Error::Invalid("the choices disagree about a file"));
        }
        let mut chosen: Vec<Value> = each.into_iter().flatten().collect();
        chosen.sort();
        chosen.dedup();
        let touched_set: BTreeSet<SourceItemKey> = chosen.iter().map(|v| v.item).collect();
        let seeds: Vec<SourceItemKey> = joining
            .iter()
            .flat_map(|(items, onto, _)| items.iter().chain(onto).copied())
            .chain(touched_set.iter().copied())
            .collect();
        let extra_groups: Vec<&str> = joining.iter().map(|(_, _, g)| g.as_str()).collect();
        let policy = Policy::current();
        let (shown, values) = self.resolver().with_resident(|res| {
            let seed_set: HashSet<SourceItemKey> = seeds.iter().copied().collect();
            let mut probe = Library {
                items: res
                    .library
                    .items
                    .iter()
                    .filter(|it| seed_set.contains(&it.id))
                    .cloned()
                    .collect(),
                ..Library::default()
            };
            values::apply(&mut probe, &chosen);
            let slice = res.index.slice_for_simulation(
                &res.library,
                &policy,
                &seeds,
                &probe.items,
                &extra_groups,
            );
            let before = slice.resolve(&slice.library, &policy);
            let mut after_lib = slice.library.clone();
            values::apply(&mut after_lib, &chosen);
            let joins: Vec<_> = joining
                .iter()
                .map(|(items, onto, group)| values::join_of(&after_lib, items, onto, group))
                .collect();
            after_lib.answer_joins.extend(joins);
            let after = slice.resolve(&after_lib, &policy);
            let shown = values::preview_resolutions(&before, &after, &touched_set);
            let facts: HashMap<SourceItemKey, &Facts> = slice
                .library
                .items
                .iter()
                .map(|it| (it.id, &it.facts))
                .collect();
            let values = chosen
                .iter()
                .map(|v| {
                    let now = facts
                        .get(&v.item)
                        .and_then(|f| now_of(f, v.field, v.ordinal));
                    file_value(
                        &cache.paths,
                        v.item.raw(),
                        v.field.to_owned(),
                        v.ordinal,
                        v.value.clone(),
                        now,
                    )
                })
                .collect();
            Ok((shown, values))
        })?;
        Ok(PreviewShown {
            library_revision,
            now: shown.now.into_iter().map(album_shape).collect(),
            after: shown.after.into_iter().map(album_shape).collect(),
            songs_joined: shown.songs_joined,
            songs_parted: shown.songs_parted,
            undoes: Vec::new(),
            values,
        })
    }

    pub fn preview_undo(&self, answers: &[Id]) -> Result<PreviewShown, Error> {
        let answers = answers.to_vec();
        let (library_revision, all, said, mut touched, undoes, paths) =
            self.read_snapshot(move |connection| {
                let library_revision = revision(connection)?;
                let asked = crate::curation_store::asked_to_undo(connection, &answers)?;
                let all = crate::curation_store::with_dependents(connection, &asked)?;
                let (said, touched, undoes) =
                    crate::curation_store::undo_preview_items(connection, &all)?;
                let paths = paths_of(connection, said.iter().map(|(id, _, _)| *id))?;
                Ok((library_revision, all, said, touched, undoes, paths))
            })?;
        let undone: HashSet<i64> = all.into_iter().collect();
        let policy = Policy::current();
        let item_pos = |res: &Resolution| -> HashMap<SourceItemKey, _> {
            let app_rel: HashMap<_, _> = res.appearances.iter().map(|a| (a.r, a.release)).collect();
            res.items
                .iter()
                .map(|it| {
                    let rel = it
                        .appearance
                        .and_then(|a| app_rel.get(&a).copied())
                        .flatten();
                    let rel_r = rel.and_then(|i| res.releases.get(i)).map(|r| r.r);
                    let grp_r = rel
                        .and_then(|i| res.releases.get(i))
                        .and_then(|r| res.groups.get(r.group))
                        .map(|g| g.r);
                    (it.item, (it.recording, it.appearance, rel_r, grp_r))
                })
                .collect()
        };
        let (shown, facts_now, facts_after) = self.resolver().with_resident(|res| {
            let seeds: Vec<SourceItemKey> = touched
                .iter()
                .copied()
                .map(SourceItemKey::from_raw)
                .collect();
            let seed_set: HashSet<SourceItemKey> = seeds.iter().copied().collect();
            let mut probe = Library {
                items: res
                    .library
                    .items
                    .iter()
                    .filter(|it| seed_set.contains(&it.id))
                    .cloned()
                    .collect(),
                ..Library::default()
            };
            reset_answers_for_undo(&mut probe, &res.base_facts, &res.raw_curation, &undone)?;
            let slice =
                res.index
                    .slice_for_simulation(&res.library, &policy, &seeds, &probe.items, &[]);
            let before = slice.resolve(&slice.library, &policy);
            let mut after_lib = slice.library.clone();
            reset_answers_for_undo(&mut after_lib, &res.base_facts, &res.raw_curation, &undone)?;
            let after = slice.resolve(&after_lib, &policy);
            let now_pos = item_pos(&before);
            for (id, pos) in item_pos(&after) {
                if now_pos.get(&id) != Some(&pos) {
                    touched.insert(id.raw());
                }
            }
            let touched_keys: BTreeSet<_> = touched
                .iter()
                .copied()
                .map(SourceItemKey::from_raw)
                .collect();
            let shown = values::preview_resolutions(&before, &after, &touched_keys);
            let facts_of = |lib: &Library| -> HashMap<i64, Facts> {
                lib.items
                    .iter()
                    .filter(|it| touched.contains(&it.id.raw()))
                    .map(|it| (it.id.raw(), it.facts.clone()))
                    .collect()
            };
            Ok((shown, facts_of(&slice.library), facts_of(&after_lib)))
        })?;
        let mut by_field: BTreeMap<(i64, String), u32> = BTreeMap::new();
        for (item, field, ordinal) in said {
            by_field
                .entry((item, field))
                .and_modify(|c| *c = (*c).max(ordinal + 1))
                .or_insert(ordinal + 1);
        }
        let values = by_field
            .into_iter()
            .flat_map(|((item, field), ordinals)| {
                let read = |f: &HashMap<i64, Facts>, ord| {
                    f.get(&item).and_then(|x| now_of(x, &field, ord))
                };
                let cnt =
                    |f: &HashMap<i64, Facts>| f.get(&item).map_or(0, |x| values_of(x, &field));
                let n = ordinals.max(cnt(&facts_now)).max(cnt(&facts_after));
                (0..n)
                    .map(|ord| {
                        file_value(
                            &paths,
                            item,
                            field.clone(),
                            ord,
                            read(&facts_after, ord),
                            read(&facts_now, ord),
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect();
        Ok(PreviewShown {
            library_revision,
            now: shown.now.into_iter().map(album_shape).collect(),
            after: shown.after.into_iter().map(album_shape).collect(),
            songs_joined: shown.songs_joined,
            songs_parted: shown.songs_parted,
            undoes,
            values,
        })
    }

    #[cfg(test)]
    pub(crate) fn plan(&self) -> Result<Option<Plan>, Error> {
        self.plan_by(&Policy::current())
    }

    #[cfg(test)]
    pub(crate) fn plan_by(&self, policy: &Policy) -> Result<Option<Plan>, Error> {
        let (library, shown) = self.load()?;
        let plan = Plan::new(
            ritornel_domain::resolve(&library, policy),
            &library,
            &shown,
            policy.version,
        );
        Ok((!plan.is_empty()).then_some(plan))
    }

    #[cfg(test)]
    pub(crate) fn apply_plan(
        &self,
        request: WriteRequest,
        plan: Plan,
    ) -> Result<(Written, Resolved), Error> {
        let expected = plan.catalog_revision;
        let new_entities = plan.new_entities();
        let commit = self.commit_catalog_projection(
            request,
            expected,
            new_entities,
            None,
            move |projection, allocated| plan.project(projection, allocated),
        )?;
        let done: Resolved = serde_json::from_str(&commit.written.result_json)?;
        Ok((commit.written, done))
    }

    #[cfg(test)]
    pub fn fail_next_catalog_projections(&self, count: usize) {
        self.resolver().fail_next_projections(count);
    }

    #[cfg(test)]
    pub fn install_catalog_pause_gate(&self) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
        self.resolver().install_pause_gate()
    }

    #[cfg(test)]
    pub fn last_catalog_pass_stats(&self) -> (Option<bool>, usize, usize) {
        self.resolver().last_pass_stats()
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::DryRunParams;
    use ritornel_domain::library::Kind;

    use crate::scan_tests::Rig;
    use crate::{Error, Id, JobState, ScanSettings, WriteRequest};

    fn req(method: &'static str) -> WriteRequest {
        WriteRequest {
            method,
            command: None,
            client: None,
        }
    }

    fn two_album_rig() -> (Rig, Id, Id) {
        let mut rig = Rig::new();
        rig.put("AlbumA/01.flac", "a.flac");
        rig.put("AlbumB/01.flac", "b.no-artist.flac");
        rig.scan();
        let ids: Vec<(String, Id)> = rig
            .library
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT coalesce(display_title, ''), public_id
                     FROM release ORDER BY id ASC",
                )?;
                Ok(stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, String>(0)?, Id::from_bytes(r.get(1)?)))
                    })?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        assert_eq!(ids.len(), 2);
        (rig, ids[0].1, ids[1].1)
    }

    #[test]
    fn dirty_cluster_metadata_edit_projects_incrementally_and_matches_full_resolve() {
        let (rig, rel_a, _) = two_album_rig();
        let edit = rig
            .library
            .set_metadata_edit(
                req("edit.set"),
                Kind::Release,
                rel_a,
                "album",
                "Edited Album A",
            )
            .unwrap();
        assert!(edit.projected);
        let wm = rig.library.read(super::watermarks).unwrap();
        assert_eq!(wm.projected_catalog_rev, wm.catalog_rev);
        assert_eq!(edit.projected_catalog_revision, wm.catalog_rev);
        let (was_full, items_resolved, _) = rig.library.last_catalog_pass_stats();
        assert_eq!(
            was_full,
            Some(false),
            "expected dirty-cluster incremental pass"
        );
        assert_eq!(
            items_resolved, 1,
            "expected only Album A's single item resolved"
        );
        assert_eq!(
            rig.one("SELECT display_title FROM release ORDER BY id ASC LIMIT 1"),
            "Edited Album A"
        );
        let run = rig.library.dry_run(&DryRunParams::default()).unwrap();
        assert!(
            !run.would_write,
            "incremental projection diverged from full resolve"
        );
    }

    #[test]
    fn failed_projection_returns_projected_false_and_catch_up_completes_it() {
        let (rig, rel_a, _) = two_album_rig();
        let wm_before = rig.library.read(super::watermarks).unwrap();
        rig.library.fail_next_catalog_projections(1);
        let edit = rig
            .library
            .set_metadata_edit(
                req("edit.set"),
                Kind::Release,
                rel_a,
                "album",
                "Deferred Album A",
            )
            .unwrap();
        assert!(!edit.projected);
        let wm_after = rig.library.read(super::watermarks).unwrap();
        assert!(wm_after.catalog_rev > wm_before.catalog_rev);
        assert!(wm_after.projected_catalog_rev < wm_after.catalog_rev);

        let caught = rig.library.catch_up_catalog().unwrap();
        assert!(caught.projected);
        let wm_caught = rig.library.read(super::watermarks).unwrap();
        assert_eq!(wm_caught.projected_catalog_rev, wm_caught.catalog_rev);
        assert_eq!(
            rig.one("SELECT display_title FROM release ORDER BY id ASC LIMIT 1"),
            "Deferred Album A"
        );
    }

    #[test]
    fn shutdown_mid_wait_returns_projected_false_with_durable_decision_intact() {
        let (rig, rel_a, _) = two_album_rig();
        let (entered, release) = rig.library.install_catalog_pause_gate();
        let outcome = std::thread::scope(|s| {
            let worker = s.spawn(|| {
                rig.library.set_metadata_edit(
                    req("edit.set"),
                    Kind::Release,
                    rel_a,
                    "album",
                    "Paused Album A",
                )
            });
            entered.recv().expect("resolver entered pause gate");
            let stopper = s.spawn(|| rig.library.resolver().shutdown());
            let out = worker.join().unwrap().unwrap();
            let _ = release.send(());
            stopper.join().unwrap();
            out
        });
        assert!(!outcome.projected);
        let wm = rig.library.read(super::watermarks).unwrap();
        assert!(wm.catalog_rev > wm.projected_catalog_rev);
    }

    #[test]
    fn listen_only_write_does_not_stale_plan_while_catalog_write_does() {
        let mut rig = Rig::new();
        rig.put("AlbumA/01.flac", "a.flac");
        let source = rig.main.clone();
        let cut = rig.try_scan(
            &source,
            ScanSettings {
                fail_after_step: Some(1),
                ..ScanSettings::default()
            },
        );
        assert!(matches!(cut, Err(Error::FailPoint)));
        let plan = rig.library.plan().unwrap().unwrap();

        // Advance `rev` without advancing `catalog_revision` (like a listen write).
        rig.library
            .write(req("test.listenOnly"), |write| {
                write.changes_nothing_shown();
                Ok(String::new())
            })
            .unwrap();
        let wm_after_listen = rig.library.read(super::watermarks).unwrap();
        assert!(wm_after_listen.rev > wm_after_listen.catalog_rev);
        assert!(rig.library.apply_plan(req("test.apply"), plan).is_ok());

        let job = rig.server.jobs(1).unwrap().remove(0);
        rig.server
            .finish_job(job.id, JobState::Cancelled, None)
            .unwrap();

        // Now bump `catalog_revision` after computing a plan -> `PlanStale`.
        rig.put("AlbumB/01.flac", "b.compilation.flac");
        let cut = rig.try_scan(
            &source,
            ScanSettings {
                fail_after_step: Some(1),
                ..ScanSettings::default()
            },
        );
        assert!(matches!(cut, Err(Error::FailPoint)));
        let plan = rig.library.plan().unwrap().unwrap();
        rig.library
            .write(req("test.catalogBump"), |write| {
                write.advance_catalog_revision();
                write.changes_nothing_shown();
                Ok(String::new())
            })
            .unwrap();
        let stale = rig.library.apply_plan(req("test.applyStale"), plan);
        assert!(matches!(stale, Err(Error::PlanStale)), "{stale:?}");
    }

    #[test]
    fn listen_only_write_preserves_evidence_cache_and_bumps_revision() {
        let (rig, rel_a, _) = two_album_rig();
        let (rev_before, cache_before) = rig.library.resolver().evidence().unwrap();
        rig.library
            .write(req("test.listenOnly"), |write| {
                write.changes_nothing_shown();
                Ok(String::new())
            })
            .unwrap();
        let (rev_after, cache_after) = rig.library.resolver().evidence().unwrap();
        assert!(rev_after > rev_before);
        assert!(
            std::sync::Arc::ptr_eq(&cache_before, &cache_after),
            "listen-only write must not invalidate evidence cache"
        );
        rig.library
            .set_metadata_edit(req("edit.set"), Kind::Release, rel_a, "album", "Edited")
            .unwrap();
        let (rev_edit, cache_edit) = rig.library.resolver().evidence().unwrap();
        assert!(rev_edit > rev_after);
        assert!(
            !std::sync::Arc::ptr_eq(&cache_after, &cache_edit),
            "catalog edit must refresh evidence cache"
        );
    }

    fn projected_catalog_dump(store: &crate::LibraryStore) -> Vec<(String, Vec<String>)> {
        let queries: &[(&str, &str)] = &[
            (
                "artist",
                "SELECT id, coalesce(display_name,''), coalesce(display_sort_name,''),
                        coalesce(match_name,'')
                 FROM artist ORDER BY id",
            ),
            (
                "artist_key",
                "SELECT key_kind, key_value, artist_id, coalesce(normalizer_version, -1)
                 FROM artist_key ORDER BY key_kind, key_value, artist_id",
            ),
            (
                "recording",
                "SELECT id, coalesce(display_title,''), coalesce(display_artist_credit_id, -1)
                 FROM recording ORDER BY id",
            ),
            (
                "release_group",
                "SELECT id, coalesce(display_primary_type,''), display_secondary_types_json,
                        coalesce(display_first_date,''), coalesce(display_first_year, -1),
                        coalesce(display_release_id, -1), coalesce(presentation,'')
                 FROM release_group ORDER BY id",
            ),
            (
                "release",
                "SELECT id, release_group_id, coalesce(display_title,''),
                        coalesce(display_artist_credit_id, -1), coalesce(display_date,''),
                        coalesce(display_year, -1), coalesce(display_picture_id, -1)
                 FROM release ORDER BY id",
            ),
            (
                "track_appearance",
                "SELECT id, recording_id, coalesce(release_id, -1), coalesce(display_title,''),
                        coalesce(display_artist_credit_id, -1), coalesce(display_disc_number, -1),
                        coalesce(display_track_number, -1), coalesce(display_duration_ms, -1),
                        coalesce(display_added_at_ms, -1)
                 FROM track_appearance ORDER BY id",
            ),
            (
                "assignment",
                "SELECT a.source_item_id, a.recording_id, coalesce(a.appearance_id, -1),
                        d.method, d.needs_review
                 FROM assignment a JOIN identity_decision d ON d.id = a.decision_id
                 WHERE a.superseded_at_ms IS NULL
                 ORDER BY a.source_item_id",
            ),
            (
                "entity_successor",
                "SELECT entity_id, successor_id FROM entity_successor ORDER BY entity_id",
            ),
            (
                "search_text",
                "SELECT rowid, coalesce(title,''), coalesce(artist,''), coalesce(album,'')
                 FROM search_text ORDER BY rowid",
            ),
        ];
        store
            .read(|conn| {
                let mut out = Vec::with_capacity(queries.len());
                for &(name, sql) in queries {
                    let mut stmt = conn.prepare(sql)?;
                    let cols = stmt.column_count();
                    let rows = stmt
                        .query_map([], |r| {
                            let mut parts = Vec::with_capacity(cols);
                            for c in 0..cols {
                                let v = match r.get_ref(c)? {
                                    rusqlite::types::ValueRef::Null => String::new(),
                                    rusqlite::types::ValueRef::Integer(i) => i.to_string(),
                                    rusqlite::types::ValueRef::Real(f) => f.to_string(),
                                    rusqlite::types::ValueRef::Text(t) => {
                                        String::from_utf8_lossy(t).into_owned()
                                    }
                                    rusqlite::types::ValueRef::Blob(b) => format!("{b:?}"),
                                };
                                parts.push(v);
                            }
                            Ok(parts.join("|"))
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    out.push((name.to_owned(), rows));
                }
                Ok(out)
            })
            .unwrap()
    }

    fn seed_disc_replies_for_invented(store: &crate::LibraryStore, pairs: usize) {
        use std::collections::BTreeMap;

        use ritornel_contract::DiscsParams;

        type FolderKey = (i64, String);
        type SnappedTrack = (i64, u32, u64);
        type FolderRow = (i64, String, Vec<SnappedTrack>);
        type FolderAccum = (bool, Vec<(i64, u64)>);

        // Attach synthetic EAC rip logs to lossless 44.1 kHz single-disc folders
        // (snapping their audio_asset durations to exact 40 ms = 3-sector CD frames)
        // so `discs()` lays them out cleanly and `keep_replies()` generates real
        // album/edition proposals.
        let folder_tracks: Vec<FolderRow> = store
            .read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT si.source_instance_id, si.provider_key, aa.id,
                            aa.lossless, aa.sample_rate_hz, aa.channel_layout, aa.duration_ms
                     FROM source_item si
                     JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
                     ORDER BY si.source_instance_id, si.provider_key",
                )?;
                let mut by_folder: BTreeMap<FolderKey, FolderAccum> = BTreeMap::new();
                for row in stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, Option<i64>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                    ))
                })? {
                    let (src, path, asset_id, lossless, rate, ch, dur_ms) = row?;
                    let folder = super::folder_of(&path).to_owned();
                    if folder.is_empty() {
                        continue;
                    }
                    let entry = by_folder.entry((src, folder)).or_insert((true, Vec::new()));
                    let ok = lossless
                        && rate == Some(44_100)
                        && ch.as_deref() == Some("stereo")
                        && dur_ms.is_some_and(|d| d >= 4_000);
                    if !ok {
                        entry.0 = false;
                        continue;
                    }
                    let snapped_ms = (dur_ms.unwrap() / 40) * 40;
                    entry.1.push((asset_id, snapped_ms as u64));
                }
                Ok(by_folder
                    .into_iter()
                    .filter(|(_, (ok, tracks))| *ok && (3..=16).contains(&tracks.len()))
                    .take(pairs * 2)
                    .map(|((src, folder), (_, tracks))| {
                        let rows = tracks
                            .into_iter()
                            .enumerate()
                            .map(|(i, (aid, ms))| (aid, (i + 1) as u32, ms))
                            .collect();
                        (src, folder, rows)
                    })
                    .collect())
            })
            .unwrap();
        assert!(
            folder_tracks.len() >= 4,
            "expected lossless 44.1 kHz folders in invented library"
        );
        store
            .write(req("test.seedSidecars"), move |write| {
                let conn = write.connection();
                let rev = write.rev();
                for (src, folder, tracks) in folder_tracks {
                    let mut text = String::from(
                        "Exact Audio Copy V1.6\n\n     Track |   Start  |  Length  \
                         | Start sector | End sector\n",
                    );
                    let mut start = 0u64;
                    for (asset_id, n, ms) in tracks {
                        conn.execute(
                            "UPDATE audio_asset SET duration_ms = ?1 WHERE id = ?2",
                            rusqlite::params![ms as i64, asset_id],
                        )?;
                        let len = ritornel_domain::layout::sectors(ms, 44_100, 2, true).unwrap();
                        text.push_str(&format!(
                            "        {n}  |  0:00.00 |  0:01.00 |    {start}    |   {}   \n",
                            start + len - 1
                        ));
                        start += len;
                    }
                    let bytes = text.as_bytes();
                    let hash = blake3::hash(bytes);
                    let rel_path = format!("{folder}/rip.log");
                    conn.execute(
                        "INSERT INTO sidecar
                           (source_instance_id, rel_path, size_bytes, mtime_ms,
                            first_seen_at_ms, rev)
                         VALUES (?1, ?2, ?3, 1000, 1000, ?4)",
                        rusqlite::params![src, rel_path, bytes.len() as i64, rev],
                    )?;
                    let sidecar_id = conn.last_insert_rowid();
                    conn.execute(
                        "INSERT INTO sidecar_revision
                           (sidecar_id, content_hash, content, observed_at_ms, rev)
                         VALUES (?1, ?2, ?3, 1000, ?4)",
                        rusqlite::params![sidecar_id, hash.as_bytes().as_slice(), bytes, rev],
                    )?;
                    let srev_id = conn.last_insert_rowid();
                    conn.execute(
                        "UPDATE sidecar SET current_revision_id = ?1 WHERE id = ?2",
                        rusqlite::params![srev_id, sidecar_id],
                    )?;
                }
                write.advance_catalog_revision();
                write.changes_nothing_shown();
                Ok(String::new())
            })
            .unwrap();
        let _ = store.catch_up_catalog().unwrap();

        let discs = store.discs(&DiscsParams::default()).unwrap().discs;
        let single_discs: Vec<_> = discs
            .into_iter()
            .filter(|d| d.matched && !d.provisional && d.tracks >= 2 && !d.folder.is_empty())
            .collect();
        let mut replies = Vec::new();
        for (pair_idx, chunk) in single_discs
            .as_chunks::<2>()
            .0
            .iter()
            .take(pairs)
            .enumerate()
        {
            let rg_id = format!("00000000-0000-4000-8000-{:012x}", 0x1000 + pair_idx);
            let rel_id = format!("00000000-0000-4000-8000-{:012x}", 0x2000 + pair_idx);
            let art_id = format!("00000000-0000-4000-8000-{:012x}", 0x3000 + pair_idx);
            let media_json = |pos: usize, disc: &ritornel_contract::Disc| {
                let tracks: Vec<_> = (1..=disc.tracks)
                    .map(|n| {
                        serde_json::json!({
                            "position": n,
                            "number": n.to_string(),
                            "title": format!("Paired Track {n}"),
                            "length": 180_000,
                            "recording": {
                                "id": format!(
                                    "00000000-0000-4000-8000-{:012x}",
                                    0x4000 + pair_idx * 100 + pos * 40 + n as usize
                                ),
                                "title": format!("Paired Track {n}"),
                                "length": 180_000
                            }
                        })
                    })
                    .collect();
                serde_json::json!({
                    "position": pos,
                    "format": "CD",
                    "track-count": disc.tracks,
                    "discs": [{
                        "id": disc.disc_id,
                        "sectors": 1000,
                        "offsets": [150]
                    }],
                    "tracks": tracks
                })
            };
            let media = vec![media_json(1, &chunk[0]), media_json(2, &chunk[1])];
            let title = format!("Paired Deluxe {pair_idx}");
            let artist = format!("Paired Artist {pair_idx}");
            for disc in chunk {
                let body = serde_json::json!({
                    "id": disc.disc_id,
                    "sectors": 1000,
                    "offset-count": disc.tracks,
                    "offsets": [150],
                    "releases": [{
                        "id": rel_id,
                        "title": title,
                        "status": "Official",
                        "date": "2018-05-01",
                        "country": "XE",
                        "artist-credit": [{
                            "name": artist,
                            "joinphrase": "",
                            "artist": {
                                "id": art_id,
                                "name": artist,
                                "sort-name": artist
                            }
                        }],
                        "release-group": {
                            "id": rg_id,
                            "title": title,
                            "primary-type": "Album",
                            "secondary-types": [],
                            "first-release-date": "2018-05-01",
                            "artist-credit": [{
                                "name": artist,
                                "joinphrase": "",
                                "artist": {
                                    "id": art_id,
                                    "name": artist,
                                    "sort-name": artist
                                }
                            }]
                        },
                        "media": media
                    }]
                });
                replies.push(crate::KeptReply {
                    key: disc.disc_id.clone(),
                    status: 200,
                    body: body.to_string(),
                });
            }
        }
        assert!(!replies.is_empty(), "expected invented discs for proposals");
        store
            .keep_replies(
                req("lookup.keep"),
                crate::Asked {
                    catalogue: "musicbrainz",
                    kind: "disc",
                    includes: "artist-credits+release-groups+recordings",
                },
                replies,
                vec![],
                |_, _| String::new(),
            )
            .unwrap();
    }

    #[test]
    fn invented_library_dirty_cluster_parity_across_varied_edits() {
        use std::sync::Arc;

        use ritornel_contract::{Choice, Confirmation, DeclineParams};
        use ritornel_domain::resolve::Policy;

        let scratch = crate::testing::Scratch::new();
        let clock: Arc<dyn crate::Clock> = Arc::new(crate::SystemClock);
        let entropy: Arc<dyn crate::Entropy> = Arc::new(crate::OsEntropy);
        let servers = crate::ServerStore::open(
            &scratch.path().join("server.db"),
            Arc::clone(&clock),
            Arc::clone(&entropy),
        )
        .unwrap();
        let (identity, _) = servers.ensure_identity("parity-hub").unwrap();
        let (store, _) = crate::LibraryStore::create(
            &scratch.path().join("library.db"),
            &identity,
            req("library.create"),
            |_| String::new(),
            Arc::clone(&clock),
            Arc::clone(&entropy),
        )
        .unwrap();
        let invented = crate::invent::seed(
            &store,
            &servers,
            &crate::invent::Plan {
                albums: 160,
                seed: 11,
                root: scratch.path().join("root"),
                now_ms: clock.now_ms(),
                cover_sides: (8, 8),
            },
            |_, _| {},
        )
        .unwrap();
        assert!(invented.tracks > 1_500);
        store.resolve(req("parity.hydrate")).unwrap();

        // Collect live entity IDs and locate releases in the largest Graph B component.
        let load_ids = |sql: &str| -> Vec<(i64, Id)> {
            store
                .read(|c| {
                    let mut s = c.prepare(sql)?;
                    Ok(
                        s.query_map([], |r| Ok((r.get(0)?, Id::from_bytes(r.get(1)?))))?
                            .collect::<Result<_, _>>()?,
                    )
                })
                .unwrap()
        };
        let releases: Vec<(i64, Id, i64)> = store
            .read(|c| {
                let mut s = c.prepare(
                    "SELECT rel.id, rel.public_id, min(a.source_item_id) FROM release rel
                     JOIN track_appearance ta ON ta.release_id = rel.id
                     JOIN assignment a ON a.appearance_id = ta.id AND a.superseded_at_ms IS NULL
                     LEFT JOIN entity_successor s ON s.entity_id = rel.id
                     WHERE s.entity_id IS NULL
                     GROUP BY rel.id, rel.public_id
                     ORDER BY rel.id",
                )?;
                Ok(s.query_map([], |r| {
                    Ok((r.get(0)?, Id::from_bytes(r.get(1)?), r.get(2)?))
                })?
                .collect::<Result<_, _>>()?)
            })
            .unwrap();
        let groups = load_ids(
            "SELECT DISTINCT rg.id, rg.public_id FROM release_group rg
             JOIN release rel ON rel.release_group_id = rg.id
             LEFT JOIN entity_successor s ON s.entity_id = rg.id
             WHERE s.entity_id IS NULL ORDER BY rg.id LIMIT 60",
        );
        let recordings = load_ids(
            "SELECT DISTINCT r.id, r.public_id FROM recording r
             JOIN assignment a ON a.recording_id = r.id AND a.superseded_at_ms IS NULL
             LEFT JOIN entity_successor s ON s.entity_id = r.id
             WHERE s.entity_id IS NULL ORDER BY r.id LIMIT 50",
        );
        let appearances = load_ids(
            "SELECT DISTINCT ta.id, ta.public_id FROM track_appearance ta
             JOIN assignment a ON a.appearance_id = ta.id AND a.superseded_at_ms IS NULL
             LEFT JOIN entity_successor s ON s.entity_id = ta.id
             WHERE s.entity_id IS NULL ORDER BY ta.id LIMIT 40",
        );
        let artists = load_ids(
            "SELECT id, public_id FROM artist
             WHERE id NOT IN (SELECT entity_id FROM entity_successor)
             ORDER BY id LIMIT 30",
        );

        let policy = Policy::current();
        let mut by_size: Vec<(usize, Id)> = store
            .resolver()
            .with_resident(|res| {
                Ok(releases
                    .iter()
                    .map(|&(_, pid, item_raw)| {
                        let slice = res.index.slice_for_simulation(
                            &res.library,
                            &policy,
                            &[ritornel_domain::key::SourceItemKey::from_raw(item_raw)],
                            &[],
                            &[],
                        );
                        (slice.scope.items.len(), pid)
                    })
                    .collect())
            })
            .unwrap();
        by_size.sort_by_key(|a| std::cmp::Reverse(a.0));
        let largest_comp_size = by_size[0].0;
        assert!(largest_comp_size > 20, "expected a multi-album component");
        let large_releases: Vec<Id> = by_size.iter().take(10).map(|(_, id)| *id).collect();
        let small_releases: Vec<Id> = by_size.iter().rev().take(120).map(|(_, id)| *id).collect();

        seed_disc_replies_for_invented(&store, 24);

        let mut total_edits = 0usize;
        let mut incremental_edits = 0usize;
        let mut max_dirty_items = 0usize;
        let mut record_pass = |store: &crate::LibraryStore| {
            let (was_full, items, _) = store.last_catalog_pass_stats();
            total_edits += 1;
            if was_full == Some(false) {
                incremental_edits += 1;
            }
            max_dirty_items = max_dirty_items.max(items);
        };

        // 1. Metadata edits across releases (including largest component + album-title moves).
        let mut active_edits: Vec<(Kind, Id, &'static str)> = Vec::new();
        for (i, &rel) in large_releases.iter().enumerate() {
            let out = store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::Release,
                    rel,
                    "album",
                    &format!("Large Component Album {i}"),
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::Release, rel, "album"));
        }
        for (i, &rel) in small_releases.iter().take(60).enumerate() {
            let title = if i % 6 == 0 {
                // Deliberate title collision across releases to test regrouping/album moves.
                format!("Shared Move Title {}", i / 12)
            } else {
                format!("Edited Release {i}")
            };
            let out = store
                .set_metadata_edit(req("edit.set"), Kind::Release, rel, "album", &title)
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::Release, rel, "album"));

            if i % 3 == 0 {
                let year = format!("{}", 2000 + (i % 24));
                let out = store
                    .set_metadata_edit(req("edit.set"), Kind::Release, rel, "date", &year)
                    .unwrap();
                assert!(out.projected);
                record_pass(&store);
                active_edits.push((Kind::Release, rel, "date"));
            }
        }

        // 2. Group, recording, track appearance, and artist metadata edits.
        let types = ["album", "ep", "single", "broadcast", "other"];
        for (i, &(_, gid)) in groups.iter().take(25).enumerate() {
            let out = store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::ReleaseGroup,
                    gid,
                    "primary_type",
                    types[i % types.len()],
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::ReleaseGroup, gid, "primary_type"));
        }
        for (i, &(_, rid)) in recordings.iter().take(25).enumerate() {
            let out = store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::Recording,
                    rid,
                    "title",
                    &format!("Edited Recording {i}"),
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::Recording, rid, "title"));
        }
        for (i, &(_, tid)) in appearances.iter().take(20).enumerate() {
            let out = store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::TrackAppearance,
                    tid,
                    "title",
                    &format!("Edited Track {i}"),
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::TrackAppearance, tid, "title"));
        }
        for (i, &(_, aid)) in artists.iter().take(15).enumerate() {
            let out = store
                .set_metadata_edit(
                    req("edit.set"),
                    Kind::Artist,
                    aid,
                    "name",
                    &format!("Edited Artist {i}"),
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            active_edits.push((Kind::Artist, aid, "name"));
        }

        // 3. Interleaved listen-only write must preserve EvidenceCache.
        let (rev_before, cache_before) = store.resolver().evidence().unwrap();
        store
            .write(req("listen.record"), |w| {
                w.mark_non_catalog();
                w.changes_nothing_shown();
                Ok(String::new())
            })
            .unwrap();
        let (rev_after, cache_after) = store.resolver().evidence().unwrap();
        assert!(rev_after > rev_before);
        assert!(Arc::ptr_eq(&cache_before, &cache_after));

        // 4. Preview, confirm, decline, keep-apart, and undo cycles.
        let mut confirmed_answers: Vec<Id> = Vec::new();
        for _ in 0..16 {
            let list = store.proposals().unwrap();
            let chosen = list
                .proposals
                .iter()
                .find(|p| p.kind == "album")
                .or_else(|| list.proposals.first());
            let Some(prop) = chosen else {
                break;
            };
            let Some(cand) = prop.candidates.first() else {
                break;
            };
            if store
                .preview(&[Choice {
                    proposal_id: prop.proposal_id,
                    release_group: Some(cand.release_group.clone()),
                    release: cand.release.clone(),
                }])
                .is_err()
            {
                break;
            }
            let answers_slot = Arc::new(std::sync::Mutex::new(Vec::new()));
            let capture = Arc::clone(&answers_slot);
            let out = store
                .confirm(
                    req("corrections.confirm"),
                    vec![Confirmation {
                        proposal_id: prop.proposal_id,
                        release_group: cand.release_group.clone(),
                        release: cand.release.clone(),
                        fingerprint: prop.fingerprint.clone(),
                    }],
                    move |_, pairs, _| {
                        *capture.lock().unwrap() = pairs.into_iter().map(|(_, a)| a).collect();
                        String::new()
                    },
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            confirmed_answers.extend(answers_slot.lock().unwrap().iter().copied());
        }
        assert!(
            confirmed_answers.len() >= 8,
            "expected >= 8 confirmed proposals, got {}",
            confirmed_answers.len()
        );

        // Decline several remaining proposals.
        let mut declines = 0usize;
        for d in 0..6u8 {
            let list = store.proposals().unwrap();
            let Some(prop) = list.proposals.first() else {
                break;
            };
            let Some(cand) = prop.candidates.first() else {
                break;
            };
            let _ = store
                .decline(
                    req("corrections.decline"),
                    DeclineParams {
                        idempotency_key: Id::new_v7(clock.now_ms(), [d; 10]),
                        proposal_id: prop.proposal_id,
                        fingerprint: prop.fingerprint.clone(),
                        release_group: Some(cand.release_group.clone()),
                        release: cand.release.clone(),
                        stop_asking: false,
                    },
                    |_, _, _| String::new(),
                )
                .unwrap();
            let _ = store.catch_up_catalog().unwrap();
            declines += 1;
        }

        // Keep-apart pairs of distinct live releases.
        let mut keep_apart_answers: Vec<Id> = Vec::new();
        let keep_pairs: Vec<Id> = small_releases.iter().skip(65).take(24).copied().collect();
        for &[one, other] in keep_pairs.as_chunks::<2>().0 {
            let ans_slot = Arc::new(std::sync::Mutex::new(None));
            let capture = Arc::clone(&ans_slot);
            let out = store
                .keep_apart(
                    req("corrections.keepApart"),
                    vec![one, other],
                    move |_, aid, _| {
                        *capture.lock().unwrap() = Some(aid);
                        String::new()
                    },
                )
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
            if let Some(aid) = *ans_slot.lock().unwrap() {
                keep_apart_answers.push(aid);
            }
        }

        // Preview-undo & undo half of the confirmed proposals and keep-aparts.
        for &aid in confirmed_answers
            .iter()
            .step_by(2)
            .chain(keep_apart_answers.iter().step_by(2))
        {
            if store.preview_undo(&[aid]).is_err() {
                continue;
            }
            let out = store
                .undo(req("corrections.undo"), vec![aid], |_, _, _| String::new())
                .unwrap();
            assert!(out.projected);
            record_pass(&store);
        }

        // 5. Withdraw ~40 earlier metadata edits.
        for &(kind, entity, field) in active_edits.iter().step_by(4) {
            if let Some(out) = store
                .withdraw_metadata_edit(req("edit.withdraw"), kind, entity, field)
                .unwrap()
            {
                assert!(out.projected);
                record_pass(&store);
            }
        }

        // 6. Simulate 12 file retags / album moves via source_item_facts updates.
        let retag_revs: Vec<(i64, i64)> = store
            .read(|c| {
                let mut s = c.prepare(
                    "SELECT id, current_revision_id FROM source_item
                     WHERE item_kind = 'file' AND retired_at_ms IS NULL
                       AND current_revision_id IS NOT NULL
                     ORDER BY id LIMIT 12",
                )?;
                Ok(s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<Result<_, _>>()?)
            })
            .unwrap();
        for (i, &(item_id, rev_id)) in retag_revs.iter().enumerate() {
            store
                .write(req("test.retagMove"), move |write| {
                    let c = write.connection();
                    let mut claims = super::claims_for_revision(c, rev_id)?;
                    for claim in &mut claims {
                        if !claim.identifier && claim.name == "album" {
                            claim.value = format!("Moved Album {}", i / 3);
                        }
                    }
                    let upsert = super::facts_upsert(rev_id, &claims)?;
                    c.execute(
                        "UPDATE source_item_facts
                         SET claims_json = ?2, has_mbid = ?3,
                             has_original_date_year = ?4, rev = ?5
                         WHERE revision_id = ?1",
                        rusqlite::params![
                            rev_id,
                            upsert.claims_json,
                            i64::from(upsert.has_mbid),
                            i64::from(upsert.has_original_date_year),
                            write.rev(),
                        ],
                    )?;
                    c.execute(
                        "UPDATE source_item SET rev = ?1 WHERE id = ?2",
                        rusqlite::params![write.rev(), item_id],
                    )?;
                    write.mark_items_only();
                    write.advance_catalog_revision();
                    write.changes_nothing_shown();
                    Ok(String::new())
                })
                .unwrap();
            let caught = store.catch_up_catalog().unwrap();
            assert!(caught.projected);
            record_pass(&store);
        }

        assert!(
            total_edits + declines >= 200,
            "expected >= 200 varied edits, ran {}",
            total_edits + declines
        );
        assert!(
            incremental_edits * 10 >= total_edits * 9,
            "expected >= 90% incremental dirty-cluster passes: {incremental_edits}/{total_edits}"
        );
        assert!(
            max_dirty_items >= largest_comp_size,
            "expected large component touched: max={max_dirty_items}, largest={largest_comp_size}"
        );

        // 7. Strict 100% parity check against a fresh full resolve.
        let (library, shown) = store.load().unwrap();
        let fresh = ritornel_domain::resolve(&library, &policy);
        let live_total = library.items.iter().filter(|i| !i.retired).count();
        let live_matching = library
            .items
            .iter()
            .zip(&fresh.items)
            .filter(|(item, _)| !item.retired)
            .filter(|(item, out)| {
                !out.changed
                    && item.current.map(|c| c.recording) == out.recording.and_then(|r| r.row())
                    && item.current.and_then(|c| c.appearance)
                        == out.appearance.and_then(|r| r.row())
            })
            .count();
        assert_eq!(
            live_matching, live_total,
            "dirty-cluster item parity mismatch: {live_matching}/{live_total}"
        );
        let diff_plan = super::Plan::new(fresh, &library, &shown, policy.version);
        assert!(
            diff_plan.is_empty(),
            "dirty-cluster projected catalog diverged from fresh full resolve"
        );

        // 8. Full display rebuild must produce bit-for-bit identical catalog tables + clean DB.
        let before_rebuild = projected_catalog_dump(&store);
        store.rebuild_display(req("parity.rebuild")).unwrap();
        let after_rebuild = projected_catalog_dump(&store);
        assert_eq!(
            before_rebuild, after_rebuild,
            "projected SQL tables differed after full rebuild_display"
        );
        let (integrity, fk_errors): (String, usize) = store
            .read(|c| {
                let integrity: String = c.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
                let mut fk = c.prepare("PRAGMA foreign_key_check")?;
                let fk_count = fk.query_map([], |_| Ok(()))?.count();
                Ok((integrity, fk_count))
            })
            .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(fk_errors, 0);
    }
}
