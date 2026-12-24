//! Reads a credit's role text: the roles in it, and the class of each.

use std::sync::LazyLock;

use regex_lite::Regex;
use ritornel_source::{Qualifier, Role, class};
use unicode_normalization::char::is_combining_mark;

/// What a role is about, before its class is settled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Producer,
    Writer,
    Player,
    Engineer,
    Design,
    /// None of these: what class it has, if any, is in [`Compiled::class_of`].
    Other,
}

/// The kind of a role: the first whose pattern is found in it, in lower
/// case. A role that none matches is a [`Kind::Player`], as most of what
/// Discogs has no other word for is an instrument.
///
/// This table and the patterns in [`PATTERNS`] decide every class. A change
/// to either raises the reader's version.
const KINDS: [(Kind, &str); 9] = [
    (
        Kind::Other,
        "copyright|publish|attribution|sleeve notes|reissue|public relations|publicity|lighting\
         |camera|^model$|cgi|copyist|concept by|booklet editor|score editor|screenwriter\
         |handwriting|set design|^misc$|^other$|^band$|costume|director of photography\
         |choreograph|luthier|instrument builder|script by|post.?production|adapted by\
         |administrator|merchandis|^advisor$|abridged by|animation|cinematograph|collected by\
         |commissioned by|^assemblage$|^equipment$|footage|gaffer|^grip$|librarian|scenograph\
         |^tuner$|^vj$",
    ),
    (
        Kind::Player,
        r"\brecorder$|concert ?master|chorus ?master|choir ?master|lyricon",
    ),
    (Kind::Engineer, "sound design|tracking|overdub|tape op"),
    (
        Kind::Design,
        "artwork|art direction|art by|design|photo|layout|illustrat|cover|paint|graphic|logo\
         |letter|typograph|drawing|sleeve|package|packaging|collage|image|^art$|calligraph\
         |lithograph|screen printing",
    ),
    (
        Kind::Other,
        "a&r|a & r|manage|liner|booking|legal|coordinat|marketing|executive|supervis|translat\
         |notes|film|video|direct|technician|tech\\b|research|compil|contract|arrang|orchestrat\
         |conductor|thanks|hair|stylist|wardrobe|make-?up|crew|author|creative|consult\
         |representation|promotion|project|personnel|text",
    ),
    (Kind::Producer, "produc"),
    (
        Kind::Engineer,
        "engineer|record|mix|master|lacquer|edit|sound|audio|balance|digital|transfer|assistant\
         |protools|pro tools",
    ),
    (
        Kind::Writer,
        "writ|compos|lyric|songwriter|words|music by|libret",
    ),
    (Kind::Other, "^primary artist$"),
];

/// The other patterns that [`Compiled::class_of`] asks for, in lower case too.
struct Patterns<T> {
    /// Work on one pressing.
    pressing: T,
    /// A detail that says what the role is better than the role does, as in
    /// `Producer [Executive]`.
    telling: T,
    assisting: T,
    mastering: T,
    mixing: T,
    arranging: T,
    business: T,
    /// What an editor's detail says of a book, and what of a recording.
    book: T,
    recorded: T,
}

const PATTERNS: Patterns<&str> = Patterns {
    pressing: "lacquer|\\bcut\\b|re-?master|reissue|transfer|restor|compil|liner notes\
               |sleeve notes|booklet editor|research|pressing|direct metal|\\bplated\\b\
               |curated by|proofread",
    telling: "executive|photo|publicity",
    assisting: "assist|asst|coordinat",
    mastering: "master",
    mixing: "\\bmix|remix",
    arranging: "arrang|orchestrat|conduct",
    business: "manage|booking|legal|a ?& ?r\\b|artists and repertoire|marketing|coordinat\
               |executive|product manager|publicity|public relations|promotion|representation\
               |administrat|crew|technician|\\btech\\b|merchandis|^advisor$|commissioned by\
               |^equipment$|librarian|^tuner$",
    book: "\\bbook( editor| edited by)?$",
    recorded: "audio|music|sound|digital|pro ?tools",
};

/// The table and the patterns, compiled.
struct Compiled {
    kinds: Vec<(Kind, Regex)>,
    patterns: Patterns<Regex>,
}

impl Compiled {
    fn new() -> Result<Self, regex_lite::Error> {
        let kinds = KINDS.iter().map(|(kind, of)| Ok((*kind, Regex::new(of)?)));
        Ok(Self {
            kinds: kinds.collect::<Result<_, regex_lite::Error>>()?,
            patterns: Patterns {
                pressing: Regex::new(PATTERNS.pressing)?,
                telling: Regex::new(PATTERNS.telling)?,
                assisting: Regex::new(PATTERNS.assisting)?,
                mastering: Regex::new(PATTERNS.mastering)?,
                mixing: Regex::new(PATTERNS.mixing)?,
                arranging: Regex::new(PATTERNS.arranging)?,
                business: Regex::new(PATTERNS.business)?,
                book: Regex::new(PATTERNS.book)?,
                recorded: Regex::new(PATTERNS.recorded)?,
            },
        })
    }

    fn kind_of(&self, role: &str) -> Kind {
        let found = self.kinds.iter().find(|(_, of)| of.is_match(role));
        found.map_or(Kind::Player, |(kind, _)| *kind)
    }

    /// The class of a role, given what its brackets say.
    fn class_of(&self, role: &str, detail: &str) -> &'static str {
        let of = &self.patterns;
        let (role, detail) = (matchable(role), matchable(detail));
        let both = format!("{role} {detail}");
        let kind = self.kind_of(&role);
        let edits_book = of.book.is_match(&detail) && !of.recorded.is_match(&detail);
        // An instrument's, a writer's or a designer's detail is not about
        // the pressing.
        let telling_of_pressing = match kind {
            Kind::Player | Kind::Writer | Kind::Design => &role,
            Kind::Producer | Kind::Engineer | Kind::Other => &both,
        };
        if of.pressing.is_match(telling_of_pressing) {
            return class::PRESSING;
        }
        let (role, kind) = if of.telling.is_match(&detail) {
            let kind = self.kind_of(&detail);
            (detail, kind)
        } else {
            (role, kind)
        };
        match kind {
            Kind::Producer if of.assisting.is_match(&both) => class::BUSINESS,
            Kind::Producer => class::PRODUCER,
            Kind::Engineer if of.mastering.is_match(&both) => class::MASTERING,
            Kind::Engineer if of.mixing.is_match(&both) => class::MIXING,
            Kind::Engineer if edits_book && matches!(&*role, "editor" | "edited by") => {
                class::PRESSING
            }
            Kind::Engineer => class::RECORDING,
            Kind::Other if of.arranging.is_match(&role) => class::PLAYER,
            Kind::Other if of.business.is_match(&role) => class::BUSINESS,
            Kind::Other => class::OTHER,
            Kind::Design => class::ARTWORK,
            Kind::Writer => class::WRITER,
            Kind::Player => class::PLAYER,
        }
    }
}

/// Text as the patterns take it: in lower case, by ASCII alone, and with a `_`
/// for any other character that is part of a word. To `regex-lite` a word is
/// ASCII, and `\b` would find a "book" in "ébook".
fn matchable(text: &str) -> String {
    let characters = text.chars().map(|c| match c {
        c if c.is_ascii() => c.to_ascii_lowercase(),
        c if in_word(c) => '_',
        c => c,
    });
    characters.collect()
}

/// Whether a character that is not ASCII is part of a word: a letter or a
/// number of any script. Rust also counts some marks on letters, and letters
/// in a circle or a square.
fn in_word(c: char) -> bool {
    let enclosed = matches!(c, 'Ⓐ'..='ⓩ' | '🄰'..='🅉' | '🅐'..='🅩' | '🅰'..='🆉');
    c.is_alphanumeric() && !is_combining_mark(c) && !enclosed
}

/// `None` only if a pattern above is not one, which the tests would show.
static COMPILED: LazyLock<Option<Compiled>> = LazyLock::new(|| Compiled::new().ok());

/// Each role in a credit's text, such as `Producer, Guitar [Lead, Slide]`,
/// with its class.
pub(crate) fn read(text: &str) -> impl Iterator<Item = (Role, &'static str)> {
    pieces(text).filter_map(|piece| {
        let (name, detail) = match piece.split_once('[') {
            // What is between the first bracket and the last.
            Some((name, rest)) => (name, rest.rsplit_once(']').map_or("", |(detail, _)| detail)),
            None => (piece, ""),
        };
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let compiled = COMPILED.as_ref();
        let class = compiled.map_or(class::OTHER, |of| of.class_of(name, detail));
        let role = Role {
            name: name.to_owned(),
            qualifiers: qualifiers(detail),
        };
        Some((role, class))
    })
}

/// The text between commas that are not inside brackets: those with a `]`
/// after them before any `[`.
fn pieces(text: &str) -> impl Iterator<Item = &str> {
    let mut rest = Some(text);
    std::iter::from_fn(move || {
        let text = rest?;
        let comma = text.match_indices(',').find(|(at, _)| {
            let after = text.get(*at..).unwrap_or_default();
            let bracket = after.find(['[', ']']);
            bracket.is_none_or(|at| after.get(at..=at) != Some("]"))
        });
        let (piece, after) = match comma {
            Some((at, _)) => text.split_at(at),
            None => (text, ""),
        };
        rest = after.strip_prefix(',');
        Some(piece)
    })
}

/// What each bracket after a role says: a role may have several.
fn qualifiers(detail: &str) -> Vec<Qualifier> {
    detail
        .split('[')
        .map(|said| said.trim().trim_end_matches(']').trim())
        .filter(|said| !said.is_empty())
        .map(|said| Qualifier {
            name: said.to_owned(),
            credited_as: None,
            value: None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each role in a text, as its name and qualifiers, with its class.
    fn listed(text: &str) -> Vec<(String, &'static str)> {
        let roles = read(text).map(|(role, class)| {
            let said: Vec<_> = role.qualifiers.into_iter().map(|of| of.name).collect();
            (format!("{}|{}", role.name, said.join("|")), class)
        });
        roles.collect()
    }

    fn class(text: &str) -> &'static str {
        let [(_, class)] = listed(text)[..] else {
            panic!("not one role: {text}");
        };
        class
    }

    #[test]
    fn every_pattern_is_one() {
        Compiled::new().unwrap();
    }

    #[test]
    fn text_is_split_at_commas_outside_brackets() {
        assert_eq!(
            listed("Producer, Guitar [Lead, Slide], Vocals [Backing] , Written-By"),
            [
                ("Producer|".to_owned(), "producer"),
                ("Guitar|Lead, Slide".to_owned(), "player"),
                ("Vocals|Backing".to_owned(), "player"),
                ("Written-By|".to_owned(), "writer"),
            ]
        );
        assert_eq!(
            listed("Guitar [Lead] [Slide]"),
            [("Guitar|Lead|Slide".to_owned(), "player")]
        );
        assert_eq!(listed(""), []);
        assert_eq!(listed(" , [Lead]"), []);
    }

    #[test]
    fn each_class_has_its_roles() {
        for (role, expected) in [
            ("Producer", "producer"),
            ("PRODUCER", "producer"),
            ("Written-By", "writer"),
            ("Lyrics By", "writer"),
            ("Bass", "player"),
            ("Recorder", "player"),
            ("Chorus Master", "player"),
            ("Concert Master", "player"),
            ("Concertmaster", "player"),
            ("Arranged By", "player"),
            ("Conductor", "player"),
            ("Recorded By", "recording"),
            ("Tape Op", "recording"),
            ("Mixed By", "mixing"),
            ("Remix", "mixing"),
            ("Mastered By", "mastering"),
            ("Lacquer Cut By", "pressing"),
            ("Remastered By", "pressing"),
            ("Liner Notes", "pressing"),
            ("Photography By", "artwork"),
            ("Design", "artwork"),
            ("A&R", "business"),
            ("Management", "business"),
            // Discogs's own words for nobody's part in the music.
            ("Other", "other"),
            ("Thanks To", "other"),
            ("Costume Designer", "other"),
            ("Primary Artist", "other"),
        ] {
            assert_eq!(class(role), expected, "{role}");
        }
    }

    /// A copy of `conformance/roles.json` in ritornel/atlas at
    /// 2cb9427ded8677ab6a0c78b641161a9d038784d3, whose `docs/HUB-SPEC.md` has
    /// the same rules in section 13.5: role texts, each with the letter of its
    /// class, or null for none.
    #[test]
    fn classes_are_those_of_the_published_rules() {
        let cases = include_str!("../../../fixtures/discogs/roles.json");
        let cases: Vec<(String, Option<char>)> = serde_json::from_str(cases).unwrap();
        assert_eq!(cases.len(), 78);
        for (text, letter) in cases {
            let expected = match letter {
                Some('p') => class::PRODUCER,
                Some('w') => class::WRITER,
                Some('l') => class::PLAYER,
                Some('r') => class::RECORDING,
                Some('m') => class::MIXING,
                Some('M') => class::MASTERING,
                Some('a') => class::ARTWORK,
                Some('x') => class::PRESSING,
                Some('b') => class::BUSINESS,
                None => class::OTHER,
                Some(letter) => panic!("{text}: {letter}"),
            };
            assert_eq!(self::class(&text), expected, "{text}");
        }
    }

    #[test]
    fn letter_of_any_script_is_part_of_a_word() {
        for (text, expected) in [
            // No book, but the end of another word.
            ("Editor [ébook]", "recording"),
            ("Edited By [本Book]", "recording"),
            ("Editor [²book]", "recording"),
            ("Écutter", "player"),
            ("Écut", "player"),
            ("Éplated", "player"),
            ("Érecorder", "recording"),
            ("Techéno", "player"),
            ("Engineer [Émix]", "recording"),
            ("Film A&Ré", "other"),
            ("Film Étech", "other"),
            // A sign, a mark on a letter and a letter in a circle are none.
            ("Editor [–Book]", "pressing"),
            ("Editor [e\u{301}book]", "pressing"),
            ("Editor [की Book]", "pressing"),
            ("Editor [कीBook]", "pressing"),
            ("Editor [ⒶBook]", "pressing"),
            ("Editor [🅰Book]", "pressing"),
        ] {
            assert_eq!(class(text), expected, "{text}");
        }
    }

    #[test]
    fn unmatched_role_is_a_player() {
        assert_eq!(class("Weather Harp"), "player");
    }

    #[test]
    fn detail_settles_some_classes() {
        for (role, expected) in [
            ("Producer [Executive]", "business"),
            ("Producer [Assistant]", "business"),
            ("Engineer [Mix]", "mixing"),
            ("Engineer [Mastering]", "mastering"),
            ("Engineer [Transfer]", "pressing"),
            ("Other [Photography]", "artwork"),
            // But not of what somebody played, wrote or drew.
            ("Guitar [Transfer]", "player"),
            ("Guitar [Mastering]", "player"),
        ] {
            assert_eq!(class(role), expected, "{role}");
        }
    }
}
