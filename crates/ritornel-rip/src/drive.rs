//! What the ripper asks of a CD drive, and what a drive hands back.

use std::fmt;

use serde::Serialize;

use crate::subcode::{self, SUBCODE_BYTES};
use crate::toc::{DiscToc, SECTOR_BYTES};

/// Bytes of error pointers for one sector: a bit for each byte of its audio
/// that the drive could not correct, highest bit first.
pub const C2_BYTES: usize = SECTOR_BYTES / 8;

/// A drive, as it names itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Model {
    pub vendor: String,
    pub product: String,
    pub revision: String,
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.vendor.trim(), self.product.trim())
    }
}

/// What to read beside the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize)]
pub struct Extras {
    pub c2: bool,
    pub subcode: bool,
}

impl Extras {
    pub fn sector_bytes(self) -> usize {
        SECTOR_BYTES
            + if self.c2 { C2_BYTES } else { 0 }
            + if self.subcode { SUBCODE_BYTES } else { 0 }
    }
}

/// Which of the extras a drive puts first when asked for both. The standard
/// says the error pointers; some drives, or what is between them and here,
/// put the subchannel first. Taking one for the other makes every sector of
/// a perfect disc look damaged, so it is found out and never assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Order {
    C2First,
    SubcodeFirst,
}

/// One sector as a drive read it.
#[derive(Debug, Clone, Copy)]
pub struct Sector<'a> {
    pub audio: &'a [u8],
    pub c2: Option<&'a [u8]>,
    pub subcode: Option<&'a [u8]>,
}

impl Sector<'_> {
    /// Whether the drive says any byte of it is wrong.
    pub fn flagged(&self) -> bool {
        self.c2.is_some_and(|c2| c2.iter().any(|byte| *byte != 0))
    }
}

/// Some sectors in a row, as a drive read them.
#[derive(Debug, Clone)]
pub struct Block {
    pub bytes: Vec<u8>,
    pub extras: Extras,
    pub order: Order,
}

impl Block {
    pub fn sectors(&self) -> impl Iterator<Item = Sector<'_>> {
        self.bytes
            .chunks_exact(self.extras.sector_bytes())
            .map(|sector| {
                let (audio, rest) = sector.split_at(SECTOR_BYTES);
                let (c2, subcode) = match (self.extras.c2, self.extras.subcode, self.order) {
                    (true, true, Order::C2First) => {
                        let (c2, subcode) = rest.split_at(C2_BYTES);
                        (Some(c2), Some(subcode))
                    }
                    (true, true, Order::SubcodeFirst) => {
                        let (subcode, c2) = rest.split_at(SUBCODE_BYTES);
                        (Some(c2), Some(subcode))
                    }
                    (true, false, _) => (Some(rest), None),
                    (false, true, _) => (None, Some(rest)),
                    (false, false, _) => (None, None),
                };
                Sector { audio, c2, subcode }
            })
    }

    /// The order the extras are in, from which reading of them gives
    /// subchannel frames whose checksums agree. `None` if neither does.
    pub fn find_order(&self) -> Option<Order> {
        let good = |order| {
            let block = Block {
                order,
                ..self.clone()
            };
            block
                .sectors()
                .filter(|sector| sector.subcode.and_then(subcode::decode).is_some())
                .count()
        };
        let (c2, subcode) = (good(Order::C2First), good(Order::SubcodeFirst));
        match c2.cmp(&subcode) {
            std::cmp::Ordering::Greater => Some(Order::C2First),
            std::cmp::Ordering::Less => Some(Order::SubcodeFirst),
            std::cmp::Ordering::Equal => None,
        }
    }
}

/// Why a read gave nothing.
#[derive(Debug)]
pub enum Fault {
    /// The drive tried and could not read there.
    Unreadable,
    /// The drive, or the disc in it, went away.
    Gone,
    /// The drive is there, with another disc in it.
    AnotherDisc,
    /// Another copy of Ritornel is reading the disc.
    InUse,
    /// This account may not use the drive.
    Denied,
    /// The drive will not do what was asked.
    Refused(String),
}

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable => write!(f, "the drive could not read the disc there"),
            Self::Gone => write!(f, "the drive or its disc went away"),
            Self::AnotherDisc => write!(f, "another disc is in the drive"),
            Self::InUse => write!(f, "another copy of Ritornel is using the drive"),
            Self::Denied => write!(f, "this account is not allowed to use the drive"),
            Self::Refused(why) => write!(f, "the drive refused: {why}"),
        }
    }
}

impl std::error::Error for Fault {}

/// A CD drive with a disc in it.
pub trait Drive {
    fn model(&self) -> &Model;

    /// What the drive can read beside the audio.
    fn extras(&self) -> Extras;

    fn toc(&mut self) -> Result<DiscToc, Fault>;

    /// Reads `count` sectors from `sector` on, all of them or none.
    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault>;

    /// Asks for a speed as a multiple of playing speed, or the fastest.
    /// A drive may take no notice.
    fn set_speed(&mut self, times: Option<u16>);

    /// Looks for the drive again, with the same disc in it, after it went
    /// away.
    fn reopen(&mut self) -> Result<(), Fault>;

    /// Lets time pass while waiting for a drive to come back.
    fn wait(&mut self) {
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_of_the_extras_is_found_from_the_subchannel() {
        let extras = Extras {
            c2: true,
            subcode: true,
        };
        let block = |order| {
            let mut bytes = Vec::new();
            for sector in 0..8 {
                bytes.extend([0x55; SECTOR_BYTES]);
                let subcode = subcode::position(1, 1, sector);
                if order == Order::C2First {
                    bytes.extend([0; C2_BYTES]);
                    bytes.extend(subcode);
                } else {
                    bytes.extend(subcode);
                    bytes.extend([0; C2_BYTES]);
                }
            }
            Block {
                bytes,
                extras,
                order: Order::C2First,
            }
        };
        for order in [Order::C2First, Order::SubcodeFirst] {
            let mut block = block(order);
            assert_eq!(block.find_order(), Some(order));
            block.order = order;
            assert!(block.sectors().all(|sector| !sector.flagged()));
        }
        // Read the wrong way round, a clean disc looks damaged throughout.
        assert!(
            block(Order::SubcodeFirst)
                .sectors()
                .all(|sector| sector.flagged())
        );
    }
}
