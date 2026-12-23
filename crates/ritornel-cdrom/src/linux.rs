//! Drives on Linux: `/dev/sr0` and those after it, sent commands through the
//! kernel's `SG_IO`. Whoever may read the drive may send those that read: the
//! kernel lets them through to a device opened for reading, and the person at
//! the machine is given it by `logind`, or a service by the group that owns it.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::Path;

use crate::mmc::{self, SENSE_BYTES, Sent};
use crate::{Beside, Failed, Found, invalid};

/// `struct sg_io_hdr`, from `scsi/sg.h`.
#[repr(C)]
struct SgIo {
    interface_id: libc::c_int,
    direction: libc::c_int,
    command_length: u8,
    sense_room: u8,
    pieces: u16,
    length: u32,
    data: *mut libc::c_void,
    command: *const u8,
    sense: *mut u8,
    timeout_ms: u32,
    flags: u32,
    pack_id: libc::c_int,
    user: *mut libc::c_void,
    status: u8,
    masked_status: u8,
    message_status: u8,
    sense_length: u8,
    host_status: u16,
    driver_status: u16,
    left_over: libc::c_int,
    duration: u32,
    info: u32,
}

// As the header lays it out.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<SgIo>() == 88);
    assert!(std::mem::offset_of!(SgIo, data) == 16);
    assert!(std::mem::offset_of!(SgIo, sense) == 32);
    assert!(std::mem::offset_of!(SgIo, user) == 56);
    assert!(std::mem::offset_of!(SgIo, status) == 64);
    assert!(std::mem::offset_of!(SgIo, left_over) == 72);
};

const SG_IO: libc::c_int = 0x2285;
const CDROM_EJECT: libc::c_int = 0x5309;
const CDROM_LOCKDOOR: libc::c_int = 0x5329;
const CDROM_SELECT_SPEED: libc::c_int = 0x5322;
const FROM_DRIVE: libc::c_int = -3;
const NO_DATA: libc::c_int = -1;
/// A drive tries a damaged spot for a long while before it gives up.
const TIMEOUT_MS: u32 = 60_000;
const COMPLAINT: u16 = 8;
/// The host's word for a drive that is not connected.
const NOT_CONNECTED: u16 = 1;

fn failed(error: io::Error) -> Failed {
    match error.raw_os_error() {
        Some(libc::EIO) => Failed::Unreadable,
        Some(libc::ENXIO | libc::ENODEV | libc::ENOENT | libc::EBADF | libc::ENOMEDIUM) => {
            Failed::Gone
        }
        Some(libc::EACCES | libc::EPERM) => Failed::Denied,
        _ => Failed::Other(error),
    }
}

pub(crate) fn drives(busy: &[String]) -> Vec<Found> {
    let Ok(blocks) = fs::read_dir("/sys/class/block") else {
        return Vec::new();
    };
    let mut names: Vec<String> = blocks
        .filter_map(|block| block.ok()?.file_name().into_string().ok())
        .filter(|name| is_drive(name))
        .collect();
    names.sort_unstable();
    names
        .into_iter()
        .map(|name| {
            let device = Path::new("/sys/class/block").join(&name).join("device");
            let word = |file: &str| {
                let text = fs::read_to_string(device.join(file)).unwrap_or_default();
                text.trim().to_owned()
            };
            let product = word("model");
            let holds = busy.contains(&name)
                || match Device::open(&name) {
                    Ok(drive) => mmc::holds_disc(&drive),
                    Err(why) => matches!(why, Failed::Denied),
                };
            Found {
                vendor: word("vendor"),
                product: if product.is_empty() {
                    name.clone()
                } else {
                    product
                },
                revision: word("rev"),
                disc: holds.then_some(name),
            }
        })
        .collect()
}

fn is_drive(name: &str) -> bool {
    name.strip_prefix("sr")
        .is_some_and(|number| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
}

pub(crate) fn eject(disc: &str) -> Result<(), Failed> {
    let device = Device::open(disc)?;
    // `udev` locks the door of a drive as a disc goes in. If it cannot be
    // unlocked, as while the disc is mounted, ejecting it says so.
    device.ask(CDROM_LOCKDOOR, 0).ok();
    device.ask(CDROM_EJECT, 0)
}

/// Always a CD drive's: another kind of device could take the same ioctl
/// numbers for something else.
#[derive(Debug)]
pub(crate) struct Device(File);

impl Device {
    pub(crate) fn open(name: &str) -> Result<Self, Failed> {
        if !is_drive(name) {
            return Err(invalid("not the name of a CD drive"));
        }
        let device = OpenOptions::new()
            .read(true)
            // Opens a drive that is empty too, and does not lock its door.
            .custom_flags(libc::O_NONBLOCK)
            .open(Path::new("/dev").join(name))
            .map_err(failed)?;
        let kind = device.metadata().map_err(failed)?.file_type();
        if !kind.is_block_device() {
            return Err(invalid("not a CD drive"));
        }
        Ok(Self(device))
    }

    pub(crate) fn table_of_contents(&self) -> Result<Vec<u8>, Failed> {
        mmc::table_of_contents(self)
    }

    pub(crate) fn read(
        &self,
        sector: u32,
        count: u32,
        beside: Beside,
        into: &mut [u8],
    ) -> Result<(), Failed> {
        mmc::read(self, sector, count, beside, into)
    }

    pub(crate) fn set_speed(&self, times: Option<u16>) -> Result<(), Failed> {
        // The kernel's own call, since it keeps the command from a device
        // opened only for reading. 0 is the fastest.
        self.ask(CDROM_SELECT_SPEED, times.unwrap_or(0).into())
    }

    /// One of the kernel's calls for CD drives that take a number: `request`
    /// is never one that takes a pointer.
    fn ask(&self, request: libc::c_int, number: libc::c_int) -> Result<(), Failed> {
        // SAFETY: the device is a CD drive's, and the call takes a number and
        // no pointer, as above.
        match unsafe { libc::ioctl(self.0.as_raw_fd(), request as _, number) } {
            0 => Ok(()),
            // The status the drive refused with, which is no error to the
            // kernel.
            1.. => Err(Failed::Other(io::Error::other("the drive refused"))),
            _ => Err(failed(io::Error::last_os_error())),
        }
    }
}

impl mmc::Send for Device {
    fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
        let mut sense = [0_u8; SENSE_BYTES];
        let mut ask = SgIo {
            interface_id: b'S'.into(),
            direction: if answer.is_empty() {
                NO_DATA
            } else {
                FROM_DRIVE
            },
            command_length: u8::try_from(command.len())
                .map_err(|_| invalid("too long a command"))?,
            sense_room: SENSE_BYTES as u8,
            pieces: 0,
            length: u32::try_from(answer.len()).map_err(|_| invalid("too long an answer"))?,
            data: answer.as_mut_ptr().cast(),
            command: command.as_ptr(),
            sense: sense.as_mut_ptr(),
            timeout_ms: TIMEOUT_MS,
            flags: 0,
            pack_id: 0,
            user: std::ptr::null_mut(),
            status: 0,
            masked_status: 0,
            message_status: 0,
            sense_length: 0,
            host_status: 0,
            driver_status: 0,
            left_over: 0,
            duration: 0,
            info: 0,
        };
        // SAFETY: the device is a CD drive's. `ask` is laid out as
        // `struct sg_io_hdr`, as checked above, and is writable for the call.
        // Each of its three buffers holds the length beside it and outlives
        // the call, which writes only to the answer and the complaint.
        let done = unsafe { libc::ioctl(self.0.as_raw_fd(), SG_IO as _, &raw mut ask) };
        if done < 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        // The driver's word for a complaint, which is dealt with below.
        let driver = ask.driver_status & 0xF;
        match (ask.status, ask.host_status) {
            (_, NOT_CONNECTED) => Err(Failed::Gone),
            (0, _) if driver != 0 && driver != COMPLAINT => Err(Failed::Unreadable),
            (_, host) if host != 0 => Err(Failed::Unreadable),
            (0, _) => {
                let left = usize::try_from(ask.left_over).ok();
                let given = left.and_then(|left| answer.len().checked_sub(left));
                given.map(Sent::Done).ok_or(Failed::Unreadable)
            }
            _ if ask.sense_length > 0 => Ok(Sent::Complaint(sense)),
            _ => Err(Failed::Unreadable),
        }
    }
}
