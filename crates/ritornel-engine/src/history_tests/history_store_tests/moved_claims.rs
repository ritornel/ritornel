//! A withdrawal follows its play across a change of primary or a new match.

use super::*;

#[test]
fn moved_claim_keeps_the_matching_start_and_names() {
    for queued in [false, true] {
        let at = library();
        let h = at.library.history();
        let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
        let start = T0 + 10 * MINUTE;
        let (first, last) = continued_listens(&at, start, false);
        let title = if queued {
            seed_metadata_claims(&at);
            at.send(&last, PlayRule::CURRENT);
            assert_eq!(h.plan_deliveries(account, 0).unwrap(), 1);
            edit_lanternfish_title(&at);
            "Lanternfish (Edited)"
        } else {
            "Lanternfish"
        };
        at.send(&first, PlayRule::CURRENT);
        scrobble_of(&at, account, start / 1000, "Moss Arcade", title);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        if !queued {
            at.send(&last, PlayRule::CURRENT);
        }
        let resume = last.started_at_ms / 1000;
        scrobble_of(&at, account, resume, "Moss Arcade", "Lanternfish");
        at.send(&at.listen(5, 1, start - 1000, 300_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            at.count(
                "SELECT d.sent_at_s FROM history_delivery d
                 JOIN history_observation o ON o.id = d.scrobble_observation_id
                 WHERE d.title = 'Lanternfish' ORDER BY o.played_at_ms DESC LIMIT 1"
            ),
            resume
        );
    }
}

#[test]
fn late_primary_and_resume_remain_available_across_swaps() {
    let at = library();
    let h = at.library.history();
    let account = h.ensure_service_account("lastfm", "someone", None).unwrap();
    let start = T0 + 10 * MINUTE;
    let (first, last) = continued_listens(&at, start, false);
    let resume = last.started_at_ms;
    let import = |ms| scrobble_of(&at, account, ms / 1000, "Moss Arcade", "Lanternfish");
    at.send(&last, PlayRule::CURRENT);
    import(resume);
    assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
    let revision = at.count("SELECT rev FROM history_delivery");
    at.send(&first, PlayRule::CURRENT);
    // Only the original play can use the new import in either round.
    for (key, fresh, competing, matched) in [
        (5, start, resume + 1000, start),
        (6, resume - 1000, start - 1000, resume),
    ] {
        import(fresh);
        at.send(&at.listen(key, 1, competing, 300_000), PlayRule::CURRENT);
        assert_eq!(h.plan_deliveries(account, 0).unwrap(), 0);
        assert!(due_seconds(&at, account).is_empty());
        assert_eq!(
            at.count("SELECT sent_at_s FROM history_delivery ORDER BY id LIMIT 1"),
            matched / 1000
        );
        assert_eq!(
            at.count("SELECT rev FROM history_delivery ORDER BY id LIMIT 1"),
            revision
        );
    }
}
