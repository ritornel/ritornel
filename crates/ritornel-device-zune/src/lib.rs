//! Microsoft Zune players over MTPZ, as a device family. See "Zune" in
//! docs/internals/plugins.md.
//!
//! A Zune is reached over USB using PTP/MTP with an ephemeral MTPZ session
//! handshake backed by the legacy 2006 Zune client certificates. Tracks are
//! named by their persistent 128-bit MTP object ID (`PUOID`), metadata and
//! album cover art live out of band in the player's object properties and
//! `0xBA03` album objects, and listening activity is read back as per-object
//! play counts (`UseCount`) and raw Zune ratings (`0` unrated, `3` broken
//! heart, `8` heart).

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

#[cfg(all(test, feature = "bundled-mtpz-keys"))]
mod fake;
mod mtpz;
mod platform;
mod proto;
mod session;

use std::num::NonZeroU16;

use ritornel_device::{
    Description, DeviceDriver, DeviceSession, MetadataMode, MtpEndpoint, ObjectKeyKind, PlaySource,
    Result,
};

pub use proto::{list_mtp_endpoints, watch_mtp_endpoints};
pub use session::ZuneSession;

/// USB vendor/product IDs recognised as Microsoft Zune players:
/// - `045e:0710`: Zune 30 / 4 / 8 / 16 / 80 / 120
/// - `045e:063e`: Zune HD 16 / 32 / 64
pub const ZUNE_USB_IDS: &[(u16, u16)] = &[(0x045e, 0x0710), (0x045e, 0x063e)];

/// Zune MTP `Rating` (`0xDC8A`) value for a hearted (loved) track.
/// Raw values (`0` unrated, `3` broken heart, `8` heart) are archived verbatim
/// by the hub.
pub const ZUNE_RATING_HEART: u16 = 8;

/// Microsoft Zune as a device family.
#[derive(Debug, Default, Clone, Copy)]
pub struct ZuneDriver;

impl DeviceDriver for ZuneDriver {
    fn description(&self) -> Description {
        Description {
            family: "zune",
            icon: "player.zune",
            key_kind: ObjectKeyKind::Persistent,
            metadata_mode: MetadataMode::OutOfBand,
            plays: vec!["mp3"],
            cover_px: vec![300, 500],
            play_source: PlaySource::Counters {
                heart_rating: NonZeroU16::new(ZUNE_RATING_HEART),
            },
            max_path_bytes: None,
            write_bps: 8_000_000,
        }
    }

    fn mtp_usb_ids(&self) -> &'static [(u16, u16)] {
        ZUNE_USB_IDS
    }

    fn recognises_mtp(&self, endpoint: &MtpEndpoint) -> bool {
        ZUNE_USB_IDS
            .iter()
            .any(|&(vid, pid)| endpoint.vendor_id == vid && endpoint.product_id == pid)
    }

    fn open_mtp(&self, endpoint: &MtpEndpoint) -> Result<Box<dyn DeviceSession>> {
        let transport = proto::MtpRsTransport::open(endpoint, ZUNE_USB_IDS)?;
        let session = ZuneSession::open_with_transport(Box::new(transport), endpoint.clone())?;
        Ok(Box::new(session))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn driver_recognises_both_zune_usb_product_ids_only() {
        let driver = ZuneDriver;
        let endpoint = |vid, pid| MtpEndpoint {
            vendor_id: vid,
            product_id: pid,
            serial: Some("00000000-0000-0000-0000-000000000001".to_owned()),
            location_id: 1,
            vendor: Some("Microsoft".to_owned()),
            product: Some("Zune".to_owned()),
            speed: Some("high".to_owned()),
        };

        assert!(driver.recognises_mtp(&endpoint(0x045e, 0x0710)));
        assert!(driver.recognises_mtp(&endpoint(0x045e, 0x063e)));
        assert!(!driver.recognises_mtp(&endpoint(0x045e, 0x028e)));
        assert!(!driver.recognises_mtp(&endpoint(0x18d1, 0x4ee1)));

        let desc = driver.description();
        assert_eq!(desc.family, "zune");
        assert_eq!(desc.key_kind, ObjectKeyKind::Persistent);
        assert_eq!(desc.metadata_mode, MetadataMode::OutOfBand);
        assert_eq!(
            desc.play_source,
            PlaySource::Counters {
                heart_rating: NonZeroU16::new(ZUNE_RATING_HEART),
            }
        );
        assert!(desc.play_source.is_counters());
        assert_eq!(desc.plays, vec!["mp3"]);
        assert!(desc.reads_plays());
        assert!(!desc.has_play_log());
    }
}
