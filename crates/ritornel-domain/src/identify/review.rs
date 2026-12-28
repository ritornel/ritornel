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
                .uneven(album, tracks.len(), performers, composers, limits, &said)
                .map(|why| (Difference::Uneven, why));
        }
        if !self.has_discs_of(album) {
            return None;
        }
        let guard = |of: &Candidate| of.conflict(album, performers, composers, &said);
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
        m: usize,
        performers: &[String],
        composers: &[String],
        limits: Limits<'_>,
        said: &Said,
    ) -> Option<&'static str> {
        let n = album.files.len();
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
                            if fitted_with(album, &part, limits, said).is_ok()
                                && part.conflict(album, performers, composers, said).is_none()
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
        let mut tracks = self
            .tracks
            .iter()
            .zip(self.track_places())
            .filter(|(track, _)| !track.hidden)
            .peekable();
        // Compare disc boundaries after removing the unmatched tracks.
        remote.media.fill(0);
        local.files.clear();
        remote.tracks.clear();
        while let (Some(file), Some((track, _))) = (files.peek(), tracks.peek()) {
            let close = known(file.length_ms)?.abs_diff(known(track.length_ms)?)
                <= limits.fit.length_tolerance_ms;
            if close
                && same_title(
                    &title_key(&file.title).0,
                    &title_key(&track.title).0,
                    limits.fit,
                )
            {
                local.files.push(files.next()?.clone());
                let (track, place) = tracks.next()?;
                if !remote.media.is_empty() {
                    *remote.media.get_mut(place.disc as usize - 1)? += 1;
                }
                remote.tracks.push(track.clone());
            } else if m > n {
                if !guards::kinds(&tracks.next()?.0.title).is_empty() {
                    return None;
                }
            } else if !guards::kinds(&files.next()?.title).is_empty() {
                return None;
            }
        }
        let rest = files.map(|f| &f.title).chain(tracks.map(|(t, _)| &t.title));
        (local.files.len() == n.min(m)
            && rest
                .into_iter()
                .all(|title| guards::kinds(title).is_empty())
            && remote.has_discs_of(&local)
            && remote
                .text_conflict(&local, performers, composers, limits)
                .is_none())
        .then_some("track_count")
    }

    /// Rank actual discrepancies, independently of the order in which
    /// strict fit checks fail. Use the same pairing and sign as the picker.
    /// `disc_hold` carries conflicts that only the lookup can establish.
    pub fn distance(
        &self,
        album: &Album,
        performers: &[String],
        composers: &[String],
        limits: Limits<'_>,
        disc_hold: Option<Misfit>,
    ) -> Distance {
        let fit = limits.fit;
        let said = Said::new(album, fit);
        let compared = compare::with_said(album, self, limits, &said);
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
            .filter_map(|r| Some((r.length_delta_ms?, r.track?.1)))
            .max_by_key(|(delta, _)| delta.unsigned_abs());
        // A disc ID can reject an otherwise fitting program. Short releases
        // can also fail a text guard that the track comparison doesn't apply.
        let misfit = compared
            .misfit
            .or_else(|| self.conflict(album, performers, composers, &said))
            .or(disc_hold)
            .unwrap_or(Misfit::Discs);
        let track = |at: Place| {
            if self.media.len() > 1 {
                format!("Disc {} · Track {}", at.disc, at.number)
            } else {
                format!("Track {}", at.number)
            }
        };
        let delta = match misfit {
            Misfit::Lengths => worst
                .map(|(ms, at)| format!("{} · {:+.0} s", track(at), ms as f64 / 1000.))
                .unwrap_or_else(|| "Track lengths differ".into()),
            Misfit::UnknownLength => pairs
                .find(|r| r.length_delta_ms.is_none())
                .and_then(|r| r.track)
                .map_or_else(
                    || "Track length unknown".into(),
                    |(_, at)| format!("{} · Length unknown", track(at)),
                ),
            Misfit::TrackCount => format!(
                "{} files · {} tracks",
                album.files.len(),
                self.track_count()
            ),
            Misfit::Titles => format!("{titles} of {} titles differ", rows.len()),
            Misfit::Artist => format!("Artist · {}", shortened(self.artist.clone())),
            Misfit::Album => format!("Album · {}", shortened(self.title.clone())),
            Misfit::Version => "Version differs".into(),
            Misfit::TrackArtists => "Track artists differ".into(),
            Misfit::Performer => "Performer differs".into(),
            Misfit::Discs => "Disc layout differs".into(),
            _ => ritornel_contract::identification_reason(misfit.name())
                .unwrap_or("No matching release")
                .into(),
        };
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
