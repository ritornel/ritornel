//! The machine's own drives, through `ritornel-cdrom`.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::Path;
use std::time::{Duration, Instant};

use ritornel_cdrom::{Beside, Disc, Failed};

use crate::drive::{Block, Drive, Extras, Fault, Model, Order};
use crate::toc::DiscToc;

/// A drive, and the name of the disc in it, which [`toc`] and [`eject`] take.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub model: Model,
    pub disc: Option<String>,
}

/// Every CD drive of the machine. One whose disc is among `busy` is left alone.
pub fn drives(busy: &[String]) -> Vec<Found> {
    ritornel_cdrom::drives(busy)
        .into_iter()
        .map(|found| Found {
            model: Model {
                vendor: found.vendor,
                product: found.product,
                revision: found.revision,
            },
            disc: found.disc,
        })
        .collect()
}

/// The table of contents of the disc in a drive.
pub fn toc(disc: &str) -> Result<DiscToc, Fault> {
    table(&Disc::open(disc).map_err(fault)?)
}

/// Lets go of a disc and opens the drive, unless a rip is reading it.
pub fn eject(disc: &str) -> Result<(), Fault> {
    let _claim = claim(&std::env::temp_dir(), disc)?;
    ritornel_cdrom::eject(disc).map_err(fault)
}

fn table(disc: &Disc) -> Result<DiscToc, Fault> {
    let bytes = disc.table_of_contents().map_err(fault)?;
    DiscToc::from_full(&bytes)
        .ok_or_else(|| Fault::Refused("the disc's table of contents makes no sense".to_owned()))
}

fn fault(failed: Failed) -> Fault {
    match failed {
        Failed::Unreadable => Fault::Unreadable,
        Failed::Gone => Fault::Gone,
        Failed::Denied => Fault::Denied,
        Failed::Other(error) => Fault::Refused(error.to_string()),
    }
}

/// How long a drive has to be ready.
const SPIN_UP: Duration = Duration::from_secs(60);
/// How many times in a row a drive may turn this account away. Linux lists one
/// that was just plugged in a moment before it says who may use it.
const TURNED_AWAY: u32 = 5;

/// Opens a disc in a drive of this model, waiting for one that is not ready:
/// a drive that takes its power from the computer may drop off as it spins
/// up, and be back with its disc some seconds later. `waiting` is told why it
/// is not ready, and asked whether to go on.
pub fn open_when_ready(
    model: &Model,
    toc: &DiscToc,
    waiting: impl FnMut(&Fault) -> bool,
) -> Result<Box<dyn Drive>, Fault> {
    let open = || RealDrive::open(model.clone(), toc.clone());
    let drive = when_ready(open, waiting, Duration::from_secs(1))?;
    Ok(Box::new(drive))
}

fn when_ready<T>(
    mut open: impl FnMut() -> Result<T, Fault>,
    mut waiting: impl FnMut(&Fault) -> bool,
    pause: Duration,
) -> Result<T, Fault> {
    let began = Instant::now();
    let mut denied = 0;
    loop {
        let fault = match open() {
            Ok(opened) => return Ok(opened),
            Err(fault) => fault,
        };
        denied = if fault == Fault::Denied {
            denied + 1
        } else {
            0
        };
        let may_pass = match fault {
            Fault::Unreadable | Fault::Gone => began.elapsed() < SPIN_UP,
            Fault::Denied => denied < TURNED_AWAY,
            _ => false,
        };
        if !(may_pass && waiting(&fault)) {
            return Err(fault);
        }
        std::thread::sleep(pause);
    }
}

/// A disc open for reading, and the claim to it.
#[derive(Debug)]
struct Opened {
    disc: Disc,
    _claim: Option<File>,
}

/// Opens this disc in whichever drive of this model it is in: one that went
/// away may be back under another name, and there may be two of a kind.
fn find(model: &Model, toc: &DiscToc) -> Result<Opened, Fault> {
    let names = drives(&[])
        .into_iter()
        .filter(|drive| drive.model == *model)
        .filter_map(|drive| drive.disc);
    first_open(names.map(|name| {
        let disc = Disc::open(&name).map_err(fault)?;
        if table(&disc)? != *toc {
            return Err(Fault::AnotherDisc);
        }
        let _claim = claim(&std::env::temp_dir(), &name)?;
        Ok(Opened { disc, _claim })
    }))
}

/// The first that opens. With none, a drive that could not be looked into says
/// more than one that has another disc, since it may have this one.
fn first_open<T>(tried: impl Iterator<Item = Result<T, Fault>>) -> Result<T, Fault> {
    let mut why = None;
    for one in tried {
        match one {
            Ok(_) | Err(Fault::InUse) => return one,
            Err(Fault::AnotherDisc) => {
                why.get_or_insert(Fault::AnotherDisc);
            }
            Err(fault) => why = Some(fault),
        }
    }
    Err(why.unwrap_or(Fault::Gone))
}

/// Claims a disc for as long as the file is held, so that two copies of
/// Ritornel on one computer do not pull its drive two ways. The system gives
/// up a claim with the process that made it. With nowhere to make one, a rip
/// goes on without.
fn claim(folder: &Path, disc: &str) -> Result<Option<File>, Fault> {
    let name: String = disc.chars().filter(char::is_ascii_alphanumeric).collect();
    let path = folder.join(format!("ritornel-cd-{name}.lock"));
    let made = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path);
    let Ok(file) = made else { return Ok(None) };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Err(Fault::InUse),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

#[derive(Debug)]
struct RealDrive {
    model: Model,
    /// The disc's, which it is known by.
    toc: DiscToc,
    /// `None` while the drive is away.
    opened: Option<Opened>,
    extras: Extras,
    order: Order,
}

impl RealDrive {
    fn open(model: Model, toc: DiscToc) -> Result<Self, Fault> {
        let mut drive = Self {
            opened: Some(find(&model, &toc)?),
            model,
            toc,
            extras: Extras::default(),
            order: Order::C2First,
        };
        drive.learn()?;
        Ok(drive)
    }

    fn disc(&self) -> Result<&Disc, Fault> {
        self.opened
            .as_ref()
            .map(|opened| &opened.disc)
            .ok_or(Fault::Gone)
    }

    /// Finds out what this drive reads beside the audio, by asking it a
    /// little way into the disc's first audio track.
    fn learn(&mut self) -> Result<(), Fault> {
        const SAMPLE: u32 = 16;
        let Some((first, end)) = self.toc.audio().first().copied() else {
            return Err(Fault::Refused("the disc holds no audio".to_owned()));
        };
        let at = first.start + 150.min((end - first.start).saturating_sub(SAMPLE));
        // The disc may still be coming up to speed.
        self.read(at, SAMPLE, Extras::default())?;
        for (c2, subcode) in [(true, true), (true, false), (false, true)] {
            let extras = Extras { c2, subcode };
            let block = match self.read(at, SAMPLE, extras) {
                Ok(block) => block,
                // Some systems say this of a read that they cannot do.
                Err(Fault::Gone) => {
                    self.reopen()?;
                    continue;
                }
                Err(_) => continue,
            };
            // With both, only a subchannel that checks says which is which.
            if extras.c2 && extras.subcode {
                let Some(order) = block.find_order() else {
                    continue;
                };
                self.order = order;
            }
            self.extras = extras;
            break;
        }
        Ok(())
    }
}

impl Drive for RealDrive {
    fn model(&self) -> &Model {
        &self.model
    }

    fn extras(&self) -> Extras {
        self.extras
    }

    fn toc(&mut self) -> Result<DiscToc, Fault> {
        table(self.disc()?)
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let beside = Beside {
            c2: extras.c2,
            subchannel: extras.subcode,
        };
        Ok(Block {
            bytes: self.disc()?.read(sector, count, beside).map_err(fault)?,
            extras,
            order: self.order,
        })
    }

    fn set_speed(&mut self, times: Option<u16>) {
        // A drive that will not change its speed is left at the one it has.
        let _ = self.disc().map(|disc| disc.set_speed(times));
    }

    fn reopen(&mut self) -> Result<(), Fault> {
        // The system cannot clear away a drive that is still held open.
        self.opened = None;
        self.opened = Some(find(&self.model, &self.toc)?);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Opens a drive that says these in turn, and then opens. Gives what came
    /// of it and how often it was tried.
    fn opened(says: &[Fault]) -> (Result<(), Fault>, usize) {
        let mut tries = 0;
        let open = || {
            tries += 1;
            says.get(tries - 1).cloned().map_or(Ok(()), Err)
        };
        (when_ready(open, |_| true, Duration::ZERO), tries)
    }

    #[test]
    fn drive_just_plugged_in_has_a_moment_to_let_this_account_in() {
        let mut says = vec![Fault::Gone; 9];
        says.extend([Fault::Denied, Fault::Denied]);
        assert_eq!(opened(&says), (Ok(()), 12));
        // One that never does is not waited for as one that is away.
        assert_eq!(opened(&vec![Fault::Denied; 9]), (Err(Fault::Denied), 5));
        assert_eq!(opened(&[Fault::InUse]), (Err(Fault::InUse), 1));
    }

    #[test]
    fn drive_that_may_have_the_disc_outweighs_its_twin_with_another() {
        let why = |tried: &[Fault]| first_open(tried.iter().cloned().map(Err::<(), _>)).err();
        let (denied, other) = (Fault::Denied, Fault::AnotherDisc);
        assert_eq!(why(&[denied.clone(), other.clone()]), Some(Fault::Denied));
        assert_eq!(why(&[other.clone(), denied]), Some(Fault::Denied));
        assert_eq!(why(&[other]), Some(Fault::AnotherDisc));
        assert_eq!(why(&[]), Some(Fault::Gone));
    }

    #[test]
    fn disc_is_claimed_by_one_at_a_time() {
        let files = tempfile::tempdir().unwrap();
        let first = claim(files.path(), "disk4").unwrap();
        assert!(first.is_some());
        assert!(matches!(claim(files.path(), "disk4"), Err(Fault::InUse)));
        assert!(claim(files.path(), "D:").unwrap().is_some());
        drop(first);
        assert!(claim(files.path(), "disk4").unwrap().is_some());
        // Nowhere to make a claim.
        assert!(claim(&files.path().join("none"), "sr0").unwrap().is_none());
    }
}
