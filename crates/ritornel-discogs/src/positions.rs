//! Reads which lines of a track list a credit is for, from text such as
//! `A1 to A4, B2`.

/// The positions of a track list's lines, as [`plain`] makes them.
pub(crate) struct Positions(Vec<String>);

impl Positions {
    pub(crate) fn new<'a>(positions: impl IntoIterator<Item = &'a str>) -> Self {
        Self(positions.into_iter().map(plain).collect())
    }

    /// The places of the lines that `text` names, in order and from 0. Commas
    /// or the word `and` are between its elements. What cannot be read in it
    /// is left out, and may be all of it.
    pub(crate) fn read(&self, text: &str) -> Vec<usize> {
        let mut places = Vec::new();
        for element in text.split(',') {
            let words: Vec<&str> = element.split_whitespace().collect();
            for element in words.split(|word| word.eq_ignore_ascii_case("and")) {
                places.extend(self.element(element));
            }
        }
        places.sort_unstable();
        places.dedup();
        places
    }

    /// One position or range, by its words.
    fn element(&self, words: &[&str]) -> Vec<usize> {
        if let [word, rest @ ..] = words
            && let Some(line) = word.strip_prefix('#')
        {
            let line = self.numbered(line).filter(|_| rest.is_empty());
            return line.into_iter().collect();
        }
        let mut ends = words.split(|word| word.eq_ignore_ascii_case("to"));
        match (ends.next(), ends.next(), ends.next()) {
            (Some(only), None, _) => {
                let only = plain(&only.concat());
                let named = self.named(&only);
                if named.is_empty() {
                    self.hyphenated(&only)
                } else {
                    named
                }
            }
            (Some(first), Some(last), None) => self
                .between(&plain(&first.concat()), &plain(&last.concat()))
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// `#3` is the third line, whatever its position.
    fn numbered(&self, line: &str) -> Option<usize> {
        let digits = !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit());
        let place = line.parse::<usize>().ok()?.checked_sub(1)?;
        (digits && place < self.0.len()).then_some(place)
    }

    /// A range written `A1-A4`, at the first hyphen with the position of a
    /// line either side. A side or a disc is no end of one: `1-3` may as well
    /// be a track that is not there.
    fn hyphenated(&self, range: &str) -> Vec<usize> {
        let ends = range.match_indices('-').find_map(|(at, _)| {
            let ends = (range.get(..at)?, range.get(at + 1..)?);
            let is_line = |end| !self.at(end).is_empty();
            (is_line(ends.0) && is_line(ends.1)).then_some(ends)
        });
        ends.and_then(|(first, last)| self.between(first, last))
            .unwrap_or_default()
    }

    /// Every line from the first that either end names to the last, if both
    /// name one. A position that several lines have does not say which of
    /// them the range ends at.
    fn between(&self, first: &str, last: &str) -> Option<Vec<usize>> {
        if self.at(first).len() > 1 || self.at(last).len() > 1 {
            return None;
        }
        let (first, last) = (self.named(first), self.named(last));
        if first.is_empty() || last.is_empty() {
            return None;
        }
        let ends = first.iter().chain(&last);
        let (from, to) = (ends.clone().min()?, ends.max()?);
        Some((*from..=*to).collect())
    }

    /// The lines with a position that this holds for.
    fn having(&self, has: impl Fn(&str) -> bool) -> Vec<usize> {
        let lines = self.0.iter().enumerate().filter(|(_, line)| has(line));
        lines.map(|(place, _)| place).collect()
    }

    /// The lines with this very position.
    fn at(&self, position: &str) -> Vec<usize> {
        self.having(|line| line == position)
    }

    /// The lines with this position; or else, for a side such as `A`, those
    /// on it, such as `A1` or `A-I`; or else, for a track such as `14`, its parts, such as `14a`
    /// and `14-1`.
    fn named(&self, position: &str) -> Vec<usize> {
        if position.is_empty() {
            return Vec::new();
        }
        let exact = self.at(position);
        if !exact.is_empty() {
            return exact;
        }
        let side = position.strip_prefix("side").unwrap_or(position);
        if let [letter] = side.as_bytes()
            && letter.is_ascii_alphabetic()
        {
            let on_side = self.having(|line| {
                let number = line.strip_prefix(side);
                number.is_some_and(|number| number.starts_with(|c| c == '-' || is_digit(c)))
            });
            if !on_side.is_empty() {
                return on_side;
            }
        }
        if !position.ends_with(is_digit) {
            return Vec::new();
        }
        self.having(|line| {
            let part = line.strip_prefix(position);
            part.is_some_and(|part| part.starts_with(|c: char| c == '-' || c.is_alphabetic()))
        })
    }
}

/// Whether a character counts tracks: a digit, raised or not, and no other
/// number, such as `Ⅳ` or `½`.
fn is_digit(c: char) -> bool {
    c.is_ascii_digit() || matches!(c, '⁰' | '¹' | '²' | '³' | '⁴'..='⁹')
}

/// A position in one spelling: lower case with no spaces, `1.12` as `1-12`,
/// and `1-03` as `1-3`.
fn plain(position: &str) -> String {
    let text: Vec<char> = position
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    let digit = |at: Option<usize>| {
        let c = at.and_then(|at| text.get(at));
        c.is_some_and(|c| c.is_ascii_digit())
    };
    let mut plain = String::new();
    for (at, c) in text.iter().enumerate() {
        let (before, after) = (digit(at.checked_sub(1)), digit(Some(at + 1)));
        if matches!(c, '.' | '-') && before && after {
            plain.push('-');
        } else if *c == '0' && after && !plain.ends_with(|c: char| c.is_ascii_digit()) {
            // A leading zero.
        } else {
            plain.push(*c);
        }
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Checks what each text names, by place, among lines at these
    /// positions.
    fn names(positions: &[&str], expected: &[(&str, &[usize])]) {
        let positions = Positions::new(positions.iter().copied());
        for (text, places) in expected {
            assert_eq!(positions.read(text), *places, "{text}");
        }
    }

    #[test]
    fn tracks_and_ranges_on_sides() {
        names(
            &["A1", "A2", "A3", "B1", "B2"],
            &[
                ("A1", &[0]),
                ("a 1", &[0]),
                ("A1, B2", &[0, 4]),
                ("A2 to B1", &[1, 2, 3]),
                ("A2 TO B1", &[1, 2, 3]),
                ("B1 to A2", &[1, 2, 3]),
                ("A1-A3", &[0, 1, 2]),
                ("A1 - A3", &[0, 1, 2]),
                ("A1 to A2, B2, A1", &[0, 1, 4]),
                ("A", &[0, 1, 2]),
                ("Side B", &[3, 4]),
                ("A to B", &[0, 1, 2, 3, 4]),
            ],
        );
    }

    #[test]
    fn side_has_the_lines_that_are_its_letter_and_a_number() {
        let lines = ["A1", "A²", "AⅣ", "A½", "A", "AB1", "A-1", "Aside"];
        // A line that is `A` alone is the first choice.
        names(&lines, &[("A", &[4]), ("Side A", &[0, 1, 6])]);
        let raised = [
            "A⁰", "A¹", "A²", "A³", "A⁴", "A⁵", "A⁶", "A⁷", "A⁸", "A⁹", "Aⁿ",
        ];
        names(&raised, &[("A", &[0, 1, 2, 3, 4, 5, 6, 7, 8, 9])]);
        names(&["B1", "BⅣ", "B½", "Bx"], &[("B", &[0])]);
        // No other number has parts, either.
        names(
            &["Ⅳa", "½-1", "4a", "²a"],
            &[("Ⅳ", &[]), ("½", &[]), ("4", &[2]), ("²", &[3])],
        );
    }

    #[test]
    fn tracks_and_ranges_on_discs() {
        names(
            &["1-1", "1-2", "1-10", "2-1", "2.02", "2-3"],
            &[
                ("2-3", &[5]),
                ("1.02", &[1]),
                ("2-02", &[4]),
                ("1-2 to 2-1", &[1, 2, 3]),
                ("1-1-1-10", &[0, 1, 2]),
                ("1", &[0, 1, 2]),
                ("2", &[3, 4, 5]),
            ],
        );
        // A hyphen may join two tracks, or a disc and a track.
        names(&["1", "2", "3", "4"], &[("1-3", &[0, 1, 2]), ("01", &[0])]);
        names(&["CD1-1", "CD1-2"], &[("CD1-1 to CD1-2", &[0, 1])]);
    }

    #[test]
    fn side_may_number_its_lines_after_a_hyphen() {
        names(
            &["", "A-I", "A-II", "A-III", "B1", "B2", "B3"],
            &[
                ("A", &[1, 2, 3]),
                ("A to B2", &[1, 2, 3, 4, 5]),
                ("A to B1, B3", &[1, 2, 3, 4, 6]),
                ("A-II to B1, B3", &[2, 3, 4, 6]),
                // A side is still no end of a range with a hyphen, and a
                // number in another form is no line's.
                ("A-B2", &[]),
                ("A-1 to A-III", &[]),
            ],
        );
        names(
            &["CD-1-I", "CD-1-II", "CD-2", "CD-3"],
            &[("1-I to 3", &[]), ("CD-2 to CD-3", &[2, 3])],
        );
    }

    #[test]
    fn and_is_between_elements_as_a_comma_is() {
        let lines = ["1-1", "1-2", "1-3", "2-1", "2-2", "3-1", "3-2", "3-3"];
        names(
            &lines,
            &[
                ("1-1 to 1-2, 2-1 to 2-2 and 3-2 to 3-3", &[0, 1, 3, 4, 6, 7]),
                ("1-1 and 3-1", &[0, 5]),
                ("1-1 AND 2-1 And 3-1", &[0, 3, 5]),
                ("1-1, and 3-1", &[0, 5]),
                ("#1 and #8", &[0, 7]),
                // What cannot be read beside it is left out.
                ("1-1 and 9-9", &[0]),
                // It is a word of its own.
                ("1-1and3-1", &[]),
                ("1-1 and3-1", &[]),
                ("band", &[]),
            ],
        );
        // A line number has nothing after it.
        names(&lines, &[("# 1", &[]), ("#1 to #3", &[]), ("#1 2-1", &[])]);
    }

    #[test]
    fn hyphen_that_names_no_line_is_no_range_of_discs() {
        names(
            &["1-1", "1-2", "2-1", "2-2", "3-1", "3-2"],
            &[("1.3", &[]), ("1-3", &[]), ("1 to 3", &[0, 1, 2, 3, 4, 5])],
        );
        names(&["1-1", "1-2", "1-3", "2-1", "2-2"], &[("1-2-1", &[])]);
        names(&["A1", "A2", "B1"], &[("A-B", &[]), ("A-B1", &[])]);
        // Two lines without a position are no ends either.
        names(&["", "1", ""], &[("-", &[]), ("1-", &[]), ("-1", &[])]);
    }

    #[test]
    fn range_from_or_to_a_position_of_two_lines_is_unreadable() {
        names(
            &["1", "2", "3", "1", "2", "3", "4"],
            &[
                ("1 to 2", &[]),
                ("1-2", &[]),
                ("3 to 4", &[]),
                ("4 to 3", &[]),
                // By itself it is on each of them.
                ("2", &[1, 4]),
                ("1 to 2, 4", &[6]),
            ],
        );
    }

    #[test]
    fn track_names_its_parts() {
        names(
            &["13", "14a", "14b", "140", "15-1", "15-2"],
            &[
                ("14", &[1, 2]),
                ("14b", &[2]),
                ("15", &[4, 5]),
                ("13 to 14", &[0, 1, 2]),
            ],
        );
    }

    #[test]
    fn line_goes_by_its_number() {
        names(
            &["", "A1", "A2"],
            &[
                ("#1", &[0]),
                ("#3, A1", &[1, 2]),
                ("#0", &[]),
                ("#4", &[]),
                ("#", &[]),
                ("#+1", &[]),
            ],
        );
    }

    #[test]
    fn unreadable_text_names_nothing() {
        names(
            &["", "A1", "A2", "A3"],
            &[
                ("C1", &[]),
                ("A1 to", &[]),
                ("A1 to C9", &[]),
                ("A1 to A2 to A3", &[]),
                ("see the notes", &[]),
                (" , ", &[]),
                ("-", &[]),
                // What can be read beside it is kept.
                ("C1, A2", &[2]),
            ],
        );
    }
}
