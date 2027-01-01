//! The pipeline's decoding, held to reference decodes, without a sound:
//! the fixtures go through the decoder, the channel step and the resampler
//! into a sample sink, and through the real output's callback into the
//! null output. The references in `fixtures/decoded` were made once with
//! the ffmpeg that `mise.toml` pins (`fixtures/audio/generate.sh`), so no
//! test needs ffmpeg.

use crate::Catalog;
use crate::store::staged_listen;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::decode::{self, OutputSpec, Source};
use super::{AudioRenderer, Output};
use crate::arriving::Arriving;
use crate::renderer::{
    End, Event, FileFacts, Progress, RenderError, Renderer, ReplayGain, TrackMeta,
};
use crate::testing::StopOnDrop;
use ritornel_store::{InvalidationSet, WriteScope};

/// A track of which nothing is known: a renderer that decodes asks nothing.
const NO_META: TrackMeta = TrackMeta {
    title: None,
    artist: None,
    album: None,
    duration_ms: None,
    art_id: None,
    mime: None,
    size_bytes: 0,
    sample_rate_hz: None,
    bit_depth: None,
    channels: None,
};

fn fixture(name: &str) -> PathBuf {
    Path::new("../../fixtures/audio").join(name)
}

/// Every sample the pipeline makes of a file, from `start_ms`, for an
/// output of this rate and these channels.
fn decoded(name: &str, start_ms: u64, to: OutputSpec) -> Vec<f32> {
    let source = Source::open(&fixture(name), start_ms).unwrap();
    decoded_source(source, to)
}

fn decoded_source(source: Source, to: OutputSpec) -> Vec<f32> {
    let mut samples = Vec::new();
    decode::run(source, to, &AtomicBool::new(false), &mut |frames| {
        samples.extend_from_slice(frames);
        true
    })
    .unwrap();
    samples
}

/// The fixtures' own rate and channels: no step changes a sample.
const AS_IS: OutputSpec = OutputSpec {
    rate: 16_000,
    channels: 1,
};

fn decoded_by_ffmpeg(name: &str) -> Vec<u8> {
    std::fs::read(Path::new("../../fixtures/decoded").join(name)).unwrap()
}

fn flac_reference() -> Vec<i16> {
    decoded_by_ffmpeg("a.flac.s16le")
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| i16::from_le_bytes(*pair))
        .collect()
}

#[test]
fn a_flac_played_from_a_position_is_the_rest_of_the_same_samples() {
    let reference = flac_reference();
    let samples = decoded("a.flac", 250, AS_IS);
    let from = 250 * 16;
    assert_eq!(samples.len(), reference.len() - from);
    for (sample, expected) in samples.iter().zip(&reference[from..]) {
        assert_eq!((sample * 32_768.0) as i16, *expected);
    }
}

#[test]
fn an_mp3_comes_out_with_the_reference_decodes_length_and_within_a_float_rounding_of_it() {
    let reference: Vec<f32> = decoded_by_ffmpeg("a.mp3.f32le")
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect();
    let samples = decoded("a.mp3", 0, AS_IS);
    // The encoder's delay and padding are trimmed as ffmpeg trims them.
    assert_eq!(samples.len(), reference.len());
    let worst = samples
        .iter()
        .zip(&reference)
        .map(|(sample, expected)| (sample - expected).abs())
        .fold(0.0_f32, f32::max);
    assert!(worst < 1e-4, "the decoders differ by {worst}");
}

#[test]
fn a_track_at_another_rate_is_resampled_to_the_outputs_length_and_a_mono_one_fills_both_channels() {
    let stereo_48k = OutputSpec {
        rate: 48_000,
        channels: 2,
    };
    let samples = decoded("a.flac", 0, stereo_48k);
    // Half a second at 48 kHz, in two channels.
    assert_eq!(samples.len(), 24_000 * 2);
    let (left, right): (Vec<f32>, Vec<f32>) = samples
        .as_chunks::<2>()
        .0
        .iter()
        .map(|[left, right]| (*left, *right))
        .unzip();
    assert_eq!(left, right);
    // Still a 440 Hz tone: about 440 sign changes in half a second, away
    // from the edges the resampler's filter touches.
    let middle = &left[2400..21_600];
    let crossings = middle
        .windows(2)
        .filter(|pair| (pair[0] < 0.0) != (pair[1] < 0.0))
        .count();
    assert!((350..=360).contains(&crossings), "{crossings} crossings");
}

/// The loudness of each 10 ms of one channel, as root mean square.
fn loudness(samples: &[f32], channels: usize, rate: usize) -> Vec<f32> {
    let one: Vec<f32> = samples.iter().step_by(channels).copied().collect();
    one.chunks_exact(rate / 100)
        .map(|window| (window.iter().map(|s| s * s).sum::<f32>() / window.len() as f32).sqrt())
        .collect()
}

#[test]
fn resampling_keeps_every_frame_of_a_track_whatever_size_its_packets_are() {
    // A FLAC's packets are 4,608 frames and an MP3's 1,152, both more than
    // the resampler takes at a time: none of the rest may be lost.
    let stereo_48k = OutputSpec {
        rate: 48_000,
        channels: 2,
    };
    for name in ["a.flac", "a.mp3"] {
        let samples = decoded(name, 0, stereo_48k);
        assert_eq!(samples.len(), 24_000 * 2, "{name}");
        // A steady tone stays as loud from end to end, away from the
        // edges, where the resampler's filter and the encoder's fade sit.
        let windows = loudness(&samples, 2, 48_000);
        let steady = &windows[5..45];
        let (quietest, loudest) = steady.iter().fold((f32::MAX, 0.0_f32), |(low, high), rms| {
            (low.min(*rms), high.max(*rms))
        });
        assert!(quietest > 0.9 * loudest, "{name}: {quietest} to {loudest}");
        // And it matches the track at its own rate.
        let own = loudness(&decoded(name, 0, AS_IS), 1, 16_000);
        let (own_mean, mean) = (
            own[5..45].iter().sum::<f32>() / 40.0,
            steady.iter().sum::<f32>() / 40.0,
        );
        assert!(
            (own_mean - mean).abs() < 0.02 * own_mean,
            "{name}: {own_mean} and {mean}"
        );
    }
}

#[test]
fn a_file_that_is_not_audio_or_not_there_is_refused_with_the_reason_the_queue_records() {
    let refused = Source::open(&fixture("not-audio.flac"), 0).unwrap_err();
    assert_eq!(refused.reason, "unsupported_format");
    let refused = Source::open(&fixture("no-such-file.flac"), 0).unwrap_err();
    assert_eq!(refused.reason, "missing");
}

/// What a scan would record of the file at `path`.
fn facts(path: &Path) -> FileFacts {
    let metadata = std::fs::metadata(path).unwrap();
    FileFacts {
        size_bytes: metadata.len(),
        mtime_ms: FileFacts::of(&metadata).mtime_ms,
    }
}

/// Gathers what the renderer says until `done` holds of all of it, for at
/// most a minute. The null output runs at many times real time, so this
/// is milliseconds.
fn until(renderer: &mut AudioRenderer, said: &mut Vec<Event>, done: impl Fn(&[Event]) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        said.extend(renderer.drain());
        if done(said) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the output did not get there: {said:?}"
        );
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// How span `span` ended, with its count, once it has.
fn ended(said: &[Event], span: u64) -> Option<(u64, End)> {
    said.iter().find_map(|event| match event {
        Event::Ended {
            span: ended,
            played,
            end,
            ..
        } if *ended == span => Some((played.count(), end.clone())),
        _ => None,
    })
}

/// Waits until the decoder's handoff, where it finds the track to join
/// after the one it decodes, is as `done` says.
fn until_handoff(renderer: &AudioRenderer, what: &str, done: impl Fn(&super::Slot) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let decoding = renderer.decoding.as_ref().expect("a track is loaded");
        if done(&decoding.decoder.handoff.0.lock().unwrap()) {
            return;
        }
        assert!(Instant::now() < deadline, "the decoder never {what}");
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Whether the decoder of the track in hand has yet to start, as it has
/// until the output first plays.
fn unstarted(renderer: &AudioRenderer) -> bool {
    renderer
        .decoding
        .as_ref()
        .is_some_and(|decoding| decoding.decoder.unstarted.is_some())
}

/// Waits until the output has handed over some of what it plays.
fn heard(renderer: &AudioRenderer) -> u64 {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let progress = renderer.progress();
        if progress.played.is_nonzero() {
            return progress.played.count();
        }
        assert!(Instant::now() < deadline, "nothing was heard");
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn the_null_output_plays_a_track_to_its_end_and_counts_every_frame_it_was_handed() {
    let mut renderer = AudioRenderer::open(Output::Null { speed: 50 }).unwrap();
    assert_eq!((renderer.rate(), renderer.channels()), (48_000, 2));
    let format = renderer
        .load(
            &fixture("a.flac"),
            facts(&fixture("a.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    assert_eq!(
        (
            format.codec.as_str(),
            format.sample_rate_hz,
            format.channels
        ),
        ("flac", 16_000, 1)
    );
    assert_eq!(format.duration_ms, Some(500));
    // Loaded and not playing: nothing is heard.
    assert_eq!(renderer.progress().played.count(), 0);
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    assert!(matches!(said[0], Event::Began { span: 1, .. }));
    assert_eq!(ended(&said, 1), Some((24_000, End::Drained)));
}

#[test]
fn a_seek_ends_the_span_with_its_count_and_the_next_plays_the_rest() {
    // As `Output::Null` opens, but held 10 ms in, and paused before it is
    // let go, so that the track is still in hand when the seek comes,
    // however long that takes.
    let spec = OutputSpec {
        rate: 48_000,
        channels: 2,
    };
    let (mut renderer, _, hold) = AudioRenderer::held(spec, 5, 480).unwrap();
    renderer
        .load(&fixture("a.mp3"), facts(&fixture("a.mp3")), &NO_META, 0, 1)
        .unwrap();
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |_| hold.waiting().is_some());
    renderer.pause();
    hold.let_go();
    renderer.seek(1, 400, 2).unwrap();
    renderer.play();
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    let (first, end) = ended(&said, 1).unwrap();
    assert!(first > 0 && end == End::Replaced, "{said:?}");
    // The last 100 ms at 48 kHz.
    assert_eq!(ended(&said, 2), Some((4_800, End::Drained)));
    // A paused output hands nothing over.
    renderer
        .load(
            &fixture("a.flac"),
            facts(&fixture("a.flac")),
            &NO_META,
            0,
            3,
        )
        .unwrap();
    assert_eq!(
        renderer.progress(),
        Progress {
            span: 3,
            played: crate::Played::frames(0, renderer.rate()),
            waiting: false,
            starved: false,
            lost: None
        }
    );
    renderer.unload();
    assert_eq!(ended(&renderer.drain(), 3), Some((0, End::Replaced)));
}

#[test]
fn a_seek_to_the_end_of_a_track_or_past_it_reads_nothing_and_ends_it_as_its_audio_ran_out() {
    // Each fixture is 500 ms long: a seek bar dragged to its end asks for
    // 500, and a duration the library has wrong can ask for more.
    for name in ["a.flac", "a.mp3", "a.ogg", "a.wav", "a.aiff", "a.alac.m4a"] {
        for at in [500, 10_000] {
            let mut source = Source::open(&fixture(name), at)
                .unwrap_or_else(|error| panic!("{name} at {at}: {error}"));
            assert!(!source.next().unwrap(), "{name} at {at}");
            // Past the end, the whole track was once read for nothing.
            if at > 500 {
                assert_eq!(source.packets, 0, "{name} at {at}");
            }
        }
    }
    // Cut short, the file says it is longer than it is: a seek past the
    // cut is not to the end it says, and fails as any unreadable file does.
    let scratch = crate::testing::scratch();
    let cut = scratch.path().join("cut.flac");
    let whole = std::fs::read(fixture("a.flac")).unwrap();
    std::fs::write(&cut, &whole[..whole.len() - 800]).unwrap();
    assert_eq!(Source::open(&cut, 450).unwrap_err().reason, "unreadable");
    assert!(!Source::open(&cut, 500).unwrap().next().unwrap());
    let mut renderer = AudioRenderer::open(Output::Null { speed: 5 }).unwrap();
    let path = fixture("a.flac");
    renderer.load(&path, facts(&path), &NO_META, 0, 1).unwrap();
    renderer.play();
    heard(&renderer);
    renderer.seek(1, 500, 2).unwrap();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    assert_eq!(ended(&said, 2), Some((0, End::Drained)));
}

#[test]
fn a_seek_that_cannot_open_the_file_leaves_the_span_in_hand_playing_and_counted() {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("a.mp3");
    std::fs::copy(fixture("a.mp3"), &path).unwrap();
    let mut renderer = AudioRenderer::open(Output::Null { speed: 5 }).unwrap();
    renderer.load(&path, facts(&path), &NO_META, 0, 1).unwrap();
    renderer.play();
    heard(&renderer);
    // The file is emptied where it is: nothing can be opened at 400 ms.
    std::fs::File::create(&path).unwrap();
    assert!(renderer.seek(1, 400, 2).is_err());
    // The span in hand plays on, counted, to the end of what it had.
    let progress = renderer.progress();
    assert!(
        progress.span == 1 && progress.played.is_nonzero(),
        "{progress:?}"
    );
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    let (frames, end) = ended(&said, 1).unwrap();
    assert!(
        frames >= progress.played.count() && end != End::Replaced,
        "{said:?}"
    );
}

#[test]
fn a_file_is_played_only_while_it_is_the_one_the_library_read_and_a_seek_reads_that_file() {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("01.mp3");
    std::fs::copy(fixture("a.mp3"), &path).unwrap();
    let scanned = facts(&path);
    let mut renderer = AudioRenderer::open(Output::Null { speed: 5 }).unwrap();

    // Another file in its place, of another size: refused, as changed.
    let other = scratch.path().join("other.flac");
    std::fs::copy(fixture("b.flac"), &other).unwrap();
    let before = scratch.path().join("before.mp3");
    std::fs::rename(&path, &before).unwrap();
    std::fs::rename(&other, &path).unwrap();
    let refused = renderer.load(&path, scanned, &NO_META, 0, 1).unwrap_err();
    assert_eq!(refused.reason, "file_changed");
    std::fs::rename(&before, &path).unwrap();

    // Loaded, and then something else takes the path: a seek still reads
    // the file that was loaded, to its end.
    renderer.load(&path, scanned, &NO_META, 0, 2).unwrap();
    renderer.play();
    heard(&renderer);
    std::fs::rename(&path, &before).unwrap();
    std::fs::copy(fixture("not-audio.flac"), &path).unwrap();
    renderer.seek(2, 400, 3).unwrap();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 3).is_some());
    assert_eq!(ended(&said, 3), Some((4_800, End::Drained)));

    // Loaded, and then written to where it is: a seek is refused, and the
    // span in hand is still counted.
    renderer
        .load(&before, facts(&before), &NO_META, 0, 4)
        .unwrap();
    renderer.play();
    heard(&renderer);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&before)
        .and_then(|mut file| std::io::Write::write_all(&mut file, b"more"))
        .unwrap();
    assert_eq!(renderer.seek(4, 400, 5).unwrap_err().reason, "file_changed");
    assert!(renderer.progress().played.is_nonzero());
}

/// The tones of every fixture are mono at 16 kHz.
const STEREO_48K: OutputSpec = OutputSpec {
    rate: 48_000,
    channels: 2,
};

/// What a null output of `spec` was handed while the renderer played
/// `tracks` one after the other, each queued to join the one before it,
/// and each track's count.
fn played(spec: OutputSpec, gain: ReplayGain, tracks: &[&str]) -> (Vec<f32>, Vec<u64>) {
    let (mut renderer, tap) = AudioRenderer::tapped(spec, 50).unwrap();
    renderer.set_replay_gain(gain);
    let path = |at: usize| fixture(tracks[at]);
    renderer
        .load(&path(0), facts(&path(0)), &NO_META, 0, 1)
        .unwrap();
    let offer = |renderer: &mut AudioRenderer, at: usize| {
        if at < tracks.len() {
            let span = at as u64 + 1;
            let format = renderer.queue_next(&path(at), facts(&path(at)), &NO_META, span);
            assert!(format.unwrap().is_some(), "{} was not queued", tracks[at]);
        }
    };
    offer(&mut renderer, 1);
    renderer.play();
    let (mut said, mut counts) = (Vec::new(), Vec::new());
    for at in 0..tracks.len() {
        let span = at as u64 + 1;
        until(&mut renderer, &mut said, |said| ended(said, span).is_some());
        let (frames, end) = ended(&said, span).unwrap();
        counts.push(frames);
        if end != (End::Joined { next: span + 1 }) {
            break;
        }
        offer(&mut renderer, at + 2);
    }
    let samples = tap.lock().unwrap().clone();
    (samples, counts)
}
fn s16(name: &str) -> Vec<f32> {
    decoded_by_ffmpeg(name)
        .as_chunks::<2>()
        .0
        .iter()
        .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
        .collect()
}

fn f32le(name: &str) -> Vec<f32> {
    decoded_by_ffmpeg(name)
        .as_chunks::<4>()
        .0
        .iter()
        .map(|word| f32::from_le_bytes(*word))
        .collect()
}

/// The largest step from one sample to the next, in one channel.
fn largest_step(samples: &[f32], channels: usize) -> f32 {
    let one: Vec<f32> = samples.iter().step_by(channels).copied().collect();
    one.windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .fold(0.0, f32::max)
}

#[test]
fn with_gain_and_resampling_left_out_the_output_is_handed_the_decoded_samples_unchanged() {
    // The fixtures' own rate and channels, and a file with no ReplayGain
    // tags asked to play at its track gain: every step is left out, and
    // the null output is handed the reference decode, bit for bit, from
    // its first frame.
    let (samples, counts) = played(AS_IS, ReplayGain::Track, &["a.flac"]);
    assert_eq!(counts, [8000]);
    assert_eq!(samples, s16("a.flac.s16le"));
}

#[test]
fn a_gapless_pair_of_flacs_joins_to_the_frame_into_the_whole_tone() {
    let (samples, counts) = played(AS_IS, ReplayGain::Off, &["g1.flac", "g2.flac"]);
    // Each track counts its own frames, and the join is where the cut was.
    assert_eq!(counts, [7001, 8999]);
    assert_eq!(samples, s16("g.s16le"));
}

#[test]
fn a_gapless_pair_of_mp3s_has_the_encoders_delay_and_padding_trimmed_and_nothing_between() {
    let (samples, counts) = played(AS_IS, ReplayGain::Off, &["g1.mp3", "g2.mp3"]);
    assert_eq!(counts, [7001, 8999]);
    // As ffmpeg decodes each half, one straight after the other.
    let mut reference = f32le("g1.mp3.f32le");
    reference.extend(f32le("g2.mp3.f32le"));
    assert_eq!(samples.len(), reference.len());
    let worst = samples
        .iter()
        .zip(&reference)
        .map(|(sample, expected)| (sample - expected).abs())
        .fold(0.0_f32, f32::max);
    assert!(worst < 1e-4, "the decoders differ by {worst}");
}

/// `fades.mp3` as an encoder leaves it that writes no header: without the first
/// frame, which counts the others.
fn bare() -> Vec<u8> {
    std::fs::read(fixture("fades.mp3")).unwrap().split_off(180)
}

/// What the player makes of these bytes from `start_ms`, and how long it
/// expected them to be.
fn decoded_bytes(bytes: &[u8], start_ms: u64) -> (Vec<f32>, Option<u64>) {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("song.mp3");
    std::fs::write(&path, bytes).unwrap();
    let source = Source::open(&path, start_ms).unwrap();
    let expected = source.info.duration_ms;
    (decoded_source(source, AS_IS), expected)
}

fn close(samples: &[f32], reference: &[f32]) {
    assert_eq!(samples.len(), reference.len());
    let pairs = samples.iter().zip(reference);
    let worst = pairs.map(|(a, b)| (a - b).abs()).fold(0.0_f32, f32::max);
    assert!(worst < 2e-4, "the decoders differ by {worst}");
}

#[test]
fn mp3_with_no_header_plays_to_its_end() {
    let reference = s16("fades.bare.mp3.s16le");
    // Its first frames, louder than the rest, would give it 1,368 ms.
    let (samples, expected) = decoded_bytes(&bare(), 0);
    assert_eq!((samples.len(), expected), (1_584 * 16, None));
    close(&samples, &reference);
    // The first two frames after a seek lack those before them, as in any MP3.
    for start_ms in [300, 1_369, 1_500, 1_584, 60_000] {
        let rest = &samples[samples.len().min(start_ms as usize * 16)..];
        let (sought, _) = decoded_bytes(&bare(), start_ms);
        assert_eq!(sought.len(), rest.len(), "from {start_ms}");
        let settled = rest.len().min(2 * 576);
        assert!(sought[settled..] == rest[settled..], "from {start_ms}");
    }
    // Whatever tag is at its end is none of the song.
    let id3v1 = [&b"TAG"[..], &[b' '; 125]].concat();
    let (tagged, _) = decoded_bytes(&[bare(), id3v1].concat(), 0);
    assert!(tagged == samples);
    // Cut in the middle, it plays what there is.
    let (cut, _) = decoded_bytes(&bare()[..6_000], 0);
    assert!(!cut.is_empty() && samples.starts_with(&cut));
    // A header's name where no header is says nothing.
    let mut named = bare();
    named[13..17].copy_from_slice(b"Info");
    assert_eq!(decoded_bytes(&named, 0).0.len(), samples.len());
}

#[test]
fn mp3_whose_header_was_never_filled_in_plays_to_its_end() {
    let mut bytes = std::fs::read(fixture("fades.mp3")).unwrap();
    let whole = decoded_bytes(&bytes, 0).0;
    bytes[21..25].fill(0);
    let (samples, _) = decoded_bytes(&bytes, 0);
    assert!(samples.starts_with(&whole));
    for start_ms in [300, 1_369, 60_000] {
        let rest = &samples[samples.len().min(start_ms as usize * 16)..];
        assert!(decoded_bytes(&bytes, start_ms).0 == rest, "from {start_ms}");
    }
}

#[test]
fn mp3_whose_header_counts_its_frames_ends_where_that_says() {
    let whole = std::fs::read(fixture("fades.mp3")).unwrap();
    let (samples, expected) = decoded_bytes(&whole, 0);
    assert_eq!((samples.len(), expected), (24_000, Some(1_500)));
    // Frames after those it counts are not its own, whatever stands before the
    // header: nothing, zeros, two ID3 tags, or one with a footer.
    let more = &bare()[..3_000];
    let title = b"TIT2\0\0\0\x05\0\0\0Tone";
    let id3 = [&b"ID3\x04\0\0\0\0\0\x0f"[..], title].concat();
    let footed = [
        &b"ID3\x04\0\x10\0\0\0\x0f"[..],
        title,
        b"3DI\x04\0\x10\0\0\0\x0f",
    ];
    for before in [vec![], vec![0; 100], id3.repeat(2), footed.concat()] {
        let bytes = [&before[..], &whole, more].concat();
        assert!(decoded_bytes(&bytes, 0).0 == samples, "after {before:?}");
    }
    // Fraunhofer's header counts them in another place.
    let mut vbri = [&[0], &whole[..]].concat();
    vbri[5..181].fill(0);
    vbri[37..43].copy_from_slice(b"VBRI\0\x01");
    vbri[54] = 44;
    vbri.extend(&whole);
    let (counted, expected) = decoded_bytes(&vbri, 0);
    assert_eq!((counted.len(), expected), (25_344, Some(1_584)));
    // Nor where the count is all that can be read of it: LAME's part of a header
    // has a checksum, which is wrong here.
    let mut plain = whole;
    let encoder = plain.windows(4).position(|word| word == b"Lavc").unwrap();
    plain[encoder..encoder + 4].copy_from_slice(b"LAME");
    let (samples, expected) = decoded_bytes(&plain, 0);
    assert_eq!((samples.len(), expected), (25_344, Some(1_584)));
    assert!(decoded_bytes(&[&plain[..], more].concat(), 0).0 == samples);
}

#[test]
fn mp3_with_no_header_joins_the_song_after_it_with_nothing_between() {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("bare.mp3");
    std::fs::write(&path, bare()).unwrap();
    let tracks = [path.to_str().unwrap(), "g1.flac"];
    let (samples, counts) = played(AS_IS, ReplayGain::Off, &tracks);
    assert_eq!(counts, [25_344, 7_001]);
    let (song, next) = samples.split_at(25_344);
    assert!(song == decoded_bytes(&bare(), 0).0);
    assert_eq!(next, &s16("g.s16le")[..7_001]);
}

const OPUS_MONO: OutputSpec = OutputSpec {
    rate: 48_000,
    channels: 1,
};

#[test]
fn opus_plays_at_48_khz_with_pre_skip_and_padding_removed() {
    // a.opus is the 500 ms, 440 Hz fixture encoded from 16 kHz input.
    let source = Source::open(&fixture("a.opus"), 0).unwrap();
    assert_eq!(source.spec(), (48_000, 1));
    assert_eq!(source.info.codec, "opus");
    assert_eq!(source.info.duration_ms, Some(500));
    let whole = decoded("a.opus", 0, OPUS_MONO);
    assert_eq!(whole.len(), 24_000);
    // Compare phase as well as length: moving 312 frames from one end to
    // the other would leave the same number of samples.
    let error = whole[480..23_520]
        .iter()
        .enumerate()
        .map(|(i, sample)| {
            let phase = (i + 480) as f32 * 440.0 * std::f32::consts::TAU / 48_000.0;
            (sample - 0.125 * phase.sin()).powi(2)
        })
        .sum::<f32>()
        / 23_040.0;
    assert!(error.sqrt() < 0.025, "RMS error {}", error.sqrt());

    let (joined, frames) = played(OPUS_MONO, ReplayGain::Off, &["a.opus", "a.opus"]);
    assert_eq!(frames, [24_000, 24_000]);
    assert_eq!(joined, [whole.as_slice(), whole.as_slice()].concat());
}

#[test]
fn an_opus_seek_plays_the_audible_suffix() {
    let whole = decoded("a.opus", 0, OPUS_MONO);
    for ms in [1, 79, 80, 247, 499, 500, 501] {
        let played = decoded("a.opus", ms, OPUS_MONO);
        let expected = &whole[(ms as usize * 48).min(whole.len())..];
        assert_eq!(played.len(), expected.len(), "{ms} ms");
        let error = played
            .iter()
            .zip(expected)
            .map(|(a, b)| (a - b).abs())
            .fold(0.0, f32::max);
        assert!(error < 0.015, "{ms} ms: peak difference {error}");
    }
}

#[test]
fn seeking_into_the_final_page_of_a_longer_opus_file_keeps_both_stereo_channels_in_time() {
    // libopus lowdelay encode: 32 s of silence, then 1.437 s of 440 Hz
    // on the left and 660 Hz on the right. The final page has padding.
    let path = Path::new("src/audio/seek.opus");
    let source = Source::open(path, 0).unwrap();
    assert_eq!(source.info.duration_ms, Some(33_437));
    assert_eq!(source.spec(), (48_000, 2));
    let whole = decoded_source(source, STEREO_48K);
    let from = 33_213;
    let suffix = decoded_source(Source::open(path, from).unwrap(), STEREO_48K);
    assert_eq!(suffix.len(), (33_437 - from as usize) * 48 * 2);
    let expected = &whole[from as usize * 48 * 2..];
    let peak_error = suffix
        .iter()
        .zip(expected)
        .map(|(a, b)| (a - b).abs())
        .fold(0.0, f32::max);
    assert!(peak(&suffix) > 0.1);
    assert!(peak_error < 0.002, "peak difference {peak_error}");
}

#[test]
fn opus_header_gain_applies_with_replaygain_on_or_off() {
    // Remux of a.opus with ffmpeg -c:a copy -bsf:a opus_metadata=gain=-1536
    // and comments REPLAYGAIN_TRACK_GAIN="-3.00 dB", R128_ALBUM_GAIN=-2304.
    let path = fixture("gain.opus");
    let reference = decoded("a.opus", 0, OPUS_MONO);
    for (mode, db) in [
        (ReplayGain::Off, -6.0),
        (ReplayGain::Track, -9.0),
        (ReplayGain::Album, -10.0),
    ] {
        let mut source = Source::open(&path, 0).unwrap();
        source.set_replay_gain(mode);
        let mut samples = Vec::new();
        decode::run(source, OPUS_MONO, &AtomicBool::new(false), &mut |frames| {
            samples.extend_from_slice(frames);
            true
        })
        .unwrap();
        let factor = 10_f32.powf(db / 20.0);
        assert_eq!(samples.len(), reference.len());
        assert!(
            samples
                .iter()
                .zip(&reference)
                .all(|(actual, original)| (actual - original * factor).abs() < 0.0001)
        );
    }
}

#[test]
fn a_gapless_pair_of_vorbis_files_joins_with_no_step_at_the_join() {
    let (samples, counts) = played(AS_IS, ReplayGain::Off, &["g1.ogg", "g2.ogg"]);
    assert_eq!(counts, [7001, 8999]);
    // A 440 Hz tone at 1/8 of full scale moves at most 0.022 from one
    // sample to the next at 16 kHz. A gap, or a sample lost or doubled at
    // the join, would be a step several times that.
    let around = &samples[6900..7100];
    let step = largest_step(around, 1);
    assert!(step < 0.03, "a step of {step} at the join");
}

#[test]
fn a_gapless_pair_resampled_goes_through_one_resampler_and_stays_as_loud_across_the_join() {
    let (samples, counts) = played(STEREO_48K, ReplayGain::Off, &["g1.flac", "g2.flac"]);
    // 7001 frames at 16 kHz are 21,003 at 48 kHz, and the whole is one
    // second.
    assert_eq!(counts, [21_003, 26_997]);
    assert_eq!(samples.len(), 48_000 * 2);
    // Two resamplers, one ending and one starting, would fade out and in
    // at the join; one keeps the tone as smooth there as anywhere.
    let middle = &samples[2 * 2400..2 * 45_600];
    assert!(largest_step(middle, 2) < 0.0075);
    let windows = loudness(&samples, 2, 48_000);
    let steady = &windows[5..95];
    let (quietest, loudest) = steady.iter().fold((f32::MAX, 0.0_f32), |(low, high), rms| {
        (low.min(*rms), high.max(*rms))
    });
    assert!(quietest > 0.98 * loudest, "{quietest} to {loudest}");
}

#[test]
fn a_joined_track_that_cannot_be_read_lets_the_one_before_end_whole_and_then_fails() {
    // Resampled, the join's marker lies past what the shared resampler has
    // handed on: the track before must still be heard to it.
    let scratch = crate::testing::scratch();
    let broken = scratch.path().join("unreadable-g2.flac");
    std::fs::copy(fixture("g2.flac"), &broken).unwrap();
    let (mut renderer, tap) = AudioRenderer::tapped(STEREO_48K, 50).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    let queued = renderer
        .queue_next(&broken, facts(&broken), &NO_META, 2)
        .unwrap();
    assert!(queued.is_some());
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    assert_eq!(ended(&said, 1), Some((21_003, End::Joined { next: 2 })));
    assert!(
        matches!(ended(&said, 2), Some((_, End::Failed(_)))),
        "{said:?}"
    );
    assert_eq!(tap.lock().unwrap().len(), 21_003 * 2);
}

#[test]
fn a_track_offered_once_the_decoder_has_finished_is_refused_and_the_one_in_hand_ends_whole() {
    let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 1).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    renderer.play();
    // The whole first track fits in the ring: its decoder has finished,
    // and the next is loaded once its audio runs out.
    heard(&renderer);
    until_handoff(&renderer, "finished", |slot| slot.closed);
    let next = fixture("g2.flac");
    assert!(
        renderer
            .queue_next(&next, facts(&next), &NO_META, 2)
            .unwrap()
            .is_none()
    );
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    assert_eq!(ended(&said, 1), Some((7001, End::Drained)));
    assert_eq!(tap.lock().unwrap().len(), 7001);
}

/// Writes a WAV of `frames` frames of a tone, mono at 16 kHz.
fn short_wav(path: &Path, frames: u32) {
    let samples = (0..frames).map(|at| (f64::from(at) * 0.17).sin() * 4096.0);
    wav(
        path,
        16_000,
        1,
        samples
            .map(|sample| sample as i16)
            .flat_map(i16::to_le_bytes),
    );
}

/// Writes a mono WAV said to be at `rate`, of 16-bit samples (`format`
/// 1) or 32-bit floats (`format` 3), from their bytes.
fn wav(path: &Path, rate: u32, format: u16, data: impl Iterator<Item = u8>) {
    let data: Vec<u8> = data.collect();
    let width: u16 = if format == 3 { 4 } else { 2 };
    let length = u32::try_from(data.len()).unwrap();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + length).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    bytes.extend_from_slice(&format.to_le_bytes());
    bytes.extend_from_slice(&1_u16.to_le_bytes());
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&rate.wrapping_mul(u32::from(width)).to_le_bytes());
    bytes.extend_from_slice(&width.to_le_bytes());
    bytes.extend_from_slice(&(width * 8).to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&length.to_le_bytes());
    bytes.extend_from_slice(&data);
    std::fs::write(path, bytes).unwrap();
}

#[test]
fn a_track_shorter_than_the_rings_low_water_still_joins_when_the_next_is_queued_before_play() {
    let scratch = crate::testing::scratch();
    let short = scratch.path().join("short.wav");
    short_wav(&short, 1280);
    let (mut renderer, _) = AudioRenderer::tapped(AS_IS, 50).unwrap();
    renderer
        .load(&short, facts(&short), &NO_META, 0, 1)
        .unwrap();
    // Loaded and not yet playing: its decoder has not started, so it cannot
    // give up on a next track before any of it has been heard.
    assert!(
        unstarted(&renderer),
        "a track loaded paused is not yet decoded"
    );
    let next = fixture("g2.flac");
    assert!(
        renderer
            .queue_next(&next, facts(&next), &NO_META, 2)
            .unwrap()
            .is_some()
    );
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    assert_eq!(ended(&said, 1), Some((1280, End::Joined { next: 2 })));
}

#[test]
fn every_format_the_player_reads_plays_through_the_pipeline_to_its_length() {
    // In their own containers, and ALAC in MP4. AAC in MP4 plays with its
    // encoder's priming and padding, which Symphonia does not trim ("Audio
    // pipeline" in docs/internals/playback.md): 1024 frames before and 192
    // after the 8000 of the tone.
    for (name, frames) in [
        ("a.flac", 8000),
        ("a.mp3", 8000),
        ("a.opus", 8000),
        ("a.ogg", 8000),
        ("a.wav", 8000),
        ("a.aiff", 8000),
        ("a.alac.m4a", 8000),
        ("a.m4a", 9216),
    ] {
        let (samples, counts) = played(AS_IS, ReplayGain::Off, &[name]);
        assert_eq!(counts, [frames], "{name}");
        assert_eq!(samples.len(), frames as usize, "{name}");
    }
    // The lossless ones are the FLAC's samples exactly.
    let flac = s16("a.flac.s16le");
    for name in ["a.wav", "a.aiff", "a.alac.m4a"] {
        assert_eq!(played(AS_IS, ReplayGain::Off, &[name]).0, flac, "{name}");
    }
}

#[test]
fn a_file_that_says_it_is_at_a_rate_no_audio_is_recorded_at_is_refused() {
    let scratch = crate::testing::scratch();
    let silence = |frames: usize| std::iter::repeat_n(0_u8, frames * 2);
    // Each would take the resampler an age, or more memory than there is.
    for rate in [1, 7, 900, 1_000_000, 100_000_007] {
        let path = scratch.path().join(format!("{rate}.wav"));
        wav(&path, rate, 1, silence(64));
        let refused = Source::open(&path, 0).unwrap_err();
        assert_eq!(refused.reason, "unsupported_format", "{rate} Hz");
    }
    for rate in [8_000, 11_025, 44_100, 192_000, 768_000] {
        let path = scratch.path().join(format!("{rate}.wav"));
        wav(&path, rate, 1, silence(64));
        assert_eq!(
            Source::open(&path, 0).unwrap().spec(),
            (rate, 1),
            "{rate} Hz"
        );
    }
}

#[test]
fn a_sample_that_is_not_a_number_is_silence_and_one_far_past_full_scale_cannot_stop_the_track() {
    let scratch = crate::testing::scratch();
    let path = scratch.path().join("float.wav");
    let mut samples: Vec<f32> = (0..8000)
        .map(|at| (at as f32 * 0.17).sin() * 0.25)
        .collect();
    samples[100] = f32::NAN;
    samples[4000] = f32::INFINITY;
    samples[6000] = f32::NEG_INFINITY;
    // As large as a float holds: the resampler's sums would overflow.
    samples[1000..3048].fill(f32::MAX);
    wav(
        &path,
        16_000,
        3,
        samples.iter().flat_map(|sample| sample.to_le_bytes()),
    );
    // As it is, and resampled, which either would stop.
    for (spec, frames) in [(AS_IS, 8000), (STEREO_48K, 24_000)] {
        let (mut renderer, tap) = AudioRenderer::tapped(spec, 50).unwrap();
        renderer.load(&path, facts(&path), &NO_META, 0, 1).unwrap();
        renderer.play();
        let mut said = Vec::new();
        until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
        assert_eq!(ended(&said, 1), Some((frames, End::Drained)), "{spec:?}");
        let heard = tap.lock().unwrap();
        assert!(heard.iter().all(|sample| sample.is_finite()), "{spec:?}");
        if spec == AS_IS {
            assert_eq!(heard[100], 0.0);
            assert_eq!(heard[4000], 0.0);
            assert_eq!(heard[99], samples[99]);
            assert_eq!(heard[1000], 1.0);
        }
    }
}

#[test]
fn replay_gain_tags_are_read_from_vorbis_comments_and_id3() {
    for name in ["rg.flac", "rg.mp3"] {
        let tags = Source::open(&fixture(name), 0).unwrap().tags;
        assert_eq!(tags.track.gain_db, Some(-6.02), "{name}");
        assert_eq!(tags.track.peak, Some(0.125), "{name}");
        assert_eq!(tags.album.gain_db, Some(20.0), "{name}");
        assert_eq!(tags.album.peak, Some(0.125), "{name}");
    }
    assert_eq!(
        Source::open(&fixture("a.flac"), 0).unwrap().tags,
        decode::GainTags::default()
    );
}

/// A copy of a fixture with an APEv2 tag of `items` after its audio, with
/// a header and a footer, as mp3gain and foobar2000 write one.
fn with_ape_tag(name: &str, to: &Path, items: &[(&str, &str)]) {
    let mut body = Vec::new();
    for (key, value) in items {
        body.extend_from_slice(&u32::try_from(value.len()).unwrap().to_le_bytes());
        body.extend_from_slice(&0_u32.to_le_bytes());
        body.extend_from_slice(key.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
    }
    let size = u32::try_from(body.len() + 32).unwrap();
    let count = u32::try_from(items.len()).unwrap();
    let block = |flags: u32| {
        let mut block = b"APETAGEX".to_vec();
        for word in [2000, size, count, flags] {
            block.extend_from_slice(&u32::to_le_bytes(word));
        }
        block.extend_from_slice(&[0; 8]);
        block
    };
    let mut bytes = std::fs::read(fixture(name)).unwrap();
    // The header says it is one, and both say there is a header.
    bytes.extend(block(0xA000_0000));
    bytes.extend(body);
    bytes.extend(block(0x8000_0000));
    std::fs::write(to, bytes).unwrap();
}

#[test]
fn replay_gain_in_an_ape_tag_after_the_audio_is_applied_and_the_tag_is_not_played() {
    let scratch = crate::testing::scratch();
    let untouched = peak(&s16("a.flac.s16le"));
    for name in ["a.mp3", "a.flac"] {
        let path = scratch.path().join(name);
        let items = [
            ("REPLAYGAIN_TRACK_GAIN", "-6.02 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.125"),
        ];
        with_ape_tag(name, &path, &items);
        let tags = Source::open(&path, 0).unwrap().tags;
        assert_eq!(tags.track.gain_db, Some(-6.02), "{name}");
        assert_eq!(tags.track.peak, Some(0.125), "{name}");
        let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 50).unwrap();
        renderer.set_replay_gain(ReplayGain::Track);
        renderer.load(&path, facts(&path), &NO_META, 0, 1).unwrap();
        renderer.play();
        let mut said = Vec::new();
        until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
        assert_eq!(ended(&said, 1), Some((8000, End::Drained)), "{name}");
        let heard = tap.lock().unwrap();
        assert_eq!(heard.len(), 8000, "{name}");
        let level = peak(&heard) / untouched;
        assert!((level - 0.5).abs() < 0.03, "{name}: {level}");
    }
}

#[test]
fn a_gain_tagged_before_the_audio_is_the_one_applied_whatever_a_tag_after_it_says() {
    let scratch = crate::testing::scratch();
    for name in ["rg.flac", "rg.mp3"] {
        let path = scratch.path().join(name);
        with_ape_tag(name, &path, &[("REPLAYGAIN_TRACK_GAIN", "-30 dB")]);
        let tags = Source::open(&path, 0).unwrap().tags;
        assert_eq!(tags.track.gain_db, Some(-6.02), "{name}");
        assert_eq!(tags.album.gain_db, Some(20.0), "{name}");
    }
    // A gain and its peak are measured together: a peak with no gain
    // before the audio is not paired with a gain after it.
    let path = scratch.path().join("peak-only.flac");
    with_ape_tag("rg.flac", &path, &[("REPLAYGAIN_TRACK_GAIN", "+20 dB")]);
    let mut bytes = std::fs::read(&path).unwrap();
    let key = b"REPLAYGAIN_TRACK_GAIN";
    let at = bytes
        .windows(key.len())
        .position(|word| word == key)
        .unwrap();
    bytes[at] = b'X';
    std::fs::write(&path, bytes).unwrap();
    let tags = Source::open(&path, 0).unwrap().tags;
    assert_eq!(
        tags.track,
        decode::GainTag {
            gain_db: Some(20.0),
            peak: None
        }
    );
}

#[test]
fn a_gain_is_held_under_full_scale_by_its_peak_and_never_raised_with_none() {
    let tag = |gain_db, peak| decode::GainTag {
        gain_db: Some(gain_db),
        peak,
    };
    let tags = decode::GainTags {
        track: tag(-6.0, Some(0.5)),
        album: tag(12.0, Some(0.5)),
    };
    assert_eq!(ReplayGain::Off.select(tags).factor(), 1.0);
    assert!((ReplayGain::Track.select(tags).factor() - 0.501).abs() < 0.001);
    // Twelve decibels would take a peak of one half to two: it is held to a
    // decibel under full scale.
    assert!((ReplayGain::Album.select(tags).factor() - 1.782).abs() < 0.001);
    let no_peak = decode::GainTags {
        track: tag(6.0, None),
        album: decode::GainTag::default(),
    };
    assert_eq!(ReplayGain::Track.select(no_peak).factor(), 1.0);
    // An album with no album gain plays at its track's.
    assert_eq!(ReplayGain::Album.select(no_peak).factor(), 1.0);
    let quieter = decode::GainTags {
        track: tag(-20.0, None),
        album: decode::GainTag::default(),
    };
    assert!((ReplayGain::Album.select(quieter).factor() - 0.1).abs() < 1e-6);
    // Tags that would take the gain past what a float holds leave the
    // track as it is.
    let absurd = decode::GainTags {
        track: tag(800.0, Some(1e-40)),
        album: decode::GainTag::default(),
    };
    assert_eq!(ReplayGain::Track.select(absurd).factor(), 1.0);
}

fn peak(samples: &[f32]) -> f32 {
    samples
        .iter()
        .fold(0.0, |peak, sample| peak.max(sample.abs()))
}

#[test]
fn an_album_and_a_mix_both_play_at_the_tagged_level_and_neither_clips() {
    let untouched = peak(&s16("a.flac.s16le"));
    for name in ["rg.flac", "rg.mp3"] {
        // A mix plays each track at its own gain: about half as loud.
        let (track, _) = played(STEREO_48K, ReplayGain::Track, &[name]);
        let level = peak(&track) / untouched;
        assert!((level - 0.5).abs() < 0.03, "{name}: {level}");
        // The album's gain would take it to 1.25, which the peak holds to
        // a decibel under full scale, and no resampled sample goes over.
        let (album, _) = played(STEREO_48K, ReplayGain::Album, &[name]);
        let loudest = peak(&album);
        assert!(loudest <= 0.9, "{name}: {loudest}");
        assert!(loudest > 0.85, "{name}: {loudest}");
    }
}

#[test]
fn a_square_wave_played_at_its_album_gain_and_resampled_never_goes_over_full_scale() {
    // Its tagged peak is its true sample peak, and the gain is held to it,
    // but resampled its corners ring above it.
    let (album, _) = played(STEREO_48K, ReplayGain::Album, &["square.flac"]);
    let loudest = peak(&album);
    assert!(loudest <= 1.0, "{loudest}");
    assert!(loudest > 0.8, "{loudest}");
}

#[test]
fn the_volume_scales_what_is_handed_to_the_output_from_the_first_frame() {
    for curve in [super::VolumeCurve::Cubic, super::VolumeCurve::Log] {
        let (mut renderer, tap) = AudioRenderer::tapped_with_curve(AS_IS, 50, curve).unwrap();
        renderer.set_volume(0.5);
        renderer
            .load(
                &fixture("a.flac"),
                facts(&fixture("a.flac")),
                &NO_META,
                0,
                1,
            )
            .unwrap();
        renderer.play();
        until(&mut renderer, &mut Vec::new(), |said| {
            ended(said, 1).is_some()
        });
        let gain = curve.gain(0.5);
        let scaled: Vec<f32> = s16("a.flac.s16le").iter().map(|s| s * gain).collect();
        assert_eq!(*tap.lock().unwrap(), scaled, "{curve:?}");
    }
}

#[test]
fn on_demand_keeps_its_volume_curve_when_opened_and_reopened() {
    let track = fixture("a.flac");
    let mut renderer = super::LocalAudioBackend::new(Output::Null { speed: 50 })
        .with_volume_curve(super::VolumeCurve::Log);
    renderer
        .load(&track, facts(&track), &NO_META, 0, 1)
        .unwrap();
    assert_eq!(
        renderer.opened.as_ref().unwrap().volume_curve,
        super::VolumeCurve::Log
    );
    assert!(renderer.close());
    assert!(renderer.opened.is_none());
    renderer
        .load(&track, facts(&track), &NO_META, 0, 2)
        .unwrap();
    assert_eq!(
        renderer.opened.as_ref().unwrap().volume_curve,
        super::VolumeCurve::Log
    );
}

#[test]
fn a_queued_track_let_go_in_time_is_not_played_and_the_first_ends_as_any_track_does() {
    let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 50).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    let next = |name: &str| fixture(name);
    let queued = renderer.queue_next(&next("g2.flac"), facts(&next("g2.flac")), &NO_META, 2);
    assert!(queued.unwrap().is_some());
    // Only one is queued at a time.
    let another = renderer.queue_next(&next("b.flac"), facts(&next("b.flac")), &NO_META, 3);
    assert!(another.unwrap().is_none());
    // Paused, the decoder has not reached the end of the first.
    assert!(renderer.cancel_next());
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    // The one let go ends, never heard, and the first ends whole.
    assert_eq!(ended(&said, 2), Some((0, End::Replaced)));
    assert_eq!(ended(&said, 1), Some((7001, End::Drained)));
    assert_eq!(tap.lock().unwrap().len(), 7001);
}

#[test]
fn a_track_the_decoder_has_taken_is_let_go_until_the_output_reaches_it_and_never_heard() {
    // The output is held 10 ms in, so that it is still on the first however
    // long the test takes to look.
    let (mut renderer, tap, hold) = AudioRenderer::held(AS_IS, 1, 160).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    let next = fixture("g2.flac");
    renderer
        .queue_next(&next, facts(&next), &NO_META, 2)
        .unwrap();
    renderer.play();
    // The first fits in the ring: its decoder has taken the next, and the
    // output is still on the first.
    heard(&renderer);
    until_handoff(&renderer, "took the next", |slot| slot.next.is_none());
    assert_eq!(renderer.progress().span, 1);
    assert!(renderer.cancel_next());
    // Nothing more joins that ring: what follows loads once it ends.
    let other = fixture("b.flac");
    assert!(
        renderer
            .queue_next(&other, facts(&other), &NO_META, 3)
            .unwrap()
            .is_none()
    );
    hold.let_go();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    // The first ends whole, where it would have; the second is never heard.
    assert_eq!(ended(&said, 1), Some((7001, End::Drained)));
    assert_eq!(ended(&said, 2), Some((0, End::Replaced)));
    assert!(
        !said
            .iter()
            .any(|event| matches!(event, Event::Began { span: 2, .. }))
    );
    assert_eq!(tap.lock().unwrap().len(), 7001);
    renderer.unload();
    assert!(renderer.drain().is_empty());
}

#[test]
fn a_seek_plays_the_track_it_names_even_once_the_output_has_run_on_into_the_next() {
    let first_frames = 7001;
    // Hold the output after it has played at least 10 ms of the next track.
    let (mut renderer, _, hold) = AudioRenderer::held(AS_IS, 50, first_frames + 160).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    let next = fixture("g2.flac");
    assert!(
        renderer
            .queue_next(&next, facts(&next), &NO_META, 2)
            .unwrap()
            .is_some()
    );
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| {
        hold.waiting().is_some()
            && said
                .iter()
                .any(|event| matches!(event, Event::Began { span: 2, .. }))
    });
    assert_eq!(
        ended(&said, 1),
        Some((first_frames, End::Joined { next: 2 }))
    );

    // Queue the pause before letting the output take messages again, so
    // the second track cannot finish while the seek is being prepared.
    renderer.pause();
    hold.let_go();
    renderer.seek(1, 400, 3).unwrap();
    renderer.play();
    until(&mut renderer, &mut said, |said| ended(said, 3).is_some());
    assert!(
        matches!(ended(&said, 2), Some((_, End::Replaced))),
        "{said:?}"
    );
    // From 400 ms of the first track to its end: 37 ms at 16 kHz.
    assert_eq!(ended(&said, 3), Some((first_frames - 6400, End::Drained)));
}

#[test]
fn two_ten_ms_tracks_resampled_join_and_end_whole() {
    let scratch = crate::testing::scratch();
    let (a, b) = (scratch.path().join("a.wav"), scratch.path().join("b.wav"));
    short_wav(&a, 160);
    short_wav(&b, 160);
    let (mut renderer, _) = AudioRenderer::tapped(STEREO_48K, 1).unwrap();
    renderer.load(&a, facts(&a), &NO_META, 0, 1).unwrap();
    assert!(
        renderer
            .queue_next(&b, facts(&b), &NO_META, 2)
            .unwrap()
            .is_some()
    );
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    assert_eq!(ended(&said, 1), Some((480, End::Joined { next: 2 })));
    assert_eq!(ended(&said, 2), Some((480, End::Drained)));
}

#[test]
fn half_a_second_then_ten_ms_resampled_reach_the_join_and_both_end_whole() {
    let scratch = crate::testing::scratch();
    let b = scratch.path().join("b.wav");
    short_wav(&b, 160);
    let (mut renderer, _) = AudioRenderer::tapped(STEREO_48K, 1).unwrap();
    renderer
        .load(
            &fixture("a.flac"),
            facts(&fixture("a.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    assert!(
        renderer
            .queue_next(&b, facts(&b), &NO_META, 2)
            .unwrap()
            .is_some()
    );
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    assert_eq!(ended(&said, 1), Some((24_000, End::Joined { next: 2 })));
    assert_eq!(ended(&said, 2), Some((480, End::Drained)));
}

#[test]
fn a_next_offered_once_the_decoder_has_read_past_a_short_joined_track_is_refused_and_it_ends_whole()
{
    let scratch = crate::testing::scratch();
    let b = scratch.path().join("b.wav");
    short_wav(&b, 160);
    let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 1).unwrap();
    renderer
        .load(
            &fixture("a.flac"),
            facts(&fixture("a.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    assert!(
        renderer
            .queue_next(&b, facts(&b), &NO_META, 2)
            .unwrap()
            .is_some()
    );
    renderer.play();
    let mut said = Vec::new();
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    // No join is promised after a track shorter than the ring: it loads
    // once the short one's audio runs out.
    let next = fixture("g2.flac");
    assert!(
        renderer
            .queue_next(&next, facts(&next), &NO_META, 3)
            .unwrap()
            .is_none()
    );
    until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    assert_eq!(ended(&said, 2), Some((160, End::Drained)));
    assert_eq!(tap.lock().unwrap().len(), 8000 + 160);
}

#[test]
fn no_mix_of_short_tracks_nexts_pauses_and_seeks_leaves_a_span_without_an_end_or_its_count() {
    use crate::testing::Draws;
    // From one frame to 600 ms, at 16 kHz.
    let lengths = [1_u32, 16, 160, 800, 1600, 4000, 9600];
    let scratch = crate::testing::scratch();
    let paths: Vec<PathBuf> = lengths
        .iter()
        .map(|frames| {
            let path = scratch.path().join(format!("{frames}.wav"));
            short_wav(&path, *frames);
            path
        })
        .collect();
    for seed in 1..=40 {
        let mut draws = Draws::seeded(seed);
        let spec = if draws.below(2) == 0 {
            AS_IS
        } else {
            STEREO_48K
        };
        let per_frame = u64::from(spec.rate / 16_000);
        let (mut renderer, _) = AudioRenderer::tapped(spec, 20).unwrap();
        let queue: Vec<usize> = (0..6)
            .map(|_| usize::try_from(draws.below(7)).unwrap())
            .collect();
        let path = |at: usize| &paths[queue[at]];
        let whole = |at: usize| u64::from(lengths[queue[at]]) * per_frame;
        // What each span is to count when it ends by itself.
        let mut expected = std::collections::HashMap::new();
        // Every span the renderer took, and the last number given.
        let (mut given, mut span) = (vec![1], 1);
        let (mut at, mut current, mut playing) = (0, span, true);
        expected.insert(current, whole(0));
        renderer
            .load(path(0), facts(path(0)), &NO_META, 0, current)
            .unwrap();
        // Often as the player does: the next as soon as a track is in hand.
        let offer = |renderer: &mut AudioRenderer,
                     at: usize,
                     span: &mut u64,
                     given: &mut Vec<u64>,
                     draws: &mut Draws| {
            if at + 1 < queue.len() && draws.below(3) > 0 {
                *span += 1;
                let next = path(at + 1);
                if renderer
                    .queue_next(next, facts(next), &NO_META, *span)
                    .unwrap()
                    .is_some()
                {
                    given.push(*span);
                    return Some(*span);
                }
            }
            None
        };
        let mut queued = offer(&mut renderer, at, &mut span, &mut given, &mut draws);
        if let Some(queued) = queued {
            expected.insert(queued, whole(1));
        }
        renderer.play();
        let (mut meddling, mut alone) = (draws.below(8), None::<Instant>);
        let mut said = Vec::new();
        loop {
            let seen = said.len();
            said.extend(renderer.drain());
            let mut moved = false;
            for event in said.get(seen..).unwrap_or_default().to_vec() {
                let Event::Ended {
                    span: ended,
                    played,
                    end,
                    ..
                } = event
                else {
                    continue;
                };
                let frames = played.count();
                assert!(!matches!(end, End::Failed(_)), "seed {seed}: {end:?}");
                if ended != current || end == End::Replaced {
                    continue;
                }
                assert_eq!(
                    frames, expected[&ended],
                    "seed {seed}: span {ended} of {queue:?}"
                );
                at += 1;
                moved = true;
                match end {
                    End::Joined { next } => {
                        assert_eq!(
                            Some(next),
                            queued,
                            "seed {seed}: joined what was not queued"
                        );
                        current = next;
                    }
                    _ => {
                        assert_eq!(queued, None, "seed {seed}: ended alone with a next queued");
                        if at == queue.len() {
                            break;
                        }
                        span += 1;
                        (current, playing) = (span, true);
                        given.push(current);
                        expected.insert(current, whole(at));
                        renderer
                            .load(path(at), facts(path(at)), &NO_META, 0, current)
                            .unwrap();
                        renderer.play();
                    }
                }
                queued = offer(&mut renderer, at, &mut span, &mut given, &mut draws);
                if let Some(queued) = queued {
                    expected.insert(queued, whole(at + 1));
                }
            }
            if at == queue.len() {
                break;
            }
            if moved {
                (meddling, alone) = (draws.below(8), None);
                continue;
            }
            if meddling == 0 {
                if !playing {
                    renderer.play();
                    playing = true;
                }
                let since = *alone.get_or_insert_with(Instant::now);
                // Liveness only: a span left alone ends. A slow machine
                // gets ten seconds; one that never ends fails all the same.
                assert!(
                    since.elapsed() < Duration::from_secs(10),
                    "seed {seed}: span {current} of {queue:?}, left alone, has no end: {said:?}"
                );
                #[expect(clippy::disallowed_methods, reason = "test pacing")]
                // sleep: between looks; the liveness bound above ends them.
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            meddling -= 1;
            match draws.below(10) {
                0 if playing => {
                    renderer.pause();
                    playing = false;
                }
                0 => {
                    renderer.play();
                    playing = true;
                }
                1 => {
                    let to = draws.below(u64::from(lengths[queue[at]]) / 16 + 2);
                    span += 1;
                    renderer.seek(current, to, span).unwrap();
                    current = span;
                    given.push(current);
                    queued = None;
                    let rest = u64::from(lengths[queue[at]]).saturating_sub(to * 16);
                    expected.insert(current, rest * per_frame);
                }
                2 | 3 if queued.is_none() => {
                    queued = offer(&mut renderer, at, &mut span, &mut given, &mut draws);
                    if let Some(queued) = queued {
                        expected.insert(queued, whole(at + 1));
                    }
                }
                4 if queued.is_some() => {
                    if renderer.cancel_next() {
                        queued = None;
                    }
                }
                _ => {
                    #[expect(clippy::disallowed_methods, reason = "test pacing")]
                    // sleep: a moment drawn from the seed, so that what the
                    // test does lands at varied points of what plays.
                    std::thread::sleep(Duration::from_millis(draws.below(5)));
                }
            }
        }
        // Every span ended once.
        renderer.unload();
        said.extend(renderer.drain());
        let mut ends: Vec<u64> = said
            .iter()
            .filter_map(|event| match event {
                Event::Ended { span, .. } => Some(*span),
                _ => None,
            })
            .collect();
        ends.sort_unstable();
        assert_eq!(ends, given, "seed {seed}");
    }
}

/// The player over a renderer, with an album of tone WAVs of a few seconds
/// in a library that has read them as they are.
struct Pipeline {
    _scratch: tempfile::TempDir,
    root: PathBuf,
    album: Vec<crate::tests::Track>,
    server: crate::ServerStore,
    library: crate::LibraryStore,
    player: crate::Player,
    appearances: Vec<crate::Id>,
    commands: u8,
}

impl Pipeline {
    fn new(lengths_ms: &[i64], renderer: Box<dyn Renderer>) -> Self {
        Self::closing_after(lengths_ms, renderer, crate::CLOSE_OUTPUT_AFTER_MS)
    }

    /// As [`new`](Self::new), with the player closing the output once it
    /// has wanted no sound for `close_output_after_ms`.
    fn closing_after(
        lengths_ms: &[i64],
        renderer: Box<dyn Renderer>,
        close_output_after_ms: i64,
    ) -> Self {
        use std::sync::Arc;

        use crate::SystemTimekeeper;
        use crate::player::{Player, PlayerSetup};
        use crate::tests::{Track, catalog};
        use ritornel_store::{LibraryStore, OsEntropy, ServerStore, SystemClock, WriteRequest};
        const FILES: [&str; 3] = ["Album/01.wav", "Album/02.wav", "Album/03.wav"];
        let album: Vec<Track> = lengths_ms
            .iter()
            .zip(FILES)
            .map(|(length_ms, file)| Track {
                title: file,
                length_ms: *length_ms,
                file,
            })
            .collect();
        let scratch = crate::testing::scratch();
        let root = scratch.path().join("music");
        std::fs::create_dir_all(root.join("Album")).unwrap();
        for track in &album {
            let frames = u32::try_from(track.length_ms * 16).unwrap();
            short_wav(&root.join(track.file), frames);
        }
        let (clock, entropy) = (Arc::new(SystemClock), Arc::new(OsEntropy));
        let server = ServerStore::open_in_memory(clock.clone(), entropy.clone()).unwrap();
        let (identity, _) = server.ensure_identity("desk").unwrap();
        let request = |method| WriteRequest {
            method,
            command: None,
            client: None,
        };
        let (library, _) = LibraryStore::create_in_memory(
            &identity,
            request("library.create"),
            |_| String::new(),
            clock.clone(),
            entropy.clone(),
        )
        .unwrap();
        server.claim_library(library.library_id()).unwrap();
        server.add_root("music", root.to_str().unwrap()).unwrap();
        let (appearances, items) = catalog(&library, identity.server_id, &album);
        // The library read the files as they are.
        let read: Vec<(i64, FileFacts)> = items
            .iter()
            .zip(&album)
            .map(|(item, track)| (*item, facts(&root.join(track.file))))
            .collect();
        let scoped = request("test.facts").scoped(
            WriteScope::ItemsOnly,
            InvalidationSet::MEMBERSHIP | InvalidationSet::METADATA,
        );
        library
            .write(scoped, move |write| {
                for (item, facts) in &read {
                    write.connection().execute(
                        "UPDATE source_item SET size_bytes = ?1, mtime_ms = ?2 WHERE id = ?3",
                        (
                            i64::try_from(facts.size_bytes).unwrap(),
                            facts.mtime_ms,
                            item,
                        ),
                    )?;
                }
                Ok(String::new())
            })
            .unwrap();
        let setup = PlayerSetup {
            server_id: identity.server_id,
            player_id: identity.server_id,
            device: None,
            platform: Some(crate::current_platform()),
            run: identity.server_id,
            clock,
            timekeeper: Arc::new(SystemTimekeeper),
            entropy,
            checkpoint_every_ms: crate::CHECKPOINT_EVERY_MS,
            close_output_after_ms,
        };
        let (player, _) = Player::restore(setup, renderer, &server, Some(&library)).unwrap();
        Self {
            _scratch: scratch,
            root,
            album,
            server,
            library,
            player,
            appearances,
            commands: 0,
        }
    }

    fn request(&mut self, method: &'static str) -> crate::Request {
        self.commands += 1;
        crate::Request {
            command: ritornel_store::Command {
                id: crate::Id::from_bytes([self.commands; 16]),
                fingerprint: ritornel_store::Fingerprint::of(method, &[self.commands]),
            },
            method,
            answer: Box::new(|_| String::new()),
        }
    }

    fn play(&mut self) {
        let request = self.request("playback.play");
        let what = crate::PlayTracks {
            tracks: self.appearances.clone(),
            start: Some(0),
            context: (crate::ContextKind::Album, None),
            actor: None,
            shuffle: None,
            known: false,
        };
        let library: Option<&dyn Catalog> = Some(&self.library);
        self.player
            .play(request, what, &self.server, library)
            .unwrap();
    }

    /// Ticks every few milliseconds until `done` says so.
    fn until(&mut self, done: impl Fn(&crate::PlayerState) -> bool) {
        self.ticking(5, done);
    }

    /// Ticks every `ms` until `done` says so.
    fn ticking(&mut self, ms: u64, done: impl Fn(&crate::PlayerState) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while !done(&self.player.state()) {
            assert!(Instant::now() < deadline, "{:?}", self.player.state());
            #[expect(clippy::disallowed_methods, reason = "test pacing")]
            // sleep: the tick's own pace; the deadline bounds the ticks.
            std::thread::sleep(Duration::from_millis(ms));
            self.player.tick(&self.server, Some(&self.library)).unwrap();
        }
    }

    /// Every listen staged, oldest first.
    fn staged(&self) -> Vec<crate::store::Staged> {
        let ids = self
            .server
            .read(|connection| {
                let mut statement = connection
                    .prepare("SELECT observation_uuid FROM observation_outbox ORDER BY id")?;
                let rows = statement.query_map([], |row| row.get::<_, [u8; 16]>(0))?;
                Ok(rows.collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        ids.into_iter()
            .map(|id| {
                let id = crate::Id::from_bytes(id);
                staged_listen(&self.server, id).unwrap().unwrap()
            })
            .collect()
    }
}

#[test]
fn an_album_played_through_the_real_pipeline_is_its_samples_and_each_listen_begins_as_the_last_ended()
 {
    use crate::Status;
    // Three tracks of a few seconds, played in real time, so that each is
    // joined in time, as in use.
    let (renderer, tap) = AudioRenderer::tapped(AS_IS, 1).unwrap();
    let mut rig = Pipeline::new(&[2_000, 1_500, 2_500], Box::new(renderer));
    rig.play();
    rig.until(|state| state.status == Status::Stopped);

    // The output was handed each file's samples, one after the other.
    let samples: Vec<f32> = rig
        .album
        .iter()
        .flat_map(|track| {
            let bytes = std::fs::read(rig.root.join(track.file)).unwrap();
            let data = bytes.get(44..).unwrap().to_vec();
            data.as_chunks::<2>()
                .0
                .iter()
                .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(*tap.lock().unwrap(), samples);
    // A listen each, whole, and each begins where the one before ended:
    // the same stamp, read through each clock, to a millisecond.
    let staged = rig.staged();
    assert_eq!(staged.len(), 3);
    for (listen, track) in staged.iter().zip(&rig.album) {
        let ended = listen.ended.as_ref().unwrap();
        assert_eq!(
            (listen.heard.played_ms, ended.end_reason.as_str()),
            (track.length_ms, "finished")
        );
    }
    for pair in staged.windows(2) {
        let (before, after) = (pair[0].ended.as_ref().unwrap(), &pair[1].started);
        assert!(
            (after.started_at_ms - before.ended_at_ms).abs() <= 1,
            "{pair:?}"
        );
        let mono = before.ended_mono_ms.unwrap();
        assert!((after.started_mono_ms - mono).abs() <= 1, "{pair:?}");
        assert_eq!(after.start_reason.as_str(), "auto_advance");
    }
}

#[test]
fn a_song_taken_out_of_up_next_in_the_last_half_second_is_never_heard_through_the_real_pipeline() {
    use crate::{Order, Status};
    // At real time, ticking as the server does. The output holds 300 ms
    // before the first ends, so that however slowly the machine runs, the
    // second is taken out there; and only once the ring is full, so its
    // decoder is 200 ms into the second by then.
    let (renderer, tap, hold) = AudioRenderer::held(AS_IS, 1, 700 * 16).unwrap();
    let full = usize::try_from(AS_IS.rate * super::RING_MS / 1000).unwrap() * AS_IS.channels;
    let mut rig = Pipeline::new(&[1_000, 1_000, 1_000], Box::new(renderer));
    rig.play();
    rig.ticking(50, |_| hold.waiting() == Some(full));
    // Held, the output stands still: one more tick sees where it stands.
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    let [first, second] = [0, 1].map(|at| rig.player.window(Order::Queue, at, 1).entries[0].0);
    let state = rig.player.state();
    assert_eq!(state.current.map(|now| now.entry_id), Some(first));
    assert!(
        (700..800).contains(&state.position_ms),
        "{}",
        state.position_ms
    );
    let request = rig.request("queue.remove");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player
        .remove(request, None, &[second], server, library)
        .unwrap();
    hold.let_go();
    rig.ticking(50, |state| state.status == Status::Stopped);
    // The first played whole, the second never, and the third after it as
    // any track does.
    let samples = |at: usize| -> Vec<f32> {
        let bytes = std::fs::read(rig.root.join(rig.album[at].file)).unwrap();
        bytes
            .get(44..)
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| f32::from(i16::from_le_bytes(*pair)) / 32_768.0)
            .collect()
    };
    let expected: Vec<f32> = samples(0).into_iter().chain(samples(2)).collect();
    assert_eq!(*tap.lock().unwrap(), expected);
    let [one, three] = rig.staged().try_into().unwrap();
    assert_eq!(
        (one.ended.unwrap().end_reason.as_str(), one.heard.played_ms),
        ("finished", 1_000)
    );
    assert_eq!(three.started.start_reason.as_str(), "auto_advance");
    assert_eq!(three.heard.played_ms, 1_000);
}

#[test]
fn an_output_that_goes_away_mid_track_saves_where_it_was_heard_and_play_goes_on_from_there() {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use crate::Status;
    // The output the player opens on demand, already open, so that the
    // test can take its device away. It is held half a second in, so that
    // the device goes there however long the test takes to take it.
    let output = Output::Null { speed: 2 };
    let spec = OutputSpec {
        rate: 48_000,
        channels: 2,
    };
    let (opened, _, hold) = AudioRenderer::held(spec, 2, 24_000).unwrap();
    let device = Arc::clone(&opened.shared);
    let mut renderer = super::LocalAudioBackend::new(output);
    renderer.opened = Some(opened);
    let mut rig = Pipeline::new(&[2_000], Box::new(renderer));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    // The device goes away: the output is let go, and the player waits
    // where the track was heard to.
    device.lost.store(true, Ordering::SeqCst);
    rig.until(|state| state.status == Status::Paused);
    let saved = crate::store::playback_session(&rig.server, rig.player.player_id())
        .unwrap()
        .position_ms;
    let [lost] = rig.staged().try_into().unwrap();
    let ended = lost.ended.clone().unwrap();
    assert_eq!(ended.end_reason.as_str(), "output_lost");
    assert_eq!(
        (ended.end_position_ms, lost.heard.played_ms),
        (saved, saved)
    );
    assert!((500..1_500).contains(&saved), "saved at {saved} of 2000");
    // Play opens an output again and carries on from there, as a listen
    // that continues the one cut off.
    let request = rig.request("playback.resume");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player.resume(request, server, library).unwrap();
    rig.until(|state| state.status == Status::Stopped);
    let [_, resumed] = rig.staged().try_into().unwrap();
    assert_eq!(resumed.started.continues, Some(lost.started.listen_id));
    assert_eq!(resumed.started.start_position_ms, saved);
    assert!(
        (saved + resumed.heard.played_ms - 2_000).abs() <= 1,
        "{resumed:?}"
    );
}

/// A held output the player opens on demand, already open, that counts as
/// stalled after `stall_after` of asking for nothing while playing. Opened
/// again, it is a null output with no hold.
fn on_demand_held(
    at_ms: u64,
    stall_after: Duration,
) -> (
    super::LocalAudioBackend,
    super::null::Tap,
    std::sync::Arc<super::null::Hold>,
) {
    let (mut held, tap, hold) = AudioRenderer::held(AS_IS, 1, at_ms * 16).unwrap();
    held.stall_after = stall_after;
    let mut renderer = super::LocalAudioBackend::new(Output::Null { speed: 4 });
    renderer.opened = Some(held);
    (renderer, tap, hold)
}

/// Now, as the pipeline's listens are stamped: Unix milliseconds.
fn wall_ms() -> i64 {
    use ritornel_store::{Clock, SystemClock};
    SystemClock.now_ms()
}

/// Now, on the clock the pipeline's listens are also stamped on.
fn mono_ms() -> i64 {
    use crate::Timekeeper;
    crate::SystemTimekeeper.mono_ms()
}

#[test]
fn an_output_that_stops_taking_sound_while_playing_is_lost_where_it_stopped_and_stays_silent() {
    use crate::Status;
    // At real time, the output stops asking for frames 800 ms in, with no
    // error, as a stream does behind a sound server whose device went
    // away. A stall takes three seconds, so that a busy machine's pause
    // before then is not one.
    let stall_after = Duration::from_secs(3);
    let stall_ms = i64::try_from(stall_after.as_millis()).unwrap();
    let (renderer, tap, hold) = on_demand_held(800, stall_after);
    let mut rig = Pipeline::new(&[2_000], Box::new(renderer));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    let (stopped_by, stopped_by_mono) = (wall_ms(), mono_ms());
    rig.until(|state| state.status == Status::Paused);
    let noticed_by = wall_ms();

    // The player pauses in place and says why, as for an output that went
    // away.
    let state = rig.player.state();
    let failing = state.output_failing.clone().unwrap();
    assert_eq!(failing.detail, "the output stopped taking sound");
    let heard = i64::try_from(tap.lock().unwrap().len() / 16).unwrap();
    assert!((800..820).contains(&heard), "{heard}");
    // The listen ends as output_lost with every frame the output took, and
    // when it took the last of them, not when the stall was noticed.
    let [lost] = rig.staged().try_into().unwrap();
    let ended = lost.ended.clone().unwrap();
    assert_eq!(ended.end_reason.as_str(), "output_lost");
    assert_eq!(
        (lost.heard.played_ms, ended.end_position_ms),
        (heard, heard)
    );
    assert_eq!(
        crate::store::playback_session(&rig.server, rig.player.player_id())
            .unwrap()
            .position_ms,
        heard
    );
    // It was noticed once the output had asked for nothing for the time a
    // stall takes.
    assert!(
        ended.ended_at_ms + stall_ms <= noticed_by + 1,
        "{ended:?}, noticed by {noticed_by}"
    );
    // How much later than when the output was seen to stop a stamp may
    // be: the player turns the output's clock into these two as it takes
    // the end in, and a busy machine may pause it between the readings.
    // It is far less than a stall.
    let late = 500;
    assert!(
        ended.ended_at_ms <= stopped_by + late,
        "{ended:?}, stopped by {stopped_by}"
    );
    assert!(failing.since_ms >= ended.ended_at_ms, "{failing:?}");
    // Played straight through, it ended, on both clocks, no later after it
    // began than the output was seen to have stopped, and not a stall's
    // length later. That is about as long as it was heard for, and longer
    // when the output rendered late, on a busy machine: a late render
    // cannot be caught up once the output is held.
    let started = &lost.started;
    for (ended_at, started_at, stopped_by) in [
        (ended.ended_at_ms, started.started_at_ms, stopped_by),
        (
            ended.ended_mono_ms.unwrap(),
            started.started_mono_ms,
            stopped_by_mono,
        ),
    ] {
        let (span, seen) = (ended_at - started_at, stopped_by - started_at);
        assert!(
            (0..=seen + late).contains(&span),
            "{span} against {seen} seen, {heard} heard: {lost:?}"
        );
    }

    // The device takes frames again: nothing more is heard, because the
    // output was let go.
    hold.let_go();
    #[expect(clippy::disallowed_methods, reason = "test pacing")]
    // sleep: time for a frame to be taken, were the output still there. A
    // slow machine can only make this pass when it should not.
    std::thread::sleep(Duration::from_millis(200));
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        tap.lock().unwrap().len(),
        usize::try_from(heard * 16).unwrap()
    );

    // Play opens an output again and carries on, continuing the listen.
    let request = rig.request("playback.resume");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player.resume(request, server, library).unwrap();
    rig.until(|state| state.status == Status::Stopped);
    assert_eq!(rig.player.state().output_failing, None);
    let [_, resumed] = rig.staged().try_into().unwrap();
    assert_eq!(resumed.started.continues, Some(lost.started.listen_id));
    assert_eq!(resumed.started.start_position_ms, heard);
    assert!(
        (heard + resumed.heard.played_ms - 2_000).abs() <= 1,
        "{resumed:?}"
    );
}

#[test]
fn an_output_that_asks_for_nothing_while_paused_is_closed_and_the_first_resume_plays_on_a_fresh_one()
 {
    use std::sync::Arc;

    use crate::Status;
    // Held, the output asks for nothing more, with no error, as an ALSA
    // stream does once PipeWire restarts under it.
    let stall_after = Duration::from_secs(3);
    let (mut renderer, _tap, hold) = on_demand_held(500, stall_after);
    let held = renderer.opened.as_mut().unwrap();
    held.stale_after = Duration::from_millis(100);
    let device = Arc::clone(&held.shared);
    let mut rig = Pipeline::new(&[1_000], Box::new(renderer));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    let request = rig.request("playback.pause");
    rig.player.pause(request, &rig.server).unwrap();
    // Paused, it is not lost: it is closed, long before the player would
    // close an output it waits on.
    rig.until(|_| Arc::strong_count(&device) == 1);
    let state = rig.player.state();
    assert_eq!((state.status, state.output_failing), (Status::Paused, None));
    // The first play opens a fresh output, never let go of the hold, and
    // the listen plays on through it to the end.
    let request = rig.request("playback.resume");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player.resume(request, server, library).unwrap();
    rig.until(|state| state.status == Status::Stopped);
    assert_eq!(rig.player.state().output_failing, None);
    let [listen] = rig.staged().try_into().unwrap();
    let ended = listen.ended.as_ref().unwrap();
    assert_eq!(ended.end_reason.as_str(), "finished");
    assert!((listen.heard.played_ms - 1_000).abs() <= 1, "{listen:?}");
}

#[test]
fn an_output_closed_while_paused_is_let_go_and_play_carries_the_listen_on_through_a_new_one() {
    use std::sync::Arc;

    use crate::Status;
    // An output at 16 kHz mono, held half a second in; the one opened
    // again is the null output's own, at 48 kHz stereo, so the listen is
    // counted across two rates.
    let (opened, _tap, hold) = AudioRenderer::held(AS_IS, 4, 8_000).unwrap();
    let device = Arc::clone(&opened.shared);
    let mut renderer = super::LocalAudioBackend::new(Output::Null { speed: 4 });
    renderer.opened = Some(opened);
    let mut rig = Pipeline::closing_after(&[2_000], Box::new(renderer), 0);
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    let request = rig.request("playback.pause");
    rig.player.pause(request, &rig.server).unwrap();
    let paused = rig.player.state();
    // It takes the pause, and fades out.
    hold.let_go();
    // The next tick closes it: the output is let go, and the state says
    // nothing new.
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(Arc::strong_count(&device), 1);
    let closed = rig.player.state();
    assert_eq!(
        (closed.revision, closed.status, closed.output),
        (
            paused.revision,
            Status::Paused,
            ("null".to_owned(), 16_000, 1)
        )
    );
    let request = rig.request("playback.resume");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player.resume(request, server, library).unwrap();
    assert_eq!(rig.player.state().output, ("null".to_owned(), 48_000, 2));
    rig.until(|state| state.status == Status::Stopped);
    let [listen] = rig.staged().try_into().unwrap();
    let ended = listen.ended.as_ref().unwrap();
    assert_eq!(
        (ended.end_reason.as_str(), listen.heard.pause_count),
        ("finished", 1)
    );
    assert!((listen.heard.played_ms - 2_000).abs() <= 1, "{listen:?}");
    assert_eq!(listen.heard.ranges_json, "[[0,2000]]");
}

/// Waits until `done` holds, for what `what` says.
fn eventually(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(60);
    while !done() {
        assert!(Instant::now() < deadline, "{what} never happened");
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn an_output_told_to_play_is_stale_only_if_it_has_not_asked_once_since() {
    let track = fixture("g1.flac");
    // It asks as it plays: not stale, however long it plays.
    let (mut playing, _) = AudioRenderer::tapped(AS_IS, 1).unwrap();
    playing.stale_after = Duration::from_millis(100);
    playing.load(&track, facts(&track), &NO_META, 0, 1).unwrap();
    playing.play();
    eventually("a quarter of a second played", || {
        playing.progress().played.count() >= 4_000
    });
    assert!(!playing.stale());
    // Held, it asks for nothing more: played again, it is stale once it
    // has not asked since, long before it would count as stalled.
    let (mut held, _, hold) = AudioRenderer::held(AS_IS, 1, 1_600).unwrap();
    held.stale_after = Duration::from_millis(100);
    held.stall_after = Duration::from_secs(600);
    held.load(&track, facts(&track), &NO_META, 0, 1).unwrap();
    held.play();
    eventually("the hold", || hold.waiting().is_some());
    held.pause();
    held.play();
    // A last callback that ran as the play was sent, before it arrived,
    // does not count as one that took it.
    held.shared
        .callbacks
        .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    eventually("the output going stale", || held.stale());
    assert_eq!(held.progress().lost, None);
}

#[test]
fn a_stale_output_with_nothing_loaded_is_let_go_and_a_load_opens_a_fresh_one() {
    use std::sync::Arc;

    // Held before it hands over a frame: it never asks for one.
    let (mut held, _, _hold) = AudioRenderer::held(AS_IS, 1, 0).unwrap();
    held.stale_after = Duration::from_millis(100);
    let device = Arc::clone(&held.shared);
    let mut renderer = super::LocalAudioBackend::new(Output::Null { speed: 4 });
    renderer.opened = Some(held);
    eventually("the output going stale", || renderer.stale());
    let track = fixture("g1.flac");
    renderer
        .load(&track, facts(&track), &NO_META, 0, 1)
        .unwrap();
    assert_eq!(Arc::strong_count(&device), 1);
    renderer.play();
    eventually("a frame played", || renderer.progress().played.is_nonzero());
}

#[test]
fn an_output_that_stops_asking_just_before_a_resume_is_opened_afresh_and_plays_on() {
    use std::sync::Arc;

    use crate::Status;
    // It stops half a second in; the pause and the resume come before or
    // after it is stale while paused, and either way the first resume
    // plays to the end, through a fresh output.
    let (mut renderer, _tap, hold) = on_demand_held(500, Duration::from_secs(600));
    let held = renderer.opened.as_mut().unwrap();
    held.stale_after = Duration::from_millis(300);
    let device = Arc::clone(&held.shared);
    let mut rig = Pipeline::new(&[1_000], Box::new(renderer));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    let request = rig.request("playback.pause");
    rig.player.pause(request, &rig.server).unwrap();
    let request = rig.request("playback.resume");
    let (server, library): (_, Option<&dyn Catalog>) = (&rig.server, Some(&rig.library));
    rig.player.resume(request, server, library).unwrap();
    rig.until(|state| state.status == Status::Stopped);
    assert_eq!(Arc::strong_count(&device), 1);
    assert_eq!(rig.player.state().output_failing, None);
    let [listen] = rig.staged().try_into().unwrap();
    assert_eq!(
        listen.ended.as_ref().unwrap().end_reason.as_str(),
        "finished"
    );
    assert!((listen.heard.played_ms - 1_000).abs() <= 1, "{listen:?}");
}

#[test]
fn a_next_the_output_has_run_into_cannot_be_let_go_before_the_player_has_heard_of_it() {
    let (mut renderer, _) = AudioRenderer::tapped(AS_IS, 50).unwrap();
    renderer
        .load(
            &fixture("g1.flac"),
            facts(&fixture("g1.flac")),
            &NO_META,
            0,
            1,
        )
        .unwrap();
    let next = fixture("g2.flac");
    renderer
        .queue_next(&next, facts(&next), &NO_META, 2)
        .unwrap();
    renderer.play();
    // The output is on the second, and nothing it said has been drained.
    let deadline = Instant::now() + Duration::from_secs(60);
    while renderer.progress().span != 2 {
        assert!(Instant::now() < deadline);
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(!renderer.cancel_next());
    // The join is still there for the player to take in.
    let said = renderer.drain();
    assert_eq!(ended(&said, 1), Some((7001, End::Joined { next: 2 })));
}

#[test]
fn a_file_none_of_whose_packets_decodes_is_unreadable_and_not_a_track_that_ended() {
    let scratch = crate::testing::scratch();
    let mut bytes = std::fs::read(fixture("a.m4a")).unwrap();
    // Every byte of the audio itself is garbage; the container is whole.
    let mdat = bytes.windows(4).position(|w| w == b"mdat").unwrap();
    let size = u32::from_be_bytes(bytes[mdat - 4..mdat].try_into().unwrap()) as usize;
    let end = (mdat - 4 + size).min(bytes.len());
    bytes[mdat + 4..end].fill(0x01);
    let path = scratch.path().join("garbled.m4a");
    std::fs::write(&path, &bytes).unwrap();
    let mut source = Source::open(&path, 0).unwrap();
    // Every packet is tried and passed over, and then it is said.
    let failed = source.next().unwrap_err();
    assert_eq!(failed.reason, "unreadable");
    assert!(source.bad_packets > 0);
    // A file with no audio in it at all is no different.
    let mut empty = Source::open(&fixture("no-packets.m4a"), 0).unwrap();
    assert_eq!(empty.next().unwrap_err().reason, "unreadable");
}

/// A fixture on its way: brought a little at a time by a thread of the test's,
/// as it is asked for, until `end` or it is dropped.
struct Coming {
    arriving: std::sync::Arc<Arriving>,
    path: PathBuf,
    _scratch: tempfile::TempDir,
}

impl Coming {
    fn of(name: &str, lead: u64) -> (Self, Vec<u8>) {
        Self::holding(name, std::fs::read(fixture(name)).unwrap(), lead)
    }

    /// Ten seconds of it, so that the output can outrun it, each sample its
    /// own.
    fn long() -> (Self, Vec<u8>, Vec<f32>) {
        Self::long_with_lead(1)
    }

    fn long_with_lead(lead: u64) -> (Self, Vec<u8>, Vec<f32>) {
        let rate = AS_IS.rate;
        let samples: Vec<i16> = (0..rate * 10).map(|at| (at % 30_000) as i16 + 1).collect();
        let data = rate * 10 * 2;
        let mut whole = Vec::new();
        for part in [
            &b"RIFF"[..],
            &(36 + data).to_le_bytes(),
            b"WAVEfmt ",
            &16_u32.to_le_bytes(),
            &1_u16.to_le_bytes(),
            &1_u16.to_le_bytes(),
            &rate.to_le_bytes(),
            &(rate * 2).to_le_bytes(),
            &2_u16.to_le_bytes(),
            &16_u16.to_le_bytes(),
            b"data",
            &data.to_le_bytes(),
        ] {
            whole.extend_from_slice(part);
        }
        whole.extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        let decoded = samples
            .iter()
            .map(|sample| f32::from(*sample) / 32_768.0)
            .collect();
        let (coming, whole) = Self::holding("long.wav", whole, lead);
        (coming, whole, decoded)
    }

    fn holding(name: &str, whole: Vec<u8>, lead: u64) -> (Self, Vec<u8>) {
        let scratch = crate::testing::scratch();
        let part = scratch.path().join("master.part");
        let arriving = Arriving::made(&part, whole.len() as u64, lead, 512);
        let coming = Self {
            arriving: std::sync::Arc::new(arriving),
            path: scratch.path().join(name),
            _scratch: scratch,
        };
        (coming, whole)
    }

    fn ready(&self, start_ms: u64, ahead_ms: u64) -> super::Readied {
        super::ready(&self.path, &self.arriving, (start_ms, ahead_ms), || true)
    }

    /// Feed only while the reader needs bytes. The last write finishes before this returns.
    fn with_feeder<T>(
        &self,
        whole: &[u8],
        piece: usize,
        needed: u64,
        read: impl FnOnce() -> T,
    ) -> T {
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let _stop = StopOnDrop(&stop);
            scope.spawn(|| {
                while !stop.load(Ordering::SeqCst) {
                    if self.arriving.waits_for_bytes(needed) {
                        self.arriving.bring(whole, piece);
                    }
                    std::thread::yield_now();
                }
            });
            read()
        })
    }

    /// Brings what it takes to play it from its start, and no more.
    fn bring_start(&self, whole: &[u8]) {
        let readied = self.with_feeder(whole, 400, 1, || self.ready(0, 20));
        assert_eq!(readied, super::Readied::Ready);
        assert!(self.arriving.come() < whole.len() as u64);
    }

    /// The decoder of it from `start_ms`, opened without waiting.
    fn source(&self, start_ms: u64) -> Result<Source, RenderError> {
        let opened = decode::Opened::arriving(
            &self.path,
            std::sync::Arc::clone(&self.arriving),
            &Default::default(),
        )?;
        Source::of(&opened, start_ms)
    }
}

/// The fixtures that play, one in each container.
const CONTAINERS: [&str; 9] = [
    "a.flac",
    "a.id3v1.flac",
    "a.mp3",
    "a.retagged.mp3",
    "a.m4a",
    "a.alac.m4a",
    "a.ogg",
    "a.wav",
    "a.aiff",
];

#[test]
fn a_track_plays_as_it_arrives_to_the_sample_from_any_place_in_it() {
    for name in CONTAINERS {
        for start_ms in [0, 120, 430] {
            for lead in [1, 4096] {
                let whole = decoded(name, start_ms, AS_IS);
                let (coming, bytes) = Coming::of(name, lead);
                let readied = coming.with_feeder(&bytes, 200, 1, || coming.ready(start_ms, 20));
                assert_eq!(readied, super::Readied::Ready, "{name} at {start_ms}");
                let came = coming.arriving.come();
                let samples = coming.with_feeder(&bytes, 200, lead, || {
                    let source = coming.source(start_ms).unwrap();
                    // Only a new wait during open could have brought more bytes.
                    assert_eq!(coming.arriving.come(), came, "{name} at {start_ms}");
                    source.wait.play(Default::default(), Default::default());
                    decoded_source(source, AS_IS)
                });
                assert!(samples == whole, "{name} at {start_ms}, a lead of {lead}");
            }
        }
    }
}

#[test]
fn mp3_with_no_header_plays_to_its_end_as_it_arrives() {
    for start_ms in [0, 300, 1_400] {
        let (coming, bytes) = Coming::holding("bare.mp3", bare(), 1);
        let readied = coming.with_feeder(&bytes, 200, 1, || coming.ready(start_ms, 20));
        assert_eq!(readied, super::Readied::Ready, "at {start_ms}");
        let samples = coming.with_feeder(&bytes, 200, 1, || {
            let source = coming.source(start_ms).unwrap();
            source.wait.play(Default::default(), Default::default());
            decoded_source(source, AS_IS)
        });
        assert!(
            samples == decoded_bytes(&bare(), start_ms).0,
            "at {start_ms}"
        );
    }
}

#[test]
fn a_track_not_here_yet_is_refused_and_not_blamed() {
    for name in CONTAINERS {
        let (coming, bytes) = Coming::of(name, 1);
        // Whatever little of it is here, up to all of it.
        loop {
            match coming.source(0) {
                Ok(_) => break,
                Err(refused) => assert!(refused.is_not_arrived(), "{name}: {refused}"),
            }
            assert!(coming.arriving.bring(&bytes, 400), "{name}");
        }
    }
    // One that is no track is told from one not here.
    let (coming, bytes) = Coming::of("not-audio.flac", 1);
    while coming.arriving.bring(&bytes, 400) {}
    assert_eq!(coming.ready(0, 20), super::Readied::Unplayable);
    let refused = coming.source(0).unwrap_err();
    assert!(!refused.is_not_arrived(), "{refused}");
}

#[test]
fn readying_ends_when_the_track_is_unwanted_or_no_more_comes() {
    let (coming, _) = Coming::of("a.flac", 1);
    let unwanted = super::ready(&coming.path, &coming.arriving, (0, 20), || false);
    assert_eq!(unwanted, super::Readied::Unwanted);
    coming.arriving.cut_off("the hub has gone".to_owned());
    assert_eq!(
        coming.ready(0, 20),
        super::Readied::CutOff("the hub has gone".to_owned())
    );
}

#[test]
fn a_track_that_outruns_its_arrival_waits_and_loses_nothing() {
    let (coming, bytes, whole) = Coming::long();
    let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 100).unwrap();
    coming.bring_start(&bytes);
    let load = |renderer: &mut AudioRenderer| {
        renderer.load_arriving(&coming.path, &coming.arriving, &NO_META, 0, 1)
    };
    load(&mut renderer).unwrap();
    renderer.play();
    let mut said = Vec::new();
    let starved = |renderer: &AudioRenderer| renderer.progress().starved;
    let look = || {
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    };
    let deadline = Instant::now() + Duration::from_secs(60);
    while !starved(&renderer) {
        assert!(Instant::now() < deadline, "the output never ran dry");
        look();
    }
    assert!(renderer.progress().waiting);
    assert_eq!(renderer.cut_off(), None);
    coming.arriving.cut_off("the hub has gone".to_owned());
    while renderer.cut_off().is_none() {
        assert!(Instant::now() < deadline, "it never said why");
        look();
    }
    while coming.arriving.bring(&bytes, 4_000) {
        look();
    }
    until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    assert_eq!(ended(&said, 1).map(|(_, end)| end), Some(End::Drained));
    // The gaps were heard as silence, between samples and in place of none.
    let heard: Vec<f32> = tap
        .lock()
        .unwrap()
        .iter()
        .copied()
        .filter(|sample| *sample != 0.0)
        .collect();
    assert!(heard == whole);
}

#[test]
fn a_seek_to_what_is_not_here_is_refused_and_the_track_plays_on() {
    let (coming, bytes) = Coming::of("a.flac", 1);
    let (mut renderer, _tap) = AudioRenderer::tapped(AS_IS, 100).unwrap();
    coming.bring_start(&bytes);
    renderer
        .load_arriving(&coming.path, &coming.arriving, &NO_META, 0, 1)
        .unwrap();
    let refused = renderer.seek(1, 430, 2).unwrap_err();
    assert!(refused.is_not_arrived(), "{refused}");
    renderer.play();
    let mut said = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(|| while coming.arriving.bring(&bytes, 400) {});
        until(&mut renderer, &mut said, |said| ended(said, 1).is_some());
    });
    assert_eq!(ended(&said, 1).map(|(_, end)| end), Some(End::Drained));
}

#[test]
fn a_track_let_go_of_as_it_waits_is_let_go_of_at_once() {
    let (coming, bytes, _) = Coming::long();
    let (mut renderer, _tap) = AudioRenderer::tapped(AS_IS, 100).unwrap();
    coming.bring_start(&bytes);
    renderer
        .load_arriving(&coming.path, &coming.arriving, &NO_META, 0, 1)
        .unwrap();
    renderer.play();
    let deadline = Instant::now() + Duration::from_secs(60);
    while !renderer.progress().starved {
        assert!(Instant::now() < deadline, "the output never ran dry");
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: between looks; the deadline bounds them.
        std::thread::sleep(Duration::from_millis(1));
    }
    let progress = renderer.progress();
    assert!(
        progress.waiting && progress.played.is_nonzero(),
        "{progress:?}"
    );
    renderer.unload();
    let (frames, end) = ended(&renderer.drain(), 1).unwrap();
    assert!(frames > 0);
    assert_eq!(end, End::Replaced);
    assert!(!coming.arriving.waits_for_bytes(1));
}

#[test]
fn starved_waits_until_callback_drains_buffered_frames() {
    let (coming, bytes, _) = Coming::long();
    coming.bring_start(&bytes);
    let (mut backend, driver) = super::LocalAudioBackend::stepped(16_000, 1);
    backend
        .load_arriving(&coming.path, &coming.arriving, &NO_META, 0, 1)
        .unwrap();
    // Loaded paused: decoder has not started, so never starved.
    let paused = backend.progress();
    assert!(!paused.starved && !paused.waiting, "{paused:?}");
    backend.play();

    // Drain the initial burst completely so the callback's last observed
    // `ring_fill_frames` is guaranteed to be 0 before the second burst arrives
    // (avoiding any race with `Play`'s zero-length `notify_control` render).
    let deadline = Instant::now() + Duration::from_secs(60);
    while !coming.arriving.waits_for_bytes(1) {
        assert!(Instant::now() < deadline, "decoder never waited for bytes");
        std::thread::yield_now();
    }
    let mut buf = [0.0_f32; 160];
    let mut first_burst = 0;
    loop {
        let n = driver.render_into(&mut buf);
        first_burst += n;
        if n == 0 {
            break;
        }
    }
    assert!(first_burst > 160);
    assert!(backend.progress().starved);

    // Deliver a second burst smaller than the 500 ms ring with no control
    // messages or callbacks in flight: the decoder commits the new frames and
    // blocks again while `ring_fill_frames` remains stale 0.
    assert!(coming.arriving.bring(&bytes, 4_000));
    while !coming.arriving.waits_for_bytes(1) {
        assert!(
            Instant::now() < deadline,
            "decoder never consumed second burst"
        );
        std::thread::yield_now();
    }
    let progress = backend.progress();
    assert!(
        !progress.starved && !progress.waiting,
        "reported starved with frames still unread in the ring: {progress:?}"
    );
    assert_eq!(backend.cut_off(), None);

    // One partial callback pass leaves frames buffered; still not starved.
    assert_eq!(driver.render_into(&mut buf), 160);
    assert!(!backend.progress().starved);

    // Drain every buffered frame of the second burst; only then is the output
    // starved again.
    let mut second_burst = 160;
    loop {
        let n = driver.render_into(&mut buf);
        second_burst += n;
        if n == 0 {
            break;
        }
    }
    assert!(second_burst > 160);
    let progress = backend.progress();
    assert!(progress.starved && progress.waiting, "{progress:?}");
}

#[test]
fn cut_off_after_starvation_plays_buffered_arrival_before_pausing() {
    use crate::Status;

    // 64 kB = 2 s at 16 kHz mono 16-bit PCM, matching production LEAD_MS.
    let lead = 64_000;
    let (coming, bytes, whole) = Coming::long_with_lead(lead);
    coming.bring_start(&bytes);
    let (backend, driver) = super::LocalAudioBackend::stepped(16_000, 1);
    let mut rig = Pipeline::new(&[10_000], Box::new(backend));
    let appearance = rig.appearances[0];
    let request = rig.request("playback.play");
    let away = std::collections::HashSet::from([appearance]);
    let catalog = crate::tests::Away::new(&rig.library, &away);
    let what = crate::PlayTracks {
        tracks: vec![appearance],
        start: Some(0),
        context: (crate::ContextKind::Album, None),
        actor: None,
        shuffle: None,
        known: false,
    };
    rig.player
        .play(request, what, &rig.server, Some(&catalog))
        .unwrap();
    let initial_fetch = rig.player.wanted().unwrap();
    let local_copy = rig
        .library
        .copies(appearance, rig.player.player_id())
        .unwrap()
        .remove(0);
    let fetching = crate::Copy::fetching(
        local_copy.source_item(),
        local_copy.revision_number(),
        local_copy.asset(),
        local_copy.duration_ms(),
        coming.path.clone(),
        std::sync::Arc::clone(&coming.arriving),
    );
    rig.player
        .fetched(initial_fetch, Ok(fetching), &rig.server, Some(&catalog))
        .unwrap();

    // Drain the initial burst until the output is genuinely starved.
    let deadline = Instant::now() + Duration::from_secs(60);
    while !coming.arriving.waits_for_bytes(lead) {
        assert!(Instant::now() < deadline, "decoder never waited on lead");
        std::thread::yield_now();
    }
    let mut heard = Vec::new();
    let mut buf = [0.0_f32; 160];
    loop {
        let n = driver.render_into(&mut buf);
        if n == 0 {
            break;
        }
        heard.extend_from_slice(&buf[..n]);
    }
    assert!(!heard.is_empty());
    assert!(heard == whole[..heard.len()]);
    rig.player.tick(&rig.server, Some(&catalog)).unwrap();
    assert_eq!(rig.player.state().status, Status::Buffering);
    let first_len = heard.len();

    // Deliver less than both the lead and the 500 ms ring (4 kB = 125 ms),
    // then cut off the hub so Arriving::read_at releases the partial tail.
    assert!(coming.arriving.bring(&bytes, 4_000));
    // Measure the exact frame count decodable from everything arrived so far.
    let mut expected_len = 0;
    let mut probe = coming.source(0).unwrap();
    while probe.next().unwrap_or(false) {
        expected_len += probe.frames().len();
    }
    assert!(
        expected_len >= first_len + 1_000,
        "partial arrival decoded too few frames: {expected_len} vs {first_len}"
    );
    let expected_pos_ms = i64::try_from(expected_len * 1000 / AS_IS.rate as usize).unwrap();

    coming.arriving.cut_off("the hub has gone".to_owned());
    while !coming.arriving.waits_for_bytes(1) {
        assert!(Instant::now() < deadline, "decoder never consumed partial");
        std::thread::yield_now();
    }

    // Tick before any callback runs: the player must keep playing the buffered
    // arrival instead of pausing early on a stale ring-fill reading.
    rig.player.tick(&rig.server, Some(&catalog)).unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.wanted(), None);

    // Render all of the newly arrived tail; every decodable sample must be
    // heard with no truncation.
    loop {
        let n = driver.render_into(&mut buf);
        if n == 0 {
            break;
        }
        heard.extend_from_slice(&buf[..n]);
    }
    assert_eq!(heard.len(), expected_len);
    assert!(heard == whole[..expected_len]);

    // Once the ring is genuinely drained, the next tick asks for more at the
    // exact advanced position and pauses cleanly when the hub does not answer.
    rig.player.tick(&rig.server, Some(&catalog)).unwrap();
    let retry = rig.player.wanted().expect("player must request more now");
    assert_eq!(retry.position_ms, expected_pos_ms);
    rig.player
        .fetched_unreachable(retry, "the hub does not answer".to_owned(), &rig.server)
        .unwrap();
    let paused = rig.player.state();
    assert_eq!(paused.status, Status::Paused);
    assert_eq!(paused.position_ms, expected_pos_ms);
    assert_eq!(rig.staged()[0].ended, None);
}

#[test]
fn a_track_still_arriving_is_joined_to_the_one_before_it() {
    let first = decoded("a.wav", 0, AS_IS);
    let second = decoded("a.flac", 0, AS_IS);
    let (coming, bytes) = Coming::of("a.flac", 1);
    while coming.source(0).is_err() {
        coming.arriving.bring(&bytes, 400);
    }
    let (mut renderer, tap) = AudioRenderer::tapped(AS_IS, 50).unwrap();
    let path = fixture("a.wav");
    let facts = FileFacts::of(&std::fs::metadata(&path).unwrap());
    renderer.load(&path, facts, &NO_META, 0, 1).unwrap();
    let queued = renderer
        .queue_next_arriving(&coming.path, &coming.arriving, &NO_META, 2)
        .unwrap();
    assert!(queued.is_some());
    renderer.play();
    let mut said = Vec::new();
    std::thread::scope(|scope| {
        scope.spawn(|| while coming.arriving.bring(&bytes, 400) {});
        until(&mut renderer, &mut said, |said| ended(said, 2).is_some());
    });
    let frames = ended(&said, 1).unwrap().0;
    assert_eq!(frames, first.len() as u64);
    assert_eq!(
        ended(&said, 2).map(|(frames, _)| frames),
        Some(second.len() as u64)
    );
    let heard = tap.lock().unwrap().clone();
    let begins = heard.iter().position(|sample| *sample != 0.0).unwrap()
        - first.iter().position(|sample| *sample != 0.0).unwrap();
    assert!(heard[begins..begins + first.len()] == first);
}

#[test]
fn stepped_null_output_handles_paused_control_commands_without_advancing_frames() {
    let (mut backend, driver) = super::LocalAudioBackend::stepped(16_000, 1);
    let path = fixture("a.flac");
    backend.load(&path, facts(&path), &NO_META, 0, 1).unwrap();
    assert_eq!(backend.progress().span, 1);
    assert_eq!(
        backend.progress().played,
        crate::Played::Frames {
            count: 0,
            rate_hz: 16_000,
        }
    );

    // Control commands while paused complete immediately without stepping audio.
    backend.set_output_volume(0.4, false, crate::VolumeAsked::BOTH);
    backend.pause();
    backend.seek(1, 100, 2).unwrap();
    assert_eq!(backend.progress().span, 2);
    assert_eq!(
        backend.progress().played,
        crate::Played::Frames {
            count: 0,
            rate_hz: 16_000,
        }
    );

    // Unload and drop complete immediately without stepping audio.
    backend.unload();
    assert_eq!(backend.progress().span, 0);
    let mut buf = [0.0_f32; 64];
    assert_eq!(driver.render_into(&mut buf), 0);
}

#[test]
fn stopping_a_decoder_parked_on_a_full_ring_wakes_and_exits() {
    let first = Source::open(&fixture("a.flac"), 0).unwrap();
    let second = Source::open(&fixture("a.flac"), 0).unwrap();
    let (mut decoder, feed) = super::Decoder::new(1, first, AS_IS);
    assert!(decoder.handoff.offer(2, second));
    decoder.start();
    let capacity = feed.ring.buffer().capacity();
    let deadline = Instant::now() + Duration::from_secs(5);
    while feed.ring.slots() < capacity {
        assert!(
            Instant::now() < deadline,
            "decoder did not fill the ring buffer"
        );
        std::thread::yield_now();
    }
    decoder.stop();
    assert!(decoder.thread.is_none());
    assert!(decoder.failed.is_none());
}

#[test]
fn host_hold_outputs_silence_without_consuming_frames_and_resumes_open_listen() {
    use crate::Status;

    let host = super::HostAudio::new();
    let (backend, driver) = super::LocalAudioBackend::stepped_with_host(16_000, 1, host.clone());
    let mut rig = Pipeline::new(&[1_000], Box::new(backend));
    rig.play();

    // Render until some audible non-zero frames have played.
    let mut buf = [0.0_f32; 256];
    let mut saw_audio = false;
    let deadline = Instant::now() + Duration::from_secs(5);
    while !saw_audio {
        assert!(Instant::now() < deadline, "track never produced audio");
        driver.render_into(&mut buf);
        saw_audio = buf.iter().any(|sample| *sample != 0.0);
        if !saw_audio {
            std::thread::yield_now();
        }
    }
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    let played_before = rig.player.state().position_ms;
    assert!(played_before > 0);
    assert_eq!(rig.player.state().status, Status::Playing);

    // Hold the host gate: every callback outputs exact silence without advancing frames.
    host.hold();
    for _ in 0..8 {
        buf.fill(1.0);
        let frames = driver.render_into(&mut buf);
        assert_eq!(frames, 0);
        assert!(buf.iter().all(|sample| *sample == 0.0));
    }
    // Drain emits RemotePaused so the player pauses with its listen still open.
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(rig.player.state().position_ms, played_before);
    let open = rig.staged();
    assert_eq!(open.len(), 1);
    assert!(open[0].ended.is_none());

    // Release with may_resume=true: resumes the open listen and finishes the full track.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    let deadline = Instant::now() + Duration::from_secs(5);
    while rig.player.state().status != Status::Stopped {
        assert!(Instant::now() < deadline, "{:?}", rig.player.state());
        driver.render_into(&mut buf);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    }
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].heard.played_ms, 1_000);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "finished"
    );
}

#[test]
fn host_hold_and_release_preserve_written_taken_starvation_accounting() {
    let (coming, bytes, whole) = Coming::long();
    coming.bring_start(&bytes);
    // Bring an extra 4 kB (2,000 frames at 16 kHz mono 16-bit) so the initial
    // burst comfortably exceeds both the pre-hold prefix and the 20 ms resume
    // fade-in while still fitting in the 500 ms ring.
    assert!(coming.arriving.bring(&bytes, 4_000));
    let mut expected_frames = 0;
    let mut probe = coming.source(0).unwrap();
    while probe.next().unwrap_or(false) {
        expected_frames += probe.frames().len();
    }
    assert!(
        expected_frames > 1_000,
        "burst too short: {expected_frames}"
    );

    let host = super::HostAudio::new();
    let (mut backend, driver) =
        super::LocalAudioBackend::stepped_with_host(16_000, 1, host.clone());
    backend
        .load_arriving(&coming.path, &coming.arriving, &NO_META, 0, 1)
        .unwrap();
    backend.play();

    let deadline = Instant::now() + Duration::from_secs(60);
    while !coming.arriving.waits_for_bytes(1) {
        assert!(Instant::now() < deadline, "decoder never waited for bytes");
        std::thread::yield_now();
    }

    // Play a 320-frame prefix so `taken < written` while the decoder waits.
    let mut buf = [0.0_f32; 160];
    let mut heard = Vec::new();
    for _ in 0..2 {
        assert_eq!(driver.render_into(&mut buf), 160);
        heard.extend_from_slice(&buf);
    }
    assert!(heard == whole[..320]);
    let before_hold = backend.progress();
    assert!(
        !before_hold.starved && !before_hold.waiting,
        "{before_hold:?}"
    );
    assert_eq!(before_hold.played.count(), 320);
    assert_eq!(backend.cut_off(), None);
    assert_eq!(backend.pending_glitches().underruns, 0);

    // Engage the hold while unread frames remain buffered, and cut off the hub
    // during the hold: neither starvation, cut-off, nor underruns may trigger.
    host.hold();
    coming.arriving.cut_off("the hub has gone".to_owned());
    for _ in 0..8 {
        buf.fill(1.0);
        assert_eq!(driver.render_into(&mut buf), 0);
        assert!(buf.iter().all(|sample| *sample == 0.0));
    }
    let held = backend.progress();
    assert!(!held.starved && !held.waiting, "{held:?}");
    assert_eq!(held.played.count(), 320);
    assert_eq!(backend.cut_off(), None);
    assert_eq!(backend.pending_glitches().underruns, 0);
    assert!(
        backend
            .drain()
            .iter()
            .any(|event| matches!(event, Event::RemotePaused))
    );

    // Release and resume: buffered frames drain without loss, double-counting,
    // or underruns, and starvation + cut-off appear only once every written
    // frame has been taken.
    host.release();
    backend.play();
    assert_eq!(driver.render_into(&mut buf), 160);
    heard.extend_from_slice(&buf);
    let after_resume = backend.progress();
    assert!(
        !after_resume.starved && !after_resume.waiting,
        "{after_resume:?}"
    );
    assert_eq!(after_resume.played.count(), 480);
    assert_eq!(backend.cut_off(), None);
    assert_eq!(backend.pending_glitches().underruns, 0);

    loop {
        let n = driver.render_into(&mut buf);
        if n == 0 {
            break;
        }
        heard.extend_from_slice(&buf[..n]);
    }
    assert_eq!(heard.len(), expected_frames);
    assert_eq!(backend.progress().played.count(), expected_frames as u64);
    assert_eq!(backend.pending_glitches().underruns, 0);
    // Past the 20 ms (320-frame) resume ramp, samples match the source exactly.
    let post_ramp = 320 + 320 + 16;
    assert!(heard[post_ramp..] == whole[post_ramp..expected_frames]);

    let drained = backend.progress();
    assert!(drained.starved && drained.waiting, "{drained:?}");
    // `Arriving::cut_off` wakes the decode thread asynchronously to publish the
    // reason onto `Starving`, so wait boundedly before checking it.
    let deadline = Instant::now() + Duration::from_secs(60);
    while backend.cut_off().is_none() {
        assert!(Instant::now() < deadline, "cut-off reason never surfaced");
        std::thread::yield_now();
    }
    assert_eq!(backend.cut_off().as_deref(), Some("the hub has gone"));
}

fn counted_host() -> (
    super::HostAudio,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
    std::sync::Arc<std::sync::atomic::AtomicUsize>,
) {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let activates = Arc::new(AtomicUsize::new(0));
    let deactivates = Arc::new(AtomicUsize::new(0));
    let host = super::HostAudio::new()
        .with_activate({
            let activates = Arc::clone(&activates);
            move || {
                activates.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .with_deactivate({
            let deactivates = Arc::clone(&deactivates);
            move || {
                deactivates.fetch_add(1, Ordering::SeqCst);
            }
        });
    (host, activates, deactivates)
}

fn on_demand_held_with_host(
    at_ms: u64,
    stale_after: Duration,
    host: super::HostAudio,
) -> (
    super::LocalAudioBackend,
    std::sync::Arc<super::output::Shared>,
    std::sync::Arc<super::null::Hold>,
) {
    use std::sync::Arc;

    let hold = super::null::Hold::at(at_ms * 16);
    let mut held = AudioRenderer::null_with_host(
        AS_IS,
        1,
        super::VolumeCurve::default(),
        host.clone(),
        None,
        Some(Arc::clone(&hold)),
    )
    .unwrap();
    held.stall_after = Duration::from_secs(600);
    held.stale_after = stale_after;
    let shared = Arc::clone(&held.shared);
    let mut backend =
        super::LocalAudioBackend::new(Output::Null { speed: 1 }).with_host_audio(host);
    backend.opened = Some(held);
    (backend, shared, hold)
}

fn stepped_renderer_with_host(
    spec: super::decode::OutputSpec,
    curve: super::VolumeCurve,
    host: super::HostAudio,
) -> (AudioRenderer, super::StepDriver) {
    let shared = std::sync::Arc::new(super::output::Shared::with_host(host));
    let (ends, callback) = super::queues(spec, &shared);
    let (running, driver) = super::null::start_stepped(callback);
    let mut renderer = AudioRenderer::new(
        "null".to_owned(),
        spec,
        ends,
        shared,
        curve,
        Box::new(running),
    );
    renderer.stall_after = Duration::from_secs(600);
    (renderer, driver)
}

fn wait_for_hold(hold: &super::null::Hold) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while hold.waiting().is_none() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for null::Hold"
        );
        #[expect(clippy::disallowed_methods, reason = "test pacing")]
        // sleep: polling null::Hold without ticking the player; bounded by the deadline.
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn host_hold_longer_than_stale_does_not_close_or_deactivate_output() {
    use crate::Status;
    use std::sync::{Arc, Mutex};

    let wait_ns = |ns: u64| {
        let target = super::output::now().saturating_add(ns);
        while super::output::now() < target {
            std::thread::yield_now();
        }
    };

    // Part 1: Hold longer than STALE with OS-suspended callbacks (`null::Hold`),
    // then resume cleanly with a single re-activation and zero mid-hold deactivate.
    let (host, activates, deactivates) = counted_host();
    let hold = super::null::Hold::at(200 * 16);
    let first_device_slot = Arc::new(Mutex::new(None));
    let resumed_driver_slot = Arc::new(Mutex::new(None));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let hold = Arc::clone(&hold);
        let first_device_slot = Arc::clone(&first_device_slot);
        let resumed_driver_slot = Arc::clone(&resumed_driver_slot);
        move |_, curve, _| {
            let mut slot = first_device_slot.lock().unwrap();
            if slot.is_none() {
                let mut renderer = AudioRenderer::null_with_host(
                    AS_IS,
                    1,
                    curve,
                    host.clone(),
                    None,
                    Some(Arc::clone(&hold)),
                )?;
                renderer.stall_after = Duration::from_secs(600);
                renderer.stale_after = Duration::from_millis(50);
                *slot = Some(Arc::clone(&renderer.shared));
                Ok(renderer)
            } else {
                let (renderer, driver) = stepped_renderer_with_host(AS_IS, curve, host.clone());
                *resumed_driver_slot.lock().unwrap() = Some(driver);
                Ok(renderer)
            }
        }
    });
    let backend = super::LocalAudioBackend::new(Output::Null { speed: 1 })
        .with_host_audio(host.clone())
        .with_opener(Some(opener));
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    wait_for_hold(&hold);
    let device = first_device_slot.lock().unwrap().clone().unwrap();
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    wait_ns(100_000_000);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        Arc::strong_count(&device) > 2,
        "output closed mid-hold past STALE"
    );
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    let pos_at_resume = rig.player.state().position_ms;
    let driver = resumed_driver_slot.lock().unwrap().take().unwrap();
    rig.until(|state| {
        driver.render_into(&mut [0.0; 160]);
        state.position_ms > pos_at_resume + 50
    });
    drop(driver);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 2);

    // Part 2: Hold past STALE, then release without resuming: stays open during the
    // hold, stays paused without re-activating on release(false), and closes on tick.
    let (host, activates, deactivates) = counted_host();
    let hold = super::null::Hold::at(200 * 16);
    let first_device_slot = Arc::new(Mutex::new(None));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let hold = Arc::clone(&hold);
        let first_device_slot = Arc::clone(&first_device_slot);
        move |_, curve, _| {
            let mut renderer = AudioRenderer::null_with_host(
                AS_IS,
                1,
                curve,
                host.clone(),
                None,
                Some(Arc::clone(&hold)),
            )?;
            renderer.stall_after = Duration::from_secs(600);
            renderer.stale_after = Duration::from_millis(50);
            *first_device_slot.lock().unwrap() = Some(Arc::clone(&renderer.shared));
            Ok(renderer)
        }
    });
    let backend = super::LocalAudioBackend::new(Output::Null { speed: 1 })
        .with_host_audio(host.clone())
        .with_opener(Some(opener));
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    wait_for_hold(&hold);
    let device = first_device_slot.lock().unwrap().take().unwrap();

    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    wait_ns(100_000_000);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(Arc::strong_count(&device) > 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.release();
    rig.player
        .host_release(false, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(Arc::strong_count(&device), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_hold_longer_than_idle_close_keeps_output_open_until_unresumed_release() {
    use crate::Status;

    let (host, activates, deactivates) = counted_host();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    // Zero idle-close delay: any paused tick while unheld closes immediately.
    let mut rig = Pipeline::closing_after(&[5_000], Box::new(backend), 0);
    rig.play();
    rig.until(|state| state.position_ms > 50);
    assert!(rig.player.output_runtime().0.is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // While held, ticks past `close_output_after_ms` never close or deactivate the output.
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    for _ in 0..3 {
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    }
    assert!(
        rig.player.output_runtime().0.is_some(),
        "output closed mid-hold past idle-close delay"
    );
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Release with may_resume=true resumes cleanly with a single re-activation.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert!(rig.player.output_runtime().0.is_some());
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    assert_eq!(activates.load(Ordering::SeqCst), 2);

    // Hold again, then release without resuming: stays open during the hold,
    // then idle-closes and deactivates once on the next tick.
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        rig.player.output_runtime().0.is_some(),
        "output closed mid-hold on second interruption"
    );
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.release();
    rig.player
        .host_release(false, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Next explicit resume opens a fresh output (activating once) and a normal
    // idle close deactivates it.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert!(rig.player.output_runtime().0.is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 3);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(deactivates.load(Ordering::SeqCst), 2);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 2);
}

#[test]
fn seek_and_stop_during_first_second_of_suspended_hold_and_after_release_do_not_stall() {
    use crate::Status;

    for release_before_cmd in [false, true] {
        // Explicit seek with real `STALE` and zero wait.
        let (host, activates, deactivates) = counted_host();
        let (backend, _device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        rig.until(|_| hold.waiting().is_some());

        host.hold();
        rig.player.host_hold(true, &rig.server).unwrap();
        if release_before_cmd {
            host.release();
            rig.player
                .host_release(false, &rig.server, Some(&rig.library))
                .unwrap();
        }

        let entry = rig.player.state().current.unwrap().entry_id;
        let req = rig.request("playback.seek");
        rig.player
            .seek(req, entry, 3_000, &rig.server, Some(&rig.library))
            .unwrap();
        let state = rig.player.state();
        assert_eq!(state.status, Status::Paused);
        assert_eq!(state.position_ms, 3_000);
        assert_eq!(state.output_failing, None);
        assert!(rig.player.output_runtime().0.is_none());
        let staged = rig.staged();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].ended, None);
        if release_before_cmd {
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(deactivates.load(Ordering::SeqCst), 0);
            host.release();
            rig.player
                .host_release(false, &rig.server, Some(&rig.library))
                .unwrap();
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        }
        assert_eq!(activates.load(Ordering::SeqCst), 1);
        drop(rig);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);

        // Explicit stop with real `STALE` and zero wait.
        let (host, activates, deactivates) = counted_host();
        let (backend, _device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        rig.until(|_| hold.waiting().is_some());

        host.hold();
        rig.player.host_hold(true, &rig.server).unwrap();
        if release_before_cmd {
            host.release();
            rig.player
                .host_release(false, &rig.server, Some(&rig.library))
                .unwrap();
        }

        let req = rig.request("playback.stop");
        rig.player.stop(req, &rig.server).unwrap();
        let state = rig.player.state();
        assert_eq!(state.status, Status::Stopped);
        assert_eq!(state.output_failing, None);
        assert!(rig.player.output_runtime().0.is_none());
        let staged = rig.staged();
        assert_eq!(staged.len(), 1);
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "stopped"
        );
        if release_before_cmd {
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        } else {
            assert_eq!(deactivates.load(Ordering::SeqCst), 0);
            host.release();
            rig.player
                .host_release(false, &rig.server, Some(&rig.library))
                .unwrap();
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        }
        assert_eq!(activates.load(Ordering::SeqCst), 1);
        drop(rig);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn host_unresumed_release_idle_close_and_drop_pair_deactivation() {
    use crate::Status;

    // Non-resumable hold (e.g. headphone unplug outside a call), release(false),
    // idle close at 0 ms, then drop: 1 activate, 1 deactivate.
    let (host, activates, deactivates) = counted_host();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::closing_after(&[5_000], Box::new(backend), 0);
    rig.play();
    rig.until(|state| state.position_ms > 50);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.hold();
    rig.player.host_hold(false, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert!(rig.player.output_runtime().0.is_some());
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.release();
    rig.player
        .host_release(false, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Dropping the player while still held pays the owed deactivate once.
    let (host, activates, deactivates) = counted_host();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_hold_during_open_rolls_back_activation_once() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;

    for opener_succeeds in [true, false] {
        let (host, activates, deactivates) = counted_host();
        let opener = super::OutputOpener::new({
            let host = host.clone();
            move |_, curve, _| {
                host.hold();
                if opener_succeeds {
                    AudioRenderer::null_with_host(AS_IS, 10, curve, host.clone(), None, None)
                } else {
                    Err(RenderError::output(
                        OutputProblemReason::Unreachable,
                        None,
                        "device vanished while opening",
                    ))
                }
            }
        });
        let backend = super::LocalAudioBackend::new(Output::Null { speed: 10 })
            .with_host_audio(host.clone())
            .with_opener(Some(opener));
        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        assert_eq!(rig.player.state().status, Status::Paused);
        let expected_reason = if opener_succeeds {
            OutputProblemReason::TakenOver
        } else {
            OutputProblemReason::Unreachable
        };
        assert_eq!(
            rig.player
                .state()
                .output_failing
                .as_ref()
                .and_then(|f| f.reason),
            Some(expected_reason)
        );
        assert!(rig.player.output_runtime().0.is_none());
        assert_eq!(activates.load(Ordering::SeqCst), 1);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        drop(rig);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    }
}

#[test]
fn host_hold_during_activate_rolls_back_once_on_open_and_resume() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;
    use std::sync::{Arc, OnceLock, atomic::AtomicUsize};

    // Case A: hold lands inside the activate hook while opening a fresh output.
    let activates = Arc::new(AtomicUsize::new(0));
    let deactivates = Arc::new(AtomicUsize::new(0));
    let gate_slot: Arc<OnceLock<super::HostAudio>> = Arc::new(OnceLock::new());
    let host = super::HostAudio::new()
        .with_activate({
            let activates = Arc::clone(&activates);
            let gate_slot = Arc::clone(&gate_slot);
            move || {
                activates.fetch_add(1, Ordering::SeqCst);
                gate_slot.get().unwrap().hold();
                Ok(())
            }
        })
        .with_deactivate({
            let deactivates = Arc::clone(&deactivates);
            move || {
                deactivates.fetch_add(1, Ordering::SeqCst);
            }
        });
    let _ = gate_slot.set(host.clone());
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Case B: hold lands inside the activate hook when resuming a kept-open
    // output after an earlier hold (rolls back once, never double-deactivates).
    let activates = Arc::new(AtomicUsize::new(0));
    let deactivates = Arc::new(AtomicUsize::new(0));
    let gate_slot: Arc<OnceLock<super::HostAudio>> = Arc::new(OnceLock::new());
    let host = super::HostAudio::new()
        .with_activate({
            let activates = Arc::clone(&activates);
            let gate_slot = Arc::clone(&gate_slot);
            move || {
                let n = activates.fetch_add(1, Ordering::SeqCst) + 1;
                if n == 2 {
                    gate_slot.get().unwrap().hold();
                }
                Ok(())
            }
        })
        .with_deactivate({
            let deactivates = Arc::clone(&deactivates);
            move || {
                deactivates.fetch_add(1, Ordering::SeqCst);
            }
        });
    let _ = gate_slot.set(host.clone());
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_activation_runs_once_per_active_period_and_once_after_hold() {
    use crate::{Direction, Status};

    let (host, activates, deactivates) = counted_host();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::closing_after(&[5_000, 5_000, 5_000], Box::new(backend), 0);

    // Play -> skip -> pause -> resume -> skip all share one active session.
    rig.play();
    rig.until(|state| state.position_ms > 20);
    assert_eq!(activates.load(Ordering::SeqCst), 1);

    let entry = rig.player.state().current.unwrap().entry_id;
    let req = rig.request("playback.skip");
    rig.player
        .skip(req, entry, Direction::Next, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);

    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);

    let entry = rig.player.state().current.unwrap().entry_id;
    let req = rig.request("playback.skip");
    rig.player
        .skip(req, entry, Direction::Next, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Idle close deactivates once; resuming reopens and activates once.
    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Interruption hold does not deactivate; release re-activates exactly once;
    // a subsequent skip stays on that active session.
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(activates.load(Ordering::SeqCst), 3);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    let entry = rig.player.state().current.unwrap().entry_id;
    let req = rig.request("playback.skip");
    rig.player
        .skip(
            req,
            entry,
            Direction::Previous,
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert_eq!(activates.load(Ordering::SeqCst), 3);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_hold_unplug_during_call_and_outside_call_prevent_auto_resume() {
    use crate::Status;

    let host = super::HostAudio::new();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);

    // Call begins (resumable), then headphones unplug during the call (non-resumable).
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    rig.player.host_hold(false, &rig.server).unwrap();
    assert!(host.is_held());

    // Call ends with may_resume=true, but unplug cleared resume intent.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // User resumes explicitly, then unplugs headphones outside a call.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    host.hold();
    rig.player.host_hold(false, &rig.server).unwrap();
    host.release();
    rig.player
        .host_release(false, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // A later explicit resume works immediately.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
}

#[test]
fn cross_machine_pause_and_controller_commands_during_hold_clear_resume() {
    use crate::Status;

    let host = super::HostAudio::new();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000, 5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);

    // Call begins while playing.
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Another controller sends pause while already paused: clears host_resume.
    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Call ends with may_resume=true: stays paused.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Resume, interrupt again, seek during hold -> release stays paused.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    let current_entry = rig.player.state().current.unwrap().entry_id;
    let req = rig.request("playback.seek");
    rig.player
        .seek(req, current_entry, 500, &rig.server, Some(&rig.library))
        .unwrap();
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Denied release (`may_resume=false`) clears resume intent so a later
    // hold/release while already paused does not start playback.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    host.release();
    rig.player
        .host_release(false, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);

    // Resume, interrupt again, then stop during hold -> release stays stopped.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    let req = rig.request("playback.stop");
    rig.player.stop(req, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Stopped);
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Stopped);
}

#[test]
fn refused_starts_while_held_report_taken_over_and_close_listens_as_output_lost() {
    use crate::{AddTracks, ContextKind, Place, Status};
    use ritornel_contract::OutputProblemReason;

    let host = super::HostAudio::new();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000, 5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);

    // Hold while playing, then attempt resume on PausedLoaded (check_unchanged).
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    let open = rig.staged();
    assert_eq!(open.len(), 1);
    assert!(open[0].ended.is_none());

    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    let state = rig.player.state();
    assert_eq!(state.status, Status::Paused);
    assert_eq!(
        state.output_failing.as_ref().and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );

    // play while held is refused as TakenOver.
    rig.play();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );

    // jump while held is refused as TakenOver.
    let second_entry = rig.player.window(crate::Order::Queue, 0, 10).entries[1].0;
    let req = rig.request("playback.jump");
    rig.player
        .jump(req, second_entry, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );

    // Clear queue, then add with play_if_empty=true while held -> adds track, refuses start.
    let req = rig.request("queue.clear");
    rig.player.clear(req, None, &rig.server).unwrap();
    let req = rig.request("queue.add");
    rig.player
        .add(
            req,
            None,
            AddTracks {
                known: false,
                tracks: vec![rig.appearances[0]],
                place: Place::End,
                context: (ContextKind::Manual, None),
                actor: None,
                play_if_empty: true,
            },
            &rig.server,
            Some(&rig.library),
        )
        .unwrap();
    assert_eq!(rig.player.state().queue_length, 1);
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );

    // Releasing hold does not auto-resume after controller commands, and explicit resume works.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert!(rig.player.state().output_failing.is_none());
}

#[test]
fn activation_failure_refuses_starts_and_deactivation_runs_on_idle_close() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let allow = Arc::new(AtomicBool::new(false));
    let activates = Arc::new(AtomicUsize::new(0));
    let deactivates = Arc::new(AtomicUsize::new(0));
    let host = super::HostAudio::new()
        .with_activate({
            let allow = Arc::clone(&allow);
            let activates = Arc::clone(&activates);
            move || {
                activates.fetch_add(1, Ordering::SeqCst);
                if allow.load(Ordering::SeqCst) {
                    Ok(())
                } else {
                    Err("audio session denied".to_owned())
                }
            }
        })
        .with_deactivate({
            let deactivates = Arc::clone(&deactivates);
            move || {
                deactivates.fetch_add(1, Ordering::SeqCst);
            }
        });
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::closing_after(&[5_000], Box::new(backend), 0);

    // First play fails activation -> refused with TakenOver, output never opened.
    rig.play();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Allow activation -> resume opens output and plays.
    allow.store(true, Ordering::SeqCst);
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    rig.until(|state| state.position_ms > 50);

    // Pause + tick closes idle output (close_output_after_ms == 0) and calls deactivate.
    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Deny activation again -> resuming PausedHeld refuses as TakenOver & closes held listen.
    allow.store(false, Ordering::SeqCst);
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
}

#[test]
fn host_reset_tears_down_output_closes_listen_as_output_lost_and_clears_resume() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let activates = Arc::new(AtomicUsize::new(0));
    let deactivates = Arc::new(AtomicUsize::new(0));
    let host = super::HostAudio::new()
        .with_activate({
            let activates = Arc::clone(&activates);
            move || {
                activates.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        })
        .with_deactivate({
            let deactivates = Arc::clone(&deactivates);
            move || {
                deactivates.fetch_add(1, Ordering::SeqCst);
            }
        });
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);
    assert_eq!(activates.load(Ordering::SeqCst), 1);

    // Hold as resumable, then trigger a media-services reset.
    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    host.mark_lost();
    rig.player.host_reset(&rig.server).unwrap();

    assert!(!host.is_lost());
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Lost)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );

    // Releasing hold does not auto-resume after a reset or double-deactivate.
    host.release();
    rig.player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Next user Play opens a fresh output and continues cleanly.
    let req = rig.request("playback.resume");
    rig.player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Playing);
    assert!(rig.player.state().output_failing.is_none());
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 2);
}

#[test]
fn host_managed_stream_invalidation_while_paused_closes_quietly_and_reopens_on_play() {
    use crate::{PlayerEvent, Status};
    use std::sync::Arc;

    // Gate attached, paused, unheld, StreamInvalidated (both via tick and via
    // direct resume before tick): no output problem, no failed entry, listen
    // stays open, Play opens a fresh stream with one activation, and activates
    // and deactivates pair 1:1.
    for tick_before_play in [true, false] {
        let (host, activates, deactivates) = counted_host();
        let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        rig.until(|_| hold.waiting().is_some());
        assert_eq!(activates.load(Ordering::SeqCst), 1);
        assert_eq!(deactivates.load(Ordering::SeqCst), 0);

        // Plain pause (or non-resumable hold + immediate release, leaving unheld paused).
        host.hold();
        rig.player.host_hold(false, &rig.server).unwrap();
        host.release();
        rig.player
            .host_release(false, &rig.server, Some(&rig.library))
            .unwrap();
        assert_eq!(rig.player.state().status, Status::Paused);
        assert_eq!(deactivates.load(Ordering::SeqCst), 0);

        device.record_stream_invalidation();
        if tick_before_play {
            let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, PlayerEvent::Failed { .. })),
                "paused invalidation must not fail the track: {events:?}"
            );
            assert_eq!(Arc::strong_count(&device), 1);
            assert!(rig.player.output_runtime().0.is_none());
            assert_eq!(rig.player.state().status, Status::Paused);
            assert_eq!(rig.player.state().output_failing, None);
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
            let staged = rig.staged();
            assert_eq!(staged.len(), 1);
            assert_eq!(staged[0].ended, None);
        }

        let req = rig.request("playback.resume");
        let done = rig
            .player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        assert!(
            !done
                .events
                .iter()
                .any(|e| matches!(e, PlayerEvent::Failed { .. }))
        );
        assert_eq!(Arc::strong_count(&device), 1);
        assert_eq!(rig.player.state().status, Status::Playing);
        assert_eq!(rig.player.state().output_failing, None);
        assert!(rig.player.output_runtime().0.is_some());
        assert_eq!(activates.load(Ordering::SeqCst), 2);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        let pos_at_resume = rig.player.state().position_ms;
        rig.until(|state| state.position_ms > pos_at_resume + 50);
        let staged = rig.staged();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].ended, None);
        drop(rig);
        assert_eq!(deactivates.load(Ordering::SeqCst), 2);
    }
}

#[test]
fn host_managed_stream_invalidation_while_playing_reopens_once_and_bounds_repeat() {
    use crate::{PlayerEvent, Status};
    use ritornel_contract::OutputProblemReason;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Arc, Mutex};

    let (host, activates, deactivates) = counted_host();
    let second_slot = Arc::new(Mutex::new(None));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let second_slot = Arc::clone(&second_slot);
        move |_, curve, _| {
            let (mut renderer, driver) = stepped_renderer_with_host(AS_IS, curve, host.clone());
            renderer.stall_after = Duration::from_millis(500);
            renderer.stale_after = super::STALE;
            let shared = Arc::clone(&renderer.shared);
            *second_slot.lock().unwrap() = Some((shared, driver));
            Ok(renderer)
        }
    });
    let (mut backend, first_device, first_hold) =
        on_demand_held_with_host(200, super::STALE, host.clone());
    backend = backend.with_opener(Some(opener));
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    wait_for_hold(&first_hold);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // First StreamInvalidated while playing -> reopened once under the track,
    // keeping the active host session intact without deactivate/re-activate.
    first_device.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. })),
        "first playing invalidation must reopen quietly: {events:?}"
    );
    assert_eq!(Arc::strong_count(&first_device), 1);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    let (second_device, second_driver) = second_slot.lock().unwrap().take().unwrap();
    let pos_after_reopen = rig.player.state().position_ms;
    rig.until(|state| {
        second_driver.render_into(&mut [0.0; 160]);
        state.position_ms > pos_after_reopen + 50
    });
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].ended, None);

    // Second StreamInvalidated in the same play -> once-per-play guard prevents
    // a second reopen; because the stream stops taking frames, it falls to
    // the bounded stall rule and pays the single owed deactivation.
    second_driver.render_into(&mut [0.0; 160]);
    second_device.record_stream_invalidation();
    let _ = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    drop(second_driver);
    rig.until(|state| state.status == Status::Paused);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Lost)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Failed stale rebuild while unheld (opener error) takes the ordinary
    // output-failure path, pays the single owed deactivation, and does not
    // leave the player in `PausedHeld` with `host_resume` armed.
    let (host, activates, deactivates) = counted_host();
    let rebuilds = Arc::new(AtomicUsize::new(0));
    let failing_opener = super::OutputOpener::new({
        let host = host.clone();
        let rebuilds = Arc::clone(&rebuilds);
        move |_, curve, _| {
            if rebuilds.fetch_add(1, Ordering::SeqCst) == 0 {
                return Err(RenderError::output(
                    OutputProblemReason::Unreachable,
                    None,
                    "device unavailable on rebuild",
                ));
            }
            AudioRenderer::null_with_host(AS_IS, 1, curve, host.clone(), None, None)
        }
    });
    let (mut backend, first_device, first_hold) =
        on_demand_held_with_host(200, super::STALE, host.clone());
    backend = backend.with_opener(Some(failing_opener));
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|_| first_hold.waiting().is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    first_device.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. })),
        "unheld failed stale rebuild must report PlayerEvent::Failed: {events:?}"
    );
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Unreachable)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    // Must not have armed `host_resume`: a release must not auto-resume.
    let _ = rig
        .player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Unreachable)
    );
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_managed_stream_invalidation_while_held_waits_for_release_and_reopens_cleanly() {
    use crate::{PlayerEvent, Status};
    use std::sync::Arc;

    // Subcase A: non-resumable hold -> StreamInvalidated -> tick while held
    // (quiet, no output problem, no mid-hold deactivate) -> release(false) ->
    // tick (closes quietly, deactivates once) -> Play (activates once, fresh stream).
    for tick_after_release in [true, false] {
        let (host, activates, deactivates) = counted_host();
        let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        rig.until(|_| hold.waiting().is_some());

        host.hold();
        rig.player.host_hold(false, &rig.server).unwrap();
        device.record_stream_invalidation();
        let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, PlayerEvent::Failed { .. }))
        );
        assert_eq!(rig.player.state().status, Status::Paused);
        assert_eq!(rig.player.state().output_failing, None);
        assert_eq!(deactivates.load(Ordering::SeqCst), 0);
        let staged = rig.staged();
        assert_eq!(staged.len(), 1);
        assert_eq!(staged[0].ended, None);

        host.release();
        rig.player
            .host_release(false, &rig.server, Some(&rig.library))
            .unwrap();
        if tick_after_release {
            let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, PlayerEvent::Failed { .. }))
            );
            assert_eq!(Arc::strong_count(&device), 1);
            assert!(rig.player.output_runtime().0.is_none());
            assert_eq!(rig.player.state().status, Status::Paused);
            assert_eq!(rig.player.state().output_failing, None);
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        }

        let req = rig.request("playback.resume");
        let done = rig
            .player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        assert!(
            !done
                .events
                .iter()
                .any(|e| matches!(e, PlayerEvent::Failed { .. }))
        );
        assert_eq!(Arc::strong_count(&device), 1);
        assert_eq!(rig.player.state().status, Status::Playing);
        assert_eq!(rig.player.state().output_failing, None);
        assert!(rig.player.output_runtime().0.is_some());
        assert_eq!(activates.load(Ordering::SeqCst), 2);
        assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        let pos_at_resume = rig.player.state().position_ms;
        rig.until(|state| state.position_ms > pos_at_resume + 50);
        drop(rig);
        assert_eq!(deactivates.load(Ordering::SeqCst), 2);
    }

    // Subcase B: resumable hold -> StreamInvalidated -> tick while held ->
    // release(true) closes old stream and reopens a fresh stream cleanly.
    let (host, activates, deactivates) = counted_host();
    let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|_| hold.waiting().is_some());

    host.hold();
    rig.player.host_hold(true, &rig.server).unwrap();
    device.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    host.release();
    let events = rig
        .player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(Arc::strong_count(&device), 1);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(activates.load(Ordering::SeqCst), 2);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    let pos_at_resume = rig.player.state().position_ms;
    rig.until(|state| state.position_ms > pos_at_resume + 50);
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].ended, None);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 2);
}

#[test]
fn host_managed_device_unavailable_still_reports_output_lost() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;

    let (host, activates, deactivates) = counted_host();
    let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 1);

    // DeviceNotAvailable / HostUnavailable sets `shared.lost` even with a host gate.
    device.lost.store(true, Ordering::SeqCst);
    rig.until(|state| state.status == Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Lost)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn unmanaged_stream_invalidation_still_reports_output_lost() {
    use crate::Status;
    use ritornel_contract::OutputProblemReason;
    use std::sync::Arc;

    // No HostAudio gate attached (desktop/hub): StreamInvalidated stays a real loss.
    let (opened, _, hold) = AudioRenderer::held(AS_IS, 2, 16_000).unwrap();
    let device = Arc::clone(&opened.shared);
    let mut backend = super::LocalAudioBackend::new(Output::Null { speed: 10 });
    backend.opened = Some(opened);
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    rig.until(|_| hold.waiting().is_some());

    device.record_stream_invalidation();
    rig.until(|state| state.status == Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::Lost)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );
}

#[test]
fn host_managed_running_stream_survives_seek_after_invalidation_and_early_reopen_invalidation() {
    use crate::{PlayerEvent, Status};
    use std::sync::{Arc, Mutex};

    // Sequence 1: running stream (no hold) -> invalidated -> reopened ->
    // invalidated again while still calling back -> seek stays Playing with
    // open listen and no output problem.
    let (host, activates, deactivates) = counted_host();
    let opened_shared: Arc<Mutex<Vec<Arc<super::output::Shared>>>> = Arc::new(Mutex::new(vec![]));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let opened_shared = Arc::clone(&opened_shared);
        move |_, curve, _| {
            let renderer =
                AudioRenderer::null_with_host(AS_IS, 10, curve, host.clone(), None, None)?;
            opened_shared
                .lock()
                .unwrap()
                .push(Arc::clone(&renderer.shared));
            Ok(renderer)
        }
    });
    let backend = super::LocalAudioBackend::new(Output::Null { speed: 10 })
        .with_host_audio(host.clone())
        .with_opener(Some(opener));
    let mut rig = Pipeline::new(&[10_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);
    assert_eq!(activates.load(Ordering::SeqCst), 1);

    let first = opened_shared.lock().unwrap()[0].clone();
    first.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(opened_shared.lock().unwrap().len(), 2);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Second invalidation on the still-running reopened stream, then seek.
    let second = opened_shared.lock().unwrap()[1].clone();
    second.record_stream_invalidation();
    let entry = rig.player.state().current.unwrap().entry_id;
    let req = rig.request("playback.seek");
    let done = rig
        .player
        .seek(req, entry, 3_000, &rig.server, Some(&rig.library))
        .unwrap();
    assert!(
        !done
            .events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. })),
        "seek on still-running invalidated stream failed: {:?}",
        done.events
    );
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().output_failing, None);
    assert!(rig.player.state().position_ms >= 3_000);
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].ended, None);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);

    // Sequence 4: playing -> invalidated -> reopened stream invalidated before
    // its first callback -> wait_for still lets the running callback install it
    // so playback stays Playing with open listen and no output problem.
    let (host, activates, deactivates) = counted_host();
    let opened_shared: Arc<Mutex<Vec<Arc<super::output::Shared>>>> = Arc::new(Mutex::new(vec![]));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let opened_shared = Arc::clone(&opened_shared);
        move |_, curve, _| {
            let renderer =
                AudioRenderer::null_with_host(AS_IS, 10, curve, host.clone(), None, None)?;
            let mut list = opened_shared.lock().unwrap();
            if list.len() == 1 {
                renderer.shared.record_stream_invalidation();
            }
            list.push(Arc::clone(&renderer.shared));
            Ok(renderer)
        }
    });
    let backend = super::LocalAudioBackend::new(Output::Null { speed: 10 })
        .with_host_audio(host.clone())
        .with_opener(Some(opener));
    let mut rig = Pipeline::new(&[10_000], Box::new(backend));
    rig.play();
    rig.until(|state| state.position_ms > 50);

    let first = opened_shared.lock().unwrap()[0].clone();
    first.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    let pos_after = rig.player.state().position_ms;
    rig.until(|state| state.position_ms > pos_after + 50);
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(staged[0].ended, None);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

mod teardown {
    use std::sync::Arc;

    use super::*;
    use crate::Status;

    pub(super) const WAIT_DEADLINE: Duration = Duration::from_secs(60);

    /// Wraps a stepped output and drains buffered frames inside `Drop`, forcing
    /// the callback to run right as `AudioRenderer::running` is dropped.
    #[derive(Debug)]
    pub(super) struct DrainOnDrop {
        inner: Box<dyn super::super::Running>,
        driver: super::super::StepDriver,
        observe_stop: Option<(Arc<AtomicBool>, Arc<AtomicBool>)>,
        arm_loss_on_control: Option<(Arc<AtomicBool>, Arc<super::super::output::Shared>)>,
        hold_on_control: Option<(Arc<AtomicBool>, super::super::HostAudio)>,
        pub(super) ignore_control: Option<Arc<AtomicBool>>,
        pub(super) drop_frames: Option<usize>,
    }

    impl DrainOnDrop {
        pub(super) fn new(
            inner: Box<dyn super::super::Running>,
            driver: super::super::StepDriver,
        ) -> Self {
            Self {
                inner,
                driver,
                observe_stop: None,
                arm_loss_on_control: None,
                hold_on_control: None,
                ignore_control: None,
                drop_frames: None,
            }
        }
    }

    impl super::super::Running for DrainOnDrop {
        fn notify_control(&self) {
            if let Some(ignore) = &self.ignore_control
                && ignore.load(Ordering::SeqCst)
            {
                return;
            }
            if let Some((armed, host)) = &self.hold_on_control
                && armed.load(Ordering::SeqCst)
            {
                host.hold();
            }
            if let Some((armed, shared)) = &self.arm_loss_on_control
                && armed.load(Ordering::SeqCst)
            {
                shared.lost.store(true, Ordering::SeqCst);
                return;
            }
            self.inner.notify_control();
        }
    }

    impl Drop for DrainOnDrop {
        fn drop(&mut self) {
            if let Some((decoder_stop, saw_stopped)) = &self.observe_stop {
                saw_stopped.store(decoder_stop.load(Ordering::SeqCst), Ordering::SeqCst);
            }
            match self.drop_frames {
                Some(0) => {}
                Some(frames) => {
                    let mut buf = vec![0.0_f32; frames];
                    self.driver.render_into(&mut buf);
                }
                None => {
                    let mut buf = [0.0_f32; 4_096];
                    for _ in 0..8 {
                        self.driver.render_into(&mut buf);
                    }
                }
            }
        }
    }

    /// A running handle that never drains the control inbox, so 64 queued
    /// control messages fill the ring and force `send()` to time out.
    #[derive(Debug)]
    struct UnresponsiveRunning;

    impl super::super::Running for UnresponsiveRunning {}

    pub(super) fn stepped_teardown_renderer(
        host: super::super::HostAudio,
    ) -> (AudioRenderer, super::super::StepDriver) {
        let (mut renderer, driver) =
            stepped_renderer_with_host(AS_IS, super::super::VolumeCurve::default(), host);
        renderer.stale_after = Duration::MAX;
        (renderer, driver)
    }

    pub(super) fn render_until_audio(driver: &super::super::StepDriver) {
        let mut buf = [0.0_f32; 256];
        let deadline = Instant::now() + WAIT_DEADLINE;
        loop {
            assert!(Instant::now() < deadline, "track never produced audio");
            driver.render_into(&mut buf);
            if buf.iter().any(|sample| *sample != 0.0) {
                return;
            }
            std::thread::yield_now();
        }
    }

    fn armed_loss_renderer(
        wav: &Path,
        host: super::super::HostAudio,
    ) -> (AudioRenderer, super::super::StepDriver, Arc<AtomicBool>) {
        let (mut renderer, driver) = stepped_teardown_renderer(host);
        let armed = Arc::new(AtomicBool::new(false));
        let inner = renderer.running.take().unwrap();
        let mut wrap = DrainOnDrop::new(inner, driver.clone());
        wrap.arm_loss_on_control = Some((Arc::clone(&armed), Arc::clone(&renderer.shared)));
        renderer.running = Some(Box::new(wrap));
        renderer.load(wav, facts(wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        render_until_audio(&driver);
        armed.store(true, Ordering::SeqCst);
        (renderer, driver, armed)
    }

    fn drain_lingering_and_ended(
        renderer: &mut AudioRenderer,
        driver: &super::super::StepDriver,
    ) -> Vec<(u64, End)> {
        let mut buf = [0.0_f32; 4_096];
        for _ in 0..8 {
            driver.render_into(&mut buf);
        }
        renderer
            .drain()
            .into_iter()
            .filter_map(|event| match event {
                Event::Ended { span, end, .. } => Some((span, end)),
                _ => None,
            })
            .collect()
    }

    fn failed_decoder_half_played(wav: &Path, queued_span: Option<u64>) -> AudioRenderer {
        let (mut renderer, driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        let ignore = Arc::new(AtomicBool::new(false));
        let inner = renderer.running.take().unwrap();
        let mut wrap = DrainOnDrop::new(inner, driver.clone());
        wrap.ignore_control = Some(Arc::clone(&ignore));
        renderer.running = Some(Box::new(wrap));
        renderer.load(wav, facts(wav), &NO_META, 0, 1).unwrap();
        if let Some(next_span) = queued_span {
            assert!(
                renderer
                    .queue_next(wav, facts(wav), &NO_META, next_span)
                    .unwrap()
                    .is_some()
            );
        }
        renderer.play();

        let deadline = Instant::now() + WAIT_DEADLINE;
        while renderer
            .decoding
            .as_ref()
            .and_then(|d| d.decoder.thread.as_ref())
            .is_none_or(|t| !t.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "decoder never finished short wav"
            );
            std::thread::yield_now();
        }
        renderer.decoding.as_mut().unwrap().decoder.join();
        renderer.decoding.as_mut().unwrap().decoder.failed = Some("corrupt frame".to_owned());

        let mut half = [0.0_f32; 800];
        assert_eq!(driver.render_into(&mut half), 800);

        ignore.store(true, Ordering::SeqCst);
        for _ in 0..64 {
            renderer.set_volume(0.5);
        }
        renderer
    }

    #[test]
    fn abandon_stops_running_output_before_retiring_decoder() {
        // Part 1: observe the decoder's stop flag inside `running`'s drop to
        // pin shutdown order (running dropped before decoder stop, decoder
        // stopped afterwards) independently of `collect()`'s `running` guard.
        {
            let scratch = crate::testing::scratch();
            let wav = scratch.path().join("track.wav");
            short_wav(&wav, 80_000);

            let host = super::super::HostAudio::new();
            let (mut renderer, driver) = stepped_teardown_renderer(host);
            renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
            renderer.play();
            render_until_audio(&driver);

            let decoder_stop = Arc::clone(&renderer.decoding.as_ref().unwrap().decoder.stop);
            let saw_stopped_during_drop = Arc::new(AtomicBool::new(true));
            let inner = renderer.running.take().unwrap();
            let mut wrap = DrainOnDrop::new(inner, driver);
            wrap.observe_stop = Some((
                Arc::clone(&decoder_stop),
                Arc::clone(&saw_stopped_during_drop),
            ));
            renderer.running = Some(Box::new(wrap));

            renderer.shared.record_stream_invalidation();
            renderer.unload();
            assert!(
                !saw_stopped_during_drop.load(Ordering::SeqCst),
                "abandon must drop `running` before setting the decoder stop flag"
            );
            assert!(
                decoder_stop.load(Ordering::SeqCst),
                "abandon must stop the decoder after dropping `running`"
            );
            let events = renderer.drain();
            let ended: Vec<_> = events
                .iter()
                .filter_map(|event| match event {
                    Event::Ended { span, end, .. } => Some((*span, end.clone())),
                    _ => None,
                })
                .collect();
            assert_eq!(ended, [(1, End::Replaced)], "events: {events:?}");
        }

        // Part 2: end-to-end stale reopen keeps the single open listen instead
        // of closing it as finished and opening a second listen.
        let host = super::super::HostAudio::new();
        let (mut first, first_driver) = stepped_teardown_renderer(host.clone());
        let first_shared = Arc::clone(&first.shared);
        let inner = first.running.take().unwrap();
        first.running = Some(Box::new(DrainOnDrop::new(inner, first_driver.clone())));

        let reopened_driver: Arc<std::sync::Mutex<Option<super::super::StepDriver>>> =
            Arc::new(std::sync::Mutex::new(None));
        let opener = super::super::OutputOpener::new({
            let host = host.clone();
            let reopened_driver = Arc::clone(&reopened_driver);
            move |_, curve, _| {
                let (mut renderer, driver) = stepped_renderer_with_host(AS_IS, curve, host.clone());
                renderer.stale_after = Duration::MAX;
                *reopened_driver.lock().unwrap() = Some(driver);
                Ok(renderer)
            }
        });
        let mut backend = super::super::LocalAudioBackend::new(Output::Null { speed: 1 })
            .with_host_audio(host)
            .with_opener(Some(opener));
        backend.opened = Some(first);

        let mut rig = Pipeline::new(&[5_000], Box::new(backend));
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        assert_eq!(rig.player.state().status, Status::Playing);
        assert_eq!(rig.staged().len(), 1);
        assert_eq!(rig.staged()[0].ended, None);

        // Invalidate while still playing mid-track: tick closes via abandon() and reopens.
        first_shared.record_stream_invalidation();
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("stale tick should reopen output");
        render_until_audio(&second_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Playing);
        assert_eq!(rig.player.state().output_failing, None);
        let staged = rig.staged();
        assert_eq!(
            staged.len(),
            1,
            "teardown must not close the active listen as finished and open a second one: \
             {staged:?}"
        );
        assert_eq!(staged[0].ended, None);
    }

    #[test]
    fn lingering_callback_after_abandon_cannot_emit_spurious_drain() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        let host = super::super::HostAudio::new();
        let (mut renderer, driver) = stepped_teardown_renderer(host);
        renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        render_until_audio(&driver);

        // Abandon while mid-track.
        renderer.shared.record_stream_invalidation();
        renderer.unload();

        // Simulate a lingering OS callback (e.g. CoreAudio monitor holding an
        // upgraded stream Arc, or a stream close that timed out) draining the
        // ring after the decoder has already been stopped.
        let ended = drain_lingering_and_ended(&mut renderer, &driver);
        assert_eq!(ended, [(1, End::Replaced)]);
        assert!(renderer.drain().is_empty());
    }

    #[test]
    fn send_after_abandon_does_not_queue_messages() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        let host = super::super::HostAudio::new();
        let (mut renderer, driver) = stepped_teardown_renderer(host);
        renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        render_until_audio(&driver);

        renderer.shared.record_stream_invalidation();
        renderer.unload();
        assert!(renderer.running.is_none());

        let free_before = renderer.ends.control.slots();
        let plays_before = renderer.plays;
        renderer.play();
        renderer.pause();
        renderer.set_volume(0.5);
        assert_eq!(renderer.ends.control.slots(), free_before);
        assert_eq!(renderer.plays, plays_before);
    }

    #[test]
    fn load_on_full_control_queue_leaves_no_orphan_decoder_or_span() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        // Full 64-slot control queue makes `load_opened`'s `pause()` time out
        // and abandon the output; `begin()` must fail before building a
        // decoder or recording a span.
        let (mut renderer, _driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        renderer.running = Some(Box::new(UnresponsiveRunning));
        for _ in 0..64 {
            renderer.set_volume(0.5);
        }
        let err = renderer
            .load(&wav, facts(&wav), &NO_META, 0, 1)
            .unwrap_err();
        assert!(err.is_output(), "unexpected error: {err:?}");
        assert!(renderer.running.is_none());
        assert!(renderer.decoding.is_none());
        assert!(renderer.given.is_empty());
        assert!(renderer.output_runtime().is_none());
        assert_eq!(renderer.shared.ring_frames(), (0, 0));

        renderer.unload();
        assert!(renderer.decoding.is_none());
        assert!(renderer.given.is_empty());
        assert!(renderer.output_runtime().is_none());
        let events = renderer.drain();
        assert!(
            events.is_empty(),
            "begin() on an already-abandoned output must not create a span: {events:?}"
        );
    }

    #[test]
    fn abandon_with_no_running_handle_still_cleans_up_backstop() {
        // Production `begin()` refuses to build on `running == None`; this test
        // pins `abandon()`'s unconditional cleanup as a backstop.
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        let (mut renderer, driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        render_until_audio(&driver);

        let decoder_stop = Arc::clone(&renderer.decoding.as_ref().unwrap().decoder.stop);
        renderer.running = None;
        renderer.abandon();
        assert!(decoder_stop.load(Ordering::SeqCst));
        assert!(renderer.decoding.is_none());
        assert!(renderer.given.is_empty());
        assert!(renderer.output_runtime().is_none());
        assert_eq!(renderer.shared.ring_frames(), (0, 0));
        let ended = drain_lingering_and_ended(&mut renderer, &driver);
        assert_eq!(ended, [(1, End::Replaced)]);
    }

    #[test]
    fn abandon_while_held_and_playing_pauses_without_queueing() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        // Without a hold, `abandon()` during a failed seek leaves `playing`
        // untouched and emits no `RemotePaused`.
        {
            let host = super::super::HostAudio::new();
            let (mut renderer, _driver, _armed) = armed_loss_renderer(&wav, host);
            assert!(renderer.seek(1, 2_000, 2).is_err());
            assert!(renderer.playing);
            let events = renderer.drain();
            assert!(
                !events
                    .iter()
                    .any(|event| matches!(event, Event::RemotePaused)),
                "unexpected RemotePaused without a hold: {events:?}"
            );
        }

        // With a hold beginning between `seek()`'s initial `collect()` and
        // `abandon()`, the pre-drop read sets `playing = false` and emits
        // `RemotePaused` before the span's `Ended`, while `send(Pause)`
        // queues nothing on the dead output.
        {
            let host = super::super::HostAudio::new();
            let (mut renderer, driver) = stepped_teardown_renderer(host.clone());
            let armed = Arc::new(AtomicBool::new(false));
            let inner = renderer.running.take().unwrap();
            let mut wrap = DrainOnDrop::new(inner, driver.clone());
            wrap.arm_loss_on_control = Some((Arc::clone(&armed), Arc::clone(&renderer.shared)));
            wrap.hold_on_control = Some((Arc::clone(&armed), host));
            renderer.running = Some(Box::new(wrap));
            renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
            renderer.play();
            render_until_audio(&driver);
            armed.store(true, Ordering::SeqCst);

            assert!(renderer.seek(1, 2_000, 2).is_err());
            assert!(!renderer.playing);
            assert_eq!(
                renderer.ends.control.slots(),
                renderer.ends.control.buffer().capacity(),
                "send(Pause) during abandon must not queue a message on a dead output"
            );
            let events = renderer.drain();
            let paused_at = events
                .iter()
                .position(|event| matches!(event, Event::RemotePaused))
                .expect("hold before abandon must emit RemotePaused");
            let ended_at = events
                .iter()
                .position(|event| {
                    matches!(
                        event,
                        Event::Ended {
                            span: 1,
                            end: End::Replaced,
                            ..
                        }
                    )
                })
                .expect("abandoned seek must end span 1 as Replaced");
            assert!(
                paused_at < ended_at,
                "RemotePaused must precede span 1 Ended so the recorder counts the pause: \
                 {events:?}"
            );
        }

        // End-to-end through the player pipeline: the staged listen records
        // `pause_count == 1` with end reason `output_lost`.
        {
            let host = super::super::HostAudio::new();
            let (mut first, first_driver) = stepped_teardown_renderer(host.clone());
            let armed = Arc::new(AtomicBool::new(false));
            let inner = first.running.take().unwrap();
            let mut wrap = DrainOnDrop::new(inner, first_driver.clone());
            wrap.arm_loss_on_control = Some((Arc::clone(&armed), Arc::clone(&first.shared)));
            wrap.hold_on_control = Some((Arc::clone(&armed), host.clone()));
            first.running = Some(Box::new(wrap));

            let mut backend = super::super::LocalAudioBackend::new(Output::Null { speed: 1 })
                .with_host_audio(host);
            backend.opened = Some(first);

            let mut rig = Pipeline::new(&[5_000], Box::new(backend));
            rig.play();
            render_until_audio(&first_driver);
            rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            assert_eq!(rig.player.state().status, Status::Playing);

            let entry = rig.player.state().current.unwrap().entry_id;
            armed.store(true, Ordering::SeqCst);
            let req = rig.request("playback.seek");
            rig.player
                .seek(req, entry, 2_000, &rig.server, Some(&rig.library))
                .unwrap();

            let staged = rig.staged();
            assert_eq!(staged.len(), 1, "staged: {staged:?}");
            assert_eq!(staged[0].heard.pause_count, 1, "staged: {staged:?}");
            assert_eq!(
                staged[0].ended.as_ref().unwrap().end_reason.as_str(),
                "output_lost"
            );
        }
    }

    #[test]
    fn unload_abandon_preserves_decoder_failure_instead_of_drain() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        // `unload()`'s `send(Clear)` times out and calls `abandon()` while
        // `DrainOnDrop` drains the failed decoder's remaining frames.
        let mut renderer = failed_decoder_half_played(&wav, None);
        renderer.unload();
        let events = renderer.drain();
        let ended: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Ended { span, end, .. } => Some((*span, end.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ended,
            [(1, End::Failed("corrupt frame".to_owned()))],
            "events: {events:?}"
        );
    }

    #[test]
    fn seek_abandon_preserves_decoder_failure_instead_of_drain() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        // `seek(1, 0, 2)`'s `send(Install)` times out and calls `abandon()`
        // while `DrainOnDrop` drains the outgoing failed decoder's remaining
        // frames.
        let mut renderer = failed_decoder_half_played(&wav, None);
        assert!(renderer.seek(1, 0, 2).is_err());
        assert!(renderer.decoding.is_none());
        assert!(renderer.retiring.is_none());
        let events = renderer.drain();
        let ended: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Ended { span, end, .. } => Some((*span, end.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ended,
            [
                (1, End::Failed("corrupt frame".to_owned())),
                (2, End::Replaced),
            ],
            "events: {events:?}"
        );
    }

    #[test]
    fn seek_abandon_preserves_joined_queued_decoder_failure() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        // Span 1 has queued span 3 on the same retiring decoder, which failed
        // on span 3. During `seek(1, 0, 2)`'s abandon, `DrainOnDrop` joins 1
        // into 3 and drains 3; `joined()` must advance `self.retiring` so
        // `failure(3)` reports `Failed` rather than `Drained`.
        let mut renderer = failed_decoder_half_played(&wav, Some(3));
        assert!(renderer.seek(1, 0, 2).is_err());
        assert!(renderer.decoding.is_none());
        assert!(renderer.retiring.is_none());
        let events = renderer.drain();
        let ended: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Ended { span, end, .. } => Some((*span, end.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(
            ended,
            [
                (1, End::Joined { next: 3 }),
                (3, End::Failed("corrupt frame".to_owned())),
                (2, End::Replaced),
            ],
            "events: {events:?}"
        );
    }

    #[test]
    fn drop_stops_running_output_before_retiring_decoder() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        let (mut renderer, driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        render_until_audio(&driver);

        let decoder_stop = Arc::clone(&renderer.decoding.as_ref().unwrap().decoder.stop);
        let saw_stopped_during_drop = Arc::new(AtomicBool::new(true));
        let inner = renderer.running.take().unwrap();
        let mut wrap = DrainOnDrop::new(inner, driver);
        wrap.observe_stop = Some((
            Arc::clone(&decoder_stop),
            Arc::clone(&saw_stopped_during_drop),
        ));
        renderer.running = Some(Box::new(wrap));

        drop(renderer);
        assert!(
            !saw_stopped_during_drop.load(Ordering::SeqCst),
            "Drop must stop `running` before setting the decoder stop flag"
        );
        assert!(
            decoder_stop.load(Ordering::SeqCst),
            "Drop must stop the decoder after dropping `running`"
        );
    }

    #[test]
    fn frames_drained_during_teardown_end_the_span_as_drained() {
        // The decoder reached the end of the file before teardown, and the last
        // frames finish draining during `drop(running)` inside `abandon()`.
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);
        let host = super::super::HostAudio::new();
        let (mut renderer, driver) = stepped_teardown_renderer(host);
        let inner = renderer.running.take().unwrap();
        renderer.running = Some(Box::new(DrainOnDrop::new(inner, driver.clone())));
        renderer.load(&wav, facts(&wav), &NO_META, 0, 1).unwrap();
        renderer.play();
        // Wait for the decoder to decode all 100 ms and exit naturally.
        let deadline = Instant::now() + WAIT_DEADLINE;
        while renderer
            .decoding
            .as_ref()
            .and_then(|d| d.decoder.thread.as_ref())
            .is_none_or(|t| !t.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "decoder never finished short wav"
            );
            std::thread::yield_now();
        }
        // Play only the first half before teardown; DrainOnDrop finishes the rest.
        let mut half = [0.0_f32; 800];
        assert_eq!(driver.render_into(&mut half), 800);
        renderer.shared.record_stream_invalidation();
        renderer.unload();
        let events = renderer.drain();
        let ended: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                Event::Ended {
                    span, played, end, ..
                } => Some((*span, played.count(), end.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(ended, [(1, 1_600, End::Drained)], "events: {events:?}");
    }

    #[test]
    fn wait_for_loss_abandon_never_emits_spurious_drain() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("track.wav");
        short_wav(&wav, 80_000);

        // Path 1: unload() -> send(Clear) -> wait_for(0) sees lost() -> abandon().
        let (mut renderer, driver, _armed) =
            armed_loss_renderer(&wav, super::super::HostAudio::unmanaged());
        renderer.unload();
        assert_eq!(
            drain_lingering_and_ended(&mut renderer, &driver),
            [(1, End::Replaced)]
        );

        // Path 2: seek() -> begin() -> wait_for(new_span) sees lost() -> abandon(),
        // which retires both decoders.
        let (mut renderer, driver, _armed) =
            armed_loss_renderer(&wav, super::super::HostAudio::unmanaged());
        assert!(renderer.seek(1, 2_000, 2).is_err());
        assert_eq!(
            drain_lingering_and_ended(&mut renderer, &driver),
            [(1, End::Replaced), (2, End::Replaced)]
        );
    }
}

mod listen_end_classification {
    use std::sync::{Arc, Mutex};

    use super::teardown::{
        DrainOnDrop, WAIT_DEADLINE, render_until_audio, stepped_teardown_renderer,
    };
    use super::*;
    use crate::Status;

    fn render_frames(driver: &super::super::StepDriver, mut remaining: usize) {
        let mut buf = [0.0_f32; 256];
        let deadline = Instant::now() + WAIT_DEADLINE;
        while remaining > 0 {
            assert!(
                Instant::now() < deadline,
                "track never produced enough audio"
            );
            let chunk = remaining.min(buf.len());
            let took = driver.render_into(&mut buf[..chunk]);
            remaining -= took;
            if took < chunk {
                std::thread::yield_now();
            }
        }
    }

    fn stepped_pipeline_with_reopen(
        durations_ms: &[i64],
        host: super::super::HostAudio,
        ignore_control: Option<Arc<AtomicBool>>,
        drop_frames: usize,
    ) -> (
        Pipeline,
        super::super::StepDriver,
        Arc<super::super::output::Shared>,
        Arc<Mutex<Option<super::super::StepDriver>>>,
    ) {
        let (mut first, first_driver) = stepped_teardown_renderer(host.clone());
        let first_shared = Arc::clone(&first.shared);
        let inner = first.running.take().unwrap();
        let mut hook = DrainOnDrop::new(inner, first_driver.clone());
        hook.ignore_control = ignore_control;
        hook.drop_frames = Some(drop_frames);
        first.running = Some(Box::new(hook));

        let reopened_driver = Arc::new(Mutex::new(None));
        let opener = super::super::OutputOpener::new({
            let host = host.clone();
            let reopened_driver = Arc::clone(&reopened_driver);
            move |_, curve, _| {
                let (mut renderer, driver) = stepped_renderer_with_host(AS_IS, curve, host.clone());
                renderer.stale_after = Duration::MAX;
                *reopened_driver.lock().unwrap() = Some(driver);
                Ok(renderer)
            }
        });
        let mut backend = super::super::LocalAudioBackend::new(Output::Null { speed: 1 })
            .with_host_audio(host)
            .with_opener(Some(opener));
        backend.opened = Some(first);
        let rig = Pipeline::new(durations_ms, Box::new(backend));
        (rig, first_driver, first_shared, reopened_driver)
    }

    fn fill_control_queue_via_volume(rig: &mut Pipeline, count: usize) {
        for i in 0..count {
            let volume = if i % 2 == 0 { 0.4 } else { 0.6 };
            let req = rig.request("playback.set_volume");
            rig.player
                .set_volume(req, Some(volume), None, &rig.server)
                .unwrap();
        }
    }

    fn ended_events(events: &[Event]) -> Vec<(u64, End)> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::Ended { span, end, .. } => Some((*span, end.clone())),
                _ => None,
            })
            .collect()
    }

    fn run_healthy_meanwhile(
        wav: &Path,
        inject_failure: Option<&str>,
        render_during_meanwhile: Option<usize>,
        action: impl FnOnce(&mut AudioRenderer),
    ) -> (Vec<Event>, Vec<(u64, End)>) {
        let (mut renderer, driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        renderer.load(wav, facts(wav), &NO_META, 0, 1).unwrap();
        assert!(
            renderer
                .queue_next(wav, facts(wav), &NO_META, 3)
                .unwrap()
                .is_some()
        );
        renderer.play();

        let deadline = Instant::now() + WAIT_DEADLINE;
        while renderer
            .decoding
            .as_ref()
            .and_then(|d| d.decoder.thread.as_ref())
            .is_none_or(|t| !t.is_finished())
        {
            assert!(
                Instant::now() < deadline,
                "decoder never finished queued short wavs"
            );
            std::thread::yield_now();
        }
        let decoding = renderer.decoding.as_mut().unwrap();
        decoding.decoder.join();
        if let Some(why) = inject_failure {
            decoding.decoder.failed = Some(why.to_owned());
        }
        let mut half = [0.0_f32; 800];
        assert_eq!(driver.render_into(&mut half), 800);

        renderer.meanwhile = Some(super::super::Meanwhile(Box::new({
            let driver = driver.clone();
            move || match render_during_meanwhile {
                Some(frames) => {
                    let mut buf = vec![0.0_f32; frames];
                    assert_eq!(driver.render_into(&mut buf), frames);
                }
                None => {
                    let mut buf = [0.0_f32; 4_096];
                    for _ in 0..4 {
                        driver.render_into(&mut buf);
                    }
                }
            }
        })));
        action(&mut renderer);
        let events = renderer.drain();
        let ended = ended_events(&events);
        (events, ended)
    }

    /// Loads span 1 and queues span 3, then replaces the decoder thread so
    /// span 3 has been taken from `handoff` but does not publish its join
    /// marker until `decoder.stop()` sets the stop flag during `retire()`.
    fn late_marker_renderer(wav: &Path) -> AudioRenderer {
        use super::super::decode::Stream as _;

        let (mut renderer, driver) =
            stepped_teardown_renderer(super::super::HostAudio::unmanaged());
        renderer.load(wav, facts(wav), &NO_META, 0, 1).unwrap();
        assert!(
            renderer
                .queue_next(wav, facts(wav), &NO_META, 3)
                .unwrap()
                .is_some()
        );
        {
            let decoder = &mut renderer.decoding.as_mut().unwrap().decoder;
            let (_source, mut stream) = decoder.unstarted.take().unwrap();
            assert!(stream.write(&[0.5_f32; 512]));
            let taken = stream.handoff.take_or_close();
            assert_eq!(taken.map(|(span, _)| span), Some(3));
            decoder.thread = Some(
                std::thread::Builder::new()
                    .name("late-marker".into())
                    .spawn(move || {
                        while !stream.stop.load(Ordering::SeqCst) {
                            std::thread::park();
                        }
                        stream.mark(512, 3);
                        Ok(())
                    })
                    .unwrap(),
            );
        }
        renderer.play();
        render_until_audio(&driver);
        renderer
    }

    #[test]
    fn abandoned_output_on_full_control_queue_records_output_lost_and_continues_on_resume() {
        let ignore = Arc::new(AtomicBool::new(false));
        let (mut rig, first_driver, _first_shared, reopened_driver) = stepped_pipeline_with_reopen(
            &[5_000],
            super::super::HostAudio::unmanaged(),
            Some(Arc::clone(&ignore)),
            0,
        );
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        assert_eq!(rig.player.state().status, Status::Playing);

        // Output stops reading its control queue; 65 volume commands overflow
        // the 64-slot queue and abandon the output.
        ignore.store(true, Ordering::SeqCst);
        fill_control_queue_via_volume(&mut rig, 65);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Paused);
        assert!(rig.player.state().output_failing.is_some());
        let staged = rig.staged();
        assert_eq!(staged.len(), 1, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "output_lost",
            "staged: {staged:?}"
        );
        assert!(staged[0].heard.played_ms > 0);
        assert_eq!(staged[0].heard.pause_count, 0);
        let first_id = staged[0].started.listen_id;
        let first_end_pos = staged[0].ended.as_ref().unwrap().end_position_ms;

        // Resuming after the output loss opens a continuation listen.
        let req = rig.request("playback.resume");
        rig.player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("resume should open a fresh output");
        render_until_audio(&second_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Playing);
        let staged = rig.staged();
        assert_eq!(staged.len(), 2, "staged: {staged:?}");
        assert_eq!(staged[1].started.start_reason.as_str(), "resume");
        assert_eq!(staged[1].started.continues, Some(first_id));
        assert_eq!(staged[1].started.start_position_ms, first_end_pos);
        assert_eq!(staged[1].ended, None);
    }

    #[test]
    fn pause_abandon_on_full_control_queue_records_output_lost_and_continues_on_resume() {
        let ignore = Arc::new(AtomicBool::new(false));
        let (mut rig, first_driver, _first_shared, reopened_driver) = stepped_pipeline_with_reopen(
            &[5_000],
            super::super::HostAudio::unmanaged(),
            Some(Arc::clone(&ignore)),
            0,
        );
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        // Fill all 64 slots so the pause command itself overflows and abandons.
        ignore.store(true, Ordering::SeqCst);
        fill_control_queue_via_volume(&mut rig, 64);
        let req = rig.request("playback.pause");
        rig.player.pause(req, &rig.server).unwrap();
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Paused);
        assert!(rig.player.state().output_failing.is_some());
        let staged = rig.staged();
        assert_eq!(staged.len(), 1, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "output_lost",
            "staged: {staged:?}"
        );
        assert!(staged[0].heard.played_ms > 0);
        assert_eq!(staged[0].heard.pause_count, 0);
        let first_id = staged[0].started.listen_id;

        let req = rig.request("playback.resume");
        rig.player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("resume should open a fresh output");
        render_until_audio(&second_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        let staged = rig.staged();
        assert_eq!(staged.len(), 2, "staged: {staged:?}");
        assert_eq!(staged[1].started.start_reason.as_str(), "resume");
        assert_eq!(staged[1].started.continues, Some(first_id));
    }

    #[test]
    fn drain_hold_abandon_on_full_control_queue_records_output_lost() {
        let host = super::super::HostAudio::new();
        let ignore = Arc::new(AtomicBool::new(false));
        let (mut rig, first_driver, _first_shared, reopened_driver) =
            stepped_pipeline_with_reopen(&[5_000], host.clone(), Some(Arc::clone(&ignore)), 0);
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        // Fill all 64 slots, then trigger a host hold so `drain()`'s `collect()`
        // overflows `send(Pause)` and abandons after `progress()` was read.
        ignore.store(true, Ordering::SeqCst);
        fill_control_queue_via_volume(&mut rig, 64);
        host.hold();
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Paused);
        assert!(rig.player.state().output_failing.is_some());
        let staged = rig.staged();
        assert_eq!(staged.len(), 1, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "output_lost",
            "staged: {staged:?}"
        );
        assert!(staged[0].heard.played_ms > 0);
        assert_eq!(staged[0].heard.pause_count, 0);
        let first_id = staged[0].started.listen_id;

        host.release();
        let req = rig.request("playback.resume");
        rig.player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("resume should open a fresh output");
        render_until_audio(&second_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        let staged = rig.staged();
        assert_eq!(staged.len(), 2, "staged: {staged:?}");
        assert_eq!(staged[1].started.start_reason.as_str(), "resume");
        assert_eq!(staged[1].started.continues, Some(first_id));
    }

    #[test]
    fn explicit_stop_still_records_stopped() {
        let (mut rig, first_driver, first_shared, reopened_driver) =
            stepped_pipeline_with_reopen(&[5_000], super::super::HostAudio::new(), None, 0);
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        // An explicit Stop on a local backend (including after stream
        // invalidation) records `stopped` and is not continued by a later
        // resume; the `note_span_if_unnoted` branch while `progress.lost` is
        // still set is pinned separately in the player tests.
        first_shared.record_stream_invalidation();
        let req = rig.request("playback.stop");
        rig.player.stop(req, &rig.server).unwrap();

        let staged = rig.staged();
        assert_eq!(staged.len(), 1, "staged: {staged:?}");
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "stopped"
        );
        assert!(staged[0].heard.played_ms > 0);
        assert_eq!(staged[0].heard.pause_count, 0);

        let req = rig.request("playback.resume");
        rig.player
            .resume(req, &rig.server, Some(&rig.library))
            .unwrap();
        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("resume after stop should open output");
        render_until_audio(&second_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        let staged = rig.staged();
        assert_eq!(staged.len(), 2, "staged: {staged:?}");
        assert_eq!(staged[1].started.continues, None);
    }

    #[test]
    fn gapless_join_during_stream_drop_keeps_successor_as_one_listen() {
        let host = super::super::HostAudio::new();
        let (mut rig, first_driver, first_shared, reopened_driver) =
            stepped_pipeline_with_reopen(&[1_000, 5_000], host, None, 256);
        rig.play();
        render_until_audio(&first_driver);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
        assert_eq!(rig.player.state().status, Status::Playing);

        // Advance Track A (1,000 ms = 16,000 frames) to 80 frames before its
        // end, then wait (without consuming further frames) until Track B's
        // initial frames are buffered behind A's remaining 80 in the ring.
        let already = usize::try_from(first_shared.progress().1).unwrap();
        assert!(already < 15_920);
        render_frames(&first_driver, 15_920 - already);
        assert_eq!(first_shared.progress(), (1, 15_920));
        let deadline = Instant::now() + WAIT_DEADLINE;
        while first_shared.ring_frames().1 < 256 {
            assert!(
                Instant::now() < deadline,
                "decoder never buffered successor track B into ring"
            );
            first_driver.render_into(&mut []);
            std::thread::yield_now();
        }
        assert_eq!(first_shared.progress(), (1, 15_920));

        // Invalidate: tick closes via `close_output_with(true)`, whose drop
        // renders one 256-frame callback (finishing A's 80 frames, joining into
        // B, and playing 176 frames = 11 ms of B) before reopening B at 11 ms.
        first_shared.record_stream_invalidation();
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        let second_driver = reopened_driver
            .lock()
            .unwrap()
            .clone()
            .expect("stale reopen should open fresh output for B");
        render_frames(&second_driver, 320);
        rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

        assert_eq!(rig.player.state().status, Status::Playing);
        let staged = rig.staged();
        assert_eq!(
            staged.len(),
            2,
            "join during close must yield one finished A and one continuing B: {staged:?}"
        );
        assert_eq!(staged[0].heard.played_ms, 1_000);
        assert_eq!(staged[0].heard.pause_count, 0);
        assert_eq!(
            staged[0].ended.as_ref().unwrap().end_reason.as_str(),
            "finished"
        );
        assert_eq!(staged[1].ended, None);
        assert_eq!(staged[1].started.start_position_ms, 0);
        assert_eq!(staged[1].heard.played_ms, 31);
        assert_eq!(staged[1].heard.pause_count, 0);
    }

    #[test]
    fn real_finish_before_close_still_records_finished() {
        // Unless the player looks in between, one tick takes in both the start
        // of the listen and its end.
        for looked in [true, false] {
            let host = super::super::HostAudio::new();
            let (mut rig, first_driver, first_shared, _reopened) =
                stepped_pipeline_with_reopen(&[100], host, None, 256);
            rig.play();
            render_until_audio(&first_driver);
            if looked {
                rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            }

            // Finish the 100 ms track and settle its natural drain before invalidating.
            let mut buf = [0.0_f32; 256];
            let deadline = Instant::now() + WAIT_DEADLINE;
            while first_shared.progress().1 < 1_600 {
                assert!(Instant::now() < deadline);
                first_driver.render_into(&mut buf);
                std::thread::yield_now();
            }
            let deadline = Instant::now() + WAIT_DEADLINE;
            loop {
                assert!(Instant::now() < deadline);
                let before = first_shared.glitches().underruns;
                first_driver.render_into(&mut buf);
                if first_shared.glitches().underruns == before {
                    break;
                }
                std::thread::yield_now();
            }
            first_driver.render_into(&mut buf);

            first_shared.record_stream_invalidation();
            rig.player.tick(&rig.server, Some(&rig.library)).unwrap();

            let staged = rig.staged();
            assert_eq!(staged.len(), 1, "looked: {looked}, staged: {staged:?}");
            assert_eq!(staged[0].heard.played_ms, 100);
            assert_eq!(staged[0].heard.pause_count, 0);
            assert_eq!(
                staged[0].ended.as_ref().unwrap().end_reason.as_str(),
                "finished"
            );
        }
    }

    #[test]
    fn healthy_unload_after_join_into_failed_next_preserves_failure() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        let (events, ended) =
            run_healthy_meanwhile(&wav, Some("corrupt frame"), None, AudioRenderer::unload);
        assert_eq!(
            ended,
            [
                (1, End::Joined { next: 3 }),
                (3, End::Failed("corrupt frame".to_owned())),
            ],
            "events: {events:?}"
        );
    }

    #[test]
    fn healthy_seek_after_join_into_failed_next_preserves_failure() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        let (events, ended) = run_healthy_meanwhile(&wav, Some("corrupt frame"), None, |r| {
            r.seek(1, 0, 2).unwrap();
        });
        assert_eq!(
            ended,
            [
                (1, End::Joined { next: 3 }),
                (3, End::Failed("corrupt frame".to_owned())),
            ],
            "events: {events:?}"
        );
    }

    #[test]
    fn healthy_unload_after_join_into_healthy_next_still_joins() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        // Case 1: join lands during unload while healthy next track still has
        // frames left — next track is replaced, first track still joins cleanly.
        let (events, ended) = run_healthy_meanwhile(&wav, None, Some(900), AudioRenderer::unload);
        assert_eq!(
            ended,
            [(1, End::Joined { next: 3 }), (3, End::Replaced)],
            "events: {events:?}"
        );

        // Case 2: healthy next track also finishes naturally before Clear.
        let (events, ended) = run_healthy_meanwhile(&wav, None, None, AudioRenderer::unload);
        assert_eq!(
            ended,
            [(1, End::Joined { next: 3 }), (3, End::Drained)],
            "events: {events:?}"
        );
    }

    #[test]
    fn unload_with_late_marker_still_ends_queued_span() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        let mut renderer = late_marker_renderer(&wav);
        renderer.unload();
        assert!(renderer.given.is_empty(), "given: {:?}", renderer.given);
        let events = renderer.drain();
        let mut ends = ended_events(&events);
        ends.sort_by_key(|(span, _)| *span);
        assert_eq!(
            ends,
            [(1, End::Replaced), (3, End::Replaced)],
            "events: {events:?}"
        );
    }

    #[test]
    fn seek_with_late_marker_still_ends_queued_span() {
        let scratch = crate::testing::scratch();
        let wav = scratch.path().join("short.wav");
        short_wav(&wav, 1_600);

        let mut renderer = late_marker_renderer(&wav);
        renderer.seek(1, 0, 2).unwrap();
        assert_eq!(renderer.given, [2], "given: {:?}", renderer.given);
        let events = renderer.drain();
        let mut ends = ended_events(&events);
        ends.sort_by_key(|(span, _)| *span);
        assert_eq!(
            ends,
            [(1, End::Replaced), (3, End::Replaced)],
            "events: {events:?}"
        );
    }
}

#[test]
fn confirmed_loss_outranks_invalidation_on_resume_seek_and_release_before_tick() {
    use crate::Status;

    #[derive(Clone, Copy)]
    enum LossKind {
        DeviceNotAvailable,
        HostLost,
        LatchedStalled,
    }
    #[derive(Clone, Copy)]
    enum Action {
        Resume,
        PausedSeek,
        HeldPausedSeek,
        ResumableRelease,
    }

    for loss in [
        LossKind::DeviceNotAvailable,
        LossKind::HostLost,
        LossKind::LatchedStalled,
    ] {
        for action in [
            Action::Resume,
            Action::PausedSeek,
            Action::HeldPausedSeek,
            Action::ResumableRelease,
        ] {
            let (host, _activates, deactivates) = counted_host();
            let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
            let mut rig = Pipeline::new(&[5_000], Box::new(backend));
            rig.play();
            rig.until(|_| hold.waiting().is_some());

            match action {
                Action::ResumableRelease | Action::HeldPausedSeek => {
                    host.hold();
                    rig.player.host_hold(true, &rig.server).unwrap();
                }
                Action::Resume | Action::PausedSeek => {
                    let req = rig.request("playback.pause");
                    rig.player.pause(req, &rig.server).unwrap();
                }
            }
            assert_eq!(rig.player.state().status, Status::Paused);

            // Invalidation arrives alongside a confirmed loss before the next tick.
            device.record_stream_invalidation();
            match loss {
                LossKind::DeviceNotAvailable => device.lost.store(true, Ordering::SeqCst),
                LossKind::HostLost => host.mark_lost(),
                LossKind::LatchedStalled => device.stalled.store(true, Ordering::SeqCst),
            }

            match action {
                Action::Resume => {
                    let req = rig.request("playback.resume");
                    rig.player
                        .resume(req, &rig.server, Some(&rig.library))
                        .unwrap();
                    let _ = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
                }
                Action::PausedSeek | Action::HeldPausedSeek => {
                    let entry = rig.player.state().current.unwrap().entry_id;
                    let req = rig.request("playback.seek");
                    rig.player
                        .seek(req, entry, 3_000, &rig.server, Some(&rig.library))
                        .unwrap();
                }
                Action::ResumableRelease => {
                    host.release();
                    rig.player
                        .host_release(true, &rig.server, Some(&rig.library))
                        .unwrap();
                    let _ = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
                }
            }

            assert_eq!(rig.player.state().status, Status::Paused);
            assert!(
                rig.player.state().output_failing.is_some(),
                "confirmed loss was masked by invalidation"
            );
            let staged = rig.staged();
            assert_eq!(staged.len(), 1);
            assert_eq!(
                staged[0].ended.as_ref().unwrap().end_reason.as_str(),
                "output_lost"
            );
            if matches!(action, Action::HeldPausedSeek) {
                let expected = usize::from(matches!(loss, LossKind::HostLost));
                assert_eq!(deactivates.load(Ordering::SeqCst), expected);
                host.release();
                rig.player
                    .host_release(false, &rig.server, Some(&rig.library))
                    .unwrap();
            }
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
            drop(rig);
            assert_eq!(deactivates.load(Ordering::SeqCst), 1);
        }
    }
}

#[test]
fn host_managed_gapless_join_resets_stale_reopen_budget() {
    use crate::{PlayerEvent, Status};
    use std::sync::{Arc, Mutex};

    let (host, activates, deactivates) = counted_host();
    let opened_shared: Arc<Mutex<Vec<Arc<super::output::Shared>>>> = Arc::new(Mutex::new(vec![]));
    let holds = [
        super::null::Hold::at(200 * 16),
        super::null::Hold::at(1_500 * 16),
    ];
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let opened_shared = Arc::clone(&opened_shared);
        let holds = holds.clone();
        move |_, curve, _| {
            let mut list = opened_shared.lock().unwrap();
            let hold = holds.get(list.len()).cloned();
            let speed = if hold.is_some() { 10 } else { 1 };
            let mut renderer =
                AudioRenderer::null_with_host(AS_IS, speed, curve, host.clone(), None, hold)?;
            renderer.stall_after = Duration::from_secs(600);
            list.push(Arc::clone(&renderer.shared));
            Ok(renderer)
        }
    });
    let backend = super::LocalAudioBackend::new(Output::Null { speed: 1 })
        .with_host_audio(host.clone())
        .with_opener(Some(opener));
    let mut rig = Pipeline::new(&[1_500, 5_000], Box::new(backend));
    rig.play();
    rig.until(|_| holds[0].waiting().is_some());
    let track1_entry = rig.player.state().current.unwrap().entry_id;

    // Track 1 invalidates and reopens once while keeping the session active.
    let first = opened_shared.lock().unwrap()[0].clone();
    first.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(opened_shared.lock().unwrap().len(), 2);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Wait for Track 1 to finish, join gaplessly into Track 2, and pause on hold #2.
    rig.until(|state| {
        holds[1].waiting().is_some()
            && state
                .current
                .as_ref()
                .is_some_and(|c| c.entry_id != track1_entry)
    });
    assert_eq!(opened_shared.lock().unwrap().len(), 2);

    // Track 2 invalidates -> gapless join reset `reopened_stale`, so Track 2
    // reopens cleanly as well without deactivating/re-activating the session.
    let second = opened_shared.lock().unwrap()[1].clone();
    second.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. }))
    );
    assert_eq!(opened_shared.lock().unwrap().len(), 3);
    // Only `second` and `opened_shared[1]` still point to the dropped stream.
    assert_eq!(Arc::strong_count(&second), 2);
    assert_eq!(rig.player.state().status, Status::Playing);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn stopped_lost_output_closes_promptly_after_stale_delay() {
    use crate::Status;
    use std::sync::Arc;

    let wait_ns = |ns: u64| {
        let target = super::output::now().saturating_add(ns);
        while super::output::now() < target {
            std::thread::yield_now();
        }
    };

    // Default 30 s idle-close delay: only `stale()` can close a stopped lost stream promptly.
    let (host, activates, deactivates) = counted_host();
    let (mut backend, driver) = super::LocalAudioBackend::stepped_with_host(16_000, 1, host);
    let device = {
        let opened = backend.opened.as_mut().unwrap();
        opened.stale_after = Duration::from_millis(500);
        Arc::clone(&opened.shared)
    };
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    // Refresh `asked_until` after rig setup so slow setup cannot make the output stale before play.
    driver.render_into(&mut [0.0; 16]);
    rig.play();
    driver.render_into(&mut [0.0; 160]);
    let req = rig.request("playback.stop");
    rig.player.stop(req, &rig.server).unwrap();
    assert_eq!(rig.player.state().status, Status::Stopped);
    assert!(rig.player.output_runtime().0.is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Output goes lost and stops asking for frames while stopped: next tick past
    // `stale_after` closes it instead of waiting 30 s for idle close.
    device.lost.store(true, Ordering::SeqCst);
    wait_ns(600_000_000);
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(rig.player.output_runtime().0.is_none());
    drop(driver);
    assert_eq!(Arc::strong_count(&device), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_stale_reopen_cancelled_before_activation_deactivates_once() {
    use crate::Status;
    use std::sync::Arc;

    let (host, activates, deactivates) = counted_host();
    let cancel = Arc::new(crate::OpenCancel::default());
    let (backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.player.set_open_cancel(Arc::clone(&cancel));
    rig.play();
    rig.until(|_| hold.waiting().is_some());
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Cancel any new open before activation runs (unheld), then trigger stale rebuild.
    let _guard = cancel.begin_cancel();
    device.record_stream_invalidation();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert_eq!(Arc::strong_count(&device), 1);
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(rig.player.state().output_failing, None);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    drop(_guard);
    // Unheld cancellation must not arm `host_resume`.
    let _ = rig
        .player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    drop(rig);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_hold_during_stale_rebuild_defers_deactivate_and_preserves_resume_intent() {
    use crate::{PlayerEvent, Status};
    use std::cell::RefCell;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    thread_local! {
        static HOLD_BEFORE_LOAD: RefCell<Option<super::HostAudio>> = const { RefCell::new(None) };
    }
    fn hold_once_before_load(run: &mut dyn FnMut()) {
        HOLD_BEFORE_LOAD.with(|slot| {
            if let Some(host) = slot.borrow_mut().take() {
                host.hold();
            }
        });
        run();
    }

    #[derive(Clone, Copy)]
    enum Interrupt {
        InOpener,
        CancelledInOpener,
        OutputErrorInOpener,
        BetweenOpenAndLoad,
    }

    for kind in [
        Interrupt::InOpener,
        Interrupt::CancelledInOpener,
        Interrupt::OutputErrorInOpener,
        Interrupt::BetweenOpenAndLoad,
    ] {
        for (resumable_hold, may_resume) in [(false, false), (true, false), (true, true)] {
            let (host, activates, deactivates) = counted_host();
            let cancel = Arc::new(crate::OpenCancel::default());
            let rebuilds = Arc::new(AtomicUsize::new(0));
            let opener = super::OutputOpener::new({
                let host = host.clone();
                let cancel = Arc::clone(&cancel);
                let rebuilds = Arc::clone(&rebuilds);
                move |_, curve, _| {
                    if rebuilds.fetch_add(1, Ordering::SeqCst) == 0 {
                        match kind {
                            Interrupt::InOpener => {
                                host.hold();
                            }
                            Interrupt::CancelledInOpener => {
                                host.hold();
                                let _guard = cancel.begin_cancel();
                                return Err(RenderError::cancelled());
                            }
                            Interrupt::OutputErrorInOpener => {
                                host.hold();
                                return Err(RenderError::new(
                                    "output",
                                    "failed to start audio unit",
                                ));
                            }
                            Interrupt::BetweenOpenAndLoad => {
                                // Fires `host.hold()` inside `opened.set_volume(...)`, after
                                // `open()` checks `generation()` and installs `self.opened`,
                                // so `AudioRenderer::load()` fails while the replacement is open.
                                let (renderer, driver) =
                                    stepped_renderer_with_host(AS_IS, curve, host.clone());
                                HOLD_BEFORE_LOAD.with(|slot| {
                                    *slot.borrow_mut() = Some(host.clone());
                                });
                                driver.set_render_scope(Some(hold_once_before_load));
                                return Ok(renderer);
                            }
                        }
                    }
                    AudioRenderer::null_with_host(AS_IS, 1, curve, host.clone(), None, None)
                }
            });
            let (mut backend, device, hold) =
                on_demand_held_with_host(200, super::STALE, host.clone());
            backend = backend.with_opener(Some(opener));
            let mut rig = Pipeline::new(&[5_000], Box::new(backend));
            rig.player.set_open_cancel(Arc::clone(&cancel));
            rig.play();
            wait_for_hold(&hold);
            assert_eq!(activates.load(Ordering::SeqCst), 1);
            assert_eq!(deactivates.load(Ordering::SeqCst), 0);

            // Invalidate while playing -> rebuild hits hold inside replacement opener or load.
            device.record_stream_invalidation();
            let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, PlayerEvent::Failed { .. })),
                "hold during rebuild must not fail the track: {events:?}"
            );
            assert_eq!(Arc::strong_count(&device), 1);
            assert!(rig.player.output_runtime().0.is_none());
            assert_eq!(rig.player.state().status, Status::Paused);
            assert_eq!(rig.player.state().output_failing, None);
            assert_eq!(activates.load(Ordering::SeqCst), 1);
            assert_eq!(deactivates.load(Ordering::SeqCst), 0);
            let staged = rig.staged();
            assert_eq!(staged.len(), 1);
            assert_eq!(staged[0].ended, None);
            assert_eq!(staged[0].heard.pause_count, 1);

            // Server's `host_hold` runs after acquiring the player lock: still 0 deactivates.
            rig.player.host_hold(resumable_hold, &rig.server).unwrap();
            assert_eq!(deactivates.load(Ordering::SeqCst), 0);

            // Release the hold.
            host.release();
            let events = rig
                .player
                .host_release(may_resume, &rig.server, Some(&rig.library))
                .unwrap();
            assert!(
                !events
                    .iter()
                    .any(|e| matches!(e, PlayerEvent::Failed { .. }))
            );
            if resumable_hold && may_resume {
                assert_eq!(rig.player.state().status, Status::Playing);
                assert_eq!(rig.player.state().output_failing, None);
                assert!(rig.player.output_runtime().0.is_some());
                assert_eq!(activates.load(Ordering::SeqCst), 2);
                assert_eq!(deactivates.load(Ordering::SeqCst), 0);
                let pos_at_resume = rig.player.state().position_ms;
                rig.until(|state| state.position_ms > pos_at_resume + 50);
                let staged = rig.staged();
                assert_eq!(staged.len(), 1);
                assert_eq!(staged[0].ended, None);
                assert_eq!(staged[0].heard.pause_count, 1);
                drop(rig);
                assert_eq!(deactivates.load(Ordering::SeqCst), 1);
            } else {
                assert_eq!(rig.player.state().status, Status::Paused);
                assert_eq!(rig.player.state().output_failing, None);
                assert!(rig.player.output_runtime().0.is_none());
                assert_eq!(activates.load(Ordering::SeqCst), 1);
                assert_eq!(deactivates.load(Ordering::SeqCst), 1);
                let staged = rig.staged();
                assert_eq!(staged.len(), 1);
                assert_eq!(staged[0].ended, None);
                assert_eq!(staged[0].heard.pause_count, 1);
                drop(rig);
                assert_eq!(deactivates.load(Ordering::SeqCst), 1);
            }
            HOLD_BEFORE_LOAD.with(|slot| *slot.borrow_mut() = None);
        }
    }
}

#[test]
fn host_held_resume_of_paused_held_track_takes_failure_path() {
    use crate::{PlayerEvent, Status};
    use ritornel_contract::OutputProblemReason;

    let (host, activates, deactivates) = counted_host();
    let backend =
        super::LocalAudioBackend::new(Output::Null { speed: 10 }).with_host_audio(host.clone());
    let mut rig = Pipeline::closing_after(&[5_000], Box::new(backend), 0);

    rig.play();
    rig.until(|state| state.position_ms > 50);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Pause + tick idle-closes the output (close_output_after_ms == 0), leaving
    // the player in `Phase::PausedHeld` with an open listen.
    let req = rig.request("playback.pause");
    rig.player.pause(req, &rig.server).unwrap();
    rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(rig.player.output_runtime().0.is_none());
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
    assert_eq!(rig.staged()[0].ended, None);

    // Hold the host audio gate, then attempt a non-stale resume (`Reopen::Resume`):
    // must take the ordinary failure path (TakenOver, PlayerEvent::Failed, listen
    // closed as output_lost) rather than deferring with `host_resume` set.
    host.hold();
    let req = rig.request("playback.resume");
    let done = rig
        .player
        .resume(req, &rig.server, Some(&rig.library))
        .unwrap();
    assert!(
        done.events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. })),
        "held Reopen::Resume failure must emit PlayerEvent::Failed: {:?}",
        done.events
    );
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(
        rig.player
            .state()
            .output_failing
            .as_ref()
            .and_then(|f| f.reason),
        Some(OutputProblemReason::TakenOver)
    );
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "output_lost"
    );

    // Releasing the hold must not auto-resume.
    host.release();
    let _ = rig
        .player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Paused);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
}

#[test]
fn host_held_stale_rebuild_non_output_failure_takes_failure_path() {
    use crate::{PlayerEvent, Status};
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    let (host, activates, deactivates) = counted_host();
    let rebuilds = Arc::new(AtomicUsize::new(0));
    let opener = super::OutputOpener::new({
        let host = host.clone();
        let rebuilds = Arc::clone(&rebuilds);
        move |_, curve, _| {
            if rebuilds.fetch_add(1, Ordering::SeqCst) == 0 {
                host.hold();
                return Err(RenderError::new("unreadable", "corrupt audio file"));
            }
            AudioRenderer::null_with_host(AS_IS, 1, curve, host.clone(), None, None)
        }
    });
    let (mut backend, device, hold) = on_demand_held_with_host(200, super::STALE, host.clone());
    backend = backend.with_opener(Some(opener));
    let mut rig = Pipeline::new(&[5_000], Box::new(backend));
    rig.play();
    wait_for_hold(&hold);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Held stale rebuild failing with a non-output, non-cancelled error must
    // take the ordinary track-failure path rather than deferring in `PausedHeld`
    // with `host_resume` armed.
    device.record_stream_invalidation();
    let events = rig.player.tick(&rig.server, Some(&rig.library)).unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Failed { .. })),
        "held non-output stale rebuild failure must emit PlayerEvent::Failed: {events:?}"
    );
    assert_eq!(rig.player.state().status, Status::Stopped);
    assert_eq!(rig.player.state().output_failing, None);
    let staged = rig.staged();
    assert_eq!(staged.len(), 1);
    assert_eq!(
        staged[0].ended.as_ref().unwrap().end_reason.as_str(),
        "error"
    );
    assert_eq!(deactivates.load(Ordering::SeqCst), 0);

    // Releasing the hold pays the deferred deactivation without auto-resuming.
    host.release();
    let _ = rig
        .player
        .host_release(true, &rig.server, Some(&rig.library))
        .unwrap();
    assert_eq!(rig.player.state().status, Status::Stopped);
    assert_eq!(activates.load(Ordering::SeqCst), 1);
    assert_eq!(deactivates.load(Ordering::SeqCst), 1);
}
