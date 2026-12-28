//! What a listener picks the album of a release from: what was found for it
//! beside its files, the albums that a search finds, and the editions of one. The
//! last two ask a service, and nothing here writes. See "The candidate picker" in
//! docs/internals/identification.md.

use std::cmp::Ordering;
use std::collections::BTreeMap;

use ritornel_catalog::identification::Evidence;
use ritornel_catalog::identification_store::matched;
pub use ritornel_catalog::match_comparison::About;
use ritornel_catalog::match_comparison::{Held, HeldRelease};
use ritornel_contract::{
    AlbumCandidate, AlbumCandidates, ComparedRow, ComparedTrack, Comparison, ExternalId,
    MatchComparisons,
};
use ritornel_domain::identify::{
    Album, Candidate, Compared, Fit, Identifier, Misfit, Place, Policy, Row, SearchTerms, Step,
    Summary, TrackList, albums_found, compare, fit, rank, shortened,
};
use ritornel_source::{AlbumSource, Error, Priority};
use serde::Serialize;

use crate::album_credits::identifier;
use crate::credit_sources::{credits_in, external};
use crate::identification::{Refusals, candidate, disc_candidate, search_hit};

/// How many bytes an answer has at most, so that it stays well within
/// [`MAX_MESSAGE_BYTES`](ritornel_contract::MAX_MESSAGE_BYTES).
const MOST_BYTES: usize = 512 * 1024;

/// A candidate, beside the files where its tracks are known.
struct Beside {
    shown: Summary,
    /// How many editions have this track list.
    pressings: usize,
    /// With the release that was compared.
    compared: Option<(Candidate, Compared)>,
}

impl Beside {
    fn one(shown: Summary, compared: Option<(Candidate, Compared)>) -> Self {
        Self {
            shown,
            pressings: 1,
            compared,
        }
    }

    /// It, as a client is given it, but for its rows.
    fn listed(&self) -> Comparison {
        let misfit = self.compared.as_ref().and_then(|(_, of)| of.misfit);
        Comparison {
            candidate: matched(self.shown.clone()),
            pressings: count(self.pressings),
            misfit: misfit.map(|misfit| misfit.name().to_owned()),
            rows: Vec::new(),
        }
    }

    fn rows(&self, album: &Album) -> Vec<ComparedRow> {
        let rows = self.compared.iter().flat_map(|(release, compared)| {
            let rows = compared.rows.iter();
            rows.map(|row| listed_row(row, album, release))
        });
        rows.collect()
    }
}

fn listed_row(row: &Row, album: &Album, release: &Candidate) -> ComparedRow {
    let track = |(_, at): (usize, Place), title: &str, length_ms: Option<u64>| ComparedTrack {
        disc: at.disc,
        number: at.number,
        title: shortened(title.to_owned()),
        length_ms: length_ms.filter(|length| *length > 0),
    };
    ComparedRow {
        local: row.file.and_then(|of| {
            let file = album.files.get(of.0)?;
            Some(track(of, &file.title, file.length_ms))
        }),
        candidate: row.track.and_then(|of| {
            let theirs = release.tracks.get(of.0)?;
            Some(track(of, &theirs.title, theirs.length_ms))
        }),
        title_differs: row.title_differs,
        length_delta_ms: row.length_delta_ms,
        length_differs: row.length_differs,
    }
}

fn count(many: usize) -> u32 {
    u32::try_from(many).unwrap_or(u32::MAX)
}

fn size(of: &impl Serialize) -> usize {
    serde_json::to_vec(of).map_or(0, |json| json.len())
}

/// This answer with these, and how many more there are with the `unlisted` ones.
/// Each has its place before any has its rows, so that a page of editions has them
/// all. The rows then go to the first that there is room for. The others have none,
/// as a part of them would look like the whole.
fn answer(
    mut answer: MatchComparisons,
    album: &Album,
    all: &[Beside],
    unlisted: u32,
) -> MatchComparisons {
    answer.more = u32::MAX;
    let mut room = MOST_BYTES.saturating_sub(size(&answer));
    for beside in all {
        let mut listed = beside.listed();
        // A saved rejection may come from a guard outside the track fit.
        if answer.near_delta.is_some() {
            listed.misfit.clone_from(&answer.reason);
        }
        // With the comma after it.
        let Some(left) = room.checked_sub(size(&listed) + 1) else {
            break;
        };
        room = left;
        answer.comparisons.push(listed);
    }
    for (listed, beside) in answer.comparisons.iter_mut().zip(all) {
        let rows = beside.rows(album);
        if let Some(left) = room.checked_sub(size(&rows)) {
            room = left;
            listed.rows = rows;
        }
    }
    let left_out = count(all.len() - answer.comparisons.len());
    answer.more = left_out.saturating_add(unlisted);
    answer
}

/// The files of a release beside what the library holds of its match, or of what
/// its files name. It asks nobody. `page` gives the address of a release's page.
pub fn held(
    of: Held,
    policy: &Policy,
    page: impl Fn(&Identifier) -> Option<String>,
) -> MatchComparisons {
    let album = &of.evidence.album;
    // What a step found is compared as the step did, and any other as one that a
    // listener names is.
    let step = |is: &dyn Fn(Step<'_>) -> bool| policy.steps().find(|step| is(*step));
    let found_by = step(&|step| of.step.as_deref() == Some(step.name()));
    let limits = found_by
        .as_ref()
        .map_or(policy.limits_by_numbers(), Step::limits);
    let by_id = step(&|step| matches!(step, Step::FileIdentifier(_)));
    let by_id = by_id.as_ref().map_or(policy.limits(), Step::limits);
    let beside = |release: Candidate, limits| {
        let compared = compare(album, &release, limits);
        (release, compared)
    };
    let mut all = Vec::new();
    let mut rejected: Vec<(Candidate, Compared)> = Vec::new();
    let refusals = Refusals::of(&of.evidence);
    for held in of.found {
        match held {
            HeldRelease::Match(mut release) => {
                if release.link.is_none() {
                    release.link = release.id().and_then(&page);
                }
                all.push(Beside::one(
                    release.summary(),
                    Some(beside(release, limits)),
                ));
            }
            HeldRelease::Shown(shown, said) => {
                let said = said.as_ref().and_then(credits_in);
                let compared = said.map(|said| beside(candidate(&said, None), limits));
                all.push(Beside::one(shown, compared));
            }
            HeldRelease::Rejected(said) => {
                let Some(told) = credits_in(&said) else {
                    continue;
                };
                let release = candidate(&told, page(&identifier(&told.edition)));
                // The files may name it by an ID that was joined to it since, and
                // by its own.
                let is_there = rejected.iter().any(|(had, _)| had.id() == release.id());
                if is_there || !refusals.allow_release(&release) {
                    continue;
                }
                let (release, mut compared) = beside(release, by_id);
                // What is kept has the release's own note among its album's, which
                // the looser test excuses, though the search did not.
                let strictly = || fit(album, &release, policy.limits()).err();
                compared.misfit = compared.misfit.or_else(strictly);
                rejected.push((release, compared));
            }
        }
    }
    rejected.sort_by(|(a, by_a), (b, by_b)| {
        let found = |of: &Compared| of.misfit.map_or(Ok(Fit::Exact), Err);
        rank(found(by_a), a).cmp(&rank(found(by_b), b))
    });
    let rejected = rejected.into_iter();
    all.extend(rejected.map(|of| Beside::one(of.0.summary(), Some(of))));
    let artist = SearchTerms::of(album, policy.limits()).artist;
    let with = MatchComparisons {
        library_revision: of.library_revision,
        step: of.step,
        reason: of.reason,
        near_delta: of.near_delta,
        local_artist: Some(shortened(artist)).filter(|artist| !artist.is_empty()),
        local_has_disc_layout: Some(!of.evidence.discs.is_empty()),
        ..Default::default()
    };
    answer(with, album, &all, 0)
}

/// Searches a service for the albums that a release may be: by its own artist and
/// title, or by those that are given in place of them. The likeliest come first,
/// as in the search that the hub makes by itself. `None` is that there is no name
/// to search for.
pub async fn search(
    evidence: &Evidence,
    policy: &Policy,
    source: &dyn AlbumSource,
    (artist, title): (Option<String>, Option<String>),
) -> Result<Option<AlbumCandidates>, Error> {
    let mut album = evidence.album.clone();
    let mut terms = SearchTerms::of(&album, policy.limits());
    // What a listener gives stands for all that the files say of it, also in the
    // order of what is found.
    if let Some(artist) = artist {
        for file in &mut album.files {
            file.artist.clone_from(&artist);
        }
        album.artists = vec![artist.clone()];
        terms.artist = artist;
    }
    if let Some(title) = title {
        album.names = vec![title.clone()];
        terms.title = title;
    }
    if terms.artist.trim().is_empty() && terms.title.trim().is_empty() {
        return Ok(None);
    }
    let hits = source.search_releases(&terms.artist, &terms.title, 0, Priority::Interactive);
    let hits: Vec<_> = hits.await?.hits.iter().map(search_hit).collect();
    let found = albums_found(&album, &hits, policy.limits()).into_iter();
    let albums = found.map(|of| AlbumCandidate {
        album: ExternalId {
            scheme: of.album.scheme,
            value: of.album.value,
        },
        title: shortened(of.title),
        artist: shortened(of.artist),
        year: of.year,
        kinds: of.kinds.into_iter().map(shortened).collect(),
        track_counts: of.track_counts.into_iter().map(count).collect(),
        editions: count(of.editions),
    });
    Ok(Some(AlbumCandidates {
        albums: albums.collect(),
    }))
}

/// An edition, and how it fits the files.
type Tested = (Candidate, Result<Fit, Misfit>);

fn by_rank((a, by_a): &Tested, (b, by_b): &Tested) -> Ordering {
    rank(*by_a, a).cmp(&rank(*by_b, b))
}

/// The files of a release beside the editions of an album after the first
/// `offset`, which a service is asked for once: those that fit first, by the test
/// that a release has to pass that no ID names. Editions with one track list are
/// one: the release's match where it is among them, for a client to know it by, or
/// else the best. `None` is that the service has no such album.
pub async fn editions(
    of: &About,
    policy: &Policy,
    source: &dyn AlbumSource,
    (album, offset): (&Identifier, u32),
) -> Result<Option<MatchComparisons>, Error> {
    let album = external(album);
    let listed = source.album_releases(&album, offset, Priority::Interactive);
    let Some(listed) = listed.await? else {
        return Ok(None);
    };
    let unlisted = listed.after();
    let files = &of.evidence.album;
    let releases = listed.releases.iter();
    let releases = releases.map(|of| disc_candidate(of, source.page(&of.edition)));
    let mut tested: Vec<Tested> = releases
        .map(|release| {
            let found = fit(files, &release, policy.limits_by_numbers());
            (release, found)
        })
        .collect();
    // The first of each track list stands for it, and then has its own rank: its
    // twins may fit where it does not.
    tested.sort_by(by_rank);
    tested.sort_by_key(|(release, _)| of.matched.is_none() || release.edition != of.matched);
    let mut pressings: BTreeMap<TrackList, usize> = BTreeMap::new();
    tested.retain(|(release, _)| {
        let twins = pressings.entry(release.track_list()).or_default();
        *twins += 1;
        *twins == 1
    });
    tested.sort_by(by_rank);
    let all = tested.into_iter().map(|(release, _)| Beside {
        shown: release.summary(),
        pressings: pressings.get(&release.track_list()).copied().unwrap_or(1),
        compared: Some({
            let compared = compare(files, &release, policy.limits_by_numbers());
            (release, compared)
        }),
    });
    let all: Vec<Beside> = all.collect();
    let with = MatchComparisons {
        library_revision: of.library_revision,
        next_offset: (unlisted > 0).then(|| listed.count - unlisted),
        ..Default::default()
    };
    Ok(Some(answer(with, files, &all, unlisted)))
}
