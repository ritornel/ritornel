//! Which roles and names belong to a company or organization: a studio, a label,
//! a plant, an agency, a web address, or whoever holds a right. Nobody in such a
//! role or with such a name gets a portrait.

use super::Heading;

/// How a role starts that only a company has, in lower case. It is the first word, so
/// `Marketed & Distributed By` is one as well.
const STARTS: [&str; 15] = [
    "copyright",
    "distributed",
    "duplicated",
    "exported",
    "licensed",
    "licensee",
    "licensor",
    "manufactured",
    "marketed",
    "phonographic",
    "pressed",
    "printed",
    "published",
    "publisher",
    "publishing",
];

/// The roles that are one only as a whole: a `Studio Musician` is somebody.
const WHOLE: [&str; 9] = [
    "distribution",
    "exclusive retailer",
    "label",
    "made by",
    "mastering studio",
    "produced for",
    "record label",
    "recording studio",
    "studio",
];

/// What is done at a place, which the role may name: `Recorded At Fern Rooms`.
const DONE: [&str; 9] = [
    "cut",
    "edited",
    "engineered",
    "mastered",
    "mixed",
    "overdubbed",
    "produced",
    "recorded",
    "remixed",
];

/// Unmistakable web top-level domains used to spot bare domain names such as `agency.com`.
const WEB_TLDS: [&str; 8] = ["com", "net", "org", "info", "biz", "edu", "gov", "io"];

/// Common compound country-code web domains such as `example.co.uk`.
const COMPOUND_TLDS: [&str; 5] = ["co.uk", "org.uk", "com.au", "co.jp", "co.nz"];

/// Trailing legal-entity or music-industry organization words that identify a company
/// regardless of which section the credit appears under (when the name has at least
/// two words).
const ORG_SUFFIXES: [&str; 32] = [
    "llc",
    "inc",
    "incorporated",
    "gmbh",
    "corp",
    "corporation",
    "llp",
    "plc",
    "sarl",
    "srl",
    "pty",
    "records",
    "recordings",
    "management",
    "mgmt",
    "agency",
    "studios",
    "publishing",
    "entertainment",
    "productions",
    "communications",
    "enterprises",
    "associates",
    "partners",
    "holdings",
    "industries",
    "licensing",
    "merchandising",
    "promotions",
    "distribution",
    "company",
    "society",
];

/// Two-word `... Group` organization endings that never name a person or ordinary band.
const ORG_GROUP_PREFIXES: [&str; 13] = [
    "music",
    "management",
    "entertainment",
    "publishing",
    "media",
    "design",
    "creative",
    "talent",
    "booking",
    "production",
    "communications",
    "record",
    "records",
];

/// Corporate suffixes blocked on non-performer/non-writer headings so real bands
/// such as `... Ltd` in Performers are not falsely dropped.
const NON_ARTIST_SUFFIXES: [&str; 2] = ["ltd", "limited"];

/// Context-sensitive suffixes that identify an organization under `Business` or
/// `Artwork` without falsely dropping bands like `... Group` under `Performers`.
const BUSINESS_ORG_SUFFIXES: [&str; 12] = [
    "group",
    "studio",
    "design",
    "designs",
    "creative",
    "graphics",
    "media",
    "talent",
    "booking",
    "marketing",
    "legal",
    "press",
];

/// Whether only a company has a role, by the name that its source has for it, without
/// what follows in parentheses. A `Management Company` and a `Rights Society` say so
/// last. Whatever was done *at* somewhere, such as `Recorded At` and `Lacquer Cut At`,
/// is a place's.
pub(super) fn is_company_role(role: &str) -> bool {
    let role = role.split('(').next().unwrap_or_default();
    let role = role.trim().to_ascii_lowercase();
    let words = role.split(|of: char| !of.is_ascii_alphanumeric());
    let words: Vec<&str> = words.filter(|of| !of.is_empty()).collect();
    let (Some(first), Some(last)) = (words.first(), words.last()) else {
        return false;
    };
    let mut before_at = words.split(|word| *word == "at");
    let before_at = before_at.next().unwrap_or_default();
    // Alone it is no place, but a word that is not known.
    let is_place = match *last {
        "at" => words.len() > 1,
        _ => before_at.len() < words.len() && before_at.iter().any(|word| DONE.contains(word)),
    };
    is_place
        || matches!(*last, "company" | "society")
        || STARTS.contains(first)
        || WHOLE.contains(&role.as_str())
}

/// Whether a credited name is unmistakably a URL, email address, or organization name
/// regardless of which heading it sits under.
pub(super) fn is_organization_name(name: &str) -> bool {
    has_url_or_email(name) || matches_org_suffix(name, None)
}

/// Whether a credited name is a company or organization in the context of `heading`.
pub(super) fn is_company_name(name: &str, heading: Heading) -> bool {
    has_url_or_email(name) || matches_org_suffix(name, Some(heading))
}

fn has_url_or_email(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    for raw in lower.split_whitespace() {
        let token = raw.trim_matches(|ch: char| {
            matches!(
                ch,
                '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | ':' | '!' | '?' | '"' | '\''
            )
        });
        if token.is_empty() {
            continue;
        }
        if token.starts_with("http://")
            || token.starts_with("https://")
            || token.starts_with("www.")
        {
            return true;
        }
        if is_email(token) || is_web_domain(token) {
            return true;
        }
    }
    false
}

fn is_email(token: &str) -> bool {
    let Some((local, domain)) = token.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && domain
            .split('.')
            .all(|part| !part.is_empty() && part.chars().all(is_domain_char))
}

fn is_web_domain(token: &str) -> bool {
    let host = token.split('/').next().unwrap_or(token);
    if !host.contains('.') || !host.chars().all(|ch| ch == '.' || is_domain_char(ch)) {
        return false;
    }
    let labels: Vec<&str> = host.split('.').collect();
    if labels.len() < 2 || labels.iter().any(|label| label.is_empty()) {
        return false;
    }
    let is_compound = COMPOUND_TLDS.iter().any(|suffix| {
        host.strip_suffix(suffix)
            .and_then(|before| before.strip_suffix('.'))
            .and_then(|before| before.rsplit('.').next())
            .is_some_and(|label| label.len() >= 2)
    });
    if is_compound {
        return true;
    }
    let Some((tld, rest)) = labels.split_last() else {
        return false;
    };
    let Some(host_label) = rest.last() else {
        return false;
    };
    host_label.len() >= 2 && WEB_TLDS.contains(tld)
}

fn is_domain_char(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '-'
}

/// Strips a trailing Discogs numeric disambiguation such as `(2)`.
fn strip_discogs_number(name: &str) -> &str {
    let trimmed = name.trim();
    let Some(before) = trimmed.strip_suffix(')') else {
        return trimmed;
    };
    let Some((head, digits)) = before.rsplit_once('(') else {
        return trimmed;
    };
    if !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit()) {
        head.trim_end()
    } else {
        trimmed
    }
}

/// Normalizes name tokens for suffix checks while collapsing dotted legal
/// abbreviations such as `L.L.C.` -> `llc` and `Inc.` -> `inc`.
fn name_tokens(name: &str) -> Vec<String> {
    let base = strip_discogs_number(name);
    let mut tokens = Vec::new();
    for raw in base.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '/')) {
        if raw == "&" {
            tokens.push("&".to_owned());
            continue;
        }
        let clean: String = raw
            .chars()
            .filter(|ch| ch.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect();
        if !clean.is_empty() {
            tokens.push(clean);
        }
    }
    tokens
}

fn matches_org_suffix(name: &str, heading: Option<Heading>) -> bool {
    let tokens = name_tokens(name);
    let Some((last, rest)) = tokens.split_last() else {
        return false;
    };
    if rest.is_empty() {
        return false;
    }
    let prev = rest.last().map(String::as_str);
    if ORG_SUFFIXES.contains(&last.as_str()) {
        return true;
    }
    if last == "co" && matches!(prev, Some("&" | "and")) {
        return true;
    }
    if last == "group" && prev.is_some_and(|word| ORG_GROUP_PREFIXES.contains(&word)) {
        return true;
    }
    let Some(heading) = heading else {
        return false;
    };
    if !matches!(heading, Heading::Performers | Heading::Writing)
        && NON_ARTIST_SUFFIXES.contains(&last.as_str())
    {
        return true;
    }
    matches!(heading, Heading::Business | Heading::Artwork)
        && BUSINESS_ORG_SUFFIXES.contains(&last.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn places_labels_and_owners_of_rights_are_companies() {
        for role in [
            "Recorded At",
            "Mixed At",
            "Mastered At",
            "Glass Mastered At",
            "Lacquer Cut At",
            "Recorded Live At",
            "Produced At",
            "Designed At",
            " recorded at ",
            "Pressed By",
            "Manufactured By",
            "Published By",
            "Distributed By",
            "Marketed & Distributed By",
            "Licensed From",
            "Phonographic Copyright (p)",
            "Phonographic Copyright \u{2117}",
            "phonographic copyright",
            "Copyright (c)",
            "copyright",
            "publishing",
            "Record Company",
            "Management Company",
            "Marketing Company",
            "Production Company",
            "Rights Society",
            "Distribution",
            "Recorded At (Studio)",
            "Lacquer Cut At (Plant)",
            "Recorded At Fern Rooms",
            "Recorded & Mixed At Fern Rooms",
            "Label",
            "Studio",
        ] {
            assert!(is_company_role(role), "{role}");
        }
    }

    #[test]
    fn roles_of_people_are_not() {
        for role in [
            "Recorded By",
            "Mixed By",
            "Mastered By",
            "Produced By",
            "Producer",
            "recording",
            "mastering",
            "Studio Musician",
            "Label Manager",
            "Executive Producer",
            "Art Director",
            "Tour Manager",
            "Road Manager",
            "Company Manager",
            "Distribution Manager",
            "Booking",
            "Management",
            "Engineer",
            "Engineer At Fern Rooms",
            "Photography By",
            "Bat",
            "At",
            "",
        ] {
            assert!(!is_company_role(role), "{role}");
        }
    }

    #[test]
    fn urls_emails_and_company_names_are_filtered() {
        for name in [
            "agency.com",
            "www.example.co.uk",
            "foo@bar.com",
            "http://example.org",
            "https://booking.example.net/roster",
            "Contact (info@agency.co.uk)",
            "Harbor Talent LLC",
            "Harbor Talent L.L.C.",
            "Cedar Music Inc.",
            "Klangwerk GmbH",
            "Low Tide Records",
            "Harbor Light Management",
            "Harbor Light Management (2)",
            "Larkspur Agency",
            "Fern Rooms Studios",
            "Bramble Publishing",
            "Orchard Entertainment",
            "Northstar Music Group",
            "Summit Management Group",
            "Quill & Co.",
        ] {
            assert!(is_organization_name(name), "{name}");
            assert!(is_company_name(name, Heading::Business), "{name}");
        }
        for name in [
            "Harbor Ltd.",
            "Harbor Limited",
            "Vanguard Group",
            "Clearview Design",
            "Northstar Studio",
            "Crestline Booking",
        ] {
            assert!(is_company_name(name, Heading::Business), "{name}");
            assert!(!is_company_name(name, Heading::Performers), "{name}");
        }
    }

    #[test]
    fn real_people_and_bands_are_not_filtered_as_organizations() {
        for name in [
            "Wren Calloway",
            "Ada Quill",
            "Bram Holt",
            "Dr. Bram",
            "St. Vesper",
            "J.D. Farrow",
            "fin.i.an",
            "M.A.R.K.",
            "K.E.N.",
            "The Executive Producer",
            "The Label Manager",
            "The Tour Manager",
            "The Road Manager",
            "Silver Pine Group",
            "The Moss Arcade Group",
            "Moss Arcade Ltd",
        ] {
            assert!(!is_organization_name(name), "{name}");
            assert!(!is_company_name(name, Heading::Performers), "{name}");
        }
        for name in ["Wren Calloway", "Ada Quill", "Dr. Bram", "St. Vesper"] {
            assert!(!is_company_name(name, Heading::Business), "{name}");
        }
    }
}
