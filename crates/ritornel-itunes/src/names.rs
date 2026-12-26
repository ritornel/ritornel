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

/// What Apple ends the title of a record with that is no album, after a dash.
const FORMATS: [&str; 2] = ["EP", "Single"];

/// Whether two names are the same, but for case, accents and punctuation.
pub(crate) fn same_name(one: &str, other: &str) -> bool {
    let one = bare(one);
    !one.is_empty() && one == bare(other)
}

/// Whether two artists have the same name, where one may be written as it is sorted,
/// such as `Quill, Ada`. A name with more commas is a list. It is taken as it is, and so
/// is what it is compared to.
pub(crate) fn same_artist(one: &str, other: &str) -> bool {
    let is_list = |name: &str| name.matches(',').count() > 1;
    if is_list(one) || is_list(other) {
        return same_name(one, other);
    }
    same_name(one, other)
        || match (unsorted(one), unsorted(other)) {
            (Some(one), None) => same_name(&one, other),
            (None, Some(other)) => same_name(one, &other),
            _ => false,
        }
}

/// Whether two titles are the same name, whatever editions the brackets
/// at the end of either name.
pub(crate) fn same_title(one: &str, other: &str) -> bool {
    same_name(without_edition(one), without_edition(other))
}

/// The same, whether either ends in ` - EP` or ` - Single` or not.
pub(crate) fn same_title_of_any_format(one: &str, other: &str) -> bool {
    same_title(one, other) || same_name(without_format(one), without_format(other))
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

/// `Ada Quill` for `Quill, Ada`.
fn unsorted(name: &str) -> Option<String> {
    let (last, first) = name.split_once(',')?;
    let (last, first) = (last.trim(), first.trim());
    let is_sorted = !last.is_empty() && !first.is_empty();
    is_sorted.then(|| format!("{first} {last}"))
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

/// The same without what names a format either, in any order.
fn without_format(title: &str) -> &str {
    let mut title = title.trim();
    while let Some(before) = before_edition(title).or_else(|| before_format(title)) {
        title = before;
    }
    title
}

/// What is before the dash at the end of a title, if a format is after it.
fn before_format(title: &str) -> Option<&str> {
    let (before, format) = title.rsplit_once(['-', '–'])?;
    let is_apart = before.ends_with(char::is_whitespace) && format.starts_with(char::is_whitespace);
    let is_one = FORMATS
        .iter()
        .any(|of| of.eq_ignore_ascii_case(format.trim()));
    let before = before.trim_end();
    (is_apart && is_one && !before.is_empty()).then_some(before)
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

    #[test]
    fn format_after_a_dash_is_no_difference() {
        for title in [
            "Low Tide - EP",
            "Low Tide - Single",
            "Low Tide – ep",
            "Low Tide  -  SINGLE ",
            "Low Tide - EP (Deluxe Edition)",
            "Low Tide (Deluxe Edition) - EP",
            "Low Tide (Deluxe) - EP [Explicit]",
        ] {
            assert!(same_title_of_any_format(title, "Low Tide"), "{title}");
            assert!(same_title_of_any_format("Low Tide", title), "{title}");
            assert!(!same_title(title, "Low Tide"), "{title}");
        }
        // Somebody may have written it into the title.
        assert!(same_title("Low Tide EP", "Low Tide - EP"));
        assert!(same_title_of_any_format("Low Tide EP", "Low Tide - EP"));
    }

    #[test]
    fn title_that_ends_like_a_format_is_whole() {
        for title in [
            "Low Tide - Episode",
            "Low Tide - Singles",
            "Low Tide - Live",
            "Low Tide-EP",
            "Low Tide EP",
            "Low Tide - EP Two",
            "Low Tide (Live) - EP",
        ] {
            assert!(!same_title_of_any_format(title, "Low Tide"), "{title}");
        }
        // All that there is to a title is its title.
        for title in ["- EP", " - Single", "– EP"] {
            assert_eq!(without_format(title), title.trim());
            assert!(!same_title_of_any_format(title, ""), "{title}");
        }
        assert!(!same_title_of_any_format("- EP", "- Single"));
    }

    #[test]
    fn artist_may_be_written_as_sorted() {
        for (one, other) in [
            ("Quill, Ada", "Ada Quill"),
            (" QUILL ,Áda ", "Ada Quill"),
            ("Moss Arcade, The", "The Moss Arcade"),
            ("Quill, Ada", "Quill, Ada"),
            ("Quill, Ada", "Quill Ada"),
        ] {
            assert!(same_artist(one, other), "{one} {other}");
            assert!(same_artist(other, one), "{one} {other}");
        }
        for (one, other) in [
            ("Quill, Ada", "Ada Quills"),
            // Both are written alike, so they are two names.
            ("Quill, Ada", "Ada, Quill"),
            ("Quill, Ada, Wren", "Ada Wren Quill"),
            ("Quill, Ada, Wren", "Wren Ada Quill"),
            ("Quill, Ada, Wren", "Wren, Quill Ada"),
            ("Quill,", "Ada Quill"),
            (", Ada", "Ada Quill"),
            (",", ""),
        ] {
            assert!(!same_artist(one, other), "{one} {other}");
            assert!(!same_artist(other, one), "{one} {other}");
        }
        assert!(!same_title_of_any_format("Tide, Low", "Low Tide"));
    }
}
