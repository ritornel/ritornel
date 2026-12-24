//! The CD drives of this machine: what is in them, and ripping it.
//!
//! Nothing watches a drive. It is looked at when a client asks, so a server
//! nobody asks does nothing, and a rip under way goes on whoever is asking.
//! Looking reads only the table of contents.
//!
//! A rip is written into one folder of its own, as a new folder for each album
//! ([`ritornel_rip::write`]): nothing there is ever changed or written over.

use std::borrow::Cow;
use std::collections::{BTreeSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ritornel_audio::cover;
use ritornel_contract::{
    AutoTrigger, DiscDrive, DiscDriveState, DiscDrives, DiscEdition, DiscInDrive, DiscPhase,
    DiscTrack, DiscTrackState, Id,
};
use ritornel_rip::accuraterip::Pressing;
use ritornel_rip::album::{self, Album};
use ritornel_rip::drive::{Drive, Fault, Model};
use ritornel_rip::extract::{self, Event, Known, Options, Phase, Rip, State, Watch};
use ritornel_rip::lookup::{Cover, Lookup};
use ritornel_rip::real::{self, Found};
use ritornel_rip::toc::DiscToc;
use ritornel_rip::write::{self, About};

use crate::dispatch::Core;
use crate::watch::Rescan;
use ritornel_engine::Command;

/// The least time between two looks at the drives.
const LOOK: Duration = Duration::from_secs(2);
/// How long a disc or a drive must be gone to be taken for gone: a drive that
/// drops off the bus as it spins up is back with its disc well within this.
const GONE: Duration = Duration::from_secs(6);
const DRIVE_GONE: Duration = Duration::from_secs(45);
/// How many commands are remembered, so that one sent again is not done again.
const COMMANDS: usize = 64;
/// How long until a disc is looked up again when not everyone answered.
const ASK_AGAIN: Duration = Duration::from_secs(20);

/// What is said of a drive that this account may not use, which happens on
/// Linux to a server that no one at the machine is signed in to.
const DENIED: &str = "Ritornel doesn’t have permission to read this drive. On Linux, add the \
    server’s user to the cdrom or optical group, then restart that computer.";
/// The longest side of the picture of a disc that is shown, which has to fit in
/// a message.
const COVER_SIDE: u32 = 400;

/// What reaches the drives: the system, or a test's own.
pub(crate) trait Host: std::fmt::Debug + Send + Sync {
    /// Every drive, asking nothing of those whose disc is among `busy`.
    fn drives(&self, busy: &[String]) -> Vec<Found>;
    fn toc(&self, disc: &str) -> Result<DiscToc, Fault>;
    fn open(
        &self,
        model: &Model,
        toc: &DiscToc,
        waiting: &mut dyn FnMut(&Fault) -> bool,
    ) -> Result<Box<dyn Drive>, Fault>;
    fn eject(&self, disc: &str) -> Result<(), Fault>;

    /// How to read a drive that AccurateRip does not list.
    fn options(&self) -> Options {
        Options::default()
    }
}

#[derive(Debug)]
struct System;

impl Host for System {
    fn drives(&self, busy: &[String]) -> Vec<Found> {
        real::drives(busy)
    }

    fn toc(&self, disc: &str) -> Result<DiscToc, Fault> {
        real::toc(disc)
    }

    fn open(
        &self,
        model: &Model,
        toc: &DiscToc,
        waiting: &mut dyn FnMut(&Fault) -> bool,
    ) -> Result<Box<dyn Drive>, Fault> {
        real::open_when_ready(model, toc, waiting)
    }

    fn eject(&self, disc: &str) -> Result<(), Fault> {
        real::eject(disc)
    }
}

/// How this run reaches CD drives, and where it puts what it rips.
#[derive(Debug, Clone, Default)]
pub struct DiscsRun {
    /// The folder rips are kept in. With none it is `Ritornel Rips` in the
    /// person's own music folder.
    pub folder: Option<PathBuf>,
    /// A disc read from a file, in a drive that is not there.
    #[cfg(any(test, feature = "test-hooks"))]
    pub image: Option<Image>,
}

/// A disc of raw audio, for the tests.
#[cfg(any(test, feature = "test-hooks"))]
#[derive(Debug, Clone)]
pub struct Image {
    pub audio: PathBuf,
    /// Each track's start, then the lead-out.
    pub toc: Vec<u32>,
    /// What is wrong with it, the first time it is read. Each time after,
    /// it has been cleaned. `denied` is a drive the account may not use, and
    /// `in-use` one that another copy of Ritornel is reading.
    pub damage: Vec<String>,
}

#[derive(Debug)]
pub(crate) struct Discs {
    host: Arc<dyn Host>,
    folder: Option<PathBuf>,
    /// Made when it is first needed: `None` if there is no network to ask.
    lookup: OnceLock<Option<Lookup>>,
    state: Mutex<Seen>,
}

#[derive(Debug, Default)]
struct Seen {
    slots: Vec<Slot>,
    looked: Option<Instant>,
    looking: bool,
    /// Those that were done.
    commands: VecDeque<Command>,
    /// Whether the server is stopping, and begins no more.
    closed: bool,
}

/// One drive.
#[derive(Debug)]
struct Slot {
    id: String,
    model: Model,
    /// The system's name for the disc in it.
    disc_name: Option<String>,
    seen: Instant,
    /// Since when it has held no disc.
    empty_since: Option<Instant>,
    state: DiscDriveState,
    away: bool,
    problem: Option<String>,
    disc: Option<Loaded>,
    held: Option<Rip>,
    stop: Arc<AtomicBool>,
    /// Whether it is being opened.
    ejecting: bool,
}

/// What is known of a disc.
#[derive(Debug, Clone)]
struct Loaded {
    toc: DiscToc,
    id: String,
    albums: Vec<Album>,
    edition: Option<String>,
    /// Whether that edition was asked for, and not only the likeliest.
    chosen: bool,
    known: Known,
    /// The cover of a release, by its ID, and the small one that is shown.
    cover: Option<(String, Cover)>,
    small: Option<Vec<u8>>,
    in_library: bool,
    /// When it was last looked up, if not everyone asked had answered.
    unanswered: Option<Instant>,
    tracks: Vec<DiscTrack>,
    phase: Option<DiscPhase>,
    remaining: Option<Duration>,
}

/// Why a command was not done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    NoDrive,
    /// A rip is under way.
    Busy,
    /// The disc in the drive is not the one named, or none is.
    AnotherDisc,
    /// There is nothing for the command to act on.
    NothingToDo,
    /// The disc is not known to be of that release.
    NoEdition,
    /// The command's ID was another's.
    Reused,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Seen {
    /// The slot of each drive, by its ID, made for one that has none. A drive
    /// is known by the disc in it, as the system names it, and there can be two
    /// of one model. One that is new takes no slot that holds a rip, if there is
    /// another.
    fn places(&mut self, found: &[Found]) -> Vec<String> {
        let mut places: Vec<Option<String>> = vec![None; found.len()];
        for wanted in 0..3 {
            for (at, drive) in found.iter().enumerate() {
                if places.get(at).is_none_or(Option::is_some) {
                    continue;
                }
                let slot = self.slots.iter().find(|slot| {
                    slot.model == drive.model
                        && !places.contains(&Some(slot.id.clone()))
                        && match wanted {
                            0 => slot.disc_name.is_some() && slot.disc_name == drive.disc,
                            1 => slot.held.is_none(),
                            _ => true,
                        }
                });
                let id = slot.map(|slot| slot.id.clone());
                if let Some(place) = places.get_mut(at) {
                    *place = id;
                }
            }
        }
        let place = |(drive, place): (&Found, Option<String>)| {
            place.unwrap_or_else(|| {
                let mut number = 0;
                while self.slots.iter().any(|slot| slot.id == named(number)) {
                    number += 1;
                }
                self.slots
                    .push(Slot::new(drive.model.clone(), named(number)));
                named(number)
            })
        };
        found.iter().zip(places).map(place).collect()
    }

    /// Whether a command was done already.
    fn did(&self, command: &Command) -> Result<bool, Refusal> {
        match self.commands.iter().find(|done| done.id == command.id) {
            Some(done) if done == command => Ok(true),
            Some(_) => Err(Refusal::Reused),
            None => Ok(false),
        }
    }

    fn done(&mut self, command: Command) {
        self.commands.push_back(command);
        if self.commands.len() > COMMANDS {
            self.commands.pop_front();
        }
    }
}

fn named(number: usize) -> String {
    format!("drive-{number}")
}

impl Discs {
    pub(crate) fn new(run: DiscsRun) -> Self {
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(image) = run.image {
            return Self {
                host: Arc::new(simulated::Simulated::new(image)),
                folder: run.folder,
                lookup: OnceLock::new(),
                state: Mutex::default(),
            };
        }
        Self {
            host: Arc::new(System),
            folder: run.folder,
            lookup: OnceLock::new(),
            state: Mutex::default(),
        }
    }

    /// The folder rips go in.
    pub(crate) fn folder(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(|| {
            let home = std::env::home_dir().filter(|home| home.is_absolute())?;
            Some(home.join("Music").join("Ritornel Rips"))
        })
    }

    /// Every drive as it was last seen, looking again if that is a while ago.
    pub(crate) fn list(core: &Arc<Core>) -> DiscDrives {
        let discs = core.discs();
        let mut seen = lock(&discs.state);
        if !seen.looking && seen.looked.is_none_or(|at| at.elapsed() >= LOOK) {
            seen.looking = true;
            let looking = Arc::clone(core);
            let begun = std::thread::Builder::new()
                .name("ritornel-discs".to_owned())
                .spawn(move || looking.discs().look(&looking));
            seen.looking = begun.is_ok();
        }
        DiscDrives {
            drives: seen.slots.iter().map(Slot::shown).collect(),
            looking: seen.looking,
        }
    }

    fn look(&self, core: &Arc<Core>) {
        let busy: Vec<String> = lock(&self.state)
            .slots
            .iter()
            .filter(|slot| slot.busy())
            .filter_map(|slot| slot.disc_name.clone())
            .collect();
        let found = self.host.drives(&busy);
        let places = lock(&self.state).places(&found);
        // A drive at work is not asked for what is in it.
        let tables: Vec<Option<Result<DiscToc, Fault>>> = found
            .iter()
            .zip(&places)
            .map(|(drive, place)| {
                let busy = self.with(place, |slot| slot.busy()) == Some(true);
                let disc = drive.disc.as_ref().filter(|_| !busy)?;
                Some(self.host.toc(disc))
            })
            .collect();
        let mut identify = Vec::new();
        let mut seen = lock(&self.state);
        let now = Instant::now();
        for ((drive, place), table) in found.into_iter().zip(places).zip(tables) {
            let Some(slot) = seen.slots.iter_mut().find(|slot| slot.id == place) else {
                continue;
            };
            slot.seen = now;
            if slot.busy() {
                continue;
            }
            slot.disc_name.clone_from(&drive.disc);
            let denied = matches!(table, Some(Err(Fault::Denied)));
            if slot.disc.is_none() {
                slot.problem = denied.then(|| DENIED.to_owned());
            }
            // One that cannot be had is asked for again next time.
            match table.and_then(Result::ok) {
                Some(toc) => {
                    slot.empty_since = None;
                    if slot.disc.as_ref().is_none_or(|disc| disc.toc != toc) {
                        slot.load(toc.clone());
                        identify.push((slot.id.clone(), toc));
                    } else if slot.state == DiscDriveState::Ready
                        && let Some(disc) = &mut slot.disc
                        && disc.unanswered.is_some_and(|at| at.elapsed() >= ASK_AGAIN)
                    {
                        disc.unanswered = Some(now);
                        identify.push((slot.id.clone(), toc));
                    }
                }
                None if drive.disc.is_none() => {
                    let since = *slot.empty_since.get_or_insert(now);
                    // A rip that is held waits for its disc to be cleaned.
                    if since.elapsed() >= GONE && slot.held.is_none() {
                        slot.empty();
                    }
                }
                None => {}
            }
        }
        seen.slots
            .retain(|slot| slot.busy() || slot.held.is_some() || slot.seen.elapsed() < DRIVE_GONE);
        seen.looked = Some(now);
        seen.looking = false;
        drop(seen);
        for (drive, toc) in identify {
            self.identify(core, &drive, &toc);
        }
    }

    /// Who is asked about discs, and the runtime to ask them on.
    fn online<'a>(&'a self, core: &Core) -> Option<(tokio::runtime::Handle, &'a Lookup)> {
        let lookup = self.lookup.get_or_init(|| Lookup::new().ok());
        core.runtime().zip(lookup.as_ref())
    }

    /// Finds out what a disc is and what others have ripped of it. Asked again,
    /// it keeps what it knew of whoever does not answer this time.
    fn identify(&self, core: &Arc<Core>, drive: &str, toc: &DiscToc) {
        let mut known = Known::default();
        let mut albums = Some(Vec::new());
        let mut unanswered = false;
        let mut cover = None;
        if let Some((on, lookup)) = self.online(core) {
            let catalogue = core.catalogue();
            let (rips, named) = on.block_on(async {
                tokio::join!(lookup.known(toc), async {
                    match &catalogue {
                        Some(catalogue) => lookup.albums(catalogue.as_ref(), toc).await,
                        None => Ok(Vec::new()),
                    }
                })
            });
            unanswered = named.is_err() || !rips.1.is_empty();
            for failure in rips.1.iter().chain(named.as_ref().err()) {
                tracing::warn!(%failure, "a disc is not all known");
            }
            known = rips.0;
            albums = named.ok();
            if let Some(albums) = &mut albums {
                album::rank(albums, None);
            }
            let first = albums.as_ref().and_then(|albums| albums.first());
            cover = first.and_then(|album| {
                let cover = on.block_on(lookup.cover(album)).ok().flatten()?;
                Some((album.release_id.clone(), cover))
            });
        }
        let small = cover.as_ref().and_then(|(_, cover)| small(&cover.bytes));
        let in_library = toc.musicbrainz().is_some_and(|id| core.has_disc(&id));
        self.with(drive, |slot| {
            // A rip under way goes on with what it was begun with.
            let busy = slot.busy();
            let Some(disc) = slot.disc.as_mut().filter(|disc| disc.toc == *toc && !busy) else {
                return;
            };
            disc.unanswered = unanswered.then(Instant::now);
            if !known.pressings.is_empty() {
                disc.known.pressings = known.pressings;
            }
            if !known.entries.is_empty() {
                disc.known.entries = known.entries;
            }
            if let Some(albums) = albums {
                disc.albums = albums;
                if disc.edition().is_none() {
                    disc.edition = disc.albums.first().map(|album| album.release_id.clone());
                }
            }
            if cover.is_some() {
                (disc.cover, disc.small) = (cover, small);
            }
            disc.in_library = in_library;
            if slot.state == DiscDriveState::Identifying {
                slot.state = DiscDriveState::Ready;
            }
        });
    }

    fn with<T>(&self, drive: &str, work: impl FnOnce(&mut Slot) -> T) -> Option<T> {
        lock(&self.state)
            .slots
            .iter_mut()
            .find(|slot| slot.id == drive)
            .map(work)
    }

    /// Does a command once, however often it is sent.
    fn once<T: Default>(
        &self,
        command: Command,
        drive: &str,
        work: impl FnOnce(&mut Slot) -> Result<T, Refusal>,
    ) -> Result<Option<T>, Refusal> {
        let mut seen = lock(&self.state);
        if seen.did(&command)? {
            return Ok(None);
        }
        if seen.closed {
            return Err(Refusal::Busy);
        }
        let slot = seen
            .slots
            .iter_mut()
            .find(|slot| slot.id == drive)
            .ok_or(Refusal::NoDrive)?;
        let done = work(slot)?;
        seen.done(command);
        Ok(Some(done))
    }

    /// Whether a disc can be ripped, asked before a folder is made for it.
    /// `false` if the command was done already.
    pub(crate) fn may_rip(
        &self,
        command: &Command,
        drive: &str,
        disc: &str,
        edition: Option<&str>,
    ) -> Result<bool, Refusal> {
        self.may(command, drive, |slot| slot.may_rip(disc, edition))
    }

    /// Whether a rip that is held can be added, asked before as well.
    pub(crate) fn may_keep(&self, command: &Command, drive: &str) -> Result<bool, Refusal> {
        self.may(command, drive, Slot::may_keep)
    }

    fn may(
        &self,
        command: &Command,
        drive: &str,
        may: impl FnOnce(&Slot) -> Result<(), Refusal>,
    ) -> Result<bool, Refusal> {
        let seen = lock(&self.state);
        if seen.did(command)? {
            return Ok(false);
        }
        let slot = seen.slots.iter().find(|slot| slot.id == drive);
        may(slot.ok_or(Refusal::NoDrive)?).map(|()| true)
    }

    /// Stops every rip and begins no more, then waits for those that are being
    /// written, for so long at most.
    pub(crate) fn close(&self, wait: Duration) {
        let began = Instant::now();
        loop {
            let mut seen = lock(&self.state);
            seen.closed = true;
            let busy = seen.slots.iter().filter(|slot| slot.busy());
            busy.for_each(|slot| slot.stop.store(true, Ordering::Release));
            if !seen.slots.iter().any(Slot::busy) || began.elapsed() >= wait {
                return;
            }
            drop(seen);
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// A small JPEG of the disc's album, and the disc's ID.
    pub(crate) fn cover(&self, drive: &str) -> Option<(String, Vec<u8>)> {
        self.with(drive, |slot| {
            let disc = slot.disc.as_ref()?;
            Some((disc.id.clone(), disc.small.clone()?))
        })?
    }

    /// Starts a rip, or goes on with one that is held. `into` is the folder it
    /// goes in and the library's source that folder is in.
    pub(crate) fn rip(
        core: &Arc<Core>,
        command: Command,
        drive: &str,
        disc: &str,
        edition: Option<&str>,
        into: Place,
    ) -> Result<(), Refusal> {
        let begun = core.discs().once(command, drive, |slot| {
            slot.may_rip(disc, edition)?;
            let Some(loaded) = slot.disc.as_mut() else {
                return Err(Refusal::AnotherDisc);
            };
            if let Some(edition) = edition {
                loaded.edition = Some(edition.to_owned());
                loaded.chosen = true;
            }
            slot.state = DiscDriveState::Ripping;
            slot.problem = None;
            slot.stop = Arc::default();
            let held = slot.held.take();
            for track in &mut loaded.tracks {
                if held.is_none() || track.state == DiscTrackState::Uncertain {
                    *track = waiting(track);
                }
            }
            Ok(Some(Job {
                drive: slot.id.clone(),
                model: slot.model.clone(),
                disc: loaded.clone(),
                stop: Arc::clone(&slot.stop),
                held,
                into,
            }))
        })?;
        if let Some(Some(job)) = begun {
            core.discs().begin(core, job, Discs::run);
        }
        Ok(())
    }

    /// Adds a rip that is held to the library as it is.
    pub(crate) fn keep(
        core: &Arc<Core>,
        command: Command,
        drive: &str,
        into: Place,
    ) -> Result<(), Refusal> {
        let begun = core.discs().once(command, drive, |slot| {
            slot.may_keep()?;
            let Some(disc) = slot.disc.clone() else {
                return Err(Refusal::NothingToDo);
            };
            let held = slot.held.take();
            slot.state = DiscDriveState::Adding;
            slot.problem = None;
            Ok(Some(Job {
                drive: slot.id.clone(),
                model: slot.model.clone(),
                disc,
                stop: Arc::default(),
                held,
                into,
            }))
        })?;
        if let Some(Some(job)) = begun {
            core.discs().begin(core, job, |discs, core, mut job| {
                if let Some(rip) = job.held.take() {
                    discs.add(core, &job, rip);
                }
            });
        }
        Ok(())
    }

    fn begin(&self, core: &Arc<Core>, job: Job, work: fn(&Discs, &Arc<Core>, Job)) {
        let drive = job.drive.clone();
        // Had back if there is no thread to take it.
        let job = Arc::new(Mutex::new(Some(job)));
        let (working, given) = (Arc::clone(core), Arc::clone(&job));
        let begun = std::thread::Builder::new()
            .name("ritornel-rip".to_owned())
            .spawn(move || {
                let job = lock(&given).take();
                if let Some(job) = job {
                    work(working.discs(), &working, job);
                }
            });
        if let Err(error) = begun {
            let held = lock(&job).take().and_then(|job| job.held);
            let problem = format!("The rip could not start: {error}.");
            self.with(&drive, |slot| slot.end(held, Some(problem)));
        }
    }

    pub(crate) fn stop(&self, command: Command, drive: &str) -> Result<(), Refusal> {
        self.once(command, drive, |slot| {
            match slot.state {
                DiscDriveState::Ripping => slot.stop.store(true, Ordering::Release),
                DiscDriveState::Held if slot.busy() => return Err(Refusal::Busy),
                DiscDriveState::Held if slot.disc_name.is_some() => slot.end(None, None),
                DiscDriveState::Held => slot.empty(),
                _ => return Err(Refusal::NothingToDo),
            }
            Ok(())
        })
        .map(drop)
    }

    pub(crate) fn eject(
        &self,
        command: Command,
        drive: &str,
    ) -> Result<Result<(), Fault>, Refusal> {
        let disc = {
            let mut seen = lock(&self.state);
            if seen.did(&command)? {
                return Ok(Ok(()));
            }
            let slot = seen.slots.iter_mut().find(|slot| slot.id == drive);
            let slot = slot.ok_or(Refusal::NoDrive)?;
            if slot.busy() {
                return Err(Refusal::Busy);
            }
            let disc = slot.disc_name.clone().ok_or(Refusal::NothingToDo)?;
            slot.ejecting = true;
            disc
        };
        let ejected = self.host.eject(&disc);
        self.with(drive, |slot| {
            slot.ejecting = false;
            if ejected.is_ok() {
                slot.disc_name = None;
                if slot.held.is_none() {
                    slot.empty();
                }
            }
        });
        if ejected.is_ok() {
            lock(&self.state).done(command);
        }
        Ok(ejected)
    }

    fn run(&self, core: &Arc<Core>, mut job: Job) {
        // A rip that is gone on with is put back as it was if that ends early,
        // so without room to keep it, it is not gone on with.
        let before = match job.held.as_mut().map(Rip::copy).transpose() {
            Ok(before) => before,
            Err(error) => {
                let problem = format!("The rip could not go on: {error}.");
                self.with(&job.drive, |slot| slot.end(job.held.take(), Some(problem)));
                return;
            }
        };
        let outcome = self.read(core, &mut job);
        // The disc's own barcode says which edition it is better than any guess.
        if let Ok(rip) = &outcome
            && !job.disc.chosen
            && rip.barcode.is_some()
        {
            album::rank(&mut job.disc.albums, rip.barcode.as_deref());
            job.disc.edition = job
                .disc
                .albums
                .first()
                .map(|album| album.release_id.clone());
        }
        // A stop counts until the moment the album is being written.
        let sure = self.with(&job.drive, |slot| {
            let stopped = slot.stop.load(Ordering::Acquire);
            if let Some(disc) = &mut slot.disc {
                disc.albums.clone_from(&job.disc.albums);
                disc.edition.clone_from(&job.disc.edition);
            }
            match outcome {
                Ok(rip) if !stopped && rip.tracks.iter().all(extract::Track::sure) => {
                    slot.judge(&rip);
                    slot.state = DiscDriveState::Adding;
                    return Some(rip);
                }
                Ok(rip) if !stopped => slot.end(Some(rip), None),
                Err(error) if !stopped && !matches!(error, extract::Error::Stopped) => {
                    slot.end(before, Some(ended(&error)));
                }
                _ => slot.end(before, None),
            }
            None
        });
        if let Some(Some(rip)) = sure {
            self.add(core, &job, rip);
        }
    }

    fn read(&self, core: &Arc<Core>, job: &mut Job) -> Result<Rip, extract::Error> {
        let stop = Arc::clone(&job.stop);
        let mut drive = self
            .host
            .open(&job.model, &job.disc.toc, &mut |fault| {
                self.with(&job.drive, |slot| slot.away = *fault == Fault::Gone);
                !stop.load(Ordering::Acquire)
            })
            .map_err(|fault| match stop.load(Ordering::Acquire) {
                true => extract::Error::Stopped,
                false => extract::Error::Drive(fault),
            })?;
        self.with(&job.drive, |slot| slot.away = false);
        let online = self.online(core);
        let mut parity = |entry: &ritornel_rip::ctdb::Entry| {
            let (on, lookup) = online.as_ref()?;
            on.block_on(lookup.parity(entry)).ok().flatten()
        };
        let mut progress = Progress::new(self, job);
        if let Some(held) = job.held.take() {
            let known = &job.disc.known;
            return extract::again(drive.as_mut(), held, known, &mut parity, &mut progress);
        }
        let listed = online
            .as_ref()
            .and_then(|(on, lookup)| on.block_on(lookup.offset(&job.model)).ok().flatten());
        if listed.is_none() {
            tracing::warn!(drive = %job.model, "the drive's read offset is not known");
        }
        let options = self.host.options();
        let options = Options {
            offset: listed.unwrap_or(options.offset),
            ..options
        };
        extract::rip(
            drive.as_mut(),
            &job.disc.toc,
            options,
            &job.disc.known,
            &mut parity,
            &mut progress,
        )
    }

    /// Writes a rip out and has the library scan it.
    fn add(&self, core: &Arc<Core>, job: &Job, mut rip: Rip) {
        let album = job.disc.edition();
        // The cover at hand can be another edition's.
        let had = job.disc.cover.as_ref();
        let own = album
            .filter(|album| had.is_none_or(|(of, _)| *of != album.release_id))
            .and_then(|album| {
                let (on, lookup) = self.online(core)?;
                on.block_on(lookup.cover(album)).ok().flatten()
            });
        let when = write::now();
        let about = About {
            album,
            cover: own.as_ref().or(had.map(|(_, cover)| cover)),
            drive: &job.model,
            when: &when,
        };
        match write::write(&mut rip, &about, &job.into.folder) {
            Ok(folder) => {
                tracing::info!(folder = %folder.display(), "a disc was ripped");
                let scanned = scan(core, &job.into);
                self.with(&job.drive, |slot| {
                    slot.state = DiscDriveState::Added;
                    slot.problem = scanned.as_ref().err().map(|why| {
                        format!("The album was saved, but the library could not be scanned: {why}.")
                    });
                    if let Some(disc) = &mut slot.disc {
                        disc.in_library = scanned.is_ok();
                    }
                });
            }
            Err(error) => {
                // What took minutes to read is not thrown away.
                let folder = job.into.folder.display();
                let problem = format!("The rip could not be saved in {folder}: {error}.");
                self.with(&job.drive, |slot| slot.end(Some(rip), Some(problem)));
            }
        }
    }
}

/// Has the library scan the folder that an album was just put in, once a scan
/// that may have passed it by is over.
fn scan(core: &Core, into: &Place) -> Result<(), String> {
    let now = core.watching().map(|watching| watching.mono_ms());
    loop {
        match core.auto_scan(&into.root, into.source, AutoTrigger::Change, now) {
            Rescan::Busy => std::thread::sleep(Duration::from_millis(500)),
            Rescan::Failed(why) => return Err(why),
            _ => return Ok(()),
        }
    }
}

/// Why a rip ended, as the page says it.
fn ended(error: &extract::Error) -> String {
    match error {
        extract::Error::Drive(Fault::InUse) => {
            "Another copy of Ritornel is using this drive. Try again when it is done.".to_owned()
        }
        extract::Error::Drive(Fault::Denied) => DENIED.to_owned(),
        error => format!("The rip failed: {error}."),
    }
}

/// Where rips go, and the source of the library that is.
#[derive(Debug, Clone)]
pub(crate) struct Place {
    pub(crate) folder: PathBuf,
    pub(crate) root: String,
    pub(crate) source: Id,
}

#[derive(Debug)]
struct Job {
    drive: String,
    model: Model,
    disc: Loaded,
    stop: Arc<AtomicBool>,
    held: Option<Rip>,
    into: Place,
}

impl Slot {
    fn new(model: Model, id: String) -> Self {
        Self {
            id,
            model,
            disc_name: None,
            seen: Instant::now(),
            empty_since: None,
            state: DiscDriveState::Empty,
            away: false,
            problem: None,
            disc: None,
            held: None,
            stop: Arc::default(),
            ejecting: false,
        }
    }

    fn may_rip(&self, disc: &str, edition: Option<&str>) -> Result<(), Refusal> {
        if self.busy() {
            return Err(Refusal::Busy);
        }
        let loaded = self.disc.as_ref().filter(|loaded| loaded.id == disc);
        let loaded = loaded.ok_or(Refusal::AnotherDisc)?;
        // Until it is known what the disc is and what others have of it, a rip
        // would have no name and nothing to be checked against.
        if self.state == DiscDriveState::Identifying || loaded.tracks.is_empty() {
            return Err(Refusal::NothingToDo);
        }
        let known = |edition| loaded.albums.iter().any(|a| a.release_id == edition);
        if !edition.is_none_or(known) {
            return Err(Refusal::NoEdition);
        }
        Ok(())
    }

    fn may_keep(&self) -> Result<(), Refusal> {
        if self.busy() {
            return Err(Refusal::Busy);
        }
        match self.held {
            Some(_) => Ok(()),
            None => Err(Refusal::NothingToDo),
        }
    }

    /// Ends a rip with nothing written: it is held, if there is one to hold, and
    /// `problem` is what went wrong, if anything did.
    fn end(&mut self, held: Option<Rip>, problem: Option<String>) {
        if let Some(problem) = &problem {
            tracing::warn!(problem, "a disc was not ripped");
        }
        self.away = false;
        self.state = match (&held, &problem) {
            (Some(rip), _) => {
                self.judge(rip);
                DiscDriveState::Held
            }
            (None, Some(_)) => DiscDriveState::Failed,
            (None, None) => DiscDriveState::Ready,
        };
        if held.is_none()
            && let Some(disc) = &mut self.disc
        {
            (disc.phase, disc.remaining) = (None, None);
            for track in &mut disc.tracks {
                *track = waiting(track);
            }
        }
        self.held = held;
        self.problem = problem;
    }

    /// Shows a rip's tracks as they turned out.
    fn judge(&mut self, rip: &Rip) {
        self.away = false;
        if let Some(disc) = &mut self.disc {
            (disc.phase, disc.remaining) = (None, None);
            disc.tracks = rip.tracks.iter().map(judged).collect();
        }
    }

    fn busy(&self) -> bool {
        self.ejecting || matches!(self.state, DiscDriveState::Ripping | DiscDriveState::Adding)
    }

    fn load(&mut self, toc: DiscToc) {
        let tracks = toc
            .audio()
            .iter()
            .map(|(entry, end)| DiscTrack {
                number: entry.number.into(),
                duration_ms: ms(end - entry.start),
                read_duration_ms: 0,
                state: DiscTrackState::Waiting,
                accurate_rip: 0,
                ctdb: 0,
                damaged_duration_ms: 0,
            })
            .collect::<Vec<_>>();
        self.held = None;
        self.problem = None;
        self.state = DiscDriveState::Identifying;
        if tracks.is_empty() {
            self.state = DiscDriveState::Failed;
            self.problem = Some("The disc holds no audio.".to_owned());
        }
        self.disc = Some(Loaded {
            id: toc.musicbrainz().unwrap_or_default(),
            toc,
            albums: Vec::new(),
            edition: None,
            chosen: false,
            known: Known::default(),
            cover: None,
            small: None,
            in_library: false,
            unanswered: None,
            tracks,
            phase: None,
            remaining: None,
        });
    }

    fn empty(&mut self) {
        self.state = DiscDriveState::Empty;
        self.disc = None;
        self.problem = None;
    }

    fn shown(&self) -> DiscDrive {
        DiscDrive {
            drive: self.id.clone(),
            name: name(&self.model),
            state: self.state.clone(),
            away: self.away,
            problem: self.problem.clone(),
            loaded: self.disc_name.is_some(),
            // One that holds no audio is only in the way.
            disc: self
                .disc
                .as_ref()
                .filter(|disc| !disc.tracks.is_empty())
                .map(Loaded::shown),
        }
    }
}

/// A drive's maker and its model number. What kinds of disc it takes, which
/// most drives put before the number, says nothing here.
fn name(model: &Model) -> String {
    let kinds = |word: &&str| {
        let kind = word
            .trim_end_matches(['W', 'M'])
            .trim_end_matches(['R', 'O', '-', '+', '/']);
        !matches!(kind, "DVD" | "CD" | "BD" | "DVD-RAM") || word.chars().any(|c| c.is_ascii_digit())
    };
    let product: Vec<&str> = model.product.split_whitespace().filter(kinds).collect();
    let product = if product.is_empty() {
        model.product.trim().to_owned()
    } else {
        product.join(" ")
    };
    format!("{} {product}", model.vendor.trim())
        .trim()
        .to_owned()
}

/// A picture small enough to send in a message.
fn small(picture: &[u8]) -> Option<Vec<u8>> {
    let decoded = cover::decode(picture).ok()?;
    cover::scale_jpeg(Cow::Owned(decoded), COVER_SIDE).ok()
}

impl Loaded {
    /// The release it is ripped as.
    fn edition(&self) -> Option<&Album> {
        let wanted = self.edition.as_ref()?;
        self.albums.iter().find(|a| a.release_id == *wanted)
    }

    /// How many other people's rips of it are known. Many send theirs to both
    /// databases, so the counts are not added up.
    fn known_rips(&self) -> u32 {
        let pressing = |pressing: &Pressing| {
            let of = pressing.tracks.iter().map(|track| track.confidence);
            u32::from(of.max().unwrap_or(0))
        };
        let accurate = self.known.pressings.iter().map(pressing);
        let ctdb = self.known.entries.iter().map(|entry| entry.confidence);
        accurate.sum::<u32>().max(ctdb.fold(0, u32::saturating_add))
    }

    fn shown(&self) -> DiscInDrive {
        DiscInDrive {
            disc_id: self.id.clone(),
            editions: self.albums.iter().map(edition).collect(),
            edition: self.edition.clone(),
            in_library: self.in_library,
            known_rips: self.known_rips(),
            has_cover: self.small.is_some(),
            tracks: self.tracks.clone(),
            phase: self.phase.clone(),
            remaining_duration_ms: self
                .remaining
                .and_then(|left| u64::try_from(left.as_millis()).ok()),
        }
    }
}

fn edition(album: &Album) -> DiscEdition {
    DiscEdition {
        mb_release_id: album.release_id.clone(),
        title: album.title.clone(),
        artist: album.artist.text.clone(),
        date: album.date.clone(),
        country: album.country.clone(),
        barcode: album.barcode.clone(),
        titles: album.songs.iter().map(|song| song.title.clone()).collect(),
    }
}

fn waiting(track: &DiscTrack) -> DiscTrack {
    DiscTrack {
        read_duration_ms: 0,
        state: DiscTrackState::Waiting,
        accurate_rip: 0,
        ctdb: 0,
        damaged_duration_ms: 0,
        ..track.clone()
    }
}

/// Sectors as milliseconds.
fn ms(sectors: u32) -> u64 {
    u64::from(sectors) * 1000 / 75
}

/// A track as its rip ended.
fn judged(track: &extract::Track) -> DiscTrack {
    let state = if !track.sure() {
        DiscTrackState::Uncertain
    } else if track.repaired > 0 {
        DiscTrackState::Repaired
    } else if track.proof.found() {
        DiscTrackState::Verified
    } else {
        DiscTrackState::Consistent
    };
    let duration_ms = ms(track.end - track.entry.start);
    DiscTrack {
        number: track.entry.number.into(),
        duration_ms,
        read_duration_ms: duration_ms,
        state,
        accurate_rip: track.proof.accurate_rip.map_or(0, |found| found.confidence),
        ctdb: track.proof.ctdb,
        damaged_duration_ms: ms(track.doubtful) + u64::from(track.repaired) * 10 / 441,
    }
}

/// Keeps a drive's slot up to date as its disc is read.
struct Progress<'a> {
    discs: &'a Discs,
    drive: String,
    stop: Arc<AtomicBool>,
    /// Each track's sectors, and whether it is read in this rip.
    tracks: Vec<(u32, u32, bool)>,
    /// The tracks with a sector in doubt.
    doubted: BTreeSet<u32>,
    /// How many times each is read, as far as is known, and which this is.
    readings: u64,
    reading: Option<u64>,
    /// When this reading began, and what share of the rip was done by then.
    began: (Instant, f64),
}

impl<'a> Progress<'a> {
    fn new(discs: &'a Discs, job: &Job) -> Self {
        let (toc, known) = (&job.disc.toc, &job.disc.known);
        let tracks = toc
            .audio()
            .iter()
            .zip(&job.disc.tracks)
            .map(|((entry, end), track)| {
                (entry.start, *end, track.state == DiscTrackState::Waiting)
            })
            .collect();
        let unknown = known.pressings.is_empty() && known.entries.is_empty();
        Self {
            discs,
            drive: job.drive.clone(),
            stop: Arc::clone(&job.stop),
            tracks,
            doubted: BTreeSet::new(),
            // What no one else has ripped is read again to be sure of it.
            readings: if unknown { 2 } else { 1 },
            reading: Some(0),
            began: (Instant::now(), 0.),
        }
    }

    fn show(&self, work: impl FnOnce(&mut Loaded)) {
        self.discs
            .with(&self.drive, |slot| slot.disc.as_mut().map(work));
    }

    /// The share of the rip that is done.
    fn done(&self, tracks: &[DiscTrack]) -> f64 {
        let own = self.tracks.iter().zip(tracks).filter(|((.., own), _)| *own);
        let (read, all) = own.fold((0, 0), |(read, all), (_, track)| {
            (read + track.read_duration_ms, all + track.duration_ms)
        });
        read as f64 / all.max(1) as f64
    }

    fn enter(&mut self, phase: Phase) {
        let (reading, shown) = match phase {
            Phase::Reading => (Some(0), DiscPhase::Reading),
            Phase::ReadingAgain => (Some(1), DiscPhase::ReadingAgain),
            Phase::Settling => (None, DiscPhase::Settling),
            Phase::Repairing => (None, DiscPhase::Repairing),
        };
        if reading == Some(1) {
            self.readings = 2;
        }
        let mut done = 0.;
        self.show(|disc| {
            for track in &mut disc.tracks {
                if reading == Some(1) && track.state == DiscTrackState::Read {
                    track.read_duration_ms = track.duration_ms / 2;
                }
            }
            (disc.phase, disc.remaining) = (Some(shown), None);
            done = self.done(&disc.tracks);
        });
        // Each track that is ripped again is a reading of its own, which goes on
        // from the last.
        if self.reading != reading || self.began.1 == 0. {
            self.began = (Instant::now(), done);
        }
        self.reading = reading;
    }

    fn read(&mut self, from: u32, states: &[State]) {
        let Some(reading) = self.reading else { return };
        let to = from + states.len() as u32;
        for (at, (start, end, _)) in (0..).zip(&self.tracks) {
            let mut own = (from..)
                .zip(states)
                .filter(|(s, _)| (start..end).contains(&s));
            if own.any(|(_, state)| *state == State::Suspect) {
                self.doubted.insert(at);
            }
        }
        self.show(|disc| {
            let tracks = self.tracks.iter().zip(&mut disc.tracks);
            for (at, ((start, end, own), track)) in (0..).zip(tracks) {
                let settled = matches!(track.state, DiscTrackState::Verified);
                if !own || settled || to <= *start || from >= *end {
                    continue;
                }
                let read = ms(to.min(*end) - start) + reading * track.duration_ms;
                track.read_duration_ms = read / self.readings;
                track.state = if to < *end {
                    DiscTrackState::Reading
                } else if reading == 1 && !self.doubted.contains(&at) {
                    DiscTrackState::Consistent
                } else {
                    DiscTrackState::Read
                };
            }
            let (began, before) = self.began;
            let (elapsed, done) = (began.elapsed(), self.done(&disc.tracks));
            // The first seconds, as the disc comes up to speed, say little.
            disc.remaining = (elapsed > Duration::from_secs(5) && done > before)
                .then(|| elapsed.mul_f64((1. - done).max(0.) / (done - before)));
        });
    }
}

impl Watch for Progress<'_> {
    fn on(&mut self, event: Event<'_>) -> bool {
        match event {
            Event::Phase(phase) => self.enter(phase),
            Event::Sectors(from, states) => {
                if states.first() != Some(&State::Unread) {
                    self.read(from, states);
                }
            }
            Event::Proven(number, proof) => self.show(|disc| {
                let own = |track: &&mut DiscTrack| track.number == u32::from(number);
                if let Some(track) = disc.tracks.iter_mut().find(own) {
                    track.state = DiscTrackState::Verified;
                    track.read_duration_ms = track.duration_ms;
                    track.accurate_rip = proof.accurate_rip.map_or(0, |f| f.confidence);
                    track.ctdb = proof.ctdb;
                }
            }),
            Event::Away(away) => {
                self.discs.with(&self.drive, |slot| slot.away = away);
            }
        }
        !self.stop.load(Ordering::Acquire)
    }
}

/// The source of the library that holds a folder, if any does: its name and
/// where it is.
pub(crate) fn holder<'a>(
    folder: &Path,
    sources: impl IntoIterator<Item = (&'a str, &'a Path)>,
) -> Option<&'a str> {
    let real = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let folder = real(folder);
    sources
        .into_iter()
        .find(|(_, path)| folder.starts_with(real(path)))
        .map(|(name, _)| name)
}

#[cfg(any(test, feature = "test-hooks"))]
mod simulated {
    use super::*;
    use ritornel_rip::sim::{IMAGE_OFFSET, SimDrive, table};

    /// A drive that holds one disc, read from a file.
    #[derive(Debug)]
    pub(super) struct Simulated {
        image: Image,
        opened: AtomicBool,
        ejected: AtomicBool,
    }

    impl Simulated {
        pub(super) fn new(image: Image) -> Self {
            Self {
                image,
                opened: AtomicBool::new(false),
                ejected: AtomicBool::new(false),
            }
        }

        fn is(&self, word: &str) -> bool {
            self.image.damage.iter().any(|damage| damage == word)
        }
    }

    impl Host for Simulated {
        fn drives(&self, _busy: &[String]) -> Vec<Found> {
            vec![Found {
                model: Model {
                    vendor: "Test".to_owned(),
                    product: "DVD+/-RW Z1".to_owned(),
                    revision: "1".to_owned(),
                },
                disc: (!self.ejected.load(Ordering::Acquire)).then(|| "disk0".to_owned()),
            }]
        }

        fn toc(&self, _disc: &str) -> Result<DiscToc, Fault> {
            if self.is("denied") {
                return Err(Fault::Denied);
            }
            table(&self.image.toc).ok_or(Fault::Unreadable)
        }

        fn open(
            &self,
            _model: &Model,
            _toc: &DiscToc,
            _waiting: &mut dyn FnMut(&Fault) -> bool,
        ) -> Result<Box<dyn Drive>, Fault> {
            let again = self.opened.swap(true, Ordering::AcqRel);
            let damage: &[String] = if again { &[] } else { &self.image.damage };
            if !again && self.is("in-use") {
                return Err(Fault::InUse);
            }
            SimDrive::of_image(&self.image.audio, &self.image.toc, damage)
                .map(|drive| Box::new(drive) as Box<dyn Drive>)
                .map_err(|error| Fault::Refused(error.to_string()))
        }

        fn eject(&self, _disc: &str) -> Result<(), Fault> {
            self.ejected.store(true, Ordering::Release);
            Ok(())
        }

        fn options(&self) -> Options {
            Options {
                offset: IMAGE_OFFSET,
                // It has none, and a test's disc is short.
                cache: 100,
                ..Options::default()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::dispatch::CoreServices;
    use crate::session::SessionGrant;
    use crate::testing::{Scratch, core_with};
    use ritornel_contract::{CommandId, Frame, Request, RequestId, TokenRole};
    use ritornel_rip::sim::table;

    const WAIT: Duration = Duration::from_secs(60);
    const TOC: [u32; 4] = [0, 200, 400, 603];

    struct Rig {
        core: Arc<Core>,
        session: Arc<crate::session::Session>,
        rips: PathBuf,
        commands: std::cell::Cell<u8>,
        _scratch: (Scratch, Scratch),
    }

    impl Rig {
        fn new(damage: &[&str]) -> Self {
            let files = Scratch::new();
            let audio = files.path().join("disc.pcm");
            let samples: Vec<u8> = (0..603 * 588_u32)
                .flat_map(|n| (n.wrapping_mul(0x9E37_79B1) & 0x0FFF_0FFF).to_le_bytes())
                .collect();
            std::fs::write(&audio, samples).unwrap();
            let rips = files.path().join("rips");
            let (core, scratch) = core_with(CoreServices {
                discs: DiscsRun {
                    folder: Some(rips.clone()),
                    image: Some(Image {
                        audio,
                        toc: TOC.to_vec(),
                        damage: damage.iter().map(|d| (*d).to_owned()).collect(),
                    }),
                },
                ..CoreServices::default()
            });
            let session = core.open_session(SessionGrant::OWNER).unwrap();
            let rig = Self {
                core,
                session,
                rips,
                commands: std::cell::Cell::new(1),
                _scratch: (files, scratch),
            };
            rig.hello();
            rig.ok("library.create", json!({}));
            rig
        }

        fn hello(&self) {
            let hello = json!({
                "name": "test",
                "kind": "cli",
                "version": "1.2.3",
                "contractVersion": ritornel_contract::CONTRACT_VERSION,
                "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
            });
            self.send("server.hello", hello).unwrap();
        }

        fn call(&self, method: &str, mut params: Value) -> Result<Value, Value> {
            if !method.ends_with(".list") && params.get("commandId").is_none() {
                let command = self.commands.get();
                self.commands.set(command + 1);
                params["commandId"] = json!(CommandId::from(Id::from_bytes([command; 16])));
            }
            self.send(method, params)
        }

        fn send(&self, method: &str, params: Value) -> Result<Value, Value> {
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: method.to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
                panic!("a request gets a response");
            };
            response
                .outcome
                .map_err(|error| json!({ "code": error.data.code, "message": error.message }))
        }

        fn ok(&self, method: &str, params: Value) -> Value {
            self.call(method, params)
                .unwrap_or_else(|error| panic!("{method} was refused: {error}"))
        }

        /// The drive once it stands so.
        fn once(&self, state: &str) -> Value {
            let deadline = Instant::now() + WAIT;
            loop {
                let drive = self.ok("discs.list", json!({}))["drives"][0].clone();
                if drive["state"] == state {
                    return drive;
                }
                assert!(
                    Instant::now() < deadline,
                    "the drive never was {state}: {drive}"
                );
                std::thread::sleep(Duration::from_millis(20)); // sleep: a drive tells no one
            }
        }

        fn rip(&self, drive: &Value) -> Value {
            let disc = &drive["disc"]["discId"];
            self.ok(
                "discs.rip",
                json!({ "drive": drive["drive"], "discId": disc }),
            )
        }

        fn albums(&self) -> Vec<PathBuf> {
            let Ok(artists) = std::fs::read_dir(&self.rips) else {
                return Vec::new();
            };
            artists
                .flat_map(|artist| std::fs::read_dir(artist.unwrap().path()).unwrap())
                .map(|album| album.unwrap().path())
                .collect()
        }
    }

    fn states(drive: &Value) -> Vec<&str> {
        let tracks = drive["disc"]["tracks"].as_array().unwrap();
        tracks
            .iter()
            .map(|t| t["state"].as_str().unwrap())
            .collect()
    }

    #[test]
    fn disc_is_ripped_into_a_folder_the_library_then_has() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        assert_eq!(drive["name"], "Test Z1");
        assert_eq!(states(&drive), ["waiting"; 3]);
        assert!(
            !rig.rips.exists(),
            "a folder was made before it was asked for"
        );

        rig.rip(&drive);
        let drive = rig.once("added");
        assert_eq!(states(&drive), ["consistent"; 3]);
        assert_eq!(drive["disc"]["inLibrary"], true);
        assert_eq!(rig.albums().len(), 1);
        let sources = rig.ok("sources.list", json!({}));
        assert_eq!(sources["sources"][0]["name"], "Ritornel Rips");
    }

    #[test]
    fn rip_in_doubt_is_held_until_its_disc_is_cleaned() {
        let rig = Rig::new(&["dead:250-260"]);
        rig.rip(&rig.once("ready"));
        let drive = rig.once("held");
        assert_eq!(states(&drive), ["consistent", "uncertain", "consistent"]);
        assert_eq!(drive["disc"]["tracks"][1]["damagedDurationMs"], 133);
        assert!(rig.albums().is_empty(), "a rip in doubt was added unasked");

        rig.rip(&drive);
        let drive = rig.once("added");
        assert_eq!(states(&drive), ["consistent"; 3]);
        assert_eq!(rig.albums().len(), 1);
    }

    #[test]
    fn held_rip_is_still_there_when_reading_on_fails() {
        let rig = Rig::new(&["dead:250-260"]);
        rig.rip(&rig.once("ready"));
        let drive = rig.once("held");
        // The next time the drive is opened, there is no image to read.
        std::fs::remove_file(rig.rips.with_file_name("disc.pcm")).unwrap();
        rig.rip(&drive);
        let deadline = Instant::now() + WAIT;
        let drive = loop {
            let drive = rig.once("held");
            if drive["problem"].is_string() {
                break drive;
            }
            assert!(Instant::now() < deadline, "the drive never said why");
            std::thread::sleep(Duration::from_millis(20)); // sleep: a drive tells no one
        };
        assert_eq!(states(&drive), ["consistent", "uncertain", "consistent"]);
        rig.ok("discs.keep", json!({ "drive": drive["drive"] }));
        rig.once("added");
        assert_eq!(rig.albums().len(), 1);
    }

    fn found(product: &str, disc: Option<&str>) -> Found {
        Found {
            model: Model {
                vendor: "Test".to_owned(),
                product: product.to_owned(),
                revision: String::new(),
            },
            disc: disc.map(str::to_owned),
        }
    }

    #[test]
    fn drives_of_one_model_are_told_apart() {
        let mut seen = Seen::default();
        let (a, b) = (found("A", None), found("B", None));
        let mut look = |drives: &[&Found]| {
            let drives: Vec<Found> = drives.iter().copied().cloned().collect();
            seen.places(&drives)
        };
        assert_eq!(look(&[&b]), ["drive-0"]);
        // One that is listed before it takes no other's ID.
        assert_eq!(look(&[&a, &b, &b]), ["drive-1", "drive-0", "drive-2"]);
        assert_eq!(look(&[&b, &b]), ["drive-0", "drive-2"]);
    }

    #[test]
    fn drive_left_alone_keeps_its_place_when_its_twin_is_unplugged() {
        let mut seen = Seen::default();
        let twins = [found("A", Some("disk4")), found("A", Some("disk5"))];
        assert_eq!(seen.places(&twins), ["drive-0", "drive-1"]);
        for (slot, drive) in seen.slots.iter_mut().zip(&twins) {
            slot.disc_name.clone_from(&drive.disc);
        }
        assert_eq!(seen.places(&twins[1..]), ["drive-1"]);
    }

    #[test]
    fn refused_rip_sets_no_folder_up() {
        let rig = Rig::new(&[]);
        rig.once("ready");
        for method in ["discs.rip", "discs.keep"] {
            let mut missing = json!({ "drive": "drive-7" });
            if method == "discs.rip" {
                missing["discId"] = json!("d");
            }
            assert_eq!(rig.call(method, missing).unwrap_err()["code"], "not_found");
        }
        assert!(!rig.rips.exists());
        assert_eq!(rig.ok("sources.list", json!({}))["sources"], json!([]));
    }

    #[test]
    fn first_rip_needs_the_right_to_add_a_folder() {
        let mut rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let asked = json!({ "drive": drive["drive"], "discId": drive["disc"]["discId"] });
        let owner = std::mem::replace(
            &mut rig.session,
            rig.core
                .open_session(SessionGrant::for_role(TokenRole::Personal))
                .unwrap(),
        );
        rig.hello();
        assert_eq!(
            rig.call("discs.rip", asked.clone()).unwrap_err()["code"],
            "forbidden"
        );
        assert!(!rig.rips.exists());

        let personal = std::mem::replace(&mut rig.session, owner);
        rig.ok("discs.rip", asked.clone());
        rig.once("added");
        rig.session = personal;
        rig.ok("discs.rip", asked);
    }

    #[test]
    fn command_id_is_not_taken_for_another_command() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let command = CommandId::from(Id::from_bytes([0x77; 16]));
        let eject = json!({ "drive": drive["drive"], "commandId": command });
        rig.ok("discs.eject", eject.clone());
        rig.ok("discs.eject", eject.clone());
        let reused = rig.call("discs.stop", eject).unwrap_err();
        assert_eq!(reused["code"], "idempotency_mismatch");
    }

    #[test]
    fn release_that_the_disc_is_not_known_to_be_is_refused() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let asked = json!({
            "drive": drive["drive"],
            "discId": drive["disc"]["discId"],
            "edition": "00000001-0000-4000-8000-000000000000",
        });
        assert_eq!(rig.call("discs.rip", asked).unwrap_err()["code"], "invalid");
        assert!(!rig.rips.exists());
    }

    #[test]
    fn held_rip_outlasts_its_disc_until_it_is_dropped() {
        let rig = Rig::new(&["dead:250-260"]);
        rig.rip(&rig.once("ready"));
        let held = rig.once("held");
        assert_eq!(held["loaded"], true);
        rig.ok("discs.eject", json!({ "drive": held["drive"] }));
        let held = rig.once("held");
        assert_eq!(held["loaded"], false);
        assert_eq!(states(&held)[1], "uncertain");

        rig.ok("discs.stop", json!({ "drive": held["drive"] }));
        assert!(rig.once("empty").get("disc").is_none());
        assert!(rig.albums().is_empty());
    }

    #[test]
    fn progress_counts_the_second_read_of_a_disc_no_one_knows() {
        let discs = Discs::new(DiscsRun::default());
        let drive = found("A", Some("disk4"));
        lock(&discs.state).places(std::slice::from_ref(&drive));
        let toc = table(&[0, 300, 600]).unwrap();
        let job = discs
            .with("drive-0", |slot| {
                slot.load(toc);
                Job {
                    drive: slot.id.clone(),
                    model: slot.model.clone(),
                    disc: slot.disc.clone().unwrap(),
                    stop: Arc::default(),
                    held: None,
                    into: Place {
                        folder: PathBuf::new(),
                        root: String::new(),
                        source: Id::from_bytes([1; 16]),
                    },
                }
            })
            .unwrap();
        let mut progress = Progress::new(&discs, &job);
        let shares = || -> Vec<u64> {
            discs
                .with("drive-0", |slot| {
                    let tracks = &slot.disc.as_ref().unwrap().tracks;
                    let share = |t: &DiscTrack| t.read_duration_ms * 100 / t.duration_ms;
                    tracks.iter().map(share).collect()
                })
                .unwrap()
        };
        progress.on(Event::Phase(Phase::Reading));
        progress.on(Event::Sectors(0, &[State::Read; 300]));
        assert_eq!(shares(), [50, 0]);
        progress.on(Event::Sectors(300, &[State::Read; 300]));
        progress.on(Event::Phase(Phase::ReadingAgain));
        assert_eq!(shares(), [50, 50]);
        progress.on(Event::Sectors(0, &[State::Settled; 150]));
        assert_eq!(shares(), [75, 50]);
        progress.on(Event::Sectors(150, &[State::Settled; 150]));
        progress.on(Event::Sectors(300, &[State::Suspect; 300]));
        assert_eq!(shares(), [100, 100]);
        let states = discs.with("drive-0", |slot| {
            let tracks = slot.disc.iter().flat_map(|disc| &disc.tracks);
            tracks.map(|track| track.state.clone()).collect::<Vec<_>>()
        });
        // One with a sector in doubt has still to be settled.
        let expected = [DiscTrackState::Consistent, DiscTrackState::Read];
        assert_eq!(states.unwrap(), expected);
    }

    #[test]
    fn disc_is_not_ripped_while_it_is_ejected() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let id = drive["drive"].as_str().unwrap();
        rig.core.discs().with(id, |slot| slot.ejecting = true);
        let asked = json!({ "drive": id, "discId": drive["disc"]["discId"] });
        assert_eq!(
            rig.call("discs.rip", asked).unwrap_err()["code"],
            "conflict"
        );
    }

    #[test]
    fn server_that_stops_ends_its_rips() {
        let rig = Rig::new(&["gone:250-260"]);
        rig.rip(&rig.once("ready"));
        rig.core.discs().close(WAIT);
        let drive = rig.once("ready");
        let asked = json!({ "drive": drive["drive"], "discId": drive["disc"]["discId"] });
        assert_eq!(
            rig.call("discs.rip", asked).unwrap_err()["code"],
            "conflict"
        );
    }

    #[test]
    fn rip_in_doubt_is_added_when_asked() {
        let rig = Rig::new(&["dead:250-260"]);
        rig.rip(&rig.once("ready"));
        let drive = rig.once("held");
        let keep = json!({
            "drive": drive["drive"],
            "commandId": CommandId::from(Id::from_bytes([0x77; 16])),
        });
        rig.ok("discs.keep", keep.clone());
        let drive = rig.once("added");
        assert_eq!(states(&drive)[1], "uncertain");
        // Sent again, as after a lost reply, it adds nothing more.
        rig.ok("discs.keep", keep);
        assert_eq!(rig.albums().len(), 1);
    }

    #[test]
    fn rip_waits_for_a_drive_that_went_away_until_it_is_stopped() {
        let rig = Rig::new(&["gone:250-260"]);
        rig.rip(&rig.once("ready"));
        let deadline = Instant::now() + WAIT;
        let drive = loop {
            let drive = rig.once("ripping");
            if drive["away"] == true {
                break drive;
            }
            assert!(Instant::now() < deadline, "the drive never went away");
            std::thread::sleep(Duration::from_millis(20)); // sleep: a drive tells no one
        };
        rig.ok("discs.stop", json!({ "drive": drive["drive"] }));
        let drive = rig.once("ready");
        assert_eq!(drive["away"], false);
        assert_eq!(states(&drive), ["waiting"; 3]);
        rig.rip(&drive);
        rig.once("added");
    }

    #[test]
    fn drive_that_may_not_be_used_says_so() {
        let rig = Rig::new(&["denied"]);
        let drive = rig.once("empty");
        assert_eq!(drive["problem"], DENIED);
    }

    #[test]
    fn drive_in_use_elsewhere_is_not_ripped_from() {
        let rig = Rig::new(&["in-use"]);
        rig.rip(&rig.once("ready"));
        let drive = rig.once("failed");
        let problem = drive["problem"].as_str().unwrap();
        assert!(problem.starts_with("Another copy of Ritornel"), "{problem}");
        rig.rip(&drive);
        rig.once("added");
    }

    #[test]
    fn another_disc_than_the_one_shown_is_not_ripped() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let wrong = json!({ "drive": drive["drive"], "discId": "another" });
        let refused = rig.call("discs.rip", wrong).unwrap_err();
        assert_eq!(refused["code"], "conflict");
        rig.once("ready");
    }

    #[test]
    fn disc_is_not_ripped_before_it_is_identified() {
        let rig = Rig::new(&[]);
        let drive = rig.once("ready");
        let id = drive["drive"].as_str().unwrap();
        rig.core
            .discs()
            .with(id, |slot| slot.state = DiscDriveState::Identifying);
        let asked = json!({ "drive": id, "discId": drive["disc"]["discId"] });
        assert_eq!(
            rig.call("discs.rip", asked).unwrap_err()["code"],
            "conflict"
        );
    }

    #[test]
    fn drive_is_named_by_its_maker_and_model() {
        let named = |vendor: &str, product: &str| {
            name(&Model {
                vendor: vendor.to_owned(),
                product: product.to_owned(),
                revision: String::new(),
            })
        };
        assert_eq!(named("Acme", "DVD+/-RW AB316"), "Acme AB316");
        assert_eq!(named("HL-DT-ST", "BD-RE BU40N"), "HL-DT-ST BD-RE BU40N");
        assert_eq!(named("ACME", "DVD-ROM"), "ACME DVD-ROM");
    }

    #[test]
    fn folder_inside_a_source_is_that_sources() {
        let files = Scratch::new();
        let music = files.path().join("music");
        std::fs::create_dir_all(music.join("rips")).unwrap();
        let other = files.path().join("other");
        let sources = [("Other", other.as_path()), ("Music", music.as_path())];
        assert_eq!(holder(&music.join("rips"), sources), Some("Music"));
        assert_eq!(holder(files.path(), sources), None);
    }
}
