//! Whether a release that an online service describes is the album that some
//! files hold. Every number it decides by is in a [`Policy`]. See
//! docs/internals/identification.md.

pub(crate) mod names;
mod policy;

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use self::names::{
    in_order, is_placeholder, is_various, likeness, plain, tidy, versions, without_note,
};
use self::policy::Thresholds;
pub use self::policy::{Outcome, Policy, PolicyError, Step};

/// What a thing is called at a service: a scheme, such as
/// `musicbrainz:release`, and the ID in it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Identifier {
    /// The service and the kind of thing.
    pub scheme: String,
    /// The ID.
    pub value: String,
}

/// What an album's files say.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Album {
    /// The names of the album, the one that most files give first.
    pub names: Vec<String>,
    /// The album artists, in the same order.
    pub artists: Vec<String>,
    /// The files in playing order, which is all that their disc and track
    /// numbers decide here.
    pub files: Vec<File>,
}

/// What one file says. What it does not say is empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct File {
    /// The track's title.
    pub title: String,
    /// The track's artist.
    pub artist: String,
    /// How long its audio is.
    pub length_ms: Option<u64>,
}

/// A release as a service describes it, with what the fit test reads. Kept, it
/// can be tested again without the service once the files' tags change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Candidate {
    /// What it is called at the service.
    pub id: Identifier,
    /// Its title.
    pub title: String,
    /// The title of the album it is an edition of, where that is another.
    pub album_title: Option<String>,
    /// What is said beside the titles about which version it is.
    pub version_notes: Vec<String>,
    /// The names that its artists go under: each, and all together.
    pub artists: Vec<String>,
    /// Its tracks in order, without what is no track to compare.
    pub tracks: Vec<CandidateTrack>,
}

/// One track of a [`Candidate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CandidateTrack {
    /// Whether it is hidden before its disc's first track. Files may leave
    /// such tracks out.
    pub hidden: bool,
    /// Its title.
    pub title: String,
    /// How long it is, where the service knows.
    pub length_ms: Option<u64>,
}

/// Why no release fits. They are in the order they are found in, so of
/// several the last came nearest to fitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Misfit {
    /// There is no release to test.
    NoCandidate,
    /// The album has too few files to tell by.
    TooFewFiles,
    /// The length of a file, or of any track of the release, is not known.
    UnknownLength,
    /// The release has more or fewer tracks than there are files.
    TrackCount,
    /// A file is longer or shorter than its track.
    Lengths,
    /// Too few titles match.
    Titles,
    /// The artists' names differ.
    Artist,
    /// The album's names differ.
    Album,
    /// One name says it is a live record, a remix or the like, and the other
    /// does not say the same.
    Version,
    /// More than one release of a scheme fits.
    SeveralFit,
}

/// The identifiers to look up for an album whose files each carry `claims`:
/// by scheme as the step orders them, and in each scheme the one that most
/// files carry first.
pub fn identifiers_to_try(claims: &[Vec<Identifier>], step: Step<'_>) -> Vec<Identifier> {
    let step = step.settings();
    let mut to_try = Vec::new();
    for scheme in &step.schemes {
        // Each with the files that carry it, in the order first met.
        let mut carried: Vec<(&Identifier, BTreeSet<usize>)> = Vec::new();
        for (file, claims) in claims.iter().enumerate() {
            for claim in claims.iter().filter(|claim| claim.scheme == *scheme) {
                match carried.iter_mut().find(|(known, _)| *known == claim) {
                    Some((_, files)) => {
                        files.insert(file);
                    }
                    None => carried.push((claim, BTreeSet::from([file]))),
                }
            }
        }
        carried.sort_by_key(|(_, files)| std::cmp::Reverse(files.len()));
        to_try.extend(carried.into_iter().map(|(claim, _)| claim.clone()));
    }
    to_try.truncate(step.max_identifiers);
    to_try
}

/// The release among `candidates` that is the album: that of the first scheme,
/// as the step orders them, in which exactly one fits. A scheme in which none
/// does passes to the next. One in which several do ends the search, as a
/// later scheme cannot say which of them it is. Two identifiers of one
/// release count once.
pub fn identify<'a>(
    album: &Album,
    candidates: &'a [Candidate],
    step: Step<'_>,
) -> Result<&'a Candidate, Misfit> {
    let mut nearest = Misfit::NoCandidate;
    for scheme in &step.settings().schemes {
        let mut found: Option<&Candidate> = None;
        for candidate in candidates.iter().filter(|of| of.id.scheme == *scheme) {
            match (fit(album, candidate, step), found) {
                (Ok(()), None) => found = Some(candidate),
                (Ok(()), Some(found)) if candidate.id != found.id => {
                    return Err(Misfit::SeveralFit);
                }
                (Ok(()), Some(_)) => {}
                (Err(misfit), _) => nearest = nearest.max(misfit),
            }
        }
        if let Some(candidate) = found {
            return Ok(candidate);
        }
    }
    Err(nearest)
}

/// Whether a release, all of it, is the album.
pub fn fit(album: &Album, candidate: &Candidate, step: Step<'_>) -> Result<(), Misfit> {
    let limits = &step.settings().fit;
    if album.files.len() < limits.min_files {
        return Err(Misfit::TooFewFiles);
    }
    // Known for every track, also a hidden one that is not compared.
    let known = |length: Option<u64>| length.is_some_and(|length| length > 0);
    if !album.files.iter().all(|file| known(file.length_ms))
        || !candidate.tracks.iter().all(|track| known(track.length_ms))
    {
        return Err(Misfit::UnknownLength);
    }
    // Files hold the hidden tracks or not. Their number tells which.
    let with_hidden = candidate.tracks.len() == album.files.len();
    let tracks = candidate.tracks.iter();
    let tracks: Vec<_> = tracks.filter(|of| with_hidden || !of.hidden).collect();
    Said::new(album, limits).test(candidate, &tracks, limits)
}

/// What an album's files say, as it is compared.
struct Said {
    lengths: Vec<Option<u64>>,
    /// The files' titles, by [`title_key`].
    titles: Vec<String>,
    /// The album's names, by [`tidy`].
    names: Vec<String>,
    /// The kinds of version that any name the files give the album says, as
    /// it is written: what is tidied away may say one, as `(Live 2021)` does.
    versions: BTreeSet<&'static str>,
    /// The album's artists and the tracks', by [`plain`].
    artists: Vec<String>,
    /// Whether the files are of various artists.
    various: bool,
}

impl Said {
    fn new(album: &Album, limits: &Thresholds) -> Self {
        let meant = |name: &&str| !is_placeholder(&plain(name));
        let first = |names: &[String]| -> Vec<String> {
            let names = names.iter().map(|name| name.trim()).filter(meant);
            names.take(limits.names).map(str::to_owned).collect()
        };

        let mut credited: Vec<(&str, usize)> = Vec::new();
        for file in &album.files {
            let artist = file.artist.trim();
            match credited.iter_mut().find(|(known, _)| *known == artist) {
                Some((_, files)) => *files += 1,
                None => credited.push((artist, 1)),
            }
        }
        credited.retain(|(artist, _)| meant(artist));
        credited.sort_by_key(|(_, files)| std::cmp::Reverse(*files));
        let track_artists: Vec<String> = credited.iter().map(|(name, _)| plain(name)).collect();
        let people = track_artists.iter().collect::<BTreeSet<_>>().len();
        let various = album.artists.iter().any(|name| is_various(&plain(name)))
            || people > limits.various_over && people > album.files.len() / limits.various_files;

        let mut artists: Vec<String> = first(&album.artists).iter().map(|of| plain(of)).collect();
        artists.extend(track_artists.iter().take(limits.names).cloned());
        Self {
            lengths: album.files.iter().map(|file| file.length_ms).collect(),
            titles: album
                .files
                .iter()
                .map(|file| title_key(&file.title))
                .collect(),
            names: first(&album.names).iter().map(|name| tidy(name)).collect(),
            versions: album.names.iter().flat_map(|name| versions(name)).collect(),
            artists,
            various,
        }
    }

    /// Whether these tracks of a release are the files.
    fn test(
        &self,
        candidate: &Candidate,
        tracks: &[&CandidateTrack],
        limits: &Thresholds,
    ) -> Result<(), Misfit> {
        if tracks.len() != self.titles.len() {
            return Err(Misfit::TrackCount);
        }
        let near = self.lengths.iter().zip(tracks).all(|(ours, track)| {
            let lengths = ours.zip(track.length_ms);
            lengths.is_some_and(|(a, b)| a.abs_diff(b) <= limits.length_tolerance_ms)
        });
        if !near {
            return Err(Misfit::Lengths);
        }

        let titles: Vec<String> = tracks.iter().map(|track| title_key(&track.title)).collect();
        let matching = in_order(&self.titles, &titles, |a, b| same_title(a, b, limits));
        if (matching as f64) / (titles.len() as f64) < limits.titles {
            return Err(Misfit::Titles);
        }

        let artists: Vec<String> = candidate.artists.iter().map(|name| plain(name)).collect();
        let both_various = self.various && artists.iter().any(|name| is_various(name));
        if !both_various && alike(&self.artists, &artists) < limits.artist {
            return Err(Misfit::Artist);
        }

        let keys = |names: &[&str]| -> Vec<String> { names.iter().map(|of| plain(of)).collect() };
        let bare = |names: &[&str]| -> Vec<String> {
            names.iter().map(|of| plain(without_note(of))).collect()
        };
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let mut titles = vec![candidate.title.as_str()];
        titles.extend(candidate.album_title.as_deref());
        let theirs = keys(&titles);
        let without_notes = alike(&bare(&names), &theirs).max(alike(&bare(&names), &bare(&titles)));
        let named = alike(&keys(&names), &theirs);
        if named.max(limits.without_note * without_notes) < limits.album {
            return Err(Misfit::Album);
        }

        let notes = candidate.version_notes.iter().map(String::as_str);
        let said: BTreeSet<_> = titles.into_iter().chain(notes).flat_map(versions).collect();
        if self.versions != said {
            return Err(Misfit::Version);
        }
        Ok(())
    }
}

/// A title by [`plain`], or nothing for a placeholder, numbered or not, which
/// says nothing about the track.
fn title_key(title: &str) -> String {
    let title = plain(title);
    let unnumbered = title.trim_matches(|c: char| c.is_ascii_digit());
    if !unnumbered.is_empty() && is_placeholder(unnumbered) {
        return String::new();
    }
    title
}

/// Whether two titles, by [`title_key`], are the same.
fn same_title(a: &str, b: &str, limits: &Thresholds) -> bool {
    let shorter = a.chars().count().min(b.chars().count());
    let part = shorter > limits.contained_title_over && (a.contains(b) || b.contains(a));
    part || likeness_of(a, b) >= limits.title
}

/// The best likeness of any of `ours` to any of `theirs`.
fn alike(ours: &[String], theirs: &[String]) -> f64 {
    let pairs = ours.iter().flat_map(|a| theirs.iter().map(move |b| (a, b)));
    pairs.map(|(a, b)| likeness_of(a, b)).fold(0.0, f64::max)
}

/// How alike two names are, by [`plain`]. An empty one is like nothing.
fn likeness_of(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    likeness(a, b)
}

#[cfg(test)]
mod tests;
