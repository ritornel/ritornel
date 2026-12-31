//! Has every service asked about the pictures of one album or artist while a listener
//! looks at them, ahead of the background task: also where there is one of its own.
//! See "The chooser" in docs/internals/artwork.md.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use ritornel_engine::artwork::{
    ArtworkKey, ArtworkOf, ArtworkOffer, ArtworkPolicy, Asked, AskedBy, MissingPick, NextStep,
    OwnArt, Picture, artwork_keys, stored_offers,
};
use ritornel_engine::{Error, LibraryStore};
use ritornel_source::Priority;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::warn;

use super::{ArtworkServices, Asking, Step, Wanted, is_as_told, learnt_by, one};
use crate::dispatch::{Core, lock, stopped};
use crate::reconciler::Stage;

/// The key of a source.
type Source = &'static str;

/// What a source was asked for in a look.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Tried {
    /// What it has by this key.
    Key(AskedBy),
    /// This picture, whether it was picked, or by which key it was offered.
    Picture {
        /// The source's own name for it.
        reference: String,
        /// Where it is downloaded from, if that is known.
        address: Option<String>,
    },
}

impl Tried {
    pub(super) fn pick(pick: &MissingPick) -> Self {
        Self::Picture {
            reference: pick.picked.asset.clone(),
            address: pick.picked.address.clone(),
        }
    }

    fn offer(offer: &ArtworkOffer) -> Self {
        Self::Picture {
            reference: offer.reference.clone(),
            address: offer.address.clone(),
        }
    }
}

/// What each active source has tried for one album or artist.
pub(super) type Progress = BTreeMap<Source, HashSet<Tried>>;

/// What a listener looks at the pictures of.
#[derive(Debug, Default)]
pub(super) struct Looks {
    /// Each with the sources that are still asked about it.
    under_way: Mutex<BTreeMap<ArtworkOf, BTreeMap<Source, Lane>>>,
    /// How many there are. It changes with each that begins or ends.
    count: watch::Sender<usize>,
}

/// One source in a look. It is asked for one thing after another.
#[derive(Debug, Default)]
struct Lane {
    is_begun: bool,
    /// What was asked for, whatever came of it. It is asked for again only when the
    /// listener looks again.
    tried: HashSet<Tried>,
}

impl Looks {
    pub(super) fn count(&self) -> watch::Receiver<usize> {
        self.count.subscribe()
    }

    /// Has these sources asked. One that is being asked goes on, and tries again
    /// what it failed at.
    fn begin(&self, of: ArtworkOf, sources: Vec<Source>) {
        let mut looks = lock(&self.under_way);
        let lanes = looks.entry(of).or_default();
        for source in sources {
            lanes.entry(source).or_default().tried.clear();
        }
        self.count.send_replace(looks.len());
    }

    /// The lanes that nobody runs yet.
    fn new_lanes(&self) -> Vec<(ArtworkOf, Source)> {
        let mut new = Vec::new();
        for (of, lanes) in lock(&self.under_way).iter_mut() {
            for (source, lane) in lanes {
                if !std::mem::replace(&mut lane.is_begun, true) {
                    new.push((*of, *source));
                }
            }
        }
        new
    }

    /// The library resolves a group to its release, so the chooser only knows
    /// which subject it needs after it has read the choices.
    pub(super) fn snapshot(&self) -> BTreeMap<ArtworkOf, Progress> {
        let looks = lock(&self.under_way);
        looks
            .iter()
            .map(|(&of, lanes)| {
                let tried = lanes
                    .iter()
                    .map(|(&source, lane)| (source, lane.tried.clone()));
                (of, tried.collect())
            })
            .collect()
    }

    /// What a source was asked for in the look at this. `None` when it is asked
    /// for nothing more.
    fn tried(&self, of: ArtworkOf, source: &str) -> Option<HashSet<Tried>> {
        let looks = lock(&self.under_way);
        Some(looks.get(&of)?.get(source)?.tried.clone())
    }

    fn note(&self, (of, source): (ArtworkOf, Source), tried: Tried) {
        let mut looks = lock(&self.under_way);
        let lane = looks.get_mut(&of).and_then(|lanes| lanes.get_mut(source));
        if let Some(lane) = lane {
            lane.tried.insert(tried);
        }
    }

    /// Ends a lane, if this holds of it still. Says whether it is over.
    fn end(&self, (of, source): (ArtworkOf, Source), is_over: impl Fn(&Lane) -> bool) -> bool {
        let mut looks = lock(&self.under_way);
        if let Some(lanes) = looks.get_mut(&of) {
            if lanes.get(source).is_some_and(|lane| !is_over(lane)) {
                return false;
            }
            lanes.remove(source);
            if lanes.is_empty() {
                looks.remove(&of);
            }
        }
        self.count.send_replace(looks.len());
        true
    }
}

/// Ends a lane however it is left, as the background task waits for it.
struct Ends<'a> {
    core: &'a Core,
    lane: (ArtworkOf, Source),
    /// Whether it has ended already. Another may be in its place by now.
    is_over: bool,
}

impl Drop for Ends<'_> {
    fn drop(&mut self) {
        let artwork = self.core.artwork();
        if !self.is_over {
            artwork.looks.end(self.lane, |_| true);
        }
        // What was found may be the cover to show.
        self.core.reconciler().wake(Stage::Artwork);
    }
}

/// What is left to do by one key, but for what was `tried`.
pub(super) fn left(
    wanted: &Wanted,
    key: &ArtworkKey,
    policy: &ArtworkPolicy,
    tried: &HashSet<Tried>,
    now_ms: i64,
) -> Option<Step> {
    let by = key.asked_by();
    let stored = wanted.stored(&by);
    let offers = stored.map(|answer| &answer.offers[..]).unwrap_or_default();
    if !tried.contains(&Tried::Key(by)) {
        if let Some(told) = &key.told {
            let told = stored_offers(wanted.of().role(), told);
            if !is_as_told(offers, &told) {
                return Some(Step::Keep(key.clone()));
            }
        }
        let asked = Asked {
            key: key.key.clone(),
            answer: wanted.answer(key, now_ms, |_| false),
        };
        // A listener sees what there is, whatever it has of its own.
        if let NextStep::Ask(_) = policy.next_step(&[asked], OwnArt::None, now_ms) {
            return Some(Step::Ask(key.clone()));
        }
    }
    let mut waiting = offers
        .iter()
        .filter(|of| of.picture == Picture::Pending && !tried.contains(&Tried::offer(&of.offer)));
    let of = waiting.next()?;
    Some(Step::Download(key.clone(), of.offer.clone()))
}

/// What a source is asked for next.
enum Ahead {
    Pick(Box<MissingPick>),
    Step(Box<(Wanted, Step)>),
}

/// What this source is to be asked for next about an album or an artist. The picture
/// that the listener picked goes first.
fn ahead(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    (of, source): (ArtworkOf, &str),
    tried: &HashSet<Tried>,
) -> Result<Option<Ahead>, Error> {
    let of_source = services.by_key(of.role(), source).cloned();
    let mut picks = library.missing_picks()?.into_iter();
    let pick = picks.find(|pick| pick.of == of && pick.picked.source == source);
    // One without an address is nowhere to be had.
    let pick = pick.filter(|pick| of_source.is_some() && pick.picked.address.is_some());
    if let Some(pick) = pick.filter(|pick| !tried.contains(&Tried::pick(pick))) {
        return Ok(Some(Ahead::Pick(Box::new(pick))));
    }
    let record = library.artwork_record(of)?;
    let wanted = record.map(|record| one(core, library, record));
    let Some(wanted) = wanted.transpose()?.flatten() else {
        return Ok(None);
    };
    let now_ms = core.clock_ms();
    if let Some((from, id)) = wanted.to_learn(services, now_ms)
        && from == source
        && !tried.contains(&Tried::Key(learnt_by(from, &id)))
    {
        return Ok(Some(Ahead::Step(Box::new((wanted, Step::Learn(from, id))))));
    }
    let policy = services.policies.of(of.role());
    let keys = artwork_keys(&*wanted.input(), policy, of_source.as_slice());
    let step = keys
        .iter()
        .find_map(|key| left(&wanted, key, policy, tried, now_ms));
    Ok(step.map(|step| Ahead::Step(Box::new((wanted, step)))))
}

/// Has every service that may be asked now, and has anything left to say about this,
/// asked. Says whether one is. While it is looked at already, what is under way is not
/// asked for again, and what failed is.
///
/// What an artist links to is asked for first, and alone: the others are asked by it,
/// and [once that is known](start_rest).
pub(crate) fn start_look(
    core: &Core,
    library: &LibraryStore,
    of: ArtworkOf,
) -> Result<bool, Error> {
    let providers = core.providers();
    let Some(services) = &providers.artwork else {
        return Ok(false);
    };
    if let Some(links) = &services.links {
        let key = links.description().key;
        if can_say(core, library, services, (of, key))? {
            core.artwork().looks.begin(of, vec![key]);
            return Ok(true);
        }
    }
    start_rest(core, library, services, of)
}

/// The same for all who have pictures. None of them is asked while what an artist links
/// to is still to be had.
fn start_rest(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    of: ArtworkOf,
) -> Result<bool, Error> {
    let wanted = library.artwork_record(of)?.map(Wanted::new);
    let is_unknown = wanted.is_some_and(|wanted| {
        wanted.links.is_none() && wanted.to_learn(services, core.clock_ms()).is_some()
    });
    if is_unknown {
        return Ok(false);
    }
    let mut sources = Vec::new();
    for source in &services.sources {
        let key = source.description().key;
        if can_say(core, library, services, (of, key))? {
            sources.push(key);
        }
    }
    let is_any = !sources.is_empty();
    if is_any {
        core.artwork().looks.begin(of, sources);
    }
    Ok(is_any)
}

/// Whether a service may be asked now, and has anything left to say.
fn can_say(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    lane: (ArtworkOf, &str),
) -> Result<bool, Error> {
    let now = Instant::now();
    if lock(&core.reconciler().availability).opens(now, lane.1) != Some(now) {
        return Ok(false);
    }
    Ok(ahead(core, library, services, lane, &HashSet::new())?.is_some())
}

/// Runs the looks that listeners begin, until the server stops.
pub(crate) async fn looks(core: Arc<Core>) {
    let mut stop = core.shutdown_signal();
    let mut count = core.artwork().looks.count();
    let mut lanes = JoinSet::new();
    loop {
        count.borrow_and_update();
        for lane in core.artwork().looks.new_lanes() {
            lanes.spawn(run_lane(Arc::clone(&core), lane));
        }
        tokio::select! {
            biased;
            () = stopped(&mut stop) => break,
            _ = count.changed() => {}
            Some(_) = lanes.join_next() => {}
        }
    }
    while lanes.join_next().await.is_some() {}
}

async fn run_lane(core: Arc<Core>, lane: (ArtworkOf, Source)) {
    {
        let mut ends = Ends {
            core: &core,
            lane,
            is_over: false,
        };
        match ask_all(&core, lane).await {
            Ok(is_over) => ends.is_over = is_over,
            Err(error) => warn!(%error, "pictures cannot be looked for now"),
        }
    }
    tell(&core).await;
}

/// Asks one source for all that is left, and tells clients of each answer. Says whether
/// it has ended the lane, as nothing is.
async fn ask_all(core: &Arc<Core>, (of, source): (ArtworkOf, Source)) -> Result<bool, Error> {
    let Some(services) = core.providers().artwork.clone() else {
        return Ok(false);
    };
    let asking = Asking {
        core,
        services: &services,
        priority: Priority::Interactive,
    };
    let looks = &core.artwork().looks;
    let is_of_links = services.links.as_ref().map(|of| of.description().key) == Some(source);
    loop {
        let now = Instant::now();
        if core.is_stopping()
            || lock(&core.reconciler().availability).opens(now, source) != Some(now)
        {
            return Ok(false);
        }
        let Some(tried) = looks.tried(of, source) else {
            return Ok(true);
        };
        let had_tried = tried.clone();
        let next = move |core: &Core, _: &_, library: &LibraryStore| {
            let providers = core.providers();
            let services = providers.artwork.as_ref();
            let next =
                services.map(|services| ahead(core, library, services, (of, source), &tried));
            next.transpose()
        };
        let next = asking.library(next).await?.flatten().flatten();
        if next.is_none() && is_of_links {
            // Before this one ends, so that the look goes on.
            let rest = asking.library(move |core, _, library| {
                let providers = core.providers();
                let services = providers.artwork.as_ref();
                let rest = services.map(|services| start_rest(core, library, services, of));
                rest.transpose()
            });
            rest.await?;
        }
        let tried = match next {
            None if looks.end((of, source), |lane| lane.tried == had_tried) => {
                return Ok(true);
            }
            // The listener has looked again since.
            None => continue,
            Some(Ahead::Pick(pick)) => {
                let tried = Tried::pick(&pick);
                asking.fetch_pick(*pick).await?;
                tried
            }
            Some(Ahead::Step(step)) => {
                let (wanted, step) = *step;
                let tried = match &step {
                    Step::Download(_, offer) => Tried::offer(offer),
                    Step::Ask(key) | Step::Keep(key) => Tried::Key(key.asked_by()),
                    Step::Learn(source, id) => Tried::Key(learnt_by(source, id)),
                    Step::Show(_) | Step::Hide(_) => return Ok(false),
                };
                asking.take(&wanted, step).await?;
                tried
            }
        };
        looks.note((of, source), tried);
        tell(core).await;
    }
}

/// Tells clients to read the offers again that they show.
async fn tell(core: &Arc<Core>) {
    let told = core.run_in_flight(|core| {
        let revisions = core.with_library(|_, library| library.revisions());
        if let Some(Ok((library, catalog))) = revisions {
            core.offers_changed(library, catalog);
        }
    });
    let _ = told.await;
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The listener looks again right as a lane finds nothing more to ask for. It goes
    /// on, and what failed is asked for again.
    #[test]
    fn lane_that_is_looked_at_again_does_not_end() {
        let of = ArtworkOf::Cover(ritornel_engine::Id::from_bytes([7; 16]));
        let looks = Looks::default();
        let (lane, count) = ((of, "tin"), looks.count());
        looks.begin(of, vec!["tin"]);
        assert_eq!(looks.new_lanes(), [lane]);
        let picture = Tried::Picture {
            reference: "7".to_owned(),
            address: Some("https://tin.example/7".to_owned()),
        };
        looks.note(lane, picture);
        let had_tried = looks.tried(of, "tin").unwrap();
        looks.begin(of, vec!["tin"]);
        // It is the same lane.
        assert_eq!(looks.new_lanes(), []);
        let ends = |tried: &HashSet<Tried>| looks.end(lane, |lane| lane.tried == *tried);
        assert!(!ends(&had_tried));
        let tried = looks.tried(of, "tin").unwrap();
        assert!(tried.is_empty());
        assert!(ends(&tried));
        assert_eq!((looks.tried(of, "tin"), *count.borrow()), (None, 0));
    }
}
