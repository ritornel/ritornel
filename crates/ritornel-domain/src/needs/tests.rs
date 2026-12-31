use super::*;
use crate::artwork::{Asked, Key, Offered};

const RELEASE: &str = "musicbrainz:release";
const NOW: i64 = 1_900_000_000_000;
const DAY: i64 = 86_400_000;

fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

fn named(scheme: &str, value: &str) -> Identifier {
    Identifier::given(scheme, value)
}

fn shipped() -> identify::Policy {
    identify::Policy::shipped().unwrap()
}

/// MusicBrainz, Discogs, which has editions, and those that have pictures.
fn providers() -> Vec<ProviderFacts> {
    let pictures = |key: &str| ProviderFacts {
        key: key.to_owned(),
        pictures: ArtworkRole::ALL.into(),
        ..ProviderFacts::default()
    };
    let credits = |version, matches: Option<&str>| {
        let matches = matches.map(str::to_owned);
        Some(CreditFacts { version, matches })
    };
    vec![
        ProviderFacts {
            key: "musicbrainz".to_owned(),
            identifies: Some("reader 1".to_owned()),
            credits: credits(7, Some(RELEASE)),
            links: true,
            ..ProviderFacts::default()
        },
        ProviderFacts {
            key: "discogs".to_owned(),
            credits: credits(3, None),
            ..ProviderFacts::default()
        },
        pictures("coverartarchive"),
        pictures("itunes"),
        pictures("fanarttv"),
    ]
}

fn asked_with(
    library: &LibraryFacts,
    policy: &identify::Policy,
    providers: &[ProviderFacts],
) -> BTreeSet<Need> {
    let artwork = ArtworkRole::ALL.map(|role| ArtworkPolicy::shipped(role).unwrap());
    let policy = Policy {
        identification: Some(policy),
        artwork: &artwork.each_ref(),
        now_ms: NOW,
    };
    needs(library, &policy, providers)
}

fn asked(library: &LibraryFacts) -> BTreeSet<Need> {
    asked_with(library, &shipped(), &providers())
}

fn only(needs: BTreeSet<Need>) -> Need {
    assert_eq!(needs.len(), 1, "{needs:?}");
    needs.into_iter().next().unwrap()
}

/// Each as who is asked for what.
fn told(needs: &BTreeSet<Need>) -> Vec<String> {
    let told = needs
        .iter()
        .map(|need| format!("{} {}", need.provider, need.operation));
    told.collect()
}

mod identification {
    use super::*;

    const BEFORE: &str = "7-83fce0362eeaa80b60f69e3da07c54c1770d99bf";

    fn attached(policy: &str) -> DecisionFacts {
        DecisionFacts {
            policy: policy.to_owned(),
            reader: "reader 1".to_owned(),
            is_settled: true,
            is_of_evidence: true,
            is_named: false,
            is_partial: false,
            missing_audio: false,
        }
    }

    fn of(decision: Option<DecisionFacts>) -> LibraryFacts {
        LibraryFacts {
            releases: vec![ReleaseFacts {
                id: id(1),
                evidence: vec![1],
                decision,
            }],
            ..LibraryFacts::default()
        }
    }

    #[test]
    fn undecided_release_is_asked_about_once() {
        let need = only(asked(&of(None)));
        assert_eq!(need.subject, SubjectId::Release(id(1)));
        assert_eq!(
            (need.provider.as_str(), need.operation),
            ("musicbrainz", Operation::Identify)
        );
    }

    #[test]
    fn nobody_is_asked_who_is_not_there() {
        let nobody = asked_with(&of(None), &shipped(), &providers()[1..]);
        assert_eq!(told(&nobody), [""; 0]);
    }

    #[test]
    fn complete_miss_is_an_answer() {
        let miss = DecisionFacts {
            is_settled: false,
            ..attached(&shipped().recorded_version())
        };
        assert!(asked(&of(Some(miss))).is_empty());
    }

    #[test]
    fn what_a_policy_shipped_before_settled_is_an_answer() {
        assert!(asked(&of(Some(attached(BEFORE)))).is_empty());
        let partial = DecisionFacts {
            missing_audio: true,
            ..attached(BEFORE)
        };
        assert_eq!(asked(&of(Some(partial))).len(), 1);
        let miss = DecisionFacts {
            is_settled: false,
            ..attached(BEFORE)
        };
        assert_eq!(asked(&of(Some(miss))).len(), 1);
    }

    #[test]
    fn added_disc_evidence_only_preserves_valid_stock_matches() {
        let mut decision = attached("8-dbab30e9658f42c2d3643cfdd666cef6749bf4e5");
        decision.reader = "musicbrainz releases 7, musicbrainz discs 1".to_owned();
        let now = Some("musicbrainz releases 7, musicbrainz discs 2");
        assert!(decision.is_answer(&shipped(), now));
        assert!(!decision.is_answer(
            &shipped(),
            Some("musicbrainz releases 8, musicbrainz discs 2")
        ));
        decision.missing_audio = true;
        assert!(!decision.is_answer(&shipped(), now));
        assert!(!decision.is_answer(&shipped(), None));
        decision.policy = shipped().recorded_version();
        assert!(!decision.is_answer(&shipped(), None));
    }

    #[test]
    fn settings_of_the_listener_decide_again() {
        let overrides = "search.on = false".parse().unwrap();
        let custom = identify::Policy::effective(&overrides).unwrap();
        let decided = [BEFORE.to_owned(), shipped().recorded_version()];
        for decided in decided {
            let library = of(Some(attached(&decided)));
            assert_eq!(asked_with(&library, &custom, &providers()).len(), 1);
        }
        let library = of(Some(attached(&custom.recorded_version())));
        assert!(asked_with(&library, &custom, &providers()).is_empty());
        // And once they are taken back.
        assert_eq!(asked(&library).len(), 1);
    }

    #[test]
    fn decision_is_made_again_where_it_rests_on_something_else() {
        let stands = attached(&shipped().recorded_version());
        let other_reader = DecisionFacts {
            reader: "reader 0".to_owned(),
            ..stands.clone()
        };
        let partial = DecisionFacts {
            is_partial: true,
            ..stands.clone()
        };
        let other_files = DecisionFacts {
            is_of_evidence: false,
            ..stands.clone()
        };
        for of_other in [other_reader, partial, other_files.clone()] {
            assert_eq!(asked(&of(Some(of_other.clone()))).len(), 1, "{of_other:?}");
        }
        let named = DecisionFacts {
            is_named: true,
            ..other_files
        };
        assert!(asked(&of(Some(named))).is_empty());
    }

    /// The files of both are on the one that is left, whose evidence is another then.
    #[test]
    fn merged_releases_are_one_subject() {
        let facts = |byte, evidence: &[u8]| ReleaseFacts {
            id: id(byte),
            evidence: evidence.to_vec(),
            decision: None,
        };
        let apart = LibraryFacts {
            releases: vec![facts(1, &[1]), facts(2, &[2])],
            ..LibraryFacts::default()
        };
        let before = asked(&apart);
        assert_eq!(before.len(), 2);
        let mut joined = apart.clone();
        joined.successors = [(id(1), id(3)), (id(3), id(2))].into();
        joined.releases[1].evidence = vec![1, 2];
        let after = only(asked(&joined));
        assert_eq!(after.subject, SubjectId::Release(id(2)));
        assert!(!before.contains(&after));
        // One that is read by its old ID alone is asked about by the new one.
        joined.releases.pop();
        let after = only(asked(&joined));
        assert_eq!(after.subject, SubjectId::Release(id(2)));
        // Split again, each is what it was.
        assert_eq!(asked(&apart), before);
    }

    #[test]
    fn successors_in_a_ring_end() {
        let mut ring = of(None);
        ring.successors = [(id(1), id(2)), (id(2), id(1))].into();
        assert_eq!(only(asked(&ring)).subject, SubjectId::Release(id(2)));
    }

    #[test]
    fn policy_and_evidence_are_in_the_version() {
        let first = only(asked(&of(None))).input_version;
        let custom = identify::Policy::effective(&"search.on = false".parse().unwrap()).unwrap();
        let by_settings = only(asked_with(&of(None), &custom, &providers()));
        let mut other = of(None);
        other.releases[0].evidence = vec![2];
        let by_files = only(asked(&other));
        assert!(by_settings.input_version != first && by_files.input_version != first);
    }
}

mod credits {
    use super::*;

    const SAID: DocumentFacts = DocumentFacts {
        version: 7,
        is_found: true,
        rev: 4,
    };

    fn of(document: Option<DocumentFacts>, choice: Option<ChoiceFacts>) -> LibraryFacts {
        let of = |key: &str| key.to_owned();
        LibraryFacts {
            matches: vec![MatchFacts {
                to: named(RELEASE, "A"),
                documents: document
                    .map(|said| (of("musicbrainz"), said))
                    .into_iter()
                    .collect(),
                choices: choice
                    .map(|choice| (of("discogs"), choice))
                    .into_iter()
                    .collect(),
            }],
            ..LibraryFacts::default()
        }
    }

    fn chosen(of: DocumentFacts, is_whole: bool) -> ChoiceFacts {
        ChoiceFacts {
            basis: basis(("musicbrainz", of), ("discogs", 3), "discogs:release 1"),
            is_whole,
        }
    }

    #[test]
    fn editions_wait_for_the_release_that_names_them() {
        assert_eq!(told(&asked(&of(None, None))), ["musicbrainz credits"]);
        assert_eq!(told(&asked(&of(Some(SAID), None))), ["discogs editions"]);
        let old = DocumentFacts { version: 6, ..SAID };
        let choice = Some(chosen(old, true));
        assert_eq!(
            told(&asked(&of(Some(old), choice))),
            ["musicbrainz credits"]
        );
    }

    #[test]
    fn release_that_is_not_there_is_an_answer() {
        let absent = DocumentFacts {
            is_found: false,
            ..SAID
        };
        assert!(asked(&of(Some(absent), None)).is_empty());
    }

    #[test]
    fn choice_stands_for_as_long_as_what_it_was_made_by() {
        assert!(asked(&of(Some(SAID), Some(chosen(SAID, true)))).is_empty());
        let later = DocumentFacts { rev: 5, ..SAID };
        for (said, choice) in [
            (SAID, chosen(SAID, false)),
            (later, chosen(SAID, true)),
            (SAID, chosen(DocumentFacts { version: 6, ..SAID }, true)),
        ] {
            let needs = asked(&of(Some(said), Some(choice)));
            assert_eq!(told(&needs), ["discogs editions"]);
        }
        // What failed by the earlier release holds nothing back.
        let version = |said| only(asked(&of(Some(said), None))).input_version;
        assert_ne!(version(SAID), version(later));
    }

    /// Its word still leads to editions.
    #[test]
    fn stored_release_of_a_service_that_is_off_counts() {
        let discogs = &providers()[1..];
        let policy = shipped();
        let old = DocumentFacts { version: 6, ..SAID };
        let needs = |document| asked_with(&of(document, None), &policy, discogs);
        assert_eq!(told(&needs(Some(old))), ["discogs editions"]);
        assert!(needs(None).is_empty());
    }

    /// Not the first by its name.
    #[test]
    fn release_is_named_by_the_first_of_the_providers() {
        let absent = DocumentFacts {
            is_found: false,
            ..SAID
        };
        let mut library = of(Some(SAID), None);
        let documents = &mut library.matches[0].documents;
        documents.insert("atlas".to_owned(), absent);
        let needs = asked_with(&library, &shipped(), &providers()[..2]);
        assert_eq!(told(&needs), ["discogs editions"]);
        let by_musicbrainz = only(asked(&of(Some(SAID), None)));
        assert_eq!(only(needs), by_musicbrainz);
    }

    #[test]
    fn id_of_another_service_is_asked_about_nowhere() {
        let mut other = of(None, None);
        other.matches[0].to = named("tin:release", "Ab7");
        assert!(asked(&other).is_empty());
    }
}

mod pictures {
    use super::*;

    fn key(source: &str, kind: KeyKind, answer: Answer) -> KeyFacts {
        let references = match &answer {
            Answer::There(offers) => (0..offers.len()).map(|of| of.to_string()).collect(),
            _ => Vec::new(),
        };
        KeyFacts {
            asked: Asked {
                key: Key {
                    source: source.to_owned(),
                    kind,
                    cassette_only: false,
                },
                answer,
            },
            value: "1".to_owned(),
            references,
        }
    }

    fn one(picture: Picture) -> Answer {
        Answer::There(vec![Offered {
            picture,
            size: None,
        }])
    }

    fn cover(keys: Vec<KeyFacts>) -> PictureFacts {
        PictureFacts {
            subject: SubjectId::Release(id(1)),
            role: ArtworkRole::Cover,
            ids: [named(RELEASE, "A")].into(),
            own: OwnArt::None,
            is_unidentified: false,
            links: LinkFacts::default(),
            keys,
        }
    }

    fn portrait(links: LinkFacts, keys: Vec<KeyFacts>) -> PictureFacts {
        PictureFacts {
            subject: SubjectId::Artist(id(1)),
            role: ArtworkRole::Portrait,
            ids: [named("musicbrainz:artist", "A")].into(),
            links,
            ..cover(keys)
        }
    }

    fn of(facts: PictureFacts) -> LibraryFacts {
        LibraryFacts {
            pictures: vec![facts],
            ..LibraryFacts::default()
        }
    }

    fn needed(facts: PictureFacts) -> Vec<String> {
        told(&asked(&of(facts)))
    }

    #[test]
    fn sources_are_asked_in_the_order_of_the_policy() {
        let archive = |answer| key("coverartarchive", KeyKind::Release, answer);
        let names = || key("itunes", KeyKind::Names, Answer::Unasked);
        assert_eq!(
            needed(cover(vec![names(), archive(Answer::Unasked)])),
            ["coverartarchive offers/album_cover/release"]
        );
        let miss = Answer::NotThere { at_ms: NOW - DAY };
        assert_eq!(
            needed(cover(vec![names(), archive(miss)])),
            ["itunes offers/album_cover/names"]
        );
        assert_eq!(
            needed(cover(vec![names(), archive(one(Picture::Pending))])),
            ["coverartarchive download/album_cover/release"]
        );
    }

    #[test]
    fn picture_that_could_not_be_had_is_still_needed() {
        let archive = |answer| key("coverartarchive", KeyKind::Release, answer);
        let failed = needed(cover(vec![archive(one(Picture::NotNow))]));
        assert_eq!(failed, ["coverartarchive download/album_cover/release"]);
        // But not where the next front of the same release does as well.
        let sized = |picture, size| Offered {
            picture,
            size: Some(size),
        };
        let fronts = Answer::There(vec![
            sized(Picture::Stored, (1200, 1000)),
            sized(Picture::NotNow, (1200, 1200)),
            sized(Picture::Stored, (1200, 1200)),
        ]);
        assert_eq!(needed(cover(vec![archive(fronts)])), [""; 0]);
    }

    #[test]
    fn complete_miss_is_an_answer_until_it_is_old() {
        let miss = |days| {
            let at_ms = NOW - days * DAY;
            needed(cover(vec![key(
                "coverartarchive",
                KeyKind::Release,
                Answer::NotThere { at_ms },
            )]))
        };
        assert_eq!(miss(29), [""; 0]);
        assert_eq!(miss(30), ["coverartarchive offers/album_cover/release"]);
    }

    #[test]
    fn own_art_and_a_role_without_a_policy_need_nothing() {
        let asked_by = || vec![key("itunes", KeyKind::Names, Answer::Unasked)];
        let own = PictureFacts {
            own: OwnArt::Usable,
            ..cover(asked_by())
        };
        assert_eq!(needed(own), [""; 0]);
        let policy = Policy {
            identification: None,
            artwork: &[],
            now_ms: NOW,
        };
        assert!(needs(&of(cover(asked_by())), &policy, &providers()).is_empty());
    }

    #[test]
    fn names_wait_for_the_identification() {
        let facts = PictureFacts {
            is_unidentified: true,
            ..cover(vec![key("itunes", KeyKind::Names, Answer::Unasked)])
        };
        assert_eq!(needed(facts), [""; 0]);
    }

    #[test]
    fn links_are_learnt_first_and_again_only_for_want_of_a_picture() {
        let links = |days: Option<i64>, is_whole| LinkFacts {
            provider: Some("musicbrainz".to_owned()),
            asked_at_ms: days.map(|days| NOW - days * DAY),
            is_whole,
            ..LinkFacts::default()
        };
        let fanart = |answer| vec![key("fanarttv", KeyKind::Artist, answer)];
        let learn = ["musicbrainz links"];
        assert_eq!(
            needed(portrait(links(None, false), fanart(Answer::Unasked))),
            learn
        );
        let ask = ["fanarttv offers/artist_portrait/artist"];
        assert_eq!(
            needed(portrait(links(Some(90), false), fanart(Answer::Unasked))),
            ask
        );
        let miss = || fanart(Answer::NotThere { at_ms: NOW });
        assert_eq!(needed(portrait(links(Some(90), false), miss())), learn);
        for fresh in [links(Some(90), true), links(Some(1), false)] {
            assert_eq!(needed(portrait(fresh, miss())), [""; 0]);
        }
        let stored = fanart(one(Picture::Stored));
        assert_eq!(needed(portrait(links(Some(90), false), stored)), [""; 0]);
        // A studio has none, whatever a source may have.
        let nobody = LinkFacts {
            is_nobody: true,
            ..links(Some(1), true)
        };
        assert_eq!(needed(portrait(nobody, fanart(Answer::Unasked))), [""; 0]);
    }

    #[test]
    fn members_are_learnt_once_a_group_has_its_picture() {
        let group = || LinkFacts {
            provider: Some("musicbrainz".to_owned()),
            asked_at_ms: Some(NOW),
            is_whole: true,
            is_nobody: false,
            lacks_members: true,
        };
        let fanart = |answer| vec![key("fanarttv", KeyKind::Artist, answer)];
        assert_eq!(
            needed(portrait(group(), fanart(Answer::Unasked))),
            ["fanarttv offers/artist_portrait/artist"]
        );
        for had in [one(Picture::Stored), Answer::NotThere { at_ms: NOW }] {
            let facts = portrait(group(), fanart(had));
            assert_eq!(needed(facts), ["musicbrainz links"]);
        }
    }

    /// What it had before shows, and the next in the order of the policy is asked.
    #[test]
    fn nobody_is_asked_for_pictures_who_is_not_there() {
        let archive = |answer| key("coverartarchive", KeyKind::Release, answer);
        let names = || key("itunes", KeyKind::Names, Answer::Unasked);
        let needed = |keys, without: &str| {
            let mut providers = providers();
            providers.retain(|of| of.key != without);
            told(&asked_with(&of(cover(keys)), &shipped(), &providers))
        };
        let next = ["itunes offers/album_cover/names"];
        for answer in [Answer::Unasked, one(Picture::Pending)] {
            assert_eq!(
                needed(vec![archive(answer), names()], "coverartarchive"),
                next
            );
        }
        let stored = archive(one(Picture::Stored));
        assert_eq!(needed(vec![stored, names()], "coverartarchive"), [""; 0]);
        assert_eq!(needed(vec![names()], "itunes"), [""; 0]);
    }

    /// Nor is it waited for.
    #[test]
    fn links_that_nobody_can_say_are_not_needed() {
        let links = LinkFacts {
            provider: Some("musicbrainz".to_owned()),
            ..LinkFacts::default()
        };
        let facts = of(portrait(
            links,
            vec![key("fanarttv", KeyKind::Artist, Answer::Unasked)],
        ));
        let mut providers = providers();
        providers[0].links = false;
        let needs = asked_with(&facts, &shipped(), &providers);
        assert_eq!(told(&needs), ["fanarttv offers/artist_portrait/artist"]);
    }

    /// Artists that are joined or split have other IDs, and their albums the same files.
    #[test]
    fn reconciled_artist_changes_pictures_alone() {
        let library = |artist, ids: &[&str]| LibraryFacts {
            releases: vec![ReleaseFacts {
                id: id(9),
                evidence: vec![1],
                decision: None,
            }],
            successors: [(id(1), id(2))].into(),
            pictures: vec![PictureFacts {
                subject: SubjectId::Artist(artist),
                ids: ids
                    .iter()
                    .map(|of| named("musicbrainz:artist", of))
                    .collect(),
                ..portrait(
                    LinkFacts::default(),
                    vec![key("fanarttv", KeyKind::Artist, Answer::Unasked)],
                )
            }],
            ..LibraryFacts::default()
        };
        let of = |artist, ids: &[&str]| {
            let needs = asked(&library(artist, ids)).into_iter();
            let (albums, pictures): (Vec<_>, Vec<_>) =
                needs.partition(|need| need.operation == Operation::Identify);
            (albums, pictures.into_iter().next().unwrap())
        };
        let (albums, alone) = of(id(2), &["a"]);
        let (albums_after, joined) = of(id(1), &["a", "b"]);
        assert_eq!(albums, albums_after);
        // By the artist that is left.
        assert_eq!(joined.subject, SubjectId::Artist(id(2)));
        assert_ne!(alone.input_version, joined.input_version);
        assert_eq!(of(id(2), &["b", "a"]).1, joined);
    }

    #[test]
    fn each_picture_of_an_answer_is_a_need_of_its_own() {
        let offers = |first| {
            let offers = [first, Picture::Pending].map(|picture| Offered {
                picture,
                size: None,
            });
            let answer = Answer::There(offers.to_vec());
            let facts = cover(vec![key("itunes", KeyKind::Names, answer)]);
            only(asked(&of(facts))).input_version
        };
        assert_ne!(offers(Picture::Pending), offers(Picture::Dropped));
    }
}

#[test]
fn parts_of_a_version_do_not_run_together() {
    let of = |parts: &[&str]| InputVersion::of(parts.iter().map(|part| part.as_bytes()));
    assert_ne!(of(&["ab", "c"]), of(&["a", "bc"]));
    assert_eq!(of(&["ab"]).as_bytes().len(), 20);
}

#[test]
fn ids_are_written_as_their_service_does() {
    let upper = "0000000A-0000-4000-8000-00000000000B";
    let given = |scheme: &str, value: &str| named(scheme, value).value;
    assert_eq!(given(RELEASE, &format!(" {upper} ")), upper.to_lowercase());
    assert_eq!(given("acoustid", upper), upper.to_lowercase());
    assert_eq!(given("isrc", "gbaye0000001"), "GBAYE0000001");
    // Another service may have both.
    assert_eq!(given("tin:release", "Ab7"), "Ab7");
    assert_ne!(named("tin:release", "Ab7"), named("tin:release", "ab7"));
}
