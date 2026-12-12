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
