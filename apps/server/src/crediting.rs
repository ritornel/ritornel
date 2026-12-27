//! Fetches who made each album that is matched to one at an online service,
//! in the background, and stores what the services say. See "How credits are
//! fetched" in docs/internals/album-credits.md.
//!
//! One task does it all, beside the one that identifies albums. What is left
//! to fetch is worked out from the library each time, and each reply is stored
//! as it comes, so a job that is cut off loses no more than the request that
//! was under way.
//!
//! `albums.credits` reads what is stored (`dispatch/album_credits.rs`), and has
//! the album that somebody looks at fetched first.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::pin::pin;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use ritornel_contract::{CreditState, CreditStateCount, CreditsProgress, ReleaseId};
use ritornel_engine::album_credits::identifier;
use ritornel_engine::credit_sources::{
    Asked, Choice, Credited, Document, Linked, MOST_EDITIONS, Matched, Said, Stored, Subject,
    credits_in, documents, external, most_alike, store, version_of,
};
use ritornel_engine::identification::{Identifier, Policy};
use ritornel_engine::{Error, Job, JobCancel, LibraryStore, Progress};
use ritornel_source::{
    CreditSource, Edition, Error as SourceError, Evidence, ExternalId, Priority, ReleaseCredits,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::dispatch::{Core, lock, stopped};
use crate::lookup_job::{
    Doing, End, Handover, RETRY_AFTER, Running, cancel_of, carried, finish, start_job,
};
use progress::{AlbumProgress, Reach, Side, Word};

mod progress;

/// The kind of the job, as it is stored.
pub(crate) const JOB: &str = "credits";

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

/// What a choice of editions is made by, as it is stored with it: the readers of
/// the release that names them and of the editions, that release as it was stored
/// at this revision, and what it leads to.
struct Basis {
    readers: String,
    rev: i64,
}

impl Basis {
    fn with(&self, leads: &str) -> String {
        format!("{}, revision {}: {leads}", self.readers, self.rev)
    }

    /// Whether a choice was made by the very document that there is.
    fn is_of(&self, choice: &Choice) -> bool {
        choice.basis.starts_with(&self.with(""))
    }

    /// Whether it was made by one that leads to the same.
    fn is_like(&self, choice: &Choice, leads: &str) -> bool {
        let rest = choice.basis.strip_prefix(&self.readers);
        let rest = rest.and_then(|rest| rest.strip_prefix(", revision "));
        let before = rest.and_then(|rest| rest.split_once(": "));
        before.is_some_and(|(_, before)| before == leads)
    }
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

    /// What a choice of editions of this source is to be made by. There is nothing
    /// before the release is there as it is going to be, which is as it is for a
    /// source that is off.
    fn basis(&self, source: &dyn CreditSource, album: &Matched, there: &Stored) -> Option<Basis> {
        let of_release = self.of_release(&album.to)?;
        let release = there.asked.get(&subject(of_release, &album.to));
        let release = release.filter(|release| release.is_found)?;
        let is_settled =
            self.off.contains(key_of(of_release)) || is_current(of_release, &album.to, there);
        let editions = version_of(source.credit_description());
        is_settled.then(|| {
            let (first, second) = (key_of(of_release), key_of(source));
            Basis {
                readers: format!("{first} {}, {second} {editions}", release.version),
                rev: release.rev,
            }
        })
    }

    /// Whether an album's choice of this source was made on this basis, and is
    /// whole.
    fn is_chosen(
        &self,
        source: &dyn CreditSource,
        album: &Matched,
        there: &Stored,
        basis: Option<&Basis>,
    ) -> bool {
        let choice = album.choices.get(key_of(source));
        let is_of = |choice| basis.is_some_and(|basis| basis.is_of(choice));
        choice.is_some_and(is_of) && is_whole(source, album, there)
    }

    /// Whether anything about this album is yet to be asked of a source, and can
    /// be. Which editions there are is told by the release, so there are none to
    /// choose from while nothing of it could be read.
    fn is_left(&self, source: &dyn CreditSource, album: &Matched, there: &Stored) -> bool {
        if self.off.contains(key_of(source)) {
            return false;
        }
        if gives_editions(source) {
            let basis = self.basis(source, album, there);
            return basis.is_some() && !self.is_chosen(source, album, there, basis.as_ref());
        }
        let of_release = self.of_release(&album.to).map(key_of);
        of_release == Some(key_of(source)) && !is_current(source, &album.to, there)
    }
}

/// What the task shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Crediting {
    pub(crate) handover: Handover,
    /// How often it was woken. A job reads the library again once this has
    /// changed.
    wakes: watch::Sender<u64>,
    /// Artwork goes by it too: a service that is down is down for both.
    pub(crate) trouble: Mutex<Trouble>,
    /// What is stored and turned out to be damaged. It counts as never asked for.
    damaged: Mutex<BTreeSet<Subject>>,
    /// The choices, by match and source, that a page found not to hold. They are
    /// made again.
    refuted: Mutex<BTreeSet<(Identifier, String)>>,
    /// The match of the album that somebody looked at last, for as long as
    /// there is anything to ask about it.
    looked_at: Mutex<Option<Identifier>>,
    known: Mutex<Known>,
}

/// What clients know.
#[derive(Debug, Default)]
struct Known {
    /// Of each album, once the task has looked at them.
    answers: Option<BTreeMap<Identifier, Answer>>,
    /// When they were last told that any is another.
    told_at: Option<Instant>,
}

/// What an album's answer is made from: the revision of what is stored of it,
/// and how far each service is.
type Answer = (i64, Vec<CreditState>);

impl Crediting {
    /// Has what is left to ask about the album that is matched to this release
    /// asked first.
    pub(crate) fn look_at(&self, to: Identifier) {
        let before = lock(&self.looked_at).replace(to.clone());
        if before != Some(to) {
            self.wake();
        }
    }

    /// Has the task look at whether there is anything to do.
    pub(crate) fn wake(&self) {
        self.wakes.send_modify(|wakes| *wakes += 1);
        self.handover.wake.notify_one();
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

/// What kept the services from being asked, in this run of the server. It is
/// all that tells whether one may be asked now, from one job to the next.
#[derive(Debug, Default)]
pub(crate) struct Trouble {
    /// When a service last failed about an album. It is asked again an hour
    /// later, after those that did not fail, so that albums that always fail
    /// keep no other waiting.
    failed: BTreeMap<(Key, Identifier), Instant>,
    /// The albums that a job left unfinished as a service asked for a rest. What is
    /// left of them is no new work, however often it asks for another.
    deferred: BTreeSet<Identifier>,
    /// How many requests in a row each service gave no usable answer to.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    unanswered: BTreeMap<Key, u32>,
    /// Until when a service is left alone that answered none of five in a row.
    pub(crate) rests: BTreeMap<Key, Instant>,
    /// A provider cooldown applies independently of the hub circuit.
    pub(crate) provider: BTreeMap<Key, Instant>,
    pub(crate) pauses: ritornel_engine::provider_state::Pauses,
    /// Those that were left alone and have given no usable answer since.
    out: BTreeSet<Key>,
    /// Those that refused the listener's credential. It is read when the server
    /// starts, so nothing is asked with it again before that.
    pub(crate) denied: BTreeSet<Key>,
}

fn token_refusal(error: &SourceError) -> String {
    format!("{error}: its token is not used again until the server restarts")
}

impl Trouble {
    /// The hub can stop requests independently of a provider's quota.
    pub(crate) fn hub_opens(&self, now: Instant, service: &str) -> Option<Instant> {
        if self.pauses.contains(service) || self.denied.contains(service) {
            return None;
        }
        Some(self.rests.get(service).copied().unwrap_or(now).max(now))
    }

    /// Leave short waits to the gate. A longer one frees the worker for other services.
    pub(crate) fn opens(&self, now: Instant, service: &str) -> Option<Instant> {
        let hub = self.hub_opens(now, service)?;
        Some(hub.max(self.provider_wait(now, service).unwrap_or(now)))
    }

    pub(crate) fn provider_wait(&self, now: Instant, service: &str) -> Option<Instant> {
        self.provider
            .get(service)
            .copied()
            .filter(|at| *at > now + ritornel_source::LISTENER_WAITS)
    }

    /// The same for what it is to be asked about one album.
    fn opens_for(&self, now: Instant, service: Key, album: &Identifier) -> Option<Instant> {
        let failed = self.failed.get(&(service, album.clone()));
        let again = failed.map(|at| *at + RETRY_AFTER);
        Some(self.opens(now, service)?.max(again.unwrap_or(now)))
    }

    /// Counts what came of a request, which may be that the service refuses the
    /// listener's credential. Says why the service is left alone from here on, if
    /// it is.
    #[cfg(any(feature = "musicbrainz", feature = "itunes"))]
    fn count(
        &mut self,
        service: Key,
        is_refusal: bool,
        error: Option<&SourceError>,
    ) -> Option<String> {
        let unanswered = self.unanswered.entry(service).or_default();
        let Some(error) = error else {
            *unanswered = 0;
            self.out.remove(service);
            return None;
        };
        if is_refusal {
            self.denied.insert(service);
            return Some(token_refusal(error));
        }
        *unanswered += 1;
        if *unanswered < crate::lookup_job::UNANSWERED_IN_A_ROW {
            return None;
        }
        *unanswered = 0;
        self.rests.insert(service, Instant::now() + RETRY_AFTER);
        self.out.insert(service);
        Some(error.to_string())
    }
}

/// Counts what came of a request to a service, as [`Trouble`] does, and tells
/// clients when the service is left alone from here on, and when no longer. Says
/// why, if it is.
#[cfg(any(feature = "musicbrainz", feature = "itunes"))]
pub(crate) fn note_answer(
    core: &Core,
    service: Key,
    is_refusal: bool,
    error: Option<&SourceError>,
) -> Option<String> {
    let (outage, rests_until) = {
        let mut trouble = lock(&core.crediting().trouble);
        let outage = trouble.count(service, is_refusal, error);
        // A refused token leaves the time of an earlier rest, which is over.
        let rest = trouble.rests.get(service).copied();
        (outage, rest.filter(|until| *until > Instant::now()))
    };
    if outage.is_some() {
        core.lookups_changed();
        if let Some(until) = rests_until {
            core.lookup_hints().rests_until(until);
        }
    }
    outage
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
    trouble: MutexGuard<'a, Trouble>,
    /// What is stored about each release, whoever said it, for one that no
    /// service is asked about any more.
    by_id: OnceCell<BTreeMap<&'a Identifier, &'a Asked>>,
}

impl<'a> Glance<'a> {
    pub(crate) fn new(core: &'a Core, there: &'a Stored) -> Self {
        Self {
            services: core.services.providers.credits.as_ref(),
            there,
            now: Instant::now(),
            trouble: lock(&core.crediting().trouble),
            by_id: OnceCell::new(),
        }
    }

    /// Whatever was asked about a release while there was a service to ask.
    fn asked_once(&self, release: &Identifier) -> Option<&'a Asked> {
        let by_id = self.by_id.get_or_init(|| {
            let mut by_id = BTreeMap::new();
            for (of, asked) in &self.there.asked {
                by_id.entry(&of.id).or_insert(asked);
            }
            by_id
        });
        by_id.get(release).copied()
    }

    /// Whether a source may be asked about an album. `without` is what it is when
    /// there is no such source to ask.
    fn reach(
        &self,
        key: &str,
        source: Option<&dyn CreditSource>,
        album: &Matched,
        without: Reach,
    ) -> Reach {
        match (self.services, source) {
            (None, _) => Reach::Off,
            (Some(services), _) if services.off.contains(key) => Reach::Off,
            (_, None) => without,
            (_, Some(source)) => {
                let opens = self.trouble.opens_for(self.now, key_of(source), &album.to);
                match opens {
                    None if self.trouble.pauses.contains(key) => Reach::Paused,
                    None => Reach::Refused,
                    Some(at) if at > self.now => Reach::Later,
                    Some(_) => Reach::Now,
                }
            }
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
        let is_release_left = services.zip(of_release);
        let is_release_left = is_release_left
            .is_some_and(|(services, source)| services.is_left(source, album, there));
        let editions = editions.iter().map(|key| {
            let source = services.and_then(|services| services.by_key(key));
            // Nothing is left to ask about an album that no release is known of.
            let asked = services.zip(source).filter(|_| of_release.is_some());
            let is_left = asked.is_some_and(|(services, source)| {
                let basis = services.basis(source, album, there);
                let is_chosen = services.is_chosen(source, album, there, basis.as_ref());
                !services.off.contains(*key) && !is_chosen
            });
            Side {
                word: word_of_editions(key).unwrap_or(Word::None),
                is_left,
                reach: self.reach(key, source, album, Reach::NoToken),
            }
        });
        let key_of_release = of_release.map(key_of).unwrap_or_default();
        AlbumProgress {
            editions: editions.collect(),
            releases: Side {
                word: word_of_release.map_or(Word::None, |of| word_of([of])),
                is_left: is_release_left,
                reach: self.reach(key_of_release, of_release, album, Reach::Now),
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
/// task goes by, and opens no document.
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
    let mut rests = glance.trouble.rests.clone();
    for (&key, &until) in &glance.trouble.provider {
        let at = rests.entry(key).or_insert(until);
        *at = (*at).max(until);
    }
    rests.retain(|_, until| *until > glance.now);
    Ok(Tally {
        albums,
        services: services.collect(),
        denied: glance.trouble.denied.clone(),
        rests,
    })
}

/// Tells clients when any album's answer is another than they know, or this
/// one's. That is at once for the one that somebody looks at, and otherwise half
/// a minute after the last time at the soonest: it gives the time when to look
/// again, if there is anything to tell then.
fn tell(
    core: &Core,
    library: &LibraryStore,
    only: Option<&Identifier>,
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
            return Ok(None);
        }
        (Some(before), Some(only)) => before.get(only) != answers.get(only),
        (Some(before), None) => *before != answers,
    };
    if !is_new {
        return Ok(None);
    }
    let now = Instant::now();
    let may_at = known.told_at.map(|at| at + TELL_EVERY);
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

/// What is left to fetch.
#[derive(Debug, Default)]
struct Left {
    /// The albums to ask about now, in order: the one that somebody looks at,
    /// and then all of one source before any of the next. Those without a cover go
    /// before the others of a source of editions, which come with pictures. There is
    /// none of a source that is left alone.
    now: Vec<(Arc<dyn CreditSource>, Matched)>,
    /// Whether any of it is new work, which a job is made for. What failed and
    /// what a service is asked that was left alone is only tried again, until it
    /// gives a usable answer.
    is_new: bool,
    /// When there is more to ask, if nothing changes.
    again: Option<Instant>,
}

impl Left {
    /// When something is asked next by itself, with no job before `hold` is over.
    /// `hold` alone is no reason to ask.
    fn asks_at(&self, hold: Option<Instant>) -> Option<Instant> {
        if self.now.is_empty() {
            self.again
                .map(|again| hold.map_or(again, |hold| again.max(hold)))
        } else {
            hold.or(self.again)
        }
    }
}

/// Works out what is left to fetch.
fn left(core: &Core, library: &LibraryStore) -> Result<(Left, Stored), Error> {
    let Some(services) = &core.services.providers.credits else {
        return Ok(Default::default());
    };
    let looked_at = lock(&core.crediting().looked_at).clone();
    let (credited, stored) = read(core, library)?;
    let Credited {
        albums, artless, ..
    } = credited;
    let mut trouble = lock(&core.crediting().trouble);
    let mut left = Left::default();
    let mut unfinished = BTreeSet::new();
    let now = Instant::now();
    for source in &services.sources {
        let first = left.now.len();
        let key = key_of(&**source);
        for album in &albums {
            if !services.is_left(&**source, album, &stored) {
                continue;
            }
            unfinished.insert(&album.to);
            match trouble.opens_for(now, key, &album.to) {
                Some(at) if at <= now => {
                    left.is_new |= !trouble.out.contains(key)
                        && !trouble.deferred.contains(&album.to)
                        && !trouble.failed.contains_key(&(key, album.to.clone()));
                    left.now.push((Arc::clone(source), album.clone()));
                }
                Some(at) => left.again = Some(left.again.map_or(at, |again| again.min(at))),
                None => {}
            }
        }
        // Stable, so the most played come first among those that are alike.
        let has_pictures = gives_editions(&**source);
        if let Some(of_source) = left.now.get_mut(first..) {
            of_source.sort_by_key(|(_, album)| {
                let failed = trouble.failed.get(&(key, album.to.clone()));
                let is_covered = has_pictures && !artless.contains(&album.to);
                (failed.is_some(), is_covered, failed.copied())
            });
        }
    }
    trouble.deferred.retain(|album| unfinished.contains(album));
    let is_looked_at = |album: &Matched| looked_at.as_ref() == Some(&album.to);
    left.now.sort_by_key(|(_, album)| !is_looked_at(album));
    // It keeps the others waiting only while there is something to ask.
    if !left.now.iter().any(|(_, album)| is_looked_at(album)) {
        let mut slot = lock(&core.crediting().looked_at);
        if *slot == looked_at {
            *slot = None;
        }
    }
    Ok((left, stored))
}

/// Runs until the server stops.
pub(crate) async fn run(core: Arc<Core>) {
    let mut stop = core.shutdown_signal();
    // No job is started before then: one was cancelled, or the library could
    // not be read.
    let mut hold: Option<Instant> = None;
    while !*stop.borrow() {
        if let Some((job, shutdown)) = core.crediting().handover.take() {
            hold = run_job(&core, job, shutdown).await;
            continue;
        }
        hold = hold.filter(|at| *at > Instant::now());
        let handover = &core.crediting().handover;
        let (again, asks_at) = match core.run_in_flight(move |core| look(core, hold)).await {
            Some(Ok(Next::TryAgain)) => {
                handover.does(&core, Doing::Asking);
                hold = try_again(&core).await;
                continue;
            }
            Some(Ok(Next::Look { again, asks_at })) => (again, asks_at),
            failed => {
                if let Some(Err(error)) = failed {
                    warn!(%error, "credits cannot be fetched now");
                }
                hold = hold.or(Some(Instant::now() + RETRY_AFTER));
                (hold, hold)
            }
        };
        handover.does(&core, asks_at);
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            () = core.crediting().handover.wake.notified() => {}
            () = tokio::time::sleep_until(again.unwrap_or_else(Instant::now)),
                if again.is_some() => {}
        }
    }
}

/// What the task does next.
enum Next {
    /// Look again at this time, or once it is woken.
    Look {
        again: Option<Instant>,
        /// When that is to ask something, and not only to tell clients what has
        /// changed.
        asks_at: Option<Instant>,
    },
    /// Try again what failed, without a job.
    TryAgain,
}

/// Tells clients what has changed, and looks at what there is to fetch now.
/// Starts a job if any of it is new. Nothing is fetched before `hold` is over.
fn look(core: &Core, hold: Option<Instant>) -> Result<Next, Error> {
    let nothing = Next::Look {
        again: None,
        asks_at: None,
    };
    if core.services.providers.credits.is_none() {
        return Ok(nothing);
    }
    let found = core.with_library(|_, library| {
        let tell_at = tell(core, library, None)?;
        Ok::<_, Error>((tell_at, left(core, library)?.0))
    });
    let Some((tell_at, left)) = found.transpose()? else {
        return Ok(nothing);
    };
    if hold.is_none() && left.is_new {
        start_job(core, JOB)?;
    } else if hold.is_none() && !left.now.is_empty() {
        return Ok(Next::TryAgain);
    }
    let times = left.again.into_iter().chain(hold).chain(tell_at);
    Ok(Next::Look {
        again: times.min(),
        asks_at: left.asks_at(hold),
    })
}

/// Tries again what failed. An outage that lasts would otherwise leave a job for
/// each hour. Returns until when nothing else is to start.
async fn try_again(core: &Arc<Core>) -> Option<Instant> {
    let services = core.services.providers.credits.clone()?;
    let (end, pass) = carried(Pass::new(core, None, services).run()).await;
    if let Some(why) = pass.and_then(|pass| pass.outage) {
        warn!(error = %why, "credits could not all be fetched");
    }
    match end {
        End::Failed(why) => warn!(error = %why, "credits cannot be fetched now"),
        _ => return None,
    }
    Some(Instant::now() + RETRY_AFTER)
}

/// Runs a claimed job to its end. Returns until when no other is to start.
async fn run_job(core: &Arc<Core>, job: Job, shutdown: Arc<AtomicBool>) -> Option<Instant> {
    let cancel = cancel_of(core, job.id, shutdown).await?;
    // What comes after the job is known once the library is looked at again.
    core.crediting().handover.does_after_job(Doing::Nothing);
    let mut failed = Vec::new();
    let end = match (cancel, core.services.providers.credits.clone()) {
        (Err(failed), _) => End::Failed(failed.to_string()),
        // A run that had lookups on left it.
        (_, None) => End::Cancelled,
        (Ok(cancel), Some(services)) => {
            let pass = Pass::new(core, Some((job.id, cancel)), services);
            match carried(pass.run()).await {
                (End::Done, Some(pass)) => {
                    failed = pass.failed;
                    let end = pass.outage.map_or(End::Done, End::Failed);
                    finish(core, (job.id, job.public_id), end, failed).await;
                    // What failed says itself when it is tried again.
                    return None;
                }
                (end, pass) => {
                    failed = pass.map(|pass| pass.failed).unwrap_or_default();
                    end
                }
            }
        }
    };
    finish(core, (job.id, job.public_id), end, failed).await;
    Some(Instant::now() + RETRY_AFTER)
}

/// Why something was not fetched.
enum Cut {
    /// The job is to end.
    Ends(End),
    /// The service failed.
    Failed(SourceError),
    /// It is not to be asked now: the service is left alone, no album is
    /// matched to the release any more, or another goes first.
    Later,
}

impl From<End> for Cut {
    fn from(end: End) -> Self {
        Self::Ends(end)
    }
}

/// One job, or one try without a job.
struct Pass {
    running: Running,
    services: CreditServices,
    there: Stored,
    /// Tells when the task was woken since the matches were last looked at.
    wakes: watch::Receiver<u64>,
    /// When it was last looked whether there is anything to tell, or this began.
    told_at: Instant,
    /// What to list of what failed or could not be read: the last of each album.
    failed: Vec<(String, &'static str, String)>,
    /// Why a service was left alone.
    outage: Option<String>,
}

impl Pass {
    fn new(core: &Arc<Core>, job: Option<(i64, JobCancel)>, services: CreditServices) -> Self {
        Self {
            running: Running {
                core: Arc::clone(core),
                job,
                progress: Progress::default(),
            },
            services,
            there: Stored::default(),
            wakes: core.crediting().wakes.subscribe(),
            told_at: Instant::now(),
            failed: Vec::new(),
            outage: None,
        }
    }

    async fn run(mut self) -> (End, Self) {
        let end = self.fetch_all().await.err().unwrap_or(End::Done);
        (end, self)
    }

    fn trouble(&self) -> std::sync::MutexGuard<'_, Trouble> {
        lock(&self.running.core.crediting().trouble)
    }

    /// The match of the album that somebody looks at.
    fn looked_at(&self) -> Option<Identifier> {
        lock(&self.running.core.crediting().looked_at).clone()
    }

    /// Tells clients when credits have changed, or when this album's have.
    async fn tell(&mut self, only: Option<Identifier>) -> Result<(), End> {
        self.told_at = Instant::now();
        let tell = move |core: &Core, library: &LibraryStore| tell(core, library, only.as_ref());
        self.running.library(tell).await.map(drop)
    }

    /// Whether a source may be asked now.
    fn is_open(&self, source: &dyn CreditSource) -> bool {
        let now = Instant::now();
        self.trouble().opens(now, key_of(source)) == Some(now)
    }

    /// Fetches all that can be asked for now, and errs with what ended it before
    /// that. What a service is left alone for is another job's, once it may be
    /// asked again.
    async fn fetch_all(&mut self) -> Result<(), End> {
        loop {
            let woken = *self.wakes.borrow_and_update();
            let (mut left, there) = self.running.library(left).await?;
            self.there = there;
            let progress = &mut self.running.progress;
            progress.total = Some(progress.done + left.now.len() as i64);
            self.running.save_progress().await?;
            // What is new is a job's.
            let is_over = self.running.job.is_none() && left.is_new;
            let first = left.now.first().map(|(source, _)| key_of(&**source));
            let Some(first) = first.filter(|_| !is_over) else {
                return Ok(());
            };
            let was_out = self.trouble().out.contains(first);
            // What a release says opens its editions, so it is all read again
            // before another source is asked.
            left.now.retain(|(source, _)| key_of(&**source) == first);
            for (source, album) in &left.now {
                if !self.is_open(&**source) || *self.wakes.borrow() != woken {
                    break;
                }
                self.fetch(&**source, album).await?;
                if self.looked_at().as_ref() == Some(&album.to) {
                    // Whoever looks at it is told at once, and its editions go
                    // before what is left of the other albums.
                    self.tell(Some(album.to.clone())).await?;
                    break;
                }
                if self.told_at.elapsed() >= TELL_EVERY {
                    self.tell(None).await?;
                }
                if was_out && !self.trouble().out.contains(first) {
                    break;
                }
            }
            // What a cooldown leaves of these is no new work when it ends. What an
            // outage or a pause leaves has a job once the service answers again, also
            // where its first answer begins a cooldown.
            let mut trouble = self.trouble();
            let now = Instant::now();
            if !was_out
                && !trouble.out.contains(first)
                && trouble.hub_opens(now, first).is_some()
                && trouble.provider_wait(now, first).is_some()
            {
                let cut_off = left.now.into_iter().map(|(_, album)| album.to);
                trouble.deferred.extend(cut_off);
            }
        }
    }

    /// Asks a source all that it is to be asked about one album.
    async fn fetch(&mut self, source: &dyn CreditSource, album: &Matched) -> Result<(), End> {
        let mut to_list = Vec::new();
        let fetched = if gives_editions(source) {
            self.fetch_editions(source, album, &mut to_list).await
        } else {
            self.ask_about(source, album, &album.to, &mut to_list).await
        };
        let key = (key_of(source), album.to.clone());
        let is_over = match fetched {
            Err(Cut::Ends(end)) => return Err(end),
            Err(Cut::Later) => false,
            Ok(()) => {
                self.trouble().failed.remove(&key);
                true
            }
            Err(Cut::Failed(error)) => {
                debug!(release = %album.release, %error, "credits were not fetched");
                self.trouble().failed.insert(key, Instant::now());
                to_list.push(error.to_string());
                true
            }
        };
        // What is stored of it is no change of the library.
        if is_over {
            self.running.core.lookup_hints().counted();
        }
        if let Some(why) = to_list.pop() {
            let release = ReleaseId::from(album.release).to_string();
            let title = album.title.as_deref().unwrap_or_default();
            self.failed.retain(|(of, ..)| *of != release);
            self.failed
                .push((release, "failed", format!("{title}: {why}")));
        }
        self.running.progress.failed = self.failed.len() as i64;
        self.running.progress.done += i64::from(is_over);
        self.running.save_progress().await
    }

    /// Chooses the editions of a source to take an album's credits from, and asks
    /// about each. The choice is stored only then, and the one before stands
    /// until it is, but for what turns out to be another album. So the page never
    /// loses what it has to one that is not all in.
    async fn fetch_editions(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        unread: &mut Vec<String>,
    ) -> Result<(), Cut> {
        let services = self.services.clone();
        let Some(of_release) = services.of_release(&album.to) else {
            return Ok(());
        };
        // It is there, or this would not be asked for.
        let Some(release) = self.stored(of_release, &album.to).await? else {
            return Ok(());
        };
        let Some(basis) = services.basis(source, album, &self.there) else {
            return Ok(());
        };
        let leads = leads(source, &release);
        let mut before = album.choices.get(key_of(source)).cloned();
        // What is asked for again may lead elsewhere. That is stored first, as
        // nothing tells once the document is there and the rest has failed.
        if let Some(before) = &mut before
            && !is_whole(source, album, &self.there)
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
            self.ask_about(source, album, &link, unread).await?;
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
            basis.is_like(before, &leads) && (first.is_none() || first == before.documents.first())
        });
        let before = before.map(|of| of.documents).unwrap_or_default();
        let editions = if is_as_before {
            before
        } else {
            // Every release that is asked about counts for the eight.
            let most = MOST_EDITIONS - of_no_use;
            let first = linked.same.as_ref().map(|(link, _)| link.clone());
            let others = if most > usize::from(first.is_some()) {
                self.others_of(source, album, &release, &linked, before, unread)
                    .await?
            } else {
                Vec::new()
            };
            let others = others.into_iter().filter(|id| !examined.contains(id));
            first.into_iter().chain(others).take(most).collect()
        };
        for id in &editions {
            self.ask_about(source, album, id, unread).await?;
        }
        let choice = Choice {
            documents: self.without_others(source, editions, &linked).await?,
            linked: linked.same.map(|(link, _)| link),
            basis: basis.with(&leads),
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
        self.running.library(without).await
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
        self.running.library(store).await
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
        unread: &mut Vec<String>,
    ) -> Result<Vec<Identifier>, Cut> {
        let linked = linked.same.as_ref().map(|(_, there)| there);
        let like = linked.map_or(&release.pressing, |of| &of.pressing);
        let of_album = source.editions();
        let is_album = |id: &&ExternalId| of_album.is_some_and(|of| id.scheme == of.album_scheme());
        let master = linked.and_then(|of| of.album.as_ref());
        let Some(master) = master.or_else(|| release.links.iter().find(is_album)) else {
            return Ok(Vec::new());
        };
        let listed = self.list(source, album, master, unread).await?;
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
        unread: &mut Vec<String>,
    ) -> Result<Option<Vec<Edition>>, Cut> {
        let id = identifier(master);
        let (Some(lister), false) = (source.editions(), is_current(source, &id, &self.there))
        else {
            return Ok(None);
        };
        let listed = lister.editions_of(master, self.priority(album));
        let said = match self.request(source, album, listed).await {
            Ok(Some(editions)) => return Ok(Some(editions)),
            Ok(None) => Said::Absent,
            Err(Cut::Failed(error)) if error.is_unreadable() => {
                unread.push(format!("{error} ({} {})", id.scheme, id.value));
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
        unread: &mut Vec<String>,
    ) -> Result<(), Cut> {
        if is_current(source, id, &self.there) {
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
                unread.push(format!("{error} ({} {})", id.scheme, id.value));
                vec![document(source, id, Said::Unreadable)]
            }
            Err(cut) => return Err(cut),
        };
        // It may come under another ID too. What this reader was told by that
        // one stays, as a link may have been tested by it.
        let said = said.into_iter();
        let said = said.filter(|of| of.of.id == *id || !is_current(source, &of.of.id, &self.there));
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

    /// Asks a source something about an album, for as long as the job goes on and
    /// the album is matched to its release. That may take several requests. What
    /// is under way when either ends is dropped, and no other is sent.
    async fn request<T>(
        &mut self,
        source: &dyn CreditSource,
        album: &Matched,
        said: impl Future<Output = Result<T, SourceError>>,
    ) -> Result<T, Cut> {
        // What is under way is finished before another album goes first.
        let is_first = self.looked_at().is_none_or(|of| of == album.to);
        if !self.is_open(source) || !is_first {
            return Err(Cut::Later);
        }
        let mut said = pin!(said);
        let said = loop {
            tokio::select! {
                // What may end it is looked at first, each time this goes on.
                biased;
                end = self.running.stopped() => return Err(end.into()),
                Ok(()) = self.wakes.changed() => {}
                said = &mut said => break said,
            }
            // A match has changed. It waits until it is known whether this one
            // has.
            let to = album.to.clone();
            let is_matched = move |_: &Core, library: &LibraryStore| library.is_matched_to(&to);
            if !self.running.library(is_matched).await? {
                return Err(Cut::Later);
            }
        };
        if let Err(error) = &said {
            let now = Instant::now();
            let opens = self.trouble().hub_opens(now, key_of(source));
            if opens.is_some_and(|at| at > now) {
                self.outage = Some(error.to_string());
            }
            if error.is_held() {
                return Err(Cut::Later);
            }
            let providers = &self.running.core.services.providers;
            if error.is_denied() && providers.takes_token(key_of(source)) {
                self.outage = Some(token_refusal(error));
                return Err(Cut::Later);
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
        match self.running.library(read).await? {
            (_, true) => Err(Cut::Later),
            (credits, false) => Ok(credits),
        }
    }

    async fn store(&mut self, documents: Vec<Document>) -> Result<(), End> {
        for document in &documents {
            let was_found = self.there.asked.get(&document.of);
            let was_found = was_found.is_some_and(|of| of.is_found);
            let asked = Asked {
                version: document.version,
                is_found: was_found || matches!(document.said, Said::Found(_)),
                is_unreadable: !was_found && document.said == Said::Unreadable,
                // The next look at the library tells.
                rev: 0,
            };
            self.there.asked.insert(document.of.clone(), asked);
        }
        let keep = |core: &Core, library: &LibraryStore| {
            let stored: Vec<Subject> = documents.iter().map(|of| of.of.clone()).collect();
            store(library, documents)?;
            // A release can identify an artist before the next credits event is due.
            if stored.iter().any(Subject::is_musicbrainz_release) {
                core.artwork().wake();
                core.lookup_hints().counted();
            }
            let mut damaged = lock(&core.crediting().damaged);
            damaged.retain(|of| !stored.contains(of));
            Ok(())
        };
        self.running.library(keep).await
    }
}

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
