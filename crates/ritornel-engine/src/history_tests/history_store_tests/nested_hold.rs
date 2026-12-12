use super::*;

#[test]
fn second_restore_keeps_the_echo_from_an_incomplete_import() {
    let (at, account, start) = unanswered(&[0]);
    let h = at.library.history();
    let restore = |taken| {
        hold(&at, taken);
        at.clock.set(taken + HOUR);
        h.opened_restored(Some(account)).unwrap().unwrap();
    };
    restore(start + 2 * HOUR);
    scrobble_of(&at, account, start / 1000, "Moss Arcade", "Paper Kites");
    assert_eq!(recheck_now(&at, account, Some(0)), 0);

    // The next import completes without inserting that scrobble again.
    restore(start + 4 * HOUR);
    assert!(h.release_hold(account).unwrap());
    at.clock.set(start + 7 * HOUR);
    assert_eq!(recheck_now(&at, account, Some(0)), 0);
    assert_eq!(
        h.delivery_counts(account).unwrap(),
        [("accepted".to_owned(), 1)]
    );
    assert!(due_seconds(&at, account).is_empty());
}
