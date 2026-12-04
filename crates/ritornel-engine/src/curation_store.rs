//! Durable curation decisions (`curation_decision`) and read-only identity
//! diagnostics (`identity.dryRun`, `identity.review`).
//!
//! Every owner curation input—proposal confirmations, declines, stop-asking
//! rules, keep-apart rules, metadata edits, recording exclusions, owner-taught
//! aliases, manual entity merges, release-group choices, presentation settings,
//! preferred releases, and withdrawals—is stored as an append-only row in
//! `curation_decision`. Projections recompute directly from active decisions
//! and member-anchored identity in a single resolution pass.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use ritornel_contract::{
    Answer, AnswerEvidence, AnswerGot, AnswerList, AnswerVerb, AnsweredCandidate, AnsweredLayout,
    AnsweredReply, AnswersParams, Binding, Confirmation, Count, DeclineParams, DryRun,
    DryRunParams, FileFacts, Id, ItemChange, ItemOutcome, LayoutMethod, Nearest,
    Penalties as WirePenalties, PolicyOverrides, PolicyValues, Review, ReviewCause, ReviewList,
};
use ritornel_domain::key::{
    DecisionKey, EntityKey, Key, KeyTag, RecordingKey, ReleaseGroupKey, ReleaseKey, SourceItemKey,
    TrackKey,
};
use ritornel_domain::layout::LAYOUT_VERSION;
use ritornel_domain::library::{
    Candidate, Item, ItemOut, Join, Kind, Library, MetadataEdit, Penalties, Ref, Resolution,
    follow_merge,
};
use ritornel_domain::normalize::{NORMALIZER_VERSION, normalize};
use ritornel_domain::propose::PROPOSER_VERSION;
use ritornel_domain::reply::READER_VERSION;
use ritornel_domain::values::{self, Value};
use ritornel_domain::{EXTRACTOR_VERSION, Policy};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::library_store::Write;
use crate::resolver_task::{
    DirtyHint, EvidenceCache, Plan, ProjectedWrite, Shown, StoredValue, disagree, file_value,
    load_in, method, paths_of, reset_answers_for_undo, revision, rows, unsigned, watermarks,
};
use crate::{Error, LibraryStore, WriteRequest, Written};

const ANSWERS_PAGE: u32 = 50;
const ANSWERS_PAGE_MAX: u32 = 500;
const NO_ACTIVE_EDIT: &str = "no active metadata edit";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct StoredJoin {
    album: String,
    releases: Vec<i64>,
    groups: Vec<i64>,
}

/// Unified JSON payload for answer-ledger decisions (`confirm`, `decline`,
/// `stop_asking`, `keep_apart`, `withdraw`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct AnswerRecord {
    #[serde(skip_serializing_if = "Option::is_none")]
    proposal_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposal_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposal_fingerprint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    candidate: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    about: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    values: Vec<StoredValue>,
    #[serde(skip_serializing_if = "Option::is_none")]
    joins: Option<StoredJoin>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    depends_on: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    items: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    left: Vec<i64>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    right: Vec<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    layout_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reader_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    proposer_version: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence: Option<serde_json::Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MetadataEditRecord {
    entity_kind: String,
    entity_id: i64,
    field: String,
    value: String,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExcludeRecord {
    source_item_id: i64,
    recording_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AliasRecord {
    scope: String,
    name_a: String,
    name_b: String,
    #[serde(default)]
    spelling_a: Option<String>,
    #[serde(default)]
    spelling_b: Option<String>,
    normalizer_version: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityMergeRecord {
    entity_kind: String,
    from_entity_id: i64,
    to_entity_id: i64,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GroupChoiceRecord {
    #[serde(default)]
    release_id: Option<i64>,
    release_group_id: i64,
    #[serde(default)]
    presentation: Option<String>,
}

/// Appends one immutable actor row to `curation_decision` and returns `(id, public_id)`.
fn insert_decision<T: Serialize>(
    write: &Write<'_>,
    kind: &str,
    request: &WriteRequest,
    record: &T,
    withdraws_id: Option<i64>,
) -> Result<(i64, Id), Error> {
    insert_decision_with_id(write, None, kind, request, record, withdraws_id)
}

fn insert_decision_with_id<T: Serialize>(
    write: &Write<'_>,
    explicit_id: Option<i64>,
    kind: &str,
    request: &WriteRequest,
    record: &T,
    withdraws_id: Option<i64>,
) -> Result<(i64, Id), Error> {
    let connection = write.connection();
    let id = write.new_id()?;
    let (actor_kind, actor_session) = request.actor();
    connection
        .prepare_cached(
            "INSERT INTO curation_decision
               (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
                record, withdraws_id, decided_at_ms, rev)
             VALUES (?1, ?2, ?3, 'actor', ?4, ?5, ?6, ?7, ?8, ?9)",
        )?
        .execute(rusqlite::params![
            explicit_id,
            id.as_bytes(),
            kind,
            actor_kind,
            actor_session,
            serde_json::to_string(record)?,
            withdraws_id,
            write.now_ms(),
            write.rev(),
        ])?;
    Ok((connection.last_insert_rowid(), id))
}

fn active_rows_of_kind(connection: &Connection, kind: &str) -> Result<Vec<(i64, String)>, Error> {
    let mut stmt = connection.prepare_cached(
        "SELECT d.id, d.record FROM curation_decision d
         WHERE d.kind = ?1
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id ASC",
    )?;
    let out = stmt
        .query_map([kind], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(out)
}

/// Applies pre-fetched active `(id, kind, record)` rows from `curation_decision`
/// onto `library`, skipping any IDs in `undone`.
pub(crate) fn apply_active_decision_rows(
    library: &mut Library,
    decisions: Vec<(i64, String, String)>,
    undone: &HashSet<i64>,
) -> Result<(), Error> {
    let mut confirm_values: Vec<(i64, StoredValue)> = Vec::new();
    let mut raw_joins: Vec<StoredJoin> = Vec::new();
    let item_keys = |ids: Vec<i64>| ids.into_iter().map(SourceItemKey::from_raw).collect();
    for (id, kind, record) in decisions {
        if undone.contains(&id) {
            continue;
        }
        match kind.as_str() {
            "confirm" | "decline" | "stop_asking" | "keep_apart" => {
                let rec: AnswerRecord = serde_json::from_str(&record)?;
                match kind.as_str() {
                    "confirm" => {
                        confirm_values.extend(rec.values.into_iter().map(|v| (id, v)));
                        if let Some(join) = rec.joins {
                            raw_joins.push(join);
                        }
                    }
                    "decline" => {
                        if let Some(candidate) = rec.candidate {
                            library
                                .noes
                                .not_candidate
                                .push((candidate, item_keys(rec.items)));
                        }
                    }
                    "stop_asking" => {
                        library
                            .noes
                            .stop_asking
                            .push((rec.about, item_keys(rec.items)));
                    }
                    "keep_apart" if rec.about.as_deref().is_none_or(|a| a == "album") => {
                        library
                            .noes
                            .apart
                            .push((item_keys(rec.left), item_keys(rec.right)));
                    }
                    _ => {}
                }
            }
            "metadata_edit" => {
                let rec: MetadataEditRecord = serde_json::from_str(&record)?;
                if let Some(entity_kind) = Kind::parse_entity_kind(&rec.entity_kind) {
                    library.edits.push(MetadataEdit {
                        decision_id: DecisionKey::from_raw(id),
                        kind: entity_kind,
                        entity: EntityKey::from_raw(rec.entity_id),
                        field: rec.field,
                        value: rec.value,
                    });
                }
            }
            "exclude" => {
                let rec: ExcludeRecord = serde_json::from_str(&record)?;
                library.exclusions.insert((
                    SourceItemKey::from_raw(rec.source_item_id),
                    RecordingKey::from_raw(rec.recording_id),
                ));
            }
            "alias" => {
                let rec: AliasRecord = serde_json::from_str(&record)?;
                let scope_kind = match rec.scope.as_str() {
                    "title" => Kind::Recording,
                    "artist" => Kind::Artist,
                    _ => continue,
                };
                if rec.normalizer_version == NORMALIZER_VERSION {
                    library.aliases.push((scope_kind, rec.name_a, rec.name_b));
                } else if let (Some(sa), Some(sb)) = (rec.spelling_a, rec.spelling_b) {
                    let (na, nb) = (normalize(&sa), normalize(&sb));
                    if !na.is_empty() && !nb.is_empty() && na != nb {
                        let pair = if na < nb { (na, nb) } else { (nb, na) };
                        library.aliases.push((scope_kind, pair.0, pair.1));
                    }
                }
            }
            "entity_merge" => {
                let rec: EntityMergeRecord = serde_json::from_str(&record)?;
                fn insert<T: KeyTag>(map: &mut HashMap<Key<T>, Key<T>>, r: &EntityMergeRecord) {
                    map.insert(
                        Key::from_raw(r.from_entity_id),
                        Key::from_raw(r.to_entity_id),
                    );
                }
                match Kind::parse_entity_kind(&rec.entity_kind) {
                    Some(Kind::Artist) => insert(&mut library.artist_merges, &rec),
                    Some(Kind::Recording) => insert(&mut library.recording_merges, &rec),
                    Some(Kind::Release) => insert(&mut library.release_merges, &rec),
                    Some(Kind::TrackAppearance) => insert(&mut library.track_merges, &rec),
                    Some(Kind::ReleaseGroup) | None => {}
                }
            }
            "release_group_choice" | "group_presentation" | "group_preferred_release" => {
                let rec: GroupChoiceRecord = serde_json::from_str(&record)?;
                match kind.as_str() {
                    "release_group_choice" => {
                        if let Some(rel_id) = rec.release_id
                            && let Some(rel) =
                                library.releases.get_mut(&ReleaseKey::from_raw(rel_id))
                        {
                            rel.chosen_group =
                                Some(ReleaseGroupKey::from_raw(rec.release_group_id));
                        }
                    }
                    "group_presentation" => {
                        if let Some(group) = library
                            .groups
                            .get_mut(&ReleaseGroupKey::from_raw(rec.release_group_id))
                        {
                            group.presentation = rec.presentation;
                        }
                    }
                    _ => {
                        if let Some(group) = library
                            .groups
                            .get_mut(&ReleaseGroupKey::from_raw(rec.release_group_id))
                        {
                            group.preferred_release = rec.release_id.map(ReleaseKey::from_raw);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    for join in raw_joins {
        library.answer_joins.push(Join {
            album: join.album,
            releases: join
                .releases
                .into_iter()
                .map(|id| follow_merge(&library.release_merges, ReleaseKey::from_raw(id)))
                .collect(),
            groups: join
                .groups
                .into_iter()
                .map(ReleaseGroupKey::from_raw)
                .collect(),
        });
    }

    if !confirm_values.is_empty() {
        let mut newest: HashMap<(i64, &str), i64> = HashMap::new();
        for (answer, value) in &confirm_values {
            newest
                .entry((value.item, value.field.as_str()))
                .and_modify(|at| *at = (*at).max(*answer))
                .or_insert(*answer);
        }
        let in_force: Vec<Value> = confirm_values
            .iter()
            .filter(|(answer, value)| {
                newest.get(&(value.item, value.field.as_str())) == Some(answer)
            })
            .filter_map(|(_, value)| value.value())
            .collect();
        values::apply(library, &in_force);
    }
    Ok(())
}

/// Active `(source_item_id, recording_id)` exclusions from `curation_decision`,
/// with `recording_id` followed through `entity_successor`.
pub(crate) fn active_exclusions(connection: &Connection) -> Result<Vec<(i64, i64)>, Error> {
    let succ: HashMap<i64, i64> = rows(
        connection,
        "SELECT entity_id, successor_id FROM entity_successor WHERE kind = 'recording'",
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?
    .into_iter()
    .collect();
    active_rows_of_kind(connection, "exclude")?
        .into_iter()
        .map(|(_, record)| {
            let rec: ExcludeRecord = serde_json::from_str(&record)?;
            Ok((
                rec.source_item_id,
                succ.get(&rec.recording_id)
                    .copied()
                    .unwrap_or(rec.recording_id),
            ))
        })
        .collect()
}

/// Active `release_id -> release_group_id` owner choices.
fn release_group_choices(connection: &Connection) -> Result<HashMap<i64, i64>, Error> {
    let mut choices = HashMap::new();
    for (_, record) in active_rows_of_kind(connection, "release_group_choice")? {
        let rec: GroupChoiceRecord = serde_json::from_str(&record)?;
        if let Some(release_id) = rec.release_id {
            choices.insert(release_id, rec.release_group_id);
        }
    }
    Ok(choices)
}

/// Those of `releases` whose files share a bucket key under `bucket` with
/// another release's files; one release alone is kept as it is.
fn shared_releases<K: Ord>(
    releases: &[ReleaseKey],
    files: impl Iterator<Item = i64>,
    was: &HashMap<i64, i64>,
    bucket: impl Fn(i64) -> Option<K>,
) -> Vec<ReleaseKey> {
    if releases.len() < 2 {
        return releases.to_vec();
    }
    let mut on: BTreeMap<K, BTreeSet<ReleaseKey>> = BTreeMap::new();
    for file in files {
        if let (Some(&from), Some(key)) = (was.get(&file), bucket(file)) {
            let from = ReleaseKey::from_raw(from);
            if releases.contains(&from) {
                on.entry(key).or_default().insert(from);
            }
        }
    }
    on.into_values()
        .filter(|from| from.len() > 1)
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

fn withdraw_edit(write: &Write<'_>, request: &WriteRequest, id: i64) -> Result<(), Error> {
    insert_decision(
        write,
        "withdraw",
        request,
        &AnswerRecord::default(),
        Some(id),
    )?;
    Ok(())
}

/// The answers that undoing `answers` undoes: those, and every standing
/// confirm that transitively rests on one of them, oldest first.
pub(crate) fn with_dependents(connection: &Connection, answers: &[i64]) -> Result<Vec<i64>, Error> {
    let mut edges: Vec<(i64, i64)> = Vec::new();
    for (id, record) in active_rows_of_kind(connection, "confirm")? {
        let rec: AnswerRecord = serde_json::from_str(&record)?;
        edges.extend(rec.depends_on.into_iter().map(|dep| (id, dep)));
    }
    let mut all: BTreeSet<i64> = answers.iter().copied().collect();
    loop {
        let before = all.len();
        for &(answer, on) in &edges {
            if all.contains(&on) {
                all.insert(answer);
            }
        }
        if all.len() == before {
            return Ok(all.into_iter().collect());
        }
    }
}

/// The answers an undo names, by row: each one that stands and is not itself
/// a withdrawal.
pub(crate) fn asked_to_undo(connection: &Connection, answers: &[Id]) -> Result<Vec<i64>, Error> {
    if answers.is_empty() {
        return Err(Error::Invalid("undo at least one answer"));
    }
    let mut found = Vec::new();
    for answer in answers {
        let one: Option<(i64, String, bool)> = connection
            .query_row(
                "SELECT id, kind,
                        EXISTS (
                          SELECT 1 FROM curation_decision u
                          WHERE u.withdraws_id = curation_decision.id
                        )
                 FROM curation_decision WHERE public_uuid = ?1",
                [answer.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let (row, kind, undone) = one.ok_or(Error::NotFound("no such answer"))?;
        match kind.as_str() {
            "withdraw" => {
                return Err(Error::Invalid(
                    "an undo is not undone; to say it again, answer again",
                ));
            }
            "confirm" | "decline" | "stop_asking" | "keep_apart" => {}
            _ => return Err(Error::NotFound("no such answer")),
        }
        if undone || found.contains(&row) {
            return Err(Error::Invalid("that answer is undone already"));
        }
        found.push(row);
    }
    Ok(found)
}

/// Values, touched file IDs, and public IDs for the decisions in `all` (used
/// by `corrections.preview` of an undo).
pub(crate) type UndoPreview = (Vec<(i64, String, u32)>, BTreeSet<i64>, Vec<Id>);

pub(crate) fn undo_preview_items(
    connection: &Connection,
    all: &[i64],
) -> Result<UndoPreview, Error> {
    let mut said = Vec::new();
    let mut touched = BTreeSet::new();
    let mut undoes = Vec::new();
    for &id in all {
        let (public, record): ([u8; 16], String) = connection.query_row(
            "SELECT public_uuid, record FROM curation_decision WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        undoes.push(Id::from_bytes(public));
        let rec: AnswerRecord = serde_json::from_str(&record)?;
        for value in rec.values {
            touched.insert(value.item);
            said.push((value.item, value.field, value.ordinal));
        }
        touched.extend(rec.items.into_iter().chain(rec.left).chain(rec.right));
    }
    Ok((said, touched, undoes))
}

fn resolved_releases_by_item(
    resolution: &Resolution,
    library: &Library,
) -> HashMap<i64, Ref<ReleaseKey>> {
    let app_rel: HashMap<Ref<TrackKey>, Option<usize>> = resolution
        .appearances
        .iter()
        .map(|a| (a.r, a.release))
        .collect();
    let mut out = HashMap::new();
    for item in &resolution.items {
        let Some(app) = item.appearance else {
            continue;
        };
        let rel = match app_rel.get(&app).copied() {
            Some(Some(idx)) => resolution.releases.get(idx).map(|r| r.r),
            Some(None) => None,
            None => match app {
                Ref::Row(row) => library
                    .appearances
                    .get(&row)
                    .and_then(|(_, r)| r.map(Ref::Row)),
                Ref::New(_) => None,
            },
        };
        if let Some(rel) = rel {
            out.insert(item.item.raw(), rel);
        }
    }
    out
}

struct Chosen {
    proposal: [u8; 16],
    kind: String,
    fingerprint: String,
    candidate: String,
    release: Option<String>,
    items: Vec<i64>,
    onto: Vec<i64>,
    values: Vec<StoredValue>,
    evidence: serde_json::Value,
}

fn chosen_from_cache(cache: &EvidenceCache, confirmation: &Confirmation) -> Result<Chosen, Error> {
    let cached = cache
        .proposals
        .iter()
        .find(|p| p.id == confirmation.proposal_id)
        .ok_or(Error::NotFound("no such proposal"))?;
    let prop = &cached.proposal;
    if prop.fingerprint != confirmation.fingerprint {
        return Err(Error::PlanStale);
    }
    if (prop.kind == "edition") != confirmation.release.is_some() {
        return Err(Error::Invalid(
            "a yes to an edition names its release, and a yes to an album none",
        ));
    }
    let cand = prop
        .candidates
        .iter()
        .find(|c| {
            c.release_group == confirmation.release_group && c.release == confirmation.release
        })
        .ok_or(Error::NotFound("no such candidate"))?;
    let values: Vec<StoredValue> = cand.values.iter().map(StoredValue::from_value).collect();
    let candidate_json = serde_json::json!({
        "releaseGroup": confirmation.release_group,
        "release": confirmation.release,
        "title": cand.title,
        "artist": cand.artist,
        "primaryType": cand.primary_type,
        "firstDate": cand.first_date,
        "releases": cand.releases,
    });
    let rests_on: Vec<serde_json::Value> = prop
        .rests_on
        .iter()
        .map(|ev| {
            let replied_at_ms = cache
                .reply_meta
                .get(&ev.reply.raw())
                .map_or(0, |&(at, _)| at);
            serde_json::json!({
                "discId": ev.disc_id,
                "lookupResponseId": ev.reply.raw(),
                "repliedAtMs": replied_at_ms,
            })
        })
        .collect();
    let disc_ids: BTreeSet<&str> = prop.rests_on.iter().map(|ev| ev.disc_id.as_str()).collect();
    let layouts: Vec<serde_json::Value> = cache
        .discs
        .iter()
        .filter(|d| disc_ids.contains(d.disc_id.as_str()))
        .map(|d| {
            let found: Vec<serde_json::Value> = d
                .found_ways
                .iter()
                .map(|(m, rev)| serde_json::json!({ "method": m, "sidecarRevisionId": rev }))
                .collect();
            serde_json::json!({
                "discId": d.disc_id,
                "folder": d.folder,
                "found": found,
                "provisional": d.provisional,
            })
        })
        .collect();
    let shown: Vec<serde_json::Value> = prop
        .candidates
        .iter()
        .map(|c| {
            serde_json::json!({
                "releaseGroup": c.release_group,
                "title": c.title,
                "release": c.release,
            })
        })
        .collect();
    let evidence = serde_json::json!({
        "kind": prop.kind,
        "candidate": candidate_json,
        "restsOn": rests_on,
        "layouts": layouts,
        "candidates": shown,
        "values": values,
    });
    Ok(Chosen {
        proposal: *confirmation.proposal_id.as_bytes(),
        kind: prop.kind.to_owned(),
        fingerprint: prop.fingerprint.clone(),
        candidate: confirmation.release_group.clone(),
        release: confirmation.release.clone(),
        items: prop.items.iter().copied().map(SourceItemKey::raw).collect(),
        onto: cand.onto.iter().copied().map(SourceItemKey::raw).collect(),
        values,
        evidence,
    })
}

/// Filter selecting ledger decisions surfaced by `corrections.answers` and
/// `corrections.answer`.
const ANSWER_LEDGER_PREDICATE: &str =
    "(d.kind IN ('confirm', 'decline', 'stop_asking', 'keep_apart')
  OR (d.kind = 'withdraw' AND EXISTS (
    SELECT 1 FROM curation_decision t
    WHERE t.id = d.withdraws_id
      AND t.kind IN ('confirm', 'decline', 'stop_asking', 'keep_apart')
  )))";

const ANSWER_SELECT: &str = "SELECT d.id, d.public_uuid, d.kind, d.record,
    (SELECT t.public_uuid FROM curation_decision t WHERE t.id = d.withdraws_id),
    (SELECT u.public_uuid FROM curation_decision u WHERE u.withdraws_id = d.id),
    d.decided_at_ms
 FROM curation_decision d";

fn decode_answer_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(Answer, serde_json::Value)> {
    let public_id = Id::from_bytes(row.get(1)?);
    let kind: String = row.get(2)?;
    let raw: String = row.get(3)?;
    let rec: AnswerRecord = serde_json::from_str(&raw).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(3, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let undoes = row.get::<_, Option<[u8; 16]>>(4)?.map(Id::from_bytes);
    let undone_by = row.get::<_, Option<[u8; 16]>>(5)?.map(Id::from_bytes);
    let answered_at_ms = unsigned(row.get(6)?);
    let unique_count = |ids: Vec<i64>| ids.into_iter().collect::<HashSet<_>>().len();
    let (verb, files) = match kind.as_str() {
        "confirm" => (
            AnswerVerb::Confirm,
            unique_count(rec.values.iter().map(|v| v.item).collect()),
        ),
        "decline" => (AnswerVerb::Decline, unique_count(rec.items)),
        "stop_asking" => (AnswerVerb::StopAsking, unique_count(rec.items)),
        "keep_apart" => (
            AnswerVerb::KeepApart,
            unique_count(rec.left.into_iter().chain(rec.right).collect()),
        ),
        _ => (AnswerVerb::Undo, 0),
    };
    let evidence = rec.evidence.unwrap_or_default();
    let said = |path: &str| {
        evidence
            .pointer(path)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
    };
    let answer = Answer {
        answer_id: public_id,
        verb,
        proposal_id: rec.proposal_id.and_then(|s| s.parse().ok()),
        release_group: said("/candidate/releaseGroup").or(rec.candidate),
        kind: rec.proposal_kind,
        release: said("/candidate/release"),
        title: said("/candidate/title"),
        undoes,
        undone_by,
        files: u32::try_from(files).unwrap_or(u32::MAX),
        answered_at_ms,
    };
    Ok((answer, evidence))
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct Kept {
    candidate: Option<AnsweredCandidate>,
    candidates: Vec<AnsweredCandidate>,
    rests_on: Vec<KeptReply>,
    layouts: Vec<KeptLayout>,
    values: Vec<StoredValue>,
    rests_on_answers: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct KeptReply {
    disc_id: String,
    replied_at_ms: i64,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct KeptLayout {
    disc_id: String,
    folder: String,
    found: serde_json::Value,
    provisional: bool,
}

/// Active metadata edit ID for `(kind, entity_id, field)`, if any.
fn find_active_metadata_edit(
    connection: &Connection,
    kind: Kind,
    entity_id: i64,
    field: &str,
) -> Result<Option<i64>, Error> {
    for (id, record) in active_rows_of_kind(connection, "metadata_edit")?
        .into_iter()
        .rev()
    {
        let rec: MetadataEditRecord = serde_json::from_str(&record)?;
        if Kind::parse_entity_kind(&rec.entity_kind) == Some(kind)
            && rec.entity_id == entity_id
            && rec.field == field
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

fn entity_id_by_public(connection: &Connection, kind: Kind, entity: Id) -> Result<i64, Error> {
    connection
        .query_row(
            "SELECT id FROM entity WHERE public_uuid = ?1 AND kind = ?2",
            (entity.as_bytes(), kind.entity_kind()),
            |row| row.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("no such entity"))
}

impl LibraryStore {
    fn replayed_curation(&self, request: &WriteRequest) -> Result<Option<ProjectedWrite>, Error> {
        let Some(command) = &request.command else {
            return Ok(None);
        };
        let Some(written) = self.replay(command)? else {
            return Ok(None);
        };
        let wm = self.read(watermarks)?;
        Ok(Some(ProjectedWrite {
            projected: wm.projected_catalog_rev >= written.revision,
            projected_catalog_revision: wm.projected_catalog_rev,
            written,
        }))
    }

    fn finish_curation_write(&self, written: Written, hint: DirtyHint) -> ProjectedWrite {
        if written.replayed {
            let projected_catalog_revision = self
                .read(watermarks)
                .map(|wm| wm.projected_catalog_rev)
                .unwrap_or_default();
            return ProjectedWrite {
                projected: projected_catalog_revision >= written.revision,
                projected_catalog_revision,
                written,
            };
        }
        let wait = self.wait_for_projection(written.catalog_revision, hint);
        ProjectedWrite {
            written,
            projected: wait.projected,
            projected_catalog_revision: wait.projected_catalog_revision,
        }
    }

    /// Says yes to proposals, each with its candidate and the fingerprint it
    /// was shown. Commits durable `curation_decision` rows, releases the
    /// writer lock, then wakes `ResolverTask` to project the dirty clusters.
    pub fn confirm<F>(
        &self,
        request: WriteRequest,
        confirmations: Vec<Confirmation>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Vec<(Id, Id)>, bool) -> String + Send + 'static,
    {
        if let Some(replayed) = self.replayed_curation(&request)? {
            return Ok(replayed);
        }
        if confirmations.is_empty() {
            return Err(Error::Invalid("confirm at least one proposal"));
        }
        let settled_wait = self.catch_up_catalog()?;
        let settled = settled_wait.resolved != crate::Resolved::default();
        let (_, cache) = self.resolver().evidence()?;
        let mut seen = HashSet::new();
        let mut all = Vec::new();
        for confirmation in &confirmations {
            if !seen.insert(confirmation.proposal_id) {
                return Err(Error::Invalid(
                    "a proposal is answered once, with one candidate",
                ));
            }
            all.push(chosen_from_cache(&cache, confirmation)?);
        }
        let mut asked: Vec<(usize, Chosen)> = all.into_iter().enumerate().collect();
        asked.sort_by_key(|(_, one)| one.kind == "edition");
        let (positions, all): (Vec<usize>, Vec<Chosen>) = asked.into_iter().unzip();

        let each: Vec<Vec<Value>> = all
            .iter()
            .map(|one| one.values.iter().filter_map(StoredValue::value).collect())
            .collect();
        if disagree(&each) {
            return Err(Error::Invalid("the answers disagree about a file"));
        }

        let mut said: Vec<Value> = all
            .iter()
            .flat_map(|one| &one.values)
            .filter_map(StoredValue::value)
            .collect();
        said.sort();
        said.dedup();
        let albums_said: Vec<Value> = all
            .iter()
            .filter(|one| one.kind == "album")
            .flat_map(|one| &one.values)
            .filter_map(StoredValue::value)
            .collect();
        let with_edition = all.iter().any(|one| one.kind == "edition");
        let touched: Vec<SourceItemKey> = all
            .iter()
            .flat_map(|one| one.items.iter().chain(&one.onto).copied())
            .chain(all.iter().flat_map(|one| one.values.iter().map(|v| v.item)))
            .map(SourceItemKey::from_raw)
            .collect();
        let extra_groups: Vec<&str> = all.iter().map(|o| o.candidate.as_str()).collect();
        let policy = Policy::current();

        type StandingValues = HashMap<(i64, String), Vec<(i64, Option<String>)>>;
        let (snap_cat_rev, mut standing_by_item_field, joins, resolved_shown) =
            self.resolver().with_resident(|res| {
                let snap_cat_rev = res.shown.catalog_revision;
                let mut standing: StandingValues = HashMap::new();
                for (id, kind, record) in &res.raw_curation {
                    if kind != "confirm" {
                        continue;
                    }
                    let rec: AnswerRecord = serde_json::from_str(record)?;
                    for value in rec.values {
                        standing
                            .entry((value.item, value.field))
                            .or_default()
                            .push((*id, value.value));
                    }
                }
                for one in all.iter().filter(|one| one.kind == "edition") {
                    for &item in &one.items {
                        let here = all.iter().any(|other| {
                            other.values.iter().any(|value| {
                                value.item == item
                                    && value.field == "mb_release_group"
                                    && value.value.as_deref() == Some(one.candidate.as_str())
                            })
                        });
                        let stood = standing
                            .get(&(item, "mb_release_group".to_owned()))
                            .is_some_and(|entries| {
                                entries
                                    .iter()
                                    .any(|(_, v)| v.as_deref() == Some(one.candidate.as_str()))
                            });
                        if !here && !stood {
                            return Err(Error::Invalid(
                                "an edition is said with or after the album of its discs",
                            ));
                        }
                    }
                }
                let touched_set: HashSet<SourceItemKey> = touched.iter().copied().collect();
                let mut probe = Library {
                    items: res
                        .library
                        .items
                        .iter()
                        .filter(|it| touched_set.contains(&it.id))
                        .cloned()
                        .collect(),
                    ..Library::default()
                };
                values::apply(&mut probe, &said);
                let slice = res.index.slice_for_simulation(
                    &res.library,
                    &policy,
                    &touched,
                    &probe.items,
                    &extra_groups,
                );
                let was: HashMap<i64, i64> = slice
                    .library
                    .items
                    .iter()
                    .filter_map(|it| Some((it.id.raw(), res.canonical_release_of(it)?)))
                    .collect();
                let mut sim_lib = slice.library.clone();
                let album_keys = if with_edition {
                    let mut alone = sim_lib.clone();
                    values::apply(&mut alone, &albums_said);
                    Some(values::release_keys(&alone))
                } else {
                    None
                };
                values::apply(&mut sim_lib, &said);
                let raw_joins: Vec<Join> = all
                    .iter()
                    .map(|one| {
                        let items: Vec<SourceItemKey> = one
                            .items
                            .iter()
                            .copied()
                            .map(SourceItemKey::from_raw)
                            .collect();
                        let onto: Vec<SourceItemKey> = one
                            .onto
                            .iter()
                            .copied()
                            .map(SourceItemKey::from_raw)
                            .collect();
                        values::join_of(&sim_lib, &items, &onto, &one.candidate)
                    })
                    .collect();
                sim_lib.answer_joins.extend(raw_joins.iter().cloned());
                let sim_res = slice.resolve(&sim_lib, &policy);
                let now = resolved_releases_by_item(&sim_res, &sim_lib);
                let resolved_shown = Plan::changes_shown_for_scope(
                    sim_res,
                    slice.scope,
                    &sim_lib,
                    &res.shown,
                    policy.version,
                );
                let joins: Vec<Join> = raw_joins
                    .into_iter()
                    .zip(&all)
                    .map(|(mut join, one)| {
                        let files = one.items.iter().chain(&one.onto).copied();
                        join.releases = shared_releases(&join.releases, files.clone(), &was, |f| {
                            now.get(&f).copied()
                        });
                        if let (Some(keys), "album") = (album_keys.as_ref(), one.kind.as_str()) {
                            join.releases = shared_releases(&join.releases, files, &was, |f| {
                                keys.get(&SourceItemKey::from_raw(f)).map(String::as_str)
                            });
                        }
                        join
                    })
                    .collect();
                Ok((snap_cat_rev, standing, joins, resolved_shown))
            })?;
        let shown = resolved_shown || settled;

        let written = self.write(request, move |write| {
            let connection = write.connection();
            if watermarks(connection)?.catalog_rev != snap_cat_rev {
                return Err(Error::PlanStale);
            }
            let base_id: i64 = connection.query_row(
                "SELECT coalesce(max(id), 0) FROM curation_decision",
                [],
                |row| row.get(0),
            )?;
            let planned_ids: Vec<i64> = (1..=all.len() as i64)
                .map(|offset| base_id + offset)
                .collect();
            for (&row_id, one) in planned_ids.iter().zip(&all) {
                for value in &one.values {
                    standing_by_item_field
                        .entry((value.item, value.field.clone()))
                        .or_default()
                        .push((row_id, value.value.clone()));
                }
            }
            let mut written = Vec::new();
            for ((&row_id, one), join) in planned_ids.iter().zip(&all).zip(joins) {
                let mut depends_on: BTreeSet<i64> = BTreeSet::new();
                let dep_fields: &[&str] = if one.kind == "edition" {
                    &["mb_release_group", "mb_release"]
                } else if one.values.iter().any(|value| value.origin == "library") {
                    &["album", "album_artist", "mb_album_artist"]
                } else {
                    &[]
                };
                if !dep_fields.is_empty() {
                    let dep_items: Box<dyn Iterator<Item = i64>> = if one.kind == "edition" {
                        Box::new(one.items.iter().chain(&one.onto).copied())
                    } else {
                        Box::new(one.onto.iter().copied())
                    };
                    for item in dep_items {
                        for &field in dep_fields {
                            if let Some(entries) =
                                standing_by_item_field.get(&(item, field.to_owned()))
                            {
                                depends_on.extend(
                                    entries.iter().map(|(id, _)| *id).filter(|&id| id != row_id),
                                );
                            }
                        }
                    }
                }
                let stored_join =
                    (!join.releases.is_empty() || !join.groups.is_empty()).then(|| StoredJoin {
                        album: join.album,
                        releases: join.releases.into_iter().map(ReleaseKey::raw).collect(),
                        groups: join.groups.into_iter().map(ReleaseGroupKey::raw).collect(),
                    });
                let proposal_id = Id::from_bytes(one.proposal);
                let record = AnswerRecord {
                    proposal_kind: Some(one.kind.clone()),
                    proposal_id: Some(proposal_id.to_string()),
                    proposal_fingerprint: Some(one.fingerprint.clone()),
                    candidate: Some(one.release.clone().unwrap_or_else(|| one.candidate.clone())),
                    values: one.values.clone(),
                    joins: stored_join,
                    depends_on: depends_on.into_iter().collect(),
                    layout_version: Some(LAYOUT_VERSION),
                    reader_version: Some(READER_VERSION),
                    proposer_version: Some(PROPOSER_VERSION),
                    evidence: Some(one.evidence.clone()),
                    ..Default::default()
                };
                let (_, id) = insert_decision_with_id(
                    write,
                    Some(row_id),
                    "confirm",
                    &request,
                    &record,
                    None,
                )?;
                written.push((id, proposal_id));
            }
            write.advance_catalog_revision();
            write.changes_nothing_shown();
            let mut in_order: Vec<(usize, (Id, Id))> = positions.into_iter().zip(written).collect();
            in_order.sort_by_key(|(at, _)| *at);
            let written = in_order.into_iter().map(|(_, pair)| pair).collect();
            Ok(finish(write.rev(), written, shown))
        })?;
        Ok(self.finish_curation_write(written, DirtyHint::Items(touched)))
    }

    /// Undoes answers, with every standing answer that rests on one of them.
    pub fn undo<F>(
        &self,
        request: WriteRequest,
        answers: Vec<Id>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Vec<(Id, Id)>, bool) -> String + Send + 'static,
    {
        if let Some(replayed) = self.replayed_curation(&request)? {
            return Ok(replayed);
        }
        let settled = self.catch_up_catalog()?.resolved != crate::Resolved::default();
        let (snap_cat_rev, asked, all, details, touched) =
            self.read_snapshot(move |connection| {
                let cat_rev = watermarks(connection)?.catalog_rev;
                let asked = asked_to_undo(connection, &answers)?;
                let all = with_dependents(connection, &asked)?;
                let mut details: HashMap<i64, (Id, String, AnswerRecord)> =
                    HashMap::with_capacity(all.len());
                let mut touched = BTreeSet::new();
                let mut stmt = connection.prepare_cached(
                    "SELECT public_uuid, kind, record FROM curation_decision WHERE id = ?1",
                )?;
                for &row in &all {
                    let (public, kind, raw): ([u8; 16], String, String) =
                        stmt.query_row([row], |f| Ok((f.get(0)?, f.get(1)?, f.get(2)?)))?;
                    let rec: AnswerRecord = serde_json::from_str(&raw)?;
                    touched.extend(rec.values.iter().map(|v| v.item));
                    touched.extend(rec.items.iter().chain(&rec.left).chain(&rec.right).copied());
                    details.insert(row, (Id::from_bytes(public), kind, rec));
                }
                Ok((cat_rev, asked, all, details, touched))
            })?;
        let touched_keys: Vec<SourceItemKey> =
            touched.into_iter().map(SourceItemKey::from_raw).collect();
        let undone: HashSet<i64> = all.iter().copied().collect();
        let policy = Policy::current();
        let resolved_shown = if touched_keys.is_empty() {
            false
        } else {
            self.resolver().with_resident(|res| {
                if res.shown.catalog_revision != snap_cat_rev {
                    return Err(Error::PlanStale);
                }
                let seed_set: HashSet<SourceItemKey> = touched_keys.iter().copied().collect();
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
                let slice = res.index.slice_for_simulation(
                    &res.library,
                    &policy,
                    &touched_keys,
                    &probe.items,
                    &[],
                );
                let mut sim_lib = slice.library.clone();
                reset_answers_for_undo(&mut sim_lib, &res.base_facts, &res.raw_curation, &undone)?;
                let sim_res = slice.resolve(&sim_lib, &policy);
                Ok(Plan::changes_shown_for_scope(
                    sim_res,
                    slice.scope,
                    &sim_lib,
                    &res.shown,
                    policy.version,
                ))
            })?
        };
        let shown = resolved_shown || settled;

        let written = self.write(request, move |write| {
            if watermarks(write.connection())?.catalog_rev != snap_cat_rev {
                return Err(Error::PlanStale);
            }
            let undoing: HashSet<i64> = all.iter().copied().collect();
            let mut written = Vec::new();
            for row in all {
                let Some((answer, kind, rec)) = details.get(&row) else {
                    continue;
                };
                let mut evidence = serde_json::Map::new();
                evidence.insert("undoes".to_owned(), serde_json::json!(answer.to_string()));
                if !asked.contains(&row) && kind == "confirm" {
                    let on: Vec<String> = rec
                        .depends_on
                        .iter()
                        .copied()
                        .filter(|dep| undoing.contains(dep))
                        .collect::<BTreeSet<_>>()
                        .into_iter()
                        .filter_map(|dep| details.get(&dep).map(|(id, _, _)| id.to_string()))
                        .collect();
                    evidence.insert("restsOnAnswers".to_owned(), serde_json::json!(on));
                }
                let withdraw = AnswerRecord {
                    evidence: Some(serde_json::Value::Object(evidence)),
                    ..Default::default()
                };
                let (_, id) = insert_decision(write, "withdraw", &request, &withdraw, Some(row))?;
                written.push((id, *answer));
            }
            write.mark_curation_only();
            write.advance_catalog_revision();
            write.changes_nothing_shown();
            Ok(finish(write.rev(), written, shown))
        })?;
        let hint = if touched_keys.is_empty() {
            DirtyHint::All
        } else {
            DirtyHint::Items(touched_keys)
        };
        Ok(self.finish_curation_write(written, hint))
    }

    /// `corrections.decline`: not this candidate for a proposal's files, or
    /// ask no more about them, in one write.
    pub fn decline<F>(
        &self,
        request: WriteRequest,
        params: DeclineParams,
        finish: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(i64, Vec<(Id, Id)>, bool) -> String + Send + 'static,
    {
        let _ = self.catch_up_catalog()?;
        let (_, cache) = self.resolver().evidence()?;
        let cached = cache
            .proposals
            .iter()
            .find(|p| p.id == params.proposal_id)
            .ok_or(Error::NotFound("no such proposal"))?;
        let prop = &cached.proposal;
        if prop.fingerprint != params.fingerprint {
            return Err(Error::PlanStale);
        }
        let kind = prop.kind.to_owned();
        let fingerprint = prop.fingerprint.clone();
        let items: Vec<i64> = prop.items.iter().copied().map(SourceItemKey::raw).collect();
        let mut shown: Option<(Option<String>, String, String)> = None;
        let candidate = if params.stop_asking {
            if params.release_group.is_some() || params.release.is_some() {
                return Err(Error::Invalid(
                    "say no to a candidate, or stop asking, not both",
                ));
            }
            None
        } else {
            if params.release_group.is_none() && params.release.is_none() {
                return Err(Error::Invalid("name the candidate to say no to"));
            }
            let cand = prop
                .candidates
                .iter()
                .find(|c| {
                    params
                        .release_group
                        .as_deref()
                        .is_none_or(|rg| c.release_group == rg)
                        && c.release == params.release
                })
                .ok_or(Error::NotFound("no such candidate"))?;
            shown = Some((
                cand.title.clone(),
                cand.artist.clone(),
                cand.release_group.clone(),
            ));
            Some(
                params
                    .release
                    .clone()
                    .unwrap_or_else(|| cand.release_group.clone()),
            )
        };
        let evidence = serde_json::json!({
            "kind": kind,
            "candidate": shown.map(|(title, artist, group)| serde_json::json!({
                "releaseGroup": group,
                "release": params.release,
                "title": title,
                "artist": artist,
            })),
            "files": items.len(),
        });
        let (decision_kind, about) = if params.stop_asking {
            ("stop_asking", Some(kind.clone()))
        } else {
            ("decline", None)
        };
        let record = AnswerRecord {
            proposal_kind: Some(kind),
            proposal_id: Some(params.proposal_id.to_string()),
            proposal_fingerprint: Some(fingerprint),
            candidate,
            about,
            items,
            layout_version: Some(LAYOUT_VERSION),
            reader_version: Some(READER_VERSION),
            proposer_version: Some(PROPOSER_VERSION),
            evidence: Some(evidence),
            ..Default::default()
        };
        let proposal_id = params.proposal_id;
        let written = self.write(request, move |write| {
            let (_, id) = insert_decision(write, decision_kind, &request, &record, None)?;
            write.mark_curation_only();
            write.changes_nothing_shown();
            Ok(finish(write.rev(), vec![(id, proposal_id)], false))
        })?;
        Ok(written)
    }

    /// `corrections.keepApart`: the files on two releases now are never on one
    /// release or in one release group.
    pub fn keep_apart<F>(
        &self,
        request: WriteRequest,
        releases: Vec<Id>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        if let Some(replayed) = self.replayed_curation(&request)? {
            return Ok(replayed);
        }
        let [one, other] = releases.as_slice() else {
            return Err(Error::Invalid("name two releases to keep apart"));
        };
        let (one, other) = (*one, *other);
        let settled_wait = self.catch_up_catalog()?;
        let settled = settled_wait.resolved != crate::Resolved::default();
        let (snap_cat_rev, left, right) = self.read_snapshot(move |connection| {
            let cat_rev = watermarks(connection)?.catalog_rev;
            let chosen_groups = release_group_choices(connection)?;
            let files_of = |release: &Id| -> Result<(Vec<i64>, Option<i64>), Error> {
                let row: Option<i64> = connection
                    .query_row(
                        "SELECT coalesce(s.successor_id, r.id)
                         FROM release r LEFT JOIN entity_successor s ON s.entity_id = r.id
                         WHERE r.public_id = ?1",
                        [release.as_bytes()],
                        |found| found.get(0),
                    )
                    .optional()?;
                let row = row.ok_or(Error::NotFound("no such release"))?;
                let files = connection
                    .prepare_cached(
                        "SELECT a.source_item_id FROM assignment a
                         JOIN source_item si ON si.id = a.source_item_id
                         JOIN track_appearance ta ON ta.id = a.appearance_id
                         LEFT JOIN entity_successor s ON s.entity_id = ta.release_id
                         WHERE a.superseded_at_ms IS NULL
                           AND coalesce(s.successor_id, ta.release_id) = ?1
                           AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
                         ORDER BY a.source_item_id",
                    )?
                    .query_map([row], |found| found.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((files, chosen_groups.get(&row).copied()))
            };
            let ((left, left_chosen), (right, right_chosen)) = (files_of(&one)?, files_of(&other)?);
            if left.is_empty() || right.is_empty() || left == right {
                return Err(Error::Invalid(
                    "keep apart two releases that each have files of their own",
                ));
            }
            if left_chosen.is_some() && left_chosen == right_chosen {
                return Err(Error::Invalid(
                    "the two releases are of a group chosen for both, so they stay together",
                ));
            }
            Ok((cat_rev, left, right))
        })?;
        let left_keys: Vec<SourceItemKey> =
            left.iter().copied().map(SourceItemKey::from_raw).collect();
        let right_keys: Vec<SourceItemKey> =
            right.iter().copied().map(SourceItemKey::from_raw).collect();
        let mut touched = left_keys.clone();
        touched.extend(right_keys.iter().copied());
        let policy = Policy::current();
        let resolved_shown = self.resolver().with_resident(|res| {
            if res.shown.catalog_revision != snap_cat_rev {
                return Err(Error::PlanStale);
            }
            let slice = res
                .index
                .slice_for_simulation(&res.library, &policy, &touched, &[], &[]);
            let mut sim_lib = slice.library.clone();
            sim_lib.noes.apart.push((left_keys, right_keys));
            let sim_res = slice.resolve(&sim_lib, &policy);
            Ok(Plan::changes_shown_for_scope(
                sim_res,
                slice.scope,
                &sim_lib,
                &res.shown,
                policy.version,
            ))
        })?;
        let shown = resolved_shown || settled;
        let evidence = serde_json::json!({
            "releases": [one.to_string(), other.to_string()],
            "files": [left.len(), right.len()],
        });
        let record = AnswerRecord {
            about: Some("album".to_owned()),
            left,
            right,
            layout_version: Some(LAYOUT_VERSION),
            reader_version: Some(READER_VERSION),
            proposer_version: Some(PROPOSER_VERSION),
            evidence: Some(evidence),
            ..Default::default()
        };
        let written = self.write(request, move |write| {
            if watermarks(write.connection())?.catalog_rev != snap_cat_rev {
                return Err(Error::PlanStale);
            }
            let (_, id) = insert_decision(write, "keep_apart", &request, &record, None)?;
            write.mark_curation_only();
            write.advance_catalog_revision();
            write.changes_nothing_shown();
            Ok(finish(write.rev(), id, shown))
        })?;
        Ok(self.finish_curation_write(written, DirtyHint::Items(touched)))
    }

    /// `corrections.answers`: one page of the answer ledger, newest first.
    pub fn answers(&self, params: AnswersParams) -> Result<AnswerList, Error> {
        self.read_snapshot(move |connection| {
            let revision = revision(connection)?;
            let before: Option<i64> = match params.before {
                Some(answer) => Some(
                    connection
                        .query_row(
                            &format!(
                                "SELECT d.id FROM curation_decision d
                                 WHERE d.public_uuid = ?1 AND {ANSWER_LEDGER_PREDICATE}"
                            ),
                            [answer.as_bytes()],
                            |row| row.get(0),
                        )
                        .optional()?
                        .ok_or(Error::NotFound("no such answer"))?,
                ),
                None => None,
            };
            let limit = params
                .limit
                .unwrap_or(ANSWERS_PAGE)
                .clamp(1, ANSWERS_PAGE_MAX);
            let more = i64::from(limit) + 1;
            let mut listed: Vec<(Answer, serde_json::Value)> = connection
                .prepare_cached(&format!(
                    "{ANSWER_SELECT} WHERE {ANSWER_LEDGER_PREDICATE} AND d.id < ?1
                     ORDER BY d.id DESC LIMIT ?2"
                ))?
                .query_map((before.unwrap_or(i64::MAX), more), decode_answer_row)?
                .collect::<Result<_, _>>()?;
            let next = if listed.len() > usize::try_from(limit).unwrap_or(usize::MAX) {
                listed.pop();
                listed.last().map(|(answer, _)| answer.answer_id)
            } else {
                None
            };
            Ok(AnswerList {
                library_revision: revision,
                answers: listed.into_iter().map(|(answer, _)| answer).collect(),
                next,
            })
        })
    }

    /// `corrections.answer`: one answer, with what it rested on and said.
    pub fn answer(&self, id: Id) -> Result<AnswerGot, Error> {
        self.read_snapshot(move |connection| {
            let revision = revision(connection)?;
            let (answer, evidence_val) = connection
                .prepare_cached(&format!(
                    "{ANSWER_SELECT} WHERE d.public_uuid = ?1 AND {ANSWER_LEDGER_PREDICATE}"
                ))?
                .query_row([id.as_bytes()], decode_answer_row)
                .optional()?
                .ok_or(Error::NotFound("no such answer"))?;
            let evidence: Kept = serde_json::from_value(evidence_val)?;
            let paths = paths_of(connection, evidence.values.iter().map(|value| value.item))?;
            let methods = |found: &serde_json::Value| -> Vec<LayoutMethod> {
                found
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|way| way.get("method")?.as_str())
                    .filter_map(method)
                    .collect()
            };
            Ok(AnswerGot {
                library_revision: revision,
                answer,
                evidence: AnswerEvidence {
                    candidate: evidence.candidate,
                    candidates: evidence.candidates,
                    replies: evidence
                        .rests_on
                        .into_iter()
                        .map(|rest| AnsweredReply {
                            disc_id: rest.disc_id,
                            replied_at_ms: unsigned(rest.replied_at_ms),
                        })
                        .collect(),
                    layouts: evidence
                        .layouts
                        .into_iter()
                        .map(|layout| AnsweredLayout {
                            methods: methods(&layout.found),
                            disc_id: layout.disc_id,
                            folder: layout.folder,
                            provisional: layout.provisional,
                        })
                        .collect(),
                    values: evidence
                        .values
                        .into_iter()
                        .map(|value| {
                            file_value(
                                &paths,
                                value.item,
                                value.field,
                                value.ordinal,
                                value.value,
                                None,
                            )
                        })
                        .collect(),
                    rests_on: evidence
                        .rests_on_answers
                        .iter()
                        .filter_map(|text| text.parse().ok())
                        .collect(),
                },
            })
        })
    }

    /// Records a metadata edit on the exact entity named, withdraws any prior
    /// active edit on that same `(kind, entity, field)`, releases the writer
    /// lock, and waits for `ResolverTask` to project the dirty cluster.
    pub fn set_metadata_edit(
        &self,
        request: WriteRequest,
        kind: Kind,
        entity: Id,
        field: &str,
        value: &str,
    ) -> Result<ProjectedWrite, Error> {
        if value.is_empty() {
            return Err(Error::Invalid("an edit value may not be empty"));
        }
        match (kind, field) {
            (Kind::Artist, "name")
            | (Kind::Recording, "title")
            | (Kind::TrackAppearance, "title")
            | (Kind::Release, "album") => {}
            (Kind::Release, "date") | (Kind::ReleaseGroup, "original_date") => {
                if ritornel_domain::extract::parse_date(value).is_none() {
                    return Err(Error::Invalid(
                        "a date edit must be YYYY, YYYY-MM, or YYYY-MM-DD",
                    ));
                }
            }
            (Kind::ReleaseGroup, "primary_type") => {
                if !matches!(value, "album" | "single" | "ep" | "broadcast" | "other") {
                    return Err(Error::Invalid("unknown release-group primary_type"));
                }
            }
            _ => {
                return Err(Error::Invalid(
                    "unsupported metadata edit field for entity kind",
                ));
            }
        }
        let field = field.to_owned();
        let value = value.to_owned();
        let touched = Arc::new(AtomicI64::new(0));
        let slot = Arc::clone(&touched);
        #[cfg(test)]
        let t_dec = std::time::Instant::now();
        let written = self.write(request, move |write| {
            let connection = write.connection();
            let entity_id = entity_id_by_public(connection, kind, entity)?;
            if let Some(prior_id) = find_active_metadata_edit(connection, kind, entity_id, &field)?
            {
                withdraw_edit(write, &request, prior_id)?;
            }
            let record = MetadataEditRecord {
                entity_kind: kind.entity_kind().to_owned(),
                entity_id,
                field,
                value,
            };
            insert_decision(write, "metadata_edit", &request, &record, None)?;
            write.mark_curation_only();
            write.advance_catalog_revision();
            write.changes_nothing_shown();
            slot.store(entity_id, Ordering::Relaxed);
            Ok(serde_json::to_string(&write.rev())?)
        })?;
        #[cfg(test)]
        self.record_decision_us(t_dec.elapsed().as_micros() as u64);
        let hint = match touched.load(Ordering::Relaxed) {
            0 => DirtyHint::All,
            id => DirtyHint::Entities(vec![(kind, EntityKey::from_raw(id))]),
        };
        Ok(self.finish_curation_write(written, hint))
    }

    /// Withdraws the active metadata edit on the exact entity named, releases
    /// the writer lock, and waits for `ResolverTask` to project the dirty
    /// cluster. Returns `Ok(None)` without taking a revision when that named
    /// row has no active edit on `field`.
    pub fn withdraw_metadata_edit(
        &self,
        request: WriteRequest,
        kind: Kind,
        entity: Id,
        field: &str,
    ) -> Result<Option<ProjectedWrite>, Error> {
        if field.is_empty() {
            return Err(Error::Invalid("an edit must name a field"));
        }
        let field = field.to_owned();
        let touched = Arc::new(AtomicI64::new(0));
        let slot = Arc::clone(&touched);
        match self.write(request, move |write| {
            let connection = write.connection();
            let entity_id = entity_id_by_public(connection, kind, entity)?;
            let Some(active_id) = find_active_metadata_edit(connection, kind, entity_id, &field)?
            else {
                return Err(Error::Invalid(NO_ACTIVE_EDIT));
            };
            withdraw_edit(write, &request, active_id)?;
            write.mark_curation_only();
            write.advance_catalog_revision();
            write.changes_nothing_shown();
            slot.store(entity_id, Ordering::Relaxed);
            Ok(serde_json::to_string(&write.rev())?)
        }) {
            Ok(written) => {
                let hint = match touched.load(Ordering::Relaxed) {
                    0 => DirtyHint::All,
                    id => DirtyHint::Entities(vec![(kind, EntityKey::from_raw(id))]),
                };
                Ok(Some(self.finish_curation_write(written, hint)))
            }
            Err(Error::Invalid(NO_ACTIVE_EDIT)) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

// ---------------------------------------------------------------------------
// Read-only identity diagnostics: `identity.dryRun` and `identity.review`
// ---------------------------------------------------------------------------

struct StoredDecision {
    resolver_version: i64,
    score: Option<f64>,
    needs_review: bool,
    runner_up_gap: Option<f64>,
    evidence: String,
}

struct DiagnosticRows {
    revision: u64,
    claims_stale: bool,
    items: HashMap<SourceItemKey, (Id, String)>,
    recordings: HashMap<RecordingKey, Id>,
    releases: HashMap<ReleaseKey, (Id, Option<String>)>,
    decisions: HashMap<SourceItemKey, StoredDecision>,
}

#[derive(Debug, Default, Deserialize)]
struct StoredEvidence {
    #[serde(default)]
    candidates: Vec<StoredCandidate>,
    #[serde(default)]
    contradictions: Vec<String>,
    #[serde(default)]
    withheld: Option<StoredWithheld>,
}

#[derive(Debug, Deserialize)]
struct StoredCandidate {
    item: i64,
    distance: f64,
}

#[derive(Debug, Deserialize)]
struct StoredWithheld {
    cause: String,
    recording: Option<i64>,
}

fn diag_unsigned(number: i64) -> Option<u64> {
    u64::try_from(number).ok()
}

fn diagnostic_rows_in(connection: &Connection) -> Result<DiagnosticRows, Error> {
    let revision: i64 =
        connection.query_row("SELECT rev FROM library_meta WHERE id = 1", [], |row| {
            row.get(0)
        })?;
    let claims_stale = connection.query_row(
        "SELECT EXISTS (
           SELECT 1 FROM source_item si
           JOIN source_item_revision sr ON sr.id = si.current_revision_id
           LEFT JOIN source_item_facts f ON f.revision_id = sr.id
           WHERE si.item_kind = 'file'
             AND (f.revision_id IS NULL OR f.extractor_version <> ?1)
         )",
        [EXTRACTOR_VERSION],
        |row| row.get(0),
    )?;
    let items = rows(
        connection,
        "SELECT id, public_id, provider_key FROM source_item WHERE item_kind = 'file'",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                (Id::from_bytes(row.get(1)?), row.get::<_, String>(2)?),
            ))
        },
    )?;
    let recordings = rows(connection, "SELECT id, public_id FROM recording", |row| {
        Ok((
            RecordingKey::from_raw(row.get(0)?),
            Id::from_bytes(row.get(1)?),
        ))
    })?;
    let releases = rows(
        connection,
        "SELECT id, public_id, display_title FROM release",
        |row| {
            Ok((
                ReleaseKey::from_raw(row.get(0)?),
                (Id::from_bytes(row.get(1)?), row.get(2)?),
            ))
        },
    )?;
    let decisions = rows(
        connection,
        "SELECT a.source_item_id, d.score, d.needs_review, d.runner_up_gap, d.evidence_json,
                d.resolver_version
         FROM assignment a JOIN identity_decision d ON d.id = a.decision_id
         JOIN source_item si ON si.id = a.source_item_id
         WHERE a.superseded_at_ms IS NULL AND si.item_kind = 'file'",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                StoredDecision {
                    score: row.get(1)?,
                    needs_review: row.get(2)?,
                    runner_up_gap: row.get(3)?,
                    evidence: row.get(4)?,
                    resolver_version: row.get(5)?,
                },
            ))
        },
    )?;
    Ok(DiagnosticRows {
        revision: diag_unsigned(revision).unwrap_or(0),
        claims_stale,
        items: items.into_iter().collect(),
        recordings: recordings.into_iter().collect(),
        releases: releases.into_iter().collect(),
        decisions: decisions.into_iter().collect(),
    })
}

fn read_diagnostic(connection: &Connection) -> Result<(Library, Shown, DiagnosticRows), Error> {
    let transaction = connection.unchecked_transaction()?;
    let (library, shown) = load_in(&transaction)?;
    let rows = diagnostic_rows_in(&transaction)?;
    Ok((library, shown, rows))
}

/// Whether a policy of this number exists for a dry run to name.
pub fn is_policy(version: u64) -> bool {
    i64::try_from(version)
        .ok()
        .and_then(Policy::of_version)
        .is_some()
}

fn policy_with(overrides: &PolicyOverrides) -> Policy {
    let base = overrides
        .version
        .and_then(|version| i64::try_from(version).ok())
        .and_then(Policy::of_version)
        .unwrap_or_else(Policy::current);
    Policy {
        bind_max: overrides.bind_max.unwrap_or(base.bind_max),
        min_gap: overrides.min_gap.unwrap_or(base.min_gap),
        review_below: overrides.review_below.unwrap_or(base.review_below),
        duration_grace_ms: overrides
            .duration_grace_ms
            .map_or(base.duration_grace_ms, |ms| {
                i64::try_from(ms).unwrap_or(i64::MAX)
            }),
        fold_accents: overrides.fold_accents.unwrap_or(base.fold_accents),
        discs_from_folders: overrides
            .discs_from_folders
            .unwrap_or(base.discs_from_folders),
        disc_from_album_title: overrides
            .disc_from_album_title
            .unwrap_or(base.disc_from_album_title),
        tags_bind_across_albums: overrides
            .tags_bind_across_albums
            .unwrap_or(base.tags_bind_across_albums),
        across_albums_within_ms: overrides
            .across_albums_within_ms
            .map_or(base.across_albums_within_ms, |ms| {
                i64::try_from(ms).unwrap_or(i64::MAX)
            }),
        tracks_of_one_release_differ: overrides
            .tracks_of_one_release_differ
            .unwrap_or(base.tracks_of_one_release_differ),
        marker_list: overrides
            .marker_list
            .and_then(|list| u8::try_from(list).ok())
            .unwrap_or(base.marker_list),
        ..base.clone()
    }
}

fn policy_values(policy: &Policy) -> PolicyValues {
    PolicyValues {
        resolver_version: diag_unsigned(policy.version).unwrap_or(0),
        exact: Policy::of_version(policy.version).as_ref() == Some(policy),
        bind_max: policy.bind_max,
        min_gap: policy.min_gap,
        review_below: policy.review_below,
        duration_grace_ms: diag_unsigned(policy.duration_grace_ms).unwrap_or(0),
        fold_accents: policy.fold_accents,
        discs_from_folders: policy.discs_from_folders,
        disc_from_album_title: policy.disc_from_album_title,
        tags_bind_across_albums: policy.tags_bind_across_albums,
        across_albums_within_ms: diag_unsigned(policy.across_albums_within_ms).unwrap_or(0),
        tracks_of_one_release_differ: policy.tracks_of_one_release_differ,
        marker_list: u64::from(policy.marker_list),
    }
}

fn wire_penalties(penalties: &Penalties) -> WirePenalties {
    WirePenalties {
        title: penalties.title,
        artist: penalties.artist,
        duration: penalties.duration,
        album: penalties.album,
        shared_identifier: penalties.shared_identifier,
    }
}

struct Lookup<'a> {
    library: &'a Library,
    shown: &'a Shown,
    rows: &'a DiagnosticRows,
    index: HashMap<SourceItemKey, usize>,
}

impl<'a> Lookup<'a> {
    fn new(library: &'a Library, shown: &'a Shown, rows: &'a DiagnosticRows) -> Self {
        let index = library
            .items
            .iter()
            .enumerate()
            .map(|(at, item)| (item.id, at))
            .collect();
        Self {
            library,
            shown,
            rows,
            index,
        }
    }

    fn canonical<T: KeyTag>(&self, row: Key<T>) -> Key<T> {
        Key::from_raw(
            self.shown
                .successors
                .get(&EntityKey::from_raw(row.raw()))
                .copied()
                .map_or(row.raw(), EntityKey::raw),
        )
    }

    fn release_now(&self, item: &Item) -> Option<ReleaseKey> {
        let appearance = item.current?.appearance?;
        let release = self.library.appearances.get(&appearance)?.1?;
        Some(self.canonical(release))
    }

    fn file(&self, item: &Item) -> Result<FileFacts, Error> {
        let (item_id, path) = self
            .rows
            .items
            .get(&item.id)
            .ok_or(Error::Corrupt("an item with no row"))?;
        let facts = &item.facts;
        Ok(FileFacts {
            item_id: *item_id,
            path: path.clone(),
            title: facts.title.clone().or_else(|| facts.title_inferred.clone()),
            artist: facts.artist_text(),
            album: facts.album.clone(),
            disc: facts.disc.and_then(diag_unsigned),
            track: facts.track.and_then(diag_unsigned),
            duration_ms: facts.duration_ms.and_then(diag_unsigned),
        })
    }

    fn file_of(&self, id: SourceItemKey) -> Result<Option<FileFacts>, Error> {
        match self
            .index
            .get(&id)
            .and_then(|at| self.library.items.get(*at))
        {
            Some(item) => self.file(item).map(Some),
            None => Ok(None),
        }
    }

    fn recording_id(&self, row: RecordingKey) -> Option<Id> {
        self.rows.recordings.get(&self.canonical(row)).copied()
    }

    fn nearest_from_evidence(
        &self,
        evidence: &StoredEvidence,
        penalties: Option<&Penalties>,
    ) -> Result<Option<Nearest>, Error> {
        let Some(first) = evidence.candidates.first() else {
            return Ok(None);
        };
        let held = evidence
            .withheld
            .as_ref()
            .map(|withheld| withheld.recording.map(RecordingKey::from_raw));
        self.nearest(
            SourceItemKey::from_raw(first.item),
            first.distance,
            penalties,
            held,
        )
    }

    fn nearest(
        &self,
        item: SourceItemKey,
        distance: f64,
        penalties: Option<&Penalties>,
        held: Option<Option<RecordingKey>>,
    ) -> Result<Option<Nearest>, Error> {
        let recording = held.unwrap_or_else(|| {
            self.index
                .get(&item)
                .and_then(|at| self.library.items.get(*at))
                .and_then(|item| item.current)
                .map(|current| current.recording)
        });
        Ok(self.file_of(item)?.map(|file| Nearest {
            file,
            distance,
            penalties: penalties.map(wire_penalties),
            recording_id: recording.and_then(|row| self.recording_id(row)),
        }))
    }

    fn now(&self, item: &Item) -> Result<Option<Binding>, Error> {
        let Some(current) = item.current else {
            return Ok(None);
        };
        let stored = self.rows.decisions.get(&item.id);
        let evidence: StoredEvidence = match stored {
            Some(stored) => serde_json::from_str(&stored.evidence)?,
            None => StoredEvidence::default(),
        };
        let nearest = self.nearest_from_evidence(&evidence, None)?;
        let release = self.release_now(item);
        let shown = release.and_then(|row| self.rows.releases.get(&row));
        Ok(Some(Binding {
            recording_id: self.recording_id(current.recording),
            method: Some(current.method.as_str().to_owned()),
            score: stored.and_then(|stored| stored.score),
            needs_review: stored.is_some_and(|stored| stored.needs_review),
            release_id: shown.map(|(id, _)| *id),
            release_title: shown.and_then(|(_, title)| title.clone()),
            disc: item.facts.disc.and_then(diag_unsigned),
            nearest,
        }))
    }
}

type Placed = HashMap<Ref<TrackKey>, (Option<Ref<ReleaseKey>>, Option<i64>)>;

fn placed(resolution: &Resolution) -> Placed {
    resolution
        .appearances
        .iter()
        .map(|appearance| {
            let release = appearance
                .release
                .and_then(|at| resolution.releases.get(at))
                .map(|release| release.r);
            (appearance.r, (release, appearance.disc))
        })
        .collect()
}

fn release_after(lookup: &Lookup<'_>, placed: &Placed, out: &ItemOut) -> Option<Ref<ReleaseKey>> {
    let appearance = out.appearance?;
    match placed.get(&appearance) {
        Some((release, _)) => *release,
        None => match appearance {
            Ref::Row(row) => {
                let release = lookup.library.appearances.get(&row)?.1?;
                Some(Ref::Row(lookup.canonical(release)))
            }
            Ref::New(_) => None,
        },
    }
}

fn after_binding(
    lookup: &Lookup<'_>,
    resolution: &Resolution,
    placed: &Placed,
    item: &Item,
    out: &ItemOut,
) -> Result<Option<Binding>, Error> {
    let Some(recording) = out.recording else {
        return Ok(None);
    };
    let release = release_after(lookup, placed, out);
    let projected = release.and_then(|release| {
        resolution
            .releases
            .iter()
            .find(|out| out.r == release)
            .map(|out| out.title.clone())
    });
    let (release_id, release_title) = match release {
        Some(Ref::Row(row)) => match lookup.rows.releases.get(&row) {
            Some((id, title)) => (Some(*id), projected.unwrap_or_else(|| title.clone())),
            None => (None, projected.flatten()),
        },
        Some(Ref::New(_)) => (None, projected.flatten()),
        None => (None, None),
    };
    let decision = out.decision.as_ref();
    let nearest = match decision.and_then(|decision| decision.evidence.candidates.first()) {
        Some(Candidate {
            item,
            distance,
            penalties,
        }) => {
            let held = decision
                .and_then(|decision| decision.evidence.withheld)
                .map(|withheld| match withheld.recording {
                    Some(Ref::Row(row)) => Some(row),
                    _ => None,
                });
            lookup.nearest(*item, *distance, penalties.as_ref(), held)?
        }
        None => None,
    };
    let disc = match out
        .appearance
        .and_then(|appearance| placed.get(&appearance))
    {
        Some((_, disc)) => *disc,
        None => item.facts.disc,
    };
    Ok(Some(Binding {
        recording_id: match recording {
            Ref::Row(row) => lookup.recording_id(row),
            Ref::New(_) => None,
        },
        method: decision
            .map(|decision| decision.method.as_str().to_owned())
            .or_else(|| {
                item.current
                    .map(|current| current.method.as_str().to_owned())
            }),
        score: decision.map(|decision| decision.score),
        needs_review: match decision {
            Some(decision) => decision.needs_review,
            None => lookup
                .rows
                .decisions
                .get(&item.id)
                .is_some_and(|stored| stored.needs_review),
        },
        release_id,
        release_title,
        disc: disc.and_then(diag_unsigned),
        nearest,
    }))
}

fn compare_dry_run(
    library: &Library,
    shown: &Shown,
    resolution: &Resolution,
    rows: &DiagnosticRows,
    policy: &Policy,
    would_write: bool,
    detail: bool,
) -> Result<DryRun, Error> {
    let lookup = Lookup::new(library, shown, rows);
    let placed = placed(resolution);
    let mut run = DryRun {
        policy: policy_values(policy),
        library_revision: rows.revision,
        claims_stale: rows.claims_stale,
        would_write,
        items: library.items.len() as u64,
        unchanged: 0,
        would_change: 0,
        recordings_changed: 0,
        pinned: 0,
        blocked: 0,
        merges: 0,
        splits: 0,
        reviews_now: 0,
        reviews_after: 0,
        reviews_cleared: 0,
        reviews_added: 0,
        releases_now: 0,
        releases_after: 0,
        changes: Vec::new(),
    };
    let mut joined: HashMap<Ref<RecordingKey>, BTreeSet<RecordingKey>> = HashMap::new();
    let mut parted: BTreeMap<RecordingKey, HashSet<Ref<RecordingKey>>> = BTreeMap::new();
    let (mut releases_now, mut releases_after) = (HashSet::new(), HashSet::new());
    for (item, out) in library.items.iter().zip(&resolution.items) {
        let outcome = if out.pinned {
            ItemOutcome::Pinned
        } else if out.changed {
            ItemOutcome::WouldChange
        } else if out.blocked {
            ItemOutcome::Blocked
        } else {
            ItemOutcome::Unchanged
        };
        let now = item
            .current
            .map(|current| lookup.canonical(current.recording));
        let next = out.recording.map(|recording| match recording {
            Ref::Row(row) => Ref::Row(lookup.canonical(row)),
            Ref::New(at) => Ref::New(at),
        });
        match outcome {
            ItemOutcome::Unchanged => run.unchanged += 1,
            ItemOutcome::WouldChange => {
                run.would_change += 1;
                if next != now.map(Ref::Row) {
                    run.recordings_changed += 1;
                }
            }
            ItemOutcome::Pinned => run.pinned += 1,
            ItemOutcome::Blocked => run.blocked += 1,
        }
        if item.retired {
            continue;
        }
        let reviewed_now = item.current.is_some()
            && rows
                .decisions
                .get(&item.id)
                .is_some_and(|stored| stored.needs_review);
        let reviewed_after = out
            .decision
            .as_ref()
            .map_or(reviewed_now, |decision| decision.needs_review);
        run.reviews_now += u64::from(reviewed_now);
        run.reviews_after += u64::from(reviewed_after);
        run.reviews_cleared += u64::from(reviewed_now && !reviewed_after);
        run.reviews_added += u64::from(reviewed_after && !reviewed_now);
        if let (Some(now), Some(next)) = (now, next) {
            joined.entry(next).or_default().insert(now);
            parted.entry(now).or_default().insert(next);
        }
        releases_now.extend(lookup.release_now(item));
        releases_after.extend(release_after(&lookup, &placed, out));
        if detail && outcome != ItemOutcome::Unchanged {
            run.changes.push(ItemChange {
                outcome,
                file: lookup.file(item)?,
                now: lookup.now(item)?,
                after: after_binding(&lookup, resolution, &placed, item, out)?,
            });
        }
    }
    let less_one = |count: usize| count.saturating_sub(1) as u64;
    run.merges = joined.values().map(|now| less_one(now.len())).sum();
    run.splits = parted.values().map(|next| less_one(next.len())).sum();
    run.releases_now = releases_now.len() as u64;
    run.releases_after = releases_after.len() as u64;
    Ok(run)
}

fn review_cause(
    policy: &Policy,
    evidence: &StoredEvidence,
    distance: Option<f64>,
    penalties: Option<&Penalties>,
) -> ReviewCause {
    if !evidence.contradictions.is_empty() {
        return ReviewCause::Contradiction;
    }
    match evidence
        .withheld
        .as_ref()
        .map(|withheld| withheld.cause.as_str())
    {
        Some("other_album") => return ReviewCause::OtherAlbum,
        Some("same_release") => return ReviewCause::SameRelease,
        _ => {}
    }
    let Some(distance) = distance else {
        return ReviewCause::Other;
    };
    if distance <= policy.bind_max {
        return ReviewCause::CloseRunnerUp;
    }
    match penalties {
        Some(penalties) if penalties.artist > 0.0 => ReviewCause::ArtistSpelling,
        Some(penalties) if penalties.title > 0.0 => ReviewCause::TitleNote,
        Some(penalties) if penalties.duration > 0.0 && penalties.album > 0.0 => {
            ReviewCause::LengthOtherAlbum
        }
        Some(penalties) if penalties.duration > 0.0 => ReviewCause::LengthSameAlbum,
        _ => ReviewCause::Other,
    }
}

fn review_list(
    library: &Library,
    shown: &Shown,
    rows: &DiagnosticRows,
) -> Result<ReviewList, Error> {
    let mut fresh: BTreeMap<i64, Resolution> = BTreeMap::new();
    let lookup = Lookup::new(library, shown, rows);
    let mut reviews = Vec::new();
    for (index, item) in library.items.iter().enumerate() {
        let Some(stored) = rows.decisions.get(&item.id) else {
            continue;
        };
        if item.retired || item.current.is_none() || !stored.needs_review {
            continue;
        }
        let policy = Policy::of_version(stored.resolver_version).unwrap_or_else(Policy::current);
        let out = fresh
            .entry(policy.version)
            .or_insert_with(|| ritornel_domain::resolve(library, &policy))
            .items
            .get(index);
        let evidence: StoredEvidence = serde_json::from_str(&stored.evidence)?;
        let first = evidence.candidates.first();
        let penalties = first.and_then(|first| {
            let target = SourceItemKey::from_raw(first.item);
            out?.decision
                .as_ref()?
                .evidence
                .candidates
                .iter()
                .find(|candidate| candidate.item == target)?
                .penalties
        });
        let nearest = lookup.nearest_from_evidence(&evidence, penalties.as_ref())?;
        reviews.push(Review {
            cause: review_cause(
                &policy,
                &evidence,
                first.map(|first| first.distance),
                penalties.as_ref(),
            ),
            file: lookup.file(item)?,
            nearest,
            runner_up_gap: stored.runner_up_gap,
            candidates: evidence.candidates.len() as u64,
            contradictions: evidence.contradictions,
        });
    }
    reviews.sort_by(|a, b| {
        a.cause
            .cmp(&b.cause)
            .then_with(|| a.file.path.cmp(&b.file.path))
    });
    let mut causes: Vec<Count> = Vec::new();
    for review in &reviews {
        match causes.last_mut() {
            Some(count) if count.name == review.cause.as_str() => count.count += 1,
            _ => causes.push(Count {
                name: review.cause.as_str().to_owned(),
                count: 1,
            }),
        }
    }
    Ok(ReviewList {
        library_revision: rows.revision,
        causes,
        reviews,
    })
}

impl LibraryStore {
    /// `identity.dryRun`: resolves the library again by the policy scans use,
    /// or by the policy and overrides `params` names, without writing.
    pub fn dry_run(&self, params: &DryRunParams) -> Result<DryRun, Error> {
        let (library, shown, rows) = self.read(read_diagnostic)?;
        let policy = policy_with(&params.policy);
        let resolution = ritornel_domain::resolve(&library, &policy);
        let plan = Plan::new(resolution, &library, &shown, policy.version);
        compare_dry_run(
            &library,
            &shown,
            plan.resolution(),
            &rows,
            &policy,
            !plan.is_empty(),
            params.detail,
        )
    }

    /// `identity.review`: every binding in force marked for review, grouped by
    /// cause.
    pub fn review(&self) -> Result<ReviewList, Error> {
        let (library, shown, rows) = self.read(read_diagnostic)?;
        review_list(&library, &shown, &rows)
    }
}
