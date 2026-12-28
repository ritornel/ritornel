//! A second pass after the ordinary steps found no match. A difference
//! can only suggest a release. Rejection distance never breaks a tie.

use super::*;

/// An equal-length program outranks one with extra or missing tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Difference {
    /// The track counts agree.
    Whole,
    /// A set or a small track count difference.
    Uneven,
}

impl Candidate {
    /// The one check the listener would have to waive. File lengths are
    /// evidence in every case, including a release with unknown lengths.
    pub fn difference(
        &self,
        album: &Album,
        performers: &[String],
        composers: &[String],
        limits: Limits<'_>,
    ) -> Option<(Difference, &'static str)> {
        let limits = limits.strict();
        let fit = limits.fit;
        tells_enough(album, 1).ok()?;
        let n = album.files.len();
        let tracks: Vec<_> = self
            .tracks
            .iter()
            .filter(|t| self.tracks.len() == n || !t.hidden)
            .collect();
        let said = Said::new(album, fit);
        let artist = said.artist_likeness(&self.artists) >= fit.artist;
        let name = said.name_likeness(&self.titles(), fit) >= fit.album;
        if n != tracks.len() {
            if !artist || !name || n < 3 || album.files.iter().any(|f| f.hidden) {
                return None;
            }
            return self
                .uneven(album, &tracks, limits)
                .map(|why| (Difference::Uneven, why));
        }
        if !self.has_discs_of(album) {
            return None;
        }
        let guard = |of: &Candidate| of.text_conflict(album, performers, composers, limits);
        let paired: Vec<_> = album.files.iter().zip(tracks).collect();
        let titles = Titles::new(&said, self, limits);
        let matching = titles.matching(&paired);
        let named = matching as f64 >= fit.titles * n as f64;
        let deltas = paired
            .iter()
            .filter_map(|(f, t)| Some(f.length_ms?.abs_diff(known(t.length_ms)?)));
        let max = deltas.clone().max().unwrap_or_default();
        let missing = self.tracks.iter().any(|t| known(t.length_ms).is_none());
        let close = max <= fit.length_tolerance_ms;
        let whole = |reason| Some((Difference::Whole, reason));
        if n <= 2 {
            if self.track_count() == n
                && !missing
                && close
                && artist
                && name
                && matching == n
                && guard(self).is_none()
            {
                return whole("short_release");
            }
            return None;
        }
        if guard(self).is_some() {
            // A classification on the group alone can account for a
            // one-sided version marker. Never erase a release's own note.
            if !self.version_notes.is_empty()
                && titles.own == said.versions
                && titles.said != said.versions
                && !missing
                && close
                && artist
                && name
                && named
            {
                let mut bare = self.clone();
                bare.version_notes.clear();
                if guard(&bare).is_none() {
                    return whole("album_type");
                }
            }
            return None;
        }
        if missing {
            return (close && artist && name && named)
                .then_some((Difference::Whole, "unknown_length"));
        }
        if !close {
            let within = deltas.filter(|d| *d <= 3_000).count();
            if artist
                && name
                && named
                && within * 4 >= n * 3
                && max <= 30_000
                && matching * 100 >= n * 95
            {
                return whole("lengths");
            }
            return None;
        }
        match (artist, name, named) {
            (false, true, true) => whole("artist"),
            (true, false, true) => whole("album"),
            (true, true, false) => whole("titles"),
            _ => None,
        }
    }

    fn uneven(
        &self,
        album: &Album,
        tracks: &[&CandidateTrack],
        limits: Limits<'_>,
    ) -> Option<&'static str> {
        let n = album.files.len();
        let m = tracks.len();
        // Keep entire media, including a run of discs in a larger set.
        if n < m && self.media.len() > 1 {
            for first in 0..self.media.len() {
                let mut count = 0;
                for last in first..self.media.len() {
                    count += self
                        .places(last)
                        .filter_map(|i| self.tracks.get(i))
                        .filter(|t| !t.hidden)
                        .count();
                    if count >= n {
                        if count == n {
                            let part = self.part(&(first..=last).collect::<Vec<_>>());
                            if super::fit(album, &part, limits).is_ok()
                                && part.versions_agree(album, true)
                            {
                                return Some("part_of_set");
                            }
                        }
                        break;
                    }
                }
            }
        }
        if n.abs_diff(m) > 3 || n.min(m) < 4 {
            return None;
        }
        // Align insertions in order. The extra tracks cannot hide a
        // version marker, even when they occur in the middle of a disc.
        let mut local = album.clone();
        let mut remote = self.clone();
        let mut files = album.files.iter().peekable();
        let mut tracks = tracks.iter().copied().peekable();
        local.files.clear();
        remote.tracks.clear();
        while let (Some(file), Some(track)) = (files.peek(), tracks.peek()) {
            let close = known(file.length_ms)?.abs_diff(known(track.length_ms)?) <= 3_000;
            if close
                && same_title(
                    &title_key(&file.title).0,
                    &title_key(&track.title).0,
                    limits.fit,
                )
            {
                local.files.push(files.next()?.clone());
                remote.tracks.push(tracks.next()?.clone());
            } else if m > n {
                if !guards::kinds(&tracks.next()?.title).is_empty() {
                    return None;
                }
            } else if !guards::kinds(&files.next()?.title).is_empty() {
                return None;
            }
        }
        let rest = files.map(|f| &f.title).chain(tracks.map(|t| &t.title));
        (local.files.len() == n.min(m)
            && rest
                .into_iter()
                .all(|title| guards::kinds(title).is_empty())
            && remote.versions_agree(&local, true))
        .then_some("track_count")
    }

    /// Rank actual discrepancies, independently of the order in which
    /// strict fit checks fail. Use the same pairing and sign as the picker.
    pub fn distance(&self, album: &Album, limits: Limits<'_>) -> Distance {
        let compared = compare(album, self, limits);
        let fit = limits.fit;
        let said = Said::new(album, fit);
        let names = usize::from(said.name_likeness(&self.titles(), fit) < fit.album)
            + usize::from(said.artist_likeness(&self.artists) < fit.artist);
        let rows = &compared.rows;
        let unpaired = rows
            .iter()
            .filter(|r| r.file.is_none() || r.track.is_none())
            .count();
        let titles = rows.iter().filter(|r| r.title_differs).count();
        let mut pairs = rows
            .iter()
            .filter(|r| r.file.is_some() && r.track.is_some());
        let far = pairs
            .clone()
            .filter(|r| r.length_differs || r.length_delta_ms.is_none())
            .count();
        let worst = pairs
            .clone()
            .filter_map(|r| Some((r.length_delta_ms?, r.file?.1)))
            .max_by_key(|(delta, _)| delta.unsigned_abs());
        let misfit = compared.misfit.unwrap_or(Misfit::Discs);
        let delta = match misfit {
            Misfit::Lengths => worst.map(|(ms, at)| {
                let disc = if self.media.len() > 1 {
                    format!("Disc {} · ", at.disc)
                } else {
                    String::new()
                };
                format!("{disc}Track {} · {:+.0} s", at.number, ms as f64 / 1000.)
            }),
            Misfit::UnknownLength => pairs
                .find(|r| r.length_delta_ms.is_none())
                .and_then(|r| Some(format!("Track {} · Length unknown", r.file?.1.number))),
            Misfit::TrackCount => Some(format!(
                "{} files · {} tracks",
                album.files.len(),
                self.track_count()
            )),
            Misfit::Titles => Some(format!("{titles} of {} titles differ", rows.len())),
            Misfit::Artist => Some(format!("Artist · {}", shortened(self.artist.clone()))),
            Misfit::Album => Some(format!("Album · {}", shortened(self.title.clone()))),
            Misfit::Version => Some("Version differs".into()),
            _ => None,
        }
        .unwrap_or_else(|| "Disc layout differs".into());
        Distance {
            rank: (
                names + unpaired + titles + far,
                unpaired,
                worst.map_or(0, |(d, _)| d.unsigned_abs()),
            ),
            misfit,
            delta,
        }
    }
}

/// A miss, with a stable ranking across all lookups.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distance {
    /// Fewest discrepancies, then unmatched tracks, then largest time difference.
    pub rank: (usize, usize, u64),
    /// The failed check.
    pub misfit: Misfit,
    /// A compact description of the difference.
    pub delta: String,
}
