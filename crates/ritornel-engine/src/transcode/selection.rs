//! Decide before opening a decoder. A pass-through uses the selected master
//! file directly, so its gapless metadata and compressed audio stay intact.

use super::{Codec, DEEPEST_FLAC, Profile, Target};
use ritornel_contract::transcode::TranscodeBlocked;
use ritornel_domain::payload::lossless;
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

    /// Whether its audio is lossless: by the codec as well, whoever made
    /// the candidate.
    fn lossless(&self) -> bool {
        self.candidate.lossless && lossless(self.codec)
    }

    /// Whether encoding it in `profile` loses nothing the profile does not
    /// say it loses. A FLAC encode holds no more than [`DEEPEST_FLAC`] bits,
    /// so a deeper master, or one in floating point, is only encoded to a
    /// profile that has a ceiling.
    fn encodes_to(&self, profile: Profile) -> bool {
        !matches!(profile.target, Target::Flac {})
            || profile.dsp.max_bits.is_some()
            || (!self.codec.starts_with("pcm_f")
                && self
                    .candidate
                    .bit_depth
                    .is_none_or(|bits| bits <= i64::from(DEEPEST_FLAC)))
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
/// again, so otherwise the track is blocked, as one is whose lossless masters
/// the profile cannot hold whole.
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
    if available().any(|c| c.lossless()) {
        let mut ranked: Vec<_> = available().filter(|c| c.lossless()).collect();
        ranked.sort_by(best);
        // For FLAC the best FLAC copy comes first: another is encoded to it
        // only where that cannot be sent.
        if matches!(profile.target, Target::Flac {})
            && let Some(at) = ranked
                .iter()
                .position(|c| c.taggable() == Some(Codec::Flac))
        {
            let flac = ranked.remove(at);
            let c = flac.candidate;
            if !profile.dsp.lowers(c.sample_rate_hz, c.bit_depth) {
                return Ok(SourceChoice::PassThrough(c, Codec::Flac));
            }
            ranked.insert(0, flac);
        }
        return Ok(ranked
            .iter()
            .find(|c| c.encodes_to(profile))
            .map_or(SourceChoice::Blocked(TranscodeBlocked::NoFormat), |c| {
                SourceChoice::Encode(c.candidate)
            }));
    }
    let accepted = available()
        .filter_map(|c| Some((c, c.taggable().filter(|codec| accepts(*codec))?)))
        .min_by(|(a, _), (b, _)| best(a, b));
    Ok(match accepted {
        Some((c, codec)) => SourceChoice::PassThrough(c.candidate, codec),
        None => SourceChoice::Blocked(TranscodeBlocked::NoFormat),
    })
}
