//! Decide before opening a decoder. A pass-through uses the selected master
//! file directly, so its gapless metadata and compressed audio stay intact.

use super::{Codec, Profile, Target};
use ritornel_contract::transcode::TranscodeBlocked;
use ritornel_domain::selection::{Candidate, preference};

/// A copy and how its audio is stored, as the scan read it.
#[derive(Debug, Clone, Copy)]
pub struct SourceCopy<'a> {
    pub candidate: &'a Candidate,
    pub codec: &'a str,
    /// The container as the reader names it, where it is known.
    pub container: Option<&'a str>,
}

impl SourceCopy<'_> {
    /// How the tag writer knows the file: its codec, in the container the
    /// writer takes it in. `None` for any other, which is only ever decoded.
    fn taggable(&self) -> Option<Codec> {
        match (self.codec, self.container?) {
            ("mp3", "mp3") => Some(Codec::Mp3),
            ("opus", "ogg") => Some(Codec::Opus),
            ("flac", "flac") => Some(Codec::Flac),
            _ => None,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum SourceChoice<'a> {
    PassThrough(&'a Candidate, Codec),
    Encode(&'a Candidate),
    Blocked(TranscodeBlocked),
}

/// A lossless master is encoded, or sent as it is where the profile is FLAC
/// and the master is within its ceilings. With none, a lossy master is sent
/// as it is where `accepts` takes its codec: lossy audio is never encoded
/// again, so otherwise the track is blocked.
pub fn choose_source<'a>(
    copies: &[SourceCopy<'a>],
    profile: Profile,
    accepts: impl Fn(Codec) -> bool,
) -> std::io::Result<SourceChoice<'a>> {
    profile.validate()?;
    let best = |a: &&SourceCopy<'a>, b: &&SourceCopy<'a>| preference(a.candidate, b.candidate);
    let available = || copies.iter().filter(|c| !c.candidate.missing);
    if available().next().is_none() {
        return Ok(SourceChoice::Blocked(TranscodeBlocked::NoSource));
    }
    let lossless = || available().filter(|c| c.candidate.lossless);
    if let Some(first) = lossless().min_by(best) {
        // A FLAC copy is preferred for FLAC: another is encoded to it only
        // where there is none.
        if matches!(profile.target, Target::Flac {})
            && let Some(flac) = lossless()
                .filter(|c| c.taggable() == Some(Codec::Flac))
                .min_by(best)
        {
            let c = flac.candidate;
            return Ok(if profile.dsp.lowers(c.sample_rate_hz, c.bit_depth) {
                SourceChoice::Encode(c)
            } else {
                SourceChoice::PassThrough(c, Codec::Flac)
            });
        }
        return Ok(SourceChoice::Encode(first.candidate));
    }
    let accepted = available()
        .filter_map(|c| Some((c, c.taggable().filter(|codec| accepts(*codec))?)))
        .min_by(|(a, _), (b, _)| best(a, b));
    Ok(match accepted {
        Some((c, codec)) => SourceChoice::PassThrough(c.candidate, codec),
        None => SourceChoice::Blocked(TranscodeBlocked::NoFormat),
    })
}
