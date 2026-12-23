//! Identifies a release of the library: tries the steps of the policy in
//! order, asks the services what each needs, and has the domain's fit test
//! decide. The services' types end here: the domain does not know them. See
//! docs/internals/identification.md.

use ritornel_catalog::identification::Evidence;
pub use ritornel_catalog::identification::Releases;
use ritornel_domain::identify::{
    self, Album, Candidate, CandidateTrack, DiscCandidate, DiscId, FileIdentifier, Misfit, Outcome,
    Step,
};
pub use ritornel_domain::identify::{Identifier, Policy};
use ritornel_source::{
    Contributor, CreditSource, DiscRelease, DiscSource, Error, ExternalId, Priority,
    ReleaseCredits, Track, TrackKind,
};

/// The services to ask, and how many requests that took.
#[derive(Debug)]
pub struct Services<'a> {
    /// Those that know a release by its identifier.
    pub releases: &'a [&'a dyn CreditSource],
    /// The one that knows a release by its discs.
    pub discs: &'a dyn DiscSource,
    /// The requests sent so far, those that failed included.
    pub requests: u32,
}

/// What came of identifying a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    /// The step that decided it, as the policy names it: of those that found
    /// nothing, the one that came nearest. None had anything to go by where
    /// there is none.
    pub step: Option<&'static str>,
    /// What the step decided.
    pub decision: Decision,
}

/// What is to be done with a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// It is this album.
    Attach(Match),
    /// It seems to be this album, which the policy leaves to the listener.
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
}

/// Tries the steps of `policy` in order, up to the first that attaches a
/// release or finds a tie. A step that has nothing to go by is passed over. A
/// service that fails is an error, and never an answer: a later step might
/// otherwise attach what an earlier one would have ruled out.
pub async fn identify(
    evidence: &Evidence,
    policy: &Policy,
    services: &mut Services<'_>,
) -> Result<Identified, Error> {
    let mut nearest = Identified {
        step: None,
        decision: Decision::Nothing(Misfit::NoCandidate),
    };
    for step in policy.steps() {
        let found = match step {
            Step::FileIdentifier(step) => by_file_identifier(evidence, step, services).await?,
            Step::DiscId(step) => by_discs(evidence, step, services).await?,
        };
        let decision = match (found, step.outcome()) {
            (None, _) => continue,
            (Some(Ok(found)), Outcome::Attach) => Decision::Attach(found),
            (Some(Ok(found)), Outcome::Ask) => Decision::Ask(found),
            (Some(Err(Misfit::SeveralFit)), _) => Decision::Tie,
            (Some(Err(misfit)), _) => Decision::Nothing(misfit),
        };
        let nearer = match (&nearest.decision, &decision) {
            (_, Decision::Attach(_) | Decision::Tie) => true,
            (Decision::Nothing(had), Decision::Nothing(misfit)) => {
                nearest.step.is_none() || misfit > had
            }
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
    services: &mut Services<'_>,
) -> Result<Found, Error> {
    let to_try = identify::identifiers_to_try(&evidence.identifiers, step);
    if to_try.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.limits()) {
        return Ok(Some(Err(misfit)));
    }
    let mut candidates = Vec::new();
    for Identifier { scheme, value } in to_try {
        let knows = |of: &&&dyn CreditSource| {
            let mut schemes = of.credit_description().resolves.iter();
            schemes.any(|resolves| resolves.scheme == scheme)
        };
        let Some(service) = services.releases.iter().find(knows) else {
            continue;
        };
        services.requests += 1;
        let id = ExternalId::new(&scheme, value);
        let release = service.release_credits(&id, Priority::Background).await?;
        candidates.extend(release.as_ref().map(candidate));
    }
    let found = identify::identify(&evidence.album, &candidates, step);
    Ok(Some(found.map(|edition| Match {
        album: None,
        edition: edition.clone(),
        owned: false,
    })))
}

/// Asks about one disc after another, for as long as a release that has them
/// all may fit.
async fn by_discs(
    evidence: &Evidence,
    step: DiscId<'_>,
    services: &mut Services<'_>,
) -> Result<Found, Error> {
    if evidence.discs.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.limits()) {
        return Ok(Some(Err(misfit)));
    }
    let mut discs = Vec::new();
    let mut found = Err(Misfit::NoCandidate);
    for ids in &evidence.discs {
        let mut on_it = Vec::new();
        for id in ids {
            // One request at least, also when it fails.
            services.requests += 1;
            let known = services.discs.disc_releases(id, Priority::Background);
            let known = known.await?;
            services.requests = (services.requests + known.requests).saturating_sub(1);
            on_it.extend(known.releases.iter().map(disc_candidate));
        }
        discs.push(on_it);
        found = found_by_discs(&evidence.album, &discs, step);
        if found
            .as_ref()
            .is_err_and(|misfit| *misfit != Misfit::SeveralFit)
        {
            break;
        }
    }
    Ok(Some(found))
}

fn found_by_discs(
    album: &Album,
    discs: &[Vec<DiscCandidate>],
    step: DiscId<'_>,
) -> Result<Match, Misfit> {
    let found = identify::identify_by_discs(album, discs, step)?;
    Ok(Match {
        album: Some(found.album.clone()),
        edition: found.edition.clone(),
        owned: found.owned,
    })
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

/// A release that has a disc.
pub fn disc_candidate(on: &DiscRelease) -> DiscCandidate {
    let media = on.media.iter().enumerate();
    DiscCandidate {
        release: Candidate {
            id: identifier(&on.edition),
            title: on.title.clone(),
            album_title: on.album_title.clone(),
            version_notes: on.version_notes.clone(),
            artists: all_names(&on.artists, &on.album_artists),
            tracks: music(on.media.iter().flat_map(|medium| &medium.tracks)),
        },
        album: identifier(&on.album),
        year: on.pressing.year,
        media: media
            .filter(|(_, medium)| medium.is_disc)
            .map(|(place, _)| place)
            .collect(),
    }
}

fn identifier(of: &ExternalId) -> Identifier {
    Identifier {
        scheme: of.scheme.clone(),
        value: of.value.clone(),
    }
}

/// The tracks that files of the music may hold.
fn music<'a>(tracks: impl IntoIterator<Item = &'a Track>) -> Vec<CandidateTrack> {
    let tracks = tracks.into_iter().filter_map(|track| {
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
