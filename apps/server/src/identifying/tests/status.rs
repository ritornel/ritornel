//! What `library.coverage` says of the identification while it goes on.

use super::*;
use crate::testing::states;

/// Its releases, those covered and those outstanding.
fn counts(of: &Value) -> (u64, u64, u64) {
    let count = |name: &str| of[name].as_u64().unwrap();
    (count("total"), count("covered"), count("outstanding"))
}

/// Whether clients were told since this was last asked.
pub(super) fn told(session: &Session) -> bool {
    let is_event = |frame: &Frame| {
        let Frame::Notification(event) = frame else {
            return false;
        };
        event.params.as_ref().unwrap()["topic"] == "providers"
    };
    session.drain().iter().any(is_event)
}

/// Checks the library as the reconciler does, also where it is as it was.
fn check_now(rig: &Rig) {
    lock(&rig.core.identifying().checked).take();
    let policy = policy(&rig.overrides);
    let checked = rig
        .core
        .with_library(|_, library| check_library(&rig.core, library, &policy).unwrap());
    checked.flatten().unwrap();
}

/// What was decided and is not stored yet is no longer to be looked up, though nobody reads
/// what it is.
#[tokio::test]
async fn counts_move_as_albums_are_decided() {
    let (rig, held, _) = two_decided().await;
    let coverage = rig.coverage("identification");
    assert_eq!(counts(&coverage), (3, 0, 1));
    drop(held);
    rig.settled().await;
    let coverage = rig.coverage("identification");
    assert_eq!(counts(&coverage), (3, 0, 0));
    assert_eq!(states(&coverage), "absent 3");
    rig.stop().await;
}

#[tokio::test]
async fn release_that_became_another_is_not_counted() {
    let (rig, held, _) = two_decided().await;
    rig.tamper(
        "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT max(id), 'release', min(id), 1 FROM release",
    );
    assert_eq!(rig.coverage("identification")["total"], 2);
    drop(held);
    rig.settled().await;
    rig.stop().await;
}

/// A decision that stands is outstanding all the same once another reader or
/// policy is in force.
#[tokio::test]
async fn covered_release_may_be_outstanding() {
    let rig = decided_four().await;
    rig.look_again().await;
    let before = rig.coverage("identification");
    assert_eq!(before["outstanding"], 0);
    rig.tamper("UPDATE release_identification SET reader_version = 'another'");
    check_now(&rig);
    let after = rig.coverage("identification");
    assert_eq!(
        (&after["outstanding"], &after["covered"]),
        (&json!(4), &before["covered"])
    );
    rig.stop().await;
}

/// The library was not looked at yet, and the call does not do it either.
#[tokio::test]
async fn call_starts_nothing_before_the_first_check() {
    let mut rig = Rig::new("");
    let woken = rig.core.reconciler().woken();
    for _ in 0..3 {
        let coverage = rig.coverage("identification");
        assert_eq!(counts(&coverage), (1, 0, 1));
        assert_eq!(states(&coverage), "waiting 1");
    }
    assert!(!woken.has_changed().unwrap());
    assert!(rig.core.identifying().pending().is_none());
    assert!(rig.asked().is_empty());
    rig.restart(false).await;
    let coverage = rig.coverage("identification");
    assert_eq!(counts(&coverage), (1, 0, 0));
    assert_eq!(states(&coverage), "off 1");
    rig.stop().await;
}

/// Nothing is outstanding then, whatever a check finds.
#[tokio::test]
async fn check_with_lookups_off_counts_nothing() {
    let mut rig = Rig::new("");
    rig.crash_to("", false).await;
    check_now(&rig);
    assert_eq!(counts(&rig.coverage("identification")), (1, 0, 0));
    rig.core.provider_hints().take_owed();
    check_now(&rig);
    assert!(!rig.core.provider_hints().take_owed());
    rig.crash_to("", true).await;
    rig.core.provider_hints().take_owed();
    check_now(&rig);
    assert!(rig.core.provider_hints().take_owed());
}

/// What failed says when it may be asked for again, and no more.
#[tokio::test]
async fn failed_release_has_the_time_of_its_retry() {
    let mut rig = Rig::new("");
    rig.fake.reply(DISC, 400, "bad");
    rig.start();
    rig.settled().await;
    let coverage = rig.coverage("identification");
    assert_eq!(counts(&coverage), (1, 0, 1));
    assert_eq!(states(&coverage), "failed 1");
    let now = ritornel_engine::Clock::now_ms(&SystemClock);
    let wait = coverage["earliestRetryAtMs"].as_i64().unwrap() - now;
    assert!((3_400_000..=3_600_000).contains(&wait), "{wait}");
    // Nothing is promised while it is paused, as that is not said to end.
    crate::testing::pause(&rig.core, Some("musicbrainz"), true);
    let paused = rig.coverage("identification");
    assert_eq!(states(&paused), "paused 1");
    assert!(paused.get("earliestRetryAtMs").is_none(), "{paused}");
    crate::testing::pause(&rig.core, Some("musicbrainz"), false);
    let held = rig.fake.hold(DISC);
    rig.pass_time(RETRY_AFTER).await;
    rig.asked_times(2).await;
    rig.core.provider_hints().take_owed();
    drop(held);
    rig.settled().await;
    // It failed by itself, which leaves nobody alone.
    assert!(rig.core.provider_hints().take_owed());
    rig.stop().await;
}
