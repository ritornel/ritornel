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

/// A title as lists compare it.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Title {
    /// By [`normalise`].
    pub(super) plain: String,
    /// All of it in plain letters, with its notes.
    pub(super) full: String,
}

impl Title {
    pub(super) fn new(title: &str) -> Self {
        Self {
            plain: normalise(title),
            full: letters(title),
        }
    }
}

/// The listener's tracks that are not matched yet, by place.
type Free<'a> = BTreeMap<usize, &'a Title>;

/// Which of the listener's tracks each line of a stored list is, by place: the
/// one with the same title, or else the nearest spelling, or else, in lists of
/// one length, the one in its place, where neither title is another one elsewhere.
/// Two versions of a song are never the same.
///
/// Each track is one line, so the second of a title is the second there, unless a
/// whole title that both lists have as often tells them apart. Only where the
/// lists have a title in different numbers may a line be several tracks, or a
/// track several lines: those of the same whole title, or else all that share
/// the plain one.
///
/// It also says whether the lists are the same: every track is one line, and
/// every line one track.
pub(super) fn match_titles(ours: &[Title], stored: &[Title]) -> (Vec<BTreeSet<usize>>, bool) {
    // How often each whole title is in either list.
    let mut times: BTreeMap<&Title, (usize, usize)> = BTreeMap::new();
    for title in ours {
        times.entry(title).or_default().0 += 1;
    }
    for title in stored {
        times.entry(title).or_default().1 += 1;
    }
    times.retain(|_, (ours, stored)| ours == stored);
    let is_even = |title: &Title| times.contains_key(title);
    let mut free: Free = ours.iter().enumerate().collect();
    let mut found: Vec<Option<usize>> = vec![None; stored.len()];
    let mut take = |pick: &dyn Fn(&Free, usize, &Title) -> Option<usize>| {
        for (line, (title, found)) in stored.iter().zip(&mut found).enumerate() {
            if found.is_none() {
                *found = pick(&free, line, title);
                found.and_then(|place| free.remove(&place));
            }
        }
    };
    let first = |free: &Free, is: &dyn Fn(&Title) -> bool| {
        free.iter().find(|(_, of)| is(of)).map(|(place, _)| *place)
    };
    take(&|free, _, title| is_even(title).then(|| first(free, &|of| of == title))?);
    take(&|free, _, title| first(free, &|of| of.plain == title.plain));
    take(&|free, _, title| {
        let near = free
            .iter()
            .filter(|(_, of)| version(&of.plain) == version(&title.plain))
            .map(|(place, of)| (block_likeness(&of.plain, &title.plain), &of.plain, *place))
            .filter(|(likeness, ..)| *likeness >= NEAR)
            .max_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(b.1)).then(b.2.cmp(&a.2)));
        near.map(|(.., place)| place)
    });
    if ours.len() == stored.len() {
        // A title is one other title at most: what is left of one that is matched
        // is only there more often.
        let pairs = stored.iter().zip(&found);
        let pairs = pairs.filter_map(|(of, at)| Some((&of.plain, &ours.get((*at)?)?.plain)));
        let mut pairs: BTreeSet<(&String, &String)> = pairs.collect();
        for (line, (title, found)) in stored.iter().zip(&mut found).enumerate() {
            let Some(of) = free.get(&line).filter(|_| found.is_none()) else {
                continue;
            };
            let pair = (&title.plain, &of.plain);
            let mut others = pairs.iter();
            if version(pair.0) == version(pair.1)
                && others.all(|other| (other.0 == pair.0) == (other.1 == pair.1))
            {
                pairs.insert(pair);
                free.remove(&line);
                *found = Some(line);
            }
        }
    }

    let all = free.is_empty() && found.iter().all(Option::is_some);
    let lines = stored.iter().zip(&found);
    let left = lines.filter(|(_, found)| found.is_none());
    let left = left.map(|(title, _)| title).chain(free.into_values());
    let uneven: BTreeSet<&str> = left.map(|of| of.plain.as_str()).collect();
    let lines = stored.iter().zip(&found).map(|(title, found)| {
        let mut places: BTreeSet<usize> = found.iter().copied().collect();
        if uneven.contains(title.plain.as_str()) {
            // Only its whole title can say which track a line is here.
            let is_even = is_even(title);
            if !is_even {
                places.clear();
            }
            let alike = ours.iter().enumerate().filter(|(_, of)| {
                !is_even && *of == title || of.plain == title.plain && !stored.contains(of)
            });
            places.extend(alike.map(|(place, _)| place));
        }
        places
    });
    (lines.collect(), all)
}
