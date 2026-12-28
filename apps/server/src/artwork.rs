//! Finds a cover for each album that has no art of its own or only a small cover, and a
//! portrait and a header for each artist, in the background, and has them show. Somebody
//! that an album credits has a portrait looked for once its credits are read. See "How
//! pictures are fetched" in docs/internals/artwork.md.
//!
//! It is a stage of `reconciler.rs`. Each answer is stored as it comes, and
//! `lookups.status` says how far it is.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_contract::{
    AlbumRef, ArtworkKind, ArtworkKindProgress, ArtworkState, ArtworkStateCount,
};
use ritornel_engine::artist_links::{links_in as artist_links_in, store_links};
use ritornel_engine::artwork::{
    AlbumCoverInput, Answer, ArtistInput, ArtworkAnswer, ArtworkKey, ArtworkOf, ArtworkOffer,
    ArtworkPolicy, ArtworkRecord, ArtworkRole, Asked, AskedBy, At, KeyKind, KnownBy, LinkedRelease,
    LookedFor, MatchIds, MatchedAlbum, MissingPick, OfferId, Offered, PersonId, Picture, Rule,
    ShownPicture, StoredAnswer, StoredOffer, artwork_keys, kept_keys, kind_for, stored_offers,
};
use ritornel_engine::covers::CoverError;
use ritornel_engine::credit_page::links_in;
use ritornel_engine::credit_sources::{Credited, Matched, Stored, Subject, credits_in};
use ritornel_engine::identification::Identifier;
use ritornel_engine::needs::{
    self, KeyFacts, LibraryFacts, LinkFacts, Need, Operation, PictureFacts, PictureStep, SubjectId,
};
use ritornel_engine::{Error, Id, LibraryStore, ServerStore};
use ritornel_source::{
    Download, Error as SourceError, ExternalId, PictureKey, PictureOffer, PictureSource, Priority,
    ReleaseCredits, SubjectKind, SubjectLinks, SubjectSource,
};
use tokio::sync::watch;
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::covers::ArtworkPolicies;
use crate::crediting::{known, read};
use crate::dispatch::{Core, lock, stopped};
use crate::providers::CREDIT_SOURCES;
use crate::reconciler::{Plan, RETRY_AFTER, Stage, Task};

mod chooser;
mod crop;
mod look;

pub(crate) use chooser::{Chooser, chooser};
pub(crate) use look::{looks, start_look};

/// Who is asked for pictures, and in which order.
#[derive(Debug, Clone)]
pub(crate) struct ArtworkServices {
    pub(crate) sources: Vec<Arc<dyn PictureSource>>,
    /// Who says what an artist is and links to, which decides who can be asked for
    /// pictures of them.
    links: Option<Arc<dyn SubjectSource>>,
    policies: ArtworkPolicies,
    /// Whether this build can cut pictures of artists.
    cuts_artists: bool,
}

impl ArtworkServices {
    pub(crate) fn new(
        sources: Vec<Arc<dyn PictureSource>>,
        links: Option<Arc<dyn SubjectSource>>,
        policies: ArtworkPolicies,
    ) -> Self {
        Self {
            sources,
            links,
            policies,
            cuts_artists: cfg!(feature = "artist-pictures"),
        }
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
}

/// How many people who are credited are looked for at once. Those of the albums that were
/// read longest ago are left out first.
const MAX_PEOPLE: usize = 256;

/// What this stage shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Artwork {
    /// Tells when another picture shows for anything.
    shown: watch::Sender<()>,
    /// The release or the artist that somebody looked at last.
    looked_at: Mutex<Option<Id>>,
    /// Whoever is credited on an album whose credits were read, and may still get a
    /// portrait: those of the album that was read last first, [`MAX_PEOPLE`] at most.
    /// Nobody else is looked for, and nobody is after a restart until their album is read
    /// again.
    people: Mutex<Vec<ArtworkOf>>,
    /// When the picture that a listener picked was last tried, by the ID of that choice. It
    /// is not tried again within the hour.
    picks: Mutex<HashMap<Id, PickTried>>,
    /// What a listener has every service asked about.
    looks: look::Looks,
    cropper: crop::Cropper,
    /// What is stored of releases at services, by the revision it was read at.
    read: Mutex<BTreeMap<Subject, Kept>>,
}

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
    /// Has nobody look for this person any more: they have a portrait by now, or nobody
    /// has one.
    fn is_done_with(&self, person: ArtworkOf) {
        lock(&self.people).retain(|of| *of != person);
    }

    /// How many listeners look at pictures.
    pub(crate) fn looks(&self) -> watch::Receiver<usize> {
        self.looks.count()
    }

    /// Says that the picture that shows for something is another than before.
    pub(crate) fn shows_another(&self) {
        self.shown.send_replace(());
    }
}

/// Has the pictures of this release or artist looked for first.
pub(crate) fn look_at(core: &Core, id: Id) {
    if lock(&core.artwork().looked_at).replace(id) != Some(id) {
        core.reconciler().wake(Stage::Artwork);
    }
}

/// Has the portraits of these people looked for first, in this order, unless they were
/// first already.
fn look_for(core: &Core, mut people: Vec<ArtworkOf>) {
    people.truncate(MAX_PEOPLE);
    let mut wanted = lock(&core.artwork().people);
    if wanted.starts_with(&people) {
        return;
    }
    wanted.retain(|of| !people.contains(of));
    people.append(&mut wanted);
    people.truncate(MAX_PEOPLE);
    *wanted = people;
    drop(wanted);
    core.reconciler().wake(Stage::Artwork);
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
pub(crate) struct Wanted {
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
#[derive(Debug, Clone)]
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

impl Step {
    /// The key of who is asked. There is none for what is done here.
    fn service(&self) -> &str {
        match self {
            Self::Learn(source, _) => source,
            Self::Ask(key) | Self::Download(key, _) => &key.key.source,
            Self::Keep(_) | Self::Show(_) | Self::Hide(_) => "",
        }
    }
}

/// What is next for an album or an artist.
#[derive(Debug)]
enum Next {
    /// This can be done now.
    Do(Box<Step>),
    /// The service whose turn it is can be asked then.
    Until(Instant),
    /// Waiting for the operator, with no implied deadline or fallback.
    Paused,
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

    /// Whom to ask what an artist links to, and by what, if anybody can say it.
    fn link_source(&self, services: &ArtworkServices) -> Option<(&'static str, Identifier)> {
        let source = services.links.as_ref()?.description().key;
        let KnownBy::Artist(Some(id)) = &self.record.of.known_by else {
            return None;
        };
        // One that is no ID, or that stands for nobody, is not asked about.
        self.input().by(KeyKind::Artist, source)?;
        let is_looked_for = !services.sources_for(self.of().role()).is_empty();
        is_looked_for.then(|| (source, id.clone()))
    }

    fn link_facts(&self, services: &ArtworkServices) -> LinkFacts {
        let known = self.links.as_ref().zip(self.record.links.as_ref());
        let is_person = self.of().role() == ArtworkRole::Person;
        LinkFacts {
            provider: self.link_source(services).map(|(key, _)| key.to_owned()),
            asked_at_ms: known.map(|(_, stored)| stored.asked_at_ms),
            is_whole: known
                .is_some_and(|(links, _)| links.wikidata.is_some() && links.discogs.is_some()),
            // As a studio is that a credit names. It may be corrected.
            is_nobody: is_person
                && known.is_some_and(|(links, _)| links.kind == SubjectKind::Other),
        }
    }

    /// The same as [`link_source`](Self::link_source), before anybody is asked for pictures
    /// of them. `None` when that is known, for as long as it is to be believed.
    fn to_learn(
        &self,
        services: &ArtworkServices,
        now_ms: i64,
    ) -> Option<(&'static str, Identifier)> {
        let policy = services.policies.of(self.of().role());
        let is_due = self.link_facts(services).is_due(policy, now_ms);
        self.link_source(services).filter(|_| is_due)
    }

    /// What is known of this, as what is needed is worked out from it, with these keys.
    fn facts(&self, services: &ArtworkServices, keys: Vec<KeyFacts>) -> PictureFacts {
        let of = &self.record.of;
        let ids = match &of.known_by {
            KnownBy::Album { matched, .. } => {
                let MatchIds { edition, album } = &matched.ids;
                edition.iter().chain(album).cloned().collect()
            }
            KnownBy::Artist(id) => id.iter().cloned().collect(),
        };
        // Nor while there is only a suggestion, as a match may come of it.
        let is_matched = of.matched().is_some() && !of.is_suggested();
        PictureFacts {
            subject: match of.of {
                ArtworkOf::Cover(id) => SubjectId::Release(id),
                ArtworkOf::Portrait(id) | ArtworkOf::Header(id) => SubjectId::Artist(id),
                ArtworkOf::Person(_) => SubjectId::Person(of.of.key()),
            },
            role: self.of().role(),
            ids,
            own: of.own_art,
            is_unidentified: self.is_unidentified && !is_matched,
            links: self.link_facts(services),
            keys,
        }
    }

    fn key_facts(&self, key: &ArtworkKey, answer: Answer) -> KeyFacts {
        let by = key.asked_by();
        let stored = self.stored(&by).into_iter().flat_map(|of| &of.offers);
        KeyFacts {
            asked: Asked {
                key: key.key.clone(),
                answer,
            },
            references: stored.map(|of| of.offer.reference.clone()).collect(),
            value: by.value,
        }
    }

    /// What a step asks for, as it is noted by.
    fn need(&self, services: &ArtworkServices, step: &Step) -> Option<Need> {
        let of =
            |key: &ArtworkKey| self.facts(services, vec![self.key_facts(key, Answer::Unasked)]);
        match step {
            Step::Learn(..) => self.facts(services, Vec::new()).need(PictureStep::Learn),
            Step::Ask(key) => of(key).need(PictureStep::Ask(0)),
            Step::Download(key, offer) => {
                let facts = of(key);
                let mut references = facts.keys.iter().flat_map(|key| &key.references);
                let offer = references.position(|of| *of == offer.reference)?;
                facts.need(PictureStep::Download(At { key: 0, offer }))
            }
            Step::Keep(_) | Step::Show(_) | Step::Hide(_) => None,
        }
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

    /// What is known by a key.
    fn answer(&self, key: &ArtworkKey, now_ms: i64) -> Answer {
        match self.stored(&key.asked_by()) {
            None => key.first_answer(now_ms),
            Some(stored) if stored.offers.is_empty() => Answer::NotThere {
                at_ms: stored.asked_at_ms,
            },
            Some(stored) => {
                let offers = stored.offers.iter().map(|of| Offered {
                    picture: of.picture,
                    size: of.offer.size,
                });
                Answer::There(offers.collect())
            }
        }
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
            Next::Do(_) | Next::Identify | Next::Paused => ArtworkState::Waiting,
            Next::Until(_) => ArtworkState::Failed,
            Next::Nothing(_) => ArtworkState::Absent,
        };
        Outlook { state, next }
    }

    /// Notes which pictures could not be had within the hour.
    fn set_aside(core: &Core, facts: &mut PictureFacts) {
        let attempts = &core.reconciler().attempts;
        let mut failed = Vec::new();
        for (key, of) in facts.keys.iter().enumerate() {
            let Answer::There(offers) = &of.asked.answer else {
                continue;
            };
            let offers = offers.iter().enumerate();
            for (offer, _) in offers.filter(|(_, of)| of.picture == Picture::Pending) {
                let need = facts.need(PictureStep::Download(At { key, offer }));
                if need.is_some_and(|need| attempts.until(&need).is_some()) {
                    failed.push((key, offer));
                }
            }
        }
        for (key, offer) in failed {
            let answer = facts.keys.get_mut(key).map(|of| &mut of.asked.answer);
            if let Some(Answer::There(offers)) = answer
                && let Some(offer) = offers.get_mut(offer)
            {
                offer.picture = Picture::NotNow;
            }
        }
    }

    fn next(&self, core: &Core, services: &ArtworkServices) -> Next {
        let now_ms = core.clock_ms();
        let shown = self.record.shown.as_ref();
        let hide = |shown: &ShownPicture| Next::Do(Box::new(Step::Hide(shown.clone())));
        if let Some(shown) = shown.filter(|shown| !self.shows_its_own(shown)) {
            return hide(shown);
        }
        let of = self.of();
        let policy = services.policies.of(of.role());
        // Who refused the listener's token is not asked for anything more.
        let sources: Vec<_> = {
            let availability = lock(&core.reconciler().availability);
            let sources = services.sources_for(of.role()).iter();
            sources
                .filter(|of| !availability.denied.contains(of.description().key))
                .cloned()
                .collect()
        };
        let input = self.input();
        let mut keys = artwork_keys(&*input, policy, &sources);
        let known = keys.iter().map(|key| {
            let answer = if self.needs_refresh(key, services) {
                Answer::Unasked
            } else {
                self.answer(key, now_ms)
            };
            self.key_facts(key, answer)
        });
        let mut known: Vec<KeyFacts> = known.collect();
        // The pictures of a linked release are others than they were.
        let is_changed = |key: &&ArtworkKey| {
            let told = key.told.as_deref();
            let told = told.map(|told| stored_offers(of.role(), told));
            told.zip(self.stored(&key.asked_by()))
                .is_some_and(|(told, stored)| !is_as_told(&stored.offers, &told))
        };
        let changed = keys.iter().find(is_changed).cloned();
        // A cover of a service that is not asked any more keeps its place.
        let kept = kept_keys(&*input, policy, &keys, &self.record.answers);
        known.extend(kept.iter().map(|key| self.key_facts(key, self.kept(key))));
        keys.extend(kept);
        let mut facts = self.facts(services, known);
        Self::set_aside(core, &mut facts);
        let in_force = needs::Policy {
            identification: None,
            artwork: &[policy],
            now_ms,
        };
        let library = LibraryFacts {
            pictures: vec![facts],
            ..LibraryFacts::default()
        };
        let [facts] = &library.pictures[..] else {
            return Next::Nothing(None);
        };
        // There is one at most, as each goes by the answer to the one before.
        let need = needs::needs(&library, &in_force, &[]).pop_first();
        let picture_step = facts.step(policy, now_ms);
        let is_unknown = facts.links.asked_at_ms.is_none();
        match picture_step {
            PictureStep::Identify => return Next::Identify,
            PictureStep::Learn if is_unknown => {}
            // What was found before that was known goes.
            _ if facts.links.is_nobody && shown.is_some() => {
                return shown.map_or(Next::Nothing(None), hide);
            }
            _ => {
                if let Some(key) = changed.filter(|_| !facts.links.is_nobody) {
                    return Next::Do(Box::new(Step::Keep(key)));
                }
            }
        }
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
        let asked: Vec<Asked> = facts.keys.iter().map(|key| key.asked.clone()).collect();
        let step = match picture_step {
            PictureStep::Ask(at) => keys.get(at).map(|key| Step::Ask(key.clone())),
            PictureStep::Download(At { key, offer }) => keys.get(key).map(|key| {
                let stored = self.stored(&key.asked_by());
                match stored.and_then(|stored| stored.offers.get(offer)) {
                    Some(of) => Step::Download(key.clone(), of.offer.clone()),
                    None => Step::Keep(key.clone()),
                }
            }),
            PictureStep::Learn if unfit.is_some() && !is_unknown => {
                return unfit.map_or(Next::Nothing(None), hide);
            }
            PictureStep::Learn => {
                let by = self.link_source(services);
                by.map(|(source, id)| Step::Learn(source, id))
            }
            PictureStep::Identify => return Next::Identify,
            PictureStep::Done(at) => {
                if let Some(next) = show(at) {
                    return next;
                }
                if let Some(unfit) = unfit.filter(|_| at.is_none()) {
                    return hide(unfit);
                }
                if facts.links.is_nobody {
                    return Next::Nothing(None);
                }
                let stored = self.record.links.as_ref().filter(|_| at.is_none());
                let learns_at = stored.map(|links| policy.outdated_at(links.asked_at_ms));
                let learns_at = learns_at.filter(|at| *at > now_ms);
                let asks_again = policy.asks_again_at(&asked).into_iter().chain(learns_at);
                return Next::Nothing(asks_again.min());
            }
        };
        let Some(step) = step else {
            return Next::Nothing(None);
        };
        let Some(waits) = need.and_then(|need| waits(core, step.service(), &need)) else {
            return Next::Do(Box::new(step));
        };
        // Nobody is asked in its place. What is here already shows meanwhile where nothing
        // does, and sends nobody anything.
        let is_open = shown.is_none() || unfit.is_some();
        let is_picture = !matches!(step, Step::Learn(..));
        let meanwhile = policy
            .automatic(&asked, self.record.of.own_art)
            .filter(|_| is_open && is_picture);
        show(meanwhile).unwrap_or(waits)
    }
}

/// What this need waits for, if it cannot be asked for now.
fn waits(core: &Core, service: &str, need: &Need) -> Option<Next> {
    let now = Instant::now();
    let availability = lock(&core.reconciler().availability);
    let Some(opens) = availability.opens(now, service) else {
        let is_paused = availability.pauses.contains(service);
        return Some(if is_paused {
            Next::Paused
        } else {
            Next::Nothing(None)
        });
    };
    let until = core.reconciler().attempts.until(need);
    let at = until.map_or(opens, |until| until.max(opens));
    (at > now).then_some(Next::Until(at))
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
    let sources: Vec<&str> = CREDIT_SOURCES.iter().map(|known| known.key).collect();
    let lookups = core.services.providers.online.is_some();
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
        let online = core.services.providers.online.as_ref();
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
    let far: Vec<(ArtworkState, bool)> = match &core.services.providers.artwork {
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
    let Some(services) = &core.services.providers.artwork else {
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
        look_for(core, wanted);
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

/// What a picture is looked for.
#[derive(Debug)]
pub(crate) enum Search {
    /// This album, artist or person, as far as this service can be asked, or for what is
    /// done here.
    For(String, Box<Wanted>),
    /// The one that a listener picked.
    Pick(MissingPick),
}

/// Works out what there is to do. There is nothing while a scan runs, which has
/// yet to say which albums have art. Its end wakes the stage.
pub(crate) fn plan(core: &Core) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let Some(services) = &core.services.providers.artwork else {
        return Ok(plan);
    };
    if core.is_scanning() {
        return Ok(plan);
    }
    let now = Instant::now();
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
    let push = |plan: &mut Plan, step: &Step, wanted: Wanted| {
        let search = Search::For(step.service().to_owned(), Box::new(wanted));
        plan.push(step.service(), Task::Picture(Box::new(search)));
    };
    let mut seen = BTreeSet::new();
    for pick in picks.into_iter().filter(|pick| seen.insert(pick.decision)) {
        match pick_opens(core, services, &pick, now) {
            Some(at) if at > now => plan.waits_until(at),
            Some(_) => {
                let service = pick.picked.source.clone();
                plan.push(&service, Task::Picture(Box::new(Search::Pick(pick))));
            }
            None => {}
        }
    }
    // The people of the page that is open go before the rest.
    for (of, next) in people {
        match next {
            Some((wanted, Next::Do(step))) => push(&mut plan, &step, wanted),
            Some((_, Next::Until(at))) => plan.waits_until(at),
            Some((_, Next::Paused)) => {}
            // They have one by now, or nobody has any.
            _ => core.artwork().is_done_with(of),
        }
    }
    let mut asks_again_ms: Option<i64> = None;
    let mut now_do = Vec::new();
    let places = surveys
        .into_iter()
        .flat_map(|of| of.into_iter().enumerate());
    for (place, (wanted, outlook)) in places {
        match outlook.next {
            Next::Do(step) => now_do.push((place, step, wanted)),
            Next::Until(at) => plan.waits_until(at),
            Next::Nothing(Some(at)) => {
                asks_again_ms = Some(asks_again_ms.map_or(at, |of| of.min(at)));
            }
            // The stage is woken once it is.
            Next::Identify | Next::Paused | Next::Nothing(None) => {}
        }
    }
    plan.looks_at = asks_again_ms.map(|at| {
        let ahead = at.saturating_sub(core.clock_ms()).max(0);
        now + Duration::from_millis(ahead.unsigned_abs())
    });
    let looked_at = *lock(&core.artwork().looked_at);
    // Covers, portraits and headers take turns, so that none waits for all the others.
    now_do.sort_by_key(|(place, _, wanted)| (wanted.of().library_id() != looked_at, *place));
    for (_, step, wanted) in now_do {
        push(&mut plan, &step, wanted);
    }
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
    let opens = lock(&core.reconciler().availability).opens(now, source.description().key)?;
    let tried = lock(&core.artwork().picks).get(&pick.decision).copied();
    match tried {
        Some(tried) if tried.is_gone => None,
        Some(tried) => Some(opens.max(tried.at + RETRY_AFTER)),
        None => Some(opens),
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

// Only what is looked for in the background gives way to a listener who looks. Withdraw
// queued sends at admission without discarding an in-flight reply.
tokio::task_local! {
    static LOOKS: watch::Receiver<usize>;
}

pub(crate) fn superseded() -> bool {
    LOOKS
        .try_with(|looks| looks.has_changed().unwrap_or(true))
        .unwrap_or(false)
}

/// Looks for one picture, for as long as its service is the one to ask.
pub(crate) async fn carry(core: &Arc<Core>, search: Search) -> Result<bool, Error> {
    let Some(services) = &core.services.providers.artwork else {
        return Ok(false);
    };
    let looks = core.artwork().looks();
    if *looks.borrow() > 0 {
        return Ok(true);
    }
    let asking = Asking {
        core,
        services,
        priority: Priority::Background,
    };
    let done = async {
        match search {
            Search::Pick(pick) => asking.fetch_pick(pick).await,
            Search::For(service, wanted) => asking.look_for(&service, *wanted).await,
        }
    };
    LOOKS.scope(looks, done).await?;
    Ok(true)
}

/// Asks the services for pictures, and stores what comes of it.
#[derive(Clone, Copy)]
struct Asking<'a> {
    core: &'a Arc<Core>,
    services: &'a ArtworkServices,
    priority: Priority,
}

impl Asking<'_> {
    async fn look_for(&self, service: &str, mut wanted: Wanted) -> Result<(), Error> {
        let Self { core, services, .. } = *self;
        // The other picture of the artist may have come with an answer for this one, and
        // what they link to with one for whoever is credited by the same ID.
        while self.read_again(&mut wanted).await? {
            let step = match wanted.next(core, services) {
                Next::Do(step) if ["", service].contains(&step.service()) => step,
                Next::Nothing(_) => {
                    // At once, so that reading the same album again wakes nobody.
                    core.artwork().is_done_with(wanted.of());
                    return Ok(());
                }
                _ => return Ok(()),
            };
            if core.is_stopping() || superseded() {
                return Ok(());
            }
            let mut asking = *self;
            if let Some(view) = *lock(&core.artwork().looked_at)
                && wanted.of().library_id() == Some(view)
            {
                asking.priority = Priority::InView;
            }
            asking.take(&wanted, *step).await?;
            core.lookup_hints().counted();
        }
        Ok(())
    }

    /// Reads what is stored again. Says whether it still is what it was planned as: if
    /// not, it is worked out again what it is looked for by, if it is.
    async fn read_again(&self, wanted: &mut Wanted) -> Result<bool, Error> {
        let of = wanted.of();
        let record = move |_: &Core, _: &_, library: &LibraryStore| library.artwork_record(of);
        let record = self.library(record).await?.flatten();
        let is_same = |record: &ArtworkRecord| record.of == wanted.record.of && !record.is_chosen;
        let Some(record) = record.filter(is_same) else {
            return Ok(false);
        };
        wanted.links = record.links.as_ref().and_then(artist_links_in);
        wanted.record = record;
        Ok(true)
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

    async fn take(&self, wanted: &Wanted, step: Step) -> Result<(), Error> {
        let of = wanted.of();
        let need = wanted.need(self.services, &step);
        match step {
            Step::Learn(source, artist) => self.learn(need, source, artist).await,
            Step::Ask(key) => {
                let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
                    return Ok(());
                };
                let said = source.offers(&key.by, self.priority);
                // It is the same answer for the other picture of an artist.
                let other = sibling(of).zip(need.clone()).map(|(of, need)| Need {
                    operation: Operation::Offers(of.role(), key.key.kind),
                    ..need
                });
                let needs = need.into_iter().chain(other).collect::<Vec<_>>();
                match self.request(said).await {
                    Some(Ok(offers)) => {
                        self.keep(wanted, &key, &offers).await?;
                        for need in &needs {
                            self.core
                                .reconciler()
                                .attempts
                                .answered(self.core, need)
                                .await;
                        }
                    }
                    Some(Err(error)) => {
                        for need in &needs {
                            self.came_to_nothing(need, &error).await;
                        }
                    }
                    None => {}
                }
                Ok(())
            }
            Step::Keep(key) => {
                let told = key.told.as_deref().unwrap_or_default();
                self.keep(wanted, &key, told).await
            }
            Step::Download(key, offer) => self.download(wanted, need, key, offer).await,
            Step::Show(offer) => {
                let shown = offer.clone();
                let shows = self.library(move |core, server, library| {
                    usable(core.covers().show_fetched_picture(library, server, shown))
                });
                // The cache has lost it since it was stored. It is not downloaded at once.
                if let Some(Ok(false) | Err(_)) = shows.await? {
                    self.put_off(wanted, &offer);
                }
                Ok(())
            }
            Step::Hide(shown) => {
                let hide = self.library(move |_, _, library| library.hide_artwork(of, shown));
                hide.await.map(drop)
            }
        }
    }

    /// `None` when the server stops.
    async fn request<T>(
        &self,
        said: impl Future<Output = Result<T, SourceError>>,
    ) -> Option<Result<T, SourceError>> {
        let mut stop = self.core.shutdown_signal();
        tokio::select! {
            biased;
            () = stopped(&mut stop) => None,
            said = said => Some(said),
        }
    }

    /// Notes that a request gave nothing. One on hold is no failure of the album's or the
    /// artist's.
    async fn came_to_nothing(&self, need: &Need, error: &SourceError) {
        let attempts = &self.core.reconciler().attempts;
        if !error.is_held() {
            attempts.failed(self.core, need, error.to_string()).await;
        } else if let Some(wait) = error.retry_after() {
            attempts.put_off(need, Instant::now() + wait);
        }
    }

    /// Has a picture that was offered downloaded no sooner than in an hour.
    fn put_off(&self, wanted: &Wanted, id: &OfferId) {
        let mut keys = wanted.record.answers.iter().filter(|of| of.by == id.by);
        let offers = keys.next().into_iter().flat_map(|of| &of.offers);
        let mut offers = offers.map(|of| &of.offer);
        let offer = offers.find(|of| of.reference == id.reference);
        let input = wanted.input();
        let rule = Rule {
            source: &id.by.source,
            kind: id.by.kind,
        };
        let step = input.key_of(rule).zip(offer.cloned());
        let step = step.map(|(key, offer)| Step::Download(key, offer));
        if let Some(need) = step.and_then(|step| wanted.need(self.services, &step)) {
            let attempts = &self.core.reconciler().attempts;
            attempts.put_off(&need, Instant::now() + RETRY_AFTER);
        }
    }

    /// Asks what an artist is and links to, and stores that.
    async fn learn(
        &self,
        need: Option<Need>,
        source: &'static str,
        artist: Identifier,
    ) -> Result<(), Error> {
        let Some(links) = &self.services.links else {
            return Ok(());
        };
        let id = ExternalId::new(&artist.scheme, &artist.value);
        match self.request(links.links(&id, self.priority)).await {
            None => {}
            Some(Ok(links)) => {
                self.library(move |_, _, library| store_links(library, source, artist, links))
                    .await?;
                if let Some(need) = &need {
                    self.core
                        .reconciler()
                        .attempts
                        .answered(self.core, need)
                        .await;
                }
            }
            Some(Err(error)) => {
                if let Some(need) = &need {
                    self.came_to_nothing(need, &error).await;
                }
            }
        }
        Ok(())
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
        self.request(said).await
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
        need: Option<Need>,
        key: ArtworkKey,
        offer: ArtworkOffer,
    ) -> Result<(), Error> {
        let (of, state) = (wanted.of(), wanted.record.of.clone());
        let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
            return Ok(());
        };
        // Whatever comes of it, it is not downloaded again at once.
        let put_off = || {
            if let Some(need) = &need {
                let attempts = &self.core.reconciler().attempts;
                attempts.put_off(need, Instant::now() + RETRY_AFTER);
            }
        };
        // A record has no such picture as one that waits.
        let Some(picture) = key.picture(of.role(), &offer) else {
            put_off();
            return Ok(());
        };
        let file = match self.fetch(source, &picture).await {
            None => return Ok(()),
            Some(Err(error)) => {
                if let Some(need) = &need {
                    self.came_to_nothing(need, &error).await;
                }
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
        put_off();
        Ok(())
    }

    /// Downloads a picture that a listener picked, by what the choice says of it, and
    /// has it show. A portrait without a face shows by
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
            // It is as wanted once the service can be asked.
            Some(Err(error)) if error.is_held() => return Ok(()),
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
