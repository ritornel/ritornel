//! What MusicBrainz says that an artist is and links to, as `library.db` stores it: a
//! document about their ID, beside those about releases.

use ritornel_catalog::artwork_store::StoredLinks;
use ritornel_domain::identify::Identifier;
use ritornel_source::{SubjectKind, SubjectLinks};
use serde::{Deserialize, Serialize};

use crate::credit_sources::{Document, Said, Subject};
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

/// Stores what `source` said of an artist, in place of what it said before. One that it
/// does not have is stored as one of whom nothing is known.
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
    library.store_credit_documents(vec![document], |_| true)
}
