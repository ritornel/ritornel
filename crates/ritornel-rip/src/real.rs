//! The machine's own drives, through `ritornel-cdrom`.

use std::time::{Duration, Instant};

use ritornel_cdrom::{Beside, Disc, Failed};

use crate::drive::{Block, Drive, Extras, Fault, Model, Order};
use crate::toc::DiscToc;

/// A drive, and the name of the disc in it, which [`open`] takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub model: Model,
    pub disc: Option<String>,
}

/// Every CD drive of the machine.
pub fn drives() -> Vec<Found> {
    ritornel_cdrom::drives()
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

/// Lets go of a disc and opens the drive.
pub fn eject(disc: &str) -> Result<(), Fault> {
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
        Failed::Other(error) => Fault::Refused(error.to_string()),
    }
}

/// How long a drive has to be ready.
const SPIN_UP: Duration = Duration::from_secs(60);

/// Opens the disc in a drive of this model, waiting for one that is not ready:
/// a drive that takes its power from the computer may drop off as it spins
/// up, and be back with its disc some seconds later. `waiting` is asked now
/// and then whether to go on.
pub fn open_when_ready(
    model: &Model,
    mut waiting: impl FnMut() -> bool,
) -> Result<Box<dyn Drive>, Fault> {
    let began = Instant::now();
    loop {
        // It may come back under another name.
        let opened = find(model).and_then(|disc| open(&disc, model.clone()));
        match opened {
            Err(Fault::Unreadable | Fault::Gone) if began.elapsed() < SPIN_UP && waiting() => {
                std::thread::sleep(Duration::from_secs(1));
            }
            Ok(drive) => return Ok(Box::new(drive)),
            Err(fault) => return Err(fault),
        }
    }
}

/// The name of the disc in a drive of this model.
fn find(model: &Model) -> Result<String, Fault> {
    drives()
        .into_iter()
        .filter(|drive| drive.model == *model)
        .find_map(|drive| drive.disc)
        .ok_or(Fault::Gone)
}

fn open(disc: &str, model: Model) -> Result<RealDrive, Fault> {
    let mut drive = RealDrive {
        disc: Some(Disc::open(disc).map_err(fault)?),
        model,
        extras: Extras::default(),
        order: Order::C2First,
    };
    drive.learn()?;
    Ok(drive)
}

#[derive(Debug)]
struct RealDrive {
    /// `None` while the drive is away.
    disc: Option<Disc>,
    model: Model,
    extras: Extras,
    order: Order,
}

impl RealDrive {
    /// Finds out what this drive reads beside the audio, by asking it a
    /// little way into the disc's first audio track.
    fn learn(&mut self) -> Result<(), Fault> {
        const SAMPLE: u32 = 16;
        let toc = self.toc()?;
        let Some((first, end)) = toc.audio().first().copied() else {
            return Err(Fault::Refused("the disc holds no audio".to_owned()));
        };
        let at = first.start + 150.min((end - first.start).saturating_sub(SAMPLE));
        // The disc may still be coming up to speed.
        self.read(at, SAMPLE, Extras::default())?;
        for (c2, subcode) in [(true, true), (true, false), (false, true)] {
            let extras = Extras { c2, subcode };
            let block = match self.read(at, SAMPLE, extras) {
                Ok(block) => block,
                Err(Fault::Gone) => return Err(Fault::Gone),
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
        table(self.disc.as_ref().ok_or(Fault::Gone)?)
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let beside = Beside {
            c2: extras.c2,
            subchannel: extras.subcode,
        };
        let disc = self.disc.as_ref().ok_or(Fault::Gone)?;
        Ok(Block {
            bytes: disc.read(sector, count, beside).map_err(fault)?,
            extras,
            order: self.order,
        })
    }

    fn set_speed(&mut self, times: Option<u16>) {
        // A drive that will not change its speed is left at the one it has.
        let _ = self.disc.as_ref().map(|disc| disc.set_speed(times));
    }

    fn reopen(&mut self) -> Result<(), Fault> {
        // The system cannot clear away a drive that is still held open.
        self.disc = None;
        self.disc = Some(Disc::open(&find(&self.model)?).map_err(fault)?);
        // Reading at once keeps the disc from spinning down again.
        self.toc().map(|_| ())
    }
}
