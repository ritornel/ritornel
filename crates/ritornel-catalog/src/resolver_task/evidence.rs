//! On-demand in-RAM disc layout and album proposal cache, plus wire formatting
//! helpers.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{
    AlbumShape, Choice, CurationList, CurationSummary, Disc, DiscFile, DiscList, DiscsParams,
    FileValue, LayoutMethod, PreviewShown, Proposal, ProposalCandidate, ProposalChange,
    ProposalEvidence,
};
use ritornel_domain::key::{SidecarRevisionKey, SourceItemKey};
use ritornel_domain::layout::{self, AudioFile, Folder, Sidecar};
use ritornel_domain::library::Library;
use ritornel_domain::propose::{self, DiscLayout, FolderDiscs, ReplyRelease, propose};
use ritornel_domain::values::{self, ALBUM_CREDIT, Value};
use ritornel_domain::{Facts, Policy, Source};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use super::plan::year;
use super::resident::{claims_for_revision, reset_answers_for_undo};
use super::worker::{ResolverHandle, SnapState};
use super::{rows, unsigned, watermarks};
use crate::lookup_store::{lookups_enabled_in, parse_disc_reply};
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
pub(crate) struct EvidenceKey {
    pub(crate) catalog_rev: i64,
    pub(crate) projected_catalog_rev: i64,
    pub(crate) sidecar_rev: i64,
    pub(crate) lookup_id: i64,
    pub(crate) decision_id: i64,
}

pub(crate) fn evidence_key(connection: &Connection) -> Result<(i64, EvidenceKey), Error> {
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
    pub(crate) key: EvidenceKey,
    pub(crate) folders_with_audio: HashSet<(i64, String)>,
    pub(crate) discs: Vec<InRamDisc>,
    pub(crate) proposals: Vec<CachedProposal>,
    pub(crate) reply_meta: HashMap<i64, (i64, u32)>,
    pub(crate) paths: HashMap<i64, (Id, String, String)>,
}

struct EvidenceSnapshot {
    rev: i64,
    source_names: HashMap<i64, String>,
    public_ids: HashMap<SourceItemKey, [u8; 16]>,
    replies: ReplyMap,
    cache: EvidenceCache,
}

type ReplyMap = HashMap<String, Vec<ReplyRelease>>;
type ReplyMetaMap = HashMap<i64, (i64, u32)>;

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

fn load_evidence_snapshot(connection: &Connection) -> Result<EvidenceSnapshot, Error> {
    let (rev, key) = evidence_key(connection)?;
    let source_names: HashMap<i64, String> = rows(
        connection,
        "SELECT id, name FROM source WHERE role = 'items'",
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
    )?
    .into_iter()
    .collect();
    let has_sidecars: bool = connection.query_row(
        "SELECT EXISTS (SELECT 1 FROM sidecar WHERE current = 1 AND missing_since_ms IS NULL)",
        [],
        |r| r.get(0),
    )?;

    let mut folders_with_audio = HashSet::new();
    let mut item_paths = HashMap::new();
    let mut public_ids = HashMap::new();
    let mut folders: BTreeMap<i64, BTreeMap<String, Vec<AudioFile>>> = BTreeMap::new();
    for (item, pid, source, path, rev_id, present, duration, rate, channels, lossless) in rows(
        connection,
        "SELECT si.id, si.public_uuid, si.source_id, si.provider_key,
                            si.current_revision_id, si.missing_since_ms IS NULL,
                            aa.duration_ms, aa.sample_rate_hz, aa.channel_layout, aa.lossless
                     FROM source_item si
                     LEFT JOIN source_item_revision sr ON sr.id = si.current_revision_id
                     LEFT JOIN audio_asset aa ON aa.id = sr.audio_asset_id
                     WHERE si.item_kind = 'file' AND si.retired_at_ms IS NULL
                     ORDER BY si.source_id, si.provider_key",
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
    )? {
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

    let mut cache = EvidenceCache {
        key,
        folders_with_audio,
        discs: Vec::new(),
        proposals: Vec::new(),
        reply_meta: HashMap::new(),
        paths: item_paths,
    };
    if !has_sidecars {
        return Ok(EvidenceSnapshot {
            rev,
            source_names,
            public_ids,
            replies: HashMap::new(),
            cache,
        });
    }

    let mut sidecars: BTreeMap<i64, BTreeMap<String, Vec<Sidecar>>> = BTreeMap::new();
    for (source, path, rev_id, bytes) in rows(
        connection,
        "SELECT s.source_id, s.rel_path, s.id, zstd_decompress(s.content_zstd)
                 FROM sidecar s
                 WHERE s.current = 1 AND s.missing_since_ms IS NULL
                 ORDER BY s.source_id, s.rel_path",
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
    cache.discs = discs;
    cache.reply_meta = reply_meta;
    Ok(EvidenceSnapshot {
        rev,
        source_names,
        public_ids,
        replies,
        cache,
    })
}

pub(super) fn build_evidence_cache(handle: &ResolverHandle) -> Result<(i64, EvidenceCache), Error> {
    let store = handle.store();
    let (snap, derived) = handle.with_consistent_resident(
        || {
            let snap = store.read_snapshot(load_evidence_snapshot)?;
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
            let derived = propose(
                &state.library,
                &folder_discs,
                &snap.replies,
                &snap.public_ids,
                &Policy::current(),
            );
            Ok((snap, derived))
        },
    )?;
    if snap.cache.discs.is_empty() {
        return Ok((snap.rev, snap.cache));
    }

    let EvidenceSnapshot {
        rev,
        source_names,
        public_ids,
        mut cache,
        ..
    } = snap;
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

    /// Where curation stands, and every open proposal, from one read.
    pub fn curation_list(&self) -> Result<CurationList, Error> {
        let (library_revision, cache, lookups) = self.resolver.evidence_with(lookups_enabled_in)?;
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
                values::apply(&mut after, &chosen);
                let joins: Vec<_> = joining
                    .iter()
                    .map(|(items, onto, group)| values::join_of(&after, items, onto, group))
                    .collect();
                after.answer_joins.extend(joins);
                let shown = values::preview_between(&res.library, &after, &touched_set, &policy);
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
                    library_revision,
                    now: shown.now.into_iter().map(album_shape).collect(),
                    after: shown.after.into_iter().map(album_shape).collect(),
                    recordings_joined: shown.recordings_joined,
                    recordings_parted: shown.recordings_parted,
                    undoes_decision_ids: Vec::new(),
                    values,
                })
            },
        )
    }

    pub fn preview_undo(&self, answers: &[Id]) -> Result<PreviewShown, Error> {
        let policy = Policy::current();
        self.resolver.with_consistent_resident(
            || {
                let answers = answers.to_vec();
                let (library_revision, wm, all, said, touched, undoes, paths) = self
                    .read_snapshot(move |connection| {
                        let wm = watermarks(connection)?;
                        let asked = crate::curation_store::asked_to_undo(connection, &answers)?;
                        let all = crate::curation_store::with_dependents(connection, &asked)?;
                        let (said, touched, undoes) =
                            crate::curation_store::undo_preview_items(connection, &all)?;
                        let paths = paths_of(connection, said.iter().map(|(id, _, _)| *id))?;
                        Ok((unsigned(wm.rev), wm, all, said, touched, undoes, paths))
                    })?;
                Ok(SnapState::NeedResident {
                    rev: wm.rev,
                    cat_rev: wm.catalog_rev,
                    proj_rev: wm.projected_catalog_rev,
                    snap: (library_revision, all, said, touched, undoes, paths),
                })
            },
            |(library_revision, all, said, touched, undoes, paths), res| {
                let undone: HashSet<i64> = all.into_iter().collect();
                let touched_keys: BTreeSet<_> = touched
                    .iter()
                    .copied()
                    .map(SourceItemKey::from_raw)
                    .collect();
                let mut after = res.library.clone();
                reset_answers_for_undo(&mut after, &res.base_facts, &res.raw_curation, &undone)?;
                let shown = values::preview_between(&res.library, &after, &touched_keys, &policy);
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
                    library_revision,
                    now: shown.now.into_iter().map(album_shape).collect(),
                    after: shown.after.into_iter().map(album_shape).collect(),
                    recordings_joined: shown.recordings_joined,
                    recordings_parted: shown.recordings_parted,
                    undoes_decision_ids: undoes.into_iter().map(Into::into).collect(),
                    values,
                })
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::{now_of, values_of};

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
