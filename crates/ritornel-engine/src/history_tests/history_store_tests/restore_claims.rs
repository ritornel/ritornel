//! Restore can use a returning scrobble only once, even when a late
//! listen changes the start of a play.

use super::*;

fn restore(at: &Library, account: Id) {
    let taken = at.clock.now_ms() + HOUR;
    hold(at, taken);
    at.clock.set(taken + HOUR);
    at.library.history().opened_restored(Some(account)).unwrap();
}

fn arrive_late(at: &Library, listen: &ListenRecord) {
    let now = at.clock.now_ms() + MINUTE;
    at.clock.set(now);
    let stamps = SendStamps {
        sent_at_ms: now,
        sent_mono_ms: listen.started_mono_ms + (now - listen.started_at_ms),
        sent_boot: BOOT,
    };
    ingest_listen_by(&at.library.history(), listen, stamps, PlayRule::CURRENT).unwrap();
}

fn confirmed_listen(at: &Library) -> Id {
    at.library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT o.public_uuid FROM history_delivery d
                 JOIN history_observation o ON o.id = d.observation_id
                 WHERE d.state = 'accepted' AND d.scrobble_observation_id IS NOT NULL",
                [],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap()
}

#[test]
fn rebooted_competitor_keeps_a_correction_ambiguous_after_release() {
    for late in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let mut rebooted = at.listen(1, 0, start + 2_000, 200_000);
        rebooted.boot_id = Id::from_bytes([0x92; 16]).into();
        at.send(&rebooted, PlayRule::CURRENT);
        let other = at.listen(2, 1, start, 300_000);
        if !late {
            at.send(&other, PlayRule::CURRENT);
        }
        restore(&at, account);
        scrobble_of(
            &at,
            account,
            start / 1000,
            "Moss Arcade",
            "Paper Kites (Single)",
        );
        assert!(h.release_hold(account).unwrap());
        assert!(h.delivery_counts(account).unwrap().is_empty());
        if late {
            arrive_late(&at, &other);
        }
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1, "late={late}");
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].title, "Lanternfish");
    }
}

#[test]
fn spare_copy_of_a_withdrawn_play_is_not_a_name_correction() {
    for offset in [-1, 0, 1] {
        check_exact_import(offset, true);
    }
}

#[test]
fn exact_import_one_second_away_prevents_a_duplicate_send() {
    for offset in [-1, 1] {
        check_exact_import(offset, false);
    }
}

fn check_exact_import(offset: i64, spare: bool) {
    for (queued, late) in [(true, false), (false, false), (false, true)] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let imported = start / 1000 + offset;
        // Exercise both outer edges of the three whole seconds.
        let played = if offset < 0 { start + 999 } else { start };
        at.send(&at.listen(1, 0, played, 200_000), PlayRule::CURRENT);
        if spare {
            for key in [b"one", b"two"] {
                scrobble_keyed(&at, account, key, imported, "Moss Arcade", "Paper Kites");
            }
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert_eq!(scrobble_claims(&at), 1);
        }
        let second = at.listen(2, 1, imported * 1000 + 300, 300_000);
        if !late {
            at.send(&second, PlayRule::CURRENT);
        }
        if queued {
            assert_eq!(
                h.plan_deliveries(account, 0).unwrap(),
                if spare { 1 } else { 2 }
            );
        }
        restore(&at, account);
        if !spare {
            scrobble_of(&at, account, imported, "Moss Arcade", "Paper Kites");
        }
        assert!(h.release_hold(account).unwrap());
        if late {
            arrive_late(&at, &second);
        }
        h.plan_deliveries(account, 0).unwrap();
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        let titles: Vec<_> = due.iter().map(|send| send.title.as_str()).collect();
        assert_eq!(
            titles,
            ["Lanternfish"],
            "offset={offset}, late={late}, queued={queued}"
        );
        assert_eq!(
            at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
            1
        );
    }
}

#[test]
fn exact_import_for_either_start_beats_a_correction_before_a_late_read() {
    for resumed in [false, true] {
        for offset in [-1, 1] {
            for plan_first in [false, true] {
                let at = library();
                let h = at.library.history();
                let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
                let start = T0 + 10 * MINUTE;
                let parts = three_listens(&at, start);
                at.send(&parts[0], PlayRule::CURRENT);
                if resumed {
                    at.send(&parts[1], PlayRule::CURRENT);
                    at.send(&parts[2], PlayRule::CURRENT);
                }
                let second = start / 1000;
                let exact = if resumed {
                    parts[2].started_at_ms / 1000
                } else {
                    second
                };
                let late = at.listen(6, 0, (second + offset) * 1000 + 999, 200_000);
                restore(&at, account);
                scrobble_of(&at, account, exact + offset, "Moss Arcade", "Lanternfish");
                scrobble_of(&at, account, second, "Moss Arcade", "Paper Kites");
                assert!(h.release_hold(account).unwrap());
                if plan_first {
                    h.plan_deliveries(account, 0).unwrap();
                }
                arrive_late(&at, &late);
                h.plan_deliveries(account, 0).unwrap();
                let case = format!("resumed={resumed} offset={offset} plan_first={plan_first}");
                assert!(due_seconds(&at, account).is_empty(), "{case}");
                assert_eq!(scrobble_claims(&at), 2, "{case}");
            }
        }
    }
}

#[test]
fn restore_exact_match_can_yield_to_another_start_before_a_late_read() {
    for resumed in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let second = start / 1000;
        let parts = three_listens(&at, start);
        at.send(&parts[0], PlayRule::CURRENT);
        if resumed {
            at.send(&parts[1], PlayRule::CURRENT);
            at.send(&parts[2], PlayRule::CURRENT);
        }
        at.send(&at.listen(6, 1, start + 1000, 200_000), PlayRule::CURRENT);
        restore(&at, account);
        let other = if resumed {
            parts[2].started_at_ms / 1000
        } else {
            second - 1
        };
        for time in [other, second] {
            scrobble_of(&at, account, time, "Moss Arcade", "Lanternfish");
        }
        scrobble_of(&at, account, second + 1, "Moss Arcade", "Paper Kites");
        assert!(h.release_hold(account).unwrap());
        arrive_late(&at, &at.listen(7, 0, start + 1300, 200_000));
        h.plan_deliveries(account, 0).unwrap();
        assert!(due_seconds(&at, account).is_empty(), "resumed={resumed}");
        assert_eq!(
            at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
            3
        );
    }
}

#[test]
fn unaffected_rebooted_play_cannot_reserve_an_import_during_a_late_read() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let mut rebooted = at.listen(1, 1, start - 5000, 200_000);
    rebooted.boot_id = Id::from_bytes([0x92; 16]).into();
    at.send(&rebooted, PlayRule::CURRENT);
    restore(&at, account);
    assert!(h.release_hold(account).unwrap());
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Lanternfish");
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Paper Kites");
    arrive_late(&at, &at.listen(2, 1, start + 1000, 200_000));
    arrive_late(&at, &at.listen(3, 0, start + 1300, 200_000));
    h.plan_deliveries(account, 0).unwrap();
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(scrobble_claims(&at), 1);
}

#[test]
fn late_exact_match_can_move_for_a_known_twin() {
    for offset in [-1, 1] {
        for queued in [false, true] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 30 * MINUTE;
            let twin = at.listen(1, 1, start + offset * 1000, 200_000);
            at.send(&twin, PlayRule::CURRENT);
            if queued {
                assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            }
            restore(&at, account);
            for second in [start / 1000, start / 1000 - offset] {
                scrobble_of(&at, account, second, "Moss Arcade", "Lanternfish");
            }
            assert!(h.release_hold(account).unwrap());
            arrive_late(&at, &at.listen(2, 1, start, 200_000));
            h.plan_deliveries(account, 0).unwrap();
            assert!(due_seconds(&at, account).is_empty(), "{offset} {queued}");
            assert_eq!(scrobble_claims(&at), 2);
        }
    }
}

#[test]
fn known_twin_keeps_its_only_import_when_the_corrected_play_arrives_late() {
    for queued in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 30 * MINUTE;
        at.send(&at.listen(1, 1, start + 2000, 200_000), PlayRule::CURRENT);
        if queued {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        restore(&at, account);
        scrobble_of(
            &at,
            account,
            start / 1000,
            "Moss Arcade",
            "Lanternfish (Single)",
        );
        scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Lanternfish");
        assert!(h.release_hold(account).unwrap());
        let late = at.listen(2, 1, start, 200_000);
        arrive_late(&at, &late);
        h.plan_deliveries(account, 0).unwrap();
        assert!(due_seconds(&at, account).is_empty(), "queued={queued}");
        assert_eq!(confirmed_listen(&at), late.observation_id.into());
        assert_eq!(scrobble_claims(&at), 1);
    }
}

#[test]
fn queued_resumption_can_yield_when_the_primary_has_a_correction() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 30 * MINUTE;
    let [first, middle, last] = three_listens(&at, start);
    at.send(&last, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    at.send(&first, PlayRule::CURRENT);
    at.send(&middle, PlayRule::CURRENT);
    at.send(
        &at.listen(6, 1, last.started_at_ms + 1000, 200_000),
        PlayRule::CURRENT,
    );
    restore(&at, account);
    scrobble_of(
        &at,
        account,
        start / 1000,
        "Moss Arcade",
        "Lanternfish (Single)",
    );
    scrobble_of(
        &at,
        account,
        last.started_at_ms / 1000,
        "Moss Arcade",
        "Lanternfish",
    );
    assert!(h.release_hold(account).unwrap());
    h.plan_deliveries(account, 0).unwrap();
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(confirmed_listen(&at), first.observation_id.into());
    assert_eq!(scrobble_claims(&at), 1);
}

#[test]
fn known_twins_share_an_exact_import_without_losing_a_correction() {
    for queued in [false, true] {
        for offset in [-1, 1] {
            for reverse in [false, true] {
                let at = library();
                let h = at.library.history();
                let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
                let start = T0 + 30 * MINUTE;
                let corrected = at.listen(1, 1, start, 300_000);
                let other = at.listen(2, 1, start + offset * 2000, 300_000);
                let mut plays = [corrected.clone(), other];
                if reverse {
                    plays.reverse();
                }
                for play in &plays {
                    at.send(play, PlayRule::CURRENT);
                }
                if queued {
                    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
                }
                restore(&at, account);
                scrobble_of(
                    &at,
                    account,
                    start / 1000,
                    "Moss Arcade",
                    "Lanternfish (Single)",
                );
                scrobble_of(
                    &at,
                    account,
                    start / 1000 + offset,
                    "Moss Arcade",
                    "Lanternfish",
                );
                assert!(h.release_hold(account).unwrap());
                h.plan_deliveries(account, 0).unwrap();
                assert!(
                    due_seconds(&at, account).is_empty(),
                    "{queued} {offset} {reverse}"
                );
                assert_eq!(scrobble_claims(&at), 1);
                assert_eq!(confirmed_listen(&at), corrected.observation_id.into());
            }
        }
    }
}

#[test]
fn exact_import_wins_before_a_late_twin_reveals_a_possible_correction() {
    for plan_first in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 30 * MINUTE;
        at.send(&at.listen(1, 1, start, 300_000), PlayRule::CURRENT);
        restore(&at, account);
        scrobble_of(
            &at,
            account,
            start / 1000,
            "Moss Arcade",
            "Lanternfish (Single)",
        );
        scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Lanternfish");
        assert!(h.release_hold(account).unwrap());
        if plan_first {
            h.plan_deliveries(account, 0).unwrap();
        }
        arrive_late(&at, &at.listen(2, 1, start + 1000, 300_000));
        h.plan_deliveries(account, 0).unwrap();
        // With no second listen yet, the adjacent exact name wins over
        // the possible correction. The first plan determines which
        // twin holds that import. The other goes out again (see #822).
        let expected = start / 1000 + i64::from(plan_first);
        assert_eq!(due_seconds(&at, account), [expected]);
    }
}

#[test]
fn discarded_match_still_contests_a_correction_within_clock_tolerance() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 30 * MINUTE;
    let mut rebooted = at.listen(1, 0, start - 3000, 200_000);
    rebooted.boot_id = Id::from_bytes([0x92; 16]).into();
    at.send(&rebooted, PlayRule::CURRENT);
    restore(&at, account);
    assert!(h.release_hold(account).unwrap());
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    scrobble_of(
        &at,
        account,
        start / 1000 + 1,
        "Moss Arcade",
        "Paper Kites (Single)",
    );
    arrive_late(&at, &at.listen(2, 0, start - 1000, 200_000));
    arrive_late(&at, &at.listen(3, 1, start + 1000, 200_000));
    h.plan_deliveries(account, 0).unwrap();
    assert_eq!(due_seconds(&at, account), [start / 1000 + 1]);
}

#[test]
fn shared_exact_import_covers_one_play_before_a_title_correction() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 1, start, 200_000), PlayRule::CURRENT);
    let second = at.listen(2, 1, start + 2000, 200_000);
    at.send(&second, PlayRule::CURRENT);
    restore(&at, account);
    for (offset, title) in [
        (0, "Lanternfish (Single)"),
        (1, "Lanternfish"),
        (2, "Paper Kites"),
    ] {
        scrobble_of(&at, account, start / 1000 + offset, "Moss Arcade", title);
    }
    assert!(h.release_hold(account).unwrap());
    // Both plays can reach the middle import. The earlier observation
    // gets it. The shared artist then credits the second play with
    // Paper Kites before that listen arrives (the ambiguity in #822).
    assert_eq!(confirmed_listen(&at), second.observation_id.into());
    arrive_late(&at, &at.listen(3, 0, start + 2300, 200_000));
    h.plan_deliveries(account, 0).unwrap();
    assert_eq!(scrobble_claims(&at), 1);
    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].title, "Paper Kites");
}

#[test]
fn correction_yields_to_a_movable_claim_but_not_a_fixed_one() {
    for movable in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let parts = three_listens(&at, start);
        for part in &parts {
            at.send(part, PlayRule::CURRENT);
        }
        let second = start / 1000;
        if movable {
            scrobble_of(&at, account, second, "Moss Arcade", "Lanternfish");
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert_eq!(scrobble_claims(&at), 1);
        }
        at.send(&at.listen(6, 1, start + 1000, 200_000), PlayRule::CURRENT);
        restore(&at, account);
        if movable {
            let resumed = parts[2].started_at_ms / 1000;
            scrobble_of(&at, account, resumed, "Moss Arcade", "Lanternfish");
        } else {
            // The original play takes this exact echo during release.
            scrobble_of(&at, account, second, "Moss Arcade", "Lanternfish");
        }
        scrobble_of(
            &at,
            account,
            second + 1,
            "Moss Arcade",
            "Lanternfish (Single)",
        );
        assert!(h.release_hold(account).unwrap());
        h.plan_deliveries(account, 0).unwrap();
        assert!(due_seconds(&at, account).is_empty());
        if movable {
            assert_eq!(scrobble_claims(&at), 2);
        } else {
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("accepted".to_owned(), 2)]
            );
        }
    }
}

#[test]
fn exact_import_at_an_unqueued_resumption_beats_a_shared_artist() {
    use Chain::*;
    #[derive(Debug, Clone, Copy)]
    enum Chain {
        Unplanned,
        Withdrawn,
        ExcludedAfterWithdrawal,
        Unanswered,
        MatchedOnRelease,
        Accepted,
    }
    for chain in [
        Unplanned,
        Withdrawn,
        ExcludedAfterWithdrawal,
        Unanswered,
        MatchedOnRelease,
        Accepted,
    ] {
        for offset in [-1, 0, 1] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            let parts = three_listens(&at, start);
            for part in &parts {
                at.send(part, PlayRule::CURRENT);
            }
            let original = || scrobble_of(&at, account, start / 1000, "Moss Arcade", "Lanternfish");
            match chain {
                Withdrawn | ExcludedAfterWithdrawal => {
                    original();
                    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
                    assert_eq!(scrobble_claims(&at), 1);
                    if matches!(chain, ExcludedAfterWithdrawal) {
                        exclude_listen(&at, parts[0].observation_id.into());
                    }
                    // This twin needs the chain to move its claim to the resumption.
                    at.send(&at.listen(6, 1, start + 300, 200_000), PlayRule::CURRENT);
                }
                Unanswered | Accepted => {
                    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
                    let due = h.take_due_deliveries(account, 0, 1).unwrap();
                    if matches!(chain, Unanswered) {
                        assert_eq!(h.abandon_sending().unwrap(), 1);
                    } else {
                        h.settle_deliveries(vec![(
                            due[0].delivery,
                            crate::Settled::Accepted {
                                artist: due[0].artist.clone(),
                                title: due[0].title.clone(),
                            },
                        )])
                        .unwrap();
                    }
                }
                Unplanned | MatchedOnRelease => {}
            }
            let second = parts[2].started_at_ms / 1000 + offset;
            at.send(&at.listen(7, 0, second * 1000, 200_000), PlayRule::CURRENT);
            restore(&at, account);
            if matches!(chain, MatchedOnRelease | Accepted) {
                original();
            }
            scrobble_of(&at, account, second, "Moss Arcade", "Lanternfish");
            assert!(h.release_hold(account).unwrap());
            if matches!(chain, Unanswered) {
                at.clock.set(at.clock.now_ms() + 2 * HOUR);
                assert_eq!(recheck_now(&at, account, Some(0)), 0, "{chain:?} {offset}");
            }
            h.plan_deliveries(account, 0).unwrap();
            let due = h.take_due_deliveries(account, 0, 50).unwrap();
            let titles: Vec<_> = due.iter().map(|send| send.title.as_str()).collect();
            assert_eq!(titles, ["Paper Kites"], "{chain:?} {offset}");
            if matches!(chain, Withdrawn | ExcludedAfterWithdrawal) {
                assert_eq!(scrobble_claims(&at), 2);
            }
        }
    }
}

#[test]
fn spare_exact_echo_cannot_confirm_a_different_track_by_the_same_artist() {
    for offset in [-1, 0, 1] {
        check_accepted_name(offset);
    }
}

fn check_accepted_name(offset: i64) {
    for (queued, late) in [(true, false), (false, false), (false, true)] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 1).unwrap();
        let corrected = "Paper Kites (Single)";
        h.settle_deliveries(vec![(
            due[0].delivery,
            crate::Settled::Accepted {
                artist: due[0].artist.clone(),
                title: corrected.to_owned(),
            },
        )])
        .unwrap();
        let imported = start / 1000 + offset;
        let other = at.listen(2, 1, imported * 1000 + 300, 300_000);
        if !late {
            at.send(&other, PlayRule::CURRENT);
        }
        if queued {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        restore(&at, account);
        scrobble_keyed(
            &at,
            account,
            b"echo",
            start / 1000,
            "Moss Arcade",
            corrected,
        );
        scrobble_keyed(&at, account, b"spare", imported, "Moss Arcade", corrected);
        assert!(h.release_hold(account).unwrap());
        if late {
            arrive_late(&at, &other);
        }
        h.plan_deliveries(account, 0).unwrap();
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(due.len(), 1, "late={late}, queued={queued}");
        assert_eq!(due[0].title, "Lanternfish");
    }
}

#[test]
fn unanswered_send_also_contests_a_possible_name_correction() {
    for queued in [false, true] {
        let (at, account, start) = unanswered(&[0]);
        let h = at.library.history();
        arrive_late(&at, &at.listen(2, 1, start + 300, 300_000));
        if queued {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        restore(&at, account);
        scrobble_of(
            &at,
            account,
            start / 1000,
            "Moss Arcade",
            "Paper Kites (Single)",
        );
        assert!(h.release_hold(account).unwrap());
        h.plan_deliveries(account, 0).unwrap();
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].title, "Lanternfish");
        assert_eq!(unknown_lost(&at), 1);
    }
}

#[test]
fn ambiguous_title_correction_is_withheld_even_when_the_second_play_arrives_late() {
    // Both titles share an artist. The weak rule cannot tell which
    // song was renamed. This can miss a play for the first title, but
    // sending unconditionally could duplicate the second.
    for title in ["Paper Kites (Single)", "Lanternfish (Single)"] {
        for (queued, late) in [(true, false), (false, false), (false, true)] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            let due = h.take_due_deliveries(account, 0, 1).unwrap();
            h.settle_deliveries(vec![(
                due[0].delivery,
                crate::Settled::Accepted {
                    artist: due[0].artist.clone(),
                    title: due[0].title.clone(),
                },
            )])
            .unwrap();
            let other = at.listen(2, 1, start + 300, 300_000);
            if !late {
                at.send(&other, PlayRule::CURRENT);
            }
            if queued {
                assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            }
            restore(&at, account);
            scrobble_of(&at, account, start / 1000, "Moss Arcade", title);
            assert!(h.release_hold(account).unwrap());
            if late {
                arrive_late(&at, &other);
            }
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert!(due_seconds(&at, account).is_empty());
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("accepted".to_owned(), 2)]
            );
            assert_eq!(confirmed_listen(&at), other.observation_id.into());
        }
    }
}

#[test]
fn exact_echo_beats_a_shared_artist_on_restore() {
    for corrected_twin in [false, true] {
        for (queued, late) in [(true, false), (false, false), (false, true)] {
            for (answered, paired) in [(false, false), (true, false), (true, true)] {
                let at = library();
                let h = at.library.history();
                let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
                let start = T0 + 10 * MINUTE;
                let second = start / 1000;
                let first = at.listen(1, 0, start, 200_000);
                at.send(&first, PlayRule::CURRENT);
                assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
                let due = h.take_due_deliveries(account, 0, 1).unwrap();
                let title = if answered {
                    let corrected = "Paper Kites (Single)";
                    h.settle_deliveries(vec![(
                        due[0].delivery,
                        crate::Settled::Accepted {
                            artist: "Moss Arcade".to_owned(),
                            title: corrected.to_owned(),
                        },
                    )])
                    .unwrap();
                    corrected
                } else {
                    assert_eq!(h.abandon_sending().unwrap(), 1);
                    "Paper Kites"
                };
                let twin = at.listen(2, 1, start + 300, 300_000);
                if !late {
                    at.send(&twin, PlayRule::CURRENT);
                }
                if queued {
                    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
                }
                if paired {
                    scrobble_of(&at, account, second, "Moss Arcade", "Paper Kites");
                }
                restore(&at, account);
                scrobble_keyed(&at, account, b"echo", second, "Moss Arcade", title);
                if corrected_twin {
                    scrobble_keyed(
                        &at,
                        account,
                        b"twin",
                        second,
                        "Moss Arcade",
                        "Lanternfish (Single)",
                    );
                }
                assert!(h.release_hold(account).unwrap());
                assert_eq!(recheck_now(&at, account, Some(0)), 0);

                assert_eq!(
                    at.count(
                        "SELECT count(*) FROM history_delivery d
                         JOIN history_observation o ON o.id = d.scrobble_observation_id
                         WHERE o.external_key = CAST('echo' AS BLOB)
                           AND d.title='Paper Kites'"
                    ),
                    1
                );
                if late {
                    arrive_late(&at, &twin);
                }
                if corrected_twin {
                    assert_eq!(
                        h.delivery_counts(account).unwrap(),
                        [("accepted".to_owned(), 2)]
                    );
                }
                h.plan_deliveries(account, 0).unwrap();
                let due = h.take_due_deliveries(account, 0, 50).unwrap();
                if corrected_twin {
                    assert!(
                        due.is_empty(),
                        "late={late}, queued={queued}, answered={answered}, paired={paired}"
                    );
                    assert_eq!(
                        at.count(
                            "SELECT count(*) FROM history_delivery d
                             JOIN history_observation o ON o.id = d.scrobble_observation_id
                             WHERE o.external_key = CAST('twin' AS BLOB)
                               AND d.title='Lanternfish'"
                        ),
                        1
                    );
                } else {
                    assert_eq!(due.len(), 1);
                    assert_eq!(due[0].title, "Lanternfish");
                }
            }
        }
    }
}

#[test]
fn corrected_echo_frees_the_plain_import_for_a_single_restored_twin() {
    for queued in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 1).unwrap();
        let corrected = "Paper Kites (Single)";
        h.settle_deliveries(vec![(
            due[0].delivery,
            crate::Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: corrected.to_owned(),
            },
        )])
        .unwrap();
        let mut twin = at.listen(2, 0, start + 300, 200_000);
        if !queued {
            twin.boot_id = Id::from_bytes([0x92; 16]).into();
        }
        at.send(&twin, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), usize::from(queued));
        scrobble_keyed(
            &at,
            account,
            b"plain",
            start / 1000,
            "Moss Arcade",
            "Paper Kites",
        );
        restore(&at, account);
        scrobble_keyed(
            &at,
            account,
            b"corrected",
            start / 1000,
            "Moss Arcade",
            corrected,
        );
        assert!(h.release_hold(account).unwrap());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 2)]
        );
        assert_eq!(
            at.count(
                "SELECT count(*) FROM history_delivery d
                 JOIN history_observation o ON o.id = d.scrobble_observation_id
                 WHERE CAST(o.external_key AS TEXT) =
                    CASE WHEN d.detail IS NULL THEN 'corrected' ELSE 'plain' END"
            ),
            2
        );
        assert!(due_seconds(&at, account).is_empty());
    }
}

#[test]
fn single_returning_match_prevents_a_second_send_for_either_twin() {
    for answered in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 1).unwrap();
        if answered {
            h.settle_deliveries(vec![(
                due[0].delivery,
                crate::Settled::Accepted {
                    artist: due[0].artist.clone(),
                    title: due[0].title.clone(),
                },
            )])
            .unwrap();
        } else {
            assert_eq!(h.abandon_sending().unwrap(), 1);
        }
        let twin = at.listen(2, 0, start + 300, 200_000);
        at.send(&twin, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        restore(&at, account);
        scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
        assert!(h.release_hold(account).unwrap());
        assert_eq!(confirmed_listen(&at), twin.observation_id.into());
        at.clock.set(at.clock.now_ms() + 2 * HOUR);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(unknown_lost(&at), u64::from(!answered));
    }
}

#[test]
fn corrected_import_from_before_dispatch_cannot_replace_an_echo() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let corrected = "Paper Kites (Single)";
    let import =
        |key: &[u8], title| scrobble_keyed(&at, account, key, start / 1000, "Moss Arcade", title);
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    import(b"old", corrected);
    let due = h.take_due_deliveries(account, 0, 1).unwrap();
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Accepted {
            artist: due[0].artist.clone(),
            title: corrected.to_owned(),
        },
    )])
    .unwrap();
    import(b"plain", "Paper Kites");
    restore(&at, account);
    import(b"other", "Lanternfish");
    assert!(h.release_hold(account).unwrap());
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery d
         JOIN history_observation o ON o.id = d.scrobble_observation_id
         WHERE o.external_key = CAST('plain' AS BLOB)"
        ),
        1
    );
}

#[test]
fn excluded_pending_play_leaves_the_import_for_its_twin() {
    for title in ["Paper Kites", "Paper Kite"] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let first = at.listen(1, 0, start, 200_000);
        let second = at.listen(2, 0, start + 300, 200_000);
        at.send(&first, PlayRule::CURRENT);
        at.send(&second, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
        exclude_listen(&at, first.observation_id.into());
        restore(&at, account);
        scrobble_of(&at, account, start / 1000, "Moss Arcade", title);
        assert!(h.release_hold(account).unwrap());
        assert!(due_seconds(&at, account).is_empty(), "{title}");
        assert_eq!(confirmed_listen(&at), second.observation_id.into());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
        );
    }
}

#[test]
fn unbound_play_or_reassigned_retry_leaves_the_import_for_its_twin() {
    for attempted in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let first = at.listen(1, 0, start, 200_000);
        let second = at.listen(2, 0, start + 300, 200_000);
        at.send(&first, PlayRule::CURRENT);
        at.send(&second, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
        if attempted {
            let due = h.take_due_deliveries(account, 0, 1).unwrap();
            assert_eq!(due.len(), 1);
            h.settle_deliveries(vec![(
                due[0].delivery,
                crate::Settled::Later {
                    detail: "service busy".to_owned(),
                    at_ms: at.clock.now_ms(),
                },
            )])
            .unwrap();
        }
        let target = at
            .library
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT e.public_uuid, o.external_key FROM history_observation o
                     JOIN history_endpoint e ON e.id = o.endpoint_id
                     WHERE o.kind = 'capture' ORDER BY o.id LIMIT 1",
                    [],
                    |row| Ok((Id::from_bytes(row.get(0)?), row.get(1)?)),
                )?)
            })
            .unwrap();
        h.set_observation_recording(
            WriteRequest {
                method: "history.setRecording",
                command: None,
                client: None,
            },
            CorrectionTargets::Observations(vec![target]),
            attempted.then(|| recording_of_track(&at, 1)),
            None,
            None,
        )
        .unwrap();
        restore(&at, account);
        scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
        assert!(h.release_hold(account).unwrap());
        assert_eq!(confirmed_listen(&at), second.observation_id.into());
        assert!(due_seconds(&at, account).is_empty());
    }
}

#[test]
fn only_the_still_eligible_play_can_confirm_a_corrected_echo() {
    for queued in [false, true] {
        for change in [
            "counts = 0",
            "listener_id = (SELECT id FROM listener WHERE name = 'Another listener')",
            "clock_basis = 'device_wall'",
        ] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            let second = at.listen(2, 0, start + 300, 200_000);
            at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
            at.send(&second, PlayRule::CURRENT);
            if queued {
                assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
            }
            restore(&at, account);
            scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kite");
            // Vary just the first play's projection at release. A device clock
            // without a ready scrobbling target represents a disabled player.
            at.library
                .write(
                    WriteRequest {
                        method: "test.changePlay",
                        command: None,
                        client: None,
                    }
                    .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
                    move |write| {
                        write.connection().execute(
                            "INSERT INTO listener (public_uuid, name, rev)
                         VALUES (randomblob(16), 'Another listener', ?1)",
                            [write.rev()],
                        )?;
                        let sql = format!(
                            "UPDATE play_event SET {change} WHERE is_ours AND event_at_ms = ?1"
                        );
                        assert_eq!(write.connection().execute(&sql, [start])?, 1);
                        Ok(String::new())
                    },
                )
                .unwrap();
            assert!(h.release_hold(account).unwrap());
            assert_eq!(
                confirmed_listen(&at),
                second.observation_id.into(),
                "{change}, queued={queued}"
            );
        }
    }
}

#[test]
fn expiry_is_checked_at_backup_even_when_both_twins_have_since_expired() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let second = at.listen(2, 0, start + 300, 200_000);
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    at.send(&second, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    at.clock.set(start + crate::SEND_WITHIN_MS + 300 - HOUR);
    restore(&at, account);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kite");
    assert!(h.release_hold(account).unwrap());
    assert_eq!(confirmed_listen(&at), second.observation_id.into());
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn outbox_predecessor_keeps_the_queued_resumptions_corrected_echo() {
    for plan_primary in [false, true] {
        let at = library();
        seed_metadata_claims(&at);
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let (first, resumed) = continued_listens(&at, T0 + 10 * MINUTE, false);
        at.send(&resumed, PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        restore(&at, account);
        arrive_late(&at, &first);
        edit_lanternfish_title(&at);
        if plan_primary {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        scrobble_of(
            &at,
            account,
            resumed.started_at_ms / 1000,
            "Moss Arcades",
            "Lanternfish",
        );
        assert!(h.release_hold(account).unwrap());
        assert_eq!(confirmed_listen(&at), resumed.observation_id.into());
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(at.count("SELECT count(*) FROM play_event"), 1);
        assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
    }
}

#[test]
fn queued_starts_of_one_play_share_one_claim() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let (first, resumed) = continued_listens(&at, T0 + 10 * MINUTE, false);
    at.send(&resumed, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    restore(&at, account);
    arrive_late(&at, &first);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    for listen in [&first, &resumed] {
        scrobble_of(
            &at,
            account,
            listen.started_at_ms / 1000,
            "Moss Arcade",
            "Lanternfish",
        );
    }
    assert!(h.release_hold(account).unwrap());
    assert_eq!(confirmed_listen(&at), first.observation_id.into());
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
    );
    assert_eq!(at.count("SELECT count(*) FROM play_event"), 2);
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
}

#[test]
fn excluded_unknown_does_not_take_the_post_backup_send() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    exclude_listen(&at, Id::from_bytes([1; 16]));
    let second = at.listen(2, 0, start + 300, 200_000);
    arrive_late(&at, &second);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    restore(&at, account);
    // Only the second play reached the account, after the backup.
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("pending".to_owned(), 1), ("unknown".to_owned(), 1)]
    );
    assert!(h.release_hold(account).unwrap());
    at.clock.set(at.clock.now_ms() + 2 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("unknown".to_owned(), 1)]
    );
    assert_eq!(confirmed_listen(&at), second.observation_id.into());
    assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
}

#[test]
fn excluded_import_cannot_confirm_a_pending_twin() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    arrive_late(&at, &at.listen(2, 0, start + 300, 200_000));
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    restore(&at, account);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    // This exclusion targets the import itself, even though the projector
    // has already joined it to the unanswered send.
    let import = at.count("SELECT id FROM history_observation WHERE kind='scrobble_import'");
    at.library
        .write(
            WriteRequest {
                method: "test.exclude",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::STATS),
            move |write| {
                exclude(write, &[import], "a test", None, PlayRule::CURRENT)?;
                Ok(String::new())
            },
        )
        .unwrap();
    assert!(h.release_hold(account).unwrap());
    assert_eq!(
        at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
        0
    );
    assert_eq!(due_seconds(&at, account), [start / 1000]);
}

#[test]
fn already_sent_resumption_leaves_the_import_for_a_separate_play() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let [first, middle, last] = three_listens(&at, start);
    at.send(&last, PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    let due = h.take_due_deliveries(account, 0, 1).unwrap();
    assert_eq!(due.len(), 1);
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Accepted {
            artist: due[0].artist.clone(),
            title: due[0].title.clone(),
        },
    )])
    .unwrap();
    let separate = at.listen(6, 1, start + 300, 200_000);
    arrive_late(&at, &first);
    arrive_late(&at, &separate);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    // The middle listen joins the first queued play to the accepted send.
    arrive_late(&at, &middle);
    restore(&at, account);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Lanternfish");
    assert!(h.release_hold(account).unwrap());
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(confirmed_listen(&at), separate.observation_id.into());
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2), ("withdrawn".to_owned(), 1)]
    );
}

#[test]
fn late_predecessor_reconciles_despite_a_queued_or_superseded_resume() {
    for superseded in [false, true] {
        for rebooted in [false, true] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            let [mut first, middle, last] = three_listens(&at, start);
            at.send(&last, PlayRule::CURRENT);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            arrive_late(&at, &middle);
            if superseded {
                assert!(due_seconds(&at, account).is_empty());
                assert_eq!(
                    h.delivery_counts(account).unwrap(),
                    [("withdrawn".to_owned(), 1)]
                );
            }
            restore(&at, account);
            let (second, title) = if rebooted {
                first.boot_id = Id::from_bytes([0x92; 16]).into();
                (start / 1000 + 3, "Lanternfish")
            } else {
                (start / 1000, "Lanternfish (Single)")
            };
            scrobble_of(&at, account, second, "Moss Arcade", title);
            assert!(h.release_hold(account).unwrap());
            arrive_late(&at, &first);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert!(due_seconds(&at, account).is_empty());
            assert_eq!(confirmed_listen(&at), first.observation_id.into());
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
            );
            assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
        }
    }
}

#[test]
fn late_predecessor_keeps_the_resumptions_withdrawal() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let (first, resumed) = continued_listens(&at, start, false);
    at.send(&resumed, PlayRule::CURRENT);
    scrobble_of(
        &at,
        account,
        resumed.started_at_ms / 1000,
        "Moss Arcade",
        "Lanternfish",
    );
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    restore(&at, account);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Lanternfish");
    assert!(h.release_hold(account).unwrap());
    arrive_late(&at, &first);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("withdrawn".to_owned(), 1)]
    );
}
