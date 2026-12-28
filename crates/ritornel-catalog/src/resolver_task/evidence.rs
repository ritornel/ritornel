//! On-demand in-RAM disc layout and album proposal cache, plus wire formatting
//! helpers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;

use ritornel_contract::{
    AlbumShape, ArtistShape, Choice, CurationList, CurationSummary, Disc, DiscFile, DiscList,
    DiscsParams, FileValue, LayoutMethod, PreviewShown, Proposal, ProposalCandidate,
    ProposalChange, ProposalEvidence,
};
use ritornel_domain::key::{ArtistIdKey, SidecarRevisionKey, SourceItemKey};
use ritornel_domain::layout::{self, AudioFile, Folder, Sidecar};
use ritornel_domain::library::Library;
use ritornel_domain::propose::{self, DiscLayout, FolderDiscs, ReplyRelease, propose};
use ritornel_domain::values::{self, ALBUM_CREDIT, Value};
use ritornel_domain::{Facts, Policy, Source};
use rusqlite::{Connection, OptionalExtension, params_from_iter};
use serde::{Deserialize, Serialize};

use super::plan::year;
use super::resident::{claims_for_revision, reset_answers_for_undo, without_sets_of};
use super::worker::{ResolverHandle, SnapState};
use super::{Which, rows, unsigned, watermarks};
use crate::curation_store::UndoPreview;
use crate::lookup_store::parse_disc_reply;
use crate::walk::folder_of;
use crate::{Catalog, Error, Id};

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
        tracks: shape.tracks,
    }
}

/// What a preview tells of albums, recordings and artists. The values and the answers
/// that an undo takes back are not among it.
pub(crate) fn preview_shown(library_revision: u64, of: values::Preview) -> PreviewShown {
    let artists = |shapes: Vec<values::ArtistShape>| {
        let shapes = shapes.into_iter().map(|shape| ArtistShape {
            name: shape.name,
            albums: shape.albums,
            tracks: shape.tracks,
        });
        shapes.collect()
    };
    PreviewShown {
        library_revision,
        now: of.now.into_iter().map(album_shape).collect(),
        after: of.after.into_iter().map(album_shape).collect(),
        artists_now: artists(of.artists_now),
        artists_after: artists(of.artists_after),
        undoes_decision_ids: Vec::new(),
        recordings_joined: of.recordings_joined,
        recordings_parted: of.recordings_parted,
        values: Vec::new(),
    }
}

/// Public ID, root name, and path for a specific set of source item IDs.
pub(crate) fn paths_of(
    connection: &Connection,
    items: impl IntoIterator<Item = i64>,
) -> Result<HashMap<i64, (Id, String, String)>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT si.public_uuid, src.name, si.provider_key
         FROM source_item si JOIN source src ON src.id = si.source_id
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
        source_item_id: file_id.into(),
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
        "album_artists" => at(&facts.album_artists),
        "album_artist_sort" => one(facts.album_artist_sort.clone()),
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

/// What previews show of each value they touch, by file, field and
/// position: the value after, and what the file says now.
type Slots<K> = BTreeMap<(K, String, u32), (Option<String>, Option<String>)>;

/// Adds to `slots` every value of an album credit's fields (`ALBUM_CREDIT`)
/// that differs between what `item` says now and after, beside those
/// already there: a value for one of them replaces all four.
fn credit_changes<K: Copy + Ord + std::hash::Hash>(
    slots: &mut Slots<K>,
    item: K,
    now: &HashMap<K, Facts>,
    after: &HashMap<K, Facts>,
) {
    for field in ALBUM_CREDIT {
        let count = |facts: &HashMap<K, Facts>| facts.get(&item).map_or(0, |f| values_of(f, field));
        for ordinal in 0..count(now).max(count(after)) {
            let read = |facts: &HashMap<K, Facts>| {
                facts.get(&item).and_then(|f| now_of(f, field, ordinal))
            };
            let (then, was) = (read(after), read(now));
            if then != was {
                slots
                    .entry((item, field.to_owned(), ordinal))
                    .or_insert((then, was));
            }
        }
    }
}

/// How many values a file says for a field.
pub(crate) fn values_of(facts: &Facts, field: &str) -> u32 {
    let count = |values: &Vec<String>| u32::try_from(values.len()).unwrap_or(u32::MAX);
    match field {
        "album_artist" => count(&facts.album_artist),
        "album_artists" => count(&facts.album_artists),
        "mb_album_artist" => count(&facts.album_artist_mbids),
        _ => u32::from(now_of(facts, field, 0).is_some()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct InRamDisc {
    pub(crate) barcodes: Vec<String>,
    pub(crate) source: i64,
    pub(crate) root: String,
    pub(crate) folder: String,
    pub(crate) disc_id: String,
    pub(crate) offsets: Vec<u64>,
    pub(crate) lead_out: u64,
    pub(crate) leading_data: u32,
    pub(crate) found_ways: Vec<(String, i64)>,
    pub(crate) provisional: bool,
    pub(crate) whole_file: bool,
    pub(crate) items: Vec<(u32, i64)>,
    /// As [`layout::Layout::gapless`] has them.
    pub(crate) gapless: Vec<i64>,
    /// As [`layout::Layout::pregap`] has it.
    pub(crate) pregap: Option<i64>,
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
pub(crate) struct EvidenceKey {
    pub(crate) catalog_rev: i64,
    pub(crate) projected_catalog_rev: i64,
    pub(crate) sidecar_rev: i64,
    pub(crate) lookup_id: i64,
    pub(crate) decision_id: i64,
}

/// How far the library is that evidence is made from. Which cover or picture of an
/// artist a listener chose is no evidence, so those decisions and what withdraws them
/// are passed over.
pub(crate) fn evidence_key(connection: &Connection) -> Result<(i64, EvidenceKey), Error> {
    Ok(connection.query_row(
        "SELECT m.rev, m.catalog_revision, m.projected_catalog_revision,
                coalesce((SELECT max(rev) FROM sidecar), 0),
                coalesce((SELECT max(id) FROM lookup_response), 0),
                coalesce((SELECT d.id FROM curation_decision d
                          LEFT JOIN curation_decision w ON w.id = d.withdraws_id
                          WHERE coalesce(w.kind, d.kind) NOT IN ('cover_choice', 'picture_choice')
                          ORDER BY d.id DESC LIMIT 1), 0)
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

#[derive(Debug, Clone)]
struct CachedFile {
    public_uuid: [u8; 16],
    source_id: i64,
    path: String,
    folder: String,
    present: bool,
    revision_id: Option<i64>,
    sectors: Option<u64>,
    /// Cached `(track_number, title)` from `FileTags` claims for `revision_id`,
    /// populated lazily only for files in folders adjacent to a sidecar.
    claims: Option<(Option<u64>, Option<String>)>,
}

#[derive(Debug, Clone)]
struct LayoutState {
    sidecar_rev: i64,
    source_names: HashMap<i64, String>,
    items: HashMap<i64, CachedFile>,
}

struct LayoutBundle {
    state: Arc<LayoutState>,
    folders_with_audio: Arc<HashSet<(i64, String)>>,
    discs: Arc<Vec<InRamDisc>>,
    paths: Arc<HashMap<i64, (Id, String, String)>>,
}

#[derive(Debug)]
pub(crate) struct EvidenceCache {
    pub(crate) key: EvidenceKey,
    synced_rev: i64,
    layout_state: Arc<LayoutState>,
    pub(crate) folders_with_audio: Arc<HashSet<(i64, String)>>,
    pub(crate) discs: Arc<Vec<InRamDisc>>,
    pub(crate) proposals: Vec<CachedProposal>,
    pub(crate) reply_meta: HashMap<i64, (i64, u32)>,
    pub(crate) paths: Arc<HashMap<i64, (Id, String, String)>>,
}

struct EvidenceSnapshot {
    rev: i64,
    replies: ReplyMap,
    cache: EvidenceCache,
}

type ReplyMap = HashMap<String, Vec<ReplyRelease>>;
type ReplyMetaMap = HashMap<i64, (i64, u32)>;

fn read_track_and_title(
    connection: &Connection,
    rev_id: Option<i64>,
) -> Result<(Option<u64>, Option<String>), Error> {
    let Some(id) = rev_id else {
        return Ok((None, None));
    };
    let mut best_track: Option<(u32, String)> = None;
    let mut best_title: Option<(u32, String)> = None;
    for c in claims_for_revision(connection, id)? {
        if c.identifier || c.source != Source::FileTags {
            continue;
        }
        if c.name == "track_number" && best_track.as_ref().is_none_or(|(o, _)| c.ordinal < *o) {
            best_track = Some((c.ordinal, c.value));
        } else if c.name == "title" && best_title.as_ref().is_none_or(|(o, _)| c.ordinal < *o) {
            best_title = Some((c.ordinal, c.value));
        }
    }
    Ok((
        best_track.and_then(|(_, v)| v.parse().ok()),
        best_title.map(|(_, v)| v),
    ))
}

fn sync_file_items(
    connection: &Connection,
    items: &mut HashMap<i64, CachedFile>,
    which: Which<'_>,
) -> Result<bool, Error> {
    let (condition, param) = which.condition()?;
    let mut stmt = connection.prepare_cached(&format!(
        "SELECT si.id, si.public_uuid, si.source_id, si.provider_key,
                si.current_revision_id, si.missing_since_ms IS NULL AS present,
                si.retired_at_ms IS NOT NULL AS retired,
                aa.duration_ms, aa.sample_rate_hz, aa.channel_layout, aa.lossless
         FROM source_item si
         LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
         LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
         WHERE si.item_kind = 'file' AND {condition}"
    ))?;
    let mut changed = false;
    let mut rows = stmt.query([param])?;
    while let Some(r) = rows.next()? {
        changed = true;
        let id: i64 = r.get("id")?;
        let retired: bool = r.get("retired")?;
        if retired {
            items.remove(&id);
            continue;
        }
        let public_uuid: [u8; 16] = r.get("public_uuid")?;
        let source_id: i64 = r.get("source_id")?;
        let path: String = r.get("provider_key")?;
        let revision_id: Option<i64> = r.get("current_revision_id")?;
        let present: bool = r.get("present")?;
        let duration: Option<i64> = r.get("duration_ms")?;
        let rate: Option<i64> = r.get("sample_rate_hz")?;
        let channels: Option<String> = r.get("channel_layout")?;
        let lossless: Option<bool> = r.get("lossless")?;
        let sectors = match (duration, rate, channels.as_deref(), lossless) {
            (Some(d), Some(r), Some("stereo"), Some(l)) => {
                layout::sectors(unsigned(d), u32::try_from(r).unwrap_or(0), 2, l)
            }
            _ => None,
        };
        let claims = items
            .get(&id)
            .filter(|prev| prev.revision_id == revision_id)
            .and_then(|prev| prev.claims.clone());
        let folder = folder_of(&path).to_owned();
        items.insert(
            id,
            CachedFile {
                public_uuid,
                source_id,
                path,
                folder,
                present,
                revision_id,
                sectors,
                claims,
            },
        );
    }
    Ok(changed)
}

/// The sidecars that are there, or these of them, by their rows.
fn load_active_sidecars(
    connection: &Connection,
    only: Option<&BTreeSet<i64>>,
) -> Result<BTreeMap<i64, BTreeMap<String, Vec<Sidecar>>>, Error> {
    let mut sidecars: BTreeMap<i64, BTreeMap<String, Vec<Sidecar>>> = BTreeMap::new();
    let (these, param) = match only {
        None => ("", None),
        Some(rows) => (
            "AND s.id IN (SELECT value FROM json_each(?1))",
            Some(serde_json::to_string(rows)?),
        ),
    };
    let mut stmt = connection.prepare_cached(&format!(
        "SELECT s.source_id, s.rel_path, s.id, zstd_decompress(s.content_zstd) AS bytes
         FROM sidecar s
         WHERE s.current = 1 AND s.missing_since_ms IS NULL {these}
         ORDER BY s.source_id, s.rel_path"
    ))?;
    let mut rows = stmt.query(params_from_iter(param))?;
    while let Some(r) = rows.next()? {
        let source: i64 = r.get("source_id")?;
        let path: String = r.get("rel_path")?;
        let rev_id: i64 = r.get("id")?;
        let bytes: Vec<u8> = r.get("bytes")?;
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
    Ok(sidecars)
}

/// The layouts of these files by the sidecars that are there, or by `only` these.
fn derive_layouts(
    connection: &Connection,
    mut state: LayoutState,
    only: Option<&BTreeSet<i64>>,
) -> Result<LayoutBundle, Error> {
    let mut folders_with_audio = HashSet::new();
    for file in state.items.values() {
        if file.present {
            folders_with_audio.insert((file.source_id, file.folder.clone()));
        }
    }
    let sidecars_by_source = if state.sidecar_rev > 0 {
        load_active_sidecars(connection, only)?
    } else {
        BTreeMap::new()
    };
    if sidecars_by_source.is_empty() {
        return Ok(LayoutBundle {
            state: Arc::new(state),
            folders_with_audio: Arc::new(folders_with_audio),
            discs: Arc::new(Vec::new()),
            paths: Arc::new(HashMap::new()),
        });
    }

    let sidecar_parents: HashMap<i64, HashSet<&str>> = sidecars_by_source
        .iter()
        .map(|(&source, by_folder)| (source, layout::sidecar_parents(by_folder)))
        .collect();

    let mut folders_raw: BTreeMap<i64, BTreeMap<String, Vec<(String, AudioFile)>>> =
        BTreeMap::new();
    for (&item_id, file) in &mut state.items {
        let adjacent = sidecars_by_source
            .get(&file.source_id)
            .zip(sidecar_parents.get(&file.source_id))
            .is_some_and(|(by_folder, parents)| {
                layout::near_sidecars(file.folder.as_str(), by_folder, parents)
            });
        if !adjacent {
            continue;
        }
        let (track, title) = match &file.claims {
            Some(cached) => cached.clone(),
            None => {
                let loaded = read_track_and_title(connection, file.revision_id)?;
                file.claims = Some(loaded.clone());
                loaded
            }
        };
        let name = file
            .path
            .rsplit('/')
            .next()
            .unwrap_or(&file.path)
            .to_owned();
        folders_raw
            .entry(file.source_id)
            .or_default()
            .entry(file.folder.clone())
            .or_default()
            .push((
                file.path.clone(),
                AudioFile {
                    item: SourceItemKey::from_raw(item_id),
                    name,
                    track,
                    title,
                    sectors: file.sectors,
                    present: file.present,
                },
            ));
    }

    let mut discs = Vec::new();
    for (source, by_folder) in folders_raw {
        let Some(found_sidecars) = sidecars_by_source.get(&source) else {
            continue;
        };
        let root = state.source_names.get(&source).cloned().unwrap_or_default();
        let folder_list: Vec<Folder> = by_folder
            .into_iter()
            .map(|(path, mut entries)| {
                entries.sort_by(|(a, _), (b, _)| a.cmp(b));
                Folder {
                    path,
                    files: entries.into_iter().map(|(_, file)| file).collect(),
                }
            })
            .collect();
        for folder in layout::layouts(&folder_list, found_sidecars) {
            for found in folder.layouts {
                let leading_data = u32::try_from(found.leading_data).unwrap_or(u32::MAX);
                let items = match found.whole_file {
                    Some(item) => vec![(0, item.raw())],
                    None => (leading_data.saturating_add(1)..)
                        .zip(found.tracks.iter().copied().map(SourceItemKey::raw))
                        .collect(),
                };
                discs.push(InRamDisc {
                    barcodes: found.barcodes,
                    source,
                    root: root.clone(),
                    folder: folder.folder.clone(),
                    disc_id: found.disc_id,
                    offsets: found.toc.starts,
                    lead_out: found.toc.lead_out,
                    leading_data,
                    found_ways: found
                        .found
                        .iter()
                        .map(|(m, r)| (m.as_str().to_owned(), r.raw()))
                        .collect(),
                    provisional: found.provisional,
                    whole_file: found.whole_file.is_some(),
                    items,
                    gapless: found.gapless.into_iter().map(SourceItemKey::raw).collect(),
                    pregap: found.pregap.map(SourceItemKey::raw),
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

    let mut paths = HashMap::new();
    for disc in &discs {
        for &(_, item_id) in &disc.items {
            if paths.contains_key(&item_id) {
                continue;
            }
            if let Some(file) = state.items.get(&item_id) {
                let root = state
                    .source_names
                    .get(&file.source_id)
                    .cloned()
                    .unwrap_or_default();
                paths.insert(
                    item_id,
                    (Id::from_bytes(file.public_uuid), root, file.path.clone()),
                );
            }
        }
    }
    Ok(LayoutBundle {
        state: Arc::new(state),
        folders_with_audio: Arc::new(folders_with_audio),
        discs: Arc::new(discs),
        paths: Arc::new(paths),
    })
}

fn current_replies(connection: &Connection) -> Result<(ReplyMap, ReplyMetaMap), Error> {
    let mut replies: HashMap<String, Vec<ReplyRelease>> = HashMap::new();
    let mut meta: HashMap<i64, (i64, u32)> = HashMap::new();
    for (reply_id, key, status, body, received_at_ms) in rows(
        connection,
        "SELECT id, request_key, status, CAST(zstd_decompress(body_zstd) AS TEXT), received_at_ms
         FROM lookup_response
         WHERE id IN (
           SELECT max(id) FROM lookup_response
           WHERE catalog = 'musicbrainz' AND request_kind = 'disc'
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

fn load_evidence_snapshot(
    connection: &Connection,
    store: &ritornel_store::LibraryStore,
    prev: Option<&EvidenceCache>,
) -> Result<EvidenceSnapshot, Error> {
    // Pin the SQLite WAL snapshot FIRST, then read `write_revs_since`
    // (recorded before `transaction.commit()` with Release ordering), so any
    // commit visible in this snapshot is guaranteed to appear in `check_*`.
    let (rev, key) = evidence_key(connection)?;
    let source_names: HashMap<i64, String> = rows(
        connection,
        "SELECT id, name FROM source WHERE role = 'items'",
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?
    .into_iter()
    .collect();

    let bundle = match prev {
        Some(prev) if prev.synced_rev <= rev => {
            let (check_external, check_items, _) = store.write_revs_since(prev.synced_rev);
            if check_external {
                hydrate_layouts(connection, key.sidecar_rev, source_names, None)?
            } else {
                let sources_changed = source_names != prev.layout_state.source_names;
                let sidecar_changed = key.sidecar_rev != prev.layout_state.sidecar_rev;
                if !check_items && !sidecar_changed && !sources_changed {
                    LayoutBundle {
                        state: Arc::clone(&prev.layout_state),
                        folders_with_audio: Arc::clone(&prev.folders_with_audio),
                        discs: Arc::clone(&prev.discs),
                        paths: Arc::clone(&prev.paths),
                    }
                } else {
                    let mut state = (*prev.layout_state).clone();
                    state.source_names = source_names;
                    state.sidecar_rev = key.sidecar_rev;
                    let items_changed = if check_items {
                        sync_file_items(
                            connection,
                            &mut state.items,
                            Which::Since(Some(prev.synced_rev)),
                        )?
                    } else {
                        false
                    };
                    if !items_changed && !sidecar_changed && !sources_changed {
                        LayoutBundle {
                            state: Arc::new(state),
                            folders_with_audio: Arc::clone(&prev.folders_with_audio),
                            discs: Arc::clone(&prev.discs),
                            paths: Arc::clone(&prev.paths),
                        }
                    } else {
                        derive_layouts(connection, state, None)?
                    }
                }
            }
        }
        _ => hydrate_layouts(connection, key.sidecar_rev, source_names, None)?,
    };

    let (replies, reply_meta) = if bundle.discs.is_empty() {
        (HashMap::new(), HashMap::new())
    } else {
        current_replies(connection)?
    };
    let cache = EvidenceCache {
        key,
        synced_rev: rev,
        layout_state: bundle.state,
        folders_with_audio: bundle.folders_with_audio,
        discs: bundle.discs,
        proposals: Vec::new(),
        reply_meta,
        paths: bundle.paths,
    };
    Ok(EvidenceSnapshot {
        rev,
        replies,
        cache,
    })
}

/// Every disc layout of the library's files, read afresh: what the evidence
/// cache keeps, for a caller with a connection and no resolver.
pub(crate) fn read_discs(connection: &Connection) -> Result<Arc<Vec<InRamDisc>>, Error> {
    let (_, key) = evidence_key(connection)?;
    // The names of the roots are only for display.
    let layouts = hydrate_layouts(connection, key.sidecar_rev, HashMap::new(), None)?;
    Ok(layouts.discs)
}

/// The same of these files and sidecars alone, by their rows. It is as in the
/// whole library for each folder of which all are given that its layouts may turn
/// on (see [`layouts`](layout::layouts)).
pub(crate) fn read_discs_of(
    connection: &Connection,
    files: &BTreeSet<i64>,
    sidecars: &BTreeSet<i64>,
) -> Result<Arc<Vec<InRamDisc>>, Error> {
    // Any revision but 0 says that there are sidecars.
    let layouts = hydrate_layouts(connection, 1, HashMap::new(), Some((files, sidecars)))?;
    Ok(layouts.discs)
}

fn hydrate_layouts(
    connection: &Connection,
    sidecar_rev: i64,
    source_names: HashMap<i64, String>,
    only: Option<(&BTreeSet<i64>, &BTreeSet<i64>)>,
) -> Result<LayoutBundle, Error> {
    let mut state = LayoutState {
        sidecar_rev,
        source_names,
        items: HashMap::new(),
    };
    let (files, sidecars) = only.unzip();
    let which = files.map_or(Which::Since(None), Which::Only);
    sync_file_items(connection, &mut state.items, which)?;
    derive_layouts(connection, state, sidecars)
}

pub(super) fn build_evidence_cache(
    handle: &ResolverHandle,
    prev: Option<&EvidenceCache>,
) -> Result<(i64, EvidenceCache), Error> {
    let store = handle.store();
    let (snap, derived) = handle.with_consistent_resident(
        || {
            let snap = store.read_snapshot(|conn| load_evidence_snapshot(conn, store, prev))?;
            if snap.cache.discs.is_empty() {
                return Ok(SnapState::Done((snap, Vec::new())));
            }
            let key = snap.cache.key;
            Ok(SnapState::NeedResident {
                rev: snap.rev,
                cat_rev: key.catalog_rev,
                proj_rev: key.projected_catalog_rev,
                snap,
            })
        },
        |snap, state| {
            let mut ordered_discs: Vec<&InRamDisc> = snap.cache.discs.iter().collect();
            ordered_discs.sort_by(|a, b| {
                a.source
                    .cmp(&b.source)
                    .then_with(|| a.folder.cmp(&b.folder))
                    .then_with(|| a.disc_id.cmp(&b.disc_id))
            });
            let mut found_by_disc: HashMap<&str, String> = HashMap::new();
            for disc in &ordered_discs {
                let ways: Vec<_> = disc
                    .found_ways
                    .iter()
                    .map(|(m, r)| serde_json::json!({ "method": m, "sidecarRevisionId": r }))
                    .collect();
                let entry = found_by_disc.entry(disc.disc_id.as_str()).or_default();
                if !entry.is_empty() {
                    entry.push('\n');
                }
                entry.push_str(&format!(
                    "{}/{}: {}",
                    disc.source,
                    disc.folder,
                    serde_json::to_string(&ways)?
                ));
            }
            let mut layouts_by_folder: BTreeMap<String, Vec<DiscLayout>> = BTreeMap::new();
            for disc in &ordered_discs {
                layouts_by_folder
                    .entry(format!("{}/{}", disc.source, disc.folder))
                    .or_default()
                    .push(DiscLayout {
                        disc_id: disc.disc_id.clone(),
                        provisional: disc.provisional,
                        found: found_by_disc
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
            let public_ids: HashMap<SourceItemKey, [u8; 16]> = snap
                .cache
                .paths
                .iter()
                .map(|(&id, (pid, _, _))| (SourceItemKey::from_raw(id), *pid.as_bytes()))
                .collect();
            let derived = propose(
                &state.library,
                &folder_discs,
                &snap.replies,
                &public_ids,
                &Policy::current(),
            );
            Ok((snap, derived))
        },
    )?;
    if snap.cache.discs.is_empty() {
        return Ok((snap.rev, snap.cache));
    }

    let EvidenceSnapshot { rev, mut cache, .. } = snap;
    let mut proposals: Vec<CachedProposal> = derived
        .into_iter()
        .map(|mut prop| {
            let (src_str, folder) = prop.folder.split_once('/').unwrap_or((&prop.folder, ""));
            let source: i64 = src_str.parse().unwrap_or_default();
            let root = cache
                .layout_state
                .source_names
                .get(&source)
                .cloned()
                .unwrap_or_default();
            let group_pid = cache
                .paths
                .get(&prop.group.raw())
                .map(|(pid, _, _)| *pid.as_bytes())
                .unwrap_or_default();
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
    cache.proposals = proposals;
    Ok((rev, cache))
}

fn wire_change(change: propose::Change) -> ProposalChange {
    match change {
        propose::Change::Moves => ProposalChange::Moves,
        propose::Change::Gains => ProposalChange::Gains,
        propose::Change::Knows => ProposalChange::Knows,
    }
}

pub(crate) fn wire_proposal(
    cache: &EvidenceCache,
    cached: &CachedProposal,
    whole: bool,
) -> Proposal {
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
        proposal_id: cached.id.into(),
        kind: prop.kind.to_owned(),
        group_id: cached.group_id.into(),
        root: cached.root.clone(),
        folder: cached.folder.clone(),
        file_count: u32::try_from(prop.items.len()).unwrap_or(u32::MAX),
        candidates: prop
            .candidates
            .iter()
            .map(|c| ProposalCandidate {
                mb_release_group_id: c.release_group.clone(),
                mb_release_id: c.release.clone(),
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

impl Catalog {
    pub fn discs(&self, params: &DiscsParams) -> Result<DiscList, Error> {
        let (library_revision, cache) = self.resolver.evidence()?;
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
            let audio_tracks = tracks.saturating_sub(disc.leading_data);
            discs.push(Disc {
                root: disc.root.clone(),
                folder: disc.folder.clone(),
                disc_id: disc.disc_id.clone(),
                tracks,
                sectors: disc.lead_out,
                methods,
                provisional: disc.provisional,
                whole_file: disc.whole_file,
                matched: disc.whole_file || (placed > 0 && placed == audio_tracks),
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

    /// Where curation stands, and every open proposal, from one read. `lookups` says whether
    /// `curation.lookup` asks anybody, which the library does not know.
    pub fn curation_list(&self, lookups: bool) -> Result<CurationList, Error> {
        let (library_revision, cache) = self.resolver.evidence()?;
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
        let summary = CurationSummary {
            library_revision,
            lookups,
            open: cache.proposals.len() as u64,
            groups: groups.len() as u64,
            moves,
            gains,
            knows,
        };
        Ok(CurationList {
            summary,
            proposals: cache
                .proposals
                .iter()
                .map(|p| wire_proposal(&cache, p, false))
                .collect(),
        })
    }

    pub fn proposal(&self, id: Id) -> Result<(u64, Proposal), Error> {
        let (library_revision, cache) = self.resolver.evidence()?;
        let found = cache
            .proposals
            .iter()
            .find(|p| p.id == id)
            .ok_or(Error::NotFound("no such proposal"))?;
        Ok((library_revision, wire_proposal(&cache, found, true)))
    }

    pub fn preview(&self, choices: &[Choice]) -> Result<PreviewShown, Error> {
        let policy = Policy::current();
        self.resolver.with_consistent_resident(
            || {
                let (library_revision, cache) = self.resolver.evidence()?;
                let cache_key = cache.key;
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
                        .find(|p| p.id == choice.proposal_id.into())
                        .ok_or(Error::NotFound("no such proposal"))?;
                    let cand = cached
                        .proposal
                        .candidates
                        .iter()
                        .find(|c| {
                            choice
                                .mb_release_group_id
                                .as_deref()
                                .is_none_or(|rg| c.release_group == rg)
                                && choice
                                    .mb_release_id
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
                let rev = i64::try_from(library_revision).unwrap_or(i64::MAX);
                Ok(SnapState::NeedResident {
                    rev,
                    cat_rev: cache_key.catalog_rev,
                    proj_rev: cache_key.projected_catalog_rev,
                    snap: (library_revision, cache, chosen, joining),
                })
            },
            |(library_revision, cache, chosen, joining), res| {
                let touched_set: BTreeSet<SourceItemKey> = chosen.iter().map(|v| v.item).collect();
                let mut after = res.library.clone();
                let answered = touched_set.iter().copied().collect();
                without_sets_of(&mut after, &res.base_facts, &answered);
                values::apply(&mut after, &chosen);
                let joins: Vec<_> = joining
                    .iter()
                    .map(|(items, onto, group)| values::join_of(&after, items, onto, group))
                    .collect();
                after.answer_joins.extend(joins);
                let about = (&touched_set, &BTreeSet::new());
                let shown = values::preview_between(&res.library, &after, about, &policy);
                let facts_of = |lib: &Library| -> HashMap<SourceItemKey, Facts> {
                    lib.items
                        .iter()
                        .filter(|it| touched_set.contains(&it.id))
                        .map(|it| (it.id, it.facts.clone()))
                        .collect()
                };
                let (now, then) = (facts_of(&res.library), facts_of(&after));
                let mut slots: Slots<SourceItemKey> = chosen
                    .iter()
                    .map(|v| {
                        let was = now.get(&v.item).and_then(|f| now_of(f, v.field, v.ordinal));
                        (
                            (v.item, v.field.to_owned(), v.ordinal),
                            (v.value.clone(), was),
                        )
                    })
                    .collect();
                for v in chosen.iter().filter(|v| ALBUM_CREDIT.contains(&v.field)) {
                    credit_changes(&mut slots, v.item, &now, &then);
                }
                let values = slots
                    .into_iter()
                    .map(|((item, field, ordinal), (value, was))| {
                        file_value(&cache.paths, item.raw(), field, ordinal, value, was)
                    })
                    .collect();
                Ok(PreviewShown {
                    values,
                    ..preview_shown(library_revision, shown)
                })
            },
        )
    }

    pub fn preview_undo(&self, answers: &[Id]) -> Result<PreviewShown, Error> {
        let policy = Policy::current();
        self.resolver.with_consistent_resident(
            || {
                let answers = answers.to_vec();
                let (library_revision, wm, all, undo, paths) =
                    self.read_snapshot(move |connection| {
                        let wm = watermarks(connection)?;
                        let asked = crate::curation_store::asked_to_undo(connection, &answers)?;
                        let all = crate::curation_store::with_dependents(connection, &asked)?;
                        let undo = crate::curation_store::undo_preview_items(connection, &all)?;
                        let paths = paths_of(connection, undo.said.iter().map(|(id, _, _)| *id))?;
                        Ok((unsigned(wm.rev), wm, all, undo, paths))
                    })?;
                Ok(SnapState::NeedResident {
                    rev: wm.rev,
                    cat_rev: wm.catalog_rev,
                    proj_rev: wm.projected_catalog_rev,
                    snap: (library_revision, all, undo, paths),
                })
            },
            |(library_revision, all, undo, paths), res| {
                let UndoPreview {
                    said,
                    touched,
                    artists,
                    undoes,
                } = undo;
                let undone: HashSet<i64> = all.into_iter().collect();
                let touched_keys: BTreeSet<_> = touched
                    .iter()
                    .copied()
                    .map(SourceItemKey::from_raw)
                    .collect();
                let mut after = res.library.clone();
                reset_answers_for_undo(&mut after, &res.base_facts, &res.raw_curation, &undone)?;
                let artists = artists.into_iter().map(ArtistIdKey::from_raw).collect();
                let about = (&touched_keys, &artists);
                let shown = values::preview_between(&res.library, &after, about, &policy);
                let facts_of = |lib: &Library| -> HashMap<i64, Facts> {
                    lib.items
                        .iter()
                        .filter(|it| touched.contains(&it.id.raw()))
                        .map(|it| (it.id.raw(), it.facts.clone()))
                        .collect()
                };
                let (facts_now, facts_after) = (facts_of(&res.library), facts_of(&after));
                let mut by_field: BTreeMap<(i64, String), u32> = BTreeMap::new();
                for (item, field, ordinal) in said {
                    by_field
                        .entry((item, field))
                        .and_modify(|c| *c = (*c).max(ordinal + 1))
                        .or_insert(ordinal + 1);
                }
                let mut slots: Slots<i64> = BTreeMap::new();
                for ((item, field), ordinals) in by_field {
                    let read = |f: &HashMap<i64, Facts>, ord| {
                        f.get(&item).and_then(|x| now_of(x, &field, ord))
                    };
                    let cnt =
                        |f: &HashMap<i64, Facts>| f.get(&item).map_or(0, |x| values_of(x, &field));
                    let n = ordinals.max(cnt(&facts_now)).max(cnt(&facts_after));
                    for ord in 0..n {
                        let slot = (read(&facts_after, ord), read(&facts_now, ord));
                        slots.insert((item, field.clone(), ord), slot);
                    }
                    if ALBUM_CREDIT.contains(&field.as_str()) {
                        credit_changes(&mut slots, item, &facts_now, &facts_after);
                    }
                }
                let values = slots
                    .into_iter()
                    .map(|((item, field, ord), (value, was))| {
                        file_value(&paths, item, field, ord, value, was)
                    })
                    .collect();
                Ok(PreviewShown {
                    undoes_decision_ids: undoes.into_iter().map(Into::into).collect(),
                    values,
                    ..preview_shown(library_revision, shown)
                })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::{load_evidence_snapshot, now_of, values_of};
    use crate::{ServerStore, WriteRequest};

    fn test_store() -> (
        tempfile::TempDir,
        std::path::PathBuf,
        Arc<ritornel_store::LibraryStore>,
    ) {
        let dir = tempfile::Builder::new()
            .prefix("ritornel-evidence-test-")
            .tempdir()
            .unwrap();
        let db = dir.path().join("library.db");
        let clock = Arc::new(ritornel_store::SystemClock);
        let entropy = Arc::new(ritornel_store::OsEntropy);
        let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (hub, _) = server.ensure_identity("desk").unwrap();
        let create = WriteRequest {
            method: "library.create",
            command: None,
            client: None,
        };
        let (store, _) = ritornel_store::LibraryStore::create(
            &db,
            &hub,
            create,
            |_| String::new(),
            clock,
            entropy,
        )
        .unwrap();
        (dir, db, Arc::new(store))
    }

    fn seed_folder_with_audio(
        conn: &rusqlite::Connection,
        source_id: i64,
        folder: &str,
        start_id: i64,
        rev: i64,
    ) {
        let lengths_ms = [1000i64, 1600, 1200];
        for (idx, dur_ms) in lengths_ms.into_iter().enumerate() {
            let track = (idx + 1) as i64;
            let item_id = start_id + idx as i64;
            let mut uuid = [0u8; 16];
            uuid[8..].copy_from_slice(&item_id.to_be_bytes());
            let mut hash = [0u8; 32];
            hash[24..].copy_from_slice(&item_id.to_be_bytes());
            conn.execute(
                "INSERT INTO audio_asset (id, public_uuid, audio_hash, hash_scheme, codec,
                    duration_ms, sample_rate_hz, channel_layout, lossless, rev)
                 VALUES (?1, ?2, ?3, 1, 'flac', ?4, 44100, 'stereo', 1, ?5)",
                (item_id, &uuid[..], &hash[..], dur_ms, rev),
            )
            .unwrap();
            let path = format!("{folder}/{track:02} Track {track}.flac");
            conn.execute(
                "INSERT INTO source_item (id, public_uuid, source_id, item_kind, provider_key,
                    first_seen_at_ms, rev)
                 VALUES (?1, ?2, ?3, 'file', ?4, ?5, ?6)",
                (item_id, &uuid[..], source_id, &path, item_id * 1000, rev),
            )
            .unwrap();
            conn.execute(
                "INSERT INTO source_item_revision (id, source_item_id, revision_number,
                    payload_hash, payload_zstd, audio_asset_id, observed_at_ms, rev)
                 VALUES (?1, ?1, 1, ?2, zstd_compress('{}'), ?1, 1000, ?3)",
                (item_id, &hash[..], rev),
            )
            .unwrap();
            conn.execute(
                "UPDATE source_item SET current_revision_id = ?1 WHERE id = ?1",
                [item_id],
            )
            .unwrap();
            let claims = serde_json::to_string(&[
                ritornel_domain::Claim {
                    scope: ritornel_domain::Scope::TrackAppearance,
                    name: "track_number".to_owned(),
                    value: track.to_string(),
                    ordinal: 0,
                    identifier: false,
                    source: ritornel_domain::Source::FileTags,
                },
                ritornel_domain::Claim {
                    scope: ritornel_domain::Scope::Recording,
                    name: "title".to_owned(),
                    value: format!("Track {track}"),
                    ordinal: 0,
                    identifier: false,
                    source: ritornel_domain::Source::FileTags,
                },
            ])
            .unwrap();
            conn.execute(
                "INSERT INTO source_item_facts (revision_id, extractor_version, claims_json,
                    has_mbid, has_original_date_year, rev)
                 VALUES (?1, ?2, ?3, 0, 0, ?4)",
                (item_id, ritornel_domain::EXTRACTOR_VERSION, claims, rev),
            )
            .unwrap();
        }
    }

    #[test]
    fn incremental_evidence_sync_avoids_reloading_unchanged_items_and_matches_cold_build() {
        let (_dir, db, store) = test_store();
        let req = WriteRequest {
            method: "test.seed",
            command: None,
            client: None,
        };
        store
            .write(
                req.scoped(
                    ritornel_store::WriteScope::Arbitrary,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let conn = write.connection();
                    let rev = write.rev();
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, server_id, kind, name, created_at_ms, rev
                         )
                         VALUES (
                             10, 'root', ?1, (SELECT id FROM server LIMIT 1),
                             'master', 'main', 1000, ?2
                         )",
                        (&[10u8; 16][..], rev),
                    )?;
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, kind, name, root_id, created_at_ms, rev
                         )
                         VALUES (1, 'items', ?1, 'folder', 'main', 10, 1000, ?2)",
                        (&[1u8; 16][..], rev),
                    )?;
                    for folder_idx in 0..20i64 {
                        seed_folder_with_audio(
                            conn,
                            1,
                            &format!("Artist/Album {folder_idx:02}"),
                            folder_idx * 10 + 1,
                            rev,
                        );
                    }
                    let log = concat!(
                        "Exact Audio Copy V1.6\n",
                        "  1 | 0:00.00 | 0:01.00 | 0 | 74\n",
                        "  2 | 0:01.00 | 0:01.45 | 75 | 194\n",
                        "  3 | 0:02.45 | 0:01.15 | 195 | 284\n",
                    );
                    let hash = blake3::hash(log.as_bytes());
                    conn.execute(
                        "INSERT INTO sidecar (source_id, rel_path, current, content_hash,
                            content_zstd, observed_at_ms, content_rev, size_bytes, mtime_ms,
                            first_seen_at_ms, rev)
                         VALUES (1, 'Artist/Album 00/rip.log', 1, ?1, zstd_compress(?2),
                            1000, ?3, ?4, 1000, 1000, ?3)",
                        (
                            hash.as_bytes().as_slice(),
                            log.as_bytes(),
                            rev,
                            log.len() as i64,
                        ),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        fn trace_snapshot(
            db: &std::path::Path,
            store: &ritornel_store::LibraryStore,
            prev: Option<&super::EvidenceCache>,
        ) -> (super::EvidenceSnapshot, usize, usize, usize) {
            use rusqlite::trace::{TraceEvent, TraceEventCodes};
            let item_q = Arc::new(AtomicUsize::new(0));
            let facts_q = Arc::new(AtomicUsize::new(0));
            let sidecar_q = Arc::new(AtomicUsize::new(0));
            let (iq, fq, sq) = (
                Arc::clone(&item_q),
                Arc::clone(&facts_q),
                Arc::clone(&sidecar_q),
            );
            let mut conn = ritornel_store::sqlite::open_read_only_in_place(db).unwrap();
            conn.trace_v2(
                TraceEventCodes::SQLITE_TRACE_STMT,
                Some(move |ev: TraceEvent<'_>| {
                    if let TraceEvent::Stmt(_, sql) = ev {
                        if sql.contains("FROM source_item ") {
                            iq.fetch_add(1, Ordering::Relaxed);
                        }
                        if sql.contains("source_item_facts") {
                            fq.fetch_add(1, Ordering::Relaxed);
                        }
                        if sql.contains("FROM sidecar s") {
                            sq.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }),
            )
            .unwrap();
            let snap = load_evidence_snapshot(&conn, store, prev).unwrap();
            conn.trace_v2(TraceEventCodes::empty(), None::<fn(TraceEvent<'_>)>)
                .unwrap();
            (
                snap,
                item_q.load(Ordering::Relaxed),
                facts_q.load(Ordering::Relaxed),
                sidecar_q.load(Ordering::Relaxed),
            )
        }

        // 1. Cold build: 20 folders * 3 files = 60 files, only 1 folder has a sidecar.
        let (cold, item_q, facts_q, sidecar_q) = trace_snapshot(&db, &store, None);
        assert_eq!(cold.cache.discs.len(), 1);
        assert_eq!(cold.cache.folders_with_audio.len(), 20);
        assert_eq!(item_q, 1);
        assert_eq!(
            facts_q, 3,
            "only the 3 files in the sidecar folder need claims"
        );
        assert_eq!(sidecar_q, 1);

        // 2. Sidecar-only layout rebuild: add a rip log to Artist/Album 01 (NonCatalog).
        let log = concat!(
            "Exact Audio Copy V1.6\n",
            "  1 | 0:00.00 | 0:01.00 | 0 | 74\n",
            "  2 | 0:01.00 | 0:01.45 | 75 | 194\n",
            "  3 | 0:02.45 | 0:01.15 | 195 | 284\n",
        );
        store
            .write(
                WriteRequest {
                    method: "scan.sidecars",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::NonCatalog,
                    ritornel_store::InvalidationSet::NONE,
                ),
                move |write| {
                    let rev = write.rev();
                    let hash = blake3::hash(log.as_bytes());
                    write.connection().execute(
                        "INSERT INTO sidecar (source_id, rel_path, current, content_hash,
                            content_zstd, observed_at_ms, content_rev, size_bytes, mtime_ms,
                            first_seen_at_ms, rev)
                         VALUES (1, 'Artist/Album 01/rip.log', 1, ?1, zstd_compress(?2),
                            2000, ?3, ?4, 2000, 2000, ?3)",
                        (
                            hash.as_bytes().as_slice(),
                            log.as_bytes(),
                            rev,
                            log.len() as i64,
                        ),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        let (after_sidecar, item_q, facts_q, sidecar_q) =
            trace_snapshot(&db, &store, Some(&cold.cache));
        assert_eq!(
            item_q, 0,
            "sidecar-only rebuild must not reload source_item"
        );
        assert_eq!(
            facts_q, 3,
            "only the 3 newly sidecar-adjacent files need claims"
        );
        assert_eq!(sidecar_q, 1);
        let (fresh_after_sidecar, _, _, _) = trace_snapshot(&db, &store, None);
        assert_eq!(after_sidecar.cache.discs.len(), 2);
        assert_eq!(
            after_sidecar.cache.folders_with_audio,
            fresh_after_sidecar.cache.folders_with_audio
        );
        assert_eq!(after_sidecar.cache.paths, fresh_after_sidecar.cache.paths);
        assert_eq!(after_sidecar.cache.discs, fresh_after_sidecar.cache.discs);

        // 3. Lookup-only write: zero source_item, facts, or sidecar-content
        //    queries (evidence_key still reads max(rev) FROM sidecar); discs Arc reused.
        store
            .write(
                WriteRequest {
                    method: "curation.lookup",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::NonCatalog,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let body = r#"{"error":"Not Found"}"#;
                    let hash = blake3::hash(body.as_bytes());
                    write.connection().execute(
                        "INSERT INTO lookup_response
                           (catalog, request_kind, request_key, includes, status, body_zstd,
                            body_hash, received_at_ms, rev)
                         VALUES ('musicbrainz', 'disc', 'YuBQA_w4y7cbiR1haQP4UVic4Ko-',
                            'artist-credits+release-groups+recordings', 404, zstd_compress(?1),
                            ?2, 3000, ?3)",
                        (body, hash.as_bytes().as_slice(), write.rev()),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let (after_lookup, item_q, facts_q, sidecar_q) =
            trace_snapshot(&db, &store, Some(&after_sidecar.cache));
        assert_eq!((item_q, facts_q, sidecar_q), (0, 0, 0));
        assert!(Arc::ptr_eq(
            &after_sidecar.cache.discs,
            &after_lookup.cache.discs
        ));

        // 4. ItemsOnly scan batch: add 1 new folder, retire 1 file in Album 00,
        //    mark 1 file in Album 02 missing, and advance catalog_revision as scans do.
        store
            .write(
                WriteRequest {
                    method: "scan.step",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::ItemsOnly,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let rev = write.rev();
                    seed_folder_with_audio(write.connection(), 1, "Artist/Album 20", 901, rev);
                    write.connection().execute(
                        "UPDATE source_item SET retired_at_ms = 4000, rev = ?1 WHERE id = 1",
                        [rev],
                    )?;
                    write.connection().execute(
                        "UPDATE source_item SET missing_since_ms = 4000, rev = ?1
                         WHERE provider_key LIKE 'Artist/Album 02/%'",
                        [rev],
                    )?;
                    write.connection().execute(
                        "UPDATE library_meta SET catalog_revision = catalog_revision + 1
                         WHERE id = 1",
                        [],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let (after_items, item_q, facts_q, sidecar_q) =
            trace_snapshot(&db, &store, Some(&after_lookup.cache));
        assert_eq!(item_q, 1);
        assert_eq!(facts_q, 0, "existing sidecar-adjacent claims stay cached");
        assert_eq!(sidecar_q, 1, "active sidecars load without retaining bytes");
        assert_ne!(after_items.cache.key, after_lookup.cache.key);
        let (fresh_after_items, _, _, _) = trace_snapshot(&db, &store, None);
        assert_eq!(
            after_items.cache.folders_with_audio,
            fresh_after_items.cache.folders_with_audio
        );
        assert_eq!(after_items.cache.paths, fresh_after_items.cache.paths);
        assert_eq!(after_items.cache.discs, fresh_after_items.cache.discs);

        // 5. Sidecar removed then returned, and missing folder returned (ItemsOnly).
        store
            .write(
                WriteRequest {
                    method: "scan.sidecars",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::NonCatalog,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let rev = write.rev();
                    write.connection().execute(
                        "UPDATE sidecar SET missing_since_ms = 4500, rev = ?1
                         WHERE rel_path = 'Artist/Album 01/rip.log'",
                        [rev],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let (after_sc_gone, item_q, facts_q, _) =
            trace_snapshot(&db, &store, Some(&after_items.cache));
        assert_eq!((item_q, facts_q), (0, 0));
        let (fresh_sc_gone, _, _, _) = trace_snapshot(&db, &store, None);
        assert_eq!(after_sc_gone.cache.discs, fresh_sc_gone.cache.discs);
        assert_eq!(after_sc_gone.cache.paths, fresh_sc_gone.cache.paths);

        store
            .write(
                WriteRequest {
                    method: "scan.sidecars",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::NonCatalog,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let rev = write.rev();
                    write.connection().execute(
                        "UPDATE sidecar SET missing_since_ms = NULL, rev = ?1
                         WHERE rel_path = 'Artist/Album 01/rip.log'",
                        [rev],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let (after_sc_back, item_q, facts_q, _) =
            trace_snapshot(&db, &store, Some(&after_sc_gone.cache));
        assert_eq!((item_q, facts_q), (0, 0));
        let (fresh_sc_back, _, _, _) = trace_snapshot(&db, &store, None);
        assert_eq!(after_sc_back.cache.discs, fresh_sc_back.cache.discs);
        assert_eq!(after_sc_back.cache.paths, fresh_sc_back.cache.paths);

        // 6. Arbitrary write that modifies source_item without advancing its rev
        //    triggers a full rehydrate and still matches a cold build.
        store
            .write(
                WriteRequest {
                    method: "test.arbitrary",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::Arbitrary,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    write.connection().execute(
                        "UPDATE source_item SET missing_since_ms = 5000
                         WHERE provider_key LIKE 'Artist/Album 05/%'",
                        [],
                    )?;
                    write.connection().execute(
                        "UPDATE library_meta SET catalog_revision = catalog_revision + 1
                         WHERE id = 1",
                        [],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let (after_arb, item_q, _, _) = trace_snapshot(&db, &store, Some(&after_sc_back.cache));
        assert_eq!(item_q, 1);
        let (fresh_after_arb, _, _, _) = trace_snapshot(&db, &store, None);
        assert_eq!(
            after_arb.cache.folders_with_audio,
            fresh_after_arb.cache.folders_with_audio
        );
        assert_eq!(after_arb.cache.paths, fresh_after_arb.cache.paths);
        assert_eq!(after_arb.cache.discs, fresh_after_arb.cache.discs);
        assert!(
            !after_arb
                .cache
                .folders_with_audio
                .contains(&(1, "Artist/Album 05".to_owned()))
        );
    }

    #[test]
    fn mixed_mode_matches_audio_at_its_physical_positions() {
        let (_dir, _db, store) = test_store();
        let req = WriteRequest {
            method: "test.seed",
            command: None,
            client: None,
        };
        store
            .write(
                req.scoped(
                    ritornel_store::WriteScope::Arbitrary,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let conn = write.connection();
                    let rev = write.rev();
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, server_id, kind, name, created_at_ms, rev
                         )
                         VALUES (
                             10, 'root', ?1, (SELECT id FROM server LIMIT 1),
                             'master', 'main', 1000, ?2
                         )",
                        (&[10u8; 16][..], rev),
                    )?;
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, kind, name, root_id, created_at_ms, rev
                         )
                         VALUES (1, 'items', ?1, 'folder', 'main', 10, 1000, ?2)",
                        (&[1u8; 16][..], rev),
                    )?;
                    seed_folder_with_audio(conn, 1, "Set", 1, rev);
                    // Only tracks two and three belong to the rip.
                    conn.execute(
                        "UPDATE source_item SET provider_key = 'Other/01.flac' WHERE id = 1",
                        [],
                    )?;
                    let log = concat!(
                        "1 | 0:00.00 | 0:01.00 | 0 | 74 | Data\n",
                        "2 | 0:01.00 | 0:01.45 | 75 | 194 | Audio\n",
                        "3 | 0:02.45 | 0:01.15 | 195 | 284 | Audio\n",
                    );
                    let hash = blake3::hash(log.as_bytes());
                    conn.execute(
                        "INSERT INTO sidecar (source_id, rel_path, current, content_hash,
                            content_zstd, observed_at_ms, content_rev, size_bytes, mtime_ms,
                            first_seen_at_ms, rev)
                         VALUES (1, 'Set/Set.log', 1, ?1, zstd_compress(?2),
                            1000, ?3, ?4, 1000, 1000, ?3)",
                        (
                            hash.as_bytes().as_slice(),
                            log.as_bytes(),
                            rev,
                            log.len() as i64,
                        ),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        let store = Arc::into_inner(store).unwrap();
        let artists = crate::artist_ids::ArtistReader {
            is_mbid: |_| false,
            is_placeholder: |_| false,
            read: |_| vec![],
        };
        let catalog = super::Catalog::new(store, |_, _| Ok(0), |_, _| Ok(false), artists);
        let (_, cache) = catalog.resolver.evidence().unwrap();
        assert_eq!(cache.discs.len(), 1);
        assert_eq!(cache.discs[0].leading_data, 1);
        assert_eq!(cache.discs[0].items, [(2, 2), (3, 3)]);
        let list = catalog
            .discs(&super::DiscsParams {
                folder: Some("Set".into()),
            })
            .unwrap();
        assert_eq!(list.discs[0].tracks, 3);
        assert!(!list.discs[0].whole_file);
        assert!(list.discs[0].matched);
        catalog.close().unwrap();
    }

    #[test]
    fn parent_log_inherits_after_extra_child_file_is_marked_missing() {
        let (_dir, db, store) = test_store();
        let req = WriteRequest {
            method: "test.seed",
            command: None,
            client: None,
        };
        store
            .write(
                req.scoped(
                    ritornel_store::WriteScope::Arbitrary,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let conn = write.connection();
                    let rev = write.rev();
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, server_id, kind, name, created_at_ms, rev
                         )
                         VALUES (
                             10, 'root', ?1, (SELECT id FROM server LIMIT 1),
                             'master', 'main', 1000, ?2
                         )",
                        (&[10u8; 16][..], rev),
                    )?;
                    conn.execute(
                        "INSERT INTO source (
                             id, role, public_uuid, kind, name, root_id, created_at_ms, rev
                         )
                         VALUES (1, 'items', ?1, 'folder', 'main', 10, 1000, ?2)",
                        (&[1u8; 16][..], rev),
                    )?;
                    // 3 matching lossless tracks in Set/CD1 plus 1 extra bonus track.
                    seed_folder_with_audio(conn, 1, "Set/CD1", 1, rev);
                    let bonus_id = 4i64;
                    let mut pid = [0u8; 16];
                    pid[8..].copy_from_slice(&bonus_id.to_be_bytes());
                    let mut hash = [0u8; 32];
                    hash[24..].copy_from_slice(&bonus_id.to_be_bytes());
                    conn.execute(
                        "INSERT INTO audio_asset (id, public_uuid, audio_hash, hash_scheme, codec,
                            duration_ms, sample_rate_hz, channel_layout, lossless, rev)
                         VALUES (?1, ?2, ?3, 1, 'flac', 5000, 44100, 'stereo', 1, ?4)",
                        (bonus_id, &pid[..], &hash[..], rev),
                    )?;
                    conn.execute(
                        "INSERT INTO source_item (id, public_uuid, source_id, item_kind,
                            provider_key, first_seen_at_ms, rev)
                         VALUES (?1, ?2, 1, 'file', 'Set/CD1/04 Bonus.flac', 4000, ?3)",
                        (bonus_id, &pid[..], rev),
                    )?;
                    conn.execute(
                        "INSERT INTO source_item_revision (id, source_item_id, revision_number,
                            payload_hash, payload_zstd, audio_asset_id, observed_at_ms, rev)
                         VALUES (?1, ?1, 1, ?2, zstd_compress('{}'), ?1, 1000, ?3)",
                        (bonus_id, &hash[..], rev),
                    )?;
                    conn.execute(
                        "UPDATE source_item SET current_revision_id = ?1 WHERE id = ?1",
                        [bonus_id],
                    )?;
                    let claims = serde_json::to_string(&vec![ritornel_domain::Claim {
                        scope: ritornel_domain::Scope::TrackAppearance,
                        name: "track_number".to_owned(),
                        value: "4".to_owned(),
                        ordinal: 0,
                        identifier: false,
                        source: ritornel_domain::Source::FileTags,
                    }])
                    .unwrap();
                    conn.execute(
                        "INSERT INTO source_item_facts (revision_id, extractor_version,
                            claims_json, has_mbid, has_original_date_year, rev)
                         VALUES (?1, ?2, ?3, 0, 0, ?4)",
                        (bonus_id, ritornel_domain::EXTRACTOR_VERSION, claims, rev),
                    )?;
                    // Parent rip log in `Set/` covers only tracks 1..=3.
                    let log = concat!(
                        "Exact Audio Copy V1.6\n",
                        "  1 | 0:00.00 | 0:01.00 | 0 | 74\n",
                        "  2 | 0:01.00 | 0:01.45 | 75 | 194\n",
                        "  3 | 0:02.45 | 0:01.15 | 195 | 284\n",
                    );
                    let hash = blake3::hash(log.as_bytes());
                    conn.execute(
                        "INSERT INTO sidecar (source_id, rel_path, current, content_hash,
                            content_zstd, observed_at_ms, content_rev, size_bytes, mtime_ms,
                            first_seen_at_ms, rev)
                         VALUES (1, 'Set/Set.log', 1, ?1, zstd_compress(?2),
                            1000, ?3, ?4, 1000, 1000, ?3)",
                        (
                            hash.as_bytes().as_slice(),
                            log.as_bytes(),
                            rev,
                            log.len() as i64,
                        ),
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        let conn = ritornel_store::sqlite::open_read_only_in_place(&db).unwrap();
        let before = load_evidence_snapshot(&conn, &store, None).unwrap();
        assert!(
            before.cache.discs.is_empty(),
            "present extra bonus file must block parent log inheritance"
        );

        // Marking the extra bonus file missing lets the parent log cover all
        // remaining present files in Set/CD1.
        store
            .write(
                WriteRequest {
                    method: "scan.step",
                    command: None,
                    client: None,
                }
                .scoped(
                    ritornel_store::WriteScope::ItemsOnly,
                    ritornel_store::InvalidationSet::NONE,
                ),
                |write| {
                    let rev = write.rev();
                    write.connection().execute(
                        "UPDATE source_item SET missing_since_ms = 2000, rev = ?1 WHERE id = 4",
                        [rev],
                    )?;
                    write.connection().execute(
                        "UPDATE library_meta SET catalog_revision = catalog_revision + 1
                         WHERE id = 1",
                        [],
                    )?;
                    Ok(String::new())
                },
            )
            .unwrap();

        let after = load_evidence_snapshot(&conn, &store, Some(&before.cache)).unwrap();
        let fresh = load_evidence_snapshot(&conn, &store, None).unwrap();
        assert_eq!(after.cache.discs.len(), 1);
        assert_eq!(after.cache.discs[0].folder, "Set/CD1");
        assert_eq!(after.cache.discs[0].items, vec![(1, 1), (2, 2), (3, 3)]);
        assert_eq!(after.cache.discs, fresh.cache.discs);
    }

    #[test]
    fn a_field_of_one_value_has_it_once_and_a_credit_as_many_as_it_names() {
        let facts = ritornel_domain::Facts {
            album: Some("Tin Weather".to_owned()),
            album_artist: vec!["Moss Arcade".to_owned(), "Salt Road".to_owned()],
            release_group_mbid: Some("00000000-0000-4000-8000-0000000000b1".to_owned()),
            ..ritornel_domain::Facts::default()
        };
        // Past the first, a field of one value has none: what reads a field
        // value by value comes to its end.
        for field in ["album", "mb_release_group", "disc_number"] {
            assert_eq!(now_of(&facts, field, 1), None, "{field}");
            assert!(values_of(&facts, field) <= 1, "{field}");
        }
        assert_eq!(values_of(&facts, "album_artist"), 2);
        assert_eq!(
            now_of(&facts, "album_artist", 1).as_deref(),
            Some("Salt Road")
        );
        assert_eq!(now_of(&facts, "album_artist", 2), None);
    }
}
