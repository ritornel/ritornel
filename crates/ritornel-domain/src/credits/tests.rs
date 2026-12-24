use super::titles::block_likeness;
use super::*;

/// The album's four tracks.
const TITLES: [&str; 4] = ["Low Sun", "Relay", "Harbour Lights", "Quarry Road"];

const WHOLE: Scope = Scope::Album;

/// Names without a letter or digit, one with a service's number.
const NOTHING: [&str; 9] = ["", " ", "_", "&", "-", "–", " (2)", "_ (2)", "& (2)"];

fn on(places: &[usize]) -> Scope {
    Scope::Tracks(places.to_vec())
}

fn id(scheme: &str, value: &str) -> Identifier {
    Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    }
}

/// Somebody by "name#ID", or by a name alone. One in brackets is nobody in
/// particular.
fn person(service: &str, who: &str) -> Person {
    let (name, number) = who.split_once('#').unwrap_or((who, ""));
    Person {
        id: (!number.is_empty()).then(|| id(&format!("{service}:artist"), number)),
        name: name.to_owned(),
        printed: name.to_owned(),
        placeholder: name.starts_with('['),
    }
}

/// A release of a service, without a number yet.
fn release(service: &str, titles: &[&str], credits: &[(&str, &str, Scope)]) -> Release {
    Release {
        id: id(&format!("{service}:release"), ""),
        acts: Vec::new(),
        tracks: titles
            .iter()
            .map(|title| Track {
                title: (*title).to_owned(),
                heading: false,
            })
            .collect(),
        credits: credits
            .iter()
            .map(|(class, who, scope)| Credit {
                person: person(service, who),
                class: (*class).to_owned(),
                role: Role {
                    name: (*class).to_owned(),
                    qualifiers: Vec::new(),
                },
                scope: scope.clone(),
            })
            .collect(),
    }
}

/// An edition with the album's tracks.
fn edition(credits: &[(&str, &str, Scope)]) -> Release {
    release("print", &TITLES, credits)
}

/// An edition with one track more.
fn longer(credits: &[(&str, &str, Scope)]) -> Release {
    let titles = [&TITLES[..], &["Bonus Vane"]].concat();
    release("print", &titles, credits)
}

/// The album's recordings: what "tape" has is evidence of them.
fn recorded(credits: &[(&str, &str, Scope)]) -> Release {
    release("tape", &TITLES, credits)
}

fn act(mut release: Release, who: &str) -> Release {
    let service = release.id.scheme.replace(":release", "");
    release.acts.push(person(&service, who));
    release
}

/// The merge of releases, each another unless it has a number.
fn merged_for(titles: &[&str], releases: &[Release]) -> Credits {
    let mut releases = releases.to_vec();
    for (place, release) in releases.iter_mut().enumerate() {
        if release.id.value.is_empty() {
            release.id.value = format!("at {place}");
        }
    }
    let is_tape = |release: &Release| release.id.scheme == "tape:release";
    let (tapes, editions): (Vec<_>, Vec<_>) = releases.into_iter().partition(is_tape);
    assert!(tapes.len() < 2);
    merge(titles, &editions, tapes.first())
}

fn merge_all(releases: &[Release]) -> Credits {
    merged_for(&TITLES, releases)
}

/// Who is credited in a class, by name and scope.
fn credited(releases: &[Release], class: &str) -> Vec<(String, Scope)> {
    let mut merged = merge_all(releases);
    let people = merged.remove(class).unwrap_or_default().into_iter();
    let mut people: Vec<_> = people.map(|of| (of.name, of.scope)).collect();
    people.sort();
    people
}

fn check(releases: &[Release], class: &str, expected: &[(&str, Scope)]) {
    let expected: Vec<_> = expected
        .iter()
        .map(|(name, scope)| ((*name).to_owned(), scope.clone()))
        .collect();
    assert_eq!(credited(releases, class), expected);
}

#[test]
fn titles_are_normalised() {
    for (title, expected) in [
        ("", ""),
        ("The Harbour & Lights", "harbourandlights"),
        ("Élan_Müßig (2)", "elan_mussig"),
        ("Relay feat. Odile Farrow", "relay"),
        ("Relay ft Odile (Live)", "relay"),
        ("Relay Featurette", "relayfeaturette"),
        ("Relay (Live at the Quarry)", "relay|live"),
        ("Relay [LIVE]  ", "relay|live"),
        ("Relay (Lively)", "relay"),
        ("Relay (Pre-Live_1)", "relay"),
        ("Relay - Live", "relaylive"),
        // The first note that names a version counts.
        ("Relay (Demo) (Live)", "relay|demo"),
        ("Relay (Live) (2009 Remaster)", "relay|live"),
        // The same song by another name for it.
        ("Relay (Album Version)", "relay"),
        ("Relay (Original Mix)", "relay"),
        ("Relay (LP Version)", "relay"),
        ("Relay (Explicit Version)", "relay"),
        ("Relay (Clean Mix)", "relay"),
        ("Relay (Extended Version)", "relay|version"),
        ("Relay (Live Remaster)", "relay"),
        // A remix goes by its whole note.
        ("Relay (Quarry Re-Mix)", "relay|quarryremix"),
        ("Relay (Mix by The Vane)", "relay|mixbythevane"),
        ("(Live)", "live"),
        ("Relay (Outtake", "relayouttake"),
        ("Relay (٢)", "relay"),
        // White space that some tags hold.
        ("Relay\u{1c}feat. X", "relay"),
        ("Relay\u{1d}ft X", "relay"),
        ("Relay\u{1e}Featuring X", "relay"),
        ("Relay\u{1f}feat X", "relay"),
    ] {
        assert_eq!(normalise(title), expected, "{title}");
    }
}

#[test]
fn block_likeness_is_by_shared_blocks() {
    for (ours, stored, expected) in [
        ("", "", 1.0),
        ("relay", "", 0.0),
        ("relay", "relay", 1.0),
        // The other way round, the first block taken leaves less.
        ("tide", "diet", 0.25),
        ("diet", "tide", 0.5),
        ("harbourlights", "harborlights", 24.0 / 25.0),
    ] {
        assert_eq!(block_likeness(ours, stored), expected, "{ours} {stored}");
    }
    // In a long title "a" is too common to start a block, and only extends
    // the one that "b" starts.
    let long = format!("{}b{}", "a".repeat(100), "a".repeat(100));
    assert_eq!(block_likeness("aab", &long), 2.0 * 3.0 / 204.0);
    assert_eq!(block_likeness("aa", &long[1..]), 2.0 * 2.0 / 202.0);
    assert_eq!(block_likeness("caa", &long[1..]), 0.0);
    // A block grows backwards over it, too: here "aab", which "c" and "d"
    // keep from being found from the start.
    let long = format!("c{}b{}", "a".repeat(100), "a".repeat(100));
    assert_eq!(block_likeness("daab", &long), 2.0 * 3.0 / 206.0);
    // Three times in 200 are not too often, and four are.
    let rare: String = ('\u{4e00}'..).take(197).collect();
    assert_eq!(block_likeness("xa", &format!("{rare}aaa")), 2.0 / 202.0);
    assert_eq!(block_likeness("xa", &format!("{rare}aaaa")), 0.0);
}

#[test]
fn titles_match_by_spelling_and_then_by_place() {
    let matched = |ours: &[&str], stored: &[&str]| -> Vec<(String, usize)> {
        let list = |titles: &[&str]| titles.iter().map(|of| normalise(of)).collect::<Vec<_>>();
        match_titles(&list(ours), &list(stored))
            .into_iter()
            .collect()
    };
    let pairs = |pairs: &[(&str, usize)]| -> Vec<(String, usize)> {
        let pairs = pairs
            .iter()
            .map(|(title, place)| ((*title).to_owned(), *place));
        pairs.collect()
    };
    // The same title in any order, a near one, and one by its place.
    assert_eq!(
        matched(
            &["Relay", "Harbour Lights", "Vane"],
            &["Harbor Lights", "Relay", "Copper"]
        ),
        pairs(&[("copper", 2), ("harborlights", 1), ("relay", 0)])
    );
    // Exactly 0.8 alike is near enough, and a little less is not.
    assert_eq!(matched(&["Vanes", "x"], &["Vanet"]), pairs(&[("vanet", 0)]));
    assert_eq!(matched(&["Vane", "x"], &["Vano"]), pairs(&[]));
    // No place where the lists differ in length.
    assert_eq!(
        matched(&["Relay", "Vane"], &["Relay", "Copper", "Static"]),
        pairs(&[("relay", 0)])
    );
    // Alike one way round only, and by letters in order but not by blocks.
    assert_eq!(
        matched(&["Harbourpaper", "x"], &["Bhraourpaper"]),
        pairs(&[("bhraourpaper", 0)])
    );
    assert_eq!(
        matched(&["Bhraourpaper", "x"], &["Harbourpaper"]),
        pairs(&[])
    );
    assert_eq!(matched(&["Tidesember", "x"], &["Tidebemser"]), pairs(&[]));
    // Never another version, by spelling or place.
    let live = &["Harbour Lights (Live)", "x"][..];
    assert_eq!(matched(live, &["Harbour Lights"]), pairs(&[]));
    assert_eq!(matched(&["Relay (Live)"], &["Relay"]), pairs(&[]));
    // Each once: the nearer spelling takes it, and of two as near the last.
    assert_eq!(
        matched(&["Relaya", "Relayb"], &["Relay", "Relayc", "Vane"]),
        pairs(&[("relay", 1), ("relayc", 0)])
    );
}

/// Copies of `conformance/normalise.json`, `ratio.json` and `match.json` in
/// ritornel/atlas at 2cb9427ded8677ab6a0c78b641161a9d038784d3, whose
/// `docs/HUB-SPEC.md` has the same rules in sections 4 and 5. Its `README.md`
/// beside them says what each case holds.
#[test]
fn titles_are_compared_by_the_published_rules() {
    type Match = (Vec<String>, Vec<String>, BTreeMap<String, String>, bool);
    let normalised = include_str!("../../../../fixtures/credits/normalise.json");
    let normalised: Vec<(Option<String>, String)> = serde_json::from_str(normalised).unwrap();
    let alike = include_str!("../../../../fixtures/credits/ratio.json");
    let alike: Vec<(String, String, f64)> = serde_json::from_str(alike).unwrap();
    let matched = include_str!("../../../../fixtures/credits/match.json");
    let matched: Vec<Match> = serde_json::from_str(matched).unwrap();
    assert_eq!((normalised.len(), alike.len(), matched.len()), (59, 13, 13));
    for (title, expected) in normalised {
        let title = title.unwrap_or_default();
        assert_eq!(normalise(&title), expected, "{title:?}");
    }
    for (ours, stored, expected) in alike {
        let likeness = block_likeness(&ours, &stored);
        assert!((likeness - expected).abs() < 1e-12, "{ours} {stored}");
    }
    for (ours, stored, expected, compatible) in matched {
        let matches = match_titles(&ours, &stored);
        let all = matches.len() == ours.len() && matches.len() == stored.len();
        let named: BTreeMap<String, String> = matches
            .into_iter()
            .map(|(title, place)| (title, ours[place].clone()))
            .collect();
        assert_eq!((named, all), (expected, compatible), "{ours:?} {stored:?}");
    }
}

#[test]
fn half_of_the_editions_that_credit_a_class_are_enough() {
    let wren = [("producer", "Wren#1", WHOLE)];
    let both = [("producer", "Wren#1", WHOLE), ("producer", "Ivo#2", WHOLE)];
    let ivo = [("producer", "Ivo#2", WHOLE)];
    let none = [("artwork", "Lena#3", WHOLE)];
    // Two of four that credit producers, and one that credits none.
    let editions = [
        edition(&both),
        edition(&wren),
        edition(&wren),
        edition(&ivo),
        edition(&none),
    ];
    check(&editions, "producer", &[("Ivo", WHOLE), ("Wren", WHOLE)]);
    check(&editions[..3], "producer", &[("Wren", WHOLE)]);
    check(&editions, "artwork", &[("Lena", WHOLE)]);
}

#[test]
fn track_credit_never_becomes_the_whole_album() {
    let tracks = |places: &[usize]| edition(&[("player", "Bram#1", on(places))]);
    let whole = edition(&[("player", "Bram#1", WHOLE)]);
    // On every track is still on tracks.
    check(
        &[tracks(&[0, 1, 2, 3])],
        "player",
        &[("Bram", on(&[0, 1, 2, 3]))],
    );
    // Editions with no tracks say nothing of which.
    check(
        &[tracks(&[1]), whole.clone(), whole.clone()],
        "player",
        &[("Bram", on(&[1]))],
    );
    // Half of those that name tracks.
    let votes = [tracks(&[0, 1]), tracks(&[1, 2]), tracks(&[1]), tracks(&[2])];
    check(&votes, "player", &[("Bram", on(&[1, 2]))]);
    // No track has half, and the credit stays without one.
    let split = [tracks(&[0]), tracks(&[1]), tracks(&[2])];
    check(&split, "player", &[("Bram", on(&[]))]);
    // A line that is not there, or a heading, is no track.
    check(&[tracks(&[9])], "player", &[]);
    // Within one edition the whole album takes in its tracks.
    let twice = edition(&[("player", "Bram#1", on(&[1])), ("player", "Bram#1", WHOLE)]);
    let mut turned = twice.clone();
    turned.credits.reverse();
    check(&[twice], "player", &[("Bram", WHOLE)]);
    check(&[turned], "player", &[("Bram", WHOLE)]);
}

#[test]
fn person_on_unknown_tracks_counts_without_them() {
    let tracks = |places: &[usize]| edition(&[("player", "Bram#1", on(places))]);
    let whole = edition(&[("player", "Bram#1", WHOLE)]);
    let ivo = edition(&[("player", "Ivo#2", WHOLE)]);
    // Without a track that is known there is none, and never the whole album.
    check(&[tracks(&[])], "player", &[("Bram", on(&[]))]);
    check(&[tracks(&[]), whole], "player", &[("Bram", on(&[]))]);
    // One of two editions is half, and one of three is not.
    let votes = [tracks(&[]), ivo.clone(), ivo];
    let both = [("Bram", on(&[])), ("Ivo", WHOLE)];
    check(&votes[..2], "player", &both);
    check(&votes, "player", &both[1..]);
    // Which tracks is for the editions that name them: one of two is half.
    let named = [tracks(&[]), tracks(&[]), tracks(&[0, 1]), tracks(&[1])];
    check(&named, "player", &[("Bram", on(&[0, 1]))]);
    // Within one edition, the tracks that are known count.
    let some = edition(&[
        ("player", "Bram#1", on(&[])),
        ("player", "Bram#1", on(&[2])),
    ]);
    check(&[some], "player", &[("Bram", on(&[2]))]);
}

#[test]
fn credit_is_on_every_track_of_its_title() {
    let titles = ["Interlude", "Relay", "Interlude (Remastered)"];
    let edition = release(
        "print",
        &["Interlude", "Relay"],
        &[("player", "Bram#1", on(&[0]))],
    );
    let merged = merged_for(&titles, &[edition]);
    assert_eq!(merged["player"][0].scope, on(&[0, 2]));
}

#[test]
fn headings_are_not_in_the_track_list() {
    let mut headed = edition(&[("player", "Bram#1", on(&[0, 2]))]);
    headed.tracks.insert(
        0,
        Track {
            title: "Side One".to_owned(),
            heading: true,
        },
    );
    // It still matches the album, and a credit on it alone is on no track.
    check(&[headed.clone()], "player", &[("Bram", on(&[1]))]);
    headed.credits[0].scope = on(&[0]);
    check(&[headed.clone()], "player", &[]);
    // A heading that names a track is on it.
    headed.tracks[0].title = "Relay".to_owned();
    check(&[headed], "player", &[("Bram", on(&[1]))]);
}

#[test]
fn only_matching_editions_vote_first() {
    let ours = edition(&[("producer", "Wren#1", WHOLE)]);
    let theirs = longer(&[("producer", "Ivo#2", WHOLE), ("mastering", "Pim#3", WHOLE)]);
    let releases = [ours, theirs.clone(), theirs.clone(), theirs.clone()];
    check(&releases, "producer", &[("Wren", WHOLE)]);
    // A class nobody matching fills is filled from the others, but only one
    // of the studio, and only by two of them.
    let quiet = edition(&[("artwork", "Lena#4", WHOLE)]);
    let filled = [quiet.clone(), theirs.clone(), theirs.clone()];
    check(&filled, "producer", &[("Ivo", WHOLE)]);
    check(&filled, "mastering", &[]);
    check(&filled[..2], "producer", &[]);
    // One that lacks a track does not match either.
    let shorter = release("print", &TITLES[..3], &[("artwork", "Pim#3", WHOLE)]);
    check(&[quiet, shorter], "artwork", &[("Lena", WHOLE)]);
}

#[test]
fn unknown_class_is_kept_from_matching_editions_alone() {
    let kite = [
        ("kite flying", "Pim#3", on(&[2])),
        ("other", "Lena#4", WHOLE),
    ];
    check(&[edition(&kite)], "kite flying", &[("Pim", on(&[2]))]);
    check(&[edition(&kite)], "other", &[("Lena", WHOLE)]);
    check(&[longer(&kite), longer(&kite)], "kite flying", &[]);
    check(&[recorded(&kite)], "kite flying", &[]);
}

#[test]
fn recordings_fill_what_editions_leave() {
    let tape = recorded(&[
        ("producer", "Odile#7", on(&[1])),
        ("mixing", "Odile#7", WHOLE),
        ("mastering", "Odile#7", WHOLE),
    ]);
    // Alone, but for work that is an edition's.
    let alone = std::slice::from_ref(&tape);
    check(alone, "producer", &[("Odile", on(&[1]))]);
    check(alone, "mixing", &[("Odile", WHOLE)]);
    check(alone, "mastering", &[]);
    // Not over an edition that names somebody.
    let print = edition(&[("producer", "Wren#1", WHOLE)]);
    check(&[print, tape.clone()], "producer", &[("Wren", WHOLE)]);
    // Nor over two others that do.
    let other = longer(&[("producer", "Ivo#2", WHOLE)]);
    let releases = [other.clone(), other.clone(), tape.clone()];
    check(&releases, "producer", &[("Ivo", WHOLE)]);
    check(&releases[1..], "producer", &[("Odile", on(&[1]))]);
}

#[test]
fn writers_of_recordings_join_those_of_editions() {
    let print = edition(&[("writer", "Wren#1", on(&[0]))]);
    let tape = recorded(&[("writer", "Odile#7", on(&[1]))]);
    let both = [("Odile", on(&[1])), ("Wren", on(&[0]))];
    check(&[print.clone(), tape.clone()], "writer", &both);
    // They stop the fill from editions that do not match.
    let other = longer(&[("writer", "Ivo#2", WHOLE)]);
    let releases = [other.clone(), other, tape];
    check(&releases, "writer", &[("Odile", on(&[1]))]);
    // For somebody in both, the edition says on what.
    let mut same = recorded(&[("writer", "Wren#1", WHOLE)]);
    same.credits[0].person = print.credits[0].person.clone();
    check(&[print, same], "writer", &[("Wren", on(&[0]))]);
}

#[test]
fn act_gives_up_the_titles_that_recordings_name_writers_for() {
    let band = |scope: Scope| {
        act(
            edition(&[("writer", "Moss Arcade#5", scope)]),
            "Moss Arcade#5",
        )
    };
    let members = |scope: Scope| recorded(&[("writer", "Odile#7", scope)]);
    let left = [("Moss Arcade", on(&[0, 3])), ("Odile", on(&[1, 2]))];
    check(&[band(WHOLE), members(on(&[1, 2]))], "writer", &left);
    let some = [("Moss Arcade", on(&[0])), ("Odile", on(&[1, 2]))];
    check(&[band(on(&[0, 1])), members(on(&[1, 2]))], "writer", &some);
    // An act left with nothing goes.
    check(
        &[band(WHOLE), members(WHOLE)],
        "writer",
        &[("Odile", WHOLE)],
    );
    check(
        &[band(on(&[1])), members(on(&[1]))],
        "writer",
        &[("Odile", on(&[1]))],
    );
    // One that recordings credit too stays, and so does all but an act.
    let mut both = members(on(&[1]));
    both.credits.push(Credit {
        person: person("print", "Moss Arcade#5"),
        role: both.credits[0].role.clone(),
        class: "writer".to_owned(),
        scope: on(&[2]),
    });
    let stays = [("Moss Arcade", WHOLE), ("Odile", on(&[1]))];
    check(&[band(WHOLE), both], "writer", &stays);
    let mut guest = band(WHOLE);
    guest.acts.clear();
    check(&[guest, members(on(&[1]))], "writer", &stays);
    // An act with only a name may be somebody else.
    let unnumbered = act(edition(&[("writer", "Moss Arcade", WHOLE)]), "Moss Arcade");
    check(&[unnumbered, members(on(&[1]))], "writer", &stays);
    // Without writers of recordings, and in other classes, it stays.
    check(
        &[band(WHOLE), recorded(&[])],
        "writer",
        &[("Moss Arcade", WHOLE)],
    );
    let player = act(
        edition(&[("player", "Moss Arcade#5", WHOLE)]),
        "Moss Arcade#5",
    );
    let tape = recorded(&[("player", "Odile#7", WHOLE)]);
    check(&[player, tape], "player", &[("Moss Arcade", WHOLE)]);
}

#[test]
fn nobody_in_particular_fills_no_gap_and_covers_no_title() {
    let nobody = "[traditional]#9";
    let trad = recorded(&[("writer", nobody, on(&[1]))]);
    // The band keeps its titles.
    let band = act(
        edition(&[("writer", "Moss Arcade#5", WHOLE)]),
        "Moss Arcade#5",
    );
    let kept = [("Moss Arcade", WHOLE), ("[traditional]", on(&[1]))];
    check(&[band, trad.clone()], "writer", &kept);
    // Other editions still fill the class, and it stays beside them.
    let other = longer(&[("writer", "Ivo#2", WHOLE)]);
    let releases = [other.clone(), other, trad.clone()];
    check(
        &releases,
        "writer",
        &[("Ivo", WHOLE), ("[traditional]", on(&[1]))],
    );
    // Where the editions that fill the class credit nobody too, they say on
    // what.
    let own = edition(&[("player", nobody, on(&[0]))]);
    let other = longer(&[("player", "Ivo#2", WHOLE), ("player", nobody, on(&[3]))]);
    let filled = [("Ivo", WHOLE), ("[traditional]", on(&[3]))];
    check(
        &[own, other.clone(), other.clone(), other],
        "player",
        &filled,
    );
    // Beside a writer with a name, it covers no title of the band's.
    let band = act(
        edition(&[("writer", "Moss Arcade#5", WHOLE)]),
        "Moss Arcade#5",
    );
    let tape = recorded(&[
        ("writer", nobody, on(&[1])),
        ("writer", "Odile#7", on(&[2])),
    ]);
    let kept = [
        ("Moss Arcade", on(&[0, 1, 3])),
        ("Odile", on(&[2])),
        ("[traditional]", on(&[1])),
    ];
    check(&[band, tape], "writer", &kept);
    // And recordings fill a class that editions leave to nobody.
    // On what, the editions still say.
    let print = edition(&[("player", nobody, on(&[2]))]);
    let tape = recorded(&[("player", "Odile#7", WHOLE), ("player", nobody, WHOLE)]);
    check(
        &[print, tape],
        "player",
        &[("Odile", WHOLE), ("[traditional]", on(&[2]))],
    );
    let merged = merge_all(&[trad]);
    assert!(merged["writer"][0].placeholder && !merged["writer"][0].same_name);
}

#[test]
fn recordings_of_none_of_the_titles_say_nothing() {
    let credits = [("player", "Bram#1", WHOLE), ("writer", "Lena#4", on(&[0]))];
    let elsewhere = release("tape", &["Copper", "Static"], &credits);
    assert_eq!(merge_all(&[elsewhere]), Credits::new());
    // Not of who is who, either.
    let print = edition(&[("player", "Ada#1", on(&[0]))]);
    let mut elsewhere = release("tape", &["Copper", "Static"], &[("player", "Ada#2", WHOLE)]);
    elsewhere.credits[0].person.placeholder = true;
    let elsewhere = act(elsewhere, "Ada#2");
    let expected = merge_all(std::slice::from_ref(&print));
    assert_eq!(merge_all(&[print, elsewhere]), expected);
    // Of one of them they do, on their own places.
    let some = release("tape", &["Copper", "Relay"], &credits);
    check(std::slice::from_ref(&some), "player", &[("Bram", WHOLE)]);
    check(&[some], "writer", &[]);
}

#[test]
fn credit_on_several_tracks_prints_its_name_once() {
    // Two of the name on one track each are more than one on three.
    let mut tape = recorded(&[
        ("writer", "Zed#7", on(&[0, 1, 2])),
        ("writer", "Ada#7", on(&[3])),
        ("player", "Ada#7", on(&[3])),
    ]);
    check(std::slice::from_ref(&tape), "player", &[("Ada", on(&[3]))]);
    // And of one each, the first by alphabet: so she is the edition's Ada.
    tape.credits.pop();
    let print = edition(&[("writer", "Ada#1", on(&[2]))]);
    let merged = merge_all(&[print, tape]);
    let ada = only(&merged, "writer");
    assert_eq!((ada.keys.len(), &ada.scope), (2, &on(&[2])));
}

#[test]
fn people_of_one_name_in_one_source_stay_apart() {
    let print = edition(&[
        ("player", "Ada Quill#1", on(&[0])),
        ("player", "Ada Quill#2", on(&[1])),
        ("mixing", "Bram#3", WHOLE),
    ]);
    let merged = merge_all(&[print]);
    let quills = &merged["player"];
    assert_eq!(quills.len(), 2);
    assert!(quills.iter().all(|of| of.same_name && of.keys.len() == 1));
    assert!(!merged["mixing"][0].same_name);
    // In two classes, too.
    let apart = edition(&[
        ("player", "Ada Quill#1", WHOLE),
        ("writer", "Ada Quill#2", WHOLE),
    ]);
    let merged = merge_all(&[apart]);
    assert!(merged["player"][0].same_name && merged["writer"][0].same_name);
}

#[test]
fn person_without_an_identifier_goes_by_their_own_name() {
    let mut print = edition(&[
        ("player", "The Ada Quill", on(&[0])),
        ("player", "ada quill", on(&[1])),
        ("player", "Bram#1", on(&[2])),
        ("player", " ", WHOLE),
    ]);
    print.credits[0].person.printed = "A. Quill".to_owned();
    print.credits[1].person.printed = "Quill, Ada".to_owned();
    let people = [("A. Quill", on(&[0, 1])), ("Bram", on(&[2]))];
    check(&[print], "player", &people);
}

#[test]
fn name_that_one_person_of_a_source_has_stands_for_them() {
    let unnumbered = |who| edition(&[("player", who, on(&[0]))]);
    // By their own name or the printed one, whatever the class and edition,
    // and also where the editions do not match the album.
    let mut quill = longer(&[("other", "Ada Quill#1", WHOLE)]);
    quill.credits[0].person.printed = "A. Q.".to_owned();
    for who in ["The Ada Quill", "a q"] {
        let merged = merge_all(&[unnumbered(who), quill.clone()]);
        let player = only(&merged, "player");
        assert_eq!(player.keys, [Key::Id(id("print:artist", "1"))], "{who}");
    }
    // A number that is not one of a service's is part of the name.
    for who in ["Ada Quill (〇)", "Ada Quill (٢)", "Ada Quill (２)"] {
        let merged = merge_all(&[unnumbered(who), quill.clone()]);
        assert!(
            matches!(only(&merged, "player").keys[..], [Key::Name(_)]),
            "{who}"
        );
    }
    // In one edition, their tracks are united and the whole album wins.
    let both = |scope: Scope| {
        edition(&[
            ("player", "Ada Quill", on(&[0])),
            ("player", "Ada Quill#1", scope),
        ])
    };
    let tracks = [("Ada Quill", on(&[0, 2]))];
    check(&[both(on(&[2]))], "player", &tracks);
    check(&[both(WHOLE)], "player", &[("Ada Quill", WHOLE)]);
    // They have one vote in each edition: here two of four, where the two
    // keys would have one each.
    let ivo = edition(&[("player", "Ivo#2", WHOLE)]);
    let numbered = edition(&[("player", "Ada Quill#1", on(&[0]))]);
    let votes = [unnumbered("Ada Quill"), numbered, ivo.clone(), ivo];
    let half = [("Ada Quill", on(&[0])), ("Ivo", WHOLE)];
    check(&votes, "player", &half);
}

#[test]
fn name_without_a_letter_or_digit_names_nobody() {
    for nothing in NOTHING {
        let mut print = edition(&[
            ("player", "Ada Quill#1", on(&[0])),
            ("player", nothing, on(&[1])),
        ]);
        print.credits[0].person.printed = nothing.to_owned();
        let numbered = &person("print", "Ada Quill#1").id;

        // It is of nobody, and not of whoever is printed so.
        let merged = merge_all(&[print]);
        let player = only(&merged, "player");
        assert_eq!(
            player.keys,
            [Key::Id(numbered.clone().unwrap())],
            "{nothing:?}"
        );
        assert_eq!(
            (&player.scope, player.credits.len()),
            (&on(&[0]), 1),
            "{nothing:?}"
        );
    }
    // One of either is enough.
    for (name, plain) in [("_1", "_1"), ("Å", "a"), ("& Ada", "andada")] {
        let merged = merge_all(&[edition(&[("player", name, WHOLE)])]);
        assert_eq!(only(&merged, "player").keys, [Key::Name(plain.to_owned())]);
    }
}

#[test]
fn name_that_two_people_of_a_source_have_stands_for_neither() {
    let print = edition(&[
        ("player", "Ada Quill", on(&[0])),
        ("player", "Ada Quill#1", on(&[1])),
        ("player", "Ada Quill#2", on(&[2])),
    ]);
    let merged = merge_all(std::slice::from_ref(&print));
    assert_eq!(merged["player"].len(), 3);
    assert!(merged["player"].iter().all(|of| of.same_name));
    // Also when one of them has it in print alone, in another edition.
    let mut print = print;
    let mut other = print.credits.remove(2);
    other.person.name = "Adeline Quill".to_owned();
    let mut elsewhere = longer(&[]);
    elsewhere.credits.push(other);
    let merged = merge_all(&[print.clone(), elsewhere]);
    assert_eq!(merged["player"].len(), 2);
    // Without them it stands for the one.
    assert_eq!(merge_all(&[print])["player"].len(), 1);
}

#[test]
fn name_stands_for_somebody_in_its_own_source_of_editions_alone() {
    let quills = [
        ("player", "Ada Quill", on(&[0])),
        ("player", "Ada Quill#1", on(&[1])),
    ];
    let merged = merge_all(&[recorded(&quills)]);
    assert_eq!(merged["player"].len(), 2);
    // One that a third source has too is not joined by name either.
    let mut other = edition(&quills[1..]);
    other.id.scheme = "press:release".to_owned();
    let third = recorded(&[("writer", "Ada Quill#3", WHOLE)]);
    let merged = merge_all(&[edition(&quills[..1]), other, third]);
    assert_eq!(merged["player"].len(), 2);
}

#[test]
fn name_printed_most_is_the_name() {
    let printed = |release: Release, name: &str| {
        let mut release = release;
        release.credits[0].person.printed = name.to_owned();
        release
    };
    let print = || edition(&[("writer", "Wren#1", WHOLE)]);
    let names = [
        printed(print(), "W. Calloway"),
        printed(print(), "Wren C."),
        printed(print(), "Wren C."),
    ];
    check(&names, "writer", &[("Wren C.", WHOLE)]);
    // Of two as common, the first by alphabet.
    check(&names[..2], "writer", &[("W. Calloway", WHOLE)]);
    // Evidence of recordings names whoever it credits.
    let mut tape = printed(recorded(&[("writer", "Wren#1", WHOLE)]), "Wren Calloway");
    tape.credits[0].person.id = print().credits[0].person.id.clone();
    let releases = [names.to_vec(), vec![tape.clone()]].concat();
    check(&releases, "writer", &[("Wren Calloway", WHOLE)]);
    // But not for work that it is no evidence of.
    tape.credits[0].class = "artwork".to_owned();
    let releases = [names.to_vec(), vec![tape]].concat();
    check(&releases, "writer", &[("Wren C.", WHOLE)]);
}

/// The one person in a class.
fn only<'a>(merged: &'a Credits, class: &str) -> &'a Credited {
    let [person] = &merged[class][..] else {
        panic!("not one {class}: {merged:?}");
    };
    person
}

#[test]
fn person_that_two_sources_name_appears_once() {
    let print = edition(&[
        ("writer", "Ada Quill#1", on(&[0])),
        ("player", "Ada Quill#1", WHOLE),
    ]);
    let tape = recorded(&[("writer", "Ada Quill#7", on(&[1]))]);
    let merged = merge_all(&[print, tape.clone()]);
    let keys = [
        Key::Id(id("print:artist", "1")),
        Key::Id(id("tape:artist", "7")),
    ];
    let writer = only(&merged, "writer");
    assert_eq!((&writer.keys[..], writer.same_name), (&keys[..], false));
    // On what the edition says, as for one identifier.
    assert_eq!(writer.scope, on(&[0]));
    // With both keys where one of them alone is credited.
    assert_eq!(only(&merged, "player").keys, keys);

    // Where one says the whole album, the edition decides.
    for (print, tape) in [(WHOLE, on(&[1])), (on(&[1]), WHOLE)] {
        let releases = [
            edition(&[("writer", "Ada Quill#1", print.clone())]),
            recorded(&[("writer", "Ada Quill#7", tape)]),
        ];
        check(&releases, "writer", &[("Ada Quill", print)]);
    }

    // Somebody with only a name on one side, too.
    let unnumbered = edition(&[("player", "Ada Quill", WHOLE)]);
    let merged = merge_all(&[unnumbered.clone(), tape.clone()]);
    let keys = [
        Key::Id(id("tape:artist", "7")),
        Key::Name("adaquill".to_owned()),
    ];
    assert_eq!(only(&merged, "player").keys, keys);
    assert_eq!(only(&merged, "writer").keys, keys);
}

/// Services write one name with another accent, hyphen or space.
#[test]
fn person_is_the_same_in_another_spelling() {
    for (print, tape) in [
        ("Ada Quill", "Áda Quíll"),
        ("Ada Quill-Farrow", "Ada Quill\u{2010}Farrow"),
        ("Ada Quill Farrow", "Ada Quill-Farrow"),
        ("Ada Quill Farrow", "Áda Quíll\u{2010}Farrow"),
    ] {
        let merged = merge_all(&[
            edition(&[("player", &format!("{print}#1"), WHOLE)]),
            recorded(&[("player", &format!("{tape}#7"), WHOLE)]),
        ]);
        let player = only(&merged, "player");
        assert_eq!((player.keys.len(), player.same_name), (2, false), "{tape}");
        assert_eq!(player.name, tape);
    }
}

#[test]
fn person_joined_by_name_is_as_one_with_a_shared_identifier() {
    let quill = |class, scope| (class, "Ada Quill#1", scope);
    let twin = |class, scope| (class, "Ada Quill#7", scope);
    let ivo = |class| (class, "Ivo#2", WHOLE);
    let scopes = [WHOLE, on(&[0, 1]), on(&[2]), on(&[0, 1, 2, 3])];
    let mut albums = Vec::new();
    for print in &scopes {
        for tape in &scopes {
            let tape = recorded(&[
                twin("writer", tape.clone()),
                twin("mixing", tape.clone()),
                ("writer", "Odile#8", on(&[1])),
            ]);
            // Credited by both, as a guest and as the album's own act.
            let guest = edition(&[quill("writer", print.clone()), ivo("artwork")]);
            let own = act(guest.clone(), "Ada Quill#1");
            // By the edition alone in the class, and too few to stay in it.
            let few = edition(&[ivo("writer")]);
            let fill = longer(&[quill("mixing", print.clone())]);
            albums.push(vec![guest.clone(), tape.clone()]);
            albums.push(vec![own.clone(), tape.clone()]);
            albums.push(vec![few.clone(), few.clone(), own, tape.clone()]);
            albums.push(vec![few, fill.clone(), fill, tape.clone()]);
            // An act by the other source's identifier alone, whose titles go
            // to the writer that it names.
            let mut others = act(tape, "Ada Quill#7");
            others.credits.remove(0);
            albums.push(vec![guest, others]);
        }
    }
    // Two editions sources, whose votes for the person add up.
    let mut other = edition(&[twin("artwork", on(&[1]))]);
    other.id.scheme = "press:release".to_owned();
    other.credits[0].person = person("tape", "Ada Quill#7");
    let ivos = edition(&[ivo("artwork")]);
    let print = edition(&[quill("artwork", on(&[1]))]);
    albums.push(vec![print, other, ivos.clone(), ivos]);

    for releases in albums {
        let mut shared = releases.clone();
        let credits = shared.iter_mut().flat_map(|release| {
            let credited = release.credits.iter_mut().map(|credit| &mut credit.person);
            credited.chain(&mut release.acts)
        });
        for person in credits.filter(|person| person.name == "Ada Quill") {
            person.id = Some(id("print:artist", "1"));
        }
        let [joined, shared] = [releases, shared].map(|releases| {
            let mut merged = merge_all(&releases);
            for of in merged.values_mut().flatten() {
                let keys = std::mem::take(&mut of.keys);
                assert!(of.name != "Ada Quill" || keys[0] == Key::Id(id("print:artist", "1")));
            }
            merged
        });
        assert_eq!(joined, shared);
    }
}

#[test]
fn name_on_an_edition_and_an_identifier_elsewhere_join_in_two_steps() {
    // The name stands for the person of its source, and they are the one
    // that the other source names.
    let print = edition(&[
        ("player", "Ada Quill", on(&[0])),
        ("artwork", "Ada Quill#1", WHOLE),
    ]);
    let tape = recorded(&[("player", "Ada Quill#7", on(&[1]))]);
    let merged = merge_all(&[print, tape]);
    let player = only(&merged, "player");
    assert_eq!((player.keys.len(), &player.scope), (2, &on(&[0])));
}

#[test]
fn nobody_in_particular_stays_so_when_joined() {
    // Only one source says so, and the other's key comes first by alphabet.
    let mut print = edition(&[("writer", "[traditional]#1", WHOLE)]);
    print.credits[0].person.placeholder = false;
    let nobody = "[traditional]#9";
    let tape = recorded(&[("writer", nobody, WHOLE), ("writer", "Odile#8", on(&[1]))]);
    let merged = merge_all(&[print, tape]);
    let nobody = merged["writer"].iter().find(|of| of.keys.len() == 2);
    assert!(nobody.is_some_and(|of| of.placeholder));
}

/// One service prints "Traditional" and another "[traditional]", which is one
/// name in plain form. So it is one writer, who is still nobody in particular.
#[test]
fn traditional_of_two_services_is_one() {
    let mut print = edition(&[("writer", "Traditional#1", WHOLE)]);
    print.credits[0].person.placeholder = true;
    let tape = recorded(&[("writer", "[traditional]#9", WHOLE)]);
    let merged = merge_all(&[print, tape]);
    let writer = only(&merged, "writer");
    assert_eq!((writer.keys.len(), writer.placeholder), (2, true));
}

/// A release whose credits print these names, whatever the people's own are.
fn printing(mut release: Release, names: &[&str]) -> Release {
    assert_eq!(release.credits.len(), names.len());
    for (credit, name) in release.credits.iter_mut().zip(names) {
        credit.person.printed = (*name).to_owned();
    }
    release
}

/// The numbers of whoever the album credits, by the person that they are.
fn numbers(releases: &[Release]) -> BTreeSet<Vec<String>> {
    let people = merge_all(releases).into_values().flatten();
    let number = |key: &Key| match key {
        Key::Id(id) => id.value.clone(),
        Key::Name(name) => name.clone(),
    };
    people
        .map(|of| of.keys.iter().map(number).collect())
        .collect()
}

fn set(people: &[&[&str]]) -> BTreeSet<Vec<String>> {
    let people = people.iter();
    people
        .map(|keys| keys.iter().map(|&key| key.to_owned()).collect())
        .collect()
}

/// A sleeve often has a surname or an initial alone. The source knows the person
/// by their own name all the same.
#[test]
fn short_printed_name_is_joined_by_the_own_name() {
    let by_surname = printing(
        edition(&[
            ("player", "Ada Quill#1", WHOLE),
            ("mixing", "Ada Quill#1", WHOLE),
        ]),
        &["Quill", "Quill"],
    );
    let tape = recorded(&[("writer", "Ada Quill#7", WHOLE)]);
    assert_eq!(numbers(&[by_surname, tape]), set(&[&["1", "7"]]));
    // The recordings may have the short one.
    let print = edition(&[("player", "Áda Quíll#1", WHOLE)]);
    let credited_as = printing(recorded(&[("writer", "Ada Quill#7", WHOLE)]), &["A. Quill"]);
    assert_eq!(numbers(&[print, credited_as]), set(&[&["1", "7"]]));
}

#[test]
fn seldom_printed_name_joins_two() {
    let print = edition(&[
        ("player", "Ada Marsh#1", WHOLE),
        ("player", "Ada Marsh#1", WHOLE),
        ("player", "Ada Marsh#1", WHOLE),
    ]);
    let tape = recorded(&[
        ("writer", "Ada Holt#7", WHOLE),
        ("writer", "Ada Holt#7", on(&[1])),
        ("writer", "Ada Holt#7", on(&[2])),
    ]);
    let print = printing(print, &["Marsh", "Marsh", "Ada Quill"]);
    let often = recorded(&[("writer", "Ada Quill#7", WHOLE)]);
    assert_eq!(numbers(&[print.clone(), often]), set(&[&["1", "7"]]));
    // Neither prints it most.
    let tape = printing(tape, &["Holt", "Holt", "Ada Quill"]);
    assert_eq!(numbers(&[print, tape]), set(&[&["1", "7"]]));
}

/// Whoever has the name that is printed most is the one, and no other joins
/// them by a name that is printed seldom, of whichever source.
#[test]
fn most_printed_name_goes_before_any_other() {
    let tape = printing(
        recorded(&[
            ("writer", "Ada Quill#7", WHOLE),
            ("writer", "Ada Quill#7", on(&[1])),
            ("mixing", "Ada Quill#7", WHOLE),
        ]),
        &["Ada Quill", "Ada Quill", "Quill"],
    );
    let print = edition(&[("player", "Ada Quill#1", WHOLE)]);
    for source in ["print", "press"] {
        let mut other = edition(&[
            ("player", "", WHOLE),
            ("player", "", WHOLE),
            ("player", "", WHOLE),
        ]);
        other.id.scheme = format!("{source}:release");
        for credit in &mut other.credits {
            credit.person = person(source, "Bram Vale#2");
        }
        let other = printing(other, &["Bram Vale", "Bram Vale", "Quill"]);
        let found = numbers(&[print.clone(), other, tape.clone()]);
        assert_eq!(found, set(&[&["1", "7"], &["2"]]), "{source}");
    }
}

/// A name of several joins nobody, also one that is not printed most.
#[test]
fn own_name_of_two_joins_nobody() {
    let two = printing(
        edition(&[
            ("player", "Ada Quill#1", WHOLE),
            ("player", "Ada Quill#2", WHOLE),
        ]),
        &["Quill", "A. Quill"],
    );
    assert_eq!(numbers(std::slice::from_ref(&two)), set(&[&["1"], &["2"]]));
    let tape = recorded(&[("writer", "Ada Quill#7", WHOLE)]);
    assert_eq!(numbers(&[two, tape]), set(&[&["1"], &["2"], &["7"]]));
}

/// Some characters count as letters, and nothing is left of them in plain form.
/// That is no name that two could share.
#[test]
fn name_that_is_empty_in_plain_form_joins_nobody() {
    let [mark, other] = ["\u{ff9e}", "\u{ff9f}"];
    let print = |own: &str, names: [&str; 3]| {
        let who = format!("{own}#1");
        let credits = [0, 1, 2].map(|at| ("writer", &*who, on(&[at])));
        printing(edition(&credits), &names)
    };
    let tape = |own: &str, names: [&str; 3]| {
        let who = format!("{own}#7");
        let credits = [0, 1, 2].map(|at| ("writer", &*who, on(&[at])));
        printing(recorded(&credits), &names)
    };
    let (ada, ivo) = ("Ada Quill", "Ivo Vale");
    for (print, tape) in [
        // As their own names, as names that are seldom printed, and as those
        // that are printed most.
        (print(mark, [ada; 3]), tape(other, [ivo; 3])),
        (print(ada, [ada, ada, mark]), tape(ivo, [ivo, ivo, other])),
        (print(ada, [mark; 3]), tape(ivo, [other; 3])),
    ] {
        assert_eq!(numbers(&[print, tape]), set(&[&["1"], &["7"]]));
    }
}

/// Their own name is compared, and is no name that anything prints.
#[test]
fn own_name_is_not_counted_as_printed() {
    let print = printing(edition(&[("player", "Ada Quill#1", WHOLE)]), &["Quill"]);
    // Work on one edition names nobody, so the print does.
    let tape = recorded(&[("artwork", "Ada Quill#7", WHOLE)]);
    let merged = merge_all(&[print.clone(), tape.clone()]);
    let player = only(&merged, "player");
    assert_eq!((player.keys.len(), &*player.name), (2, "Quill"));
    // It comes first by alphabet, and would be the most printed of two.
    let mut both = tape;
    both.credits[0].class = "writer".to_owned();
    both.credits.push(Credit {
        person: person("tape", "Quill#8"),
        ..both.credits[0].clone()
    });
    assert_eq!(numbers(&[print, both]), set(&[&["1", "8"], &["7"]]));
}

/// A sleeve may have a real name where the source has nobody in particular.
#[test]
fn nobody_in_particular_is_joined_by_no_seldom_name() {
    let mut print = printing(
        edition(&[
            ("writer", "Traditional#1", on(&[0])),
            ("writer", "Traditional#1", on(&[1])),
            ("writer", "Traditional#1", on(&[2])),
        ]),
        &["Traditional", "Traditional", "Ada Quill"],
    );
    for credit in &mut print.credits {
        credit.person.placeholder = true;
    }
    let tape = recorded(&[("player", "Ada Quill#7", WHOLE)]);
    let merged = merge_all(&[print, tape]);
    let [writer, player] = ["writer", "player"].map(|class| only(&merged, class));
    assert_eq!((writer.keys.len(), writer.placeholder), (1, true));
    assert_eq!((player.keys.len(), player.placeholder), (1, false));
}

#[test]
fn twins_that_no_name_tells_to_be_one_stay_apart() {
    let tape = recorded(&[("writer", "Ada Quill#7", WHOLE)]);
    let apart = |print: Release, tape: &Release| {
        let merged = merge_all(&[print, tape.clone()]);
        let people: Vec<_> = merged.into_values().flatten().collect();
        assert!(people.iter().all(|of| of.keys.len() == 1), "{people:?}");
        people.iter().filter(|of| of.same_name).count()
    };
    // Two of the name in one source.
    let two = edition(&[
        ("player", "Ada Quill#1", WHOLE),
        ("player", "Ada Quill#2", WHOLE),
    ]);
    assert_eq!(apart(two, &tape), 3);
    // Another name in plain form, be it by one letter.
    for near in ["Adah Quill#1", "A. Quill#1", "A.Quill#1"] {
        let near = edition(&[("player", near, WHOLE)]);
        assert_eq!(apart(near, &tape), 0);
    }
    // A third of the name, however each is written.
    let two = edition(&[
        ("player", "Ada-Quill#1", WHOLE),
        ("player", "Ada Quíll#2", WHOLE),
    ]);
    assert_eq!(apart(two, &tape), 0);
    // Two of the name in one source, though the album credits only one.
    let mut two = edition(&[("player", "Ada Quill#1", WHOLE)]);
    two.acts.push(person("print", "Ada Quill#2"));
    assert_eq!(apart(two, &tape), 2);
    // Two identifiers of one service, which knows them apart.
    let mut same_service = edition(&[("player", "Ada Quill#1", WHOLE)]);
    same_service.credits[0].person = person("tape", "Ada Quill#8");
    assert_eq!(apart(same_service, &tape), 2);
    // Two that one source names, whatever their identifiers.
    let mut one_source = edition(&[("player", "Ada Quill#1", WHOLE)]);
    one_source.credits.push(Credit {
        person: person("tape", "Ada Quill#7"),
        ..one_source.credits[0].clone()
    });
    assert_eq!(apart(one_source, &recorded(&[])), 2);
    // Two without identifiers, who are not of one name themselves.
    let mut initials = edition(&[("player", "Adam Quill", WHOLE)]);
    initials.credits[0].person.printed = "A. Quill".to_owned();
    let mut unnumbered = recorded(&[("writer", "Ada Quill", WHOLE)]);
    unnumbered.credits[0].person.printed = "A. Quill".to_owned();
    assert_eq!(apart(initials, &unnumbered), 2);
    // An act with only a name, which may be somebody else.
    let named_act = act(recorded(&[]), "Ada Quill");
    let print = edition(&[("player", "Ada Quill#1", WHOLE)]);
    assert_eq!(apart(print.clone(), &named_act), 0);
    // One key that two sources print two names for, each somebody else's.
    let from = |source: &str, class, service, who| {
        let mut release = edition(&[(class, "", WHOLE)]);
        release.id.scheme = format!("{source}:release");
        release.credits[0].person = person(service, who);
        release
    };
    let releases = [
        print,
        from("press", "artwork", "print", "Quill, A.#5"),
        from("acetate", "mastering", "disc", "Quill, A.#7"),
        from("vault", "mixing", "disc", "Ada Quill#7"),
    ];
    let merged = merge_all(&releases);
    let people: Vec<_> = merged.into_values().flatten().collect();
    assert_eq!(people.len(), 4);
    assert!(people.iter().all(|of| of.keys.len() == 1), "{people:?}");
    // Two that print nothing to go by, and whose own names are not one either.
    for nothing in NOTHING {
        for own in ["Ivo", nothing] {
            let blank = edition(&[("player", &format!("{own}#1"), WHOLE)]);
            let blank = printing(blank, &[nothing]);
            let blank_tape = recorded(&[("writer", &format!("{nothing}#7"), WHOLE)]);
            assert_eq!(apart(blank, &blank_tape), 2, "{nothing:?}");
        }
    }
    // Their own name is something to go by.
    let blank = printing(edition(&[("player", "Ada Quill#1", WHOLE)]), &["-"]);
    let blank_tape = printing(tape.clone(), &["-"]);
    assert_eq!(numbers(&[blank, blank_tape]), set(&[&["1", "7"]]));
}

/// With this number.
fn numbered(mut release: Release, number: &str) -> Release {
    release.id.value = number.to_owned();
    release
}

#[test]
fn edition_votes_once() {
    let wren = numbered(edition(&[("producer", "Wren#1", WHOLE)]), "1");
    let ivo = |number| numbered(edition(&[("producer", "Ivo#2", WHOLE)]), number);
    let releases = [wren.clone(), wren.clone(), wren, ivo("2"), ivo("3")];
    check(&releases, "producer", &[("Ivo", WHOLE)]);
    // So one that is given twice does not fill a class as two do.
    let other = numbered(longer(&[("player", "Bram#1", WHOLE)]), "4");
    check(&[other.clone(), other.clone()], "player", &[]);
    let two = [other.clone(), numbered(other, "5")];
    check(&two, "player", &[("Bram", WHOLE)]);
}

#[test]
fn same_copy_of_an_edition_is_kept_in_any_order() {
    let copy = |credits: &[(&str, &str, Scope)]| numbered(edition(credits), "1");
    let ada = |places: &[usize]| ("player", "Ada#1", on(places));
    let long = copy(&[ada(&[0, 2]), ("player", "Zen#3", on(&[3]))]);
    let turned = copy(&[("player", "Zen#3", on(&[3])), ada(&[0, 2])]);
    let bee = copy(&[("player", "Bee#2", on(&[1]))]);
    // The order of credits, of places and of acts.
    let acts = act(act(copy(&[ada(&[0])]), "Ada#1"), "Zen#3");
    let turned_acts = act(act(copy(&[ada(&[0])]), "Zen#3"), "Ada#1");
    for (one, same, other) in [
        (&long, &turned, &bee),
        (
            &copy(&[ada(&[0, 2])]),
            &copy(&[ada(&[2, 0, 2])]),
            &copy(&[ada(&[1])]),
        ),
        (&acts, &turned_acts, &act(bee.clone(), "Bee#2")),
        // A place twice is that place once.
        (
            &copy(&[ada(&[0, 2])]),
            &copy(&[ada(&[0, 0, 2])]),
            &copy(&[ada(&[0, 1])]),
        ),
    ] {
        let kept = credited(&[one.clone(), other.clone()], "player");
        for one in [one, same] {
            let pair = [one.clone(), other.clone()];
            assert_eq!(credited(&pair, "player"), kept, "{one:?}");
            let pair = [other.clone(), one.clone()];
            assert_eq!(credited(&pair, "player"), kept, "{one:?}");
        }
    }
    // Of two that say the same, the places are of the same one, too.
    let first = merge_all(&[long.clone(), turned.clone()]);
    assert_eq!(merge_all(&[turned, long]), first);
}

#[test]
fn person_lists_the_credits_that_are_of_them() {
    let mut print = numbered(
        edition(&[
            ("writer", "Ivo#2", WHOLE),
            ("player", "Ada Quill", on(&[0])),
            ("kite flying", "Ada Quill#1", WHOLE),
        ]),
        "20",
    );
    print.credits[1].person.printed = "A. Quill".to_owned();
    // Also in a release and a class that had no say.
    let other = numbered(longer(&[("mastering", "Ada Quill#1", WHOLE)]), "3");
    let tape = recorded(&[
        ("other", "Odile#8", WHOLE),
        ("player", "Ada Quill#7", WHOLE),
    ]);
    let merged = merge_all(&[print, other, numbered(tape, "5")]);
    let from = |scheme: &str, number: &str, place| SourceCredit {
        evidence: match scheme {
            "tape:release" => Evidence::Recordings,
            _ => Evidence::Edition,
        },
        release: id(scheme, number),
        place,
    };
    let quill = [
        from("print:release", "20", 1),
        from("print:release", "20", 2),
        from("print:release", "3", 0),
        from("tape:release", "5", 1),
    ];
    assert_eq!(only(&merged, "player").credits, quill);
    assert_eq!(only(&merged, "kite flying").credits, quill);
    let ivo = [from("print:release", "20", 0)];
    assert_eq!(only(&merged, "writer").credits, ivo);
}

#[test]
fn credit_says_what_its_release_is_evidence_of() {
    let mut print = edition(&[("player", "Ada Quill#1", WHOLE)]);
    let mut tape = recorded(&[("writer", "Ada Quill#7", WHOLE)]);
    let mut merge_as = |printed: &str, taped: &str| {
        (print.id, tape.id) = (id(printed, "1"), id(taped, "1"));
        merge(&TITLES, std::slice::from_ref(&print), Some(&tape))
    };
    let of = |evidence, scheme| SourceCredit {
        evidence,
        release: id(scheme, "1"),
        place: 0,
    };
    // Of two people, by one identifier.
    let merged = merge_as("one", "one");
    let player = [of(Evidence::Edition, "one")];
    assert_eq!(only(&merged, "player").credits, player);
    let writer = [of(Evidence::Recordings, "one")];
    assert_eq!(only(&merged, "writer").credits, writer);
    // Of one: the edition first, whatever the schemes are called.
    for (printed, taped) in [("a", "b"), ("b", "a")] {
        let merged = merge_as(printed, taped);
        let expected = [
            of(Evidence::Edition, printed),
            of(Evidence::Recordings, taped),
        ];
        assert_eq!(only(&merged, "player").credits, expected);
    }
}

/// Evidence with something of each rule.
fn mixed() -> Vec<Release> {
    let nobody = "[traditional]#9";
    let mut releases = vec![
        act(
            edition(&[
                ("writer", "Moss Arcade#5", WHOLE),
                ("player", "Bram#1", on(&[0, 1])),
                ("player", "Ada Quill#2", on(&[2])),
                ("artwork", "Lena#4", WHOLE),
            ]),
            "Moss Arcade#5",
        ),
        edition(&[("player", "Bram#1", on(&[1])), ("artwork", "Pim#3", WHOLE)]),
        longer(&[("mixing", "Ivo#6", WHOLE), ("player", "Pim#3", WHOLE)]),
        longer(&[("mixing", "Ivo#6", on(&[4, 1]))]),
        recorded(&[
            ("writer", "Odile#7", on(&[1])),
            ("writer", nobody, on(&[3])),
            ("producer", "Ada Quill#8", WHOLE),
        ]),
    ];
    for (number, release) in (1..).zip(&mut releases) {
        release.id.value = format!("{number}");
    }
    releases
}

/// Without the places that credits have in their releases.
fn placeless(mut merged: Credits) -> Credits {
    for of in merged.values_mut().flatten() {
        of.credits.iter_mut().for_each(|credit| credit.place = 0);
    }
    merged
}

#[test]
fn order_of_the_evidence_changes_nothing() {
    let expected = placeless(merge_all(&mixed()));
    assert_eq!(expected.len(), 5);
    let mut turned = mixed();
    for _ in 0..turned.len() {
        turned.rotate_left(1);
        for release in &mut turned {
            release.credits.reverse();
        }
        assert_eq!(placeless(merge_all(&turned)), expected);
        let twice = turned.iter().filter(|of| of.id.scheme != "tape:release");
        let twice = [twice.cloned().collect(), mixed()].concat();
        assert_eq!(placeless(merge_all(&twice)), expected);
    }
}

#[test]
fn name_of_a_source_changes_nothing() {
    let without_ids = |mut merged: Credits| {
        for of in merged.values_mut().flatten() {
            of.credits.clear();
        }
        merged
    };
    let mut releases = mixed();
    let tape = releases.pop().unwrap();
    let expected = without_ids(merge(&TITLES, &releases, Some(&tape)));
    for (print, taped) in [("a", "z"), ("z", "a")] {
        let (mut releases, mut tape) = (releases.clone(), tape.clone());
        for release in &mut releases {
            release.id.scheme = print.to_owned();
        }
        tape.id.scheme = taped.to_owned();
        let found = merge(&TITLES, &releases, Some(&tape));
        assert_eq!(without_ids(found), expected);
    }
}

#[test]
fn no_evidence_or_no_titles_credits_nobody_on_tracks() {
    assert_eq!(merge_all(&[]), Credits::new());
    // Files without titles match no edition, which still fill the studio.
    let print = edition(&[
        ("player", "Bram#1", on(&[0])),
        ("producer", "Wren#2", WHOLE),
    ]);
    let merged = merged_for(&["", ""], &[print.clone(), print]);
    assert_eq!(merged.keys().collect::<Vec<_>>(), ["producer"]);
}

#[test]
fn roles_do_not_decide_between_copies_that_differ_otherwise() {
    let copy = |credits: &[(&str, &str, Scope)]| {
        let credits: Vec<_> = credits
            .iter()
            .map(|(who, _, on)| ("player", *who, on.clone()))
            .collect();
        edition(&credits)
    };
    let check = |one: &[(&str, &str, Scope)], two: &[(&str, &str, Scope)], expected| {
        let mut copies = [one, two].map(|said| {
            let mut copy = copy(said);
            for (credit, (_, role, _)) in copy.credits.iter_mut().zip(said) {
                credit.role.name = (*role).to_owned();
            }
            copy
        });
        for copy in &mut copies {
            copy.id.value = "1".to_owned();
        }
        self::check(&copies, "player", expected);
        copies.reverse();
        self::check(&copies, "player", expected);
    };
    // By what they are credited on, though the other role is first.
    check(
        &[("Ada#1", "Zither", WHOLE)],
        &[("Ada#1", "Cello", on(&[]))],
        &[("Ada", WHOLE)],
    );
    // And by who else is credited.
    check(
        &[("Ada#1", "Zither", WHOLE), ("Bea#2", "Harp", WHOLE)],
        &[("Ada#1", "Cello", WHOLE), ("Cara#3", "Harp", WHOLE)],
        &[("Ada", WHOLE), ("Bea", WHOLE)],
    );
}

#[test]
fn copies_in_another_order_are_picked_from_without_their_roles() {
    let copy = |who: [&str; 3], role: &str| {
        let mut copy = edition(&who.map(|of| ("player", of, WHOLE)));
        copy.id.value = "1".to_owned();
        copy.credits[0].role.name = role.to_owned();
        copy
    };
    let one = copy(["Ada#1", "Bea#2", "Cara#3"], "Zither");
    let two = copy(["Ada#1", "Cara#3", "Bea#2"], "Cello");
    for copies in [[one.clone(), two.clone()], [two, one]] {
        let merged = merge_all(&copies);
        let places = merged["player"].iter().map(|of| of.credits[0].place);
        assert_eq!(places.collect::<Vec<_>>(), [0, 1, 2]);
    }
    // The role decides when nothing else differs.
    let one = copy(["Ada#1", "Bea#2", "Cara#3"], "Zither");
    let two = copy(["Ada#1", "Bea#2", "Cara#3"], "Cello");
    for copies in [[one.clone(), two.clone()], [two, one]] {
        assert_eq!(each_once(&copies)[0].credits[0].role.name, "Cello");
    }
}
