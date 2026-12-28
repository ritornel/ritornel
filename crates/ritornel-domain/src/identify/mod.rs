//! Whether a release that an online service describes is the album that some
//! files hold. A [`Policy`] sets the comparison thresholds. See
//! docs/internals/identification.md.

mod compare;
mod guards;
pub(crate) mod names;
mod policy;
mod review;
mod search;

use std::cmp::Reverse;
use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;

use serde::{Deserialize, Serialize};

pub use self::compare::{Compared, Place, Row, TrackList, compare};
use self::names::{
    in_order, is_placeholder, is_symbols, is_various, key, likeness, plain, tidy, versions,
    without_note,
};
pub use self::policy::{Discs, FileIdentifier, Limits, Outcome, Policy, PolicyError, Step};
use self::policy::{Representative, Thresholds};
pub use self::review::{Difference, Distance};
pub use self::search::{AlbumFound, SearchHit, SearchTerms, albums_found};

/// Whether an artist's name stands for nobody in particular.
pub fn is_placeholder_artist(name: &str) -> bool {
    let name = key(name);
    is_various(&name)
        || matches!(
            name.as_str(),
            "" | "unknownartist" | "unknown" | "traditional" | "anonymous" | "noartist"
        )
}

/// What a thing is called at a service: a scheme, such as
/// `musicbrainz:release`, and the ID in it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Identifier {
    /// The service and the kind of thing.
    pub scheme: String,
    /// The ID.
    pub value: String,
}

impl Identifier {
    /// One that a tag or a listener gives, as its service writes it.
    pub fn given(scheme: &str, value: &str) -> Self {
        Self {
            scheme: scheme.to_owned(),
            value: as_written(scheme, value),
        }
    }
}

/// An ID as the service of its scheme writes it. Only the schemes here are known to mean
/// the same in either case, so any other keeps the one it has.
pub(crate) fn as_written(scheme: &str, value: &str) -> String {
    let value = value.trim();
    match scheme.split(':').next() {
        // UUIDs.
        Some("musicbrainz" | "acoustid") => value.to_ascii_lowercase(),
        Some("isrc") => value.to_ascii_uppercase(),
        _ => value.to_owned(),
    }
}

/// What an album's files say.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Album {
    /// The names of the album, the one that most files give first.
    pub names: Vec<String>,
    /// The album artists, in the same order.
    pub artists: Vec<String>,
    /// The files in playing order.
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
    /// Whether it is numbered 0, before its disc's first track. It is written
    /// only where it is so, so that other albums keep their evidence hashes.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
    /// The disc that it is resolved by, where it has one. Policies before version 8
    /// did not compare it, so it is not written here: the evidence is hashed with
    /// it apart.
    #[serde(skip)]
    pub disc: Option<u32>,
    /// The track number, in the same way. It says only which track it is
    /// [beside](compare()), and is no evidence.
    #[serde(skip)]
    pub number: Option<u32>,
}

/// How far apart the lengths of two copies of one track may be: what encoders
/// add to the ends of a file, and less than two masters of it differ by.
const COPIES_WITHIN_MS: u64 = 100;

/// Whether files that are all of one track of the library say the same of it,
/// in all that is compared, so that any of them can stand for the others.
/// Those without a length do not.
pub fn are_copies(files: &[File]) -> bool {
    let said = |file: &File| (title_key(&file.title).0, key(&file.artist));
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
    /// What the album is classified as beside the titles, such as `Live`. It
    /// need not be so of this release.
    pub version_notes: Vec<String>,
    /// What is said beside the title of this very release, such as `demo tape`.
    pub disambiguation: Option<String>,
    /// The names that its artists go under: each, and all together.
    pub artists: Vec<String>,
    /// Composer credits preceding a separator in a classical release credit.
    pub composers: Vec<String>,
    /// Its tracks in order, without what is no track to compare.
    pub tracks: Vec<CandidateTrack>,
    /// How many of those tracks are on each of its media, in order. A medium
    /// that none of them is on has 0, so that the place of each says which disc
    /// it is. Empty where that is not known.
    pub media: Vec<usize>,
    /// How many tracks all of the release has, without the hidden ones, when
    /// those above are of some of its media alone.
    pub edition_track_count: Option<usize>,
    /// Positions of known non-audio media. Unknown formats count as audio.
    pub non_audio: Vec<usize>,
    /// Barcode of this pressing, where known.
    pub barcode: Option<String>,
    /// Only an exact disc lookup with a separate name check can set this.
    pub relaxed: bool,
}

impl Candidate {
    /// What it goes by: the release's ID, or the album's where there is no
    /// release. One of the two is always known of what a service names.
    pub fn id(&self) -> Option<&Identifier> {
        self.edition.as_ref().or(self.album.as_ref())
    }

    /// Its title, and that of its album where that is another.
    fn titles(&self) -> Vec<&str> {
        let own = [self.title.as_str()].into_iter();
        own.chain(self.album_title.as_deref()).collect()
    }

    fn track_count(&self) -> usize {
        let numbered = || self.tracks.iter().filter(|track| !track.hidden).count();
        self.edition_track_count.unwrap_or_else(numbered)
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
            track_count: self.track_count(),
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
        let notes = (&self.version_notes, &self.disambiguation);
        (
            ids,
            names,
            self.year,
            notes,
            &self.tracks,
            &self.media,
            &self.formats,
            &self.composers,
            &self.non_audio,
            &self.barcode,
        )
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
    /// Artist credits, individually and together.
    pub artists: Vec<String>,
    /// Whether it is hidden before its disc's first track. Files may leave
    /// such tracks out.
    pub hidden: bool,
    /// Its title.
    pub title: String,
    /// How long it is, where the service knows.
    pub length_ms: Option<u64>,
}

/// How well a release fits, the best first, so the least is the best.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fit {
    /// By the strict test, which any release may be put to.
    Exact,
    /// By the looser one for a release that an ID names. Each file has its
    /// track. Those of hidden files need only be listed.
    Near,
    /// By the looser one, and something is left over: a hidden file that the
    /// release does not list, or media that are none of the files' discs.
    Part,
}

/// Where a release comes among others that are compared with the same files, the
/// least first: those that fit best, then those that came nearest to fitting,
/// and of those alike the one of the earliest year known, and of the lowest
/// identifier.
pub fn rank(found: Result<Fit, Misfit>, release: &Candidate) -> impl Ord + '_ {
    let year = (release.year.is_none(), release.year);
    (found.map_err(Reverse), year, release.id())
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
    /// The length of a file is not known, or that of a track of a release that
    /// has to fit exactly.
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
    /// Too few of a compilation's track artists agree.
    TrackArtists,
    /// The files do not confirm the classical performer.
    Performer,
    /// The disc ID names a different album.
    DiscConflict,
    /// A physical rip cannot be the download-only edition.
    DownloadOnly,
    /// A disc is not known to be the medium that its files' tracks are on.
    Discs,
    /// The listener said that the files are not of the release or its album.
    Refused,
}

/// Why no one release is the album.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unmatched {
    /// Releases that cannot be told apart fit, all of them this well: several
    /// of one scheme, or those of several albums that have the discs, one for
    /// each album. They are [`MOST_TIED`] at most, by their [`rank`].
    Tie(Fit, Vec<Candidate>),
    /// None fits, and why the nearest did not.
    Misfit(Misfit),
}

/// How many releases of a tie are told.
pub const MOST_TIED: usize = 10;

impl From<Misfit> for Unmatched {
    fn from(misfit: Misfit) -> Self {
        Self::Misfit(misfit)
    }
}

impl Unmatched {
    fn tie(fit: Fit, mut all: Vec<&Candidate>) -> Self {
        all.sort_by(|a, b| rank(Ok(fit), a).cmp(&rank(Ok(fit), b)));
        let tied = all.into_iter().take(MOST_TIED);
        Self::Tie(fit, tied.cloned().collect())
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
            Self::TrackArtists => "va_tracks",
            Self::Performer => "performer",
            Self::DiscConflict => "disc_conflict",
            Self::DownloadOnly => "download_only",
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

/// The release among `candidates` that is the album, and how well it fits. Only
/// those that fit best count. Of these it is that of the first scheme, as the
/// step orders them, when it is the only one there. Several of that scheme are a
/// tie, as a later scheme cannot say which of them it is. Two identifiers of one
/// release count once.
pub fn identify<'a>(
    album: &Album,
    candidates: &'a [Candidate],
    step: FileIdentifier<'_>,
) -> Result<(Fit, &'a Candidate), Unmatched> {
    let mut nearest = Misfit::NoCandidate;
    let mut fitting: BTreeMap<(Fit, usize), BTreeMap<&Identifier, &Candidate>> = BTreeMap::new();
    for candidate in candidates {
        let Some(id) = candidate.id() else { continue };
        let mut schemes = step.settings().schemes.iter();
        let Some(scheme) = schemes.position(|of| *of == id.scheme) else {
            continue;
        };
        match fit(album, candidate, step.limits()) {
            Ok(fit) => {
                let alike = fitting.entry((fit, scheme)).or_default();
                alike.insert(id, candidate);
            }
            Err(misfit) => nearest = nearest.max(misfit),
        }
    }
    let ((fit, _), best) = fitting.pop_first().ok_or(nearest)?;
    let best: Vec<_> = best.into_values().collect();
    match best[..] {
        [only] => Ok((fit, only)),
        _ => Err(Unmatched::tie(fit, best)),
    }
}

/// The search for the album that a set of discs is, one disc at a time.
#[derive(Debug)]
pub struct DiscSearch<'a> {
    album: &'a Album,
    step: Discs<'a>,
    editions: BTreeMap<Identifier, Edition>,
    logged: bool,
    barcodes: BTreeSet<&'a str>,
    /// The places of each disc's files.
    discs: Vec<Vec<usize>>,
}

/// What is known of one edition.
#[derive(Debug)]
struct Edition {
    told: Candidate,
    /// Whether all of it fits.
    whole: Result<Fitted, Misfit>,
    /// The closest failed fit among the media named for each disc.
    medium_misfits: BTreeMap<usize, Misfit>,
    /// The discs it has, by their order.
    discs: BTreeSet<usize>,
    /// Every disc ID names the corresponding medium, ignoring lengths.
    exact_ids: BTreeSet<usize>,
    /// The discs whose files fit a medium of it alone, each with that medium.
    /// The disc's ID names it.
    alone: BTreeSet<(usize, usize)>,
}

impl Edition {
    /// The media from the place `from` that a disc's files fit alone.
    fn alone_from(&self, disc: usize, from: usize) -> impl Iterator<Item = usize> {
        let later = self.alone.range((disc, from)..=(disc, usize::MAX));
        later.map(|(_, medium)| *medium)
    }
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
            logged: false,
            barcodes: BTreeSet::new(),
            discs: Vec::new(),
        }
    }

    /// Prefer a pressing consistent with a logged rip.
    pub fn prefer_cd(&mut self, barcodes: impl Iterator<Item = &'a str>) {
        self.logged = true;
        self.barcodes.extend(barcodes);
    }

    /// Adds a disc: the places of its files in the album, from 0, and the
    /// releases named for it. One named by the disc's ID comes with the places
    /// among its media of those that are the disc. One named for being close
    /// comes without: any may be it.
    pub fn add(
        &mut self,
        files: &[usize],
        releases: impl IntoIterator<Item = (Candidate, Option<Vec<usize>>)>,
    ) -> Result<(), Unusable> {
        let (album, limits) = (self.album, self.step.limits());
        let place = self.discs.len();
        let of_disc = files.iter().filter_map(|place| album.files.get(*place));
        let disc = Album {
            files: of_disc.cloned().collect(),
            ..album.clone()
        };
        for (told, is_disc) in releases {
            let edition = self.edition(told)?;
            let told = &edition.told;
            // Only an ID says which medium a disc is.
            let named = is_disc.iter().flatten().filter(|_| limits.named);
            for &medium in named {
                if medium == place && !files.is_empty() {
                    let ordinary = album.files.iter().enumerate().filter(|(_, f)| !f.hidden);
                    let tracks = told.tracks.iter().enumerate().filter(|(_, t)| !t.hidden);
                    let positions = told.places(medium);
                    let on = ordinary
                        .zip(tracks)
                        .filter(|(_, (i, _))| positions.contains(i));
                    if on.map(|((i, _), _)| i).eq(files.iter().copied()) {
                        edition.exact_ids.insert(place);
                    }
                }
                match fit(&disc, &told.part(&[medium]), limits) {
                    Ok(_) => {
                        edition.alone.insert((place, medium));
                    }
                    Err(why) => {
                        let nearest = edition.medium_misfits.entry(place).or_insert(why);
                        *nearest = (*nearest).max(why);
                    }
                }
            }
            let may_be = is_disc.unwrap_or_else(|| (0..told.media.len()).collect());
            let is_on = |whole| may_be.iter().any(|of| told.on(*of, whole) == files);
            if edition.whole.as_ref().is_ok_and(is_on) {
                edition.discs.insert(place);
            }
        }
        self.discs.push(files.to_vec());
        Ok(())
    }

    /// Adds releases that were found by no disc. Without one that is known, an
    /// edition need only fit.
    pub fn offer(&mut self, releases: impl IntoIterator<Item = Candidate>) -> Result<(), Unusable> {
        let mut releases = releases.into_iter();
        releases.try_for_each(|told| self.edition(told).map(drop))
    }

    /// What is known of the edition that is told of, which is the same each
    /// time.
    fn edition(&mut self, told: Candidate) -> Result<&mut Edition, Unusable> {
        let is_blank = |of: &Identifier| {
            let mut parts = [&of.scheme, &of.value].into_iter();
            parts.any(|part| part.trim().is_empty())
        };
        // By which pressings of one album are told from two albums.
        if told.album.as_ref().is_none_or(is_blank) {
            return Err(Unusable);
        }
        let id = told.edition.clone().ok_or(Unusable)?;
        match self.editions.entry(id) {
            Entry::Occupied(had) if !had.get().told.agrees(&told) => Err(Unusable),
            Entry::Occupied(had) => Ok(had.into_mut()),
            Entry::Vacant(new) => Ok(new.insert(Edition {
                whole: fitted(self.album, &told, self.step.limits()),
                medium_misfits: BTreeMap::new(),
                told,
                discs: BTreeSet::new(),
                alone: BTreeSet::new(),
                exact_ids: BTreeSet::new(),
            })),
        }
    }

    /// Each edition and whether the disc IDs cover the program in order.
    pub fn into_candidates(self) -> impl Iterator<Item = (Candidate, bool)> {
        let discs = self.discs.len();
        self.editions.into_values().map(move |of| {
            let covered = of.exact_ids.len() == discs;
            (of.told, covered)
        })
    }

    /// Whether another disc may yet show that the album is some of the media of
    /// an edition: those so far are, and there are tracks on a later one.
    pub fn is_open(&self) -> bool {
        self.editions.values().any(|edition| {
            let mut discs = 0..self.discs.len();
            let next = |from, disc| Some(edition.alone_from(disc, from).next()? + 1);
            discs.try_fold(0, next).is_some_and(|used| {
                let mut later = edition.told.media.iter().skip(used);
                later.any(|tracks| *tracks > 0)
            })
        })
    }

    /// The release that stands for the album, by the discs so far, and how well
    /// it fits. An edition must have them all, and only those that fit best
    /// count. Of these, the editions of one album are its pressings, and those
    /// of more are a tie. More discs leave fewer editions that fit as a whole,
    /// but one may be [open](Self::is_open) still, and a tie may yet be settled.
    pub fn found(&self) -> Result<(Fit, Candidate), Unmatched> {
        self.found_preferring(|_| true)
    }

    /// Prefer a pressing that passes the automatic checks within each
    /// album. These checks must never break a tie between albums.
    pub fn found_preferring(
        &self,
        safe: impl Fn(&Candidate) -> bool,
    ) -> Result<(Fit, Candidate), Unmatched> {
        self.best(|edition| self.fitting(edition), safe)
    }

    /// A disc reply can itself name a strict rival even if a medium
    /// mismatch has kept it out of the ordinary result.
    pub fn has_rival(&self, candidate: &Candidate) -> bool {
        self.editions.values().any(|edition| {
            edition.told.album != candidate.album
                && fit(self.album, &edition.told, self.step.limits().strict()).is_ok()
        })
    }

    /// Only after the usual comparison has failed. No omitted media, and
    /// every ordinary file belongs to the medium its own disc ID named.
    pub fn relaxed(&self) -> Result<(Fit, Candidate), Unmatched> {
        self.best(
            |edition| {
                let candidate = &edition.told;
                if self.discs.is_empty()
                    || edition.exact_ids.len() != self.discs.len()
                    || candidate.media.len() != self.discs.len()
                    || !candidate.relaxed_names(self.album, self.step.limits())
                {
                    return Err(Misfit::Discs);
                }
                Ok((
                    Fit::Near,
                    Candidate {
                        relaxed: true,
                        ..candidate.clone()
                    },
                ))
            },
            |_| true,
        )
    }

    fn best(
        &self,
        test: impl Fn(&Edition) -> Result<(Fit, Candidate), Misfit>,
        safe: impl Fn(&Candidate) -> bool,
    ) -> Result<(Fit, Candidate), Unmatched> {
        let mut nearest = Misfit::NoCandidate;
        let mut fitting: BTreeMap<Fit, BTreeMap<Option<Identifier>, Vec<Candidate>>> =
            BTreeMap::new();
        for edition in self.editions.values() {
            match test(edition) {
                Ok((fit, release)) => {
                    let albums = fitting.entry(fit).or_default();
                    let pressings = albums.entry(release.album.clone()).or_default();
                    pressings.push(release);
                }
                Err(misfit) => nearest = nearest.max(misfit),
            }
        }
        let (fit, albums) = fitting.pop_first().ok_or(nearest)?;
        let stands = self.step.representative;
        let standing = albums.values().filter_map(|of| stands.of(of, self, &safe));
        let standing: Vec<_> = standing.collect();
        match standing[..] {
            [only] => Ok((fit, only.clone())),
            _ => Err(Unmatched::tie(fit, standing)),
        }
    }

    /// How well an edition fits: all of it, or else the media alone that the
    /// discs are. It is then given with the tracks of those, by which it fits
    /// the same files again.
    fn fitting(&self, edition: &Edition) -> Result<(Fit, Candidate), Misfit> {
        let misfit = match &edition.whole {
            Ok(whole) if edition.discs.len() == self.discs.len() => {
                return Ok((whole.fit, edition.told.clone()));
            }
            Ok(_) => Misfit::Discs,
            Err(Misfit::TrackCount) if edition.told.media.len() > 1 => {
                // A disc may name several media. If any fits, another's
                // failure says nothing about why the set is incomplete.
                let failed = edition.medium_misfits.iter();
                failed
                    .filter(|(disc, _)| edition.alone_from(**disc, 0).next().is_none())
                    .fold(Misfit::TrackCount, |nearest, (_, why)| nearest.max(*why))
            }
            Err(misfit) => *misfit,
        };
        let part = self.part(edition, &[]).ok_or(misfit)?;
        Ok((Fit::Part, part))
    }

    /// The first of an edition's media, of which these are the first discs,
    /// that are the discs in order and together fit the files, each file on
    /// the medium that its disc is. All the media are no part.
    fn part(&self, edition: &Edition, media: &[usize]) -> Option<Candidate> {
        if media.len() < self.discs.len() {
            let from = media.last().map_or(0, |last| last + 1);
            let mut later = edition.alone_from(media.len(), from);
            return later.find_map(|next| self.part(edition, &[media, &[next]].concat()));
        }
        if media.len() == edition.told.media.len() {
            return None;
        }
        let part = edition.told.part(media);
        let whole = fitted(self.album, &part, self.step.limits()).ok()?;
        let mut discs = media.iter().zip(&self.discs);
        let in_place = discs.all(|(medium, files)| part.on(*medium, &whole) == *files);
        in_place.then_some(part)
    }
}

impl Representative {
    /// The one of these pressings, which fit alike, that stands for their album.
    fn of<'a>(
        self,
        pressings: &'a [Candidate],
        search: &DiscSearch<'_>,
        safe: &impl Fn(&Candidate) -> bool,
    ) -> Option<&'a Candidate> {
        let alike = Ok(Fit::Exact);
        let preference = |of: &Candidate| {
            let cd = of.formats.iter().any(|format| format.contains("CD"));
            let barcode = of.barcode.as_deref().is_some_and(|code| {
                let trimmed = code.trim_start_matches('0');
                !trimmed.is_empty()
                    && search
                        .barcodes
                        .iter()
                        .any(|other| other.trim_start_matches('0') == trimmed)
            });
            (
                of.missing_audio(),
                !safe(of),
                !search.discs.is_empty() && of.download_only(),
                search.logged && !cd,
                search.logged && !barcode,
            )
        };
        match self {
            Self::Earliest => pressings
                .iter()
                .min_by_key(|&of| (preference(of), rank(alike, of))),
        }
    }
}

impl Candidate {
    /// The places in the release of the tracks on one of its media.
    fn places(&self, medium: usize) -> Range<usize> {
        let before: usize = self.media.iter().take(medium).sum();
        before..before + self.media.get(medium).map_or(0, |tracks| *tracks)
    }

    /// The places of the files that are the numbered tracks of one of its
    /// media, when the release fits the album so.
    fn on(&self, medium: usize, whole: &Fitted) -> Vec<usize> {
        let places = self.places(medium);
        let numbered = |track: usize| self.tracks.get(track).is_some_and(|of| !of.hidden);
        let of_it = whole.pairs.iter();
        of_it
            .filter(|(_, track)| places.contains(track) && numbered(*track))
            .map(|(file, _)| *file)
            .collect()
    }

    /// The release with the tracks of these of its media alone, each still in
    /// its place among them.
    pub fn part(&self, media: &[usize]) -> Self {
        let tracks = media.iter().flat_map(|medium| self.places(*medium));
        let tracks = tracks.filter_map(|track| self.tracks.get(track));
        let kept = self.media.iter().enumerate();
        let kept = kept.map(|(medium, of)| if media.contains(&medium) { *of } else { 0 });
        Self {
            tracks: tracks.cloned().collect(),
            media: kept.collect(),
            edition_track_count: Some(self.track_count()),
            ..self.clone()
        }
    }
}

/// The media of a release that several sets of files are, one for each. Each set
/// has to fit one medium and no other, and no two the same. The names of any of
/// them count for all, as a bonus disc may have a title of its own.
pub fn joint_media(parts: &[Album], release: &Candidate, limits: Limits<'_>) -> Option<Vec<usize>> {
    let is_known = release.media.iter().sum::<usize>() == release.tracks.len();
    if parts.len() < 2 || release.media.len() < 2 || !is_known {
        return None;
    }
    let mut all = Album::default();
    for part in parts {
        for (names, of) in [
            (&mut all.names, &part.names),
            (&mut all.artists, &part.artists),
        ] {
            let new: Vec<_> = of.iter().filter(|name| !names.contains(name)).collect();
            names.extend(new.into_iter().cloned());
        }
    }
    let mut media = Vec::new();
    for part in parts {
        let alone = Album {
            files: part.files.clone(),
            ..all.clone()
        };
        let filled = (0..release.media.len()).filter(|of| !release.places(*of).is_empty());
        let mut on = filled.filter(|of| fit(&alone, &release.part(&[*of]), limits).is_ok());
        let medium = on.next().filter(|_| on.next().is_none())?;
        if media.contains(&medium) {
            return None;
        }
        media.push(medium);
    }
    Some(media)
}

/// Whether the files alone say enough for a step that needs `min_files` of them
/// to look a release up.
pub fn tells_enough(album: &Album, min_files: usize) -> Result<(), Misfit> {
    if album.files.len() < min_files {
        return Err(Misfit::TooFewFiles);
    }
    all_known(album.files.iter().map(|file| file.length_ms))
}

/// Without each of these lengths, no release fits.
fn all_known(mut lengths: impl Iterator<Item = Option<u64>>) -> Result<(), Misfit> {
    let known = lengths.all(|length| known(length).is_some());
    known.then_some(()).ok_or(Misfit::UnknownLength)
}

/// A length, unless it is none, which is not known either.
fn known(length_ms: Option<u64>) -> Option<u64> {
    length_ms.filter(|length| *length > 0)
}

/// How well a release, all of it, is the album. One that an ID names is given
/// the looser test where the strict one fails, and then once more with the
/// hidden files and tracks left out, where the album has such files.
pub fn fit(album: &Album, candidate: &Candidate, limits: Limits<'_>) -> Result<Fit, Misfit> {
    fitted(album, candidate, limits).map(|found| found.fit)
}

/// A release that fits.
#[derive(Debug)]
struct Fitted {
    fit: Fit,
    /// The places of the files that were compared, each with that of its track.
    pairs: Vec<(usize, usize)>,
}

fn fitted(album: &Album, candidate: &Candidate, limits: Limits<'_>) -> Result<Fitted, Misfit> {
    fitted_with(album, candidate, limits, &Said::new(album, limits.fit))
}

fn fitted_with(
    album: &Album,
    candidate: &Candidate,
    limits: Limits<'_>,
    said: &Said,
) -> Result<Fitted, Misfit> {
    let found = fitted_by_tracks(album, candidate, limits, said)?;
    let has_discs = !limits.by_numbers || candidate.has_discs_of(album);
    has_discs.then_some(found).ok_or(Misfit::Discs)
}

fn fitted_by_tracks(
    album: &Album,
    candidate: &Candidate,
    limits: Limits<'_>,
    said: &Said,
) -> Result<Fitted, Misfit> {
    let as_fit = |fit| move |pairs| Fitted { fit, pairs };
    let strict = Limits {
        named: false,
        ..limits
    };
    let exact = paired(album, said, candidate, strict, true).map(as_fit(Fit::Exact));
    if exact.is_ok() || !limits.named {
        return exact;
    }
    let near = paired(album, said, candidate, limits, true).map(as_fit(Fit::Near));
    let Err(misfit) = near else { return near };
    let hidden = album.files.iter().filter(|file| file.hidden).count();
    if hidden == 0 {
        return near;
    }
    let listed = candidate.tracks.iter().filter(|track| track.hidden).count();
    let fit = if hidden <= listed {
        Fit::Near
    } else {
        Fit::Part
    };
    let numbered = paired(album, said, candidate, limits, false).map(as_fit(fit));
    numbered.map_err(|other| misfit.max(other))
}

/// The files that are compared with the release, by their places, each with the
/// place of its track, if they fit.
fn paired(
    album: &Album,
    said: &Said,
    candidate: &Candidate,
    limits: Limits<'_>,
    with_hidden: bool,
) -> Result<Vec<(usize, usize)>, Misfit> {
    all_known(album.files.iter().map(|file| file.length_ms))?;
    if !limits.named {
        // Known for every track, also a hidden one that is not compared.
        all_known(candidate.tracks.iter().map(|track| track.length_ms))?;
    }
    let files = album.files.iter().enumerate();
    let files: Vec<_> = files.filter(|(_, of)| with_hidden || !of.hidden).collect();
    // Files hold the hidden tracks or not, and their number tells which.
    let with_hidden = with_hidden && candidate.tracks.len() == files.len();
    let tracks = candidate.tracks.iter().enumerate();
    let tracks: Vec<_> = tracks.filter(|(_, of)| with_hidden || !of.hidden).collect();
    // Without a track there is nothing to compare, and nothing fits.
    if tracks.is_empty() || tracks.len() != files.len() {
        return Err(Misfit::TrackCount);
    }
    let (places, compared): (Vec<_>, Vec<_>) = files
        .into_iter()
        .zip(tracks)
        .map(|((file, ours), (track, theirs))| ((file, track), (ours, theirs)))
        .unzip();
    said.test(candidate, &compared, limits)?;
    Ok(places)
}

/// What an album's files say, as it is compared.
struct Said {
    /// The album's names, by [`tidy`].
    names: Vec<String>,
    /// The kinds of version that any name the files give the album says, as
    /// it is written: what is tidied away may say one, as `(Live 2021)` does.
    versions: BTreeSet<&'static str>,
    /// The album's artists and the tracks', by [`plain`].
    artists: Vec<String>,
    /// The artist to search for.
    artist: search::Artist,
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
        let many =
            people > limits.various_over && people > album.files.len() / limits.various_files;
        let artist = search::Artist::of(album, many);

        let mut artists: Vec<String> = album_artists.take(limits.names).map(plain).collect();
        if let search::Artist::Shared(name) = &artist {
            artists.push(plain(name));
        }
        artists.extend(track_artists.iter().take(limits.names).cloned());
        Self {
            names: names.take(limits.names).map(tidy).collect(),
            versions: album.names.iter().flat_map(|name| versions(name)).collect(),
            artists,
            artist,
        }
    }

    /// How alike the artists of the files and those of a release are, by the
    /// names that these go under.
    fn artist_likeness(&self, artists: &[String]) -> f64 {
        let artists: Vec<String> = artists.iter().map(|name| plain(name)).collect();
        if matches!(self.artist, search::Artist::Various)
            && artists.iter().any(|name| is_various(name))
        {
            return 1.0;
        }
        alike(&self.artists, &artists)
    }

    /// How alike the names of the files' album and these titles of a release
    /// are.
    fn name_likeness(&self, titles: &[&str], limits: &Thresholds) -> f64 {
        let keys = |names: &[&str]| -> Vec<String> { names.iter().map(|of| key(of)).collect() };
        let bare = |names: &[&str]| -> Vec<String> {
            names.iter().map(|of| key(without_note(of))).collect()
        };
        let names: Vec<&str> = self.names.iter().map(String::as_str).collect();
        let theirs = keys(titles);
        let without_notes = alike(&bare(&names), &theirs).max(alike(&bare(&names), &bare(titles)));
        alike(&keys(&names), &theirs).max(limits.without_note * without_notes)
    }

    /// Whether a release is the album, these being its files with their tracks.
    fn test(
        &self,
        candidate: &Candidate,
        compared: &[(&File, &CandidateTrack)],
        limits: Limits<'_>,
    ) -> Result<(), Misfit> {
        let fit = limits.fit;
        let last = compared.len().checked_sub(1);
        let free = last.filter(|_| limits.frees_last_of(compared.len()));
        // Whether a file is about as long as its track, where that is known.
        let is_close = |(file, track): &(&File, &CandidateTrack)| {
            let (ours, theirs) = file.length_ms.zip(known(track.length_ms))?;
            Some(ours.abs_diff(theirs) <= limits.length_tolerance_ms())
        };
        let mut placed = compared.iter().enumerate();
        if !placed.all(|(place, of)| free == Some(place) || is_close(of).unwrap_or(limits.named)) {
            return Err(Misfit::Lengths);
        }

        let titles = Titles::new(self, candidate, limits);
        let matching = titles.matching(compared);
        if (matching as f64) / (compared.len() as f64) < fit.titles {
            return Err(Misfit::Titles);
        }

        if self.artist_likeness(&candidate.artists) < fit.artist {
            return Err(Misfit::Artist);
        }
        if self.name_likeness(&candidate.titles(), fit) < fit.album {
            return Err(Misfit::Album);
        }

        // What only the album is said to be need not be so of this release, and
        // the files then need not say it. The lengths have to tell, so each must
        // be close, that of the last track too.
        let Titles { own, said, .. } = titles;
        let unsaid = own.is_subset(&self.versions) && self.versions.is_subset(&said);
        let tells = || compared.iter().all(|of| is_close(of) == Some(true));
        if self.versions != said && !(limits.named && unsaid && tells()) {
            return Err(Misfit::Version);
        }
        Ok(())
    }
}

/// What tells whether the titles of files and of a release's tracks are the
/// same.
struct Titles<'a> {
    limits: Limits<'a>,
    /// The kinds of version that the files' names for the album say.
    ours: &'a BTreeSet<&'static str>,
    /// Those that the release says itself.
    own: BTreeSet<&'static str>,
    /// Those, and what its album is said to be as well.
    said: BTreeSet<&'static str>,
}

impl<'a> Titles<'a> {
    fn new(files: &'a Said, candidate: &Candidate, limits: Limits<'a>) -> Self {
        let own = candidate.titles().into_iter();
        let own = own.chain(candidate.disambiguation.as_deref());
        let own: BTreeSet<_> = own.flat_map(versions).collect();
        let notes = candidate.version_notes.iter();
        let notes = notes.flat_map(|note| versions(note));
        Self {
            limits,
            ours: &files.versions,
            said: notes.chain(own.iter().copied()).collect(),
            own,
        }
    }

    fn matching(&self, compared: &[(&File, &CandidateTrack)]) -> usize {
        let ours = compared
            .iter()
            .map(|(of, _)| (of.title.as_str(), of.length_ms));
        let ours: Vec<Title> = ours.enumerate().map(Title::new).collect();
        let theirs = compared
            .iter()
            .map(|(_, of)| (of.title.as_str(), known(of.length_ms)));
        let theirs: Vec<Title> = theirs.enumerate().map(Title::new).collect();
        in_order(&ours, &theirs, |a, b| {
            self.are_same(a, b) || self.limits.named && a.is_same_placeholder(b)
        })
    }

    /// Whether the title of a file and that of a track are the same.
    fn are_same(&self, file: &Title, track: &Title) -> bool {
        same_title(&file.key, &track.key, self.limits.fit) && !self.are_versions(file, track)
    }

    /// Whether they are two versions of one song. A live take has the title of
    /// the song, more or less. Where only one side says which it is, the
    /// track's own length has to tell, as it does in the strict test. Where each
    /// says another, no length makes them one: an instrumental is as long as its
    /// song.
    fn are_versions(&self, file: &Title, track: &Title) -> bool {
        let unsaid = |of: &Title, other: &Title, album: &BTreeSet<_>| {
            let mut kinds = of.versions.iter();
            kinds.any(|kind| !other.versions.contains(kind) && !album.contains(kind))
        };
        let ours = unsaid(file, track, &self.said);
        let theirs = unsaid(track, file, self.ours);
        let apart = file.length_ms.zip(track.length_ms);
        let apart = apart.map(|(a, b)| a.abs_diff(b));
        let is_far = apart.is_none_or(|apart| apart > self.limits.fit.length_tolerance_ms);
        ours && theirs || (self.limits.named || self.limits.linked) && is_far && (ours || theirs)
    }
}

/// A track's title, as it is compared.
struct Title {
    /// The place of its track among those compared.
    place: usize,
    /// It by [`title_key`].
    key: String,
    /// It by [`placeholder`].
    placeholder: Option<String>,
    /// The kinds of version it says.
    versions: BTreeSet<&'static str>,
    /// How long its file or its track is, where that is known.
    length_ms: Option<u64>,
}

impl Title {
    fn new((place, (title, length_ms)): (usize, (&str, Option<u64>))) -> Self {
        let (key, placeholder) = title_key(title);
        Self {
            place,
            key,
            placeholder,
            versions: versions(title),
            length_ms,
        }
    }

    /// Whether both say as little, in the same place.
    fn is_same_placeholder(&self, other: &Self) -> bool {
        self.placeholder.is_some()
            && (self.place, &self.placeholder) == (other.place, &other.placeholder)
    }
}

/// A title by [`key`], or nothing for a [`placeholder`], which says nothing
/// about the track and comes beside.
fn title_key(title: &str) -> (String, Option<String>) {
    let key = key(title);
    match placeholder(&key) {
        None => (key, None),
        placeholder => (String::new(), placeholder),
    }
}

/// A title, by [`key`], that is a placeholder, numbered or not, without the
/// zeros before its number. An empty one is none.
fn placeholder(title: &str) -> Option<String> {
    let word = title.trim_matches(|c: char| c.is_ascii_digit());
    if word.is_empty() || !is_placeholder(word) {
        return None;
    }
    let (before, after) = title.split_once(word)?;
    let [before, after] = [before, after].map(|number| match number.trim_start_matches('0') {
        "" if !number.is_empty() => "0",
        number => number,
    });
    Some(format!("{before}{word}{after}"))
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
