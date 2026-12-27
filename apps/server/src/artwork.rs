//! Finds a cover for each album that has no art of its own or only a small cover, and a
//! portrait and a header for each artist, in the background, and has them show. Somebody
//! that an album credits has a portrait looked for once its credits are read. See "How
//! pictures are fetched" in docs/internals/artwork.md.
//!
//! One task does it all, beside those that identify albums and fetch credits. It
//! has no job: what is left to do is worked out from the library each time, each
//! answer is stored as it comes, and `lookups.status` says how far it is.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::{
    AlbumRef, ArtworkKind, ArtworkKindProgress, ArtworkState, ArtworkStateCount,
};
use ritornel_engine::artist_links::{links_in as artist_links_in, store_links};
use ritornel_engine::artwork::{
    AlbumCoverInput, Answer, ArtistInput, ArtworkAnswer, ArtworkKey, ArtworkOf, ArtworkOffer,
    ArtworkPolicy, ArtworkRecord, ArtworkRole, AskedBy, At, KeyKind, KnownBy, LinkedRelease,
    LookedFor, MatchedAlbum, MissingPick, NextStep, OfferId, Offered, PersonId, Picture,
    ShownPicture, StoredAnswer, StoredOffer, artwork_keys, kept_keys, kind_for, stored_offers,
};
use ritornel_engine::covers::CoverError;
use ritornel_engine::credit_page::links_in;
use ritornel_engine::credit_sources::{Credited, Matched, Stored, Subject, credits_in};
use ritornel_engine::identification::Identifier;
use ritornel_engine::{Error, Id, LibraryStore, ServerStore};
use ritornel_source::{
    Download, Error as SourceError, ExternalId, PictureKey, PictureOffer, PictureSource, Priority,
    ReleaseCredits, SubjectKind, SubjectLinks, SubjectSource,
};
use tokio::sync::{OwnedMutexGuard, watch};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::covers::{ArtistKeys, ArtworkPolicies, ArtworkRun, picture_sources};
use crate::crediting::{known, note_answer, read, turn};
use crate::dispatch::album_credits::SERVICES;
use crate::dispatch::{Core, lock, stopped};
use crate::lookup_job::{Doing, Handover, RETRY_AFTER};
use crate::{ConfigError, Lookups};

mod chooser;
mod crop;
mod look;

pub(crate) use chooser::{Chooser, chooser};
pub(crate) use look::{looks, start_look};

/// Who is asked for pictures, and in which order.
#[derive(Debug, Clone)]
pub(crate) struct ArtworkServices {
    sources: Vec<Arc<dyn PictureSource>>,
    /// Who says what an artist is and links to, which decides who can be asked for
    /// pictures of them.
    links: Option<Arc<dyn SubjectSource>>,
    policies: ArtworkPolicies,
    /// Whether this build can cut pictures of artists.
    cuts_artists: bool,
}

impl ArtworkServices {
    /// Those that the settings allow. `discogs` is the one that credits are fetched
    /// through. `None` when nobody may be asked.
    pub(crate) fn new(
        lookups: Lookups,
        run: &ArtworkRun,
        keys: &ArtistKeys,
        discogs: Option<Arc<dyn PictureSource>>,
        links: Option<Arc<dyn SubjectSource>>,
    ) -> Result<Option<Self>, ConfigError> {
        let policies = run.policies()?;
        let sources = picture_sources(lookups, run, keys, discogs).unwrap_or_else(|error| {
            warn!(%error, "nobody can be asked for pictures");
            Vec::new()
        });
        Ok((!sources.is_empty()).then_some(Self {
            sources,
            links,
            policies,
            cuts_artists: cfg!(feature = "artist-pictures"),
        }))
    }

    /// Those that are asked for a picture of this role. A build without a face
    /// detector asks nobody for one of an artist.
    fn sources_for(&self, role: ArtworkRole) -> &[Arc<dyn PictureSource>] {
        if role == ArtworkRole::Cover || self.cuts_artists {
            return &self.sources;
        }
        &[]
    }

    /// Interrupts what is asked of them, and refuses all that comes.
    pub(crate) fn stop(&self) {
        self.sources.iter().for_each(|source| source.stop());
    }

    /// The source with this key, if it is [asked for that role](Self::sources_for).
    fn by_key(&self, role: ArtworkRole, key: &str) -> Option<&Arc<dyn PictureSource>> {
        let mut sources = self.sources_for(role).iter();
        sources.find(|source| source.description().key == key)
    }

    /// The key of a service that is asked for pictures, or about artists.
    fn key_of(&self, service: &str) -> Option<&'static str> {
        let links = self.links.iter().map(|of| of.description().key);
        let sources = self.sources.iter().map(|of| of.description().key);
        links.chain(sources).find(|key| *key == service)
    }
}

/// How many people who are credited are looked for at once. Those of the albums that were
/// read longest ago are left out first.
const MAX_PEOPLE: usize = 256;

/// What the task shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Artwork {
    /// Says what the task does. No job is ever handed over by it.
    pub(crate) handover: Handover,
    /// How often it was woken.
    wakes: watch::Sender<u64>,
    /// Tells when another picture shows for anything.
    shown: watch::Sender<()>,
    /// The release or the artist that somebody looked at last.
    looked_at: Mutex<Option<Id>>,
    /// Whoever is credited on an album whose credits were read, and may still get a
    /// portrait: those of the album that was read last first, [`MAX_PEOPLE`] at most.
    /// Nobody else is looked for, and nobody is after a restart until their album is read
    /// again.
    people: Mutex<Vec<ArtworkOf>>,
    /// When a source last failed to answer a key of a subject, or a picture of it was
    /// downloaded or could not be. Neither is tried again within the hour, so that a
    /// picture that cannot be kept is not downloaded over and over.
    tried: Mutex<HashMap<Tried, Instant>>,
    /// The same for the picture that a listener picked, by the ID of that
    /// choice.
    picks: Mutex<HashMap<Id, PickTried>>,
    /// What a listener has every service asked about.
    looks: look::Looks,
    cropper: crop::Cropper,
    /// What is stored of releases at services, by the revision it was read at.
    read: Mutex<BTreeMap<Subject, Kept>>,
}

/// What was tried of a subject: one key, or the one picture of its answer that the source
/// calls so.
type Tried = (ArtworkOf, AskedBy, Option<String>);

/// A stored release, or that it cannot be read, and the revision of what was read.
type Kept = (i64, Option<Arc<ReleaseCredits>>);

/// When a picked picture was downloaded last, or not.
#[derive(Debug, Clone, Copy)]
struct PickTried {
    at: Instant,
    /// Whether its address has no picture any more. It is not asked for again in this
    /// run, unless a listener looks at the pictures there are.
    is_gone: bool,
}

impl Artwork {
    /// Has the pictures of this release or artist looked for first.
    pub(crate) fn look_at(&self, id: Id) {
        if lock(&self.looked_at).replace(id) != Some(id) {
            self.wake();
        }
    }

    /// Has the portraits of these people looked for first, in this order. The task is
    /// woken unless they were first already.
    fn look_for(&self, mut people: Vec<ArtworkOf>) {
        people.truncate(MAX_PEOPLE);
        let mut wanted = lock(&self.people);
        if wanted.starts_with(&people) {
            return;
        }
        wanted.retain(|of| !people.contains(of));
        people.append(&mut wanted);
        people.truncate(MAX_PEOPLE);
        *wanted = people;
        drop(wanted);
        self.wake();
    }

    /// Has nobody look for this person any more: they have a portrait by now, or nobody
    /// has one.
    fn is_done_with(&self, person: ArtworkOf) {
        lock(&self.people).retain(|of| *of != person);
    }

    /// Has the task look at whether there is anything to do.
    pub(crate) fn wake(&self) {
        self.wakes.send_modify(|wakes| *wakes += 1);
    }

    /// Says that the picture that shows for something is another than before.
    pub(crate) fn shows_another(&self) {
        self.shown.send_replace(());
    }
}

/// The other picture of the same artist, which a source tells of in the same answer.
fn sibling(of: ArtworkOf) -> Option<ArtworkOf> {
    match of {
        ArtworkOf::Portrait(id) => Some(ArtworkOf::Header(id)),
        ArtworkOf::Header(id) => Some(ArtworkOf::Portrait(id)),
        ArtworkOf::Cover(_) | ArtworkOf::Person(_) => None,
    }
}

/// An album or an artist that a picture is wanted for.
#[derive(Debug)]
struct Wanted {
    record: ArtworkRecord,
    /// What is stored of the release that an album is matched to.
    release: Option<Arc<ReleaseCredits>>,
    /// The releases that this one links to.
    linked: Vec<LinkedRelease>,
    /// Whether it is still to be found out which album it is.
    is_unidentified: bool,
    /// What MusicBrainz said of an artist, if it was asked.
    links: Option<SubjectLinks>,
}

/// What is to be done next.
#[derive(Debug)]
enum Step {
    /// Ask who says it what this artist is and links to.
    Learn(&'static str, Identifier),
    /// Ask a source by this key.
    Ask(ArtworkKey),
    /// Store what a source told of with a release's credits.
    Keep(ArtworkKey),
    /// Download this picture.
    Download(ArtworkKey, ArtworkOffer),
    /// Have this one show, which is stored.
    Show(OfferId),
    /// Have what shows show no longer: it was found by what its subject is not any
    /// more.
    Hide(ShownPicture),
}

/// What is next for an album or an artist.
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

/// How far an album or an artist is.
#[derive(Debug)]
struct Outlook {
    state: ArtworkState,
    next: Next,
}

impl Wanted {
    fn new(record: ArtworkRecord) -> Self {
        Self {
            links: record.links.as_ref().and_then(artist_links_in),
            record,
            release: None,
            linked: Vec::new(),
            is_unidentified: false,
        }
    }

    fn of(&self) -> ArtworkOf {
        self.record.of.of
    }

    fn input(&self) -> Box<dyn LookedFor + '_> {
        match &self.record.of.known_by {
            KnownBy::Album {
                artist,
                title,
                matched,
            } => Box::new(AlbumCoverInput {
                artist,
                title,
                matched: matched.ids.to().map(|_| MatchedAlbum {
                    edition: matched.ids.edition.as_ref(),
                    album: matched.ids.album.as_ref(),
                    release: self.release.as_deref(),
                    linked: &self.linked,
                    is_suggested: matched.is_suggested,
                }),
            }),
            KnownBy::Artist(id) => Box::new(ArtistInput {
                id: id.as_ref(),
                links: self.links.as_ref(),
            }),
        }
    }

    /// Whether a portrait of them is one only if it has a face: MusicBrainz does not
    /// say that they are a person or a group. What it said of somebody credited before it
    /// was switched off does not count.
    fn needs_face(&self, services: &ArtworkServices) -> bool {
        let is_credited = self.of().role() == ArtworkRole::Person;
        let kind = self.links.as_ref().map(|links| links.kind);
        is_credited && services.links.is_none()
            || !matches!(kind, Some(SubjectKind::Person | SubjectKind::Group))
    }

    /// Whom to ask what an artist links to, and by what, before anybody is asked for
    /// pictures of them. `None` when that is known, for as long as it is to be believed,
    /// or nobody may be asked.
    fn to_learn(
        &self,
        services: &ArtworkServices,
        now_ms: i64,
    ) -> Option<(&'static str, Identifier)> {
        let source = services.links.as_ref()?.description().key;
        let KnownBy::Artist(Some(id)) = &self.record.of.known_by else {
            return None;
        };
        // One that is no ID, or that stands for nobody, is not asked about.
        self.input().by(KeyKind::Artist, source)?;
        let policy = services.policies.of(self.of().role());
        let is_known = self.links.as_ref().zip(self.record.links.as_ref());
        let is_known = is_known.is_some_and(|(links, stored)| {
            let is_whole = links.wikidata.is_some() && links.discogs.is_some();
            is_whole || !policy.is_outdated(stored.asked_at_ms, now_ms)
        });
        (!is_known && !services.sources_for(self.of().role()).is_empty())
            .then(|| (source, id.clone()))
    }

    fn stored(&self, by: &AskedBy) -> Option<&StoredAnswer> {
        self.record.answers.iter().find(|answer| answer.by == *by)
    }

    /// The stored offers of the picture that shows, of those that were found by what its
    /// subject still is.
    fn offers_of<'a>(&'a self, shown: &'a ShownPicture) -> impl Iterator<Item = &'a ArtworkOffer> {
        let input = self.input();
        let answers = self.record.answers.iter();
        let own = answers.filter(move |answer| input.still_has(&answer.by));
        own.flat_map(move |answer| {
            let offers = answer.offers.iter();
            let shows = offers.filter(move |of| shown.is_of(&answer.by.source, of));
            shows.map(|of| &of.offer)
        })
    }

    /// Whether what shows was found by what its subject still is.
    fn shows_its_own(&self, shown: &ShownPicture) -> bool {
        self.offers_of(shown).next().is_some()
    }

    /// What is known by a key. `is_tried` says whether that, or its picture of this name,
    /// was last tried within the hour.
    fn answer(
        &self,
        key: &ArtworkKey,
        is_tried: impl Fn(Option<&str>) -> bool,
        now_ms: i64,
    ) -> Answer {
        let answer = match self.stored(&key.asked_by()) {
            None => key.first_answer(now_ms),
            Some(stored) if stored.offers.is_empty() => Answer::NotThere {
                at_ms: stored.asked_at_ms,
            },
            Some(stored) => {
                let failed = is_tried(None);
                let offers = stored.offers.iter().map(|of| Offered {
                    picture: match of.picture {
                        Picture::Pending if failed || is_tried(Some(&of.offer.reference)) => {
                            Picture::NotNow
                        }
                        picture => picture,
                    },
                    size: of.offer.size,
                });
                return Answer::There(offers.collect());
            }
        };
        if is_tried(None) {
            return Answer::NotNow;
        }
        answer
    }

    /// Whether the picture that shows may, by itself. An album may have one from before
    /// that was asked of covers, or from before it had a small one of its own.
    fn shows_what_may(&self, shown: &ShownPicture, policy: &ArtworkPolicy) -> bool {
        let own = self.record.of.own_art;
        self.offers_of(shown)
            .any(|of| policy.may_show(of.size, own))
    }

    /// Whether the source of a key is asked again for what is stored of it, as it would
    /// tell of a picture otherwise by now. That goes by the offers up to the first that
    /// was not dropped, as that one is looked at first.
    fn needs_refresh(&self, key: &ArtworkKey, services: &ArtworkServices) -> bool {
        let source = services.by_key(self.of().role(), &key.key.source);
        let stored = source.zip(self.stored(&key.asked_by()));
        stored.is_some_and(|(source, stored)| {
            let is_dropped = |of: &StoredOffer| of.picture == Picture::Dropped;
            let dropped = stored.offers.iter().take_while(|of| is_dropped(of)).count();
            let mut offers = stored.offers.iter().take(dropped + 1);
            offers.any(|of| {
                let address = of.offer.address.as_deref();
                address.is_some_and(|address| source.needs_refresh(address, is_dropped(of)))
            })
        })
    }

    /// What is left of what is known by a key that nobody is asked by now: the
    /// pictures that are stored. No other can be had.
    fn kept(&self, key: &ArtworkKey) -> Answer {
        let stored = self.stored(&key.asked_by());
        let offers = stored.into_iter().flat_map(|stored| &stored.offers);
        let offers = offers.map(|of| Offered {
            picture: match of.picture {
                Picture::Stored => Picture::Stored,
                Picture::Pending | Picture::Dropped | Picture::NotNow => Picture::Dropped,
            },
            size: of.offer.size,
        });
        Answer::There(offers.collect())
    }

    /// How far this is, by the policy and by what is in the way now.
    fn outlook(&self, core: &Core, services: &ArtworkServices) -> Outlook {
        let next = self.next(core, services);
        let state = match &next {
            _ if self.record.shown.is_some() => ArtworkState::Fetched,
            Next::Do(_) | Next::Identify => ArtworkState::Waiting,
            Next::Until(_) => ArtworkState::Failed,
            Next::Nothing(_) => ArtworkState::Absent,
        };
        Outlook { state, next }
    }

    fn next(&self, core: &Core, services: &ArtworkServices) -> Next {
        let (now, now_ms) = (Instant::now(), core.clock_ms());
        let shown = self.record.shown.as_ref();
        if let Some(shown) = shown.filter(|shown| !self.shows_its_own(shown)) {
            return Next::Do(Box::new(Step::Hide(shown.clone())));
        }
        // Nor while there is only a suggestion, as a match may come of it.
        let is_matched = self.record.of.matched().is_some() && !self.record.of.is_suggested();
        if self.is_unidentified && !is_matched {
            return Next::Identify;
        }
        // Who can be asked, and what is a portrait, goes by it.
        if self.links.is_none()
            && let Some(learn) = self.to_learn(services, now_ms)
        {
            return self.learn(core, learn, now);
        }
        // Neither a person nor a group, as a studio is that a credit names. What was found
        // before that was known goes. It may be corrected.
        let kind = self.links.as_ref().map(|links| links.kind);
        if self.of().role() == ArtworkRole::Person && kind == Some(SubjectKind::Other) {
            if let Some(shown) = shown {
                return Next::Do(Box::new(Step::Hide(shown.clone())));
            }
            let learn = self.to_learn(services, now_ms);
            return learn.map_or(Next::Nothing(None), |learn| self.learn(core, learn, now));
        }
        // Who refused the listener's token is not asked for anything more.
        let opens: BTreeMap<&str, Instant> = {
            let trouble = lock(&core.crediting().trouble);
            let sources = services.sources_for(self.of().role()).iter();
            let keys = sources.map(|of| of.description().key);
            keys.filter_map(|key| Some((key, trouble.opens(now, key)?)))
                .collect()
        };
        let sources = services.sources_for(self.of().role()).iter();
        let sources = sources.filter(|of| opens.contains_key(of.description().key));
        let sources: Vec<_> = sources.cloned().collect();
        let (input, own) = (self.input(), self.record.of.own_art);
        let policy = services.policies.of(self.of().role());
        let mut keys = artwork_keys(&*input, policy, &sources);
        // The pictures of a linked release are others than they were.
        let is_changed = |key: &&ArtworkKey| {
            let told = key
                .told
                .as_deref()
                .map(|told| stored_offers(self.of().role(), told));
            told.zip(self.stored(&key.asked_by()))
                .is_some_and(|(told, stored)| !is_as_told(&stored.offers, &told))
        };
        if let Some(key) = keys.iter().find(is_changed) {
            return Next::Do(Box::new(Step::Keep(key.clone())));
        }
        let of = self.of();
        // Locked for each key alone, as `learn` locks it too.
        let again = |by: &AskedBy, picture: Option<&str>| {
            let tried = (of, by.clone(), picture.map(str::to_owned));
            let tried = lock(&core.artwork().tried).get(&tried).copied();
            Some(tried? + RETRY_AFTER).filter(|again| *again > now)
        };
        let known = |key: &ArtworkKey, answer| ritornel_engine::artwork::Asked {
            key: key.key.clone(),
            answer,
        };
        let asked = keys.iter().map(|key| {
            let by = key.asked_by();
            let is_tried = |picture: Option<&str>| again(&by, picture).is_some();
            let answer = match (self.needs_refresh(key, services), is_tried(None)) {
                (true, true) => Answer::NotNow,
                (true, false) => Answer::Unasked,
                (false, _) => self.answer(key, is_tried, now_ms),
            };
            known(key, answer)
        });
        let mut asked: Vec<_> = asked.collect();
        // A cover of a service that is not asked any more keeps its place.
        let kept = kept_keys(&*input, policy, &keys, &self.record.answers);
        asked.extend(kept.iter().map(|key| known(key, self.kept(key))));
        keys.extend(kept);
        // Has this one show, unless it does already. What was found by the edition itself
        // is not said to be unsure, also where the same picture showed by another key.
        let show = |at: Option<At>| {
            let At { key, offer } = at?;
            let by = keys.get(key)?.asked_by();
            let of_key = self.stored(&by)?.offers.get(offer)?;
            let is_shown = shown.is_some_and(|shown| {
                let is_as_sure = self.record.of.is_edition_unsure(by.kind) || !shown.edition_unsure;
                shown.is_of(&by.source, of_key) && is_as_sure
            });
            let reference = of_key.offer.reference.clone();
            (!is_shown).then(|| Next::Do(Box::new(Step::Show(OfferId { of, by, reference }))))
        };
        let unfit = shown.filter(|shown| !self.shows_what_may(shown, policy));
        // What is here already shows meanwhile where nothing does, and sends nobody anything.
        let meanwhile = || {
            let is_open = shown.is_none() || unfit.is_some();
            show(policy.automatic(&asked, own).filter(|_| is_open))
        };
        let (key, step) = match policy.next_step(&asked, own, now_ms) {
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
                    Some(of) => (key, Step::Download(key.clone(), of.offer.clone())),
                    None => return Next::Do(Box::new(Step::Keep(key.clone()))),
                }
            }
            NextStep::Wait => {
                let again = keys.iter().flat_map(|key| {
                    let by = key.asked_by();
                    let offers = self.stored(&by).map(|stored| &stored.offers);
                    let offers = offers.into_iter().flatten();
                    let offers = offers.filter(|of| of.picture == Picture::Pending);
                    let pictures = offers.map(|of| Some(of.offer.reference.as_str()));
                    let tried = std::iter::once(None).chain(pictures);
                    tried.filter_map(|picture| again(&by, picture)).min()
                });
                let until = Next::Until(again.min().unwrap_or(now + RETRY_AFTER));
                return meanwhile().unwrap_or(until);
            }
            NextStep::Done(at) => {
                if let Some(next) = show(at) {
                    return next;
                }
                if let Some(unfit) = unfit.filter(|_| at.is_none()) {
                    return Next::Do(Box::new(Step::Hide(unfit.clone())));
                }
                // An artist may be linked by now to who has a picture of them.
                let learn = at
                    .is_none()
                    .then(|| self.to_learn(services, now_ms))
                    .flatten();
                if let Some(learn) = learn {
                    return self.learn(core, learn, now);
                }
                let stored = self.record.links.as_ref().filter(|_| at.is_none());
                let learns_at = stored.map(|links| policy.outdated_at(links.asked_at_ms));
                let learns_at = learns_at.filter(|at| *at > now_ms);
                let asks_again = policy.asks_again_at(&asked).into_iter().chain(learns_at);
                return Next::Nothing(asks_again.min());
            }
        };
        match opens.get(key.key.source.as_str()) {
            // Nobody is asked in its place.
            Some(at) if *at > now => meanwhile().unwrap_or(Next::Until(*at)),
            _ => Next::Do(Box::new(step)),
        }
    }

    /// Asks what an artist links to, once who says it can be asked.
    fn learn(&self, core: &Core, (source, id): (&'static str, Identifier), now: Instant) -> Next {
        let tried = (self.of(), learnt_by(source, &id), None);
        let tried = lock(&core.artwork().tried).get(&tried).copied();
        let again = tried.map_or(now, |at| at + RETRY_AFTER);
        match lock(&core.crediting().trouble).opens(now, source) {
            None => Next::Nothing(None),
            Some(opens) if opens.max(again) > now => Next::Until(opens.max(again)),
            Some(_) => Next::Do(Box::new(Step::Learn(source, id))),
        }
    }
}

/// Whether what is stored is what the source tells of now. How large that says a picture is
/// does not count, as what was downloaded says it better.
fn is_as_told(stored: &[StoredOffer], told: &[ArtworkOffer]) -> bool {
    let is_same = |(stored, told): (&StoredOffer, &ArtworkOffer)| {
        let stored = &stored.offer;
        let told = (&told.reference, &told.address, &told.credit);
        told == (&stored.reference, &stored.address, &stored.credit)
    };
    stored.len() == told.len() && stored.iter().zip(told).all(is_same)
}

/// What it is noted by that somebody was asked what an artist links to.
fn learnt_by(source: &str, id: &Identifier) -> AskedBy {
    AskedBy {
        source: source.to_owned(),
        kind: KeyKind::Artist,
        value: id.value.clone(),
    }
}

/// What is stored of the releases that albums are matched to.
struct Releases<'a> {
    core: &'a Core,
    library: &'a LibraryStore,
    stored: Stored,
    /// The albums, by what they are matched to.
    albums: BTreeMap<Identifier, Matched>,
    /// The keys of the sources that have said anything.
    sources: BTreeSet<String>,
    /// Those that are still to be identified. `None` when that is not known: there
    /// was no look yet at which are, or the library has changed since.
    unidentified: Option<BTreeSet<Id>>,
}

/// The album or the artist of this record, whether a picture is wanted for it or not.
/// `None` when it is not one any more.
fn one(
    core: &Core,
    library: &LibraryStore,
    record: ArtworkRecord,
) -> Result<Option<Wanted>, Error> {
    let release = record.of.of.library_id();
    let release = release.filter(|_| record.of.of.role() == ArtworkRole::Cover);
    let Some(release) = release else {
        return Ok(Some(Wanted::new(record)));
    };
    let album = AlbumRef::Release { id: release.into() };
    let sources: Vec<&str> = SERVICES.iter().map(|known| known.key).collect();
    let lookups = core.services.online.is_some();
    let Some(evidence) = library.credit_evidence(album, lookups, &sources, links_in)? else {
        return Ok(None);
    };
    let (mut asked, mut albums) = (BTreeMap::new(), BTreeMap::new());
    if let Some(matched) = evidence.matched {
        let documents = matched.documents.into_iter();
        asked.extend(documents.map(|(of, (_, asked))| (of, asked)));
        albums.insert(matched.album.to.clone(), matched.album);
    }
    let releases = Releases {
        core,
        library,
        stored: known(core, asked),
        albums,
        sources: sources.into_iter().map(str::to_owned).collect(),
        unidentified: Some(BTreeSet::new()),
    };
    releases.album(record).map(Some)
}

impl<'a> Releases<'a> {
    /// These, and the albums that a cover is wanted for.
    fn read(
        core: &'a Core,
        library: &'a LibraryStore,
    ) -> Result<(Self, Vec<ArtworkRecord>), Error> {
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
        let wanted = library.artwork_wanted(ArtworkRole::Cover)?;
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

    fn album(&self, record: ArtworkRecord) -> Result<Wanted, Error> {
        let left = self.unidentified.as_ref();
        let id = record.of.of.library_id();
        let is_unidentified = left.is_none_or(|left| id.is_some_and(|id| left.contains(&id)));
        let matched = record.of.matched().cloned();
        let mut album = Wanted {
            is_unidentified,
            ..Wanted::new(record)
        };
        let Some(to) = &matched else {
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

/// The artists that a picture of this role is wanted for. One whose ID is none, or
/// stands for nobody, is asked about nowhere, and is here only while a picture shows
/// that is to go.
fn artists(library: &LibraryStore, role: ArtworkRole) -> Result<Vec<Wanted>, Error> {
    let wanted = library.artwork_wanted(role)?.into_iter().map(Wanted::new);
    let has_id = |of: &Wanted| of.input().by(KeyKind::Artist, "").is_some();
    Ok(wanted
        .filter(|of| of.record.shown.is_some() || has_id(of))
        .collect())
}

/// All that a picture of this role is wanted for, in the order that they are looked
/// after, with how far each is.
fn survey(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    role: ArtworkRole,
) -> Result<Vec<(Wanted, Outlook)>, Error> {
    let wanted: Vec<Wanted> = if role == ArtworkRole::Cover {
        let (releases, wanted) = Releases::read(core, library)?;
        let albums = wanted.into_iter().map(|record| releases.album(record));
        albums.collect::<Result<_, _>>()?
    } else {
        artists(library, role)?
    };
    let far = wanted.into_iter().map(|wanted| {
        let outlook = wanted.outlook(core, services);
        (wanted, outlook)
    });
    Ok(far.collect())
}

/// Counts the albums and the artists by how far each is, for `lookups.status`. It asks
/// nobody and changes nothing that the task goes by. People who are only credited are
/// not counted, as nobody is to have a portrait before their album is looked at.
pub(crate) fn tally(
    core: &Core,
    library: &LibraryStore,
) -> Result<Vec<ArtworkKindProgress>, Error> {
    let kinds = [
        (ArtworkRole::Cover, ArtworkKind::Cover),
        (ArtworkRole::Portrait, ArtworkKind::Portrait),
        (ArtworkRole::Header, ArtworkKind::Header),
    ];
    let kinds = kinds.into_iter();
    kinds.map(|of| tally_of(core, library, of)).collect()
}

fn tally_of(
    core: &Core,
    library: &LibraryStore,
    (role, kind): (ArtworkRole, ArtworkKind),
) -> Result<ArtworkKindProgress, Error> {
    let far: Vec<(ArtworkState, bool)> = match &core.services.artwork {
        Some(services) => survey(core, library, services, role)?
            .into_iter()
            .map(|(_, of)| (of.state, !matches!(of.next, Next::Nothing(_))))
            .collect(),
        None => {
            let records: Vec<ArtworkRecord> = if role == ArtworkRole::Cover {
                library.artwork_wanted(role)?
            } else {
                let artists = artists(library, role)?.into_iter();
                artists.map(|of| of.record).collect()
            };
            let states = records.into_iter().map(|of| match of.shown {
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
        kind,
        subjects,
        states: states
            .map(|(state, count)| ArtworkStateCount { state, count })
            .collect(),
        outstanding,
    })
}

/// Has portraits looked for of these people, whom an album credits whose credits are
/// read now, and of nobody else. One of whom nothing is left to ask is passed over.
pub(crate) fn look_for_people(
    core: &Core,
    library: &LibraryStore,
    people: Vec<PersonId>,
) -> Result<(), Error> {
    let Some(services) = &core.services.artwork else {
        return Ok(());
    };
    if services.sources_for(ArtworkRole::Person).is_empty() {
        return Ok(());
    }
    let mut wanted = Vec::new();
    for of in people.into_iter().map(ArtworkOf::Person) {
        if next_for(core, library, services, of)?.is_some() {
            wanted.push(of);
        }
    }
    if !wanted.is_empty() {
        core.artwork().look_for(wanted);
    }
    Ok(())
}

/// Somebody credited, and what is next for a portrait of them. `None` when nothing is.
/// A source that had none is asked again only once their album is read after that.
fn next_for(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    of: ArtworkOf,
) -> Result<Option<(Wanted, Next)>, Error> {
    let record = library.artwork_record(of)?;
    let next = record.map(Wanted::new).map(|wanted| {
        let next = wanted.next(core, services);
        (wanted, next)
    });
    Ok(next.filter(|(_, next)| !matches!(next, Next::Nothing(_))))
}

/// What there is to do.
#[derive(Debug, Default)]
struct Plan {
    /// The picked pictures that can be downloaded now, which go before all else.
    picks: Vec<MissingPick>,
    /// The people, albums and artists that something can be done for now, what somebody
    /// looks at first.
    now: Vec<Wanted>,
    /// When a service is to be asked next that is not to be asked now.
    asks_at: Option<Instant>,
    /// When one is asked again that had nothing.
    asks_again: Option<Instant>,
}

/// Works out what there is to do. There is nothing while a scan runs, which has
/// yet to say which albums have art. Its end wakes the task.
fn plan(core: &Core, services: &ArtworkServices) -> Result<Plan, Error> {
    if core.is_scanning() {
        return Ok(Plan::default());
    }
    let now = Instant::now();
    lock(&core.artwork().tried).retain(|_, at| *at + RETRY_AFTER > now);
    let survey = core.with_library(|_, library| {
        let roles = ArtworkRole::OF_LIBRARY.into_iter();
        let surveys = roles.map(|role| survey(core, library, services, role));
        let people = lock(&core.artwork().people).clone().into_iter();
        let people = people.map(|of| Ok((of, next_for(core, library, services, of)?)));
        Ok::<_, Error>((
            library.missing_picks()?,
            surveys.collect::<Result<Vec<_>, _>>()?,
            people.collect::<Result<Vec<_>, Error>>()?,
        ))
    });
    let (picks, surveys, people) = survey.transpose()?.unwrap_or_default();
    let mut plan = Plan::default();
    for (of, next) in people {
        match next {
            Some((wanted, Next::Do(_))) => plan.now.push(wanted),
            Some((_, Next::Until(at))) => {
                plan.asks_at = Some(plan.asks_at.map_or(at, |of| of.min(at)));
            }
            // They have one by now, or nobody has any.
            _ => core.artwork().is_done_with(of),
        }
    }
    let mut seen = BTreeSet::new();
    for pick in picks.into_iter().filter(|pick| seen.insert(pick.decision)) {
        match pick_opens(core, services, &pick, now) {
            Some(at) if at > now => {
                plan.asks_at = Some(plan.asks_at.map_or(at, |of| of.min(at)));
            }
            Some(_) => plan.picks.push(pick),
            None => {}
        }
    }
    let mut asks_again_ms: Option<i64> = None;
    let mut now_do = Vec::new();
    let places = surveys
        .into_iter()
        .flat_map(|of| of.into_iter().enumerate());
    for (place, (wanted, outlook)) in places {
        match outlook.next {
            Next::Do(_) => now_do.push((place, wanted)),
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
    // Covers, portraits and headers take turns, so that none waits for all the others.
    now_do.sort_by_key(|(place, wanted)| (wanted.of().library_id() != looked_at, *place));
    // After the people of the page that is open.
    plan.now
        .extend(now_do.into_iter().map(|(_, wanted)| wanted));
    Ok(plan)
}

/// When a picked picture can be downloaded. `None` when it never can in this run, as
/// where nothing says its address or its source is not asked.
fn pick_opens(
    core: &Core,
    services: &ArtworkServices,
    pick: &MissingPick,
    now: Instant,
) -> Option<Instant> {
    pick.picked.address.as_ref()?;
    let source = services.by_key(pick.of.role(), &pick.picked.source)?;
    let opens = lock(&core.crediting().trouble).opens(now, source.description().key)?;
    let tried = lock(&core.artwork().picks).get(&pick.decision).copied();
    match tried {
        Some(tried) if tried.is_gone => None,
        Some(tried) => Some(opens.max(tried.at + RETRY_AFTER)),
        None => Some(opens),
    }
}

/// Runs until the server stops, or not at all where nobody may be asked.
pub(crate) async fn run(core: Arc<Core>) {
    let Some(services) = core.services.artwork.clone() else {
        return;
    };
    let services = Arc::new(services);
    let mut stop = core.shutdown_signal();
    let mut wakes = core.artwork().wakes.subscribe();
    let mut looks = core.artwork().looks.count();
    while !*stop.borrow() {
        // A listener who looks at pictures goes first.
        if *looks.borrow() > 0 {
            core.artwork().handover.does(&core, Doing::Asking);
        }
        tokio::select! {
            biased;
            () = stopped(&mut stop) => return,
            _ = looks.wait_for(|looks| *looks == 0) => {}
        }
        wakes.borrow_and_update();
        let planned = {
            let services = Arc::clone(&services);
            core.run_in_flight(move |core| plan(core, &services)).await
        };
        let handover = &core.artwork().handover;
        let next = match planned {
            Some(Ok(plan)) if plan.now.is_empty() && plan.picks.is_empty() => {
                handover.does(&core, plan.asks_at);
                Ok(plan.asks_at.into_iter().chain(plan.asks_again).min())
            }
            Some(Ok(plan)) => {
                handover.does(&core, Doing::Asking);
                let asking = Asking {
                    core: &core,
                    services: &services,
                    priority: Priority::Background,
                };
                let pass = Pass {
                    asking,
                    wakes: &wakes,
                    looks: &looks,
                };
                match pass.run(plan).await {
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
                warn!(%error, "pictures cannot be looked for now");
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

/// One way through what can be done now.
struct Pass<'a> {
    asking: Asking<'a>,
    /// Says when the task was woken since that was worked out.
    wakes: &'a watch::Receiver<u64>,
    /// The same for a listener who looks at pictures.
    looks: &'a watch::Receiver<usize>,
}

impl Pass<'_> {
    /// Does all that can be done, until the task is woken or a listener looks. At
    /// least one step is made otherwise, so that it gets on however often it is
    /// woken.
    async fn run(&self, plan: Plan) -> Result<(), Error> {
        let Asking { core, services, .. } = self.asking;
        for pick in plan.picks {
            let Some(_turn) = self.turn(&pick.picked.source).await else {
                return Ok(());
            };
            self.asking.fetch_pick(pick).await?;
            if self.is_over() {
                return Ok(());
            }
        }
        for mut wanted in plan.now {
            // The other picture of the artist may have come with an answer for this one,
            // and what they link to with one for whoever is credited by the same ID.
            let is_album = wanted.of().role() == ArtworkRole::Cover;
            if !is_album && !self.read_again(&mut wanted).await? {
                return Ok(());
            }
            while let Next::Do(step) = wanted.next(core, services) {
                let _turn = match step.service() {
                    None => None,
                    Some(service) => match self.turn(service).await {
                        None => return Ok(()),
                        turn => turn,
                    },
                };
                self.asking.take(&wanted, *step).await?;
                core.lookup_hints().counted();
                if self.is_over() {
                    return Ok(());
                }
                if !self.read_again(&mut wanted).await? {
                    return Ok(());
                }
            }
            // At once, so that reading the same album again wakes nobody.
            if matches!(wanted.next(core, services), Next::Nothing(_)) {
                core.artwork().is_done_with(wanted.of());
            }
        }
        Ok(())
    }

    /// Reads what is stored again. Says whether it still is what it was planned as: if
    /// not, it is worked out again what it is looked for by, if it is.
    async fn read_again(&self, wanted: &mut Wanted) -> Result<bool, Error> {
        let of = wanted.of();
        let record = move |_: &Core, _: &_, library: &LibraryStore| library.artwork_record(of);
        let record = self.asking.library(record).await?.flatten();
        let is_same = |record: &ArtworkRecord| record.of == wanted.record.of && !record.is_chosen;
        let Some(record) = record.filter(is_same) else {
            return Ok(false);
        };
        wanted.links = record.links.as_ref().and_then(artist_links_in);
        wanted.record = record;
        Ok(true)
    }

    /// The turn to ask a service, unless a listener looked at pictures meanwhile, who
    /// may have asked the same.
    async fn turn(&self, source: &str) -> Option<OwnedMutexGuard<()>> {
        let turn = self.asking.turn(source).await?;
        (!self.looks.has_changed().unwrap_or(true)).then_some(turn)
    }

    fn is_over(&self) -> bool {
        *self.asking.core.shutdown_signal().borrow()
            || self.wakes.has_changed().unwrap_or(true)
            || self.looks.has_changed().unwrap_or(true)
    }
}

impl Step {
    /// The service that is asked, if one is.
    fn service(&self) -> Option<&str> {
        match self {
            Self::Learn(source, _) => Some(source),
            Self::Ask(key) | Self::Download(key, _) => Some(&key.key.source),
            Self::Keep(_) | Self::Show(_) | Self::Hide(_) => None,
        }
    }
}

/// Asks the services for pictures, and stores what comes of it.
#[derive(Clone, Copy)]
struct Asking<'a> {
    core: &'a Arc<Core>,
    services: &'a ArtworkServices,
    priority: Priority,
}

impl Asking<'_> {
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

    /// Waits for the turn to ask a source. It is kept until the answer is stored, so
    /// that whoever is next sees it. `None` when the server stops, or the source is
    /// not to be asked by then.
    async fn turn(&self, source: &str) -> Option<OwnedMutexGuard<()>> {
        let service = self.services.key_of(source)?;
        let mut stop = self.core.shutdown_signal();
        tokio::select! {
            biased;
            () = stopped(&mut stop) => None,
            turn = turn(self.core, service) => turn,
        }
    }

    /// Makes a step. One that [asks a service](Step::service) needs its turn.
    async fn take(&self, wanted: &Wanted, step: Step) -> Result<(), Error> {
        let of = wanted.of();
        match step {
            Step::Learn(source, artist) => self.learn(of, source, artist).await,
            Step::Ask(key) => {
                let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
                    return Ok(());
                };
                let said = source.offers(&key.by, self.priority);
                match self.request(source.description().key, true, said).await {
                    Some(Ok(offers)) => self.keep(wanted, &key, &offers).await,
                    Some(Err(error)) => {
                        let service = &key.key.source;
                        debug!(id = of.key(), service, %error, "a source did not say what it has");
                        // It would have been the same answer for the other.
                        for of in [Some(of), sibling(of)].into_iter().flatten() {
                            self.note_tried((of, key.asked_by(), None));
                        }
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
            Step::Keep(key) => {
                let told = key.told.as_deref().unwrap_or_default();
                self.keep(wanted, &key, told).await
            }
            Step::Download(key, offer) => self.download(wanted, key, offer).await,
            Step::Show(offer) => {
                let shown = offer.clone();
                let shows = self.library(move |core, server, library| {
                    usable(core.covers().show_fetched_picture(library, server, shown))
                });
                // The cache has lost it since it was stored.
                if let Some(Ok(false) | Err(_)) = shows.await? {
                    self.note_tried((offer.of, offer.by, Some(offer.reference)));
                }
                Ok(())
            }
            Step::Hide(shown) => {
                let hide = self.library(move |_, _, library| library.hide_artwork(of, shown));
                hide.await.map(drop)
            }
        }
    }

    /// Asks a source, and counts whether it says anything. `is_asked` is whether that
    /// sends its credential, if it takes one, which no download does. `None` when the
    /// server stops.
    async fn request<T>(
        &self,
        service: &'static str,
        is_asked: bool,
        said: impl Future<Output = Result<T, SourceError>>,
    ) -> Option<Result<T, SourceError>> {
        let mut stop = self.core.shutdown_signal();
        let said = tokio::select! {
            biased;
            () = stopped(&mut stop) => return None,
            said = said => said,
        };
        let is_denied = said.as_ref().is_err_and(SourceError::is_denied);
        let is_refusal = is_denied && is_asked && self.core.services.lookups.takes_token(service);
        if let Some(why) = note_answer(self.core, service, is_refusal, &said) {
            warn!(service, error = %why, "a service is not asked for pictures for now");
        }
        Some(said)
    }

    /// Asks what an artist is and links to, and stores that.
    async fn learn(
        &self,
        of: ArtworkOf,
        source: &'static str,
        artist: Identifier,
    ) -> Result<(), Error> {
        let Some(links) = &self.services.links else {
            return Ok(());
        };
        let id = ExternalId::new(&artist.scheme, &artist.value);
        match self
            .request(source, true, links.links(&id, self.priority))
            .await
        {
            None => Ok(()),
            Some(Ok(links)) => {
                let store =
                    self.library(move |_, _, library| store_links(library, source, artist, links));
                store.await.map(drop)
            }
            Some(Err(error)) => {
                debug!(artist = of.key(), %error, "what an artist links to was not said");
                for of in [Some(of), sibling(of)].into_iter().flatten() {
                    self.note_tried((of, learnt_by(source, &artist), None));
                }
                Ok(())
            }
        }
    }

    /// Stores what a source has, unless its subject is another by now. What it told of
    /// for the other picture of an artist is stored too, and not asked for again.
    async fn keep(
        &self,
        wanted: &Wanted,
        key: &ArtworkKey,
        offers: &[PictureOffer],
    ) -> Result<(), Error> {
        let answer = |role| ArtworkAnswer {
            of: wanted.record.of.clone(),
            by: key.asked_by(),
            cassette_only: key.key.cassette_only,
            offers: stored_offers(role, offers),
        };
        let is_asked = |of: &ArtworkOf| {
            let mut rules = self.services.policies.of(of.role()).rules();
            rules.any(|rule| (rule.source, rule.kind) == (&*key.key.source, key.key.kind))
        };
        let other = sibling(wanted.of()).filter(is_asked);
        let others = other.map(|of| (of, answer(of.role())));
        let answer = answer(wanted.of().role());
        let (of, by) = (wanted.of(), key.asked_by());
        lock(&self.core.artwork().tried).retain(|(tried, tried_by, _), _| {
            *tried_by != by || (*tried != of && Some(*tried) != other)
        });
        let store = self.library(move |_, _, library| {
            library.store_artwork_answer(answer)?;
            let Some((of, others)) = others else {
                return Ok(());
            };
            if let Some(record) = library.artwork_record(of)?
                && record.of.known_by == others.of.known_by
            {
                let of = record.of;
                library.store_artwork_answer(ArtworkAnswer { of, ..others })?;
            }
            Ok(())
        });
        store.await.map(drop)
    }

    /// Downloads a picture. `Some(Ok(None))` is one that can never be used.
    async fn fetch(
        &self,
        source: &Arc<dyn PictureSource>,
        picture: &PictureOffer,
    ) -> Option<Result<Option<Download>, SourceError>> {
        let said = async {
            match source.download(picture, self.priority).await {
                // It is there, and too large to be of use.
                Err(error) if error.is_unreadable() => Ok(None),
                said => said,
            }
        };
        self.request(source.description().key, false, said).await
    }

    /// Cuts out of a file what is shown of it, if it is there and a picture that can be.
    /// An error is no word about the file. No store is held meanwhile, as it takes long
    /// to find a face, and to read the model for the first.
    async fn cut(
        &self,
        file: Option<Download>,
        role: ArtworkRole,
    ) -> Result<Option<crop::Cut>, CoverError> {
        let cut = self.core.run_in_flight(move |core| match opened(file) {
            Some(file) => core.artwork().cropper.cut(file, role),
            None => Ok(None),
        });
        let failed = || Err(CoverError::Failed("it was not looked at".to_owned()));
        cut.await.unwrap_or_else(failed)
    }

    async fn download(
        &self,
        wanted: &Wanted,
        key: ArtworkKey,
        offer: ArtworkOffer,
    ) -> Result<(), Error> {
        let (of, state) = (wanted.of(), wanted.record.of.clone());
        let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
            return Ok(());
        };
        let tried = (of, key.asked_by(), Some(offer.reference.clone()));
        // A record has no such picture as one that waits.
        let Some(picture) = key.picture(of.role(), &offer) else {
            self.note_tried(tried);
            return Ok(());
        };
        let file = match self.fetch(source, &picture).await {
            None => return Ok(()),
            Some(Err(error)) => {
                let service = &key.key.source;
                debug!(id = of.key(), service, %error, "a picture was not fetched");
                // The others of the same answer may still be had.
                self.note_tried(tried);
                return Ok(());
            }
            Some(Ok(file)) => file,
        };
        let id = OfferId {
            of,
            by: key.asked_by(),
            reference: offer.reference,
        };
        let is_usable = |cut: &crop::Cut| !cut.lacks_face || !wanted.needs_face(self.services);
        let stored = match self.cut(file, of.role()).await {
            Ok(cut) => {
                let Some(cut) = cut.filter(is_usable) else {
                    let drop = self.library(move |_, _, library| library.drop_offer(state, id));
                    return drop.await.map(|_| ());
                };
                let store = self.library(move |core, server, library| {
                    let covers = core.covers();
                    let picture = &cut.picture;
                    usable(covers.store_fetched_picture(library, server, &state, id, picture))
                });
                store.await?.unwrap_or(Ok(None))
            }
            Err(error) => Err(error),
        };
        if let Err(error) = &stored {
            warn!(%error, "a downloaded picture could not be kept");
        }
        // Whether it could be kept or not, it is not downloaded again at once.
        self.note_tried(tried);
        Ok(())
    }

    /// Downloads a picture that a listener picked, by what the choice says of it, and
    /// has it show. It needs the turn of its source. A portrait without a face shows by
    /// the pick alone, where it is none to show without.
    async fn fetch_pick(&self, pick: MissingPick) -> Result<(), Error> {
        let source = self.services.by_key(pick.of.role(), &pick.picked.source);
        let Some((source, address)) = source.zip(pick.picked.address.clone()) else {
            return Ok(());
        };
        let picture = PictureOffer {
            kind: kind_for(pick.of.role()),
            // What found it may be gone, and says nothing of where it is.
            found_by: PictureKey::Id(ExternalId::new(&pick.picked.source, &pick.picked.asset)),
            reference: pick.picked.asset.clone(),
            address,
            size: None,
            credit: None,
        };
        let (of, decision) = (pick.of, pick.decision);
        let is_gone = match self.fetch(source, &picture).await {
            None => return Ok(()),
            Some(Err(error)) => {
                debug!(id = of.key(), %error, "a picked picture was not fetched");
                false
            }
            Some(Ok(file)) => {
                let cut = self.cut(file, of.role()).await;
                let is_gone = matches!(cut, Ok(None));
                let stored = match cut {
                    Ok(Some(cut)) => self.store_pick(pick, cut).await?,
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                };
                if let Err(error) = stored {
                    warn!(%error, "a picked picture could not be kept");
                }
                is_gone
            }
        };
        let at = Instant::now();
        lock(&self.core.artwork().picks).insert(decision, PickTried { at, is_gone });
        Ok(())
    }

    async fn store_pick(
        &self,
        pick: MissingPick,
        cut: crop::Cut,
    ) -> Result<Result<Option<Id>, CoverError>, Error> {
        let services = self.services.clone();
        let store = self.library(move |core, server, library| {
            let wanted = library.artwork_record(pick.of)?.map(Wanted::new);
            let needs_face = wanted.is_some_and(|wanted| wanted.needs_face(&services));
            let is_only_picked = cut.lacks_face && needs_face;
            let covers = core.covers();
            let picture = &cut.picture;
            usable(covers.store_picked_picture(library, server, &pick, picture, is_only_picked))
        });
        Ok(store.await?.unwrap_or(Ok(None)))
    }

    fn note_tried(&self, tried: Tried) {
        lock(&self.core.artwork().tried).insert(tried, Instant::now());
    }
}

/// The bytes of a file that was downloaded, if it is there and can be read.
#[cfg(any(feature = "musicbrainz", feature = "discogs", feature = "itunes"))]
fn opened(file: Option<Download>) -> Option<Vec<u8>> {
    let file = file?.decode();
    let file = file.inspect_err(|error| debug!(%error, "what was offered as a picture is none"));
    Some(file.ok()?.bytes)
}

/// Without a service there is none to download from.
#[cfg(not(any(feature = "musicbrainz", feature = "discogs", feature = "itunes")))]
fn opened(_: Option<Download>) -> Option<Vec<u8>> {
    None
}

/// Tells a failure of the cache, which is this picture's, from one of the library.
fn usable<T>(done: Result<T, CoverError>) -> Result<Result<T, CoverError>, Error> {
    match done {
        Err(CoverError::Engine(error)) => Err(error),
        done => Ok(done),
    }
}

#[cfg(all(
    test,
    feature = "artist-pictures",
    feature = "itunes",
    feature = "discogs"
))]
mod tests;
