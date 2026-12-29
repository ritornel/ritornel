//! Resident in-RAM catalog state, snapshot hydration, incremental sync, and
//! post-commit state application.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use ritornel_audio::gain::GainTags;
use ritornel_domain::key::{
    ArtistIdKey, AudioAssetKey, CreditKey, EntityKey, ImageKey, RecordingKey, ReleaseGroupKey,
    ReleaseKey, SourceItemKey, TrackKey,
};
use ritornel_domain::library::{
    ArtistKeyKind, Current, ExistingArtistKey, ExistingCredit, ExistingGroup, ExistingRelease,
    Item, Kind, Library, Method, Ref, follow_merge,
};
use ritornel_domain::payload::Payload;
use ritornel_domain::{Claim, EXTRACTOR_VERSION, Facts, NORMALIZER_VERSION, Policy, extract};
use ritornel_store::CatalogDurableDelta;
use rusqlite::{Connection, OptionalExtension};

use super::plan::CommittedPatch;
use super::{Text, Which, rows, watermarks};
use crate::Error;
use crate::artist_ids::ArtistReader;
use crate::reconciliation::{self, CreditCache, EvidenceMark, evidence_mark};
use crate::scan_store::VERSIONS_SETTING;
use crate::walk::folder_of;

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
/// Cached display columns of a `track` row:
/// `(title, artist_credit_id, disc_number, track_number, duration_ms, added_at_ms)`.
type AppearanceShown = (
    Text,
    Option<CreditKey>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
    Option<i64>,
);

#[derive(Debug, Clone)]
pub struct FactsUpsert {
    pub revision_id: i64,
    pub claims_json: String,
    pub(super) gain: Option<GainTags>,
    pub has_mbid: bool,
    pub has_original_date_year: bool,
}

fn has_year_prefix(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 4
        && matches!(bytes.first(), Some(b'1' | b'2'))
        && bytes
            .get(1..4)
            .is_some_and(|r| r.iter().all(u8::is_ascii_digit))
}

pub fn facts_upsert(revision_id: i64, claims: &[Claim]) -> Result<FactsUpsert, Error> {
    let has_mbid = claims
        .iter()
        .any(|c| c.identifier && c.name.starts_with("mb_"));
    let has_original_date_year = claims
        .iter()
        .any(|c| !c.identifier && c.name == "original_date" && has_year_prefix(&c.value));
    Ok(FactsUpsert {
        revision_id,
        gain: None,
        claims_json: serde_json::to_string(claims)?,
        has_mbid,
        has_original_date_year,
    })
}

fn extract_from_payload(payload_json: &str) -> Result<(Vec<Claim>, GainTags), Error> {
    let payload: Payload = serde_json::from_str(payload_json)?;
    Ok((
        extract(&payload),
        crate::replay_gain::from_payload(&payload),
    ))
}

/// Reads extracted claims for `revision_id` from `source_item_facts`, falling
/// back to extracting from `source_item_revision.payload_zstd` if stale/missing.
pub fn claims_for_revision(connection: &Connection, revision_id: i64) -> Result<Vec<Claim>, Error> {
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
        .prepare_cached(
            "SELECT CAST(zstd_decompress(payload_zstd) AS TEXT)
             FROM source_item_revision WHERE id = ?1",
        )?
        .query_row([revision_id], |row| row.get(0))
        .optional()?;
    match payload {
        Some(json) if json.trim() == "{}" => match cached {
            Some((_, saved)) => Ok(serde_json::from_str(&saved)?),
            None => Ok(Vec::new()),
        },
        Some(json) => Ok(extract_from_payload(&json)?.0),
        None => Ok(Vec::new()),
    }
}

test_helper! {
    /// What the derived catalog rows show now, for [`super::plan::Plan`] to diff against.
    #[derive(Debug, Default, Clone)]
    struct Shown {
        pub(super) artists: HashMap<ArtistIdKey, (Text, Text, Text)>,
        pub(super) live_artists: HashSet<ArtistIdKey>,
        pub(super) recordings: HashMap<RecordingKey, (Text, Option<CreditKey>)>,
        pub(super) groups: HashMap<ReleaseGroupKey, GroupShown>,
        pub(super) releases: HashMap<ReleaseKey, ReleaseShown>,
        pub(super) appearances: HashMap<TrackKey, AppearanceShown>,
        pub(crate) successors: HashMap<EntityKey, EntityKey>,
        pub(super) live_members: HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>,
        pub(super) stale_projected: Vec<(Kind, EntityKey)>,
        pub(super) unrecorded_empties: HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>,
        pub(super) disagreed_releases: HashSet<ReleaseKey>,
        pub(super) search: HashMap<TrackKey, (String, String, String)>,
        pub(super) versions: Text,
        pub(super) derived_schema_version: i64,
        pub(super) normalizer_version: i64,
        pub(super) revision: i64,
        pub(crate) catalog_revision: i64,
        pub(crate) projected_catalog_revision: i64,
    }
}

impl Shown {
    pub(crate) fn resolver_policy(&self) -> Policy {
        self.versions
            .as_deref()
            .and_then(|v| serde_json::from_str::<serde_json::Value>(v).ok())
            .and_then(|v| v.get("resolver")?.as_i64())
            .and_then(Policy::of_version)
            .unwrap_or_else(Policy::current)
    }
}

pub(super) type EntityMembers = HashMap<(Kind, EntityKey), BTreeSet<SourceItemKey>>;

/// Fails once what is under way is to end.
pub(super) type Check<'a> = &'a dyn Fn() -> Result<(), Error>;

/// Shared item + cover + facts loader for full hydration, incremental durable
/// sync, and the files of one release.
fn load_items(
    connection: &Connection,
    which: Which<'_>,
    cached_facts: Option<&HashMap<i64, (i64, String)>>,
    pending_facts: &mut Vec<FactsUpsert>,
    check: Check<'_>,
) -> Result<Vec<Item>, Error> {
    let (condition, param) = which.condition()?;
    // A corrected image can change the cover of another source. Reload all
    // candidates of each affected item during incremental sync.
    let condition = match which {
        Which::Since(Some(_)) => format!(
            "({condition} OR (
                si.retired_at_ms IS NULL AND si.current_revision_id IN (
                    SELECT ri.revision_id FROM revision_image ri
                    JOIN image i ON i.id = ri.image_id WHERE i.rev > ?1
                )
            ))"
        ),
        _ => condition.to_owned(),
    };
    let mut item_stmt = connection.prepare_cached(&format!(
        "SELECT si.id, si.source_id, si.provider_key, si.current_revision_id,
                sr.audio_asset_id, coalesce(aa.lossless, 0),
                si.retired_at_ms IS NOT NULL, si.first_seen_at_ms
         FROM source_item si
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         WHERE si.item_kind = 'file' AND {condition}
         ORDER BY si.first_seen_at_ms, si.id"
    ))?;
    let raw_items: Vec<_> = item_stmt
        .query_map([&param], |row| {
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
    let types = crate::media::COVER_TYPES;
    let mut cover_stmt = connection.prepare_cached(&format!(
        "SELECT si.id, rp.image_id, rp.source_kind = 'embedded', rp.picture_type
         FROM revision_image rp
         JOIN image img ON img.id = rp.image_id
         JOIN source_item si ON si.current_revision_id = rp.revision_id
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         WHERE si.item_kind = 'file' AND {condition}
           AND img.size_bytes > 0 AND img.width > 0 AND img.height > 0
           AND lower(img.mime_type) IN ({types})
         ORDER BY si.id, rp.position"
    ))?;
    for row in cover_stmt.query_map([&param], |row| {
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

    // Facts whose ReplayGain is unread are extracted again, which reads it.
    let mut facts_stmt = connection.prepare_cached(
        "SELECT iif(gain_read, extractor_version, 0), claims_json
         FROM source_item_facts WHERE revision_id = ?1",
    )?;
    let mut payload_stmt = connection.prepare_cached(
        "SELECT CAST(zstd_decompress(payload_zstd) AS TEXT)
                     FROM source_item_revision WHERE id = ?1",
    )?;
    let mut items = Vec::with_capacity(raw_items.len());
    for (id, source, path, rev_id, audio, lossless, retired, first_seen_ms) in raw_items {
        check()?;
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
                    let (claims, gain) = if json.trim() == "{}" {
                        let claims = match &cached {
                            Some((_, saved)) => serde_json::from_str(saved)?,
                            None => Vec::new(),
                        };
                        (claims, GainTags::default())
                    } else {
                        extract_from_payload(&json)?
                    };
                    let mut upsert = facts_upsert(rev_id, &claims)?;
                    upsert.gain = Some(gain);
                    pending_facts.push(upsert);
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
    let loaded = load_snapshot(connection, &|| Ok(()))?;
    Ok((loaded.library, loaded.shown))
}

/// These files alone, by their rows, with the corrections made to their tags.
/// They are as in the whole library, and nothing else is.
pub(crate) fn load_files(connection: &Connection, files: &BTreeSet<i64>) -> Result<Library, Error> {
    if files.is_empty() {
        return Ok(Library::default());
    }
    let mut library = Library {
        items: load_items(
            connection,
            Which::Only(files),
            None,
            &mut Vec::new(),
            &|| Ok(()),
        )?,
        ..Library::default()
    };
    let decisions = load_raw_curation(connection)?;
    let (library_of, undone) = (&mut library, HashSet::new());
    crate::curation_store::apply_active_decision_rows(library_of, decisions, &undone, None)?;
    Ok(library)
}

fn load_snapshot(connection: &Connection, check: Check<'_>) -> Result<LoadedSnapshot, Error> {
    let mut library = Library::default();
    let mut shown = Shown::default();
    let mut pending_facts = Vec::new();

    let cached_facts: HashMap<i64, (i64, String)> = rows(
        connection,
        "SELECT revision_id, iif(gain_read, extractor_version, 0), claims_json
         FROM source_item_facts",
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                (r.get::<_, i64>(1)?, r.get::<_, String>(2)?),
            ))
        },
    )?
    .into_iter()
    .collect();

    check()?;
    shown.successors = rows(
        connection,
        "SELECT entity_id, successor_id FROM entity_successor",
        |r| {
            Ok((
                EntityKey::from_raw(r.get(0)?),
                EntityKey::from_raw(r.get(1)?),
            ))
        },
    )?
    .into_iter()
    .collect();

    let wm = watermarks(connection)?;
    let mut current: HashMap<SourceItemKey, Current> = HashMap::new();
    let mut placement_groups: HashMap<ReleaseKey, ReleaseGroupKey> = HashMap::new();
    let mut disagreed_releases: HashSet<ReleaseKey> = HashSet::new();
    let mut placement_apps: Vec<(TrackKey, RecordingKey, Option<ReleaseKey>)> = Vec::new();
    let mut retired_at_by_item: HashMap<SourceItemKey, i64> = HashMap::new();
    let mut placement_stmt = connection.prepare(
        "SELECT a.source_item_id, a.recording_id, a.track_id, a.release_id, a.release_group_id,
                a.method, a.by_user, a.needs_review, a.across_albums,
                si.item_kind, si.retired_at_ms, coalesce(lr.catalog_revision, 0)
         FROM placement a
         JOIN source_item si ON si.id = a.source_item_id
         LEFT JOIN library_revision lr ON lr.rev = si.rev
         ORDER BY (si.item_kind = 'file' AND si.retired_at_ms IS NULL) DESC,
                  a.rev DESC, a.source_item_id ASC",
    )?;
    let mut placement_rows = placement_stmt.query([])?;
    while let Some(r) = placement_rows.next()? {
        let item = SourceItemKey::from_raw(r.get(0)?);
        let recording = RecordingKey::from_raw(r.get(1)?);
        let appearance = r.get::<_, Option<i64>>(2)?.map(TrackKey::from_raw);
        let release = r.get::<_, Option<i64>>(3)?.map(ReleaseKey::from_raw);
        let release_group = r.get::<_, Option<i64>>(4)?.map(ReleaseGroupKey::from_raw);
        if let (Some(rel), Some(grp)) = (release, release_group)
            && *placement_groups.entry(rel).or_insert(grp) != grp
        {
            disagreed_releases.insert(rel);
        }
        if let Some(app) = appearance {
            placement_apps.push((app, recording, release));
        }
        check()?;
        if r.get::<_, String>(9)? != "file" {
            continue;
        }
        if let Some(at) = r.get::<_, Option<i64>>(10)? {
            let si_cat_rev: i64 = r.get(11)?;
            if wm.projected_catalog_rev == 0 || si_cat_rev <= wm.projected_catalog_rev {
                retired_at_by_item.insert(item, at);
            }
        }
        let method = r.get::<_, String>(5)?;
        current.insert(
            item,
            Current {
                recording,
                appearance,
                release,
                release_group,
                method: Method::parse(&method).ok_or(Error::Corrupt("a decision's method"))?,
                by_user: r.get(6)?,
                needs_review: r.get(7)?,
                across_albums: r.get(8)?,
            },
        );
    }
    drop(placement_rows);
    drop(placement_stmt);

    library.items = load_items(
        connection,
        Which::Since(None),
        Some(&cached_facts),
        &mut pending_facts,
        check,
    )?;
    for item in &mut library.items {
        item.current = current.get(&item.id).copied();
    }
    let mut base_facts = HashMap::new();

    shown.recordings = rows(
        connection,
        "SELECT id, display_title, display_artist_credit_id FROM recording",
        |r| {
            Ok((
                RecordingKey::from_raw(r.get(0)?),
                (
                    r.get(1)?,
                    r.get::<_, Option<i64>>(2)?.map(CreditKey::from_raw),
                ),
            ))
        },
    )?
    .into_iter()
    .collect();
    check()?;
    let mut projected_live = Vec::new();
    for (id, rec, rel, disp, live) in rows(
        connection,
        "SELECT id, recording_id, release_id, display_title, display_artist_credit_id,
                display_disc_number, display_track_number, display_duration_ms, display_added_at_ms,
                (filed_title IS NOT NULL OR listed <> 0)
         FROM track",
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
                r.get::<_, bool>(9)?,
            ))
        },
    )? {
        library.appearances.insert(id, (rec, rel));
        shown.appearances.insert(id, disp);
        if live {
            projected_live.push((Kind::TrackAppearance, EntityKey::from_raw(id.raw())));
        }
    }
    for (id, group, disp, live) in rows(
        connection,
        "SELECT id, release_group_id, display_title, display_artist_credit_id,
                display_date, display_year, display_image_id,
                (tile_key IS NOT NULL OR listed <> 0)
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
                r.get::<_, bool>(7)?,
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
        if live {
            projected_live.push((Kind::Release, EntityKey::from_raw(id.raw())));
        }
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
    for (app, rec, rel) in placement_apps {
        library.appearances.entry(app).or_insert((rec, rel));
    }
    for (&rel, &grp) in &placement_groups {
        let ex = library.releases.entry(rel).or_insert(ExistingRelease {
            chosen_group: None,
            group: grp,
        });
        if ex.group != grp {
            disagreed_releases.insert(rel);
            ex.group = grp;
        }
        library.groups.entry(grp).or_default();
    }
    shown.disagreed_releases = disagreed_releases;

    let (derived_schema_version, normalizer_version): (i64, i64) = connection.query_row(
        "SELECT derived_schema_version, normalizer_version FROM library_meta WHERE id = 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    library.artist_keys_by =
        (normalizer_version != NORMALIZER_VERSION).then_some(normalizer_version);
    shown.derived_schema_version = derived_schema_version;
    shown.normalizer_version = normalizer_version;
    shown.artists = rows(
        connection,
        "SELECT id, display_name, display_sort_name, match_name FROM artist ORDER BY id",
        |r| {
            Ok((
                ArtistIdKey::from_raw(r.get(0)?),
                (r.get(1)?, r.get(2)?, r.get(3)?),
            ))
        },
    )?
    .into_iter()
    .collect();
    shown.live_artists = rows(
        connection,
        "SELECT id FROM artist WHERE listed <> 0 OR filed_name IS NOT NULL",
        |r| Ok(ArtistIdKey::from_raw(r.get(0)?)),
    )?
    .into_iter()
    .collect();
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
    check()?;
    let raw_curation = load_raw_curation(connection)?;
    crate::curation_store::apply_active_decision_rows(
        &mut library,
        raw_curation.clone(),
        &HashSet::new(),
        Some(&mut base_facts),
    )?;

    let ek = EntityKey::from_raw;
    let mut live_members: EntityMembers = HashMap::new();
    let mut retired_slots = Vec::new();
    for (&item, cur) in &current {
        let r_eff = cur.release.map(|r| {
            if !shown.successors.is_empty() {
                ReleaseKey::from_raw(follow_merge(&shown.successors, ek(r.raw())).raw())
            } else if library
                .emptied_memory
                .contains_key(&(Kind::Release, ek(r.raw())))
            {
                follow_merge(&library.release_merges, r)
            } else {
                r
            }
        });
        let g_eff = r_eff.and_then(|r| {
            shown
                .releases
                .get(&r)
                .map(|x| x.0)
                .or_else(|| placement_groups.get(&r).copied())
                .or_else(|| library.releases.get(&r).and_then(|e| e.chosen_group))
        });
        let slots = [
            Some((Kind::Recording, ek(cur.recording.raw()))),
            cur.appearance
                .map(|id| (Kind::TrackAppearance, ek(id.raw()))),
            r_eff.map(|id| (Kind::Release, ek(id.raw()))),
            g_eff.map(|id| (Kind::ReleaseGroup, ek(id.raw()))),
        ];
        if let Some(&at) = retired_at_by_item.get(&item) {
            retired_slots.push((item, at, slots));
        } else {
            for key in slots.into_iter().flatten() {
                live_members.entry(key).or_default().insert(item);
            }
        }
    }
    // Entities already emptied before wipe stay out of before_live.
    live_members.retain(|key, _| !library.emptied_memory.contains_key(key));
    let mut unrecorded: HashMap<(Kind, EntityKey), (i64, BTreeSet<SourceItemKey>)> = HashMap::new();
    for (item, retired_at, slots) in retired_slots {
        for key in slots.into_iter().flatten() {
            if !live_members.contains_key(&key) && !library.emptied_memory.contains_key(&key) {
                let e = unrecorded
                    .entry(key)
                    .or_insert_with(|| (retired_at, BTreeSet::new()));
                if retired_at > e.0 {
                    e.0 = retired_at;
                    e.1.clear();
                }
                if retired_at == e.0 {
                    e.1.insert(item);
                }
            }
        }
    }
    shown.live_members = live_members;
    shown.unrecorded_empties = unrecorded.into_iter().map(|(k, (_, s))| (k, s)).collect();
    projected_live.retain(|key| !shown.live_members.contains_key(key));
    shown.stale_projected = projected_live;

    shown.search = rows(
        connection,
        "SELECT rowid, title, artist, album FROM search_text",
        |r| {
            Ok((
                TrackKey::from_raw(r.get(0)?),
                (
                    r.get::<_, Text>(1)?.unwrap_or_default(),
                    r.get::<_, Text>(2)?.unwrap_or_default(),
                    r.get::<_, Text>(3)?.unwrap_or_default(),
                ),
            ))
        },
    )?
    .into_iter()
    .collect();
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

pub(crate) struct ResidentCatalog {
    pub(crate) library: Library,
    pub(crate) shown: Shown,
    pub(crate) base_facts: HashMap<SourceItemKey, Facts>,
    pub(super) pending_facts: Vec<FactsUpsert>,
    pub(crate) raw_curation: Vec<(i64, String, String)>,
    item_pos: HashMap<SourceItemKey, usize>,
    pub(super) hydrated_rev: i64,
    pub(super) projected_catalog_rev: i64,
    artists: ArtistReader,
    credits: CreditCache,
    evidence: EvidenceMark,
    /// Whether the last projection resolved just this `library`, and left all of it as it
    /// was. Nothing else goes into [`ritornel_domain::resolve()`] but the policy, which is
    /// one for each build, so to resolve it again gives what is shown already.
    pub(crate) is_resolved: bool,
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

fn clear_answer_ledger(library: &mut Library, base_facts: &HashMap<SourceItemKey, Facts>) {
    for item in &mut library.items {
        if !item.held.is_empty() {
            if let Some(base) = base_facts.get(&item.id) {
                item.facts = base.clone();
            }
            item.held.clear();
        }
    }
    library.answer_joins.clear();
    library.answered.clear();
    library.disc_sets.clear();
    library.noes = Default::default();
    library.artist_merges.clear();
    library.recording_merges.clear();
    library.release_merges.clear();
    library.track_merges.clear();
}

/// Takes away the disc sets that have any of these files, with what they say of theirs,
/// as an answer about the files does.
pub(crate) fn without_sets_of(
    library: &mut Library,
    base_facts: &HashMap<SourceItemKey, Facts>,
    answered: &HashSet<SourceItemKey>,
) {
    let mut gone = HashSet::new();
    library.disc_sets.retain(|set| {
        let files = || set.discs.iter().flat_map(|(_, files)| files);
        let is_answered = files().any(|file| answered.contains(file));
        if is_answered {
            gone.extend(files().copied());
        }
        !is_answered
    });
    for item in &mut library.items {
        if gone.contains(&item.id) {
            if let Some(base) = base_facts.get(&item.id) {
                item.facts = base.clone();
            }
            item.held.clear();
        }
    }
}

/// Resets answer-ledger curation (`confirm`, `decline`, `stop_asking`,
/// `keep_apart`, `entity_merge`) and the disc sets that go by it on a `Library`,
/// omitting decision IDs in `undone`.
pub(crate) fn reset_answers_for_undo(
    library: &mut Library,
    base_facts: &HashMap<SourceItemKey, Facts>,
    raw_curation: &[(i64, String, String)],
    undone: &HashSet<i64>,
) -> Result<(), Error> {
    clear_answer_ledger(library, base_facts);
    let answer_rows: Vec<(i64, String, String)> = raw_curation
        .iter()
        .filter(|(_, k, _)| {
            matches!(
                k.as_str(),
                "confirm" | "decline" | "stop_asking" | "keep_apart" | "entity_merge" | "disc_set"
            )
        })
        .cloned()
        .collect();
    crate::curation_store::apply_active_decision_rows(library, answer_rows, undone, None)
}

impl ResidentCatalog {
    pub(super) fn hydrate(
        store: &ritornel_store::LibraryStore,
        artists: ArtistReader,
        check: Check<'_>,
    ) -> Result<Self, Error> {
        let mut credits = CreditCache::default();
        let (loaded, evidence) = store.read_snapshot(|connection| {
            let mut loaded = load_snapshot(connection, check)?;
            reconciliation::load(connection, artists, &mut credits, &mut loaded.library)?;
            Ok((loaded, evidence_mark(connection)?))
        })?;
        let item_pos = loaded
            .library
            .items
            .iter()
            .enumerate()
            .map(|(idx, it)| (it.id, idx))
            .collect();
        let hydrated_rev = loaded.shown.revision;
        let projected_catalog_rev = loaded.shown.projected_catalog_revision;
        Ok(Self {
            library: loaded.library,
            shown: loaded.shown,
            base_facts: loaded.base_facts,
            pending_facts: loaded.pending_facts,
            raw_curation: loaded.raw_curation,
            item_pos,
            hydrated_rev,
            projected_catalog_rev,
            artists,
            credits,
            evidence,
            is_resolved: false,
        })
    }

    /// Reads again what the releases are matched to, where any of that changed. The
    /// catalog's own revision says nothing of it.
    fn sync_evidence(&mut self, store: &ritornel_store::LibraryStore) -> Result<(), Error> {
        let mark = store.read(evidence_mark)?;
        if mark == self.evidence {
            return Ok(());
        }
        let was_resolved = std::mem::take(&mut self.is_resolved);
        let (artists, credits, library) = (self.artists, &mut self.credits, &mut self.library);
        let matched = std::mem::take(&mut library.matched);
        let credited = std::mem::take(&mut library.credited);
        self.evidence = store.read_snapshot(|connection| {
            reconciliation::load(connection, artists, credits, library)?;
            evidence_mark(connection)
        })?;
        // The mark moves with each projection, too.
        self.is_resolved =
            was_resolved && matched == library.matched && credited == library.credited;
        Ok(())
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
        clear_answer_ledger(&mut self.library, &self.base_facts);
        self.base_facts.clear();
        self.library.edits.clear();
        self.library.exclusions.clear();
        self.library.aliases.clear();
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
            Some(&mut self.base_facts),
        )
    }

    /// Incrementally syncs committed durable writes since `self.hydrated_rev`.
    ///
    /// Returns `(catalog_rev, projected_catalog_rev, rehydrated)`. Where `check` fails,
    /// this stays as it was, and the next sync reads it all again.
    pub(super) fn sync_durable(
        &mut self,
        store: &Arc<ritornel_store::LibraryStore>,
        check: Check<'_>,
    ) -> Result<(i64, i64, bool), Error> {
        let synced = self.sync_library(store, check)?;
        self.sync_evidence(store)?;
        Ok(synced)
    }

    fn sync_library(
        &mut self,
        store: &Arc<ritornel_store::LibraryStore>,
        check: Check<'_>,
    ) -> Result<(i64, i64, bool), Error> {
        let since = self.hydrated_rev;
        let synced = store.read_snapshot(|conn| {
            // Pin the SQLite WAL snapshot FIRST, then read `write_revs_since`
            // (recorded before `transaction.commit()` with Release ordering),
            // so any commit visible in this snapshot is guaranteed to be
            // reflected in `check_*`.
            let wm = watermarks(conn)?;
            if wm.projected_catalog_rev != self.projected_catalog_rev {
                return Ok(SyncDelta::Rehydrate);
            }
            if wm.rev == since {
                return Ok(SyncDelta::Unchanged {
                    cat_rev: wm.catalog_rev,
                    proj_rev: wm.projected_catalog_rev,
                });
            }
            let (check_external, check_items, check_curation) = store.write_revs_since(since);
            if check_external {
                let stored_versions: Text = conn
                    .query_row(
                        "SELECT value_json FROM library_setting WHERE key = ?1",
                        [VERSIONS_SETTING],
                        |r| r.get(0),
                    )
                    .optional()?;
                if stored_versions != self.shown.versions {
                    return Ok(SyncDelta::Rehydrate);
                }
                let meta_vers: (i64, i64) = conn.query_row(
                    "SELECT derived_schema_version, normalizer_version
                     FROM library_meta WHERE id = 1",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?;
                if meta_vers
                    != (
                        self.shown.derived_schema_version,
                        self.shown.normalizer_version,
                    )
                {
                    return Ok(SyncDelta::Rehydrate);
                }
                let external_mutation: bool = conn.query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM placement p JOIN source_item si ON si.id = p.source_item_id
                         WHERE p.rev > ?1 AND si.item_kind = 'file'
                     )
                     OR EXISTS (SELECT 1 FROM artist_key WHERE rev > ?1)
                     OR EXISTS (SELECT 1 FROM entity_successor WHERE rev > ?1)
                     OR EXISTS (SELECT 1 FROM entity_origin_memory WHERE rev > ?1)
                     OR EXISTS (SELECT 1 FROM entity_emptied_memory WHERE rev > ?1)
                     OR EXISTS (SELECT 1 FROM source_item_facts WHERE rev > ?1)
                     OR EXISTS (
                         SELECT 1 FROM source_item si
                         JOIN source_item_revision sr ON sr.id = si.current_revision_id
                         LEFT JOIN source_item_facts f ON f.revision_id = sr.id
                         WHERE si.item_kind = 'file'
                           AND (f.revision_id IS NULL OR f.extractor_version <> ?2)
                     )",
                    (since, EXTRACTOR_VERSION),
                    |r| r.get(0),
                )?;
                if external_mutation {
                    return Ok(SyncDelta::Rehydrate);
                }
            }
            let mut new_facts = Vec::new();
            let item_updates = if check_items {
                load_items(conn, Which::Since(Some(since)), None, &mut new_facts, check)?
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
                *self = Self::hydrate(store, self.artists, check)?;
                Ok((
                    self.shown.catalog_revision,
                    self.shown.projected_catalog_revision,
                    true,
                ))
            }
            SyncDelta::Unchanged { cat_rev, proj_rev } => Ok((cat_rev, proj_rev, false)),
            SyncDelta::Incremental {
                rev,
                cat_rev,
                proj_rev,
                item_updates,
                new_facts,
                new_decisions,
            } => {
                let items_changed = !item_updates.is_empty();
                if items_changed {
                    let mut resorted = false;
                    for upd in item_updates {
                        self.base_facts.remove(&upd.id);
                        if let Some(&idx) = self.item_pos.get(&upd.id) {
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
                        self.item_pos = self
                            .library
                            .items
                            .iter()
                            .enumerate()
                            .map(|(idx, it)| (it.id, idx))
                            .collect();
                    }
                }
                self.pending_facts.extend(new_facts);

                let curation_changed = new_decisions.is_some();
                if let Some(decisions) = new_decisions {
                    self.raw_curation = decisions;
                }
                self.is_resolved &= !items_changed && !curation_changed;
                if curation_changed || (items_changed && !self.raw_curation.is_empty()) {
                    self.reset_and_apply_curation()?;
                }

                self.hydrated_rev = rev;
                self.shown.revision = rev;
                self.shown.catalog_revision = cat_rev;
                self.shown.projected_catalog_revision = proj_rev;
                Ok((cat_rev, proj_rev, false))
            }
        }
    }

    /// Advances resident RAM **only after** `commit_catalog_projection` commits.
    pub(super) fn apply_committed(
        &mut self,
        store: &ritornel_store::LibraryStore,
        synced_rev: i64,
        committed_rev: i64,
        projected_catalog_rev: i64,
        patch: CommittedPatch,
        delta: CatalogDurableDelta,
    ) {
        let res = &patch.resolution;
        // Rows that exist go before new ones, and guards go by the row that a file was on. So
        // a projection that numbers a row, or moves or empties anything, is no answer about
        // the library that it leaves. Rows are only added here.
        let rows = |of: &Library| {
            of.credits.len() + of.groups.len() + of.releases.len() + of.appearances.len()
        };
        let rows_before = rows(&self.library);
        let is_same = delta.bindings.is_empty()
            && delta.release_group_updates.is_empty()
            && delta.emptied_memory_inserts.is_empty()
            && delta.emptied_memory_deletes.is_empty()
            && delta.artist_key_inserts.is_empty()
            && delta.stale_artist_key_deletes.is_empty()
            && delta.normalizer_version.is_none();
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
        self.shown.live_artists = patch
            .artist_rows
            .iter()
            .filter(|row| !patch.resolved_successors.contains_key(row))
            .map(|&row| ArtistIdKey::from_raw(row))
            .collect();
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
        self.library.artist_keys_by = None;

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
                .entry(tid)
                .or_insert_with(|| (rec_id, release_key(o.release)));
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
            self.shown.successors.clear();
            for (&entity, &(_, target)) in &patch.resolved_successors {
                self.shown
                    .successors
                    .insert(EntityKey::from_raw(entity), EntityKey::from_raw(target));
            }
        }
        for b in &delta.bindings {
            if let Some(&idx) = self
                .item_pos
                .get(&SourceItemKey::from_raw(b.source_item_id))
                && let Some(item) = self.library.items.get_mut(idx)
                && let Some(method) = Method::parse(b.method)
            {
                item.current = Some(Current {
                    recording: RecordingKey::from_raw(b.recording_id),
                    appearance: b.appearance_id.map(TrackKey::from_raw),
                    release: b.release_id.map(ReleaseKey::from_raw),
                    release_group: b.release_group_id.map(ReleaseGroupKey::from_raw),
                    method,
                    by_user: false,
                    needs_review: b.needs_review,
                    across_albums: b.across_albums,
                });
            }
        }
        for &(rel_raw, grp_raw) in &delta.release_group_updates {
            let rel = ReleaseKey::from_raw(rel_raw);
            let grp = ReleaseGroupKey::from_raw(grp_raw);
            self.shown.disagreed_releases.remove(&rel);
            for item in &mut self.library.items {
                if let Some(current) = &mut item.current
                    && current.release == Some(rel)
                {
                    current.release_group = Some(grp);
                }
            }
            if let Some(ex) = self.library.releases.get_mut(&rel) {
                ex.group = grp;
            }
            if let Some(shown_rel) = self.shown.releases.get_mut(&rel) {
                shown_rel.0 = grp;
            }
        }

        self.shown.live_members = patch.after_live;
        self.shown.stale_projected.clear();
        self.shown.unrecorded_empties.clear();
        let push_unique = |vec: &mut Vec<SourceItemKey>, item: SourceItemKey| {
            if !vec.contains(&item) {
                vec.push(item);
            }
        };
        for (kind_str, entity_raw, item_raw) in delta.origin_memory_inserts {
            if let Some(kind) = Kind::parse_entity_kind(kind_str) {
                let key = (kind, EntityKey::from_raw(entity_raw));
                push_unique(
                    self.library.origin_memory.entry(key).or_default(),
                    SourceItemKey::from_raw(item_raw),
                );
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
                let key = (kind, EntityKey::from_raw(entity_raw));
                let entry = self
                    .library
                    .emptied_memory
                    .entry(key)
                    .or_insert_with(|| (committed_rev, Vec::new()));
                entry.0 = entry.0.max(committed_rev);
                push_unique(&mut entry.1, SourceItemKey::from_raw(item_raw));
            }
        }
        if let Some(v) = delta.versions_json {
            self.shown.versions = Some(v);
        }
        if let Some(norm) = delta.normalizer_version {
            self.shown.normalizer_version = norm;
            self.shown.derived_schema_version = ritornel_store::DERIVED_SCHEMA_VERSION;
        }
        self.pending_facts.clear();
        self.is_resolved = is_same && rows(&self.library) == rows_before;
        // Only advance `hydrated_rev` past `synced_rev` when no durable item,
        // curation (`decline`/`stop_asking`), or arbitrary write landed since
        // `synced_rev`; otherwise keep `synced_rev` so the next `sync_durable`
        // picks up the intervening write.
        let next_hydrated = if store.write_revs_since(synced_rev) == (false, false, false) {
            committed_rev
        } else {
            synced_rev
        };
        self.hydrated_rev = next_hydrated;
        self.projected_catalog_rev = projected_catalog_rev;
        self.shown.revision = next_hydrated;
        self.shown.projected_catalog_revision = projected_catalog_rev;
    }
}
