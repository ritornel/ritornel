//! The line that a picture from Wikimedia Commons is credited with, and what a wiki puts
//! around the name in it. It is here and not with that source, as a server reads lines
//! that were stored before they were cleaned.

/// Where such a file is from, as its credit ends.
const FROM: &str = "Wikimedia Commons";

/// Names the author and the licence, as far as they are known, and where the
/// picture is from.
pub fn commons_credit(author: &str, licence: &str) -> String {
    match (author, licence) {
        ("", "") => FROM.to_owned(),
        ("", known) | (known, "") => format!("{known} ({FROM})"),
        _ => format!("{author} — {licence} ({FROM})"),
    }
}

/// A line that [`commons_credit`] made, whose author may be from before
/// [`author_name`] or an earlier form of it. Any other line stays as it is.
pub fn clean_commons_credit(line: &str) -> String {
    let said = line.strip_suffix(')').and_then(|of| of.strip_suffix(FROM));
    let Some(said) = said.and_then(|of| of.strip_suffix(" (")) else {
        return line.to_owned();
    };
    let (author, licence) = said.rsplit_once(" — ").unwrap_or((said, ""));
    commons_credit(&author_name(author), licence)
}

/// The words of links that a wiki puts after the name of a user, in brackets.
const USER_LINKS: [&str; 12] = [
    "block",
    "contribs",
    "contributions",
    "disc",
    "discuss",
    "discussion",
    "diskussion",
    "email",
    "logs",
    "page",
    "talk",
    "uploads",
];

/// What comes before a name on a wiki, up to its colon: a namespace, or another wiki.
const NAMESPACES: [&str; 8] = [
    "benutzer",
    "c",
    "commons",
    "user",
    "usuario",
    "utilisateur",
    "w",
    "wikipedia",
];

/// How the names of hosts end that people write addresses of without a scheme.
const HOST_ENDS: [&str; 6] = [".co.uk", ".com", ".de", ".info", ".net", ".org"];

/// The name of an author from the text that a file's page has for them, on one line. It
/// is without the links of a wiki's signature, and without addresses: the credit links to
/// the page of the file, and an address that is shown leads elsewhere. Nothing may be left.
pub fn author_name(shown: &str) -> String {
    let mut words: Vec<String> = Vec::new();
    let text = without_user_links(shown);
    for word in text.split_whitespace() {
        let (before, address, after) = around_address(word);
        let mut before = without_namespace(before);
        if !address.is_empty() {
            // "Wren at https://..." has nothing left to be at, in brackets or not.
            if !before.contains(char::is_alphanumeric) {
                words.pop_if(|last| matches!(&**last, "at" | "by" | "from" | "on" | "via"));
            }
            before.truncate(before.trim_end_matches(':').len());
        }
        let parts = [before, after.to_owned()].into_iter();
        words.extend(parts.filter(|part| !part.is_empty()));
    }
    let mut name = words.join(" ");
    for (around, inside) in [
        ("( ", "("),
        (" )", ")"),
        ("[ ", "["),
        (" ]", "]"),
        ("< >", "<>"),
    ] {
        name = name.replace(around, inside);
    }
    for empty in ["()", "[]", "<>"] {
        name = name.replace(empty, " ");
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let name = name.replace(" ,", ",").replace(",,", ",");
    let is_stray = |c: char| c.is_whitespace() || "-—–·•:;,/|".contains(c);
    name.trim_matches(is_stray).to_owned()
}

/// Text without brackets that hold nothing but [`USER_LINKS`], as in `Wren (talk | contribs)`.
fn without_user_links(text: &str) -> String {
    let mut kept = String::new();
    let mut rest = text;
    while let Some(start) = rest.find(['(', '[']) {
        let (before, from) = rest.split_at(start);
        kept.push_str(before);
        let end = from.find([')', ']']).map_or(from.len(), |at| at + 1);
        let (group, after) = from.split_at(end);
        let mut words = group
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .peekable();
        let is_link = |word: &str| USER_LINKS.iter().any(|of| word.eq_ignore_ascii_case(of));
        if words.peek().is_none() || !words.all(is_link) {
            kept.push_str(group);
        }
        rest = after;
    }
    kept.push_str(rest);
    kept
}

/// A word as what is before an address in it, the address, and the signs after that. All of
/// a word without one is before it.
fn around_address(word: &str) -> (&str, &str, &str) {
    let lower = word.to_ascii_lowercase();
    let scheme = ["http://", "https://"]
        .iter()
        .filter_map(|of| lower.find(of));
    let start = scheme.min().or_else(|| {
        let start = word.find(|c: char| c.is_ascii_alphanumeric())?;
        let (host, path) = lower.get(start..)?.split_once('/')?;
        let is_host = host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-".contains(&b));
        let is_known = HOST_ENDS.iter().any(|end| host.ends_with(end));
        (is_host && is_known && !path.starts_with('/')).then_some(start)
    });
    let Some((before, address)) = start.and_then(|at| word.split_at_checked(at)) else {
        return (word, "", "");
    };
    // A bracket that nothing in the address opens closes what was open before it.
    let whole = address.trim_end_matches([',', ';', '.']);
    let is_open = [('(', ')'), ('[', ']'), ('<', '>')]
        .into_iter()
        .any(|(open, close)| {
            whole.ends_with(close) && whole.matches(open).count() < whole.matches(close).count()
        });
    let (address, after) = address.split_at(whole.len() - usize::from(is_open));
    // A full stop ended the address, or the sentence that it was in.
    (before, address, after.trim_end_matches('.'))
}

/// A word without the namespaces and the other wikis in front of it: `Wren` of
/// `w:en:User:Wren`. A language counts only beside one of those, and signs before them stay.
fn without_namespace(word: &str) -> String {
    let is_sign = |c: char| !c.is_alphanumeric() && c != ':';
    let (signs, word) = word.split_at(word.len() - word.trim_start_matches(is_sign).len());
    let is_namespace = |of: &str| {
        NAMESPACES
            .iter()
            .any(|known| of.eq_ignore_ascii_case(known))
    };
    let is_language =
        |of: &str| (2..=3).contains(&of.len()) && of.bytes().all(|b| b.is_ascii_lowercase());
    let mut parts = word.split(':');
    parts.next_back();
    if !parts.any(is_namespace) {
        return format!("{signs}{word}");
    }
    let mut rest = word;
    while let Some((first, after)) = rest.split_once(':')
        && (first.is_empty() || is_namespace(first) || is_language(first))
    {
        rest = after;
    }
    format!("{signs}{rest}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn line_names_what_is_known() {
        for (author, licence, expected) in [
            (
                "Wren Calloway",
                "CC BY-SA 4.0",
                "Wren Calloway — CC BY-SA 4.0 (Wikimedia Commons)",
            ),
            ("", "Public domain", "Public domain (Wikimedia Commons)"),
            ("Wren Calloway", "", "Wren Calloway (Wikimedia Commons)"),
            ("", "", "Wikimedia Commons"),
        ] {
            assert_eq!(commons_credit(author, licence), expected);
        }
    }

    #[test]
    fn author_is_without_what_a_wiki_adds() {
        for (shown, expected) in [
            ("Wren (talk | contribs)", "Wren"),
            ("Wren (talk · contribs), Bram [talk]", "Wren, Bram"),
            ("Wren (contribs)", "Wren"),
            ("Wren (disc.)", "Wren"),
            ("Wren (Diskussion)", "Wren"),
            ("User:Wren Calloway", "Wren Calloway"),
            ("Commons:User:Wren", "Wren"),
            ("w:en:User:Wren", "Wren"),
            (":en:User:Wren", "Wren"),
            ("w:en:Wren", "Wren"),
            ("User: Wren", "Wren"),
            ("—User:Åsa (talk)", "Åsa"),
            ("Wren (User:Bram)", "Wren (Bram)"),
            // Addresses, whatever they are beside.
            ("Wren https://www.flickr.com/photos/1@N00/", "Wren"),
            ("Wren (https://wren.example/a_(b))", "Wren"),
            ("Wren (www.flickr.com/photos/wren)", "Wren"),
            ("Wren, flickr.com/photos/wren, Leeds", "Wren, Leeds"),
            ("Wren at http://wren.example", "Wren"),
            ("Wren:https://wren.example", "Wren"),
            ("https://example.org/a_(b)", ""),
            ("Wren (https://wren.example/a), Leeds", "Wren, Leeds"),
            ("Wren (www.flickr.com/photos/wren).", "Wren"),
            ("Wren at (https://www.flickr.com/photos/x)", "Wren"),
            ("User:Wren:https://wren.example", "Wren"),
            ("User:https://wren.example", ""),
            ("Åsa <https://wren.example/a>.", "Åsa"),
            ("HTTPS://WREN.EXAMPLE/ - Wren", "Wren"),
            // Signs that are left over, and nothing at all.
            ("— Wren Calloway –", "Wren Calloway"),
            ("· Wren / Bram |", "Wren / Bram"),
            (" - ", ""),
            ("https://www.flickr.com/photos/wren", ""),
            ("User:", ""),
            ("(talk)", ""),
            ("", ""),
        ] {
            assert_eq!(author_name(shown), expected, "{shown}");
        }
    }

    #[test]
    fn author_keeps_what_is_part_of_a_name() {
        for name in [
            "Wren (Leeds Press)",
            "Wren (talk show host)",
            "Wren Page",
            "wren.example",
            "Fernrooms.com",
            "W.Calloway/Low Tide Press",
            "Photo: Wren",
            "NASA/JPL",
            "Jean-Marc O'Dell Jr.",
            "Åse Wren & Bram",
            "A:B",
            "()_wren",
        ] {
            let expected = name.trim_start_matches("()");
            assert_eq!(author_name(name), expected, "{name}");
        }
    }

    #[test]
    fn stored_line_is_cleaned() {
        for (line, expected) in [
            (
                "—User:Åsa (talk) — CC BY 4.0 (Wikimedia Commons)",
                "Åsa — CC BY 4.0 (Wikimedia Commons)",
            ),
            (
                "https://example.org/a_(b) — CC BY (Wikimedia Commons)",
                "CC BY (Wikimedia Commons)",
            ),
            ("User:Wren (Wikimedia Commons)", "Wren (Wikimedia Commons)"),
            (
                "Wren — Bram — CC0 (Wikimedia Commons)",
                "Wren — Bram — CC0 (Wikimedia Commons)",
            ),
            ("(talk) (Wikimedia Commons)", "Wikimedia Commons"),
            (
                "Public domain (Wikimedia Commons)",
                "Public domain (Wikimedia Commons)",
            ),
            ("Wikimedia Commons", "Wikimedia Commons"),
            ("User:Wren", "User:Wren"),
        ] {
            assert_eq!(clean_commons_credit(line), expected, "{line}");
            assert_eq!(clean_commons_credit(expected), expected, "{expected}");
        }
    }
}
