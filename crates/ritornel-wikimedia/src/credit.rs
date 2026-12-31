//! The author of a file on Wikimedia Commons, whose page gives them as HTML. What a wiki
//! adds to a name is taken out by [`ritornel_source::author_name`].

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
    use ritornel_source::author_name;

    use super::*;

    #[test]
    fn author_is_read_without_what_a_wiki_adds() {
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
            (
                "Wren (<a>talk</a> · <a>contribs</a>), Bram [talk]",
                "Wren, Bram",
            ),
            (
                r#"<a href="https://www.flickr.com/people/1@N00">Wren Calloway</a> from Leeds, UK"#,
                "Wren Calloway from Leeds, UK",
            ),
            (r#"<a href="x">https://www.flickr.com/wren</a> (talk)"#, ""),
        ] {
            assert_eq!(author_name(&plain_text(html)), expected, "{html}");
        }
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
