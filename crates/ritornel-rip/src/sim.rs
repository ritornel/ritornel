//! A drive that is not there: a disc held in memory, read with the faults
//! asked for.

use std::io;
use std::ops::Range;
use std::path::Path;

use crate::drive::{Block, C2_BYTES, Drive, Extras, Fault, Model, Order};
use crate::toc::{DiscToc, Entry, SECTOR_BYTES, SECTOR_SAMPLES};

/// What is wrong with a stretch of the disc, or how the drive reads it.
#[derive(Debug, Clone)]
pub enum Damage {
    /// A share of the bytes comes back wrong, others each time. The drive
    /// flags each wrong byte if it is an honest one.
    Flaky {
        sectors: Range<u32>,
        share: f32,
        flagged: bool,
    },
    /// Comes back wrong in the same way each time, with nothing flagged.
    Lies(Range<u32>),
    /// Cannot be read at all.
    Dead(Range<u32>),
    /// Makes the drive go away each time it is read, to be back at once.
    Deadly(Range<u32>),
    /// Makes the drive go away for good.
    Gone(Range<u32>),
}

#[derive(Debug)]
pub struct SimDrive {
    model: Model,
    toc: DiscToc,
    /// The disc as mastered.
    audio: Vec<u32>,
    offset: i32,
    extras: Extras,
    pub damage: Vec<Damage>,
    /// The read, counted from 0, at which the drive goes away, and how many
    /// times it is looked for in vain.
    pub leaves_at: Option<(u32, u32)>,
    /// Sectors it can read past the end of the disc, if it comes up to them
    /// one at a time and nothing is asked for beside the audio.
    pub past_end: u32,
    /// The sector after the last read, and how many were read so in a row.
    steps: (u32, u32),
    /// Sectors it keeps, handing them back as it first read them.
    pub cache: usize,
    cached: Vec<(u32, Vec<u8>)>,
    gone: u32,
    pub reads: u32,
    pub sectors: u32,
    random: u32,
}

/// What the drive of an image is off by, so that taking it out is exercised.
pub const IMAGE_OFFSET: i32 = 6;

impl std::str::FromStr for Damage {
    type Err = io::Error;

    /// The kind, then the sectors, as `dead:100-200`.
    fn from_str(text: &str) -> io::Result<Self> {
        let parts = || {
            let (kind, sectors) = text.split_once(':')?;
            let (from, to) = sectors.split_once('-')?;
            let sectors = from.parse().ok()?..to.parse().ok()?;
            Some(match kind {
                "dead" => Self::Dead(sectors),
                "deadly" => Self::Deadly(sectors),
                "gone" => Self::Gone(sectors),
                "lies" => Self::Lies(sectors),
                "flaky" => Self::Flaky {
                    sectors,
                    share: 0.02,
                    flagged: true,
                },
                _ => return None,
            })
        };
        parts().ok_or_else(|| {
            io::Error::other(format!(
                "{text} is not damage: dead, deadly, gone, lies or flaky, as dead:100-200"
            ))
        })
    }
}

/// A table of audio tracks alone: each start, then the lead-out.
pub fn table(sectors: &[u32]) -> Option<DiscToc> {
    let (lead_out, starts) = sectors.split_last()?;
    let entry = |(number, start): (u8, &u32)| Entry {
        number,
        start: *start,
        data: false,
        pre_emphasis: false,
        copy_permitted: false,
    };
    DiscToc::checked((1..).zip(starts).map(entry).collect(), *lead_out)
}

impl SimDrive {
    /// A drive with a disc of raw audio from a file.
    pub fn of_image(image: &Path, toc: &[u32], damage: &[String]) -> io::Result<Self> {
        let toc =
            table(toc).ok_or_else(|| io::Error::other("no disc has that table of contents"))?;
        let audio = std::fs::read(image)?
            .as_chunks::<4>()
            .0
            .iter()
            .map(|sample| u32::from_le_bytes(*sample))
            .collect();
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let mut drive = Self::new(toc, audio, IMAGE_OFFSET, extras);
        drive.damage = damage.iter().map(|d| d.parse()).collect::<Result<_, _>>()?;
        Ok(drive)
    }

    /// A faultless drive that reads this many samples late.
    pub fn new(toc: DiscToc, audio: Vec<u32>, offset: i32, extras: Extras) -> Self {
        Self {
            model: Model {
                vendor: "Ritornel".to_owned(),
                product: "Simulated drive".to_owned(),
                revision: "1".to_owned(),
            },
            toc,
            audio,
            offset,
            extras,
            damage: Vec::new(),
            leaves_at: None,
            past_end: 0,
            steps: (0, 0),
            cache: 0,
            cached: Vec::new(),
            gone: 0,
            reads: 0,
            sectors: 0,
            random: 0x1234_5678,
        }
    }

    fn random(&mut self) -> u32 {
        self.random ^= self.random << 13;
        self.random ^= self.random >> 17;
        self.random ^= self.random << 5;
        self.random
    }

    /// One sector with its error pointers, as the head reads it now.
    fn sector(&mut self, sector: u32) -> Vec<u8> {
        let from = i64::from(sector) * SECTOR_SAMPLES as i64 - i64::from(self.offset);
        let mut bytes: Vec<u8> = (from..from + SECTOR_SAMPLES as i64)
            .flat_map(|at| {
                usize::try_from(at)
                    .ok()
                    .and_then(|at| self.audio.get(at))
                    .copied()
                    .unwrap_or(0)
                    .to_le_bytes()
            })
            .collect();
        bytes.resize(SECTOR_BYTES + C2_BYTES, 0);
        for damage in self.damage.clone() {
            match damage {
                Damage::Flaky {
                    sectors,
                    share,
                    flagged,
                } if sectors.contains(&sector) => {
                    let limit = (share * u32::MAX as f32) as u32;
                    for byte in 0..SECTOR_BYTES {
                        if self.random() < limit {
                            let wrong = (self.random() >> 8) as u8 | 1;
                            if let Some(value) = bytes.get_mut(byte) {
                                *value ^= wrong;
                            }
                            if flagged && let Some(flags) = bytes.get_mut(SECTOR_BYTES + byte / 8) {
                                *flags |= 0x80 >> (byte % 8);
                            }
                        }
                    }
                }
                Damage::Lies(sectors) if sectors.contains(&sector) => {
                    for (at, value) in bytes.iter_mut().take(SECTOR_BYTES).enumerate() {
                        *value ^= (at as u32 * 31 + sector) as u8;
                    }
                }
                _ => {}
            }
        }
        bytes
    }
}

impl Drive for SimDrive {
    fn model(&self) -> &Model {
        &self.model
    }

    fn extras(&self) -> Extras {
        self.extras
    }

    fn toc(&mut self) -> Result<DiscToc, Fault> {
        if self.gone > 0 {
            return Err(Fault::Gone);
        }
        Ok(self.toc.clone())
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        if self.gone > 0 {
            return Err(Fault::Gone);
        }
        self.reads += 1;
        if let Some((read, tries)) = self.leaves_at
            && self.reads > read
        {
            self.leaves_at = None;
            self.gone = tries;
            self.cached.clear();
            return Err(Fault::Gone);
        }
        let asked = sector..sector + count;
        let over = |s: &Range<u32>| s.start < asked.end && asked.start < s.end;
        let gone = self.damage.iter().find_map(|damage| match damage {
            Damage::Deadly(s) if over(s) => Some(1),
            Damage::Gone(s) if over(s) => Some(u32::MAX),
            _ => None,
        });
        if let Some(gone) = gone {
            self.gone = gone;
            return Err(Fault::Gone);
        }
        let dead = |damage: &Damage| matches!(damage, Damage::Dead(s) if over(s));
        let dead = self.damage.iter().any(dead);
        self.steps = match self.steps {
            _ if count != 1 || extras != Extras::default() => (asked.end, 0),
            (next, steps) if next == sector => (asked.end, steps + 1),
            _ => (asked.end, 1),
        };
        let past = asked.end.saturating_sub(self.toc.lead_out);
        if dead || past > self.past_end || (past > 0 && self.steps.1 < 5) {
            return Err(Fault::Unreadable);
        }
        let mut bytes = Vec::new();
        for sector in asked {
            self.sectors += 1;
            let held = self.cached.iter().find(|(had, _)| *had == sector);
            let read = match held {
                Some((_, read)) => read.clone(),
                None => {
                    let read = self.sector(sector);
                    self.cached.push((sector, read.clone()));
                    let over = self.cached.len().saturating_sub(self.cache);
                    self.cached.drain(..over);
                    read
                }
            };
            let (audio, c2) = read.split_at(SECTOR_BYTES);
            bytes.extend(audio);
            if extras.c2 {
                bytes.extend(c2);
            }
            if extras.subcode {
                bytes.extend(self.subcode(sector));
            }
        }
        Ok(Block {
            bytes,
            extras,
            order: Order::C2First,
        })
    }

    fn set_speed(&mut self, _times: Option<u16>) {}

    fn reopen(&mut self) -> Result<(), Fault> {
        self.gone = self.gone.saturating_sub(1);
        if self.gone > 0 {
            Err(Fault::Gone)
        } else {
            Ok(())
        }
    }

    fn wait(&mut self) {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
}

impl SimDrive {
    /// Q for a sector: its track, with a second of gap before each but the
    /// first.
    fn subcode(&self, sector: u32) -> [u8; crate::subcode::SUBCODE_BYTES] {
        let next = self.toc.entries.iter().find(|e| e.start > sector);
        let own = self.toc.entries.iter().rfind(|e| e.start <= sector);
        match (own, next) {
            (_, Some(next)) if next.start - sector <= 75 => {
                crate::subcode::position(next.number, 0, sector)
            }
            (Some(own), _) => crate::subcode::position(own.number, 1, sector),
            _ => [0; crate::subcode::SUBCODE_BYTES],
        }
    }
}
