//! The machine's CD drives, behind one set of safe functions: [`drives`],
//! [`Disc`] and [`eject`]. It hands over bytes as a drive gave them and says
//! nothing of what they mean, which is `ritornel-rip`'s to know.
//!
//! macOS has CD ioctls of its own (`mac`). Linux and Windows pass commands on
//! to the drive, and share the commands and the reading of its complaints
//! (`mmc`), each with a small file for how a command is sent (`linux`,
//! `windows`). Every `unsafe` block is in one of those three files.

// Tests may unwrap and index, as in the rest of the workspace.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

use std::fmt;
use std::io;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(any(test, target_os = "linux", windows))]
mod mmc;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as system;
#[cfg(target_os = "macos")]
use mac as system;
#[cfg(windows)]
use windows as system;

/// The most one read may ask for. Many USB adapters carry no more at once.
pub const MOST_BYTES: u32 = 64 * 1024;

const AUDIO_BYTES: u32 = 2352;
const C2_BYTES: u32 = 294;
const SUBCHANNEL_BYTES: u32 = 96;
/// Largest even allocation the two-byte TOC length can express.
const CD_TEXT_BYTES: u16 = 0xFFFE;

/// A drive, and what [`Disc::open`] and [`eject`] take for the disc in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub vendor: String,
    pub product: String,
    pub revision: String,
    /// The drive's serial number when reported.
    pub serial: Option<String>,
    /// A system identifier independent of the disc. A port or drive letter
    /// can be reassigned when the drive is disconnected.
    pub stable_id: Option<String>,
    /// `None` if the drive holds no disc. One that this account may not use is
    /// given as though it held one, and then refuses to have it opened.
    pub disc: Option<String>,
}

/// Every CD drive of the machine. A drive whose disc is among `busy` is not
/// asked for it again, which would come between whoever is reading it.
pub fn drives(busy: &[String]) -> Vec<Found> {
    system::drives(busy)
}

/// Lets go of a disc and opens the drive.
pub fn eject(disc: &str) -> Result<(), Failed> {
    system::eject(disc)
}

/// What to read beside the audio of each sector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Beside {
    /// The drive's error pointers: a bit for each byte of audio.
    pub c2: bool,
    /// All eight subchannels, raw.
    pub subchannel: bool,
}

impl Beside {
    /// The bytes one sector takes with these beside it.
    pub fn sector_bytes(self) -> u32 {
        AUDIO_BYTES
            + if self.c2 { C2_BYTES } else { 0 }
            + if self.subchannel { SUBCHANNEL_BYTES } else { 0 }
    }
}

/// What the drive advertises and the system lets us ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DriveCaps {
    pub c2_pointers: bool,
    pub accurate_stream: bool,
    pub audio_play: bool,
    /// Maximum read speed in kilobytes per second, when reported.
    pub max_read_speed_kbps: Option<u16>,
    pub buffer_kib: Option<u16>,
    /// A negative sector can be requested. Reading it still takes a probe.
    pub lead_in_overread: bool,
}

/// Why nothing was read.
#[derive(Debug)]
pub enum Failed {
    /// The drive tried and could not read there.
    Unreadable,
    /// The drive, or the disc in it, is not there any more, not there yet, or
    /// may have been changed for another.
    Gone,
    /// This account may not use the drive.
    Denied,
    /// The command cannot be issued on this drive or system.
    Unsupported,
    Other(io::Error),
}

impl fmt::Display for Failed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unreadable => write!(f, "the drive could not read the disc there"),
            Self::Gone => write!(f, "the drive or its disc went away"),
            Self::Denied => write!(f, "this account is not allowed to use the drive"),
            Self::Unsupported => {
                f.write_str("the drive or operating system does not support this operation")
            }
            Self::Other(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Failed {}

fn invalid(why: &'static str) -> Failed {
    Failed::Other(io::Error::new(io::ErrorKind::InvalidInput, why))
}

/// A format 5 TOC includes its four-byte header. Its length excludes the
/// length field itself. Never pass padding or a partial response to the decoder.
fn cd_text(mut bytes: Vec<u8>) -> Result<Option<Vec<u8>>, Failed> {
    let &[hi, lo, _, _, ..] = bytes.as_slice() else {
        return Ok(None);
    };
    let length = usize::from(u16::from_be_bytes([hi, lo])) + 2;
    if length > bytes.len() {
        return Err(Failed::Unreadable);
    }
    bytes.truncate(length);
    Ok((length > 4).then_some(bytes))
}

fn mcn(bytes: &[u8]) -> Option<String> {
    let code = str::from_utf8(bytes.get(..13)?).ok()?;
    code.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| code.to_owned())
}

fn isrc(bytes: &[u8]) -> Option<String> {
    let code = str::from_utf8(bytes.get(..12)?).ok()?;
    code.bytes()
        .all(|b| b.is_ascii_alphanumeric())
        .then(|| code.to_owned())
}

/// The disc in a drive, open for reading.
#[derive(Debug)]
pub struct Disc(system::Device);

impl Disc {
    /// Opens a disc by the name [`drives`] gave it. Anything that is not the
    /// name of a CD drive or its disc is refused.
    pub fn open(name: &str) -> Result<Self, Failed> {
        system::Device::open(name).map(Self)
    }

    /// The disc's full table of contents, as the drive gives it.
    pub fn table_of_contents(&self) -> Result<Vec<u8>, Failed> {
        self.0.table_of_contents()
    }

    /// Advertised capabilities, if available through this system.
    pub fn capabilities(&self) -> Result<Option<DriveCaps>, Failed> {
        self.0.capabilities()
    }

    /// The raw CD-Text response, including the four-byte TOC header.
    pub fn cd_text(&self) -> Result<Option<Vec<u8>>, Failed> {
        self.0.cd_text()
    }

    /// The disc's thirteen-digit media catalog number, if recorded.
    pub fn media_catalog_number(&self) -> Result<Option<String>, Failed> {
        self.0.media_catalog_number()
    }

    /// The recording code for the given track number, if recorded.
    pub fn track_isrc(&self, track: u8) -> Result<Option<String>, Failed> {
        self.0.track_isrc(track)
    }

    /// Reads `count` sectors of audio from `sector` on, with what is wanted
    /// beside each: all of them, or none. At most [`MOST_BYTES`] at once.
    pub fn read(&self, sector: u32, count: u32, beside: Beside) -> Result<Vec<u8>, Failed> {
        let sector = i32::try_from(sector).map_err(|_| invalid("sector outside the LBA range"))?;
        self.read_signed(sector, count, beside)
    }

    /// Like [`Self::read`], allowing negative sectors where the system can
    /// request them. macOS returns [`Failed::Unsupported`] for those sectors.
    pub fn read_signed(&self, sector: i32, count: u32, beside: Beside) -> Result<Vec<u8>, Failed> {
        let length = beside
            .sector_bytes()
            .checked_mul(count)
            .filter(|length| (1..=MOST_BYTES).contains(length))
            .ok_or_else(|| invalid("no sectors, or more than one read may ask for"))?;
        sector
            .checked_add_unsigned(count - 1)
            .ok_or_else(|| invalid("sector outside the LBA range"))?;
        let mut bytes = vec![0; length as usize];
        self.0.read(sector, count, beside, &mut bytes)?;
        Ok(bytes)
    }

    /// Asks for a speed as a multiple of playing speed, or for the fastest. A
    /// drive may take no notice.
    pub fn set_speed(&self, times: Option<u16>) -> Result<(), Failed> {
        self.0.set_speed(times)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sector_takes_room_for_what_is_beside_it() {
        let bytes = |c2, subchannel| Beside { c2, subchannel }.sector_bytes();
        assert_eq!(bytes(false, false), 2352);
        assert_eq!(bytes(true, false), 2646);
        assert_eq!(bytes(true, true), 2742);
    }

    #[test]
    fn name_of_anything_but_a_disc_is_refused() {
        for name in [
            "",
            "null",
            "../null",
            "/dev/null",
            "disk",
            "sr",
            "C:\\",
            "disk1s1",
            "sr0/..",
        ] {
            assert!(matches!(Disc::open(name), Err(Failed::Other(_))), "{name}");
        }
    }

    #[test]
    fn listing_drives_works_whether_or_not_there_are_any() {
        for drive in drives(&[]) {
            assert!(!drive.product.is_empty());
        }
    }

    #[test]
    fn unsupported_explains_the_limit() {
        assert_eq!(
            Failed::Unsupported.to_string(),
            "the drive or operating system does not support this operation"
        );
    }

    #[test]
    fn cd_text_header_distinguishes_empty_from_truncated() {
        assert!(cd_text(vec![0, 2, 0, 0]).unwrap().is_none());
        assert!(matches!(
            cd_text(vec![0, 38, 0, 0]),
            Err(Failed::Unreadable)
        ));
    }

    #[test]
    fn identifiers_ignore_trailing_bytes_but_require_the_entire_code() {
        assert_eq!(mcn(b"0012345678901\0").as_deref(), Some("0012345678901"));
        assert_eq!(isrc(b"GB1232412345\0").as_deref(), Some("GB1232412345"));
        assert!(mcn(b"001234567890").is_none());
        assert!(isrc(b"GB123241234").is_none());
        assert!(mcn(b"001234567890\0").is_none());
        assert!(isrc(b"GB12324123-5").is_none());
    }
}
