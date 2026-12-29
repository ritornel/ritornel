//! What MusicBrainz says that an artist is and links to, as `library.db` stores it: a
//! document about their ID, beside those about releases.

use std::collections::BTreeMap;

use ritornel_catalog::artwork_store::{ARTIST, DISCOGS_ARTIST, PersonId, StoredLinks};
use ritornel_domain::credits::Verified;
use ritornel_domain::identify::Identifier;
use ritornel_source::{SubjectKind, SubjectLinks};
use serde::{Deserialize, Serialize};

use crate::credit_sources::{Document, Said, Subject, external};
use crate::{Error, LibraryStore};

/// The version of this form. What another wrote is asked for again.
const FORMAT: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Links {
    format: u32,
    kind: Kind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    wikidata: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discogs: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Person,
    Group,
    Other,
    Unknown,
}

/// What is stored, if this version can read it.
pub fn links_in(stored: &StoredLinks) -> Option<SubjectLinks> {
    let links: Links = serde_json::from_str(&stored.body).ok()?;
    (links.format == FORMAT).then_some(SubjectLinks {
        kind: match links.kind {
            Kind::Person => SubjectKind::Person,
            Kind::Group => SubjectKind::Group,
            Kind::Other => SubjectKind::Other,
            Kind::Unknown => SubjectKind::Unknown,
        },
        wikidata: links.wikidata,
        discogs: links.discogs,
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

/// The verified Discogs artist number in a stored artist-links document, if any.
pub(crate) fn discogs_id_in(body: &str) -> Option<u64> {
    let links: Links = serde_json::from_str(body).ok()?;
    let value = (links.format == FORMAT).then_some(links.discogs)??;
    let is_digits = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    value.parse().ok().filter(|id| *id > 0 && is_digits)
}

/// Stores what `source` said of an artist, in place of what it said before. One that it
/// does not have is stored as one of whom nothing is known. One who is neither a person
/// nor a group loses the portrait that they have as somebody credited.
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
    });
    let person = external(&artist).mbid_of(ARTIST);
    let person = person.filter(|_| links.kind == SubjectKind::Other);
    let hides = person.and_then(|mbid| mbid.parse().ok());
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
    library.store_artist_document(document, hides.map(PersonId::MusicBrainz))
}
