//! Filing an artist's records as a discography, the way a person who knows
//! the records would ("Album and artist pages" in
//! docs/internals/desktop.md): albums first, with EPs among them, then
//! singles, live recordings, collections and rarities, and last the records
//! of others they appear on. Newest first within each, by the year a record
//! first came out and not a reissue's, records with no year last. Nothing is
//! left out.
//!
//! This is the one place the rule is written. The Albums list orders an
//! artist's records by it (`SortKey::Discography`), with a section for each
//! shelf, and an album's page says which shelf its record is on; a client
//! reads both and works out neither.
//!
//! What kind a record is comes from its release group: the primary type a
//! release-type tag gives (album, EP, single, broadcast, other) and the
//! marks beside it (MusicBrainz's secondary types). In a library tagged by
//! neither Picard nor Beets most records have no type at all, so an
//! unknown kind is the common case and not an exception: it is filed with
//! the albums, which is where such a record nearly always belongs.

use ritornel_contract::{RecordType, Shelf};

/// The marks that make a record one of the collections and rarities.
const COLLECTED: &[&str] = &[
    "compilation",
    "remix",
    "dj-mix",
    "mixtape/street",
    "demo",
    "interview",
];

/// The primary type as stored, read.
pub(crate) fn record_type(primary: Option<&str>) -> Option<RecordType> {
    match primary? {
        "album" => Some(RecordType::Album),
        "ep" => Some(RecordType::Ep),
        "single" => Some(RecordType::Single),
        "broadcast" => Some(RecordType::Broadcast),
        "other" => Some(RecordType::Other),
        _ => None,
    }
}

/// The marks as stored: a JSON array of strings. Anything else is no marks.
pub(crate) fn marks(json: Option<&str>) -> Vec<String> {
    json.and_then(|json| serde_json::from_str::<Vec<String>>(json).ok())
        .unwrap_or_default()
}

/// The shelf a record goes on in an artist's discography. `theirs` is
/// whether the record's own credit names the artist: one that does not,
/// and is there because the artist is credited on a song of it, is a
/// record they appear on, whatever kind it is.
pub fn shelf(primary: Option<RecordType>, marks: &[String], theirs: bool) -> Shelf {
    if !theirs {
        return Shelf::AppearsOn;
    }
    let marked = |mark: &str| marks.iter().any(|have| have.eq_ignore_ascii_case(mark));
    // A live record is live first: a live compilation is filed with the
    // live recordings, as a person would look for it.
    if marked("live") {
        return Shelf::Live;
    }
    if COLLECTED.iter().any(|mark| marked(mark)) {
        return Shelf::Collections;
    }
    match primary {
        Some(RecordType::Single) => Shelf::Singles,
        // An EP is an album; so is a broadcast, anything else, and a record
        // whose kind is not known.
        Some(RecordType::Album | RecordType::Ep | RecordType::Broadcast | RecordType::Other)
        | None => Shelf::Albums,
    }
}

/// The code the discography's column keeps for [`Shelf::AppearsOn`]. It is
/// above every other, so the records of others come last whatever shelves a
/// newer server adds, and `shelf < APPEARS_ON` is an artist's own records.
pub const APPEARS_ON: i64 = 1000;

/// Where `shelf` is filed, as the discography's column keeps it, or `None`
/// for a shelf this side does not know, which it never files. The codes are
/// stored, so each is fixed for good and none follows the order the shelves
/// are declared in; they are spaced so a newer server can file a shelf
/// between two.
pub fn rank(shelf: &Shelf) -> Option<i64> {
    match shelf {
        Shelf::Albums => Some(0),
        Shelf::Singles => Some(10),
        Shelf::Live => Some(20),
        Shelf::Collections => Some(30),
        Shelf::AppearsOn => Some(APPEARS_ON),
        Shelf::Unrecognized(_) => None,
    }
}

/// The shelf a code in the discography's column names, or `None` for a code
/// a newer server wrote that this side does not know: never the albums.
pub fn from_rank(rank: i64) -> Option<Shelf> {
    match rank {
        0 => Some(Shelf::Albums),
        10 => Some(Shelf::Singles),
        20 => Some(Shelf::Live),
        30 => Some(Shelf::Collections),
        APPEARS_ON => Some(Shelf::AppearsOn),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn marked(marks: &[&str]) -> Vec<String> {
        marks.iter().map(|mark| (*mark).to_owned()).collect()
    }

    #[test]
    fn eps_and_records_of_no_known_kind_are_albums() {
        for primary in [
            None,
            Some(RecordType::Album),
            Some(RecordType::Ep),
            Some(RecordType::Broadcast),
            Some(RecordType::Other),
        ] {
            assert_eq!(shelf(primary, &[], true), Shelf::Albums, "{primary:?}");
        }
        assert_eq!(shelf(Some(RecordType::Single), &[], true), Shelf::Singles);
    }

    #[test]
    fn live_comes_before_collected_and_both_before_the_type() {
        assert_eq!(
            shelf(Some(RecordType::Album), &marked(&["live"]), true),
            Shelf::Live
        );
        assert_eq!(
            shelf(Some(RecordType::Single), &marked(&["live"]), true),
            Shelf::Live
        );
        assert_eq!(
            shelf(None, &marked(&["compilation", "live"]), true),
            Shelf::Live
        );
        for mark in [
            "compilation",
            "remix",
            "dj-mix",
            "mixtape/street",
            "demo",
            "interview",
        ] {
            assert_eq!(
                shelf(Some(RecordType::Album), &marked(&[mark]), true),
                Shelf::Collections,
                "{mark}"
            );
        }
        // A soundtrack or a spoken record is filed by its type.
        assert_eq!(
            shelf(Some(RecordType::Album), &marked(&["soundtrack"]), true),
            Shelf::Albums
        );
        assert_eq!(
            shelf(Some(RecordType::Single), &marked(&["Spokenword"]), true),
            Shelf::Singles
        );
        // Marks are read whatever their case.
        assert_eq!(shelf(None, &marked(&["Live"]), true), Shelf::Live);
    }

    #[test]
    fn a_record_of_others_is_one_they_appear_on_whatever_its_kind() {
        for primary in [None, Some(RecordType::Album), Some(RecordType::Single)] {
            assert_eq!(shelf(primary, &[], false), Shelf::AppearsOn);
            assert_eq!(shelf(primary, &marked(&["live"]), false), Shelf::AppearsOn);
        }
    }

    #[test]
    fn ranks_are_fixed_codes() {
        let known = [
            (Shelf::Albums, 0),
            (Shelf::Singles, 10),
            (Shelf::Live, 20),
            (Shelf::Collections, 30),
            (Shelf::AppearsOn, APPEARS_ON),
        ];
        assert_eq!(known.len(), Shelf::ALL.len());
        for (shelf, code) in known {
            assert_eq!(rank(&shelf), Some(code), "{shelf:?}");
            assert_eq!(from_rank(code), Some(shelf));
        }
        assert_eq!(rank(&Shelf::parse("box_sets")), None);
    }

    #[test]
    fn unknown_ranks_are_no_shelf() {
        for code in [1, 4, 5, 999, 1001, -1] {
            assert_eq!(from_rank(code), None, "{code}");
        }
    }

    #[test]
    fn types_and_marks_are_read_as_stored() {
        assert_eq!(record_type(Some("ep")), Some(RecordType::Ep));
        assert_eq!(record_type(Some("mixtape")), None);
        assert_eq!(record_type(None), None);
        assert_eq!(
            marks(Some(r#"["compilation","live"]"#)),
            ["compilation", "live"]
        );
        assert!(marks(Some("[]")).is_empty());
        assert!(marks(Some("not json")).is_empty());
        assert!(marks(None).is_empty());
    }
}
