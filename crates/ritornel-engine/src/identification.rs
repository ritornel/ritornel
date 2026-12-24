//! Identifies a release of the library: tries the steps of the policy in
//! order, asks the services what each needs, and has the domain's fit test
//! decide. The services' types end here: the domain does not know them. It
//! also checks the stored decisions, and says which releases are to be
//! identified. See docs/internals/identification.md.

use std::collections::BTreeSet;

pub use ritornel_catalog::identification::{Evidence, EvidenceHashes, Releases};
pub use ritornel_catalog::identification_store::{
    DecisionOutcome, Identifiable, Mark, StoredDecision, Versions,
};
use ritornel_domain::identify::{
    self, Candidate, CandidateTrack, DiscCandidate, DiscSearch, Discs, FileIdentifier, Misfit,
    Outcome, Step,
};
pub use ritornel_domain::identify::{Identifier, Policy, PolicyError};
use ritornel_domain::layout;
use ritornel_source::{
    Contributor, CreditSource, Description, DiscRelease, DiscSource, Error, ExternalId, Priority,
    ReleaseCredits, Toc, Track, TrackKind,
};

use crate::Id;

/// The services to ask.
#[derive(Debug, Clone, Copy)]
pub struct Services<'a> {
    /// Those that know a release by its identifier.
    pub releases: &'a [&'a dyn CreditSource],
    /// The one that knows a release by its discs.
    pub discs: &'a dyn DiscSource,
}

impl Services<'_> {
    /// The versions of how each reads its service's replies, as one text.
    pub fn reader_version(&self) -> String {
        let releases = self.releases.iter().map(|of| {
            let version = of.credit_description().reader_version;
            format!("{} releases {version}", of.description().key)
        });
        let discs = self.discs.description().key;
        let discs = format!("{discs} discs {}", self.discs.reader_version());
        releases.chain([discs]).collect::<Vec<_>>().join(", ")
    }

    /// What a decision by `policy` is made with, when these are asked.
    pub fn versions(&self, policy: &Policy) -> Versions {
        Versions {
            policy: policy.recorded_version(),
            reader: self.reader_version(),
        }
    }
}

/// What came of identifying a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identified {
    /// The step that decided it, as the policy names it: of those that found
    /// nothing, the last that came nearest. There is none when no step had
    /// anything to look up.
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
    /// What fits: a release that stands for the album, or the album alone.
    pub found: Candidate,
    /// Whether every release that a service might have named was looked at.
    /// Otherwise another album may fit as well, which nobody would see.
    pub complete: bool,
}

impl Identified {
    /// The decision to store, or to show, about the release with this
    /// evidence.
    pub fn into_stored(
        self,
        evidence: &Evidence,
        versions: Versions,
    ) -> Result<StoredDecision, crate::Error> {
        let (outcome, found, reason) = match self.decision {
            Decision::Attach(found) => (DecisionOutcome::Attached, Some(found), None),
            Decision::Ask(found) => {
                let reason = (!found.complete).then_some("incomplete_answer");
                (DecisionOutcome::Suggested, Some(found), reason)
            }
            Decision::Tie => (DecisionOutcome::Tie, None, None),
            Decision::Nothing(misfit) => (DecisionOutcome::Nothing, None, Some(misfit.name())),
        };
        Ok(StoredDecision {
            outcome,
            step: self.step.map(str::to_owned),
            reason: reason.map(str::to_owned),
            matched: found.map(|of| of.found),
            evidence: evidence.hashes()?,
            versions,
        })
    }
}

/// What a check of the stored decisions found.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Checked {
    /// The matches that are suggestions from now on.
    pub demoted: Vec<Id>,
    /// The decisions that say nothing any more, or whose release is no more.
    pub withdrawn: Vec<Id>,
    /// The releases to identify, in the order they were read in: those without
    /// a decision, and those whose decision was made of other evidence, by
    /// another policy or by another reader.
    pub pending: Vec<(Id, Evidence)>,
}

/// Checks each stored decision against what the library says now and the
/// policy in force, without asking any service. `reader` is the version of how
/// replies are read now, where a service can be asked at all.
///
/// Only a search can show that a release is the one that fits. So a match is
/// attached for no longer than the evidence and the policy are those of its
/// search, unless another search could find no other: that is one of files that
/// [name](is_named) it. After that it is a suggestion, if the policy might
/// still find it.
pub fn check(
    mut read: Identifiable,
    policy: &Policy,
    reader: Option<&str>,
) -> Result<Checked, crate::Error> {
    let in_force = policy.recorded_version();
    let is_attached = |of: &StoredDecision| of.outcome == DecisionOutcome::Attached;
    read.decisions
        .retain(|release, _| !read.gone.contains(release));
    let mut checked = Checked {
        withdrawn: read.gone,
        ..Checked::default()
    };
    for (release, evidence) in read.releases {
        if let Some(decision) = read.decisions.remove(&release) {
            let now = evidence.hashes()?;
            let is_read = reader.is_none_or(|reader| reader == decision.versions.reader);
            if decision.evidence == now && decision.versions.policy == in_force {
                if is_read {
                    continue;
                }
            } else if decision.evidence.identifying != now.identifying
                || decision.matched.is_none() && decision.evidence.describing != now.describing
                || !might_find(policy, &decision, Some(&evidence))
            {
                checked.withdrawn.push(release);
            } else if is_attached(&decision) {
                if !is_named(policy, &decision, &evidence) {
                    checked.demoted.push(release);
                } else if is_read {
                    continue;
                }
            }
        }
        checked.pending.push((release, evidence));
    }
    // Those of releases without files, which there is nothing to look up by.
    for (release, decision) in read.decisions {
        if !might_find(policy, &decision, None) {
            checked.withdrawn.push(release);
        } else if decision.versions.policy != in_force && is_attached(&decision) {
            checked.demoted.push(release);
        }
    }
    Ok(checked)
}

/// Whether the policy might still find what was decided: the step that did is
/// on and takes the scheme of the release, and that release fits the files,
/// where there are any.
fn might_find(policy: &Policy, decision: &StoredDecision, files: Option<&Evidence>) -> bool {
    let Some(name) = &decision.step else {
        return true;
    };
    let Some(step) = policy.steps().find(|step| step.name() == name) else {
        return false;
    };
    decision.matched.as_ref().is_none_or(|matched| {
        let fits = |of: &Evidence| {
            of.album.files.len() >= step.min_files()
                && identify::fit(&of.album, matched, policy.limits()).is_ok()
        };
        matched.id().is_some_and(|id| step.may_find(&id.scheme)) && files.is_none_or(fits)
    })
}

/// Whether a match that still fits is what the files name, so that a search
/// would look up that release again and no other: their one release ID is what
/// it was found by, and the step still attaches what that names. It has to be
/// the first step, as one before it may find another album by the new names.
/// The files are known to have the identifiers that they had then.
fn is_named(policy: &Policy, decision: &StoredDecision, files: &Evidence) -> bool {
    let found_by = policy.steps().next().filter(|step| {
        matches!(step, Step::FileIdentifier(_)) && decision.step.as_deref() == Some(step.name())
    });
    let named: BTreeSet<&Identifier> = files.identifiers.iter().flatten().collect();
    found_by.is_some_and(|step| step.outcome() == Outcome::Attach) && named.len() == 1
}

/// Tries the steps of `policy` in order, up to the first that finds one album
/// for certain, or a tie. Whether a step may attach what it finds or only
/// suggest it changes what the answer is called, and nothing of the search. A
/// step that has nothing to look up is passed over. A service that fails is an
/// error, and never an answer: a later step might otherwise find what an
/// earlier one would have ruled out.
///
/// `unanswered` counts the lookups in a row, over any number of calls, that
/// the service gave no usable answer to.
pub async fn identify(
    evidence: &Evidence,
    policy: &Policy,
    services: Services<'_>,
    unanswered: &mut u32,
) -> Result<Identified, Failed> {
    let mut nearest = Identified {
        step: None,
        decision: Decision::Nothing(Misfit::NoEvidence),
    };
    // Whether a service named any release to test.
    let mut seen = false;
    for step in policy.steps() {
        let found = match step {
            Step::Toc {
                only_without_candidate: true,
                ..
            } if seen => continue,
            Step::FileIdentifier(step) => {
                by_file_identifier(evidence, step, services, &mut seen, unanswered).await
            }
            Step::DiscId(step) => by_disc_id(evidence, step, services, &mut seen, unanswered).await,
            Step::Toc { discs, .. } => by_toc(evidence, discs, services, unanswered).await,
        };
        let found = found.map_err(|error| {
            *unanswered += 1;
            let step = step.name();
            Failed { step, error }
        })?;
        let decision = match found {
            None => continue,
            Some(Ok(found)) if found.complete && step.outcome() == Outcome::Attach => {
                Decision::Attach(found)
            }
            Some(Ok(found)) => Decision::Ask(found),
            Some(Err(Misfit::SeveralFit)) => Decision::Tie,
            Some(Err(misfit)) => Decision::Nothing(misfit),
        };
        let (ends, nearer) = match (&nearest.decision, &decision) {
            (_, Decision::Attach(_) | Decision::Tie) => (true, true),
            (_, Decision::Ask(found)) if found.complete => (true, true),
            (Decision::Nothing(had), Decision::Nothing(misfit)) => (false, misfit >= had),
            (Decision::Nothing(_), Decision::Ask(_)) => (false, true),
            _ => (false, false),
        };
        if nearer {
            nearest = Identified {
                step: Some(step.name()),
                decision,
            };
        }
        if ends {
            break;
        }
    }
    Ok(nearest)
}

/// What a step found, or `None` when it had nothing to go by.
type Tried = Option<Result<Match, Misfit>>;

async fn by_file_identifier(
    evidence: &Evidence,
    step: FileIdentifier<'_>,
    services: Services<'_>,
    seen: &mut bool,
    unanswered: &mut u32,
) -> Result<Tried, Error> {
    let id_of = |of: &Identifier| ExternalId::new(&of.scheme, &of.value);
    let taker = |id: &ExternalId| services.releases.iter().find(|of| of.takes(id));
    let (to_try, all) = identify::identifiers_to_try(&evidence.identifiers, step, |of| {
        taker(&id_of(of)).is_some()
    });
    if to_try.is_empty() {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit)));
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for id in to_try.iter().map(id_of) {
        let Some(service) = taker(&id) else { continue };
        let release = service.release_credits(&id, Priority::Background).await?;
        let told = release.iter();
        for told in told.map(|of| candidate(of, service.page(&of.edition))) {
            // A service may have made one release of two.
            if candidates
                .iter()
                .any(|had| had.id() == told.id() && !had.agrees(&told))
            {
                return Err(unusable(service.description()));
            }
            candidates.push(told);
        }
        *unanswered = 0;
    }
    *seen |= !candidates.is_empty();
    let found = identify::identify(&evidence.album, &candidates, step);
    Ok(Some(found.map(|found| Match {
        found: found.clone(),
        complete: all,
    })))
}

/// The failure of a service whose answers contradict each other.
fn unusable(service: &Description) -> Error {
    let name = service.name;
    Error::source(format!("{name} describes one release in two ways"))
}

/// Whether there is a disc to look up. A table of contents that no disc can
/// have is not one.
fn any_disc(evidence: &Evidence) -> bool {
    let mut tocs = evidence.discs.iter().flat_map(|disc| &disc.tocs);
    tocs.any(|toc| toc.disc_id().is_some())
}

/// Asks about one disc after another, for as long as a release that has them
/// all may fit.
async fn by_disc_id(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
    seen: &mut bool,
    unanswered: &mut u32,
) -> Result<Tried, Error> {
    if !any_disc(evidence) {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit)));
    }
    let contradicts = |_| unusable(services.discs.description());
    let mut search = DiscSearch::new(&evidence.album, step);
    let mut found = Err(Misfit::NoCandidate);
    for disc in &evidence.discs {
        let mut releases = Vec::new();
        for id in disc.tocs.iter().filter_map(layout::Toc::disc_id) {
            let known = services.discs.disc_releases(&id, Priority::Background);
            let known = known.await?;
            let known: Vec<_> = known.iter().map(|of| on_disc(of, services.discs)).collect();
            // It is of use when it does not contradict itself.
            let mut alone = DiscSearch::new(&evidence.album, step);
            alone
                .add(&disc.files, known.iter().cloned())
                .map_err(contradicts)?;
            *unanswered = 0;
            releases.extend(known);
        }
        *seen |= !releases.is_empty();
        search.add(&disc.files, releases).map_err(contradicts)?;
        found = search.found();
        // Another disc may yet be known, and may yet settle a tie.
        let open = [Misfit::NoCandidate, Misfit::SeveralFit];
        if found.as_ref().is_err_and(|misfit| !open.contains(misfit)) {
            break;
        }
    }
    Ok(Some(found.map(|found| Match {
        found,
        complete: true,
    })))
}

/// Asks for the releases close to one disc after another, until one of all
/// those found fits. Every disc must be one of its media, whichever disc it
/// was found by. The answer that a release was found in says whether that is
/// a complete match.
async fn by_toc(
    evidence: &Evidence,
    step: Discs<'_>,
    services: Services<'_>,
    unanswered: &mut u32,
) -> Result<Tried, Error> {
    if !any_disc(evidence) {
        return Ok(None);
    }
    if let Err(misfit) = identify::tells_enough(&evidence.album, step.min_files()) {
        return Ok(Some(Err(misfit)));
    }
    let mut releases: Vec<DiscCandidate> = Vec::new();
    let mut found = Err(Misfit::NoCandidate);
    let mut complete = true;
    for disc in &evidence.discs {
        // Those of one disc have the same lengths, which are what is compared.
        // One that no disc can have is not sent.
        let Some(toc) = disc.tocs.iter().find(|toc| toc.disc_id().is_some()) else {
            continue;
        };
        let toc = Toc {
            starts: toc.starts.clone(),
            lead_out: toc.lead_out,
        };
        let close = services.discs.close_releases(&toc, Priority::Background);
        let close = close.await?;
        complete = close.complete;
        let close = close.releases.iter();
        releases.extend(close.map(|of| disc_candidate(of, services.discs)));
        let mut search = DiscSearch::new(&evidence.album, step);
        for disc in &evidence.discs {
            let named = releases.iter().map(|of| (of.clone(), None));
            let added = search.add(&disc.files, named);
            added.map_err(|_| unusable(services.discs.description()))?;
        }
        *unanswered = 0;
        found = search.found();
        if matches!(found, Ok(_) | Err(Misfit::SeveralFit)) {
            break;
        }
    }
    Ok(Some(found.map(|found| Match { found, complete })))
}

/// The release that a provider returned. The service may have merged the one
/// asked about into another, and it goes by the one it came with. `link` is the
/// page about it.
pub fn candidate(release: &ReleaseCredits, link: Option<String>) -> Candidate {
    Candidate {
        edition: Some(identifier(&release.edition)),
        album: None,
        title: release.title.clone(),
        artist: together(&release.artists),
        year: release.pressing.year,
        country: release.pressing.country.clone(),
        formats: release.pressing.formats.clone(),
        link,
        album_title: release.album_title.clone(),
        version_notes: release.version_notes.clone(),
        artists: all_names(&release.artists, &release.album_artists),
        tracks: music(&release.tracks),
    }
}

/// A release named by a disc's ID, with the places of its media that are the
/// disc.
fn on_disc(on: &DiscRelease, from: &dyn DiscSource) -> (DiscCandidate, Option<Vec<usize>>) {
    let is_disc = (0..).zip(&on.media).filter(|(_, medium)| medium.is_disc);
    let places = is_disc.map(|(place, _)| place).collect();
    (disc_candidate(on, from), Some(places))
}

/// A release named for a disc.
fn disc_candidate(on: &DiscRelease, from: &dyn DiscSource) -> DiscCandidate {
    let media: Vec<_> = on.media.iter().map(|of| music(&of.tracks)).collect();
    DiscCandidate {
        media: media.iter().map(Vec::len).collect(),
        release: Candidate {
            edition: Some(identifier(&on.edition)),
            album: Some(identifier(&on.album)),
            title: on.title.clone(),
            artist: together(&on.artists),
            year: on.pressing.year,
            country: on.pressing.country.clone(),
            formats: on.pressing.formats.clone(),
            link: from.page(&on.edition),
            album_title: on.album_title.clone(),
            version_notes: on.version_notes.clone(),
            artists: all_names(&on.artists, &on.album_artists),
            tracks: media.into_iter().flatten().collect(),
        },
    }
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
        names.push(together(artists));
    }
    names
}

/// The artists, as one tag would have them.
fn together(artists: &[Contributor]) -> String {
    let names: Vec<&str> = artists.iter().map(|artist| artist.name.as_str()).collect();
    names.join(" & ")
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
        let candidate = candidate(&release(), None);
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
        let candidate = candidate(&release(), None);
        assert_eq!(candidate.title, "Tin Weather");
        assert_eq!(candidate.album_title.as_deref(), Some("Tin Weather Nights"));
        assert_eq!(candidate.version_notes, ["Live"]);
    }

    /// Kept in the library for as long as the match is, and read back by later
    /// versions.
    #[test]
    fn match_is_stored_as_this_json() {
        let candidate = Candidate {
            edition: Some(Identifier {
                scheme: "tin:release".to_owned(),
                value: "2".to_owned(),
            }),
            album: None,
            title: "Tin Weather".to_owned(),
            artist: "Moss Arcade".to_owned(),
            year: Some(1987),
            country: Some("JP".to_owned()),
            formats: vec!["CD".to_owned()],
            link: Some("https://tin.example/2".to_owned()),
            album_title: Some("Tin Weather Nights".to_owned()),
            version_notes: vec!["Live".to_owned()],
            artists: vec!["Moss Arcade".to_owned()],
            tracks: vec![CandidateTrack {
                hidden: false,
                title: "Rain Desk".to_owned(),
                length_ms: Some(180_000),
            }],
        };
        let stored = concat!(
            r#"{"edition":{"scheme":"tin:release","value":"2"},"album":null,"#,
            r#""title":"Tin Weather","artist":"Moss Arcade","year":1987,"country":"JP","#,
            r#""formats":["CD"],"link":"https://tin.example/2","#,
            r#""album_title":"Tin Weather Nights","version_notes":["Live"],"#,
            r#""artists":["Moss Arcade"],"#,
            r#""tracks":[{"hidden":false,"title":"Rain Desk","length_ms":180000}]}"#
        );
        assert_eq!(serde_json::to_string(&candidate).unwrap(), stored);
        assert_eq!(
            serde_json::from_str::<Candidate>(stored).unwrap(),
            candidate
        );
    }

    /// What a person tells two pressings apart by.
    #[test]
    fn what_tells_pressings_apart_is_kept() {
        let mut release = release();
        release.pressing = Pressing::new(["CD".to_owned()], Some("JP".to_owned()), Some(1987));
        let candidate = candidate(&release, Some("https://tin.example/2".to_owned()));
        assert_eq!(candidate.artist, "Moss Arcade & Fern Depot");
        assert_eq!(
            (candidate.year, candidate.country.as_deref()),
            (Some(1987), Some("JP"))
        );
        assert_eq!(candidate.formats, ["CD"]);
        assert_eq!(candidate.link.as_deref(), Some("https://tin.example/2"));
    }

    #[test]
    fn artists_go_by_each_name_and_all() {
        let candidate = candidate(&release(), None);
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
        let candidate = candidate(&release(), None);
        let id = candidate.id().unwrap();
        assert_eq!((&*id.scheme, &*id.value), ("tin:release", "2"));
    }
}
