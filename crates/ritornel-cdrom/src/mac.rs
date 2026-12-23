//! Drives on macOS, through a disc's raw device and the ioctls of
//! `IOKit/storage/IOCDMediaBSDClient.h`. They need no privilege, and the disc
//! may stay mounted. A drive with no disc in it has no device.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::process::Command;

use crate::{Beside, Failed, Found, invalid};

/// `dk_cd_read_t`.
#[repr(C)]
struct CdRead {
    offset: u64,
    areas: u8,
    kind: u8,
    reserved: [u8; 10],
    length: u32,
    buffer: *mut u8,
}

/// `dk_cd_read_toc_t`.
#[repr(C)]
struct CdReadToc {
    format: u8,
    as_time: u8,
    reserved_low: [u8; 5],
    session: u8,
    reserved_high: [u8; 6],
    length: u16,
    buffer: *mut u8,
}

// The kernel reads and writes these as the header lays them out, and an ioctl's
// number holds the size it expects.
const _: () = {
    assert!(size_of::<CdRead>() == 32);
    assert!(std::mem::offset_of!(CdRead, length) == 20);
    assert!(std::mem::offset_of!(CdRead, buffer) == 24);
    assert!(size_of::<CdReadToc>() == 24);
    assert!(std::mem::offset_of!(CdReadToc, session) == 7);
    assert!(std::mem::offset_of!(CdReadToc, length) == 14);
    assert!(std::mem::offset_of!(CdReadToc, buffer) == 16);
};

/// `DKIOCCDREAD`, `DKIOCCDREADTOC` and `DKIOCCDSETSPEED`.
const READ: libc::c_ulong = 0xC020_6460;
const READ_TOC: libc::c_ulong = 0xC018_6464;
const SET_SPEED: libc::c_ulong = 0x8002_6463;

const AREA_USER: u8 = 0x10;
const AREA_C2: u8 = 0x02;
const AREA_SUBCHANNEL: u8 = 0x01;
const TYPE_AUDIO: u8 = 0x01;
/// The full table of contents, with every session.
const TOC_FULL: u8 = 2;
/// More than the largest table there can be.
const TOC_BYTES: u16 = 4096;

/// Playing speed is 176.4 kilobytes a second.
const TENTHS_OF_KILOBYTES: u32 = 1764;

fn failed(error: io::Error) -> Failed {
    match error.raw_os_error() {
        Some(libc::EIO) => Failed::Unreadable,
        Some(libc::ENXIO | libc::ENODEV | libc::ENOENT | libc::EBADF) => Failed::Gone,
        Some(libc::EACCES | libc::EPERM) => Failed::Denied,
        _ => Failed::Other(error),
    }
}

/// Every drive, with its disc if it holds one: from the system's own list, which
/// asks nothing of the drives.
pub(crate) fn drives(_busy: &[String]) -> Vec<Found> {
    // Each kind of drive with its disc below it, in the order the registry
    // holds them: a drive's names, then its disc's.
    ["IOCompactDiscServices", "IODVDServices", "IOBDServices"]
        .into_iter()
        .filter_map(|class| {
            Command::new("/usr/sbin/ioreg")
                .args(["-r", "-l", "-w0", "-c", class])
                .output()
                .ok()
        })
        .flat_map(|done| parse_registry(&String::from_utf8_lossy(&done.stdout)))
        .collect()
}

fn parse_registry(text: &str) -> Vec<Found> {
    let value = |line: &str, key: &str| {
        let (_, rest) = line.split_once(&format!("\"{key}\"=\""))?;
        rest.split_once('"')
            .map(|(value, _)| value.trim().to_owned())
    };
    let mut in_disc = false;
    // A drive that went away stays listed for as long as anything holds it
    // open, beside the same drive come back.
    let mut left = false;
    let mut found: Vec<Found> = Vec::new();
    for line in text.lines() {
        if line.contains("+-o ") {
            left = line.contains(", inactive");
            in_disc = line.contains("<class IOCDMedia,");
        }
        if left {
            continue;
        }
        if line.contains("\"Device Characteristics\"")
            && let Some(product) = value(line, "Product Name")
        {
            found.push(Found {
                vendor: value(line, "Vendor Name").unwrap_or_default(),
                product,
                revision: value(line, "Product Revision Level").unwrap_or_default(),
                disc: None,
            });
        }
        if in_disc
            && let Some((_, rest)) = line.split_once("\"BSD Name\" = \"")
            && let Some((name, _)) = rest.split_once('"')
            && let Some(drive) = found.last_mut()
            && drive.disc.is_none()
        {
            drive.disc = Some(name.to_owned());
        }
    }
    found
}

/// The system lets go of a disc only through its own tool, which unmounts it.
pub(crate) fn eject(disc: &str) -> Result<(), Failed> {
    if !is_disk(disc) {
        return Err(invalid("not the name of a disk"));
    }
    // The system gives a name out again, and it can be any disk's by now.
    let there = drives(&[])
        .iter()
        .any(|drive| drive.disc.as_deref() == Some(disc));
    if !there {
        return Err(Failed::Gone);
    }
    let done = Command::new("/usr/sbin/diskutil")
        .args(["eject", disc])
        .output()
        .map_err(failed)?;
    if done.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
    Err(Failed::Other(io::Error::other(why)))
}

/// Whether a name is a whole disk's, as the system names one: `disk4`, and
/// not a part of one, nor a path to anything else.
fn is_disk(name: &str) -> bool {
    name.strip_prefix("disk")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

/// Always a disk's raw device: another kind of device could take the same ioctl
/// numbers for something else.
#[derive(Debug)]
pub(crate) struct Device(File);

impl Device {
    pub(crate) fn open(name: &str) -> Result<Self, Failed> {
        if !is_disk(name) {
            return Err(invalid("not the name of a disk"));
        }
        let device = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(format!("/dev/r{name}"))
            .map_err(failed)?;
        let kind = device.metadata().map_err(failed)?.file_type();
        if !kind.is_char_device() {
            return Err(invalid("not a disk's raw device"));
        }
        Ok(Self(device))
    }

    /// The system already holds this, so a disc at rest stays at rest.
    pub(crate) fn table_of_contents(&self) -> Result<Vec<u8>, Failed> {
        let mut buffer = vec![0_u8; usize::from(TOC_BYTES)];
        let mut ask = CdReadToc {
            format: TOC_FULL,
            as_time: 1,
            reserved_low: [0; 5],
            session: 0,
            reserved_high: [0; 6],
            length: TOC_BYTES,
            buffer: buffer.as_mut_ptr(),
        };
        // SAFETY: the device is a disk's. `ask` is laid out as
        // `dk_cd_read_toc_t`, as checked above, and is writable for the call.
        // Its buffer holds the `length` bytes it says, and outlives the call.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), READ_TOC, &raw mut ask) };
        if done < 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        buffer.truncate(usize::from(ask.length));
        Ok(buffer)
    }

    pub(crate) fn read(
        &self,
        sector: u32,
        count: u32,
        beside: Beside,
        into: &mut [u8],
    ) -> Result<(), Failed> {
        let length = u32::try_from(into.len()).map_err(|_| invalid("too long an answer"))?;
        let areas = AREA_USER
            | if beside.c2 { AREA_C2 } else { 0 }
            | if beside.subchannel {
                AREA_SUBCHANNEL
            } else {
                0
            };
        debug_assert_eq!(length, beside.sector_bytes() * count);
        let mut ask = CdRead {
            // Counted in sectors of the size asked for.
            offset: u64::from(sector) * u64::from(beside.sector_bytes()),
            areas,
            kind: TYPE_AUDIO,
            reserved: [0; 10],
            length,
            buffer: into.as_mut_ptr(),
        };
        // SAFETY: the device is a disk's. `ask` is laid out as `dk_cd_read_t`,
        // as checked above, and is writable for the call. Its buffer holds the
        // `length` bytes it says, and outlives the call.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), READ, &raw mut ask) };
        if done < 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        // Past the end of a disc the system may give less, and say nothing.
        if ask.length != length {
            return Err(Failed::Unreadable);
        }
        Ok(())
    }

    pub(crate) fn set_speed(&self, times: Option<u16>) -> Result<(), Failed> {
        let kilobytes = times.map_or(u16::MAX, |times| {
            u16::try_from(u32::from(times) * TENTHS_OF_KILOBYTES / 10).unwrap_or(u16::MAX)
        });
        // SAFETY: the device is a disk's. The call only reads the two bytes of
        // `kilobytes`, which outlives it.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), SET_SPEED, &raw const kilobytes) };
        if done < 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_whole_disk_is_opened() {
        for name in ["disk4", "disk10"] {
            assert!(is_disk(name), "{name}");
        }
        for name in [
            "",
            "disk",
            "disk4s1",
            "null",
            "../null",
            "disk4/../null",
            "disk-1",
        ] {
            assert!(!is_disk(name), "{name}");
        }
        assert!(matches!(Device::open("disk99999"), Err(Failed::Gone)));
    }

    #[test]
    fn registry_gives_each_disc_its_drive() {
        let text = r#"
+-o IODVDServices  <class IODVDServices, id 0x1, registered>
  |   "Device Characteristics" = {"Product Name"="DVDRW X1","Vendor Name"="Acme    ","Product Revision Level"="1.0"}
  +-o Acme DVDRW X1 Media  <class IOCDMedia, id 0x2, registered>
  |   |   "BSD Name" = "disk4"
  |   +-o Audio Track  <class IOMedia, id 0x3>
  |     |   "BSD Name" = "disk4s1"
+-o IODVDServices  <class IODVDServices, id 0x4, registered>
  |   "Device Characteristics" = {"Product Name"="CDRW Z","Vendor Name"="Acme","Product Revision Level"="2"}
"#;
        let found = parse_registry(text);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].disc.as_deref(), Some("disk4"));
        assert_eq!(
            (found[0].vendor.as_str(), found[0].product.as_str()),
            ("Acme", "DVDRW X1")
        );
        assert_eq!(found[1].disc, None);
    }

    #[test]
    fn drive_that_went_away_is_not_listed() {
        let drive = |state: &str, disc: &str| {
            format!(
                r#"
+-o IODVDServices  <class IODVDServices, id 0x1, {state}, busy 0 (1 ms), retain 7>
  |   "Device Characteristics" = {{"Product Name"="DVDRW X1","Vendor Name"="Acme","Product Revision Level"="1.0"}}
  +-o Acme DVDRW X1 Media  <class IOCDMedia, id 0x2, {state}, busy 0 (1 ms), retain 9>
  |   |   "BSD Name" = "{disc}"
"#
            )
        };
        let text = drive("!registered, !matched, inactive", "disk4")
            + &drive("registered, matched, active", "disk5");
        let found = parse_registry(&text);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].disc.as_deref(), Some("disk5"));
    }
}
