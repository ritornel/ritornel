//! Portable sync: which device families this build drives. See "Devices" in
//! docs/internals/plugins.md.
//!
//! The server reaches every family through this crate and names none, so a
//! build without the `mtp` feature links no USB MTP code.

use std::num::NonZeroU16;
use std::sync::Arc;

pub use ritornel_device as device;
use ritornel_device::mounted::Eject;
use ritornel_device::{Description, DeviceDriver, MetadataMode, ObjectKeyKind, PlaySource};
pub use ritornel_device_rockbox::RockboxDriver;
#[cfg(feature = "mtp")]
pub use ritornel_device_zune::{list_mtp_endpoints, watch_mtp_endpoints};

/// The families of players this build drives, on a host that ejects a volume
/// with `eject`.
pub fn families(eject: Option<Arc<dyn Eject>>) -> Vec<Arc<dyn DeviceDriver>> {
    let mut players: Vec<Arc<dyn DeviceDriver>> = vec![
        Arc::new(RockboxDriver::new(eject.clone())),
        #[cfg(feature = "mtp")]
        Arc::new(ritornel_device_zune::ZuneDriver),
    ];
    players.extend(ritornel_device_ipod::families(eject));
    players
}

/// What a Zune can do, for a build without the `mtp` feature (such as a
/// headless hub), so read-only views and settings validation still reflect
/// Zune's real rules.
pub fn zune_description() -> Description {
    Description {
        family: "zune",
        icon: "player.zune",
        key_kind: ObjectKeyKind::Persistent,
        metadata_mode: MetadataMode::OutOfBand,
        plays: vec!["mp3"],
        cover_px: vec![300, 500],
        play_source: PlaySource::Counters {
            heart_rating: NonZeroU16::new(8),
        },
        max_path_bytes: None,
        write_bps: 8_000_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "mtp")]
    #[test]
    fn zune_description_matches_driver_description() {
        assert_eq!(
            zune_description(),
            ritornel_device_zune::ZuneDriver.description()
        );
    }

    #[test]
    fn families_follow_the_build() {
        let names: Vec<_> = families(None)
            .iter()
            .map(|family| family.description().family)
            .collect();
        let expected: &[&str] = if cfg!(feature = "mtp") {
            &["rockbox", "zune"]
        } else {
            &["rockbox"]
        };
        assert!(names.starts_with(expected));
        let ipods: Vec<_> = names.into_iter().skip(expected.len()).collect();
        assert_eq!(
            ipods,
            [
                "ipod_mini",
                "ipod_mini_2",
                "ipod_4",
                "ipod_photo",
                "ipod_video",
                "ipod_nano",
                "ipod_nano_2"
            ]
        );
    }
}
