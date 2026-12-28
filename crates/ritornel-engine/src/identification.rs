//! Identifies a release of the library: tries the steps of the policy in
//! order, asks the services what each needs, and has the domain's fit test
//! decide. The services' types end here: the domain does not know them. It
//! also checks the stored decisions, and says which releases are to be
//! identified. See docs/internals/identification.md.

use std::cell::Cell;
use std::cmp::{Ordering, Reverse};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

pub use ritornel_catalog::identification::{Evidence, EvidenceHashes, Releases};
pub use ritornel_catalog::identification_store::{
    DecisionOutcome, Identifiable, Mark, PendingEvidence, StoredDecision, Versions, matched,
};
use ritornel_catalog::identification_store::{PART_OF_SET, Rejected};
pub use ritornel_catalog::match_decisions::{Decided, Undone};
use ritornel_domain::identify::{
    self, CandidateTrack, DiscSearch, Discs, FileIdentifier, Outcome, SearchHit, SearchTerms, Step,
    Unmatched,
};
pub use ritornel_domain::identify::{
    Candidate, Fit, Identifier, Misfit, Policy, PolicyError, Summary,
};
use ritornel_domain::layout;
use ritornel_domain::needs::{DecisionFacts, LibraryFacts, ReleaseFacts};
use ritornel_source::{
    AlbumSource, Contributor, CreditSource, Description, DiscRelease, DiscSource, Error,
    ExternalId, FoundRelease, Priority, ReleaseCredits, Toc, Track, TrackKind,
};

use crate::Id;
use crate::album_credits::identifier;
use crate::credit_sources::{Document, documents, external};

/// The services to ask.
#[derive(Clone, Copy)]
pub struct Services<'a> {
    /// Those that know a release by its identifier.
    pub releases: &'a [&'a dyn CreditSource],
    /// The one that knows a release by its discs.
    pub discs: &'a dyn DiscSource,
    /// The one that finds a release by its names.
    pub albums: &'a dyn AlbumSource,
    /// Who waits for the answers, asked before each request, as that may be another by then.
    pub priority: &'a (dyn Fn() -> Priority + Sync),
}

impl fmt::Debug for Services<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reader_version())
    }
}

impl Services<'_> {
    /// The versions of how each reads its service's replies, as one text. That
    /// of the replies to a search is not among them, so that no album is looked
    /// up again for it: what is found by names has the policy's version alone.
    pub fn reader_version(&self) -> String {
        let releases = self.releases.iter().map(|of| {
            let version = of.credit_description().reader_version;
            format!("{} releases {version}", of.description().key)
        });
        let discs = self.discs.description().key;
        let discs = format!("{discs} discs {}", self.discs.reader_version());
        releases.chain([discs]).collect::<Vec<_>>().join(", ")
    }

    /// What a decision by `policy` is made with, when these are asked.
    pub fn versions(&self, policy: &Policy) -> Versions {
        Versions {
            policy: policy.recorded_version(),
            reader: self.reader_version(),
        }
    }
}

/// What came of identifying a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    /// The step that decided it, or the one that best explains why nothing
    /// fit. There is none when no step had anything to look up.
    pub step: Option<&'static str>,
    /// What the step decided.
    pub decision: Decision,
}

/// A service failed, and the step that asked it, as the policy names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// The step.
    pub step: &'static str,
    /// Why.
    pub error: Error,
}

/// What is to be done with a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// It is this album.
    Attach(Match),
    /// It seems to be this album, which is left to the listener: by the
    /// policy, or because the match is not [complete](Match::complete).
    Ask(Match),
    /// These releases fit it alike and cannot be told apart, and no step found
    /// one that fits better, so nothing is attached.
    Tie(Vec<Candidate>),
    /// No release fits. Keep the nearest rejection when there was a candidate.
    Nothing(Misfit, Option<Box<Rejected>>),
}

/// The album that a release of the library is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// What fits: a release that stands for the album, or the album alone.
    pub found: Candidate,
    /// How well it fits.
    pub fit: Fit,
    /// Whether every release that a service might have named was looked at, and
    /// by discs that are surely the files'. Otherwise another album may fit as
    /// well, which nobody would see.
    pub complete: bool,
    /// The check that needs confirmation, independently of page coverage.
    pub reason: Option<&'static str>,
}

impl Identified {
    /// The decision to store, or to show, about the release with this
    /// evidence.
    pub fn into_stored(
        self,
        evidence: &Evidence,
        versions: Versions,
    ) -> Result<StoredDecision, crate::Error> {
        let mut tied = Vec::new();
        let mut near = None;
        let (outcome, found, reason) = match self.decision {
            Decision::Attach(found) => (DecisionOutcome::Attached, Some(found), None),
            Decision::Ask(found) => {
                let reason = found
                    .reason
                    .or((!found.complete).then_some("incomplete_answer"));
                (DecisionOutcome::Suggested, Some(found), reason)
            }
            Decision::Tie(releases) => {
                tied = releases.into_iter().map(Into::into).collect();
                (DecisionOutcome::Tie, None, None)
            }
            Decision::Nothing(misfit, rejected) => {
                near = rejected.map(|of| *of);
                (DecisionOutcome::Nothing, None, Some(misfit.name()))
            }
        };
        Ok(StoredDecision {
            outcome,
            step: self.step.map(str::to_owned),
            reason: reason.map(str::to_owned),
            matched: found.map(|of| of.found),
            tied,
            near,
            evidence: evidence.hashes()?,
            versions,
        })
    }
}

/// What a check of the stored decisions found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checked {
    /// The matches that are suggestions from now on.
    pub demoted: BTreeMap<Id, Option<&'static str>>,
    /// The decisions that say nothing any more, or whose release is no more.
    pub withdrawn: Vec<Id>,
    /// The releases to identify, in the order they were read in: those without
    /// a decision, and those whose decision was made of other evidence, by
    /// another policy or by another reader.
    pub pending: Vec<(Id, Evidence)>,
    /// What there is to go by of each release that can be looked up.
    pub facts: LibraryFacts,
}

/// Checks each stored decision against what the library says now and the
/// policy in force, without asking any service. `reader` is the version of how
/// replies are read now, where a service can be asked at all.
///
/// Only a search can show that a release is the one that fits. So a match is
/// attached for no longer than the evidence and the policy are those of its
/// search, unless another search could find no other: that is one of files that
/// name it. After that it is a suggestion, if the policy might still find it.
/// A tie needs a fresh lookup to rule out other rivals once the evidence
/// changes. An attached match or a tie of a policy that this one
/// [stands in for](Policy::keeps_matches_of) counts as this one's. Such a match
/// is made again all the same where it lacks its media, and stays
/// attached until then.
pub fn check(
    mut read: Identifiable,
    policy: &Policy,
    reader: Option<&str>,
) -> Result<Checked, crate::Error> {
    let is_attached = |of: &StoredDecision| of.outcome == DecisionOutcome::Attached;
    read.decisions
        .retain(|release, _| !read.gone.contains(release));
    let mut checked = Checked {
        withdrawn: read.gone,
        facts: LibraryFacts {
            successors: read.successors,
            ..LibraryFacts::default()
        },
        ..Checked::default()
    };
    for (release, evidence) in read.releases {
        let mut answer = None;
        if let Some(decision) = read.decisions.remove(&release) {
            let now = evidence.hashes_for(&decision.versions.policy)?;
            let mut facts = facts_of(&decision);
            facts.is_of_evidence = decision.evidence == now;
            facts.is_partial = policy.keeps_matches_of(&decision.versions.policy)
                && lacks_media(&decision, &evidence);
            let stands = facts.is_of_evidence && facts.is_in_force(policy);
            // Whether only its other discs of audio speak against it.
            let mut whole = facts.clone();
            whole.missing_audio = false;
            let is_part = facts.missing_audio
                && facts.is_of_evidence
                && whole.is_in_force(policy)
                && evidence.has_exact_discs();
            let is_withdrawn = !stands
                && (decision.outcome == DecisionOutcome::Tie
                    || decision.evidence.identifying != now.identifying
                    || decision.matched.is_none()
                        && decision.evidence.describing != now.describing
                    || !might_find(policy, &decision, Some(&evidence)));
            if is_withdrawn {
                checked.withdrawn.push(release);
            } else if !stands && is_attached(&decision) {
                facts.is_named = is_named(policy, &decision, &evidence);
                if !facts.is_named {
                    let reason = is_part.then_some(PART_OF_SET);
                    checked.demoted.insert(release, reason);
                }
            } else if is_part && decision.lacks_reason_as_part() {
                checked.demoted.insert(release, Some(PART_OF_SET));
            }
            answer = Some(facts);
        }
        let EvidenceHashes {
            identifying,
            describing,
        } = evidence.hashes()?;
        let is_pending = answer
            .as_ref()
            .is_none_or(|of| !of.is_answer(policy, reader));
        checked.facts.releases.push(ReleaseFacts {
            id: release,
            evidence: [identifying, describing].concat(),
            decision: answer,
        });
        if is_pending {
            checked.pending.push((release, evidence));
        }
    }
    // Those of releases that miss a file, which there is nothing to look up by.
    for (release, decision) in read.decisions {
        let is_changed = !facts_of(&decision).is_in_force(policy);
        let is_tie = decision.outcome == DecisionOutcome::Tie;
        if is_changed && is_tie || !might_find(policy, &decision, None) {
            checked.withdrawn.push(release);
        } else if is_changed && is_attached(&decision) {
            checked.demoted.insert(release, None);
        }
    }
    Ok(checked)
}

/// What a decision says by itself of whether it stands.
fn facts_of(decision: &StoredDecision) -> DecisionFacts {
    let outcome = decision.outcome;
    DecisionFacts {
        policy: decision.versions.policy.clone(),
        reader: decision.versions.reader.clone(),
        is_settled: matches!(outcome, DecisionOutcome::Attached | DecisionOutcome::Tie),
        missing_audio: decision
            .matched
            .as_ref()
            .is_some_and(Candidate::missing_audio),
        is_of_evidence: false,
        is_named: false,
        is_partial: false,
    }
}

/// Whether a match was stored before the media of a release were, and may be of
/// several: its files are on more than one disc, or it is a part of a set. On one
/// disc there is nothing that the media would tell.
fn lacks_media(decision: &StoredDecision, files: &Evidence) -> bool {
    let has_discs = || {
        let on = files.album.files.iter().filter_map(|file| file.disc);
        files.discs.len() > 1 || on.max().is_some_and(|last| last > 1)
    };
    decision
        .matched
        .as_ref()
        .is_some_and(|of| of.media.is_empty() && (of.edition_track_count.is_some() || has_discs()))
}

/// Whether the policy might still find what was decided: the step that did is
/// on and takes the scheme of the release, and that release fits the files,
/// where there are any.
fn might_find(policy: &Policy, decision: &StoredDecision, files: Option<&Evidence>) -> bool {
    let Some(name) = &decision.step else {
        return true;
    };
    let Some(step) = policy.steps().find(|step| step.name() == name) else {
        return false;
    };
    decision.matched.as_ref().is_none_or(|matched| {
        let fits = |of: &Evidence| {
            of.album.files.len() >= step.min_files()
                && (identify::fit(&of.album, matched, step.limits()).is_ok()
                    || still_relaxed(step, matched, of))
        };
        matched.id().is_some_and(|id| step.may_find(&id.scheme)) && files.is_none_or(fits)
    })
}

/// The identifying hash already pins the IDs, their file positions and
/// refusals. Only an actual length waiver carries the rival check forward.
fn still_relaxed(step: Step<'_>, matched: &Candidate, files: &Evidence) -> bool {
    matches!(step, Step::DiscId(_))
        && matched.relaxed
        && files.has_exact_discs()
        && !files.discs.is_empty()
        && files.discs.len() == matched.media.len()
        && files
            .discs
            .iter()
            .flat_map(|disc| &disc.files)
            .copied()
            .eq(files
                .album
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| !f.hidden)
                .map(|(i, _)| i))
        && matched.relaxed_names(&files.album, step.limits())
}

/// Whether a match that still fits is what the files name, so that a search
/// would look up that release again and no other: their one release ID is what
/// it was found by, and the step still attaches what that names. It has to be
/// the first step, as one before it may find another album by the new names. So
/// may one after it, by the files' discs, unless the match fits exactly. It has
/// to do so too where another policy found it: before version 7 what a release
/// says of itself was stored among its album's notes, which the looser test
/// excuses. The files are known to have the identifiers that they had then.
fn is_named(policy: &Policy, decision: &StoredDecision, files: &Evidence) -> bool {
    if decision.step.as_deref() == Some("disc_id")
        && decision.versions.policy == policy.recorded_version()
        && let Some(matched) = &decision.matched
    {
        return policy
            .steps()
            .any(|step| step.outcome() == Outcome::Attach && still_relaxed(step, matched, files));
    }
    let found_by = policy.steps().next().filter(|step| {
        matches!(step, Step::FileIdentifier(_)) && decision.step.as_deref() == Some(step.name())
    });
    let named: BTreeSet<&Identifier> = files.identifiers.iter().flatten().collect();
    let may_be_loose = decision.versions.policy == policy.recorded_version() && !any_disc(files);
    let is_exact = |of| identify::fit(&files.album, of, policy.limits()).is_ok();
    found_by.is_some_and(|step| step.outcome() == Outcome::Attach)
        && named.len() == 1
        && (may_be_loose || decision.matched.as_ref().is_some_and(is_exact))
}

/// What the steps so far make of a release.
struct Standing {
    /// The step that decided it, and what.
    found: Identified,
    /// How well that fits, the greatest the best. There is none for nothing.
    fit: Option<Reverse<Fit>>,
}

impl Standing {
    /// What a step found.
    fn new(step: Step<'_>, found: Result<Match, Unmatched>) -> Self {
        let (fit, decision) = match found {
            Ok(found) => {
                let attaches =
                    found.reason.is_none() && found.complete && step.outcome() == Outcome::Attach;
                let as_decided = if attaches {
                    Decision::Attach
                } else {
                    Decision::Ask
                };
                (Some(found.fit), as_decided(found))
            }
            Err(Unmatched::Tie(fit, tied)) => (Some(fit), Decision::Tie(tied)),
            Err(Unmatched::Misfit(misfit)) => (None, Decision::Nothing(misfit, None)),
        };
        Self {
            found: Identified {
                step: Some(step.name()),
                decision,
            },
            fit: fit.map(Reverse),
        }
    }

    /// Whether there is an album or a tie, and no longer a question that a later
    /// step may have more to say to.
    fn is_settled(&self) -> bool {
        matches!(self.found.decision, Decision::Attach(_) | Decision::Tie(_))
    }

    /// This, or what a later step found where that fits better. Of two that fit
    /// alike, what is settled stays. A suggestion gives way to an attachment of its
    /// own album, to a tie that has that album, and to the same suggestion made for
    /// certain. With any other album it is one of a tie, as nothing tells which of
    /// them the files are.
    fn or_later(self, later: Self) -> Self {
        match later.fit.cmp(&self.fit) {
            Ordering::Greater => return later,
            Ordering::Less => return self,
            Ordering::Equal => {}
        }
        let tied = match (&self.found.decision, &later.found.decision) {
            (Decision::Nothing(had, _), Decision::Nothing(misfit, _)) => {
                // A name search can explain an empty lookup, but never replace
                // the reason a specific release was rejected.
                let better = if later.found.step == Some("search") {
                    matches!(had, Misfit::NoEvidence | Misfit::NoCandidate) && misfit > had
                } else {
                    misfit >= had
                };
                return if better { later } else { self };
            }
            (Decision::Ask(had), Decision::Attach(new) | Decision::Ask(new)) => {
                if is_one_album(&had.found, &new.found) {
                    let is_surer = later.is_settled() || new.complete && !had.complete;
                    return if is_surer { later } else { self };
                }
                vec![had.found.clone(), new.found.clone()]
            }
            (Decision::Ask(had), Decision::Tie(new)) => {
                if new.iter().any(|of| is_one_album(&had.found, of)) {
                    return later;
                }
                let all = std::iter::once(&had.found).chain(new).cloned();
                all.take(identify::MOST_TIED).collect()
            }
            _ => return self,
        };
        Self {
            found: Identified {
                step: later.found.step,
                decision: Decision::Tie(tied),
            },
            fit: self.fit,
        }
    }
}

/// Whether two matches are of one album, or of one release where a service does
/// not tell the album.
fn is_one_album(a: &Candidate, b: &Candidate) -> bool {
    match (&a.album, &b.album) {
        (Some(a), Some(b)) => a == b,
        _ => a.edition == b.edition,
    }
}

/// Tries the steps of `policy` in order, up to the first that attaches one album
/// that fits exactly, or finds a tie of such. A suggestion ends nothing, as a
/// later step may attach an album or find another that fits as well. Neither does
/// a match or a tie that fits less than exactly, which gives way to one that fits
/// better. Names alone are searched for only while nothing fits. A
/// step that has nothing to look up is passed over. A service that fails is an
/// error, and never an answer: a later step might otherwise find what an earlier
/// one would have ruled out. A search budget limits attachment but a
/// consistent search at that limit can still settle a miss.
///
/// What was said of any release goes into `said`, whatever comes of it: it says who
/// made it too.
pub async fn identify(
    evidence: &Evidence,
    policy: &Policy,
    services: Services<'_>,
    said: &mut Vec<Document>,
) -> Result<Identified, Failed> {
    let mut nearest = Standing {
        found: Identified {
            step: None,
            decision: Decision::Nothing(Misfit::NoEvidence, None),
        },
        fit: None,
    };
    // Whether a service named any release to test.
    let mut seen = false;
    let mut disc_albums = Vec::new();
    let mut pool = Pool::default();
    let search_enabled = policy
        .steps()
        .any(|step| matches!(step, Step::Search { .. }));
    // The last step whose reply could not settle a miss.
    let mut cut_short = None;
    for step in policy.steps() {
        let mut is_whole = true;
        let found = match step {
            Step::Toc {
                only_without_candidate: true,
                ..
            } if seen => continue,
            Step::Search { .. } if nearest.fit.is_some() => continue,
            Step::FileIdentifier(step) => {
                by_file_identifier(evidence, step, services, &mut seen, said, &mut pool).await
            }
            Step::DiscId(step) => {
                let result = by_disc_id(
                    evidence,
                    step,
                    services,
                    &mut disc_albums,
                    &mut pool,
                    search_enabled && nearest.fit.is_none(),
                )
                .await;
                seen |= !disc_albums.is_empty();
                result
            }
            Step::Toc { discs, .. } => {
                by_toc(evidence, discs, services, &mut is_whole, &mut pool).await
            }
            Step::Search { discs, max_albums } => {
                by_search(
                    evidence,
                    (discs, max_albums),
                    services,
                    &mut is_whole,
                    &disc_albums,
                    &mut pool,
                )
                .await
            }
        };
        let found = found.map_err(|error| {
            let step = step.name();
            Failed { step, error }
        })?;
        if !is_whole {
            cut_short = Some(step.name());
        }
        let Some(found) = found else { continue };
        nearest = nearest.or_later(Standing::new(step, found));
        if nearest.fit == Some(Reverse(Fit::Exact)) && nearest.is_settled() {
            break;
        }
    }
    match cut_short {
        // What fits may be in the rest, so this is no answer.
        Some(step) if nearest.fit.is_none() => Err(Failed {
            step,
            error: Error::source("the service did not list every release"),
        }),
        _ if nearest.fit.is_none() => Ok(pool
            .review(evidence, policy, &disc_albums)
            .unwrap_or(nearest.found)),
        _ => Ok(nearest.found),
    }
}

/// What a step found, or `None` when it had nothing to go by.
type Tried = Option<Result<Match, Unmatched>>;

/// The releases that a step goes by, without those that the listener refused.
pub(crate) struct Refusals<'a> {
    refused: &'a BTreeSet<Identifier>,
    /// Whether any was left out.
    met: Cell<bool>,
}

impl<'a> Refusals<'a> {
    pub(crate) fn of(evidence: &'a Evidence) -> Self {
        Self {
            refused: &evidence.refused,
            met: Cell::new(false),
        }
    }

    /// Whether this ID, of a release or of an album, was not refused.
    fn allow(&self, id: &Identifier) -> bool {
        let refused = self.refused.contains(id);
        self.met.set(self.met.get() || refused);
        !refused
    }

    /// Whether a release may be the album, by its ID and that of its album.
    pub(crate) fn allow_release(&self, release: &Candidate) -> bool {
        let mut ids = release.edition.iter().chain(&release.album);
        ids.all(|id| self.allow(id))
    }

    /// What the step found, given what it made of the others. That one was
    /// refused says more than why none of those fits, but not than a tie.
    fn answer(&self, found: Result<Match, Unmatched>) -> Tried {
        Some(found.map_err(|why| match why {
            Unmatched::Misfit(_) if self.met.get() => Misfit::Refused.into(),
            why => why,
        }))
    }
}

async fn by_file_identifier(
    evidence: &Evidence,
    step: FileIdentifier<'_>,
    services: Services<'_>,
    seen: &mut bool,
    said: &mut Vec<Document>,
    pool: &mut Pool,
) -> Result<Tried, Error> {
    let id_of = |of: &Identifier| ExternalId::new(&of.scheme, &of.value);
    let taker = |id: &ExternalId| services.releases.iter().find(|of| of.takes(id));
    let refusals = Refusals::of(evidence);
    // One that was refused is not asked about: its service may have joined it
    // to another release since, which is none that the files name.
    let (to_try, all) = identify::identifiers_to_try(&evidence.identifiers, step, |of| {
        taker(&id_of(of)).is_some() && refusals.allow(of)
    });
    if to_try.is_empty() {
        let refused = refusals.met.get().then_some(Err(Misfit::Refused.into()));
        return Ok(refused);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit.into())));
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for asked in &to_try {
        let id = id_of(asked);
        let Some(service) = taker(&id) else { continue };
        let release = service.release_credits(&id, (services.priority)()).await?;
        said.extend(documents(
            service.description().key,
            service.credit_description(),
            asked,
            release.as_ref(),
        ));
        let told = release.iter();
        let told = told.map(|of| candidate(of, service.page(&of.edition)));
        for told in told.filter(|told| refusals.allow_release(told)) {
            // A service may have made one release of two.
            if candidates
                .iter()
                .any(|had| had.id() == told.id() && !had.agrees(&told))
            {
                return Err(unusable(service.description()));
            }
            candidates.push(told);
        }
    }
    *seen |= !candidates.is_empty();
    let found = identify::identify(&evidence.album, &candidates, step);
    pool.add("file_identifier", candidates.iter().cloned());
    Ok(refusals.answer(found.map(|(fit, found)| Match {
        found: found.clone(),
        fit,
        complete: all,
        reason: None,
    })))
}

/// The failure of a service whose answers contradict each other.
fn unusable(service: &Description) -> Error {
    let name = service.name;
    Error::source(format!("{name} describes one release in two ways"))
}

/// Whether there is a disc to look up. A table of contents that no disc can
/// have is not one.
fn any_disc(evidence: &Evidence) -> bool {
    let mut tocs = evidence.discs.iter().flat_map(|disc| &disc.tocs);
    tocs.any(|toc| toc.disc_id().is_some())
}

/// Asks about one disc after another, for as long as a release that has them
/// all may fit, or some of its media may.
async fn by_disc_id(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
    disc_albums: &mut Vec<BTreeSet<Identifier>>,
    pool: &mut Pool,
    search_enabled: bool,
) -> Result<Tried, Error> {
    if !any_disc(evidence) {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit.into())));
    }
    // One-track IDs collide across albums, but they can confirm a
    // companion disc when another ID distinguishes the set.
    let mut tocs = evidence.discs.iter().flat_map(|disc| &disc.tocs);
    if !tocs.any(|toc| toc.starts.len() >= 2 && toc.disc_id().is_some()) {
        return Ok(None);
    }
    let contradicts = |_| unusable(services.discs.description());
    let mut refusals = Refusals::of(evidence);
    let mut search = disc_search(evidence, step);
    let mut found = Err(Misfit::NoCandidate.into());
    for disc in &evidence.discs {
        let mut releases = Vec::new();
        for id in disc.tocs.iter().filter_map(layout::Toc::disc_id) {
            let known = services.discs.disc_releases(&id, (services.priority)());
            let known = known.await?;
            let mut known: Vec<_> = known.iter().map(|of| on_disc(of, services.discs)).collect();
            known.retain(|(of, _)| refusals.allow_release(of));
            // It is of use when it does not contradict itself.
            let mut alone = DiscSearch::new(&evidence.album, step);
            alone
                .add(&disc.files, known.iter().cloned())
                .map_err(contradicts)?;
            releases.extend(known);
        }
        if !releases.is_empty() {
            disc_albums.push(
                releases
                    .iter()
                    .filter_map(|(of, _)| of.album.clone())
                    .collect(),
            );
        }
        search.add(&disc.files, releases).map_err(contradicts)?;
        found = search.found();
        // Name matching will need to know if any disc names a
        // different album, even when no single edition can still fit.
        if let Err(Unmatched::Misfit(misfit)) = found
            && misfit != Misfit::NoCandidate
            && !search.is_open()
            && !search_enabled
        {
            break;
        }
    }
    let mut safe = true;
    let mut complete = evidence.has_exact_discs();
    if matches!(found, Err(Unmatched::Misfit(_))) && complete && search_enabled {
        match search.relaxed() {
            Ok((fit, candidate)) => {
                safe = !search.has_rival(&candidate);
                if safe {
                    let others = listed_by_name(
                        evidence,
                        step,
                        services,
                        3,
                        candidate.album.as_ref(),
                        &mut refusals,
                    )
                    .await?;
                    complete = others.coverage == search::Coverage::Complete;
                    safe = !others.releases.iter().any(|of| {
                        identify::fit(&evidence.album, of, step.limits().strict()).is_ok()
                    });
                }
                found = Ok((fit, candidate));
            }
            Err(tie @ Unmatched::Tie(..)) => found = Err(tie),
            Err(_) => {}
        }
    }
    pool.discs(search);
    Ok(refusals.answer(found.map(|(fit, found)| Match {
        // What may be another disc is no part of a set, either.
        reason: if !evidence.has_exact_discs() {
            Some("missing_gaps")
        } else if found.missing_audio() {
            Some(PART_OF_SET)
        } else {
            (!safe).then_some("rival")
        },
        found,
        fit,
        complete,
    })))
}

fn disc_search<'a>(evidence: &'a Evidence, step: Discs<'a>) -> DiscSearch<'a> {
    let mut search = DiscSearch::new(&evidence.album, step);
    if evidence.discs.iter().any(|disc| disc.logged) {
        let codes = evidence.discs.iter().flat_map(|disc| &disc.barcodes);
        search.prefer_cd(codes.map(String::as_str));
    }
    search
}

fn disc_conflict(candidate: &Candidate, disc_albums: &[BTreeSet<Identifier>]) -> Option<Misfit> {
    disc_albums
        .iter()
        .any(|ids| candidate.album.as_ref().is_none_or(|id| !ids.contains(id)))
        .then_some(Misfit::DiscConflict)
}

fn format_conflict(evidence: &Evidence, candidate: &Candidate) -> Option<Misfit> {
    (!evidence.discs.is_empty() && candidate.download_only()).then_some(Misfit::DownloadOnly)
}

fn text_hold(evidence: &Evidence, candidate: &Candidate, step: Discs<'_>) -> Option<&'static str> {
    format_conflict(evidence, candidate)
        .or_else(|| {
            candidate.text_conflict(
                &evidence.album,
                &evidence.performers,
                &evidence.composers,
                step.limits(),
            )
        })
        .map(Misfit::name)
}

/// Each disc can turn up another album that fits just as well.
async fn by_toc(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
    is_whole: &mut bool,
    pool: &mut Pool,
) -> Result<Tried, Error> {
    if !any_disc(evidence) {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit.into())));
    }
    let refusals = Refusals::of(evidence);
    let mut releases: Vec<Candidate> = Vec::new();
    for disc in &evidence.discs {
        // Those of one disc have the same lengths, which are what is compared.
        // Only those of files without their gaps may differ, and then the first
        // is sent. One that no disc can have is not.
        let Some(toc) = disc.tocs.iter().find(|toc| toc.disc_id().is_some()) else {
            continue;
        };
        let toc = Toc {
            starts: toc.starts.clone(),
            lead_out: toc.lead_out,
        };
        let close = services.discs.close_releases(&toc, (services.priority)());
        let close = close.await?;
        *is_whole &= close.complete;
        let close = close.releases.iter();
        let close = close.map(|of| disc_candidate(of, services.discs.page(&of.edition)));
        releases.extend(close.filter(|of| refusals.allow_release(of)));
    }
    let search = search::compared(evidence, step, &releases)
        .map_err(|_| unusable(services.discs.description()))?;
    pool.add("toc", releases);
    let found = search.found_preferring(|of| text_hold(evidence, of, step).is_none());
    Ok(refusals.answer(found.map(|(fit, found)| {
        Match {
            reason: text_hold(evidence, &found, step)
                .or((!evidence.has_exact_discs()).then_some("missing_gaps")),
            found,
            fit,
            complete: *is_whole && evidence.has_exact_discs(),
        }
    })))
}

mod review;
use review::Pool;
mod search;
use search::{by_search, listed_by_name};

/// An edition as a search tells of it.
pub(crate) fn search_hit(found: &FoundRelease) -> SearchHit {
    SearchHit {
        edition: identifier(&found.edition),
        album: identifier(&found.album),
        title: found.title.clone(),
        album_title: found.album_title.clone(),
        artist: together(&found.artists),
        artists: all_names(&found.artists, &[]),
        year: found.year,
        kinds: found.kinds.clone(),
        track_count: found.track_count,
        media: found.media,
    }
}

/// Looks up a release that the listener named. It comes with why it does not
/// fit the files as `policy` compares them, if it does not, which is for the
/// listener to know: they have decided already. `None` is that the service has
/// no such release. The service may have joined the one that was named to
/// another, which the answer is then. It comes with what was said, to keep.
pub async fn named(
    id: &Identifier,
    evidence: &Evidence,
    policy: &Policy,
    service: &dyn CreditSource,
) -> Result<(Vec<Document>, Option<(Candidate, Option<Misfit>)>), Error> {
    let asked = ExternalId::new(&id.scheme, &id.value);
    let release = service
        .release_credits(&asked, Priority::Interactive)
        .await?;
    let key = service.description().key;
    let said = documents(key, service.credit_description(), id, release.as_ref());
    let named = release.map(|release| {
        let named = candidate(&release, service.page(&release.edition));
        let misfit = identify::fit(&evidence.album, &named, policy.limits_by_numbers()).err();
        (named, misfit)
    });
    Ok((said, named))
}

/// The release that a provider returned. The service may have merged the one
/// asked about into another, and it goes by the one it came with. `link` is the
/// page about it.
pub fn candidate(release: &ReleaseCredits, link: Option<String>) -> Candidate {
    let mut left = release.tracks.as_slice();
    let discs = release.disc_tracks.iter();
    let discs = discs.map(|tracks| Some(music(left.split_off(..*tracks)?, &[]).len()));
    let media: Option<Vec<usize>> = discs.collect();
    Candidate {
        edition: Some(identifier(&release.edition)),
        album: release.album.as_ref().map(identifier),
        title: release.title.clone(),
        artist: together(&release.artists),
        year: release.pressing.year,
        country: release.pressing.country.clone(),
        formats: release.pressing.formats.clone(),
        link,
        album_title: release.album_title.clone(),
        version_notes: release.version_notes.clone(),
        disambiguation: release.disambiguation.clone(),
        artists: all_names(&release.artists, &release.album_artists),
        tracks: music(&release.tracks, &[]),
        media: media.unwrap_or_default(),
        edition_track_count: None,
        composers: Vec::new(),
        barcode: release.details.barcode.clone(),
        non_audio: Vec::new(),
        relaxed: false,
    }
}

/// A release named by a disc's ID, with the places of its media that are the
/// disc.
fn on_disc(on: &DiscRelease, from: &dyn DiscSource) -> (Candidate, Option<Vec<usize>>) {
    let is_disc = (0..).zip(&on.media).filter(|(_, medium)| medium.is_disc);
    let places = is_disc.map(|(place, _)| place).collect();
    (disc_candidate(on, from.page(&on.edition)), Some(places))
}

/// A release that came with its media. `link` is the page about it.
pub(crate) fn disc_candidate(on: &DiscRelease, link: Option<String>) -> Candidate {
    let media: Vec<_> = on
        .media
        .iter()
        .map(|of| music(&of.tracks, &of.track_artists))
        .collect();
    let non_audio = on
        .media
        .iter()
        .enumerate()
        .filter_map(|(i, of)| {
            let format = of.format.as_deref()?;
            matches!(
                format,
                "DVD" | "DVD-Video" | "Blu-ray" | "Blu-ray-R" | "VCD" | "VHS" | "Video CD"
            )
            .then_some(i)
        })
        .collect();
    Candidate {
        edition: Some(identifier(&on.edition)),
        album: Some(identifier(&on.album)),
        title: on.title.clone(),
        artist: together(&on.artists),
        year: on.pressing.year,
        country: on.pressing.country.clone(),
        formats: on.pressing.formats.clone(),
        link,
        album_title: on.album_title.clone(),
        version_notes: on.version_notes.clone(),
        disambiguation: on.disambiguation.clone(),
        artists: all_names(&on.artists, &on.album_artists),
        media: media.iter().map(Vec::len).collect(),
        tracks: media.into_iter().flatten().collect(),
        edition_track_count: None,
        non_audio,
        composers: on
            .composer_count
            .and_then(|n| on.artists.get(..n))
            .map_or_else(Vec::new, |credits| all_names(credits, &[])),
        barcode: on.barcode.clone(),
        relaxed: false,
    }
}

/// The tracks that files of the music may hold.
fn music(tracks: &[Track], artists: &[Vec<Contributor>]) -> Vec<CandidateTrack> {
    let tracks = tracks.iter().enumerate().filter_map(|(i, track)| {
        let hidden = match track.kind {
            TrackKind::Ordinary => false,
            TrackKind::Pregap => true,
            // Files of the music hold neither.
            TrackKind::Data | TrackKind::Heading => return None,
        };
        let length_ms = track.length.and_then(|of| of.as_millis().try_into().ok());
        Some(CandidateTrack {
            artists: artists
                .get(i)
                .map_or_else(Vec::new, |credit| all_names(credit, &[])),
            hidden,
            title: track.title.clone(),
            length_ms,
        })
    });
    tracks.collect()
}

/// The names of a release's artists, and of its album's: as they are credited,
/// and then their own where those are others.
fn all_names(artists: &[Contributor], album_artists: &[Contributor]) -> Vec<String> {
    let mut all = names(artists);
    all.extend(names(album_artists));
    for credited in [artists, album_artists] {
        for own in names(&by_own_name(credited)) {
            if !all.contains(&own) {
                all.push(own);
            }
        }
    }
    all
}

/// The artists, each credited by their own name. What a source calls nobody in
/// particular is no name of an artist, so such a one stays as credited.
fn by_own_name(artists: &[Contributor]) -> Vec<Contributor> {
    let mut artists = artists.to_vec();
    for artist in &mut artists {
        if let Some(own) = artist.own_name.take()
            && !artist.placeholder
        {
            artist.name = own;
        }
    }
    artists
}

/// Each artist's name, and that of them all, as one tag would have them.
fn names(artists: &[Contributor]) -> Vec<String> {
    let mut names: Vec<String> = artists.iter().map(|artist| artist.name.clone()).collect();
    if names.len() > 1 {
        names.push(together(artists));
    }
    names
}

/// The artists, as one tag would have them.
pub(crate) fn together(artists: &[Contributor]) -> String {
    let names: Vec<&str> = artists.iter().map(|artist| artist.name.as_str()).collect();
    names.join(" & ")
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_source::{ExternalId, Pressing, Track};

    use super::*;

    fn artist(name: &str) -> Contributor {
        Contributor {
            name: name.to_owned(),
            own_name: None,
            ids: Vec::new(),
            placeholder: false,
        }
    }

    fn track(title: &str, kind: TrackKind, length: Option<Duration>) -> Track {
        Track {
            title: title.to_owned(),
            length,
            kind,
            recording: None,
        }
    }

    fn release() -> ReleaseCredits {
        let length = Some(Duration::from_millis(181_250));
        ReleaseCredits {
            edition: ExternalId::new("tin:release", "2"),
            album: None,
            title: "Tin Weather".to_owned(),
            album_title: Some("Tin Weather Nights".to_owned()),
            version_notes: vec!["Live".to_owned()],
            disambiguation: Some("demo tape".to_owned()),
            artists: vec![artist("Moss Arcade"), artist("Fern Depot")],
            album_artists: vec![artist("The Moss Arcade")],
            pressing: Pressing::default(),
            tracks: vec![
                track("Side One", TrackKind::Heading, None),
                track("Static", TrackKind::Pregap, length),
                track("Low Sun", TrackKind::Ordinary, length),
                track("Film", TrackKind::Data, length),
                track("Relay", TrackKind::Ordinary, None),
            ],
            disc_tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details: ritornel_source::Details::default(),
        }
    }

    #[test]
    fn unnamed_candidate_cannot_hide_a_suggestion_or_be_saved_as_nearest() {
        let mut of = candidate(&release(), None);
        of.tracks.retain(|t| !t.hidden);
        of.tracks[1].length_ms = Some(140_000);
        of.version_notes.clear();
        of.disambiguation = None;
        let mut evidence = Evidence::default();
        evidence.album.names.push(of.title.clone());
        evidence.album.artists.push(of.artist.clone());
        evidence.album.files = of
            .tracks
            .iter()
            .map(|track| identify::File {
                title: track.title.clone(),
                length_ms: track.length_ms,
                ..Default::default()
            })
            .collect();
        let policy = Policy::shipped().unwrap();
        let mut unnamed = of.clone();
        unnamed.edition = None;
        unnamed.album = None;
        let mut pool = Pool::default();
        pool.add("search", [unnamed.clone(), of]);
        let result = pool.review(&evidence, &policy, &[]).unwrap();
        assert!(matches!(result.decision, Decision::Ask(_)));
        let mut pool = Pool::default();
        unnamed.tracks.clear();
        pool.add("search", [unnamed]);
        assert_eq!(pool.review(&evidence, &policy, &[]), None);
    }

    #[test]
    fn only_music_is_compared() {
        let candidate = candidate(&release(), None);
        let tracks: Vec<_> = candidate
            .tracks
            .iter()
            .map(|of| (of.hidden, of.title.as_str(), of.length_ms))
            .collect();
        assert_eq!(
            tracks,
            [
                (true, "Static", Some(181_250)),
                (false, "Low Sun", Some(181_250)),
                (false, "Relay", None),
            ]
        );
    }

    #[test]
    fn titles_and_notes_are_kept() {
        let candidate = candidate(&release(), None);
        assert_eq!(candidate.title, "Tin Weather");
        assert_eq!(candidate.album_title.as_deref(), Some("Tin Weather Nights"));
        assert_eq!(candidate.version_notes, ["Live"]);
        assert_eq!(candidate.disambiguation.as_deref(), Some("demo tape"));
    }

    /// What a person tells two pressings apart by.
    #[test]
    fn what_tells_pressings_apart_is_kept() {
        let mut release = release();
        release.pressing = Pressing::new(["CD".to_owned()], Some("JP".to_owned()), Some(1987));
        let candidate = candidate(&release, Some("https://tin.example/2".to_owned()));
        assert_eq!(candidate.artist, "Moss Arcade & Fern Depot");
        assert_eq!(
            (candidate.year, candidate.country.as_deref()),
            (Some(1987), Some("JP"))
        );
        assert_eq!(candidate.formats, ["CD"]);
        assert_eq!(candidate.link.as_deref(), Some("https://tin.example/2"));
    }

    #[test]
    fn artists_go_by_each_name_and_all() {
        let candidate = candidate(&release(), None);
        assert_eq!(
            candidate.artists,
            [
                "Moss Arcade",
                "Fern Depot",
                "Moss Arcade & Fern Depot",
                "The Moss Arcade"
            ]
        );
    }

    /// Files may have the name an artist goes by, or the one printed there.
    #[test]
    fn own_names_follow_the_credited_ones() {
        let credited = |name: &str, own: &str| Contributor {
            own_name: Some(own.to_owned()),
            ..artist(name)
        };
        let mut release = release();
        release.artists[0] = credited("Moss Arcade", "Moss Arcade Ensemble");
        release.album_artists = vec![credited("M. Arcade", "Moss Arcade Ensemble")];
        assert_eq!(
            candidate(&release, None).artists,
            [
                "Moss Arcade",
                "Fern Depot",
                "Moss Arcade & Fern Depot",
                "M. Arcade",
                "Moss Arcade Ensemble",
                "Moss Arcade Ensemble & Fern Depot",
            ]
        );
    }

    #[test]
    fn release_goes_by_the_id_it_came_with() {
        let candidate = candidate(&release(), None);
        let id = candidate.id().unwrap();
        assert_eq!((&*id.scheme, &*id.value), ("tin:release", "2"));
    }
}
