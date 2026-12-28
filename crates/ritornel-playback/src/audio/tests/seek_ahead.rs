//! Seeking in an MP3 past what has arrived. See "Progressive masters" in
//! docs/internals/playback.md.

use super::super::{Readied, ready};
use super::*;

const SPEC: OutputSpec = OutputSpec {
    rate: 22_050,
    channels: 1,
};

/// A place near the end of `constant.mp3`, and fewer bytes than come before
/// it in any file made of it here.
const LATE_MS: u64 = 1_400;
const BEFORE_LATE: u64 = 26_000;

/// In `constant.mp3`: its ID3 tag, the name in its `Info` frame, and its first
/// frame of audio.
const TAG: usize = 127;
const INFO: usize = TAG + 4 + 9;
const AUDIO: usize = TAG + 522;

fn constant() -> Vec<u8> {
    let bytes = std::fs::read(fixture("constant.mp3")).unwrap();
    assert_eq!(&bytes[INFO..INFO + 4], b"Info");
    bytes
}

/// Where each frame of audio begins.
fn frames(bytes: &[u8]) -> Vec<usize> {
    let mut at = AUDIO;
    std::iter::from_fn(|| {
        let padding = bytes.get(at + 2)? & 0x02;
        let begins = at;
        at += 522 + usize::from(padding != 0);
        Some(begins)
    })
    .collect()
}

/// What is heard from `start_ms` with all of the file here.
fn heard_whole(bytes: &[u8], start_ms: u64) -> Vec<f32> {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("whole.mp3");
    std::fs::write(&path, bytes).unwrap();
    decoded_source(Source::open(&path, start_ms).unwrap(), SPEC)
}

/// Readies the file at `start_ms` and plays the rest of it as it arrives,
/// which must be what the whole file plays. Returns what had come when it was
/// ready.
fn hear(coming: &Coming, bytes: &[u8], start_ms: u64) -> u64 {
    let readied = coming.with_feeder(bytes, 512, 1, || coming.ready(start_ms, 20));
    assert_eq!(readied, Readied::Ready, "at {start_ms}");
    let came = coming.arriving.come();
    let samples = coming.with_feeder(bytes, 512, 1, || {
        let source = coming.source(start_ms).unwrap();
        assert_eq!(coming.arriving.come(), came, "at {start_ms}");
        source.wait.play(Default::default(), Default::default());
        decoded_source(source, SPEC)
    });
    assert!(samples == heard_whole(bytes, start_ms), "at {start_ms}");
    came
}

/// The first samples `source` gives, this many of them.
fn heard(source: Source, samples: usize) -> Vec<f32> {
    let mut heard = Vec::new();
    decode::run(source, SPEC, &AtomicBool::new(false), &mut |frames| {
        heard.extend_from_slice(frames);
        heard.len() < samples
    })
    .unwrap();
    heard.truncate(samples);
    heard
}

fn arriving(bytes: &[u8]) -> Coming {
    Coming::holding("constant.mp3", bytes.to_vec(), 1).0
}

#[test]
fn constant_bitrate_plays_to_the_sample_from_any_place() {
    let bytes = constant();
    for start_ms in [
        1, 250, 300, 433, 640, 777, 999, 1_201, 1_380, 1_470, 1_499, 1_500, 1_600,
    ] {
        hear(&arriving(&bytes), &bytes, start_ms);
    }
}

#[test]
fn constant_bitrate_does_not_wait_for_what_precedes_the_target() {
    let bytes = constant();
    let id3v1 = [&bytes[..], b"TAG", &[b' '; 125]].concat();
    // An ID3v2 tag of 300 bytes, all of it padding.
    let id3v2 = [b"ID3\x04\0\0\0\0\x02\x2c", &[0; 300][..], &bytes[TAG..]].concat();
    for (name, bytes) in [("plain", bytes), ("ID3v1", id3v1), ("ID3v2", id3v2)] {
        let came = hear(&arriving(&bytes), &bytes, LATE_MS);
        assert!(came < BEFORE_LATE, "{name}: {came} bytes");
    }
}

#[test]
fn uncertain_frames_are_counted_from_the_start() {
    let bytes = constant();
    let frames = frames(&bytes);
    let changed = |at: usize, to: &[u8]| {
        let mut changed = bytes.clone();
        changed[at..at + to.len()].copy_from_slice(to);
        changed
    };
    // One of the frames looked at before the one that holds `LATE_MS`.
    let near = frames[50];
    for (name, bytes) in [
        ("labelled variable", changed(INFO, b"Xing")),
        ("no header", [&bytes[..TAG], &bytes[AUDIO..]].concat()),
        ("a wrong count", changed(INFO + 8, &61_u32.to_be_bytes())),
        ("no count", changed(INFO + 4, &0_u32.to_be_bytes())),
        (
            "a frame gone",
            [&bytes[..frames[20]], &bytes[frames[21]..]].concat(),
        ),
        ("two joined", [&bytes[..], &bytes[..]].concat()),
        // At 144 kbit/s, with the count and the length still agreeing.
        (
            "a smaller frame",
            changed(near + 2, &[(bytes[near + 2] & 0x0f) | 0xd0]),
        ),
    ] {
        let came = hear(&arriving(&bytes), &bytes, LATE_MS);
        assert!(came > BEFORE_LATE, "{name}: only {came} bytes");
    }
}

/// Frames in an order no encoder uses, which keep their count and their
/// length: 948 padded, 400 padded as usual from there, and 1,163 not padded.
/// All are silent but the first few of `constant.mp3`, put near 28.7 s.
fn oddly_padded() -> Vec<u8> {
    let constant = constant();
    let sizes = |frames: &[usize]| -> Vec<usize> {
        let sizes = frames.windows(2).map(|pair| pair[1] - pair[0]);
        sizes.collect()
    };
    let begins = frames(&constant);
    let loud = sizes(&begins[..8]);
    let usual: Vec<usize> = (949..=1_349)
        .map(|frame| frame * 11_520_000 / 22_050)
        .collect();
    let mut all = vec![523; 948];
    all.extend(sizes(&usual));
    all.extend([522; 1_163]);
    let place = (1_102..).find(|at| all[*at..].starts_with(&loud)).unwrap();

    let mut bytes = constant[..AUDIO].to_vec();
    bytes[INFO + 8..INFO + 12].copy_from_slice(&2_511_u32.to_be_bytes());
    for (at, size) in all.into_iter().enumerate() {
        if let Some(frame) = at.checked_sub(place).filter(|frame| *frame < loud.len()) {
            bytes.extend_from_slice(&constant[begins[frame]..][..size]);
        } else {
            let mut silent = vec![0; size];
            silent[..4].copy_from_slice(&constant[AUDIO..AUDIO + 4]);
            silent[2] = (silent[2] & !0x02) | if size == 523 { 0x02 } else { 0 };
            bytes.extend_from_slice(&silent);
        }
    }
    assert_eq!(bytes.len() - AUDIO, 2_511 * 11_520_000 / 22_050);
    bytes
}

/// What the module of `Skipped` says such a file can do, and no more.
#[test]
fn oddly_padded_frames_put_the_target_one_frame_out() {
    let bytes = oddly_padded();
    let coming = arriving(&bytes);
    let readied = coming.with_feeder(&bytes, 512, 1, || coming.ready(28_700, 2_000));
    assert_eq!(readied, Readied::Ready);
    assert!(coming.arriving.come() < 100_000);
    let ahead = heard(coming.source(28_700).unwrap(), 40_000);
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("whole.mp3");
    std::fs::write(&path, &bytes).unwrap();
    let whole = heard(Source::open(&path, 28_700).unwrap(), 40_000);
    assert!(whole.iter().any(|sample| sample.abs() > 0.1));
    assert!(ahead[576..] == whole[..whole.len() - 576]);
}

/// Readies `coming` at `LATE_MS`, and does `then` once that waits for bytes,
/// which may say that it is no longer wanted.
fn interrupted(coming: &Coming, then: impl FnOnce(&AtomicBool)) -> Readied {
    let unwanted = std::sync::Arc::new(AtomicBool::new(false));
    std::thread::scope(|scope| {
        let _stop = StopOnDrop(&unwanted);
        let asked = std::sync::Arc::clone(&unwanted);
        let wanted = move || !asked.load(Ordering::SeqCst);
        let readied = scope.spawn(|| ready(&coming.path, &coming.arriving, (LATE_MS, 20), wanted));
        let deadline = Instant::now() + Duration::from_secs(60);
        while !coming.arriving.waits_for_bytes(1) {
            assert!(Instant::now() < deadline, "readying never waited for bytes");
            std::thread::yield_now();
        }
        then(&unwanted);
        while !readied.is_finished() {
            assert!(Instant::now() < deadline, "readying never ended");
            std::thread::yield_now();
        }
        readied.join().unwrap()
    })
}

#[test]
fn link_lost_at_the_target_is_resumed_there() {
    let bytes = constant();
    let coming = arriving(&bytes);
    coming.bring_start(&bytes);
    let readied = interrupted(&coming, |_| {
        let wanted = coming.arriving.next().unwrap().unwrap();
        assert!(wanted.start > 20_000, "it waits for {wanted:?}");
        coming.arriving.cut_off("the hub has gone".to_owned());
    });
    assert_eq!(readied, Readied::CutOff("the hub has gone".to_owned()));
    assert!(coming.source(LATE_MS).unwrap_err().is_not_arrived());
    coming.arriving.resumed();
    assert!(hear(&coming, &bytes, LATE_MS) < BEFORE_LATE);
}

#[test]
fn seek_replaced_by_another_leaves_both_places_exact() {
    let bytes = constant();
    let coming = arriving(&bytes);
    coming.bring_start(&bytes);
    let readied = interrupted(&coming, |unwanted| {
        // Some of what it waits for comes first.
        coming.arriving.bring(&bytes, 512);
        unwanted.store(true, Ordering::SeqCst);
    });
    assert_eq!(readied, Readied::Unwanted);
    for start_ms in [700, LATE_MS] {
        let readied = coming.with_feeder(&bytes, 512, 1, || coming.ready(start_ms, 20));
        assert_eq!(readied, Readied::Ready, "at {start_ms}");
    }
    assert!(coming.arriving.come() < bytes.len() as u64);
    for start_ms in [LATE_MS, 700] {
        hear(&coming, &bytes, start_ms);
    }
}
