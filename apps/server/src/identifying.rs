//! Finds out which album at an online service each release of the library is, and
//! stores what is decided. See "How a hub identifies its albums" in
//! docs/internals/identification.md.
//!
//! It is a stage of `reconciler.rs`. Whenever the library changes, the stored
//! decisions are checked, which asks no service. Decisions are stored several at a
//! time. One that somebody opens the album of is stored first.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::{AlbumCandidates, MatchComparisons};
use ritornel_engine::credit_sources::{Document, store};
use ritornel_engine::identification::{
    Candidate, Checked, Evidence, EvidenceHashes, Failed, Identifier, Mark, Misfit,
    PendingEvidence, Policy, Services, StoredDecision, Versions, check, identify, named,
};
use ritornel_engine::match_candidates::{self, About};
use ritornel_engine::needs::{self, LibraryFacts, Need, ProviderFacts, SubjectId};
use ritornel_engine::{Error, Id, LibraryStore};
use ritornel_source::{AlbumSource, CreditSource, DiscSource, ExternalId, Priority, SubjectSource};
use tokio::time::Instant;

use crate::dispatch::{Core, lock, stopped};
use crate::reconciler::{Plan, RETRY_AFTER, Stage, Task, on_library};
#[cfg(feature = "musicbrainz")]
use crate::shared_reads::SharedReads;

/// How long decisions are collected before they are stored together, and how many at
/// most. A crash loses no more than these, and they are looked up again.
const STORE_EVERY: Duration = Duration::from_secs(30);
const STORE_AT: usize = 200;

/// The services that are asked, and the policy that decides by what they say.
/// They share their clients with every other caller, and so the services'
/// limits.
#[derive(Debug, Clone)]
pub(crate) struct Online {
    pub(crate) releases: Arc<dyn CreditSource>,
    discs: Arc<dyn DiscSource>,
    albums: Arc<dyn AlbumSource>,
    pub(crate) subjects: Arc<dyn SubjectSource>,
    pub(crate) policy: Arc<Policy>,
    /// What each decision is made with.
    versions: Versions,
}

impl Online {
    #[cfg(feature = "musicbrainz")]
    pub(crate) fn new<T>(source: Arc<T>, policy: Arc<Policy>) -> Self
    where
        T: CreditSource + DiscSource + AlbumSource + SubjectSource + 'static,
    {
        let services = Services {
            releases: &[&*source],
            discs: &*source,
            albums: &*source,
            priority: &|| Priority::Background,
        };
        let versions = services.versions(&policy);
        Self {
            releases: Arc::new(SharedReads::of(source.clone())),
            discs: source.clone(),
            albums: source.clone(),
            subjects: source,
            policy,
            versions,
        }
    }

    /// Decides about one release. `ritornel-server identify` does it by this
    /// too, so what it prints is what a hub stores. What was said of releases
    /// goes into `said`, to keep. `priority` is asked before each request.
    pub(crate) async fn identify(
        &self,
        evidence: &Evidence,
        said: &mut Vec<Document>,
        priority: &(dyn Fn() -> Priority + Sync),
    ) -> Result<Result<StoredDecision, Failed>, Error> {
        let services = Services {
            releases: &[&*self.releases],
            discs: &*self.discs,
            albums: &*self.albums,
            priority,
        };
        match identify(evidence, &self.policy, services, said).await {
            Ok(found) => found.into_stored(evidence, self.versions.clone()).map(Ok),
            Err(failed) => Ok(Err(failed)),
        }
    }

    /// The key of who is asked.
    pub(crate) fn key(&self) -> &'static str {
        self.releases.description().key
    }

    /// What each decision is made with.
    pub(crate) fn versions(&self) -> &Versions {
        &self.versions
    }

    /// Whether a listener can choose the release that this names.
    pub(crate) fn takes(&self, release: &ExternalId) -> bool {
        self.releases.takes(release)
    }

    /// Looks up the release that a listener names for files with this
    /// evidence, or finds that there is none. It comes with what was said, to
    /// keep.
    pub(crate) async fn named(
        &self,
        release: &Identifier,
        evidence: &Evidence,
    ) -> Result<(Vec<Document>, Option<(Candidate, Option<Misfit>)>), ritornel_source::Error> {
        named(release, evidence, &self.policy, &*self.releases).await
    }

    /// Whether a listener can ask for the editions of the album that this names.
    pub(crate) fn takes_album(&self, album: &ExternalId) -> bool {
        self.albums.takes_album(album)
    }

    /// Searches for the album of files with this evidence, by these names where
    /// a listener gives any. `None` is that there is no name to search for.
    pub(crate) async fn search(
        &self,
        evidence: &Evidence,
        names: (Option<String>, Option<String>),
    ) -> Result<Option<AlbumCandidates>, ritornel_source::Error> {
        match_candidates::search(evidence, &self.policy, &*self.albums, names).await
    }

    /// Compares files with the editions of an album after the first `offset`, or
    /// finds that there is no such album.
    pub(crate) async fn editions(
        &self,
        files: &About,
        album: &Identifier,
        offset: u32,
    ) -> Result<Option<MatchComparisons>, ritornel_source::Error> {
        let page = (album, offset);
        match_candidates::editions(files, &self.policy, &*self.albums, page).await
    }
}

/// What this stage shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Identifying {
    /// What the last check found, and how far the library had come then. There is
    /// none before the first.
    checked: Mutex<Option<Arc<LastCheck>>>,
    decided: Mutex<Decided>,
    /// Until when no album is looked up, whatever wakes the stage, as what is found cannot be
    /// kept.
    held_until: Mutex<Option<Instant>>,
}

#[derive(Debug)]
struct LastCheck {
    mark: Mark,
    /// How replies were read then, or none while nobody was asked. What stands depends on
    /// it.
    reader: Option<String>,
    /// What each release was to be identified by, in the order to do it.
    evidence: Vec<(Id, Evidence)>,
    pending: Arc<PendingEvidence>,
    facts: LibraryFacts,
}

/// The decisions that are yet to be stored.
#[derive(Debug, Default)]
struct Decided {
    batch: Arc<BTreeMap<Id, StoredDecision>>,
    /// When the first of them was made.
    since: Option<Instant>,
    /// Until when they are not tried again, after they could not be stored.
    retry_at: Option<Instant>,
    /// The releases whose decision was stored since the last check.
    stored: BTreeSet<Id>,
}

impl Decided {
    fn has(&self, release: Id) -> bool {
        self.batch.contains_key(&release) || self.stored.contains(&release)
    }
}

impl Identifying {
    /// What was to be identified when the library was last checked, if it was in
    /// this run. Some of it may be decided since, or be no more. Once the library has
    /// come further than the mark, it may lack what is new.
    pub(crate) fn pending(&self) -> Option<(Mark, Arc<PendingEvidence>)> {
        let checked = lock(&self.checked);
        checked
            .as_ref()
            .map(|of| (of.mark, Arc::clone(&of.pending)))
    }

    /// Until when no album is looked up at all, if none is now.
    pub(crate) fn held_until(&self) -> Option<Instant> {
        lock(&self.held_until).filter(|at| *at > Instant::now())
    }

    /// Has no album looked up for an hour, unless none is already. Says until when, and
    /// whether that is new.
    pub(crate) fn hold(&self) -> (Instant, bool) {
        let held = self.held_until();
        let at = held.unwrap_or_else(|| Instant::now() + RETRY_AFTER);
        *lock(&self.held_until) = Some(at);
        (at, held.is_none())
    }

    /// When what is decided so far is to be stored: at once if nothing more is on its way.
    pub(crate) fn stores_at(&self, is_idle: bool) -> Option<Instant> {
        let decided = lock(&self.decided);
        let since = decided.since.filter(|_| !decided.batch.is_empty())?;
        let at = if is_idle { since } else { since + STORE_EVERY };
        Some(decided.retry_at.map_or(at, |retry_at| retry_at.max(at)))
    }

    /// Whether this is still to be found out of a release: nothing was decided since of
    /// the same evidence. Then `decided` is given what was, before the library can be
    /// checked again.
    fn if_open<T>(
        &self,
        release: Id,
        evidence: EvidenceHashes,
        decide: impl FnOnce(&mut Decided) -> T,
    ) -> Option<T> {
        let checked = lock(&self.checked);
        let pending = checked.as_ref()?.pending.get(&release);
        let mut decided = lock(&self.decided);
        let is_open = pending == Some(&evidence) && !decided.has(release);
        is_open.then(|| decide(&mut decided))
    }

    /// Notes that these were stored, when the last check was at this mark.
    fn are_stored(&self, at: Mark, stored: &BTreeMap<Id, StoredDecision>) {
        let checked = lock(&self.checked);
        let mut decided = lock(&self.decided);
        // A later check has read them itself.
        if checked.as_ref().is_some_and(|of| of.mark == at) {
            decided.stored.extend(stored.keys());
        }
        // One of them may be another by now.
        Arc::make_mut(&mut decided.batch).retain(|release, of| stored.get(release) != Some(of));
        decided.since = decided.since.filter(|_| !decided.batch.is_empty());
    }
}

/// Stores what was decided about an album that is read, so that nobody reads that it waits
/// to be looked up. Says whether anything was decided of late, so that what was read before
/// may be otherwise. It has nothing asked, and nothing asked sooner.
pub(crate) fn settle(core: &Core, library: &LibraryStore, release: Id) -> Result<bool, Error> {
    let identifying = core.identifying();
    let decision = {
        let decided = lock(&identifying.decided);
        if !decided.has(release) {
            return Ok(false);
        }
        decided.batch.get(&release).cloned()
    };
    // The others wait for the next check where the library has changed, as while a scan runs.
    if let Some(decision) = decision
        && !store_batch(core, library)?
        && let Some((mark, _)) = identifying.pending()
        && library.store_decision(release, decision.clone())?
    {
        identifying.are_stored(mark, &[(release, decision)].into());
    }
    Ok(true)
}

/// Stores the decisions made so far, all together. Says whether none is left of them: not
/// when the library has changed since it was checked. Then the next check says which of them
/// stand.
fn store_batch(core: &Core, library: &LibraryStore) -> Result<bool, Error> {
    let identifying = core.identifying();
    let Some((mark, _)) = identifying.pending() else {
        return Ok(true);
    };
    let batch = Arc::clone(&lock(&identifying.decided).batch);
    if batch.is_empty() {
        return Ok(true);
    }
    let is_stored = library.store_decisions(mark, Arc::clone(&batch))?;
    if is_stored {
        identifying.are_stored(mark, &batch);
    }
    Ok(is_stored)
}

/// Stores what there is. Where that cannot be done now it is not tried again at once.
pub(crate) async fn store_decided(core: &Arc<Core>) -> Result<(), Error> {
    let stored = on_library(core, store_batch).await;
    let is_stored = matches!(stored, Ok(Some(true)));
    let retry_at = (!is_stored).then(|| Instant::now() + STORE_EVERY);
    lock(&core.identifying().decided).retry_at = retry_at;
    stored.map(drop)
}

/// A release to identify.
#[derive(Debug)]
pub(crate) struct Release {
    id: Id,
    need: Need,
    evidence: Evidence,
}

/// Checks the stored decisions if the library has changed, and says which releases can be
/// identified now.
pub(crate) fn plan(core: &Core, policy: &Policy) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let providers = core.providers();
    let online = providers.online.as_ref();
    let checked = core.with_library(|_, library| {
        // Without either there is nothing that the files could change.
        if online.is_none() && !library.any_decision()? {
            return Ok(None);
        }
        let Some(checked) = check_library(core, library, policy)? else {
            return Ok(None);
        };
        // The order is of no matter where nothing is left, or nobody has a cover for them.
        let finds_covers = providers
            .artwork
            .as_ref()
            .is_some_and(|of| of.finds_covers());
        let artless = if finds_covers && !checked.evidence.is_empty() {
            library.artless()?
        } else {
            BTreeSet::new()
        };
        Ok::<_, Error>(Some((checked, artless)))
    });
    let Some(((checked, artless), online)) = checked.transpose()?.flatten().zip(online) else {
        return Ok(plan);
    };
    let mut needs = needs_of(core, online, &checked);
    let view = core.reconciler().focuses.view();
    let now = Instant::now();
    let opens = lock(&core.reconciler().availability).opens(now, online.key());
    let attempts = &core.reconciler().attempts;
    let mut ready = Vec::new();
    for (id, evidence) in &checked.evidence {
        let Some(need) = needs.remove(id) else {
            continue;
        };
        match (opens, attempts.until(&need)) {
            (None, _) => {}
            (Some(at), until) if at > now || until.is_some() => {
                plan.waits_until(until.map_or(at, |until| until.max(at)));
            }
            (Some(_), _) => {
                let evidence = evidence.clone();
                // Of those that failed, the one that waits longest is next, with a cover or not.
                let place = (
                    !view.releases.contains(id),
                    attempts.failed_at(&need),
                    !artless.contains(id),
                );
                ready.push((
                    place,
                    Release {
                        id: *id,
                        need,
                        evidence,
                    },
                ));
            }
        }
    }
    // Stable, so the most played come first of those that are alike.
    ready.sort_by_key(|(place, _)| *place);
    for (_, release) in ready {
        plan.push(online.key(), Task::Identify(Box::new(release)));
    }
    Ok(plan)
}

/// What is still to be found out of each release, by what the last check found and what was
/// decided since.
fn needs_of(core: &Core, online: &Online, checked: &LastCheck) -> BTreeMap<Id, Need> {
    let providers = [ProviderFacts {
        key: online.key().to_owned(),
        identifies: Some(online.versions.reader.clone()),
        ..ProviderFacts::default()
    }];
    let policy = needs::Policy {
        identification: Some(&online.policy),
        artwork: &[],
        now_ms: core.clock_ms(),
    };
    let needs = needs::needs(&checked.facts, &policy, &providers).into_iter();
    let needs = needs.filter_map(|need| match need.subject {
        SubjectId::Release(id) => Some((id, need)),
        _ => None,
    });
    let mut needs: BTreeMap<Id, Need> = needs.collect();
    let decided = lock(&core.identifying().decided);
    needs.retain(|id, _| !decided.has(*id));
    needs
}

/// What is still to be found out of each release. `None` when that is not known: there was no
/// look yet at which are left, or the library has changed since. It checks nothing.
pub(crate) fn left(
    core: &Core,
    library: &LibraryStore,
) -> Result<Option<BTreeMap<Id, Need>>, Error> {
    let providers = core.providers();
    let Some(online) = &providers.online else {
        return Ok(Some(BTreeMap::new()));
    };
    let checked = lock(&core.identifying().checked).clone();
    let checked = checked.filter(|of| of.is_by(Some(online)));
    let mark = library.identification_mark()?;
    let checked = checked.filter(|of| Some(of.mark) == mark);
    Ok(checked.map(|checked| needs_of(core, online, &checked)))
}

impl LastCheck {
    /// Whether it was made for whoever is asked now.
    fn is_by(&self, online: Option<&Online>) -> bool {
        self.reader.as_deref() == online.map(|online| online.versions.reader.as_str())
    }
}

/// Checks the stored decisions against the library and the policy in force, and withdraws
/// or demotes those that do not stand. There is nothing while a scan runs or the catalog
/// has yet to show the last change: the end of either wakes the stage. What the last check
/// found is given again while the library is as it was.
fn check_library(
    core: &Core,
    library: &LibraryStore,
    policy: &Policy,
) -> Result<Option<Arc<LastCheck>>, Error> {
    let providers = core.providers();
    let online = providers.online.as_ref();
    let reader = online.map(|online| online.versions.reader.as_str());
    let identifying = core.identifying();
    loop {
        if core.is_scanning() {
            return Ok(None);
        }
        let before = lock(&identifying.checked).clone();
        if let Some(before) = before
            && before.is_by(online)
            && library.identification_mark()? == Some(before.mark)
        {
            return Ok(Some(before));
        }
        let Some(read) = library.identifiable()? else {
            return Ok(None);
        };
        let mark = read.mark;
        let Checked {
            demoted,
            withdrawn,
            pending,
            facts,
        } = check(read, policy, reader)?;
        // Otherwise the library has changed since it was read.
        if !(demoted.is_empty() && withdrawn.is_empty()
            || library.settle_decisions(mark, demoted, withdrawn)?)
        {
            continue;
        }
        let hashes = pending.iter();
        let hashes = hashes.map(|(id, evidence)| Ok((*id, evidence.hashes()?)));
        let hashes: PendingEvidence = hashes.collect::<Result<_, Error>>()?;
        let checked = Arc::new(LastCheck {
            mark,
            reader: reader.map(str::to_owned),
            evidence: pending,
            pending: Arc::new(hashes),
            facts,
        });
        {
            let mut last = lock(&identifying.checked);
            let mut decided = lock(&identifying.decided);
            decided.stored.clear();
            decided.retry_at = None;
            // What was decided of other files is of no use.
            Arc::make_mut(&mut decided.batch)
                .retain(|release, of| checked.pending.get(release) == Some(&of.evidence));
            last.replace(Arc::clone(&checked));
        }
        if online.is_some() {
            core.provider_hints().changed();
            // No name is sent for a cover before its album was looked at here,
            // also where there turns out to be nothing to identify it by.
            core.reconciler().wake(Stage::Artwork);
        }
        return Ok(Some(checked));
    }
}

/// Looks one release up. Says whether another may be next than was planned.
pub(crate) async fn carry(core: &Arc<Core>, release: Release) -> Result<bool, Error> {
    let Release { id, need, evidence } = release;
    let hashes = evidence.hashes()?;
    let identifying = core.identifying();
    let providers = core.providers();
    let Some(online) = &providers.online else {
        return Ok(false);
    };
    let is_in_view = || core.reconciler().focuses.view().releases.contains(&id);
    let priority = || {
        if is_in_view() {
            Priority::InView
        } else {
            Priority::Background
        }
    };
    if identifying.if_open(id, hashes, |_| ()).is_none() {
        return Ok(false);
    }
    let mut stop = core.shutdown_signal();
    let mut said = Vec::new();
    let found = tokio::select! {
        // Looked at first, each time this goes on, so that nothing is sent once it is to
        // stop.
        biased;
        () = stopped(&mut stop) => None,
        found = online.identify(&evidence, &mut said, &priority) => Some(found?),
    };
    // Whatever comes of it, it says who made the album too.
    let is_said = !said.is_empty();
    on_library(core, |_, library| store(library, said)).await?;
    if is_said {
        core.reconciler().wake(Stage::Credits);
    }
    let attempts = &core.reconciler().attempts;
    match found {
        None => Ok(false),
        Some(Ok(decision)) => {
            attempts.answered(core, &need).await;
            core.provider_hints().changed();
            let is_due = identifying.if_open(id, hashes, |decided| {
                Arc::make_mut(&mut decided.batch).insert(id, decision);
                decided.since.get_or_insert_with(Instant::now);
                decided.retry_at = None;
                is_in_view() || decided.batch.len() >= STORE_AT
            });
            // The files may be others by now, or a listener may have said what they are.
            let Some(is_due) = is_due else {
                return Ok(true);
            };
            if is_due {
                store_decided(core).await?;
            }
            Ok(false)
        }
        Some(Err(Failed { step, error })) => {
            if !error.is_held() {
                attempts
                    .failed(core, &need, format!("{error} ({step})"))
                    .await;
                core.provider_hints().changed();
            } else if let Some(wait) = error.retry_after() {
                attempts.put_off(&need, Instant::now() + wait);
            }
            Ok(true)
        }
    }
}

#[cfg(all(test, feature = "musicbrainz"))]
pub(crate) mod tests;
