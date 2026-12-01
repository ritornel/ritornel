//! Players running Rockbox, as a device family. See "Rockbox" in
//! docs/internals/plugins.md.
//!
//! A player is a mounted volume with `.rockbox/rockbox-info.txt` on it,
//! whichever mode it is connected in. What its USB device says is recorded
//! with the probe and recognises nothing. Rockbox's settings and its log are
//! read, and neither they nor its database are ever written.

// Tests may unwrap and index. Everything else is held to the workspace's
// lints, which CI denies.
#![cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )
)]

use std::sync::Arc;

use ritornel_device::mounted::{Eject, Family, Files, MountedSession};
use ritornel_device::{
    Description, DeviceDriver, DeviceSession, LogClock, Logging, PlayLine, Probe, Result, Volume,
};

mod log;

/// What Rockbox says it is.
const INFO: &str = ".rockbox/rockbox-info.txt";
/// The settings that are not at their defaults.
const CONFIG: &str = ".rockbox/config.cfg";
/// Each log's name, and its path under the storage root.
type Logs = &'static [(&'static str, &'static str)];
/// The log of what was played, whichever file holds it.
const LOG: &str = "playback.log";
/// Rockbox's own log.
const ROCKBOX_LOG: Logs = &[(LOG, ".rockbox/playback.log")];
/// The log of PodBox, which moves Rockbox's there as it starts.
const PODBOX_LOG: Logs = &[(LOG, ".rockbox/library/user/playback.log")];
/// The most that is read of either text.
const TEXT_BYTES: usize = 256 * 1024;

/// Rockbox as a device family.
#[derive(Default)]
pub struct RockboxDriver {
    eject: Option<Arc<dyn Eject>>,
}

impl std::fmt::Debug for RockboxDriver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RockboxDriver").finish_non_exhaustive()
    }
}

impl RockboxDriver {
    /// The family, on a host that ejects a volume with `eject`.
    pub fn new(eject: Option<Arc<dyn Eject>>) -> Self {
        Self { eject }
    }
}

impl DeviceDriver for RockboxDriver {
    fn description(&self) -> Description {
        Description {
            family: "rockbox",
            icon: "player.ipod_video",
            // Opus is left out: what decoding it costs a player's processor
            // is not known.
            plays: vec!["flac", "mp3"],
            cover_px: vec![300, 500],
            logs_plays: true,
            max_path_bytes: Some(250),
            write_bps: 5_000_000,
        }
    }

    fn recognises(&self, volume: &Volume) -> bool {
        Files::under(&volume.root)
            .and_then(|files| files.text(INFO, 1))
            .is_ok_and(|text| text.is_some())
    }

    fn open(&self, volume: &Volume) -> Result<Box<dyn DeviceSession>> {
        let session = MountedSession::open(
            volume,
            Rockbox {
                mode: mode(volume).map(str::to_owned),
                logs: logs(volume)?,
            },
            self.eject.clone(),
        )?;
        Ok(Box::new(session))
    }

    fn play_lines(&self, name: &str, bytes: &[u8]) -> Vec<PlayLine> {
        if name == LOG {
            log::lines(bytes)
        } else {
            Vec::new()
        }
    }
}

/// How a player is connected, as far as its USB device says: Rockbox names
/// itself as the vendor in its own mode. It is shown and nothing is decided
/// by it.
fn mode(volume: &Volume) -> Option<&'static str> {
    let vendor = volume.usb.as_ref()?.vendor.as_deref()?.to_lowercase();
    if vendor.contains("rockbox") {
        Some("rockbox_usb")
    } else if vendor.contains("apple") {
        Some("disk_mode")
    } else {
        None
    }
}

/// The one log a player keeps. Both have one name, so that a log PodBox
/// moved goes on from where it was read to rather than being read again as
/// another. Where both are there, the firmware that runs is writing
/// Rockbox's: PodBox would have moved it.
fn logs(volume: &Volume) -> Result<Logs> {
    let files = Files::under(&volume.root)?;
    let there = |logs: &Logs| {
        logs.iter()
            .any(|(_, path)| files.text(path, 1).is_ok_and(|text| text.is_some()))
    };
    Ok([ROCKBOX_LOG, PODBOX_LOG]
        .into_iter()
        .find(there)
        .unwrap_or(ROCKBOX_LOG))
}

struct Rockbox {
    mode: Option<String>,
    logs: Logs,
}

/// The value of `key` in a text of `key: value` lines: the last, as Rockbox
/// reads a settings file.
fn value<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines().rev().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        (name.trim().eq_ignore_ascii_case(key)).then(|| value.trim())
    })
}

impl Family for Rockbox {
    fn probe(&self, files: &Files) -> Result<Probe> {
        let info = files.text(INFO, TEXT_BYTES)?;
        let config = files.text(CONFIG, TEXT_BYTES)?;
        let said = |text: &Option<String>, key: &str| {
            text.as_deref()
                .and_then(|text| value(text, key))
                .map(str::to_owned)
        };
        let is = |value: &Option<String>, word: &str| {
            value
                .as_deref()
                .is_some_and(|value| value.eq_ignore_ascii_case(word))
        };
        let play_log = said(&config, "play log");
        let logging = if is(&play_log, "on") {
            Logging::On
        } else if is(&play_log, "off") {
            Logging::Off
        } else {
            // A setting at its default is not written, and which that is
            // depends on the build.
            Logging::Unknown
        };
        let mut notes = Vec::new();
        // Off unless it says otherwise, so a new file is not in Rockbox's
        // database until a person updates it.
        if !is(&said(&config, "tagcache_autoupdate"), "on") {
            notes.push("database_manual".to_owned());
        }
        let log_clock = info.as_ref().map(|_| {
            if is(&said(&info, "CPU"), "hosted") {
                LogClock::Utc
            } else {
                LogClock::Local
            }
        });
        Ok(Probe {
            model: said(&info, "Target"),
            firmware: Some(match said(&info, "Version") {
                Some(version) => format!("Rockbox {version}"),
                None => "Rockbox".to_owned(),
            }),
            mode: self.mode.clone(),
            logging,
            log_clock,
            // Nothing Rockbox leaves on the volume shows its clock now.
            clock: None,
            notes,
            raw: [("rockbox-info.txt", info), ("config.cfg", config)]
                .into_iter()
                .filter_map(|(name, text)| Some((name.to_owned(), text?)))
                .collect(),
        })
    }

    fn logs(&self) -> &'static [(&'static str, &'static str)] {
        self.logs
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use ritornel_device::{DeviceError, InventoryScope, ObjectPath, Token, Usb, VolumeIdentity};

    use super::*;

    fn player() -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .prefix("ritornel-device-rockbox-")
            .tempdir()
            .unwrap();
        fs::create_dir(dir.path().join(".rockbox")).unwrap();
        write(
            dir.path(),
            INFO,
            "Target: ipodvideo\nVersion: 4.0-invented\n",
        );
        dir
    }

    fn write(root: &Path, path: &str, text: &str) {
        fs::write(root.join(path), text).unwrap();
    }

    fn volume(root: &Path, vendor: Option<&str>) -> Volume {
        Volume {
            root: root.to_owned(),
            identity: VolumeIdentity::default(),
            filesystem: Some("msdos".to_owned()),
            removable: true,
            usb: vendor.map(|vendor| Usb {
                vendor_id: Some(0x05ac),
                product_id: Some(0x1209),
                vendor: Some(vendor.to_owned()),
                ..Usb::default()
            }),
        }
    }

    fn probe(root: &Path, vendor: Option<&str>) -> Probe {
        RockboxDriver::default()
            .open(&volume(root, vendor))
            .unwrap()
            .probe()
            .unwrap()
    }

    #[test]
    fn a_player_is_known_by_its_volume_in_either_mode_and_never_by_its_usb_name() {
        let driver = RockboxDriver::default();
        let dir = player();
        for (vendor, mode) in [
            (Some("Rockbox.org"), Some("rockbox_usb")),
            (Some("Apple"), Some("disk_mode")),
            (Some("Another"), None),
            (None, None),
        ] {
            assert!(driver.recognises(&volume(dir.path(), vendor)));
            let probe = probe(dir.path(), vendor);
            assert_eq!(probe.mode.as_deref(), mode);
            let usb = probe.raw.iter().find(|(name, _)| name == "usb.product_id");
            assert_eq!(usb.is_some(), vendor.is_some());
        }
        fs::remove_file(dir.path().join(INFO)).unwrap();
        assert!(!driver.recognises(&volume(dir.path(), Some("Rockbox.org"))));
        assert!(!driver.recognises(&volume(&dir.path().join("away"), None)));
    }

    #[test]
    fn a_probe_says_what_the_settings_say_and_writes_nothing() {
        let dir = player();
        let probe_with = |config: Option<&str>| {
            let path = dir.path().join(CONFIG);
            match config {
                Some(text) => fs::write(path, text).unwrap(),
                None => drop(fs::remove_file(path)),
            }
            probe(dir.path(), None)
        };
        let probe = probe_with(Some(
            "# settings\nvolume: -20\nplay log: on\ntagcache_autoupdate: on\n",
        ));
        assert_eq!(probe.model.as_deref(), Some("ipodvideo"));
        assert_eq!(probe.firmware.as_deref(), Some("Rockbox 4.0-invented"));
        assert_eq!((probe.logging, probe.notes.len()), (Logging::On, 0));
        assert_eq!(probe.log_clock, Some(LogClock::Local));
        assert_eq!(probe.clock, None);
        assert_eq!(probe.raw.len(), 2);
        write(
            dir.path(),
            INFO,
            "Target: hibyr1\nVersion: 4.0-invented\nCPU: hosted\n",
        );
        assert_eq!(probe_with(None).log_clock, Some(LogClock::Utc));
        write(
            dir.path(),
            INFO,
            "Target: ipodvideo\nVersion: 4.0-invented\nCPU: arm\n",
        );
        assert_eq!(probe_with(None).log_clock, Some(LogClock::Local));
        let probe = probe_with(Some("play log: off\r\n"));
        assert_eq!(probe.logging, Logging::Off);
        assert_eq!(probe.notes, ["database_manual"]);
        // The last of a setting is what Rockbox goes by, in any case.
        let probe = probe_with(Some(
            "play log: off\nPlay Log: On\ntagcache_autoupdate: off\ntagcache_autoupdate: ON\n",
        ));
        assert_eq!((probe.logging, probe.notes.len()), (Logging::On, 0));
        let probe = probe_with(None);
        assert_eq!(probe.logging, Logging::Unknown);
        assert_eq!(probe.notes, ["database_manual"]);
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn its_log_is_read_and_nothing_under_its_own_folder_is_in_an_inventory() {
        let dir = player();
        fs::create_dir(dir.path().join("Music")).unwrap();
        write(dir.path(), "Music/a.mp3", "a");
        let mut session = RockboxDriver::default()
            .open(&volume(dir.path(), None))
            .unwrap();
        assert!(session.play_logs().unwrap().is_empty());
        write(dir.path(), ".rockbox/playback.log", "# Started\n");
        assert_eq!(session.play_logs().unwrap()[0].name, LOG);
        assert_eq!(session.read_play_log(LOG, 2, 7).unwrap(), b"Started");
        assert!(matches!(
            session.read_play_log("config.cfg", 0, 1),
            Err(DeviceError::NotFound)
        ));
        let page = session
            .inventory(
                &InventoryScope {
                    inventory: Token([1; 16]),
                    music_root: ObjectPath::new("Music"),
                },
                None,
                &|| false,
            )
            .unwrap();
        assert_eq!(page.objects.len(), 1);
    }
    #[test]
    fn a_log_podbox_moved_is_the_same_log_and_rockboxs_own_is_read_where_both_are() {
        let dir = player();
        let read = || {
            let mut session = RockboxDriver::default()
                .open(&volume(dir.path(), None))
                .unwrap();
            let logs = session.play_logs().unwrap();
            let names: Vec<String> = logs.into_iter().map(|log| log.name).collect();
            assert!(names.iter().all(|name| name == LOG), "{names:?}");
            names
                .first()
                .map(|name| session.read_play_log(name, 0, 100).unwrap())
        };
        assert_eq!(read(), None);
        let podbox = ".rockbox/library/user/playback.log";
        let line = "1794776400:200000:240000:/<HDD0>/Music/a.mp3\n";
        write(dir.path(), ".rockbox/playback.log", line);
        assert_eq!(read().unwrap(), line.as_bytes());
        // PodBox moves it as it starts, and adds to it there.
        fs::create_dir_all(dir.path().join(".rockbox/library/user")).unwrap();
        fs::rename(
            dir.path().join(".rockbox/playback.log"),
            dir.path().join(podbox),
        )
        .unwrap();
        assert_eq!(read().unwrap(), line.as_bytes());
        // Rockbox put back starts a log of its own.
        write(dir.path(), ".rockbox/playback.log", "# Started\n");
        assert_eq!(read().unwrap(), b"# Started\n");
        assert_eq!(
            RockboxDriver::default()
                .play_lines(LOG, line.as_bytes())
                .len(),
            1
        );
    }
}
