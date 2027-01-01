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
    Asked { key, answer }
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

/// Pictures of which no size is known.
fn there(pictures: &[Picture]) -> Answer {
    let pictures = pictures.iter().map(|picture| Offered {
        picture: *picture,
        size: None,
    });
    There(pictures.collect())
}

fn one(picture: Picture) -> Answer {
    there(&[picture])
}

fn at(key: usize, offer: usize) -> At {
    At { key, offer }
}

fn next(keys: &[Asked]) -> NextStep {
    policy().next_step(keys, OwnArt::None, NOW)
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
            there(&[Pending; 2]),
            one(Pending),
            NONE,
            there(&[Pending; 3]),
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
        assert_eq!(policy.automatic(&keys, OwnArt::None), Some(at(3, 0)));
        assert_eq!(policy.next_step(&keys, OwnArt::None, NOW), done(3, 0));
        // A key that no rule asks for is not work either.
        assert_eq!(
            policy.next_step(&keys[4..], OwnArt::None, NOW),
            NextStep::Done(None),
            "it is off"
        );
    }

    #[test]
    fn first_stored_picture_shows() {
        let shown = |keys: &[Asked]| policy().automatic(keys, OwnArt::None);
        assert_eq!(shown(&[]), None);
        let unstored = there(&[Pending, Picture::Dropped, Picture::NotNow]);
        let mut keys = album([
            unstored,
            NotNow,
            there(&[Pending, Stored]),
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
            there(&[Stored, Pending]),
            Unasked,
            Unasked,
            Unasked,
            Unasked,
        ]);
        assert_eq!(next(&keys), done(0, 0));
    }

    #[test]
    fn dropped_offer_gives_way_to_the_next() {
        let of = |offers: &[Picture]| album([there(offers), Unasked, NONE, NONE, NONE]).to_vec();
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
            there(&[Dropped, Picture::NotNow, Pending]),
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
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
        keys[1].answer = one(Pending);
        assert_eq!(next(&keys), NextStep::Download(at(1, 0)));
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
        keys[1].answer = one(Stored);
        assert_eq!(next(&keys), done(1, 0));
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(1, 0)));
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
        assert_eq!(
            week.next_step(&of_week, OwnArt::None, NOW),
            NextStep::Ask(0)
        );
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
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
        keys[3].answer = one(Stored);
        assert_eq!(next(&keys), done(3, 0));
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(3, 0)));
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
        let both = of(there(&[Dropped, Pending]), one(Pending));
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
    fn keys(answers: [(Answer, Option<u32>); 2]) -> Vec<Asked> {
        let [fanart, audiodb] = answers;
        let of = |source: &str, kind, (mut answer, pixels): (Answer, Option<u32>)| {
            if let There(offers) = &mut answer {
                let size = pixels.map(|side| (side, side));
                offers.iter_mut().for_each(|of| of.size = size);
            }
            let key = Key {
                source: source.to_owned(),
                kind,
                cassette_only: false,
            };
            Asked { key, answer }
        };
        vec![
            of("wikimedia", KeyKind::Wikidata, (one(Stored), Some(9_000))),
            of("theaudiodb", KeyKind::Artist, audiodb),
            of("fanarttv", KeyKind::Artist, fanart),
        ]
    }

    fn step(answers: [(Answer, Option<u32>); 2]) -> NextStep {
        let policy = ArtworkPolicy::shipped(ArtworkRole::Portrait).unwrap();
        policy.next_step(&keys(answers), OwnArt::None, NOW)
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
    fn tiny_first_crop_does_not_set_the_rank_of_the_next() {
        let policy = ArtworkPolicy::shipped(ArtworkRole::Portrait).unwrap();
        let mut keys = keys([
            (there(&[Stored, Stored]), Some(600)),
            (one(Stored), Some(500)),
        ]);
        let There(offers) = &mut keys[2].answer else {
            unreachable!()
        };
        offers[0].size = Some((80, 80));
        assert_eq!(policy.automatic(&keys, OwnArt::None), Some(at(2, 1)));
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

/// What the cover of an album has to look like.
mod covers {
    use super::Picture::{Dropped, Pending, Stored};
    use super::*;

    const PENDING: Offered = of_no_size(Pending);
    const STORED: Offered = of_no_size(Stored);

    const fn of_no_size(picture: Picture) -> Offered {
        Offered {
            picture,
            size: None,
        }
    }

    fn sized(width: u32, height: u32) -> Offered {
        Offered {
            picture: Stored,
            size: Some((width, height)),
        }
    }

    fn one(cover: Offered) -> Answer {
        There(vec![cover])
    }

    fn square(side: u32) -> Offered {
        sized(side, side)
    }

    /// An album whose release has these fronts, and whose other keys have nothing.
    fn fronts(fronts: &[Offered]) -> [Asked; 5] {
        album([There(fronts.to_vec()), NONE, NONE, NONE, NONE])
    }

    fn download(key: usize, offer: usize) -> NextStep {
        NextStep::Download(at(key, offer))
    }

    /// The search is over, and the same picture shows.
    fn assert_done(keys: &[Asked], shown: Option<At>) {
        assert_eq!(next(keys), NextStep::Done(shown), "{keys:?}");
        assert_eq!(policy().automatic(keys, OwnArt::None), shown, "{keys:?}");
    }

    #[test]
    fn misshapen_cover_never_shows_by_itself() {
        for unfolded in [sized(2000, 996), sized(996, 2000), sized(630, 1000)] {
            assert!(!policy().may_show(unfolded.size, OwnArt::None));
            assert_done(&fronts(&[unfolded]), None);
            assert_eq!(next(&fronts(&[unfolded, PENDING])), download(0, 1));
            assert_done(&fronts(&[unfolded, square(300)]), Some(at(0, 1)));
            let keys = album([one(unfolded), one(PENDING), NONE, NONE, NONE]);
            assert_eq!(next(&keys), download(1, 0));
        }
    }

    /// Without rounding: 719 of 999 is 0.7197, and 719 of 998 is 0.7204.
    #[test]
    fn bounds_of_a_shape_are_exact() {
        for (size, may_show) in [
            (sized(720, 1000), true),
            (sized(1000, 720), true),
            (sized(719, 1000), false),
            (sized(719, 999), false),
            (sized(719, 998), true),
            (sized(u32::MAX, u32::MAX), true),
            (STORED, true),
        ] {
            assert_eq!(
                policy().may_show(size.size, OwnArt::None),
                may_show,
                "{size:?}"
            );
        }
    }

    /// A header is three times as wide as it is high.
    #[test]
    fn artist_pictures_need_a_minimum_short_side() {
        let rules = [
            (ArtworkRole::Portrait, "wikimedia", KeyKind::Wikidata),
            (ArtworkRole::Header, "fanarttv", KeyKind::Artist),
            (ArtworkRole::Person, "discogs", KeyKind::LinkedArtist),
        ];
        for (role, source, kind) in rules {
            let policy = ArtworkPolicy::shipped(role).unwrap();
            let key = Key {
                source: source.to_owned(),
                kind,
                cassette_only: false,
            };
            for size in [sized(1000, 185), sized(336, 112), square(112)] {
                let keys = [Asked {
                    key: key.clone(),
                    answer: There(vec![size, PENDING]),
                }];
                assert!(policy.may_show(size.size, OwnArt::None));
                assert_eq!(policy.next_step(&keys, OwnArt::None, NOW), done(0, 0));
                assert_eq!(policy.automatic(&keys, OwnArt::None), Some(at(0, 0)));
            }
            for size in [sized(333, 111), sized(111, 333), square(40)] {
                let keys = [Asked {
                    key: key.clone(),
                    answer: There(vec![size, PENDING, square(224)]),
                }];
                assert!(!policy.may_show(size.size, OwnArt::None));
                assert_eq!(policy.next_step(&keys, OwnArt::None, NOW), download(0, 1));
                assert_eq!(policy.automatic(&keys, OwnArt::None), Some(at(0, 2)));
            }
        }
    }

    #[test]
    fn small_cover_does_not_end_the_search() {
        let small = square(299);
        assert_eq!(next(&fronts(&[small, PENDING])), download(0, 1));
        let mut keys = album([one(small), Unasked, Unasked, Unasked, one(PENDING)]);
        for key in 1..4 {
            assert_eq!(next(&keys), NextStep::Ask(key));
            assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
            keys[key].answer = NONE;
        }
        assert_eq!(next(&keys), download(4, 0));
        keys[4].answer = one(square(500));
        assert_done(&keys, Some(at(4, 0)));
        // Nor does anything after a large one count.
        keys[2].answer = one(square(600));
        keys[4].answer = Unasked;
        assert_done(&keys, Some(at(2, 0)));
    }

    #[test]
    fn cover_that_is_not_small_ends_the_search() {
        for size in [square(300), square(350), sized(300, 270), STORED] {
            let keys = album([one(size), Unasked, Unasked, Unasked, Unasked]);
            assert_done(&keys, Some(at(0, 0)));
        }
    }

    /// After a small one, only a large one ends it.
    #[test]
    fn largest_cover_shows_where_none_is_large() {
        let of = |sides: [u32; 5]| album(sides.map(|side| one(square(side))));
        assert_done(&of([200, 250, 220, 100, 250]), Some(at(1, 0)));
        assert_done(&of([200, 400, 250, 450, 420]), Some(at(3, 0)));
        assert_done(&of([200, 499, 500, 1000, 1000]), Some(at(2, 0)));
        let mut keys = of([200, 400, 200, 200, 200]);
        keys[2].answer = Unasked;
        assert_eq!(next(&keys), NextStep::Ask(2));
        // A misshapen one is no cover, however large.
        keys[2].answer = one(sized(2000, 1000));
        assert_done(&keys, Some(at(1, 0)));
    }

    /// The step for these keys where the album has a small cover of its own.
    fn over_small(keys: &[Asked]) -> NextStep {
        policy().next_step(keys, OwnArt::Small, NOW)
    }

    #[test]
    fn small_own_cover_gives_way_to_no_small_one() {
        for side in [200, 299] {
            let mut keys = fronts(&[square(side)]);
            assert_done(&keys, Some(at(0, 0)));
            assert_eq!(over_small(&keys), NextStep::Done(None));
            assert_eq!(policy().automatic(&keys, OwnArt::Small), None);
            // Nor is it downloaded, or waited for.
            for picture in [Pending, Picture::NotNow] {
                let size = Some((side, side));
                keys[0].answer = one(Offered { picture, size });
                assert_eq!(over_small(&keys), NextStep::Done(None));
            }
        }
    }

    #[test]
    fn small_own_cover_gives_way_to_one_that_is_not() {
        for cover in [square(300), square(500), sized(300, 270), STORED] {
            let keys = fronts(&[cover]);
            assert_eq!(over_small(&keys), done(0, 0));
            assert_eq!(policy().automatic(&keys, OwnArt::Small), Some(at(0, 0)));
        }
        assert_eq!(over_small(&fronts(&[square(200), square(400)])), done(0, 1));
        let unfolded = fronts(&[sized(1200, 598)]);
        assert_eq!(over_small(&unfolded), NextStep::Done(None));
    }

    #[test]
    fn nothing_is_looked_for_over_a_usable_own_cover() {
        let keys = album([one(square(900)), Unasked, Unasked, Unasked, Unasked]);
        let step = policy().next_step(&keys, OwnArt::Usable, NOW);
        assert_eq!(step, NextStep::Done(None));
        assert_eq!(policy().automatic(&keys, OwnArt::Usable), None);
    }

    #[test]
    fn small_cover_shows_while_a_later_rule_is_waited_for() {
        for failed in [NotNow, one(of_no_size(Picture::NotNow))] {
            let keys = album([one(square(200)), NONE, failed, Unasked, Unasked]);
            assert_eq!(next(&keys), NextStep::Wait);
            assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
        }
    }

    /// The rules that a small cover led to had nothing, and may have by then.
    #[test]
    fn rules_after_a_small_cover_are_asked_again() {
        let none = |ago| NotThere { at_ms: NOW - ago };
        let of = |side| album([one(square(side)), none(5), none(9), none(7), none(99)]);
        let again = policy().asks_again_at(&of(200));
        // Discogs is never asked.
        assert_eq!(again, Some(NOW - 9 + DAYS_30));
        assert_eq!(policy().asks_again_at(&of(300)), None);
        let mut keys = of(200);
        keys[1].answer = one(square(500));
        assert_eq!(policy().asks_again_at(&keys), None);
    }

    #[test]
    fn square_front_goes_before_one_with_its_spine() {
        let spine = sized(1200, 1020);
        assert_eq!(next(&fronts(&[spine, PENDING])), download(0, 1));
        assert_done(&fronts(&[spine, sized(1200, 1180)]), Some(at(0, 1)));
        // The first that is square will do.
        let more = [spine, spine, square(500), PENDING];
        assert_done(&fronts(&more), Some(at(0, 2)));
        // The same goes for the album's.
        let keys = album([NONE, There(vec![spine, square(900)]), Unasked, NONE, NONE]);
        assert_done(&keys, Some(at(1, 1)));
        // Each of the archive's keys is looked at by itself.
        let keys = album([one(spine), one(square(900)), Unasked, Unasked, Unasked]);
        assert_done(&keys, Some(at(0, 0)));
    }

    #[test]
    fn front_stays_where_no_other_is_better() {
        let digipak = sized(1200, 1020);
        for others in [
            &[][..],
            &[sized(1200, 1032)],
            &[sized(1200, 1127)],
            &[square(250)],
            &[square(499)],
            &[STORED],
            &[of_no_size(Dropped)],
            &[of_no_size(Picture::NotNow)],
            &[sized(2000, 1000)],
        ] {
            let offers = [&[digipak][..], others].concat();
            assert_done(&fronts(&offers), Some(at(0, 0)));
        }
        // One of 0.94 is square, and one of 0.9 is square enough to stay.
        assert_done(&fronts(&[digipak, sized(1000, 940)]), Some(at(0, 1)));
        assert_done(&fronts(&[sized(1000, 900), PENDING]), Some(at(0, 0)));
    }

    /// Its size is known where the cache has lost it.
    #[test]
    fn front_that_cannot_be_had_now_does_not_hold_up_the_next() {
        let spine = sized(1200, 1020);
        let failed = Offered {
            picture: Picture::NotNow,
            ..square(1200)
        };
        assert_eq!(next(&fronts(&[spine, failed, PENDING])), download(0, 2));
        assert_done(&fronts(&[spine, failed, square(900)]), Some(at(0, 2)));
        assert_done(&fronts(&[spine, failed]), Some(at(0, 0)));
    }

    #[test]
    fn front_that_is_no_large_one_gives_way_to_its_like() {
        let spine = sized(400, 340);
        assert_done(&fronts(&[spine, square(300)]), Some(at(0, 1)));
        assert_done(&fronts(&[spine, square(299)]), Some(at(0, 0)));
    }

    #[test]
    fn three_other_fronts_are_tried_at_most() {
        let spine = sized(1200, 1020);
        let mut offers = [PENDING; 6];
        for next_one in 0..4 {
            assert_eq!(next(&fronts(&offers)), download(0, next_one));
            offers[next_one] = spine;
        }
        assert_done(&fronts(&offers), Some(at(0, 0)));
        offers[4] = square(1200);
        assert_done(&fronts(&offers), Some(at(0, 0)));
    }

    /// So a release with many broken fronts is not gone through.
    #[test]
    fn dropped_front_counts_among_the_four() {
        const DROPPED: Offered = of_no_size(Dropped);
        for first in [sized(1200, 1020), square(200)] {
            for last in [PENDING, square(1200)] {
                let offers = [first, DROPPED, DROPPED, DROPPED, last];
                assert_done(&fronts(&offers), Some(at(0, 0)));
            }
        }
    }

    #[test]
    fn four_fronts_start_at_the_first_that_may_show() {
        const DROPPED: Offered = of_no_size(Dropped);
        assert_eq!(
            next(&fronts(&[DROPPED, DROPPED, DROPPED, DROPPED, PENDING])),
            download(0, 4)
        );
        let (unfolded, spine) = (sized(2000, 1000), sized(1200, 1020));
        let mut offers = [unfolded, DROPPED, spine, DROPPED, DROPPED, PENDING, PENDING];
        assert_eq!(next(&fronts(&offers)), download(0, 5));
        offers[5] = DROPPED;
        assert_done(&fronts(&offers), Some(at(0, 2)));
    }

    /// The same bound holds where the first are small.
    #[test]
    fn four_fronts_are_looked_at_for_a_large_one() {
        let small = square(200);
        let offers = [small, small, small, small, PENDING];
        let mut keys = fronts(&offers);
        keys[1].answer = Unasked;
        assert_eq!(next(&keys), NextStep::Ask(1));
        // What may not show is no front to stop at.
        let unfolded = sized(2000, 1000);
        let offers = [unfolded, unfolded, unfolded, unfolded, PENDING];
        assert_eq!(next(&fronts(&offers)), download(0, 4));
    }

    #[test]
    fn other_sources_are_not_searched_for_a_square_one() {
        let spine = sized(1200, 1020);
        let keys = album([NONE, NONE, There(vec![spine, PENDING]), Unasked, Unasked]);
        assert_done(&keys, Some(at(2, 0)));
    }

    /// The cache has lost it, or its source says how large it is.
    fn lost(cover: Offered) -> Offered {
        Offered {
            picture: Pending,
            ..cover
        }
    }

    #[test]
    fn cover_that_was_passed_over_is_not_downloaded_again() {
        let (spine, small) = (sized(1200, 1020), square(200));
        let shown = square(900);
        for before in [lost(spine), lost(small), lost(sized(2000, 1000))] {
            assert_done(&fronts(&[before, shown]), Some(at(0, 1)));
        }
        assert_done(&fronts(&[spine, lost(spine), lost(small)]), Some(at(0, 0)));
        assert_done(&fronts(&[lost(sized(2000, 1000))]), None);
    }

    #[test]
    fn cover_that_is_lost_is_downloaded_where_it_is_to_show() {
        let (spine, small) = (sized(1200, 1020), square(200));
        let better = lost(square(900));
        for before in [spine, lost(spine), small, sized(2000, 1000)] {
            assert_eq!(next(&fronts(&[before, better])), download(0, 1));
        }
        // What is here shows meanwhile.
        let keys = fronts(&[spine, better]);
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(0, 0)));
        // Of small ones only the largest, once nobody has a large one.
        let mut keys = album([one(lost(small)), Unasked, one(small), NONE, NONE]);
        assert_eq!(next(&keys), NextStep::Ask(1));
        keys[1].answer = one(lost(square(250)));
        assert_eq!(next(&keys), download(1, 0));
        assert_eq!(policy().automatic(&keys, OwnArt::None), Some(at(2, 0)));
        // It was tried within the hour.
        keys[1].answer = one(Offered {
            picture: Picture::NotNow,
            ..square(250)
        });
        assert_eq!(next(&keys), NextStep::Wait);
    }
}
