//! Finds a cover for each album that has no art of its own, in the background,
//! and has it show. See "How covers are fetched" in docs/internals/artwork.md.
//!
//! One task does it all, beside those that identify albums and fetch credits. It
//! has no job: what is left to do is worked out from the library each time, each
//! answer is stored as it comes, and `lookups.status` says how far it is.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::{ArtworkKind, ArtworkKindProgress, ArtworkState, ArtworkStateCount};
use ritornel_engine::artwork::{
    AlbumCoverInput, Answer, AskedBy, At, CoverAnswer, CoverKey, CoverOffer, CoverPolicy,
    CoverRecord, LinkedRelease, MatchedAlbum, NextStep, OfferId, Picture, StoredAnswer, cover_keys,
    kept_keys, stored_offers,
};
use ritornel_engine::covers::{CoverError, FetchedPicture};
use ritornel_engine::credit_sources::{Credited, Matched, Stored, Subject, credits_in};
use ritornel_engine::{Error, Id, LibraryStore, ServerStore};
use ritornel_source::{Download, Error as SourceError, PictureSource, Priority, ReleaseCredits};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::covers::{ArtworkRun, cover_sources};
use crate::crediting::{note_answer, read, turn};
use crate::dispatch::{Core, lock, stopped};
use crate::lookup_job::{Doing, Handover, RETRY_AFTER};
use crate::{ConfigError, Lookups};

/// Who is asked for covers, and in which order.
#[derive(Debug, Clone)]
pub(crate) struct CoverServices {
    sources: Vec<Arc<dyn PictureSource>>,
    policy: CoverPolicy,
}

impl CoverServices {
    /// Those that the settings allow. `discogs` is the one that credits are fetched
    /// through. `None` when nobody may be asked.
    pub(crate) fn new(
        lookups: Lookups,
        run: &ArtworkRun,
        discogs: Option<Arc<dyn PictureSource>>,
    ) -> Result<Option<Self>, ConfigError> {
        let policy = run.policy()?;
        let sources = cover_sources(lookups, run, discogs).unwrap_or_else(|error| {
            warn!(%error, "nobody can be asked for covers");
            Vec::new()
        });
        Ok((!sources.is_empty()).then_some(Self { sources, policy }))
    }

    /// Interrupts what is asked of them, and refuses all that comes.
    pub(crate) fn stop(&self) {
        self.sources.iter().for_each(|source| source.stop());
    }

    fn by_key(&self, key: &str) -> Option<&Arc<dyn PictureSource>> {
        let mut sources = self.sources.iter();
        sources.find(|source| source.description().key == key)
    }
}

/// What the task shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Artwork {
    /// Says what the task does. No job is ever handed over by it.
    pub(crate) handover: Handover,
    /// How often it was woken.
    wakes: watch::Sender<u64>,
    /// Tells when another cover shows for any album.
    shown: watch::Sender<()>,
    /// The release that somebody looked at last.
    looked_at: Mutex<Option<Id>>,
    /// When a key of a release last failed, or its picture was downloaded. Neither
    /// is tried again within the hour, so that a picture that cannot be kept is
    /// not downloaded over and over.
    tried: Mutex<HashMap<(Id, AskedBy), Instant>>,
    /// What is stored of releases at services, by the revision it was read at.
    read: Mutex<BTreeMap<Subject, Kept>>,
}

/// A stored release, or that it cannot be read, and the revision of what was read.
type Kept = (i64, Option<Arc<ReleaseCredits>>);

impl Artwork {
    /// Has the cover of this release looked for first.
    pub(crate) fn look_at(&self, release: Id) {
        if lock(&self.looked_at).replace(release) != Some(release) {
            self.wake();
        }
    }

    /// Has the task look at whether there is anything to do.
    pub(crate) fn wake(&self) {
        self.wakes.send_modify(|wakes| *wakes += 1);
    }

    /// Says that the cover that shows for an album is another than before.
    pub(crate) fn shows_another(&self) {
        self.shown.send_replace(());
    }
}

/// An album that a cover is wanted for.
#[derive(Debug)]
struct Album {
    record: CoverRecord,
    /// What is stored of the release that it is matched to.
    release: Option<Arc<ReleaseCredits>>,
    /// The releases that this one links to.
    linked: Vec<LinkedRelease>,
    /// Whether it is still to be found out which album it is.
    is_unidentified: bool,
}

/// What is to be done next for an album.
#[derive(Debug)]
enum Step {
    /// Ask a source by this key.
    Ask(CoverKey),
    /// Store what a source told of with a release's credits.
    Keep(CoverKey),
    /// Download this picture.
    Download(CoverKey, CoverOffer),
    /// Have this one show, which is stored.
    Show(OfferId),
    /// Have what shows show no longer: it was found by what the album is not any
    /// more.
    Hide((String, String)),
}

/// What is next for an album.
#[derive(Debug)]
enum Next {
    /// This can be done now.
    Do(Box<Step>),
    /// The service whose turn it is can be asked then.
    Until(Instant),
    /// It is identified first, as its match is what to go by, and its names are
    /// sent to nobody that a match would keep them from.
    Identify,
    /// There is nothing left. A source that had nothing is asked again at this
    /// time, in Unix milliseconds.
    Nothing(Option<i64>),
}

/// How far an album is.
#[derive(Debug)]
struct Outlook {
    state: ArtworkState,
    next: Next,
}

impl Album {
    fn input(&self) -> AlbumCoverInput<'_> {
        let of = &self.record.of;
        AlbumCoverInput {
            artist: &of.artist,
            title: &of.title,
            matched: of.matched.to().map(|_| MatchedAlbum {
                edition: of.matched.edition.as_ref(),
                album: of.matched.album.as_ref(),
                release: self.release.as_deref(),
                linked: &self.linked,
            }),
        }
    }

    fn stored(&self, by: &AskedBy) -> Option<&StoredAnswer> {
        self.record.answers.iter().find(|answer| answer.by == *by)
    }

    /// Whether what shows was found by what the album still is.
    fn shows_its_own(&self, shown: &(String, String)) -> bool {
        let input = self.input();
        let mut answers = self.record.answers.iter();
        answers.any(|answer| {
            let mut offers = answer.offers.iter();
            answer.by.source == shown.0
                && offers.any(|(offer, picture)| {
                    offer.reference == shown.1 && *picture == Picture::Stored
                })
                && input.still_has(&answer.by)
        })
    }

    /// What is known by a key, where it was last `tried` within the hour or not.
    fn answer(&self, key: &CoverKey, is_tried: bool, now_ms: i64) -> Answer {
        let answer = match self.stored(&key.asked_by()) {
            None => key.first_answer(now_ms),
            Some(stored) if stored.offers.is_empty() => Answer::NotThere {
                at_ms: stored.asked_at_ms,
            },
            Some(stored) => {
                let pictures = stored.offers.iter().map(|(_, picture)| *picture);
                Answer::There(pictures.collect())
            }
        };
        match answer {
            Answer::There(mut pictures) if is_tried => {
                let waiting = pictures.iter_mut();
                let waiting = waiting.filter(|of| **of == Picture::Pending);
                waiting.for_each(|of| *of = Picture::NotNow);
                Answer::There(pictures)
            }
            _ if is_tried => Answer::NotNow,
            answer => answer,
        }
    }

    /// What is left of what is known by a key that nobody is asked by now: the
    /// pictures that are stored. No other can be had.
    fn kept(&self, key: &CoverKey) -> Answer {
        let stored = self.stored(&key.asked_by());
        let pictures = stored.into_iter().flat_map(|stored| &stored.offers);
        let pictures = pictures.map(|(_, picture)| match picture {
            Picture::Stored => Picture::Stored,
            Picture::Pending | Picture::Dropped | Picture::NotNow => Picture::Dropped,
        });
        Answer::There(pictures.collect())
    }

    /// How far this album is, by the policy and by what is in the way now.
    fn outlook(&self, core: &Core, services: &CoverServices) -> Outlook {
        let next = self.next(core, services);
        let state = match &next {
            _ if self.record.shown.is_some() => ArtworkState::Fetched,
            Next::Do(_) | Next::Identify => ArtworkState::Waiting,
            Next::Until(_) => ArtworkState::Failed,
            Next::Nothing(_) => ArtworkState::Absent,
        };
        Outlook { state, next }
    }

    fn next(&self, core: &Core, services: &CoverServices) -> Next {
        let (now, now_ms) = (Instant::now(), core.clock_ms());
        let shown = self.record.shown.as_ref();
        if let Some(shown) = shown.filter(|shown| !self.shows_its_own(shown)) {
            return Next::Do(Box::new(Step::Hide(shown.clone())));
        }
        if self.is_unidentified && self.record.of.matched.to().is_none() {
            return Next::Identify;
        }
        // Who refused the listener's token is not asked for anything more.
        let opens: BTreeMap<&str, Instant> = {
            let trouble = lock(&core.crediting().trouble);
            let keys = services.sources.iter().map(|of| of.description().key);
            keys.filter_map(|key| Some((key, trouble.opens(now, key)?)))
                .collect()
        };
        let sources = services.sources.iter();
        let sources = sources.filter(|of| opens.contains_key(of.description().key));
        let sources: Vec<_> = sources.cloned().collect();
        let (input, policy) = (self.input(), &services.policy);
        let mut keys = cover_keys(&input, policy, &sources);
        // The pictures of a linked release are others than they were.
        let is_changed = |key: &&CoverKey| {
            let told = key.told.as_deref().map(stored_offers);
            told.zip(self.stored(&key.asked_by()))
                .is_some_and(|(told, stored)| {
                    !told.iter().eq(stored.offers.iter().map(|(offer, _)| offer))
                })
        };
        if let Some(key) = keys.iter().find(is_changed) {
            return Next::Do(Box::new(Step::Keep(key.clone())));
        }
        let release = self.record.of.release;
        let tried = lock(&core.artwork().tried);
        let again = |key: &CoverKey| {
            let at = tried.get(&(release, key.asked_by()))?;
            Some(*at + RETRY_AFTER).filter(|again| *again > now)
        };
        let known = |key: &CoverKey, answer| ritornel_engine::artwork::Asked {
            key: key.key.clone(),
            answer,
        };
        let asked = keys.iter();
        let asked = asked.map(|key| known(key, self.answer(key, again(key).is_some(), now_ms)));
        let mut asked: Vec<_> = asked.collect();
        // A cover of a service that is not asked any more keeps its place.
        let kept = kept_keys(&input, policy, &keys, &self.record.answers);
        asked.extend(kept.iter().map(|key| known(key, self.kept(key))));
        keys.extend(kept);
        let (key, step) = match policy.next_step(&asked, now_ms) {
            NextStep::Ask(at) => match keys.get(at) {
                Some(key) => (key, Step::Ask(key.clone())),
                None => return Next::Nothing(None),
            },
            NextStep::Download(At { key, offer }) => {
                let Some(key) = keys.get(key) else {
                    return Next::Nothing(None);
                };
                let stored = self.stored(&key.asked_by());
                match stored.and_then(|stored| stored.offers.get(offer)) {
                    Some((offer, _)) => (key, Step::Download(key.clone(), offer.clone())),
                    None => return Next::Do(Box::new(Step::Keep(key.clone()))),
                }
            }
            NextStep::Wait => {
                let again = keys.iter().filter_map(again).min();
                return Next::Until(again.unwrap_or(now + RETRY_AFTER));
            }
            NextStep::Done(at) => {
                let cover = at.and_then(|At { key, offer }| {
                    let by = keys.get(key)?.asked_by();
                    let (offer, _) = self.stored(&by)?.offers.get(offer)?;
                    let reference = offer.reference.clone();
                    Some(OfferId {
                        release,
                        by,
                        reference,
                    })
                });
                let is_shown = |of: &OfferId| {
                    shown.is_some_and(|(source, reference)| {
                        (source, reference) == (&of.by.source, &of.reference)
                    })
                };
                return match cover.filter(|of| !is_shown(of)) {
                    Some(cover) => Next::Do(Box::new(Step::Show(cover))),
                    None => Next::Nothing(policy.asks_again_at(&asked)),
                };
            }
        };
        match opens.get(key.key.source.as_str()) {
            // Nobody is asked in its place.
            Some(at) if *at > now => Next::Until(*at),
            _ => Next::Do(Box::new(step)),
        }
    }
}

/// What is stored of the releases that albums are matched to.
struct Releases<'a> {
    core: &'a Core,
    library: &'a LibraryStore,
    stored: Stored,
    /// The albums, by what they are matched to.
    albums: BTreeMap<ritornel_engine::identification::Identifier, Matched>,
    /// The keys of the sources that have said anything.
    sources: BTreeSet<String>,
    /// Those that are still to be identified. `None` when that is not known: there
    /// was no look yet at which are, or the library has changed since.
    unidentified: Option<BTreeSet<Id>>,
}

impl<'a> Releases<'a> {
    /// These, and the albums that a cover is wanted for.
    fn read(core: &'a Core, library: &'a LibraryStore) -> Result<(Self, Vec<CoverRecord>), Error> {
        let (Credited { albums, .. }, stored) = read(core, library)?;
        let sources = stored.asked.keys().map(|of| of.source.clone()).collect();
        let albums = albums.into_iter().map(|album| (album.to.clone(), album));
        let online = core.services.online.as_ref();
        let pending = online.zip(core.identifying().pending());
        let left = pending.map(|(online, (mark, pending))| {
            let left = library.yet_to_identify((&pending, online.versions()))?;
            Ok::<_, Error>((mark, left))
        });
        let left = left.transpose()?;
        // Read after which albums are left, so that one that is identified meanwhile
        // has its match, and before the mark, so that one that is new is seen to be.
        let wanted = library.covers_wanted()?;
        let mark = library.identification_mark()?;
        let left = left.filter(|(at, _)| Some(*at) == mark);
        let releases = Self {
            unidentified: match online {
                None => Some(BTreeSet::new()),
                Some(_) => left.map(|(_, left)| left),
            },
            core,
            library,
            sources,
            albums: albums.collect(),
            stored,
        };
        Ok((releases, wanted))
    }

    fn album(&self, record: CoverRecord) -> Result<Album, Error> {
        let release = &record.of.release;
        let left = self.unidentified.as_ref();
        let mut album = Album {
            is_unidentified: left.is_none_or(|left| left.contains(release)),
            record,
            release: None,
            linked: Vec::new(),
        };
        let Some(to) = album.record.of.matched.to() else {
            return Ok(album);
        };
        for source in &self.sources {
            let of = Subject {
                source: source.clone(),
                id: to.clone(),
            };
            album.release = album.release.or(self.release(&of)?);
            let matched = self.albums.get(to);
            let choice = matched.and_then(|matched| self.stored.usable(matched, source));
            let Some((choice, link)) = choice.and_then(|of| Some((of, of.linked.clone()?))) else {
                continue;
            };
            let of = Subject {
                source: source.clone(),
                id: link,
            };
            let release = self.release(&of)?;
            let linked = release.and_then(|release| LinkedRelease::of(choice, of, release));
            album.linked.extend(linked);
        }
        Ok(album)
    }

    /// A stored release without its tracks and credits, which no cover is found
    /// by. It is read once for as long as it stays as it is.
    fn release(&self, of: &Subject) -> Result<Option<Arc<ReleaseCredits>>, Error> {
        let Some(asked) = self.stored.asked.get(of).filter(|asked| asked.is_found) else {
            return Ok(None);
        };
        if let Some((rev, release)) = lock(&self.core.artwork().read).get(of)
            && *rev == asked.rev
        {
            return Ok(release.clone());
        }
        let document = self.library.credit_document(of)?;
        let release = document.as_ref().and_then(credits_in).map(|release| {
            Arc::new(ReleaseCredits {
                tracks: Vec::new(),
                credits: Vec::new(),
                links: Vec::new(),
                ..release
            })
        });
        let mut read = lock(&self.core.artwork().read);
        read.insert(of.clone(), (asked.rev, release.clone()));
        Ok(release)
    }
}

/// Every album that a cover is wanted for, in the order that they are looked
/// after, with how far each is.
fn survey(
    core: &Core,
    library: &LibraryStore,
    services: &CoverServices,
) -> Result<Vec<(Album, Outlook)>, Error> {
    let (releases, wanted) = Releases::read(core, library)?;
    let albums = wanted.into_iter().map(|record| {
        let album = releases.album(record)?;
        let outlook = album.outlook(core, services);
        Ok((album, outlook))
    });
    albums.collect()
}

/// Counts the albums by how far each is, for `lookups.status`. It asks nobody and
/// changes nothing that the task goes by.
pub(crate) fn tally(core: &Core, library: &LibraryStore) -> Result<ArtworkKindProgress, Error> {
    let far: Vec<(ArtworkState, bool)> = match &core.services.covers {
        Some(services) => survey(core, library, services)?
            .into_iter()
            .map(|(_, of)| (of.state, !matches!(of.next, Next::Nothing(_))))
            .collect(),
        None => {
            let records = library.covers_wanted()?.into_iter();
            let states = records.map(|of| match of.shown {
                Some(_) => ArtworkState::Fetched,
                None => ArtworkState::LookupsOff,
            });
            states.map(|state| (state, false)).collect()
        }
    };
    let mut states: BTreeMap<ArtworkState, u32> = BTreeMap::new();
    let (mut subjects, mut outstanding) = (0, 0);
    for (state, is_outstanding) in far {
        *states.entry(state).or_default() += 1;
        subjects += 1;
        outstanding += u32::from(is_outstanding);
    }
    let states = states.into_iter();
    Ok(ArtworkKindProgress {
        kind: ArtworkKind::Cover,
        subjects,
        states: states
            .map(|(state, count)| ArtworkStateCount { state, count })
            .collect(),
        outstanding,
    })
}

/// What there is to do.
#[derive(Debug, Default)]
struct Plan {
    /// The albums that something can be done for now, the one that somebody looks
    /// at first.
    now: Vec<Album>,
    /// When a service is to be asked next that is not to be asked now.
    asks_at: Option<Instant>,
    /// When one is asked again that had nothing.
    asks_again: Option<Instant>,
}

/// Works out what there is to do. There is nothing while a scan runs, which has
/// yet to say which albums have art. Its end wakes the task.
fn plan(core: &Core, services: &CoverServices) -> Result<Plan, Error> {
    if core.is_scanning() {
        return Ok(Plan::default());
    }
    let now = Instant::now();
    lock(&core.artwork().tried).retain(|_, at| *at + RETRY_AFTER > now);
    let survey = core.with_library(|_, library| survey(core, library, services));
    let mut plan = Plan::default();
    let mut asks_again_ms: Option<i64> = None;
    for (album, outlook) in survey.transpose()?.unwrap_or_default() {
        match outlook.next {
            Next::Do(_) => plan.now.push(album),
            Next::Until(at) => plan.asks_at = Some(plan.asks_at.map_or(at, |of| of.min(at))),
            Next::Nothing(Some(at)) => {
                asks_again_ms = Some(asks_again_ms.map_or(at, |of| of.min(at)));
            }
            // The task is woken once it is.
            Next::Identify | Next::Nothing(None) => {}
        }
    }
    plan.asks_again = asks_again_ms.map(|at| {
        let ahead = at.saturating_sub(core.clock_ms()).max(0);
        now + Duration::from_millis(ahead.unsigned_abs())
    });
    let looked_at = *lock(&core.artwork().looked_at);
    // Stable, so the others stay in their order.
    let is_other = |album: &Album| Some(album.record.of.release) != looked_at;
    plan.now.sort_by_key(is_other);
    Ok(plan)
}

/// Runs until the server stops, or not at all where nobody may be asked.
pub(crate) async fn run(core: Arc<Core>) {
    let Some(services) = core.services.covers.clone() else {
        return;
    };
    let services = Arc::new(services);
    let mut stop = core.shutdown_signal();
    let mut wakes = core.artwork().wakes.subscribe();
    while !*stop.borrow() {
        wakes.borrow_and_update();
        let planned = {
            let services = Arc::clone(&services);
            core.run_in_flight(move |core| plan(core, &services)).await
        };
        let handover = &core.artwork().handover;
        let next = match planned {
            Some(Ok(plan)) if plan.now.is_empty() => {
                handover.does(&core, plan.asks_at);
                Ok(plan.asks_at.into_iter().chain(plan.asks_again).min())
            }
            Some(Ok(plan)) => {
                handover.does(&core, Doing::Asking);
                let pass = Pass {
                    core: &core,
                    services: &services,
                    wakes: &wakes,
                };
                match pass.run(plan.now).await {
                    Ok(()) => continue,
                    Err(error) => Err(Some(error)),
                }
            }
            Some(Err(error)) => Err(Some(error)),
            // It panicked, or the server is stopping.
            None => Err(None),
        };
        let next = next.unwrap_or_else(|error| {
            if let Some(error) = error {
                warn!(%error, "covers cannot be looked for now");
            }
            let next = Some(Instant::now() + RETRY_AFTER);
            handover.does(&core, next);
            next
        });
        let is_due = async {
            match next {
                Some(next) => tokio::time::sleep_until(next).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            _ = wakes.changed() => {}
            () = is_due => {}
        }
    }
}

/// Has the players of this server show the cover that the playing song has now.
pub(crate) async fn follow(core: Arc<Core>) {
    let mut stop = core.shutdown_signal();
    let mut shown = core.artwork().shown.subscribe();
    loop {
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            _ = shown.changed() => {}
        }
        let again = |core: &Core| core.with_stores(|stores| core.said_again(stores));
        let _ = core.run_in_flight(move |core| again(core)).await;
    }
}

/// One way through the albums that something can be done for.
struct Pass<'a> {
    core: &'a Arc<Core>,
    services: &'a CoverServices,
    /// Says when the task was woken since they were worked out.
    wakes: &'a watch::Receiver<u64>,
}

impl Pass<'_> {
    /// Does all that can be done for each, until the task is woken. At least one
    /// step is made, so that it gets on however often it is.
    async fn run(&self, albums: Vec<Album>) -> Result<(), Error> {
        let stop = self.core.shutdown_signal();
        for mut album in albums {
            while let Next::Do(step) = album.next(self.core, self.services) {
                self.take(&album, *step).await?;
                self.core.lookup_hints().counted();
                if *stop.borrow() || self.wakes.has_changed().unwrap_or(true) {
                    return Ok(());
                }
                let release = album.record.of.release;
                let record = self.library(move |_, _, library| library.cover_record(release));
                match record.await?.flatten() {
                    Some(record) if record.of == album.record.of => album.record = record,
                    // It is worked out again what it is looked for by.
                    _ => return Ok(()),
                }
            }
        }
        Ok(())
    }

    /// Runs `work` on the server's store and on the library, off the async workers.
    /// `None` once the server is stopping.
    async fn library<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Core, &ServerStore, &LibraryStore) -> Result<T, Error> + Send + 'static,
    ) -> Result<Option<T>, Error> {
        let done = self.core.run_in_flight(move |core| {
            core.with_library(|server, library| work(core, server, library))
        });
        done.await.flatten().transpose()
    }

    async fn take(&self, album: &Album, step: Step) -> Result<(), Error> {
        let of = album.record.of.clone();
        match step {
            Step::Ask(key) => {
                let Some(source) = self.services.by_key(&key.key.source) else {
                    return Ok(());
                };
                let said = source.offers(&key.by, Priority::Background);
                let said = self.request(source, said).await;
                match said {
                    Some(Ok(offers)) => {
                        let tried = (of.release, key.asked_by());
                        lock(&self.core.artwork().tried).remove(&tried);
                        self.keep(album, &key, stored_offers(&offers)).await
                    }
                    Some(Err(error)) => {
                        self.has_failed(of.release, &key, &error);
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
            Step::Keep(key) => {
                let told = stored_offers(key.told.as_deref().unwrap_or_default());
                self.keep(album, &key, told).await
            }
            Step::Download(key, offer) => self.download(album, key, offer).await,
            Step::Show(cover) => {
                let shown = cover.clone();
                let shows = self.library(move |core, server, library| {
                    usable(core.covers().show_fetched_cover(library, server, shown))
                });
                // The cache has lost it since it was stored.
                if let Some(Ok(false) | Err(_)) = shows.await? {
                    self.note_tried(cover.release, cover.by);
                }
                Ok(())
            }
            Step::Hide(shown) => {
                let hide = self.library(move |_, _, library| library.hide_cover(of.release, shown));
                hide.await.map(drop)
            }
        }
    }

    /// Asks a source once it is this task's turn, and counts whether it says anything.
    /// `None` when the server stops, or the source is not to be asked by then.
    async fn request<T>(
        &self,
        source: &Arc<dyn PictureSource>,
        said: impl Future<Output = Result<T, SourceError>>,
    ) -> Option<Result<T, SourceError>> {
        let mut stop = self.core.shutdown_signal();
        let service = source.description().key;
        let said = async { Some((turn(self.core, service).await?, said.await)) };
        let (_turn, said) = tokio::select! {
            biased;
            () = stopped(&mut stop) => return None,
            said = said => said?,
        };
        // None of them is sent a credential for a picture.
        if let Some(why) = note_answer(self.core, service, false, &said) {
            warn!(service, error = %why, "a service is not asked for covers for an hour");
        }
        Some(said)
    }

    /// Stores what a source has, unless the album is another by now.
    async fn keep(
        &self,
        album: &Album,
        key: &CoverKey,
        offers: Vec<CoverOffer>,
    ) -> Result<(), Error> {
        let answer = CoverAnswer {
            of: album.record.of.clone(),
            by: key.asked_by(),
            cassette_only: key.key.cassette_only,
            offers,
        };
        let store = self.library(move |_, _, library| library.store_cover_answer(answer));
        store.await.map(drop)
    }

    async fn download(&self, album: &Album, key: CoverKey, offer: CoverOffer) -> Result<(), Error> {
        let of = album.record.of.clone();
        let Some(source) = self.services.by_key(&key.key.source) else {
            return Ok(());
        };
        // A record has no such picture as one that waits.
        let Some(picture) = key.picture(&offer) else {
            self.note_tried(of.release, key.asked_by());
            return Ok(());
        };
        let said = async {
            match source.download(&picture, Priority::Background).await {
                // It is there, and too large to be of use.
                Err(error) if error.is_unreadable() => Ok(None),
                said => said,
            }
        };
        let file = match self.request(source, said).await {
            None => return Ok(()),
            Some(Err(error)) => {
                self.has_failed(of.release, &key, &error);
                return Ok(());
            }
            Some(Ok(file)) => file,
        };
        let id = OfferId {
            release: of.release,
            by: key.asked_by(),
            reference: offer.reference,
        };
        // Says whether it was a picture.
        let stored = self.library(move |core, server, library| {
            let Some(picture) = file.and_then(decoded) else {
                library.drop_cover_offer(of, id)?;
                return Ok(Ok(false));
            };
            let (covers, wanted) = (core.covers(), HashSet::new());
            let stored = covers.store_fetched_picture(library, server, &of, id, &picture, &wanted);
            usable(stored.map(|_| true))
        });
        let stored = stored.await?.unwrap_or(Ok(true));
        if let Err(error) = &stored {
            warn!(%error, "a downloaded cover could not be kept");
        }
        // Whether it could be kept or not, it is not downloaded again at once.
        if stored.unwrap_or(true) {
            self.note_tried(album.record.of.release, key.asked_by());
        }
        Ok(())
    }

    /// Notes that a source could not say what it has by this key.
    fn has_failed(&self, release: Id, key: &CoverKey, error: &SourceError) {
        let service = &key.key.source;
        debug!(%release, service, %error, "a cover was not fetched");
        self.note_tried(release, key.asked_by());
    }

    fn note_tried(&self, release: Id, by: AskedBy) {
        lock(&self.core.artwork().tried).insert((release, by), Instant::now());
    }
}

/// The picture that was downloaded, if it is one that covers are made of.
#[cfg(any(feature = "musicbrainz", feature = "discogs", feature = "itunes"))]
fn decoded(file: Download) -> Option<FetchedPicture> {
    let picture = file.decode();
    let picture = picture.map_err(|error| error.to_string());
    let picture = picture
        .and_then(|file| FetchedPicture::decode(file.bytes).map_err(|error| error.to_string()));
    picture
        .inspect_err(|error| debug!(error, "what was offered as a cover is none"))
        .ok()
}

/// Without a service there is none to download from.
#[cfg(not(any(feature = "musicbrainz", feature = "discogs", feature = "itunes")))]
fn decoded(_file: Download) -> Option<FetchedPicture> {
    None
}

/// Tells a failure of the cache, which is this picture's, from one of the library.
fn usable<T>(done: Result<T, CoverError>) -> Result<Result<T, CoverError>, Error> {
    match done {
        Err(CoverError::Engine(error)) => Err(error),
        done => Ok(done),
    }
}

#[cfg(all(test, feature = "musicbrainz", feature = "itunes", feature = "discogs"))]
mod tests;
