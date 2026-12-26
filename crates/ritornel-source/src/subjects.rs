//! What a service says that an artist is, and where else they are known, so
//! that other services can be asked for pictures of them by ID.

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

/// What an artist is, and their IDs at other services.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubjectLinks {
    /// What they are.
    pub kind: SubjectKind,
    /// The Wikidata item about them, such as `Q42`.
    pub wikidata: Option<String>,
    /// Their number at Discogs.
    pub discogs: Option<String>,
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
