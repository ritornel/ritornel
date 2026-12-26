use super::Answer::{NotNow, NotThere, There, Unasked};
use super::*;

const NOW: i64 = 1_900_000_000_000;
const DAYS_30: i64 = 30 * 86_400_000;
/// Said a moment ago.
const NONE: Answer = NotThere { at_ms: NOW - 1 };

fn policy() -> ArtworkPolicy {
    ArtworkPolicy::shipped(ArtworkRole::Cover).unwrap()
}

/// The key of a rule by its name, such as `itunes.names`.
fn asked(name: &str, answer: Answer) -> Asked {
    let policy = policy();
    let is_it = |rule: &Rule<'_>| format!("{}.{}", rule.source, rule.kind.name()) == name;
    let rule = policy.rules().find(is_it).unwrap();
    let key = Key {
        source: rule.source.to_owned(),
        kind: rule.kind,
        cassette_only: false,
    };
    Asked {
        key,
        answer,
        pixels: None,
    }
}

fn cassette(name: &str, answer: Answer) -> Asked {
    let mut asked = asked(name, answer);
    asked.key.cassette_only = true;
    asked
}

/// An album with a key for each rule, in order.
fn album(answers: [Answer; 5]) -> [Asked; 5] {
    let [release, group, barcode, names, linked] = answers;
    [
        asked("coverartarchive.release", release),
        asked("coverartarchive.release_group", group),
        asked("itunes.barcode", barcode),
        asked("itunes.names", names),
        asked("discogs.linked_release", linked),
    ]
}

/// The same of an album whose matched release is all cassettes.
fn cassette_album(answers: [Answer; 5]) -> [Asked; 5] {
    let mut keys = album(answers);
    keys[0].key.cassette_only = true;
    keys[2].key.cassette_only = true;
    keys
}

fn one(picture: Picture) -> Answer {
    There(vec![picture])
}

fn at(key: usize, offer: usize) -> At {
    At { key, offer }
}

fn next(keys: &[Asked]) -> NextStep {
    policy().next_step(keys, NOW)
}

fn done(key: usize, offer: usize) -> NextStep {
    NextStep::Done(Some(at(key, offer)))
}

#[test]
fn only_names_outlive_a_refused_match() {
    let policy = policy();
    let kinds = policy.rules().map(|rule| rule.kind);
    let (by_match, others): (Vec<_>, Vec<_>) = kinds.partition(|kind| kind.depends_on_match());
    assert_eq!(others, [KeyKind::Names]);
    assert_eq!(by_match.len(), 4);
}

#[test]
fn edition_is_unsure_by_release_group_and_by_names() {
    let policy = policy();
    let unsure = policy.rules().filter(|rule| rule.kind.is_edition_unsure());
    let unsure: Vec<_> = unsure.map(|rule| rule.kind).collect();
    assert_eq!(unsure, [KeyKind::ReleaseGroup, KeyKind::Names]);
}

mod order {
    use super::Picture::{Pending, Stored};
    use super::*;

    #[test]
    fn offers_go_by_rule_and_then_as_the_source_has_them() {
        let mut keys = album([
            There(vec![Pending; 2]),
            one(Pending),
            NONE,
            There(vec![Pending; 3]),
            one(Pending),
        ]);
        let order = [
            at(0, 0),
            at(0, 1),
            at(1, 0),
            at(3, 0),
            at(3, 1),
            at(3, 2),
            at(4, 0),
        ];
        assert_eq!(policy().in_order(&keys), order);
        // Whatever order the keys are given in.
        keys.reverse();
        let turned = order.map(|of| at(4 - of.key, of.offer));
        assert_eq!(policy().in_order(&keys), turned);
    }

    #[test]
    fn cassettes_come_last_and_keep_their_order() {
        let mut keys = cassette_album([(); 5].map(|()| one(Pending)));
        let order = |keys: &[Asked]| -> Vec<usize> {
            let order = policy().in_order(keys);
            order.into_iter().map(|of| of.key).collect()
        };
        assert_eq!(order(&keys), [1, 3, 4, 0, 2]);
        keys[4].key.cassette_only = true;
        assert_eq!(order(&keys), [1, 3, 0, 2, 4]);
    }

    #[test]
    fn override_changes_the_order_and_what_counts() {
        let keys = album([(); 5].map(|()| one(Stored)));
        let overrides = r#"
            order = [
                "discogs.linked_release",
                "itunes.names",
                "itunes.barcode",
                "coverartarchive.release_group",
                "coverartarchive.release",
            ]
            discogs.linked_release.on = false
            "#;
        let policy =
            ArtworkPolicy::effective(ArtworkRole::Cover, &overrides.parse().unwrap()).unwrap();
        let order = policy.in_order(&keys);
        assert_eq!(order, [at(3, 0), at(2, 0), at(1, 0), at(0, 0)]);
        assert_eq!(policy.automatic(&keys), Some(at(3, 0)));
        assert_eq!(policy.next_step(&keys, NOW), done(3, 0));
        // A key that no rule asks for is not work either.
        assert_eq!(
            policy.next_step(&keys[4..], NOW),
            NextStep::Done(None),
            "it is off"
        );
    }

    #[test]
    fn first_stored_picture_shows() {
        let shown = |keys: &[Asked]| policy().automatic(keys);
        assert_eq!(shown(&[]), None);
        let unstored = There(vec![Pending, Picture::Dropped, Picture::NotNow]);
        let mut keys = album([
            unstored,
            NotNow,
            There(vec![Pending, Stored]),
            one(Stored),
            Unasked,
        ]);
        assert_eq!(shown(&keys), Some(at(2, 1)));
        keys[2].key.cassette_only = true;
        assert_eq!(shown(&keys), Some(at(3, 0)));
        keys[3].answer = NONE;
        assert_eq!(shown(&keys), Some(at(2, 1)));
        keys[2].answer = NONE;
        assert_eq!(shown(&keys), None);
    }
}

mod steps {
    use super::Picture::{Dropped, Pending, Stored};
    use super::*;

    #[test]
    fn keys_are_asked_in_order_until_a_cover_is_stored() {
        let mut keys = album([(); 5].map(|()| Unasked));
        for key in 0..4 {
            assert_eq!(next(&keys), NextStep::Ask(key));
            keys[key].answer = NONE;
        }
        keys[4].answer = one(Pending);
        assert_eq!(next(&keys), NextStep::Download(at(4, 0)));
        keys[4].answer = one(Stored);
        assert_eq!(next(&keys), done(4, 0));
        keys[4].answer = NONE;
        assert_eq!(next(&keys), NextStep::Done(None));
        assert_eq!(next(&[]), NextStep::Done(None));
    }

    #[test]
    fn stored_cover_ends_the_search() {
        let keys = album([NONE, one(Stored), Unasked, Unasked, Unasked]);
        assert_eq!(next(&keys), done(1, 0));
        // Nor is another of the same source downloaded.
        let keys = album([
            There(vec![Stored, Pending]),
            Unasked,
            Unasked,
            Unasked,
            Unasked,
        ]);
        assert_eq!(next(&keys), done(0, 0));
    }

    #[test]
    fn dropped_offer_gives_way_to_the_next() {
        let of = |offers: &[Picture]| {
            album([There(offers.to_vec()), Unasked, NONE, NONE, NONE]).to_vec()
        };
        let download = |offer| NextStep::Download(at(0, offer));
        assert_eq!(next(&of(&[Pending, Pending])), download(0));
        assert_eq!(next(&of(&[Dropped, Pending])), download(1));
        assert_eq!(next(&of(&[Dropped, Stored])), done(0, 1));
        assert_eq!(next(&of(&[Dropped, Dropped])), NextStep::Ask(1));
        assert_eq!(next(&of(&[])), NextStep::Ask(1));
    }

    /// So no name goes to a service because another one is down.
    #[test]
    fn failure_never_falls_through() {
        for failed in [
            NotNow,
            one(Picture::NotNow),
            There(vec![Dropped, Picture::NotNow, Pending]),
        ] {
            for later in [Unasked, one(Pending), one(Stored)] {
                let keys = album([NONE, failed.clone(), NONE, later, NONE]);
                assert_eq!(next(&keys), NextStep::Wait, "{keys:?}");
            }
        }
    }

    #[test]
    fn earlier_key_that_is_new_comes_first() {
        let by_names = asked("itunes.names", one(Stored));
        assert_eq!(next(std::slice::from_ref(&by_names)), done(0, 0));
        // The album is matched.
        let mut keys = vec![by_names, asked("coverartarchive.release", Unasked)];
        assert_eq!(next(&keys), NextStep::Ask(1));
        assert_eq!(policy().automatic(&keys), Some(at(0, 0)));
        keys[1].answer = one(Pending);
        assert_eq!(next(&keys), NextStep::Download(at(1, 0)));
        assert_eq!(policy().automatic(&keys), Some(at(0, 0)));
        keys[1].answer = one(Stored);
        assert_eq!(next(&keys), done(1, 0));
        assert_eq!(policy().automatic(&keys), Some(at(1, 0)));
        // Where it has nothing, the cover stays.
        keys[1].answer = NONE;
        assert_eq!(next(&keys), done(0, 0));
    }

    #[test]
    fn nothing_there_is_asked_again_after_its_days() {
        let of = |at_ms| [asked("itunes.names", NotThere { at_ms })];
        assert_eq!(next(&of(NOW - DAYS_30 + 1)), NextStep::Done(None));
        assert_eq!(next(&of(NOW - DAYS_30)), NextStep::Ask(0));
        // A clock that was ahead then.
        assert_eq!(next(&of(NOW + DAYS_30)), NextStep::Done(None));
        assert_eq!(next(&of(i64::MIN)), NextStep::Ask(0));
        let week = "not_there_days = 7".parse().unwrap();
        let week = ArtworkPolicy::effective(ArtworkRole::Cover, &week).unwrap();
        let of_week = of(NOW - DAYS_30 / 30 * 7);
        assert_eq!(week.next_step(&of_week, NOW), NextStep::Ask(0));
        assert_eq!(next(&of_week), NextStep::Done(None));
    }

    /// It would be refused: its pictures come with its credits.
    #[test]
    fn linked_release_is_never_asked_again() {
        let old = NotThere {
            at_ms: NOW - 2 * DAYS_30,
        };
        let keys = [asked("discogs.linked_release", old)];
        assert_eq!(next(&keys), NextStep::Done(None));
    }

    #[test]
    fn cassette_waits_until_no_other_key_has_a_cover() {
        let mut keys = cassette_album([(); 5].map(|()| Unasked));
        for key in [1, 3] {
            assert_eq!(next(&keys), NextStep::Ask(key));
            keys[key].answer = NONE;
        }
        keys[4].answer = one(Pending);
        assert_eq!(next(&keys), NextStep::Download(at(4, 0)));
        keys[4].answer = one(Dropped);
        assert_eq!(next(&keys), NextStep::Ask(0));
        keys[0].answer = NONE;
        assert_eq!(next(&keys), NextStep::Ask(2));
        keys[2].answer = one(Pending);
        assert_eq!(next(&keys), NextStep::Download(at(2, 0)));
        keys[2].answer = one(Stored);
        assert_eq!(next(&keys), done(2, 0));
    }

    #[test]
    fn other_cover_ends_the_search_whatever_a_cassette_has() {
        let outdated = NotThere {
            at_ms: NOW - DAYS_30,
        };
        for of in [Unasked, outdated, NotNow, one(Pending), one(Stored)] {
            let mut keys = cassette_album([of.clone(), one(Stored), of, NONE, NONE]);
            assert_eq!(next(&keys), done(1, 0), "{keys:?}");
            keys[1].answer = one(Pending);
            assert_eq!(next(&keys), NextStep::Download(at(1, 0)), "{keys:?}");
        }
    }

    #[test]
    fn cassette_that_is_stored_does_not_end_the_search() {
        let mut keys = cassette_album([one(Stored), NONE, NONE, Unasked, NONE]);
        assert_eq!(next(&keys), NextStep::Ask(3));
        assert_eq!(policy().automatic(&keys), Some(at(0, 0)));
        keys[3].answer = one(Stored);
        assert_eq!(next(&keys), done(3, 0));
        assert_eq!(policy().automatic(&keys), Some(at(3, 0)));
    }

    #[test]
    fn cassette_does_not_stand_in_for_a_failure() {
        for held in [Unasked, one(Pending), one(Stored)] {
            for failed in [NotNow, one(Picture::NotNow)] {
                let keys = cassette_album([held.clone(), NONE, NONE, failed, NONE]);
                assert_eq!(next(&keys), NextStep::Wait, "{keys:?}");
            }
        }
    }

    #[test]
    fn cassettes_go_down_their_own_order() {
        let of = |first: Answer, last: Answer| {
            [
                cassette("coverartarchive.release", first),
                cassette("itunes.barcode", last),
            ]
        };
        let both = of(There(vec![Dropped, Pending]), one(Pending));
        assert_eq!(next(&both), NextStep::Download(at(0, 1)));
        let second = of(one(Dropped), one(Pending));
        assert_eq!(next(&second), NextStep::Download(at(1, 0)));
        let failed = of(one(Picture::NotNow), one(Stored));
        assert_eq!(next(&failed), NextStep::Wait);
        let neither = of(one(Dropped), one(Dropped));
        assert_eq!(next(&neither), NextStep::Done(None));
    }
}

/// Fanart.tv and TheAudioDB are tried together for a portrait.
mod together {
    use super::Picture::{Dropped, Pending, Stored};
    use super::*;

    /// The portrait's keys at both, and at Wikimedia Commons.
    fn keys(answers: [(Answer, Option<u64>); 2]) -> Vec<Asked> {
        let [fanart, audiodb] = answers;
        let of = |source: &str, kind, (answer, pixels)| Asked {
            key: Key {
                source: source.to_owned(),
                kind,
                cassette_only: false,
            },
            answer,
            pixels,
        };
        vec![
            of("wikimedia", KeyKind::Wikidata, (one(Stored), Some(9_000))),
            of("theaudiodb", KeyKind::Artist, audiodb),
            of("fanarttv", KeyKind::Artist, fanart),
        ]
    }

    fn step(answers: [(Answer, Option<u64>); 2]) -> NextStep {
        let policy = ArtworkPolicy::shipped(ArtworkRole::Portrait).unwrap();
        policy.next_step(&keys(answers), NOW)
    }

    #[test]
    fn larger_picture_is_shown() {
        let of = |fanart, audiodb| step([(one(Stored), fanart), (one(Stored), audiodb)]);
        assert_eq!(of(Some(500), Some(600)), done(1, 0));
        assert_eq!(of(Some(600), Some(500)), done(2, 0));
        // Neither is larger.
        assert_eq!(of(Some(500), Some(500)), done(2, 0));
        assert_eq!(of(None, None), done(2, 0));
    }

    #[test]
    fn both_are_had_before_either_is_shown() {
        let stored = || (one(Stored), Some(500));
        assert_eq!(step([stored(), (Unasked, None)]), NextStep::Ask(1));
        let next = step([stored(), (one(Pending), None)]);
        assert_eq!(next, NextStep::Download(at(1, 0)));
        assert_eq!(step([stored(), (NotNow, None)]), NextStep::Wait);
        assert_eq!(step([stored(), (NONE, None)]), done(2, 0));
        assert_eq!(step([(one(Dropped), None), stored()]), done(1, 0));
        // Wikimedia Commons comes after both, however large its picture is.
        assert_eq!(step([(NONE, None), (NONE, None)]), done(0, 0));
    }

    #[test]
    fn one_that_had_nothing_is_asked_again_beside_the_other() {
        let policy = ArtworkPolicy::shipped(ArtworkRole::Portrait).unwrap();
        let again = policy.asks_again_at(&keys([(one(Stored), Some(500)), (NONE, None)]));
        assert_eq!(again, Some(NOW - 1 + DAYS_30));
    }
}
