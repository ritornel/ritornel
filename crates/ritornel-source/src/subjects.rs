//! What a service says that an artist is, and where else they are known, so
//! that other services can be asked for pictures of them by ID.

use std::fmt;

use crate::{BoxFuture, Description, Error, ExternalId, Priority};

/// What an artist is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubjectKind {
    /// One person.
    Person,
    /// Several, such as a band, an orchestra or a choir.
    Group,
    /// Stated to be neither, such as a character.
    Other,
    /// Not stated.
    Unknown,
}

impl SubjectKind {
    /// Whether two known kinds contradict each other: one is a person and the
    /// other is a group. Unknown or other kinds never contradict.
    pub fn conflicts_with(self, other: Self) -> bool {
        matches!(
            (self, other),
            (Self::Person, Self::Group) | (Self::Group, Self::Person)
        )
    }
}

/// What an artist is, and their IDs at other services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectLinks {
    /// What they are.
    pub kind: SubjectKind,
    /// The Wikidata item about them, such as `Q42`.
    pub wikidata: Option<String>,
    /// Their number at Discogs.
    pub discogs: Option<String>,
    /// Who is or was in them, where they are a group.
    pub members: Vec<MemberLink>,
}

/// One time that somebody was in a group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemberLink {
    /// Their MusicBrainz ID, in lower case.
    pub mbid: String,
    /// The year that they joined, where it is known.
    pub begin_year: Option<i32>,
    /// The year that they left, where it is known.
    pub end_year: Option<i32>,
    /// Whether they are known to have left.
    pub ended: bool,
    /// Whether they were only a guest or a substitute, or with it on tour.
    pub guest_or_touring: bool,
}

/// A service that says what an artist is, by the ID that it has for them.
pub trait SubjectSource: fmt::Debug + Send + Sync {
    /// What it is, and the limits it keeps to.
    fn description(&self) -> &Description;

    /// Asks what the artist is, and for their IDs at other services. `None` is an
    /// answer: it has no such artist.
    fn links<'a>(
        &'a self,
        artist: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<SubjectLinks>, Error>>;
}

/// The artists that stand for nobody in particular: the special-purpose artists of
/// MusicBrainz's style guide. A change here raises the `reader_version` of
/// `ritornel-musicbrainz`'s credits.
const PLACEHOLDERS: [&str; 12] = [
    "f731ccc4-e22a-43af-a747-64213329e088", // [anonymous]
    "33cf029c-63b0-41a0-9855-be2a3665fb3b", // [data]
    "314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc", // [dialogue]
    "eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61", // [no artist]
    "9be7f096-97ec-4615-8957-8d40b5dcbc41", // [traditional]
    "125ec42a-7229-4250-afc5-e057484327fe", // [unknown]
    "89ad4ac3-39f7-470e-963a-56509c546377", // Various Artists
    "7e84f845-ac16-41fe-9ff8-df12eb32af55", // MusicBrainz Test Artist
    "66ea0139-149f-4a0c-8fbf-5ea9ec4a6e49", // [Disney]
    "a0ef7e1d-44ff-4039-9435-7d5fefdeecc9", // [theatre]
    "90068d37-bae7-4292-be4a-704c145bd616", // [church chimes]
    "80a8851f-444c-4539-892b-ad2a49292aa9", // [language instruction]
];

/// Whether this MusicBrainz ID is that of an artist who stands for nobody in
/// particular, such as Various Artists.
pub fn is_placeholder(artist: &str) -> bool {
    PLACEHOLDERS.contains(&artist)
}

/// Whether text is the ID of a Wikidata item: `Q` and a number. Wikidata itself
/// takes none of more than ten digits.
pub fn is_wikidata_id(text: &str) -> bool {
    text.strip_prefix('Q').is_some_and(|number| {
        !number.starts_with('0')
            && (1..=10).contains(&number.len())
            && number.bytes().all(|byte| byte.is_ascii_digit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subject_kind_conflicts_only_between_person_and_group() {
        assert!(SubjectKind::Person.conflicts_with(SubjectKind::Group));
        assert!(SubjectKind::Group.conflicts_with(SubjectKind::Person));
        for kind in [
            SubjectKind::Person,
            SubjectKind::Group,
            SubjectKind::Other,
            SubjectKind::Unknown,
        ] {
            assert!(!kind.conflicts_with(kind));
            assert!(!kind.conflicts_with(SubjectKind::Unknown));
            assert!(!SubjectKind::Unknown.conflicts_with(kind));
            assert!(!kind.conflicts_with(SubjectKind::Other));
            assert!(!SubjectKind::Other.conflicts_with(kind));
        }
    }

    #[test]
    fn wikidata_id_is_a_q_and_a_number() {
        for id in ["Q1", "Q42", "Q2147483647"] {
            assert!(is_wikidata_id(id), "{id}");
        }
        for text in [
            "",
            "Q",
            "42",
            "q42",
            "Q0",
            "Q042",
            "P18",
            "Q4 2",
            "Q42\n",
            "Q42|Q43",
            "Q４２",
            "Q12345678901",
        ] {
            assert!(!is_wikidata_id(text), "{text}");
        }
    }
}
