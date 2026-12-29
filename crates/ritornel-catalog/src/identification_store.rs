//! The decisions about which album each release is, in
//! `release_identification`. They are no corrections of the library: nothing
//! here writes a tag, the catalog or the ledger of a listener's answers. The
//! catalog joins artists and albums by them later (`reconciliation.rs`). What
//! a listener decided is in `match_decisions.rs`, and stands above them. See
//! "Stored decisions" in docs/internals/identification.md.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ritornel_contract::{
    DEFAULT_IDENTIFICATIONS, ExternalId, Identification, IdentificationList,
    IdentificationListParams, IdentificationOutcome, MAX_IDENTIFICATIONS, MatchedRelease,
    ReleaseId,
};
use ritornel_domain::identify::{Candidate, Identifier, Summary};
use ritornel_store::{InvalidationSet, WriteScope, list_catalog_revisions};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::artwork_store::{SubjectRow, settle, settle_artists};
use crate::credit_store::IS_ARTLESS;
use crate::curation_store::release_row;
use crate::identification::{Evidence, EvidenceHashes, Releases};
use crate::library_store::Write;
use crate::match_comparison::evidence_there;
use crate::match_decisions::{ByHand, as_seen, by_hand};
use crate::match_row::{RowReader, found, is_refused, outcome};
use crate::resolver_task::{EvidenceKey, evidence_key, rows};
use crate::stored_match::StoredMatch;
use crate::{ArtworkRules, Catalog, Error, Id, WriteRequest};

/// What the writes here are recorded as.
const METHOD: &str = "library.identify";

/// How many bytes of decisions a page holds, but for the last one, so that it
/// stays well within [`MAX_MESSAGE_BYTES`](ritornel_contract::MAX_MESSAGE_BYTES)
/// whatever the services call their releases.
const MOST_IN_A_PAGE: usize = 512 * 1024;

/// Keep the summary at the top level so older ties remain readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alternative {
    /// The part that goes into lists and listener decisions.
    #[serde(flatten)]
    pub summary: Summary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) basis: Option<StoredMatch>,
}

impl From<Candidate> for Alternative {
    fn from(candidate: Candidate) -> Self {
        Self {
            summary: candidate.summary(),
            basis: Some(StoredMatch::from(&candidate)),
        }
    }
}

/// The closest rejected release and the difference to show with it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejected {
    /// The release, including the tracks that were compared.
    pub candidate: Alternative,
    /// The most informative difference from the files.
    pub delta: String,
}

/// A decision about a release, as it is stored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StoredDecision {
    /// What was decided.
    pub outcome: DecisionOutcome,
    /// The step of the policy that decided it. There is none when no step had
    /// anything to look up.
    pub step: Option<String>,
    /// Why it is not attached, where there is more to say than the outcome.
    pub reason: Option<String>,
    /// The album that fits, by a release of it or by itself. An attached or
    /// suggested release has one, and no other does.
    pub matched: Option<Candidate>,
    /// For a tie, what fits.
    pub tied: Vec<Alternative>,
    /// Only for a miss. This is never an offer to accept or refuse.
    pub near: Option<Rejected>,
    /// The evidence that it rests on.
    pub evidence: EvidenceHashes,
    /// The policy and the readers that it was made with.
    pub versions: Versions,
}

/// Why a match by a disc's ID is held whose release has other discs of audio.
pub const PART_OF_SET: &str = "part_of_set";

impl StoredDecision {
    /// Whether it would be attached, but that its release has discs of audio, or that may
    /// be, which the files are not. No other check held it then. A release that only looks
    /// like more discs than the files are is suggested by the same word, and is no part.
    pub fn is_held_as_part(&self) -> bool {
        self.outcome == DecisionOutcome::Suggested
            && self.step.as_deref() == Some("disc_id")
            && self.reason.as_deref() == Some(PART_OF_SET)
            && self.matched.as_ref().is_some_and(Candidate::missing_audio)
    }

    /// Whether it is suggested like that, by a hub that stored no reason yet.
    pub fn lacks_reason_as_part(&self) -> bool {
        let reason = Some(PART_OF_SET.to_owned());
        let of = Self {
            reason,
            ..self.clone()
        };
        self.reason.is_none() && of.is_held_as_part()
    }

    /// What it names: the match, or those of a tie.
    pub(crate) fn named(&self) -> impl Iterator<Item = Summary> {
        let matched = self.matched.iter().map(Candidate::summary);
        matched.chain(self.tied.iter().map(|of| of.summary.clone()))
    }
}

/// What was decided about a release.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum DecisionOutcome {
    /// It is this album.
    Attached,
    /// It seems to be this album, which is left to the listener.
    Suggested,
    /// Albums that cannot be told apart fit it.
    Tie,
    /// No album was found.
    Nothing,
}

impl DecisionOutcome {
    /// Its word, as it is stored.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Suggested => "suggested",
            Self::Tie => "tie",
            Self::Nothing => "nothing",
        }
    }

    pub(crate) fn parse(word: &str) -> Option<Self> {
        let mut all = [Self::Attached, Self::Suggested, Self::Tie, Self::Nothing].into_iter();
        all.find(|outcome| outcome.as_str() == word)
    }
}

/// What a decision was made with besides the evidence. Another of either may
/// decide otherwise.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Versions {
    /// The policy's recorded version.
    pub policy: String,
    /// The versions of how the services' replies are read.
    pub reader: String,
}

/// How far the library had come when it was read. Nothing a release is
/// identified by changes without it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark(EvidenceKey);

/// The library as one read of it found it: its releases with what each is
/// identified by, and the decisions about them.
#[derive(Debug)]
pub struct Identifiable {
    /// How far it had come.
    pub mark: Mark,
    /// What each release with files is identified by: those without a cover
    /// first, then the most played, and of those played alike the one added
    /// last. One that a listener chose the album of is not among them, as
    /// nothing is to be found out about it.
    pub releases: Vec<(Id, Evidence)>,
    /// The decisions, by release. One may be about a release that has no files
    /// now, such as one on a drive that is not there. One that cannot be read
    /// is left out.
    pub decisions: BTreeMap<Id, StoredDecision>,
    /// The releases with a decision that has nothing to say any more: they were
    /// joined to another or undone, or a listener chose their album.
    pub gone: Vec<Id>,
    /// What each release became that was joined to another.
    pub successors: BTreeMap<Id, Id>,
}

/// The releases that a check found to identify, with what each was identified by
/// then.
pub type PendingEvidence = BTreeMap<Id, EvidenceHashes>;

/// A release, with what was found about it, unless that was refused, and what was
/// decided by hand.
type Standing = (Id, Option<StoredDecision>, ByHand);

/// Every release of the library with what is decided about it.
fn standing(connection: &Connection) -> Result<Vec<Standing>, Error> {
    let releases: Vec<(i64, Id)> = rows(
        connection,
        "SELECT id, public_uuid FROM release r
         WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)",
        |row| Ok((row.get("id")?, Id::from_bytes(row.get("public_uuid")?))),
    )?;
    let mut by_hand = by_hand(connection)?;
    let mut decisions = decisions(connection)?;
    let decided = releases.into_iter().map(|(row, release)| {
        let on = by_hand.remove(&row).unwrap_or_default();
        let found = decisions.remove(&release);
        (release, found.filter(|found| !is_refused(found, &on)), on)
    });
    Ok(decided.collect())
}

/// What is decided about each release that anything is, by its row.
pub(crate) fn outcomes(
    connection: &Connection,
) -> Result<BTreeMap<i64, IdentificationOutcome>, Error> {
    let mut by_hand = by_hand(connection)?;
    let mut decisions = decisions(connection)?;
    let releases: Vec<(i64, Id)> =
        rows(connection, "SELECT id, public_uuid FROM release", |row| {
            Ok((row.get("id")?, Id::from_bytes(row.get("public_uuid")?)))
        })?;
    let outcomes = releases.into_iter().map(|(row, release)| {
        let on = by_hand.remove(&row).unwrap_or_default();
        let found = decisions.remove(&release);
        let found = found.filter(|found| !is_refused(found, &on));
        (row, outcome(found.as_ref(), &on))
    });
    Ok(outcomes.collect())
}

/// Whether a release is still to be identified, of those that were `pending` at the
/// last check: nobody chose its album, and nothing was decided since of the same
/// evidence with these versions. What is `found` is no more than what was not
/// refused.
fn is_outstanding(
    release: Id,
    (pending, versions): (&PendingEvidence, &Versions),
    found: Option<&StoredDecision>,
    on: &ByHand,
) -> bool {
    let stands = |now| found.is_some_and(|of| of.evidence == now && of.versions == *versions);
    on.chosen.is_none() && pending.get(&release).is_some_and(|now| !stands(*now))
}

/// How far the library has come, or `None` while the catalog has yet to show
/// the last change to it.
pub(crate) fn mark(connection: &Connection) -> Result<Option<Mark>, Error> {
    let (_, key) = evidence_key(connection)?;
    // A reply stored for a correction is no evidence here.
    let key = EvidenceKey {
        lookup_id: 0,
        ..key
    };
    Ok((key.catalog_rev == key.projected_catalog_rev).then_some(Mark(key)))
}

fn identifier(scheme: Option<String>, value: Option<String>) -> Option<Identifier> {
    let (scheme, value) = scheme.zip(value)?;
    Some(Identifier { scheme, value })
}

/// Reads one row of `release_identification`.
fn decision(row: &rusqlite::Row<'_>) -> Result<StoredDecision, Error> {
    let outcome: String = row.get("outcome")?;
    let basis: Option<String> = row.get("basis_json")?;
    let tied: Option<String> = row.get("tied_json")?;
    let near: Option<String> = row.get("near_json")?;
    let near: Option<Rejected> = near.map(|json| serde_json::from_str(&json)).transpose()?;
    if let Some(of) = &near
        && (of.delta.trim().is_empty()
            || of.candidate.basis.is_none()
            || of.candidate.summary.id().is_none())
    {
        return Err(Error::Corrupt("nearest release"));
    }
    let edition = identifier(row.get("edition_scheme")?, row.get("edition_value")?);
    let album = identifier(row.get("album_scheme")?, row.get("album_value")?);
    Ok(StoredDecision {
        outcome: DecisionOutcome::parse(&outcome)
            .ok_or(Error::Corrupt("what a release was identified as"))?,
        step: row.get("step")?,
        reason: row.get("reason")?,
        matched: basis
            .map(|basis| serde_json::from_str::<StoredMatch>(&basis))
            .transpose()?
            .map(|basis| basis.candidate(edition, album)),
        near,
        tied: tied
            .map(|tied| serde_json::from_str(&tied))
            .transpose()?
            .unwrap_or_default(),
        evidence: EvidenceHashes {
            identifying: row.get("identifying_hash")?,
            describing: row.get("describing_hash")?,
        },
        versions: Versions {
            policy: row.get("policy_version")?,
            reader: row.get("reader_version")?,
        },
    })
}

/// Reads one row with its release's public ID, or nothing, and logs it, when
/// what the row holds cannot be read.
fn readable(row: &rusqlite::Row<'_>) -> Result<Option<(Id, StoredDecision)>, Error> {
    let release = Id::from_bytes(row.get("public_uuid")?);
    match decision(row) {
        Ok(decision) => Ok(Some((release, decision))),
        // Also one that SQLite cannot give as what its column holds.
        Err(error) => {
            tracing::warn!(
                %release, %error,
                "a stored decision cannot be read, and counts as none"
            );
            Ok(None)
        }
    }
}

/// Every decision that can be read, by the release's public ID.
fn decisions(connection: &Connection) -> Result<BTreeMap<Id, StoredDecision>, Error> {
    let mut statement = connection.prepare(
        "SELECT e.public_uuid, i.*
         FROM release_identification i JOIN entity e ON e.id = i.release_id",
    )?;
    let mut found = statement.query([])?;
    let mut all = BTreeMap::new();
    while let Some(row) = found.next()? {
        all.extend(readable(row)?);
    }
    Ok(all)
}

/// The decision about the release of this row and when it was made, if there
/// is one that can be read.
pub(crate) fn decision_about(
    connection: &Connection,
    release: i64,
) -> Result<Option<(StoredDecision, i64)>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT e.public_uuid, i.*
         FROM release_identification i JOIN entity e ON e.id = i.release_id
         WHERE i.release_id = ?1",
    )?;
    let mut found = statement.query([release])?;
    let Some(row) = found.next()? else {
        return Ok(None);
    };
    let at_ms = row.get("decided_at_ms")?;
    Ok(readable(row)?.map(|(_, decision)| (decision, at_ms)))
}

/// Takes away what was found in the background about the release of this row.
pub(crate) fn forget(connection: &Connection, release: i64) -> Result<(), Error> {
    connection.execute(
        "DELETE FROM release_identification WHERE release_id = ?1",
        [release],
    )?;
    Ok(())
}

/// Clears the covers of these releases that only a match not in force any more found.
fn settle_artwork<'a>(
    write: &Write<'_>,
    releases: impl IntoIterator<Item = &'a Id>,
    rules: ArtworkRules,
) -> Result<(), Error> {
    let mut rows = write
        .connection()
        .prepare("SELECT id FROM entity WHERE public_uuid = ?1")?;
    let mut changed = Vec::new();
    for release in releases {
        let row = rows.query_row([release.as_bytes()], |row| row.get("id"));
        if let Some(row) = row.optional()? {
            settle(write, SubjectRow::cover(row), rules)?;
            changed.push(row);
        }
    }
    settle_artists(write, changed, rules)
}

fn external(of: Identifier) -> ExternalId {
    ExternalId {
        scheme: of.scheme,
        value: of.value,
    }
}

/// An album at a service, as the contract shows it.
pub fn matched(of: Summary) -> MatchedRelease {
    MatchedRelease {
        edition: of.edition.map(external),
        album: of.album.map(external),
        title: of.title,
        artist: of.artist,
        year: of.year,
        country: of.country,
        formats: of.formats,
        track_count: u32::try_from(of.track_count).unwrap_or(u32::MAX),
        link: of.link,
    }
}

impl Catalog {
    /// `identification.list`: what was found and decided about each release, a
    /// page at a time, that which came into the library last first.
    /// `automatic_lookups` says whether the hub looks albums up by itself,
    /// which the library does not know.
    pub fn identifications(
        &self,
        params: &IdentificationListParams,
        automatic_lookups: bool,
    ) -> Result<IdentificationList, Error> {
        let limit = params.limit.unwrap_or(DEFAULT_IDENTIFICATIONS);
        if !(1..=MAX_IDENTIFICATIONS).contains(&limit) {
            return Err(Error::Invalid("`limit` is from 1 to 500"));
        }
        self.read_snapshot(|connection| {
            // A release's row is its age: IDs are given in order, and one that
            // is no more keeps its own.
            let row_of = |release: &ReleaseId| {
                connection
                    .query_row(
                        "SELECT id FROM entity WHERE public_uuid = ?1 AND kind = 'release'",
                        [release.as_bytes()],
                        |row| row.get::<_, i64>(0),
                    )
                    .optional()
            };
            let before = match &params.before_release_id {
                None => i64::MAX,
                Some(release) => row_of(release)?.ok_or(Error::NotFound("no such release"))?,
            };
            let only = params.release_id.as_ref().map(row_of).transpose()?;
            let mut statement = connection.prepare_cached(
                "SELECT release_id FROM release_identification i
                     WHERE NOT EXISTS (
                       SELECT 1 FROM entity_successor WHERE entity_id = i.release_id)",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            let mut releases = rows.collect::<Result<BTreeSet<i64>, _>>()?;
            let mut by_hand = by_hand(connection)?;
            releases.extend(by_hand.keys());
            let wanted = params.outcome.as_ref();
            // Those that nothing is decided about are many, and are given to who asks
            // for them: all that a tile stands for.
            let with_undecided = wanted == Some(&IdentificationOutcome::Pending);
            if with_undecided {
                let mut undecided = connection.prepare_cached(
                    "SELECT id FROM release r
                     WHERE tile_key IS NOT NULL
                       AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)",
                )?;
                let rows = undecided.query_map([], |row| row.get("id"))?;
                releases.extend(rows.collect::<Result<Vec<i64>, _>>()?);
            }
            // One that is asked about by its ID is given also when nobody has
            // decided about it, for a client to choose its album.
            let is_shown = "SELECT EXISTS (SELECT 1 FROM release WHERE id = ?1)
                              AND NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = ?1)";
            if let Some(release) = only.flatten()
                && connection.query_row(is_shown, [release], |row| row.get(0))?
            {
                releases.insert(release);
            }
            releases.retain(|row| *row < before && only.is_none_or(|only| only == Some(*row)));
            let reader = RowReader::new(connection)?;
            let mut identifications: Vec<Identification> = Vec::new();
            let mut next_release_id = None;
            let mut bytes = 0;
            for row in releases.into_iter().rev() {
                let on = by_hand.remove(&row).unwrap_or_default();
                let found = found(connection, row, &on)?;
                let is_decided = found.is_some() || !on.is_empty();
                let shown = outcome(found.as_ref().map(|(found, _)| found), &on);
                let is_wanted = wanted.is_none_or(|of| *of == shown);
                // Told before its files are read, for a list of what is rare.
                if !is_wanted || !(is_decided || with_undecided || only.is_some()) {
                    continue;
                }
                let listed = reader.read(row, found, on)?.listed(
                    connection,
                    automatic_lookups,
                    only.is_some(),
                )?;
                bytes += serde_json::to_vec(&listed)?.len();
                let is_full = identifications.len() == limit as usize || bytes > MOST_IN_A_PAGE;
                if let Some(last) = identifications.last().filter(|_| is_full) {
                    next_release_id = Some(last.release_id);
                    break;
                }
                identifications.push(listed);
            }
            let (library_revision, _) = list_catalog_revisions(connection)?;
            Ok(IdentificationList {
                library_revision,
                automatic_lookups,
                next_release_id,
                identifications,
            })
        })
    }

    /// The releases that are still to be identified, of those `pending` at the last check:
    /// they are releases still, have no album chosen by hand, and have no decision since that
    /// was made of the same evidence with these versions. No file's tags are read for it.
    pub fn yet_to_identify(
        &self,
        pending: (&PendingEvidence, &Versions),
    ) -> Result<BTreeSet<Id>, Error> {
        self.read_snapshot(|connection| {
            let releases = standing(connection)?.into_iter();
            let left = releases.filter(|(release, found, on)| {
                is_outstanding(*release, pending, found.as_ref(), on)
            });
            Ok(left.map(|(release, ..)| release).collect())
        })
    }

    /// What the files of this release say that are there, to compare another
    /// with that a listener names for it, if it still is what they were shown.
    pub fn evidence_of(&self, release: Id, seen: &str) -> Result<Evidence, Error> {
        let _ = self.catch_up_catalog()?;
        self.read_snapshot(|connection| {
            let row = as_seen(connection, release, seen)?;
            evidence_there(connection, row.release)
        })
    }

    /// How far the library has come, or `None` while the catalog has yet to
    /// show the last change to it.
    pub fn identification_mark(&self) -> Result<Option<Mark>, Error> {
        self.read(mark)
    }

    /// Whether there is a decision about any release.
    pub fn any_decision(&self) -> Result<bool, Error> {
        self.read(|connection| {
            Ok(connection.query_row(
                "SELECT EXISTS (SELECT 1 FROM release_identification)",
                [],
                |row| row.get(0),
            )?)
        })
    }

    /// Reads the library, or nothing while the catalog has yet to show the
    /// last change to it. It reads every file's tags, which takes a while on
    /// a large library.
    pub fn identifiable(&self) -> Result<Option<Identifiable>, Error> {
        self.read_snapshot(|connection| {
            let Some(mark) = mark(connection)? else {
                return Ok(None);
            };
            let releases = Releases::read(connection)?;
            let ordered = rows(
                connection,
                &format!(
                    "SELECT public_uuid FROM release r
                     WHERE NOT EXISTS (SELECT 1 FROM entity_successor WHERE entity_id = r.id)
                     ORDER BY {IS_ARTLESS} DESC, plays DESC, added_at_ms DESC, id DESC"
                ),
                |row| Ok(Id::from_bytes(row.get("public_uuid")?)),
            )?;
            let decisions = decisions(connection)?;
            let open = ordered.iter().copied();
            let open: BTreeSet<Id> = open.filter(|id| !releases.is_chosen(*id)).collect();
            let gone = decisions.keys().filter(|id| !open.contains(id));
            let gone = gone.copied().collect();
            let with_files = ordered
                .into_iter()
                .filter(|id| open.contains(id))
                .filter_map(|id| Some((id, releases.evidence(id)?)));
            let successors = rows(
                connection,
                "SELECT old.public_uuid AS old, now.public_uuid AS now
                 FROM entity_successor s
                 JOIN entity old ON old.id = s.entity_id
                 JOIN entity now ON now.id = s.successor_id
                 WHERE s.kind = 'release'",
                |row| {
                    let [old, now] = [row.get("old")?, row.get("now")?].map(Id::from_bytes);
                    Ok((old, now))
                },
            )?;
            Ok(Some(Identifiable {
                successors: successors.into_iter().collect(),
                mark,
                releases: with_files.collect(),
                decisions,
                gone,
            }))
        })
    }

    /// Withdraws the decisions about the releases `withdrawn`, and makes the
    /// matches of those `demoted` suggestions, each for its reason, if they are not
    /// yet. The hash of zeros is of no evidence, so such a release is looked up again
    /// also when its files or the policy are changed back. Changes nothing, and says so
    /// with `false`, when the library is no longer as it was at `at`. A cover that only
    /// such a match found shows no longer.
    pub fn settle_decisions(
        &self,
        at: Mark,
        demoted: BTreeMap<Id, Option<&'static str>>,
        withdrawn: Vec<Id>,
    ) -> Result<bool, Error> {
        let rules = self.artwork;
        self.write_decisions(is_at(at), move |write| {
            let (connection, rev) = (write.connection(), write.rev());
            let mut demote = connection.prepare(
                "UPDATE release_identification
                 SET outcome = 'suggested', reason = ?3, describing_hash = zeroblob(32), rev = ?2
                 WHERE release_id = (SELECT id FROM entity WHERE public_uuid = ?1)",
            )?;
            for (release, reason) in &demoted {
                demote.execute((release.as_bytes(), rev, reason))?;
            }
            let mut withdraw = connection.prepare(
                "DELETE FROM release_identification
                 WHERE release_id = (SELECT id FROM entity WHERE public_uuid = ?1)",
            )?;
            for release in &withdrawn {
                withdraw.execute([release.as_bytes()])?;
            }
            settle_artwork(write, demoted.keys().chain(&withdrawn), rules)
        })
    }

    /// Stores these decisions, each in place of the one before about its
    /// release. The library had their evidence at `at`. Changes nothing, and
    /// says so with `false`, when it is no longer as it was then. A cover that only
    /// a match before these found shows no longer.
    pub fn store_decisions(
        &self,
        at: Mark,
        decisions: Arc<BTreeMap<Id, StoredDecision>>,
    ) -> Result<bool, Error> {
        let rules = self.artwork;
        self.write_decisions(is_at(at), move |write| {
            insert_decisions(write, &decisions, rules)
        })
    }

    /// Stores this decision if its release has the evidence that it was made of, whatever
    /// else has changed, and also while the catalog has yet to show that. Says whether it
    /// does: not where a file is missing, or a listener has said what the album is.
    pub fn store_decision(&self, release: Id, decision: StoredDecision) -> Result<bool, Error> {
        let rules = self.artwork;
        let evidence = decision.evidence;
        let is_same = move |connection: &Connection| {
            let row = release_row(connection, release)?;
            let read = Releases::read_of(connection, Some(row))?;
            let now = read.evidence(release).map(|of| of.hashes()).transpose()?;
            Ok(now == Some(evidence) && !read.is_chosen(release))
        };
        self.write_decisions(is_same, move |write| {
            insert_decisions(write, &[(release, decision)].into(), rules)
        })
    }

    /// Runs `work` in a transaction that finds the library as `is_as_it_was` says, or not
    /// at all.
    fn write_decisions(
        &self,
        is_as_it_was: impl FnOnce(&Connection) -> Result<bool, Error> + Send + 'static,
        work: impl FnOnce(&Write<'_>) -> Result<(), Error> + Send + 'static,
    ) -> Result<bool, Error> {
        let request = WriteRequest {
            method: METHOD,
            command: None,
            client: None,
        };
        let scoped = request
            .scoped(WriteScope::NonCatalog, InvalidationSet::IDENTIFICATION)
            .search_when_marked();
        let written = self.write(scoped, move |write| {
            if !is_as_it_was(write.connection())? {
                return Err(Error::Unchanged);
            }
            work(write)?;
            Ok(String::new())
        });
        match written {
            Ok(_) => Ok(true),
            Err(Error::Unchanged) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

/// Whether the library is as it was at this mark.
fn is_at(at: Mark) -> impl FnOnce(&Connection) -> Result<bool, Error> {
    move |connection| Ok(mark(connection)? == Some(at))
}

fn insert_decisions(
    write: &Write<'_>,
    decisions: &BTreeMap<Id, StoredDecision>,
    rules: ArtworkRules,
) -> Result<(), Error> {
    let (connection, now_ms, rev) = (write.connection(), write.now_ms(), write.rev());
    let mut insert = connection.prepare(
        "INSERT OR REPLACE INTO release_identification
                   (release_id, outcome, step, reason, album_scheme, album_value,
                    edition_scheme, edition_value, basis_json, tied_json,
                    identifying_hash, describing_hash, policy_version, reader_version,
                    decided_at_ms, rev, near_json)
                 SELECT id, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17
                 FROM entity WHERE public_uuid = ?1",
    )?;
    for (release, decision) in decisions {
        let matched = decision.matched.as_ref();
        let [album, edition] = [
            matched.and_then(|of| of.album.as_ref()),
            matched.and_then(|of| of.edition.as_ref()),
        ]
        .map(|id| id.map(|id| (&id.scheme, &id.value)).unzip());
        let basis = matched.map(|of| serde_json::to_string(&StoredMatch::from(of)));
        let is_tie = decision.outcome == DecisionOutcome::Tie;
        let tied = is_tie.then(|| serde_json::to_string(&decision.tied));
        insert.execute(rusqlite::params![
            release.as_bytes(),
            decision.outcome.as_str(),
            decision.step,
            decision.reason,
            album.0,
            album.1,
            edition.0,
            edition.1,
            basis.transpose()?,
            tied.transpose()?,
            decision.evidence.identifying,
            decision.evidence.describing,
            decision.versions.policy,
            decision.versions.reader,
            now_ms,
            rev,
            decision
                .near
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?
        ])?;
    }
    settle_artwork(write, decisions.keys(), rules)
}
