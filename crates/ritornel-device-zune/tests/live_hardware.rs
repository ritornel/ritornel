//! Live hardware round-trip test against a physically attached Microsoft Zune.
//!
//! Run explicitly with:
//! `cargo test -p ritornel-device-zune --test live_hardware -- --ignored --nocapture`
//!
//! Refuses to run if any root marker is already present on the device, verifies
//! exact 512-byte-multiple uploads (`65_536` B, `16_384` B, and a `512` B JPEG
//! cover), independently reads back persisted `0xBA03` albums, tags, and cover
//! bytes, and verifies that the device returns to its exact baseline MP3 key
//! set, `0xBA03` album count, and marker state.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    clippy::print_stdout
)]

use std::collections::BTreeSet;
use std::io::Cursor;
use std::time::Duration;

use futures::executor::block_on;
use mtp_rs::ptp::{ObjectFormatCode, ObjectHandle, ObjectPropertyCode, PtpDevice};
use ritornel_device::{
    Authority, CarryUsage, Close, DeviceDriver, Digest, Expected, InventoryScope, Marker,
    MtpEndpoint, ObjectKey, ObjectPath, Progress, Put, Replaces, RootMarker, SAMPLE_BYTES,
    Signature, Token, TrackMetadata,
};
use ritornel_device_zune::{ZUNE_USB_IDS, ZuneDriver, list_mtp_endpoints};

struct NoopProgress;
impl Progress for NoopProgress {
    fn cancelled(&self) -> bool {
        false
    }
    fn written(&self, _bytes: u64) {}
}

/// Builds a syntactically valid MP3 of exact length `total_len` (>= 1024) using
/// an ID3v2.3 padding header followed by an MPEG-1 Layer 3 frame.
fn synthetic_mp3(total_len: usize, seed: u8) -> Vec<u8> {
    const FRAME_LEN: usize = 417;
    assert!(total_len >= 10 + FRAME_LEN);
    let id3_body_len = total_len - 10 - FRAME_LEN;
    let mut out = Vec::with_capacity(total_len);
    out.extend_from_slice(b"ID3");
    out.push(3); // v2.3
    out.push(0);
    out.push(0); // flags
    let sz = id3_body_len as u32;
    out.push(((sz >> 21) & 0x7f) as u8);
    out.push(((sz >> 14) & 0x7f) as u8);
    out.push(((sz >> 7) & 0x7f) as u8);
    out.push((sz & 0x7f) as u8);
    out.resize(10 + id3_body_len, 0);
    // Single 128 kbps 44.1 kHz MPEG-1 Layer 3 frame (417 bytes)
    out.extend_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
    out.resize(total_len, seed);
    assert_eq!(out.len(), total_len);
    out
}

/// Minimal valid 1x1 baseline JPEG padded via COM comment to `exact_len` (when
/// `exact_len` is `Some`, e.g. `Some(508)` so `AUINT8` 4-byte length prefix +
/// 508 bytes = exact `512` USB bulk packet boundary!).
fn tiny_jpeg(tag: u8, exact_len: Option<usize>) -> Vec<u8> {
    let tail: Vec<u8> = {
        let mut t = vec![
            0xff, 0xe0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00, 0x01,
            0x00, 0x01, 0x00, 0x00, 0xff, 0xdb, 0x00, 0x43, 0x00,
        ];
        t.extend_from_slice(&[16u8; 64]);
        t.extend_from_slice(&[
            0xff, 0xc0, 0x00, 0x0b, 0x08, 0x00, 0x01, 0x00, 0x01, 0x01, 0x01, 0x11, 0x00, 0xff,
            0xc4, 0x00, 0x1f, 0x00, 0x00, 0x01, 0x05, 0x01, 0x01, 0x01, 0x01, 0x01, 0x01, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07,
            0x08, 0x09, 0x0a, 0x0b, 0xff, 0xda, 0x00, 0x08, 0x01, 0x01, 0x00, 0x00, 0x3f, 0x00,
            0x7f, 0x00, 0xff, 0xd9,
        ]);
        t
    };
    let com_payload_len = match exact_len {
        Some(target) => target - 2 - 4 - tail.len(),
        None => 2,
    };
    let com_len = (com_payload_len + 2) as u16;
    let mut jpg = Vec::with_capacity(2 + 2 + com_len as usize + tail.len());
    jpg.extend_from_slice(&[0xff, 0xd8, 0xff, 0xfe]);
    jpg.extend_from_slice(&com_len.to_be_bytes());
    jpg.push(b'R');
    jpg.push(tag);
    jpg.resize(jpg.len() + com_payload_len - 2, b'.');
    jpg.extend_from_slice(&tail);
    if let Some(target) = exact_len {
        assert_eq!(jpg.len(), target);
    }
    jpg
}

fn expected_of(bytes: &[u8]) -> Expected {
    let digest = Digest(*blake3::hash(bytes).as_bytes());
    let sampled = if (bytes.len() as u64) <= 2 * SAMPLE_BYTES {
        digest
    } else {
        let sample = SAMPLE_BYTES as usize;
        let mut h = blake3::Hasher::new();
        h.update(&bytes[..sample]);
        h.update(&bytes[bytes.len() - sample..]);
        Digest(*h.finalize().as_bytes())
    };
    Expected {
        signature: Signature {
            bytes: bytes.len() as u64,
            sampled,
        },
        digest,
    }
}

/// Independent read-only PTP inspection snapshot (works without MTPZ auth) to
/// verify `0xBA03` album count and persisted album/track properties directly on
/// the Zune hardware.
#[derive(Debug)]
struct RawSnapshot {
    album_handles: Vec<u32>,
    album_names: Vec<(u32, String, Vec<u8>)>,
    artist_count: usize,
}

fn decode_mtp_str(raw: &[u8]) -> String {
    if raw.is_empty() || raw[0] == 0 {
        return String::new();
    }
    let count = usize::from(raw[0]);
    let mut units: Vec<u16> = raw[1..1 + count * 2]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .collect();
    if units.last() == Some(&0) {
        units.pop();
    }
    String::from_utf16_lossy(&units)
}

fn inspect_raw_albums(endpoint: &MtpEndpoint) -> RawSnapshot {
    block_on(async {
        let ptp = PtpDevice::builder()
            .known_devices(ZUNE_USB_IDS)
            .timeout(Duration::from_secs(15))
            .open_by_location(endpoint.location_id)
            .await
            .expect("open raw PTP inspect device");
        let session = ptp.open_session().await.expect("open raw PTP session");
        session.set_split_header_data(true);
        let storage = *session
            .get_storage_ids()
            .await
            .expect("storages")
            .first()
            .expect("primary storage");
        let album_handles: Vec<u32> = session
            .get_object_handles(storage, Some(ObjectFormatCode::from(0xba03u16)), None)
            .await
            .expect("list 0xBA03 albums")
            .into_iter()
            .map(|h| h.0)
            .collect();
        let mut album_names = Vec::with_capacity(album_handles.len());
        for &h in &album_handles {
            let name_raw = session
                .get_object_prop_value(ObjectHandle(h), ObjectPropertyCode::from(0xdc44u16))
                .await
                .expect("album Name");
            let cover_raw = session
                .get_object_prop_value(ObjectHandle(h), ObjectPropertyCode::from(0xdc86u16))
                .await
                .expect("album SampleData");
            let cover = if cover_raw.len() >= 4 {
                let len = u32::from_le_bytes(cover_raw[..4].try_into().unwrap()) as usize;
                cover_raw[4..4 + len].to_vec()
            } else {
                Vec::new()
            };
            album_names.push((h, decode_mtp_str(&name_raw), cover));
        }
        let info = session.get_device_info().await.expect("device info");
        let supports_artists = info
            .playback_formats
            .iter()
            .any(|&f| u16::from(f) == 0xb218);
        let artist_count = if supports_artists {
            session
                .get_object_handles(storage, Some(ObjectFormatCode::from(0xb218u16)), None)
                .await
                .expect("list 0xB218 artists")
                .len()
        } else {
            0
        };
        session.close().await.expect("close raw PTP session");
        RawSnapshot {
            album_handles,
            album_names,
            artist_count,
        }
    })
}

fn inspect_raw_track_tags(
    endpoint: &MtpEndpoint,
    puoid: u128,
) -> (String, String, String, String, u16) {
    block_on(async {
        let ptp = PtpDevice::builder()
            .known_devices(ZUNE_USB_IDS)
            .timeout(Duration::from_secs(15))
            .open_by_location(endpoint.location_id)
            .await
            .expect("open raw PTP inspect device");
        let session = ptp.open_session().await.expect("open raw PTP session");
        session.set_split_header_data(true);
        let storage = *session
            .get_storage_ids()
            .await
            .expect("storages")
            .first()
            .expect("primary storage");
        let mp3s = session
            .get_object_handles(storage, Some(ObjectFormatCode::Mp3), None)
            .await
            .expect("list MP3s");
        let mut found = None;
        for h in mp3s {
            let raw_id = session
                .get_object_prop_value(h, ObjectPropertyCode::from(0xdc41u16))
                .await
                .expect("PUOID");
            let id = u128::from_le_bytes(raw_id.try_into().unwrap());
            if id == puoid {
                let title = decode_mtp_str(
                    &session
                        .get_object_prop_value(h, ObjectPropertyCode::from(0xdc44u16))
                        .await
                        .expect("Name"),
                );
                let artist = decode_mtp_str(
                    &session
                        .get_object_prop_value(h, ObjectPropertyCode::from(0xdc46u16))
                        .await
                        .expect("Artist"),
                );
                let album_artist = decode_mtp_str(
                    &session
                        .get_object_prop_value(h, ObjectPropertyCode::from(0xdc9bu16))
                        .await
                        .expect("AlbumArtist"),
                );
                let genre = decode_mtp_str(
                    &session
                        .get_object_prop_value(h, ObjectPropertyCode::from(0xdc8cu16))
                        .await
                        .expect("Genre"),
                );
                let track_raw = session
                    .get_object_prop_value(h, ObjectPropertyCode::from(0xdc8bu16))
                    .await
                    .expect("Track");
                let track = u16::from_le_bytes(track_raw.try_into().unwrap());
                found = Some((title, artist, album_artist, genre, track));
                break;
            }
        }
        session.close().await.expect("close raw PTP session");
        found.expect("track PUOID not found on device")
    })
}

#[test]
#[ignore = "requires a physically connected Microsoft Zune over USB"]
fn live_zune_round_trip_and_clean_baseline_restore() {
    let driver = ZuneDriver;
    let endpoints = list_mtp_endpoints(ZUNE_USB_IDS).expect("list USB MTP devices");
    let endpoint = endpoints
        .into_iter()
        .find(|ep| driver.recognises_mtp(ep))
        .expect("no Microsoft Zune connected over USB");

    println!(
        "Found Zune {:04x}:{:04x} serial={:?} speed={:?}",
        endpoint.vendor_id, endpoint.product_id, endpoint.serial, endpoint.speed
    );

    let baseline_albums = inspect_raw_albums(&endpoint);
    let baseline_album_count = baseline_albums.album_handles.len();
    println!("Baseline 0xBA03 album count: {baseline_album_count}");

    let mut session = driver.open_mtp(&endpoint).expect("open Zune MTPZ session");
    let probe = session.probe().expect("probe Zune");
    println!(
        "Probe: model={:?} firmware={:?} mode={:?}",
        probe.model, probe.firmware, probe.mode
    );
    let storage = session.storage().expect("storage info");
    println!(
        "Storage: total={} free={} cluster={}",
        storage.total_bytes, storage.free_bytes, storage.cluster_bytes
    );

    assert!(
        session
            .read_marker(Marker::Root)
            .expect("read marker")
            .is_none(),
        "refusing to run live test on a Zune that already has a root marker"
    );

    let inv1 = Token([0x11; 16]);
    let baseline = session
        .inventory(
            &InventoryScope {
                inventory: inv1,
                music_root: None,
            },
            None,
            &|| false,
        )
        .expect("baseline inventory");
    let baseline_keys: BTreeSet<ObjectKey> =
        baseline.objects.iter().map(|o| o.key.clone()).collect();
    println!("Baseline MP3 count: {}", baseline_keys.len());

    let root = Token([0x77; 16]);
    let target = Token([0xfe; 16]);
    let auth1 = Authority {
        inventory: inv1,
        root,
        epoch: 1,
        reserve_bytes: 0,
    };
    let marker1 = RootMarker {
        target,
        root,
        epoch: 1,
        run: None,
    }
    .to_text();
    session
        .write_marker(&auth1, Marker::Root, &marker1)
        .expect("write marker epoch 1");
    assert_eq!(
        session.read_marker(Marker::Root).expect("read marker 1"),
        Some(marker1)
    );

    // Atomic replacement to epoch 2.
    let auth2 = Authority { epoch: 2, ..auth1 };
    let marker2 = RootMarker {
        target,
        root,
        epoch: 2,
        run: Some(Token([0x22; 16])),
    }
    .to_text();
    session
        .write_marker(&auth2, Marker::Root, &marker2)
        .expect("write marker epoch 2");
    assert_eq!(
        session.read_marker(Marker::Root).expect("read marker 2"),
        Some(marker2.clone())
    );

    let token_a = Token([0xa1; 16]);
    let token_b = Token([0xb2; 16]);
    let cover_a = tiny_jpeg(b'A', None);
    // Exact 508-byte JPEG -> 4-byte AUINT8 length + 508 = exact 512-byte USB bulk-OUT packet!
    let cover_b_512 = tiny_jpeg(b'B', Some(508));

    let meta_a = TrackMetadata {
        title: Some("Signal Test One".to_owned()),
        artist: Some("Ritornel Test Artist".to_owned()),
        album: Some("Ritornel Live Album A".to_owned()),
        album_artist: Some("Ritornel Test Artist".to_owned()),
        track: Some(1),
        disc: Some(1),
        year: Some(2025),
        genre: Some("Electronic".to_owned()),
        duration_ms: Some(12_000),
        cover_jpeg: Some(cover_a.clone()),
        album_token: Some(token_a),
        carry: Some(CarryUsage {
            play_count: 3,
            rating: 8,
        }),
    };

    // Track A: exact 65,536-byte (512-byte AND 64 KiB multiple) MP3 upload.
    let mp3_a = synthetic_mp3(65_536, 0x1a);
    let exp_a = expected_of(&mp3_a);
    println!("Uploading exact-65536-byte track A...");
    let obj_a = session
        .put(
            &auth2,
            Put {
                path: &ObjectPath::new("01 Signal Test One.mp3").unwrap(),
                expected: exp_a,
                replaces: None,
                metadata: Some(&meta_a),
                reader: &mut Cursor::new(&mp3_a),
            },
            &NoopProgress,
        )
        .expect("put 65536-byte MP3 track A");
    println!(
        "Uploaded track A: key={:?} path={:?}",
        obj_a.key, obj_a.path
    );

    // Track B: non-512-multiple length (13,337 B) in the same album.
    let mp3_b = synthetic_mp3(13_337, 0x2b);
    let exp_b = expected_of(&mp3_b);
    let meta_b = TrackMetadata {
        title: Some("Signal Test Two".to_owned()),
        track: Some(2),
        carry: None,
        ..meta_a.clone()
    };
    let obj_b = session
        .put(
            &auth2,
            Put {
                path: &ObjectPath::new("02 Signal Test Two.mp3").unwrap(),
                expected: exp_b,
                replaces: None,
                metadata: Some(&meta_b),
                reader: &mut Cursor::new(&mp3_b),
            },
            &NoopProgress,
        )
        .expect("put 13337-byte MP3 track B");
    println!(
        "Uploaded track B: key={:?} path={:?}",
        obj_b.key, obj_b.path
    );

    assert_eq!(session.whole(&obj_a.key).expect("whole A"), exp_a);
    assert_eq!(
        session.signature(&obj_b.key).expect("sig B"),
        exp_b.signature
    );
    assert_eq!(
        session.read_range(&obj_a.key, 0, 16).expect("range A"),
        &mp3_a[..16]
    );

    let usage1 = session
        .play_counters()
        .expect("counters")
        .read_usage()
        .expect("read_usage session 1");
    let usage_a = usage1
        .iter()
        .find(|u| u.key == obj_a.key)
        .expect("track A in usage");
    assert_eq!((usage_a.play_count, usage_a.rating), (3, 8));

    // Close session 1 and verify independently that exactly 1 new 0xBA03 album exists.
    session.close(Close::Keep).expect("close session 1");
    let after_s1 = inspect_raw_albums(&endpoint);
    assert_eq!(after_s1.album_handles.len(), baseline_album_count + 1);

    // Reopen session 2: proves marker, PUOID, usage counters, and 0xDA97 album
    // token persisted across CloseSession + reopen!
    let mut session = driver.open_mtp(&endpoint).expect("reopen Zune session 2");
    assert_eq!(
        session
            .read_marker(Marker::Root)
            .expect("read marker after reopen"),
        Some(marker2)
    );
    let inv2 = Token([0x33; 16]);
    let after_reopen = session
        .inventory(
            &InventoryScope {
                inventory: inv2,
                music_root: None,
            },
            None,
            &|| false,
        )
        .expect("inventory session 2");
    assert_eq!(after_reopen.objects.len(), baseline_keys.len() + 2);
    let auth_s2 = Authority {
        inventory: inv2,
        root,
        epoch: 2,
        reserve_bytes: 0,
    };

    let usage2 = session
        .play_counters()
        .expect("counters")
        .read_usage()
        .expect("read_usage session 2");
    let usage_a2 = usage2
        .iter()
        .find(|u| u.key == obj_a.key)
        .expect("track A still in usage after reopen");
    assert_eq!((usage_a2.play_count, usage_a2.rating), (3, 8));

    // Retag 1: rename track & album, clear genre & track, swap cover A -> exact 512-byte AUINT8 cover B!
    let retag_1 = TrackMetadata {
        title: Some("Signal Test One Retagged".to_owned()),
        artist: Some("Ritornel Test Artist".to_owned()),
        album: Some("Ritornel Live Album A Renamed".to_owned()),
        album_artist: Some("Ritornel Test Artist".to_owned()),
        track: None,
        disc: None,
        year: None,
        genre: None,
        duration_ms: Some(12_000),
        cover_jpeg: Some(cover_b_512.clone()),
        album_token: Some(token_a),
        carry: None,
    };
    session
        .object_db()
        .expect("object db")
        .retag(&auth_s2, &obj_a.key, exp_a.signature, &retag_1)
        .expect("retag 1 (rename + clear optional fields + 512-byte cover)");

    // Retag 2: clear cover art on existing album.
    let retag_2 = TrackMetadata {
        cover_jpeg: None,
        ..retag_1.clone()
    };
    session
        .object_db()
        .expect("object db")
        .retag(&auth_s2, &obj_a.key, exp_a.signature, &retag_2)
        .expect("retag 2 (clear cover)");

    // Close and reopen on a cold-loaded coverless album, then re-add the 512-byte cover!
    session.close(Close::Keep).expect("close session 2a");
    let after_retag2 = inspect_raw_albums(&endpoint);
    assert_eq!(
        after_retag2.album_handles.len(),
        baseline_album_count + 1,
        "0xDA97 album token must reuse existing album rather than creating a duplicate"
    );
    let renamed_album = after_retag2
        .album_names
        .iter()
        .find(|(_, name, _)| name == "Ritornel Live Album A Renamed")
        .expect("renamed album persisted on hardware");
    assert!(
        renamed_album.2.is_empty(),
        "cleared cover must read back empty"
    );
    let ObjectKey::Persistent(puoid_a) = obj_a.key else {
        panic!("expected persistent key");
    };
    let (title_a, artist_a, album_artist_a, genre_a, track_a) =
        inspect_raw_track_tags(&endpoint, puoid_a);
    assert_eq!(title_a, "Signal Test One Retagged");
    assert_eq!(artist_a, "Ritornel Test Artist");
    assert_eq!(album_artist_a, "Ritornel Test Artist");
    assert_eq!(genre_a, "");
    assert_eq!(track_a, 0);

    let mut session = driver.open_mtp(&endpoint).expect("reopen Zune session 2b");
    let inv2b = Token([0x34; 16]);
    let _ = session
        .inventory(
            &InventoryScope {
                inventory: inv2b,
                music_root: None,
            },
            None,
            &|| false,
        )
        .expect("inventory session 2b");
    let auth_s2b = Authority {
        inventory: inv2b,
        root,
        epoch: 2,
        reserve_bytes: 0,
    };

    // Retag 3: re-add exact 512-byte cover onto cold-loaded coverless album!
    let retag_3 = TrackMetadata {
        cover_jpeg: Some(cover_b_512.clone()),
        ..retag_2.clone()
    };
    session
        .object_db()
        .expect("object db")
        .retag(&auth_s2b, &obj_a.key, exp_a.signature, &retag_3)
        .expect("retag 3 (re-add 512-byte cover onto cold coverless album)");

    // Retag 4: move track A to a second tokenized album while track B stays on token_a.
    let retag_4 = TrackMetadata {
        album: Some("Ritornel Live Album B".to_owned()),
        album_token: Some(token_b),
        ..retag_3
    };
    session
        .object_db()
        .expect("object db")
        .retag(&auth_s2b, &obj_a.key, exp_a.signature, &retag_4)
        .expect("retag 4 (move to album token B)");

    // Verify usage counters on track A survived all 4 in-place retags!
    let usage3 = session
        .play_counters()
        .expect("counters")
        .read_usage()
        .expect("read_usage after retags");
    let usage_a3 = usage3
        .iter()
        .find(|u| u.key == obj_a.key)
        .expect("track A still present after retags");
    assert_eq!((usage_a3.play_count, usage_a3.rating), (3, 8));

    // Replace track B (delete_first = false) with exact 16,384-byte MP3 carrying (5, 3)!
    let mp3_b2 = synthetic_mp3(16_384, 0x3c);
    let exp_b2 = expected_of(&mp3_b2);
    let meta_b2 = TrackMetadata {
        carry: Some(CarryUsage {
            play_count: 5,
            rating: 3,
        }),
        ..meta_b.clone()
    };
    println!("Replacing track B with exact-16384-byte MP3 (delete_first=false)...");
    let obj_b2 = session
        .put(
            &auth_s2b,
            Put {
                path: &ObjectPath::new("02 Signal Test Two.mp3").unwrap(),
                expected: exp_b2,
                replaces: Some(Replaces {
                    key: &obj_b.key,
                    signature: exp_b.signature,
                    delete_first: false,
                }),
                metadata: Some(&meta_b2),
                reader: &mut Cursor::new(&mp3_b2),
            },
            &NoopProgress,
        )
        .expect("replace track B (16384 B, delete_first=false)");
    assert_ne!(obj_b2.key, obj_b.key);
    let usage4 = session
        .play_counters()
        .expect("counters")
        .read_usage()
        .expect("read_usage after replace 1");
    let usage_b2 = usage4
        .iter()
        .find(|u| u.key == obj_b2.key)
        .expect("replaced track B in usage");
    assert_eq!((usage_b2.play_count, usage_b2.rating), (5, 3));

    // Replace track B2 again with delete_first = true!
    let mp3_b3 = synthetic_mp3(12_288, 0x4d); // another exact 512-multiple (24 * 512)
    let exp_b3 = expected_of(&mp3_b3);
    println!("Replacing track B2 with exact-12288-byte MP3 (delete_first=true)...");
    let obj_b3 = session
        .put(
            &auth_s2b,
            Put {
                path: &ObjectPath::new("02 Signal Test Two.mp3").unwrap(),
                expected: exp_b3,
                replaces: Some(Replaces {
                    key: &obj_b2.key,
                    signature: exp_b2.signature,
                    delete_first: true,
                }),
                metadata: Some(&meta_b2),
                reader: &mut Cursor::new(&mp3_b3),
            },
            &NoopProgress,
        )
        .expect("replace track B2 (12288 B, delete_first=true)");
    assert_ne!(obj_b3.key, obj_b2.key);

    // Close briefly to verify Album B + 512-byte cover persisted cleanly before cleanup.
    session.close(Close::Keep).expect("close session 2b");
    let after_move = inspect_raw_albums(&endpoint);
    assert_eq!(after_move.album_handles.len(), baseline_album_count + 2);
    let album_b = after_move
        .album_names
        .iter()
        .find(|(_, name, _)| name == "Ritornel Live Album B")
        .expect("Album B persisted on hardware");
    assert_eq!(
        album_b.2, cover_b_512,
        "512-byte cover must round-trip exact"
    );

    // Reopen session 3 to delete both test tracks and the root marker.
    let mut session = driver.open_mtp(&endpoint).expect("reopen Zune session 3");
    let inv3 = Token([0x35; 16]);
    let _ = session
        .inventory(
            &InventoryScope {
                inventory: inv3,
                music_root: None,
            },
            None,
            &|| false,
        )
        .expect("inventory session 3");
    let auth_s3 = Authority {
        inventory: inv3,
        root,
        epoch: 2,
        reserve_bytes: 0,
    };
    session
        .delete(&auth_s3, &obj_a.key, exp_a.signature)
        .expect("delete track A");
    session
        .delete(&auth_s3, &obj_b3.key, exp_b3.signature)
        .expect("delete track B3");
    session
        .remove_marker(&auth_s3, Marker::Root)
        .expect("remove root marker");
    session.close(Close::Keep).expect("close session 3");

    // Final reopen verification: exact baseline MP3 key set, exact 0xBA03 album
    // count, and zero root marker!
    let mut session = driver.open_mtp(&endpoint).expect("reopen Zune session 4");
    assert_eq!(
        session.read_marker(Marker::Root).expect("marker gone"),
        None
    );
    let final_inv = session
        .inventory(
            &InventoryScope {
                inventory: Token([0x44; 16]),
                music_root: None,
            },
            None,
            &|| false,
        )
        .expect("final inventory");
    let final_keys: BTreeSet<ObjectKey> = final_inv.objects.iter().map(|o| o.key.clone()).collect();
    assert_eq!(
        final_keys, baseline_keys,
        "MP3 key set must match baseline exactly"
    );
    session.close(Close::Keep).expect("close session 4");

    let final_albums = inspect_raw_albums(&endpoint);
    assert_eq!(
        final_albums.album_handles.len(),
        baseline_album_count,
        "0xBA03 album count must match baseline exactly"
    );
    assert_eq!(
        final_albums.artist_count, baseline_albums.artist_count,
        "0xB218 artist count must match baseline exactly"
    );
    println!(
        "Live Zune round-trip PASSED (65536 B, 16384 B, 12288 B, 512 B cover) and restored exact baseline ({} MP3s, {} albums, {} artists)!",
        final_keys.len(),
        final_albums.album_handles.len(),
        final_albums.artist_count,
    );
}
