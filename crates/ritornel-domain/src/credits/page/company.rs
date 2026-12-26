//! Which roles are a company's: a studio, a label, a plant or whoever holds a right.
//! Nobody in such a role gets a portrait.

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
}
