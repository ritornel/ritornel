//! Bounded name searches, including the cross-check before waiving lengths.

use super::*;

pub(super) async fn by_search(
    evidence: &Evidence,
    (step, max_albums): (Discs<'_>, usize),
    services: Services<'_>,
    is_whole: &mut bool,
    disc_albums: &[BTreeSet<Identifier>],
    pool: &mut Pool,
) -> Result<Tried, Error> {
    let album = &evidence.album;
    let terms = SearchTerms::of(album, step.limits());
    if terms.artist.is_empty() || terms.title.is_empty() {
        return Ok(None);
    }
    let minimum = if step.min_files() == 3 && !album.files.iter().any(|f| f.hidden) {
        1
    } else {
        step.min_files()
    };
    if let Err(misfit) = identify::tells_enough(album, minimum) {
        return Ok(Some(Err(misfit.into())));
    }
    let mut refusals = Refusals::of(evidence);
    let Listing {
        releases,
        coverage,
        strict_miss,
    } = listed_by_name(evidence, step, services, max_albums, None, &mut refusals).await?;
    // A fixed cutoff will recur on every retry. Only a broken sequence
    // of pages makes a miss unreliable enough to ask again.
    *is_whole = coverage != Coverage::Invalid;
    if let Some(misfit) = strict_miss {
        pool.add("search", releases);
        return Ok(refusals.answer(Err(misfit.into())));
    }
    if album.files.len() <= 2 {
        pool.add("search", releases);
        return Ok(refusals.answer(Err(Misfit::TooFewFiles.into())));
    }
    let search =
        compared(evidence, step, &releases).map_err(|_| unusable(services.albums.description()))?;
    let safe = |of: &Candidate| text_hold(evidence, of, step).is_none();
    let matched = search.found_preferring(safe).map(|(fit, found)| {
        let agrees = agrees_with_discs(&found, disc_albums);
        let sibling = releases
            .iter()
            .any(|other| other.contains_disc(album, &found, step.limits()));
        Match {
            reason: text_hold(evidence, &found, step)
                .or((!agrees).then_some("disc_conflict"))
                .or(sibling.then_some("sibling_set"))
                .or((album.files.len() < 4).then_some("short_release")),
            found,
            fit,
            complete: coverage == Coverage::Complete,
        }
    });
    if matches!(matched, Err(Unmatched::Misfit(_))) {
        pool.add("search", releases);
    }
    Ok(refusals.answer(matched))
}

pub(super) fn compared<'a>(
    evidence: &'a Evidence,
    step: Discs<'a>,
    releases: &[Candidate],
) -> Result<DiscSearch<'a>, identify::Unusable> {
    let mut search = disc_search(evidence, step);
    if evidence.discs.is_empty() {
        search.offer(releases.iter().cloned())?;
    } else {
        for disc in &evidence.discs {
            let named = releases.iter().map(|of| (of.clone(), None));
            search.add(&disc.files, named)?;
        }
    }
    Ok(search)
}

/// The least reliable page determines what the lookup can decide.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Coverage {
    Complete,
    Limited,
    Invalid,
}

pub(super) struct Listing {
    pub(super) releases: Vec<Candidate>,
    pub(super) coverage: Coverage,
    /// Editions opened solely for review cannot establish a strict match.
    strict_miss: Option<Misfit>,
}

/// Count raw hits before applying refusals or grouping pressings. A missing
/// release group, repeated hit or moving page boundary leaves a possible rival.
pub(super) async fn listed_by_name(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
    max_albums: usize,
    exclude: Option<&Identifier>,
    refusals: &mut Refusals<'_>,
) -> Result<Listing, Error> {
    let album = &evidence.album;
    let terms = SearchTerms::of(album, step.limits());
    let source = services.albums;
    let mut releases = Vec::new();
    let mut strict_miss = None;
    if terms.artist.is_empty() || terms.title.is_empty() {
        return Ok(Listing {
            releases,
            coverage: Coverage::Limited,
            strict_miss,
        });
    }
    let mut coverage = Coverage::Complete;
    let rivals = exclude.is_some();
    let mut hits = Vec::new();
    let mut seen = BTreeSet::new();
    let mut pages = Pages::default();
    for _ in 0..if rivals { 1 } else { 2 } {
        let page = source
            .search_releases(
                &terms.artist,
                &terms.title,
                pages.offset,
                (services.priority)(),
            )
            .await?;
        if page.returned as usize != page.hits.len() {
            coverage = coverage.max(Coverage::Limited);
        }
        for hit in page.hits {
            if !seen.insert(hit.edition.clone()) {
                pages.invalid = true;
                continue;
            }
            let found = search_hit(&hit);
            if !refusals.allow(&found.edition)
                || !refusals.allow(&found.album)
                || Some(&found.album) == exclude
            {
                continue;
            }
            hits.push(found);
        }
        if !pages.advance(page.offset, page.count, page.returned) {
            break;
        }
    }
    coverage = coverage.max(pages.coverage());
    let groups = identify::albums_found(album, &hits, step.limits());
    let groups = groups
        .into_iter()
        .filter(|of| of.is_alike || !rivals && of.shares_name);
    let mut left = if rivals { 3 } else { 12 };
    let mut editions = BTreeSet::new();
    let mut checking_sets = false;
    let mut opened = 0;
    for group in groups {
        // Both names first. A single strict match only needs a check for
        // larger sets. A miss can use the remaining budget for suggestions.
        if !group.is_alike && !checking_sets && strict_miss.is_none() {
            let strict =
                compared(evidence, step, &releases).map_err(|_| unusable(source.description()))?;
            match strict.found() {
                Ok(_) => checking_sets = true,
                Err(Unmatched::Tie(..)) => break,
                Err(Unmatched::Misfit(why)) => strict_miss = Some(why),
            }
        }
        if checking_sets && !group.possible_set {
            continue;
        }
        if opened >= max_albums || left == 0 {
            coverage = coverage.max(Coverage::Limited);
            break;
        }
        opened += 1;
        let id = external(&group.album);
        let mut pages = Pages::default();
        while left > 0 {
            left -= 1;
            let page = source
                .album_releases(&id, pages.offset, (services.priority)())
                .await?;
            let Some(page) = page else {
                pages.invalid = true;
                break;
            };
            let size = u32::try_from(page.releases.len()).unwrap_or(u32::MAX);
            for release in page.releases {
                if release.album != id || !editions.insert(release.edition.clone()) {
                    pages.invalid = true;
                    continue;
                }
                let candidate = disc_candidate(&release, source.page(&release.edition));
                if refusals.allow_release(&candidate) {
                    releases.push(candidate);
                }
            }
            if !pages.advance(Some(page.offset), Some(page.count), size) || rivals {
                break;
            }
        }
        // Even stable totals can conceal a changed group between the
        // search and the browse. Account for each edition that led here.
        let mut expected = hits.iter().filter(|hit| hit.album == group.album);
        let present = expected.all(|hit| editions.contains(&external(&hit.edition)));
        let group_coverage = pages.coverage();
        if group_coverage == Coverage::Complete && !present {
            coverage = Coverage::Invalid;
        }
        coverage = coverage.max(group_coverage);
    }
    Ok(Listing {
        releases,
        coverage,
        strict_miss,
    })
}

#[derive(Default)]
struct Pages {
    offset: u32,
    count: Option<u32>,
    invalid: bool,
}

impl Pages {
    /// Advance by the number actually returned, even on a short page.
    fn advance(&mut self, offset: Option<u32>, count: Option<u32>, size: u32) -> bool {
        self.invalid |= offset != Some(self.offset) || self.count.is_some() && count != self.count;
        self.count = count;
        self.offset = self.offset.saturating_add(size);
        self.invalid |=
            count.is_some_and(|total| self.offset > total || size == 0 && self.offset < total);
        size > 0 && count.is_some_and(|total| self.offset < total)
    }

    fn coverage(&self) -> Coverage {
        if self.invalid {
            Coverage::Invalid
        } else if self.count == Some(self.offset) {
            Coverage::Complete
        } else {
            Coverage::Limited
        }
    }
}
