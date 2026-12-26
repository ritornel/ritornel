//! Drives on Windows: `D:` and the like, sent commands through the storage
//! driver's `IOCTL_SCSI_PASS_THROUGH_DIRECT`.

use std::collections::BTreeMap;
use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::io::AsRawHandle;
use std::ptr;
use std::sync::Mutex;

use windows_sys::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_BAD_UNIT, ERROR_CRC, ERROR_DEV_NOT_EXIST,
    ERROR_DEVICE_NOT_CONNECTED, ERROR_FILE_NOT_FOUND, ERROR_GEN_FAILURE, ERROR_INVALID_HANDLE,
    ERROR_IO_DEVICE, ERROR_MEDIA_CHANGED, ERROR_NO_MEDIA_IN_DRIVE, ERROR_NO_SUCH_DEVICE,
    ERROR_NOT_READY, ERROR_PATH_NOT_FOUND, ERROR_SECTOR_NOT_FOUND, ERROR_SEM_TIMEOUT,
    ERROR_WRONG_DISK,
};
use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};
use windows_sys::Win32::Storage::IscsiDisc::{
    IOCTL_SCSI_PASS_THROUGH_DIRECT, SCSI_IOCTL_DATA_IN, SCSI_IOCTL_DATA_UNSPECIFIED,
    SCSI_PASS_THROUGH_DIRECT,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::IOCTL_STORAGE_EJECT_MEDIA;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_CDROM;

use crate::mmc::{self, SENSE_BYTES, Sent};
use crate::{Beside, Failed, Found, invalid};

/// A drive tries a damaged spot for a long while before it gives up.
const TIMEOUT_SECONDS: u32 = 60;
/// What Windows calls the drive that it shows a mounted ISO in.
const MOUNTED_ISO: (&str, &str) = ("Msft", "Virtual DVD-ROM");
/// An answer starts on a page, which suits every adapter's demands.
const PAGE: usize = 4096;

/// A command with room for the drive's complaint after it.
#[repr(C)]
struct Ask {
    command: SCSI_PASS_THROUGH_DIRECT,
    sense: [u8; SENSE_BYTES],
}

fn failed(error: io::Error) -> Failed {
    match error.raw_os_error().map(i32::cast_unsigned) {
        Some(ERROR_CRC | ERROR_SECTOR_NOT_FOUND | ERROR_IO_DEVICE | ERROR_SEM_TIMEOUT) => {
            Failed::Unreadable
        }
        Some(
            ERROR_FILE_NOT_FOUND
            | ERROR_PATH_NOT_FOUND
            | ERROR_INVALID_HANDLE
            | ERROR_BAD_UNIT
            | ERROR_NOT_READY
            | ERROR_GEN_FAILURE
            | ERROR_WRONG_DISK
            | ERROR_NO_SUCH_DEVICE
            // What a drive that vanished gives whoever still holds it open.
            | ERROR_DEV_NOT_EXIST
            | ERROR_MEDIA_CHANGED
            | ERROR_NO_MEDIA_IN_DRIVE
            | ERROR_DEVICE_NOT_CONNECTED,
        ) => Failed::Gone,
        Some(ERROR_ACCESS_DENIED) => Failed::Denied,
        _ => Failed::Other(error),
    }
}

/// Whether a name is a drive letter, `D:`, and that drive one for CDs.
fn is_drive(name: &str) -> bool {
    let &[letter, b':'] = name.as_bytes() else {
        return false;
    };
    if !letter.is_ascii_uppercase() {
        return false;
    }
    let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
    // SAFETY: `root` is a path that ends in a zero, and outlives the call.
    let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
    kind == DRIVE_CDROM
}

pub(crate) fn drives(busy: &[String]) -> Vec<Found> {
    // SAFETY: the call takes nothing and only answers.
    let letters = unsafe { GetLogicalDrives() };
    let names: Vec<_> = (b'A'..=b'Z')
        .enumerate()
        .filter(|(at, _)| letters & (1 << at) != 0)
        .map(|(_, letter)| format!("{}:", char::from(letter)))
        .filter(|name| is_drive(name))
        .collect();

    // The server also matches by model. Keep the last successful idle
    // inquiry for each current letter, without locking during device I/O.
    static KNOWN: Mutex<BTreeMap<String, Found>> = Mutex::new(BTreeMap::new());
    if let Ok(mut map) = KNOWN.lock() {
        map.retain(|name, _| names.contains(name));
    }
    names
        .into_iter()
        .filter_map(|name| {
            if busy.contains(&name) {
                let known = KNOWN.lock().ok().and_then(|map| map.get(&name).cloned());
                return Some(busy_drive(name, known));
            }
            let device = Device::open(&name);
            let holds = match &device {
                Ok(drive) => mmc::holds_disc(drive),
                Err(why) => matches!(why, Failed::Denied),
            };
            let named = device
                .as_ref()
                .ok()
                .and_then(|drive| mmc::names(drive).ok());
            let identified = named.is_some();
            let (vendor, product, revision) = named.unwrap_or_default();
            // A mounted ISO may have taken a physical drive's letter.
            if (vendor.as_str(), product.as_str()) == MOUNTED_ISO {
                if let Ok(mut map) = KNOWN.lock() {
                    map.remove(&name);
                }
                return None;
            }
            let found = Found {
                vendor,
                product: if product.is_empty() {
                    name.clone()
                } else {
                    product
                },
                revision,
                serial: device.as_ref().ok().and_then(mmc::serial),
                stable_id: None,
                disc: holds.then(|| name.clone()),
            };
            if identified && let Ok(mut map) = KNOWN.lock() {
                map.insert(name, found.clone());
            }
            Some(found)
        })
        .collect()
}

fn busy_drive(name: String, cached: Option<Found>) -> Found {
    let mut found = cached.unwrap_or_else(|| Found {
        vendor: String::new(),
        product: name.clone(),
        revision: String::new(),
        serial: None,
        stable_id: None,
        disc: None,
    });
    found.disc = Some(name);
    found
}

pub(crate) fn eject(disc: &str) -> Result<(), Failed> {
    let device = Device::open(disc)?;
    let mut returned = 0;
    // SAFETY: the handle is open for the call, which takes and gives no data,
    // and `returned` is writable for it.
    let done = unsafe {
        DeviceIoControl(
            device.0.as_raw_handle(),
            IOCTL_STORAGE_EJECT_MEDIA,
            ptr::null(),
            0,
            ptr::null_mut(),
            0,
            &raw mut returned,
            ptr::null_mut(),
        )
    };
    if done == 0 {
        return Err(failed(io::Error::last_os_error()));
    }
    Ok(())
}

#[derive(Debug)]
pub(crate) struct Device(File);

impl Device {
    pub(crate) fn open(name: &str) -> Result<Self, Failed> {
        if !is_drive(name) {
            return Err(invalid("not the letter of a CD drive"));
        }
        // Commands are passed on only through a handle that may write too,
        // whatever the command.
        OpenOptions::new()
            .read(true)
            .write(true)
            .open(format!(r"\\.\{name}"))
            .map(Self)
            .map_err(failed)
    }

    pub(crate) fn table_of_contents(&self) -> Result<Vec<u8>, Failed> {
        mmc::table_of_contents(self)
    }

    pub(crate) fn read(
        &self,
        sector: i32,
        count: u32,
        beside: Beside,
        into: &mut [u8],
    ) -> Result<(), Failed> {
        mmc::read_cd(self, sector, count, beside, into)
    }

    pub(crate) fn set_speed(&self, times: Option<u16>) -> Result<(), Failed> {
        mmc::set_speed(self, times)
    }
}

impl mmc::Send for Device {
    fn send(&self, command: &[u8], answer: &mut [u8]) -> Result<Sent, Failed> {
        let mut words = [0; 16];
        words
            .get_mut(..command.len())
            .ok_or_else(|| invalid("too long a command"))?
            .copy_from_slice(command);
        let length = u32::try_from(answer.len()).map_err(|_| invalid("too long an answer"))?;
        let mut room = vec![0_u8; answer.len() + PAGE];
        let start = room.as_ptr().align_offset(PAGE);
        let page = room
            .get_mut(start..)
            .and_then(|room| room.get_mut(..answer.len()))
            .ok_or_else(|| invalid("no room for an answer"))?;
        let mut ask = Ask {
            command: SCSI_PASS_THROUGH_DIRECT {
                Length: size_of::<SCSI_PASS_THROUGH_DIRECT>() as u16,
                CdbLength: command.len() as u8,
                SenseInfoLength: SENSE_BYTES as u8,
                DataIn: if answer.is_empty() {
                    SCSI_IOCTL_DATA_UNSPECIFIED as u8
                } else {
                    SCSI_IOCTL_DATA_IN as u8
                },
                DataTransferLength: length,
                TimeOutValue: TIMEOUT_SECONDS,
                DataBuffer: if answer.is_empty() {
                    ptr::null_mut()
                } else {
                    page.as_mut_ptr().cast()
                },
                SenseInfoOffset: std::mem::offset_of!(Ask, sense) as u32,
                Cdb: words,
                ..Default::default()
            },
            sense: [0; SENSE_BYTES],
        };
        let both: *mut c_void = (&raw mut ask).cast();
        let size = size_of::<Ask>() as u32;
        let mut returned = 0;
        // SAFETY: the handle is open for the call. `ask` is what the call
        // takes and what it writes back, `size` bytes of it, with room for the
        // complaint where it says. Its answer goes into `page`, which holds
        // the length it gives. All of them outlive the call.
        let done = unsafe {
            DeviceIoControl(
                self.0.as_raw_handle(),
                IOCTL_SCSI_PASS_THROUGH_DIRECT,
                both,
                size,
                both,
                size,
                &raw mut returned,
                ptr::null_mut(),
            )
        };
        if done == 0 {
            return Err(failed(io::Error::last_os_error()));
        }
        if (returned as usize) < size_of::<SCSI_PASS_THROUGH_DIRECT>() {
            return Err(Failed::Unreadable);
        }
        if ask.command.ScsiStatus != 0 {
            return Ok(Sent::Complaint(ask.sense));
        }
        answer.copy_from_slice(page);
        Ok(Sent::Done(ask.command.DataTransferLength as usize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_drive_keeps_its_model_even_if_last_seen_empty() {
        let mut cached = busy_drive("D:".into(), None);
        assert_eq!(cached.disc.as_deref(), Some("D:"));
        assert_eq!(cached.stable_id, None);
        cached.disc = None;
        cached.product = "Acme".into();
        let busy = busy_drive("D:".into(), Some(cached));
        assert_eq!(busy.stable_id, None);
        assert_eq!(busy.product, "Acme");
        assert_eq!(busy.disc.as_deref(), Some("D:"));
    }

    #[test]
    fn drive_that_vanished_is_gone() {
        for code in [ERROR_DEV_NOT_EXIST, ERROR_DEVICE_NOT_CONNECTED] {
            let error = io::Error::from_raw_os_error(code.cast_signed());
            assert!(matches!(failed(error), Failed::Gone), "{code}");
        }
    }
}
