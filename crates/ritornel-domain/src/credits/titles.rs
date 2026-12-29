//! The titles of a track list, and which of the listener's each one is.
//!
//! This is not the comparison of [`identify`](crate::identify). That one asks
//! whether a whole release is an album, with lengths to go by. This one places
//! a credit on a track by its title alone, across editions that spell it
//! differently, so it keeps versions of a song apart and takes near
//! spellings by a stricter measure.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::identify::names::{in_word, letters, without_number};

/// How alike two spellings of a title are.
const NEAR: f64 = 0.8;

/// The words in brackets after a title that make it another version of the
/// song. Of two that start alike, the longer is first.
const VERSIONS: [&str; 16] = [
    "remix",
    "re-mix",
    "mix",
    "live",
    "demo",
    "acoustic",
    "instrumental",
    "session",
    "outtake",
    "rough",
    "dub",
    "alternate",
    "edit",
    "commentary",
    "version",
    "reprise",
];

/// What a name is compared by, or `None` for one without a letter or digit as
/// it is written, such as `_` or `&`, or of which nothing is left in plain form,
/// as of a mark that only changes the letter before it. Those name nobody.
pub(super) fn name_form(name: &str) -> Option<String> {
    let is_letter = |c| c != '_' && in_word(c);
    let says = without_number(name).chars().any(is_letter);
    says.then(|| plain_form(name))
        .filter(|plain| !plain.is_empty())
}

/// A name or title by its letters, digits and underscores.
fn plain_form(name: &str) -> String {
    letters(without_number(name))
}

/// A title in the form that lists are compared in: without a featured artist
/// or notes in brackets, and with the version they name after a `|`, as in
/// `papertides|live`.
pub(super) fn normalise(title: &str) -> String {
    let mut rest = without_featured(title);
    let mut version = None;
    while let Some((before, note)) = last_note(rest) {
        // The first note that names one counts, and they are read backwards.
        version = version_in(note).or(version);
        rest = before;
    }
    let plain = plain_form(rest);
    match version {
        Some(version) => format!("{plain}|{version}"),
        None => plain,
    }
}

/// White space, with the separators that some tags hold.
fn is_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

fn without_featured(title: &str) -> &str {
    let featured = title.char_indices().find(|(at, c)| {
        let after = title.get(at + c.len_utf8()..).unwrap_or_default();
        is_space(*c)
            && ["feat", "ft", "featuring"]
                .iter()
                .any(|word| word_at(after, word).is_some())
    });
    let before = featured.and_then(|(at, _)| title.get(..at));
    before.map_or(title, |before| before.trim_end_matches(is_space))
}

/// A title's last note in brackets and what is before it, if anything is.
fn last_note(title: &str) -> Option<(&str, &str)> {
    let title = title.trim_end_matches(is_space).strip_suffix([')', ']'])?;
    let (before, note) = title.split_at(title.rfind(['(', ')', '[', ']'])?);
    let note = note.strip_prefix(['(', '['])?;
    let before = before.trim_end_matches(is_space);
    (!before.is_empty()).then_some((before, note))
}

/// The version that a note names. A remix is known by the whole note, as an
/// album may have several.
fn version_in(note: &str) -> Option<String> {
    let folded: String = note.chars().map(fold).collect();
    let same_song = ["album", "lp", "original", "explicit", "clean"]
        .iter()
        .flat_map(|of| [format!("{of} version"), format!("{of} mix")])
        .chain(["remaster".to_owned()]);
    if same_song.into_iter().any(|note| folded.contains(&note)) {
        return None;
    }
    let mut before = None;
    for (at, c) in note.char_indices() {
        let starts = in_word(c) && !before.is_some_and(in_word);
        before = Some(c);
        let rest = note.get(at..).filter(|_| starts).unwrap_or_default();
        let found = VERSIONS
            .iter()
            .find_map(|word| Some((*word, word_at(rest, word)?)));
        if let Some((word, spelled)) = found {
            let is_mix = word.ends_with("mix");
            return Some(if is_mix {
                plain_form(note)
            } else {
                spelled.to_lowercase()
            });
        }
    }
    None
}

/// The start of `text`, if it is this word in any case and ends there.
fn word_at<'a>(text: &'a str, word: &str) -> Option<&'a str> {
    let mut rest = text.chars();
    for expected in word.chars() {
        if fold(rest.next()?) != expected {
            return None;
        }
    }
    let after = rest.as_str();
    let ends = !after.starts_with(in_word);
    text.strip_suffix(after).filter(|_| ends)
}

/// A character as it matches one of an English word, one for one.
fn fold(c: char) -> char {
    match c {
        'İ' | 'ı' => 'i',
        'ſ' => 's',
        '\u{212a}' => 'k',
        _ => c.to_ascii_lowercase(),
    }
}

/// How alike two titles are, from 0 to 1, by the blocks of characters they
/// share: the longest one, then the longest on either side of it, and so on
/// (Ratcliff and Obershelp's measure). It is not the same both ways round.
///
/// In a `stored` title of 200 characters or more, those that make up over a
/// hundredth of it only extend a block, and never start one.
pub(super) fn block_likeness(ours: &str, stored: &str) -> f64 {
    let a: Vec<char> = ours.chars().collect();
    let b: Vec<char> = stored.chars().collect();
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let mut times: HashMap<char, usize> = HashMap::new();
    for c in b.iter().filter(|_| b.len() >= 200) {
        *times.entry(*c).or_default() += 1;
    }
    let is_common = |c: &char| times.get(c).is_some_and(|times| *times > b.len() / 100 + 1);
    let shared = shared_blocks(&a, &b, &is_common);
    2.0 * shared as f64 / (a.len() + b.len()) as f64
}

/// How many characters are in the blocks that two texts share.
fn shared_blocks(a: &[char], b: &[char], is_common: &impl Fn(&char) -> bool) -> usize {
    // The longest block: of several, the first in `a`, and then in `b`.
    let (mut start_a, mut start_b, mut length) = (0, 0, 0);
    let mut ending = vec![0; b.len()];
    for (at_a, x) in a.iter().enumerate() {
        let mut before = 0;
        for (at_b, (y, ending)) in b.iter().zip(&mut ending).enumerate() {
            let block = if x == y && !is_common(y) {
                before + 1
            } else {
                0
            };
            before = std::mem::replace(ending, block);
            if block > length {
                (start_a, start_b, length) = (at_a + 1 - block, at_b + 1 - block, block);
            }
        }
    }
    let (left_a, right_a) = a.split_at(start_a);
    let (left_b, right_b) = b.split_at(start_b);
    let backwards = left_a.iter().rev().zip(left_b.iter().rev());
    let more_left = backwards.take_while(|(x, y)| x == y).count();
    let forwards = right_a.iter().zip(right_b).skip(length);
    let more_right = forwards.take_while(|(x, y)| x == y).count();
    if more_left + length + more_right == 0 {
        return 0;
    }
    let (left_a, _) = left_a.split_at(left_a.len() - more_left);
    let (left_b, _) = left_b.split_at(left_b.len() - more_left);
    let (_, right_a) = right_a.split_at(length + more_right);
    let (_, right_b) = right_b.split_at(length + more_right);
    more_left
        + length
        + more_right
        + shared_blocks(left_a, left_b, is_common)
        + shared_blocks(right_a, right_b, is_common)
}

/// The version that a title in its compared form names.
fn version(title: &str) -> &str {
    title.split_once('|').map_or("", |(_, version)| version)
}

/// The titles of one list, each with the place of the listener's title that
/// it is.
pub(super) type Matches = BTreeMap<String, usize>;

/// Which of the listener's titles each title of a stored list is: the same,
/// or else the nearest spelling, or else, in lists of one length, the one in
/// its place. Neither list repeats a title, and each of the listener's is
/// used once. Two versions of a song are never the same.
pub(super) fn match_titles(ours: &[String], stored: &[String]) -> Matches {
    // The listener's titles that are not matched yet, each with its place.
    let ours_at = ours.iter().enumerate();
    let mut free: BTreeMap<&str, usize> = ours_at
        .map(|(place, title)| (title.as_str(), place))
        .collect();
    let mut matches = Matches::new();
    for title in stored {
        if let Some(place) = free.remove(title.as_str()) {
            matches.insert(title.clone(), place);
        }
    }
    for title in stored {
        if matches.contains_key(title) {
            continue;
        }
        let near = free
            .keys()
            .filter(|free| version(free) == version(title))
            .map(|free| (block_likeness(free, title), *free))
            .filter(|(likeness, _)| *likeness >= NEAR)
            .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)));
        if let Some(place) = near.and_then(|(_, near)| free.remove(near)) {
            matches.insert(title.clone(), place);
        }
    }
    if ours.len() == stored.len() {
        for (place, (title, ours)) in stored.iter().zip(ours).enumerate() {
            if !matches.contains_key(title)
                && version(ours) == version(title)
                && free.remove(ours.as_str()).is_some()
            {
                matches.insert(title.clone(), place);
            }
        }
    }
    matches
}

/// These titles in order, each once.
pub(super) fn distinct<'a>(titles: impl IntoIterator<Item = &'a String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let titles = titles.into_iter().filter(|title| seen.insert(*title));
    titles.cloned().collect()
}
