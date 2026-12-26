//! Whether a release that an online service describes is the album that some
//! files hold. Every number it decides by is in a [`Policy`]. See
//! docs/internals/identification.md.

pub(crate) mod names;
mod policy;

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use self::names::{
    in_order, is_placeholder, is_symbols, is_various, key, likeness, plain, tidy, versions,
    without_note,
};
pub use self::policy::{Discs, FileIdentifier, Limits, Outcome, Policy, PolicyError, Step};
use self::policy::{Representative, Thresholds};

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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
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
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct File {
    /// The track's title.
    pub title: String,
    /// The track's artist.
    pub artist: String,
    /// How long its audio is.
    pub length_ms: Option<u64>,
}

/// How far apart the lengths of two copies of one track may be: what encoders
/// add to the ends of a file, and less than two masters of it differ by.
const COPIES_WITHIN_MS: u64 = 100;

/// Whether files that are all of one track of the library say the same of it,
/// in all that is compared, so that any of them can stand for the others.
/// Those without a length do not.
pub fn are_copies(files: &[File]) -> bool {
    let said = |file: &File| (title_key(&file.title), key(&file.artist));
    let same = files.windows(2).all(|pair| match pair {
        [a, b] => said(a) == said(b),
        _ => true,
    });
    let lengths: Option<Vec<u64>> = files.iter().map(|file| file.length_ms).collect();
    let apart = lengths.and_then(|all| Some(all.iter().max()? - all.iter().min()?));
    same && apart.is_some_and(|apart| apart <= COPIES_WITHIN_MS)
}

/// An album as a service describes it: one release of it, or the album alone
/// where the service knows it by no release. It has what the fit test reads, so
/// that it can be kept, and tested again without the service once the files'
/// tags change. What keeps it has a form of its own for that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Candidate {
    /// What the release is called at the service. There is none when this is
    /// of the album alone.
    pub edition: Option<Identifier>,
    /// What the album is called there, where the service tells.
    pub album: Option<Identifier>,
    /// Its title.
    pub title: String,
    /// Its artists as they are credited together, to show.
    pub artist: String,
    /// The year it came out, where the service knows.
    pub year: Option<u16>,
    /// The country it came out in, in the service's word, where it knows.
    pub country: Option<String>,
    /// What it is on, such as `CD`, each named once.
    pub formats: Vec<String>,
    /// The page about it at the service, for a person to open.
    pub link: Option<String>,
    /// The title of the album it is an edition of, where that is another.
    pub album_title: Option<String>,
    /// What is said beside the titles about which version it is.
    pub version_notes: Vec<String>,
    /// The names that its artists go under: each, and all together.
    pub artists: Vec<String>,
    /// Its tracks in order, without what is no track to compare.
    pub tracks: Vec<CandidateTrack>,
}

impl Candidate {
    /// What it goes by: the release's ID, or the album's where there is no
    /// release. One of the two is always known of what a service names.
    pub fn id(&self) -> Option<&Identifier> {
        self.edition.as_ref().or(self.album.as_ref())
    }

    /// It, to keep and to show.
    pub fn summary(&self) -> Summary {
        let formats = self.formats.iter().take(MOST_FORMATS).cloned();
        let short = |word| cut(word, MOST_OF_A_WORD);
        Summary {
            edition: self.edition.clone(),
            album: self.album.clone(),
            title: shortened(self.title.clone()),
            artist: shortened(self.artist.clone()),
            year: self.year,
            country: self.country.clone().map(short),
            formats: formats.map(short).collect(),
            link: self.link.clone(),
            track_count: self.tracks.iter().filter(|track| !track.hidden).count(),
        }
    }

    /// Whether a service says the same in two answers, in all that it is
    /// identified by. What is only shown may differ.
    pub fn agrees(&self, other: &Self) -> bool {
        self.told() == other.told()
    }

    fn told(&self) -> impl PartialEq + '_ {
        let ids = (&self.edition, &self.album);
        let names = (&self.title, &self.artist, &self.artists, &self.album_title);
        (ids, names, self.year, &self.version_notes, &self.tracks)
    }
}

/// How many characters of a name are shown. Real ones are shorter, and nothing
/// that a service sends may make a list too heavy to give.
pub const MOST_SHOWN: usize = 200;

/// How many formats are shown, and how many characters of each, and of a
/// country: they are words from a short list.
const MOST_FORMATS: usize = 10;
const MOST_OF_A_WORD: usize = 40;

/// A name to show, cut after [`MOST_SHOWN`] characters, of which the last is
/// then an ellipsis.
pub fn shortened(name: String) -> String {
    cut(name, MOST_SHOWN)
}

fn cut(name: String, most: usize) -> String {
    if name.chars().nth(most).is_none() {
        return name;
    }
    let mut start: String = name.chars().take(most - 1).collect();
    start.push('…');
    start
}

/// A [`Candidate`] in the few words that a person tells it by, each cut to be
/// [`shortened`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    /// What the release is called at the service, if it is of one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edition: Option<Identifier>,
    /// What the album is called there, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub album: Option<Identifier>,
    /// Its title.
    pub title: String,
    /// Its artists as they are credited together.
    pub artist: String,
    /// The year it came out, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub year: Option<u16>,
    /// The country it came out in, where that is known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub country: Option<String>,
    /// What it is on, such as `CD`: ten at most.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub formats: Vec<String>,
    /// The page about it at the service, if there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// How many tracks it has, without the hidden ones.
    pub track_count: usize,
}

impl Summary {
    /// What it goes by, as [`Candidate::id`] says.
    pub fn id(&self) -> Option<&Identifier> {
        self.edition.as_ref().or(self.album.as_ref())
    }
}

/// One track of a [`Candidate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CandidateTrack {
    /// Whether it is hidden before its disc's first track. Files may leave
    /// such tracks out.
    pub hidden: bool,
    /// Its title.
    pub title: String,
    /// How long it is, where the service knows.
    pub length_ms: Option<u64>,
}

/// A release that a service names for a disc.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscCandidate {
    /// The release, its tracks in order across all its media.
    pub release: Candidate,
    /// How many of those tracks are on each of its media, in order.
    pub media: Vec<usize>,
}

/// Why no release fits. They are in the order they are found in, so of
/// several the last came nearest to fitting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Misfit {
    /// There is nothing to look a release up by, so none was asked for.
    NoEvidence,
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
    /// A disc is not known to be the medium that its files' tracks are on.
    Discs,
    /// The listener said that the files are not of the release or its album.
    Refused,
}

/// Why no one release is the album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unmatched {
    /// Releases that cannot be told apart fit: several of one scheme, or
    /// those of several albums that have the discs, one for each album. They
    /// are [`MOST_TIED`] at most.
    Tie(Vec<Summary>),
    /// None fits, and why the nearest did not. It comes with that release, if
    /// all that came as near are of one album.
    Misfit(Misfit, Option<Box<Candidate>>),
}

/// How many releases of a tie are told.
pub const MOST_TIED: usize = 10;

impl From<Misfit> for Unmatched {
    fn from(misfit: Misfit) -> Self {
        Self::Misfit(misfit, None)
    }
}

impl Unmatched {
    fn tie<'a>(all: impl IntoIterator<Item = &'a Candidate>) -> Self {
        let tied = all.into_iter().take(MOST_TIED);
        Self::Tie(tied.map(Candidate::summary).collect())
    }

    /// None of these fits, each with why. `stands` picks one of the nearest,
    /// unless those are of several albums, which nothing here tells apart.
    fn misfit<'a>(
        missed: &[(Misfit, &'a Candidate)],
        stands: impl Fn(&[&'a Candidate]) -> Option<&'a Candidate>,
    ) -> Self {
        let Some(misfit) = missed.iter().map(|(misfit, _)| *misfit).max() else {
            return Misfit::NoCandidate.into();
        };
        let nearest = missed.iter().filter(|(of, _)| *of == misfit);
        let nearest: Vec<&Candidate> = nearest.map(|(_, release)| *release).collect();
        let albums: BTreeSet<_> = nearest
            .iter()
            .map(|of| of.album.as_ref().or(of.id()))
            .collect();
        let stands = (albums.len() == 1).then(|| stands(&nearest)).flatten();
        Self::Misfit(misfit, stands.cloned().map(Box::new))
    }
}

impl Misfit {
    /// A plain name for it.
    pub fn name(self) -> &'static str {
        match self {
            Self::NoEvidence => "no_evidence",
            Self::NoCandidate => "no_candidate",
            Self::TooFewFiles => "too_few_files",
            Self::UnknownLength => "unknown_length",
            Self::TrackCount => "track_count",
            Self::Lengths => "lengths",
            Self::Titles => "titles",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Version => "version",
            Self::Discs => "discs",
            Self::Refused => "refused",
        }
    }
}

/// The identifiers to look up for an album whose files each carry `claims`,
/// of those that can be looked up: by scheme as the step orders them, and in
/// each scheme the one that most files carry first. And whether they are all
/// of them, or only as many as the step allows.
pub fn identifiers_to_try(
    claims: &[Vec<Identifier>],
    step: FileIdentifier<'_>,
    can_be: impl Fn(&Identifier) -> bool,
) -> (Vec<Identifier>, bool) {
    let step = step.settings();
    let mut to_try = Vec::new();
    for scheme in &step.schemes {
        // Each with the files that carry it, in the order first met.
        let mut carried: Vec<(&Identifier, BTreeSet<usize>)> = Vec::new();
        for (file, claims) in claims.iter().enumerate() {
            for claim in claims
                .iter()
                .filter(|of| of.scheme == *scheme && can_be(of))
            {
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
    let all = to_try.len() <= step.max_identifiers;
    to_try.truncate(step.max_identifiers);
    (to_try, all)
}

/// The release among `candidates` that is the album: that of the first scheme,
/// as the step orders them, in which exactly one fits. A scheme in which none
/// does passes to the next. One in which several do ends the search, as a
/// later scheme cannot say which of them it is. Two identifiers of one
/// release count once. When none fits, the first of the nearest stands for
/// their album.
pub fn identify<'a>(
    album: &Album,
    candidates: &'a [Candidate],
    step: FileIdentifier<'_>,
) -> Result<&'a Candidate, Unmatched> {
    let mut missed = Vec::new();
    for scheme in &step.settings().schemes {
        let mut fitting: BTreeMap<&Identifier, &Candidate> = BTreeMap::new();
        for candidate in candidates {
            let Some(id) = candidate.id().filter(|id| id.scheme == *scheme) else {
                continue;
            };
            match fit(album, candidate, step.limits()) {
                Ok(()) => {
                    fitting.insert(id, candidate);
                }
                Err(misfit) => missed.push((misfit, candidate)),
            }
        }
        let mut found = fitting.into_values();
        match (found.next(), found.next()) {
            (None, _) => {}
            (Some(only), None) => return Ok(only),
            (Some(one), Some(other)) => {
                return Err(Unmatched::tie([one, other].into_iter().chain(found)));
            }
        }
    }
    Err(Unmatched::misfit(&missed, |nearest| {
        nearest.first().copied()
    }))
}

/// The search for the album that a set of discs is, one disc at a time.
#[derive(Debug)]
pub struct DiscSearch<'a> {
    album: &'a Album,
    step: Discs<'a>,
    editions: BTreeMap<Identifier, Edition>,
    discs: usize,
}

/// What is known of one edition.
#[derive(Debug)]
struct Edition {
    told: DiscCandidate,
    /// Whether it fits.
    fit: Result<(), Misfit>,
    /// The discs it has, by their order.
    discs: BTreeSet<usize>,
}

/// What a service said of an edition cannot be gone by: it said another thing
/// of it elsewhere, or not which album it is of, by which the pressings of one
/// album are told from two albums.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unusable;

impl<'a> DiscSearch<'a> {
    /// The search for the album of these files, with no disc known.
    pub fn new(album: &'a Album, step: Discs<'a>) -> Self {
        Self {
            album,
            step,
            editions: BTreeMap::new(),
            discs: 0,
        }
    }

    /// Adds a disc: the places of its files in the album, from 0, and the
    /// releases named for it. One named by the disc's ID comes with the places
    /// among its media of those that are the disc. One named for being close
    /// comes without: any may be it.
    pub fn add(
        &mut self,
        files: &[usize],
        releases: impl IntoIterator<Item = (DiscCandidate, Option<Vec<usize>>)>,
    ) -> Result<(), Unusable> {
        for (told, is_disc) in releases {
            let (album, limits) = (self.album, self.step.limits());
            let is_blank = |of: &Identifier| {
                let mut parts = [&of.scheme, &of.value].into_iter();
                parts.any(|part| part.trim().is_empty())
            };
            // By which pressings of one album are told from two albums.
            if told.release.album.as_ref().is_none_or(is_blank) {
                return Err(Unusable);
            }
            let id = told.release.edition.clone().ok_or(Unusable)?;
            let edition = self.editions.entry(id).or_insert_with(|| Edition {
                fit: fit(album, &told.release, limits),
                told: told.clone(),
                discs: BTreeSet::new(),
            });
            if edition.told.media != told.media || !edition.told.release.agrees(&told.release) {
                return Err(Unusable);
            }
            let may_be = is_disc.unwrap_or_else(|| (0..told.media.len()).collect());
            if may_be.iter().any(|medium| told.on(*medium, album) == files) {
                edition.discs.insert(self.discs);
            }
        }
        self.discs += 1;
        Ok(())
    }

    /// The release that stands for the album, by the discs so far. An edition
    /// must fit and have them all. Editions of one album that do are its
    /// pressings, and those of more are a tie. When there is none, the nearest
    /// are grouped alike. More discs only leave fewer
    /// editions, so without one now there is none in the end, and only a tie
    /// may yet be settled.
    pub fn found(&self) -> Result<Candidate, Unmatched> {
        let mut missed = Vec::new();
        let mut fitting: BTreeMap<Option<&Identifier>, Vec<&Candidate>> = BTreeMap::new();
        for edition in self.editions.values() {
            let release = &edition.told.release;
            match edition.fit {
                Err(misfit) => missed.push((misfit, release)),
                Ok(()) if edition.discs.len() < self.discs => {
                    missed.push((Misfit::Discs, release));
                }
                Ok(()) => {
                    let pressings = fitting.entry(release.album.as_ref()).or_default();
                    pressings.push(release);
                }
            }
        }
        let stands = self.step.representative;
        let mut albums = fitting.values();
        match (albums.next(), albums.next()) {
            (None, _) => Err(Unmatched::misfit(&missed, |nearest| stands.of(nearest))),
            (Some(pressings), None) => {
                let stands = stands.of(pressings).ok_or(Misfit::NoCandidate)?;
                Ok(stands.clone())
            }
            (Some(_), Some(_)) => Err(Unmatched::tie(
                fitting
                    .values()
                    .filter_map(|pressings| stands.of(pressings)),
            )),
        }
    }
}

impl Representative {
    /// The one of these pressings that stands for their album.
    fn of<'a>(self, pressings: &[&'a Candidate]) -> Option<&'a Candidate> {
        let pressings = pressings.iter().copied();
        match self {
            Self::Earliest => pressings.min_by_key(|of| (of.year.is_none(), of.year, &of.edition)),
        }
    }
}

impl DiscCandidate {
    /// The places of the files that are the numbered tracks of one of its
    /// media, when the release fits the album.
    fn on(&self, medium: usize, album: &Album) -> Vec<usize> {
        let before: usize = self.media.iter().take(medium).sum();
        let tracks = self.media.get(medium).map_or(0, |tracks| *tracks);
        let compared = compared(album, &self.release);
        let of_it = |(track, of): &(usize, &CandidateTrack)| {
            !of.hidden && (before..before + tracks).contains(track)
        };
        let places = compared.into_iter().enumerate();
        places
            .filter(|(_, of)| of_it(of))
            .map(|(place, _)| place)
            .collect()
    }
}

/// The tracks of a release that are compared with the album's files, each
/// with its place in the release. Files hold the hidden tracks or not, and
/// their number tells which.
fn compared<'a>(album: &Album, candidate: &'a Candidate) -> Vec<(usize, &'a CandidateTrack)> {
    let with_hidden = candidate.tracks.len() == album.files.len();
    let tracks = candidate.tracks.iter().enumerate();
    tracks.filter(|(_, of)| with_hidden || !of.hidden).collect()
}

/// Whether the files alone say enough for a step that needs `min_files` of them
/// to look a release up.
pub fn tells_enough(album: &Album, min_files: usize) -> Result<(), Misfit> {
    if album.files.len() < min_files {
        return Err(Misfit::TooFewFiles);
    }
    all_known(album.files.iter().map(|file| file.length_ms))
}

/// Without each length, no release fits.
fn all_known(mut lengths: impl Iterator<Item = Option<u64>>) -> Result<(), Misfit> {
    let known = lengths.all(|length| length.is_some_and(|length| length > 0));
    known.then_some(()).ok_or(Misfit::UnknownLength)
}

/// Whether a release, all of it, is the album.
pub fn fit(album: &Album, candidate: &Candidate, limits: Limits<'_>) -> Result<(), Misfit> {
    let Limits(limits) = limits;
    all_known(album.files.iter().map(|file| file.length_ms))?;
    // Known for every track, also a hidden one that is not compared.
    all_known(candidate.tracks.iter().map(|track| track.length_ms))?;
    let tracks: Vec<_> = compared(album, candidate)
        .into_iter()
        .map(|(_, track)| track)
        .collect();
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
        let meant = |name: &str| !is_placeholder(&plain(name));
        let names = album.names.iter().map(|name| name.trim());
        let names = names.filter(|name| !is_placeholder(&key(name)));
        let album_artists = album.artists.iter().map(|name| name.trim());
        let album_artists = album_artists.filter(|name| meant(name));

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

        let mut artists: Vec<String> = album_artists.take(limits.names).map(plain).collect();
        artists.extend(track_artists.iter().take(limits.names).cloned());
        Self {
            lengths: album.files.iter().map(|file| file.length_ms).collect(),
            titles: album
                .files
                .iter()
                .map(|file| title_key(&file.title))
                .collect(),
            names: names.take(limits.names).map(tidy).collect(),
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
        // Without a track there is nothing to compare, and nothing fits.
        if tracks.is_empty() || tracks.len() != self.titles.len() {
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

        let keys = |names: &[&str]| -> Vec<String> { names.iter().map(|of| key(of)).collect() };
        let bare = |names: &[&str]| -> Vec<String> {
            names.iter().map(|of| key(without_note(of))).collect()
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

/// A title by [`key`], or nothing for a placeholder, numbered or not, which
/// says nothing about the track.
fn title_key(title: &str) -> String {
    let title = key(title);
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
    let worded = !is_symbols(a) && !is_symbols(b);
    worded && part || likeness_of(a, b) >= limits.title
}

/// The best likeness of any of `ours` to any of `theirs`.
fn alike(ours: &[String], theirs: &[String]) -> f64 {
    let pairs = ours.iter().flat_map(|a| theirs.iter().map(move |b| (a, b)));
    pairs.map(|(a, b)| likeness_of(a, b)).fold(0.0, f64::max)
}

/// How alike two names are, by [`key`]. An empty one is like nothing, and one
/// of symbols alone only like itself.
fn likeness_of(a: &str, b: &str) -> f64 {
    if is_symbols(a) || is_symbols(b) {
        return if a == b && !a.is_empty() { 1.0 } else { 0.0 };
    }
    likeness(a, b)
}

#[cfg(test)]
mod tests;
