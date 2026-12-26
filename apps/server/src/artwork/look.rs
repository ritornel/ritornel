//! Has every service asked about the covers of one album while a listener looks at
//! them, ahead of the background task: also for an album that has art of its own.
//! See "The chooser" in docs/internals/artwork.md.

use std::collections::{BTreeMap, HashSet};
use std::sync::{Arc, Mutex};

use ritornel_engine::artwork::{
    ArtworkKey, ArtworkOffer, ArtworkPolicy, Asked, AskedBy, MissingPick, NextStep, Picture,
    cover_keys, stored_offers,
};
use ritornel_engine::{Error, Id, LibraryStore};
use ritornel_source::Priority;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;
use tracing::warn;

use super::{Album, ArtworkServices, Asking, Step, one};
use crate::dispatch::{Core, lock, stopped};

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

/// The albums that a listener looks at the covers of.
#[derive(Debug, Default)]
pub(super) struct Looks {
    /// Each with the sources that are still asked about it.
    under_way: Mutex<BTreeMap<Id, BTreeMap<Source, Lane>>>,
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
    fn begin(&self, release: Id, sources: Vec<Source>) {
        let mut looks = lock(&self.under_way);
        let lanes = looks.entry(release).or_default();
        for source in sources {
            lanes.entry(source).or_default().tried.clear();
        }
        self.count.send_replace(looks.len());
    }

    /// The lanes that nobody runs yet.
    fn new_lanes(&self) -> Vec<(Id, Source)> {
        let mut new = Vec::new();
        for (release, lanes) in lock(&self.under_way).iter_mut() {
            for (source, lane) in lanes {
                if !std::mem::replace(&mut lane.is_begun, true) {
                    new.push((*release, *source));
                }
            }
        }
        new
    }

    /// What a source was asked for in the look at this album. `None` when it is asked
    /// for nothing more.
    pub(super) fn tried(&self, release: Id, source: &str) -> Option<HashSet<Tried>> {
        let looks = lock(&self.under_way);
        Some(looks.get(&release)?.get(source)?.tried.clone())
    }

    fn note(&self, (release, source): (Id, Source), tried: Tried) {
        let mut looks = lock(&self.under_way);
        let lane = looks.get_mut(&release).and_then(|of| of.get_mut(source));
        if let Some(lane) = lane {
            lane.tried.insert(tried);
        }
    }

    /// Ends a lane, if this holds of it still. Says whether it is over.
    fn end(&self, (release, source): (Id, Source), is_over: impl Fn(&Lane) -> bool) -> bool {
        let mut looks = lock(&self.under_way);
        if let Some(lanes) = looks.get_mut(&release) {
            if lanes.get(source).is_some_and(|lane| !is_over(lane)) {
                return false;
            }
            lanes.remove(source);
            if lanes.is_empty() {
                looks.remove(&release);
            }
        }
        self.count.send_replace(looks.len());
        true
    }
}

/// Ends a lane however it is left, as the background task waits for it.
struct Ends<'a> {
    core: &'a Core,
    lane: (Id, Source),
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
        artwork.wake();
    }
}

/// What is left to do by one key, but for what was `tried`.
pub(super) fn left(
    album: &Album,
    key: &ArtworkKey,
    policy: &ArtworkPolicy,
    tried: &HashSet<Tried>,
    now_ms: i64,
) -> Option<Step> {
    let by = key.asked_by();
    let stored = album.stored(&by);
    let offers = stored.map(|answer| &answer.offers[..]).unwrap_or_default();
    if !tried.contains(&Tried::Key(by)) {
        if let Some(told) = &key.told {
            let told = stored_offers(told);
            if !told.iter().eq(offers.iter().map(|(offer, _)| offer)) {
                return Some(Step::Keep(key.clone()));
            }
        }
        let asked = Asked {
            key: key.key.clone(),
            answer: album.answer(key, false, now_ms),
        };
        if let NextStep::Ask(_) = policy.next_step(&[asked], now_ms) {
            return Some(Step::Ask(key.clone()));
        }
    }
    let mut waiting = offers.iter().filter(|(offer, picture)| {
        *picture == Picture::Pending && !tried.contains(&Tried::offer(offer))
    });
    let (offer, _) = waiting.next()?;
    Some(Step::Download(key.clone(), offer.clone()))
}

/// What a source is asked for next.
enum Ahead {
    Pick(Box<MissingPick>),
    Step(Box<(Album, Step)>),
}

/// What this source is to be asked for next about an album. The cover that the
/// listener picked goes first.
fn ahead(
    core: &Core,
    library: &LibraryStore,
    services: &ArtworkServices,
    (release, source): (Id, &str),
    tried: &HashSet<Tried>,
) -> Result<Option<Ahead>, Error> {
    let mut picks = library.missing_picks()?.into_iter();
    let pick = picks.find(|pick| pick.release == release && pick.picked.source == source);
    // One without an address is nowhere to be had.
    let pick = pick.filter(|pick| pick.picked.address.is_some());
    if let Some(pick) = pick.filter(|pick| !tried.contains(&Tried::pick(pick))) {
        return Ok(Some(Ahead::Pick(Box::new(pick))));
    }
    let record = library.artwork_record(release)?;
    let album = record.map(|record| one(core, library, record));
    let Some(album) = album.transpose()?.flatten() else {
        return Ok(None);
    };
    let of_source = services.by_key(source).cloned();
    let keys = cover_keys(&album.input(), &services.policy, of_source.as_slice());
    let now_ms = core.clock_ms();
    let step = keys
        .iter()
        .find_map(|key| left(&album, key, &services.policy, tried, now_ms));
    Ok(step.map(|step| Ahead::Step(Box::new((album, step)))))
}

/// Has every service that may be asked now, and has anything left to say about this
/// release, asked. Says whether one is. While the release is looked at already, what is
/// under way is not asked for again, and what failed is.
pub(crate) fn start_look(core: &Core, library: &LibraryStore, release: Id) -> Result<bool, Error> {
    let Some(services) = &core.services.covers else {
        return Ok(false);
    };
    let now = Instant::now();
    let mut sources = Vec::new();
    for source in &services.sources {
        let key = source.description().key;
        let opens = lock(&core.crediting().trouble).opens(now, key);
        let nothing = HashSet::new();
        if opens == Some(now) && ahead(core, library, services, (release, key), &nothing)?.is_some()
        {
            sources.push(key);
        }
    }
    let is_any = !sources.is_empty();
    if is_any {
        core.artwork().looks.begin(release, sources);
    }
    Ok(is_any)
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

async fn run_lane(core: Arc<Core>, lane: (Id, Source)) {
    {
        let mut ends = Ends {
            core: &core,
            lane,
            is_over: false,
        };
        match ask_all(&core, lane).await {
            Ok(is_over) => ends.is_over = is_over,
            Err(error) => warn!(%error, "an album's covers cannot be looked for now"),
        }
    }
    tell(&core).await;
}

/// Asks one source for all that is left, and tells clients of each answer. Says whether
/// it has ended the lane, as nothing is.
async fn ask_all(core: &Arc<Core>, (release, source): (Id, Source)) -> Result<bool, Error> {
    let Some(services) = core.services.covers.clone() else {
        return Ok(false);
    };
    let asking = Asking {
        core,
        services: &services,
        priority: Priority::Interactive,
    };
    let looks = &core.artwork().looks;
    // What was asked for before this one's turn came is seen after it.
    while let Some(_turn) = asking.turn(source).await {
        let Some(tried) = looks.tried(release, source) else {
            return Ok(true);
        };
        let had_tried = tried.clone();
        let next = move |core: &Core, _: &_, library: &LibraryStore| {
            let services = core.services.covers.as_ref();
            let next =
                services.map(|services| ahead(core, library, services, (release, source), &tried));
            next.transpose()
        };
        let tried = match asking.library(next).await?.flatten().flatten() {
            None if looks.end((release, source), |lane| lane.tried == had_tried) => {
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
                let (album, step) = *step;
                let tried = match &step {
                    Step::Download(_, offer) => Tried::offer(offer),
                    Step::Ask(key) | Step::Keep(key) => Tried::Key(key.asked_by()),
                    Step::Show(_) | Step::Hide(_) => return Ok(false),
                };
                asking.take(&album, step).await?;
                tried
            }
        };
        looks.note((release, source), tried);
        tell(core).await;
    }
    Ok(false)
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
        let (looks, release) = (Looks::default(), Id::from_bytes([7; 16]));
        let (lane, count) = ((release, "tin"), looks.count());
        looks.begin(release, vec!["tin"]);
        assert_eq!(looks.new_lanes(), [lane]);
        let picture = Tried::Picture {
            reference: "7".to_owned(),
            address: Some("https://tin.example/7".to_owned()),
        };
        looks.note(lane, picture);
        let had_tried = looks.tried(release, "tin").unwrap();
        looks.begin(release, vec!["tin"]);
        // It is the same lane.
        assert_eq!(looks.new_lanes(), []);
        let ends = |tried: &HashSet<Tried>| looks.end(lane, |lane| lane.tried == *tried);
        assert!(!ends(&had_tried));
        let tried = looks.tried(release, "tin").unwrap();
        assert!(tried.is_empty());
        assert!(ends(&tried));
        assert_eq!((looks.tried(release, "tin"), *count.borrow()), (None, 0));
    }
}
