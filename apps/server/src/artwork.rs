//! Finds a cover for each album that has no art of its own or only a small cover, and a
//! portrait and a header for each artist, in the background, and has them show. Somebody
//! that an album credits has a portrait looked for while a client has that album in focus. See "How
//! pictures are fetched" in docs/internals/artwork.md.
//!
//! It is a stage of `reconciler.rs`. Each answer is stored as it comes, and
//! `library.coverage` says how far it is.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use ritornel_contract::{AlbumRef, CoverageState, LibrarySubject};
use ritornel_engine::artist_links::{
    links_in as artist_links_in, needs_lineup_refresh, store_links,
};
use ritornel_engine::artwork::{
    AlbumCoverInput, Answer, ArtistInput, ArtworkAnswer, ArtworkKey, ArtworkOf, ArtworkOffer,
    ArtworkPolicy, ArtworkRecord, ArtworkRole, Asked, AskedBy, At, KeyKind, KnownBy, LinkedRelease,
    LookedFor, MatchedAlbum, MissingPick, OfferId, Offered, Picture, ShownPicture, StoredAnswer,
    StoredOffer, artwork_keys, kept_keys, kind_for, stored_offers,
};
use ritornel_engine::covers::CoverError;
use ritornel_engine::credit_page::links_in;
use ritornel_engine::credit_sources::{Credited, Matched, Stored, Subject, credits_in};
use ritornel_engine::identification::Identifier;
use ritornel_engine::needs::{
    self, KeyFacts, LibraryFacts, LinkFacts, Need, Operation, PictureFacts, ProviderFacts,
    SubjectId, picture_need,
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
use crate::reconciler::{Plan, RETRY_AFTER, Task};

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
    pub(crate) fn sources_for(&self, role: ArtworkRole) -> &[Arc<dyn PictureSource>] {
        if role == ArtworkRole::Cover || self.cuts_artists {
            return &self.sources;
        }
        &[]
    }

    /// Those that may be asked, by the settings, but for who refused the listener's token.
    fn providers(&self, denied: &BTreeSet<&str>) -> Vec<ProviderFacts> {
        let roles = ArtworkRole::ALL.into_iter();
        let roles = roles.filter(|role| !self.sources_for(*role).is_empty());
        let pictures: BTreeSet<_> = roles.collect();
        let links = self.links.iter().map(|of| ProviderFacts {
            key: of.description().key.to_owned(),
            links: true,
            ..ProviderFacts::default()
        });
        let sources = self.sources.iter().map(|of| of.description().key);
        let sources = sources.filter(|key| !denied.contains(key));
        let sources = sources.map(|key| ProviderFacts {
            key: key.to_owned(),
            pictures: pictures.clone(),
            ..ProviderFacts::default()
        });
        links.chain(sources).collect()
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

/// How many people who are credited are looked for at once, of all the albums in view.
const MAX_PEOPLE: usize = 256;

/// What this stage shares with the rest of the server.
#[derive(Debug, Default)]
pub(crate) struct Artwork {
    /// Tells when another picture shows for anything.
    shown: watch::Sender<()>,
    /// The choices whose picked picture is not at its address any more. It is not asked for
    /// again in this run, unless a listener looks at the pictures there are.
    gone: Mutex<HashSet<Id>>,
    /// What a listener has every service asked about.
    looks: look::Looks,
    cropper: crop::Cropper,
    /// Image IDs from earlier crop rules. Replacements have new IDs.
    pub(crate) old_crops: OnceLock<HashSet<Id>>,
    /// Missing originals are left alone until restart. One crop can have
    /// several sources, and the displayed image still needs its old ID.
    missing_originals: Mutex<HashSet<String>>,
    /// What is stored of releases at services, by the revision it was read at.
    read: Mutex<BTreeMap<Subject, Kept>>,
}

/// A stored release, or that it cannot be read, and the revision of what was read.
type Kept = (i64, Option<Arc<ReleaseCredits>>);

impl Artwork {
    pub(crate) fn old_crop(&self, image: Id) -> bool {
        self.old_crops.get().is_some_and(|old| old.contains(&image))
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

/// The other picture of the same artist, which a source tells of in the same answer.
fn sibling(of: ArtworkOf) -> Option<ArtworkOf> {
    match of {
        ArtworkOf::Portrait(id) => Some(ArtworkOf::Header(id)),
        ArtworkOf::Header(id) => Some(ArtworkOf::Portrait(id)),
        ArtworkOf::Cover(_) | ArtworkOf::Person(_) => None,
    }
}

/// Why a fetched picture candidate was rejected instead of stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RejectionReason {
    /// The picture host answered that the asset is gone (404 / 410).
    AssetNotFound,
    /// The download exceeded the size cap.
    TooLarge,
    /// The source returned an unreadable reply.
    UnreadableReply,
    /// The bytes did not decode as a supported picture within limits.
    DecodeFailed,
    /// The picture could not be cropped for this role.
    CropRejected,
    /// No face was detected on a portrait candidate that required one.
    NoFaceDetected,
    /// The primary candidate of a business/artwork-only credit had no face.
    PrimaryNoFace,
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
    /// Whether only the primary offer is tried (untyped Discogs-only credit appearing
    /// solely under `Artwork` or `Business`).
    primary_face_only: bool,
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
    state: CoverageState,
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
            primary_face_only: false,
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

    fn subject_kind(&self) -> SubjectKind {
        self.links
            .as_ref()
            .map_or(SubjectKind::Unknown, |links| links.kind)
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
            lacks_members: known.is_some_and(|(_, stored)| needs_lineup_refresh(stored)),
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

    /// What a source is asked for a picture of this, and by what.
    fn need(&self, source: &str, operation: Operation, by: &[&str]) -> Need {
        picture_need((self.subject(), &self.record.ids), source, operation, by)
    }

    fn subject(&self) -> SubjectId {
        match self.of() {
            ArtworkOf::Cover(id) => SubjectId::Release(id),
            ArtworkOf::Portrait(id) | ArtworkOf::Header(id) => SubjectId::Artist(id),
            of @ ArtworkOf::Person(_) => SubjectId::Person(of.key()),
        }
    }

    fn offers_need(&self, by: &AskedBy) -> Need {
        let operation = Operation::Offers(self.of().role(), by.kind);
        self.need(&by.source, operation, &[&by.value])
    }

    fn download_need(&self, by: &AskedBy, reference: &str) -> Need {
        let operation = Operation::Download(self.of().role(), by.kind);
        self.need(&by.source, operation, &[&by.value, reference])
    }

    /// What is known by a key. A picture that could not be had within the hour is set aside.
    fn key_facts(&self, core: &Core, key: &ArtworkKey, mut answer: Answer) -> KeyFacts {
        let by = key.asked_by();
        let references: Vec<String> = match self.stored(&by) {
            Some(stored) => {
                let offers = stored.offers.iter();
                offers.map(|of| of.offer.reference.clone()).collect()
            }
            None => {
                let told = key.told.iter().flatten();
                told.map(|of| of.reference.clone()).collect()
            }
        };
        if let Answer::There(offers) = &mut answer {
            let attempts = &core.reconciler().attempts;
            for (offer, reference) in offers.iter_mut().zip(&references) {
                let need = || self.download_need(&by, reference);
                if offer.picture == Picture::Pending && attempts.until(&need()).is_some() {
                    offer.picture = Picture::NotNow;
                }
            }
        }
        KeyFacts {
            asked: Asked {
                key: key.key.clone(),
                answer,
            },
            references,
            value: by.value,
        }
    }

    /// How what is needed is had. A picture that a release's credits tell of is stored
    /// before it is downloaded.
    fn step(
        &self,
        services: &ArtworkServices,
        need: &Need,
        mut keys: impl Iterator<Item = ArtworkKey>,
    ) -> Option<Step> {
        let mut key_of =
            |kind: KeyKind| keys.find(|of| (&of.key.source, of.key.kind) == (&need.provider, kind));
        match need.operation {
            Operation::Links => {
                let by = self.link_source(services);
                by.map(|(source, id)| Step::Learn(source, id))
            }
            Operation::Offers(_, kind) => key_of(kind).map(Step::Ask),
            Operation::Download(_, kind) => {
                let key = key_of(kind)?;
                let by = key.asked_by();
                let Some(stored) = self.stored(&by) else {
                    return Some(Step::Keep(key));
                };
                let mut offers = stored.offers.iter().map(|of| &of.offer);
                let offer = offers.find(|of| self.download_need(&by, &of.reference) == *need)?;
                Some(Step::Download(key, offer.clone()))
            }
            Operation::Identify | Operation::Credits | Operation::Editions | Operation::Pick => {
                None
            }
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
    fn answer(
        &self,
        key: &ArtworkKey,
        now_ms: i64,
        refresh: impl Fn(&StoredOffer) -> bool,
    ) -> Answer {
        match self.stored(&key.asked_by()) {
            None => key.first_answer(now_ms),
            Some(stored) if stored.offers.is_empty() => Answer::NotThere {
                at_ms: stored.asked_at_ms,
            },
            Some(stored) => {
                let limit = if self.primary_face_only {
                    1
                } else {
                    stored.offers.len()
                };
                // Only the search treats an old crop as pending. Its offer still
                // owns the displayed image while the service is unavailable.
                let offers = stored.offers.iter().take(limit).map(|of| Offered {
                    picture: if refresh(of) {
                        Picture::Pending
                    } else {
                        of.picture
                    },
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

    /// How far this is, by the policy and by what is in the way now.
    fn outlook(&self, core: &Core, services: &ArtworkServices) -> Outlook {
        let next = self.next(core, services);
        let state = match &next {
            _ if self.record.shown.is_some() => CoverageState::Fetched,
            Next::Do(_) | Next::Identify => CoverageState::Waiting,
            Next::Paused => CoverageState::Paused,
            Next::Until(_) => CoverageState::Failed,
            // Nobody was asked, as nothing that is known leads to anybody who can be.
            Next::Nothing(_) if self.record.answers.is_empty() => CoverageState::Blocked,
            Next::Nothing(_) => CoverageState::Absent,
        };
        Outlook { state, next }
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
        let denied = lock(&core.reconciler().availability).denied.clone();
        let sources = services.sources_for(of.role()).iter();
        let sources = sources.filter(|of| !denied.contains(of.description().key));
        let sources: Vec<_> = sources.cloned().collect();
        let input = self.input();
        let mut keys = artwork_keys(&*input, policy, &sources);
        let known = keys.iter().map(|key| {
            let answer = if self.needs_refresh(key, services) {
                Answer::Unasked
            } else {
                self.answer(key, now_ms, |saved| {
                    let artwork = core.artwork();
                    saved.image.is_some_and(|image| artwork.old_crop(image))
                        && saved.offer.address.as_ref().is_some_and(|address| {
                            !lock(&artwork.missing_originals).contains(address)
                        })
                })
            };
            self.key_facts(core, key, answer)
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
        known.extend(kept.iter().map(|key| {
            let answer = self.answer(key, now_ms, |_| false).kept();
            self.key_facts(core, key, answer)
        }));
        keys.extend(kept);
        let asked: Vec<Asked> = known.iter().map(|key| key.asked.clone()).collect();
        let links = self.link_facts(services);
        let (is_nobody, is_unknown) = (links.is_nobody, links.asked_at_ms.is_none());
        // One with only a suggestion still is, as a match may come of it.
        let is_matched = self.record.of.matched().is_some() && !self.record.of.is_suggested();
        let is_unidentified = self.is_unidentified && !is_matched;
        let need = {
            let library = LibraryFacts {
                pictures: vec![PictureFacts {
                    subject: self.subject(),
                    role: of.role(),
                    ids: self.record.ids.clone(),
                    own: self.record.of.own_art,
                    is_unidentified,
                    links,
                    keys: known,
                }],
                ..LibraryFacts::default()
            };
            let in_force = needs::Policy {
                identification: None,
                artwork: &[policy],
                now_ms,
            };
            // There is one at most, as each goes by the answer to the one before.
            needs::needs(&library, &in_force, &services.providers(&denied)).pop_first()
        };
        if is_unidentified {
            return Next::Identify;
        }
        let learns = need.as_ref().map(|need| need.operation) == Some(Operation::Links);
        if !(learns && is_unknown) {
            match (shown, changed) {
                // What was found before that was known goes.
                (Some(shown), _) if is_nobody => return hide(shown),
                (_, Some(key)) if !is_nobody => return Next::Do(Box::new(Step::Keep(key))),
                _ => {}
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
        let unfit = shown.filter(|shown| {
            !core.artwork().old_crop(shown.image) && !self.shows_what_may(shown, policy)
        });
        // The best of what is here by now.
        let here = || policy.automatic(&asked, self.record.of.own_art);
        let Some(need) = need else {
            let at = here().filter(|_| !is_nobody);
            if let Some(next) = show(at) {
                return next;
            }
            if let Some(unfit) = unfit.filter(|_| at.is_none()) {
                return hide(unfit);
            }
            if is_nobody {
                return Next::Nothing(None);
            }
            let stored = self.record.links.as_ref().filter(|_| at.is_none());
            let learns_at = stored.map(|links| policy.outdated_at(links.asked_at_ms));
            let learns_at = learns_at.filter(|at| *at > now_ms);
            let asks_again = policy.asks_again_at(&asked).into_iter().chain(learns_at);
            return Next::Nothing(asks_again.min());
        };
        // What is here shows before a group is asked about once more for its members.
        if learns
            && !is_unknown
            && !is_nobody
            && let Some(next) = show(here())
        {
            return next;
        }
        if let Some(unfit) = unfit.filter(|_| learns && !is_unknown) {
            return hide(unfit);
        }
        let Some(step) = self.step(services, &need, keys.iter().cloned()) else {
            return Next::Nothing(None);
        };
        let waits = waits(core, &need).filter(|_| !matches!(step, Step::Keep(_)));
        let Some(waits) = waits else {
            return Next::Do(Box::new(step));
        };
        // Nobody is asked in its place. What is here already shows meanwhile where nothing
        // does, and sends nobody anything.
        let is_open = (shown.is_none() || unfit.is_some()) && !learns;
        show(is_open.then(here).flatten()).unwrap_or(waits)
    }
}

/// What this need waits for, if it cannot be asked for now.
fn waits(core: &Core, need: &Need) -> Option<Next> {
    let now = Instant::now();
    let availability = lock(&core.reconciler().availability);
    let Some(opens) = availability.opens(now, &need.provider) else {
        let is_paused = availability.pauses.contains(&need.provider);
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
    let lookups = core.providers().online.is_some();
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
        let providers = core.providers();
        let online = providers.online.as_ref();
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

/// How far the search for a picture is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Far {
    /// How far.
    pub(crate) state: CoverageState,
    /// Whether anybody is still to be asked, or a picture to be downloaded.
    pub(crate) is_left: bool,
    /// When that may be, where it may not now.
    pub(crate) retry_at: Option<Instant>,
}

/// How far each album or artist is that a picture of this role is looked for. It asks nobody
/// and changes nothing that the stage goes by. People who are only credited are not among
/// them, as nobody is to have a portrait before their album is looked at.
pub(crate) fn far(
    core: &Core,
    library: &LibraryStore,
    role: ArtworkRole,
) -> Result<BTreeMap<Id, Far>, Error> {
    let providers = core.providers();
    let far: Vec<(ArtworkOf, Far)> = match &providers.artwork {
        Some(services) => survey(core, library, services, role)?
            .into_iter()
            .map(|(wanted, of)| {
                let retry_at = match of.next {
                    Next::Until(at) => Some(at),
                    _ => None,
                };
                let far = Far {
                    state: of.state,
                    is_left: !matches!(of.next, Next::Nothing(_)),
                    retry_at,
                };
                (wanted.of(), far)
            })
            .collect(),
        None => {
            let shown = library.artwork_wanted(role)?.into_iter();
            let shown = shown.map(|of| {
                let state = match of.shown {
                    Some(_) => CoverageState::Fetched,
                    None => CoverageState::Off,
                };
                let far = Far {
                    state,
                    is_left: false,
                    retry_at: None,
                };
                (of.of.of, far)
            });
            shown.collect()
        }
    };
    let far = far.into_iter();
    Ok(far
        .filter_map(|(of, far)| Some((of.library_id()?, far)))
        .collect())
}

/// Whoever is credited on an album that is in view and has no portrait, in the order of its
/// page, with the focuses that they are looked for because of and whether they are an
/// untyped Discogs-only credit appearing solely under `Artwork` or `Business`. Nobody else
/// is looked for.
fn people_in_view(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
) -> Result<Vec<(ArtworkOf, Vec<LibrarySubject>, bool)>, Error> {
    let mut people: Vec<(ArtworkOf, Vec<LibrarySubject>, bool)> = Vec::new();
    if services.sources_for(ArtworkRole::Person).is_empty() {
        return Ok(people);
    }
    for (subject, album) in core.reconciler().focuses.view().albums {
        for (person, primary_only) in core.people_without_portrait(library, album)? {
            let person = ArtworkOf::Person(person);
            match people.iter_mut().find(|(of, ..)| *of == person) {
                Some((_, subjects, only)) => {
                    subjects.push(subject);
                    *only &= primary_only;
                }
                None => people.push((person, vec![subject], primary_only)),
            }
        }
    }
    people.truncate(MAX_PEOPLE);
    Ok(people)
}

/// Somebody credited, and what is next for a portrait of them. `None` when nothing is.
fn next_for(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    of: ArtworkOf,
    primary_face_only: bool,
) -> Result<Option<(Wanted, Next)>, Error> {
    let record = library.artwork_record(of)?;
    let next = record.map(Wanted::new).map(|mut wanted| {
        wanted.primary_face_only = primary_face_only;
        let next = wanted.next(core, services);
        (wanted, next)
    });
    Ok(next.filter(|(_, next)| !matches!(next, Next::Nothing(_))))
}

/// What a picture is looked for.
#[derive(Debug)]
pub(crate) enum Search {
    /// This album, artist or person, as far as this service can be asked, or for what is
    /// done here. Somebody who is only credited is looked for because of these focuses, and
    /// for as long as one of them lasts. There are none of anything else.
    For(String, Box<Wanted>, Vec<LibrarySubject>),
    /// The one that a listener picked.
    Pick(MissingPick),
}

/// Works out what there is to do. There is nothing while a scan runs, which has
/// yet to say which albums have art. Its end wakes the stage.
pub(crate) fn plan(core: &Core) -> Result<Plan, Error> {
    let mut plan = Plan::default();
    let providers = core.providers();
    let Some(services) = &providers.artwork else {
        return Ok(plan);
    };
    if core.is_scanning() {
        return Ok(plan);
    }
    let now = Instant::now();
    let survey = core.with_library(|_, library| {
        let roles = ArtworkRole::OF_LIBRARY.into_iter();
        let surveys = roles.map(|role| survey(core, library, services, role));
        let people = people_in_view(core, library, services)?.into_iter();
        let people = people.map(|(of, subjects, primary_face_only)| {
            let next = next_for(core, library, services, of, primary_face_only)?;
            Ok(next.map(|next| (next, subjects)))
        });
        Ok::<_, Error>((
            library.missing_picks()?,
            surveys.collect::<Result<Vec<_>, _>>()?,
            people.collect::<Result<Vec<_>, Error>>()?,
        ))
    });
    let (picks, surveys, people) = survey.transpose()?.unwrap_or_default();
    let push = |plan: &mut Plan, step: &Step, wanted: Wanted, because_of| {
        plan.push_first(step.service(), || {
            let service = step.service().to_owned();
            let search = Search::For(service, Box::new(wanted), because_of);
            Task::Picture(Box::new(search))
        });
    };
    let mut seen = BTreeSet::new();
    for pick in picks.into_iter().filter(|pick| seen.insert(pick.decision)) {
        match pick_opens(core, services, &pick, now) {
            Some(at) if at > now => plan.waits_until(at),
            Some(_) => {
                let service = pick.picked.source.clone();
                plan.push_first(&service, || Task::Picture(Box::new(Search::Pick(pick))));
            }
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
    // Covers, portraits and headers take turns, so that none waits for all the others.
    now_do.sort_by_key(|(place, _, _)| *place);
    let view = core.reconciler().focuses.view();
    let (in_view, others): (Vec<_>, Vec<_>) = now_do
        .into_iter()
        .partition(|(_, _, wanted)| view.has(wanted.of()));
    for (_, step, wanted) in in_view {
        push(&mut plan, &step, wanted, Vec::new());
    }
    // The people of an album that is in view go after its cover, and before the rest.
    for ((wanted, next), subjects) in people.into_iter().flatten() {
        match next {
            Next::Do(step) => push(&mut plan, &step, wanted, subjects),
            Next::Until(at) => plan.waits_until(at),
            // They have one by now, or nobody has any.
            Next::Paused | Next::Identify | Next::Nothing(_) => {}
        }
    }
    for (_, step, wanted) in others {
        push(&mut plan, &step, wanted, Vec::new());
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
    if lock(&core.artwork().gone).contains(&pick.decision) {
        return None;
    }
    let until = core.reconciler().attempts.until(&pick_need(pick));
    Some(until.map_or(opens, |until| until.max(opens)))
}

/// The download of a picked picture. It is the same for all that the choice is for.
fn pick_need(pick: &MissingPick) -> Need {
    let address = pick.picked.address.as_deref().unwrap_or_default();
    let of = (SubjectId::Choice(pick.decision), &BTreeSet::new());
    let by = [&*pick.picked.asset, address];
    picture_need(of, &pick.picked.source, Operation::Pick, &by)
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

/// What a search in the background goes on for.
struct Grounds {
    /// It gives way to a listener who looks.
    looks: watch::Receiver<usize>,
    /// It ends with the last of these focuses, if it is because of any.
    because_of: Vec<LibrarySubject>,
}

// Withdraw queued sends at admission without discarding an in-flight reply.
tokio::task_local! {
    static GROUNDS: Grounds;
}

pub(crate) fn superseded(core: &Core) -> bool {
    let is_over = |of: &Grounds| {
        let is_in_focus = || core.reconciler().focuses.has_any(&of.because_of);
        of.looks.has_changed().unwrap_or(true) || !of.because_of.is_empty() && !is_in_focus()
    };
    GROUNDS.try_with(is_over).unwrap_or(false)
}

/// Looks for one picture, for as long as its service is the one to ask.
pub(crate) async fn carry(core: &Arc<Core>, search: Search) -> Result<bool, Error> {
    let providers = core.providers();
    let Some(services) = &providers.artwork else {
        return Ok(false);
    };
    let looks = core.artwork().looks();
    if *looks.borrow() > 0 {
        return Ok(true);
    }
    let because_of = match &search {
        Search::For(_, _, because_of) => because_of.clone(),
        Search::Pick(_) => Vec::new(),
    };
    let asking = Asking {
        core,
        services,
        priority: match because_of.is_empty() {
            true => Priority::Background,
            false => Priority::InView,
        },
    };
    let done = async {
        match search {
            Search::Pick(pick) => asking.fetch_pick(pick).await,
            Search::For(service, wanted, _) => {
                // What is set otherwise meanwhile is planned again with who is asked then.
                let is_current = || Arc::ptr_eq(&providers, &core.providers());
                asking.look_for(&service, *wanted, is_current).await
            }
        }
    };
    GROUNDS.scope(Grounds { looks, because_of }, done).await?;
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
    async fn look_for(
        &self,
        service: &str,
        mut wanted: Wanted,
        is_current: impl Fn() -> bool,
    ) -> Result<(), Error> {
        let Self { core, services, .. } = *self;
        // The other picture of the artist may have come with an answer for this one, and
        // what they link to with one for whoever is credited by the same ID.
        while self.read_again(&mut wanted).await? {
            let step = match wanted.next(core, services) {
                Next::Do(step) if ["", service].contains(&step.service()) => step,
                _ => return Ok(()),
            };
            if core.is_stopping() || superseded(core) || !is_current() {
                return Ok(());
            }
            let mut asking = *self;
            if core.reconciler().focuses.view().has(wanted.of()) {
                asking.priority = Priority::InView;
            }
            let may_go_on = asking.take(&wanted, *step).await?;
            core.provider_hints().changed();
            if !may_go_on {
                return Ok(());
            }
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

    /// Takes one step. Says whether the next may be taken by the same services: not once a
    /// request is held for as long as nothing is set otherwise, as that is no failure and
    /// would be made again at once.
    async fn take(&self, wanted: &Wanted, step: Step) -> Result<bool, Error> {
        let of = wanted.of();
        let attempts = &self.core.reconciler().attempts;
        match step {
            Step::Learn(source, artist) => {
                let need = wanted.need(source, Operation::Links, &[]);
                self.learn(&need, source, artist).await
            }
            Step::Ask(key) => {
                let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
                    return Ok(true);
                };
                let need = wanted.offers_need(&key.asked_by());
                // It is the same answer for the other picture of an artist.
                let other = sibling(of).map(|of| Need {
                    operation: Operation::Offers(of.role(), key.key.kind),
                    ..need.clone()
                });
                let needs = other.into_iter().chain([need]);
                let mut may_go_on = true;
                match self
                    .request(source.offers(&key.by, wanted.subject_kind(), self.priority))
                    .await
                {
                    Some(Ok(offers)) => {
                        if let Some(reason) = offers.empty_reason() {
                            let by = key.asked_by();
                            debug!(
                                subject = %of.key(),
                                role = of.role().name(),
                                source = %by.source,
                                key_kind = by.kind.name(),
                                lookup_key = %by.value,
                                ?reason,
                                "artwork source returned no offers"
                            );
                        }
                        let offers = offers.into_offers();
                        self.keep(wanted, &key, &offers).await?;
                        for need in needs {
                            attempts.answered(self.core, &need).await;
                        }
                    }
                    Some(Err(error)) => {
                        for need in needs {
                            may_go_on = self.came_to_nothing(&need, &error).await;
                        }
                    }
                    None => {}
                }
                Ok(may_go_on)
            }
            Step::Keep(key) => {
                let told = key.told.as_deref().unwrap_or_default();
                self.keep(wanted, &key, told).await?;
                Ok(true)
            }
            Step::Download(key, offer) => self.download(wanted, key, offer).await,
            Step::Show(offer) => {
                let shown = offer.clone();
                let shows = self.library(move |core, server, library| {
                    usable(core.covers().show_fetched_picture(library, server, shown))
                });
                // The cache has lost it since it was stored. It is not downloaded at once.
                if let Some(Ok(false) | Err(_)) = shows.await? {
                    let need = wanted.download_need(&offer.by, &offer.reference);
                    attempts.put_off(&need, Instant::now() + RETRY_AFTER);
                }
                Ok(true)
            }
            Step::Hide(shown) => {
                let hide = self.library(move |_, _, library| library.hide_artwork(of, shown));
                hide.await?;
                Ok(true)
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
    /// artist's. Says whether anything says when it may be made again.
    async fn came_to_nothing(&self, need: &Need, error: &SourceError) -> bool {
        let attempts = &self.core.reconciler().attempts;
        if !error.is_held() {
            attempts.failed(self.core, need, error.to_string()).await;
        } else if let Some(wait) = error.retry_after() {
            attempts.put_off(need, Instant::now() + wait);
        } else {
            return false;
        }
        true
    }

    /// Notes that a file came, whatever is made of it. A cache that is full may let go of it
    /// again, so it is not downloaded once more at once.
    async fn came(&self, need: &Need, stored: Result<Option<Id>, CoverError>) {
        if let Err(error) = stored {
            warn!(%error, "a downloaded picture could not be kept");
        }
        let attempts = &self.core.reconciler().attempts;
        attempts.answered(self.core, need).await;
        attempts.put_off(need, Instant::now() + RETRY_AFTER);
    }

    /// Asks what an artist is and links to, and stores that.
    async fn learn(
        &self,
        need: &Need,
        source: &'static str,
        artist: Identifier,
    ) -> Result<bool, Error> {
        let Some(links) = &self.services.links else {
            return Ok(true);
        };
        let id = ExternalId::new(&artist.scheme, &artist.value);
        match self.request(links.links(&id, self.priority)).await {
            None => {}
            Some(Ok(links)) => {
                self.library(move |_, _, library| store_links(library, source, artist, links))
                    .await?;
                let attempts = &self.core.reconciler().attempts;
                attempts.answered(self.core, need).await;
            }
            Some(Err(error)) => return Ok(self.came_to_nothing(need, &error).await),
        }
        Ok(true)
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

    /// Downloads a picture. `Some(Ok(Err(reason)))` is one that can never be used.
    async fn fetch(
        &self,
        source: &Arc<dyn PictureSource>,
        picture: &PictureOffer,
    ) -> Option<Result<Result<Download, RejectionReason>, SourceError>> {
        let said = async {
            match source.download(picture, self.priority).await {
                Ok(Some(file)) => Ok(Ok(file)),
                Ok(None) => Ok(Err(RejectionReason::AssetNotFound)),
                Err(error) if error.is_too_large() => Ok(Err(RejectionReason::TooLarge)),
                Err(error) if error.is_unreadable() => Ok(Err(RejectionReason::UnreadableReply)),
                Err(error) => Err(error),
            }
        };
        self.request(said).await
    }

    /// Cuts out of a file what is shown of it, if it is there and a picture that can be.
    /// An error is no word about the file. No store is held meanwhile, as it takes long
    /// to find a face, and to read the model for the first.
    async fn cut(
        &self,
        file: Result<Download, RejectionReason>,
        role: ArtworkRole,
        kind: SubjectKind,
    ) -> Result<Result<crop::Cut, RejectionReason>, CoverError> {
        let cut = self.core.run_in_flight(move |core| match file {
            Err(reason) => Ok(Err(reason)),
            Ok(download) => match opened(download) {
                Ok(bytes) => match core.artwork().cropper.cut(bytes, role, kind)? {
                    Some(cut) => Ok(Ok(cut)),
                    None => Ok(Err(RejectionReason::CropRejected)),
                },
                Err(reason) => Ok(Err(reason)),
            },
        });
        let failed = || Err(CoverError::Failed("it was not looked at".to_owned()));
        cut.await.unwrap_or_else(failed)
    }

    async fn download(
        &self,
        wanted: &Wanted,
        key: ArtworkKey,
        offer: ArtworkOffer,
    ) -> Result<bool, Error> {
        let (of, state) = (wanted.of(), wanted.record.of.clone());
        let Some(source) = self.services.by_key(of.role(), &key.key.source) else {
            return Ok(true);
        };
        let id = OfferId {
            of,
            by: key.asked_by(),
            reference: offer.reference.clone(),
        };
        let need = wanted.download_need(&id.by, &id.reference);
        let attempts = &self.core.reconciler().attempts;
        // A record has no such picture as one that waits.
        let Some(picture) = key.picture(of.role(), &offer) else {
            attempts.put_off(&need, Instant::now() + RETRY_AFTER);
            return Ok(true);
        };
        let file = match self.fetch(source, &picture).await {
            None => return Ok(true),
            Some(Err(error)) => {
                return Ok(self.came_to_nothing(&need, &error).await);
            }
            Some(Ok(file)) => file,
        };
        let old = wanted
            .stored(&id.by)
            .and_then(|answer| answer.offers.iter().find(|saved| saved.offer == offer))
            .and_then(|saved| saved.image)
            .filter(|image| self.core.artwork().old_crop(*image));
        // A provider can check the stored kind against its own. For framing a
        // credit, a disabled link source cannot exempt a portrait from detection.
        let kind = if of.role() == ArtworkRole::Person && self.services.links.is_none() {
            SubjectKind::Unknown
        } else {
            wanted.subject_kind()
        };
        let cut = match self.cut(file, of.role(), kind).await {
            Ok(Ok(cut)) if cut.only_picked => Err(if wanted.primary_face_only {
                RejectionReason::PrimaryNoFace
            } else {
                RejectionReason::NoFaceDetected
            }),
            Ok(cut) => cut,
            Err(error) => {
                self.came(&need, Err(error)).await;
                return Ok(true);
            }
        };
        if let Err(reason) = &cut {
            debug!(
                subject = %of.key(),
                role = of.role().name(),
                source = %id.by.source,
                key_kind = id.by.kind.name(),
                lookup_key = %id.by.value,
                reference = %id.reference,
                ?reason,
                "artwork offer rejected"
            );
        }
        let stored = match (old, cut) {
            (Some(_), Err(reason))
                if !matches!(
                    reason,
                    RejectionReason::PrimaryNoFace | RejectionReason::NoFaceDetected
                ) =>
            {
                lock(&self.core.artwork().missing_originals).insert(picture.address);
                attempts.answered(self.core, &need).await;
                return Ok(true);
            }
            (Some(old), cut) => {
                let store = self.library(move |core, server, library| {
                    let picture = cut.as_ref().ok().map(|cut| &cut.picture);
                    let covers = core.covers();
                    usable(covers.replace_crop(library, server, state, id, old, picture))
                });
                store.await?.unwrap_or(Ok(None))
            }
            (None, Ok(cut)) => {
                let store = self.library(move |core, server, library| {
                    let covers = core.covers();
                    let picture = &cut.picture;
                    usable(covers.store_fetched_picture(library, server, &state, id, picture))
                });
                store.await?.unwrap_or(Ok(None))
            }
            (None, Err(_)) => {
                let drop = self.library(move |_, _, library| library.drop_offer(state, id));
                drop.await?;
                attempts.answered(self.core, &need).await;
                return Ok(true);
            }
        };
        self.came(&need, stored).await;
        Ok(true)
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
        let (role, decision) = (pick.of.role(), pick.decision);
        let need = pick_need(&pick);
        let artwork = self.core.artwork();
        lock(&artwork.gone).remove(&decision);
        let file = match self.fetch(source, &picture).await {
            None => return Ok(()),
            Some(Err(error)) => {
                self.came_to_nothing(&need, &error).await;
                return Ok(());
            }
            Some(Ok(file)) => file,
        };
        let of = pick.of;
        let mut kind = SubjectKind::Unknown;
        if role == ArtworkRole::Portrait {
            let record = self
                .library(move |_, _, library| library.artwork_record(of))
                .await?;
            if let Some(record) = record.flatten() {
                kind = Wanted::new(record).subject_kind();
            }
        }
        let stored = match self.cut(file, role, kind).await {
            Ok(Ok(cut)) => self.store_pick(pick, cut).await?,
            Ok(Err(reason)) => {
                debug!(
                    subject = %pick.of.key(),
                    role = role.name(),
                    source = %pick.picked.source,
                    reference = %pick.picked.asset,
                    ?reason,
                    "picked artwork rejected"
                );
                lock(&artwork.gone).insert(decision);
                Ok(None)
            }
            Err(error) => Err(error),
        };
        self.came(&need, stored).await;
        Ok(())
    }

    async fn store_pick(
        &self,
        pick: MissingPick,
        cut: crop::Cut,
    ) -> Result<Result<Option<Id>, CoverError>, Error> {
        let store = self.library(move |core, server, library| {
            let covers = core.covers();
            let picture = &cut.picture;
            usable(covers.store_picked_picture(library, server, &pick, picture, cut.only_picked))
        });
        Ok(store.await?.unwrap_or(Ok(None)))
    }
}

/// The bytes of a file that was downloaded, if it can be read as a supported picture.
#[cfg(any(feature = "musicbrainz", feature = "discogs", feature = "itunes"))]
fn opened(file: Download) -> Result<Vec<u8>, RejectionReason> {
    file.decode().map_err(|error| {
        debug!(%error, "what was offered as a picture failed to decode");
        RejectionReason::DecodeFailed
    })
}

/// Without a service there is none to download from.
#[cfg(not(any(feature = "musicbrainz", feature = "discogs", feature = "itunes")))]
fn opened(_: Download) -> Result<Vec<u8>, RejectionReason> {
    Err(RejectionReason::DecodeFailed)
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
