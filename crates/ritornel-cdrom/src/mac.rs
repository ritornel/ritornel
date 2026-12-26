//! Drives on macOS, through a disc's raw device and the ioctls of
//! `IOKit/storage/IOCDMediaBSDClient.h`. They need no privilege, and the disc
//! may stay mounted. A drive with no disc in it has no device.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use crate::{Beside, DriveCaps, Failed, Found, invalid};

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

/// `dk_cd_read_isrc_t`, including the terminator in CDISRC.
#[repr(C)]
struct CdReadIsrc {
    isrc: [u8; 13],
    track: u8,
    reserved: [u8; 2],
}

/// `dk_cd_read_mcn_t`, including the terminator in CDMCN.
#[repr(C)]
#[derive(Default)]
struct CdReadMcn {
    mcn: [u8; 14],
    reserved: [u8; 2],
}

// The kernel reads and writes these as the header lays them out, and an ioctl's
// number holds the size it expects.
const _: () = {
    assert!(size_of::<CdReadIsrc>() == 16);
    assert!(std::mem::offset_of!(CdReadIsrc, track) == 13);
    assert!(size_of::<CdReadMcn>() == 16);
    assert!(size_of::<CdRead>() == 32);
    assert!(std::mem::offset_of!(CdRead, length) == 20);
    assert!(std::mem::offset_of!(CdRead, buffer) == 24);
    assert!(size_of::<CdReadToc>() == 24);
    assert!(std::mem::offset_of!(CdReadToc, session) == 7);
    assert!(std::mem::offset_of!(CdReadToc, length) == 14);
    assert!(std::mem::offset_of!(CdReadToc, buffer) == 16);
};

/// `DKIOCCD*` requests from IOCDMediaBSDClient.h.
const READ: libc::c_ulong = 0xC020_6460;
const READ_ISRC: libc::c_ulong = 0xC010_6461;
const READ_MCN: libc::c_ulong = 0xC010_6462;
const READ_TOC: libc::c_ulong = 0xC018_6464;
const SET_SPEED: libc::c_ulong = 0x8002_6463;

const AREA_USER: u8 = 0x10;
const AREA_C2: u8 = 0x02;
const AREA_SUBCHANNEL: u8 = 0x01;
const TYPE_AUDIO: u8 = 0x01;
/// The full table of contents, with every session.
const TOC_FULL: u8 = 2;
const TOC_TEXT: u8 = 5;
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

fn optional_error<T>(error: io::Error) -> Result<Option<T>, Failed> {
    match error.raw_os_error() {
        // IOCDMediaBSDClient maps kIOReturnNotFound for missing MCN/ISRC and
        // CHECK CONDITION for absent CD-Text to EIO. Removal or disconnect
        // still gives ENXIO (Gone), and permission errors remain Denied.
        Some(libc::EIO | libc::ENOTSUP | libc::EINVAL | libc::ENOTTY) => Ok(None),
        _ => Err(failed(error)),
    }
}

const IOREG: &str = "/usr/sbin/ioreg";

/// Drain as we go: ioreg output can fill a pipe before the child exits.
/// A nonblocking reader also bounds the wait if a descendant keeps it open.
fn run(program: &str, args: &[&str], deadline: Instant) -> io::Result<(ExitStatus, Vec<u8>)> {
    let (mut reader, writer) = UnixStream::pair()?;
    reader.set_nonblocking(true)?;
    let writer = OwnedFd::from(writer);
    // Keep diagnostics out of the registry data, but include diskutil's
    // explanation when an eject fails.
    let stderr = if program == IOREG {
        Stdio::null()
    } else {
        Stdio::from(writer.try_clone()?)
    };
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(writer)
        .stderr(stderr)
        .spawn()?;
    let mut output = Vec::new();
    let mut buffer = [0; 8192];
    let error = loop {
        if Instant::now() >= deadline {
            break io::Error::new(io::ErrorKind::TimedOut, program.to_owned());
        }
        let status = match child.try_wait() {
            Ok(status) => status,
            Err(error) => break error,
        };
        match reader.read(&mut buffer) {
            Ok(0) => {}
            Ok(n) => {
                if let Some(bytes) = buffer.get(..n) {
                    output.extend_from_slice(bytes);
                }
                continue;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => break error,
        }
        if let Some(status) = status {
            return Ok((status, output));
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let _ = child.kill();
    // Even a killed process may be stuck in the kernel. Bound reaping too.
    let until = Instant::now() + Duration::from_millis(100);
    while matches!(child.try_wait(), Ok(None)) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
    Err(error)
}

/// Every drive, with its disc if it holds one: from the system's own list, which
/// asks nothing of the drives.
pub(crate) fn drives(_busy: &[String]) -> Vec<Found> {
    // Each kind of drive with its disc below it, in the order the registry
    // holds them: a drive's names, then its disc's.
    let deadline = Instant::now() + Duration::from_secs(10);
    ["IOCompactDiscServices", "IODVDServices", "IOBDServices"]
        .into_iter()
        .take_while(|_| Instant::now() < deadline)
        .filter_map(|class| run(IOREG, &["-r", "-l", "-w0", "-c", class], deadline).ok())
        .filter(|(status, _)| status.success())
        .flat_map(|(_, output)| parse_registry(&String::from_utf8_lossy(&output)))
        .collect()
}

fn parse_registry(text: &str) -> Vec<Found> {
    let value = |line: &str, key: &str| {
        let (_, rest) = line.split_once(&format!("\"{key}\""))?;
        let rest = rest
            .trim_start()
            .strip_prefix('=')?
            .trim_start()
            .strip_prefix('"')?;
        let value = rest.split_once('"')?.0.trim();
        (!value.is_empty()).then(|| value.to_owned())
    };
    let mut found: Vec<Found> = Vec::new();
    for node in text.split("+-o ").skip(1) {
        let Some((header, properties)) = node.split_once('\n') else {
            continue;
        };
        // An unplugged drive stays listed while anything holds it open.
        if header.contains(", inactive") {
            continue;
        }
        if header.contains("<class IOCDMedia,") {
            if let Some(drive) = found.last_mut()
                && drive.disc.is_none()
            {
                drive.disc = value(properties, "BSD Name");
            }
            continue;
        }
        let Some(names) = properties
            .lines()
            .find(|line| line.contains("\"Device Characteristics\""))
        else {
            continue;
        };
        let Some(product) = value(names, "Product Name") else {
            continue;
        };
        let stable_id = header
            .split_once(", id ")
            .and_then(|(_, id)| id.split([',', '>']).next())
            .filter(|id| id.starts_with("0x"))
            .map(str::to_owned);
        found.push(Found {
            vendor: value(names, "Vendor Name").unwrap_or_default(),
            product,
            revision: value(names, "Product Revision Level").unwrap_or_default(),
            serial: value(properties, "Serial Number")
                .or_else(|| value(properties, "USB Serial Number")),
            stable_id,
            disc: None,
        });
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
    let deadline = Instant::now() + Duration::from_secs(30);
    let (status, output) = run("/usr/sbin/diskutil", &["eject", disc], deadline).map_err(failed)?;
    if status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&output).trim().to_owned();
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
        self.toc(TOC_FULL, TOC_BYTES).map_err(failed)
    }

    pub(crate) fn capabilities(&self) -> Result<Option<DriveCaps>, Failed> {
        // The BSD disk interface does not expose MODE SENSE.
        Ok(None)
    }

    pub(crate) fn cd_text(&self) -> Result<Option<Vec<u8>>, Failed> {
        match self.toc(TOC_TEXT, crate::CD_TEXT_BYTES) {
            Ok(bytes) => crate::cd_text(bytes),
            Err(error) => optional_error(error),
        }
    }

    fn toc(&self, format: u8, length: u16) -> io::Result<Vec<u8>> {
        let mut buffer = vec![0_u8; usize::from(length)];
        let mut ask = CdReadToc {
            format,
            as_time: u8::from(format == TOC_FULL),
            reserved_low: [0; 5],
            session: 0,
            reserved_high: [0; 6],
            length,
            buffer: buffer.as_mut_ptr(),
        };
        // SAFETY: the device is a disk's. `ask` is laid out as
        // `dk_cd_read_toc_t`, as checked above, and is writable for the call.
        // Its buffer holds the `length` bytes it says, and outlives the call.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), READ_TOC, &raw mut ask) };
        if done < 0 {
            return Err(io::Error::last_os_error());
        }
        buffer.truncate(usize::from(ask.length));
        Ok(buffer)
    }

    pub(crate) fn media_catalog_number(&self) -> Result<Option<String>, Failed> {
        let mut ask = CdReadMcn::default();
        // SAFETY: the open disk and writable dk_cd_read_mcn_t live through
        // the call. Its size is checked above and all reserved bytes are zero.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), READ_MCN, &raw mut ask) } < 0 {
            return optional_error(io::Error::last_os_error());
        }
        Ok(crate::mcn(&ask.mcn))
    }

    pub(crate) fn track_isrc(&self, track: u8) -> Result<Option<String>, Failed> {
        let mut ask = CdReadIsrc {
            isrc: [0; 13],
            track,
            reserved: [0; 2],
        };
        // SAFETY: the open disk and writable dk_cd_read_isrc_t live through
        // the call. Its layout is checked above and all reserved bytes are zero.
        if unsafe { libc::ioctl(self.0.as_raw_fd(), READ_ISRC, &raw mut ask) } < 0 {
            return optional_error(io::Error::last_os_error());
        }
        Ok(crate::isrc(&ask.isrc))
    }

    pub(crate) fn read(
        &self,
        sector: i32,
        count: u32,
        beside: Beside,
        into: &mut [u8],
    ) -> Result<(), Failed> {
        let sector = u64::try_from(sector).map_err(|_| Failed::Unsupported)?;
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
            offset: sector * u64::from(beside.sector_bytes()),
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
        let text = concat!(
            r#"
+-o IODVDServices  <class IODVDServices, id 0x1, registered>
  |   "USB Serial Number" = " A123 "
  |   "Device Characteristics" = {"Product Name"="DVDRW X1","Vendor Name"="Acme    ","#,
            r#""Product Revision Level"="1.0"}
  +-o Acme DVDRW X1 Media  <class IOCDMedia, id 0x2, registered>
  |   |   "BSD Name" = "disk4"
  |   +-o Audio Track  <class IOMedia, id 0x3>
  |     |   "BSD Name" = "disk4s1"
+-o IODVDServices  <class IODVDServices, id 0x4, registered>
  |   "Device Characteristics" = {"Product Name"="CDRW Z","Vendor Name"="Acme","#,
            r#""Product Revision Level"="2"}
  |   "Serial Number" = "B123"
"#
        );
        let found = parse_registry(text);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].disc.as_deref(), Some("disk4"));
        assert_eq!(
            (found[0].vendor.as_str(), found[0].product.as_str()),
            ("Acme", "DVDRW X1")
        );
        assert_eq!(found[0].revision, "1.0");
        assert_eq!(found[1].revision, "2");
        assert_eq!(found[1].disc, None);
        assert_eq!(found[0].serial.as_deref(), Some("A123"));
        assert_eq!(found[1].serial.as_deref(), Some("B123"));
        assert_eq!(found[0].stable_id.as_deref(), Some("0x1"));
        assert_eq!(found[1].stable_id.as_deref(), Some("0x4"));
        let changed = parse_registry(&text.replace("disk4", "disk8"));
        assert_eq!(changed[0].stable_id, found[0].stable_id);
        assert_ne!(changed[0].disc, found[0].disc);
    }

    #[test]
    fn drive_that_went_away_is_not_listed() {
        let drive = |state: &str, disc: &str| {
            format!(
                r#"
+-o IODVDServices  <class IODVDServices, id 0x1, {state}, busy 0 (1 ms), retain 7>
  |   "Device Characteristics" = {{"Product Name"="DVDRW X1","Vendor Name"="Acme"}}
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

    #[test]
    fn signed_reads_refuse_negative_offsets_before_ioctl() {
        let disc = crate::Disc(Device(File::open("/dev/null").unwrap()));
        for sector in [-150, -1, i32::MIN] {
            assert!(matches!(
                disc.read_signed(sector, 1, Beside::default()),
                Err(Failed::Unsupported)
            ));
        }
        assert!(matches!(
            disc.read(u32::MAX, 1, Beside::default()),
            Err(Failed::Other(e)) if e.kind() == io::ErrorKind::InvalidInput
        ));
        assert!(matches!(
            disc.read_signed(i32::MAX, 2, Beside::default()),
            Err(Failed::Other(e)) if e.kind() == io::ErrorKind::InvalidInput
        ));
        assert!(disc.capabilities().unwrap().is_none());
    }

    #[test]
    fn absent_metadata_is_distinct_from_a_disconnected_drive() {
        for code in [libc::EIO, libc::ENOTSUP, libc::EINVAL, libc::ENOTTY] {
            assert!(
                optional_error::<()>(io::Error::from_raw_os_error(code))
                    .unwrap()
                    .is_none()
            );
        }
        let denied = io::Error::from_raw_os_error(libc::EACCES);
        assert!(matches!(optional_error::<()>(denied), Err(Failed::Denied)));
        let gone = io::Error::from_raw_os_error(libc::ENXIO);
        assert!(matches!(optional_error::<()>(gone), Err(Failed::Gone)));
    }

    #[test]
    fn output_larger_than_the_socket_is_drained_while_running() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let (status, bytes) =
            run("/usr/bin/head", &["-c", "1048576", "/dev/zero"], deadline).unwrap();
        assert!(status.success());
        assert_eq!(bytes.len(), 1024 * 1024);
    }

    #[test]
    fn expired_command_is_killed() {
        let error = run("/usr/bin/yes", &[], Instant::now()).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
    }
}
