use super::words::{Mark, Marks};
use super::*;
use crate::credits::{Credit, Person, Qualifier, Role, Track, Verified, merge};
use crate::identify::Identifier;

/// The album's four tracks.
const TITLES: [&str; 4] = ["Low Sun", "Relay", "Harbour Lights", "Quarry Road"];

/// The schemes of a source of text roles and of one of typed roles.
const PRINT: &str = "discogs:release";
const TAPE: &str = "musicbrainz:release";

const WHOLE: Scope = Scope::Album;

/// The files of the sources that have one.
const FILES: [&str; 2] = [
    include_str!("../../../../ritornel-discogs/src/words.toml"),
    include_str!("../../../../ritornel-musicbrainz/src/words.toml"),
];

/// A credit by its class, "name#ID" of whom, role and scope.
type Said<'a> = (&'a str, &'a str, &'a str, Scope);

fn on(places: &[usize]) -> Scope {
    Scope::Tracks(places.to_vec())
}

/// A role such as `Guitar [Lead]` or `instrument [guitar] [task=bells]`.
fn role(text: &str) -> Role {
    let mut parts = text.split(" [").map(|part| part.trim_end_matches(']'));
    let name = parts.next().unwrap().to_owned();
    let qualifiers = parts.map(|part| {
        let (name, value) = part.split_once('=').unwrap_or((part, ""));
        Qualifier {
            name: name.to_owned(),
            value: (!value.is_empty()).then(|| value.to_owned()),
        }
    });
    Role {
        name,
        qualifiers: qualifiers.collect(),
    }
}

fn release(scheme: &str, value: &str, titles: &[&str], credits: &[Said]) -> Release {
    let id = |scheme: &str, value: &str| Identifier {
        scheme: scheme.to_owned(),
        value: value.to_owned(),
    };
    let tracks = titles.iter().map(|title| Track {
        title: (*title).to_owned(),
        heading: false,
    });
    let credits = credits.iter().map(|(class, who, said, scope)| {
        let (name, number) = who.split_once('#').unwrap_or((who, ""));
        Credit {
            person: Person {
                id: (!number.is_empty()).then(|| id("tin:artist", number)),
                name: name.to_owned(),
                printed: name.to_owned(),
                placeholder: name.starts_with('['),
            },
            class: (*class).to_owned(),
            role: role(said),
            scope: scope.clone(),
        }
    });
    Release {
        id: id(scheme, value),
        acts: Vec::new(),
        tracks: tracks.collect(),
        credits: credits.collect(),
    }
}

/// Editions with the album's tracks.
fn editions(credits: &[&[Said]]) -> Vec<Release> {
    let editions = (1..).zip(credits);
    let editions = editions.map(|(number, of)| release(PRINT, &format!("{number}"), &TITLES, of));
    editions.collect()
}

fn page_of(editions: &[Release], recordings: Option<&Release>) -> Page {
    let words = Words::read(&FILES).unwrap();
    let credits = merge(&TITLES, editions, recordings, &[]);
    arrange(
        &credits,
        &TITLES,
        editions,
        recordings,
        &words,
        &BandLineup::default(),
        &BTreeMap::new(),
    )
}

/// The page of an album with one edition.
fn page(credits: &[Said]) -> Page {
    page_of(&editions(&[credits]), None)
}

/// The words for what somebody did.
fn texts(entry: &Entry) -> Vec<&str> {
    entry.roles.iter().map(|of| of.text.as_str()).collect()
}

/// Tracks as an entry has them.
fn at(places: &[usize]) -> BTreeSet<usize> {
    places.iter().copied().collect()
}

/// The names under each heading.
fn names(page: &Page) -> Vec<(Heading, Vec<&str>)> {
    let sections = page.first.iter().chain(&page.later);
    let names = sections.map(|of| {
        let names = of.entries.iter().map(|of| of.name.as_str());
        (of.heading, names.collect())
    });
    names.collect()
}

/// The entry of a page that has one.
fn only(page: &Page) -> &Entry {
    let sections = page.first.iter().chain(&page.later);
    let entries: Vec<_> = sections.flat_map(|of| &of.entries).collect();
    let [entry] = entries[..] else {
        panic!("not one entry: {page:?}");
    };
    entry
}

/// The roles of one person whom these editions and recordings credit.
fn roles(printed: &[&[Said]], recorded: &[Said]) -> Vec<String> {
    let recorded = release(TAPE, "1", &TITLES, recorded);
    let page = page_of(&editions(printed), Some(&recorded));
    let texts = texts(only(&page)).into_iter();
    texts.map(str::to_owned).collect()
}

/// What one role is called in a class, and where it goes in production.
fn worded(scheme: &str, class: &str, text: &str) -> (String, Rank) {
    let words = Words::read(&FILES).unwrap();
    let words = words.of(scheme);
    let (terms, marks) = words.read(&role(text), class);
    let [terms] = &terms[..] else {
        panic!("not one role: {text}");
    };
    let word = words.word(terms, class);
    (word.label(&marks), word.rank(&marks))
}

#[test]
fn each_class_has_its_heading() {
    let page = page(&[
        ("pressing", "Una#10", "Lacquer Cut By", WHOLE),
        ("pressing", "Una#10", "Liner Notes", WHOLE),
        ("business", "Tove#9", "A&R", WHOLE),
        ("artwork", "Sten#8", "Design", WHOLE),
        ("recording", "Runa#7", "Engineer [Assistant]", WHOLE),
        // One that nobody knows, and a source's own word for no class.
        ("weather", "Odd#6", "Barometer", WHOLE),
        ("other", "Vera#11", "Thanks To", WHOLE),
        ("mastering", "Nils#5", "Mastered By", WHOLE),
        ("mixing", "Mona#4", "Mixed By", WHOLE),
        ("recording", "Lars#3", "Recorded By", WHOLE),
        ("producer", "Kari#2", "Producer", WHOLE),
        ("writer", "Jon#1", "Written-By", WHOLE),
        ("player", "Ida#0", "Cello", WHOLE),
    ]);
    let expected = [
        (Heading::Performers, vec!["Ida"]),
        (Heading::Writing, vec!["Jon"]),
        (
            Heading::ProductionAndSound,
            vec!["Kari", "Mona", "Lars", "Nils"],
        ),
        (Heading::Assistants, vec!["Runa"]),
        (Heading::Artwork, vec!["Sten"]),
        (Heading::Business, vec!["Tove"]),
        (Heading::Pressing, vec!["Una"]),
    ];
    assert_eq!(names(&page), expected);
    assert_eq!(page.later.last().unwrap().heading, Heading::Pressing);
}

#[test]
fn person_has_one_entry_under_each_heading() {
    let page = page(&[
        ("player", "Ida#1", "Cello", WHOLE),
        ("mixing", "Ida#1", "Mixed By", WHOLE),
        ("mixing", "Ida#1", "Programmed By", WHOLE),
        ("recording", "Ida#1", "Programmed By", WHOLE),
        ("producer", "Ida#1", "Producer", WHOLE),
    ]);
    let headings = [Heading::Performers, Heading::ProductionAndSound];
    assert_eq!(names(&page), headings.map(|of| (of, vec!["Ida"])));
    // By class, and each once.
    assert_eq!(
        texts(&page.first[1].entries[0]),
        ["Producer", "Programming", "Mixing engineer"]
    );
}

#[test]
fn people_of_one_name_have_their_own_entries() {
    let page = page(&[
        ("player", "Ida#2", "Cello", WHOLE),
        ("player", "Ida#1", "Zither", WHOLE),
        ("player", "[traditional]#3", "Lute", WHOLE),
    ]);
    let entries = page.first[0].entries.iter();
    let entries = entries.map(|of| (&*of.name, &*of.roles[0].text, of.same_name, of.placeholder));
    // Those that nothing else tells apart go by their identifiers.
    assert_eq!(
        entries.collect::<Vec<_>>(),
        [
            ("Ida", "Zither", true, false),
            ("Ida", "Cello", true, false),
            ("[traditional]", "Lute", false, true),
        ]
    );
}

/// Whoever is on no page is nobody that a reader could take for another there.
#[test]
fn name_is_shared_only_with_people_who_are_shown() {
    let shares = |other: (&str, &str)| {
        let (class, role) = other;
        let page = page(&[
            ("player", "Ida#1", "Zither", WHOLE),
            (class, "Ida#2", role, WHOLE),
        ]);
        page.first[0].entries[0].same_name
    };
    assert!(!shares(("other", "Thanks To")));
    assert!(!shares(("weather", "Barometer")));
    assert!(shares(("pressing", "Lacquer Cut By")));
    assert!(shares(("artwork", "Design")));
}

/// The words for a class are marked, unless somebody says the same.
#[test]
fn role_that_nobody_names_is_implied() {
    let implied = |credits: &[Said]| {
        let page = page(credits);
        let roles = only(&page).roles.iter();
        roles
            .map(|of| (of.text.clone(), of.implied))
            .collect::<Vec<_>>()
    };
    let role = |text: &str, is_implied| (text.to_owned(), is_implied);
    assert_eq!(
        implied(&[("player", "Ida#1", "Performer", WHOLE)]),
        [role("Performer", true)]
    );
    assert_eq!(
        implied(&[("player", "Ida#1", "Cello", WHOLE)]),
        [role("Cello", false)]
    );
    assert_eq!(
        implied(&[("artwork", "Ida#1", "Artwork", WHOLE)]),
        [role("Artwork", false)]
    );
}

/// The releases of an entry are those whose credits put it there.
#[test]
fn entry_is_from_the_releases_that_say_so() {
    let ida = || ("player", "Ida#1", "Cello", WHOLE);
    let vague = || ("player", "Ida#1", "Performer", WHOLE);
    let una = || ("player", "Una#2", "Lute", WHOLE);
    let from = |printed: &[&[Said]], recorded: &[Said]| {
        let tape = release(TAPE, "9", &TITLES, recorded);
        let page = page_of(&editions(printed), Some(&tape));
        let entries = &page.first[0].entries;
        let entry = entries.iter().find(|of| of.name == "Ida").unwrap();
        let releases = entry.releases.iter().map(|of| of.value.clone());
        releases.collect::<Vec<_>>()
    };
    // Two editions credit her, and one says nothing of her.
    let printed: [&[Said]; 3] = [&[ida()], &[ida(), una()], &[una()]];
    assert_eq!(from(&printed, &[]), ["1", "2"]);
    // The recordings say the same, or have her on more tracks.
    assert_eq!(from(&printed, &[ida()]), ["1", "2", "9"]);
    let first = [("player", "Ida#1", "Cello", on(&[0]))];
    let present = [("player", "Ida#1", "performer", WHOLE)];
    assert_eq!(from(&[&first], &present), ["1", "9"]);
    assert_eq!(from(&[&[ida()]], &present), ["1"]);
    // They name what the editions leave open.
    assert_eq!(from(&[&[vague()]], &[ida()]), ["1", "9"]);
    // They alone credit her.
    assert_eq!(
        from(&[&[("artwork", "Una#2", "Design", WHOLE)]], &[ida()]),
        ["9"]
    );
}

#[test]
fn assistants_are_those_who_did_nothing_else_in_a_class() {
    for (credits, expected) in [
        (
            &[("recording", "Engineer [Assistant]")][..],
            &[Heading::Assistants][..],
        ),
        (
            &[("recording", "Assistant Engineer")],
            &[Heading::Assistants],
        ),
        (
            &[("mastering", "Mastered By [Assistant]")],
            &[Heading::Assistants],
        ),
        (
            &[
                ("recording", "Engineer [Assistant]"),
                ("mixing", "Mixed By [Asst.]"),
            ],
            &[Heading::Assistants],
        ),
        (
            &[
                ("recording", "Engineer [Assistant]"),
                ("recording", "Tape Op"),
            ],
            &[Heading::ProductionAndSound],
        ),
        // By class: one entry for the work, and one for the help.
        (
            &[
                ("recording", "Engineer [Assistant]"),
                ("mixing", "Mixed By"),
            ],
            &[Heading::ProductionAndSound, Heading::Assistants],
        ),
        (
            &[("recording", "Engineer [Second]")],
            &[Heading::Assistants],
        ),
        (&[("recording", "Second Engineer")], &[Heading::Assistants]),
        (
            &[
                ("recording", "Second Engineer"),
                ("recording", "Recorded By"),
            ],
            &[Heading::ProductionAndSound],
        ),
        (
            &[("recording", "Second Engineer"), ("mixing", "Mixed By")],
            &[Heading::ProductionAndSound, Heading::Assistants],
        ),
        (
            &[("producer", "Assistant Producer")],
            &[Heading::Assistants],
        ),
        (
            &[("producer", "Producer [Assistant]")],
            &[Heading::Assistants],
        ),
        (
            &[("producer", "Assistant Producer"), ("producer", "Producer")],
            &[Heading::ProductionAndSound],
        ),
        (&[("recording", "Studio Assistant")], &[Heading::Assistants]),
        (
            &[("producer", "Production Assistant")],
            &[Heading::Assistants],
        ),
        (&[("producer", "Asst. Producer")], &[Heading::Assistants]),
        // Only work on the sound has assistants of its own.
        (&[("artwork", "Design [Assistant]")], &[Heading::Artwork]),
        (
            &[("business", "Management [Assistant]")],
            &[Heading::Business],
        ),
        // Nor does a word do what only a mark does.
        (
            &[("recording", "Assistant Vane")],
            &[Heading::ProductionAndSound],
        ),
    ] {
        let credits = credits
            .iter()
            .map(|(class, of)| (*class, "Runa#1", *of, WHOLE));
        let page = page(&credits.collect::<Vec<_>>());
        let headings: Vec<_> = names(&page).into_iter().map(|(of, _)| of).collect();
        assert_eq!(headings, expected, "{page:?}");
    }
}

#[test]
fn entry_has_each_track_once() {
    let all = at(&[0, 1, 2, 3]);
    for (scopes, expected) in [
        (&[on(&[0])][..], at(&[0])),
        (&[on(&[0, 1]), on(&[1, 2])], at(&[0, 1, 2])),
        (&[on(&[0, 1]), on(&[2, 3])], all.clone()),
        (&[on(&[0]), WHOLE], all.clone()),
        (&[WHOLE], all),
        // On tracks that the source could not make out.
        (&[on(&[])], at(&[])),
        (&[on(&[]), on(&[2])], at(&[2])),
    ] {
        // Under one heading, whichever the classes.
        let classes = ["recording", "mixing"].into_iter().zip(scopes);
        let credits = classes.map(|(class, of)| (class, "Lars#1", "Edited By", of.clone()));
        let page = page(&credits.collect::<Vec<_>>());
        assert_eq!(only(&page).tracks, expected, "{scopes:?}");
        assert_eq!(page.tracks, 4);
    }
}

#[test]
fn role_has_its_own_tracks_and_basis() {
    let said = |text: &str, tracks: &[usize], basis: &[Basis]| EntryRole {
        text: text.to_owned(),
        tracks: at(tracks),
        basis: basis.iter().copied().collect(),
        // The word for the class.
        implied: text == "Performer",
    };
    let entry = |printed: &[Said], recorded: &[Said]| {
        let recorded = release(TAPE, "1", &TITLES, recorded);
        only(&page_of(&editions(&[printed]), Some(&recorded))).clone()
    };
    let (print, tape) = (Basis::Compatible, Basis::Recordings);
    let ida = |role, scope| ("player", "Ida#1", role, scope);
    let printed = [
        ida("Performer", WHOLE),
        ida("Cello", on(&[1, 2])),
        ida("Lute", on(&[2])),
    ];
    let found = entry(&printed, &[]);
    let expected = [
        said("Cello", &[1, 2], &[print]),
        said("Lute", &[2], &[print]),
    ];
    // They are on the others too, and nobody says what they did there.
    assert_eq!(
        (found.roles, found.tracks),
        (expected.to_vec(), at(&[0, 1, 2, 3]))
    );
    // What the recordings say of somebody whom an edition credits.
    let found = entry(
        &[ida("Featuring", on(&[0, 1]))],
        &[ida("instrument [viola]", on(&[1]))],
    );
    let expected = [
        said("Featured", &[0, 1], &[print]),
        said("Viola", &[1], &[tape]),
    ];
    assert_eq!(found.roles, expected);
    // Nobody says what they did, or on which tracks.
    let found = entry(&[ida("Performer", on(&[3]))], &[]);
    assert_eq!(found.roles, [said("Performer", &[3], &[print])]);
    let found = entry(&[ida("Cello", on(&[]))], &[]);
    assert_eq!(found.roles, [said("Cello", &[], &[print])]);
    assert_eq!(found.tracks, at(&[]));
    let found = entry(&[], &[ida("instrument [viola]", on(&[]))]);
    assert_eq!(found.roles, [said("Viola", &[], &[tape])]);
    // Two roles by one name.
    let printed = [
        ("writer", "Ida#1", "Written-By", on(&[0])),
        ("writer", "Ida#1", "Songwriter", on(&[2])),
    ];
    let found = entry(&printed, &[]);
    assert_eq!(found.roles, [said("Writer", &[0, 2], &[print])]);
    // One role in two classes under a heading.
    let found = entry(
        &[("recording", "Ida#1", "Edited By", on(&[0]))],
        &[("mixing", "Ida#1", "editor", on(&[1]))],
    );
    assert_eq!(found.roles, [said("Editor", &[0, 1], &[print, tape])]);
}

#[test]
fn production_goes_by_rank_then_tracks_then_name() {
    let page = page(&[
        ("recording", "A#1", "Engineer [Additional]", WHOLE),
        ("recording", "B#2", "Edited By", WHOLE),
        ("mastering", "C#3", "Mastered By", WHOLE),
        ("recording", "D#4", "Recorded By", WHOLE),
        ("mixing", "E#5", "Mixed By", WHOLE),
        ("producer", "F#6", "Co-Producer", WHOLE),
        ("producer", "G#7", "Producer", on(&[0])),
        ("producer", "Î#8", "Producer", on(&[1, 2])),
        ("producer", "H#9", "Producer", on(&[2, 3])),
        ("producer", "J#10", "Producer", on(&[])),
        // By the highest of their roles.
        ("mastering", "K#11", "Mastered By", WHOLE),
        ("producer", "K#11", "Producer", on(&[0])),
    ]);
    let expected = ["K", "H", "Î", "G", "J", "F", "E", "D", "C", "B", "A"];
    assert_eq!(
        names(&page),
        [(Heading::ProductionAndSound, expected.to_vec())]
    );
}

#[test]
fn other_headings_go_by_tracks_then_name() {
    let page = page(&[
        ("player", "Wim#1", "Cello [Additional]", WHOLE),
        ("player", "the Vane#2", "Cello", on(&[0, 1])),
        ("player", "Una#3", "Cello", on(&[2, 3])),
        ("player", "Åse#4", "Cello", on(&[2, 3])),
        ("player", "Bo#5", "Cello", on(&[2])),
    ]);
    let expected = vec!["Wim", "Åse", "Una", "the Vane", "Bo"];
    assert_eq!(names(&page), [(Heading::Performers, expected)]);
}

#[test]
fn headings_of_less_interest_come_later() {
    let page = page(&[
        ("writer", "Ada#1", "Written-By", WHOLE),
        ("recording", "Bo#2", "Recorded By", WHOLE),
        ("recording", "Fay#6", "Engineer [Assistant]", WHOLE),
        ("artwork", "Eli#5", "Design", WHOLE),
    ]);
    let headings = |of: &[Section]| of.iter().map(|of| of.heading).collect::<Vec<_>>();
    assert_eq!(
        headings(&page.first),
        [Heading::Writing, Heading::ProductionAndSound]
    );
    assert_eq!(
        headings(&page.later),
        [Heading::Assistants, Heading::Artwork]
    );
}

#[test]
fn album_without_credits_has_an_empty_page() {
    let empty = Page {
        tracks: 4,
        lead: Vec::new(),
        first: Vec::new(),
        later: Vec::new(),
    };
    assert_eq!(page_of(&[], None), empty);
    assert_eq!(page(&[("other", "Vera#1", "Thanks To", WHOLE)]), empty);
}

#[test]
fn text_roles_are_worded_by_their_file() {
    use Rank::{CoProducer, Engineer, Helping, Mastering, Mixing, Other, Producer};
    for (class, said, expected, rank) in [
        ("player", "Bass Guitar", "Bass guitar", Other),
        // A detail that says nothing of rank is not printed.
        ("player", "Guitar [Lead, Slide]", "Guitar", Other),
        (
            "player",
            "Guitar [Additional]",
            "Additional guitar",
            Helping,
        ),
        ("player", "Guitar [Lead] [Additional]", "Guitar", Other),
        ("player", "Violin [Second]", "Violin", Other),
        (
            "player",
            "Performer [Additional]",
            "Additional performer",
            Helping,
        ),
        ("player", "French Horn", "French horn", Other),
        (
            "player",
            "Electric French Horn",
            "Electric French horn",
            Other,
        ),
        ("player", "E-Bow", "E-Bow", Other),
        ("player", "MIDI Controller", "MIDI controller", Other),
        (
            "player",
            "Twelve-String Guitar",
            "Twelve-string guitar",
            Other,
        ),
        ("player", "iVane", "iVane", Other),
        ("player", "harp", "Harp", Other),
        ("player", "Élan Pipe", "Élan pipe", Other),
        // What reads badly in sentence case is left as it is.
        ("player", "Vane Turned By", "Vane Turned By", Other),
        ("player", "vane turned-by", "vane turned-by", Other),
        ("player", "Strings Tuned", "Strings Tuned", Other),
        ("player", "Bells / Gongs", "Bells / Gongs", Other),
        (
            "player",
            "One Two Three Four Five Six",
            "One Two Three Four Five Six",
            Other,
        ),
        (
            "player",
            "One Two Three Four Five",
            "One two three four five",
            Other,
        ),
        ("player", "Bells  Gongs", "Bells  Gongs", Other),
        (
            "player",
            "Vane Turned By [Additional]",
            "Vane Turned By – additional",
            Helping,
        ),
        ("writer", "WRITTEN-BY", "Writer", Other),
        ("producer", "Producer", "Producer", Producer),
        ("producer", "Producer [Co-]", "Producer", Producer),
        (
            "producer",
            "Producer [Additional]",
            "Additional producer",
            CoProducer,
        ),
        (
            "producer",
            "Additional Producer",
            "Additional producer",
            CoProducer,
        ),
        ("producer", "Producer [Second]", "Second producer", Helping),
        ("producer", "Co-Producer", "Co-producer", CoProducer),
        (
            "producer",
            "Co-Producer [Additional]",
            "Additional co-producer",
            Helping,
        ),
        (
            "business",
            "Executive-Producer",
            "Executive producer",
            Other,
        ),
        ("recording", "Engineer", "Engineer", Engineer),
        ("recording", "Engineer [2nd]", "Second engineer", Helping),
        (
            "recording",
            "Engineer [Asst, Additional]",
            "Assistant engineer",
            Helping,
        ),
        (
            "recording",
            "Engineer [Additional Asst]",
            "Engineer – assistant, additional",
            Helping,
        ),
        ("recording", "Second Engineer", "Second engineer", Helping),
        ("recording", "Edited By", "Editor", Other),
        ("mixing", "Engineer", "Mixing engineer", Mixing),
        ("mixing", "Mixing", "Mixing", Mixing),
        ("mixing", "Remix", "Remixer", Other),
        ("mixing", "Remixed By", "Remixer", Other),
        ("player", "Synth", "Synthesizer", Other),
        ("player", "Bass", "Bass", Other),
        ("player", "Voice", "Voice", Other),
        ("player", "Band", "Performer", Other),
        (
            "producer",
            "Production Assistant",
            "Production assistant",
            Helping,
        ),
        ("producer", "Asst. Producer", "Assistant producer", Helping),
        // A mark that the role has in it is said once.
        ("recording", "STUDIO ASSISTANT", "Studio assistant", Helping),
        ("recording", "Studio Assistant", "Studio assistant", Helping),
        (
            "recording",
            "Studio Assistant [Additional]",
            "Additional studio assistant",
            Helping,
        ),
        ("writer", "Additional Music By", "Additional music", Helping),
        (
            "producer",
            "Assistant Producer",
            "Assistant producer",
            Helping,
        ),
        ("mastering", "Mastered By", "Mastering engineer", Mastering),
        (
            "producer",
            "Producer [Assistant]",
            "Assistant producer",
            Helping,
        ),
        (
            "business",
            "Producer [Executive]",
            "Executive producer",
            Other,
        ),
        ("pressing", "Producer", "Reissue producer", Other),
    ] {
        let expected = (expected.to_owned(), rank);
        assert_eq!(worded(PRINT, class, said), expected, "{class}: {said}");
    }
}

#[test]
fn typed_roles_are_worded_by_their_file() {
    use Rank::{CoProducer, Engineer, Helping, Mastering, Mixing, Other, Producer};
    for (class, said, expected, rank) in [
        ("player", "instrument [cello]", "Cello", Other),
        ("player", "instrument [cello] [guest]", "Guest cello", Other),
        (
            "player",
            "instrument [cello] [guest] [solo]",
            "Cello – guest, solo",
            Other,
        ),
        (
            "player",
            "instrument [cello] [minor]",
            "Cello – minor part",
            Other,
        ),
        ("player", "instrument [membranophone]", "Drums", Other),
        (
            "player",
            "instrument [additional]",
            "Additional instruments",
            Helping,
        ),
        ("player", "vocal", "Vocals", Other),
        // A placeholder is what it stands for, and is no mark.
        ("player", "instrument [task=solo]", "Solo", Other),
        ("player", "vocal [task]", "Vocals", Other),
        (
            "player",
            "instrument arranger [viola] [cello]",
            "Arranger – cello, viola",
            Other,
        ),
        (
            "player",
            "instrument arranger [keyboard] [membranophone]",
            "Arranger – drums, keyboards",
            Other,
        ),
        (
            "player",
            "conductor [assistant]",
            "Assistant conductor",
            Helping,
        ),
        ("producer", "producer", "Producer", Producer),
        ("producer", "producer [co]", "Co-producer", CoProducer),
        (
            "producer",
            "producer [associate]",
            "Associate producer",
            Other,
        ),
        (
            "business",
            "producer [executive]",
            "Executive producer",
            Other,
        ),
        ("recording", "recording", "Engineer", Engineer),
        (
            "recording",
            "engineer [assistant]",
            "Assistant engineer",
            Helping,
        ),
        ("mixing", "mix", "Mixing engineer", Mixing),
        ("mixing", "mix-DJ", "DJ mixer", Other),
        ("mastering", "mastering", "Mastering", Mastering),
        ("pressing", "liner notes", "Liner notes", Other),
        ("business", "artists and repertoire", "A&R", Other),
        (
            "business",
            "instrument technician",
            "Instrument technician",
            Other,
        ),
        (
            "artwork",
            "design/illustration",
            "Design and illustration",
            Other,
        ),
    ] {
        let expected = (expected.to_owned(), rank);
        assert_eq!(worded(TAPE, class, said), expected, "{class}: {said}");
    }
}

#[test]
fn attributes_are_roles_of_their_own_where_the_type_says_so() {
    let words = Words::read(&FILES).unwrap();
    let words = words.of(TAPE);
    let (terms, marks) = words.read(&role("instrument [viola] [guest] [cello]"), "player");
    let of = |name: &str| vec!["instrument".to_owned(), name.to_owned()];
    assert_eq!(terms, [of("cello"), of("viola")]);
    assert_eq!(marks, Marks::from([Mark::Guest]));
}

#[test]
fn source_without_a_file_prints_its_own_words() {
    let said = [("mixing", "Mona#1", "Mixing Desk [Second]", WHOLE)];
    let page = page_of(&[release("lead:release", "1", &TITLES, &said)], None);
    assert_eq!(texts(only(&page)), ["Mixing desk"]);
}

/// Somebody's roles as a player on the whole album.
fn plays<'a>(roles: &[&'a str]) -> Vec<Said<'a>> {
    let roles = roles.iter();
    roles.map(|of| ("player", "Ida#1", *of, WHOLE)).collect()
}

#[test]
fn roles_stand_by_half_of_the_editions() {
    let (cello, lute, plain) = (plays(&["Cello"]), plays(&["Lute"]), plays(&["Performer"]));
    let billed = plays(&["Featuring"]);
    for (printed, expected) in [
        (&[&cello, &lute][..], &["Cello", "Lute"][..]),
        (&[&cello, &cello, &lute], &["Cello"]),
        // Two that agree, among those that say more than "Performer".
        (&[&cello, &cello, &plain, &plain, &plain], &["Cello"]),
        (&[&cello, &plain, &plain], &["Performer"]),
        (&[&cello, &cello, &lute, &lute, &lute, &plain], &["Lute"]),
        // How they were billed says no more than that, so half must agree.
        (&[&billed, &billed, &cello, &cello, &cello], &["Cello"]),
        // Nobody agrees.
        (&[&cello, &lute, &plays(&["Harp"])], &["Performer"]),
        (&[&plays(&["Performer", "Cello"])], &["Cello"]),
        (
            &[&plays(&["Performer [Additional]"])],
            &["Additional performer"],
        ),
        (&[&plays(&["Featuring", "Musician"])], &["Featured"]),
    ] {
        let printed: Vec<&[Said]> = printed.iter().map(|of| of.as_slice()).collect();
        assert_eq!(roles(&printed, &[]), expected, "{printed:?}");
    }
}

/// Editions that agree on help and not on the word for it make nobody a producer.
#[test]
fn help_that_editions_word_differently_stays_help() {
    let shown = |class, roles: [&str; 3]| {
        let printed = roles.map(|of| [(class, "Ida#1", of, WHOLE)]);
        let printed: Vec<&[Said]> = printed.iter().map(|of| of.as_slice()).collect();
        let page = page_of(&editions(&printed), None);
        let role = &only(&page).roles[0];
        (names(&page)[0].0, role.text.clone(), role.implied)
    };
    let help = ["Assistant Producer", "Producer [Assistant]"];
    let of = |word: &str| (Heading::Assistants, word.to_owned(), true);
    let [one, two] = help;
    assert_eq!(
        shown("producer", [one, two, "Production Assistant"]),
        of("Assistant producer")
    );
    assert_eq!(
        shown(
            "recording",
            [
                "Second Engineer",
                "Engineer [Assistant]",
                "Studio Assistant"
            ]
        ),
        of("Assistant engineer")
    );
    // One that has them do more is enough, as before.
    let more = (Heading::ProductionAndSound, "Producer".to_owned(), true);
    assert_eq!(shown("producer", [one, two, "Produced By"]), more);
    // An assistant in another class has no heading of their own.
    let artwork = ["Design [Assistant]", "Layout [Assistant]", "Cover [Asst]"];
    let expected = (Heading::Artwork, "Artwork".to_owned(), true);
    assert_eq!(shown("artwork", artwork), expected);
}

#[test]
fn loose_word_gives_way_to_the_exact_one() {
    for (printed, recorded, expected) in [
        (&["Bass", "Bass Guitar"][..], &[][..], &["Bass guitar"][..]),
        (&["Voice", "Vocals"], &[], &["Vocals"]),
        (&["Synth", "Synthesizer"], &[], &["Synthesizer"]),
        // One in each source.
        (&["Bass"], &["instrument [bass guitar]"], &["Bass guitar"]),
        (&["Voice"], &["vocal"], &["Vocals"]),
        (&["Synth"], &["instrument [synthesizer]"], &["Synthesizer"]),
        // Alone it stays, and so do others that are not the same.
        (&["Bass"], &[], &["Bass"]),
        (&["Voice"], &[], &["Voice"]),
        (&["Bass", "Double Bass"], &[], &["Bass", "Double bass"]),
        (
            &["Bass Guitar", "Double Bass"],
            &[],
            &["Bass guitar", "Double bass"],
        ),
        (
            &["Lead Vocals", "Backing Vocals"],
            &[],
            &["Lead vocals", "Backing vocals"],
        ),
        (
            &["Voice", "Backing Vocals"],
            &[],
            &["Voice", "Backing vocals"],
        ),
    ] {
        assert_eq!(roles(&[&plays(printed)], &plays(recorded)), expected);
    }
    let remix = ["Remix", "Remixed By"].map(|of| ("mixing", "Ida#1", of, WHOLE));
    assert_eq!(roles(&[&remix], &[]), ["Remixer"]);
}

#[test]
fn exact_word_has_the_tracks_of_the_loose_one() {
    let ida = |role, scope| ("player", "Ida#1", role, scope);
    let page = page(&[
        ida("Bass", on(&[0, 1])),
        ida("Bass Guitar", on(&[3])),
        ida("Lute", on(&[2])),
    ]);
    let found = only(&page).roles.iter();
    let found: Vec<_> = found.map(|of| (&*of.text, of.tracks.clone())).collect();
    let expected = [("Bass guitar", at(&[0, 1, 3])), ("Lute", at(&[2]))];
    assert_eq!(found, expected);
}

#[test]
fn recordings_add_what_editions_do_not_name() {
    let recorded = plays(&["instrument [viola]", "performer [guest]"]);
    assert_eq!(roles(&[&plays(&["Performer"])], &recorded), ["Viola"]);
    // How somebody was billed stays beside it.
    let billed = plays(&["Featuring"]);
    assert_eq!(roles(&[&billed], &recorded), ["Featured", "Viola"]);
    // And so does what they play there.
    assert_eq!(roles(&[&plays(&["Cello"])], &recorded), ["Cello", "Viola"]);
    // On other tracks, too.
    let first = [("player", "Ida#1", "Performer", on(&[0]))];
    let last = [("player", "Ida#1", "instrument [viola]", on(&[3]))];
    assert_eq!(roles(&[&first], &last), ["Viola"]);
    // Where recordings credited them, all that they say counts.
    assert_eq!(roles(&[], &recorded), ["Guest performer", "Viola"]);
    // Work on one edition is theirs only where no edition says more.
    let artwork = |role| [("artwork", "Ida#1", role, WHOLE)];
    let recorded = artwork("illustration");
    assert_eq!(roles(&[&artwork("Design")], &recorded), ["Design"]);
}

/// Each role is on its own tracks: the few that an edition gives one narrow no
/// other, and nor does a wider one widen it.
#[test]
fn role_on_few_tracks_stays_beside_those_on_all() {
    let ida = |role, scope| ("player", "Ida#1", role, scope);
    let few = [ida("Zither", on(&[1, 3]))];
    let recorded = [
        ida("vocal [lead vocals]", WHOLE),
        ida("instrument [guitar]", on(&[0, 1, 2])),
        ida("instrument [zither]", on(&[1])),
    ];
    let tape = release(TAPE, "9", &TITLES, &recorded);
    let shown = |printed: &[&[Said]]| {
        let page = page_of(&editions(printed), Some(&tape));
        let ida = only(&page);
        assert_eq!(ida.tracks, at(&[0, 1, 2, 3]));
        let roles = ida.roles.iter();
        let roles = roles.map(|of| (of.text.clone(), of.tracks.iter().copied().collect()));
        roles.collect::<Vec<(String, Vec<usize>)>>()
    };
    let expected = [
        ("Lead vocals".to_owned(), vec![0, 1, 2, 3]),
        ("Guitar".to_owned(), vec![0, 1, 2]),
        ("Zither".to_owned(), vec![1, 3]),
    ];
    assert_eq!(shown(&[&few]), expected);
    // One of three editions has it on the whole album, which is outvoted.
    let whole = [ida("Zither", WHOLE)];
    assert_eq!(shown(&[&few, &few, &whole]), expected);
}

/// The names under Performers for an album by the act with the number 5.
fn performers(printed: &[Said], recorded: &[Said], is_group: bool) -> Vec<String> {
    let mut editions = editions(&[printed]);
    let act = release(PRINT, "0", &[], &[("player", "Moss Arcade#5", "", WHOLE)]);
    let act = act.credits[0].person.clone();
    let known = Verified {
        id: act.id.clone().unwrap(),
        links: Vec::new(),
        is_group,
    };
    editions[0].acts.push(act);
    let tape = release(TAPE, "9", &TITLES, recorded);
    let credits = merge(&TITLES, &editions, Some(&tape), &[known]);
    let words = Words::read(&FILES).unwrap();
    let page = arrange(
        &credits,
        &TITLES,
        &editions,
        Some(&tape),
        &words,
        &BandLineup::default(),
        &BTreeMap::new(),
    );
    let performers = page
        .first
        .iter()
        .find(|of| of.heading == Heading::Performers);
    let entries = performers.into_iter().flat_map(|of| &of.entries);
    entries.map(|of| of.name.clone()).collect()
}

#[test]
fn band_is_no_performer_beside_those_who_perform() {
    let band = |role| ("player", "Moss Arcade#5", role, WHOLE);
    let ida = ("player", "Ida#1", "instrument [viola]", WHOLE);
    for (role, recorded) in [
        ("Performer", ida.clone()),
        ("Musician", ida.clone()),
        ("Band", ida.clone()),
        ("Performer", ("player", "Ida#1", "performer", WHOLE)),
    ] {
        assert_eq!(performers(&[band(role)], &[recorded], true), ["Ida"]);
    }
    // Whichever of the two credits it.
    let tape = [band("performer"), ida.clone()];
    assert_eq!(performers(&[], &tape, true), ["Ida"]);
    // It stays with a role of its own, and where nobody else is somebody.
    let both = ["Ida", "Moss Arcade"];
    assert_eq!(
        performers(&[band("Choir")], std::slice::from_ref(&ida), true),
        both
    );
    for nobody in [
        ("player", "[unknown]#9", "Lute", WHOLE),
        ("player", "Low Tide Discs#2", "Pressed By", WHOLE),
    ] {
        let found = performers(&[band("Performer"), nobody], &[], true);
        assert!(found.contains(&"Moss Arcade".to_owned()), "{found:?}");
    }
    assert_eq!(performers(&[band("Performer")], &[], true), ["Moss Arcade"]);
    // It stays where most of what it is on is nobody's, as beside a guest.
    let on_some = |tracks: &[usize]| ("player", "Ida#1", "Lute", on(tracks));
    assert_eq!(
        performers(&[band("Performer"), on_some(&[2])], &[], true).len(),
        2
    );
    assert_eq!(
        performers(&[band("Performer"), on_some(&[])], &[], true).len(),
        2
    );
    // Half of it is enough, by any number of people.
    assert_eq!(
        performers(&[band("Performer"), on_some(&[0, 3])], &[], true),
        ["Ida"]
    );
    let two = [
        band("Performer"),
        on_some(&[0]),
        ("player", "Una#2", "Lute", on(&[3])),
    ];
    assert_eq!(performers(&two, &[], true), ["Ida", "Una"]);
    // Of its own tracks, as on an album that two bands share.
    let its = |tracks: &[usize]| ("player", "Moss Arcade#5", "Performer", on(tracks));
    assert_eq!(
        performers(&[its(&[2, 3]), on_some(&[0, 1])], &[], true).len(),
        2
    );
    assert_eq!(
        performers(&[its(&[2, 3]), on_some(&[0, 2])], &[], true),
        ["Ida"]
    );
    // And of the album where those are not known.
    assert_eq!(performers(&[its(&[]), on_some(&[1])], &[], true).len(), 2);
    assert_eq!(
        performers(&[its(&[]), on_some(&[1, 2])], &[], true),
        ["Ida"]
    );
    // One person is no band.
    assert_eq!(performers(&[band("Performer")], &[ida], false), both);
}

#[test]
fn roles_follow_the_winning_evidence() {
    let titles = [&TITLES[..], &["Bonus Vane"]].concat();
    let longer = |number, role| release(PRINT, number, &titles, &plays(&[role]));
    // Editions with other tracks have a say only when no other has.
    let mut printed = vec![longer("8", "Lute"), longer("9", "Lute")];
    assert_eq!(texts(only(&page_of(&printed, None))), ["Lute"]);
    printed.extend(editions(&[&plays(&["Cello"])]));
    assert_eq!(texts(only(&page_of(&printed, None))), ["Cello"]);
    // One of three editions names this writer, which is too few, and the
    // recordings do.
    let other = [("writer", "Jon#2", "Music By", WHOLE)];
    let printed = editions(&[&[("writer", "Ida#1", "Lyrics By", WHOLE)], &other, &other]);
    let recorded = [("writer", "Ida#1", "composer", WHOLE)];
    let page = page_of(&printed, Some(&release(TAPE, "1", &TITLES, &recorded)));
    let ida = page.first[0].entries.iter().find(|of| of.name == "Ida");
    assert_eq!(texts(ida.unwrap()), ["Composer"]);
}

#[test]
fn marks_stand_by_half_of_the_editions_with_the_role() {
    let (plain, more) = (plays(&["Cello"]), plays(&["Cello [Additional]"]));
    let both = plays(&["Cello", "Cello [Additional]"]);
    for (printed, expected) in [
        (&[&plain, &more][..], &["Additional cello"][..]),
        (&[&plain, &plain, &more], &["Cello"]),
        (&[&both], &["Cello", "Additional cello"]),
        (&[&both, &plain], &["Cello", "Additional cello"]),
        // No mark at all takes more than half.
        (&[&both, &more], &["Additional cello"]),
        (&[&both, &both, &more], &["Cello", "Additional cello"]),
        (&[&both, &more, &more], &["Additional cello"]),
    ] {
        let printed: Vec<&[Said]> = printed.iter().map(|of| of.as_slice()).collect();
        assert_eq!(roles(&printed, &[]), expected, "{printed:?}");
    }
    // Three that disagree: none has half, so those that most give.
    let engineer = |role| [("recording", "Lars#1", role, WHOLE)];
    let printed = [
        engineer("Engineer"),
        engineer("Engineer [Second]"),
        engineer("Engineer [Additional]"),
    ];
    assert_eq!(
        roles(&[&printed[0], &printed[1], &printed[2]], &[]),
        ["Additional engineer", "Engineer", "Second engineer"]
    );
    let two = [
        &printed[0],
        &printed[1],
        &printed[1],
        &printed[2],
        &printed[2],
    ];
    assert_eq!(
        roles(&two.map(|of| of.as_slice()), &[]),
        ["Additional engineer", "Second engineer"]
    );
    // Here no mark at all is what most give, with half of the editions.
    let four = [&printed[0], &printed[0], &printed[1], &printed[2]];
    assert_eq!(roles(&four.map(|of| of.as_slice()), &[]), ["Engineer"]);
    // On the tracks that it is given on, and the role is plain on others.
    let cello = |role, tracks: &[usize]| ("player", "Ida#1", role, on(tracks));
    let apart = [
        cello("Cello", &[0, 1, 2]),
        cello("Cello [Additional]", &[3]),
    ];
    assert_eq!(roles(&[&apart], &[]), ["Cello", "Additional cello"]);
}

#[test]
fn roles_go_by_tracks_and_then_as_printed() {
    let played = |role, tracks: &[usize]| ("player", "Ida#1", role, on(tracks));
    let by_tracks = [
        played("Zither", &[0]),
        played("Lute", &[0, 1]),
        played("Cello", &[2]),
    ];
    assert_eq!(roles(&[&by_tracks], &[]), ["Lute", "Zither", "Cello"]);
    // Those on the same tracks stay together, where the first of them goes.
    let together = [
        played("Harp", &[0, 1]),
        played("Zither", &[2, 3]),
        played("Bells", &[2, 3]),
        played("Lute", &[2, 3]),
        played("Cello", &[0, 1]),
    ];
    assert_eq!(
        roles(&[&together], &[]),
        ["Harp", "Cello", "Zither", "Bells", "Lute"]
    );
    let one = plays(&["Zither", "Cello", "Lute"]);
    let two = plays(&["Lute", "Zither", "Cello"]);
    assert_eq!(roles(&[&one], &[]), ["Zither", "Cello", "Lute"]);
    // As most editions have it, and by alphabet when as many have it the
    // other way round.
    assert_eq!(roles(&[&one, &two, &two], &[]), ["Lute", "Zither", "Cello"]);
    let turned = plays(&["Cello", "Zither"]);
    let printed = plays(&["Zither", "Cello"]);
    assert_eq!(roles(&[&printed, &turned], &[]), ["Cello", "Zither"]);
    let printed: [&[Said]; 3] = [&turned, &printed, &printed];
    assert_eq!(roles(&printed, &[]), ["Zither", "Cello"]);
    // What is never printed together is in no order.
    let apart = plays(&["Harp"]);
    let together = plays(&["Lute", "Cello"]);
    assert_eq!(roles(&[&together, &apart], &[]), ["Lute", "Cello", "Harp"]);
    // The order of recordings says nothing.
    let recorded = plays(&["instrument [viola]", "instrument [cello]"]);
    assert_eq!(roles(&[], &recorded), ["Cello", "Viola"]);
    let recorded = [
        played("instrument [lute]", &[1]),
        played("instrument [bells]", &[0]),
        played("instrument [cello]", &[1]),
        played("instrument [harp]", &[0]),
    ];
    assert_eq!(roles(&[], &recorded), ["Bells", "Harp", "Cello", "Lute"]);
}

#[test]
fn role_is_kept_to_the_tracks_of_its_person() {
    let cello = ("player", "Ida#1", "Cello", on(&[0]));
    let lute = ("player", "Ida#1", "Lute", on(&[3]));
    // One of three editions has them on the last track too, so they are not
    // on it, and nor is what they did there.
    let (first, both) = ([cello.clone()], [cello.clone(), lute]);
    assert_eq!(roles(&[&first, &first, &both], &[]), ["Cello"]);
    // Two of five have the lute there too, so it counts for the first track
    // alone, and the cello is printed before it.
    let played = |role, tracks: &[usize]| ("player", "Ida#1", role, on(tracks));
    let plain = [played("Performer", &[0])];
    let named = [played("Cello", &[0]), played("Lute", &[0, 3])];
    assert_eq!(
        roles(&[&plain, &plain, &plain, &named, &named], &[]),
        ["Cello", "Lute"]
    );
    // No track has half, so the roles are kept without any.
    let apart: Vec<_> = (0..3)
        .map(|at| [("player", "Ida#1", "Cello", on(&[at]))])
        .collect();
    let apart: Vec<&[Said]> = apart.iter().map(|of| of.as_slice()).collect();
    let page = page_of(&editions(&apart), None);
    assert_eq!(only(&page).tracks, at(&[]));
    assert_eq!(texts(only(&page)), ["Cello"]);
    assert_eq!(only(&page).roles[0].tracks, at(&[]));
    // An edition that cannot say on which tracks a role is has no say against
    // one that can.
    let lost = |role| [("player", "Ida#1", role, on(&[]))];
    assert_eq!(roles(&[&lost("Lute")], &[]), ["Lute"]);
    assert_eq!(
        roles(&[&first, &lost("Lute"), &lost("Harp")], &[]),
        ["Cello"]
    );
}

#[test]
fn edition_and_person_order_do_not_change_the_page() {
    let printed = editions(&[
        &[
            ("player", "Ida#1", "Cello", on(&[0, 1])),
            ("player", "Ida#1", "Lute", on(&[0, 1])),
            ("mixing", "Mona#2", "Mixed By", WHOLE),
            ("recording", "Mona#2", "Engineer [Assistant]", WHOLE),
            ("producer", "Kari#3", "Producer", WHOLE),
            ("artwork", "Ida#4", "Design", WHOLE),
        ],
        &[
            ("player", "Ida#1", "Lute", on(&[1])),
            ("player", "Ida#1", "Cello [Additional]", on(&[1])),
            ("recording", "Lars#5", "Engineer", WHOLE),
            ("producer", "Kari#3", "Producer [Additional]", WHOLE),
            ("artwork", "Sten#6", "Layout", WHOLE),
        ],
        &[
            ("player", "Odd#7", "Performer", WHOLE),
            ("mixing", "Mona#2", "Engineer", on(&[2])),
            ("weather", "Una#8", "Barometer", WHOLE),
        ],
    ]);
    // An edition that is given again counts once.
    let mut printed = printed;
    printed.push(printed[0].clone());
    let recorded = release(
        TAPE,
        "1",
        &TITLES,
        &[
            ("player", "Odd#7", "instrument [viola]", on(&[2])),
            ("player", "Odd#7", "instrument [gong]", on(&[2])),
            ("writer", "Jon#9", "composer", WHOLE),
            ("writer", "Ida#1", "lyricist", WHOLE),
        ],
    );
    let expected = page_of(&printed, Some(&recorded));
    let words = Words::read(&FILES).unwrap();
    assert_eq!(expected.first.len(), 3);
    assert_eq!(expected.later.len(), 2);
    for turn in 0..24 {
        // Another order of the editions, and of the people in each release.
        let mut editions = printed.clone();
        editions.rotate_left(turn % 4);
        editions[1..].rotate_left(turn / 4 % 3);
        if turn >= 12 {
            editions.reverse();
        }
        let mut recorded = recorded.clone();
        for release in editions.iter_mut().chain([&mut recorded]) {
            let mut place = 0;
            release.credits.sort_by_cached_key(|credit| {
                place += 1;
                let number = credit.person.id.as_ref().unwrap().value.parse::<usize>();
                (number.unwrap() * (turn + 3) % 11, place)
            });
        }
        let mut credits = merge(&TITLES, &editions, Some(&recorded), &[]);
        for people in credits.values_mut() {
            people.reverse();
            for of in people {
                let by = turn % of.credits.len();
                of.credits.rotate_left(by);
            }
        }
        let page = arrange(
            &credits,
            &TITLES,
            &editions,
            Some(&recorded),
            &words,
            &BandLineup::default(),
            &BTreeMap::new(),
        );
        assert_eq!(page, expected, "{turn}");
    }
}

#[test]
fn file_with_an_unknown_setting_is_an_error() {
    assert!(Words::read(&["schemes = []", "scheme = \"lead:release\""]).is_err());
}

#[test]
fn file_that_contradicts_itself_is_an_error() {
    for (file, error) in [
        (
            "typed = true\nroles.engineer = { marks = [\"assistant\"] }",
            "a type has marks",
        ),
        (
            "typed = true\nroles.engineer.in = { mixing = { marks = [\"assistant\"] } }",
            "a type has marks",
        ),
        (
            "[marks.assistant]\nwords = [\"assistant\"]\n[roles]\n\
             engineer = { person = true }\nhelper = { label = \"Assistant engineer\" }",
            "\"helper\" and another role are both \"Assistant engineer\"",
        ),
        (
            "[roles]\nhelper = { label = \"Assistant engineer\" }\n\
             runner = { label = \"Engineer\", person = true, marks = [\"assistant\"] }",
            "\"runner\" and another role are both \"Assistant engineer\"",
        ),
        (
            "typed = true\nflags = { assistant = \"assistant\" }\n[roles]\n\
             engineer = { person = true }\nhelper = { label = \"Assistant engineer\" }",
            "\"helper\" and another role are both \"Assistant engineer\"",
        ),
        // In one class alone.
        (
            "[roles]\nhelper = { in = { mixing = { label = \"Assistant engineer\" } } }\n\
             runner = { label = \"Engineer\", person = true, marks = [\"assistant\"] }",
            "\"runner\" and another role are both \"Assistant engineer\"",
        ),
    ] {
        let found = Words::read(&[file]).unwrap_err().to_string();
        assert!(found.contains(error), "{found}");
    }
}

#[test]
fn role_that_a_file_does_not_list_has_no_mark() {
    // It reads like one that has, whichever of the two comes first, and is not
    // taken for help.
    for role in ["Assistant Mixing Engineer", "assistant mixing engineer"] {
        let page = page(&[
            ("mixing", "Mona#1", role, WHOLE),
            ("mixing", "Mona#1", "Mixed By [Assistant]", WHOLE),
            ("mixing", "Zoe#2", "Remix", WHOLE),
        ]);
        let expected = [(Heading::ProductionAndSound, vec!["Mona", "Zoe"])];
        assert_eq!(names(&page), expected);
        let mona = &page.first[0].entries[0];
        assert_eq!(texts(mona), ["Assistant mixing engineer"]);
    }
}

#[test]
fn role_without_known_tracks_keeps_its_marks() {
    let engineer = |role, tracks: &[usize]| ("recording", "Lars#1", role, on(tracks));
    let help = page(&[engineer("Assistant Engineer", &[])]);
    assert_eq!(names(&help), [(Heading::Assistants, vec!["Lars"])]);
    assert_eq!(texts(only(&help)), ["Assistant engineer"]);
    assert_eq!(only(&help).roles[0].tracks, at(&[]));
    let both = page(&[
        engineer("Engineer [Assistant]", &[1]),
        engineer("Tape Op", &[]),
    ]);
    assert_eq!(names(&both), [(Heading::ProductionAndSound, vec!["Lars"])]);
    let roles = only(&both).roles.iter();
    let roles = roles.map(|of| (of.text.as_str(), of.tracks.clone()));
    assert_eq!(
        roles.collect::<Vec<_>>(),
        [("Assistant engineer", at(&[1])), ("Tape op", at(&[]))]
    );
    // The same role, helping there and not here.
    let both = page(&[
        engineer("Engineer [Assistant]", &[]),
        engineer("Engineer", &[2]),
    ]);
    assert_eq!(texts(only(&both)), ["Engineer", "Assistant engineer"]);
}

#[test]
fn roles_do_not_take_each_others_marks() {
    let engineer = |role| ("recording", "Lars#1", role, WHOLE);
    let page = page(&[
        engineer("Engineer [Assistant]"),
        engineer("Engineer [Second]"),
    ]);
    assert_eq!(names(&page), [(Heading::Assistants, vec!["Lars"])]);
    assert_eq!(
        texts(only(&page)),
        ["Assistant engineer", "Second engineer"]
    );
}

#[test]
fn role_is_on_the_tracks_of_every_credit_within_those_of_its_person() {
    let liz = |role, scope| ("player", "Liz#1", role, scope);
    let album = [liz("Cello", WHOLE)];
    for (one, other, expected) in [
        // Two editions have her on the whole album, and one the cello.
        (
            &[liz("Performer", WHOLE), liz("Cello", on(&[0]))][..],
            &album[..],
            &[0, 1, 2, 3][..],
        ),
        // One of two is enough for it, and one that cannot say has no say.
        (&album, &[liz("Cello", on(&[0]))], &[0, 1, 2, 3]),
        (&album, &[liz("Cello", on(&[]))], &[0, 1, 2, 3]),
    ] {
        let page = page_of(&editions(&[one, other]), None);
        let entry = only(&page);
        assert_eq!(texts(entry), ["Cello"]);
        assert_eq!(entry.tracks, at(expected));
        assert_eq!(entry.roles[0].tracks, at(expected));
    }
}

#[test]
fn album_without_tracks_has_an_empty_page() {
    for scope in [WHOLE, on(&[])] {
        let printed = [release(
            PRINT,
            "1",
            &[],
            &[("player", "Ida#1", "Cello", scope)],
        )];
        let words = Words::read(&FILES).unwrap();
        let credits = merge(&[], &printed, None, &[]);
        let page = arrange(
            &credits,
            &[],
            &printed,
            None,
            &words,
            &BandLineup::default(),
            &BTreeMap::new(),
        );
        assert_eq!((page.tracks, page.first, page.later), (0, vec![], vec![]));
    }
}

#[test]
fn whole_album_of_one_track_is_that_track() {
    let printed = [release(PRINT, "1", &TITLES[..1], &plays(&["Cello"]))];
    let words = Words::read(&FILES).unwrap();
    let credits = merge(&TITLES[..1], &printed, None, &[]);
    let page = arrange(
        &credits,
        &TITLES[..1],
        &printed,
        None,
        &words,
        &BandLineup::default(),
        &BTreeMap::new(),
    );
    assert_eq!(only(&page).tracks, at(&[0]));
    assert_eq!(only(&page).roles[0].tracks, at(&[0]));
}

#[test]
fn person_of_two_sources_keeps_both_keys() {
    let printed = editions(&[&[("player", "Ida#1", "Cello", WHOLE)]]);
    let mut recorded = release(
        TAPE,
        "1",
        &TITLES,
        &[("player", "Ida#7", "instrument [viola]", WHOLE)],
    );
    recorded.credits[0].person.id.as_mut().unwrap().scheme = "lead:artist".to_owned();
    let page = page_of(&printed, Some(&recorded));
    let keys = only(&page).keys.iter().map(|key| match key {
        Key::Id(id) => (id.scheme.as_str(), id.value.as_str()),
        Key::Name(name) => ("", name.as_str()),
    });
    assert_eq!(
        keys.collect::<Vec<_>>(),
        [("lead:artist", "7"), ("tin:artist", "1")]
    );
}

#[test]
fn place_of_a_role_is_that_with_its_marks() {
    let played = |role, tracks: &[usize]| ("player", "Ida#1", role, on(tracks));
    let one = [played("Cello", &[0]), played("Cello [Additional]", &[1])];
    assert_eq!(roles(&[&one], &[]), ["Cello", "Additional cello"]);
    // Only the first edition has both, and gives one of them another mark.
    let both = plays(&["Zither", "Cello [Additional]"]);
    let (cello, zither) = (plays(&["Cello"]), plays(&["Zither"]));
    assert_eq!(
        roles(&[&both, &cello, &cello, &zither], &[]),
        ["Zither", "Cello"]
    );
}

/// Each of the first two hundred is compared with every other. What comes after
/// them is kept too, in the order that it is first printed in.
#[test]
fn many_roles_are_not_all_compared() {
    let texts_of: Vec<String> = (0..2_000).map(|at| format!("Zither {at:04}")).collect();
    let forward: Vec<&str> = texts_of.iter().map(String::as_str).collect();
    let back: Vec<&str> = forward.iter().rev().copied().collect();
    let [forward_said, back_said] = [&forward, &back].map(|of| plays(of));
    let page = page_of(&editions(&[&forward_said, &back_said, &back_said]), None);
    let shown = texts(only(&page));
    // Two of three editions print them backwards, and the two hundred are the ones
    // that any of them begins with.
    let ends = back[..100].iter().chain(&back[1_900..]).copied();
    assert_eq!(shown[..200], ends.collect::<Vec<_>>());
    let after = (100..1_000).flat_map(|at| [forward[at], back[at]]);
    assert_eq!(shown[200..], after.collect::<Vec<_>>());
}

#[test]
fn circular_order_goes_by_alphabet() {
    let printed = [
        plays(&["Zither", "Harp", "Lute"]),
        plays(&["Harp", "Lute", "Zither"]),
        plays(&["Lute", "Zither", "Harp"]),
    ];
    let printed: Vec<&[Said]> = printed.iter().map(|of| of.as_slice()).collect();
    assert_eq!(roles(&printed, &[]), ["Harp", "Lute", "Zither"]);
}

#[test]
fn marks_on_a_track_are_for_the_editions_that_have_it_there() {
    let engineer = |role, tracks: &[usize]| ("recording", "Lars#1", role, on(tracks));
    let first = [engineer("Engineer", &[0])];
    let second = [engineer("Engineer [Second]", &[1])];
    let both = [second[0].clone(), engineer("Engineer [Additional]", &[1])];
    // Four of eight have the second track, and two of those both marks.
    let printed: [&[Said]; 8] = [
        &first, &first, &first, &first, &second, &second, &both, &both,
    ];
    assert_eq!(
        roles(&printed, &[]),
        ["Second engineer", "Additional engineer", "Engineer"]
    );
    // One of four has a mark, and cannot say where.
    let lost = |role| [engineer(role, &[])];
    let second = lost("Engineer [Second]");
    assert_eq!(roles(&[&first, &first, &first, &second], &[]), ["Engineer"]);
    // Nobody can say where, and each has another mark.
    let (third, fourth) = (lost("Engineer [Additional]"), lost("Engineer [Assistant]"));
    assert_eq!(
        roles(&[&second, &third, &fourth], &[]),
        [
            "Additional engineer",
            "Assistant engineer",
            "Second engineer"
        ]
    );
}

#[test]
fn engineer_of_whom_editions_disagree_is_no_assistant() {
    let printed = ["Edited By", "Tape Op", "Engineer [Assistant]"];
    let printed = printed.map(|role| [("recording", "Lars#1", role, WHOLE)]);
    let page = page_of(&editions(&[&printed[0], &printed[1], &printed[2]]), None);
    assert_eq!(names(&page), [(Heading::ProductionAndSound, vec!["Lars"])]);
    assert_eq!(texts(only(&page)), ["Engineer"]);
}

#[test]
fn producer_of_whom_editions_disagree_goes_first() {
    let printed = ["Edited By", "Tape Op", "Programmed By"].map(|role| {
        [
            ("producer", "Zoe#1", role, WHOLE),
            ("mixing", "Bo#2", "Mixed By", WHOLE),
        ]
    });
    let page = page_of(&editions(&[&printed[0], &printed[1], &printed[2]]), None);
    let expected = [(Heading::ProductionAndSound, vec!["Zoe", "Bo"])];
    assert_eq!(names(&page), expected);
}

#[test]
fn release_can_be_an_edition_and_evidence_of_recordings() {
    let printed = [
        ("player", "Bo#2", "Gong", WHOLE),
        ("player", "Ida#1", "Cello", WHOLE),
    ];
    let recorded = [("player", "Ida#1", "Lute", WHOLE)];
    let recorded = release(PRINT, "1", &TITLES, &recorded);
    let page = page_of(&editions(&[&printed]), Some(&recorded));
    let ida = &page.first[0].entries[1];
    let roles = vec!["Cello", "Lute"];
    assert_eq!((ida.name.as_str(), texts(ida)), ("Ida", roles));
}

/// Whether each of those that these editions credit may have a portrait, by name.
fn may_have_portraits(printed: &[&[Said]]) -> Vec<(String, bool)> {
    let page = page_of(&editions(printed), None);
    let entries = page
        .first
        .iter()
        .chain(&page.later)
        .flat_map(|of| &of.entries);
    let mut found: Vec<_> = entries
        .map(|of| (of.name.clone(), of.may_have_portrait()))
        .collect();
    found.sort();
    found
}

#[test]
fn company_role_gives_no_portrait() {
    let credits = [
        ("recording", "Fern Rooms#1", "Recorded At", WHOLE),
        ("mixing", "Fern Rooms#1", "Mixed At", WHOLE),
        ("player", "Low Tide Discs#2", "Pressed By", WHOLE),
        ("recording", "Ida#3", "Recorded By", WHOLE),
        ("player", "Ida#3", "Cello", WHOLE),
        ("writer", "[traditional]#4", "Composed By", WHOLE),
        // Somebody who also played at their own studio is still somebody.
        ("recording", "Bo#5", "Recorded At", WHOLE),
        ("recording", "Bo#5", "Engineer", WHOLE),
    ];
    let expected = [
        ("Bo", true),
        ("Fern Rooms", false),
        ("Ida", true),
        ("Ida", true),
        ("Low Tide Discs", false),
        ("[traditional]", false),
    ];
    let expected = expected.map(|(name, may)| (name.to_owned(), may));
    assert_eq!(may_have_portraits(&[&credits]), expected);
}

/// The page prints "Engineer" for them, as no role has enough votes.
#[test]
fn company_of_which_editions_disagree_gets_no_portrait() {
    let printed = ["Recorded At", "Overdubbed At", "Edited At"];
    let printed = printed.map(|role| [("recording", "Fern Rooms#1", role, WHOLE)]);
    let found = may_have_portraits(&[&printed[0], &printed[1], &printed[2]]);
    assert_eq!(found, [("Fern Rooms".to_owned(), false)]);
}

fn artist(number: &str) -> Identifier {
    Identifier {
        scheme: "tin:artist".to_owned(),
        value: number.to_owned(),
    }
}

/// A member from one year to another, who has left where the second is known.
fn member(number: &str, begin_year: Option<i32>, end_year: Option<i32>) -> BandMember {
    BandMember {
        id: artist(number),
        begin_year,
        end_year,
        ended: end_year.is_some(),
        guest_or_touring: false,
    }
}

/// The page of an album of 1987 with one edition, by the band of these members.
fn page_by(credits: &[Said], members: Vec<BandMember>) -> Page {
    let lineup = BandLineup {
        members,
        release_year: Some(1987),
        ..BandLineup::default()
    };
    page_with(credits, &lineup, &BTreeMap::new())
}

fn page_with(
    credits: &[Said],
    lineup: &BandLineup,
    signals: &BTreeMap<Vec<Key>, PersonSignals>,
) -> Page {
    let words = Words::read(&FILES).unwrap();
    let editions = editions(&[credits]);
    let credits = merge(&TITLES, &editions, None, &[]);
    arrange(&credits, &TITLES, &editions, None, &words, lineup, signals)
}

fn led_by(page: &Page) -> Vec<&str> {
    page.lead.iter().map(|of| of.name.as_str()).collect()
}

#[test]
fn lead_has_one_entry_for_all_first_headings() {
    let page = page_by(
        &[
            ("player", "Ida#1", "Cello", on(&[0, 1])),
            ("writer", "Ida#1", "Written-By", on(&[1, 2])),
            ("producer", "Ida#1", "Producer", on(&[3])),
            ("mixing", "Ida#1", "Programmed By", on(&[0])),
            ("player", "Ida#1", "Programmed By", on(&[2])),
            ("artwork", "Ida#1", "Design", WHOLE),
            ("player", "Bo#2", "Gong", WHOLE),
        ],
        vec![member("1", Some(1980), None)],
    );
    assert_eq!(led_by(&page), ["Ida"]);
    let ida = &page.lead[0];
    assert_eq!(texts(ida), ["Cello", "Programming", "Writer", "Producer"]);
    // A role under two headings is on the tracks of both.
    assert_eq!(ida.roles[1].tracks, at(&[0, 2]));
    assert_eq!(ida.tracks, at(&[0, 1, 2, 3]));
    assert!(ida.band_member);
    let expected = [
        (Heading::Performers, vec!["Bo"]),
        (Heading::Artwork, vec!["Ida"]),
    ];
    assert_eq!(names(&page), expected);
    assert!(page.later[0].entries[0].band_member);
    assert!(!page.first[0].entries[0].band_member);
}

#[test]
fn dates_decide_whether_a_member_leads() {
    let guest = |of: BandMember| BandMember {
        guest_or_touring: true,
        ..of
    };
    let gone = |of: BandMember| BandMember { ended: true, ..of };
    // Whether they lead, and whether they are marked as a member.
    for (of, leads, is_member) in [
        (member("1", Some(1980), None), true, true),
        (member("1", Some(1987), Some(1987)), true, true),
        (member("1", None, Some(1990)), true, true),
        (member("1", Some(1988), None), false, false),
        (member("1", Some(1980), Some(1986)), false, false),
        (member("1", None, None), false, true),
        (gone(member("1", None, None)), false, true),
        // They left at a time that nobody gives.
        (gone(member("1", Some(1980), None)), false, false),
        (guest(member("1", Some(1980), None)), false, false),
        (guest(member("1", None, None)), false, false),
        (member("2", Some(1980), None), false, false),
    ] {
        let page = page_by(&[("player", "Ida#1", "Cello", WHOLE)], vec![of.clone()]);
        assert_eq!(!page.lead.is_empty(), leads, "{of:?}");
        assert_eq!(page.first.is_empty(), leads, "{of:?}");
        let entry = page.lead.first().or_else(|| page.first[0].entries.first());
        assert_eq!(entry.unwrap().band_member, is_member, "{of:?}");
    }
    // Any of their times is enough.
    let times = vec![
        member("1", Some(1970), Some(1975)),
        member("1", Some(1985), None),
    ];
    let page = page_by(&[("player", "Ida#1", "Cello", WHOLE)], times);
    assert_eq!(led_by(&page), ["Ida"]);
}

#[test]
fn member_without_a_known_release_year_does_not_lead() {
    let left = member("3", Some(1980), Some(1985));
    let lineup = BandLineup {
        members: vec![member("1", Some(1980), None), member("2", None, None), left],
        ..BandLineup::default()
    };
    let credits = ["Ida#1", "Una#2", "Wim#3"].map(|who| ("player", who, "Cello", WHOLE));
    let page = page_with(&credits, &lineup, &BTreeMap::new());
    assert_eq!(page.lead, []);
    // Whoever may have been in it is marked, with dates or without.
    let marks = page.first[0].entries.iter();
    let marks: Vec<_> = marks.map(|of| (&*of.name, of.band_member)).collect();
    assert_eq!(marks, [("Ida", true), ("Una", true), ("Wim", false)]);
}

#[test]
fn member_with_secondary_credits_alone_does_not_lead() {
    let page = page_by(
        &[
            ("artwork", "Ida#1", "Design", WHOLE),
            ("recording", "Ida#1", "Engineer [Assistant]", WHOLE),
        ],
        vec![member("1", Some(1980), None)],
    );
    assert_eq!((page.lead.len(), page.later.len()), (0, 2));
}

#[test]
fn solo_artist_leads_and_is_no_member() {
    let lineup = BandLineup {
        solo_artists: [artist("1"), artist("3")].into(),
        ..BandLineup::default()
    };
    let credits = [
        ("writer", "Ida#1", "Written-By", on(&[0])),
        ("player", "Bo#2", "Gong", WHOLE),
        ("player", "[unknown]#3", "Lute", WHOLE),
    ];
    let page = page_with(&credits, &lineup, &BTreeMap::new());
    assert_eq!(
        (led_by(&page), page.lead[0].band_member),
        (vec!["Ida"], false)
    );
}

#[test]
fn band_never_leads_its_own_album() {
    let mut editions = editions(&[&[
        ("player", "Moss Arcade#5", "Choir", WHOLE),
        ("player", "Ida#1", "Cello", WHOLE),
    ]]);
    let act = editions[0].credits[0].person.clone();
    editions[0].acts.push(act);
    let known = Verified {
        id: artist("5"),
        links: Vec::new(),
        is_group: true,
    };
    let lineup = BandLineup {
        solo_artists: [artist("5")].into(),
        members: ["1", "5"].map(|of| member(of, Some(1980), None)).into(),
        release_year: Some(1987),
    };
    let credits = merge(&TITLES, &editions, None, &[known]);
    let words = Words::read(&FILES).unwrap();
    let signals = BTreeMap::new();
    let page = arrange(
        &credits, &TITLES, &editions, None, &words, &lineup, &signals,
    );
    assert_eq!(led_by(&page), ["Ida"]);
    let band = &page.first[0].entries[0];
    assert_eq!(
        (band.name.as_str(), band.band_member),
        ("Moss Arcade", false)
    );
}

#[test]
fn lead_goes_by_tracks_then_name() {
    let credits = [
        ("player", "Una#1", "Cello", on(&[0, 1])),
        ("player", "Åse#2", "Lute", on(&[2, 3])),
        ("player", "Wim#3", "Gong", on(&[0])),
        ("writer", "Wim#3", "Written-By", on(&[1, 2])),
    ];
    let members = ["1", "2", "3"].map(|of| member(of, Some(1980), None));
    assert_eq!(
        led_by(&page_by(&credits, members.into())),
        ["Wim", "Åse", "Una"]
    );
}

#[test]
fn performers_go_by_what_they_did_before_tracks() {
    let page = page(&[
        ("player", "A#1", "Performer", WHOLE),
        ("player", "B#2", "Arranged By", WHOLE),
        ("player", "C#3", "Conductor", WHOLE),
        ("player", "D#4", "Programmed By", WHOLE),
        ("player", "E#5", "Orchestrated By", on(&[0, 1, 2])),
        ("player", "F#6", "Cello", on(&[0])),
        ("player", "G#7", "Arranged By", WHOLE),
        ("player", "G#7", "Lute", on(&[1])),
        ("player", "H#8", "Musician", WHOLE),
    ]);
    let expected = vec!["G", "F", "B", "C", "D", "E", "A", "H"];
    assert_eq!(names(&page), [(Heading::Performers, expected)]);
}

#[test]
fn ties_go_by_the_library_then_a_portrait_then_the_name() {
    let known = |number: &str, artist_albums, credited_albums, has_portrait| {
        let signals = PersonSignals {
            artist_albums,
            credited_albums,
            has_portrait,
        };
        (vec![Key::Id(artist(number))], signals)
    };
    let signals = BTreeMap::from([
        known("2", 0, 0, true),
        known("3", 0, 4, false),
        known("4", 1, 0, false),
        known("5", 9, 9, true),
    ]);
    let people = ["A#1", "B#2", "C#3", "D#4"];
    let expected = ["D", "C", "B", "A"];
    for (class, role, heading) in [
        ("player", "Cello", Heading::Performers),
        ("writer", "Written-By", Heading::Writing),
        ("producer", "Producer", Heading::ProductionAndSound),
        ("artwork", "Design", Heading::Artwork),
    ] {
        let mut credits: Vec<Said> = people.map(|who| (class, who, role, WHOLE)).into();
        // More tracks go before all of that.
        credits.push((class, "E#5", role, on(&[0])));
        let page = page_with(&credits, &BandLineup::default(), &signals);
        let expected = expected.iter().copied().chain(["E"]).collect();
        assert_eq!(names(&page), [(heading, expected)]);
    }
}
