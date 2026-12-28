//! `library.coverage`, `library.coverageSubjects` and `focus`: for how much of the library
//! the hub has what it looks for, and what goes first. See "Coverage" and "Focus" in
//! docs/internals/contract.md.
//!
//! The two reads go by what is stored and by what the reconciler holds in memory. They
//! start, wake and change nothing.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_contract::{
    Coverage, CoverageCount, CoverageFailure, CoverageMeasure, CoverageOf, CoverageState,
    CoverageSubject, CoverageSubjects, CoverageSubjectsParams, CoverageUnit, CreditState,
    DEFAULT_COVERAGE_SUBJECTS, ErrorCode, IdentificationOutcome, LibrarySubject,
    MAX_COVERAGE_SUBJECTS, ProviderCoverage, RpcError,
};
use ritornel_engine::artwork::ArtworkRole;
use ritornel_engine::coverage::{Covered, CoveredRelease, OwnPicture};
use ritornel_engine::credit_sources::Matched;
use ritornel_engine::identification::Identifier;
use ritornel_engine::needs::{Need, SubjectId};
use ritornel_engine::{Error, Id, LibraryStore};
use tokio::time::Instant;

use super::pages::not_found;
use super::playback::refused;
use super::{Core, Stores, lock};
use crate::artwork::{Far, far};
use crate::crediting::Glance;
use crate::providers::CREDIT_SOURCES;
use crate::session::Session;

/// One subject by one measure.
struct Counted {
    /// Its place: what came last has the highest.
    row: i64,
    of: LibrarySubject,
    title: String,
    artist: Option<String>,
    far: Far,
    /// The same for each provider that is asked about every subject, in their order.
    providers: Vec<(CoverageState, bool)>,
    /// What failures about it are stored by.
    attempts: String,
}

/// All that both reads go by. Every release and artist is there once for each measure, so
/// that the counts always add up.
struct Survey {
    covered: Covered,
    /// The releases that are still to be identified, where that is known.
    left: Option<BTreeMap<Id, Need>>,
}

fn at_rest(state: CoverageState) -> Far {
    Far {
        state,
        is_left: false,
        retry_at: None,
    }
}

/// The word for how far a provider is with an album's credits.
fn credit_state(state: &CreditState) -> CoverageState {
    match state {
        CreditState::Fetched => CoverageState::Fetched,
        CreditState::Waiting => CoverageState::Waiting,
        CreditState::Failed => CoverageState::Failed,
        CreditState::Blocked => CoverageState::Blocked,
        CreditState::LookupsOff => CoverageState::Off,
        CreditState::NoToken => CoverageState::NoCredential,
        CreditState::TokenRefused => CoverageState::CredentialRefused,
        CreditState::Absent => CoverageState::Absent,
        CreditState::Unreadable => CoverageState::Unreadable,
        CreditState::Unrecognized(word) => CoverageState::Unrecognized(word.clone()),
    }
}

/// How far an album's credits are by how far each provider is: the first of these that any
/// is in. So something that is still to come, or that a listener can mend, is said before
/// that somebody had nothing.
const MOST_TELLING: [CoverageState; 10] = [
    CoverageState::Fetched,
    CoverageState::Waiting,
    CoverageState::Failed,
    CoverageState::Paused,
    CoverageState::CredentialRefused,
    CoverageState::NoCredential,
    CoverageState::Blocked,
    CoverageState::Unreadable,
    CoverageState::Absent,
    CoverageState::Off,
];

fn together(providers: &[(CoverageState, bool)]) -> CoverageState {
    let is_in = |state: &&CoverageState| providers.iter().any(|(of, _)| of == *state);
    let most = MOST_TELLING.iter().find(is_in);
    most.cloned().unwrap_or(CoverageState::Off)
}

impl Survey {
    fn read(
        core: &Core,
        library: &LibraryStore,
        scope: Option<LibrarySubject>,
    ) -> Result<Option<Self>, Error> {
        let left = crate::identifying::left(core, library)?;
        let covered = library.covered(scope)?;
        Ok(covered.map(|covered| Self { covered, left }))
    }

    /// Whether a release is still to be identified. Where that is not known, one that nothing
    /// is decided about is taken to be.
    fn is_left(&self, release: &CoveredRelease) -> bool {
        match &self.left {
            Some(left) => left.contains_key(&release.id),
            None => release.outcome == IdentificationOutcome::Pending,
        }
    }

    fn by(
        &self,
        core: &Core,
        library: &LibraryStore,
        measure: &CoverageMeasure,
    ) -> Result<Vec<Counted>, Error> {
        match measure {
            CoverageMeasure::Identification => Ok(self.identification(core)),
            CoverageMeasure::Credits => self.credits(core, library),
            CoverageMeasure::Covers => self.covers(core, library),
            CoverageMeasure::Portraits => {
                self.artists(core, library, ArtworkRole::Portrait, |of| of.portrait)
            }
            CoverageMeasure::Headers => {
                self.artists(core, library, ArtworkRole::Header, |of| of.header)
            }
            CoverageMeasure::Unrecognized(_) => Err(Error::Invalid("no such measure")),
        }
    }

    fn release(of: &CoveredRelease, far: Far) -> Counted {
        Counted {
            row: of.row,
            of: LibrarySubject::Release { id: of.id.into() },
            title: of.title.clone(),
            artist: Some(of.artist.clone()),
            far,
            providers: Vec::new(),
            attempts: SubjectId::Release(of.id).to_string(),
        }
    }

    fn identification(&self, core: &Core) -> Vec<Counted> {
        let providers = core.providers();
        let source = providers.online.as_ref().map(|online| online.key());
        let now = Instant::now();
        let availability = lock(&core.reconciler().availability);
        let opens = source.and_then(|source| availability.opens(now, source));
        let held = core.identifying().held_until();
        let is_paused = source.is_some_and(|source| availability.pauses.contains(source));
        let releases = self.covered.releases.iter().map(|release| {
            let is_left = source.is_some() && self.is_left(release);
            let need = self.left.as_ref().and_then(|left| left.get(&release.id));
            let failed = need.and_then(|need| core.reconciler().attempts.until(need));
            let retry_at = opens.into_iter().chain(failed).chain(held).max();
            let retry_at = retry_at.filter(|at| is_left && *at > now);
            let state = match release.outcome {
                IdentificationOutcome::Chosen => CoverageState::Chosen,
                IdentificationOutcome::Attached => CoverageState::Fetched,
                IdentificationOutcome::Suggested | IdentificationOutcome::Tie => {
                    CoverageState::Review
                }
                _ if is_left && is_paused => CoverageState::Paused,
                _ if is_left && retry_at.is_some() => CoverageState::Failed,
                _ if is_left => CoverageState::Waiting,
                IdentificationOutcome::Nothing => CoverageState::Absent,
                _ if source.is_none() => CoverageState::Off,
                // Nothing in its files says what it could be looked up by.
                _ => CoverageState::Blocked,
            };
            let far = Far {
                state,
                is_left,
                retry_at,
            };
            Self::release(release, far)
        });
        releases.collect()
    }

    fn credits(&self, core: &Core, library: &LibraryStore) -> Result<Vec<Counted>, Error> {
        let keys: Vec<&str> = CREDIT_SOURCES.iter().map(|known| known.key).collect();
        let (read, there) = crate::crediting::read(core, library)?;
        let glance = Glance::new(core, &there, &read.albums);
        let albums: BTreeMap<&Identifier, &Matched> =
            read.albums.iter().map(|album| (&album.to, album)).collect();
        let providers = core.providers();
        let is_on = providers.credits.as_ref().is_some_and(|of| !of.is_off());
        let releases = self.covered.releases.iter().map(|release| {
            let album = release.matched.as_ref().and_then(|to| albums.get(to));
            let (of_each, retry_at) = if let Some(album) = album {
                let progress = glance.progress_of(keys.get(1..).unwrap_or_default(), album, &[]);
                let states = progress.states().into_iter().zip(progress.outstanding());
                let of_each = states.zip(&keys).map(|((state, is_left), key)| {
                    let state = match credit_state(&state) {
                        CoverageState::Waiting if glance.is_paused(key) => CoverageState::Paused,
                        state => state,
                    };
                    (state, is_left)
                });
                let retry_at = keys.iter().filter_map(|key| glance.retry_at(album, key));
                (of_each.collect(), retry_at.min())
            } else {
                let is_left = is_on && self.is_left(release);
                let of_each = keys.iter().map(|key| {
                    // A match may come of it, and is asked about then.
                    let state = match providers.is_on(key) {
                        false => CoverageState::Off,
                        true if is_left => CoverageState::Waiting,
                        true => CoverageState::Blocked,
                    };
                    let is_left = state == CoverageState::Waiting;
                    (state, is_left)
                });
                (of_each.collect::<Vec<_>>(), None)
            };
            let far = Far {
                state: together(&of_each),
                is_left: of_each.iter().any(|(_, is_left)| *is_left),
                retry_at,
            };
            let attempts = release.matched.clone().map(SubjectId::Match);
            let attempts = attempts.unwrap_or(SubjectId::Release(release.id));
            Counted {
                providers: of_each,
                attempts: attempts.to_string(),
                ..Self::release(release, far)
            }
        });
        Ok(releases.collect())
    }

    fn covers(&self, core: &Core, library: &LibraryStore) -> Result<Vec<Counted>, Error> {
        let mut found = far(core, library, ArtworkRole::Cover)?;
        let is_on = core.providers().artwork.is_some();
        let releases = self.covered.releases.iter().map(|release| {
            let far = picture(release.cover, found.remove(&release.id), is_on);
            Self::release(release, far)
        });
        Ok(releases.collect())
    }

    fn artists(
        &self,
        core: &Core,
        library: &LibraryStore,
        role: ArtworkRole,
        own: impl Fn(&ritornel_engine::coverage::CoveredArtist) -> OwnPicture,
    ) -> Result<Vec<Counted>, Error> {
        let mut found = far(core, library, role)?;
        let is_on = core.providers().artwork.is_some();
        let artists = self.covered.artists.iter().map(|artist| Counted {
            row: artist.row,
            of: LibrarySubject::Artist {
                id: artist.id.into(),
            },
            title: artist.name.clone(),
            artist: None,
            far: picture(own(artist), found.remove(&artist.id), is_on),
            providers: Vec::new(),
            attempts: SubjectId::Artist(artist.id).to_string(),
        });
        Ok(artists.collect())
    }
}

/// How far a picture is, by the one that is there without asking anybody and by how far the
/// search is, where there is one.
fn picture(own: OwnPicture, found: Option<Far>, is_on: bool) -> Far {
    match (own, found) {
        (OwnPicture::Chosen, _) => at_rest(CoverageState::Chosen),
        // It shows until a better one than a small cover is found.
        (OwnPicture::Local, Some(far)) if far.state != CoverageState::Fetched => Far {
            state: CoverageState::Local,
            ..far
        },
        (_, Some(far)) => far,
        (OwnPicture::Local, None) => at_rest(CoverageState::Local),
        // An artist without a known ID is not asked about.
        (OwnPicture::None, None) if is_on => at_rest(CoverageState::Blocked),
        (OwnPicture::None, None) => at_rest(CoverageState::Off),
    }
}

/// The count of each state that any is in.
fn states<'a>(of: impl Iterator<Item = &'a CoverageState>) -> Vec<CoverageCount> {
    let mut counts: BTreeMap<&CoverageState, u32> = BTreeMap::new();
    for state in of {
        *counts.entry(state).or_default() += 1;
    }
    let counts = counts.into_iter().map(|(state, count)| CoverageCount {
        state: state.clone(),
        count,
    });
    counts.collect()
}

fn covered(states: &[CoverageCount]) -> u32 {
    let covered = states.iter().filter(|of| of.state.is_covered());
    covered.map(|of| of.count).sum()
}

fn count(of: impl Iterator<Item = bool>) -> u32 {
    of.map(u32::from).sum()
}

/// The words that the operations begin with which are for a measure.
fn operations(measure: &CoverageMeasure) -> &'static [&'static str] {
    match measure {
        CoverageMeasure::Identification => &["identify"],
        CoverageMeasure::Credits => &["credits", "editions"],
        CoverageMeasure::Covers => &["offers/album_cover", "download/album_cover"],
        CoverageMeasure::Portraits => &[
            "links",
            "offers/artist_portrait",
            "download/artist_portrait",
        ],
        CoverageMeasure::Headers => &["links", "offers/artist_header", "download/artist_header"],
        CoverageMeasure::Unrecognized(_) => &[],
    }
}

fn no_such(scope: Option<LibrarySubject>) -> RpcError {
    not_found(match scope {
        Some(LibrarySubject::Artist { .. }) => "artist",
        _ => "album",
    })
}

impl Core {
    /// `library.coverage`.
    pub(super) fn library_coverage(
        &self,
        stores: &Stores,
        scope: Option<LibrarySubject>,
    ) -> Result<Coverage, RpcError> {
        let measures = self.library(stores, |library| {
            let survey = Survey::read(self, library, scope).map_err(refused)?;
            let survey = survey.ok_or_else(|| no_such(scope))?;
            let measures = CoverageMeasure::ALL.iter().map(|measure| {
                let counted = survey.by(self, library, measure).map_err(refused)?;
                Ok(self.coverage_of(measure, &counted))
            });
            measures.collect::<Result<_, RpcError>>()
        })?;
        let is_scan_due = stores.server().is_active("scan").map_err(refused)?;
        Ok(Coverage {
            provisional: is_scan_due || self.is_scanning(),
            measures,
        })
    }

    fn coverage_of(&self, measure: &CoverageMeasure, counted: &[Counted]) -> CoverageOf {
        let keys: &[_] = match measure {
            CoverageMeasure::Credits => CREDIT_SOURCES,
            _ => &[],
        };
        let providers = keys.iter().enumerate().map(|(place, known)| {
            let of_each = || counted.iter().filter_map(|of| of.providers.get(place));
            let states = states(of_each().map(|(state, _)| state));
            ProviderCoverage {
                key: known.key.to_owned(),
                covered: covered(&states),
                outstanding: count(of_each().map(|(_, is_left)| *is_left)),
                states,
            }
        });
        let states = states(counted.iter().map(|of| &of.far.state));
        let retries = counted.iter().filter_map(|of| of.far.retry_at);
        CoverageOf {
            measure: measure.clone(),
            unit: match measure {
                CoverageMeasure::Portraits | CoverageMeasure::Headers => CoverageUnit::Artist,
                _ => CoverageUnit::Release,
            },
            total: u32::try_from(counted.len()).unwrap_or(u32::MAX),
            covered: covered(&states),
            outstanding: count(counted.iter().map(|of| of.far.is_left)),
            states,
            earliest_retry_at_ms: retries.min().map(|at| self.unix_ms(at)),
            providers: providers.collect(),
        }
    }

    /// `library.coverageSubjects`. Why something failed is left out when `show_reasons` is
    /// false.
    pub(super) fn coverage_subjects(
        &self,
        stores: &Stores,
        params: &CoverageSubjectsParams,
        show_reasons: bool,
    ) -> Result<CoverageSubjects, RpcError> {
        let invalid = |why: &str| RpcError::new(ErrorCode::Invalid, why);
        let limit = params.limit.unwrap_or(DEFAULT_COVERAGE_SUBJECTS);
        if !(1..=MAX_COVERAGE_SUBJECTS).contains(&limit) {
            return Err(invalid("`limit` is from 1 to 500"));
        }
        let before = match params.cursor.as_deref().map(str::parse::<i64>) {
            None => i64::MAX,
            Some(row) => row.map_err(|_| invalid("`cursor` is none that a page gave"))?,
        };
        let place = match params.provider.as_deref() {
            None => None,
            Some(key) if params.measure == CoverageMeasure::Credits => {
                let place = CREDIT_SOURCES.iter().position(|known| known.key == key);
                Some(place.ok_or_else(|| invalid("no provider of credits has this key"))?)
            }
            Some(_) => return Err(invalid("only credits are counted by provider")),
        };
        let state_of = |of: &Counted| match place {
            None => Some(of.far.state.clone()),
            Some(place) => of.providers.get(place).map(|(state, _)| state.clone()),
        };
        let mut page = self.library(stores, |library| {
            let survey = Survey::read(self, library, params.scope).map_err(refused)?;
            let survey = survey.ok_or_else(|| no_such(params.scope))?;
            let counted = survey.by(self, library, &params.measure).map_err(refused)?;
            let wanted = counted.into_iter().filter(|of| of.row < before);
            let wanted = wanted.filter(|of| state_of(of).as_ref() == Some(&params.state));
            Ok(wanted.take(limit as usize + 1).collect::<Vec<_>>())
        })?;
        let has_more = page.len() > limit as usize;
        page.truncate(limit as usize);
        let next_cursor = page
            .last()
            .filter(|_| has_more)
            .map(|of| of.row.to_string());
        let attempts: BTreeSet<String> = page.iter().map(|of| of.attempts.clone()).collect();
        let operations = operations(&params.measure);
        let failures = stores
            .server()
            .last_failures(&attempts, operations, params.provider.as_deref())
            .map_err(refused)?;
        let at_ms = |at: i64| u64::try_from(at).unwrap_or(0);
        let subjects = page.into_iter().map(|of| {
            let failure = failures.get(&of.attempts);
            CoverageSubject {
                failure: failure.map(|(provider, failure)| CoverageFailure {
                    provider: provider.clone(),
                    reason: show_reasons.then(|| failure.failure.clone()),
                    failed_at_ms: at_ms(failure.failed_at_ms),
                    retry_at_ms: at_ms(failure.retry_at_ms),
                }),
                subject: of.of,
                title: of.title,
                artist: of.artist,
                state: params.state.clone(),
            }
        });
        Ok(CoverageSubjects {
            subjects: subjects.collect(),
            next_cursor,
        })
    }

    /// `focus`: has what this session shows asked about first, until it says otherwise or
    /// closes.
    pub(super) fn focus(&self, session: &Session, subject: Option<LibrarySubject>) {
        // A session that has closed meanwhile would leave it behind.
        if self.reconciler().focuses.set(session.id(), subject) {
            self.reconciler().wake_all();
        }
        if session.is_closed() {
            self.reconciler().focuses.set(session.id(), None);
        }
    }
}

#[cfg(test)]
mod tests;
