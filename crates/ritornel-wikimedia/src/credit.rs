//! The line that a file on Wikimedia Commons is credited with. Its page gives the
//! author as HTML.

/// Names the author and the licence, as far as they are known, and where the
/// picture is from.
pub(crate) fn credit_line(author: &str, licence: &str) -> String {
    const FROM: &str = "Wikimedia Commons";
    match (author, licence) {
        ("", "") => FROM.to_owned(),
        ("", known) | (known, "") => format!("{known} ({FROM})"),
        _ => format!("{author} — {licence} ({FROM})"),
    }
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
pub(crate) fn author_name(shown: &str) -> String {
    let mut words: Vec<&str> = Vec::new();
    let text = without_user_links(shown);
    for word in text.split_whitespace() {
        let (before, address, after) = around_address(word);
        let is_address = !address.is_empty();
        // "Wren at https://..." has nothing left to be at.
        if is_address && before.is_empty() {
            words.pop_if(|last| matches!(*last, "at" | "from" | "on" | "via"));
        }
        let before = if is_address {
            before
        } else {
            without_namespace(before)
        };
        words.extend([before, after].into_iter().filter(|part| !part.is_empty()));
    }
    let mut name = words.join(" ");
    for (around, inside) in [
        ("( ", "("),
        (" )", ")"),
        ("[ ", "["),
        (" ]", "]"),
        (" ,", ","),
        (",,", ","),
    ] {
        name = name.replace(around, inside);
    }
    for empty in ["()", "[]", "<>"] {
        name = name.replace(empty, " ");
    }
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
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
    // One bracket closes what was open before it. Any other is part of the address.
    let whole = address.trim_end_matches([',', ';']);
    let end = whole.strip_suffix([')', ']', '>']).unwrap_or(whole).len();
    let (address, after) = address.split_at(end);
    (before, address, after)
}

/// A word without the namespaces and the other wikis in front of it: `Wren` of
/// `w:en:User:Wren`. A language counts only beside one of those.
fn without_namespace(word: &str) -> &str {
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
        return word;
    }
    let mut rest = word;
    while let Some((first, after)) = rest.split_once(':')
        && (first.is_empty() || is_namespace(first) || is_language(first))
    {
        rest = after;
    }
    rest
}

/// What a piece of HTML shows, on one line.
pub(crate) fn plain_text(html: &str) -> String {
    let mut shown = String::new();
    // The element that is not shown, and how many of its name are open.
    let mut hidden: Option<(String, usize)> = None;
    let mut rest = html;
    while !rest.is_empty() {
        let (text, from_tag) = rest.split_at(rest.find('<').unwrap_or(rest.len()));
        if hidden.is_none() {
            shown.push_str(&decoded(text));
        }
        // A tag without an end takes the rest with it.
        let (tag, after) = from_tag.split_at(tag_len(from_tag));
        rest = after;
        let is_end = tag.starts_with("</");
        let name = tag.trim_start_matches(['<', '/']);
        let name = name
            .split(|char: char| !char.is_ascii_alphanumeric())
            .next();
        let name = name.unwrap_or_default().to_ascii_lowercase();
        match &mut hidden {
            Some((of, open)) if *of == name => {
                if is_end {
                    *open -= 1;
                } else if !tag.ends_with("/>") {
                    *open += 1;
                }
                if *open == 0 {
                    hidden = None;
                }
            }
            Some(_) => {}
            None if !is_end && is_hidden(&name, tag) => hidden = Some((name, 1)),
            None if starts_a_line(&name) => shown.push(' '),
            None => {}
        }
    }
    let shown: Vec<_> = shown
        .split(|char: char| char.is_whitespace() || char.is_control())
        .filter(|word| !word.is_empty())
        .collect();
    shown.join(" ")
}

/// How long the tag or the comment is that text starts with. A `>` in quotes does
/// not end a tag, and nothing but `-->` ends a comment.
fn tag_len(text: &str) -> usize {
    if text.starts_with("<!--") {
        return text.find("-->").map_or(text.len(), |at| at + 3);
    }
    let mut quote = None;
    for (at, char) in text.char_indices() {
        match (quote, char) {
            (None, '>') => return at + 1,
            (None, '"' | '\'') => quote = Some(char),
            (Some(open), _) if open == char => quote = None,
            _ => {}
        }
    }
    text.len()
}

/// Whether a tag opens an element that is not shown. Commons writes "Unknown
/// author" twice, once hidden. A comment has no name and opens nothing.
fn is_hidden(name: &str, tag: &str) -> bool {
    let has_content = !matches!(name, "" | "br" | "hr" | "img" | "wbr") && !tag.ends_with("/>");
    let style: String = tag.split_whitespace().collect();
    let is_hidden = style.to_ascii_lowercase().contains("display:none");
    matches!(name, "style" | "script") || has_content && is_hidden
}

/// Whether what follows a tag is on another line than what came before it.
fn starts_a_line(name: &str) -> bool {
    matches!(
        name,
        "br" | "dd" | "div" | "dt" | "hr" | "li" | "p" | "td" | "th" | "tr"
    )
}

/// Text with its character references as the characters that they stand for. One
/// that is not known stays as it is.
fn decoded(text: &str) -> String {
    let mut read = String::new();
    let mut rest = text;
    while let Some((before, reference)) = rest.split_once('&') {
        read.push_str(before);
        let known = reference
            .split_once(';')
            .and_then(|(name, after)| Some((referred(name)?, after)));
        let (char, after) = known.unwrap_or(('&', reference));
        read.push(char);
        rest = after;
    }
    read.push_str(rest);
    read
}

fn referred(name: &str) -> Option<char> {
    if let Some(number) = name.strip_prefix('#') {
        let number = match number.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16),
            None => number.parse(),
        };
        return char::from_u32(number.ok()?);
    }
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => ' ',
        "ndash" => '–',
        "mdash" => '—',
        _ => return None,
    })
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
            assert_eq!(credit_line(author, licence), expected);
        }
    }

    #[test]
    fn author_is_without_what_a_wiki_adds() {
        for (html, expected) in [
            // As it comes with most files.
            (
                r#"<a href="//commons.wikimedia.org/wiki/User:Wren" title="User:Wren">Wren</a>"#,
                "Wren",
            ),
            (
                r#"<a href="//c.example/User:Wren">Wren</a> (<a href="//c.example/x">talk</a>)"#,
                "Wren",
            ),
            ("Wren (talk | contribs)", "Wren"),
            (
                "Wren (<a>talk</a> · <a>contribs</a>), Bram [talk]",
                "Wren, Bram",
            ),
            ("Wren (contribs)", "Wren"),
            ("Wren (disc.)", "Wren"),
            ("Wren (Diskussion)", "Wren"),
            ("User:Wren Calloway", "Wren Calloway"),
            ("Commons:User:Wren", "Wren"),
            ("w:en:User:Wren", "Wren"),
            (":en:User:Wren", "Wren"),
            ("w:en:Wren", "Wren"),
            ("User: Wren", "Wren"),
            // Addresses, whatever they are beside.
            (
                r#"<a href="https://www.flickr.com/people/1@N00">Wren Calloway</a> from Leeds, UK"#,
                "Wren Calloway from Leeds, UK",
            ),
            ("Wren https://www.flickr.com/photos/1@N00/", "Wren"),
            ("Wren (https://wren.example/a_(b))", "Wren"),
            ("Wren (www.flickr.com/photos/wren)", "Wren"),
            ("Wren, flickr.com/photos/wren, Leeds", "Wren, Leeds"),
            ("Wren at http://wren.example", "Wren"),
            ("Wren:https://wren.example", "Wren"),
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
            assert_eq!(author_name(&plain_text(html)), expected, "{html}");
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
    fn line_without_an_author_has_no_dash() {
        let author = author_name(&plain_text(
            r#"<a href="x">https://www.flickr.com/wren</a> (talk)"#,
        ));
        assert_eq!(
            credit_line(&author, "CC BY 2.0"),
            "CC BY 2.0 (Wikimedia Commons)"
        );
    }

    #[test]
    fn html_is_read_as_it_is_shown() {
        for (html, expected) in [
            ("Wren Calloway", "Wren Calloway"),
            (
                r#"<a href="//w.example/?a=1&amp;b" title="User:Wren">Wren</a> &amp;&nbsp;Bram"#,
                "Wren & Bram",
            ),
            ("<b>Wr</b>en<br>Bram<br />Pim", "Wren Bram Pim"),
            (
                "<div class=\"fn value\">\nWren\n\t Calloway</div>",
                "Wren Calloway",
            ),
            ("<ul><li>Wren</li><li>Bram</li></ul>", "Wren Bram"),
            (r#"<span title="a > b">Wren</span>"#, "Wren"),
            (r#"<img alt="Home" src="x">Wren"#, "Wren"),
            (
                r#"Unknown author<span style="display: none;">Unknown author</span>"#,
                "Unknown author",
            ),
            (
                r#"<span style="DISPLAY:none">a<span>b</span>c<i>d</i></span>Wren"#,
                "Wren",
            ),
            (r#"<img style="display:none" src="x">Wren"#, "Wren"),
            ("<style>.a > .b { color: red }</style>Wren", "Wren"),
            (r#"<span style="display:none"><span/>x</span>Wren"#, "Wren"),
            ("Wren<!-- photographer's note --> Calloway", "Wren Calloway"),
            ("<!-- a > b -->Wren", "Wren"),
            (r#"<!-- style="display:none" -->Wren"#, "Wren"),
            ("Wren<!-- photographer", "Wren"),
            ("Wren</span></div>", "Wren"),
            ("Wren <a href=\"x", "Wren"),
            ("", ""),
        ] {
            assert_eq!(plain_text(html), expected, "{html}");
        }
    }

    #[test]
    fn references_are_read_once() {
        for (html, expected) in [
            (
                "&lt;Wren&gt; &quot;W&quot; &#39;C&#x27; &apos;",
                "<Wren> \"W\" 'C' '",
            ),
            ("&amp;lt;b&amp;gt;", "&lt;b&gt;"),
            ("&#233;&#xE9;&#XE9;", "ééé"),
            ("Wren & Bram; &unknown; &", "Wren & Bram; &unknown; &"),
            ("&#0;W&#10;&#x110000; &#-1; &#;", "W &#x110000; &#-1; &#;"),
        ] {
            assert_eq!(plain_text(html), expected, "{html}");
        }
    }
}
