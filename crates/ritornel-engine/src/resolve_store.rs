//! The resolver and the projector against `library.db`: reading the library as
//! the resolver sees it, and writing what its resolution asks for. See
//! "Recording resolution" and "Catalog projection and displayed metadata" in
//! docs/internals/identity.md.
//!
//! The resolution says what the catalog should be. [`Plan`] compares it with
//! what the rows hold and keeps only what differs, so a resolution that changes
//! nothing writes nothing, and takes no library revision.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_domain::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, EntityKey, ImageKey, RecordingKey, ReleaseGroupKey,
    ReleaseKey, SourceItemKey, TrackKey,
};
use ritornel_domain::library::{
    ArtistKeyKind, Current, Evidence, ExistingArtistKey, ExistingCredit, ExistingGroup,
    ExistingRelease, Item, Kind, Library, Method, Ref, Resolution, Successor,
};
use ritornel_domain::normalize::normalize;
use ritornel_domain::{
    CATALOG_VERSION, Claim, EXTRACTOR_VERSION, Facts, NORMALIZER_VERSION, Policy, RESOLVER_VERSION,
    Scope, Source,
};
use rusqlite::{Connection, OptionalExtension};
use serde::Serialize;

use crate::library_store::Write;
use crate::scan_store::{PENDING_SETTING, VERSIONS_SETTING};
use crate::walk::folder_of;
use crate::{Error, Id, InvalidationSet, LibraryStore, WriteRequest, Written};

type Text = Option<String>;

/// What a release group shows: kind, marks, first date, first year, the
/// release shown, and its presentation setting.
type GroupShown = (Text, String, Text, Option<i64>, Option<ReleaseKey>, Text);
/// What a release shows: group, title, credit, date, year and picture.
type ReleaseShown = (
    ReleaseGroupKey,
    Text,
    Option<CreditKey>,
    Text,
    Option<i64>,
    Option<ImageKey>,
);
/// What an appearance shows: title, credit, disc, track, duration, added.
type AppearanceShown = (
    Text,
    Option<CreditKey>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

/// What the rows show now, for the plan to compare with.
#[derive(Debug, Default)]
pub(crate) struct Shown {
    artists: HashMap<ArtistIdKey, (Text, Text, Text)>,
    artist_keys: HashMap<(ArtistKeyKind, String), (ArtistIdKey, Option<i64>)>,
    recordings: HashMap<RecordingKey, (Text, Option<CreditKey>)>,
    groups: HashMap<ReleaseGroupKey, GroupShown>,
    releases: HashMap<ReleaseKey, ReleaseShown>,
    appearances: HashMap<TrackKey, AppearanceShown>,
    pub(crate) successors: HashMap<EntityKey, EntityKey>,
    live_members: HashMap<EntityKey, BTreeSet<SourceItemKey>>,
    emptied_entities: HashSet<EntityKey>,
    unrecorded_empties: HashMap<EntityKey, BTreeSet<SourceItemKey>>,
    search: HashMap<TrackKey, (String, String, String)>,
    versions: Text,
    /// The library revision all of this was read at.
    revision: i64,
}

/// The versions a library resolved by this resolver version records: the next
/// resolution after any of them changes is owed.
fn versions(resolver: i64) -> String {
    format!(
        "{{\"extractor\":{EXTRACTOR_VERSION},\"resolver\":{resolver},\"normalizer\":{NORMALIZER_VERSION},\"catalog\":{CATALOG_VERSION}}}"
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

pub(crate) fn rows<T>(
    connection: &Connection,
    sql: &str,
    read: impl FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, Error> {
    let mut statement = connection.prepare(sql)?;
    let rows = statement.query_map([], read)?;
    Ok(rows.collect::<Result<_, _>>()?)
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

/// Reads the library as the resolver sees it, in one read transaction.
pub(crate) fn load(connection: &Connection) -> Result<(Library, Shown), Error> {
    let transaction = connection.unchecked_transaction()?;
    load_in(&transaction)
}

/// Reads the library as the resolver sees it, in the caller's transaction.
pub(crate) fn load_in(connection: &Connection) -> Result<(Library, Shown), Error> {
    load_except(connection, &HashSet::new())
}

type MemberRow = (SourceItemKey, Option<i64>, [Option<EntityKey>; 4]);

fn read_entity_members(connection: &Connection, live_only: bool) -> Result<Vec<MemberRow>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT a.source_item_id, si.retired_at_ms, a.recording_id, a.appearance_id,
                ta.release_id, rel.release_group_id
         FROM assignment a
         JOIN source_item si ON si.id = a.source_item_id
         LEFT JOIN track_appearance ta ON ta.id = a.appearance_id
         LEFT JOIN release rel ON rel.id = ta.release_id
         WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'
           AND (?1 = 0 OR si.retired_at_ms IS NULL)",
    )?;
    let out = stmt
        .query_map([i64::from(live_only)], |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                row.get(1)?,
                [
                    Some(EntityKey::from_raw(row.get(2)?)),
                    row.get::<_, Option<i64>>(3)?.map(EntityKey::from_raw),
                    row.get::<_, Option<i64>>(4)?.map(EntityKey::from_raw),
                    row.get::<_, Option<i64>>(5)?.map(EntityKey::from_raw),
                ],
            ))
        })?
        .collect::<Result<_, _>>()?;
    Ok(out)
}

/// Splits live (`retired_at_ms IS NULL`) and unrecorded retired-only entity
/// membership in a single query.
type LoadedMembers = (
    HashMap<EntityKey, BTreeSet<SourceItemKey>>,
    HashMap<EntityKey, BTreeSet<SourceItemKey>>,
);

fn load_entity_members(
    connection: &Connection,
    emptied: &HashSet<EntityKey>,
) -> Result<LoadedMembers, Error> {
    let mut live: HashMap<EntityKey, BTreeSet<SourceItemKey>> = HashMap::new();
    let mut retired: Vec<(SourceItemKey, i64, [Option<EntityKey>; 4])> = Vec::new();
    for (item, retired_at, entities) in read_entity_members(connection, false)? {
        if let Some(at) = retired_at {
            retired.push((item, at, entities));
        } else {
            for entity in entities.into_iter().flatten() {
                live.entry(entity).or_default().insert(item);
            }
        }
    }
    let mut unrecorded: HashMap<EntityKey, (i64, BTreeSet<SourceItemKey>)> = HashMap::new();
    for (item, retired_at, entities) in retired {
        for entity in entities.into_iter().flatten() {
            if live.contains_key(&entity) || emptied.contains(&entity) {
                continue;
            }
            let entry = unrecorded
                .entry(entity)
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
        unrecorded.into_iter().map(|(e, (_, s))| (e, s)).collect(),
    ))
}

/// Live non-retired file members currently assigned to each entity.
fn live_entity_members(
    connection: &Connection,
) -> Result<HashMap<EntityKey, BTreeSet<SourceItemKey>>, Error> {
    let mut live: HashMap<EntityKey, BTreeSet<SourceItemKey>> = HashMap::new();
    for (item, _, entities) in read_entity_members(connection, true)? {
        for entity in entities.into_iter().flatten() {
            live.entry(entity).or_default().insert(item);
        }
    }
    Ok(live)
}

/// Reads the library as the resolver would see it with these curation
/// decisions omitted.
pub(crate) fn load_except(
    connection: &Connection,
    undone: &HashSet<i64>,
) -> Result<(Library, Shown), Error> {
    let mut library = Library::default();
    let mut shown = Shown::default();

    let mut claims: HashMap<SourceItemKey, Vec<Claim>> = HashMap::new();
    for (identifier, table, column) in [
        (false, "metadata_claim", "field"),
        (true, "identifier_claim", "namespace"),
    ] {
        let sql = format!(
            "SELECT c.source_item_id, c.scope, c.{column}, c.value, c.ordinal, s.kind
             FROM {table} c JOIN metadata_source s ON s.id = c.metadata_source_id"
        );
        let found = rows(connection, &sql, |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, u32>(4)?,
                row.get::<_, String>(5)?,
            ))
        })?;
        for (item, scope, name, value, ordinal, source) in found {
            let (Some(scope), Some(source)) = (Scope::parse(&scope), Source::parse(&source)) else {
                continue;
            };
            claims.entry(item).or_default().push(Claim {
                identifier,
                scope,
                name,
                value,
                ordinal,
                source,
            });
        }
    }

    let mut covers: HashMap<SourceItemKey, (u8, ImageKey)> = HashMap::new();
    for (item, picture, embedded, kind) in rows(
        connection,
        "SELECT si.id, rp.picture_id, rp.source_kind = 'embedded', rp.picture_type
         FROM revision_picture rp JOIN source_item si ON si.current_revision_id = rp.revision_id
         ORDER BY si.id, rp.position",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                ImageKey::from_raw(row.get(1)?),
                row.get::<_, bool>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )? {
        let rank = match (embedded, kind) {
            (true, Some(3)) => 0,
            (false, _) => 1,
            (true, _) => 2,
        };
        let cover = covers.entry(item).or_insert((rank, picture));
        if rank < cover.0 {
            *cover = (rank, picture);
        }
    }

    let mut current: HashMap<SourceItemKey, Current> = HashMap::new();
    for (item, recording, appearance, method, actor, needs_review, across_albums) in rows(
        connection,
        "SELECT a.source_item_id, a.recording_id, a.appearance_id, d.method, d.actor_kind,
                d.needs_review, json_extract(d.evidence_json, '$.across_albums') IS NOT NULL
         FROM assignment a JOIN identity_decision d ON d.id = a.decision_id
         JOIN source_item si ON si.id = a.source_item_id
         WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                RecordingKey::from_raw(row.get(1)?),
                row.get::<_, Option<i64>>(2)?.map(TrackKey::from_raw),
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, bool>(6)?,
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

    for (id, source, path, audio, lossless, retired, first_seen_ms) in rows(
        connection,
        "SELECT si.id, si.source_instance_id, si.provider_key, sr.audio_asset_id, coalesce(aa.lossless, 0),
                si.retired_at_ms IS NOT NULL, si.first_seen_at_ms
         FROM source_item si
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         WHERE si.item_kind = 'file'
         ORDER BY si.first_seen_at_ms, si.id",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?.map(AudioAssetKey::from_raw),
                row.get::<_, bool>(4)?,
                row.get::<_, bool>(5)?,
                row.get::<_, i64>(6)?,
            ))
        },
    )? {
        library.items.push(Item {
            id,
            folder: format!("{source}/{}", folder_of(&path)),
            audio,
            lossless,
            retired,
            first_seen_ms,
            cover: covers.get(&id).map(|(_, picture)| *picture),
            facts: Facts::from_claims(claims.get(&id).map_or(&[], Vec::as_slice)),
            held: Vec::new(),
            current: current.get(&id).copied(),
        });
    }

    for (id, title, credit) in rows(
        connection,
        "SELECT id, display_title, display_artist_credit_id FROM recording",
        |row| {
            Ok((
                RecordingKey::from_raw(row.get(0)?),
                row.get(1)?,
                row.get::<_, Option<i64>>(2)?.map(CreditKey::from_raw),
            ))
        },
    )? {
        shown.recordings.insert(id, (title, credit));
    }
    for (id, recording, release, display) in rows(
        connection,
        "SELECT id, recording_id, release_id, display_title, display_artist_credit_id,
                display_disc_number, display_track_number, display_duration_ms, display_added_at_ms
         FROM track_appearance",
        |row| {
            Ok((
                TrackKey::from_raw(row.get(0)?),
                RecordingKey::from_raw(row.get(1)?),
                row.get::<_, Option<i64>>(2)?.map(ReleaseKey::from_raw),
                (
                    row.get(3)?,
                    row.get::<_, Option<i64>>(4)?.map(CreditKey::from_raw),
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                ),
            ))
        },
    )? {
        library.appearances.insert(id, (recording, release));
        shown.appearances.insert(id, display);
    }
    for (id, group, display) in rows(
        connection,
        "SELECT id, release_group_id, display_title, display_artist_credit_id,
                display_date, display_year, display_picture_id
         FROM release",
        |row| {
            let group = ReleaseGroupKey::from_raw(row.get(1)?);
            Ok((
                ReleaseKey::from_raw(row.get(0)?),
                group,
                (
                    group,
                    row.get(2)?,
                    row.get::<_, Option<i64>>(3)?.map(CreditKey::from_raw),
                    row.get(4)?,
                    row.get(5)?,
                    row.get::<_, Option<i64>>(6)?.map(ImageKey::from_raw),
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
        shown.releases.insert(id, display);
    }
    for (id, display) in rows(
        connection,
        "SELECT id, display_primary_type, display_secondary_types_json, display_first_date,
                display_first_year, display_release_id, presentation
         FROM release_group",
        |row| {
            Ok((
                ReleaseGroupKey::from_raw(row.get(0)?),
                (
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get::<_, Option<i64>>(5)?.map(ReleaseKey::from_raw),
                    row.get(6)?,
                ),
            ))
        },
    )? {
        library.groups.insert(id, ExistingGroup::default());
        shown.groups.insert(id, display);
    }

    library.artist_keys_by = connection
        .query_row(
            "SELECT json_extract(value_json, '$.normalizer') FROM library_setting WHERE key = ?1",
            [VERSIONS_SETTING],
            |row| row.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .filter(|stored| *stored != NORMALIZER_VERSION);
    for (id, name, sort, match_name) in rows(
        connection,
        "SELECT id, display_name, display_sort_name, match_name FROM artist ORDER BY id",
        |row| {
            Ok((
                ArtistIdKey::from_raw(row.get(0)?),
                row.get::<_, Text>(1)?,
                row.get::<_, Text>(2)?,
                row.get::<_, Text>(3)?,
            ))
        },
    )? {
        shown.artists.insert(id, (name, sort, match_name));
    }
    for (kind, value, artist, normalizer_version) in rows(
        connection,
        "SELECT key_kind, key_value, artist_id, normalizer_version
         FROM artist_key ORDER BY id",
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                ArtistIdKey::from_raw(row.get(2)?),
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )? {
        let kind = ArtistKeyKind::parse(&kind).ok_or(Error::Corrupt("an artist key's kind"))?;
        shown
            .artist_keys
            .insert((kind, value.clone()), (artist, normalizer_version));
        library.artist_keys.push(ExistingArtistKey {
            kind,
            value,
            artist,
            normalizer_version,
        });
    }

    let mut credits: HashMap<CreditKey, ExistingCredit> = HashMap::new();
    for (id, text) in rows(
        connection,
        "SELECT id, display_text FROM artist_credit",
        |row| Ok((CreditKey::from_raw(row.get(0)?), row.get::<_, String>(1)?)),
    )? {
        credits.insert(
            id,
            ExistingCredit {
                id,
                text,
                names: Vec::new(),
            },
        );
    }
    for (credit, artist, name, join) in rows(
        connection,
        "SELECT artist_credit_id, artist_id, credited_name, join_phrase
         FROM artist_credit_name ORDER BY artist_credit_id, position",
        |row| {
            Ok((
                CreditKey::from_raw(row.get(0)?),
                ArtistIdKey::from_raw(row.get(1)?),
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )? {
        if let Some(credit) = credits.get_mut(&credit) {
            credit.names.push((artist, name, join));
        }
    }
    library.credits = credits.into_values().collect();
    library.credits.sort_by_key(|credit| credit.id);

    // Load member-anchored origin and emptied memory.
    for (entity, kind, item) in rows(
        connection,
        "SELECT m.entity_id, e.kind, m.source_item_id
         FROM entity_origin_memory m
         JOIN entity e ON e.id = m.entity_id
         ORDER BY m.entity_id, m.source_item_id",
        |row| {
            Ok((
                EntityKey::from_raw(row.get(0)?),
                row.get::<_, String>(1)?,
                SourceItemKey::from_raw(row.get(2)?),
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
    let mut emptied_entities: HashSet<EntityKey> = HashSet::new();
    for (entity, kind, item, rev) in rows(
        connection,
        "SELECT m.entity_id, e.kind, m.source_item_id, m.rev
         FROM entity_emptied_memory m
         JOIN entity e ON e.id = m.entity_id
         ORDER BY m.entity_id, m.source_item_id",
        |row| {
            Ok((
                EntityKey::from_raw(row.get(0)?),
                row.get::<_, String>(1)?,
                SourceItemKey::from_raw(row.get(2)?),
                row.get::<_, i64>(3)?,
            ))
        },
    )? {
        emptied_entities.insert(entity);
        if let Some(kind) = Kind::parse_entity_kind(&kind) {
            let entry = library
                .emptied_memory
                .entry((kind, entity))
                .or_insert_with(|| (rev, Vec::new()));
            entry.0 = entry.0.max(rev);
            entry.1.push(item);
        }
    }
    let (live_members, unrecorded_empties) = load_entity_members(connection, &emptied_entities)?;
    shown.live_members = live_members;
    shown.emptied_entities = emptied_entities;
    shown.unrecorded_empties = unrecorded_empties;

    for (entity, successor) in rows(
        connection,
        "SELECT entity_id, successor_id FROM entity_successor",
        |row| {
            Ok((
                EntityKey::from_raw(row.get(0)?),
                EntityKey::from_raw(row.get(1)?),
            ))
        },
    )? {
        shown.successors.insert(entity, successor);
    }

    // Load all active curation decisions (edits, exclusions, aliases, merges,
    // choices, joins, noes, and confirmed values).
    crate::curation_store::load_active_decisions(connection, &mut library, undone)?;

    for (row, title, artist, album) in rows(
        connection,
        "SELECT rowid, title, artist, album FROM search_text",
        |row| {
            Ok((
                TrackKey::from_raw(row.get(0)?),
                row.get::<_, Text>(1)?,
                row.get::<_, Text>(2)?,
                row.get::<_, Text>(3)?,
            ))
        },
    )? {
        shown.search.insert(
            row,
            (
                title.unwrap_or_default(),
                artist.unwrap_or_default(),
                album.unwrap_or_default(),
            ),
        );
    }
    shown.revision =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    shown.versions = connection
        .query_row(
            "SELECT value_json FROM library_setting WHERE key = ?1",
            [VERSIONS_SETTING],
            |row| row.get(0),
        )
        .optional()?;
    Ok((library, shown))
}

/// Resolves the library in the write's own transaction, with `adjust` given
/// the library first, and writes what differs. History inputs advance through
/// `ritornel-store` whenever shown catalog state changes.
pub(crate) fn resolve_in(
    write: &Write<'_>,
    adjust: impl FnOnce(&mut Library),
) -> Result<(Resolved, bool), Error> {
    let (mut library, mut shown) = load_in(write.connection())?;
    adjust(&mut library);
    shown.revision = write.rev() - 1;
    let policy = Policy::current();
    let resolution = ritornel_domain::resolve(&library, &policy);
    let plan = Plan::new(resolution, &library, &shown, policy.version);
    if plan.is_empty() {
        return Ok((Resolved::default(), false));
    }
    let shown = plan.changes_shown();
    let resolved = plan.apply(write)?;
    Ok((resolved, shown))
}

/// What a resolution changes: the resolution, and for each entry whether it
/// differs from what its row holds.
#[derive(Debug)]
pub(crate) struct Plan {
    resolution: Resolution,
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
    before_live: HashMap<EntityKey, BTreeSet<SourceItemKey>>,
    emptied_entities: HashSet<EntityKey>,
    unrecorded_empties: HashMap<EntityKey, BTreeSet<SourceItemKey>>,
    versions: bool,
    resolver: i64,
    based_on: i64,
}

/// What a resolution wrote.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Resolved {
    /// Assignments written.
    pub assignments: u64,
    /// Recordings created.
    pub recordings: u64,
    /// Releases created.
    pub releases: u64,
    /// Rows whose display changed.
    pub displayed: u64,
}

fn allocate_entity(write: &Write<'_>, kind: Kind) -> Result<(i64, Id), Error> {
    let public_id = write.new_id()?;
    write
        .connection()
        .prepare_cached("INSERT INTO entity (kind, public_uuid, rev) VALUES (?1, ?2, ?3)")?
        .execute((kind.entity_kind(), public_id.as_bytes(), write.rev()))?;
    Ok((write.connection().last_insert_rowid(), public_id))
}

fn same_ref<T: Copy + Eq>(wanted: Option<Ref<T>>, held: Option<T>) -> bool {
    match wanted {
        None => held.is_none(),
        Some(Ref::Row(row)) => held == Some(row),
        Some(Ref::New(_)) => false,
    }
}

impl Plan {
    /// The plan for a resolution that the policy of version `resolver` made.
    pub(crate) fn new(
        resolution: Resolution,
        library: &Library,
        shown: &Shown,
        resolver: i64,
    ) -> Self {
        let credit = |at: Option<usize>| {
            at.and_then(|at| resolution.credits.get(at))
                .map(|credit| credit.r)
        };
        let artists = resolution
            .artists
            .iter()
            .map(|out| {
                let wanted = (
                    Some(out.name.clone()),
                    Some(out.sort_name.clone()),
                    Some(out.match_name.clone()),
                );
                out.r.row().and_then(|row| shown.artists.get(&row)) != Some(&wanted)
            })
            .collect();
        let recordings = resolution
            .recordings
            .iter()
            .map(
                |out| match out.r.row().and_then(|row| shown.recordings.get(&row)) {
                    Some((title, held)) => {
                        out.projected
                            && (*title != out.title || !same_ref(credit(out.credit), *held))
                    }
                    None => true,
                },
            )
            .collect();
        let release = |at: Option<usize>| {
            at.and_then(|at| resolution.releases.get(at))
                .map(|release| release.r)
        };
        let (mut groups, mut group_shows) = (Vec::new(), Vec::new());
        for out in &resolution.groups {
            let marks =
                serde_json::to_string(&out.secondary_types).unwrap_or_else(|_| "[]".to_owned());
            match out.r.row().and_then(|row| shown.groups.get(&row)) {
                Some((kind, held_marks, date, year, shows, presentation)) => {
                    groups.push(
                        *kind != out.primary_type
                            || *held_marks != marks
                            || *date != out.first_date
                            || *year != out.first_year
                            || *presentation != out.presentation,
                    );
                    group_shows.push(!same_ref(release(out.display_release), *shows));
                }
                None => {
                    groups.push(true);
                    group_shows.push(out.display_release.is_some());
                }
            }
        }
        let releases = resolution
            .releases
            .iter()
            .map(|out| {
                let group = resolution.groups.get(out.group).map(|group| group.r);
                match out.r.row().and_then(|row| shown.releases.get(&row)) {
                    Some((held_group, title, held_credit, date, year, picture)) => {
                        !same_ref(group, Some(*held_group))
                            || *title != out.title
                            || !same_ref(credit(out.credit), *held_credit)
                            || *date != out.date
                            || *year != out.year
                            || *picture != out.picture
                    }
                    None => true,
                }
            })
            .collect();
        let (mut appearances, mut search) = (Vec::new(), Vec::new());
        for out in &resolution.appearances {
            let held = out.r.row().and_then(|row| shown.appearances.get(&row));
            appearances.push(match held {
                Some((title, held_credit, disc, track, duration, added)) => {
                    *title != out.title
                        || !same_ref(credit(out.credit), *held_credit)
                        || *disc != out.disc
                        || *track != out.track
                        || *duration != out.duration_ms
                        || *added != out.added_at_ms
                }
                None => true,
            });
            let fold = crate::list::fold::fold;
            let text = (
                fold(out.title.as_deref().unwrap_or_default()),
                out.credit
                    .and_then(|at| resolution.credits.get(at))
                    .map(|credit| fold(&credit.text))
                    .unwrap_or_default(),
                out.release
                    .and_then(|at| resolution.releases.get(at))
                    .and_then(|release| release.title.as_deref())
                    .map(fold)
                    .unwrap_or_default(),
            );
            let indexed = out.r.row().and_then(|row| shown.search.get(&row));
            search.push((indexed != Some(&text)).then_some(text));
        }
        let bound: HashSet<TrackKey> = resolution
            .items
            .iter()
            .filter_map(|item| item.appearance.and_then(Ref::row))
            .collect();
        let mut unsearchable: Vec<TrackKey> = shown
            .search
            .keys()
            .filter(|row| !bound.contains(row))
            .copied()
            .collect();
        unsearchable.sort_unstable();

        let successors_changed = resolution.successors.len() != shown.successors.len()
            || resolution.successors.iter().any(|s| match s.successor {
                Ref::Row(target) => shown.successors.get(&s.entity) != Some(&target),
                Ref::New(_) => true,
            });

        let mut artist_key_writes: Vec<(usize, ArtistKeyKind, String)> = Vec::new();
        let mut stale_artist_key_deletes: Vec<(ArtistIdKey, String)> = Vec::new();
        let mut reached_keyed_rows: HashSet<ArtistIdKey> = HashSet::new();
        for (idx, out) in resolution.artists.iter().enumerate() {
            let Some((kind, value)) = &out.key else {
                continue;
            };
            if value.is_empty() {
                continue;
            }
            let expected_ver = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
            let already = out.r.row().is_some_and(|row| {
                shown.artist_keys.get(&(*kind, value.clone())) == Some(&(row, expected_ver))
            });
            if !already {
                artist_key_writes.push((idx, *kind, value.clone()));
            }
            if let Ref::Row(row) = out.r {
                reached_keyed_rows.insert(row);
            }
        }
        for entry in &library.artist_keys {
            if entry.kind == ArtistKeyKind::Name
                && reached_keyed_rows.contains(&entry.artist)
                && entry.normalizer_version != Some(NORMALIZER_VERSION)
            {
                stale_artist_key_deletes.push((entry.artist, entry.value.clone()));
            }
        }

        let mut rekeyed: Vec<(ArtistIdKey, Option<String>)> = Vec::new();
        let has_stale_name_keys = library.artist_keys.iter().any(|entry| {
            entry.kind == ArtistKeyKind::Name
                && entry.normalizer_version != Some(NORMALIZER_VERSION)
        });
        if has_stale_name_keys {
            let mut held: HashSet<&str> = resolution
                .artists
                .iter()
                .filter(|out| out.key.is_some())
                .map(|out| out.match_name.as_str())
                .collect();
            for entry in &library.artist_keys {
                if entry.kind == ArtistKeyKind::Name
                    && entry.normalizer_version == Some(NORMALIZER_VERSION)
                {
                    held.insert(entry.value.as_str());
                }
            }
            let edited_artists: HashSet<ArtistIdKey> = library
                .edits
                .iter()
                .filter(|e| e.kind == Kind::Artist && e.field == "name")
                .map(|e| ArtistIdKey::from_raw(e.entity.raw()))
                .collect();
            let left: Vec<(ArtistIdKey, &String, Option<String>)> = library
                .artist_keys
                .iter()
                .filter(|entry| {
                    entry.kind == ArtistKeyKind::Name
                        && !reached_keyed_rows.contains(&entry.artist)
                        && entry.normalizer_version != Some(NORMALIZER_VERSION)
                })
                .map(|entry| {
                    let row = entry.artist;
                    let stored = &entry.value;
                    let version = entry.normalizer_version.or(library.artist_keys_by);
                    let edited = edited_artists.contains(&row);
                    let name = shown
                        .artists
                        .get(&row)
                        .and_then(|(name, _, _)| name.as_deref())
                        .filter(|name| {
                            !edited
                                && version
                                    .and_then(|version| {
                                        ritornel_domain::normalize::normalize_by(version, name)
                                    })
                                    .as_ref()
                                    == Some(stored)
                        });
                    (row, stored, name.map(normalize))
                })
                .collect();
            let mut wanted: HashMap<&str, usize> = HashMap::new();
            for (_, _, key) in &left {
                if let Some(key) = key {
                    *wanted.entry(key.as_str()).or_default() += 1;
                }
            }
            for (row, stored, key) in &left {
                stale_artist_key_deletes.push((*row, (*stored).clone()));
                let key = key.as_ref().filter(|key| {
                    !key.is_empty()
                        && !held.contains(key.as_str())
                        && wanted.get(key.as_str()) == Some(&1)
                });
                rekeyed.push((*row, key.cloned()));
            }
        }

        let mut plan = Self {
            unsearchable,
            rekeyed,
            artist_key_writes,
            stale_artist_key_deletes,
            successors_changed,
            before_live: shown.live_members.clone(),
            emptied_entities: shown.emptied_entities.clone(),
            unrecorded_empties: shown.unrecorded_empties.clone(),
            artists,
            recordings,
            groups,
            group_shows,
            releases,
            appearances,
            search,
            versions: false,
            resolver,
            based_on: shown.revision,
            resolution,
        };
        let stale = shown
            .versions
            .as_ref()
            .is_some_and(|stored| *stored != versions(resolver));
        plan.versions = stale || (shown.versions.is_none() && !plan.is_empty());
        plan
    }

    /// The resolution the plan was made from.
    pub(crate) fn resolution(&self) -> &Resolution {
        &self.resolution
    }

    /// Whether the resolution asks for nothing: no write is made, and no
    /// library revision is taken.
    pub(crate) fn is_empty(&self) -> bool {
        !self.changes_shown()
            && !self.versions
            && self.unrecorded_empties.is_empty()
            && self.rekeyed.is_empty()
            && self.artist_key_writes.is_empty()
            && self.stale_artist_key_deletes.is_empty()
    }

    /// Whether it changes anything shown: a file's rows, what a row shows,
    /// entity successors, or the search index.
    pub(crate) fn changes_shown(&self) -> bool {
        let any = |flags: &[bool]| flags.iter().any(|flag| *flag);
        self.successors_changed
            || self.resolution.items.iter().any(|item| item.changed)
            || self
                .resolution
                .credits
                .iter()
                .any(|credit| credit.r.row().is_none())
            || any(&self.artists)
            || any(&self.recordings)
            || any(&self.groups)
            || any(&self.group_shows)
            || any(&self.releases)
            || any(&self.appearances)
            || self.search.iter().any(Option::is_some)
            || !self.unsearchable.is_empty()
    }

    /// Writes what differs, in the write's transaction.
    pub(crate) fn apply(self, write: &Write<'_>) -> Result<Resolved, Error> {
        if write.rev() != self.based_on + 1 {
            return Err(Error::PlanStale);
        }
        let (connection, rev, now_ms) = (write.connection(), write.rev(), write.now_ms());
        let changes_shown = self.changes_shown();
        let resolution = &self.resolution;
        let mut done = Resolved::default();
        let mut created_entities: HashSet<EntityKey> = HashSet::new();
        let mut created_any = false;
        let missing = || Error::Corrupt("a resolution that names an entry it does not have");

        let mut artist_rows = Vec::with_capacity(resolution.artists.len());
        for (out, dirty) in resolution.artists.iter().zip(&self.artists) {
            let row = match out.r {
                Ref::Row(row) => {
                    if *dirty {
                        connection
                            .prepare_cached(
                                "UPDATE artist
                                 SET display_name = ?2, display_sort_name = ?3,
                                     match_name = ?4, rev = ?5
                                 WHERE id = ?1",
                            )?
                            .execute((
                                row.raw(),
                                &out.name,
                                &out.sort_name,
                                &out.match_name,
                                rev,
                            ))?;
                        done.displayed += 1;
                    }
                    row.raw()
                }
                Ref::New(_) => {
                    let (id, public_id) = allocate_entity(write, Kind::Artist)?;
                    connection
                        .prepare_cached(
                            "INSERT INTO artist
                               (id, public_id, display_name, display_sort_name, match_name, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        )?
                        .execute((
                            id,
                            public_id.as_bytes(),
                            &out.name,
                            &out.sort_name,
                            &out.match_name,
                            rev,
                        ))?;
                    created_any = true;
                    id
                }
            };
            artist_rows.push(row);
        }
        for (row, old_value) in &self.stale_artist_key_deletes {
            connection
                .prepare_cached(
                    "DELETE FROM artist_key
                     WHERE key_kind = 'name' AND artist_id = ?1 AND key_value = ?2",
                )?
                .execute((row.raw(), old_value))?;
        }
        for (idx, kind, value) in &self.artist_key_writes {
            let row = artist_rows.get(*idx).copied().ok_or_else(missing)?;
            let normalizer_version = (*kind == ArtistKeyKind::Name).then_some(NORMALIZER_VERSION);
            connection
                .prepare_cached(
                    "INSERT INTO artist_key
                       (key_kind, key_value, artist_id, normalizer_version, decision_id, rev)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5)",
                )?
                .execute((kind.as_str(), value, row, normalizer_version, rev))?;
        }
        for (row, key) in &self.rekeyed {
            connection
                .prepare_cached("UPDATE artist SET match_name = ?2, rev = ?3 WHERE id = ?1")?
                .execute((row.raw(), key, rev))?;
            if let Some(key) = key {
                connection
                    .prepare_cached(
                        "INSERT INTO artist_key
                           (key_kind, key_value, artist_id, normalizer_version, decision_id, rev)
                         VALUES ('name', ?1, ?2, ?3, NULL, ?4)",
                    )?
                    .execute((key, row.raw(), NORMALIZER_VERSION, rev))?;
            }
        }

        let mut credit_rows = Vec::with_capacity(resolution.credits.len());
        for out in &resolution.credits {
            let row = match out.r {
                Ref::Row(row) => row.raw(),
                Ref::New(_) => {
                    connection
                        .prepare_cached(
                            "INSERT INTO artist_credit (display_text, rev) VALUES (?1, ?2)",
                        )?
                        .execute((&out.text, rev))?;
                    let row = connection.last_insert_rowid();
                    for (position, (artist, name, join)) in out.names.iter().enumerate() {
                        connection
                            .prepare_cached(
                                "INSERT INTO artist_credit_name
                                   (artist_credit_id, position, artist_id,
                                    credited_name, join_phrase, rev)
                                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            )?
                            .execute((
                                row,
                                position as i64,
                                artist_rows.get(*artist).ok_or_else(missing)?,
                                name,
                                join,
                                rev,
                            ))?;
                    }
                    row
                }
            };
            credit_rows.push(row);
        }
        let credit = |at: Option<usize>| -> Result<Option<i64>, Error> {
            at.map(|at| credit_rows.get(at).copied().ok_or_else(missing))
                .transpose()
        };

        let mut recording_rows = Vec::with_capacity(resolution.recordings.len());
        for (out, dirty) in resolution.recordings.iter().zip(&self.recordings) {
            let row = match out.r {
                Ref::Row(row) => {
                    if *dirty {
                        connection
                            .prepare_cached(
                                "UPDATE recording
                                 SET display_title = ?2, display_artist_credit_id = ?3, rev = ?4
                                 WHERE id = ?1",
                            )?
                            .execute((row.raw(), &out.title, credit(out.credit)?, rev))?;
                        done.displayed += 1;
                    }
                    row.raw()
                }
                Ref::New(_) => {
                    let (id, public_id) = allocate_entity(write, Kind::Recording)?;
                    connection
                        .prepare_cached(
                            "INSERT INTO recording
                               (id, public_id, display_title, display_artist_credit_id, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5)",
                        )?
                        .execute((
                            id,
                            public_id.as_bytes(),
                            &out.title,
                            credit(out.credit)?,
                            rev,
                        ))?;
                    created_entities.insert(EntityKey::from_raw(id));
                    created_any = true;
                    done.recordings += 1;
                    id
                }
            };
            recording_rows.push(row);
        }
        let recording = |r: Ref<RecordingKey>| -> Result<i64, Error> {
            match r {
                Ref::Row(row) => Ok(row.raw()),
                Ref::New(at) => recording_rows.get(at).copied().ok_or_else(missing),
            }
        };

        let mut group_rows = Vec::with_capacity(resolution.groups.len());
        for (out, dirty) in resolution.groups.iter().zip(&self.groups) {
            let marks = serde_json::to_string(&out.secondary_types)?;
            let row = match out.r {
                Ref::Row(row) => {
                    if *dirty {
                        connection
                            .prepare_cached(
                                "UPDATE release_group
                                 SET display_primary_type = ?2, display_secondary_types_json = ?3,
                                     display_first_date = ?4, display_first_year = ?5,
                                     presentation = ?6, rev = ?7
                                 WHERE id = ?1",
                            )?
                            .execute((
                                row.raw(),
                                &out.primary_type,
                                &marks,
                                &out.first_date,
                                out.first_year,
                                &out.presentation,
                                rev,
                            ))?;
                        done.displayed += 1;
                    }
                    row.raw()
                }
                Ref::New(_) => {
                    let (id, public_id) = allocate_entity(write, Kind::ReleaseGroup)?;
                    connection
                        .prepare_cached(
                            "INSERT INTO release_group
                               (id, public_id, display_primary_type, display_secondary_types_json,
                                display_first_date, display_first_year, presentation, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                        )?
                        .execute((
                            id,
                            public_id.as_bytes(),
                            &out.primary_type,
                            &marks,
                            &out.first_date,
                            out.first_year,
                            &out.presentation,
                            rev,
                        ))?;
                    created_entities.insert(EntityKey::from_raw(id));
                    created_any = true;
                    id
                }
            };
            group_rows.push(row);
        }

        let mut release_rows = Vec::with_capacity(resolution.releases.len());
        for (out, dirty) in resolution.releases.iter().zip(&self.releases) {
            let group = group_rows.get(out.group).copied().ok_or_else(missing)?;
            let row = match out.r {
                Ref::Row(row) => {
                    if *dirty {
                        connection
                            .prepare_cached(
                                "UPDATE release
                                 SET release_group_id = ?2, display_title = ?3,
                                     display_artist_credit_id = ?4, display_date = ?5,
                                     display_year = ?6, display_picture_id = ?7, rev = ?8
                                 WHERE id = ?1",
                            )?
                            .execute((
                                row.raw(),
                                group,
                                &out.title,
                                credit(out.credit)?,
                                &out.date,
                                out.year,
                                out.picture.map(ImageKey::raw),
                                rev,
                            ))?;
                        done.displayed += 1;
                    }
                    row.raw()
                }
                Ref::New(_) => {
                    let (id, public_id) = allocate_entity(write, Kind::Release)?;
                    connection
                        .prepare_cached(
                            "INSERT INTO release
                               (id, public_id, release_group_id, display_title,
                                display_artist_credit_id, display_date, display_year,
                                display_picture_id, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                        )?
                        .execute((
                            id,
                            public_id.as_bytes(),
                            group,
                            &out.title,
                            credit(out.credit)?,
                            &out.date,
                            out.year,
                            out.picture.map(ImageKey::raw),
                            rev,
                        ))?;
                    created_entities.insert(EntityKey::from_raw(id));
                    created_any = true;
                    done.releases += 1;
                    id
                }
            };
            release_rows.push(row);
        }
        let release = |at: Option<usize>| -> Result<Option<i64>, Error> {
            at.map(|at| release_rows.get(at).copied().ok_or_else(missing))
                .transpose()
        };
        for ((out, row), dirty) in resolution
            .groups
            .iter()
            .zip(&group_rows)
            .zip(&self.group_shows)
        {
            if *dirty {
                connection
                    .prepare_cached(
                        "UPDATE release_group SET display_release_id = ?2, rev = ?3 WHERE id = ?1",
                    )?
                    .execute((row, release(out.display_release)?, rev))?;
            }
        }

        let mut appearance_rows = Vec::with_capacity(resolution.appearances.len());
        for ((out, dirty), search) in resolution
            .appearances
            .iter()
            .zip(&self.appearances)
            .zip(&self.search)
        {
            let row = match out.r {
                Ref::Row(row) => {
                    if *dirty {
                        connection
                            .prepare_cached(
                                "UPDATE track_appearance
                                 SET display_title = ?2, display_artist_credit_id = ?3,
                                     display_disc_number = ?4, display_track_number = ?5,
                                     display_duration_ms = ?6, display_added_at_ms = ?7,
                                     rev = ?8
                                 WHERE id = ?1",
                            )?
                            .execute((
                                row.raw(),
                                &out.title,
                                credit(out.credit)?,
                                out.disc,
                                out.track,
                                out.duration_ms,
                                out.added_at_ms,
                                rev,
                            ))?;
                        done.displayed += 1;
                    }
                    row.raw()
                }
                Ref::New(_) => {
                    let (id, public_id) = allocate_entity(write, Kind::TrackAppearance)?;
                    connection
                        .prepare_cached(
                            "INSERT INTO track_appearance
                               (id, public_id, recording_id, release_id, display_title,
                                display_artist_credit_id, display_disc_number, display_track_number,
                                display_duration_ms, display_added_at_ms, rev)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                        )?
                        .execute((
                            id,
                            public_id.as_bytes(),
                            recording(out.recording)?,
                            release(out.release)?,
                            &out.title,
                            credit(out.credit)?,
                            out.disc,
                            out.track,
                            out.duration_ms,
                            out.added_at_ms,
                            rev,
                        ))?;
                    created_entities.insert(EntityKey::from_raw(id));
                    created_any = true;
                    id
                }
            };
            if let Some((title, artist, album)) = search {
                connection
                    .prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                    .execute([row])?;
                connection
                    .prepare_cached(
                        "INSERT INTO search_text (rowid, title, artist, album)
                         VALUES (?1, ?2, ?3, ?4)",
                    )?
                    .execute((row, title, artist, album))?;
            }
            appearance_rows.push(row);
        }

        for row in &self.unsearchable {
            connection
                .prepare_cached("DELETE FROM search_text WHERE rowid = ?1")?
                .execute([row.raw()])?;
        }

        // Resolve derived entity_successor map before updating source_item.current_recording_id.
        let mut resolved_successors: BTreeMap<i64, (&'static str, i64)> = BTreeMap::new();
        for Successor {
            kind,
            entity,
            successor,
        } in &resolution.successors
        {
            let target = match *successor {
                Ref::Row(row) => row.raw(),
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
            connection.execute("DELETE FROM entity_successor", [])?;
            let mut ins = connection.prepare_cached(
                "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            for (&entity, &(kind, target)) in &resolved_successors {
                ins.execute((entity, kind, target, rev))?;
            }
        }

        // Bindings: a decision and an assignment for each item whose result differs.
        for out in resolution.items.iter().filter(|out| out.changed) {
            let (Some(bound), Some(decision)) = (out.recording, &out.decision) else {
                continue;
            };
            let bound = recording(bound)?;
            let withheld = match &decision.evidence.withheld {
                Some(withheld) => Some(StoredWithheld {
                    cause: withheld.cause.as_str(),
                    item: withheld.item.raw(),
                    recording: withheld.recording.map(&recording).transpose()?,
                }),
                None => None,
            };
            let evidence = StoredEvidence {
                evidence: &decision.evidence,
                withheld,
            };
            let appearance = match out.appearance {
                Some(Ref::Row(row)) => Some(row.raw()),
                Some(Ref::New(at)) => Some(appearance_rows.get(at).copied().ok_or_else(missing)?),
                None => None,
            };
            connection
                .prepare_cached(
                    "INSERT INTO identity_decision
                       (action, source_item_id, method, resolver_version, normalizer_version,
                        score, runner_up_gap, penalty_vector_json, evidence_json, needs_review,
                        actor_kind, decided_at_ms, rev)
                     VALUES ('bind', ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, 'resolver', ?10, ?11)",
                )?
                .execute((
                    out.item.raw(),
                    decision.method.as_str(),
                    self.resolver,
                    NORMALIZER_VERSION,
                    decision.score,
                    decision.runner_up_gap,
                    decision
                        .penalties
                        .as_ref()
                        .map(serde_json::to_string)
                        .transpose()?,
                    serde_json::to_string(&evidence)?,
                    decision.needs_review,
                    now_ms,
                    rev,
                ))?;
            let decided = connection.last_insert_rowid();
            let superseded: Option<i64> = connection
                .prepare_cached(
                    "SELECT id FROM assignment
                     WHERE source_item_id = ?1 AND superseded_at_ms IS NULL",
                )?
                .query_row([out.item.raw()], |row| row.get(0))
                .optional()?;
            if let Some(old) = superseded {
                connection
                    .prepare_cached(
                        "UPDATE assignment SET superseded_at_ms = ?2, rev = ?3 WHERE id = ?1",
                    )?
                    .execute((old, now_ms, rev))?;
            }
            connection
                .prepare_cached(
                    "INSERT INTO assignment
                       (source_item_id, recording_id, appearance_id, decision_id,
                        effective_from_ms, rev)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?
                .execute((out.item.raw(), bound, appearance, decided, now_ms, rev))?;
            if let Some(old) = superseded {
                connection
                    .prepare_cached("UPDATE assignment SET superseded_by_id = ?2 WHERE id = ?1")?
                    .execute((old, connection.last_insert_rowid()))?;
            }
            let effective_recording = resolved_successors
                .get(&bound)
                .map_or(bound, |(_, target)| *target);
            connection
                .prepare_cached(
                    "UPDATE source_item SET current_recording_id = ?2, rev = ?3 WHERE id = ?1",
                )?
                .execute((out.item.raw(), effective_recording, rev))?;
            done.assignments += 1;
        }

        // Keep source_item.current_recording_id aligned for all items (files
        // and imported subjects) when successors change without replacing an
        // item's assignment row (e.g. manual recording merge).
        if self.successors_changed {
            connection.execute(
                "UPDATE source_item
                 SET current_recording_id = (
                   SELECT coalesce(s.successor_id, a.recording_id)
                   FROM assignment a
                   LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
                   WHERE a.source_item_id = source_item.id AND a.superseded_at_ms IS NULL
                 ),
                 rev = ?1
                 WHERE EXISTS (
                   SELECT 1 FROM assignment a
                   LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
                   WHERE a.source_item_id = source_item.id AND a.superseded_at_ms IS NULL
                     AND source_item.current_recording_id
                         IS NOT coalesce(s.successor_id, a.recording_id)
                 )",
                [rev],
            )?;
        }

        // Maintain immutable origin memory and mutable emptied memory.
        let after_live = live_entity_members(connection)?;
        let mut ins_origin = connection.prepare_cached(
            "INSERT OR IGNORE INTO entity_origin_memory (entity_id, source_item_id, rev)
             VALUES (?1, ?2, ?3)",
        )?;
        for entity in created_entities {
            for item in after_live.get(&entity).into_iter().flatten() {
                ins_origin.execute((entity.raw(), item.raw(), rev))?;
            }
        }
        let mut del_emptied =
            connection.prepare_cached("DELETE FROM entity_emptied_memory WHERE entity_id = ?1")?;
        let mut ins_emptied = connection.prepare_cached(
            "INSERT OR IGNORE INTO entity_emptied_memory (entity_id, source_item_id, rev)
             VALUES (?1, ?2, ?3)",
        )?;
        for &entity in self
            .emptied_entities
            .iter()
            .filter(|e| after_live.contains_key(*e))
        {
            del_emptied.execute([entity.raw()])?;
        }
        for (entity, departed, replace) in self
            .before_live
            .iter()
            .filter(|(e, d)| !after_live.contains_key(*e) && !d.is_empty())
            .map(|(e, d)| (*e, d, true))
            .chain(
                self.unrecorded_empties
                    .iter()
                    .filter(|(e, d)| {
                        !after_live.contains_key(*e)
                            && !self.before_live.contains_key(*e)
                            && !d.is_empty()
                    })
                    .map(|(e, d)| (*e, d, false)),
            )
        {
            if replace {
                del_emptied.execute([entity.raw()])?;
            }
            for item in departed {
                ins_emptied.execute((entity.raw(), item.raw(), rev))?;
            }
        }

        connection.execute(
            "DELETE FROM library_setting WHERE key = ?1",
            [PENDING_SETTING],
        )?;
        if self.versions {
            connection.execute(
                "INSERT INTO library_setting (key, value_json, rev) VALUES (?1, ?2, ?3)
                 ON CONFLICT (key) DO UPDATE SET value_json = excluded.value_json, rev = excluded.rev",
                (VERSIONS_SETTING, versions(self.resolver), rev),
            )?;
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
            || self.group_shows.iter().any(|&dirty| dirty)
        {
            touched |= InvalidationSet::METADATA;
        }
        if !touched.is_empty() {
            write.touch(touched);
        }
        // Plans that only rekey artist_key do not affect heard_artist (which
        // matches on folded display names), so only visible changes advance
        // history_input_revision.
        if changes_shown {
            write.advance_history_input_revision();
        }
        Ok(done)
    }
}

/// Removes the mark that a resolution is owed, in the write's transaction.
pub(crate) fn settle_pending_in(write: &Write<'_>) -> Result<(), Error> {
    write.connection().execute(
        "DELETE FROM library_setting WHERE key = ?1",
        [PENDING_SETTING],
    )?;
    Ok(())
}

/// Whether anything is waiting on the resolver.
pub(crate) fn owes_resolution(connection: &Connection) -> Result<bool, Error> {
    let stored: Text = connection
        .query_row(
            "SELECT value_json FROM library_setting WHERE key = ?1",
            [VERSIONS_SETTING],
            |row| row.get(0),
        )
        .optional()?;
    if stored.is_some_and(|stored| stored != versions(RESOLVER_VERSION)) {
        return Ok(true);
    }
    let pending: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM library_setting WHERE key = ?1)",
        [PENDING_SETTING],
        |row| row.get(0),
    )?;
    if pending {
        return Ok(true);
    }
    Ok(connection.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM source_item si JOIN source_item_revision sr ON sr.id = si.current_revision_id
           WHERE sr.audio_asset_id IS NOT NULL AND si.retired_at_ms IS NULL
             AND si.current_recording_id IS NULL)",
        [],
        |row| row.get(0),
    )?)
}

impl LibraryStore {
    /// Reads the library as the resolver sees it.
    pub(crate) fn load(&self) -> Result<(Library, Shown), Error> {
        self.read(load)
    }

    /// Whether anything is waiting on the resolver.
    pub(crate) fn needs_resolving(&self) -> Result<bool, Error> {
        self.read(owes_resolution)
    }

    /// Resolves the whole library by the policy scans use and writes what
    /// differs, in one transaction.
    pub fn resolve(&self, request: WriteRequest) -> Result<Option<(Written, Resolved)>, Error> {
        self.resolve_with(request, None)
    }

    pub(crate) fn resolve_with(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        let mut tries = 0;
        loop {
            if let Some(cancel) = &cancel {
                cancel.check()?;
            }
            let Some(plan) = self.plan()? else {
                return self.settle_pending(request, cancel);
            };
            match self.apply_plan_with(request, plan, cancel.clone()) {
                Err(Error::PlanStale) if tries < 5 => tries += 1,
                done => return done.map(Some),
            }
        }
    }

    /// Resolves the whole library by the policy scans use and plans what differs.
    pub(crate) fn plan(&self) -> Result<Option<Plan>, Error> {
        self.plan_by(&Policy::current())
    }

    /// Resolves the whole library by a policy and plans what differs.
    pub(crate) fn plan_by(&self, policy: &Policy) -> Result<Option<Plan>, Error> {
        let (library, shown) = self.load()?;
        let resolution = ritornel_domain::resolve(&library, policy);
        let plan = Plan::new(resolution, &library, &shown, policy.version);
        Ok((!plan.is_empty()).then_some(plan))
    }

    fn settle_pending(
        &self,
        request: WriteRequest,
        cancel: Option<crate::JobCancel>,
    ) -> Result<Option<(Written, Resolved)>, Error> {
        let pending: bool = self.read(|connection| {
            Ok(connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM library_setting WHERE key = ?1)",
                [PENDING_SETTING],
                |row| row.get(0),
            )?)
        })?;
        if !pending {
            return Ok(None);
        }
        let written = self.write_guarded(request, cancel, |write| {
            settle_pending_in(write)?;
            Ok(serde_json::to_string(&Resolved::default())?)
        })?;
        Ok(Some((written, Resolved::default())))
    }

    #[cfg(test)]
    pub(crate) fn apply_plan(
        &self,
        request: WriteRequest,
        plan: Plan,
    ) -> Result<(Written, Resolved), Error> {
        self.apply_plan_with(request, plan, None)
    }

    fn apply_plan_with(
        &self,
        request: WriteRequest,
        plan: Plan,
        cancel: Option<crate::JobCancel>,
    ) -> Result<(Written, Resolved), Error> {
        let written = self.write_guarded(request, cancel, move |write| {
            let shown = plan.changes_shown();
            let resolved = plan.apply(write)?;
            if !shown {
                write.changes_nothing_shown();
            }
            Ok(serde_json::to_string(&resolved)?)
        })?;
        let resolved = serde_json::from_str(&written.result_json)?;
        Ok((written, resolved))
    }

    /// Clears every derived display column on live catalog rows and the search
    /// index, then re-projects the whole catalog from claims, curation
    /// decisions, and durable keys in one transaction.
    pub fn rebuild_display(&self, request: WriteRequest) -> Result<(Written, Resolved), Error> {
        let written = self.write(request, move |write| {
            let connection = write.connection();
            let rev = write.rev();
            let policy = Policy::current();

            // Migrate any stale earlier-normaliser artist keys BEFORE wiping
            // display columns, so unreached rows still have their stored
            // display_name for safe rekeying.
            {
                let (library, mut shown) = load_in(connection)?;
                let has_stale = library.artist_keys_by.is_some()
                    || library.artist_keys.iter().any(|entry| {
                        entry.kind == ArtistKeyKind::Name
                            && entry.normalizer_version != Some(NORMALIZER_VERSION)
                    });
                if has_stale {
                    shown.revision = rev - 1;
                    let resolution = ritornel_domain::resolve(&library, &policy);
                    let plan = Plan::new(resolution, &library, &shown, policy.version);
                    if !plan.is_empty() {
                        plan.apply(write)?;
                    }
                }
            }

            let live_apps = "SELECT a.appearance_id
                FROM assignment a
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
                 JOIN entity_successor s ON s.entity_id = ta.release_id
                 WHERE ta.id IN ({live_apps})"
            );
            let live_credits = format!(
                "SELECT ta.display_artist_credit_id FROM track_appearance ta
                 WHERE ta.id IN ({live_apps})
                 UNION
                 SELECT rel.display_artist_credit_id FROM release rel
                 WHERE rel.id IN ({live_rels})"
            );
            connection.execute(
                &format!(
                    "UPDATE artist
                     SET display_name = NULL, display_sort_name = NULL, match_name = NULL, rev = ?1
                     WHERE id IN (
                       SELECT acn.artist_id FROM artist_credit_name acn
                       WHERE acn.artist_credit_id IN ({live_credits})
                       UNION
                       SELECT s.successor_id FROM entity_successor s
                       JOIN artist_credit_name acn ON acn.artist_id = s.entity_id
                       WHERE acn.artist_credit_id IN ({live_credits})
                     )"
                ),
                [rev],
            )?;
            connection.execute(
                "UPDATE recording
                 SET display_title = NULL, display_artist_credit_id = NULL, rev = ?1
                 WHERE EXISTS (
                   SELECT 1 FROM assignment a
                   JOIN source_item si ON si.id = a.source_item_id
                   JOIN source_item_revision sr ON sr.id = si.current_revision_id
                   LEFT JOIN entity_successor s ON s.entity_id = a.recording_id
                   WHERE a.superseded_at_ms IS NULL
                     AND si.item_kind = 'file'
                     AND si.retired_at_ms IS NULL
                     AND sr.audio_asset_id IS NOT NULL
                     AND coalesce(s.successor_id, a.recording_id) = recording.id
                 )",
                [rev],
            )?;
            connection.execute(
                &format!(
                    "UPDATE release_group
                     SET display_primary_type = NULL, display_secondary_types_json = '[]',
                         display_first_date = NULL, display_first_year = NULL,
                         display_release_id = NULL, presentation = NULL, rev = ?1
                     WHERE id IN (
                       SELECT release_group_id FROM release WHERE id IN ({live_rels})
                     )"
                ),
                [rev],
            )?;
            connection.execute(
                &format!(
                    "UPDATE release
                     SET display_title = NULL, display_artist_credit_id = NULL,
                         display_date = NULL, display_year = NULL,
                         display_picture_id = NULL, rev = ?1
                     WHERE id IN ({live_rels})"
                ),
                [rev],
            )?;
            connection.execute(
                &format!(
                    "UPDATE track_appearance
                     SET display_title = NULL, display_artist_credit_id = NULL,
                         display_disc_number = NULL, display_track_number = NULL,
                         display_duration_ms = NULL, display_added_at_ms = NULL, rev = ?1
                     WHERE id IN ({live_apps})"
                ),
                [rev],
            )?;
            connection.execute("DELETE FROM search_text", [])?;

            let (library, mut shown) = load_in(connection)?;
            shown.revision = rev - 1;
            let resolution = ritornel_domain::resolve(&library, &policy);
            let plan = Plan::new(resolution, &library, &shown, policy.version);
            let resolved = plan.apply(write)?;
            write.advance_history_input_revision();
            Ok(serde_json::to_string(&resolved)?)
        })?;
        let resolved = serde_json::from_str(&written.result_json)?;
        Ok((written, resolved))
    }
}
