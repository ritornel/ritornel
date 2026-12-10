use super::*;
use ritornel_domain::payload::{Audio, Tag};

pub(crate) fn read_audio(path: &Path) -> (Option<String>, Audio, Vec<Tag>) {
    let payload = ritornel_catalog::media::read_file(
        path.parent().unwrap(),
        path.file_name().unwrap().to_str().unwrap(),
        0,
        0,
        Vec::new(),
    );
    assert_eq!(payload.error, None);
    (payload.container, payload.audio.unwrap(), payload.tags)
}

/// A WAV file of CD audio exactly `sectors` long, its samples made from
/// `seed` so that no two seeds share audio.
fn cd_wav(sectors: u32, seed: u32) -> Vec<u8> {
    let frames = sectors * 588;
    let data = frames * 4;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    bytes.extend_from_slice(b"RIFF");
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16u32.to_le_bytes());
    bytes.extend_from_slice(&1u16.to_le_bytes());
    bytes.extend_from_slice(&2u16.to_le_bytes());
    bytes.extend_from_slice(&44_100u32.to_le_bytes());
    bytes.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
    bytes.extend_from_slice(&4u16.to_le_bytes());
    bytes.extend_from_slice(&16u16.to_le_bytes());
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for frame in 0..frames {
        let sample = (frame.wrapping_mul(seed.wrapping_mul(2_654_435_761)) >> 16) as u16;
        bytes.extend_from_slice(&sample.to_le_bytes());
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

/// Stereo of `frames` frames at 24 bits and `rate`, a WAV file.
fn hi_res_wav(rate: u32, frames: u32) -> Vec<u8> {
    let data = frames * 6;
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    for word in [1_u16, 2] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(&rate.to_le_bytes());
    bytes.extend_from_slice(&(rate * 6).to_le_bytes());
    for word in [6_u16, 24] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for frame in 0..frames {
        let wave = (f64::from(frame) * 0.02).sin() * 2_000_000.0;
        let [a, b, c, _] = (wave as i32).to_le_bytes();
        bytes.extend_from_slice(&[a, b, c, a, b, c]);
    }
    bytes
}

pub(super) fn pcm() -> Pcm {
    Pcm::open(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/a.flac"),
        None,
    )
    .unwrap()
}
fn profile(target: Target) -> Profile {
    Profile {
        target,
        dsp: Dsp::default(),
    }
}
pub(super) fn mp3() -> Profile {
    profile(Target::Mp3 { mode: Mp3::V2 })
}
pub(super) fn opus() -> Profile {
    profile(Target::Opus {
        bitrate_kbps: 160,
        complexity: 9,
        vbr: Vbr::Variable,
    })
}

#[test]
fn canonical_profiles_resolve_defaults_and_reject_unknown_or_invalid_settings() {
    let minimal: Profile =
        serde_json::from_str(r#"{"target":{"mode":"v2","codec":"mp3"}}"#).unwrap();
    assert_eq!(
        minimal.canonical_json().unwrap(),
        r#"{"target":{"codec":"mp3","mode":"v2"},"dsp":{"replay_gain":"off","max_rate_hz":null}}"#
    );
    for target in [
        Target::Mp3 {
            mode: Mp3::Cbr(196),
        },
        Target::Opus {
            bitrate_kbps: 0,
            complexity: 8,
            vbr: Vbr::Constrained,
        },
        Target::Opus {
            bitrate_kbps: 128,
            complexity: 11,
            vbr: Vbr::HardCbr,
        },
    ] {
        assert!(profile(target).canonical_json().is_err());
    }
    for json in [
        r#"{"target":{"codec":"mp3","mode":"v2","speed":0}}"#,
        r#"{"target":{"codec":"flac"},"extra":1}"#,
        r#"{"target":{"codec":"flac","bitrate_kbps":128}}"#,
    ] {
        assert!(serde_json::from_str::<Profile>(json).is_err());
    }
    let dsp = Dsp {
        max_rate_hz: Some(48000),
        ..Dsp::default()
    };
    let flac = |dsp| Profile {
        target: Target::Flac {},
        dsp,
    };
    flac(dsp).validate().unwrap();
    assert_eq!(
        flac(Dsp {
            max_bits: Some(16),
            ..dsp
        })
        .canonical_json()
        .unwrap(),
        r#"{"target":{"codec":"flac"},"dsp":{"replay_gain":"off","max_rate_hz":48000,"max_bits":16}}"#
    );
    for refused in [
        // A player applies the gain it reads in the tags.
        flac(Dsp {
            replay_gain: ReplayGain::Track,
            ..dsp
        }),
        flac(Dsp {
            max_bits: Some(20),
            ..dsp
        }),
        // A lossy format has no bits a sample.
        Profile {
            dsp: Dsp {
                max_bits: Some(16),
                ..dsp
            },
            ..mp3()
        },
    ] {
        assert!(refused.validate().is_err(), "{refused:?}");
    }
    assert!(
        Dsp {
            max_rate_hz: Some(0),
            ..dsp
        }
        .validate()
        .is_err()
    );
}

#[test]
fn fake_encoding_and_key_track_the_inputs_and_preserve_existing_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("encoded");
    let encode = |p| {
        FakeEncoder
            .encode(
                pcm(),
                p,
                blake3::hash(b"test"),
                &path,
                &AtomicBool::new(false),
                Priority::Background,
            )
            .unwrap();
        let bytes = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        bytes
    };
    let first = encode(mp3());
    assert_eq!(first, encode(mp3()));
    assert_ne!(first, encode(opus()));
    let mut id = FakeEncoder.probe().unwrap().unwrap();
    let asset = AudioAsset {
        scheme: 1,
        hash: blake3::hash(b"audio"),
    };
    let key = id.derivative_key(asset, mp3(), pcm().gain_tags()).unwrap();
    assert_ne!(
        key,
        id.derivative_key(asset, opus(), pcm().gain_tags()).unwrap()
    );
    id.version.push('2');
    assert_ne!(
        key,
        id.derivative_key(asset, mp3(), pcm().gain_tags()).unwrap()
    );
    assert_eq!(
        FakeEncoder
            .encode(
                pcm(),
                mp3(),
                blake3::hash(b"test"),
                &path,
                &AtomicBool::new(true),
                Priority::Background,
            )
            .unwrap_err()
            .kind(),
        io::ErrorKind::Interrupted
    );
    assert!(!path.exists());
    std::fs::write(&path, b"master").unwrap();
    assert!(
        FakeEncoder
            .encode(
                pcm(),
                mp3(),
                blake3::hash(b"test"),
                &path,
                &AtomicBool::new(false),
                Priority::Background,
            )
            .is_err()
    );
    assert_eq!(std::fs::read(path).unwrap(), b"master");
    assert_eq!(dir.path().read_dir().unwrap().count(), 1);
}

#[test]
fn baked_keys_use_the_selected_gain_tags_even_for_identical_audio() {
    let tagged = Pcm::open(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fixtures/audio/rg.flac"),
        None,
    )
    .unwrap()
    .gain_tags();
    let plain = pcm().gain_tags();
    let id = FakeEncoder.probe().unwrap().unwrap();
    let key = |tags, mode| {
        let mut profile = mp3();
        profile.dsp.replay_gain = mode;
        id.derivative_key(
            AudioAsset {
                scheme: 1,
                hash: blake3::hash(b"same audio"),
            },
            profile,
            tags,
        )
        .unwrap()
    };
    assert_eq!(key(tagged, ReplayGain::Off), key(plain, ReplayGain::Off));
    assert_ne!(
        key(tagged, ReplayGain::Track),
        key(plain, ReplayGain::Track)
    );
    assert_ne!(
        key(tagged, ReplayGain::Track),
        key(tagged, ReplayGain::Album)
    );
    let new_peak = GainTags {
        track: GainTag {
            peak: Some(0.75),
            ..tagged.track
        },
        ..tagged
    };
    assert_ne!(
        key(tagged, ReplayGain::Track),
        key(new_peak, ReplayGain::Track)
    );
    assert_eq!(
        key(tagged, ReplayGain::Album),
        key(new_peak, ReplayGain::Album)
    );
}

#[test]
fn source_policy_uses_the_best_eligible_master() {
    use ritornel_contract::transcode::TranscodeBlocked::{NoFormat, NoSource};
    use ritornel_domain::selection::Candidate;
    let copy = |asset: i64, lossless, missing| Candidate {
        asset: ritornel_domain::AudioAssetKey::from_raw(asset),
        source_item: ritornel_domain::SourceItemKey::from_raw(asset),
        lossless,
        sample_rate_hz: 44100,
        bit_depth: lossless.then_some(16),
        bitrate_kbps: None,
        missing,
    };
    let hi_res = Candidate {
        sample_rate_hz: 96_000,
        bit_depth: Some(24),
        ..copy(5, true, false)
    };
    let candidates = [
        copy(1, false, false),
        copy(2, false, false),
        copy(3, true, false),
        copy(4, true, false),
        copy(0, true, true),
        hi_res,
    ];
    let stored = [
        ("mp3", "mp3"),
        ("aac", "isomp4"),
        ("alac", "isomp4"),
        ("flac", "flac"),
        ("flac", "flac"),
        ("flac", "flac"),
    ];
    let of = |which: &[usize]| -> Vec<SourceCopy<'_>> {
        which
            .iter()
            .map(|at| SourceCopy {
                candidate: &candidates[*at],
                codec: stored[*at].0,
                container: Some(stored[*at].1),
            })
            .collect()
    };
    let choose = |which: &[usize], p| choose_source(&of(which), p, |_| true).unwrap();
    let flac = profile(Target::Flac {});
    let cd = Profile {
        dsp: Dsp {
            max_rate_hz: Some(44_100),
            max_bits: Some(16),
            ..Dsp::default()
        },
        ..flac
    };
    let invalid = profile(Target::Mp3 { mode: Mp3::Cbr(17) });
    assert!(choose_source(&of(&[0]), invalid, |_| true).is_err());
    use SourceChoice::*;
    assert_eq!(choose(&[], mp3()), Blocked(NoSource));
    assert_eq!(choose(&[4], mp3()), Blocked(NoSource));
    assert_eq!(choose(&[0, 1, 2, 3, 4], mp3()), Encode(&candidates[2]));
    assert_eq!(
        choose(&[0, 1, 2, 3, 4], flac),
        PassThrough(&candidates[3], Codec::Flac)
    );
    // Lossless in another format is made FLAC where no copy is.
    assert_eq!(choose(&[0, 1, 2], flac), Encode(&candidates[2]));
    // Only what is above a ceiling is brought down.
    assert_eq!(choose(&[5], flac), PassThrough(&candidates[5], Codec::Flac));
    assert_eq!(choose(&[5], cd), Encode(&candidates[5]));
    // A FLAC that is within it already is sent before one is made.
    assert_eq!(
        choose(&[5, 3], cd),
        PassThrough(&candidates[3], Codec::Flac)
    );
    assert_eq!(choose(&[5, 2], cd), Encode(&candidates[5]));
    assert_eq!(choose(&[3], cd), PassThrough(&candidates[3], Codec::Flac));
    // Lossy is sent as it is, whatever the profile encodes to, or not at all.
    for p in [mp3(), opus(), flac] {
        assert_eq!(choose(&[0, 1], p), PassThrough(&candidates[0], Codec::Mp3));
        assert_eq!(choose(&[1], p), Blocked(NoFormat));
    }
    let opus_only = choose_source(&of(&[0, 1]), mp3(), |codec| codec == Codec::Opus).unwrap();
    assert_eq!(opus_only, Blocked(NoFormat));
    // The tag writer knows a codec in one container.
    for container in [Some("mkv"), None] {
        let elsewhere = SourceCopy {
            candidate: &candidates[0],
            codec: "opus",
            container,
        };
        assert_eq!(
            choose_source(&[elsewhere], opus(), |_| true).unwrap(),
            Blocked(NoFormat)
        );
    }
}

/// A 32-bit integer WAV, one channel, of these samples.
fn deep_wav(samples: &[i32]) -> Vec<u8> {
    let data = u32::try_from(samples.len() * 4).unwrap();
    let mut bytes = b"RIFF".to_vec();
    bytes.extend_from_slice(&(36 + data).to_le_bytes());
    bytes.extend_from_slice(b"WAVEfmt ");
    bytes.extend_from_slice(&16_u32.to_le_bytes());
    for word in [1_u16, 1] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    for word in [44_100_u32, 44_100 * 4] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    for word in [4_u16, 32] {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    bytes.extend_from_slice(b"data");
    bytes.extend_from_slice(&data.to_le_bytes());
    for sample in samples {
        bytes.extend_from_slice(&sample.to_le_bytes());
    }
    bytes
}

#[test]
fn a_master_deeper_than_flac_holds_is_not_cut_short_unless_a_ceiling_says_so() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("deep.wav");
    // Samples told apart by their low byte alone, which 24 bits drop.
    let low: Vec<i32> = (0..4_410).map(|n| 0x1234_5600 | (n % 251)).collect();
    std::fs::write(&path, deep_wav(&low)).unwrap();
    let (_, audio, _) = read_audio(&path);
    assert_eq!((audio.codec.as_str(), audio.bits), ("pcm_s32le", Some(32)));
    let flac = profile(Target::Flac {});
    let capped = Profile {
        dsp: Dsp {
            max_bits: Some(24),
            ..Dsp::default()
        },
        ..flac
    };
    let choose = |codec, bits, p| {
        let candidate = ritornel_domain::selection::Candidate {
            asset: ritornel_domain::AudioAssetKey::from_raw(1),
            source_item: ritornel_domain::SourceItemKey::from_raw(1),
            lossless: true,
            sample_rate_hz: 44_100,
            bit_depth: bits,
            bitrate_kbps: None,
            missing: false,
        };
        let copy = SourceCopy {
            candidate: &candidate,
            codec,
            container: Some("wave"),
        };
        match choose_source(&[copy], p, |_| true).unwrap() {
            SourceChoice::Encode(_) => "encode",
            SourceChoice::PassThrough(..) => "pass",
            SourceChoice::Blocked(reason) => reason.known_str().unwrap(),
        }
    };
    for (codec, bits) in [
        ("pcm_s32le", Some(32)),
        ("pcm_f32le", Some(32)),
        ("pcm_f64le", None),
    ] {
        assert_eq!(choose(codec, bits, flac), "no_format", "{codec}");
        assert_eq!(choose(codec, bits, capped), "encode", "{codec}");
        assert_eq!(choose(codec, bits, mp3()), "encode", "{codec}");
    }
    assert_eq!(choose("pcm_s24le", Some(24), flac), "encode");

    // Asked all the same, the encoder says so before it runs anything.
    let out = dir.path().join("deep.flac");
    let encode = |p| {
        FlacEncoder.encode(
            Pcm::open(&path, None).unwrap(),
            p,
            blake3::hash(b"key"),
            &out,
            &AtomicBool::new(false),
            Priority::Background,
        )
    };
    let refused = encode(flac).unwrap_err();
    assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
    assert!(refused.to_string().contains("more bits"), "{refused}");
    assert!(!out.exists());
    if FlacEncoder.probe().unwrap().is_some() {
        encode(capped).unwrap();
        let (_, made, _) = read_audio(&out);
        assert_eq!(made.bits, Some(24));
    }
}

#[test]
fn a_copy_that_can_be_kept_whole_is_taken_over_a_deeper_one_that_cannot() {
    use ritornel_domain::selection::Candidate;
    let candidate = |item: i64, bits| Candidate {
        asset: ritornel_domain::AudioAssetKey::from_raw(item),
        source_item: ritornel_domain::SourceItemKey::from_raw(item),
        lossless: true,
        sample_rate_hz: 44_100,
        bit_depth: Some(bits),
        bitrate_kbps: None,
        missing: false,
    };
    let (deep, cd) = (candidate(1, 32), candidate(2, 16));
    let copies = [(&deep, "pcm_s32le"), (&cd, "pcm_s16le")].map(|(candidate, codec)| SourceCopy {
        candidate,
        codec,
        container: Some("wave"),
    });
    assert_eq!(
        choose_source(&copies, profile(Target::Flac {}), |_| true).unwrap(),
        SourceChoice::Encode(&cd)
    );
    assert_eq!(
        choose_source(&copies, mp3(), |_| true).unwrap(),
        SourceChoice::Encode(&deep)
    );
}

#[test]
fn a_flac_within_the_ceiling_is_sent_though_a_better_one_is_not_within_it() {
    use ritornel_domain::selection::Candidate;
    let candidate = |item: i64, rate| Candidate {
        asset: ritornel_domain::AudioAssetKey::from_raw(item),
        source_item: ritornel_domain::SourceItemKey::from_raw(item),
        lossless: true,
        sample_rate_hz: rate,
        bit_depth: Some(32),
        bitrate_kbps: None,
        missing: false,
    };
    let (fine, plain) = (candidate(1, 96_000), candidate(2, 44_100));
    let copy = |candidate| SourceCopy {
        candidate,
        codec: "flac",
        container: Some("flac"),
    };
    let capped_rate = Profile {
        dsp: Dsp {
            max_rate_hz: Some(44_100),
            ..Dsp::default()
        },
        ..profile(Target::Flac {})
    };
    let choose = |copies: &[SourceCopy<'_>]| match choose_source(copies, capped_rate, |_| true) {
        Ok(SourceChoice::PassThrough(c, Codec::Flac)) => Some(c.source_item.raw()),
        Ok(SourceChoice::Blocked(_)) => None,
        other => panic!("{other:?}"),
    };
    assert_eq!(choose(&[copy(&fine), copy(&plain)]), Some(2));
    assert_eq!(choose(&[copy(&plain), copy(&fine)]), Some(2));
    // Alone, it can neither be sent as it is nor encoded whole.
    assert_eq!(choose(&[copy(&fine)]), None);
}

#[test]
fn floating_point_is_too_deep_whatever_the_decoder_says_of_its_bits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("float.wav");
    let mut bytes = deep_wav(&[0x3f00_0000; 441]);
    // The format code of floating point, in place of an integer's.
    bytes[20] = 3;
    std::fs::write(&path, bytes).unwrap();
    let capped = Dsp {
        max_bits: Some(24),
        ..Dsp::default()
    };
    for bits in [Some(32), None] {
        let mut pcm = Pcm::open(&path, None).unwrap();
        assert_eq!(pcm.source.info.codec, "pcm_f32le");
        pcm.source.info.bits = bits;
        assert!(!pcm.too_deep(capped));
        let out = dir.path().join("float.flac");
        let refused = FlacEncoder
            .encode(
                pcm,
                profile(Target::Flac {}),
                blake3::hash(b"key"),
                &out,
                &AtomicBool::new(false),
                Priority::Background,
            )
            .unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(refused.to_string().contains("more bits"), "{refused}");
        assert!(!out.exists());
    }
}

#[test]
fn companded_pcm_is_lossy_whatever_its_asset_was_taken_for() {
    use ritornel_domain::selection::Candidate;
    for codec in ["pcm_alaw", "pcm_mulaw"] {
        // As an asset scanned under an earlier rule has it.
        let candidate = Candidate {
            asset: ritornel_domain::AudioAssetKey::from_raw(1),
            source_item: ritornel_domain::SourceItemKey::from_raw(1),
            lossless: true,
            sample_rate_hz: 8_000,
            bit_depth: Some(16),
            bitrate_kbps: None,
            missing: false,
        };
        let copy = SourceCopy {
            candidate: &candidate,
            codec,
            container: Some("wave"),
        };
        for p in [mp3(), opus(), profile(Target::Flac {})] {
            assert_eq!(
                choose_source(&[copy], p, |_| true).unwrap(),
                SourceChoice::Blocked(ritornel_contract::transcode::TranscodeBlocked::NoFormat),
                "{codec}"
            );
        }
    }
}

#[test]
fn a_hi_res_master_is_brought_down_to_the_same_flac_every_time() {
    if FlacEncoder.probe().unwrap().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let master = dir.path().join("master.wav");
    std::fs::write(&master, hi_res_wav(88_200, 4_410)).unwrap();
    let cd = Profile {
        target: Target::Flac {},
        dsp: Dsp {
            max_rate_hz: Some(44_100),
            max_bits: Some(16),
            ..Dsp::default()
        },
    };
    let encode = |name: &str, seed: &[u8]| {
        let path = dir.path().join(name);
        let pcm = Pcm::open(&master, None).unwrap().known_as(
            AudioAsset {
                scheme: 1,
                hash: blake3::hash(seed),
            },
            GainTags::default(),
        );
        FlacEncoder
            .encode(
                pcm,
                cd,
                blake3::hash(b"key"),
                &path,
                &AtomicBool::new(false),
                Priority::Background,
            )
            .unwrap();
        path
    };
    let one = encode("one.flac", b"a");
    let read = |path: &Path| std::fs::read(path).unwrap();
    assert_eq!(read(&one), read(&encode("again.flac", b"a")));
    assert_ne!(read(&one), read(&encode("other.flac", b"b")));
    let (container, audio, _) = read_audio(&one);
    assert_eq!(container.as_deref(), Some("flac"));
    assert_eq!(
        (audio.sample_rate, audio.bits, audio.channels),
        (Some(44_100), Some(16), Some(2))
    );
    assert_eq!(audio.duration_ms, 50);

    // A master the format holds whole loses nothing on the way.
    let exact = dir.path().join("exact.flac");
    let wav = dir.path().join("cd.wav");
    std::fs::write(&wav, cd_wav(5, 8)).unwrap();
    FlacEncoder
        .encode(
            Pcm::open(&wav, None).unwrap(),
            cd,
            blake3::hash(b"key"),
            &exact,
            &AtomicBool::new(false),
            Priority::Background,
        )
        .unwrap();
    let samples = |path: &Path| {
        let mut all = Vec::new();
        Pcm::open(path, None)
            .unwrap()
            .stream(Dsp::default(), &AtomicBool::new(false), &mut |block| {
                all.extend_from_slice(block);
                Ok(())
            })
            .unwrap();
        all
    };
    assert_eq!(samples(&wav), samples(&exact));
}

#[test]
fn installed_encoders_write_gapless_audio() {
    let dir = tempfile::tempdir().unwrap();
    let stereo = dir.path().join("stereo.wav");
    std::fs::write(&stereo, cd_wav(75, 8)).unwrap();
    for (backend, profile, suffix) in [
        (&LameEncoder as &dyn Encoder, mp3(), "mp3"),
        (
            &LameEncoder,
            profile(Target::Mp3 {
                mode: Mp3::Cbr(128),
            }),
            "mp3",
        ),
        (&OpusEncoder, opus(), "opus"),
    ] {
        if backend.probe().unwrap().is_none() {
            continue;
        }
        for (input, channels, ms) in [
            (pcm(), 1, 500),
            (Pcm::open(&stereo, None).unwrap(), 2, 1000),
        ] {
            let path = dir.path().join(format!("encoded.{suffix}"));
            backend
                .encode(
                    input,
                    profile,
                    blake3::hash(b"test"),
                    &path,
                    &AtomicBool::new(false),
                    Priority::Background,
                )
                .unwrap();
            let bytes = std::fs::read(&path).unwrap();
            if suffix == "mp3" {
                assert!(bytes.windows(4).any(|b| b == b"Xing" || b == b"Info"));
                let output = Pcm::open(&path, None).unwrap();
                let spec = output.spec(profile.dsp).unwrap();
                assert_eq!(spec.channels, channels);
                let mut frames = 0;
                output
                    .stream(profile.dsp, &AtomicBool::new(false), &mut |block| {
                        frames += block.len() / channels;
                        Ok(())
                    })
                    .unwrap();
                assert_eq!(frames as u32, spec.rate * ms / 1000);
            } else {
                let header = bytes.windows(8).position(|s| s == b"OpusHead").unwrap();
                let skip = u16::from_le_bytes(bytes[header + 10..header + 12].try_into().unwrap());
                let last = bytes.windows(4).rposition(|s| s == b"OggS").unwrap();
                let granule = u64::from_le_bytes(bytes[last + 6..last + 14].try_into().unwrap());
                assert_eq!(granule - u64::from(skip), u64::from(ms) * 48);
            }
            std::fs::remove_file(&path).unwrap();
            if suffix == "opus" {
                let input = if channels == 1 {
                    pcm()
                } else {
                    Pcm::open(&stereo, None).unwrap()
                };
                backend
                    .encode(
                        input,
                        profile,
                        blake3::hash(b"test"),
                        &path,
                        &AtomicBool::new(false),
                        Priority::Background,
                    )
                    .unwrap();
                assert_eq!(bytes, std::fs::read(&path).unwrap());
                std::fs::remove_file(path).unwrap();
            }
        }
    }
}
