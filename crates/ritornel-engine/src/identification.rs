//! What a provider says about a release, as the domain's fit test reads it.
//! The provider's types end here: the domain does not know them. See
//! docs/internals/identification.md.

use ritornel_domain::identify::{Candidate, CandidateTrack, Identifier};
use ritornel_source::{Contributor, ReleaseCredits, TrackKind};

/// The release that a provider returned. The service may have merged the one
/// asked about into another, and it goes by the one it came with.
pub fn candidate(release: &ReleaseCredits) -> Candidate {
    let mut artists = names(&release.artists);
    artists.extend(names(&release.album_artists));
    Candidate {
        id: Identifier {
            scheme: release.edition.scheme.clone(),
            value: release.edition.value.clone(),
        },
        title: release.title.clone(),
        album_title: release.album_title.clone(),
        version_notes: release.version_notes.clone(),
        artists,
        tracks: release
            .tracks
            .iter()
            .filter_map(|track| {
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
            })
            .collect(),
    }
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
