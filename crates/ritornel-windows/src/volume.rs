//! The drives there are, what each says of itself, and ejecting one.

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::size_of;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;

use windows_sys::Win32::Foundation::{
    ERROR_INVALID_FUNCTION, ERROR_NO_MORE_FILES, ERROR_NOT_SUPPORTED, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BusTypeMmc, BusTypeSd, BusTypeUsb, FILE_SHARE_READ, FILE_SHARE_WRITE, FindFirstVolumeW,
    FindNextVolumeW, FindVolumeClose, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    GetVolumeNameForVolumeMountPointW,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME, IOCTL_STORAGE_EJECT_MEDIA,
    IOCTL_STORAGE_GET_DEVICE_NUMBER, IOCTL_STORAGE_MEDIA_REMOVAL, IOCTL_STORAGE_QUERY_PROPERTY,
    PREVENT_MEDIA_REMOVAL, PropertyStandardQuery, STORAGE_DEVICE_DESCRIPTOR, STORAGE_DEVICE_NUMBER,
    STORAGE_PROPERTY_QUERY, StorageDeviceProperty,
};

/// What `GetDriveTypeW` says of a drive whose media is taken out.
const DRIVE_REMOVABLE: u32 = 2;
/// And of a disk, which may be on USB. Every other kind is no disk of this
/// machine's, and one on a network may be long in answering.
const DRIVE_FIXED: u32 = 3;

/// How often a volume that others use is asked for, and how long is waited in
/// between: some five seconds in all.
const LOCK_TRIES: u32 = 20;
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_millis(250);

/// Read and write.
const GENERIC_READ_WRITE: u32 = 0x8000_0000 | 0x4000_0000;

/// A drive that can be taken away.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Drive {
    /// Its filesystem's serial number, as `XXXX-XXXX`.
    pub serial: Option<String>,
    /// Its filesystem.
    pub filesystem: Option<String>,
    /// The volume's name, which is of its partition.
    pub volume: Option<String>,
    /// The vendor and the product its USB device names, where it is on one.
    pub usb: Option<(Option<String>, Option<String>)>,
}

/// The letters in use, one bit for each from `A`.
pub fn letters() -> u32 {
    // SAFETY: it takes nothing and touches no memory of ours.
    unsafe { GetLogicalDrives() }
}

/// The letters `mask` holds, in order.
pub fn letters_of(mask: u32) -> impl Iterator<Item = char> {
    ('A'..='Z')
        .enumerate()
        .filter(move |(at, _)| mask & (1 << at) != 0)
        .map(|(_, letter)| letter)
}

fn text(units: &[u16]) -> Option<String> {
    let end = units.iter().position(|unit| *unit == 0)?;
    let text = String::from_utf16_lossy(units.get(..end)?);
    (!text.is_empty()).then_some(text)
}

/// What the drive `letter` says of itself, if it can be taken away and holds
/// a volume.
pub fn describe(letter: char) -> Option<Drive> {
    let root = format!("{letter}:\\");
    let wide = crate::wide(Path::new(&root));
    // SAFETY: the path ends in a NUL and is open for the call.
    let kind = unsafe { GetDriveTypeW(wide.as_ptr()) };
    if kind != DRIVE_REMOVABLE && kind != DRIVE_FIXED {
        return None;
    }
    let bus = bus(letter).ok();
    let on_usb = bus.as_ref().is_some_and(|(bus, ..)| *bus == BusTypeUsb);
    let on_card = bus
        .as_ref()
        .is_some_and(|(bus, ..)| *bus == BusTypeSd || *bus == BusTypeMmc);
    if kind != DRIVE_REMOVABLE && !on_usb && !on_card {
        return None;
    }
    let (mut serial, mut filesystem) = (0_u32, [0_u16; 64]);
    // SAFETY: the path ends in a NUL, `serial` is written by the call, and
    // the buffer is as long as the length says. What is not asked for is
    // null, as it may be.
    let ok = unsafe {
        GetVolumeInformationW(
            wide.as_ptr(),
            std::ptr::null_mut(),
            0,
            &mut serial,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    if ok == 0 {
        // No card is in it, or it is not formatted.
        return None;
    }
    let mut name = [0_u16; 64];
    // SAFETY: the path ends in a NUL and a backslash before it, and the
    // buffer is as long as the length says.
    let named = unsafe {
        GetVolumeNameForVolumeMountPointW(wide.as_ptr(), name.as_mut_ptr(), name.len() as u32)
    };
    Some(Drive {
        serial: Some(format!("{:04X}-{:04X}", serial >> 16, serial & 0xffff)),
        filesystem: text(&filesystem),
        volume: if named == 0 { None } else { text(&name) },
        usb: bus
            .filter(|(bus, ..)| *bus == BusTypeUsb)
            .map(|(_, vendor, product)| (vendor, product)),
    })
}

/// The device of the drive `letter`.
fn device_of(letter: char) -> String {
    format!(r"\\.\{letter}:")
}

/// A volume opened with the rights `access`: with none, what it is may be
/// asked of it.
fn opened(device: &str, access: u32) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(access)
        .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
        .open(device)
}

/// What tells the disk the drive `letter` is on from another: its kind and its
/// number.
pub fn disk(letter: char) -> io::Result<(u32, u32)> {
    disk_of(&device_of(letter))
}

fn disk_of(device: &str) -> io::Result<(u32, u32)> {
    let volume = opened(device, 0)?;
    let mut number = STORAGE_DEVICE_NUMBER {
        DeviceType: 0,
        DeviceNumber: 0,
        PartitionNumber: 0,
    };
    let mut returned = 0_u32;
    // SAFETY: the handle is open for the call, nothing is read, `number` is
    // written and is as long as its length says, and nothing is overlapped.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle() as HANDLE,
            IOCTL_STORAGE_GET_DEVICE_NUMBER,
            std::ptr::null(),
            0,
            (&raw mut number).cast::<c_void>(),
            size_of::<STORAGE_DEVICE_NUMBER>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok((number.DeviceType, number.DeviceNumber))
}

/// The bus a drive is on, and the vendor and product its device names.
fn bus(letter: char) -> io::Result<(i32, Option<String>, Option<String>)> {
    let volume = opened(&device_of(letter), 0)?;
    let query = STORAGE_PROPERTY_QUERY {
        PropertyId: StorageDeviceProperty,
        QueryType: PropertyStandardQuery,
        AdditionalParameters: [0],
    };
    let mut answer = [0_u64; 128];
    let mut returned = 0_u32;
    // SAFETY: the handle is open for the call, `query` is read and `answer`
    // written, each as long as its length says, and nothing is overlapped.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle() as HANDLE,
            IOCTL_STORAGE_QUERY_PROPERTY,
            (&raw const query).cast::<c_void>(),
            size_of::<STORAGE_PROPERTY_QUERY>() as u32,
            answer.as_mut_ptr().cast::<c_void>(),
            size_of::<[u64; 128]>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    let returned = returned as usize;
    if ok == 0 || returned < size_of::<STORAGE_DEVICE_DESCRIPTOR>() {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call wrote at least one descriptor, and the buffer is
    // aligned for it.
    let descriptor = unsafe { &*answer.as_ptr().cast::<STORAGE_DEVICE_DESCRIPTOR>() };
    let bytes: Vec<u8> = answer
        .iter()
        .flat_map(|word| word.to_ne_bytes())
        .take(returned)
        .collect();
    let named = |offset: u32| {
        // None is at the start, where the descriptor is.
        let from = usize::try_from(offset).ok().filter(|from| *from > 0)?;
        let rest = bytes.get(from..)?;
        let end = rest.iter().position(|byte| *byte == 0)?;
        let text = String::from_utf8_lossy(rest.get(..end)?).trim().to_owned();
        (!text.is_empty()).then_some(text)
    };
    Ok((
        descriptor.BusType,
        named(descriptor.VendorIdOffset),
        named(descriptor.ProductIdOffset),
    ))
}

fn control(volume: &File, code: u32, input: Option<&PREVENT_MEDIA_REMOVAL>) -> io::Result<()> {
    let mut returned = 0_u32;
    let (at, len) = match input {
        Some(input) => (
            std::ptr::from_ref(input).cast::<c_void>(),
            size_of::<PREVENT_MEDIA_REMOVAL>() as u32,
        ),
        None => (std::ptr::null(), 0),
    };
    // SAFETY: the handle is open for the call, what is read is as long as
    // its length says, nothing is written but `returned`, and nothing is
    // overlapped.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle() as HANDLE,
            code,
            at,
            len,
            std::ptr::null_mut(),
            0,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Whether what was asked is nothing its driver does.
fn cannot(error: &io::Error) -> bool {
    [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED]
        .iter()
        .any(|code| error.raw_os_error() == Some(code.cast_signed()))
}

/// The devices of every volume there is, one that is mounted in a folder or
/// nowhere among them.
fn volumes() -> io::Result<Vec<String>> {
    struct Finding(HANDLE);
    impl Drop for Finding {
        fn drop(&mut self) {
            // SAFETY: the handle is one that `FindFirstVolumeW` gave, and is
            // closed once.
            unsafe { FindVolumeClose(self.0) };
        }
    }
    let mut name = [0_u16; 64];
    // SAFETY: the buffer is as long as the length says.
    let finding = unsafe { FindFirstVolumeW(name.as_mut_ptr(), name.len() as u32) };
    if finding == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let finding = Finding(finding);
    let mut found = Vec::new();
    loop {
        // Its folder ends in a separator, and its device does not.
        let device = text(&name).ok_or(io::ErrorKind::InvalidData)?;
        found.push(device.trim_end_matches('\\').to_owned());
        // SAFETY: the handle is open, and the buffer is as long as the length
        // says.
        let more = unsafe { FindNextVolumeW(finding.0, name.as_mut_ptr(), name.len() as u32) };
        if more == 0 {
            let error = io::Error::last_os_error();
            let end = error.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed());
            return if end { Ok(found) } else { Err(error) };
        }
    }
}

/// The devices of every volume on a disk. One that is no disk's, such as a
/// virtual one, answers that it has no such number and is on none. Whatever
/// else keeps a volume from being asked is an error: it may be on this one.
fn volumes_on(disk: (u32, u32)) -> io::Result<Vec<String>> {
    let mut on = Vec::new();
    for device in volumes()? {
        match disk_of(&device) {
            Ok(one) if one == disk => on.push(device),
            Ok(_) => {}
            // It is no disk's, or has gone.
            Err(error) if cannot(&error) || error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(on)
}

/// What is asked of a volume to take it away.
trait Held {
    fn flush(&self) -> io::Result<()>;
    fn lock(&self) -> io::Result<()>;
    fn dismount(&self) -> io::Result<()>;
}

impl Held for File {
    fn flush(&self) -> io::Result<()> {
        match self.sync_all() {
            // It holds no filesystem to write out.
            Err(error) if cannot(&error) => Ok(()),
            done => done,
        }
    }

    fn lock(&self) -> io::Result<()> {
        control(self, FSCTL_LOCK_VOLUME, None)
    }

    fn dismount(&self) -> io::Result<()> {
        control(self, FSCTL_DISMOUNT_VOLUME, None)
    }
}

/// Writes out what is waiting for every volume and locks each, waiting for
/// those that use them, and only then dismounts them all: where one is not let
/// go of, none is taken away. A lock ends with its volume's handle.
fn release<V: Held>(volumes: &[V], wait: impl Fn()) -> io::Result<()> {
    let mut tries = 0;
    for volume in volumes {
        volume.flush()?;
        while let Err(error) = volume.lock() {
            tries += 1;
            if tries == LOCK_TRIES {
                return Err(io::Error::new(io::ErrorKind::ResourceBusy, error));
            }
            wait();
        }
    }
    volumes.iter().try_for_each(Held::dismount)
}

/// Ejects the disk the drive `letter` is on: waits for every volume on it to
/// be let go of by others, up to a few seconds, writes out what is waiting,
/// dismounts them all and ejects its media. A disk that others go on using is
/// `ResourceBusy`, and stays as it is.
pub fn eject(letter: char) -> io::Result<()> {
    let volumes = volumes_on(disk(letter)?)?
        .iter()
        .map(|device| opened(device, GENERIC_READ_WRITE))
        .collect::<io::Result<Vec<File>>>()?;
    // Its disk is asked through one of them: a handle beside these would
    // itself be a use that keeps its volume from being locked.
    let Some(one) = volumes.first() else {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    };
    release(&volumes, || std::thread::sleep(LOCK_WAIT))?;
    let allow = PREVENT_MEDIA_REMOVAL {
        PreventMediaRemoval: false,
    };
    match control(one, IOCTL_STORAGE_MEDIA_REMOVAL, Some(&allow)) {
        // A disk that never keeps its media in has nothing to allow.
        Err(error) if cannot(&error) => {}
        done => done?,
    }
    control(one, IOCTL_STORAGE_EJECT_MEDIA, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_driver_does_not_do_is_told_from_what_fails() {
        for code in [ERROR_INVALID_FUNCTION, ERROR_NOT_SUPPORTED] {
            assert!(cannot(&io::Error::from_raw_os_error(code.cast_signed())));
        }
        // Access denied.
        assert!(!cannot(&io::Error::from_raw_os_error(5)));
        assert!(!cannot(&io::Error::other("invented")));
    }

    /// Notes what is asked of it, and is in use until it was asked for so
    /// often.
    struct Noted<'a> {
        name: char,
        uses: std::cell::Cell<u32>,
        asked: &'a std::cell::RefCell<String>,
    }

    impl Held for Noted<'_> {
        fn flush(&self) -> io::Result<()> {
            self.asked
                .borrow_mut()
                .push_str(&format!("f{} ", self.name));
            Ok(())
        }
        fn lock(&self) -> io::Result<()> {
            if self.uses.get() > 0 {
                self.uses.set(self.uses.get() - 1);
                return Err(io::Error::from_raw_os_error(5));
            }
            self.asked
                .borrow_mut()
                .push_str(&format!("l{} ", self.name));
            Ok(())
        }
        fn dismount(&self) -> io::Result<()> {
            self.asked
                .borrow_mut()
                .push_str(&format!("d{} ", self.name));
            Ok(())
        }
    }

    #[test]
    fn every_volume_of_a_disk_is_locked_before_any_is_dismounted() {
        let of = |uses: [u32; 2]| {
            let asked = std::cell::RefCell::default();
            let noted = |name, uses| Noted {
                name,
                uses: std::cell::Cell::new(uses),
                asked: &asked,
            };
            let done = release(&[noted('a', uses[0]), noted('b', uses[1])], || ());
            let done = done.map_err(|error| error.kind());
            (done, asked.borrow().clone())
        };
        let all = "fa la fb lb da db ".to_owned();
        assert_eq!(of([0, 0]), (Ok(()), all.clone()));
        assert_eq!(of([3, 4]), (Ok(()), all));
        // One that is not let go of keeps the other too.
        let busy = Err(io::ErrorKind::ResourceBusy);
        assert_eq!(of([0, LOCK_TRIES]), (busy, "fa la fb ".to_owned()));
        assert_eq!(of([LOCK_TRIES, 0]), (busy, "fa ".to_owned()));
    }

    #[test]
    fn the_system_drive_is_among_the_volumes_of_its_disk() {
        let system = std::env::var("SystemDrive").unwrap();
        let disk = disk(system.chars().next().unwrap()).unwrap();
        let volumes = volumes_on(disk).unwrap();
        assert!(!volumes.is_empty());
        for device in volumes {
            assert!(device.starts_with(r"\\?\Volume{"), "{device}");
        }
    }

    #[test]
    fn the_letters_in_use_are_read_from_their_bits() {
        assert_eq!(letters_of(0b1_0000_0100).collect::<String>(), "CI");
        // The system's own drive is in use, and is not one to take away.
        let system = std::env::var("SystemDrive").unwrap();
        let letter = system.chars().next().unwrap();
        assert!(letters_of(letters()).any(|one| one == letter));
    }
}
