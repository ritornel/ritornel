//! Durable curation decisions (`curation_decision`) and read-only identity
//! diagnostics (`ops.identityReview`).
//!
//! Every owner curation input—proposal confirmations, declines, stop-asking
//! rules, keep-apart rules, metadata edits, recording exclusions, owner-taught
//! aliases, manual entity merges, release-group choices, presentation settings,
//! preferred releases, and withdrawals—is stored as an append-only row in
//! `curation_decision`. Projections recompute directly from active decisions
//! and member-anchored identity in a single resolution pass.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use ritornel_contract::{
    Answer, AnswerEvidence, AnswerGot, AnswerList, AnswerVerb, AnsweredCandidate, AnsweredLayout,
    AnsweredReply, AnswersParams, Confirmation, Count, DeclineParams, FileFacts, Id, LayoutMethod,
    Nearest, Penalties as WirePenalties, PreviewShown, Review, ReviewCause, ReviewList,
};
use ritornel_domain::Policy;
use ritornel_domain::catalog::release_keys;
use ritornel_domain::key::{
    ArtistIdKey, DecisionKey, EntityKey, Key, KeyTag, RecordingKey, ReleaseGroupKey, ReleaseKey,
    SourceItemKey, TrackKey,
};
use ritornel_domain::layout::LAYOUT_VERSION;
use ritornel_domain::library::{
    Decision, DiscSet, Evidence, ExistingRelease, Item, Join, Kind, Library, MetadataEdit,
    Penalties, Ref, Resolution, WithheldCause, follow_merge,
};
use ritornel_domain::normalize::{NORMALIZER_VERSION, normalize};
use ritornel_domain::propose::PROPOSER_VERSION;
use ritornel_domain::reply::READER_VERSION;
use ritornel_domain::values::{self, Origin, Value};
use ritornel_store::{ExcludeRecord, active_curation_rows};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::library_store::Write;
use crate::reconciliation::StoredSet;
use crate::resolver_task::{
    EvidenceCache, Foreseen, ProjectedWrite, ResidentCatalog, Shown, StoredValue, disagree,
    evidence_key, file_value, load_in, method, paths_of, preview_shown, reset_answers_for_undo,
    revision, rows, unsigned, watermarks, without_sets_of,
};
use crate::{Catalog, Error, WriteRequest, Written};

const ANSWERS_PAGE: u32 = 50;
const ANSWERS_PAGE_MAX: u32 = 500;
/// What a keep-apart of two artists is about.
const ARTIST: &str = "artist";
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
    /// The discs of a release that was split: each apart from all the others.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    parts: Vec<Vec<i64>>,
    /// Two artists that are kept apart, by their rows.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    artists: Vec<i64>,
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct EntityMergeRecord {
    entity_kind: String,
    from_entity_id: i64,
    to_entity_id: i64,
    /// What the two were called, to show. Rows from before a call wrote them have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    evidence: Option<serde_json::Value>,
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

/// What a row of `curation_decision` that is written here can be. The table
/// takes any word, so this is what keeps another out. Rows of other kinds,
/// such as `exclude`, are read and not written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecisionKind {
    Confirm,
    Decline,
    StopAsking,
    KeepApart,
    /// Two artists, or two releases, are one.
    EntityMerge,
    /// These folders are the discs of one release. A rule says so and no person: see
    /// `reconciliation.rs`.
    DiscSet,
    MetadataEdit,
    /// This release is that album. See `match_decisions.rs`.
    MatchChoice,
    /// This release is not that album.
    MatchRefusal,
    /// This cover is shown for these files, or none is. See `artwork_decisions.rs`.
    CoverChoice,
    /// The same of the portrait or the header of an artist.
    PictureChoice,
    Withdraw,
}

impl DecisionKind {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Confirm => "confirm",
            Self::Decline => "decline",
            Self::StopAsking => "stop_asking",
            Self::KeepApart => "keep_apart",
            Self::EntityMerge => "entity_merge",
            Self::DiscSet => "disc_set",
            Self::MetadataEdit => "metadata_edit",
            Self::MatchChoice => "match_choice",
            Self::MatchRefusal => "match_refusal",
            Self::CoverChoice => "cover_choice",
            Self::PictureChoice => "picture_choice",
            Self::Withdraw => "withdraw",
        }
    }
}

/// The ID of the last decision that can change what is joined or matched, as SQL. Which
/// picture shows cannot, so its two kinds and what withdraws them are passed over. Every
/// other kind counts, also one that this version does not know.
pub(crate) const LAST_IDENTITY_DECISION: &str = "coalesce((SELECT d.id FROM curation_decision d
    LEFT JOIN curation_decision w ON w.id = d.withdraws_id
    WHERE coalesce(w.kind, d.kind) NOT IN ('cover_choice', 'picture_choice')
    ORDER BY d.id DESC LIMIT 1), 0)";

/// Appends one immutable actor row to `curation_decision` and returns `(id, public_id)`.
pub(crate) fn insert_decision<T: Serialize>(
    write: &Write<'_>,
    kind: DecisionKind,
    request: &WriteRequest,
    record: &T,
    withdraws_id: Option<i64>,
) -> Result<(i64, Id), Error> {
    insert_row(write, None, kind, Some(request), record, withdraws_id)
}

/// The same, with a row that may be known before. A rule's has no request, as no person
/// asked for it.
pub(crate) fn insert_row<T: Serialize>(
    write: &Write<'_>,
    explicit_id: Option<i64>,
    kind: DecisionKind,
    request: Option<&WriteRequest>,
    record: &T,
    withdraws_id: Option<i64>,
) -> Result<(i64, Id), Error> {
    let connection = write.connection();
    let id = write.new_id()?;
    let origin = if request.is_some() { "actor" } else { "rule" };
    let (actor_kind, actor_session) = request.map(WriteRequest::actor).unzip();
    connection
        .prepare_cached(
            "INSERT INTO curation_decision
               (id, public_uuid, kind, decision_origin, actor_kind, actor_session_uuid,
                record, withdraws_id, decided_at_ms, rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        )?
        .execute(rusqlite::params![
            explicit_id,
            id.as_bytes(),
            kind.as_str(),
            origin,
            actor_kind,
            actor_session.flatten(),
            serde_json::to_string(record)?,
            withdraws_id,
            write.now_ms(),
            write.rev(),
        ])?;
    Ok((connection.last_insert_rowid(), id))
}

/// Applies pre-fetched active `(id, kind, record)` rows from `curation_decision`
/// onto `library`, skipping any IDs in `undone`.
pub(crate) fn apply_active_decision_rows(
    library: &mut Library,
    decisions: Vec<(i64, String, String)>,
    undone: &HashSet<i64>,
    base_facts: Option<&mut HashMap<SourceItemKey, ritornel_domain::Facts>>,
) -> Result<(), Error> {
    let mut confirm_values: Vec<(i64, StoredValue)> = Vec::new();
    let mut raw_joins: Vec<StoredJoin> = Vec::new();
    let mut raw_sets: Vec<StoredSet> = Vec::new();
    let item_keys = |ids: Vec<i64>| -> Vec<SourceItemKey> {
        ids.into_iter().map(SourceItemKey::from_raw).collect()
    };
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
                    "keep_apart" if rec.about.as_deref() == Some(ARTIST) => {
                        if let [one, other] = rec.artists[..] {
                            let pair = [one, other].map(ArtistIdKey::from_raw);
                            library.noes.artists_apart.push(pair.into());
                        }
                    }
                    "keep_apart" if !rec.parts.is_empty() => {
                        let mut parts: Vec<_> = rec.parts.into_iter().map(item_keys).collect();
                        while let Some(one) = parts.pop() {
                            let others = parts.iter().map(|other| (other.clone(), one.clone()));
                            library.noes.apart.extend(others);
                        }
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
            "disc_set" => raw_sets.push(serde_json::from_str(&record)?),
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
                        if let Some(rel_id) = rec.release_id {
                            let grp = ReleaseGroupKey::from_raw(rec.release_group_id);
                            library
                                .releases
                                .entry(ReleaseKey::from_raw(rel_id))
                                .or_insert(ExistingRelease {
                                    chosen_group: None,
                                    group: grp,
                                })
                                .chosen_group = Some(grp);
                            library.groups.entry(grp).or_default();
                        }
                    }
                    _ => {
                        let grp = ReleaseGroupKey::from_raw(rec.release_group_id);
                        let group = library.groups.entry(grp).or_default();
                        if kind == "group_presentation" {
                            group.presentation = rec.presentation;
                        } else {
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

    let answered = confirm_values.iter().map(|(_, value)| value.item);
    library
        .answered
        .extend(answered.map(SourceItemKey::from_raw));
    let sets = raw_sets.iter().filter_map(|set| set.in_force(library));
    let sets: Vec<DiscSet> = sets.collect();
    if !(confirm_values.is_empty() && sets.is_empty()) {
        // The newest answer to give a field is in force for it, and for
        // every field of an album credit when it gives one of them.
        let mut newest: HashMap<(i64, &str), i64> = HashMap::new();
        for (answer, value) in &confirm_values {
            newest
                .entry((value.item, values::group_of(&value.field)))
                .and_modify(|at| *at = (*at).max(*answer))
                .or_insert(*answer);
        }
        let in_force: Vec<Value> = confirm_values
            .iter()
            .filter(|(answer, value)| {
                newest.get(&(value.item, values::group_of(&value.field))) == Some(answer)
            })
            .filter_map(|(_, value)| value.value())
            .chain(sets.iter().flat_map(set_values))
            .collect();
        if let Some(base_facts) = base_facts {
            let touched: HashSet<SourceItemKey> = in_force.iter().map(|v| v.item).collect();
            for item in &library.items {
                if touched.contains(&item.id) {
                    base_facts
                        .entry(item.id)
                        .or_insert_with(|| item.facts.clone());
                }
            }
        }
        values::apply(library, &in_force);
        library.disc_sets.extend(sets);
    }
    Ok(())
}

/// What a disc set says of its files: the release that has them, and which disc of
/// it each is on.
fn set_values(set: &DiscSet) -> impl Iterator<Item = Value> {
    set.discs.iter().flat_map(move |(disc, files)| {
        files.iter().flat_map(move |file| {
            let of = [
                ("mb_release", set.release.clone()),
                ("disc_number", disc.to_string()),
            ];
            of.map(|(field, value)| Value {
                item: *file,
                field,
                ordinal: 0,
                value: Some(value),
                origin: Origin::Catalog,
            })
        })
    })
}

impl AnswerRecord {
    /// One that says which versions it was given by.
    fn of_now() -> Self {
        Self {
            layout_version: Some(LAYOUT_VERSION),
            reader_version: Some(READER_VERSION),
            proposer_version: Some(PROPOSER_VERSION),
            ..Self::default()
        }
    }

    /// Every file that it is about.
    fn files(&self) -> impl Iterator<Item = i64> {
        let parts = self.parts.iter().flatten();
        let sides = self.left.iter().chain(&self.right);
        self.items.iter().chain(sides).chain(parts).copied()
    }
}

/// The row of a release, or of the one it was joined to.
pub(crate) fn release_row(connection: &Connection, release: Id) -> Result<i64, Error> {
    connection
        .query_row(
            "SELECT coalesce(s.successor_id, r.id)
             FROM release r LEFT JOIN entity_successor s ON s.entity_id = r.id
             WHERE r.public_uuid = ?1",
            [release.as_bytes()],
            |found| found.get(0),
        )
        .optional()?
        .ok_or(Error::NotFound("no such release"))
}

/// The files on the release of this row, in the order of their own rows. One
/// that is missing now, as when its drive is away, is on it still.
pub(crate) fn files_of(connection: &Connection, release: i64) -> Result<Vec<i64>, Error> {
    let files = connection
        .prepare_cached(
            "SELECT a.source_item_id FROM track ta
             JOIN placement a ON a.track_id = ta.id
             JOIN source_item si ON si.id = a.source_item_id
             WHERE (ta.release_id = ?1 OR ta.release_id IN (
                      SELECT entity_id FROM entity_successor
                      WHERE successor_id = ?1 AND kind = 'release'))
               AND si.item_kind = 'file' AND si.retired_at_ms IS NULL
             ORDER BY a.source_item_id",
        )?
        .query_map([release], |found| found.get(0))?
        .collect::<Result<_, _>>()?;
    Ok(files)
}

/// The active answers that put a value on each file, the oldest first.
pub(crate) fn corrected_files(connection: &Connection) -> Result<HashMap<i64, Vec<i64>>, Error> {
    let mut files: HashMap<i64, Vec<i64>> = HashMap::new();
    for (answer, record) in active_curation_rows(connection, DecisionKind::Confirm.as_str())? {
        let record: AnswerRecord = serde_json::from_str(&record)?;
        let on: BTreeSet<i64> = record.values.iter().map(|value| value.item).collect();
        for file in on {
            files.entry(file).or_default().push(answer);
        }
    }
    Ok(files)
}

/// Active `release_id -> release_group_id` owner choices.
fn release_group_choices(connection: &Connection) -> Result<HashMap<i64, i64>, Error> {
    let mut choices = HashMap::new();
    for (_, record) in active_curation_rows(connection, "release_group_choice")? {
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

pub(crate) fn withdraw(write: &Write<'_>, request: &WriteRequest, id: i64) -> Result<Id, Error> {
    let (_, undo) = insert_decision(
        write,
        DecisionKind::Withdraw,
        request,
        &AnswerRecord::default(),
        Some(id),
    )?;
    Ok(undo)
}

/// The answers that undoing `answers` undoes: those, and every standing
/// confirm that transitively rests on one of them, oldest first.
pub(crate) fn with_dependents(connection: &Connection, answers: &[i64]) -> Result<Vec<i64>, Error> {
    let mut edges: Vec<(i64, i64)> = Vec::new();
    for (id, record) in active_curation_rows(connection, "confirm")? {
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
            "confirm" | "decline" | "stop_asking" | "keep_apart" | "entity_merge" => {}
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
/// by `curation.preview` of an undo).
pub(crate) struct UndoPreview {
    pub(crate) said: Vec<(i64, String, u32)>,
    pub(crate) touched: BTreeSet<i64>,
    /// The rows of the artists that an answer merged or kept apart.
    pub(crate) artists: BTreeSet<i64>,
    pub(crate) undoes: Vec<Id>,
}

pub(crate) fn undo_preview_items(
    connection: &Connection,
    all: &[i64],
) -> Result<UndoPreview, Error> {
    let mut said = Vec::new();
    let mut touched = BTreeSet::new();
    let mut artists = BTreeSet::new();
    let mut undoes = Vec::new();
    for &id in all {
        let (public, kind, record): ([u8; 16], String, String) = connection.query_row(
            "SELECT public_uuid, kind, record FROM curation_decision WHERE id = ?1",
            [id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?;
        undoes.push(Id::from_bytes(public));
        let rec: AnswerRecord = serde_json::from_str(&record)?;
        for value in &rec.values {
            touched.insert(value.item);
            said.push((value.item, value.field.clone(), value.ordinal));
        }
        touched.extend(rec.files());
        artists.extend(&rec.artists);
        if kind == DecisionKind::EntityMerge.as_str() {
            let merge: EntityMergeRecord = serde_json::from_str(&record)?;
            let both = [merge.from_entity_id, merge.to_entity_id];
            match Kind::parse_entity_kind(&merge.entity_kind) {
                Some(Kind::Artist) => artists.extend(both),
                // The second may have been merged into another since.
                Some(Kind::Release) => {
                    let to = successor_of(connection, merge.to_entity_id)?;
                    touched.extend(files_of(connection, to)?);
                }
                _ => {}
            }
        }
    }
    Ok(UndoPreview {
        said,
        touched,
        artists,
        undoes,
    })
}

pub(crate) fn resolved_releases_by_item(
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
        .find(|p| p.id == confirmation.proposal_id.into())
        .ok_or(Error::NotFound("no such proposal"))?;
    let prop = &cached.proposal;
    if prop.fingerprint != confirmation.fingerprint {
        return Err(Error::PlanStale);
    }
    if (prop.kind == "edition") != confirmation.mb_release_id.is_some() {
        return Err(Error::Invalid(
            "a yes to an edition names its release, and a yes to an album none",
        ));
    }
    let cand = prop
        .candidates
        .iter()
        .find(|c| {
            c.release_group == confirmation.mb_release_group_id
                && c.release == confirmation.mb_release_id
        })
        .ok_or(Error::NotFound("no such candidate"))?;
    let values: Vec<StoredValue> = cand.values.iter().map(StoredValue::from_value).collect();
    let candidate_json = serde_json::json!({
        "mbReleaseGroupId": confirmation.mb_release_group_id,
        "mbReleaseId": confirmation.mb_release_id,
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
                "mbReleaseGroupId": c.release_group,
                "title": c.title,
                "mbReleaseId": c.release,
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
        candidate: confirmation.mb_release_group_id.clone(),
        release: confirmation.mb_release_id.clone(),
        items: prop.items.iter().copied().map(SourceItemKey::raw).collect(),
        onto: cand.onto.iter().copied().map(SourceItemKey::raw).collect(),
        values,
        evidence,
    })
}

/// An ID a decision record keeps, always bare, read as its wire kind.
fn kept_id<K: ritornel_contract::IdKind>(text: &str) -> Option<ritornel_contract::EntityId<K>> {
    text.parse::<Id>().ok().map(Into::into)
}

/// Filter selecting ledger decisions surfaced by `curation.answers` and
/// `curation.answer`.
const ANSWER_LEDGER_PREDICATE: &str =
    "(d.kind IN ('confirm', 'decline', 'stop_asking', 'keep_apart', 'entity_merge')
  OR (d.kind = 'withdraw' AND EXISTS (
    SELECT 1 FROM curation_decision t
    WHERE t.id = d.withdraws_id
      AND t.kind IN ('confirm', 'decline', 'stop_asking', 'keep_apart', 'entity_merge')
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
        "keep_apart" => (AnswerVerb::KeepApart, unique_count(rec.files().collect())),
        "entity_merge" => (AnswerVerb::Merge, 0),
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
        decision_id: public_id.into(),
        verb,
        proposal_id: rec.proposal_id.as_deref().and_then(kept_id),
        mb_release_group_id: said("/candidate/mbReleaseGroupId").or(rec.candidate),
        kind: rec.proposal_kind,
        mb_release_id: said("/candidate/mbReleaseId"),
        title: said("/candidate/title").or_else(|| said("/title")),
        undoes_decision_id: undoes.map(Into::into),
        undone_by_decision_id: undone_by.map(Into::into),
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
    for (id, record) in active_curation_rows(connection, "metadata_edit")?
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

/// The row that this one leads to, or itself.
fn successor_of(connection: &Connection, row: i64) -> Result<i64, Error> {
    let sql = "SELECT successor_id FROM entity_successor WHERE entity_id = ?1";
    let successor = connection.query_row(sql, [row], |found| found.get(0));
    Ok(successor.optional()?.unwrap_or(row))
}

fn two<const N: usize>(ids: &[Id], why: &'static str) -> Result<[Id; N], Error> {
    ids.try_into().map_err(|_| Error::Invalid(why))
}

/// What artists or releases are called, to tell an answer about them by.
fn titles<const N: usize>(
    connection: &Connection,
    kind: &str,
    entities: [Id; N],
) -> Result<String, Error> {
    let name = match kind {
        "artist" => "display_name",
        _ => "display_title",
    };
    let mut statement = connection.prepare_cached(&format!(
        "SELECT coalesce({name}, '') FROM {kind} WHERE public_uuid = ?1"
    ))?;
    let mut all: Vec<String> = Vec::new();
    for entity in entities {
        let title = statement.query_row([entity.as_bytes()], |row| row.get(0));
        all.extend(title.optional()?);
    }
    Ok(all.join(" / "))
}

/// The record of a merge of the first of these into the second, each taken for what it
/// leads to by now.
fn merge_record(
    connection: &Connection,
    kind: Kind,
    entities: [Id; 2],
) -> Result<EntityMergeRecord, Error> {
    let canonical = |entity| {
        let row = entity_id_by_public(connection, kind, entity)?;
        successor_of(connection, row)
    };
    let [from, to] = entities.map(canonical);
    let (from_entity_id, to_entity_id) = (from?, to?);
    if from_entity_id == to_entity_id {
        return Err(Error::Invalid("the two are one already"));
    }
    let title = titles(connection, kind.entity_kind(), entities)?;
    Ok(EntityMergeRecord {
        entity_kind: kind.entity_kind().to_owned(),
        from_entity_id,
        to_entity_id,
        evidence: Some(serde_json::json!({ "title": title })),
    })
}

/// The library as one more answer would leave it.
struct Simulated<'a> {
    resident: &'a ResidentCatalog,
    library: Library,
    resolved: Resolution,
}

impl<'a> Simulated<'a> {
    fn of(
        resident: &'a ResidentCatalog,
        snap: crate::resolver_task::Watermarks,
        kind: DecisionKind,
        record: &impl Serialize,
    ) -> Result<Self, Error> {
        let shown = &resident.shown;
        let (cat_rev, proj_rev) = (shown.catalog_revision, shown.projected_catalog_revision);
        Catalog::check_watermarks(cat_rev, proj_rev, snap)?;
        let mut library = resident.library.clone();
        let mut decisions = resident.raw_curation.clone();
        let record = serde_json::to_string(record)?;
        decisions.push((i64::MAX, kind.as_str().to_owned(), record));
        reset_answers_for_undo(
            &mut library,
            &resident.base_facts,
            &decisions,
            &HashSet::new(),
        )?;
        let resolved = ritornel_domain::resolve(&library, &Policy::current());
        Ok(Self {
            resident,
            library,
            resolved,
        })
    }

    /// Whether anything shown changes, and what the projection may take over.
    fn moves(self) -> (bool, Foreseen) {
        Foreseen::of(self.library, self.resolved, &self.resident.shown)
    }

    /// Whether the two of this merge are one by it, whatever is undone later.
    fn are_one(&self, merge: &EntityMergeRecord) -> Result<(), Error> {
        let (from, to) = (merge.from_entity_id, merge.to_entity_id);
        if self.leads_back(merge)? {
            return Err(Error::Invalid(
                "an earlier merge leads the other way and has no effect now: undo it first",
            ));
        }
        if merge.entity_kind == Kind::Release.entity_kind() {
            let on = |release: i64| {
                let items = self.resident.library.items.iter();
                let on = items
                    .filter(move |item| self.resident.canonical_release_of(item) == Some(release));
                on.map(|item| item.id).collect::<Vec<_>>()
            };
            if values::are_kept_apart(&self.library, &on(from), &on(to)) {
                return Err(Error::Invalid("the two releases are kept apart"));
            }
            return Ok(());
        }
        let lead = |row: i64| {
            let row = Ref::Row(EntityKey::from_raw(row));
            let mut led = self.resolved.successors.iter();
            led.find(|of| of.entity == row)
                .map_or(row, |of| of.successor)
        };
        if lead(from) != lead(to) {
            return Err(Error::Invalid(
                "the two artists are kept apart, or the files give them different MusicBrainz IDs",
            ));
        }
        Ok(())
    }

    /// Whether the merges that stand lead from the second to the first, those that have
    /// no effect now among them: undoing what holds one back would make a cycle.
    fn leads_back(&self, merge: &EntityMergeRecord) -> Result<bool, Error> {
        let mut merges: HashMap<i64, Vec<i64>> = HashMap::new();
        for (_, kind, record) in &self.resident.raw_curation {
            if kind == DecisionKind::EntityMerge.as_str() {
                let of: EntityMergeRecord = serde_json::from_str(record)?;
                if of.entity_kind == merge.entity_kind {
                    let to = merges.entry(of.from_entity_id).or_default();
                    to.push(of.to_entity_id);
                }
            }
        }
        let (mut next, mut seen) = (vec![merge.to_entity_id], HashSet::new());
        while let Some(row) = next.pop() {
            if row == merge.from_entity_id {
                return Ok(true);
            }
            if seen.insert(row) {
                next.extend(merges.get(&row).into_iter().flatten());
            }
        }
        Ok(false)
    }
}

impl Catalog {
    fn replayed_curation(&self, request: &WriteRequest) -> Result<Option<ProjectedWrite>, Error> {
        let Some(replayed) = self.replayed_curation_now(request)? else {
            return Ok(None);
        };
        if replayed.projected {
            return Ok(Some(replayed));
        }
        Ok(Some(self.finish_curation_write(replayed.written, None)))
    }

    /// Replays an already-committed curation command from its stored receipt
    /// without waking catalog projection. Callers that must not project right
    /// now (such as while a scan is running) use this so retries still replay
    /// instead of failing the active-scan gate.
    pub fn replayed_curation_now(
        &self,
        request: &WriteRequest,
    ) -> Result<Option<ProjectedWrite>, Error> {
        let Some(command) = &request.command else {
            return Ok(None);
        };
        let Some(written) = self.replay(command)? else {
            return Ok(None);
        };
        let wm = self.read(watermarks)?;
        Ok(Some(ProjectedWrite {
            projected: wm.projected_catalog_rev >= written.catalog_revision,
            projected_catalog_revision: wm.projected_catalog_rev,
            written,
        }))
    }

    /// Waits for what was written to be shown. `foreseen` is what was resolved for it before.
    fn finish_curation_write(
        &self,
        written: Written,
        foreseen: Option<Foreseen>,
    ) -> ProjectedWrite {
        if written.replayed
            && let Ok(wm) = self.read(watermarks)
            && wm.projected_catalog_rev >= written.catalog_revision
        {
            return ProjectedWrite {
                projected: true,
                projected_catalog_revision: wm.projected_catalog_rev,
                written,
            };
        }
        self.resolver.set_foreseen(foreseen);
        let wait = self.wait_for_projection(written.catalog_revision);
        self.resolver.set_foreseen(None);
        ProjectedWrite {
            written,
            projected: wait.projected,
            projected_catalog_revision: wait.projected_catalog_revision,
        }
    }

    /// Says yes to proposals, each with its candidate and the fingerprint it
    /// was shown. Commits durable `curation_decision` rows, releases the
    /// writer lock, then wakes `ResolverTask` to project the catalog.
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
        let settled = self.settle_caught_up()?;
        let (_, cache) = self.resolver.evidence()?;
        let cache_key = cache.key;
        if cache_key.projected_catalog_rev < cache_key.catalog_rev {
            return Err(Error::PlanStale);
        }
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
        let policy = Policy::current();

        type StandingValues = HashMap<(i64, String), Vec<(i64, Option<String>)>>;
        let (mut standing_by_item_field, joins, resolved_shown, foreseen) =
            self.resolver.with_resident(|res| {
                if res.shown.catalog_revision != cache_key.catalog_rev
                    || res.shown.projected_catalog_revision != cache_key.projected_catalog_rev
                {
                    return Err(Error::PlanStale);
                }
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
                let was: HashMap<i64, i64> = res
                    .library
                    .items
                    .iter()
                    .filter_map(|it| Some((it.id.raw(), res.canonical_release_of(it)?)))
                    .collect();
                let mut sim_lib = res.library.clone();
                let answered: HashSet<_> = said.iter().map(|value| value.item).collect();
                without_sets_of(&mut sim_lib, &res.base_facts, &answered);
                sim_lib.answered.extend(answered);
                let album_keys = if with_edition {
                    let mut alone = sim_lib.clone();
                    values::apply(&mut alone, &albums_said);
                    Some(release_keys(&alone))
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
                let sim_res = ritornel_domain::resolve(&sim_lib, &policy);
                let now = resolved_releases_by_item(&sim_res, &sim_lib);
                let (resolved_shown, foreseen) = Foreseen::of(sim_lib, sim_res, &res.shown);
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
                Ok((standing, joins, resolved_shown, foreseen))
            })?;
        let shown = resolved_shown || settled;

        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            let connection = write.connection();
            if evidence_key(connection)?.1 != cache_key {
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
                    &[
                        "album",
                        "album_artist",
                        "album_artists",
                        "album_artist_sort",
                        "mb_album_artist",
                    ]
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
                let kind = DecisionKind::Confirm;
                let (_, id) = insert_row(write, Some(row_id), kind, Some(&request), &record, None)?;
                written.push((id, proposal_id));
            }
            write.advance_catalog_revision();
            let mut in_order: Vec<(usize, (Id, Id))> = positions.into_iter().zip(written).collect();
            in_order.sort_by_key(|(at, _)| *at);
            let written = in_order.into_iter().map(|(_, pair)| pair).collect();
            Ok(finish(write.rev(), written, shown))
        })?;
        Ok(self.finish_curation_write(written, Some(foreseen)))
    }

    fn settle_caught_up(&self) -> Result<bool, Error> {
        let wait = self.catch_up_catalog()?;
        if !wait.projected {
            return Err(Error::PlanStale);
        }
        Ok(wait.resolved != crate::Resolved::default())
    }

    fn caught_up_watermarks(
        connection: &Connection,
    ) -> Result<crate::resolver_task::Watermarks, Error> {
        let wm = watermarks(connection)?;
        if wm.projected_catalog_rev < wm.catalog_rev {
            return Err(Error::PlanStale);
        }
        Ok(wm)
    }

    fn check_watermarks(
        cat_rev: i64,
        proj_rev: i64,
        snap: crate::resolver_task::Watermarks,
    ) -> Result<(), Error> {
        if cat_rev != snap.catalog_rev || proj_rev != snap.projected_catalog_rev {
            return Err(Error::PlanStale);
        }
        Ok(())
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
        let settled = self.settle_caught_up()?;
        let (snap_wm, asked, all, details, has_touched) =
            self.read_snapshot(move |connection| {
                let wm = Self::caught_up_watermarks(connection)?;
                let asked = asked_to_undo(connection, &answers)?;
                let all = with_dependents(connection, &asked)?;
                let mut details: HashMap<i64, (Id, String, AnswerRecord)> =
                    HashMap::with_capacity(all.len());
                let mut has_touched = false;
                let mut stmt = connection.prepare_cached(
                    "SELECT public_uuid, kind, record FROM curation_decision WHERE id = ?1",
                )?;
                for &row in &all {
                    let (public, kind, raw): ([u8; 16], String, String) =
                        stmt.query_row([row], |f| Ok((f.get(0)?, f.get(1)?, f.get(2)?)))?;
                    let rec: AnswerRecord = serde_json::from_str(&raw)?;
                    has_touched |= kind == DecisionKind::EntityMerge.as_str()
                        || !rec.values.is_empty()
                        || !rec.artists.is_empty()
                        || rec.files().next().is_some();
                    details.insert(row, (Id::from_bytes(public), kind, rec));
                }
                Ok((wm, asked, all, details, has_touched))
            })?;
        let undone: HashSet<i64> = all.iter().copied().collect();
        let policy = Policy::current();
        let (resolved_shown, foreseen) = if !has_touched {
            (false, None)
        } else {
            self.resolver.with_resident(|res| {
                Self::check_watermarks(
                    res.shown.catalog_revision,
                    res.shown.projected_catalog_revision,
                    snap_wm,
                )?;
                let mut sim_lib = res.library.clone();
                reset_answers_for_undo(&mut sim_lib, &res.base_facts, &res.raw_curation, &undone)?;
                let sim_res = ritornel_domain::resolve(&sim_lib, &policy);
                let (is_moved, foreseen) = Foreseen::of(sim_lib, sim_res, &res.shown);
                Ok((is_moved, Some(foreseen)))
            })?
        };
        let shown = resolved_shown || settled;

        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            let cur = watermarks(write.connection())?;
            Self::check_watermarks(cur.catalog_rev, cur.projected_catalog_rev, snap_wm)?;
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
                let kind = DecisionKind::Withdraw;
                let (_, id) = insert_decision(write, kind, &request, &withdraw, Some(row))?;
                written.push((id, *answer));
            }
            write.advance_catalog_revision();
            Ok(finish(write.rev(), written, shown))
        })?;
        Ok(self.finish_curation_write(written, foreseen))
    }

    /// A decline: not this candidate for a proposal's files, or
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
        if let Some(command) = &request.command
            && let Some(replayed) = self.replay(command)?
        {
            return Ok(replayed);
        }
        let _ = self.catch_up_catalog()?;
        let (_, cache) = self.resolver.evidence()?;
        let cache_key = cache.key;
        let cached = cache
            .proposals
            .iter()
            .find(|p| p.id == params.proposal_id.into())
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
            if params.mb_release_group_id.is_some() || params.mb_release_id.is_some() {
                return Err(Error::Invalid(
                    "say no to a candidate, or stop asking, not both",
                ));
            }
            None
        } else {
            if params.mb_release_group_id.is_none() && params.mb_release_id.is_none() {
                return Err(Error::Invalid("name the candidate to say no to"));
            }
            let cand = prop
                .candidates
                .iter()
                .find(|c| {
                    params
                        .mb_release_group_id
                        .as_deref()
                        .is_none_or(|rg| c.release_group == rg)
                        && c.release == params.mb_release_id
                })
                .ok_or(Error::NotFound("no such candidate"))?;
            shown = Some((
                cand.title.clone(),
                cand.artist.clone(),
                cand.release_group.clone(),
            ));
            Some(
                params
                    .mb_release_id
                    .clone()
                    .unwrap_or_else(|| cand.release_group.clone()),
            )
        };
        let evidence = serde_json::json!({
            "kind": kind,
            "candidate": shown.map(|(title, artist, group)| serde_json::json!({
                "mbReleaseGroupId": group,
                "mbReleaseId": params.mb_release_id,
                "title": title,
                "artist": artist,
            })),
            "files": items.len(),
        });
        let (decision_kind, about) = if params.stop_asking {
            (DecisionKind::StopAsking, Some(kind.clone()))
        } else {
            (DecisionKind::Decline, None)
        };
        let record = AnswerRecord {
            proposal_kind: Some(kind),
            proposal_id: Some(Id::from(params.proposal_id).to_string()),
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
        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            if evidence_key(write.connection())?.1 != cache_key {
                return Err(Error::PlanStale);
            }
            let (_, id) = insert_decision(write, decision_kind, &request, &record, None)?;
            Ok(finish(write.rev(), vec![(id, proposal_id.into())], false))
        })?;
        Ok(written)
    }

    /// A keep-apart of two releases: the files on each now are never on one release or
    /// in one release group with the other's.
    pub fn keep_apart<F>(
        &self,
        request: WriteRequest,
        releases: Vec<Id>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        let [one, other] = two(&releases, "name two releases to keep apart")?;
        let read = move |connection: &Connection, _: &ResidentCatalog| {
            let chosen_groups = release_group_choices(connection)?;
            let files_of = |release: &Id| -> Result<(Vec<i64>, Option<i64>), Error> {
                let row = release_row(connection, *release)?;
                let files = files_of(connection, row)?;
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
            let evidence = serde_json::json!({
                "title": titles(connection, "release", [one, other])?,
                "releases": [one.to_string(), other.to_string()],
                "files": [left.len(), right.len()],
            });
            Ok(AnswerRecord {
                about: Some("album".to_owned()),
                left,
                right,
                evidence: Some(evidence),
                ..AnswerRecord::of_now()
            })
        };
        self.answer_with(
            request,
            DecisionKind::KeepApart,
            read,
            |_, _| Ok(()),
            finish,
        )
    }

    /// A keep-apart of two artists: neither ever leads to the other, whatever the files,
    /// a match or a merge say.
    pub fn keep_artists_apart<F>(
        &self,
        request: WriteRequest,
        artists: Vec<Id>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        let both = two(&artists, "name two artists to keep apart")?;
        let read = move |connection: &Connection, _: &ResidentCatalog| {
            let [one, other] = both.map(|id| entity_id_by_public(connection, Kind::Artist, id));
            let artists = vec![one?, other?];
            if artists.first() == artists.last() {
                return Err(Error::Invalid("that is one artist and not two"));
            }
            let title = titles(connection, "artist", both)?;
            Ok(AnswerRecord {
                about: Some(ARTIST.to_owned()),
                artists,
                evidence: Some(serde_json::json!({ "title": title })),
                ..AnswerRecord::of_now()
            })
        };
        self.answer_with(
            request,
            DecisionKind::KeepApart,
            read,
            |_, _| Ok(()),
            finish,
        )
    }

    /// A split of a joined multi-disc release: the files of each
    /// disc are never on one release or in one release group with another's.
    pub fn split_release<F>(
        &self,
        request: WriteRequest,
        release: Id,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        let read = move |connection: &Connection, resident: &ResidentCatalog| {
            let row = release_row(connection, release)?;
            let on = files_of(connection, row)?;
            let has = |file: &SourceItemKey| on.contains(&file.raw());
            let mut sets = resident.library.disc_sets.iter();
            let set = sets.find(|set| set.discs.iter().any(|(_, files)| files.iter().any(has)));
            let set = set.ok_or(Error::Invalid("that release has no discs to split"))?;
            let discs = set.discs.iter();
            let parts = discs.map(|(_, files)| files.iter().map(|file| file.raw()).collect());
            let parts = parts.collect();
            Ok(AnswerRecord {
                about: Some("album".to_owned()),
                parts,
                evidence: Some(serde_json::json!({
                    "title": titles(connection, "release", [release])?,
                })),
                ..AnswerRecord::of_now()
            })
        };
        self.answer_with(
            request,
            DecisionKind::KeepApart,
            read,
            |_, _| Ok(()),
            finish,
        )
    }

    /// Joins the first of two artists, or of two releases, to the second. It never makes
    /// a cycle: each is taken for the one that it leads to by now, and two that lead to
    /// one are refused. So are two that a person keeps apart, and two artists that files
    /// give different IDs, as neither would become one.
    pub fn merge<F>(
        &self,
        request: WriteRequest,
        kind: Kind,
        entities: Vec<Id>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        let both = two(&entities, "name the two to merge")?;
        let read = move |connection: &Connection, _: &ResidentCatalog| {
            merge_record(connection, kind, both)
        };
        let check = |sim: &Simulated<'_>, merge: &EntityMergeRecord| sim.are_one(merge);
        self.answer_with(request, DecisionKind::EntityMerge, read, check, finish)
    }

    /// `curation.preview` of a merge: what it would change, with nothing written.
    pub fn preview_merge(&self, kind: Kind, entities: &[Id]) -> Result<PreviewShown, Error> {
        let both = two(entities, "name the two to merge")?;
        let _ = self.catch_up_catalog()?;
        let (snap, record, touched) = self.read_snapshot(move |connection| {
            let snap = Self::caught_up_watermarks(connection)?;
            let record = merge_record(connection, kind, both)?;
            let files = match kind {
                Kind::Release => [record.from_entity_id, record.to_entity_id]
                    .into_iter()
                    .map(|release| files_of(connection, release))
                    .collect::<Result<Vec<_>, _>>()?
                    .concat(),
                _ => Vec::new(),
            };
            Ok((snap, record, files))
        })?;
        self.resolver.with_resident(|res| {
            let sim = Simulated::of(res, snap, DecisionKind::EntityMerge, &record)?;
            sim.are_one(&record)?;
            let touched = touched.into_iter().map(SourceItemKey::from_raw).collect();
            let rows = [record.from_entity_id, record.to_entity_id];
            let artists = rows.map(ArtistIdKey::from_raw).into_iter();
            let artists = artists.filter(|_| kind == Kind::Artist).collect();
            let policy = Policy::current();
            let about = (&touched, &artists);
            let shown = values::preview_between(&res.library, &sim.library, about, &policy);
            Ok(preview_shown(unsigned(snap.rev), shown))
        })
    }

    /// Writes one answer that works the catalog out again: `read` makes its record of the
    /// library as it is, and `check` may refuse what would come of it.
    fn answer_with<R, F>(
        &self,
        request: WriteRequest,
        kind: DecisionKind,
        read: impl FnOnce(&Connection, &ResidentCatalog) -> Result<R, Error>,
        check: impl FnOnce(&Simulated<'_>, &R) -> Result<(), Error>,
        finish: F,
    ) -> Result<ProjectedWrite, Error>
    where
        R: Serialize + Send + 'static,
        F: FnOnce(i64, Id, bool) -> String + Send + 'static,
    {
        if let Some(replayed) = self.replayed_curation(&request)? {
            return Ok(replayed);
        }
        let settled = self.settle_caught_up()?;
        let (snap, record, (moves, foreseen)) = self.resolver.with_resident(|res| {
            let (snap, record) = self.read_snapshot(|connection| {
                let snap = Self::caught_up_watermarks(connection)?;
                Ok((snap, read(connection, res)?))
            })?;
            let sim = Simulated::of(res, snap, kind, &record)?;
            check(&sim, &record)?;
            Ok((snap, record, sim.moves()))
        })?;
        let shown = moves || settled;
        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            let cur = watermarks(write.connection())?;
            Self::check_watermarks(cur.catalog_rev, cur.projected_catalog_rev, snap)?;
            let (_, id) = insert_decision(write, kind, &request, &record, None)?;
            write.advance_catalog_revision();
            Ok(finish(write.rev(), id, shown))
        })?;
        Ok(self.finish_curation_write(written, Some(foreseen)))
    }

    /// `curation.answers`: one page of the answer ledger, newest first.
    pub fn answers(&self, params: AnswersParams) -> Result<AnswerList, Error> {
        self.read_snapshot(move |connection| {
            let revision = revision(connection)?;
            let before: Option<i64> = match params.before_decision_id {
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
                listed.last().map(|(answer, _)| answer.decision_id)
            } else {
                None
            };
            Ok(AnswerList {
                library_revision: revision,
                answers: listed.into_iter().map(|(answer, _)| answer).collect(),
                next_decision_id: next,
            })
        })
    }

    /// `curation.answer`: one answer, with what it rested on and said.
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
                    rests_on_decision_ids: evidence
                        .rests_on_answers
                        .iter()
                        .filter_map(|text| kept_id(text))
                        .collect(),
                },
            })
        })
    }

    /// Records a metadata edit on the exact entity named, withdraws any prior
    /// active edit on that same `(kind, entity, field)`, releases the writer
    /// lock, and waits for `ResolverTask` to project the catalog.
    pub fn set_metadata_edit(
        &self,
        request: WriteRequest,
        kind: Kind,
        entity: Id,
        field: &str,
        value: &str,
    ) -> Result<ProjectedWrite, Error> {
        if let Some(replayed) = self.replayed_curation(&request)? {
            return Ok(replayed);
        }
        if value.is_empty() {
            return Err(Error::Invalid("an edit value may not be empty"));
        }
        match (kind, field) {
            (Kind::Artist, "name")
            | (Kind::Recording, "title")
            | (Kind::TrackAppearance, "title")
            | (Kind::Release, "album") => {}
            (Kind::Release, "date") | (Kind::ReleaseGroup, "original_date") => {
                if !ritornel_domain::extract::is_strict_date(value) {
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
        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            let connection = write.connection();
            let entity_id = entity_id_by_public(connection, kind, entity)?;
            if let Some(prior_id) = find_active_metadata_edit(connection, kind, entity_id, &field)?
            {
                withdraw(write, &request, prior_id)?;
            }
            let record = MetadataEditRecord {
                entity_kind: kind.entity_kind().to_owned(),
                entity_id,
                field,
                value,
            };
            insert_decision(write, DecisionKind::MetadataEdit, &request, &record, None)?;
            write.advance_catalog_revision();
            Ok(serde_json::to_string(&write.rev())?)
        })?;
        Ok(self.finish_curation_write(written, None))
    }

    /// Withdraws the active metadata edit on the exact entity named, releases
    /// the writer lock, and waits for `ResolverTask` to project the catalog.
    /// Returns `Ok(None)` without taking a revision when that named row has no
    /// active edit on `field`.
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
        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::NONE)
            .search_when_marked();
        match self.write(scoped, move |write| {
            let connection = write.connection();
            let entity_id = entity_id_by_public(connection, kind, entity)?;
            let Some(active_id) = find_active_metadata_edit(connection, kind, entity_id, &field)?
            else {
                return Err(Error::Invalid(NO_ACTIVE_EDIT));
            };
            withdraw(write, &request, active_id)?;
            write.advance_catalog_revision();
            Ok(serde_json::to_string(&write.rev())?)
        }) {
            Ok(written) => Ok(Some(self.finish_curation_write(written, None))),
            Err(Error::Invalid(NO_ACTIVE_EDIT)) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

#[derive(Default)]
struct DiagnosticRows {
    revision: u64,
    items: HashMap<SourceItemKey, (Id, String)>,
    recordings: HashMap<RecordingKey, Id>,
}

fn diag_unsigned(number: i64) -> Option<u64> {
    u64::try_from(number).ok()
}

/// Reads the whole library, which is slow, or no more than its revision when no
/// binding in force is marked for review.
fn read_diagnostic(connection: &Connection) -> Result<(Library, Shown, DiagnosticRows), Error> {
    let (revision, is_any_marked): (i64, bool) = connection.query_row(
        "SELECT rev, EXISTS (
           SELECT 1 FROM placement a CROSS JOIN source_item si ON si.id = a.source_item_id
           WHERE a.needs_review = 1 AND si.item_kind = 'file' AND si.retired_at_ms IS NULL)
         FROM library_meta WHERE id = 1",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let revision = diag_unsigned(revision).unwrap_or(0);
    if !is_any_marked {
        let rows = DiagnosticRows {
            revision,
            ..Default::default()
        };
        return Ok((Library::default(), Shown::default(), rows));
    }
    let (library, shown) = load_in(connection)?;
    let items = rows(
        connection,
        "SELECT id, public_uuid, provider_key FROM source_item WHERE item_kind = 'file'",
        |row| {
            Ok((
                SourceItemKey::from_raw(row.get(0)?),
                (Id::from_bytes(row.get(1)?), row.get::<_, String>(2)?),
            ))
        },
    )?;
    let recordings = rows(connection, "SELECT id, public_uuid FROM recording", |row| {
        Ok((
            RecordingKey::from_raw(row.get(0)?),
            Id::from_bytes(row.get(1)?),
        ))
    })?;

    let rows = DiagnosticRows {
        revision,
        items: items.into_iter().collect(),
        recordings: recordings.into_iter().collect(),
    };
    Ok((library, shown, rows))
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
    decisions: std::cell::OnceCell<HashMap<SourceItemKey, Decision>>,
    policy: Policy,
    items: HashMap<SourceItemKey, &'a Item>,
}

impl<'a> Lookup<'a> {
    fn new(library: &'a Library, shown: &'a Shown, rows: &'a DiagnosticRows) -> Self {
        Self {
            library,
            shown,
            rows,
            decisions: Default::default(),
            policy: shown.resolver_policy(),
            items: library.items.iter().map(|item| (item.id, item)).collect(),
        }
    }

    fn decision(&self, item: SourceItemKey) -> Option<&Decision> {
        self.decisions
            .get_or_init(|| {
                ritornel_domain::resolve(self.library, &self.policy)
                    .items
                    .into_iter()
                    .filter(|out| !out.changed)
                    .filter_map(|out| Some((out.item, out.decision?)))
                    .collect()
            })
            .get(&item)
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

    fn file(&self, item: &Item) -> Result<FileFacts, Error> {
        let (item_id, path) = self
            .rows
            .items
            .get(&item.id)
            .ok_or(Error::Corrupt("an item with no row"))?;
        let facts = &item.facts;
        Ok(FileFacts {
            source_item_id: (*item_id).into(),
            path: path.clone(),
            title: facts.title.clone().or_else(|| facts.title_inferred.clone()),
            artist: facts.artist_text(),
            album: facts.album.clone(),
            disc: facts.disc.and_then(diag_unsigned),
            track: facts.track.and_then(diag_unsigned),
            duration_ms: facts.duration_ms.and_then(diag_unsigned),
        })
    }

    fn recording_id(&self, row: RecordingKey) -> Option<Id> {
        self.rows.recordings.get(&self.canonical(row)).copied()
    }

    fn nearest(&self, evidence: &Evidence) -> Result<Option<Nearest>, Error> {
        let Some(first) = evidence.candidates.first() else {
            return Ok(None);
        };
        let Some(item) = self.items.get(&first.item) else {
            return Ok(None);
        };
        let recording = match &evidence.withheld {
            Some(withheld) => withheld.recording.and_then(Ref::row),
            None => item.current.map(|current| current.recording),
        };
        Ok(Some(Nearest {
            file: self.file(item)?,
            distance: first.distance,
            penalties: first.penalties.as_ref().map(wire_penalties),
            recording_id: recording
                .and_then(|row| self.recording_id(row))
                .map(Into::into),
        }))
    }
}

fn review_cause(
    policy: &Policy,
    evidence: &Evidence,
    distance: Option<f64>,
    penalties: Option<&Penalties>,
) -> ReviewCause {
    if !evidence.contradictions.is_empty() {
        return ReviewCause::Contradiction;
    }
    match evidence.withheld.as_ref().map(|withheld| withheld.cause) {
        Some(WithheldCause::OtherAlbum) => return ReviewCause::OtherAlbum,
        Some(WithheldCause::SameRelease) => return ReviewCause::SameRelease,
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

fn review_list(lookup: &Lookup<'_>) -> Result<ReviewList, Error> {
    let empty = Evidence::default();
    let mut reviews = Vec::new();
    for item in &lookup.library.items {
        if item.retired || !item.current.is_some_and(|p| p.needs_review) {
            continue;
        }
        let decision = lookup.decision(item.id);
        let evidence = decision.map_or(&empty, |d| &d.evidence);
        let first = evidence.candidates.first();
        let penalties = first.and_then(|c| c.penalties.as_ref());
        let nearest = lookup.nearest(evidence)?;
        reviews.push(Review {
            cause: review_cause(
                &lookup.policy,
                evidence,
                first.map(|first| first.distance),
                penalties,
            ),
            file: lookup.file(item)?,
            nearest,
            runner_up_gap: decision.and_then(|d| d.runner_up_gap),
            candidates: evidence.candidates.len() as u64,
            contradictions: evidence.contradictions.clone(),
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
        library_revision: lookup.rows.revision,
        causes,
        reviews,
    })
}

impl Catalog {
    /// `ops.identityReview`: every binding in force marked for review, grouped by
    /// cause.
    pub fn review(&self) -> Result<ReviewList, Error> {
        let (library, shown, rows) = self.read_snapshot(read_diagnostic)?;
        let lookup = Lookup::new(&library, &shown, &rows);
        review_list(&lookup)
    }
}

#[cfg(test)]
mod tests {
    use ritornel_contract::{DecisionId, Id, ProposalId};

    #[test]
    fn kept_ids_are_bare_and_read_as_their_kind() {
        let id = Id::from_bytes([0x5a; 16]);
        let proposal: Option<ProposalId> = super::kept_id(&id.to_string());
        assert_eq!(proposal, Some(ProposalId::from(id)));
        let typed = DecisionId::from(id).to_string();
        let read: Option<DecisionId> = super::kept_id(&typed);
        assert_eq!(read, None);
    }

    #[test]
    fn newer_answer_to_one_credit_field_replaces_the_whole_credit() {
        use ritornel_domain::Facts;
        use ritornel_domain::key::SourceItemKey;
        use ritornel_domain::library::{Item, Library};

        let facts = Facts {
            album_artist: vec!["Own Credit".to_owned()],
            album_artists: vec!["Own One".to_owned(), "Own Two".to_owned()],
            album_artist_sort: Some("Credit, Own".to_owned()),
            ..Facts::default()
        };
        let mut library = Library {
            items: vec![Item {
                id: SourceItemKey::from_raw(7),
                folder: "1/A".to_owned(),
                audio: None,
                lossless: true,
                retired: false,
                first_seen_ms: 1,
                cover: None,
                facts,
                held: Vec::new(),
                current: None,
            }],
            ..Library::default()
        };
        let value = |field: &str, ordinal, value: &str| super::StoredValue {
            item: 7,
            field: field.to_owned(),
            ordinal,
            value: Some(value.to_owned()),
            origin: "library".to_owned(),
        };
        let answer = |values| {
            let record = super::AnswerRecord {
                values,
                ..Default::default()
            };
            serde_json::to_string(&record).unwrap()
        };
        let older = answer(vec![
            value("album_artist", 0, "Orla Finch; Harbour Strings"),
            value("album_artists", 0, "Orla Finch"),
            value("album_artists", 1, "Harbour Strings"),
            value("album_artist_sort", 0, "Finch, Orla; Harbour Strings"),
            value("mb_album_artist", 0, "00000000-0000-4000-8000-0000000000a1"),
            value("mb_album_artist", 1, "00000000-0000-4000-8000-0000000000a2"),
        ]);
        // A newer answer gives the credit's name and ID alone.
        let newer = answer(vec![
            value("album_artist", 0, "Moss Arcade"),
            value("mb_album_artist", 0, "00000000-0000-4000-8000-0000000000a3"),
        ]);
        let rows = vec![
            (1, "confirm".to_owned(), older),
            (2, "confirm".to_owned(), newer),
        ];
        super::apply_active_decision_rows(&mut library, rows, &Default::default(), None).unwrap();
        let facts = &library.items[0].facts;
        assert_eq!(facts.album_artist, ["Moss Arcade"]);
        assert_eq!(
            facts.album_artist_mbids,
            ["00000000-0000-4000-8000-0000000000a3"]
        );
        assert!(facts.album_artists.is_empty(), "{:?}", facts.album_artists);
        assert_eq!(facts.album_artist_sort, None);
    }
}
