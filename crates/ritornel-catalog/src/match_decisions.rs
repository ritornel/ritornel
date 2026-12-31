//! What a listener said about which album a release is: that it is one, or
//! that it is not one. Both are kept in the ledger, `curation_decision`, and
//! go by the files they were said about, as its other answers do. Nothing
//! here writes the catalog, which joins artists and albums by it later
//! (`reconciliation.rs`). See "Decisions by hand" in
//! docs/internals/identification.md.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_domain::identify::{Candidate, Identifier, Summary};
use ritornel_store::{InvalidationSet, WriteScope};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::artwork_store::{SubjectRow, forget_found_by, settle, settle_artists, settle_release};
use crate::curation_store::{DecisionKind, files_of, insert_decision, release_row, withdraw};
use crate::identification_store::forget;
use crate::library_store::Write;
use crate::match_row::{MatchRow, RowReader, found};
use crate::resolver_task::is_all_shown;
use crate::{ArtworkRules, Catalog, Error, Id, WriteRequest, Written};

/// What a row of either kind records. No such row is ever written again, so
/// this form is its own, and changes only when the rows are to have another.
/// All but the files and the IDs is there to be shown, and may be left out.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Record {
    /// The files that it was said about, by their rows and in that order.
    items: Vec<i64>,
    /// The release that had them then, by its row. Nothing goes by it.
    release_id: i64,
    /// What it is or is not: a release at the service, its album, or both.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edition: Option<Identifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album: Option<Identifier>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    artist: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    formats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    track_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
}

impl Record {
    fn new(items: Vec<i64>, release_id: i64, of: Summary) -> Self {
        // Each field by its name, so that a new one is looked at here.
        let Summary {
            edition,
            album,
            title,
            artist,
            year,
            country,
            formats,
            link,
            track_count,
        } = of;
        Self {
            items,
            release_id,
            edition,
            album,
            title: Some(title),
            artist: Some(artist),
            year,
            country,
            formats,
            track_count: Some(track_count),
            link,
        }
    }

    /// What it is about, to show.
    pub(crate) fn summary(&self) -> Summary {
        Summary {
            edition: self.edition.clone(),
            album: self.album.clone(),
            title: self.title.clone().unwrap_or_default(),
            artist: self.artist.clone().unwrap_or_default(),
            year: self.year,
            country: self.country.clone(),
            formats: self.formats.clone(),
            link: self.link.clone(),
            track_count: self.track_count.unwrap_or_default(),
        }
    }

    /// The IDs of what it is about.
    fn ids(&self) -> impl Iterator<Item = &Identifier> {
        self.edition.iter().chain(&self.album)
    }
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
    /// first. They wait for their files to be one release again. So does one
    /// that was refused since, until that is undone.
    pub(crate) dormant: Vec<Standing>,
    /// The refusals of any of its files, the oldest first.
    pub(crate) refusals: Vec<Standing>,
}

impl ByHand {
    /// The releases and albums that it is not.
    pub(crate) fn refused(&self) -> BTreeSet<Identifier> {
        let ids = self
            .refusals
            .iter()
            .flat_map(|refusal| refusal.record.ids());
        ids.cloned().collect()
    }

    /// Adds a refusal, which is the newest decision so far. No choice from
    /// before it stands for the same release or album.
    fn refuse(&mut self, refusal: Standing) {
        let is_refused = |id: &Identifier| refusal.record.ids().any(|of| of == id);
        let chosen = &mut self.chosen;
        let refused = chosen.take_if(|choice| choice.record.ids().any(is_refused));
        self.dormant.extend(refused);
        self.refusals.push(refusal);
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.chosen.is_none() && self.dormant.is_empty() && self.refusals.is_empty()
    }
}

/// The releases that some of these files are on, by their rows.
pub(crate) fn releases_of(connection: &Connection, files: &[i64]) -> Result<BTreeSet<i64>, Error> {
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

/// The standing decisions, the oldest first, and whether each is a refusal.
fn standing(connection: &Connection) -> Result<Vec<(Standing, bool)>, Error> {
    let mut statement = connection.prepare_cached(
        "SELECT d.id, d.public_uuid, d.kind, d.record, d.decided_at_ms
         FROM curation_decision d
         WHERE d.kind IN (?1, ?2)
           AND NOT EXISTS (SELECT 1 FROM curation_decision w WHERE w.withdraws_id = d.id)
         ORDER BY d.id",
    )?;
    let refusal = DecisionKind::MatchRefusal.as_str();
    let mut found = statement.query([DecisionKind::MatchChoice.as_str(), refusal])?;
    let mut all = Vec::new();
    while let Some(row) = found.next()? {
        let standing = Standing {
            row: row.get("id")?,
            id: Id::from_bytes(row.get("public_uuid")?),
            at_ms: row.get("decided_at_ms")?,
            record: serde_json::from_str(&row.get::<_, String>("record")?)?,
        };
        all.push((standing, row.get::<_, String>("kind")? == refusal));
    }
    Ok(all)
}

impl ByHand {
    /// Adds a decision about some of the files of a release, which has these by
    /// now.
    fn add(&mut self, standing: Standing, is_refusal: bool, files: &[i64]) {
        if is_refusal {
            self.refuse(standing);
        } else if files == standing.record.items {
            self.dormant.extend(self.chosen.replace(standing));
        } else {
            self.dormant.push(standing);
        }
    }
}

/// The standing decisions, by the row of each release they are about now.
pub(crate) fn by_hand(connection: &Connection) -> Result<BTreeMap<i64, ByHand>, Error> {
    let mut all: BTreeMap<i64, ByHand> = BTreeMap::new();
    for (standing, is_refusal) in standing(connection)? {
        for release in releases_of(connection, &standing.record.items)? {
            let files = files_of(connection, release)?;
            let on = all.entry(release).or_default();
            on.add(standing.clone(), is_refusal, &files);
        }
    }
    Ok(all)
}

/// The standing decisions about one release. The files of no other are looked
/// up.
pub(crate) fn by_hand_about(connection: &Connection, release: i64) -> Result<ByHand, Error> {
    let files = files_of(connection, release)?;
    let mut on = ByHand::default();
    for (standing, is_refusal) in standing(connection)? {
        if standing
            .record
            .items
            .iter()
            .any(|item| files.binary_search(item).is_ok())
        {
            on.add(standing, is_refusal, &files);
        }
    }
    Ok(on)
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
    if !is_all_shown(connection)? {
        return Err(Error::PlanStale);
    }
    let release = release_row(connection, release)?;
    let on = by_hand_about(connection, release)?;
    let found = found(connection, release, &on)?;
    let row = RowReader::new(connection)?.read(release, found, on)?;
    if row.seen()? != seen {
        return Err(Error::PlanStale);
    }
    Ok(row)
}

const NOT_SHOWN: Error = Error::Invalid("that album is not listed for the release");

impl MatchRow {
    /// Keeps a decision about it, in place of these choices and of what was
    /// found in the background. A decision goes by files, so one without any
    /// would never count.
    fn keep<'a>(
        &self,
        write: &Write<'_>,
        request: &WriteRequest,
        kind: DecisionKind,
        release: Summary,
        instead_of: impl IntoIterator<Item = &'a Standing>,
    ) -> Result<Decided, Error> {
        let items = self.items();
        if items.is_empty() {
            return Err(Error::Invalid("that release has no files"));
        }
        for choice in instead_of {
            withdraw(write, request, choice.row)?;
        }
        forget(write.connection(), self.release)?;
        let record = Record::new(items, self.release, release.clone());
        let (_, id) = insert_decision(write, kind, request, &record, None)?;
        Ok(Decided { id, release })
    }

    /// Keeps a choice, in place of every other that has one of its files.
    fn choose(
        &self,
        write: &Write<'_>,
        request: &WriteRequest,
        of: Summary,
        rules: ArtworkRules,
    ) -> Result<Decided, Error> {
        let chosen = self.on.chosen.as_ref();
        if chosen.is_some_and(|choice| choice.record.ids().next() == of.id()) {
            return Err(Error::AlreadyChosen);
        }
        let others = chosen.into_iter().chain(&self.on.dormant);
        let decided = self.keep(write, request, DecisionKind::MatchChoice, of, others)?;
        // A cover that only the match before this one found shows no longer.
        settle_release(write, self.release, rules)?;
        Ok(decided)
    }
}

impl Catalog {
    /// Keeps the album of this ID, which is listed for the release, as the one
    /// that it is. While its files are the same, nothing but the listener changes it.
    pub fn accept_match(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        id: Identifier,
        finish: impl FnOnce(i64, Decided) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        let rules = self.artwork;
        self.decide(
            request,
            InvalidationSet::IDENTIFICATION,
            move |write, request| {
                let row = as_seen(write.connection(), release, &seen)?;
                let offered = row.offered(&id).ok_or(NOT_SHOWN)?;
                let chosen = row.choose(write, request, offered, rules)?;
                Ok(finish(write.rev(), chosen))
            },
        )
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
        let rules = self.artwork;
        self.decide(
            request,
            InvalidationSet::IDENTIFICATION,
            move |write, request| {
                let row = as_seen(write.connection(), release, &seen)?;
                let chosen = row.choose(write, request, named.summary(), rules)?;
                Ok(finish(write.rev(), chosen))
            },
        )
    }

    /// Keeps that the release is not the one of this ID, which is listed for
    /// it, nor the album of that, and takes the match away, with the covers found by
    /// it. This is the one place that writes a refusal: what else goes with a refused
    /// match goes in its transaction.
    pub fn refuse_match(
        &self,
        request: WriteRequest,
        (release, seen): (Id, String),
        id: Identifier,
        finish: impl FnOnce(i64, Decided) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        let rules = self.artwork;
        self.decide(
            request,
            InvalidationSet::IDENTIFICATION,
            move |write, request| {
                let row = as_seen(write.connection(), release, &seen)?;
                let offered = row.offered(&id).ok_or(NOT_SHOWN)?;
                let kind = DecisionKind::MatchRefusal;
                let decided = row.keep(write, request, kind, offered, &row.on.chosen)?;
                let refused = decided.release.edition.iter().chain(&decided.release.album);
                forget_found_by(write, row.release, refused, rules)?;
                Ok(finish(write.rev(), decided))
            },
        )
    }

    /// Undoes a choice or a refusal, by its ID, and has the releases that its
    /// files are on looked up again. A cover that only an undone choice found shows no
    /// longer, whether anybody is asked for another or not.
    pub fn undo_match_decision(
        &self,
        request: WriteRequest,
        decision: Id,
        finish: impl FnOnce(i64, Undone) -> String + Send + 'static,
    ) -> Result<Written, Error> {
        let rules = self.artwork;
        self.decide(
            request,
            InvalidationSet::IDENTIFICATION,
            move |write, request| {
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
                let releases = releases_of(connection, &record.items)?;
                for &release in &releases {
                    forget(connection, release)?;
                    settle(write, SubjectRow::cover(release), rules)?;
                }
                settle_artists(write, releases, rules)?;
                let undone = Undone {
                    id,
                    undoes: decision,
                    title: record.title.unwrap_or_default(),
                };
                Ok(finish(write.rev(), undone))
            },
        )
    }

    /// Runs `work` as one write of the ledger, which touches this. The catalog
    /// reads nothing of it, so its revision stays. A command that was carried out
    /// before is answered as it was, and has nothing written.
    pub(crate) fn decide<F>(
        &self,
        request: WriteRequest,
        touches: InvalidationSet,
        work: F,
    ) -> Result<Written, Error>
    where
        F: FnOnce(&Write<'_>, &WriteRequest) -> Result<String, Error> + Send + 'static,
    {
        if let Some(command) = &request.command
            && let Some(done) = self.replay(command)?
        {
            return Ok(done);
        }
        self.wait_until_shown()?;
        let scoped = request
            .scoped(WriteScope::CurationOnly, touches)
            .search_when_marked();
        self.write(scoped, move |write| work(write, &request))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(scheme: &str, value: &str) -> Identifier {
        Identifier {
            scheme: scheme.to_owned(),
            value: value.to_owned(),
        }
    }

    /// Rows with these very words are in the ledgers of listeners for good.
    #[test]
    fn record_is_kept_as_this_json() {
        let whole = Summary {
            edition: Some(id("tin:release", "2")),
            album: Some(id("tin:album", "a")),
            title: "Tin Weather".to_owned(),
            artist: "Moss Arcade".to_owned(),
            year: Some(1987),
            country: Some("JP".to_owned()),
            formats: vec!["CD".to_owned(), "DVD".to_owned()],
            link: Some("https://tin.example/2".to_owned()),
            track_count: 3,
        };
        let alone = Summary {
            edition: None,
            year: None,
            country: None,
            formats: Vec::new(),
            link: None,
            ..whole.clone()
        };
        let whole_json = concat!(
            r#"{"items":[4,9],"releaseId":7,"edition":{"scheme":"tin:release","value":"2"},"#,
            r#""album":{"scheme":"tin:album","value":"a"},"title":"Tin Weather","#,
            r#""artist":"Moss Arcade","year":1987,"country":"JP","formats":["CD","DVD"],"#,
            r#""trackCount":3,"link":"https://tin.example/2"}"#
        );
        let alone_json = concat!(
            r#"{"items":[4,9],"releaseId":7,"album":{"scheme":"tin:album","value":"a"},"#,
            r#""title":"Tin Weather","artist":"Moss Arcade","trackCount":3}"#
        );
        for (of, json) in [(whole, whole_json), (alone, alone_json)] {
            let record = Record::new(vec![4, 9], 7, of.clone());
            assert_eq!(serde_json::to_string(&record).unwrap(), json);
            let read: Record = serde_json::from_str(json).unwrap();
            assert_eq!(read.summary(), of);
            assert_eq!((read.items, read.release_id), (vec![4, 9], 7));
        }
        // What is only shown may be missing.
        let bare = r#"{"items":[4],"releaseId":7,"edition":{"scheme":"tin:release","value":"2"}}"#;
        let bare: Record = serde_json::from_str(bare).unwrap();
        assert_eq!(bare.summary().id(), Some(&id("tin:release", "2")));
    }
}
