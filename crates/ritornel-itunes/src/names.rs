//! Whether two services write the same name.

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;

/// The words by which a bracket names an edition of an album. `version` is not
/// one: an instrumental version is another album, and a deluxe one says so.
const EDITIONS: [&str; 10] = [
    "anniversary",
    "bonus",
    "clean",
    "deluxe",
    "edition",
    "expanded",
    "explicit",
    "reissue",
    "remaster",
    "remastered",
];

/// Whether two names are the same, but for case, accents and punctuation.
pub(crate) fn same_name(one: &str, other: &str) -> bool {
    let one = bare(one);
    !one.is_empty() && one == bare(other)
}

/// Whether two titles are the same name, whatever editions the brackets
/// at the end of either name.
pub(crate) fn same_title(one: &str, other: &str) -> bool {
    same_name(without_edition(one), without_edition(other))
}

/// The letters and digits of a name, in lower case and without accents. One that
/// has none, such as `!!!`, is what it is.
fn bare(name: &str) -> String {
    let lower = name.nfkd().flat_map(char::to_lowercase);
    let bare: String = lower.filter(|char| char.is_alphanumeric()).collect();
    if bare.is_empty() {
        return name.split_whitespace().collect();
    }
    bare
}

/// A title without the brackets at its end that name an edition, as long as
/// something is before them.
fn without_edition(title: &str) -> &str {
    let mut title = title.trim();
    while let Some(before) = before_edition(title) {
        title = before;
    }
    title
}

/// What is before the bracket at the end of a title, if that names an edition.
fn before_edition(title: &str) -> Option<&str> {
    let open = match title.chars().next_back()? {
        ')' => '(',
        ']' => '[',
        _ => return None,
    };
    let (before, note) = title.rsplit_once(open)?;
    let before = before.trim_end();
    // An accent may be a character of its own, inside a word.
    let mut words = note.split(|char| !char::is_alphanumeric(char) && !is_combining_mark(char));
    let names_one = words.any(|word| EDITIONS.contains(&&*bare(word)));
    (names_one && !before.is_empty()).then_some(before)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn case_accents_and_punctuation_are_no_difference() {
        for (one, other) in [
            ("Moss Arcade", "MOSS ARCADE"),
            ("Áda Quíll", "Ada Quill"),
            ("A\u{301}da Quill", "Áda Quill"),
            ("Low-Tide, Pt. 2", "Low Tide Pt 2"),
            ("Don’t Look", "Don't Look"),
            ("Ｔｉｄｅ", "Tide"),
            ("潮の庭", "潮の庭"),
        ] {
            assert!(same_name(one, other), "{one} {other}");
            assert!(same_title(one, other), "{one} {other}");
        }
        for (one, other) in [
            ("Moss Arcade", "Moss Arcades"),
            ("Low Tide", "Low Tide 2"),
            ("Low Tide", ""),
            ("", ""),
            (" ", ""),
        ] {
            assert!(!same_name(one, other), "{one} {other}");
            assert!(!same_title(one, other), "{one} {other}");
        }
    }

    #[test]
    fn name_of_signs_alone_is_the_same_only_as_itself() {
        assert!(same_title("!!!", "!!!"));
        assert!(same_title("+ +", "++"));
        assert!(!same_title("!!!", "???"));
        assert!(!same_title("!!!", "Low Tide"));
    }

    #[test]
    fn last_bracket_that_names_an_edition_is_no_difference() {
        for title in [
            "Low Tide (Deluxe Edition)",
            "Low Tide [2011 Remaster]",
            "Low Tide (Remastered)",
            "Low Tide (10th Anniversary)",
            "Low Tide (Bonus Track Version) ",
            "Low Tide (EXPANDED)",
            "Low Tide (Édition Deluxe)",
            "Low Tide (E\u{301}dition limitée)",
            "Low Tide (Deluxe Edition) [Explicit]",
            "Low Tide [2011 Remaster] (Deluxe) [Clean]",
        ] {
            assert!(same_title(title, "Low Tide"), "{title}");
            assert!(same_title("Low Tide", title), "{title}");
            assert!(same_title("Low Tide (Reissue)", title), "{title}");
            assert!(!same_name(title, "Low Tide"), "{title}");
        }
        for title in [
            "Low Tide (Live)",
            "Low Tide (Instrumental Version)",
            "Low Tide (Deluxe Edition) Two",
            "Low Tide (Deluxe Edition) [Live]",
            "Low Tide (Live) (Deluxe Edition) [Explicit]",
            "Low Tide Deluxe Edition)",
            "Low Tide (Expeditions)",
            "Low (Deluxe) Tide",
        ] {
            assert!(!same_title(title, "Low Tide"), "{title}");
        }
        assert!(same_title("Low Tide (Live) [Deluxe]", "Low Tide (Live)"));
        // All that there is to a title is its title.
        assert!(same_title("(Bonus)", "Bonus"));
        assert!(!same_title("(Bonus)", "(Deluxe)"));
        assert!(same_title("(Bonus) [Deluxe]", "Bonus"));
    }
}
