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

/// Common web domain endings used to spot bare domain names such as `agency.com`.
const DOMAIN_ENDS: [&str; 13] = [
    ".com", ".net", ".org", ".info", ".biz", ".edu", ".gov", ".io", ".co.uk", ".org.uk", ".com.au",
    ".co.jp", ".co.nz",
];

/// Trailing legal-entity or organization words applied to untyped (non-MusicBrainz)
/// `Business` and `Artwork` credits of two or more words.
const ORG_SUFFIXES: [&str; 46] = [
    "llc",
    "inc",
    "incorporated",
    "ltd",
    "limited",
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
    "studio",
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
    "group",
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

/// Whether a credited name should be blocked as a company/organization: unmistakable
/// URLs and email addresses on any heading, and organization suffixes only on untyped
/// (non-MusicBrainz) `Business` and `Artwork` credits so bands and performers keep
/// full portrait eligibility.
pub(super) fn is_company_name(name: &str, heading: Heading, has_mbid: bool) -> bool {
    if has_url_or_email(name) {
        return true;
    }
    !has_mbid && matches!(heading, Heading::Business | Heading::Artwork) && is_org_suffix_name(name)
}

fn has_url_or_email(name: &str) -> bool {
    let trim = |ch: char| {
        matches!(
            ch,
            '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';' | ':' | '!' | '?' | '"' | '\''
        )
    };
    name.to_ascii_lowercase().split_whitespace().any(|raw| {
        let token = raw.trim_matches(trim);
        if token.starts_with("http://")
            || token.starts_with("https://")
            || token.starts_with("www.")
        {
            return true;
        }
        if let Some((local, domain)) = token.split_once('@')
            && !local.is_empty()
            && domain.contains('.')
            && !domain.contains('@')
        {
            return true;
        }
        let host = token.split('/').next().unwrap_or(token);
        DOMAIN_ENDS.iter().any(|end| {
            host.strip_suffix(end).is_some_and(|prefix| {
                prefix
                    .rsplit('.')
                    .next()
                    .is_some_and(|label| label.len() >= 2)
                    && prefix
                        .chars()
                        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-'))
            })
        })
    })
}

fn is_org_suffix_name(name: &str) -> bool {
    let mut tokens = Vec::new();
    for raw in name.split(|ch: char| ch.is_whitespace() || matches!(ch, ',' | ';' | '/')) {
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
    let Some((last, rest)) = tokens.split_last() else {
        return false;
    };
    let Some(prev) = rest.last().map(String::as_str) else {
        return false;
    };
    ORG_SUFFIXES.contains(&last.as_str()) || (last == "co" && matches!(prev, "&" | "and"))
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
    fn urls_emails_and_untyped_business_org_names_are_filtered() {
        for name in [
            "agency.com",
            "www.example.co.uk",
            "foo@bar.com",
            "http://example.org",
            "https://booking.example.net/roster",
            "Contact (info@agency.co.uk)",
        ] {
            for heading in [Heading::Performers, Heading::Business, Heading::Artwork] {
                assert!(is_company_name(name, heading, false), "{name} {heading:?}");
                assert!(is_company_name(name, heading, true), "{name} {heading:?}");
            }
        }
        for name in [
            "Harbor Talent LLC",
            "Harbor Talent L.L.C.",
            "Cedar Music Inc.",
            "Harbor Ltd.",
            "Harbor Limited",
            "Klangwerk GmbH",
            "Low Tide Records",
            "Harbor Light Management",
            "Larkspur Agency",
            "Fern Rooms Studios",
            "Northstar Studio",
            "Bramble Publishing",
            "Orchard Entertainment",
            "Northstar Music Group",
            "Vanguard Group",
            "Clearview Design",
            "Crestline Booking",
            "Quill & Co.",
        ] {
            assert!(is_company_name(name, Heading::Business, false), "{name}");
            assert!(is_company_name(name, Heading::Artwork, false), "{name}");
            // MusicBrainz-identified entities rely on MusicBrainz SubjectKind instead.
            assert!(!is_company_name(name, Heading::Business, true), "{name}");
            // Performers and writers are never filtered by industry-word suffixes.
            assert!(!is_company_name(name, Heading::Performers, false), "{name}");
            assert!(!is_company_name(name, Heading::Writing, false), "{name}");
        }
    }

    #[test]
    fn real_people_and_bands_with_industry_words_are_not_filtered() {
        for name in [
            "Hollow Company",
            "The Agency",
            "Iron Label Society",
            "Northstar Productions",
            "Silver Pine Group",
            "Moss Arcade Ltd",
            "Wren Calloway",
            "Ada Quill",
            "Dr. Bram",
            "St. Vesper",
            "J.D. Farrow",
            "fin.i.an",
            "M.A.R.K.",
            "K.E.N.",
        ] {
            assert!(!is_company_name(name, Heading::Performers, false), "{name}");
            assert!(!is_company_name(name, Heading::Performers, true), "{name}");
            assert!(!is_company_name(name, Heading::Writing, false), "{name}");
            assert!(!is_company_name(name, Heading::Writing, true), "{name}");
        }
        for name in [
            "Wren Calloway",
            "Ada Quill",
            "Dr. Bram",
            "St. Vesper",
            "The Executive Producer",
            "The Label Manager",
            "The Tour Manager",
            "The Road Manager",
        ] {
            assert!(!is_company_name(name, Heading::Business, false), "{name}");
        }
    }
}
