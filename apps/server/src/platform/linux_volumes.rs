//! Linux: the volumes that can be taken away, from the kernel's list of
//! mounts and what sysfs says of each disk, and ejecting one through udisks,
//! which a user may ask without being root. It is built on Linux, and for the
//! tests on every Unix.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use ritornel_device::{Usb, Volume, VolumeIdentity};

/// Where the kernel and udev say what there is.
#[derive(Debug, Clone)]
pub(super) struct Places {
    pub(super) mounts: PathBuf,
    pub(super) sys: PathBuf,
    pub(super) dev: PathBuf,
}

impl Default for Places {
    fn default() -> Self {
        Self {
            mounts: PathBuf::from("/proc/self/mountinfo"),
            sys: PathBuf::from("/sys"),
            dev: PathBuf::from("/dev"),
        }
    }
}

/// One mount of a whole filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    /// Its device's number, as `major:minor`.
    number: String,
    at: PathBuf,
    filesystem: String,
    source: String,
}

/// A path as the kernel writes it, with what it escapes put back.
fn unescaped(text: &str) -> String {
    let mut out = Vec::new();
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        let digits: Vec<u8> = bytes.by_ref().take(3).collect();
        let code = std::str::from_utf8(&digits)
            .ok()
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match code {
            Some(code) => out.push(code),
            None => {
                out.push(byte);
                out.extend(digits);
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mounts(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let (before, after) = line.split_once(" - ")?;
            let before: Vec<&str> = before.split(' ').collect();
            let mut after = after.split(' ');
            // A folder of a filesystem, mounted elsewhere, is not a volume.
            (before.get(3) == Some(&"/")).then_some(())?;
            Some(Mount {
                number: (*before.get(2)?).to_owned(),
                at: PathBuf::from(unescaped(before.get(4)?)),
                filesystem: after.next()?.to_owned(),
                source: unescaped(after.next()?),
            })
        })
        .collect()
}

/// The disk a mount is on, and the partition of it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Block {
    partition: PathBuf,
    disk: PathBuf,
}

impl Places {
    fn block(&self, mount: &Mount) -> Option<Block> {
        let partition = fs::canonicalize(self.sys.join("dev/block").join(&mount.number)).ok()?;
        let disk = if partition.join("partition").exists() {
            partition.parent()?.to_owned()
        } else {
            partition.clone()
        };
        Some(Block { partition, disk })
    }

    /// The name a link in `/dev/disk/{by}` gives a block device.
    fn known_as(&self, by: &str, block: &Path) -> Option<String> {
        let device = block.file_name()?;
        fs::read_dir(self.dev.join("disk").join(by))
            .ok()?
            .flatten()
            .find(|link| {
                fs::canonicalize(link.path()).is_ok_and(|target| target.file_name() == Some(device))
            })
            .map(|link| link.file_name().to_string_lossy().into_owned())
    }

    fn usb(&self, disk: &Path) -> Option<Usb> {
        let device = disk
            .ancestors()
            .find(|folder| folder.join("idVendor").exists())?;
        let id = |name: &str| u16::from_str_radix(&text(&device.join(name))?, 16).ok();
        let speed = text(&device.join("speed")).and_then(|speed| speed.parse::<f64>().ok());
        Some(Usb {
            vendor_id: id("idVendor"),
            product_id: id("idProduct"),
            vendor: text(&device.join("manufacturer")),
            product: text(&device.join("product")),
            speed: speed.map(|megabits| {
                match megabits {
                    megabits if megabits < 400.0 => "full",
                    megabits if megabits < 5000.0 => "high",
                    _ => "super",
                }
                .to_owned()
            }),
        })
    }

    /// Whether a disk can be taken away: it is on USB, it says so, or it is a
    /// card in a slot.
    fn removable(&self, disk: &Path) -> bool {
        self.usb(disk).is_some()
            || text(&disk.join("removable")).as_deref() == Some("1")
            || text(&disk.join("device/type")).as_deref() == Some("SD")
    }

    pub(super) fn volumes(&self) -> Vec<Volume> {
        let mounts = mounts(&fs::read_to_string(&self.mounts).unwrap_or_default());
        let blocks: Vec<(Mount, Block)> = mounts
            .into_iter()
            .filter(|mount| mount.source.starts_with("/dev/"))
            .filter_map(|mount| {
                let block = self.block(&mount)?;
                Some((mount, block))
            })
            .collect();
        // The disk the system runs from is not taken away, whatever it is.
        let system: HashSet<&Path> = blocks
            .iter()
            .filter(|(mount, _)| mount.at == Path::new("/"))
            .map(|(_, block)| block.disk.as_path())
            .collect();
        let mut seen = HashSet::new();
        blocks
            .iter()
            .filter(|(_, block)| !system.contains(block.disk.as_path()))
            .filter(|(_, block)| self.removable(&block.disk))
            // One mounted twice is one volume, where it was mounted first.
            .filter(|(_, block)| seen.insert(block.partition.clone()))
            .map(|(mount, block)| Volume {
                root: mount.at.clone(),
                identity: VolumeIdentity {
                    serial: self.known_as("by-uuid", &block.partition),
                    bytes: text(&block.partition.join("size"))
                        .and_then(|sectors| sectors.parse::<u64>().ok())
                        .map(|sectors| sectors.saturating_mul(512)),
                    partition: self.known_as("by-partuuid", &block.partition),
                },
                filesystem: Some(mount.filesystem.clone()),
                removable: true,
                usb: self.usb(&block.disk),
            })
            .collect()
    }

    /// The disk a volume is on, every partition of it that is mounted, and
    /// whether it is on USB.
    fn on_disk(&self, volume: &Volume) -> Option<(String, Vec<String>, bool)> {
        let mounts = mounts(&fs::read_to_string(&self.mounts).ok()?);
        let here = mounts.iter().find(|mount| mount.at == volume.root)?;
        let block = self.block(here)?;
        if self.known_as("by-uuid", &block.partition) != volume.identity.serial {
            return None;
        }
        let device = |block: &Path| Some(format!("/dev/{}", block.file_name()?.to_str()?));
        let mut parts: Vec<String> = mounts
            .iter()
            .filter_map(|mount| self.block(mount))
            .filter(|other| other.disk == block.disk)
            .filter_map(|other| device(&other.partition))
            .collect();
        parts.sort();
        parts.dedup();
        Some((device(&block.disk)?, parts, self.usb(&block.disk).is_some()))
    }
}

impl Places {
    /// Every volume that is on the disk this one is on.
    pub(super) fn ejected_with(&self, volume: &Volume) -> Vec<Volume> {
        let disk = |volume: &Volume| Some(self.on_disk(volume)?.0);
        let Some(own) = disk(volume) else {
            return Vec::new();
        };
        self.volumes()
            .into_iter()
            .filter(|one| disk(one).as_ref() == Some(&own))
            .collect()
    }
}

fn text(path: &Path) -> Option<String> {
    let text = fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Runs `udisksctl` with a verb on a block device. A test passes a fake.
pub(super) type Udisks<'a> = &'a dyn Fn(&str, &str) -> io::Result<()>;

/// Unmounts every volume of the disk this one is on, writing out what is
/// waiting, and powers a USB disk off: a player leaves its USB screen then.
pub(super) fn eject(places: &Places, volume: &Volume, udisks: Udisks<'_>) -> io::Result<()> {
    let (disk, parts, usb) = places
        .on_disk(volume)
        .ok_or_else(|| io::Error::from(io::ErrorKind::NotFound))?;
    for part in parts {
        udisks("unmount", &part)?;
    }
    if usb {
        udisks("power-off", &disk)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MOUNTS: &str = "\
22 1 8:2 / / rw,relatime shared:1 - ext4 /dev/sda2 rw
30 22 8:17 / /run/media/ada/MY\\040PLAYER rw,nosuid shared:9 - vfat /dev/sdb1 rw
31 22 8:17 / /mnt/again rw shared:9 - vfat /dev/sdb1 rw
32 22 8:17 /Music /srv/music rw shared:9 - vfat /dev/sdb1 rw
33 22 8:1 / /boot/efi rw - vfat /dev/sda1 rw
40 22 0:44 / /proc rw - proc proc rw
41 22 179:1 / /media/card rw - exfat /dev/mmcblk1p1 rw
";

    #[test]
    fn mounts_are_read_with_their_names_put_back_and_folders_of_others_left_out() {
        let mounts = mounts(MOUNTS);
        assert_eq!(mounts.len(), 6);
        assert_eq!(mounts[1].at, Path::new("/run/media/ada/MY PLAYER"));
        assert_eq!(mounts[1].number, "8:17");
        assert_eq!(mounts[1].filesystem, "vfat");
    }

    /// A machine whose own disk is internal, with a USB player and a card.
    fn machine() -> (tempfile::TempDir, Places) {
        let dir = tempfile::Builder::new()
            .prefix("ritornel-server-volumes-")
            .tempdir()
            .unwrap();
        let at = dir.path();
        let put = |path: &str, text: &str| {
            let path = at.join(path);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        };
        let usb = "sys/devices/pci0/usb1/1-2";
        put(&format!("{usb}/idVendor"), "05ac\n");
        put(&format!("{usb}/idProduct"), "1209\n");
        put(&format!("{usb}/manufacturer"), "Invented\n");
        put(&format!("{usb}/speed"), "480\n");
        put(&format!("{usb}/host1/block/sdb/sdb1/partition"), "1");
        put(&format!("{usb}/host1/block/sdb/sdb1/size"), "2000\n");
        put("sys/devices/pci0/ata1/block/sda/removable", "0");
        put("sys/devices/pci0/ata1/block/sda/sda1/partition", "1");
        put("sys/devices/pci0/ata1/block/sda/sda2/partition", "2");
        put("sys/devices/mmc1/block/mmcblk1/device/type", "SD\n");
        put("sys/devices/mmc1/block/mmcblk1/mmcblk1p1/partition", "1");
        put("sys/devices/mmc1/block/mmcblk1/mmcblk1p1/size", "100");
        put("dev/sdb1", "");
        put("mountinfo", MOUNTS);
        let link = |to: &str, from: &str| {
            let from = at.join(from);
            fs::create_dir_all(from.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(at.join(to), from).unwrap();
        };
        link(&format!("{usb}/host1/block/sdb/sdb1"), "sys/dev/block/8:17");
        link("sys/devices/pci0/ata1/block/sda/sda1", "sys/dev/block/8:1");
        link("sys/devices/pci0/ata1/block/sda/sda2", "sys/dev/block/8:2");
        link(
            "sys/devices/mmc1/block/mmcblk1/mmcblk1p1",
            "sys/dev/block/179:1",
        );
        link("dev/sdb1", "dev/disk/by-uuid/0BAD-F00D");
        link("dev/sdb1", "dev/disk/by-partuuid/abcd-01");
        let places = Places {
            mounts: at.join("mountinfo"),
            sys: at.join("sys"),
            dev: at.join("dev"),
        };
        (dir, places)
    }

    #[test]
    fn only_what_can_be_taken_away_is_a_volume_and_once() {
        let (_dir, places) = machine();
        let volumes = places.volumes();
        assert_eq!(volumes.len(), 2, "{volumes:?}");
        let player = &volumes[0];
        assert_eq!(player.root, Path::new("/run/media/ada/MY PLAYER"));
        assert_eq!(player.identity.serial.as_deref(), Some("0BAD-F00D"));
        assert_eq!(player.identity.bytes, Some(1_024_000));
        assert_eq!(player.identity.partition.as_deref(), Some("abcd-01"));
        let usb = player.usb.as_ref().unwrap();
        assert_eq!(
            (usb.vendor_id, usb.product_id),
            (Some(0x05ac), Some(0x1209))
        );
        assert_eq!(usb.speed.as_deref(), Some("high"));
        assert_eq!(volumes[1].root, Path::new("/media/card"));
        assert_eq!(volumes[1].usb, None);
    }

    #[test]
    fn the_volumes_of_one_disk_are_ejected_together() {
        let (dir, places) = machine();
        let usb = dir.path().join("sys/devices/pci0/usb1/1-2/host1/block/sdb");
        fs::create_dir_all(usb.join("sdb2")).unwrap();
        fs::write(usb.join("sdb2/partition"), "2").unwrap();
        std::os::unix::fs::symlink(usb.join("sdb2"), dir.path().join("sys/dev/block/8:18"))
            .unwrap();
        let more = "34 22 8:18 / /media/second rw - ext4 /dev/sdb2 rw\n";
        fs::write(dir.path().join("mountinfo"), format!("{MOUNTS}{more}")).unwrap();
        let volumes = places.volumes();
        assert_eq!(volumes.len(), 3);
        for (volume, together) in [(0, vec![0, 2]), (1, vec![1]), (2, vec![0, 2])] {
            let expected: Vec<_> = together.iter().map(|at| volumes[*at].clone()).collect();
            assert_eq!(places.ejected_with(&volumes[volume]), expected);
        }
        let gone = Volume {
            root: PathBuf::from("/media/gone"),
            ..volumes[0].clone()
        };
        assert!(places.ejected_with(&gone).is_empty());
    }

    #[test]
    fn the_disk_the_system_runs_from_is_no_volume_even_on_usb() {
        let (dir, places) = machine();
        fs::write(
            dir.path().join("mountinfo"),
            "22 1 8:17 / / rw - ext4 /dev/sdb1 rw\n\
             41 22 179:1 / /media/card rw - exfat /dev/mmcblk1p1 rw\n",
        )
        .unwrap();
        let volumes = places.volumes();
        assert_eq!(volumes.len(), 1);
        assert_eq!(volumes[0].root, Path::new("/media/card"));
    }

    #[test]
    fn a_volume_is_ejected_with_the_disk_it_is_on_and_only_while_it_is_the_same() {
        let (_dir, places) = machine();
        let player = places.volumes().remove(0);
        assert_eq!(
            places.on_disk(&player),
            Some(("/dev/sdb".to_owned(), vec!["/dev/sdb1".to_owned()], true))
        );
        let asked = std::cell::RefCell::new(Vec::new());
        let udisks = |verb: &str, device: &str| {
            asked.borrow_mut().push(format!("{verb} {device}"));
            Ok(())
        };
        eject(&places, &player, &udisks).unwrap();
        assert_eq!(*asked.borrow(), ["unmount /dev/sdb1", "power-off /dev/sdb"]);
        // A disk that is in use is not powered off.
        let busy = |_: &str, _: &str| Err(io::Error::from(io::ErrorKind::ResourceBusy));
        assert!(eject(&places, &player, &busy).is_err());
        let mut other = player;
        other.identity.serial = Some("another".to_owned());
        assert_eq!(places.on_disk(&other), None);
        assert!(eject(&places, &other, &udisks).is_err());
    }
}
