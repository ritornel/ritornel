//! What two spellings of a name have in common.

use std::collections::BTreeSet;
use std::sync::LazyLock;

use regex_lite::Regex;
use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::{canonical_combining_class, is_combining_mark};

/// A name by its letters and digits alone: without accents, capitals,
/// spaces, a "the" before other words, or the number in brackets that some
/// services tell artists of one name apart by.
pub(crate) fn plain(text: &str) -> String {
    let text = without_number(text).replace('&', "and").replace('$', "s");
    // The iota that some Greek vowels carry is an accent here, and a "&" or
    // "_" that another character stands for is no letter.
    let marked = text.nfkd().filter(|c| *c != '\u{345}');
    let spaced = marked.map(|c| if matches!(c, '&' | '_') { ' ' } else { c });
    letters(&spaced.collect::<String>())
}

/// A name by [`plain`], or by its symbols where it has nothing else, as `!`
/// and `…` do. Only a name of nothing but spaces is empty.
pub(super) fn key(text: &str) -> String {
    let plain = plain(text);
    if !plain.is_empty() {
        return plain;
    }
    let symbols = without_number(text).nfkd();
    symbols.filter(|c| !c.is_whitespace()).collect()
}

/// Whether a name, as [`key`] has it, has no letter or digit.
pub(super) fn is_symbols(key: &str) -> bool {
    !key.chars().any(|c| c != '_' && in_word(c))
}

/// The letters, digits and underscores of a text, without accents, capitals
/// or a "the" before other words, and with "&" as "and".
pub(crate) fn letters(text: &str) -> String {
    let folded: String = text
        .replace('&', "and")
        .nfkd()
        // A mark that is a letter once capitals are set aside.
        .map(|c| if c == '\u{345}' { 'ι' } else { c })
        .flat_map(char::to_lowercase)
        .filter(|c| canonical_combining_class(*c) == 0)
        .collect();
    let folded = folded.replace('ß', "ss").replace('ς', "σ");
    let mut words: Vec<&str> = folded
        .split(|c: char| !in_word(c))
        .filter(|word| !word.is_empty())
        .collect();
    if words.len() > 1 && words.first() == Some(&"the") {
        words.remove(0);
    }
    words.concat()
}

/// Whether a character is part of a word: a letter, a digit or "_".
pub(crate) fn in_word(c: char) -> bool {
    c == '_' || c.is_alphanumeric() && !is_combining_mark(c)
}

/// A name without the number that some services tell artists of one name
/// apart by, as in `Ada Quill (2)`.
pub(crate) fn without_number(name: &str) -> &str {
    let numbered = name.strip_suffix(')').and_then(|name| {
        let (name, number) = name.rsplit_once(" (")?;
        let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
        is_number.then_some(name)
    });
    numbered.unwrap_or(name)
}

/// Whether a name, as [`plain`] has it, says nothing: a tagger writes it for
/// want of one.
pub(super) fn is_placeholder(plain: &str) -> bool {
    is_various(plain)
        || matches!(
            plain,
            "" | "unknownartist"
                | "unknown"
                | "unknownalbum"
                | "unknowntitle"
                | "track"
                | "untitled"
                | "na"
        )
}

/// Whether a name, as [`plain`] has it, stands for many artists.
pub(crate) fn is_various(plain: &str) -> bool {
    matches!(plain, "variousartists" | "various" | "va")
}

/// The notes that [`tidy`] takes off an album's name.
struct Notes {
    /// One in brackets that names a file format or a year.
    format: Regex,
    /// The number of a disc.
    disc: Regex,
}

impl Notes {
    fn new() -> Result<Self, regex_lite::Error> {
        Ok(Self {
            format: Regex::new(concat!(
                r"(?i)[\[({][^\])}]*",
                r"(?:flac|mp3|wav|v0|320|kbps|vinyl|lossless|\b(?:19|20)\d\d\b)",
                r"[^\])}]*[\])}]",
            ))?,
            disc: Regex::new(
                r"(?i)[\s\[(\-,:]*\b(?:disc|disk|cd)\s*(?:\d+|one|two|three)\b[\])]?",
            )?,
        })
    }
}

/// `None` only if a pattern above is not one, which the tests would show.
static NOTES: LazyLock<Option<Notes>> = LazyLock::new(|| Notes::new().ok());

/// An album's name without what taggers add to it: a format or a year in
/// brackets, and the number of a disc.
pub(super) fn tidy(album: &str) -> String {
    let mut name = album.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some(notes) = NOTES.as_ref() {
        name = notes.format.replace_all(&name, " ").into_owned();
        name = notes.disc.replace_all(&name, " ").into_owned();
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    // Symbols are all that such a name is, as in `...!`.
    if is_symbols(&key(&name)) {
        return name;
    }
    // At its start they may be a name too, as in `... (Deluxe)`.
    name.trim_end_matches([' ', '-', '_', '.']).to_owned()
}

/// A name without a note in brackets at its end, unless that is all of it.
pub(super) fn without_note(name: &str) -> &str {
    let brackets = ['(', ')', '[', ']'];
    let cut = name
        .trim_end()
        .strip_suffix([')', ']'])
        .and_then(|name| Some(name.split_at(name.rfind(brackets)?)))
        .filter(|(_, note)| note.starts_with(['(', '[']))
        .map(|(name, _)| name.trim())
        .filter(|name| !name.is_empty());
    cut.unwrap_or(name)
}

/// The kinds of version that a name says in words: a live record, say.
pub(super) fn versions(name: &str) -> BTreeSet<&'static str> {
    let name = name.to_lowercase();
    name.split(|c: char| !c.is_alphanumeric())
        .filter_map(version)
        .collect()
}

pub(super) fn version(word: &str) -> Option<&'static str> {
    match word {
        "live" | "concert" | "session" | "sessions" => Some("live"),
        "acoustic" | "acoustics" | "unplugged" => Some("acoustic"),
        "demo" | "demos" => Some("demo"),
        "remix" | "remixes" | "remixed" => Some("remix"),
        "karaoke" | "tribute" => Some("karaoke"),
        "instrumental" | "instrumentals" => Some("instrumental"),
        "acapella" | "acappella" | "cappella" => Some("a cappella"),
        _ => None,
    }
}

/// How alike two texts are, from 0 to 1: twice what they have in common, in
/// order, for the length of both.
pub(super) fn likeness(a: &str, b: &str) -> f64 {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let both = a.len() + b.len();
    if both == 0 {
        return 1.0;
    }
    2.0 * in_order(&a, &b, |a, b| a == b) as f64 / both as f64
}

/// How many of `ours` have one of `theirs` that is the same, with both kept
/// in order.
pub(super) fn in_order<A, B>(ours: &[A], theirs: &[B], same: impl Fn(&A, &B) -> bool) -> usize {
    // The best so far with each of `theirs` as the last.
    let mut best = vec![0; theirs.len()];
    for a in ours {
        let (mut before, mut left) = (0, 0);
        for (best, b) in best.iter_mut().zip(theirs) {
            let above = *best;
            let paired = before + usize::from(same(a, b));
            *best = above.max(left).max(paired);
            (before, left) = (above, *best);
        }
    }
    best.last().copied().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_names_keep_letters_and_digits() {
        for (name, expected) in [
            ("The Glass Orchard", "glassorchard"),
            ("The", "the"),
            ("Moss & Fern", "mossandfern"),
            ("Élan Müßig", "elanmussig"),
            ("Thérèse Low", "thereselow"),
            ("Kestrel (2)", "kestrel"),
            ("Kestrel (Two)", "kestreltwo"),
            ("Ca$h_Crop!", "cashcrop"),
            ("ΟΔΟΣ", "οδοσ"),
            ("… – ?", ""),
        ] {
            assert_eq!(plain(name), expected, "{name}");
        }
    }

    #[test]
    fn names_of_symbols_alone_keep_them() {
        for (name, expected) in [
            ("!", "!"),
            (" ? ! ", "?!"),
            ("…", "..."),
            ("! (2)", "!"),
            ("Relay!", "relay"),
            ("", ""),
            (" \t", ""),
        ] {
            assert_eq!(key(name), expected, "{name}");
            assert_eq!(is_symbols(&key(name)), name != "Relay!", "{name}");
        }
    }

    #[test]
    fn album_names_are_tidied() {
        Notes::new().unwrap();
        for (name, expected) in [
            ("Tin Weather", "Tin Weather"),
            ("Tin Weather [FLAC 24-96]", "Tin Weather"),
            ("Tin Weather (1987 Reissue)", "Tin Weather"),
            ("Tin Weather (Deluxe)", "Tin Weather (Deluxe)"),
            ("Tin Weather (Disc 2)", "Tin Weather"),
            ("Tin  Weather - CD1", "Tin Weather"),
            ("Tin Weather, Disk Two", "Tin Weather"),
            ("Tin Weather Discography", "Tin Weather Discography"),
            ("Tin Weather (Deluxe) - CD1", "Tin Weather (Deluxe)"),
            ("... [FLAC]", "..."),
            ("...!", "...!"),
            ("!...", "!..."),
            ("... (Deluxe)", "... (Deluxe)"),
            ("... (Deluxe) - [FLAC]", "... (Deluxe)"),
            ("[FLAC]", ""),
        ] {
            assert_eq!(tidy(name), expected, "{name}");
        }
    }

    #[test]
    fn last_note_is_taken_off() {
        for (name, expected) in [
            ("Tin Weather (Deluxe) ", "Tin Weather"),
            ("Tin Weather (Deluxe) [Remaster]", "Tin Weather (Deluxe)"),
            ("Tin (Weather) Vane", "Tin (Weather) Vane"),
            ("... (Deluxe)", "..."),
            ("(Untitled)", "(Untitled)"),
            ("Tin Weather)", "Tin Weather)"),
        ] {
            assert_eq!(without_note(name), expected, "{name}");
        }
    }

    #[test]
    fn versions_are_whole_words() {
        let found = |name| versions(name).into_iter().collect::<Vec<_>>();
        assert_eq!(found("Tin Weather (Live)"), ["live"]);
        assert_eq!(found("Tin_Weather_(Live_at_Harbour)"), ["live"]);
        assert_eq!(found("Unplugged Demos"), ["acoustic", "demo"]);
        assert_eq!(found("REMIXED: a Tribute"), ["karaoke", "remix"]);
        assert_eq!(found("Tin Weather (Instrumentals)"), ["instrumental"]);
        for word in ["A Cappella", "Acapella", "Acappella"] {
            assert_eq!(found(word), ["a cappella"], "{word}");
        }
        for word in ["remix", "Remixes", "remixed"] {
            assert_eq!(found(word), ["remix"], "{word}");
        }
        assert_eq!(found("Alive in Demolition, Delivered"), [""; 0]);
    }

    #[test]
    fn likeness_is_twice_the_common_part() {
        for (a, b, expected) in [
            ("", "", 1.0),
            ("tin", "", 0.0),
            ("tin", "tin", 1.0),
            ("tide", "diet", 0.5),
            ("weather", "wether", 12.0 / 13.0),
        ] {
            assert_eq!(likeness(a, b), expected, "{a} {b}");
        }
    }
}
