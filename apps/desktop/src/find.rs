//! Where a typed name is in a name found, for the lozenge to show the part
//! typed in the ink and the rest quieter, folding as the server folds (case,
//! accents and punctuation do not count).

use unicode_normalization::UnicodeNormalization;
use unicode_normalization::char::is_combining_mark;
use unicode_segmentation::UnicodeSegmentation;

/// A name cut where what was typed is in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Cut {
    pub before: String,
    pub typed: String,
    pub after: String,
}

/// The Latin letters with no decomposition, as the server reads them.
fn letter(character: char) -> Option<&'static str> {
    Some(match character {
        'ø' => "o",
        'ł' => "l",
        'đ' | 'ð' => "d",
        'ı' => "i",
        'æ' => "ae",
        'œ' => "oe",
        'ß' => "ss",
        'þ' => "th",
        _ => return None,
    })
}

fn latin(character: char) -> bool {
    matches!(character, 'a'..='z' | 'À'..='ɏ' | 'Ḁ'..='ỿ')
}

/// One grapheme cluster with case and accents taken away; a mark on a letter
/// of another script stays.
fn fold(grapheme: &str) -> String {
    let mut folded = String::new();
    let mut is_latin = false;
    let lower: String = grapheme.nfkc().flat_map(char::to_lowercase).collect();
    for each in lower.nfd() {
        if is_combining_mark(each) {
            if !is_latin {
                folded.push(each);
            }
            continue;
        }
        is_latin = latin(each);
        match letter(each) {
            Some(plain) => folded.push_str(plain),
            None => folded.push(each),
        }
    }
    folded.nfc().collect()
}

struct Word {
    /// Where it starts in the name, in bytes.
    start: usize,
    /// The word folded.
    text: String,
    /// For each byte of `text`, where the grapheme it came from ends in the name.
    ends: Vec<usize>,
}

/// The words of `text`, folded: anything that is not a letter or a digit is
/// a space between them. Folding runs per grapheme cluster so base letters and
/// combining marks stay together, while word splitting still follows each
/// folded character to match the server's catalog folding.
fn words(text: &str) -> Vec<Word> {
    let mut found = Vec::new();
    let mut word: Option<Word> = None;
    for (at, grapheme) in text.grapheme_indices(true) {
        let end = at + grapheme.len();
        for each in fold(grapheme).chars() {
            if each.is_alphanumeric() {
                let current = word.get_or_insert_with(|| Word {
                    start: at,
                    text: String::new(),
                    ends: Vec::new(),
                });
                current.text.push(each);
                current
                    .ends
                    .extend(std::iter::repeat_n(end, each.len_utf8()));
            } else if let Some(done) = word.take() {
                found.push(done);
            }
        }
    }
    found.extend(word);
    found
}

/// Where `typed` is in `name`: from the start of a word, its words in turn,
/// the last of them begun. "led z" is in "Led Zeppelin", "beat" in "The
/// Beatles" and "ac dc" in "AC/DC". `None` when it is not there.
pub(crate) fn cut(name: &str, typed: &str) -> Option<Cut> {
    let wanted: Vec<String> = words(typed).into_iter().map(|word| word.text).collect();
    let last_wanted = wanted.last()?;
    let have = words(name);
    for first in 0..=have.len().saturating_sub(wanted.len()) {
        let Some(run) = have.get(first..first + wanted.len()) else {
            break;
        };
        let fits = run
            .iter()
            .zip(&wanted)
            .enumerate()
            .all(|(at, (word, want))| {
                if at == wanted.len() - 1 {
                    word.text.starts_with(want.as_str())
                } else {
                    &word.text == want
                }
            });
        if !fits {
            continue;
        }
        let (Some(first_word), Some(last_word)) = (run.first(), run.last()) else {
            continue;
        };
        let end = *last_word.ends.get(last_wanted.len().checked_sub(1)?)?;
        let start = first_word.start;
        return Some(Cut {
            before: name.get(..start)?.to_owned(),
            typed: name.get(start..end)?.to_owned(),
            after: name.get(end..)?.to_owned(),
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Formats a match as `before[typed]after`.
    fn read(name: &str, typed: &str) -> Option<String> {
        cut(name, typed).map(|cut| format!("{}[{}]{}", cut.before, cut.typed, cut.after))
    }

    #[test]
    fn is_at_the_start_of_a_word_case_not_counting() {
        assert_eq!(
            read("Led Zeppelin", "led z").as_deref(),
            Some("[Led Z]eppelin")
        );
        assert_eq!(read("Radiohead", "r").as_deref(), Some("[R]adiohead"));
        assert_eq!(read("Pink Floyd", "pink ").as_deref(), Some("[Pink] Floyd"));
    }

    #[test]
    fn may_be_past_an_article_the_name_is_filed_without() {
        assert_eq!(
            read("The Beatles", "beat").as_deref(),
            Some("The [Beat]les")
        );
        assert_eq!(
            read("The Beatles", "the b").as_deref(),
            Some("[The B]eatles")
        );
    }

    #[test]
    fn does_not_count_accents_or_punctuation() {
        assert_eq!(
            read("Sigur Rós", "sigur ro").as_deref(),
            Some("[Sigur Ró]s")
        );
        assert_eq!(read("Røyksopp", "royk").as_deref(), Some("[Røyk]sopp"));
        assert_eq!(read("AC/DC", "ac dc").as_deref(), Some("[AC/DC]"));
        assert_eq!(
            read("Guns N’ Roses", "guns n' r").as_deref(),
            Some("[Guns N’ R]oses")
        );
    }

    #[test]
    fn is_in_a_name_filed_another_way_round() {
        assert_eq!(
            read("David Bowie", "bowie").as_deref(),
            Some("David [Bowie]")
        );
    }

    #[test]
    fn is_nowhere_when_the_name_does_not_have_it() {
        assert_eq!(read("Led Zeppelin", "led zx"), None);
        assert_eq!(read("Radiohead", "head"), None);
        assert_eq!(read("Led Zeppelin", " "), None);
    }

    #[test]
    fn finds_a_year() {
        assert_eq!(read("1994", "199").as_deref(), Some("[199]4"));
    }

    #[test]
    fn matches_nfd_and_combining_marks_without_splitting_graphemes() {
        assert_eq!(
            read("Caféine", "cafe\u{0301}ine").as_deref(),
            Some("[Caféine]")
        );
        assert_eq!(
            read("Cafe\u{0301}ine", "cafe").as_deref(),
            Some("[Cafe\u{0301}]ine")
        );
        assert_eq!(read("K\u{0301}am", "kam").as_deref(), Some("[K\u{0301}am]"));
        assert_eq!(
            read("E\u{0301}\u{0308}cho", "echo").as_deref(),
            Some("[E\u{0301}\u{0308}cho]")
        );
        assert_eq!(
            read("がっこう", "か\u{3099}").as_deref(),
            Some("[が]っこう")
        );
    }

    #[test]
    fn splits_words_on_joiners_variation_selectors_and_virama_like_the_server() {
        assert_eq!(
            read("می\u{200C}خواهم", "می خ").as_deref(),
            Some("[می\u{200C}خ]واهم")
        );
        assert_eq!(read("a\u{200D}b", "a b").as_deref(), Some("[a\u{200D}b]"));
        assert_eq!(read("a\u{200D}b", "b").as_deref(), Some("a\u{200D}[b]"));
        assert_eq!(
            read("1\u{FE0F}\u{20E3} Song", "1 s").as_deref(),
            Some("[1\u{FE0F}\u{20E3} S]ong")
        );
        assert_eq!(read("हिन्दी", "द").as_deref(), Some("हि[न्दी]"));
        assert_eq!(read("हिन्दी", "दी").as_deref(), Some("हि[न्दी]"));
    }
}
