//! The files of an album beside the tracks of a release, for a person to see
//! what fits and what does not. See "The comparison" in
//! docs/internals/identification.md.

use std::collections::BTreeMap;

use super::names::key;
use super::policy::Limits;
use super::{Album, Candidate, Misfit, Said, Title, Titles, fitted_with, known};

/// Where a file or a track is on its album.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Place {
    /// Its disc, from 1. It is 1 where nothing says which.
    pub disc: u32,
    /// Its number there, or 0 before the first.
    pub number: u32,
}

/// A file beside its track, or either alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    /// Which of the album's files it is, from 0, and where that is.
    pub file: Option<(usize, Place)>,
    /// Which of the release's tracks, in the same way.
    pub track: Option<(usize, Place)>,
    /// Whether their titles are not taken for the same.
    pub title_differs: bool,
    /// How much longer the file is than the track, where both lengths are known.
    pub length_delta_ms: Option<i64>,
    /// Whether that is more than the fit test allows.
    pub length_differs: bool,
}

/// How an album's files compare with a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compared {
    /// Why the release does not fit, if it does not.
    pub misfit: Option<Misfit>,
    /// Each file and each track once, in playing order.
    pub rows: Vec<Row>,
}

/// Files and tracks that go together, by their places among all.
type Pairs = Vec<(usize, usize)>;

/// Compares an album with a release by these limits. Files and tracks are paired
/// as the fit test pairs them. Where it does not, the hidden ones go beside each
/// other, and the numbered by their order or by their numbers, by whichever more
/// of them agree.
pub fn compare(album: &Album, release: &Candidate, limits: Limits<'_>) -> Compared {
    with_said(album, release, limits, &Said::new(album, limits.fit))
}

pub(super) fn with_said(
    album: &Album,
    release: &Candidate,
    limits: Limits<'_>,
    said: &Said,
) -> Compared {
    let found = fitted_with(album, release, limits, said);
    let sides = Sides {
        album,
        release,
        limits,
        files: album.places(),
        tracks: release.track_places(),
        titles: Titles::new(said, release, limits),
    };
    let misfit = found.as_ref().err().copied();
    let mut pairs = found.map_or_else(|_| sides.nearest(), |found| found.pairs);
    // What the test leaves out may still have its counterpart.
    let left = |hidden: Vec<usize>, taken: Vec<usize>| {
        let left = hidden.into_iter().filter(move |of| !taken.contains(of));
        left.collect::<Vec<_>>()
    };
    let (files, tracks): (Vec<_>, Vec<_>) = pairs.iter().copied().unzip();
    let files = left(sides.files_where(true), files);
    let tracks = left(sides.tracks_where(true), tracks);
    pairs.extend(sides.by_order(&files, &tracks));
    Compared {
        misfit,
        rows: sides.rows(&pairs),
    }
}

/// Both sides of a comparison, each with where its parts are.
struct Sides<'a> {
    album: &'a Album,
    release: &'a Candidate,
    limits: Limits<'a>,
    files: Vec<Place>,
    tracks: Vec<Place>,
    titles: Titles<'a>,
}

impl Sides<'_> {
    /// The files that are hidden, or those that are not.
    fn files_where(&self, hidden: bool) -> Vec<usize> {
        let files = self.album.files.iter().enumerate();
        let files = files.filter(|(_, of)| of.hidden == hidden);
        files.map(|(file, _)| file).collect()
    }

    /// The tracks that are hidden, or those that are not.
    fn tracks_where(&self, hidden: bool) -> Vec<usize> {
        let tracks = self.release.tracks.iter().enumerate();
        let tracks = tracks.filter(|(_, of)| of.hidden == hidden);
        tracks.map(|(track, _)| track).collect()
    }

    /// The pairs of a release that does not fit, without the hidden files and
    /// tracks: one that only one side has would move all the others. As many files
    /// as tracks go by their order alike, whatever discs they are on. The order also
    /// counts where neither way has more that agree, so that a file whose number
    /// another has is then beside a track and not alone.
    fn nearest(&self) -> Pairs {
        let (files, tracks) = (self.files_where(false), self.tracks_where(false));
        let by_number = self.by_number(&files, &tracks);
        let by_order = if files.len() == tracks.len() {
            files.into_iter().zip(tracks).collect()
        } else {
            self.by_order(&files, &tracks)
        };
        if self.agreeing(&by_number) > self.agreeing(&by_order) {
            by_number
        } else {
            by_order
        }
    }

    /// Whether both sides say which disc is which.
    fn has_discs(&self) -> bool {
        let several = |of: &[Place]| of.iter().any(|place| place.disc > 1);
        several(&self.files) && several(&self.tracks)
    }

    /// Pairs the files and the tracks of each disc in order, or all of them where
    /// a side has no discs.
    fn by_order(&self, files: &[usize], tracks: &[usize]) -> Pairs {
        let by_disc = |of: &[usize], places: &[Place]| {
            let mut discs: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
            for one in of {
                let disc = places.get(*one).filter(|_| self.has_discs());
                discs
                    .entry(disc.map_or(1, |of| of.disc))
                    .or_default()
                    .push(*one);
            }
            discs
        };
        let mut tracks = by_disc(tracks, &self.tracks);
        let discs = by_disc(files, &self.files).into_iter();
        let pairs = discs.flat_map(|(disc, files)| {
            let tracks = tracks.remove(&disc).unwrap_or_default();
            files.into_iter().zip(tracks)
        });
        pairs.collect()
    }

    /// Pairs each file with the track of its number, so that one that is missing
    /// moves no other. Of the files that have one number, the most like its track
    /// is paired, or the first of those alike, and the others are left alone.
    fn by_number(&self, files: &[usize], tracks: &[usize]) -> Pairs {
        let has_discs = self.has_discs();
        let place = |of: &Place| (if has_discs { of.disc } else { 1 }, of.number);
        let mut numbered: BTreeMap<_, Vec<usize>> = BTreeMap::new();
        for file in files {
            let at = self.files.get(*file).map(place);
            numbered.entry(at).or_default().push(*file);
        }
        let pairs = (1..).zip(tracks).filter_map(|(nth, track)| {
            let at = self.tracks.get(*track).filter(|_| has_discs);
            let of_number = numbered.remove(&Some(at.map_or((1, nth), place)))?;
            let unlike = |file: &usize| {
                let row = self.row(Some(*file), Some(*track));
                let far = row.length_delta_ms.map_or(u64::MAX, i64::unsigned_abs);
                (row.title_differs, far)
            };
            Some((of_number.into_iter().min_by_key(unlike)?, *track))
        });
        pairs.collect()
    }

    /// How many of these pairs have one title, and how many one length.
    fn agreeing(&self, pairs: &Pairs) -> (usize, usize) {
        let rows: Vec<Row> = pairs
            .iter()
            .map(|(file, track)| self.row(Some(*file), Some(*track)))
            .collect();
        let count = |agrees: fn(&Row) -> bool| rows.iter().filter(|row| agrees(row)).count();
        (
            count(|row| !row.title_differs),
            count(|row| row.length_delta_ms.is_some() && !row.length_differs),
        )
    }

    fn row(&self, file: Option<usize>, track: Option<usize>) -> Row {
        let ours = file.and_then(|file| self.album.files.get(file));
        let theirs = track.and_then(|track| self.release.tracks.get(track));
        let both = ours.zip(theirs);
        let title_differs = both.is_some_and(|(file, track)| {
            // As if both were first, so that a placeholder is like its own.
            let ours = Title::new((0, (&file.title, known(file.length_ms))));
            let theirs = Title::new((0, (&track.title, known(track.length_ms))));
            let is_same = file.title == track.title || ours.is_same_placeholder(&theirs);
            !is_same && !self.titles.are_same(&ours, &theirs)
        });
        let lengths =
            both.and_then(|(file, track)| known(file.length_ms).zip(known(track.length_ms)));
        let far = lengths.map(|(ours, theirs)| ours.abs_diff(theirs));
        let place =
            |of: Option<usize>, places: &[Place]| of.and_then(|one| Some((one, *places.get(one)?)));
        Row {
            file: place(file, &self.files),
            track: place(track, &self.tracks),
            title_differs,
            length_delta_ms: lengths.map(|(ours, theirs)| {
                let far = i64::try_from(ours.abs_diff(theirs)).unwrap_or(i64::MAX);
                if ours < theirs { -far } else { far }
            }),
            length_differs: far.is_some_and(|far| far > self.limits.length_tolerance_ms()),
        }
    }

    /// Every file and every track, those paired side by side. The order is that
    /// of the files, and a track alone comes before the next that is paired.
    fn rows(&self, pairs: &Pairs) -> Vec<Row> {
        let of_file: BTreeMap<usize, usize> = pairs.iter().copied().collect();
        let paired: Vec<usize> = of_file.values().copied().collect();
        let alone = (0..self.tracks.len()).filter(|track| !paired.contains(track));
        let mut alone = alone.peekable();
        let mut rows = Vec::new();
        for file in 0..self.files.len() {
            let track = of_file.get(&file).copied();
            while let Some(before) = alone.next_if(|one| track.is_some_and(|of| *one < of)) {
                rows.push(self.row(None, Some(before)));
            }
            rows.push(self.row(Some(file), track));
        }
        rows.extend(alone.map(|track| self.row(None, Some(track))));
        rows
    }
}

impl Album {
    /// Where each file is, by its own numbers. One without a number comes after
    /// those before it on its disc.
    fn places(&self) -> Vec<Place> {
        let mut last: BTreeMap<u32, u32> = BTreeMap::new();
        let places = self.files.iter().map(|file| {
            let disc = file.disc.unwrap_or(1);
            let last = last.entry(disc).or_default();
            let next = || last.saturating_add(1);
            let number = if file.hidden {
                0
            } else {
                file.number.unwrap_or_else(next)
            };
            *last = number.max(*last);
            Place { disc, number }
        });
        places.collect()
    }
}

/// The track list of a release, by which pressings that have the same are told:
/// for each track its medium, whether it is hidden, its title as names are
/// compared, and its length in whole seconds.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct TrackList(Vec<(u32, bool, String, Option<u64>)>);

impl Candidate {
    /// Where each track is. They are all on one disc where the media are not
    /// known.
    pub(super) fn track_places(&self) -> Vec<Place> {
        let is_known = self.media.iter().sum::<usize>() == self.tracks.len();
        let all = [self.tracks.len()];
        let media: &[usize] = if is_known && !self.media.is_empty() {
            &self.media
        } else {
            &all
        };
        let mut tracks = self.tracks.iter();
        let mut places = Vec::new();
        for (disc, count) in (1..).zip(media) {
            let mut last = 0;
            for track in tracks.by_ref().take(*count) {
                last += u32::from(!track.hidden);
                let number = if track.hidden { 0 } else { last };
                places.push(Place { disc, number });
            }
        }
        places
    }

    /// Its track list, to tell which releases have the same.
    pub fn track_list(&self) -> TrackList {
        let tracks = self.track_places().into_iter().zip(&self.tracks);
        let tracks = tracks.map(|(place, track)| {
            let seconds = known(track.length_ms).map(|length| (length + 500) / 1_000);
            (place.disc, track.hidden, key(&track.title), seconds)
        });
        TrackList(tracks.collect())
    }

    /// Whether files that say which disc each is on have them divided as the
    /// media of this release are. Nothing is said against it where either does
    /// not tell. The hidden ones count only where both sides have as many in all,
    /// as either may leave them out.
    pub(super) fn has_discs_of(&self, album: &Album) -> bool {
        let with_hidden = album.files.len() == self.tracks.len();
        let files = album.files.iter().filter(|of| with_hidden || !of.hidden);
        let told: Option<Vec<u32>> = files.map(|file| file.disc).collect();
        let Some(told) = told.filter(|_| !self.media.is_empty()) else {
            return true;
        };
        let ours = told.chunk_by(|a, b| a == b).map(<[u32]>::len);
        let theirs = (0..self.media.len()).map(|medium| {
            let tracks = self.places(medium).filter_map(|of| self.tracks.get(of));
            tracks.filter(|of| with_hidden || !of.hidden).count()
        });
        ours.eq(theirs.filter(|tracks| *tracks > 0))
    }
}
