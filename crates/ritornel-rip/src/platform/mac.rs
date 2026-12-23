//! A drive on macOS, through the disc's raw device and the ioctls of
//! `IOKit/storage/IOCDMediaBSDClient.h`. They need no privilege, and the disc
//! may stay mounted.

use std::fs::{File, OpenOptions};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::process::Command;

use super::Found;
use crate::drive::{Block, Drive, Extras, Fault, Model, Order};
use crate::toc::DiscToc;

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

/// `_IOWR('d', number, T)`, and `_IOW` for the speed.
const fn read_write<T>(number: libc::c_ulong) -> libc::c_ulong {
    0xC000_0000
        | ((size_of::<T>() as libc::c_ulong) << 16)
        | ((b'd' as libc::c_ulong) << 8)
        | number
}
const CD_READ: libc::c_ulong = read_write::<CdRead>(96);
const CD_READ_TOC: libc::c_ulong = read_write::<CdReadToc>(100);
const CD_SET_SPEED: libc::c_ulong = 0x8000_0000 | (2 << 16) | ((b'd' as libc::c_ulong) << 8) | 99;

const AREA_USER: u8 = 0x10;
const AREA_C2: u8 = 0x02;
const AREA_SUBCODE: u8 = 0x01;
const TYPE_AUDIO: u8 = 0x01;
/// Kilobytes a second at playing speed.
const PLAYING_SPEED: f32 = 176.4;

#[derive(Debug)]
struct MacDrive {
    device: File,
    name: String,
    model: Model,
    extras: Extras,
    order: Order,
}

/// Every drive, with its disc if it holds one.
pub fn drives() -> Vec<Found> {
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
    let mut found: Vec<Found> = Vec::new();
    for line in text.lines() {
        if line.contains("\"Device Characteristics\"")
            && let Some(product) = value(line, "Product Name")
        {
            found.push(Found {
                model: Model {
                    vendor: value(line, "Vendor Name").unwrap_or_default(),
                    product,
                    revision: value(line, "Product Revision Level").unwrap_or_default(),
                },
                disc: None,
            });
        }
        if line.contains("+-o ") {
            in_disc = line.contains("<class IOCDMedia,");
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

/// The table of contents of the disc in a drive, which the system already
/// holds: nothing is read, so a disc at rest stays at rest.
pub fn toc(disc: &str) -> Result<DiscToc, Fault> {
    read_toc(&device(disc)?)
}

/// Lets go of a disc and opens the drive.
pub fn eject(disc: &str) -> Result<(), Fault> {
    let done = Command::new("/usr/sbin/diskutil")
        .args(["eject", disc])
        .output()
        .map_err(|error| Fault::Refused(error.to_string()))?;
    if done.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&done.stderr).trim().to_owned();
    Err(Fault::Refused(why))
}

pub fn open(name: &str) -> Result<Box<dyn Drive>, Fault> {
    let model = drives()
        .into_iter()
        .find(|drive| drive.disc.as_deref() == Some(name))
        .map(|drive| drive.model)
        .ok_or(Fault::Gone)?;
    let mut drive = MacDrive {
        device: device(name)?,
        name: name.to_owned(),
        model,
        extras: Extras::default(),
        order: Order::C2First,
    };
    drive.learn()?;
    Ok(Box::new(drive))
}

fn device(name: &str) -> Result<File, Fault> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("/dev/r{name}"))
        .map_err(|error| fault(&error))
}

fn read_toc(device: &File) -> Result<DiscToc, Fault> {
    let mut buffer = vec![0_u8; 4096];
    let mut ask = CdReadToc {
        // The full table, with every session.
        format: 2,
        as_time: 1,
        reserved_low: [0; 5],
        session: 0,
        reserved_high: [0; 6],
        length: 4096,
        buffer: buffer.as_mut_ptr(),
    };
    // SAFETY: `ask` is laid out as `dk_cd_read_toc_t`, and its buffer
    // holds the length it gives and outlives the call.
    #[allow(unsafe_code)]
    let done = unsafe { libc::ioctl(device.as_raw_fd(), CD_READ_TOC, &raw mut ask) };
    if done < 0 {
        return Err(fault(&std::io::Error::last_os_error()));
    }
    buffer.truncate(usize::from(ask.length));
    DiscToc::from_full(&buffer)
        .ok_or_else(|| Fault::Refused("the disc's table of contents makes no sense".to_owned()))
}

fn fault(error: &std::io::Error) -> Fault {
    match error.raw_os_error() {
        Some(libc::EIO) => Fault::Unreadable,
        Some(libc::ENXIO | libc::ENODEV | libc::ENOENT | libc::EBADF) => Fault::Gone,
        _ => Fault::Refused(error.to_string()),
    }
}

impl MacDrive {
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

impl Drive for MacDrive {
    fn model(&self) -> &Model {
        &self.model
    }

    fn extras(&self) -> Extras {
        self.extras
    }

    fn toc(&mut self) -> Result<DiscToc, Fault> {
        read_toc(&self.device)
    }

    fn read(&mut self, sector: u32, count: u32, extras: Extras) -> Result<Block, Fault> {
        let each = extras.sector_bytes();
        let mut bytes = vec![0_u8; each * count as usize];
        let mut ask = CdRead {
            // Counted in sectors of the size asked for.
            offset: u64::from(sector) * each as u64,
            areas: AREA_USER
                | if extras.c2 { AREA_C2 } else { 0 }
                | if extras.subcode { AREA_SUBCODE } else { 0 },
            kind: TYPE_AUDIO,
            reserved: [0; 10],
            length: bytes.len() as u32,
            buffer: bytes.as_mut_ptr(),
        };
        // SAFETY: `ask` is laid out as `dk_cd_read_t`, and its buffer holds
        // the length it gives and outlives the call.
        #[allow(unsafe_code)]
        let done = unsafe { libc::ioctl(self.device.as_raw_fd(), CD_READ, &raw mut ask) };
        if done < 0 {
            return Err(fault(&std::io::Error::last_os_error()));
        }
        // Past the end of the disc some systems give less and say nothing.
        if ask.length as usize != bytes.len() {
            return Err(Fault::Unreadable);
        }
        Ok(Block {
            bytes,
            extras,
            order: self.order,
        })
    }

    fn set_speed(&mut self, times: Option<u16>) {
        let speed = times.map_or(u16::MAX, |times| (f32::from(times) * PLAYING_SPEED) as u16);
        // SAFETY: the call reads the two bytes of `speed`, which outlives it.
        // A drive that will not change its speed is left at the one it has.
        #[allow(unsafe_code)]
        unsafe {
            libc::ioctl(self.device.as_raw_fd(), CD_SET_SPEED, &raw const speed);
        }
    }

    fn reopen(&mut self) -> Result<(), Fault> {
        // It may come back under another name, but it is the same model.
        let name = drives()
            .into_iter()
            .find(|drive| drive.model == self.model)
            .and_then(|drive| drive.disc)
            .ok_or(Fault::Gone)?;
        self.device = device(&name)?;
        self.name = name;
        // Reading at once keeps the disc from spinning down again.
        self.toc().map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ioctl_numbers_are_the_headers() {
        assert_eq!(CD_READ, 0xC020_6460);
        assert_eq!(CD_READ_TOC, 0xC018_6464);
        assert_eq!(CD_SET_SPEED, 0x8002_6463);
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
        assert_eq!(found[0].model.to_string(), "Acme DVDRW X1");
        assert_eq!(found[1].disc, None);
    }
}
