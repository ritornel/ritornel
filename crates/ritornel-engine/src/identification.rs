//! Identifies a release of the library: tries the steps of the policy in
//! order, asks the services what each needs, and has the domain's fit test
//! decide. The services' types end here: the domain does not know them. See
//! docs/internals/identification.md.

use ritornel_catalog::identification::Evidence;
pub use ritornel_catalog::identification::Releases;
use ritornel_domain::identify::{
    self, Candidate, CandidateTrack, DiscCandidate, DiscMatch, DiscSearch, Discs, FileIdentifier,
    Misfit, Outcome, Step,
};
pub use ritornel_domain::identify::{Identifier, Policy};
use ritornel_domain::layout;
use ritornel_source::{
    Contributor, CreditSource, Description, DiscRelease, DiscSource, Error, ExternalId, Medium,
    NamedBy, Priority, ReleaseCredits, Toc, Track, TrackKind,
};

/// The services to ask.
#[derive(Debug, Clone, Copy)]
pub struct Services<'a> {
    /// Those that know a release by its identifier.
    pub releases: &'a [&'a dyn CreditSource],
    /// The one that knows a release by its discs.
    pub discs: &'a dyn DiscSource,
}

/// What came of identifying a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    /// The step that decided it, as the policy names it: of those that found
    /// nothing, the last that came nearest. None had anything to go by where
    /// there is none.
    pub step: Option<&'static str>,
    /// What the step decided.
    pub decision: Decision,
}

/// A service failed, and the step that asked it, as the policy names it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failed {
    /// The step.
    pub step: &'static str,
    /// Why.
    pub error: Error,
}

/// What is to be done with a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// It is this album.
    Attach(Match),
    /// It seems to be this album, which is left to the listener: by the
    /// policy, or because the match is not [complete](Match::complete).
    Ask(Match),
    /// Releases that cannot be told apart fit it, so nothing is attached and
    /// no later step was tried.
    Tie,
    /// No release fits, and why the nearest did not.
    Nothing(Misfit),
}

/// The album that a release of the library is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Match {
    /// The album, where the step told it.
    pub album: Option<Identifier>,
    /// A release of it that fits.
    pub edition: Candidate,
    /// Whether the files are known to be of that very release. A release that
    /// the files' tags name may be any pressing that their tagger picked, so
    /// it is not.
    pub owned: bool,
    /// Whether every release that a service might have named was looked at.
    /// Otherwise another album may fit as well, which nobody would see.
    pub complete: bool,
}

/// Tries the steps of `policy` in order, up to the first that attaches a
/// release or finds a tie. A step that has nothing to go by is passed over. A
/// service that fails is an error, and never an answer: a later step might
/// otherwise attach what an earlier one would have ruled out.
pub async fn identify(
    evidence: &Evidence,
    policy: &Policy,
    services: Services<'_>,
) -> Result<Identified, Failed> {
    let mut nearest = Identified {
        step: None,
        decision: Decision::Nothing(Misfit::NoEvidence),
    };
    for step in policy.steps() {
        let none_yet = matches!(
            nearest.decision,
            Decision::Nothing(Misfit::NoEvidence | Misfit::NoCandidate)
        );
        if step.only_without_candidate() && !none_yet {
            continue;
        }
        let found = match step {
            Step::FileIdentifier(step) => by_file_identifier(evidence, step, services).await,
            Step::DiscId(step) => by_disc_id(evidence, step, services).await,
            Step::Toc(step) => by_toc(evidence, step, services).await,
        };
        let found = found.map_err(|error| Failed {
            step: step.name(),
            error,
        })?;
        let decision = match (found, step.outcome()) {
            (None, _) => continue,
            (Some(Ok(found)), Outcome::Attach) if found.complete => Decision::Attach(found),
            (Some(Ok(found)), _) => Decision::Ask(found),
            (Some(Err(Misfit::SeveralFit)), _) => Decision::Tie,
            (Some(Err(misfit)), _) => Decision::Nothing(misfit),
        };
        let nearer = match (&nearest.decision, &decision) {
            (_, Decision::Attach(_) | Decision::Tie) => true,
            (Decision::Nothing(had), Decision::Nothing(misfit)) => misfit >= had,
            (Decision::Nothing(_), Decision::Ask(_)) => true,
            _ => false,
        };
        if nearer {
            nearest = Identified {
                step: Some(step.name()),
                decision,
            };
        }
        if matches!(nearest.decision, Decision::Attach(_) | Decision::Tie) {
            break;
        }
    }
    Ok(nearest)
}

/// What a step found, or `None` when it had nothing to go by.
type Found = Option<Result<Match, Misfit>>;

async fn by_file_identifier(
    evidence: &Evidence,
    step: FileIdentifier<'_>,
    services: Services<'_>,
) -> Result<Found, Error> {
    let id_of = |of: &Identifier| ExternalId::new(&of.scheme, &of.value);
    let taker = |id: &ExternalId| services.releases.iter().find(|of| of.takes(id));
    let (to_try, all) = identify::identifiers_to_try(&evidence.identifiers, step, |of| {
        taker(&id_of(of)).is_some()
    });
    if to_try.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.limits()) {
        return Ok(Some(Err(misfit)));
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for id in to_try.iter().map(id_of) {
        let Some(service) = taker(&id) else { continue };
        let release = service.release_credits(&id, Priority::Background).await?;
        for told in release.iter().map(candidate) {
            // A service may have made one release of two.
            if candidates
                .iter()
                .any(|had| had.id == told.id && *had != told)
            {
                return Err(unusable(service.description()));
            }
            candidates.push(told);
        }
    }
    let found = identify::identify(&evidence.album, &candidates, step);
    Ok(Some(found.map(|edition| Match {
        album: None,
        edition: edition.clone(),
        owned: false,
        complete: all,
    })))
}

/// The failure of a service whose answers cannot be gone by.
fn unusable(service: &Description) -> Error {
    let name = service.name;
    Error::source(format!("{name} says of one release what cannot be gone by"))
}

/// Asks about one disc after another, for as long as a release that has them
/// all may fit.
async fn by_disc_id(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
) -> Result<Found, Error> {
    if evidence.discs.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.limits()) {
        return Ok(Some(Err(misfit)));
    }
    let mut search = DiscSearch::new(&evidence.album, step);
    let mut found = Err(Misfit::NoCandidate);
    for disc in &evidence.discs {
        let mut releases = Vec::new();
        for id in disc.tocs.iter().filter_map(layout::Toc::disc_id) {
            let known = services.discs.disc_releases(&id, Priority::Background);
            releases.extend(known.await?);
        }
        add(&mut search, &disc.files, &releases, services)?;
        found = search.found();
        // Another disc may yet be known, and may yet settle a tie.
        let open = [Misfit::NoCandidate, Misfit::SeveralFit];
        if found.as_ref().is_err_and(|misfit| !open.contains(misfit)) {
            break;
        }
    }
    Ok(Some(found.map(Match::from)))
}

/// Asks for the releases close to one disc after another, until one of all
/// those found fits. Every disc must be one of its media, whichever disc it
/// was found by. The answer that a release was found in says whether that is
/// a complete match.
async fn by_toc(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
) -> Result<Found, Error> {
    if evidence.discs.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.limits()) {
        return Ok(Some(Err(misfit)));
    }
    let mut releases = Vec::new();
    let mut found = Err(Misfit::NoCandidate);
    let mut complete = true;
    for disc in &evidence.discs {
        // Those of one disc have the same lengths, which are what is compared.
        let Some(toc) = disc.tocs.first() else {
            continue;
        };
        let toc = Toc {
            starts: toc.starts.clone(),
            lead_out: toc.lead_out,
        };
        let close = services.discs.close_releases(&toc, Priority::Background);
        let close = close.await?;
        complete = close.complete;
        releases.extend(close.releases);
        let mut search = DiscSearch::new(&evidence.album, step);
        for disc in &evidence.discs {
            add(&mut search, &disc.files, &releases, services)?;
        }
        found = search.found();
        if matches!(found, Ok(_) | Err(Misfit::SeveralFit)) {
            break;
        }
    }
    Ok(Some(found.map(|of| Match {
        complete,
        ..Match::from(of)
    })))
}

/// Adds a disc of these files and the releases named for it.
fn add(
    search: &mut DiscSearch<'_>,
    files: &[usize],
    releases: &[DiscRelease],
    services: Services<'_>,
) -> Result<(), Error> {
    let added = search.add(files, releases.iter().map(disc_candidate));
    added.map_err(|_| unusable(services.discs.description()))
}

impl From<DiscMatch> for Match {
    fn from(found: DiscMatch) -> Self {
        Self {
            album: Some(found.album),
            edition: found.edition,
            owned: found.owned,
            complete: true,
        }
    }
}

/// The release that a provider returned. The service may have merged the one
/// asked about into another, and it goes by the one it came with.
pub fn candidate(release: &ReleaseCredits) -> Candidate {
    Candidate {
        id: identifier(&release.edition),
        title: release.title.clone(),
        album_title: release.album_title.clone(),
        version_notes: release.version_notes.clone(),
        artists: all_names(&release.artists, &release.album_artists),
        tracks: music(&release.tracks),
    }
}

/// A release named for a disc, and the places of its media that may be the
/// disc: any, when it is named by a table of contents.
fn disc_candidate(on: &DiscRelease) -> (DiscCandidate, Vec<usize>) {
    let media: Vec<_> = on.media.iter().map(|of| music(&of.tracks)).collect();
    let may_be = |of: &Medium| on.by == NamedBy::Toc || of.is_disc;
    let is_disc = (0..).zip(&on.media).filter(|(_, medium)| may_be(medium));
    let candidate = DiscCandidate {
        media: media.iter().map(Vec::len).collect(),
        release: Candidate {
            id: identifier(&on.edition),
            title: on.title.clone(),
            album_title: on.album_title.clone(),
            version_notes: on.version_notes.clone(),
            artists: all_names(&on.artists, &on.album_artists),
            tracks: media.into_iter().flatten().collect(),
        },
        album: identifier(&on.album),
        year: on.pressing.year,
    };
    (candidate, is_disc.map(|(place, _)| place).collect())
}

fn identifier(of: &ExternalId) -> Identifier {
    Identifier {
        scheme: of.scheme.clone(),
        value: of.value.clone(),
    }
}

/// The tracks that files of the music may hold.
fn music(tracks: &[Track]) -> Vec<CandidateTrack> {
    let tracks = tracks.iter().filter_map(|track| {
        let hidden = match track.kind {
            TrackKind::Ordinary => false,
            TrackKind::Pregap => true,
            // Files of the music hold neither.
            TrackKind::Data | TrackKind::Heading => return None,
        };
        let length_ms = track.length.and_then(|of| of.as_millis().try_into().ok());
        Some(CandidateTrack {
            hidden,
            title: track.title.clone(),
            length_ms,
        })
    });
    tracks.collect()
}

/// The names of a release's artists, and of its album's.
fn all_names(artists: &[Contributor], album_artists: &[Contributor]) -> Vec<String> {
    let mut all = names(artists);
    all.extend(names(album_artists));
    all
}

/// Each artist's name, and that of them all, as one tag would have them.
fn names(artists: &[Contributor]) -> Vec<String> {
    let mut names: Vec<String> = artists.iter().map(|artist| artist.name.clone()).collect();
    if names.len() > 1 {
        names.push(names.join(" & "));
    }
    names
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_source::{ExternalId, Pressing, Track};

    use super::*;

    fn artist(name: &str) -> Contributor {
        Contributor {
            name: name.to_owned(),
            own_name: None,
            ids: Vec::new(),
            placeholder: false,
        }
    }

    fn track(title: &str, kind: TrackKind, length: Option<Duration>) -> Track {
        Track {
            title: title.to_owned(),
            length,
            kind,
            recording: None,
        }
    }

    fn release() -> ReleaseCredits {
        let length = Some(Duration::from_millis(181_250));
        ReleaseCredits {
            edition: ExternalId::new("tin:release", "2"),
            title: "Tin Weather".to_owned(),
            album_title: Some("Tin Weather Nights".to_owned()),
            version_notes: vec!["Live".to_owned()],
            artists: vec![artist("Moss Arcade"), artist("Fern Depot")],
            album_artists: vec![artist("The Moss Arcade")],
            pressing: Pressing::default(),
            tracks: vec![
                track("Side One", TrackKind::Heading, None),
                track("Static", TrackKind::Pregap, length),
                track("Low Sun", TrackKind::Ordinary, length),
                track("Film", TrackKind::Data, length),
                track("Relay", TrackKind::Ordinary, None),
            ],
            credits: Vec::new(),
            links: Vec::new(),
            details: ritornel_source::Details::default(),
        }
    }

    #[test]
    fn only_music_is_compared() {
        let candidate = candidate(&release());
        let tracks: Vec<_> = candidate
            .tracks
            .iter()
            .map(|of| (of.hidden, of.title.as_str(), of.length_ms))
            .collect();
        assert_eq!(
            tracks,
            [
                (true, "Static", Some(181_250)),
                (false, "Low Sun", Some(181_250)),
                (false, "Relay", None),
            ]
        );
    }

    #[test]
    fn titles_and_notes_are_kept() {
        let candidate = candidate(&release());
        assert_eq!(candidate.title, "Tin Weather");
        assert_eq!(candidate.album_title.as_deref(), Some("Tin Weather Nights"));
        assert_eq!(candidate.version_notes, ["Live"]);
    }

    #[test]
    fn artists_go_by_each_name_and_all() {
        let candidate = candidate(&release());
        assert_eq!(
            candidate.artists,
            [
                "Moss Arcade",
                "Fern Depot",
                "Moss Arcade & Fern Depot",
                "The Moss Arcade"
            ]
        );
    }

    #[test]
    fn release_goes_by_the_id_it_came_with() {
        let Identifier { scheme, value } = candidate(&release()).id;
        assert_eq!((&*scheme, &*value), ("tin:release", "2"));
    }
}
