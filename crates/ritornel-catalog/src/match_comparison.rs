//! What a release of the library can be compared with, as the library holds it.
//! It only reads. See "The comparison" in docs/internals/identification.md.

use ritornel_domain::identify::{Candidate, Identifier, Summary};
use ritornel_store::list_catalog_revisions;
use rusqlite::Connection;

use crate::credit_store::{Document, Said, Subject, document};
use crate::curation_store::release_row;
use crate::identification::{Evidence, Releases, public_id};
use crate::match_decisions::by_hand_about;
use crate::match_row::found;
use crate::{Catalog, Error, Id};

/// What the files of a release say that are there.
#[derive(Debug)]
pub struct About {
    /// It.
    pub evidence: Evidence,
    /// The release at a service that is its match, or that was suggested or chosen
    /// for it.
    pub matched: Option<Identifier>,
    /// The library revision that this was read at.
    pub library_revision: u64,
}

/// A release of the library, and the releases at a service that it may be.
#[derive(Debug)]
pub struct Held {
    /// What its files say that are there.
    pub evidence: Evidence,
    /// The step that found them, where one did.
    pub step: Option<String>,
    /// Why they are not its match, where there is more to say.
    pub reason: Option<String>,
    /// The difference stored with a rejected release.
    pub near_delta: Option<String>,
    /// The releases.
    pub found: Vec<HeldRelease>,
    /// The library revision that this was read at.
    pub library_revision: u64,
}

/// What is held of one release at a service.
#[derive(Debug)]
pub enum HeldRelease {
    /// The match, as it was compared.
    Match(Candidate),
    /// One that was chosen or is one of a tie. What the service said of it, which
    /// has its track list, was kept only where it was asked who made it.
    Shown(Summary, Option<Document>),
    /// One that the files name, and that is no match.
    Rejected(Document),
}

/// What a service said of this release, if it was kept. Its scheme begins with the
/// key of the service.
fn said_of(connection: &Connection, id: &Identifier) -> Result<Option<Document>, Error> {
    let source = id.scheme.split(':').next().unwrap_or_default().to_owned();
    let of = Subject {
        source,
        id: id.clone(),
    };
    let said = document(connection, &of)?.map(|(document, _)| document);
    Ok(said.filter(|of| matches!(of.said, Said::Found(_))))
}

/// What the files of the release of this row say that are there.
pub(crate) fn evidence_there(connection: &Connection, release: i64) -> Result<Evidence, Error> {
    let releases = Releases::read_of(connection, Some(release))?;
    let evidence = releases.evidence_there(public_id(connection, release)?);
    Ok(evidence.unwrap_or_default())
}

impl Catalog {
    /// What the files of this release say that are there, and its match.
    pub fn evidence_about(&self, release: Id) -> Result<About, Error> {
        let _ = self.catch_up_catalog()?;
        self.read_snapshot(|connection| {
            let row = release_row(connection, release)?;
            let on = by_hand_about(connection, row)?;
            let matched = match &on.chosen {
                Some(choice) => Some(choice.record.summary()),
                None => found(connection, row, &on)?
                    .and_then(|(decision, _)| Some(decision.matched?.summary())),
            };
            let (library_revision, _) = list_catalog_revisions(connection)?;
            Ok(About {
                evidence: evidence_there(connection, row)?,
                matched: matched.and_then(|of| of.edition),
                library_revision,
            })
        })
    }

    /// What this release can be compared with: its match or its choice, those of
    /// a tie, or else those that its files name and that do not fit. One that was
    /// refused is none.
    pub fn held_matches(&self, release: Id) -> Result<Held, Error> {
        let _ = self.catch_up_catalog()?;
        self.read_snapshot(|connection| {
            let row = release_row(connection, release)?;
            let evidence = evidence_there(connection, row)?;
            let on = by_hand_about(connection, row)?;
            let decided = found(connection, row, &on)?.map(|(decision, _)| decision);
            let decided = decided.filter(|_| on.chosen.is_none());
            let why = decided.as_ref();
            let why = why.map(|of| (of.step.clone(), of.reason.clone()));
            let (step, reason) = why.unwrap_or_default();
            let shown = |of: Summary| {
                let said = of.id().map(|id| said_of(connection, id)).transpose()?;
                Ok::<_, Error>(HeldRelease::Shown(of, said.flatten()))
            };
            let mut held = Vec::new();
            let mut near_delta = None;
            if let Some(choice) = &on.chosen {
                held.push(shown(choice.record.summary())?);
            } else if let Some(decision) = decided {
                held.extend(decision.matched.map(HeldRelease::Match));
                let near = decision.near.map(|of| {
                    near_delta = Some(of.delta);
                    of.candidate
                });
                for other in decision.tied.into_iter().chain(near) {
                    let summary = other.summary;
                    held.push(match other.basis {
                        Some(basis) => {
                            HeldRelease::Match(basis.candidate(summary.edition, summary.album))
                        }
                        None => shown(summary)?,
                    });
                }
            }
            if held.is_empty() {
                let mut named: Vec<&Identifier> = evidence.identifiers.iter().flatten().collect();
                named.sort_unstable();
                named.dedup();
                for id in named
                    .into_iter()
                    .filter(|id| !evidence.refused.contains(id))
                {
                    held.extend(said_of(connection, id)?.map(HeldRelease::Rejected));
                }
            }
            let (library_revision, _) = list_catalog_revisions(connection)?;
            Ok(Held {
                evidence,
                step,
                reason,
                near_delta,
                found: held,
                library_revision,
            })
        })
    }
}
