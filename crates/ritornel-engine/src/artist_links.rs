//! What MusicBrainz says that an artist is and links to, as `library.db` stores it: a
//! document about their ID, beside those about releases.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_catalog::artwork_store::{ARTIST, DISCOGS_ARTIST, PersonId, StoredLinks};
use ritornel_domain::credits::{BandLineup, BandMember, Verified};
use ritornel_domain::identify::Identifier;
use ritornel_source::{MemberLink, SubjectKind, SubjectLinks};
use serde::{Deserialize, Serialize};

use crate::credit_sources::{Document, Said, Subject, external};
use crate::{Error, LibraryStore};

/// The version of this form. The one before it has no members, and is read still: what a
/// group links to stands until it is [asked for again](needs_lineup_refresh).
const FORMAT: u32 = 2;

#[derive(Serialize, Deserialize)]
struct Links {
    format: u32,
    kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wikidata: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discogs: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    members: Vec<Member>,
}

/// One time that somebody was in a group.
#[derive(PartialEq, Serialize, Deserialize)]
struct Member {
    mbid: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    begin: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    end: Option<i32>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ended: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    guest: bool,
}

#[derive(PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Person,
    Group,
    Other,
    Unknown,
}

fn read(body: &str) -> Option<Links> {
    let links: Links = serde_json::from_str(body).ok()?;
    (1..=FORMAT).contains(&links.format).then_some(links)
}

/// Whether an album's credits go by both of these alike: by what the artist is, who belongs
/// to them and who they are at Discogs. What cannot be read says nothing of them.
fn is_same_to_credits(before: &str, after: &str) -> bool {
    let said = |body| {
        let links = read(body).map(|of| (of.kind, of.members, of.discogs));
        links.unwrap_or((Kind::Unknown, Vec::new(), None))
    };
    said(before) == said(after)
}

/// Whether this is of a group, and from before its members were kept. Nobody else has any,
/// so nobody else is asked about again.
pub fn needs_lineup_refresh(stored: &StoredLinks) -> bool {
    let is_older = |of: Links| of.format < FORMAT && matches!(of.kind, Kind::Group);
    read(&stored.body).is_some_and(is_older)
}

/// What is stored, if this version can read it.
pub fn links_in(stored: &StoredLinks) -> Option<SubjectLinks> {
    let links = read(&stored.body)?;
    let members = links.members.into_iter().map(|of| MemberLink {
        mbid: of.mbid,
        begin_year: of.begin,
        end_year: of.end,
        ended: of.ended,
        guest_or_touring: of.guest,
    });
    Some(SubjectLinks {
        kind: match links.kind {
            Kind::Person => SubjectKind::Person,
            Kind::Group => SubjectKind::Group,
            Kind::Other => SubjectKind::Other,
            Kind::Unknown => SubjectKind::Unknown,
        },
        wikidata: links.wikidata,
        discogs: links.discogs,
        members: members.collect(),
    })
}

/// Whether somebody credited may have a portrait, by what is stored of them: not one who
/// is neither a person nor a group.
pub fn may_have_portrait(stored: &StoredLinks) -> bool {
    links_in(stored).is_none_or(|links| links.kind != SubjectKind::Other)
}

/// The same as an album's credits go by it, for artists by their MusicBrainz ID. Those of
/// whom it says nothing that they go by are left out.
pub fn verified_in(stored: &BTreeMap<String, StoredLinks>) -> Vec<Verified> {
    let verified = stored.iter().filter_map(|(mbid, stored)| {
        let links = links_in(stored)?;
        let is_group = links.kind == SubjectKind::Group;
        let id = |scheme: &str, value: String| Identifier {
            scheme: scheme.to_owned(),
            value,
        };
        let at_discogs = links.discogs.map(|number| id(DISCOGS_ARTIST, number));
        (is_group || at_discogs.is_some()).then(|| Verified {
            id: id(ARTIST, mbid.clone()),
            links: at_discogs.into_iter().collect(),
            is_group,
        })
    });
    verified.collect()
}

/// Whose album it is that these artists made, by what is stored of them and of its people.
/// One of whom it is not known what they are is neither a person nor a band here.
pub fn lineup_of(
    album_artists: &BTreeSet<&str>,
    release_year: Option<i32>,
    stored: &BTreeMap<String, StoredLinks>,
) -> BandLineup {
    let id = |mbid: String| Identifier {
        scheme: ARTIST.to_owned(),
        value: mbid,
    };
    let kind_of = |mbid: &str| links_in(stored.get(mbid)?).map(|links| links.kind);
    let mut lineup = BandLineup {
        release_year,
        ..BandLineup::default()
    };
    for mbid in album_artists {
        let Some(links) = stored.get(*mbid).and_then(links_in) else {
            continue;
        };
        match links.kind {
            SubjectKind::Person => {
                lineup.solo_artists.insert(id((*mbid).to_owned()));
            }
            SubjectKind::Group => {
                let members = links.members.into_iter();
                // One that is no person by what is said of them alone is no member.
                let people = members.filter(|of| {
                    let kind = kind_of(&of.mbid);
                    !matches!(kind, Some(SubjectKind::Group | SubjectKind::Other))
                });
                lineup.members.extend(people.map(|of| BandMember {
                    id: id(of.mbid),
                    begin_year: of.begin_year,
                    end_year: of.end_year,
                    ended: of.ended,
                    guest_or_touring: of.guest_or_touring,
                }));
            }
            SubjectKind::Other | SubjectKind::Unknown => {}
        }
    }
    lineup
}

/// The MusicBrainz IDs of those who belong or belonged to a group, in its stored document.
pub(crate) fn members_in(body: &str) -> Vec<String> {
    let members = read(body).into_iter().flat_map(|links| links.members);
    let members = members.filter(|of| !of.guest);
    members.map(|of| of.mbid).collect()
}

/// The verified Discogs artist number in a stored artist-links document, if any.
pub(crate) fn discogs_id_in(body: &str) -> Option<u64> {
    let value = read(body)?.discogs?;
    let is_digits = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    value.parse().ok().filter(|id| *id > 0 && is_digits)
}

/// Stores what `source` said of an artist, in place of what it said before. One that it
/// does not have is stored as one of whom nothing is known. One who is neither a person
/// nor a group loses the portrait that they have as somebody credited. Clients are told
/// where credits may read another way by it.
pub fn store_links(
    library: &LibraryStore,
    source: &str,
    artist: Identifier,
    links: Option<SubjectLinks>,
) -> Result<(), Error> {
    let links = links.unwrap_or(SubjectLinks {
        kind: SubjectKind::Unknown,
        wikidata: None,
        discogs: None,
        members: Vec::new(),
    });
    let person = external(&artist).mbid_of(ARTIST);
    let person = person.filter(|_| links.kind == SubjectKind::Other);
    let hides = person.and_then(|mbid| mbid.parse().ok());
    let members = links.members.into_iter().map(|of| Member {
        mbid: of.mbid,
        begin: of.begin_year,
        end: of.end_year,
        ended: of.ended,
        guest: of.guest_or_touring,
    });
    let body = serde_json::to_string(&Links {
        format: FORMAT,
        kind: match links.kind {
            SubjectKind::Person => Kind::Person,
            SubjectKind::Group => Kind::Group,
            SubjectKind::Other => Kind::Other,
            SubjectKind::Unknown => Kind::Unknown,
        },
        wikidata: links.wikidata,
        discogs: links.discogs,
        members: members.collect(),
    })?;
    let document = Document {
        of: Subject {
            source: source.to_owned(),
            id: artist,
        },
        snapshot: None,
        version: FORMAT,
        said: Said::Found(body),
    };
    let hides = hides.map(PersonId::MusicBrainz);
    library.store_artist_document(document, hides, is_same_to_credits)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(body: &str) -> StoredLinks {
        StoredLinks {
            body: body.to_owned(),
            asked_at_ms: 1,
        }
    }

    const BAND: &str = r#"{"format":2,"kind":"group","discogs":"72","members":[
        {"mbid":"a","begin":1980},{"mbid":"b","begin":1970,"end":1979,"ended":true},
        {"mbid":"c","guest":true},{"mbid":"d"}]}"#;

    #[test]
    fn older_form_is_read_without_members() {
        let of = stored(r#"{"format":1,"kind":"group","wikidata":"Q42","discogs":"72"}"#);
        let links = links_in(&of).unwrap();
        assert_eq!(links.kind, SubjectKind::Group);
        assert_eq!(links.wikidata.as_deref(), Some("Q42"));
        assert_eq!(
            (links.discogs.as_deref(), links.members),
            (Some("72"), vec![])
        );
        assert_eq!(discogs_id_in(&of.body), Some(72));
        for format in [0, 3] {
            let of = stored(&format!(r#"{{"format":{format},"kind":"group"}}"#));
            assert_eq!(links_in(&of), None, "{format}");
            assert!(!needs_lineup_refresh(&of), "{format}");
        }
    }

    #[test]
    fn credits_go_by_the_lineup_and_not_by_a_picture() {
        let bare = r#"{"format":2,"kind":"group"}"#;
        for (before, after, is_same) in [
            (BAND, BAND, true),
            ("", r#"{"format":2,"kind":"unknown"}"#, true),
            (
                bare,
                r#"{"format":2,"kind":"group","wikidata":"Q42"}"#,
                true,
            ),
            (r#"{"format":1,"kind":"group"}"#, bare, true),
            ("", bare, false),
            (bare, BAND, false),
            (bare, r#"{"format":2,"kind":"person"}"#, false),
            (bare, r#"{"format":2,"kind":"group","discogs":"72"}"#, false),
        ] {
            assert_eq!(is_same_to_credits(before, after), is_same, "{after}");
        }
    }

    #[test]
    fn only_an_older_group_is_asked_about_again() {
        for (format, kind, is_due) in [
            (1, "group", true),
            (1, "person", false),
            (1, "other", false),
            (1, "unknown", false),
            (2, "group", false),
        ] {
            let of = stored(&format!(r#"{{"format":{format},"kind":"{kind}"}}"#));
            assert_eq!(needs_lineup_refresh(&of), is_due, "{format} {kind}");
        }
    }

    #[test]
    fn members_are_read_with_their_years() {
        let members = links_in(&stored(BAND)).unwrap().members;
        let read = members.iter().map(|of| {
            let years = (of.begin_year, of.end_year);
            (&*of.mbid, years, of.ended, of.guest_or_touring)
        });
        let expected = [
            ("a", (Some(1980), None), false, false),
            ("b", (Some(1970), Some(1979)), true, false),
            ("c", (None, None), false, true),
            ("d", (None, None), false, false),
        ];
        assert_eq!(read.collect::<Vec<_>>(), expected);
        assert_eq!(members_in(BAND), ["a", "b", "d"]);
    }

    #[test]
    fn lineup_has_the_people_of_each_album_artist() {
        let stored = BTreeMap::from(
            [
                ("band", BAND),
                ("solo", r#"{"format":1,"kind":"person"}"#),
                ("vague", r#"{"format":1,"kind":"unknown"}"#),
                // A group within the band is none of its people.
                ("d", r#"{"format":1,"kind":"group"}"#),
            ]
            .map(|(mbid, body)| (mbid.to_owned(), stored(body))),
        );
        let by = |artists: &[&str]| {
            let artists = artists.iter().copied().collect();
            let lineup = lineup_of(&artists, Some(1987), &stored);
            let solo = lineup.solo_artists.into_iter().map(|of| of.value);
            let members = lineup.members.into_iter().map(|of| of.id.value);
            (solo.collect::<Vec<_>>(), members.collect::<Vec<_>>())
        };
        let (solo, members) = by(&["band", "solo", "vague", "never asked"]);
        assert_eq!(
            (solo, members.join(" ")),
            (vec!["solo".to_owned()], "a b c".to_owned())
        );
        assert_eq!(by(&["vague"]), (vec![], vec![]));
    }

    /// The band's reply gives no type for them, and their own document comes later.
    #[test]
    fn member_who_turns_out_to_be_nobody_leaves_the_lineup() {
        let band = r#"{"format":2,"kind":"group","members":[{"mbid":"mascot","begin":1980}]}"#;
        let mut documents = BTreeMap::from([("band".to_owned(), stored(band))]);
        for (own, is_member) in [
            (None, true),
            (Some("unknown"), true),
            (Some("person"), true),
            (Some("other"), false),
        ] {
            if let Some(kind) = own {
                let own = stored(&format!(r#"{{"format":2,"kind":"{kind}"}}"#));
                documents.insert("mascot".to_owned(), own);
            }
            let lineup = lineup_of(&["band"].into(), Some(1987), &documents);
            assert_eq!(!lineup.members.is_empty(), is_member, "{own:?}");
        }
    }
}
