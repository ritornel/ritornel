//! macOS: the volumes that can be taken away, as `diskutil` describes them,
//! what their USB devices say, as `ioreg` does, and ejecting one.

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, PoisonError};

use ritornel_sync::device::{Usb, Volume, VolumeIdentity};

use super::plist::{Value, parse};

/// Where the system mounts them.
const MOUNTS: &str = "/Volumes";

/// Darwin's `<sys/mount.h>` flag for a mount that Finder hides, such as a
/// Time Machine volume. rustix exposes `statfs.f_flags` as a raw integer.
const MNT_DONTBROWSE: u32 = 0x0010_0000;

/// What is on internal disks whose media stays in them, which is described
/// once: none becomes removable. A slot's disk is internal too, and what is in
/// it is another card's the next time.
static INTERNAL: Mutex<Option<HashSet<(String, PathBuf)>>> = Mutex::new(None);

fn plist(program: &str, args: &[&str]) -> Option<Value> {
    let output = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    parse(&String::from_utf8_lossy(&output.stdout))
}

/// Removable volumes available for discovery and sync. Skip Finder-hidden
/// mounts before asking `diskutil info` so hidden backup disks are neither found nor synced to.
pub(crate) fn volumes() -> Vec<Volume> {
    let Some(list) = plist("/usr/sbin/diskutil", &["list", "-plist"]) else {
        return Vec::new();
    };
    let mut usb = None;
    mounted(&list)
        .into_iter()
        .filter_map(|(device, mount)| {
            if internal(&device, &mount) {
                return None;
            }
            let fs = rustix::fs::statfs(&mount).ok()?;
            if !browsable(fs.f_flags) {
                return None;
            }
            let info = plist("/usr/sbin/diskutil", &["info", "-plist", &device])?;
            let Some(mut volume) = described(&info, &mount) else {
                if !stays_internal(&info) {
                    return None;
                }
                let mut internal = INTERNAL.lock().unwrap_or_else(PoisonError::into_inner);
                internal.get_or_insert_default().insert((device, mount));
                return None;
            };
            if info.text("BusProtocol") == Some("USB")
                && let Some(disk) = info.text("ParentWholeDisk")
            {
                let tree = usb.get_or_insert_with(|| {
                    plist(
                        "/usr/sbin/ioreg",
                        &["-r", "-c", "IOUSBHostDevice", "-l", "-a"],
                    )
                });
                volume.usb = tree.as_ref().and_then(|tree| usb_of(tree, disk, None));
            }
            Some(volume)
        })
        .collect()
}

fn browsable(flags: u32) -> bool {
    flags & MNT_DONTBROWSE == 0
}

/// Whether the folder is on a removable volume omitted from discovery.
pub(crate) fn is_hidden_removable(path: &Path) -> bool {
    rustix::fs::statfs(path).is_ok_and(|fs| {
        hidden_removable(&fs, |mount| {
            plist("/usr/sbin/diskutil", &["info", "-plist", mount])
        })
    })
}

fn hidden_removable(fs: &rustix::fs::StatFs, info: impl FnOnce(&str) -> Option<Value>) -> bool {
    if browsable(fs.f_flags) {
        return false;
    }
    // diskutil accepts the mount point, even when the chosen folder is below it.
    let bytes = fs.f_mntonname.map(i8::cast_unsigned);
    let Some(mount) = std::ffi::CStr::from_bytes_until_nul(&bytes)
        .ok()
        .and_then(|s| s.to_str().ok())
    else {
        return false;
    };
    info(mount).is_some_and(|info| described(&info, Path::new(mount)).is_some())
}

fn internal(device: &str, mount: &Path) -> bool {
    INTERNAL
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .is_some_and(|known| known.contains(&(device.to_owned(), mount.to_owned())))
}

/// A disk and each part of it.
fn parts(disk: &Value) -> impl Iterator<Item = &Value> {
    let parts = disk.array("Partitions").chain(disk.array("APFSVolumes"));
    std::iter::once(disk).chain(parts)
}

/// Each volume that is mounted, by its device.
fn mounted(list: &Value) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    for disk in list.array("AllDisksAndPartitions") {
        for part in parts(disk) {
            if let (Some(device), Some(mount)) =
                (part.text("DeviceIdentifier"), part.text("MountPoint"))
            {
                found.push((device.to_owned(), PathBuf::from(mount)));
            }
        }
    }
    found
}

/// Whether what is described is on this disk for good.
fn stays_internal(info: &Value) -> bool {
    info.flag("Internal") == Some(true) && info.flag("RemovableMedia") != Some(true)
}

/// The disk that the volume at `mount` is on. An APFS container is a disk of
/// its own in the list, kept on a partition of a disk.
fn disk_at(list: &Value, mount: &Path) -> Option<String> {
    let entry = list.array("AllDisksAndPartitions").find(|entry| {
        parts(entry).any(|part| part.text("MountPoint").map(Path::new) == Some(mount))
    })?;
    let store = entry.array("APFSPhysicalStores").next().unwrap_or(entry);
    // `disk4s2` is a partition of `disk4`.
    let number = store.text("DeviceIdentifier")?.strip_prefix("disk")?;
    Some(format!("disk{}", number.split('s').next()?))
}

/// What tells the disk a volume is on from every other.
pub(crate) fn disk_of(volume: &Volume) -> io::Result<String> {
    plist("/usr/sbin/diskutil", &["list", "-plist"])
        .and_then(|list| disk_at(&list, &volume.root))
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))
}

/// A volume as `diskutil info` describes it, if it can be taken away.
fn described(info: &Value, mount: &Path) -> Option<Volume> {
    let image = info.text("BusProtocol") == Some("Disk Image");
    let removable =
        info.flag("Internal") == Some(false) || info.flag("RemovableMedia") == Some(true);
    if image || !removable || info.flag("SystemImage") == Some(true) {
        return None;
    }
    Some(Volume {
        root: mount.to_owned(),
        identity: VolumeIdentity {
            serial: info.text("VolumeUUID").map(str::to_owned),
            bytes: info.number("TotalSize").or_else(|| info.number("Size")),
            partition: info.text("DiskUUID").map(str::to_owned),
        },
        filesystem: info.text("FilesystemType").map(str::to_owned),
        removable: true,
        usb: None,
    })
}

/// What the USB device says of itself that the disk named `disk` is on.
fn usb_of(tree: &Value, disk: &str, device: Option<&Value>) -> Option<Usb> {
    match tree {
        Value::Array(all) => all.iter().find_map(|one| usb_of(one, disk, device)),
        Value::Dict(_) => {
            let device = if tree.number("idVendor").is_some() {
                Some(tree)
            } else {
                device
            };
            if tree.text("BSD Name") == Some(disk) {
                return device.map(usb);
            }
            tree.array("IORegistryEntryChildren")
                .find_map(|child| usb_of(child, disk, device))
        }
        _ => None,
    }
}

fn usb(device: &Value) -> Usb {
    let id = |key: &str| {
        device
            .number(key)
            .and_then(|number| u16::try_from(number).ok())
    };
    let name = |keys: [&str; 2]| {
        keys.into_iter()
            .find_map(|key| device.text(key))
            .map(|name| name.trim().to_owned())
    };
    let speed = match (device.number("Device Speed"), device.number("USBSpeed")) {
        (Some(0 | 1), _) | (None, Some(1 | 2)) => Some("full"),
        (Some(2), _) | (None, Some(3)) => Some("high"),
        (Some(_), _) | (None, Some(4..)) => Some("super"),
        _ => None,
    };
    Usb {
        vendor_id: id("idVendor"),
        product_id: id("idProduct"),
        vendor: name(["USB Vendor Name", "kUSBVendorString"]),
        product: name(["USB Product Name", "kUSBProductString"]),
        speed: speed.map(str::to_owned),
    }
}

/// Unmounts every volume of the disk this one is on, writing out what is
/// waiting, and ejects it: a player leaves its USB screen then.
pub(crate) fn eject_volume(volume: &Volume) -> io::Result<()> {
    let mount = volume
        .root
        .to_str()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let info = plist("/usr/sbin/diskutil", &["info", "-plist", mount])
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    // Another volume may be mounted there now.
    if info.text("VolumeUUID") != volume.identity.serial.as_deref()
        || info.text("MountPoint") != Some(mount)
    {
        return Err(io::Error::from(io::ErrorKind::NotFound));
    }
    let disk = info
        .text("ParentWholeDisk")
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    let output = Command::new("/usr/sbin/diskutil")
        .args(["eject", disk])
        .stdin(Stdio::null())
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let said = String::from_utf8_lossy(&output.stderr).into_owned()
        + &String::from_utf8_lossy(&output.stdout);
    let in_use = ["could not be unmounted", "in use", "busy", "dissented"]
        .iter()
        .any(|sign| said.contains(sign));
    Err(if in_use {
        io::Error::new(io::ErrorKind::ResourceBusy, said.trim().to_owned())
    } else {
        io::Error::other(said.trim().to_owned())
    })
}

/// Calls `wake` when something is mounted or unmounted.
pub(crate) fn watch_volumes(wake: Box<dyn Fn() + Send + Sync>) -> Option<Box<dyn Send>> {
    use notify::{RecursiveMode, Watcher};
    let mut watcher = notify::recommended_watcher(move |_| wake()).ok()?;
    watcher
        .watch(Path::new(MOUNTS), RecursiveMode::NonRecursive)
        .ok()?;
    Some(Box::new(watcher))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(body: &str) -> Value {
        parse(&format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
             <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \
             \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
             <plist version=\"1.0\">{body}</plist>"
        ))
        .unwrap()
    }

    #[test]
    fn only_the_nobrowse_mount_flag_hides_a_volume() {
        assert!(browsable(0));
        assert!(browsable(1)); // read-only
        assert!(!browsable(MNT_DONTBROWSE));
        assert!(!browsable(MNT_DONTBROWSE | 1));
    }

    #[test]
    fn only_hidden_removable_volumes_are_refused_as_folders() {
        let mut fs = rustix::fs::statfs("/").unwrap();
        fs.f_flags = 0x1020_1218; // browsable FAT player
        assert!(!hidden_removable(&fs, |_| panic!(
            "queried a browsable mount"
        )));

        fs.f_flags = 0x0490_9218; // nobrowse Time Machine volume
        for (fields, refused) in [
            ("<key>Internal</key><false/>", true),
            (
                "<key>Internal</key><true/><key>RemovableMedia</key><true/>",
                true,
            ),
            ("<key>Internal</key><true/>", false), // internal APFS Data volume
            (
                "<key>Internal</key><false/><key>BusProtocol</key><string>Disk Image</string>",
                false,
            ),
        ] {
            assert_eq!(
                hidden_removable(&fs, |mount| {
                    assert_eq!(mount, "/");
                    Some(read(&format!("<dict>{fields}</dict>")))
                }),
                refused
            );
        }
    }

    #[test]
    fn every_mounted_partition_is_found_by_its_device() {
        let list = read(
            "<dict><key>AllDisksAndPartitions</key><array>
               <dict><key>DeviceIdentifier</key><string>disk4</string>
                 <key>Partitions</key><array>
                   <dict><key>DeviceIdentifier</key><string>disk4s1</string></dict>
                   <dict><key>DeviceIdentifier</key><string>disk4s2</string>
                     <key>MountPoint</key><string>/Volumes/PLAYER</string></dict>
                 </array></dict>
               <dict><key>DeviceIdentifier</key><string>disk5</string>
                 <key>MountPoint</key><string>/Volumes/CARD</string></dict>
             </array></dict>",
        );
        assert_eq!(
            mounted(&list),
            [
                ("disk4s2".to_owned(), PathBuf::from("/Volumes/PLAYER")),
                ("disk5".to_owned(), PathBuf::from("/Volumes/CARD")),
            ]
        );
    }

    #[test]
    fn the_volumes_of_one_disk_are_told_by_it() {
        let list = read(
            "<dict><key>AllDisksAndPartitions</key><array>
               <dict><key>DeviceIdentifier</key><string>disk4</string>
                 <key>Partitions</key><array>
                   <dict><key>DeviceIdentifier</key><string>disk4s1</string>
                     <key>MountPoint</key><string>/Volumes/ONE</string></dict>
                   <dict><key>DeviceIdentifier</key><string>disk4s2</string></dict>
                 </array></dict>
               <dict><key>DeviceIdentifier</key><string>disk5</string>
                 <key>APFSPhysicalStores</key><array>
                   <dict><key>DeviceIdentifier</key><string>disk4s2</string></dict></array>
                 <key>APFSVolumes</key><array>
                   <dict><key>DeviceIdentifier</key><string>disk5s1</string>
                     <key>MountPoint</key><string>/Volumes/TWO</string></dict>
                 </array></dict>
               <dict><key>DeviceIdentifier</key><string>disk41</string>
                 <key>MountPoint</key><string>/Volumes/OTHER</string></dict>
             </array></dict>",
        );
        let disk = |mount: &str| disk_at(&list, Path::new(mount));
        assert_eq!(disk("/Volumes/ONE").as_deref(), Some("disk4"));
        assert_eq!(disk("/Volumes/TWO").as_deref(), Some("disk4"));
        assert_eq!(disk("/Volumes/OTHER").as_deref(), Some("disk41"));
        assert_eq!(disk("/Volumes/GONE"), None);
    }

    #[test]
    fn only_a_volume_that_can_be_taken_away_is_one() {
        let info = |internal: bool, bus: &str| {
            read(&format!(
                "<dict><key>Internal</key><{internal}/>
                 <key>BusProtocol</key><string>{bus}</string>
                 <key>VolumeUUID</key><string>0BAD-F00D</string>
                 <key>TotalSize</key><integer>31914983424</integer>
                 <key>FilesystemType</key><string>msdos</string></dict>"
            ))
        };
        let volume = described(&info(false, "USB"), Path::new("/Volumes/CARD")).unwrap();
        assert_eq!(volume.identity.serial.as_deref(), Some("0BAD-F00D"));
        assert_eq!(volume.identity.bytes, Some(31_914_983_424));
        assert_eq!(volume.filesystem.as_deref(), Some("msdos"));
        assert!(volume.removable);
        assert!(described(&info(true, "PCI-Express"), Path::new("/")).is_none());
        // Only what stays is never described again.
        assert!(stays_internal(&info(true, "PCI-Express")));
        assert!(!stays_internal(&info(false, "Disk Image")));
        let slot = read("<dict><key>Internal</key><true/><key>RemovableMedia</key><true/></dict>");
        assert!(!stays_internal(&slot));
        assert!(!stays_internal(&read("<dict></dict>")));
        assert!(described(&info(false, "Disk Image"), Path::new("/Volumes/I")).is_none());
    }

    #[test]
    fn a_disks_usb_device_is_the_nearest_one_above_it() {
        let tree = read(
            "<array><dict><key>idVendor</key><integer>1</integer>
               <key>IORegistryEntryChildren</key><array>
                 <dict><key>idVendor</key><integer>1452</integer>
                   <key>idProduct</key><integer>4617</integer>
                   <key>USB Vendor Name</key><string>Invented </string>
                   <key>Device Speed</key><integer>2</integer>
                   <key>IORegistryEntryChildren</key><array>
                     <dict><key>BSD Name</key><string>disk4</string></dict>
                   </array></dict>
               </array></dict></array>",
        );
        let usb = usb_of(&tree, "disk4", None).unwrap();
        assert_eq!((usb.vendor_id, usb.product_id), (Some(1452), Some(4617)));
        assert_eq!(usb.vendor.as_deref(), Some("Invented"));
        assert_eq!(usb.speed.as_deref(), Some("high"));
        assert_eq!(usb_of(&tree, "disk9", None), None);
    }
}
