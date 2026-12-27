//! What a provider says about who made a release, as the domain's merge reads
//! it. The provider's types end here. See docs/internals/album-credits.md.

use ritornel_domain::credits::{Credit, Person, Qualifier, Release, Role, Scope, Track};
use ritornel_domain::identify::Identifier;
use ritornel_source::{self as source, Contributor, ExternalId, ReleaseCredits, TrackKind};

/// A release as evidence for the merge.
pub fn release(release: &ReleaseCredits) -> Release {
    Release {
        id: identifier(&release.edition),
        acts: release.album_artists.iter().map(person).collect(),
        tracks: release
            .tracks
            .iter()
            .map(|track| Track {
                title: track.title.clone(),
                heading: track.kind == TrackKind::Heading,
            })
            .collect(),
        credits: release
            .credits
            .iter()
            .map(|credit| Credit {
                person: person(&credit.contributor),
                class: credit.class.clone(),
                role: role(&credit.role),
                scope: match &credit.scope {
                    source::Scope::Album => Scope::Album,
                    source::Scope::Tracks(places) => Scope::Tracks(places.clone()),
                },
            })
            .collect(),
    }
}

fn role(role: &source::Role) -> Role {
    let qualifiers = role.qualifiers.iter().map(|of| Qualifier {
        name: of.name.clone(),
        value: of.value.clone(),
    });
    Role {
        name: role.name.clone(),
        qualifiers: qualifiers.collect(),
    }
}

fn person(contributor: &Contributor) -> Person {
    let Contributor {
        name,
        own_name,
        ids,
        placeholder,
    } = contributor;
    Person {
        id: ids.first().map(identifier),
        name: own_name.as_ref().unwrap_or(name).clone(),
        printed: name.clone(),
        placeholder: *placeholder,
    }
}

/// An ID of a service's, as the library has it.
pub fn identifier(id: &ExternalId) -> Identifier {
    Identifier {
        scheme: id.scheme.clone(),
        value: id.value.clone(),
    }
}

#[cfg(test)]
mod tests {
    use ritornel_source::Pressing;

    use super::*;

    fn contributor(name: &str, own_name: Option<&str>, id: Option<&str>) -> Contributor {
        Contributor {
            name: name.to_owned(),
            own_name: own_name.map(str::to_owned),
            ids: id
                .map(|id| ExternalId::new("tin:artist", id))
                .into_iter()
                .collect(),
            placeholder: name == "Trad.",
        }
    }

    fn credit(contributor: Contributor, scope: source::Scope) -> source::Credit {
        source::Credit {
            contributor,
            class: "player".to_owned(),
            role: source::Role {
                name: "Cello".to_owned(),
                qualifiers: vec![source::Qualifier {
                    name: "task".to_owned(),
                    credited_as: Some("part".to_owned()),
                    value: Some("solo".to_owned()),
                }],
            },
            scope,
        }
    }

    #[test]
    fn release_becomes_evidence() {
        let track = |title: &str, kind, recording: Option<&str>| source::Track {
            title: title.to_owned(),
            length: None,
            kind,
            recording: recording.map(|id| ExternalId::new("tin:recording", id)),
        };
        let release = ReleaseCredits {
            edition: ExternalId::new("tin:release", "1"),
            album: None,
            title: "Tin Weather".to_owned(),
            album_title: None,
            version_notes: Vec::new(),
            disambiguation: None,
            artists: vec![contributor("Moss Arcade", None, Some("2"))],
            album_artists: vec![contributor("The Moss Arcade", None, Some("3"))],
            pressing: Pressing::default(),
            tracks: vec![
                track("Side One", TrackKind::Heading, None),
                track("Low Sun", TrackKind::Ordinary, Some("7")),
                track("Film", TrackKind::Data, None),
            ],
            disc_tracks: Vec::new(),
            credits: vec![
                credit(
                    contributor("A. Quill", Some("Ada Quill"), None),
                    source::Scope::Tracks(vec![1]),
                ),
                credit(contributor("Trad.", None, Some("4")), source::Scope::Album),
            ],
            links: Vec::new(),
            details: ritornel_source::Details::default(),
        };
        let id = |scheme: &str, value: &str| Identifier {
            scheme: scheme.to_owned(),
            value: value.to_owned(),
        };
        let person = |id, name: &str, printed: &str| Person {
            id,
            name: name.to_owned(),
            printed: printed.to_owned(),
            placeholder: name == "Trad.",
        };
        let line = |title: &str, heading| Track {
            title: title.to_owned(),
            heading,
        };
        let role = Role {
            name: "Cello".to_owned(),
            qualifiers: vec![Qualifier {
                name: "task".to_owned(),
                value: Some("solo".to_owned()),
            }],
        };
        let expected = Release {
            id: id("tin:release", "1"),
            acts: vec![person(
                Some(id("tin:artist", "3")),
                "The Moss Arcade",
                "The Moss Arcade",
            )],
            tracks: vec![
                line("Side One", true),
                line("Low Sun", false),
                line("Film", false),
            ],
            credits: vec![
                Credit {
                    person: person(None, "Ada Quill", "A. Quill"),
                    class: "player".to_owned(),
                    role: role.clone(),
                    scope: Scope::Tracks(vec![1]),
                },
                Credit {
                    person: person(Some(id("tin:artist", "4")), "Trad.", "Trad."),
                    class: "player".to_owned(),
                    role,
                    scope: Scope::Album,
                },
            ],
        };
        assert_eq!(super::release(&release), expected);
    }
}
