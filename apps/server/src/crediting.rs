//! Fetches who made each album that is matched to one at an online service, and
//! stores what the services say. See "How credits are fetched" in
//! docs/internals/album-credits.md.
//!
//! It is a stage of `reconciler.rs`. Each reply is stored as it comes, so a server that
//! stops loses no more than the request that was under way.
//!
//! `albums.credits` reads what is stored (`dispatch/album_credits.rs`), and has
//! the album that somebody looks at fetched first.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ritornel_contract::{CreditState, CreditStateCount, CreditsProgress};
use ritornel_engine::album_credits::identifier;
use ritornel_engine::credit_sources::{
    Asked, Choice, Credited, Document, Linked, MOST_EDITIONS, Matched, RELEASE, Said, Stored,
    Subject, credits_in, documents, external, most_alike, store, version_of,
};
use ritornel_engine::identification::{Identifier, Policy};
use ritornel_engine::needs::{
    self, ChoiceFacts, CreditFacts, DocumentFacts, LibraryFacts, MatchFacts, Need, Operation,
    ProviderFacts, SubjectId,
};
use ritornel_engine::{Error, LibraryStore};
use ritornel_source::{
    CreditSource, Edition, Error as SourceError, Evidence, ExternalId, Priority, ReleaseCredits,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::dispatch::{Core, lock, stopped};
use crate::providers::CREDIT_SOURCES;
use crate::reconciler::{Attempts, Availability, Plan, Stage, Task, on_library};
use progress::{AlbumProgress, Reach, Side, Word};

mod progress;

/// Who is asked who made an album.
#[derive(Debug, Clone)]
pub(crate) struct CreditServices {
    /// Each source that may be asked, in that order. One that gives evidence of
    /// recordings is asked about the release that an album is matched to. One
    /// that gives editions is asked about those that are found by what that
    /// release links to.
    pub(crate) sources: Vec<Arc<dyn CreditSource>>,
    /// The keys of those that the settings say are not to be asked. What one of
    /// them said before still counts.
    off: BTreeSet<Key>,
    /// How a linked edition is told to be the same album.
    policy: Arc<Policy>,
}

/// How this run reaches Discogs.
#[derive(Debug, Clone, Default)]
pub struct DiscogsRun {
    /// The listener's own token. Without one Discogs is not asked.
    #[cfg(feature = "discogs")]
    pub token: Option<ritornel_discogs::Token>,
    /// Whether they gave one that cannot be used.
    #[cfg(feature = "discogs")]
    pub token_is_unusable: bool,
    /// For tests: a loopback address to send everything to, with no pause
    /// between requests.
    #[cfg(any(test, feature = "test-hooks"))]
    pub base_url: Option<String>,
}

/// How long it is at least between two times that clients are told of credits
/// that changed, for albums that nobody looks at.
const TELL_EVERY: Duration = Duration::from_secs(30);

/// The key of a source.
type Key = &'static str;

fn key_of(source: &dyn CreditSource) -> Key {
    source.description().key
}

fn gives_editions(source: &dyn CreditSource) -> bool {
    source.credit_description().evidence == Evidence::Editions
}

fn subject(source: &dyn CreditSource, id: &Identifier) -> Subject {
    Subject {
        source: key_of(source).to_owned(),
        id: id.clone(),
    }
}

/// Whether a source was asked about this by the reader there is now, and gave an
/// answer that lasts.
fn is_current(source: &dyn CreditSource, id: &Identifier, there: &Stored) -> bool {
    let asked = there.asked.get(&subject(source, id));
    asked.is_some_and(|asked| asked.version == version_of(source.credit_description()))
}

/// The basis of a choice that only stands until another is made: a part of it was
/// another album, or is to be asked for again. None is made by it.
const LEFT_OVER: &str = "left over";

/// Whether a choice was made by a release that led to the same, by the readers of now.
/// `basis` is what one is to be made by.
fn is_like(choice: &Choice, basis: &str, leads: &str) -> bool {
    let without_revision = |basis: &str| {
        let (readers, rest) = basis.split_once(", revision ")?;
        let (_, before) = rest.split_once(": ")?;
        Some((readers.to_owned(), before.to_owned()))
    };
    let now = without_revision(&format!("{basis}{leads}"));
    now.is_some() && without_revision(&choice.basis) == now
}

/// All of a release that decides which editions a source is asked about: what it
/// links to there, and the pressing that they are to be like.
fn leads(source: &dyn CreditSource, release: &ReleaseCredits) -> String {
    let of_album = source.editions().map(|of| of.album_scheme());
    let links = release.links.iter();
    let links = links.filter(|link| source.takes(link) || Some(&*link.scheme) == of_album);
    let links = links.map(|link| format!("{} {}", link.scheme, link.value));
    let pressing = &release.pressing;
    let year = pressing.year.map(|year| year.to_string());
    let formats = pressing.formats.iter().cloned();
    let like = formats.chain(pressing.country.clone()).chain(year);
    links.chain(like).collect::<Vec<_>>().join(", ")
}

/// Whether an album's choice of this source is usable, with each document as this
/// reader has it.
fn is_whole(source: &dyn CreditSource, album: &Matched, there: &Stored) -> bool {
    let choice = there.usable(album, key_of(source));
    choice.is_some_and(|choice| {
        let mut documents = choice.documents.iter();
        documents.all(|id| is_current(source, id, there))
    })
}

impl CreditServices {
    #[cfg(feature = "musicbrainz")]
    pub(crate) fn new(
        mut sources: Vec<Arc<dyn CreditSource>>,
        off: BTreeSet<Key>,
        policy: Arc<Policy>,
    ) -> Self {
        sources.sort_by_key(|source| gives_editions(&**source));
        Self {
            sources,
            off,
            policy,
        }
    }

    /// Whether every source that there is to ask is switched off.
    pub(crate) fn is_off(&self) -> bool {
        let mut sources = self.sources.iter();
        sources.all(|source| self.off.contains(key_of(&**source)))
    }

    /// Interrupts what is asked of the sources that nothing else asks.
    pub(crate) fn stop(&self) {
        let editions = self.sources.iter().filter(|of| gives_editions(&***of));
        editions.for_each(|source| source.stop());
    }

    fn by_key(&self, key: &str) -> Option<&dyn CreditSource> {
        let mut sources = self.sources.iter().map(|source| &**source);
        sources.find(|source| key_of(*source) == key)
    }

    /// The keys of the sources of editions.
    fn of_editions(&self) -> impl Iterator<Item = Key> {
        let sources = self.sources.iter().map(|source| &**source);
        sources.filter(|source| gives_editions(*source)).map(key_of)
    }

    /// The source that is asked about the release that an album is matched to.
    fn of_release(&self, to: &Identifier) -> Option<&dyn CreditSource> {
        let to = external(to);
        let mut sources = self.sources.iter().map(|source| &**source);
        sources.find(|source| !gives_editions(*source) && source.takes(&to))
    }

    /// What is stored of an album, as [`needs`](needs::needs) goes by it.
    fn facts(&self, album: &Matched, there: &Stored) -> MatchFacts {
        let of_release = self.sources.iter().filter(|of| !gives_editions(&***of));
        let documents = of_release.filter_map(|source| {
            let said = there.asked.get(&subject(&**source, &album.to))?;
            let said = DocumentFacts {
                version: said.version,
                is_found: said.is_found,
                rev: said.rev,
            };
            Some((key_of(&**source).to_owned(), said))
        });
        let choices = album.choices.iter().filter_map(|(key, choice)| {
            let choice = ChoiceFacts {
                basis: choice.basis.clone(),
                is_whole: is_whole(self.by_key(key)?, album, there),
            };
            Some((key.clone(), choice))
        });
        MatchFacts {
            to: album.to.clone(),
            documents: documents.collect(),
            choices: choices.collect(),
        }
    }

    /// Those that may be asked, by the settings.
    fn providers(&self) -> Vec<ProviderFacts> {
        let asked = self.sources.iter().map(|source| &**source);
        let asked = asked.filter(|source| !self.off.contains(key_of(*source)));
        let facts = asked.map(|source| ProviderFacts {
            key: key_of(source).to_owned(),
            identifies: None,
            credits: Some(CreditFacts {
                version: version_of(source.credit_description()),
                matches: (!gives_editions(source)).then(|| RELEASE.to_owned()),
            }),
        });
        facts.collect()
    }

    /// What is still to be asked about these albums. A service that is only waited for is
    /// among those that may be asked.
    fn needs<'a>(
        &self,
        albums: impl IntoIterator<Item = &'a Matched>,
        there: &Stored,
    ) -> BTreeSet<Need> {
        let albums = albums.into_iter();
        // One that is matched to nothing that can be asked about has nothing to be asked.
        let albums = albums.filter(|album| self.of_release(&album.to).is_some());
        let library = LibraryFacts {
            matches: albums.map(|album| self.facts(album, there)).collect(),
            ..LibraryFacts::default()
        };
        let policy = needs::Policy {
            identification: None,
            artwork: &[],
            now_ms: 0,
        };
        needs::needs(&library, &policy, &self.providers())
    }

    /// What this source is to be asked about an album, if anything.
    fn need(&self, source: &dyn CreditSource, album: &Matched, there: &Stored) -> Option<Need> {
        let mut needs = self.needs([album], there).into_iter();
        needs.find(|need| need.provider == key_of(source))
    }
}

/// What this stage shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Crediting {
    /// What is known of what is stored, for all albums, as it was last read, with what
    /// was stored since.
    there: Mutex<Stored>,
    /// What is stored and turned out to be damaged. It counts as never asked for.
    damaged: Mutex<BTreeSet<Subject>>,
    /// The choices, by match and source, that a page found not to hold. They are
    /// made again.
    refuted: Mutex<BTreeSet<(Identifier, String)>>,
    /// The match of the album that somebody looked at last, for as long as
    /// there is anything to ask about it.
    looked_at: Mutex<Option<InView>>,
    known: Mutex<Known>,
}

/// The match of an album that somebody looks at.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InView {
    to: Identifier,
    /// Those that can be asked about it now. The others go on meanwhile. `None` until that is
    /// worked out.
    services: Option<BTreeSet<Key>>,
}

impl InView {
    fn needs(&self, service: &str) -> bool {
        let services = self.services.as_ref();
        services.is_none_or(|services| services.contains(service))
    }
}

/// What clients know.
#[derive(Debug, Default)]
struct Known {
    /// Of each album, once the task has looked at them.
    answers: Option<BTreeMap<Identifier, Answer>>,
    /// When that was.
    since: Option<Instant>,
    /// When they were last told that any is another.
    told_at: Option<Instant>,
}

/// What an album's answer is made from: the revision of what is stored of it,
/// and how far each service is.
type Answer = (i64, Vec<CreditState>);

/// Has what is left to ask about the album that is matched to this release asked first.
pub(crate) fn look_at(core: &Core, to: Identifier) {
    let mut looked_at = lock(&core.crediting().looked_at);
    if looked_at.as_ref().is_none_or(|of| of.to != to) {
        *looked_at = Some(InView { to, services: None });
        core.reconciler().wake(Stage::Credits);
    }
}

/// Has these documents asked for again, which turned out to be damaged.
pub(crate) fn are_damaged(core: &Core, documents: impl IntoIterator<Item = Subject>) {
    note(core, &core.crediting().damaged, documents);
}

/// Has these choices made again, which turned out not to hold.
pub(crate) fn are_refuted(core: &Core, choices: impl IntoIterator<Item = (Identifier, String)>) {
    note(core, &core.crediting().refuted, choices);
}

/// Adds what was found to a set that the counts of [`tally`] go by. Clients are
/// told only of what was not in it, as nothing is stored that would tell them.
fn note<T: Ord>(core: &Core, known: &Mutex<BTreeSet<T>>, found: impl IntoIterator<Item = T>) {
    let mut known = lock(known);
    let before = known.len();
    known.extend(found);
    if known.len() > before {
        core.lookup_hints().counted();
    }
}

/// The albums, and what is known of what is stored about them.
pub(crate) fn read(core: &Core, library: &LibraryStore) -> Result<(Credited, Stored), Error> {
    let mut read = library.credited()?;
    let asked = std::mem::take(&mut read.documents);
    Ok((read, known(core, asked)))
}

/// What is known of these documents.
pub(crate) fn known(core: &Core, mut asked: BTreeMap<Subject, Asked>) -> Stored {
    let damaged = lock(&core.crediting().damaged);
    asked.retain(|of, _| !damaged.contains(of));
    let refuted = lock(&core.crediting().refuted).clone();
    Stored { asked, refuted }
}

/// The last word of these documents together.
fn word_of<'a>(said: impl IntoIterator<Item = &'a Asked>) -> Word {
    let mut word = Word::Absent;
    for of in said {
        if of.is_found {
            return Word::Counts;
        }
        if of.is_unreadable {
            word = Word::Unreadable;
        }
    }
    word
}

/// What is the same for every album that is looked at in one go.
pub(crate) struct Glance<'a> {
    services: Option<&'a CreditServices>,
    there: &'a Stored,
    now: Instant,
    availability: MutexGuard<'a, Availability>,
    attempts: &'a Attempts,
    /// What is stored about each release, whoever said it, for one that no
    /// service is asked about any more.
    by_id: OnceCell<BTreeMap<&'a Identifier, (usize, &'a Asked)>>,
}

impl<'a> Glance<'a> {
    pub(crate) fn new(core: &'a Core, there: &'a Stored) -> Self {
        Self {
            services: core.services.providers.credits.as_ref(),
            there,
            now: Instant::now(),
            availability: lock(&core.reconciler().availability),
            attempts: &core.reconciler().attempts,
            by_id: OnceCell::new(),
        }
    }

    /// Whatever was asked about a release while there was a service to ask.
    fn asked_once(&self, release: &Identifier) -> Option<&'a Asked> {
        let by_id = self.by_id.get_or_init(|| {
            let mut by_id = BTreeMap::new();
            for (of, asked) in &self.there.asked {
                // Of several, that which the page goes by.
                let place = |of: &str| CREDIT_SOURCES.iter().position(|known| known.key == of);
                let place = place(&of.source).unwrap_or(usize::MAX);
                let first = by_id.entry(&of.id).or_insert((place, asked));
                if place < first.0 {
                    *first = (place, asked);
                }
            }
            by_id
        });
        by_id.get(release).map(|(_, asked)| *asked)
    }

    /// Whether a source may be asked, for this if anything is needed of it. `without` is
    /// what it is when there is no such source to ask.
    fn reach(
        &self,
        key: &str,
        source: Option<&dyn CreditSource>,
        need: Option<&Need>,
        without: Reach,
    ) -> Reach {
        match (self.services, source) {
            (None, _) => Reach::Off,
            (Some(services), _) if services.off.contains(key) => Reach::Off,
            (_, None) => without,
            _ => match self.availability.opens(self.now, key) {
                None if self.availability.pauses.contains(key) => Reach::Paused,
                None => Reach::Refused,
                Some(at) if at > self.now => Reach::Later,
                Some(_) if need.is_some_and(|need| self.attempts.until(need).is_some()) => {
                    Reach::Later
                }
                Some(_) => Reach::Now,
            },
        }
    }

    /// How far each source is with an album, by the documents about it: the one
    /// that is asked about its release, and these sources of editions. `links` is
    /// what its release names. One of those that could not be read may be why no
    /// edition was found.
    pub(crate) fn progress_of(
        &self,
        editions: &[&str],
        album: &Matched,
        links: &[Identifier],
    ) -> AlbumProgress {
        let (services, there) = (self.services, self.there);
        let of_release = services.and_then(|services| services.of_release(&album.to));
        let word_of_release = match of_release {
            Some(source) => there.asked.get(&subject(source, &album.to)),
            None => self.asked_once(&album.to),
        };
        let word_of_editions = |source: &str| {
            let choice = there.usable(album, source)?;
            let said = |id: &Identifier| {
                let source = source.to_owned();
                there.asked.get(&Subject {
                    source,
                    id: id.clone(),
                })
            };
            Some(match word_of(choice.documents.iter().filter_map(said)) {
                Word::Absent if links.iter().filter_map(said).any(|of| of.is_unreadable) => {
                    Word::Unreadable
                }
                word => word,
            })
        };
        let needs = services.map(|services| services.needs([album], there));
        let need_of = |key: &str| needs.iter().flatten().find(|need| need.provider == key);
        let key_of_release = of_release.map(key_of).unwrap_or_default();
        let release_need = need_of(key_of_release);
        // They are left while no release that is as it is going to be names them.
        let is_unnamed = release_need.is_some() || !word_of_release.is_some_and(|of| of.is_found);
        let editions = editions.iter().map(|key| {
            let source = services.and_then(|services| services.by_key(key));
            // Nothing is left to ask about an album that no release is known of.
            let asked = services.zip(source).filter(|_| of_release.is_some());
            let is_asked = asked.is_some_and(|(services, _)| !services.off.contains(*key));
            let is_left = is_asked && (is_unnamed || need_of(key).is_some());
            Side {
                word: word_of_editions(key).unwrap_or(Word::None),
                is_left,
                reach: self.reach(key, source, need_of(key), Reach::NoToken),
            }
        });
        AlbumProgress {
            editions: editions.collect(),
            releases: Side {
                word: word_of_release.map_or(Word::None, |of| word_of([of])),
                is_left: release_need.is_some(),
                reach: self.reach(key_of_release, of_release, release_need, Reach::Now),
            },
        }
    }
}

/// How far the services are with all albums together.
pub(crate) struct Tally {
    pub(crate) albums: u32,
    /// Each service that was asked for, in that order.
    pub(crate) services: Vec<CreditsProgress>,
    /// Those that refused the listener's credential.
    pub(crate) denied: BTreeSet<Key>,
    /// Until when each is left alone that is.
    pub(crate) rests: BTreeMap<Key, Instant>,
}

/// Counts the albums by how far these services are with each: the one that is
/// asked about releases, and then those of editions. It changes nothing that the
/// stage goes by, and opens no document.
pub(crate) fn tally(core: &Core, library: &LibraryStore, keys: &[Key]) -> Result<Tally, Error> {
    let (read, there) = read(core, library)?;
    let glance = Glance::new(core, &there);
    let editions = keys.get(1..).unwrap_or_default();
    let mut states: Vec<BTreeMap<CreditState, u32>> = vec![BTreeMap::new(); keys.len()];
    let mut outstanding = vec![0; keys.len()];
    let mut albums = 0;
    for album in &read.albums {
        let progress = glance.progress_of(editions, album, &[]);
        albums += 1;
        for (states, state) in states.iter_mut().zip(progress.states()) {
            *states.entry(state).or_default() += 1;
        }
        for (outstanding, is_left) in outstanding.iter_mut().zip(progress.outstanding()) {
            *outstanding += u32::from(is_left);
        }
    }
    let services = keys.iter().zip(states).zip(outstanding);
    let services = services.map(|((key, states), outstanding)| CreditsProgress {
        key: (*key).to_owned(),
        states: states
            .into_iter()
            .map(|(state, count)| CreditStateCount { state, count })
            .collect(),
        outstanding,
    });
    Ok(Tally {
        albums,
        services: services.collect(),
        denied: glance.availability.denied.clone(),
        rests: glance.availability.resting(glance.now),
    })
}

/// Tells clients when any album's answer is another than they know, or this
/// one's. That is at once for the one that somebody looks at, and otherwise half
/// a minute after the last time at the soonest: it gives the time when to look
/// again, if there is anything to tell then. While more is asked, the first time comes no
/// sooner either, so that they are told of much at once.
fn tell(
    core: &Core,
    library: &LibraryStore,
    only: Option<&Identifier>,
    is_busy: bool,
) -> Result<Option<Instant>, Error> {
    let (read, there) = read(core, library)?;
    let services = core.services.providers.credits.iter();
    let editions: Vec<Key> = services.flat_map(CreditServices::of_editions).collect();
    let answers: BTreeMap<Identifier, Answer> = {
        let glance = Glance::new(core, &there);
        let answers = read.albums.into_iter().map(|album| {
            let states = glance.progress_of(&editions, &album, &[]).states();
            (album.to, (album.rev, states))
        });
        answers.collect()
    };
    let mut known = lock(&core.crediting().known);
    let is_new = match (&known.answers, only) {
        // Nothing was fetched before the first look, so clients know that.
        (None, _) => {
            known.answers = Some(answers);
            known.since = Some(Instant::now());
            return Ok(None);
        }
        (Some(before), Some(only)) => before.get(only) != answers.get(only),
        (Some(before), None) => *before != answers,
    };
    if !is_new {
        return Ok(None);
    }
    let now = Instant::now();
    let since = known.told_at.or(known.since.filter(|_| is_busy));
    let may_at = since.map(|at| at + TELL_EVERY);
    if let Some(at) = may_at.filter(|at| only.is_none() && *at > now) {
        return Ok(Some(at));
    }
    // The word is about any album, so whoever hears it reads what they show.
    known.answers = Some(answers);
    known.told_at = Some(now);
    let (library, catalog) = read.revisions;
    core.credits_changed(library, catalog);
    Ok(None)
}

/// An album that a source is to be asked about.
#[derive(Debug)]
pub(crate) struct Album {
    source: Arc<dyn CreditSource>,
    matched: Matched,
}

/// Tells clients what has changed, and says what there is to fetch now. The album that
/// somebody looks at comes first of each source. Those without a cover go before the others
/// of a source of editions, which come with pictures.
pub(crate) fn plan(core: &Core) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let Some(services) = &core.services.providers.credits else {
        return Ok(plan);
    };
    let read = core.with_library(|_, library| read(core, library));
    let Some((
        Credited {
            albums, artless, ..
        },
        read,
    )) = read.transpose()?
    else {
        return Ok(plan);
    };
    let crediting = core.crediting();
    let needs = {
        let mut there = lock(&crediting.there);
        let newer = std::mem::replace(&mut *there, read).asked.into_iter();
        for (of, asked) in newer.filter(|(_, asked)| asked.rev == UNREAD) {
            // It was stored while the library was read.
            let is_read = there.asked.get(&of).map(|of| of.version) == Some(asked.version);
            if !is_read && !lock(&crediting.damaged).contains(&of) {
                there.asked.insert(of, asked);
            }
        }
        services.needs(&albums, &there)
    };
    let mut needs: BTreeMap<(Identifier, String), Need> = needs
        .into_iter()
        .filter_map(|need| match &need.subject {
            SubjectId::Match(to) => Some(((to.clone(), need.provider.clone()), need)),
            _ => None,
        })
        .collect();
    let looked_at = lock(&crediting.looked_at).clone().map(|of| of.to);
    let is_looked_at = |album: &Matched| looked_at.as_ref() == Some(&album.to);
    let mut asked_first = BTreeSet::new();
    let now = Instant::now();
    for source in &services.sources {
        let key = key_of(&**source);
        let opens = lock(&core.reconciler().availability).opens(now, key);
        let mut ready = Vec::new();
        for album in &albums {
            let Some(need) = needs.remove(&(album.to.clone(), key.to_owned())) else {
                continue;
            };
            let attempts = &core.reconciler().attempts;
            let Some(opens) = opens else { continue };
            let at = attempts
                .until(&need)
                .map_or(opens, |until| until.max(opens));
            if at > now {
                plan.waits_until(at);
                continue;
            }
            if is_looked_at(album) {
                asked_first.insert(key);
            }
            let is_covered = gives_editions(&**source) && !artless.contains(&album.to);
            let failed_at = attempts.failed_at(&need);
            ready.push((
                (
                    !is_looked_at(album),
                    failed_at.is_some(),
                    is_covered,
                    failed_at,
                ),
                album,
            ));
        }
        // Stable, so the most played come first among those that are alike.
        ready.sort_by_key(|(place, _)| *place);
        for (_, album) in ready {
            let album = Album {
                source: Arc::clone(source),
                matched: album.clone(),
            };
            plan.push(key, Task::Credit(Box::new(album)));
        }
    }
    // It keeps the others waiting only while there is something to ask.
    {
        let mut slot = lock(&crediting.looked_at);
        if let Some(of) = slot.take_if(|of| looked_at.as_ref() == Some(&of.to))
            && !asked_first.is_empty()
        {
            let services = Some(asked_first);
            *slot = Some(InView { services, ..of });
        }
    }
    let is_busy = !plan.ready.is_empty();
    let told = core.with_library(|_, library| tell(core, library, None, is_busy));
    plan.looks_at = told.transpose()?.flatten();
    Ok(plan)
}

/// Asks a source all that it is to be asked about an album.
pub(crate) async fn carry(core: &Arc<Core>, album: Album) -> Result<bool, Error> {
    let Some(services) = core.services.providers.credits.clone() else {
        return Ok(false);
    };
    let Album { source, matched } = album;
    let mut fetching = Fetching {
        wakes: core.reconciler().woken(),
        core,
        services,
    };
    match fetching.fetch(&*source, &matched).await {
        Err(End::Stopping) => return Ok(false),
        Err(End::Failed(error)) => return Err(error),
        Ok(()) => {}
    }
    if fetching.looked_at().as_ref() == Some(&matched.to) {
        // Whoever looks at it is told at once.
        let to = matched.to;
        on_library(core, move |core, library| {
            tell(core, library, Some(&to), true)
        })
        .await?;
    }
    Ok(true)
}

/// What ends all that is asked about an album.
#[derive(Debug)]
enum End {
    /// The server is stopping.
    Stopping,
    /// The library cannot be read or written.
    Failed(Error),
}

/// Why something was not fetched.
#[derive(Debug)]
enum Cut {
    Ends(End),
    /// The service failed.
    Failed(SourceError),
    /// It is not to be asked now: the service is left alone, until then if that is known,
    /// no album is matched to the release any more, or another goes first.
    Later(Option<Duration>),
}

impl From<End> for Cut {
    fn from(end: End) -> Self {
        Self::Ends(end)
    }
}

/// One album, while a source is asked about it.
struct Fetching<'a> {
    core: &'a Arc<Core>,
    services: CreditServices,
    /// Tells when a match may have changed.
    wakes: watch::Receiver<BTreeMap<Stage, u64>>,
}

impl Fetching<'_> {
    /// Runs `work` on the library, off the async workers.
    async fn library<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Core, &LibraryStore) -> Result<T, Error> + Send + 'static,
    ) -> Result<T, End> {
        match on_library(self.core, work).await {
            Ok(done) => done.ok_or(End::Stopping),
            Err(error) => Err(End::Failed(error)),
        }
    }

    /// The match of the album that somebody looks at.
    fn looked_at(&self) -> Option<Identifier> {
        let looked_at = lock(&self.core.crediting().looked_at);
        looked_at.as_ref().map(|of| of.to.clone())
    }

    /// Whether the reader that there is now was told about this.
    fn is_current(&self, source: &dyn CreditSource, id: &Identifier) -> bool {
        is_current(source, id, &lock(&self.core.crediting().there))
    }

    /// Whether a source may be asked now.
    fn is_open(&self, source: &dyn CreditSource) -> bool {
        let now = Instant::now();
        let availability = lock(&self.core.reconciler().availability);
        availability.opens(now, key_of(source)) == Some(now)
    }

    /// Asks a source all that it is still to be asked about one album.
    async fn fetch(&mut self, source: &dyn CreditSource, album: &Matched) -> Result<(), End> {
        // It may have been answered since it was planned, as by another match.
        let need = {
            let there = lock(&self.core.crediting().there);
            self.services.need(source, album, &there)
        };
        let Some(need) = need else { return Ok(()) };
        let fetched = if need.operation == Operation::Editions {
            self.fetch_editions(source, album).await
        } else {
            self.ask_about(source, album, &album.to).await
        };
        let attempts = &self.core.reconciler().attempts;
        match fetched {
            Err(Cut::Ends(end)) => return Err(end),
            Err(Cut::Later(wait)) => {
                if let Some(wait) = wait {
                    attempts.put_off(&need, Instant::now() + wait);
                }
                return Ok(());
            }
            Ok(()) => attempts.answered(self.core, &need).await,
            Err(Cut::Failed(error)) => {
                debug!(release = %album.release, %error, "credits were not fetched");
                attempts.failed(self.core, &need, error.to_string()).await;
            }
        }
        // What is stored of it is no change of the library.
        self.core.lookup_hints().counted();
        Ok(())
    }

    /// Chooses the editions of a source to take an album's credits from, and asks
    /// about each. The choice is stored only then, and the one before stands
    /// until it is, but for what turns out to be another album. So the page never
    /// loses what it has to one that is not all in.
    async fn fetch_editions(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
    ) -> Result<(), Cut> {
        let services = self.services.clone();
        let Some(of_release) = services.of_release(&album.to) else {
            return Ok(());
        };
        // It is there, or this would not be asked for.
        let Some(release) = self.stored(of_release, &album.to).await? else {
            return Ok(());
        };
        let (basis, was_whole) = {
            let there = lock(&self.core.crediting().there);
            let Some(said) = there.asked.get(&subject(of_release, &album.to)) else {
                return Ok(());
            };
            let said = DocumentFacts {
                version: said.version,
                is_found: said.is_found,
                rev: said.rev,
            };
            if said.rev == UNREAD {
                return Err(Cut::Later(None));
            }
            let editions = version_of(source.credit_description());
            let basis = needs::basis((key_of(of_release), said), (key_of(source), editions), "");
            (basis, is_whole(source, album, &there))
        };
        let leads = leads(source, &release);
        let mut before = album.choices.get(key_of(source)).cloned();
        // What is asked for again may lead elsewhere. That is stored first, as
        // nothing tells once the document is there and the rest has failed.
        if let Some(before) = &mut before
            && !was_whole
        {
            before.basis = LEFT_OVER.to_owned();
            self.choose(source, album, before.clone()).await?;
        }
        // Whatever a link leads to is not taken from a list again, by neither of
        // its IDs.
        let mut linked = Linked::default();
        let mut examined: BTreeSet<Identifier> = BTreeSet::new();
        let mut of_no_use = 0;
        let links = release.links.iter().filter(|link| source.takes(link));
        for link in links.map(identifier).take(MOST_EDITIONS) {
            self.ask_about(source, album, &link).await?;
            examined.insert(link.clone());
            if let Some(there) = self.stored(source, &link).await? {
                examined.insert(identifier(&there.edition));
                match linked.test(&release, link.clone(), there, &services.policy) {
                    Ok(()) => break,
                    Err(misfit) => {
                        debug!(edition = link.value, why = misfit.name(), "a link misleads");
                        if let Some(before) = &mut before {
                            self.give_up(source, album, before, &linked).await?;
                        }
                    }
                }
            }
            of_no_use += 1;
        }
        // What the release leads to may be what it was when these were chosen.
        let is_as_before = before.as_ref().is_some_and(|before| {
            let first = linked.same.as_ref().map(|(link, _)| link);
            is_like(before, &basis, &leads)
                && (first.is_none() || first == before.documents.first())
        });
        let before = before.map(|of| of.documents).unwrap_or_default();
        let editions = if is_as_before {
            before
        } else {
            // Every release that is asked about counts for the eight.
            let most = MOST_EDITIONS - of_no_use;
            let first = linked.same.as_ref().map(|(link, _)| link.clone());
            let others = if most > usize::from(first.is_some()) {
                self.others_of(source, album, &release, &linked, before)
                    .await?
            } else {
                Vec::new()
            };
            let others = others.into_iter().filter(|id| !examined.contains(id));
            first.into_iter().chain(others).take(most).collect()
        };
        for id in &editions {
            self.ask_about(source, album, id).await?;
        }
        let choice = Choice {
            documents: self.without_others(source, editions, &linked).await?,
            linked: linked.same.map(|(link, _)| link),
            basis: format!("{basis}{leads}"),
        };
        Ok(self.choose(source, album, choice).await?)
    }

    /// Takes what turned out to be another album out of the choice that stands.
    /// What is left of it is the last good page until another choice is made,
    /// which is still to be done.
    async fn give_up(
        &self,
        source: &dyn CreditSource,
        album: &Matched,
        before: &mut Choice,
        linked: &Linked,
    ) -> Result<(), End> {
        let documents = before.documents.clone();
        let documents = self.without_others(source, documents, linked).await?;
        if documents.len() == before.documents.len() {
            return Ok(());
        }
        before.documents = documents;
        before.basis = LEFT_OVER.to_owned();
        self.choose(source, album, before.clone()).await
    }

    /// These editions without those that are another album, also where it goes by
    /// another ID in what is stored.
    async fn without_others(
        &self,
        source: &dyn CreditSource,
        mut editions: Vec<Identifier>,
        linked: &Linked,
    ) -> Result<Vec<Identifier>, End> {
        if linked.others.is_empty() {
            return Ok(editions);
        }
        let (key, linked) = (key_of(source), linked.clone());
        let without = move |_: &Core, library: &LibraryStore| {
            let mut others = BTreeSet::new();
            for id in &editions {
                let (source, id) = (key.to_owned(), id.clone());
                let document = library.credit_document(&Subject { source, id })?;
                if let Some(document) = document
                    && linked.rejects(&document.of.id, credits_in(&document).as_ref())
                {
                    others.insert(document.of.id);
                }
            }
            editions.retain(|id| !others.contains(id));
            Ok(editions)
        };
        self.library(without).await
    }

    async fn choose(
        &self,
        source: &dyn CreditSource,
        album: &Matched,
        choice: Choice,
    ) -> Result<(), End> {
        let (to, key) = (album.to.clone(), key_of(source).to_owned());
        let store = move |core: &Core, library: &LibraryStore| {
            library.store_credit_choice(to.clone(), key.clone(), choice)?;
            lock(&core.crediting().refuted).remove(&(to, key));
            Ok(())
        };
        self.library(store).await
    }

    /// The editions of a release's album at a source that are not linked
    /// themselves, those most like it first.
    async fn others_of(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        release: &ReleaseCredits,
        linked: &Linked,
        before: Vec<Identifier>,
    ) -> Result<Vec<Identifier>, Cut> {
        let linked = linked.same.as_ref().map(|(_, there)| there);
        let like = linked.map_or(&release.pressing, |of| &of.pressing);
        let of_album = source.editions();
        let is_album = |id: &&ExternalId| of_album.is_some_and(|of| id.scheme == of.album_scheme());
        let master = linked.and_then(|of| of.album.as_ref());
        let Some(master) = master.or_else(|| release.links.iter().find(is_album)) else {
            return Ok(Vec::new());
        };
        let listed = self.list(source, album, master).await?;
        // Without a list, those that an earlier one gave stay.
        Ok(listed.map_or(before, |listed| most_alike(listed, like)))
    }

    /// The editions that a source lists for an album of its own, or `None` when
    /// it gives no list. That it has no such album, or gives a list that cannot
    /// be read, is stored like a reply about a release.
    async fn list(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        master: &ExternalId,
    ) -> Result<Option<Vec<Edition>>, Cut> {
        let id = identifier(master);
        let (Some(lister), false) = (source.editions(), self.is_current(source, &id)) else {
            return Ok(None);
        };
        let listed = lister.editions_of(master, self.priority(album));
        let said = match self.request(source, album, listed).await {
            Ok(Some(editions)) => return Ok(Some(editions)),
            Ok(None) => Said::Absent,
            Err(Cut::Failed(error)) if error.is_unreadable() => {
                debug!(id = id.value, %error, "a reply could not be read");
                Said::Unreadable
            }
            Err(cut) => return Err(cut),
        };
        self.store(vec![document(source, &id, said)]).await?;
        Ok(None)
    }

    /// Asks a source about a release, unless this reader has already, and stores
    /// what it says. A reply that cannot be read is stored as that.
    async fn ask_about(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        id: &Identifier,
    ) -> Result<(), Cut> {
        if self.is_current(source, id) {
            return Ok(());
        }
        let asked = external(id);
        let said = source.release_credits(&asked, self.priority(album));
        let said = match self.request(source, album, said).await {
            Ok(said) => {
                let description = source.credit_description();
                documents(key_of(source), description, id, said.as_ref())
            }
            Err(Cut::Failed(error)) if error.is_unreadable() => {
                debug!(id = id.value, %error, "a reply could not be read");
                vec![document(source, id, Said::Unreadable)]
            }
            Err(cut) => return Err(cut),
        };
        // It may come under another ID too. What this reader was told by that
        // one stays, as a link may have been tested by it.
        let said = said.into_iter();
        let said = said.filter(|of| of.of.id == *id || !self.is_current(source, &of.of.id));
        self.store(said.collect()).await?;
        Ok(())
    }

    fn priority(&self, album: &Matched) -> Priority {
        if self.looked_at().as_ref() == Some(&album.to) {
            Priority::InView
        } else {
            Priority::Background
        }
    }

    /// Asks a source something about an album, for as long as the server runs and
    /// the album is matched to its release. That may take several requests. What
    /// is under way when either ends is dropped, and no other is sent.
    async fn request<T>(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        said: impl Future<Output = Result<T, SourceError>>,
    ) -> Result<T, Cut> {
        // What is under way is finished before another album goes first.
        let is_first = lock(&self.core.crediting().looked_at)
            .as_ref()
            .is_none_or(|of| of.to == album.to || !of.needs(key_of(source)));
        if !self.is_open(source) || !is_first {
            return Err(Cut::Later(None));
        }
        let mut stop = self.core.shutdown_signal();
        let mut said = pin!(said);
        let said = loop {
            tokio::select! {
                // What may end it is looked at first, each time this goes on.
                biased;
                () = stopped(&mut stop) => return Err(End::Stopping.into()),
                Ok(()) = self.wakes.changed() => {}
                said = &mut said => break said,
            }
            // A match has changed. It waits until it is known whether this one
            // has.
            let to = album.to.clone();
            let is_matched = move |_: &Core, library: &LibraryStore| library.is_matched_to(&to);
            if !self.library(is_matched).await? {
                return Err(Cut::Later(None));
            }
        };
        if let Err(error) = &said {
            if error.is_held() {
                return Err(Cut::Later(error.retry_after()));
            }
            let providers = &self.core.services.providers;
            if error.is_denied() && providers.takes_token(key_of(source)) {
                return Err(Cut::Later(None));
            }
        }
        said.map_err(Cut::Failed)
    }

    /// What is stored about a release, if it is anything of use. One that is
    /// damaged is asked for again before anything is made of the album.
    async fn stored(
        &self,
        source: &dyn CreditSource,
        id: &Identifier,
    ) -> Result<Option<ReleaseCredits>, Cut> {
        let of = subject(source, id);
        let read = move |core: &Core, library: &LibraryStore| {
            let document = library.credit_document(&of)?;
            let credits = document.as_ref().and_then(credits_in);
            let is_damaged = matches!(document, Some(of) if matches!(of.said, Said::Found(_)))
                && credits.is_none();
            if is_damaged {
                warn!(
                    id = of.id.value,
                    "what was stored about a release is damaged"
                );
                are_damaged(core, [of]);
            }
            Ok((credits, is_damaged))
        };
        match self.library(read).await? {
            (_, true) => Err(Cut::Later(None)),
            (credits, false) => Ok(credits),
        }
    }

    async fn store(&self, documents: Vec<Document>) -> Result<(), End> {
        let keep = |core: &Core, library: &LibraryStore| {
            let stored: Vec<(Subject, u32, Said)> = documents
                .iter()
                .map(|of| (of.of.clone(), of.version, of.said.clone()))
                .collect();
            store(library, documents)?;
            let crediting = core.crediting();
            let mut there = lock(&crediting.there);
            let mut damaged = lock(&crediting.damaged);
            for (of, version, said) in stored {
                damaged.remove(&of);
                // A release can identify an artist before the next credits event is due.
                if of.is_musicbrainz_release() {
                    core.reconciler().wake(Stage::Artwork);
                    core.lookup_hints().counted();
                }
                let was_found = there.asked.get(&of).is_some_and(|of| of.is_found);
                let asked = Asked {
                    version,
                    is_found: was_found || matches!(said, Said::Found(_)),
                    is_unreadable: !was_found && said == Said::Unreadable,
                    rev: UNREAD,
                };
                there.asked.insert(of, asked);
            }
            Ok(())
        };
        self.library(keep).await
    }
}

/// The revision of what was stored since the library was last read, which tells it.
const UNREAD: i64 = 0;

/// A source's word about this that is no release.
fn document(source: &dyn CreditSource, id: &Identifier, said: Said) -> Document {
    Document {
        of: subject(source, id),
        snapshot: None,
        version: version_of(source.credit_description()),
        said,
    }
}

#[cfg(all(test, feature = "musicbrainz", feature = "discogs"))]
pub(crate) mod tests;
