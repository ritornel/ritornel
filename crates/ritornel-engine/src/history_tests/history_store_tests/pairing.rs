//! One imported scrobble can account for only one delivery, even when
//! several listens start in the same second or a backup is restored.

use super::*;

#[test]
fn withdrawal_at_send_time_cannot_confirm_the_other_send() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 30 * MINUTE;
    for (n, delta) in [(3, 0), (4, 300)] {
        at.send(&at.listen(n, 1, start + delta, 300_000), PlayRule::CURRENT);
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Lanternfish");
    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state='withdrawn'"),
        1
    );
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Unknown("no answer".to_owned()),
    )])
    .unwrap();
    h.recheck_unknown_deliveries(account, None, None, None)
        .unwrap();
    let accepted = at.count("SELECT count(*) FROM history_delivery WHERE state='accepted'");
    let unknown = at.count("SELECT count(*) FROM history_delivery WHERE state='unknown'");
    assert_eq!((accepted, unknown), (0, 1));

    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
}

#[test]
fn abandoned_send_needs_a_distinct_exact_import() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let second = start / 1000;
    for key in 1..=2 {
        at.send(&at.listen(key, 0, start, 200_000), PlayRule::CURRENT);
    }
    let import = |key: &[u8], when| {
        scrobble_keyed(&at, account, key, when, "Moss Arcade", "Paper Kites");
    };
    import(b"first", second);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(due_seconds(&at, account), [second]);
    assert_eq!(h.abandon_sending().unwrap(), 1);
    let still_unknown = || {
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(unknown_lost(&at), 1);
    };
    at.clock.set(start + 8 * HOUR);
    still_unknown();
    import(b"first", second);
    import(b"nearby", second + 1);
    scrobble_keyed(&at, account, b"other", second, "Moss Arcade", "Lanternfish");
    at.rebuild(PlayRule::CURRENT, false);
    still_unknown();

    scrobble_keyed(
        &at,
        account,
        b"second",
        second,
        "MOSS ARCADE",
        "Paper Kites",
    );
    for _ in 0..2 {
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1), ("withdrawn".to_owned(), 1)]
        );
        assert_eq!(
            at.count("SELECT count(*) FROM history_delivery WHERE accepted_artist='MOSS ARCADE'"),
            1
        );
        assert_eq!(unknown_lost(&at), 0);
        assert_eq!(at.rebuild(PlayRule::CURRENT, false).changed, 0);
    }
}

#[test]
fn one_new_import_confirms_only_one_of_two_unanswered_sends() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let second = start / 1000;
    for key in 1..=3 {
        at.send(&at.listen(key, 0, start, 200_000), PlayRule::CURRENT);
    }
    let import = |key: &[u8]| {
        scrobble_keyed(&at, account, key, second, "Moss Arcade", "Paper Kites");
    };
    import(b"old");
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    for _ in 0..2 {
        assert_eq!(due_seconds(&at, account), [second]);
        assert_eq!(h.abandon_sending().unwrap(), 1);
    }
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 2);
    import(b"new");
    for _ in 0..2 {
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [
                ("accepted".to_owned(), 1),
                ("unknown".to_owned(), 1),
                ("withdrawn".to_owned(), 1),
            ]
        );
        at.rebuild(PlayRule::CURRENT, false);
    }
    import(b"another");
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE state='accepted'"),
        2
    );
}

#[test]
fn later_send_cannot_reuse_a_confirmed_copy() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let second = start / 1000;
    let import = |key: &[u8]| {
        scrobble_keyed(&at, account, key, second, "Moss Arcade", "Paper Kites");
    };
    import(b"old");
    for key in 1..=3 {
        at.send(&at.listen(key, 0, start, 200_000), PlayRule::CURRENT);
        if key == 1 {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            continue;
        }
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        assert_eq!(due_seconds(&at, account), [second]);
        assert_eq!(h.abandon_sending().unwrap(), 1);
        if key == 2 {
            import(b"fresh");
        }
        at.clock.set(start + 8 * HOUR);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            at.count("SELECT count(*) FROM history_delivery WHERE state='accepted'"),
            1
        );
    }
    assert_eq!(unknown_lost(&at), 1);
}

#[test]
fn accepted_or_in_flight_send_claims_its_echo_first() {
    for accepted in [false, true] {
        let (at, account, start) = unanswered(&[0]);
        let h = at.library.history();
        let second = start / 1000;
        at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(due.len(), 1);
        if accepted {
            h.settle_deliveries(vec![(
                due[0].delivery,
                crate::Settled::Accepted {
                    artist: due[0].artist.clone(),
                    title: due[0].title.clone(),
                },
            )])
            .unwrap();
        }
        scrobble_of(&at, account, second, "Moss Arcade", "Paper Kites");
        // Derivation pairs the one import to the first observation.
        assert_eq!(
            at.count(
                "SELECT count(*) FROM history_delivery d
                 JOIN play_event_observation x ON x.observation_id = d.observation_id
                 JOIN play_event_observation y ON y.play_event_id = x.play_event_id
                 WHERE d.state = 'unknown' AND y.joined_by = 'echo'"
            ),
            1
        );
        at.clock.set(start + 8 * HOUR);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            at.count("SELECT count(*) FROM history_delivery WHERE state = 'unknown'"),
            1
        );
        assert_eq!(unknown_lost(&at), 1);
        scrobble_keyed(
            &at,
            account,
            b"second",
            second,
            "Moss Arcade",
            "Paper Kites",
        );
        assert_eq!(unknown_lost(&at), 0);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert_eq!(
            at.count("SELECT count(*) FROM history_delivery WHERE state = 'unknown'"),
            0
        );
    }
}

#[test]
fn corrected_name_reserves_only_one_of_two_exact_imports() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    let second = start / 1000;
    at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    let due = h.take_due_deliveries(account, 0, 50).unwrap();
    assert_eq!(due.len(), 1);
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Accepted {
            artist: "Moss Arcade".to_owned(),
            title: "Paper Kites (Single)".to_owned(),
        },
    )])
    .unwrap();
    scrobble_of(&at, account, second, "Moss Arcade", "Paper Kites");
    assert_eq!(unknown_lost(&at), 1);
    scrobble_keyed(
        &at,
        account,
        b"corrected",
        second,
        "Moss Arcade",
        "Paper Kites (Single)",
    );
    assert_eq!(unknown_lost(&at), 0);
    assert_eq!(recheck_now(&at, account, None), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 2)]
    );
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE accepted_title = 'Paper Kites (Single)'"
        ),
        1
    );
}

#[test]
fn answer_after_two_imports_can_identify_the_earlier_echo() {
    for corrected_first in [false, true] {
        let (at, account, start) = unanswered(&[0]);
        let h = at.library.history();
        at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        let corrected = "Paper Kites (Single)";
        let mut titles = [corrected, "Paper Kites"];
        if !corrected_first {
            titles.reverse();
        }
        for title in titles {
            scrobble_keyed(
                &at,
                account,
                title.as_bytes(),
                start / 1000,
                "Moss Arcade",
                title,
            );
        }
        assert_eq!(unknown_lost(&at), 1);
        h.settle_deliveries(vec![(
            due[0].delivery,
            crate::Settled::Accepted {
                artist: "Moss Arcade".to_owned(),
                title: corrected.to_owned(),
            },
        )])
        .unwrap();
        assert_eq!(unknown_lost(&at), 0);
        assert_eq!(recheck_now(&at, account, None), 0);
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 2)]
        );
        assert_eq!(
            at.count(
                "SELECT count(*) FROM history_delivery d
                 JOIN history_observation o ON o.id = d.scrobble_observation_id
                 WHERE d.send_revision < o.ingested_at_revision
                   AND CAST(o.external_key AS TEXT) = d.accepted_title"
            ),
            2
        );
    }
}

#[test]
fn released_echo_can_cover_a_send_that_settled_after_the_import() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    for key in 1..=2 {
        at.send(&at.listen(key, 0, start, 200_000), PlayRule::CURRENT);
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    let take = || h.take_due_deliveries(account, 0, 50).unwrap()[0].delivery;
    let first = take();
    let second = take();
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    h.settle_deliveries(vec![
        (second, crate::Settled::Unknown("timeout".to_owned())),
        (first, crate::Settled::Refused("refused".to_owned())),
    ])
    .unwrap();
    assert_eq!(recheck_now(&at, account, None), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1), ("refused".to_owned(), 1)]
    );
}

#[test]
fn correction_cannot_claim_an_import_from_before_a_failed_attempt_or_its_retry() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    let title = "Paper Kites (Single)";
    scrobble_of(&at, account, start / 1000, "Moss Arcade", title);
    let dispatch = || h.take_due_deliveries(account, 0, 50).unwrap()[0].delivery;
    let id = dispatch();
    let sent = || at.count("SELECT send_revision FROM history_delivery");
    let first = sent();
    h.settle_deliveries(vec![(
        id,
        crate::Settled::Later {
            detail: "try later".to_owned(),
            at_ms: at.clock.now_ms(),
        },
    )])
    .unwrap();
    scrobble_keyed(&at, account, b"between", start / 1000, "Moss Arcade", title);
    assert_eq!(dispatch(), id);
    assert!(sent() > first);
    h.settle_deliveries(vec![(
        id,
        crate::Settled::Accepted {
            artist: "Moss Arcade".to_owned(),
            title: title.to_owned(),
        },
    )])
    .unwrap();
    assert_eq!(
        at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
        0
    );
    scrobble_keyed(&at, account, b"new", start / 1000, "Moss Arcade", title);
    assert_eq!(
        at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
        1
    );
}

#[test]
fn retry_of_an_unanswered_send_keeps_the_original_dispatch_bound() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    let sent = || at.count("SELECT send_revision FROM history_delivery");
    let first = sent();
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    let due = h.take_due_deliveries(account, 0, 1).unwrap();
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Later {
            detail: "try later".to_owned(),
            at_ms: at.clock.now_ms(),
        },
    )])
    .unwrap();
    assert_eq!(sent(), first);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
}

#[test]
fn adjacent_import_blocks_retry_even_when_displayed_on_an_excluded_listen() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let twin = at.listen(2, 0, start + 1000, 200_000);
    at.send(&at.listen(1, 0, start + 1000, 200_000), PlayRule::CURRENT);
    scrobble_of(&at, account, start / 1000 + 1, "Moss Arcade", "Paper Kites");
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    at.send(&twin, PlayRule::CURRENT);
    at.send(&at.listen(3, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    assert_eq!(due_seconds(&at, account).len(), 2);
    assert_eq!(h.abandon_sending().unwrap(), 2);
    exclude_listen(&at, twin.observation_id.into());
    assert_eq!(at.count(
        "SELECT count(*) FROM play_event_observation x JOIN play_event pe ON pe.id=x.play_event_id
         WHERE x.joined_by='echo' AND pe.excluded=1"
    ),1);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn confirming_a_recent_twin_does_not_shorten_the_retry_wait() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    for key in 1..=2 {
        at.send(&at.listen(key, 0, start, 200_000), PlayRule::CURRENT);
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    let first = h.take_due_deliveries(account, 0, 1).unwrap()[0].delivery;
    h.settle_deliveries(vec![(
        first,
        crate::Settled::Later {
            detail: "try later".to_owned(),
            at_ms: start + HOUR,
        },
    )])
    .unwrap();
    for when in [start + 10 * MINUTE, start + HOUR] {
        at.clock.set(when);
        let due = h.take_due_deliveries(account, 0, 1).unwrap();
        assert_eq!(due[0].delivery == first, when == start + HOUR);
        assert_eq!(h.abandon_sending().unwrap(), 1);
    }
    at.clock.set(start + 71 * MINUTE);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    // The first read confirms one delivery. The same evidence must still
    // block the other until both requests have had time to arrive.
    for minute in [72, 73, 119] {
        at.clock.set(start + minute * MINUTE);
        assert_eq!(recheck_now(&at, account, Some(0)), 0, "minute {minute}");
        assert_eq!(unknown_lost(&at), 1);
        assert!(due_seconds(&at, account).is_empty());
    }
    at.clock.set(start + 2 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    assert_eq!(due_seconds(&at, account), [start / 1000]);
}

#[test]
fn restored_twin_cannot_prove_an_unanswered_send_was_missing() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    let mut twin = at.listen(2, 0, start + 300, 200_000);
    twin.boot_id = Id::from_bytes([0x92; 16]).into();
    at.send(&twin, PlayRule::CURRENT);
    hold(&at, start + 2 * HOUR);
    at.clock.set(start + 3 * HOUR);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert!(h.release_hold(account).unwrap());
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state='accepted' AND send_revision IS NULL"
        ),
        1
    );
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
}

#[test]
fn corrected_acceptance_releases_the_original_spelling_in_any_order() {
    for corrected_first in [false, true] {
        for before_answer in 0..=2 {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            let due = h.take_due_deliveries(account, 0, 1).unwrap();
            let corrected = "Paper Kites (Single)";
            let mut titles = ["Paper Kites", corrected];
            if corrected_first {
                titles.reverse();
            }
            let import = |title: &&str| {
                scrobble_keyed(
                    &at,
                    account,
                    title.as_bytes(),
                    start / 1000,
                    "Moss Arcade",
                    title,
                );
            };
            let (early, late) = titles.split_at(before_answer);
            early.iter().for_each(import);
            h.settle_deliveries(vec![(
                due[0].delivery,
                crate::Settled::Accepted {
                    artist: due[0].artist.clone(),
                    title: corrected.to_owned(),
                },
            )])
            .unwrap();
            late.iter().for_each(import);
            at.send(&at.listen(2, 0, start + 100, 200_000), PlayRule::CURRENT);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
            assert!(due_seconds(&at, account).is_empty());
            assert_eq!(
                at.count(
                    "SELECT count(*) FROM history_delivery d
                     JOIN history_observation o ON o.id = d.scrobble_observation_id
                     WHERE CAST(o.external_key AS TEXT) = coalesce(d.accepted_title, d.title)"
                ),
                2
            );
        }
    }
}

#[test]
fn corrected_echo_leaves_the_sent_title_for_a_pending_play() {
    for hold_after in [None, Some(0), Some(1)] {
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
        at.send(&at.listen(2, 0, start, 200_000), PlayRule::CURRENT);
        at.send(&at.listen(3, 1, start, 300_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
        if hold_after == Some(0) {
            hold(&at, start + HOUR);
        }
        scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
        assert_eq!(
            at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
            i64::from(hold_after != Some(0))
        );
        if hold_after == Some(1) {
            hold(&at, start + HOUR);
        }
        scrobble_keyed(
            &at,
            account,
            b"corrected",
            start / 1000,
            "Moss Arcade",
            corrected,
        );
        if hold_after.is_some() {
            assert!(h.release_hold(account).unwrap());
        }
        let remaining = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(
            at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
            2
        );
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].title, "Lanternfish");
    }
}

#[test]
fn corrected_echo_of_an_accepted_twin_still_blocks_a_retry() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    let delivery = h.take_due_deliveries(account, 0, 50).unwrap()[0].delivery;
    let title = "Paper Kites (Single)";
    h.settle_deliveries(vec![(
        delivery,
        crate::Settled::Accepted {
            artist: "Moss Arcade".to_owned(),
            title: title.to_owned(),
        },
    )])
    .unwrap();
    scrobble_of(&at, account, start / 1000, "Moss Arcade", title);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(unknown_lost(&at), 1);
}

#[test]
fn restore_defers_unknown_echoes_until_the_hold_is_released() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    hold(&at, start + 8 * HOUR);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("unknown".to_owned(), 1)]
    );
    assert_eq!(unknown_lost(&at), 1);
    assert!(h.release_hold(account).unwrap());
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
}

#[test]
fn excluded_pending_play_cannot_claim_a_scrobble() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let first = at.listen(1, 0, start, 200_000);
    at.send(&first, PlayRule::CURRENT);
    at.send(&at.listen(2, 0, start + 300, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    exclude_listen(&at, first.observation_id.into());
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        at.count("SELECT count(*) FROM history_delivery WHERE detail = 'its play is excluded'"),
        1
    );
}

#[test]
fn adjacent_withdrawal_cannot_take_a_distinct_echo_after_recovery() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let second = start / 1000;
    at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(due_seconds(&at, account), [second]);
    for when in [second, second + 1] {
        scrobble_of(&at, account, when, "Moss Arcade", "Paper Kites");
    }
    at.send(&at.listen(2, 0, start + 1000, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    at.send(&at.listen(3, 0, start + 1200, 200_000), PlayRule::CURRENT);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
    assert_eq!(due_seconds(&at, account), [second + 1]);
    assert_eq!(h.abandon_sending().unwrap(), 2);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(unknown_lost(&at), 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery WHERE state = 'accepted'
               AND sent_at_s = (SELECT min(sent_at_s) FROM history_delivery)"
        ),
        1
    );
    at.rebuild(PlayRule::CURRENT, false);
    assert_eq!(unknown_lost(&at), 1);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn later_adjacent_import_covers_a_new_play() {
    for accepted in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let second = start / 1000;
        scrobble_of(&at, account, second, "Moss Arcade", "Paper Kites");
        at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
        at.send(&at.listen(2, 0, start, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        let due = h.take_due_deliveries(account, 0, 50).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].timestamp_s, second);
        if accepted {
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
        scrobble_of(&at, account, second + 1, "Moss Arcade", "Paper Kites");
        at.send(&at.listen(3, 0, start + 1000, 200_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        at.clock.set(start + 8 * HOUR);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(unknown_lost(&at), u64::from(!accepted));
    }
}

#[test]
fn excluding_a_listen_preserves_its_returning_echo() {
    for exclude_first in [true, false] {
        let (at, account, start) = unanswered(&[0]);
        let h = at.library.history();
        let exclude = || exclude_listen(&at, Id::from_bytes([1; 16]));
        if exclude_first {
            exclude();
        }
        scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
        if !exclude_first {
            exclude();
        }
        assert_eq!(
            at.count(
                "SELECT count(*) FROM play_event_observation x
                 JOIN play_event pe ON pe.id = x.play_event_id
                 WHERE pe.excluded = 1 AND x.joined_by = 'echo'"
            ),
            1
        );
        assert_eq!(unknown_lost(&at), 0);
        at.clock.set(start + 8 * HOUR);
        assert_eq!(recheck_now(&at, account, Some(0)), 0);
        assert_eq!(
            h.delivery_counts(account).unwrap(),
            [("accepted".to_owned(), 1)]
        );
    }
}

#[test]
fn record_health_keeps_confirmed_evidence_through_a_play_rebuild() {
    let (at, account, start) = unanswered(&[0]);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(unknown_lost(&at), 0);
    let checked = std::cell::Cell::new(false);
    rebuild_history_between(
        &at.library.history(),
        WriteRequest {
            method: "history.rebuild",
            command: None,
            client: None,
        },
        PlayRule::CURRENT,
        |_| String::new(),
        |_, _| {
            assert_eq!(unknown_lost(&at), 0);
            checked.set(true);
            Ok(())
        },
    )
    .unwrap();
    assert!(checked.get());
    assert_eq!(unknown_lost(&at), 0);
}

#[test]
fn import_before_a_late_predecessor_still_covers_the_resume() {
    for (queued, plan_first) in [(true, false), (true, true), (false, true)] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let (previous, resumed) = continued_listens(&at, start, false);
        at.send(&resumed, PlayRule::CURRENT);
        if queued {
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
        }
        scrobble_of(
            &at,
            account,
            resumed.started_at_ms / 1000,
            "Moss Arcade",
            "Lanternfish",
        );
        at.send(&previous, PlayRule::CURRENT);
        if plan_first {
            h.plan_deliveries(account, 0).unwrap();
        }
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
            1
        );
        assert_eq!(
            h.lost_scrobbles(0, Some("someone"), true).unwrap(),
            crate::LostScrobbles::default()
        );
    }
}

#[test]
fn later_echo_does_not_clear_a_newer_refusal() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    for key in 1..=2 {
        at.send(
            &at.listen(key, 0, start + i64::from(key) * MINUTE, 200_000),
            PlayRule::CURRENT,
        );
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 2);
    let due = h.take_due_deliveries(account, 0, 2).unwrap();
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Accepted {
            artist: due[0].artist.clone(),
            title: due[0].title.clone(),
        },
    )])
    .unwrap();
    h.settle_deliveries(vec![(
        due[1].delivery,
        crate::Settled::Refused("refused".to_owned()),
    )])
    .unwrap();
    let refused = || h.lost_scrobbles(0, Some("someone"), true).unwrap().refused;
    assert_eq!(refused().unwrap().count, 1);
    scrobble_of(
        &at,
        account,
        due[0].timestamp_s,
        &due[0].artist,
        &due[0].title,
    );
    assert_eq!(refused().unwrap().count, 1);
}

#[test]
fn earlier_withdrawals_can_move_without_losing_coverage() {
    for direction in [-1_i64, 1] {
        for length in [1_u8, 2] {
            for extra in [false, true] {
                let at = library();
                let h = at.library.history();
                let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
                let second = (T0 + 10 * MINUTE) / 1000;
                let import = |n| {
                    scrobble_of(
                        &at,
                        account,
                        second + n * direction,
                        "Moss Arcade",
                        "Paper Kites",
                    )
                };
                let play = |key, n| {
                    at.send(
                        &at.listen(key, 0, (second + n * direction) * 1000, 200_000),
                        PlayRule::CURRENT,
                    );
                    h.plan_deliveries(account, 0).unwrap()
                };
                // Each play initially has just one possible match. A new
                // import can free the first one only through the whole chain.
                for n in 0..length {
                    import(i64::from(n) * 2);
                    assert_eq!(play(n + 1, i64::from(n) * 2 + 1), 0);
                }
                if extra {
                    import(i64::from(length) * 2);
                }
                assert_eq!(play(4, -1), usize::from(!extra));
                assert_eq!(due_seconds(&at, account).len(), usize::from(!extra));
                assert_eq!(
                    at.count(
                        "SELECT count(DISTINCT scrobble_observation_id) FROM history_delivery"
                    ),
                    i64::from(length) + i64::from(extra)
                );
                assert_eq!(
                    at.count(
                        "SELECT count(*) FROM history_delivery d JOIN history_observation o
                     ON o.id = d.scrobble_observation_id
                     WHERE abs(o.played_at_ms / 1000 - d.sent_at_s) > 1"
                    ),
                    0
                );
            }
        }
    }
}

#[test]
fn foreign_claim_cannot_move_onto_an_echo() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let capture = |key, offset| {
        at.send(
            &at.listen(key, 0, start + offset, 200_000),
            PlayRule::CURRENT,
        );
        h.plan_deliveries(account, 0).unwrap()
    };
    assert_eq!(capture(1, 2000), 1);
    let due = h.take_due_deliveries(account, 0, 1).unwrap();
    h.settle_deliveries(vec![(
        due[0].delivery,
        crate::Settled::Accepted {
            artist: due[0].artist.clone(),
            title: due[0].title.clone(),
        },
    )])
    .unwrap();
    for offset in [0, 2] {
        scrobble_of(
            &at,
            account,
            start / 1000 + offset,
            "Moss Arcade",
            "Paper Kites",
        );
    }
    assert_eq!(capture(2, 1000), 0);
    assert_eq!(capture(3, -1000), 1);
    assert_eq!(due_seconds(&at, account), [start / 1000 - 1]);
    assert_eq!(
        at.count(
            "SELECT count(*) FROM history_delivery d
             JOIN history_observation o ON o.id = d.scrobble_observation_id
             WHERE d.state = 'accepted' AND o.played_at_ms = d.sent_at_s * 1000"
        ),
        1
    );
}

#[test]
fn short_batch_does_not_strand_a_later_second_or_hide_a_blocked_retry() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    for (key, offset) in [(1, 0), (2, 0), (3, 2000)] {
        at.send(
            &at.listen(key, 0, start + offset, 200_000),
            PlayRule::CURRENT,
        );
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 3);
    let first = h.take_due_deliveries(account, 0, 2).unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].timestamp_s, start / 1000);
    assert_eq!(h.abandon_sending().unwrap(), 1);
    at.clock.set(start + 8 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 1);
    // Arriving after the retry was marked, this evidence blocks only
    // the retry. An empty first page would stop the sender's loop.
    scrobble_of(&at, account, start / 1000, "Other artist", "Other title");
    let remaining = h.take_due_deliveries(account, 0, 1).unwrap();
    assert_eq!(remaining.len(), 1);
    assert_ne!(remaining[0].delivery, first[0].delivery);
    assert_eq!(due_seconds(&at, account), [start / 1000 + 2]);
    assert!(due_seconds(&at, account).is_empty());
}

#[test]
fn small_send_batch_does_not_split_competing_claims() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    for key in 1..=4 {
        let when = start + i64::from(key) * 1000;
        at.send(&at.listen(key, 0, when, 200_000), PlayRule::CURRENT);
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 4);
    for offset in [0, 1] {
        scrobble_of(
            &at,
            account,
            start / 1000 + offset,
            "Moss Arcade",
            "Paper Kites",
        );
    }
    for offset in [3, 4] {
        let due = h.take_due_deliveries(account, 0, 1).unwrap();
        assert_eq!(due.len(), 1);
        assert_eq!(due[0].timestamp_s, start / 1000 + offset);
    }
    assert_eq!(
        at.count("SELECT count(scrobble_observation_id) FROM history_delivery"),
        2
    );
}

#[test]
fn adjacent_plays_leave_room_for_the_later_match() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let second = (T0 + 10 * MINUTE) / 1000;
    // Imports at 0 and 1 can cover plays at 1 and 2. Taking the exact
    // match for the first play would leave the second with no match.
    for n in [1, 0] {
        scrobble_of(&at, account, second + n, "Moss Arcade", "Paper Kites");
    }
    for n in [2, 1] {
        let start = (second + i64::from(n)) * 1_000;
        at.send(&at.listen(n, 0, start, 200_000), PlayRule::CURRENT);
    }
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    assert!(due_seconds(&at, account).is_empty());
    assert_eq!(
        at.count(
            "SELECT count(DISTINCT o.id) FROM history_delivery d
             JOIN history_observation o ON o.id = d.scrobble_observation_id
             WHERE d.state = 'withdrawn' AND o.endpoint_id = d.endpoint_id
               AND o.played_at_ms = (d.sent_at_s - 1) * 1000"
        ),
        2
    );
}

#[test]
fn restore_reserves_the_pre_backup_withdrawal() {
    for late in [false, true] {
        for another in [false, true] {
            let at = library();
            let h = at.library.history();
            let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
            let start = T0 + 10 * MINUTE;
            let import = |key: &[u8]| {
                scrobble_keyed(
                    &at,
                    account,
                    key,
                    start / 1000,
                    "Moss Arcade",
                    "Paper Kites",
                );
            };
            let second = at.listen(2, 0, start + 300, 200_000);
            at.send(&at.listen(1, 0, start, 200_000), PlayRule::CURRENT);
            if !late {
                at.send(&second, PlayRule::CURRENT);
            }
            import(b"old");
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), usize::from(!late));
            hold(&at, start + HOUR);
            h.opened_restored(Some(account)).unwrap();
            at.clock.set(start + 2 * HOUR);
            import(b"old");
            if another {
                import(b"after");
            }
            assert!(h.release_hold(account).unwrap());
            if late {
                at.send(&second, PlayRule::CURRENT);
                h.plan_deliveries(account, 0).unwrap();
            }
            let expected = if another { "accepted" } else { "pending" };
            assert_eq!(
                h.delivery_counts(account).unwrap(),
                [(expected.to_owned(), 1), ("withdrawn".to_owned(), 1)],
                "late={late}, another={another}"
            );
            assert_eq!(
                at.count("SELECT count(DISTINCT scrobble_observation_id) FROM history_delivery"),
                1 + i64::from(another)
            );
            assert_eq!(due_seconds(&at, account).len(), usize::from(!another));
        }
    }
}
