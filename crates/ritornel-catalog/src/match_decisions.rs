//! What a listener said about which album a release is: that it is one, or
//! that it is not one. Both are kept in the ledger, `curation_decision`, and
//! go by the files they were said about, as its other answers do. Nothing
//! here changes the catalog. See "Decisions by hand" in
//! docs/internals/identification.md.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_domain::identify::{Candidate, Identifier, Summary};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::curation_store::{DecisionKind, files_of, insert_decision, release_row, withdraw};
use crate::identification_store::{forget, mark};
use crate::library_store::Write;
use crate::match_row::{MatchRow, RowReader, found};
use crate::{Catalog, Error, Id, WriteRequest, Written};

/// What a row of either kind records.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    /// The files that it was said about, by their rows and in that order.
    items: Vec<i64>,
    /// The release at the service.
    #[serde(flatten)]
    pub(crate) release: Summary,
}

/// A decision that is not undone.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Standing {
    row: i64,
    pub(crate) id: Id,
    pub(crate) at_ms: i64,
    pub(crate) record: Record,
}

/// The standing decisions about one release's files.
#[derive(Debug, Default, Serialize)]
pub(crate) struct ByHand {
    /// The choice that was made about just the files it has, and so says which
    /// album it is.
    pub(crate) chosen: Option<Standing>,
    /// The choices that were made about some of them and others, the oldest
    /// first. They wait for their files to be one release again.
    pub(crate) dormant: Vec<Standing>,
    /// The refusals of any of its files, the oldest first.
    pub(crate) refusals: Vec<Standing>,
}

impl ByHand {
    /// The releases and albums that it is not.
    pub(crate) fn refused(&self) -> BTreeSet<Identifier> {
        let releases = self.refusals.iter().map(|refusal| &refusal.record.release);
        let ids = releases.flat_map(|of| of.edition.iter().chain(&of.album));
        ids.cloned().collect()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chosen.is_none() && self.dormant.is_empty() && self.refusals.is_empty()
    }
}

/// The releases that some of these files are on, by their rows.
fn releases_of(connection: &Connection, files: &[i64]) -> Result<BTreeSet<i64>, Error> {
    let mut release_of = connection.prepare_cached(
        "SELECT coalesce(s.successor_id, ta.release_id)
         FROM placement a
         JOIN source_item si ON si.id = a.source_item_id
         JOIN track ta ON ta.id = a.track_id
         LEFT JOIN entity_successor s ON s.entity_id = ta.release_id
         WHERE a.source_item_id = ?1 AND ta.release_id IS NOT NULL
           AND si.item_kind = 'file' AND si.retired_at_ms IS NULL",
    )?;
    let mut releases = BTreeSet::new();
    for file in files {
        let release = release_of.query_row([file], |row| row.get::<_, i64>(0));
        releases.extend(release.optional()?);
    }
    Ok(releases)
}

/// The standing decisions, by the row of each release they are about now.
pub(crate) fn by_hand(connection: &Connection) -> Result<BTreeMap<i64, ByHand>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT d.id, d.public_uuid, d.kind, d.record, d.decided_at_ms
         FROM curation_decision d
         WHERE d.kind IN (?1, ?2)
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id",
    )?;
    let refusal = DecisionKind::MatchRefusal.as_str();
    let mut found = statement.query([DecisionKind::MatchChoice.as_str(), refusal])?;
    let mut all: BTreeMap<i64, ByHand> = BTreeMap::new();
    while let Some(row) = found.next()? {
        let standing = Standing {
            row: row.get("id")?,
            id: Id::from_bytes(row.get("public_uuid")?),
            at_ms: row.get("decided_at_ms")?,
            record: serde_json::from_str(&row.get::<_, String>("record")?)?,
        };
        let is_refusal = row.get::<_, String>("kind")? == refusal;
        for release in releases_of(connection, &standing.record.items)? {
            let on = all.entry(release).or_default();
            if is_refusal {
                on.refusals.push(standing.clone());
            } else if files_of(connection, release)? == standing.record.items {
                on.dormant.extend(on.chosen.replace(standing.clone()));
            } else {
                on.dormant.push(standing.clone());
            }
        }
    }
    Ok(all)
}

/// A choice or a refusal that was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decided {
    /// Its public ID.
    pub id: Id,
    /// The release at the service that it is about.
    pub release: Summary,
}

/// A choice or a refusal that was undone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    /// The public ID of the undo.
    pub id: Id,
    /// That of what it undid.
    pub undoes: Id,
    /// The title of the release that was about.
    pub title: String,
}

/// The release, if it is all that it was when a client was given `seen` for
/// it. This is the one test of whether a listener decides about what they were
/// shown. While the catalog has yet to show the last change to the library,
/// nothing is.
pub(crate) fn as_seen(connection: &Connection, release: Id, seen: &str) -> Result<MatchRow, Error> {
    if mark(connection)?.is_none() {
        return Err(Error::PlanStale);
    }
    let release = release_row(connection, release)?;
    let on = by_hand(connection)?.remove(&release).unwrap_or_default();
    let found = found(connection, release, &on)?;
    let row = RowReader::new(connection)?.read(release, found, on)?;
    if row.seen()? != seen {
        return Err(Error::PlanStale);
    }
    Ok(row)
}

const NOT_SHOWN: Error = Error::Invalid("that edition is not listed for the release");

impl MatchRow {
    /// Keeps a decision about it, in place of these choices and of what was
    /// found in the background.
    fn keep<'a>(
        &self,
        write: &Write<'_>,
        request: &WriteRequest,
        kind: DecisionKind,
        release: Summary,
        instead_of: impl IntoIterator<Item = &'a Standing>,
    ) -> Result<Decided, Error> {
        for choice in instead_of {
            withdraw(write, request, choice.row)?;
        }
        forget(write.connection(), self.release)?;
        let record = Record {
            items: self.items(),
            release,
        };
        let (_, id) = insert_decision(write, kind, request, &record, None)?;
        let release = record.release;
        Ok(Decided { id, release })
    }

    /// Keeps a choice, in place of every other that has one of its files.
    fn choose(
        &self,
        write: &Write<'_>,
        request: &WriteRequest,
        of: Summary,
    ) -> Result<Decided, Error> {
        if self.items().is_empty() {
            return Err(Error::Invalid("that release has no files"));
        }
        let chosen = self.on.chosen.as_ref();
        if chosen.is_some_and(|choice| choice.record.release.id() == of.id()) {
            return Err(Error::AlreadyChosen);
        }
        let others = chosen.into_iter().chain(&self.on.dormant);
        self.keep(write, request, DecisionKind::MatchChoice, of, others)
    }
}

impl Catalog {
    /// Keeps `edition`, which is listed for the release, as the album that it
    /// is. While its files are the same, nothing but the listener changes it.
    pub fn accept_match(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        edition: Identifier,
        finish: impl FnOnce(i64, Decided) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, move |write, request| {
            let row = as_seen(write.connection(), release, &seen)?;
            let offered = row.offered(&edition).ok_or(NOT_SHOWN)?;
            Ok(finish(write.rev(), row.choose(write, request, offered)?))
        })
    }

    /// Keeps a release that the listener named as the album that this one is,
    /// as its service describes it.
    pub fn choose_match(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        named: Candidate,
        finish: impl FnOnce(i64, Decided) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, move |write, request| {
            let row = as_seen(write.connection(), release, &seen)?;
            let chosen = row.choose(write, request, named.summary())?;
            Ok(finish(write.rev(), chosen))
        })
    }

    /// Keeps that the release is not `edition`, which is listed for it, nor the
    /// album of that, and takes the match away. This is the one place that
    /// writes a refusal: what else goes with a refused match goes in its
    /// transaction.
    pub fn refuse_match(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        edition: Identifier,
        finish: impl FnOnce(i64, Decided) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, move |write, request| {
            let row = as_seen(write.connection(), release, &seen)?;
            let offered = row.offered(&edition).ok_or(NOT_SHOWN)?;
            let kind = DecisionKind::MatchRefusal;
            let decided = row.keep(write, request, kind, offered, &row.on.chosen)?;
            Ok(finish(write.rev(), decided))
        })
    }

    /// Undoes a choice or a refusal, by its ID, and has the releases that its
    /// files are on looked up again.
    pub fn undo_match_decision(
        &self,
        request: WriteRequest,
        decision: Id,
        finish: impl FnOnce(i64, Undone) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        self.decide(request, move |write, request| {
            let connection = write.connection();
            let found: Option<(i64, String, bool)> = connection
                .query_row(
                    "SELECT d.id, d.record,
                            EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
                     FROM curation_decision d
                     WHERE d.public_uuid = ?1 AND d.kind IN (?2, ?3)",
                    (
                        decision.as_bytes(),
                        DecisionKind::MatchChoice.as_str(),
                        DecisionKind::MatchRefusal.as_str(),
                    ),
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let (row, record, undone) =
                found.ok_or(Error::NotFound("no such choice or refusal of a match"))?;
            if undone {
                return Err(Error::Invalid("that decision is undone already"));
            }
            let id = withdraw(write, request, row)?;
            let record: Record = serde_json::from_str(&record)?;
            // One that was found before the decision may be of other files.
            for release in releases_of(connection, &record.items)? {
                forget(connection, release)?;
            }
            let undone = Undone {
                id,
                undoes: decision,
                title: record.release.title,
            };
            Ok(finish(write.rev(), undone))
        })
    }

    /// Runs `work` as one write of the ledger. The catalog reads nothing of
    /// it, so its revision stays. A command that was carried out before is
    /// answered as it was, and has nothing written.
    fn decide<F>(&self, request: WriteRequest, work: F) -> Result<Written, Error>
    where
        F: FnOnce(&Write<'_>, &WriteRequest) -> Result<String, Error> + Send + 'static,
    {
        if let Some(command) = &request.command
            && let Some(done) = self.replay(command)?
        {
            return Ok(done);
        }
        let _ = self.catch_up_catalog()?;
        let scoped = request
            .scoped(WriteScope::CurationOnly, InvalidationSet::IDENTIFICATION)
            .search_when_marked();
        self.write(scoped, move |write| work(write, &request))
    }
}
