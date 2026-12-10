//! The raw PCM command lines share sample packing and process lifetime.

use super::PcmSpec;
use super::quantise::Quantiser;
use super::{
    Encoder, EncoderId, Mp3, Pcm, Profile, Target, Vbr, check_cancel, master_error, publish, staged,
};
use std::io::{self, Read, Seek, Write};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct LameEncoder;
#[derive(Debug)]
pub struct OpusEncoder;
#[derive(Debug)]
pub struct FlacEncoder;

impl Encoder for LameEncoder {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        probe("lame")
    }
    fn supports(&self, profile: Profile) -> bool {
        matches!(profile.target, Target::Mp3 { .. }) && profile.validate().is_ok()
    }
    fn encode(
        &self,
        pcm: Pcm,
        profile: Profile,
        _key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        let Target::Mp3 { mode } = profile.target else {
            return Err(io::Error::other("expected MP3 profile"));
        };
        profile.validate()?;
        // Select an MP3 rate within the ceiling and let our shared DSP do
        // the conversion. LAME otherwise chooses its own rate and can
        // silently lower a requested CBR bitrate for MPEG-2 or MPEG-2.5.
        let ceiling = pcm.spec(profile.dsp)?.rate;
        let rate = mp3_rate(ceiling)?;
        let mut profile = profile;
        profile.dsp.max_rate_hz = Some(rate);
        let args = lame_args(pcm.spec(profile.dsp)?, mode)?;
        encode(
            crate::platform::encoder_command("lame").args(args),
            from_stdin,
            Feed {
                pcm,
                profile,
                samples: Quantiser::wide(),
            },
            output,
            cancel,
        )
    }
}

fn mp3_rate(ceiling: u32) -> io::Result<u32> {
    [48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000]
        .into_iter()
        .find(|rate| *rate <= ceiling)
        .ok_or_else(|| master_error("MP3 requires at least 8000 Hz"))
}

fn lame_args(spec: PcmSpec, mode: Mp3) -> io::Result<Vec<String>> {
    let channels = match spec.channels {
        1 => "m",
        2 => "j",
        _ => return Err(master_error("MP3 requires mono or stereo PCM")),
    };
    let mut args = [
        "--silent",
        "-r",
        "--signed",
        "--little-endian",
        "--bitwidth",
        "24",
        "-m",
        channels,
        "-s",
    ]
    .map(String::from)
    .to_vec();
    let in_rate = (f64::from(spec.rate) / 1000.0).to_string();
    let out_rate_hz = mp3_rate(spec.rate)?;
    let out_rate = (f64::from(out_rate_hz) / 1000.0).to_string();
    args.extend([in_rate, "--resample".into(), out_rate]);
    // -T also writes a seekable Info header for CBR, including encoder delay.
    args.push("-T".into());
    match mode {
        Mp3::V0 => args.push("-V0".into()),
        Mp3::V2 => args.push("-V2".into()),
        Mp3::Cbr(kbps) if (spec.rate < 16000 && kbps > 64) || (spec.rate < 32000 && kbps > 160) => {
            return Err(master_error(
                "MP3 bitrate exceeds the limit at this sample rate",
            ));
        }
        Mp3::Cbr(kbps) => args.extend(["--cbr".into(), "-b".into(), kbps.to_string()]),
    }
    Ok(args)
}

impl Encoder for OpusEncoder {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        probe("opusenc")
    }
    fn supports(&self, profile: Profile) -> bool {
        matches!(profile.target, Target::Opus { .. }) && profile.validate().is_ok()
    }
    fn encode(
        &self,
        pcm: Pcm,
        profile: Profile,
        key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        // opusenc chooses a random stream serial by default. Each derivative
        // is a single Ogg logical stream, with a reproducible serial.
        let [a, b, c, d, ..] = *key.as_bytes();
        let serial = u32::from_le_bytes([a, b, c, d]) & 0x7fff_ffff;
        let args = opus_args(pcm.spec(profile.dsp)?, profile, serial)?;
        encode(
            crate::platform::encoder_command("opusenc").args(args),
            from_stdin,
            Feed {
                pcm,
                profile,
                samples: Quantiser::wide(),
            },
            output,
            cancel,
        )
    }
}

impl Encoder for FlacEncoder {
    fn probe(&self) -> io::Result<Option<EncoderId>> {
        probe("flac")
    }
    fn supports(&self, profile: Profile) -> bool {
        matches!(profile.target, Target::Flac {}) && profile.validate().is_ok()
    }
    fn encode(
        &self,
        pcm: Pcm,
        profile: Profile,
        _key: blake3::Hash,
        output: &Path,
        cancel: &AtomicBool,
    ) -> io::Result<()> {
        if !self.supports(profile) {
            return Err(io::Error::other("expected FLAC profile"));
        }
        if pcm.too_deep(profile.dsp) {
            return Err(master_error(
                "the master has more bits than a FLAC encode holds: the profile needs a ceiling",
            ));
        }
        let width = pcm.width(profile.dsp);
        let samples = if pcm.loses(profile.dsp, width) {
            Quantiser::dithered(width, pcm.seed)
        } else {
            Quantiser::exact(width)
        };
        let args = flac_args(pcm.spec(profile.dsp)?, width)?;
        encode(
            crate::platform::encoder_command("flac").args(args),
            |command, stage| {
                command.arg("--output-name").arg(stage).arg("-");
            },
            Feed {
                pcm,
                profile,
                samples,
            },
            output,
            cancel,
        )
    }
}

fn flac_args(spec: PcmSpec, width: u16) -> io::Result<Vec<String>> {
    if !matches!(spec.channels, 1..=8) {
        return Err(master_error("FLAC requires one to eight channels"));
    }
    Ok(vec![
        "--totally-silent".into(),
        // The stage is there already.
        "--force".into(),
        "--force-raw-format".into(),
        "--endian=little".into(),
        "--sign=signed".into(),
        format!("--channels={}", spec.channels),
        format!("--bps={width}"),
        format!("--sample-rate={}", spec.rate),
        "-8".into(),
    ])
}

/// What an encoder is fed.
pub(crate) struct Feed {
    pub(crate) pcm: Pcm,
    pub(crate) profile: Profile,
    pub(crate) samples: Quantiser,
}

/// Reads standard input and writes the file named last.
pub(crate) fn from_stdin(command: &mut Command, stage: &Path) {
    command.arg("-").arg(stage);
}

fn opus_args(spec: PcmSpec, profile: Profile, serial: u32) -> io::Result<Vec<String>> {
    profile.validate()?;
    let Target::Opus {
        bitrate_kbps,
        complexity,
        vbr,
    } = profile.target
    else {
        return Err(io::Error::other("expected Opus profile"));
    };
    // Raw multichannel input needs an explicit channel layout conversion.
    if !matches!(spec.channels, 1 | 2) {
        return Err(master_error("Opus requires mono or stereo PCM"));
    }
    let mode = match vbr {
        Vbr::Variable => "--vbr",
        Vbr::Constrained => "--cvbr",
        Vbr::HardCbr => "--hard-cbr",
    };
    Ok(vec![
        "--quiet".into(),
        "--serial".into(),
        serial.to_string(),
        "--raw".into(),
        "--raw-bits".into(),
        "24".into(),
        "--raw-endianness".into(),
        "0".into(),
        "--raw-rate".into(),
        spec.rate.to_string(),
        "--raw-chan".into(),
        spec.channels.to_string(),
        "--bitrate".into(),
        bitrate_kbps.to_string(),
        "--comp".into(),
        complexity.to_string(),
        mode.into(),
    ])
}

fn version(family: &'static str, banner: &str) -> io::Result<EncoderId> {
    let mut words = banner.split_whitespace();
    let value = match family {
        // flac 1.5.0
        "flac" if words.next() == Some("flac") => words.next(),
        "lame" if words.next() == Some("LAME") => words.skip_while(|w| *w != "version").nth(1),
        "opusenc" if words.next() == Some("opusenc") => {
            // opusenc from opus-tools 0.2 (using libopus 1.5.2)
            let tool = words.find(|w| w.starts_with(|c: char| c.is_ascii_digit()));
            if let Some(tool) = tool
                && let Some(lib) = words.skip_while(|w| *w != "libopus").nth(1)
                && lib.starts_with(|c: char| c.is_ascii_digit())
            {
                return Ok(EncoderId {
                    family,
                    version: format!("{tool}/{}", lib.trim_end_matches(')')),
                });
            }
            None
        }
        _ => None,
    };
    let version = value
        .filter(|w| w.starts_with(|c: char| c.is_ascii_digit()))
        .ok_or_else(|| io::Error::other(format!("unrecognized {family} version")))?;
    Ok(EncoderId {
        family,
        version: version.to_owned(),
    })
}

fn probe(family: &'static str) -> io::Result<Option<EncoderId>> {
    let (banner, writer) = io::pipe()?;
    let mut cmd = crate::platform::encoder_command(family);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer);
    let child = crate::platform::spawn_hidden(&mut cmd);
    drop(cmd);
    let mut child = match child {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        other => other?,
    };
    let until = Instant::now() + Duration::from_secs(2);
    let (send, read) = std::sync::mpsc::sync_channel(1);
    if let Err(error) = std::thread::Builder::new()
        .name("transcode-probe".into())
        .spawn(move || {
            let _ = send.send(probe_banner(banner));
        })
    {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    let status = wait(&mut child, || {
        if Instant::now() >= until {
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "encoder probe timed out",
            ))
        } else {
            Ok(())
        }
    })?;
    if !status.success() {
        return Err(io::Error::other(format!(
            "{family} probe exited with {status}"
        )));
    }
    let banner = read
        .recv_timeout(until.saturating_duration_since(Instant::now()))
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "encoder probe output did not close",
            )
        })??;
    version(family, &banner).map(Some)
}

fn probe_banner(mut pipe: impl Read) -> io::Result<String> {
    let banner = diagnostic(&mut pipe)?;
    io::copy(&mut pipe, &mut io::sink())?;
    Ok(banner)
}

fn diagnostic(file: impl Read) -> io::Result<String> {
    let mut bytes = Vec::new();
    file.take(4096).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_owned())
}

#[expect(
    clippy::disallowed_methods,
    reason = "polls child process exit under a deadline without blocking async workers"
)]
fn wait(child: &mut Child, check: impl Fn() -> io::Result<()>) -> io::Result<ExitStatus> {
    loop {
        match check().and_then(|()| child.try_wait()) {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    }
}

pub(crate) fn encode(
    cmd: &mut Command,
    files: impl FnOnce(&mut Command, &Path),
    feed: Feed,
    output: &Path,
    cancel: &AtomicBool,
) -> io::Result<()> {
    check_cancel(cancel)?;
    let Feed {
        pcm,
        profile,
        mut samples,
    } = feed;
    let stage = staged(output)?;
    let mut stderr = tempfile::tempfile_in(super::output_dir(output))?;
    files(cmd, &std::path::absolute(stage.path())?);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    let child = crate::platform::spawn_in_background(cmd);
    // Release the command's handle too, so Windows can remove the diagnostic file.
    cmd.stderr(Stdio::null());
    let mut child = child?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing encoder stdin"))?;
    // The child can stall with a full pipe. Its waiter must be able to kill
    // it even while the decoding thread is blocked writing that pipe.
    let failed = AtomicBool::new(false);
    let (sent, status) = std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            wait(&mut child, || {
                check_cancel(cancel)?;
                check_cancel(&failed)
            })
        });
        let mut bytes = Vec::new();
        let sent = pcm.stream(profile.dsp, cancel, &mut |block| {
            samples.pack(block, &mut bytes);
            input.write_all(&bytes)
        });
        drop(input);
        if sent
            .as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::BrokenPipe)
        {
            failed.store(true, std::sync::atomic::Ordering::Release);
        }
        (
            sent,
            waiter
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("encoder waiter panicked"))),
        )
    });
    check_cancel(cancel)?;
    // A child can also fail after the decoder stops feeding it a damaged master.
    if sent
        .as_ref()
        .is_err_and(|e| e.kind() == io::ErrorKind::InvalidData)
    {
        return sent;
    }
    if let Ok(status) = status
        && !status.success()
    {
        stderr.rewind()?;
        return Err(io::Error::other(format!(
            "encoder exited with {status}: {}",
            diagnostic(&mut stderr)?
        )));
    }
    sent?;
    status?;
    if std::fs::metadata(stage.path())?.len() == 0 {
        return Err(io::Error::other("encoder produced no audio"));
    }
    publish(stage, output, cancel)
}

/// Encodes an already-decoded interleaved `f32` PCM buffer directly through
/// `opusenc` or `lame` without re-decoding the source file from disk.
///
/// Runs at normal scheduling priority when `foreground` is true (interactive
/// ABX switching) or lowered priority when false (background pre-warming).
pub fn encode_f32_pcm(
    samples: &[f32],
    spec: PcmSpec,
    profile: Profile,
    key: blake3::Hash,
    output: &Path,
    cancel: &AtomicBool,
    foreground: bool,
) -> io::Result<()> {
    check_cancel(cancel)?;
    profile.validate()?;
    let (program, args) = match profile.target {
        Target::Opus { .. } => {
            let [a, b, c, d, ..] = *key.as_bytes();
            let serial = u32::from_le_bytes([a, b, c, d]) & 0x7fff_ffff;
            ("opusenc", opus_args(spec, profile, serial)?)
        }
        Target::Mp3 { mode } => ("lame", lame_args(spec, mode)?),
        Target::Flac {} => return Err(io::Error::other("encode_f32_pcm expects Opus or MP3")),
    };

    let stage = staged(output)?;
    let mut stderr = tempfile::tempfile_in(super::output_dir(output))?;
    let mut cmd = crate::platform::encoder_command(program);
    cmd.args(args);
    from_stdin(&mut cmd, &std::path::absolute(stage.path())?);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(stderr.try_clone()?);
    let child = if foreground {
        crate::platform::spawn_hidden(&mut cmd)
    } else {
        crate::platform::spawn_in_background(&mut cmd)
    };
    cmd.stderr(Stdio::null());
    let mut child = child?;
    let mut input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("missing encoder stdin"))?;

    let failed = AtomicBool::new(false);
    let (sent, status) = std::thread::scope(|s| {
        let waiter = s.spawn(|| {
            wait(&mut child, || {
                check_cancel(cancel)?;
                check_cancel(&failed)
            })
        });
        let mut quant = Quantiser::wide();
        let mut bytes = Vec::new();
        let mut write_res: io::Result<()> = Ok(());
        for chunk in samples.chunks(16_384) {
            if let Err(err) = check_cancel(cancel) {
                write_res = Err(err);
                break;
            }
            quant.pack(chunk, &mut bytes);
            if let Err(err) = input.write_all(&bytes) {
                write_res = Err(err);
                break;
            }
        }
        drop(input);
        if write_res
            .as_ref()
            .is_err_and(|e| e.kind() != io::ErrorKind::BrokenPipe)
        {
            failed.store(true, std::sync::atomic::Ordering::Release);
        }
        (
            write_res,
            waiter
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("encoder waiter panicked"))),
        )
    });
    check_cancel(cancel)?;
    if let Ok(status) = status
        && !status.success()
    {
        stderr.rewind()?;
        return Err(io::Error::other(format!(
            "encoder exited with {status}: {}",
            diagnostic(&mut stderr)?
        )));
    }
    sent?;
    status?;
    if std::fs::metadata(stage.path())?.len() == 0 {
        return Err(io::Error::other("encoder produced no audio"));
    }
    publish(stage, output, cancel)
}

/// Probes whether a built-in system AAC encoder (CoreAudio `afconvert` on macOS)
/// is available for ephemeral ABX encoding.
pub fn probe_aac() -> Option<EncoderId> {
    crate::platform::aac_command()?;
    Some(EncoderId {
        family: "afconvert",
        version: "CoreAudio AAC".to_owned(),
    })
}

/// Encodes an already-decoded interleaved `f32` PCM buffer into an MPEG-4 AAC-LC
/// file using macOS CoreAudio (`afconvert`) VBR Constrained strategy at maximum
/// encoder quality (`-q 127`).
pub fn encode_aac_f32_pcm(
    samples: &[f32],
    spec: PcmSpec,
    bitrate_kbps: u16,
    output: &Path,
    cancel: &AtomicBool,
    foreground: bool,
) -> io::Result<()> {
    check_cancel(cancel)?;
    if !matches!(spec.channels, 1 | 2) {
        return Err(master_error("AAC ABX requires mono or stereo PCM"));
    }
    if !(16..=320).contains(&bitrate_kbps) {
        return Err(io::Error::other("AAC bitrate must be 16–320 kbps"));
    }
    let Some(mut cmd) = crate::platform::aac_command() else {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "system AAC encoder is not available on this platform",
        ));
    };

    let data_bytes = samples
        .len()
        .checked_mul(4)
        .and_then(|n| u32::try_from(n).ok())
        .ok_or_else(|| io::Error::other("audio buffer too large for WAV header"))?;
    let riff_size = data_bytes
        .checked_add(36)
        .ok_or_else(|| io::Error::other("audio buffer too large for WAV header"))?;

    let dir = super::output_dir(output);
    let wav_tmp = tempfile::Builder::new()
        .prefix("abx-pcm-")
        .suffix(".wav")
        .tempfile_in(dir)?;
    {
        let mut w = io::BufWriter::with_capacity(64 * 1024, wav_tmp.as_file());
        let ch = u16::try_from(spec.channels).unwrap_or(2);
        let block_align = ch.saturating_mul(4);
        let byte_rate = spec.rate.saturating_mul(u32::from(block_align));
        w.write_all(b"RIFF")?;
        w.write_all(&riff_size.to_le_bytes())?;
        w.write_all(b"WAVE")?;
        w.write_all(b"fmt ")?;
        w.write_all(&16u32.to_le_bytes())?;
        w.write_all(&3u16.to_le_bytes())?; // WAVE_FORMAT_IEEE_FLOAT
        w.write_all(&ch.to_le_bytes())?;
        w.write_all(&spec.rate.to_le_bytes())?;
        w.write_all(&byte_rate.to_le_bytes())?;
        w.write_all(&block_align.to_le_bytes())?;
        w.write_all(&32u16.to_le_bytes())?;
        w.write_all(b"data")?;
        w.write_all(&data_bytes.to_le_bytes())?;
        let mut raw = Vec::with_capacity(16_384 * 4);
        for chunk in samples.chunks(16_384) {
            check_cancel(cancel)?;
            raw.clear();
            for &s in chunk {
                raw.extend_from_slice(&s.to_le_bytes());
            }
            w.write_all(&raw)?;
        }
        w.flush()?;
    }
    check_cancel(cancel)?;

    let stage = tempfile::Builder::new()
        .prefix("abx-aac-")
        .suffix(".m4a")
        .tempfile_in(dir)?;
    let mut stderr = tempfile::tempfile_in(dir)?;
    let data_fmt = if spec.rate > 48_000 {
        "aac@48000"
    } else {
        "aac"
    };
    let bitrate_bps = u32::from(bitrate_kbps).saturating_mul(1000).to_string();
    cmd.args([
        "-f",
        "m4af",
        "-d",
        data_fmt,
        "-s",
        "2",
        "-b",
        &bitrate_bps,
        "-q",
        "127",
        "--no-filler",
    ])
    .arg(std::path::absolute(wav_tmp.path())?)
    .arg(std::path::absolute(stage.path())?)
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(stderr.try_clone()?);

    let child = if foreground {
        crate::platform::spawn_hidden(&mut cmd)
    } else {
        crate::platform::spawn_in_background(&mut cmd)
    };
    cmd.stderr(Stdio::null());
    let mut child = child?;
    let status = wait(&mut child, || check_cancel(cancel))?;
    drop(wav_tmp);
    check_cancel(cancel)?;
    if !status.success() {
        stderr.rewind()?;
        return Err(io::Error::other(format!(
            "afconvert exited with {status}: {}",
            diagnostic(&mut stderr)?
        )));
    }
    if std::fs::metadata(stage.path())?.len() == 0 {
        return Err(io::Error::other("afconvert produced no audio"));
    }
    publish(stage, output, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{mp3, opus, pcm};
    #[test]
    fn raw_arguments_select_framing_channels_and_quality() {
        let spec = PcmSpec {
            rate: 44100,
            channels: 2,
        };
        for (mode, end) in [
            (Mp3::V0, vec!["-V0"]),
            (Mp3::V2, vec!["-V2"]),
            (Mp3::Cbr(320), vec!["--cbr", "-b", "320"]),
        ] {
            let mut args = vec![
                "--silent",
                "-r",
                "--signed",
                "--little-endian",
                "--bitwidth",
                "24",
                "-m",
                "j",
                "-s",
                "44.1",
                "--resample",
                "44.1",
                "-T",
            ];
            args.extend(end);
            assert_eq!(lame_args(spec, mode).unwrap(), args);
        }
        for (vbr, flag) in [
            (Vbr::HardCbr, "--hard-cbr"),
            (Vbr::Constrained, "--cvbr"),
            (Vbr::Variable, "--vbr"),
        ] {
            let p = Profile {
                target: Target::Opus {
                    bitrate_kbps: 192,
                    complexity: 7,
                    vbr,
                },
                ..opus()
            };
            assert_eq!(
                opus_args(spec, p, 257).unwrap(),
                [
                    "--quiet",
                    "--serial",
                    "257",
                    "--raw",
                    "--raw-bits",
                    "24",
                    "--raw-endianness",
                    "0",
                    "--raw-rate",
                    "44100",
                    "--raw-chan",
                    "2",
                    "--bitrate",
                    "192",
                    "--comp",
                    "7",
                    flag
                ]
            );
        }
        assert_eq!(mp3_rate(96_000).unwrap(), 48_000);
        assert_eq!(mp3_rate(44_100).unwrap(), 44_100);
        assert_eq!(
            flac_args(spec, 16).unwrap(),
            [
                "--totally-silent",
                "--force",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
                "--channels=2",
                "--bps=16",
                "--sample-rate=44100",
                "-8"
            ]
        );
        assert!(!FlacEncoder.supports(mp3()));
        assert!(!LameEncoder.supports(opus()));
        assert!(!OpusEncoder.supports(mp3()));
    }

    #[test]
    fn unsupported_master_formats_fail_only_the_track() {
        let surround = PcmSpec {
            rate: 44_100,
            channels: 6,
        };
        for error in [
            lame_args(surround, Mp3::V2).unwrap_err(),
            opus_args(surround, opus(), 1).unwrap_err(),
            flac_args(
                PcmSpec {
                    channels: 9,
                    ..surround
                },
                16,
            )
            .unwrap_err(),
            mp3_rate(7999).unwrap_err(),
            lame_args(
                PcmSpec {
                    rate: 16_000,
                    channels: 2,
                },
                Mp3::Cbr(320),
            )
            .unwrap_err(),
            lame_args(
                PcmSpec {
                    rate: 8000,
                    channels: 2,
                },
                Mp3::Cbr(128),
            )
            .unwrap_err(),
        ] {
            assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{error}");
        }
    }

    #[test]
    fn probe_names_the_codec_version() {
        assert_eq!(
            version("lame", "LAME 64bits version 3.100 (url)")
                .unwrap()
                .version,
            "3.100"
        );
        assert_eq!(
            version("opusenc", "opusenc opus-tools 0.2 (using libopus 1.5.2)")
                .unwrap()
                .version,
            "0.2/1.5.2"
        );
        assert_eq!(version("flac", "flac 1.5.0").unwrap().version, "1.5.0");
        assert!(version("flac", "flac: not").is_err());
        assert!(version("lame", "unknown").is_err());
        assert!(version("opusenc", "opusenc opus-tools 0.2").is_err());
    }
    #[cfg(unix)]
    #[test]
    fn an_encoder_runs_at_a_lower_priority() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("audio");
        // It looks at its priority once it has read all it is fed, which is
        // after the spawn, and writes it as what it encoded.
        encode(
            Command::new("sh").args(["-c", r#"cat >/dev/null; ps -o nice= -p $$ >"$1""#]),
            from_stdin,
            Feed {
                pcm: pcm(),
                profile: mp3(),
                samples: Quantiser::wide(),
            },
            &output,
            &AtomicBool::new(false),
        )
        .unwrap();
        let nice = std::fs::read_to_string(output).unwrap();
        assert!(nice.trim().parse::<i32>().unwrap() >= 10, "{nice}");
    }

    #[test]
    fn a_long_encoder_banner_is_drained_but_only_its_prefix_is_kept() {
        let mut banner = io::Cursor::new(vec![b'x'; 128 * 1024]);
        assert_eq!(probe_banner(&mut banner).unwrap().len(), 4096);
        assert_eq!(banner.position(), 128 * 1024);
    }

    #[test]
    fn encoder_diagnostics_work_without_a_system_temp_directory() {
        const ATTEMPT: &str = "RITORNEL_TEST_ENCODER_ATTEMPT";
        if let Some(dir) = std::env::var_os(ATTEMPT) {
            assert!(probe("ritornel-absent-test-encoder").unwrap().is_none());
            let error = encode(
                Command::new(std::env::current_exe().unwrap()).arg("--invalid-test-harness-option"),
                from_stdin,
                Feed {
                    pcm: pcm(),
                    profile: mp3(),
                    samples: Quantiser::wide(),
                },
                &Path::new(&dir).join("audio"),
                &AtomicBool::new(false),
            )
            .unwrap_err();
            assert!(error.to_string().contains("encoder exited"), "{error}");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        let name = "cli::tests::encoder_diagnostics_work_without_a_system_temp_directory";
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(ATTEMPT, dir.path())
            .env("TMPDIR", &missing)
            .env("TMP", &missing)
            .env("TEMP", &missing)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&result.stdout);
        assert!(result.status.success(), "{stdout}");
        assert!(stdout.contains("test result: ok. 1 passed;"), "{stdout}");
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "polls directory cleanup bounded by a 60s deadline"
    )]
    fn child_failures_do_not_publish_partial_output() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("audio");
        for mut command in [Command::new(dir.path().join("absent")), {
            let mut c = Command::new(std::env::current_exe().unwrap());
            c.arg("--invalid-test-harness-option");
            c
        }] {
            let feed = Feed {
                pcm: pcm(),
                profile: mp3(),
                samples: Quantiser::wide(),
            };
            assert!(
                encode(
                    &mut command,
                    from_stdin,
                    feed,
                    &output,
                    &AtomicBool::new(false)
                )
                .is_err()
            );
            // Windows goes on listing a file that has been removed while any
            // program, such as its virus scanner, still has it open.
            let deadline = Instant::now() + Duration::from_secs(60);
            while let Some(left) = dir.path().read_dir().unwrap().next() {
                assert!(Instant::now() < deadline, "never removed {left:?}");
                // sleep: between looks; the deadline bounds them.
                std::thread::sleep(Duration::from_millis(5));
            }
        }
    }
}
