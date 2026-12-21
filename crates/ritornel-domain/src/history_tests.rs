//! The history derivation's fixtures: listens made up for the purpose, a
//! few fields each. See "Observations and derivation" and "Time and time
//! zones" in docs/internals/history.md.

use std::collections::HashMap;

use proptest::prelude::*;

use crate::history::*;
use crate::key::{EndpointKey, ListenerKey, ObservationKey, RecordingKey, SourceItemKey, TrackKey};

fn obs(id: i64) -> ObservationKey {
    ObservationKey::from_raw(id)
}
fn ep(id: i64) -> EndpointKey {
    EndpointKey::from_raw(id)
}
fn lis(id: i64) -> ListenerKey {
    ListenerKey::from_raw(id)
}
fn si(id: i64) -> SourceItemKey {
    SourceItemKey::from_raw(id)
}
fn rec(id: i64) -> RecordingKey {
    RecordingKey::from_raw(id)
}
fn app(id: i64) -> TrackKey {
    TrackKey::from_raw(id)
}

/// 2026-11-15 21:00:00 UTC, a Sunday: 16:00 in New York.
const T0: i64 = 1_794_776_400_000;
const BOOT: [u8; 16] = [0xb0; 16];
const MINUTE: i64 = 60_000;

/// A listen of a 4:00 track on endpoint 1, sent in the boot it was heard
/// in and taken in by a hub whose clock agrees with the sender's.
fn listen(observation: i64, key: u8, played_ms: i64) -> Listen {
    let started_at_ms = T0 + observation * 10 * MINUTE;
    let ended_at_ms = started_at_ms + played_ms;
    Listen {
        observation: obs(observation),
        endpoint: ep(1),
        source_key: vec![key; 16],
        listener: lis(1),
        source_item: si(100),
        received: Received {
            received_at_ms: ended_at_ms,
            sent_mono_ms: Some(5_000_000 + (ended_at_ms - T0)),
            sent_boot: Some(BOOT),
            clock_skew_ms: Some(0),
        },
        zone_name: Some("America/New_York".to_owned()),
        started_at_ms,
        ended_at_ms,
        started_mono_ms: 5_000_000 + (started_at_ms - T0),
        handoff_mono_ms: None,
        ended_mono_ms: Some(5_000_000 + (ended_at_ms - T0)),
        boot: BOOT,
        continues: None,
        played_ms,
        track_duration_ms: 240_000,
        end_reason: EndReason::Finished,
        context_kind: ContextKind::Album,
        context_uuid: Some([0xa1; 16]),
        shuffle: false,
    }
}

fn bound() -> HashMap<SourceItemKey, Binding> {
    HashMap::from([(
        si(100),
        Binding {
            recording: rec(7),
            appearance: Some(app(70)),
        },
    )])
}

fn derive_with(
    listens: &[Listen],
    corrections: &[Correction],
    periods: &[TimeZonePeriod],
) -> Vec<Play> {
    derive(&Inputs {
        listens,
        imports: &[],
        device_lines: &[],
        device_counters: &[],
        bindings: &bound(),
        corrections,
        zone_periods: periods,
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    })
}

fn plays(listens: &[Listen]) -> Vec<Play> {
    derive_with(listens, &[], &[])
}

#[test]
fn a_listen_of_40_percent_is_stored_and_does_not_count_and_one_of_60_percent_counts() {
    let mut forty = listen(1, 1, 96_000);
    forty.end_reason = EndReason::Next;
    let sixty = listen(2, 2, 144_000);
    let derived = plays(&[forty, sixty]);
    assert_eq!(derived.len(), 2);
    assert_eq!(
        (derived[0].counts, derived[0].outcome, derived[0].played_ms),
        (false, Outcome::Skipped, Some(96_000))
    );
    assert_eq!(
        (derived[1].counts, derived[1].outcome, derived[1].played_ms),
        (true, Outcome::Listened, Some(144_000))
    );
    for play in &derived {
        assert_eq!(play.play_rule_version, 1);
        assert_eq!(play.recording, Some(rec(7)));
        assert_eq!(play.appearance, Some(app(70)));
    }
}

#[test]
fn play_rule_1_is_over_30_seconds_and_half_the_track_or_four_minutes() {
    let rule = PlayRule::V1;
    // Thirty seconds or less never counts, played whole or more.
    assert!(!rule.counts(30_000, 30_000));
    assert!(!rule.counts(60_000, 30_000));
    assert!(!rule.counts(25_000, 25_000));
    // Just over thirty seconds counts at half.
    assert!(rule.counts(15_501, 31_000));
    assert!(rule.counts(15_500, 31_000));
    assert!(!rule.counts(15_499, 31_000));
    // Half of a long track is more than four minutes, which is enough.
    assert!(rule.counts(240_000, 1_200_000));
    assert!(!rule.counts(239_999, 1_200_000));
    // A track whose length is not known does not count.
    assert!(!rule.counts(100_000, 0));
}

#[test]
fn a_track_of_30_seconds_or_less_played_whole_does_not_count() {
    let mut short = listen(1, 1, 28_000);
    short.track_duration_ms = 28_000;
    let [play] = plays(&[short]).try_into().unwrap();
    // It finished, and the listener did not move on: judged by "Judge",
    // that is partial.
    assert_eq!((play.counts, play.outcome), (false, Outcome::Partial));
}

#[test]
fn how_a_play_that_does_not_count_ended_says_whether_it_was_a_skip() {
    for (reason, outcome) in [
        (EndReason::Next, Outcome::Skipped),
        (EndReason::Previous, Outcome::Skipped),
        (EndReason::Jump, Outcome::Skipped),
        (EndReason::Replaced, Outcome::Skipped),
        (EndReason::Removed, Outcome::Skipped),
        (EndReason::Stopped, Outcome::Partial),
        (EndReason::Finished, Outcome::Partial),
        (EndReason::Error, Outcome::Partial),
        (EndReason::Shutdown, Outcome::Partial),
        (EndReason::Crash, Outcome::Partial),
    ] {
        let mut short = listen(1, 1, 10_000);
        short.end_reason = reason;
        let [play] = plays(&[short]).try_into().unwrap();
        assert_eq!(play.outcome, outcome, "{reason:?}");
        // One that counts is listened, however it ended.
        let mut long = listen(1, 1, 200_000);
        long.end_reason = reason;
        let [play] = plays(&[long]).try_into().unwrap();
        assert_eq!(play.outcome, Outcome::Listened, "{reason:?}");
    }
}

#[test]
fn the_crash_example_is_one_play_that_counts_dated_at_the_first_listens_start() {
    // A 5:00 track crashes at 2:40 with a checkpoint at 2:35: listen 1 is
    // 155 seconds, ended by crash.
    let mut first = listen(1, 1, 155_000);
    first.track_duration_ms = 300_000;
    first.end_reason = EndReason::Crash;
    // The next run closed it and sent it: another boot, so its time rests
    // on the wall clock.
    first.received = Received {
        received_at_ms: first.ended_at_ms + 30_000,
        sent_mono_ms: Some(1_000),
        sent_boot: Some([0xb1; 16]),
        clock_skew_ms: Some(0),
    };
    // After the restart the track resumes at 2:35 and finishes: listen 2
    // is 145 seconds and continues listen 1.
    let mut second = listen(2, 2, 145_000);
    second.started_at_ms = first.ended_at_ms + 40_000;
    second.ended_at_ms = second.started_at_ms + 145_000;
    second.boot = [0xb1; 16];
    second.started_mono_ms = 2_000;
    second.received = Received {
        received_at_ms: second.ended_at_ms,
        sent_mono_ms: Some(2_000 + 145_000),
        sent_boot: Some([0xb1; 16]),
        clock_skew_ms: Some(0),
    };
    second.track_duration_ms = 300_000;
    second.continues = Some(first.source_key.clone());

    let [play] = plays(&[first.clone(), second.clone()]).try_into().unwrap();
    // The chain has 300 seconds against a threshold of 150.
    assert_eq!(play.played_ms, Some(300_000));
    assert_eq!((play.counts, play.outcome), (true, Outcome::Listened));
    assert_eq!(
        play.observations,
        [(obs(1), Role::Primary), (obs(2), Role::Corroborating)]
    );
    assert_eq!(play.time.event_at_ms, Some(first.started_at_ms));
    assert_eq!(play.time.clock_basis, ClockBasis::ServerWall);
    // The second listen alone would not have counted.
    assert!(!plays(&[second.clone()])[0].counts);
    // The order the two arrive in changes nothing.
    assert_eq!(plays(&[second, first]), [play]);
}

/// The listen made `by_ms` later, on every clock it was stamped with.
fn later(listen: &Listen, by_ms: i64) -> Listen {
    let mut later = listen.clone();
    later.started_at_ms += by_ms;
    later.ended_at_ms += by_ms;
    later.started_mono_ms += by_ms;
    later.ended_mono_ms = later.ended_mono_ms.map(|end| end + by_ms);
    later.received.received_at_ms += by_ms;
    later.received.sent_mono_ms = later.received.sent_mono_ms.map(|sent| sent + by_ms);
    later
}

#[test]
fn continuation_joins_only_listen_that_may_be_continued() {
    // A 240-second track played whole, then 230 seconds of a listen that
    // names it as the one it continues: 470 seconds in all.
    let whole = listen(1, 1, 240_000);
    let mut again = listen(2, 2, 230_000);
    again.continues = Some(whole.source_key.clone());
    let derived = plays(&[whole.clone(), again.clone()]);
    assert_eq!(
        derived
            .iter()
            .map(|play| (play.played_ms, play.counts))
            .collect::<Vec<_>>(),
        [(Some(240_000), true), (Some(230_000), true)]
    );
    for &end_reason in EndReason::ALL {
        let cut = Listen {
            end_reason,
            ..whole.clone()
        };
        let played: Vec<_> = plays(&[cut, again.clone()])
            .iter()
            .map(|play| play.played_ms)
            .collect();
        let joins = matches!(
            end_reason,
            EndReason::Shutdown | EndReason::Crash | EndReason::OutputLost | EndReason::Stopped
        );
        let expected = if joins {
            vec![Some(470_000)]
        } else {
            vec![Some(240_000), Some(230_000)]
        };
        assert_eq!(played, expected, "{end_reason:?}");
    }
}

#[test]
fn a_continuation_more_than_a_day_later_is_a_play_of_its_own() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 100_000);
    second.continues = Some(first.source_key.clone());
    // Moved so that it begins a day and a millisecond after the first ended,
    // and then a day exactly.
    let gap = second.started_at_ms - first.ended_at_ms;
    let day_and_more = later(&second, CHAIN_WINDOW_MS + 1 - gap);
    assert_eq!(plays(&[first.clone(), day_and_more.clone()]).len(), 2);
    // Across a restart of the machine the dates decide, and they do too.
    let mut rebooted = day_and_more;
    rebooted.boot = [0xbb; 16];
    rebooted.received.sent_boot = Some([0xbb; 16]);
    assert_eq!(plays(&[first.clone(), rebooted]).len(), 2);
    let a_day = later(&second, CHAIN_WINDOW_MS - gap);
    assert_eq!(plays(&[first, a_day]).len(), 1);
}

#[test]
fn listens_that_continue_one_another_round_a_loop_are_cut_before_the_earliest() {
    // Two short listens a second apart on two boots, each naming the other
    // as the one it continues: only bad keys make that, and neither may be
    // lost.
    let mut first = listen(1, 1, 500);
    first.end_reason = EndReason::Crash;
    first.boot = [0xc1; 16];
    first.received.sent_boot = Some([0xc1; 16]);
    let mut second = later(&listen(2, 2, 500), -(10 * MINUTE) + 1_000);
    second.end_reason = EndReason::Crash;
    second.boot = [0xc2; 16];
    second.received.sent_boot = Some([0xc2; 16]);
    first.continues = Some(second.source_key.clone());
    second.continues = Some(first.source_key.clone());
    let [play] = plays(&[second.clone(), first.clone()]).try_into().unwrap();
    assert_eq!(
        play.observations,
        [(obs(1), Role::Primary), (obs(2), Role::Corroborating)]
    );
    assert_eq!(plays(&[first, second]), [play]);
}

/// The sender's wall clock is `by_ms` off for this listen and for its send.
fn on_a_wrong_wall_clock(listen: &mut Listen, by_ms: i64) {
    listen.started_at_ms += by_ms;
    listen.ended_at_ms += by_ms;
    listen.received.clock_skew_ms = Some(by_ms);
}

#[test]
fn a_resume_stays_one_play_when_its_senders_wall_clock_was_set_back_an_hour() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 140_000);
    second.continues = Some(first.source_key.clone());
    // Sent in the boot it was heard in, so dated by its age: the hour does
    // not move its date, and must not split the chain either.
    on_a_wrong_wall_clock(&mut second, -60 * MINUTE);
    let [play] = plays(&[first.clone(), second.clone()]).try_into().unwrap();
    assert_eq!(play.played_ms, Some(240_000));
    assert_eq!(play.time.event_at_ms, Some(first.started_at_ms));
    assert_eq!(plays(&[second, first]), [play]);
}

#[test]
fn a_resume_stays_in_the_window_when_its_senders_wall_clock_jumped_two_days_ahead() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 140_000);
    second.continues = Some(first.source_key.clone());
    on_a_wrong_wall_clock(&mut second, 2 * CHAIN_WINDOW_MS);
    assert_eq!(plays(&[first, second]).len(), 1);
}

#[test]
fn a_move_joins_across_endpoints_and_a_missing_predecessor_stands_alone() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Shutdown;
    let mut elsewhere = listen(2, 2, 100_000);
    elsewhere.endpoint = ep(2);
    elsewhere.continues = Some(first.source_key.clone());
    let mut orphan = listen(3, 3, 100_000);
    orphan.continues = Some(vec![0xee; 16]);
    assert_eq!(plays(&[first, elsewhere, orphan]).len(), 2);
}

#[test]
fn a_move_uses_dates_across_players_and_requires_an_unambiguous_predecessor() {
    let mut source = listen(1, 1, 100_000);
    source.end_reason = EndReason::Shutdown;
    let mut dest = listen(2, 2, 100_000);
    dest.endpoint = ep(2);
    dest.continues = Some(source.source_key.clone());
    let gap = dest.started_at_ms - source.ended_at_ms;
    for (offset, count) in [
        (-SKEW_TOLERANCE_MS - 1, 2),
        (-SKEW_TOLERANCE_MS, 1),
        (CHAIN_WINDOW_MS, 1),
        (CHAIN_WINDOW_MS + 1, 2),
    ] {
        let moved = later(&dest, offset - gap);
        assert_eq!(chains(&[source.clone(), moved]).len(), count);
    }
    let mut same_key = source.clone();
    same_key.endpoint = ep(3);
    same_key.observation = obs(3);
    assert_eq!(chains(&[source.clone(), same_key, dest.clone()]).len(), 3);
    dest.listener = lis(dest.listener.raw() + 1);
    assert_eq!(chains(&[source, dest]).len(), 2);
}

#[test]
fn of_two_listens_that_continue_the_same_one_the_earlier_joins() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut later = listen(3, 3, 30_000);
    later.continues = Some(first.source_key.clone());
    let mut earlier = listen(2, 2, 30_000);
    earlier.continues = Some(first.source_key.clone());
    let derived = plays(&[later.clone(), first.clone(), earlier.clone()]);
    assert_eq!(derived.len(), 2);
    assert_eq!(
        derived[0].observations,
        [(obs(1), Role::Primary), (obs(2), Role::Corroborating)]
    );
    assert_eq!(derived[1].observations, [(obs(3), Role::Primary)]);
    assert_eq!(derived, plays(&[earlier, first, later]));
}

#[test]
fn three_passes_by_hand_are_three_listens_and_three_plays() {
    let passes: Vec<Listen> = (1..=3)
        .map(|n| listen(n, u8::try_from(n).unwrap(), 240_000))
        .collect();
    let derived = plays(&passes);
    assert_eq!(derived.len(), 3);
    assert!(derived.iter().all(|play| play.counts));
}

#[test]
fn a_listen_whose_source_item_has_no_assignment_gives_an_unbound_play() {
    let mut loose = listen(1, 1, 200_000);
    loose.source_item = si(999);
    let [play] = plays(&[loose]).try_into().unwrap();
    assert_eq!((play.recording, play.appearance), (None, None));
    assert_eq!(play.source_item, si(999));
    // It still counts, and still has a date.
    assert!(play.counts);
    assert!(play.time.event_at_ms.is_some());
}

#[test]
fn a_sender_whose_wall_clock_is_an_hour_fast_is_dated_by_age_in_the_same_boot() {
    const HOUR: i64 = 60 * MINUTE;
    // The truth: the listen started at T0 and was sent four minutes later,
    // when the hub took it in.
    let truth = T0;
    let mut fast = listen(1, 1, 240_000);
    fast.started_at_ms = truth + HOUR;
    fast.ended_at_ms = truth + HOUR + 240_000;
    fast.started_mono_ms = 9_000;
    fast.received = Received {
        received_at_ms: truth + 240_000,
        sent_mono_ms: Some(9_000 + 240_000),
        sent_boot: Some(BOOT),
        clock_skew_ms: Some(HOUR),
    };
    let [play] = plays(&[fast.clone()]).try_into().unwrap();
    assert_eq!(play.time.event_at_ms, Some(truth));
    assert_eq!(play.time.clock_basis, ClockBasis::HubAge);
    assert_eq!(play.time.precision_ms, Some(HUB_AGE_PRECISION_MS));
    // 16:00 in New York, not 17:00.
    assert_eq!(play.time.local.unwrap().hour, 16);

    // Sent after a restart, the age is not known. The wall clock is used,
    // less the skew measured at the send.
    fast.received.sent_boot = Some([0xb1; 16]);
    let [play] = plays(&[fast.clone()]).try_into().unwrap();
    assert_eq!(play.time.event_at_ms, Some(truth));
    assert_eq!(play.time.clock_basis, ClockBasis::ServerWall);
    // A skew of five seconds or less is let stand.
    fast.received.clock_skew_ms = Some(SKEW_TOLERANCE_MS);
    let [play] = plays(&[fast.clone()]).try_into().unwrap();
    assert_eq!(play.time.event_at_ms, Some(truth + HOUR));
    // A monotonic clock that went back is no age either.
    fast.received.sent_boot = Some(BOOT);
    fast.received.sent_mono_ms = Some(8_999);
    assert_eq!(plays(&[fast])[0].time.clock_basis, ClockBasis::ServerWall);
}

#[test]
fn a_play_that_would_fall_on_the_wrong_day_by_a_fast_clock_does_not() {
    // 23:30 in New York on 15 November. A clock an hour fast says 00:30
    // on the 16th, which dated by age does not matter.
    let truth = T0 + 7 * 60 * MINUTE + 30 * MINUTE;
    let mut late = listen(1, 1, 200_000);
    late.started_at_ms = truth + 60 * MINUTE;
    late.ended_at_ms = late.started_at_ms + 200_000;
    late.started_mono_ms = 1_000;
    late.received = Received {
        received_at_ms: truth + 200_000,
        sent_mono_ms: Some(1_000 + 200_000),
        sent_boot: Some(BOOT),
        clock_skew_ms: Some(60 * MINUTE),
    };
    let [play] = plays(&[late]).try_into().unwrap();
    let local = play.time.local.unwrap();
    assert_eq!(
        (local.date, local.month_day, local.hour),
        (20_261_115, 1115, 23)
    );
}

#[test]
fn a_captured_zone_gives_the_local_date_hour_weekday_and_offset_across_dst() {
    let [play] = plays(&[listen(0, 1, 200_000)]).try_into().unwrap();
    assert_eq!(play.time.zone_name.as_deref(), Some("America/New_York"));
    assert_eq!(play.time.zone_basis, ZoneBasis::Captured);
    assert_eq!(play.time.calendar_basis, CalendarBasis::Zone);
    assert_eq!(
        play.time.local,
        Some(LocalTime {
            date: 20_261_115,
            month_day: 1115,
            hour: 16,
            weekday: 0,
            offset_minutes: -300,
        })
    );
    // In July the same zone is four hours behind.
    let july = local_time(1_784_000_000_000, "America/New_York").unwrap();
    assert_eq!(july.offset_minutes, -240);
    assert_eq!(local_time(T0, "Not/AZone"), None);
}

#[test]
fn a_zone_that_says_nothing_gives_way_to_the_listeners_zone_for_that_date() {
    let mut in_utc = listen(1, 1, 200_000);
    in_utc.zone_name = Some("UTC".to_owned());
    let mut no_zone = listen(2, 2, 200_000);
    no_zone.zone_name = None;
    let periods = [
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "Europe/Lisbon".to_owned(),
            from_ms: None,
            to_ms: Some(T0 + 15 * MINUTE),
        },
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "Asia/Tokyo".to_owned(),
            from_ms: Some(T0 + 15 * MINUTE),
            to_ms: None,
        },
    ];
    let derived = derive_with(&[in_utc.clone(), no_zone.clone()], &[], &periods);
    assert_eq!(derived[0].time.zone_name.as_deref(), Some("Europe/Lisbon"));
    assert_eq!(derived[0].time.zone_basis, ZoneBasis::Assumed);
    assert_eq!(derived[1].time.zone_name.as_deref(), Some("Asia/Tokyo"));
    // 21:20 UTC is 06:20 the next morning in Tokyo.
    let local = derived[1].time.local.unwrap();
    assert_eq!((local.date, local.hour), (20_261_116, 6));

    // With no period, a captured UTC stands, and no zone at all gives no
    // local date.
    let derived = plays(&[in_utc, no_zone]);
    assert_eq!(derived[0].time.zone_basis, ZoneBasis::Captured);
    assert_eq!(derived[0].time.local.unwrap().hour, 21);
    assert_eq!(derived[1].time.zone_basis, ZoneBasis::None);
    assert_eq!(derived[1].time.calendar_basis, CalendarBasis::None);
    assert_eq!(derived[1].time.local, None);
    assert!(derived[1].time.event_at_ms.is_some());
    assert!(says_nothing("Etc/UTC") && says_nothing("UTC") && !says_nothing("Europe/London"));
}

#[test]
fn an_exclude_marks_its_play_excluded_and_a_revoke_undoes_it_and_can_be_undone() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 100_000);
    second.continues = Some(first.source_key.clone());
    let other = listen(3, 3, 200_000);
    let listens = [first, second, other];
    let exclude = Correction {
        observation: obs(10),
        verb: Verb::Exclude,
        targets: vec![obs(2)],
        window: None,
        recording: None,
    };
    let revoke = Correction {
        observation: obs(11),
        verb: Verb::Revoke,
        targets: vec![obs(10)],
        window: None,
        recording: None,
    };
    let revoke_the_revoke = Correction {
        observation: obs(12),
        verb: Verb::Revoke,
        targets: vec![obs(11)],
        window: None,
        recording: None,
    };
    let flags = |corrections: &[Correction]| -> Vec<bool> {
        derive_with(&listens, corrections, &[])
            .iter()
            .map(|play| play.excluded)
            .collect()
    };
    // The chain holds the target, so the whole play is excluded.
    assert_eq!(flags(std::slice::from_ref(&exclude)), [true, false]);
    assert_eq!(flags(&[exclude.clone(), revoke.clone()]), [false, false]);
    assert_eq!(flags(&[exclude, revoke, revoke_the_revoke]), [true, false]);
}

#[test]
fn values_are_written_as_the_schema_lists_them() {
    let all = |values: Vec<&str>| values.join(",");
    assert_eq!(
        all(EndReason::ALL.iter().map(|value| value.as_str()).collect()),
        "finished,next,previous,jump,replaced,removed,stopped,error,output_lost,shutdown,crash"
    );
    assert_eq!(
        all(StartReason::ALL
            .iter()
            .map(|value| value.as_str())
            .collect()),
        "user_pick,auto_advance,repeat,resume"
    );
    assert_eq!(
        all(Outcome::ALL.iter().map(|value| value.as_str()).collect()),
        "listened,skipped,partial,unknown"
    );
    for reason in EndReason::ALL {
        assert_eq!(EndReason::parse(reason.as_str()), Some(*reason));
    }
    assert_eq!(
        all(ContextKind::ALL
            .iter()
            .map(|value| value.as_str())
            .collect()),
        "manual,album,artist,playlist,query,agent"
    );
    assert_eq!(ContextKind::parse("artist"), Some(ContextKind::Artist));
    assert_eq!(ContextKind::parse("radio"), None);
}

/// Listens on one endpoint, some of them continuing earlier ones.
fn arbitrary_listens() -> impl Strategy<Value = Vec<Listen>> {
    let one = (
        0..400_000_i64,
        proptest::option::of(0..12_u8),
        0..3_i64,
        proptest::bool::ANY,
    );
    proptest::collection::vec(one, 1..12).prop_map(|rows| {
        rows.into_iter()
            .enumerate()
            .map(|(at, (played, continues, item, crashed))| {
                let n = i64::try_from(at).unwrap() + 1;
                let mut made = listen(n, u8::try_from(n).unwrap(), played);
                made.source_item = si(100 + item);
                made.continues = continues.map(|key| vec![key; 16]);
                if crashed {
                    made.end_reason = EndReason::Crash;
                }
                made
            })
            .collect()
    })
}

proptest! {
    #[test]
    fn deriving_does_not_depend_on_the_order_listens_arrive_in(
        listens in arbitrary_listens(),
        seed in 0..1000_usize,
    ) {
        let mut shuffled = listens.clone();
        let len = shuffled.len();
        for at in 0..len {
            shuffled.swap(at, (at * 7 + seed) % len);
        }
        prop_assert_eq!(plays(&listens), plays(&shuffled));
    }

    #[test]
    fn every_listen_is_in_exactly_one_play(listens in arbitrary_listens()) {
        let derived = plays(&listens);
        let mut seen: Vec<ObservationKey> = derived
            .iter()
            .flat_map(|play| play.observations.iter().map(|(observation, _)| *observation))
            .collect();
        seen.sort_unstable();
        let mut all: Vec<ObservationKey> = listens
            .iter()
            .map(|listen| listen.observation)
            .collect();
        all.sort_unstable();
        prop_assert_eq!(seen, all);
        for play in &derived {
            prop_assert_eq!(play.observations[0].1, Role::Primary);
        }
    }

    #[test]
    fn deriving_a_play_alone_gives_what_deriving_everything_gave_for_it(
        listens in arbitrary_listens(),
    ) {
        let everything = plays(&listens);
        for play in &everything {
            let own: Vec<Listen> = listens
                .iter()
                .filter(|listen| play.observations.iter().any(|(id, _)| *id == listen.observation))
                .cloned()
                .collect();
            prop_assert_eq!(plays(&own), vec![play.clone()]);
        }
    }
}

/// A scrobble of item 9, which is not bound, at `at_ms`.
fn import(observation: i64, at_ms: i64) -> Import {
    Import {
        observation: obs(observation),
        endpoint: ep(2),
        listener: lis(1),
        source_item: si(9),
        played_at_ms: at_ms,
        echo_of: Vec::new(),
        key: observation.to_be_bytes().to_vec(),
        artist: "Calla Brandt".to_owned(),
        title: "Low Tide".to_owned(),
    }
}

fn derive_all(
    listens: &[Listen],
    imports: &[Import],
    corrections: &[Correction],
    periods: &[TimeZonePeriod],
) -> Vec<Play> {
    derive(&Inputs {
        listens,
        imports,
        device_lines: &[],
        device_counters: &[],
        bindings: &bound(),
        corrections,
        zone_periods: periods,
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    })
}

#[test]
fn an_import_counts_by_its_sources_verdict_and_is_dated_in_the_listeners_zone_then() {
    // 2009-06-30 23:30 UTC: already 1 July in Helsinki, still 30 June in
    // New York.
    let at = 1_246_404_600_000;
    let periods = [
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "America/New_York".to_owned(),
            from_ms: None,
            to_ms: None,
        },
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "Europe/Helsinki".to_owned(),
            from_ms: Some(1_243_814_400_000),
            to_ms: Some(1_249_084_800_000),
        },
    ];
    let [play] = derive_all(&[], &[import(5, at)], &[], &periods)
        .try_into()
        .unwrap();
    assert!(play.counts);
    assert_eq!(play.count_basis, CountBasis::SourceVerdict);
    assert_eq!((play.outcome, play.played_ms), (Outcome::Listened, None));
    assert_eq!((play.recording, play.source_item), (None, si(9)));
    assert_eq!(play.time.clock_basis, ClockBasis::SourceUtc);
    assert_eq!(play.time.zone_name.as_deref(), Some("Europe/Helsinki"));
    assert_eq!(play.time.zone_basis, ZoneBasis::Assumed);
    assert_eq!(play.time.local.unwrap().date, 20_090_701);

    // Outside the trip, the open period holds; with none, there is no date.
    let [home] = derive_all(&[], &[import(5, at)], &[], &periods[..1])
        .try_into()
        .unwrap();
    assert_eq!(home.time.local.unwrap().date, 20_090_630);
    let [nowhere] = derive_all(&[], &[import(5, at)], &[], &[])
        .try_into()
        .unwrap();
    assert_eq!(nowhere.time.event_at_ms, Some(at));
    assert_eq!(
        (nowhere.time.local, nowhere.time.calendar_basis),
        (None, CalendarBasis::None)
    );
}

#[test]
fn our_own_scrobble_coming_back_joins_its_listen_and_counts_once() {
    let heard = listen(1, 1, 200_000);
    let mut echo = import(7, heard.started_at_ms);
    echo.echo_of = vec![obs(1)];
    let mut again = import(8, heard.started_at_ms);
    again.echo_of = vec![obs(1)];
    let plays = derive_all(
        std::slice::from_ref(&heard),
        &[again, echo.clone()],
        &[],
        &[],
    );
    assert_eq!(plays.len(), 2);
    assert_eq!(
        plays[0].observations,
        vec![(obs(1), Role::Primary), (obs(7), Role::Corroborating)]
    );
    assert_eq!(plays[0].count_basis, CountBasis::PlayRule);
    // The second echo of the same listen, which only a repeated scrobble
    // makes, is a play of its own.
    assert_eq!(plays[1].observations, vec![(obs(8), Role::Primary)]);

    // Without its listen the echo is a play of its own too.
    let alone = derive_all(&[], &[echo.clone()], &[], &[]);
    assert_eq!(alone[0].observations, vec![(obs(7), Role::Primary)]);

    // Excluding the echo excludes the play it joined.
    let exclude = Correction {
        observation: obs(20),
        verb: Verb::Exclude,
        targets: vec![obs(7)],
        window: None,
        recording: None,
    };
    let plays = derive_all(&[heard], &[echo], &[exclude], &[]);
    assert!(plays[0].excluded);
}

#[test]
fn hub_age_uses_the_whole_monotonic_clock_difference() {
    let mut heard = listen(1, 1, 1);
    heard.started_mono_ms = -1;
    heard.received.sent_mono_ms = Some(i64::MAX);
    heard.received.received_at_ms = i64::MAX;
    let (at, basis, _) = date_listen(&heard);
    assert_eq!((at, basis), (-1, ClockBasis::HubAge));
}

#[test]
fn wall_clock_dating_applies_the_largest_negative_skew() {
    let mut heard = listen(1, 1, 1);
    heard.received.sent_boot = None;
    heard.started_at_ms = -1;
    heard.received.clock_skew_ms = Some(i64::MIN);
    let (at, basis, _) = date_listen(&heard);
    assert_eq!((at, basis), (i64::MAX, ClockBasis::ServerWall));
}

#[test]
fn played_time_stays_within_the_range_of_a_play() {
    let mut first = listen(1, 1, 100);
    first.played_ms = i64::MAX;
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 100);
    second.continues = Some(first.source_key.clone());
    let [play] = plays(&[first, second]).try_into().unwrap();
    assert_eq!(play.played_ms, Some(i64::MAX));
}

#[test]
fn an_unrecognised_captured_zone_leaves_room_for_the_listeners_zone() {
    let period = TimeZonePeriod {
        listener: lis(1),
        zone_name: "Asia/Tokyo".to_owned(),
        from_ms: None,
        to_ms: None,
    };
    for name in ["", "Invented/Harbour"] {
        let mut heard = listen(1, 1, 100);
        heard.zone_name = Some(name.to_owned());
        let plays = derive_with(
            std::slice::from_ref(&heard),
            &[],
            std::slice::from_ref(&period),
        );
        assert_eq!(plays[0].time.zone_basis, ZoneBasis::Assumed);
        assert_eq!(plays[0].time.local.unwrap().hour, 6);
        assert_eq!(
            derive_with(&[heard], &[], &[])[0].time.zone_basis,
            ZoneBasis::None
        );
    }
}

#[test]
fn a_recording_correction_moves_one_observation_above_its_items_binding_and_can_be_revoked() {
    // Two scrobbles share source item 100, which is bound to recording 7.
    let mut first = import(1, T0);
    first.source_item = si(100);
    let mut second = import(2, T0 + 10 * MINUTE);
    second.source_item = si(100);

    let move_first = Correction {
        observation: obs(10),
        verb: Verb::SetRecording,
        targets: vec![obs(1)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(9),
                appearance: Some(app(90)),
            }),
        }),
    };
    let plays = derive_all(
        &[],
        &[first.clone(), second.clone()],
        std::slice::from_ref(&move_first),
        &[],
    );
    assert_eq!(plays.len(), 2);
    assert_eq!(
        (plays[0].recording, plays[0].appearance),
        (Some(rec(9)), Some(app(90)))
    );
    assert_eq!(
        (plays[1].recording, plays[1].appearance),
        (Some(rec(7)), Some(app(70)))
    );

    // A newer correction on the same observation unbinds it; revoking that
    // restores the first correction; revoking both restores the item's binding.
    let unbind_first = Correction {
        observation: obs(11),
        verb: Verb::SetRecording,
        targets: vec![obs(1)],
        window: None,
        recording: Some(RecordingOverride { binding: None }),
    };
    let plays = derive_all(
        &[],
        &[first.clone(), second.clone()],
        &[move_first.clone(), unbind_first.clone()],
        &[],
    );
    assert_eq!((plays[0].recording, plays[0].appearance), (None, None));
    assert_eq!(
        (plays[1].recording, plays[1].appearance),
        (Some(rec(7)), Some(app(70)))
    );

    let revoke_unbind = Correction {
        observation: obs(12),
        verb: Verb::Revoke,
        targets: vec![obs(11)],
        window: None,
        recording: None,
    };
    let plays = derive_all(
        &[],
        &[first.clone(), second.clone()],
        &[
            move_first.clone(),
            unbind_first.clone(),
            revoke_unbind.clone(),
        ],
        &[],
    );
    assert_eq!(
        (plays[0].recording, plays[0].appearance),
        (Some(rec(9)), Some(app(90)))
    );

    let revoke_move = Correction {
        observation: obs(13),
        verb: Verb::Revoke,
        targets: vec![obs(10)],
        window: None,
        recording: None,
    };
    let plays = derive_all(
        &[],
        &[first, second],
        &[move_first, unbind_first, revoke_unbind, revoke_move],
        &[],
    );
    assert_eq!(
        (plays[0].recording, plays[0].appearance),
        (Some(rec(7)), Some(app(70)))
    );
    assert_eq!(
        (plays[1].recording, plays[1].appearance),
        (Some(rec(7)), Some(app(70)))
    );
}

#[test]
fn a_recording_correction_by_date_range_moves_only_matching_observations() {
    let mut early = import(1, T0);
    early.source_item = si(100);
    let mut in_range = import(2, T0 + 10 * MINUTE);
    in_range.source_item = si(100);
    let mut other_item = import(3, T0 + 15 * MINUTE);
    other_item.source_item = si(101);
    let mut at_end = import(4, T0 + 20 * MINUTE);
    at_end.source_item = si(100);

    let mut bindings = bound();
    bindings.insert(
        si(101),
        Binding {
            recording: rec(8),
            appearance: Some(app(80)),
        },
    );
    let range = Correction {
        observation: obs(20),
        verb: Verb::SetRecording,
        targets: Vec::new(),
        window: Some(Window {
            endpoint: ep(2),
            from_ms: Some(T0 + 10 * MINUTE),
            to_ms: Some(T0 + 20 * MINUTE),
            source_item: Some(si(100)),
        }),
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(9),
                appearance: None,
            }),
        }),
    };
    let plays = derive(&Inputs {
        listens: &[],
        imports: &[early, in_range, other_item, at_end],
        device_lines: &[],
        device_counters: &[],
        bindings: &bindings,
        corrections: &[range],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(
        plays
            .iter()
            .map(|play| (play.recording, play.appearance))
            .collect::<Vec<_>>(),
        [
            (Some(rec(7)), Some(app(70))),
            (Some(rec(9)), None),
            (Some(rec(8)), Some(app(80))),
            (Some(rec(7)), Some(app(70))),
        ]
    );
}

#[test]
fn a_recording_correction_moves_a_listen_chain_and_its_echo() {
    let mut first = listen(1, 1, 100_000);
    first.end_reason = EndReason::Crash;
    let mut second = listen(2, 2, 100_000);
    second.continues = Some(first.source_key.clone());
    let mut echo = import(3, first.started_at_ms);
    echo.echo_of = vec![obs(1)];

    let on_chain = Correction {
        observation: obs(30),
        verb: Verb::SetRecording,
        targets: vec![obs(2)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(12),
                appearance: Some(app(120)),
            }),
        }),
    };
    let plays = derive_all(
        &[first.clone(), second.clone()],
        std::slice::from_ref(&echo),
        std::slice::from_ref(&on_chain),
        &[],
    );
    assert_eq!(plays.len(), 1);
    assert_eq!(
        (plays[0].recording, plays[0].appearance),
        (Some(rec(12)), Some(app(120)))
    );

    // A newer correction targeting the corroborating echo overrides the earlier one.
    let on_echo = Correction {
        observation: obs(31),
        verb: Verb::SetRecording,
        targets: vec![obs(3)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(15),
                appearance: None,
            }),
        }),
    };
    let plays = derive_all(&[first, second], &[echo], &[on_chain, on_echo], &[]);
    assert_eq!(plays.len(), 1);
    assert_eq!(
        (plays[0].recording, plays[0].appearance),
        (Some(rec(15)), None)
    );
}

#[test]
fn a_listeners_stream_is_offered_that_listeners_scrobbles_alone() {
    let (played, ended_at) = (221_000, T0 + 221_000);
    let stream = StreamImport {
        observation: obs(30),
        endpoint: ep(3),
        listener: lis(1),
        source_item: si(9),
        key: b"sp1:low-tide".to_vec(),
        record: ritornel_contract::SpotifyStream {
            ended_at_ms: ended_at,
            played_ms: played,
            track_uri: "spotify:track:0000000000000000000001".to_owned(),
            title: "Low Tide".to_owned(),
            artist: "Calla Brandt".to_owned(),
            album: None,
            reason_start: None,
            reason_end: Some("trackdone".to_owned()),
            shuffle: None,
            skipped: None,
            offline: None,
            offline_timestamp: None,
            incognito: None,
            platform: None,
            hardware_kind: None,
            via: None,
        },
    };
    // Scrobbled as the stream began, which tier A would join, but by
    // another listener.
    let theirs = Import {
        listener: lis(2),
        ..import(5, T0)
    };
    let derive_one = |imports: &[Import]| {
        derive(&Inputs {
            listens: &[],
            imports,
            device_lines: &[],
            device_counters: &[],
            bindings: &bound(),
            corrections: &[],
            zone_periods: &[],
            rule: PlayRule::V1,
            streams: std::slice::from_ref(&stream),
            lengths: &HashMap::new(),
        })
    };
    let plays = derive_one(std::slice::from_ref(&theirs));
    assert_eq!(plays.len(), 2);
    assert!(plays.iter().all(|play| play.joined.is_empty()));
    // The same scrobble of the stream's own listener is joined to it.
    let plays = derive_one(&[import(5, T0)]);
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].joined.len(), 1);
}

#[test]
fn equal_second_returning_echoes_pair_one_to_one_deterministically() {
    let first = listen(1, 1, 200_000);
    let mut second = listen(2, 2, 200_000);
    second.started_at_ms = first.started_at_ms + 400;
    second.ended_at_ms = second.started_at_ms + 200_000;

    // Two returning echoes that both match both equal-second deliveries:
    // they pair 1-to-1 regardless of input order, leaving two plays total.
    let mut echo_a = import(10, first.started_at_ms);
    echo_a.echo_of = vec![obs(2), obs(1)];
    let mut echo_b = import(11, first.started_at_ms);
    echo_b.echo_of = vec![obs(1), obs(2)];

    let forward = derive_all(
        &[first.clone(), second.clone()],
        &[echo_a.clone(), echo_b.clone()],
        &[],
        &[],
    );
    let reversed = derive_all(
        &[second.clone(), first.clone()],
        &[echo_b.clone(), echo_a.clone()],
        &[],
        &[],
    );
    assert_eq!(forward, reversed);
    assert_eq!(forward.len(), 2);
    assert_eq!(
        forward[0].observations,
        vec![(obs(1), Role::Primary), (obs(10), Role::Corroborating)]
    );
    assert_eq!(
        forward[1].observations,
        vec![(obs(2), Role::Primary), (obs(11), Role::Corroborating)]
    );

    // A third import in the same second exceeds the two delivered listens
    // and stands as a play of its own.
    let mut extra = import(12, first.started_at_ms);
    extra.echo_of = vec![obs(1), obs(2)];
    let three = derive_all(
        &[first.clone(), second.clone()],
        &[echo_a.clone(), echo_b.clone(), extra],
        &[],
        &[],
    );
    assert_eq!(three.len(), 3);
    assert_eq!(three[2].observations, vec![(obs(12), Role::Primary)]);

    // Asymmetric match (e.g. Last.fm corrected one delivery's title so echo_b
    // matches only listen 1 while echo_a matches both 1 and 2): augmenting
    // paths still pair both listens without dropping either to a third play.
    let mut broad = import(20, first.started_at_ms);
    broad.echo_of = vec![obs(1), obs(2)];
    let mut narrow = import(21, first.started_at_ms);
    narrow.echo_of = vec![obs(1)];
    let asymmetric = derive_all(&[first.clone(), second.clone()], &[broad, narrow], &[], &[]);
    assert_eq!(asymmetric.len(), 2);
    assert_eq!(
        asymmetric[0].observations,
        vec![(obs(1), Role::Primary), (obs(21), Role::Corroborating)]
    );
    assert_eq!(
        asymmetric[1].observations,
        vec![(obs(2), Role::Primary), (obs(20), Role::Corroborating)]
    );

    // One listen echoed on two different service endpoints receives both
    // echoes without creating a duplicate play.
    let mut from_a = import(30, first.started_at_ms);
    from_a.endpoint = ep(2);
    from_a.echo_of = vec![obs(1)];
    let mut from_b = import(31, first.started_at_ms);
    from_b.endpoint = ep(3);
    from_b.echo_of = vec![obs(1)];
    let both_accounts = derive_all(std::slice::from_ref(&first), &[from_a, from_b], &[], &[]);
    assert_eq!(both_accounts.len(), 1);
    assert_eq!(
        both_accounts[0].observations,
        vec![
            (obs(1), Role::Primary),
            (obs(30), Role::Corroborating),
            (obs(31), Role::Corroborating)
        ]
    );

    // When an excluded duplicate import (earlier observation) and an active
    // scrobble (later observation) both match the same delivered listen, the
    // active scrobble wins the echo pairing so the duplicate does not exclude
    // the listen's play.
    let mut dup = import(40, first.started_at_ms);
    dup.echo_of = vec![obs(1)];
    let mut live = import(41, first.started_at_ms);
    live.echo_of = vec![obs(1)];
    let exclude_dup = Correction {
        observation: obs(50),
        verb: Verb::Exclude,
        targets: vec![obs(40)],
        window: None,
        recording: None,
    };
    let with_dup = derive_all(&[first], &[dup, live], &[exclude_dup], &[]);
    assert_eq!(with_dup.len(), 2);
    assert_eq!(
        with_dup[0].observations,
        vec![(obs(1), Role::Primary), (obs(41), Role::Corroborating)]
    );
    assert!(!with_dup[0].excluded);
    assert_eq!(with_dup[1].observations, vec![(obs(40), Role::Primary)]);
    assert!(with_dup[1].excluded);
}

#[test]
fn a_move_and_a_local_restart_use_different_ends_of_a_listen_held_through_shutdown() {
    let mut source = listen(1, 1, 100_000);
    source.end_reason = EndReason::Shutdown;
    source.handoff_mono_ms = source.ended_mono_ms;
    source.ended_mono_ms = source.ended_mono_ms.map(|m| m + 2 * CHAIN_WINDOW_MS);
    source.ended_at_ms += 2 * CHAIN_WINDOW_MS;
    let mut next = listen(2, 2, 100_000);
    next.continues = Some(source.source_key.clone());
    next.endpoint = ep(2);
    assert_eq!(chains(&[source.clone(), next.clone()]).len(), 1);
    let delay = source.ended_at_ms - next.started_at_ms;
    let mut after_shutdown = later(&next, delay + 1_000);
    assert_eq!(chains(&[source.clone(), after_shutdown.clone()]).len(), 2);
    after_shutdown.endpoint = source.endpoint;
    assert_eq!(chains(&[source, after_shutdown]).len(), 1);
}

/// 1 June 2026, 12:00:00 UTC, as Unix seconds.
const WALL: i64 = 1_780_315_200;

/// A line of endpoint 70's log, whose file was written a day before and
/// which was read an hour after.
fn line(observation: i64) -> DeviceLine {
    DeviceLine {
        observation: obs(observation),
        endpoint: ep(70),
        listener: lis(1),
        source_item: si(100),
        ended_wall_s: Some(WALL),
        position_ms: Some(200_000),
        length_ms: Some(200_000),
        written_at_ms: (WALL - 86_400) * 1000,
        read_at_ms: (WALL + 3_600) * 1000,
        log_clock: LogClock::Local,
        read_clock: Some((WALL * 1000, WALL * 1000)),
        possible_repeat: false,
        host_zone: Some("Etc/UTC".to_owned()),
    }
}

fn derive_lines_of(lines: &[DeviceLine], periods: &[TimeZonePeriod]) -> Vec<Play> {
    derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: lines,
        device_counters: &[],
        bindings: &bound(),
        corrections: &[],
        zone_periods: periods,
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    })
}

#[test]
fn a_devices_line_is_dated_by_its_own_wall_clock_in_the_listeners_zone() {
    let utc = &derive_lines_of(&[line(1)], &[])[0];
    assert_eq!(utc.time.event_at_ms, Some(WALL * 1000 - 200_000));
    assert_eq!(utc.time.anchor, TimeAnchor::End);
    assert_eq!(utc.time.clock_basis, ClockBasis::DeviceWall);
    assert_eq!(utc.time.calendar_basis, CalendarBasis::DeviceWall);
    assert_eq!(utc.time.precision_ms, Some(DEVICE_CLOCK_TOLERANCE_MS));
    assert_eq!(
        (utc.counts, utc.outcome, utc.count_basis, utc.played_ms),
        (true, Outcome::Listened, CountBasis::DevicePosition, None)
    );
    // Five hours behind, the same wall clock is five hours later, which is
    // after a read an hour on: it is not believed.
    let chicago = [TimeZonePeriod {
        listener: lis(1),
        zone_name: "America/Chicago".to_owned(),
        from_ms: None,
        to_ms: None,
    }];
    let late = &derive_lines_of(&[line(1)], &chicago)[0];
    assert_eq!(late.time.event_at_ms, None);
    assert_eq!(
        late.time.bounds_ms,
        Some(((WALL - 86_400) * 1000, (WALL + 3_600) * 1000))
    );
    // Read later, it is, and its local start time is 11:56:40 (end minus 200 s).
    let read_later = DeviceLine {
        read_at_ms: (WALL + 6 * 3_600) * 1000,
        read_clock: Some((WALL * 1000, (WALL + 5 * 3_600) * 1000)),
        ..line(1)
    };
    let play = &derive_lines_of(&[read_later], &chicago)[0];
    assert_eq!(
        play.time.event_at_ms,
        Some((WALL + 5 * 3_600) * 1000 - 200_000)
    );
    assert_eq!(play.time.local.map(|local| local.hour), Some(11));
    assert_eq!(play.time.zone_basis, ZoneBasis::Assumed);
    assert_eq!(play.time.precision_ms, Some(DEVICE_CLOCK_TOLERANCE_MS));
    // With no zone at all, a local clock's instant is not known.
    let nowhere = DeviceLine {
        host_zone: None,
        ..line(1)
    };
    assert_eq!(derive_lines_of(&[nowhere], &[])[0].time.event_at_ms, None);
}

#[test]
fn a_utc_device_log_dates_directly_and_uses_zone_only_for_calendar_fields() {
    let chicago = [TimeZonePeriod {
        listener: lis(1),
        zone_name: "America/Chicago".to_owned(),
        from_ms: None,
        to_ms: None,
    }];
    // WALL is 2026-06-01 12:00:00 UTC -> 07:00:00 CDT, minus 200s -> 06:56:40 CDT.
    let utc_line = DeviceLine {
        log_clock: LogClock::Utc,
        read_clock: None,
        ..line(1)
    };
    let play = &derive_lines_of(std::slice::from_ref(&utc_line), &chicago)[0];
    assert_eq!(play.time.event_at_ms, Some(WALL * 1000 - 200_000));
    assert_eq!(play.time.anchor, TimeAnchor::End);
    assert_eq!(play.time.clock_basis, ClockBasis::DeviceWall);
    assert_eq!(play.time.calendar_basis, CalendarBasis::Zone);
    assert_eq!(play.time.zone_name.as_deref(), Some("America/Chicago"));
    assert_eq!(play.time.zone_basis, ZoneBasis::Assumed);
    assert_eq!(play.time.local.map(|local| local.hour), Some(6));
    assert_eq!(play.time.precision_ms, Some(DEVICE_WALL_PRECISION_MS));

    // Even with no zone at all, a UTC log still produces a dated instant.
    let zoneless = DeviceLine {
        host_zone: None,
        ..utc_line
    };
    let play = &derive_lines_of(&[zoneless], &[])[0];
    assert_eq!(play.time.event_at_ms, Some(WALL * 1000 - 200_000));
    assert_eq!(play.time.zone_name, None);
    assert_eq!(play.time.zone_basis, ZoneBasis::None);
    assert_eq!(play.time.calendar_basis, CalendarBasis::None);
    assert_eq!(play.time.local, None);
}

#[test]
fn device_start_time_clamps_position_to_length_and_checks_bounds_on_end() {
    // Position exceeding track length clamps to length; end is checked against
    // written_at_ms even if start falls slightly earlier.
    let end_ms = WALL * 1000;
    let clamped = DeviceLine {
        position_ms: Some(300_000),
        length_ms: Some(200_000),
        written_at_ms: end_ms - 50_000,
        read_at_ms: end_ms + 50_000,
        ..line(1)
    };
    let play = &derive_lines_of(&[clamped], &[])[0];
    assert_eq!(play.time.event_at_ms, Some(end_ms - 200_000));
    assert_eq!(play.time.anchor, TimeAnchor::End);

    // Checked clock skew & agreement under both local and UTC.
    let chicago = [TimeZonePeriod {
        listener: lis(1),
        zone_name: "America/Chicago".to_owned(),
        from_ms: None,
        to_ms: None,
    }];
    // Local 12:00:00 CDT == 17:00:00 UTC -> 0 ms skew against 17:00:00 UTC host.
    assert_eq!(
        device_clock_skew_ms(
            lis(1),
            LogClock::Local,
            WALL * 1000,
            (WALL + 5 * 3_600) * 1000,
            None,
            &chicago,
        ),
        Some(0)
    );
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Local,
            WALL * 1000,
            (WALL + 5 * 3_600) * 1000,
            None,
            &chicago,
        ),
        Some(true)
    );
    // Same pair interpreted as UTC is 5 hours behind -> disagrees.
    assert_eq!(
        device_clock_skew_ms(
            lis(1),
            LogClock::Utc,
            WALL * 1000,
            (WALL + 5 * 3_600) * 1000,
            None,
            &chicago,
        ),
        Some(-5 * 3_600 * 1000)
    );
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Utc,
            WALL * 1000,
            (WALL + 5 * 3_600) * 1000,
            None,
            &chicago,
        ),
        Some(false)
    );
    // Local with no zone cannot be resolved.
    assert_eq!(
        clock_agrees(lis(1), LogClock::Local, WALL * 1000, WALL * 1000, None, &[]),
        None
    );
}

#[test]
fn a_time_outside_what_the_hub_knows_makes_an_undated_play_that_still_counts() {
    for wall_s in [
        // A clock that fell back, one that never ran, and one ahead.
        Some(946_685_416),
        Some(0),
        Some(WALL + 3_601),
        Some(WALL - 86_401),
        Some(i64::MAX),
        None,
    ] {
        let play = &derive_lines_of(
            &[DeviceLine {
                ended_wall_s: wall_s,
                ..line(1)
            }],
            &[],
        )[0];
        assert_eq!(play.time.event_at_ms, None, "{wall_s:?}");
        assert_eq!(play.time.clock_basis, ClockBasis::None);
        assert_eq!(play.time.local, None);
        assert!(play.counts);
    }
    for (at, read_clock) in [
        (WALL + 3_600, None),
        (WALL - 86_400, Some((WALL * 1000 + 300_000, WALL * 1000))),
    ] {
        let play = &derive_lines_of(
            &[DeviceLine {
                ended_wall_s: Some(at),
                read_clock,
                ..line(1)
            }],
            &[],
        )[0];
        assert_eq!(play.time.event_at_ms, Some(at * 1000 - 200_000));
        assert_eq!(play.time.precision_ms, Some(DEVICE_WALL_PRECISION_MS));
    }
}

#[test]
fn a_line_is_judged_by_its_position_and_a_possible_repeat_by_nothing() {
    let of = |position_ms, length_ms, possible_repeat| {
        let plays = derive_lines_of(
            &[DeviceLine {
                position_ms,
                length_ms,
                possible_repeat,
                ..line(1)
            }],
            &[],
        );
        (plays[0].counts, plays[0].outcome)
    };
    assert_eq!(
        of(Some(100_000), Some(200_000), false),
        (true, Outcome::Listened)
    );
    assert_eq!(
        of(Some(99_999), Some(200_000), false),
        (false, Outcome::Partial)
    );
    assert_eq!(
        of(Some(20_000), Some(20_000), false),
        (false, Outcome::Partial)
    );
    assert_eq!(of(None, Some(200_000), false), (false, Outcome::Unknown));
    assert_eq!(
        of(Some(200_000), Some(200_000), true),
        (false, Outcome::Unknown)
    );
}

#[test]
fn the_same_line_in_another_log_joins_the_first_and_one_in_the_same_log_does_not() {
    let elsewhere = DeviceLine {
        endpoint: ep(71),
        ..line(2)
    };
    let plays = derive_lines_of(&[elsewhere.clone(), line(1)], &[]);
    assert_eq!(plays.len(), 1);
    assert_eq!(
        plays[0].observations,
        [(obs(1), Role::Primary), (obs(2), Role::Corroborating)]
    );
    assert_eq!(plays[0].joined, [(obs(2), Joined::Repeat)]);
    for other in [
        line(2),
        DeviceLine {
            position_ms: Some(199_999),
            ..elsewhere.clone()
        },
        DeviceLine {
            ended_wall_s: Some(WALL + 1),
            ..elsewhere.clone()
        },
        DeviceLine {
            listener: lis(2),
            ..elsewhere.clone()
        },
        // One with no time that can be trusted is compared with nothing.
        DeviceLine {
            read_at_ms: (WALL - 1) * 1000,
            ..elsewhere.clone()
        },
        DeviceLine {
            possible_repeat: true,
            ..elsewhere
        },
    ] {
        assert_eq!(derive_lines_of(&[line(1), other], &[]).len(), 2);
    }
}

#[test]
fn lines_are_alike_by_their_instant_and_joined_one_to_one() {
    // The same wall clock in two zones is two instants, hours apart.
    let in_zone = |observation, endpoint, zone: &str, wall_s| DeviceLine {
        endpoint: ep(endpoint),
        ended_wall_s: Some(wall_s),
        host_zone: Some(zone.to_owned()),
        read_at_ms: (WALL + 10 * 3_600) * 1000,
        ..line(observation)
    };
    let apart = [
        in_zone(1, 70, "Etc/UTC", WALL),
        in_zone(2, 71, "America/Chicago", WALL),
    ];
    assert_eq!(derive_lines_of(&apart, &[]).len(), 2);
    // Two wall clocks that show one instant are one play.
    let one = [
        in_zone(1, 70, "Etc/UTC", WALL),
        in_zone(2, 71, "America/Chicago", WALL - 5 * 3_600),
    ];
    assert_eq!(derive_lines_of(&one, &[]).len(), 1);
    // Two lines alike in each of two logs are two plays, each with one of
    // each, however they are interleaved.
    for order in [[70, 70, 71, 71], [70, 71, 70, 71], [70, 71, 71, 70]] {
        let lines: Vec<DeviceLine> = (1..)
            .zip(order)
            .map(|(observation, endpoint)| DeviceLine {
                endpoint: ep(endpoint),
                ..line(observation)
            })
            .collect();
        let plays = derive_lines_of(&lines, &[]);
        assert_eq!(plays.len(), 2, "{order:?}");
        assert!(plays.iter().all(|play| play.observations.len() == 2));
    }
    // A third in one log is a play of its own.
    let mut lines = vec![line(1), line(2), line(3)];
    lines.push(DeviceLine {
        endpoint: ep(71),
        ..line(4)
    });
    assert_eq!(derive_lines_of(&lines, &[]).len(), 3);
}

#[test]
fn a_window_takes_a_line_by_its_instant_and_an_undated_one_only_if_it_is_open() {
    let window = |from_ms, to_ms| {
        let correction = Correction {
            observation: obs(50),
            verb: Verb::SetRecording,
            targets: Vec::new(),
            window: Some(Window {
                endpoint: ep(70),
                from_ms,
                to_ms,
                source_item: None,
            }),
            recording: Some(RecordingOverride { binding: None }),
        };
        let chicago = DeviceLine {
            host_zone: Some("America/Chicago".to_owned()),
            read_at_ms: (WALL + 10 * 3_600) * 1000,
            ..line(1)
        };
        let undated = DeviceLine {
            ended_wall_s: Some(946_685_416),
            ..line(2)
        };
        derive(&Inputs {
            listens: &[],
            imports: &[],
            device_lines: &[chicago, undated],
            device_counters: &[],
            bindings: &bound(),
            corrections: &[correction],
            zone_periods: &[],
            rule: PlayRule::V1,
            streams: &[],
            lengths: &HashMap::new(),
        })
        .iter()
        .map(|play| play.recording.is_none())
        .collect::<Vec<_>>()
    };
    // Its wall clock says noon, and it was five in the afternoon by UTC.
    let at = |hours: i64| Some((WALL + hours * 3_600) * 1000);
    assert_eq!(window(at(-1), at(1)), [false, false]);
    assert_eq!(window(at(4), at(6)), [true, false]);
    assert_eq!(window(None, at(6)), [true, false]);
    assert_eq!(window(None, None), [true, true]);
}

#[test]
fn the_echo_of_a_scrobbled_line_joins_its_play() {
    let mut echo = import(5, WALL * 1000);
    echo.echo_of = vec![obs(1)];
    let plays = derive(&Inputs {
        listens: &[],
        imports: &[echo],
        device_lines: &[line(1)],
        device_counters: &[],
        bindings: &bound(),
        corrections: &[],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays.len(), 1);
    assert_eq!(plays[0].joined, [(obs(5), Joined::Echo)]);
}

#[test]
fn local_device_clock_respects_zone_period_boundaries_and_dst_fallback() {
    // Listener moved from Los Angeles to New York at 2026-11-15T18:00:00Z.
    // A local wall clock reading of 13:30 on 2026-11-15 is 18:30Z in New York
    // (>= 18:00Z), whereas interpreting it as LA gives 21:30Z which falls
    // outside the LA period.
    let boundary_ms = 1_794_765_600_000; // 2026-11-15T18:00:00Z
    let wall_1330_s = 1_794_749_400; // 2026-11-15T13:30:00 as wall seconds
    let periods = vec![
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "America/Los_Angeles".to_owned(),
            from_ms: None,
            to_ms: Some(boundary_ms),
        },
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "America/New_York".to_owned(),
            from_ms: Some(boundary_ms),
            to_ms: None,
        },
    ];
    let (instant_ms, zone_name) =
        device_instant(lis(1), LogClock::Local, wall_1330_s, None, &periods).unwrap();
    assert_eq!(instant_ms, boundary_ms + 30 * 60 * 1000); // 18:30Z
    assert_eq!(zone_name.as_deref(), Some("America/New_York"));

    // DST fall-back repeated hour: 2026-11-01 01:30 in America/New_York occurs
    // twice: 05:30Z (EDT, UTC-4) and 06:30Z (EST, UTC-5).
    let wall_0130_ms = 1_793_496_600_000; // 2026-11-01T01:30:00Z raw face value
    let first_0130_utc = 1_793_511_000_000; // 2026-11-01T05:30:00Z
    let second_0130_utc = 1_793_514_600_000; // 2026-11-01T06:30:00Z
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Local,
            wall_0130_ms,
            first_0130_utc,
            Some("America/New_York"),
            &[],
        ),
        Some(true),
    );
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Local,
            wall_0130_ms,
            second_0130_utc,
            Some("America/New_York"),
            &[],
        ),
        Some(true),
    );
    assert_eq!(
        device_clock_skew_ms(
            lis(1),
            LogClock::Local,
            wall_0130_ms,
            second_0130_utc + 15_000,
            Some("America/New_York"),
            &[],
        ),
        Some(-15_000),
    );

    // Fall-back period starting between the two occurrences of 01:30 must accept
    // the second occurrence (06:30Z) instead of discarding the period after
    // testing only 05:30Z.
    let fold_periods = vec![TimeZonePeriod {
        listener: lis(1),
        zone_name: "America/New_York".to_owned(),
        from_ms: Some(1_793_512_800_000), // 2026-11-01T06:00:00Z
        to_ms: None,
    }];
    let (fold_at, fold_zone) = device_instant(
        lis(1),
        LogClock::Local,
        wall_0130_ms / 1000,
        None,
        &fold_periods,
    )
    .unwrap();
    assert_eq!(fold_at, second_0130_utc);
    assert_eq!(fold_zone.as_deref(), Some("America/New_York"));

    // Spring-forward gap: 2026-03-08 02:30 does not exist in America/New_York
    // (clocks jump 01:59:59 EST -> 03:00:00 EDT at 07:00Z). Neither a host at
    // 06:30Z (01:30 EST) nor 07:30Z (03:30 EDT) may agree with a device stuck
    // showing 02:30.
    let gap_0230_ms = 1_772_937_000_000; // 2026-03-08T02:30:00Z raw face value
    let host_0130_est = 1_772_951_400_000; // 2026-03-08T06:30:00Z (01:30 EST)
    let host_0330_edt = 1_772_955_000_000; // 2026-03-08T07:30:00Z (03:30 EDT)
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Local,
            gap_0230_ms,
            host_0130_est,
            Some("America/New_York"),
            &[],
        ),
        Some(false),
    );
    assert_eq!(
        clock_agrees(
            lis(1),
            LogClock::Local,
            gap_0230_ms,
            host_0330_edt,
            Some("America/New_York"),
            &[],
        ),
        Some(false),
    );
}

#[test]
fn utc_device_line_uses_start_time_zone_and_caps_elapsed_duration() {
    // End is 2 minutes after the boundary; a 4-minute track started 2 minutes
    // before the boundary, so its calendar zone must come from the start time.
    let boundary_ms = WALL * 1000 - 120_000;
    let periods = vec![
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "America/Los_Angeles".to_owned(),
            from_ms: None,
            to_ms: Some(boundary_ms),
        },
        TimeZonePeriod {
            listener: lis(1),
            zone_name: "America/New_York".to_owned(),
            from_ms: Some(boundary_ms),
            to_ms: None,
        },
    ];
    let utc_line = DeviceLine {
        log_clock: LogClock::Utc,
        host_zone: Some("America/New_York".to_owned()),
        ..line(1)
    };
    let plays = derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: &[utc_line],
        device_counters: &[],
        bindings: &bound(),
        corrections: &[],
        zone_periods: &periods,
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays.len(), 1);
    assert_eq!(
        plays[0].time.zone_name.as_deref(),
        Some("America/Los_Angeles")
    );
    assert_eq!(plays[0].time.event_at_ms, Some(WALL * 1000 - 200_000));

    // Omitting length_ms leaves end unchanged; huge durations cap at 24 hours.
    let end = WALL * 1000;
    assert_eq!(device_start_ms(end, Some(120_000), None), end);
    assert_eq!(
        device_start_ms(end, Some(100_000_000), Some(100_000_000)),
        end - 24 * 3_600 * 1000,
    );
}

#[test]
fn device_counter_derives_undated_counted_play_with_bounds_and_corrections() {
    let counter = DeviceCounter {
        observation: obs(101),
        endpoint: ep(80),
        listener: lis(1),
        source_item: si(100),
        not_before_ms: 1_700_000_000_000,
        not_after_ms: 1_700_003_600_000,
    };
    let plays = derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: &[],
        device_counters: &[counter],
        bindings: &bound(),
        corrections: &[],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays.len(), 1);
    let play = &plays[0];
    assert_eq!(play.observations, [(obs(101), Role::Primary)]);
    assert_eq!(play.recording, Some(rec(7)));
    assert_eq!(play.appearance, Some(app(70)));
    assert_eq!(play.time.event_at_ms, None);
    assert_eq!(play.time.anchor, TimeAnchor::None);
    assert_eq!(play.time.clock_basis, ClockBasis::None);
    assert_eq!(play.time.zone_basis, ZoneBasis::None);
    assert_eq!(play.time.calendar_basis, CalendarBasis::None);
    assert_eq!(
        play.time.bounds_ms,
        Some((1_700_000_000_000, 1_700_003_600_000))
    );
    assert!(play.counts);
    assert_eq!(play.outcome, Outcome::Listened);
    assert_eq!(play.count_basis, CountBasis::SourceVerdict);
    assert!(!play.excluded);

    // Open and fully containing windows apply; partially overlapping windows do not.
    let partial_window = Correction {
        observation: obs(200),
        verb: Verb::SetRecording,
        targets: Vec::new(),
        window: Some(Window {
            endpoint: ep(80),
            from_ms: Some(1_700_000_000_001),
            to_ms: None,
            source_item: None,
        }),
        recording: Some(RecordingOverride { binding: None }),
    };
    let contained_window = Correction {
        observation: obs(203),
        verb: Verb::SetRecording,
        targets: Vec::new(),
        window: Some(Window {
            endpoint: ep(80),
            from_ms: Some(1_700_000_000_000),
            to_ms: Some(1_700_003_600_001),
            source_item: None,
        }),
        recording: Some(RecordingOverride { binding: None }),
    };
    let open_window = Correction {
        observation: obs(201),
        verb: Verb::SetRecording,
        targets: Vec::new(),
        window: Some(Window {
            endpoint: ep(80),
            from_ms: None,
            to_ms: None,
            source_item: Some(si(100)),
        }),
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(555),
                appearance: None,
            }),
        }),
    };
    let exclude = Correction {
        observation: obs(202),
        verb: Verb::Exclude,
        targets: vec![obs(101)],
        window: None,
        recording: None,
    };
    let plays = derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: &[],
        device_counters: &[counter],
        bindings: &bound(),
        corrections: &[partial_window],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays[0].recording, Some(rec(7)));

    let plays = derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: &[],
        device_counters: &[counter],
        bindings: &bound(),
        corrections: &[contained_window],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays[0].recording, None);

    let plays = derive(&Inputs {
        listens: &[],
        imports: &[],
        device_lines: &[],
        device_counters: &[counter],
        bindings: &bound(),
        corrections: &[open_window, exclude],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays[0].recording, Some(rec(555)));
    assert_eq!(plays[0].appearance, None);
    assert!(plays[0].excluded);
    assert!(plays[0].is_ours);
}

#[test]
fn derive_sets_is_ours_by_primary_observation_kind() {
    let mut lis_item = listen(1, 1, 200_000);
    lis_item.source_item = si(100);
    let mut imp = import(2, WALL * 1000);
    imp.source_item = si(100);
    let dl = line(3);
    let dc = DeviceCounter {
        observation: obs(4),
        endpoint: ep(80),
        listener: lis(1),
        source_item: si(100),
        not_before_ms: WALL * 1000 - 1_000,
        not_after_ms: WALL * 1000,
    };
    let stream = StreamImport {
        observation: obs(5),
        endpoint: ep(90),
        key: vec![5],
        listener: lis(1),
        source_item: si(100),
        record: ritornel_contract::SpotifyStream {
            ended_at_ms: WALL * 1000,
            played_ms: 200_000,
            title: "Song".into(),
            artist: "Artist".into(),
            album: None,
            track_uri: "spotify:track:1".into(),
            reason_start: None,
            reason_end: Some("trackdone".into()),
            shuffle: None,
            skipped: None,
            offline: None,
            offline_timestamp: None,
            incognito: None,
            hardware_kind: None,
            platform: None,
            via: None,
        },
    };
    let plays = derive(&Inputs {
        listens: &[lis_item],
        imports: &[imp],
        device_lines: &[dl],
        device_counters: &[dc],
        bindings: &bound(),
        corrections: &[],
        zone_periods: &[],
        rule: PlayRule::V1,
        streams: &[stream],
        lengths: &HashMap::new(),
    });
    assert_eq!(plays.len(), 5);
    assert!(plays[0].is_ours); // listen
    assert!(plays[1].is_ours); // device_log
    assert!(plays[2].is_ours); // device_counter
    assert!(!plays[3].is_ours); // stream_import
    assert!(!plays[4].is_ours); // standalone import
}

#[test]
fn scrobble_eligibility_covers_all_rules() {
    let base = ScrobbleEligibilityInput {
        is_ours: true,
        counts: true,
        excluded: false,
        evidence_class: EvidenceClass::Observed,
        has_recording: true,
        has_artist_and_title: true,
        event_at_ms: Some(WALL * 1000),
        clock_basis: ClockBasis::HubAge,
        device_scrobbles: false,
        device_clock: DeviceClockCheck::Ok,
    };
    assert_eq!(
        scrobble_eligibility(&base, ScrobbleClockScope::Trusted),
        Ok(WALL * 1000)
    );
    assert_eq!(
        scrobble_eligibility(
            &ScrobbleEligibilityInput {
                is_ours: false,
                ..base
            },
            ScrobbleClockScope::Trusted
        ),
        Err(ScrobbleIneligibleReason::NotOurs)
    );
    assert_eq!(
        scrobble_eligibility(
            &ScrobbleEligibilityInput {
                clock_basis: ClockBasis::ServerWall,
                ..base
            },
            ScrobbleClockScope::Trusted
        ),
        Err(ScrobbleIneligibleReason::UntrustedClock)
    );
    assert_eq!(
        scrobble_eligibility(
            &ScrobbleEligibilityInput {
                clock_basis: ClockBasis::ServerWall,
                ..base
            },
            ScrobbleClockScope::OrWall
        ),
        Ok(WALL * 1000)
    );
    let device_ok = ScrobbleEligibilityInput {
        clock_basis: ClockBasis::DeviceWall,
        device_scrobbles: true,
        device_clock: device_read_clock_check(
            DeviceReadClock {
                listener: lis(1),
                log_clock: LogClock::Utc,
                read_clock: Some((WALL * 1000, WALL * 1000)),
                host_zone: None,
            },
            &[],
        ),
        ..base
    };
    assert_eq!(
        scrobble_eligibility(&device_ok, ScrobbleClockScope::Trusted),
        Ok(WALL * 1000)
    );
    let wrong_clock = device_read_clock_check(
        DeviceReadClock {
            listener: lis(1),
            log_clock: LogClock::Utc,
            read_clock: Some((WALL * 1000 + 3_600_000, WALL * 1000)),
            host_zone: None,
        },
        &[],
    );
    assert_eq!(wrong_clock, DeviceClockCheck::Wrong);
    assert_eq!(
        scrobble_eligibility(
            &ScrobbleEligibilityInput {
                device_clock: wrong_clock,
                ..device_ok
            },
            ScrobbleClockScope::Trusted
        ),
        Err(ScrobbleIneligibleReason::DeviceClockWrong)
    );
}

#[test]
fn device_delivery_verdict_covers_all_rules() {
    use ritornel_contract::{DeviceDelivery, DeviceNotSent};

    assert_eq!(
        device_delivery_verdict(&DeviceDeliveryInput {
            state: None,
            matched: true,
            has_artist_and_title: true,
            at_ms: Some(WALL * 1000),
            clock_check: DeviceClockCheck::Uncheckable,
            scrobbles: true,
            sending_from_ms: Some(WALL * 1000 - 1_000),
            excluded: false,
            now_ms: WALL * 1000 + 1_000,
            send_within_ms: 13 * 86_400_000,
        }),
        DeviceDelivery::NotSent {
            why: DeviceNotSent::Undated,
        }
    );
    assert_eq!(
        device_delivery_verdict(&DeviceDeliveryInput {
            state: None,
            matched: true,
            has_artist_and_title: false,
            at_ms: Some(WALL * 1000),
            clock_check: DeviceClockCheck::Ok,
            scrobbles: true,
            sending_from_ms: Some(WALL * 1000 - 1_000),
            excluded: false,
            now_ms: WALL * 1000 + 1_000,
            send_within_ms: 13 * 86_400_000,
        }),
        DeviceDelivery::NotSent {
            why: DeviceNotSent::Unmatched,
        }
    );
    assert_eq!(
        device_delivery_verdict(&DeviceDeliveryInput {
            state: Some("pending"),
            matched: true,
            has_artist_and_title: true,
            at_ms: Some(WALL * 1000),
            clock_check: DeviceClockCheck::Ok,
            scrobbles: true,
            sending_from_ms: Some(WALL * 1000 - 1_000),
            excluded: true,
            now_ms: WALL * 1000 + 1_000,
            send_within_ms: 13 * 86_400_000,
        }),
        DeviceDelivery::Withdrawn
    );
}

#[test]
fn undated_counter_set_recording_window_requires_bounds_inside() {
    let counter = DeviceCounter {
        observation: obs(1),
        endpoint: ep(1),
        listener: lis(1),
        source_item: si(1),
        not_before_ms: 10_000,
        not_after_ms: 20_000,
    };
    let bindings = HashMap::from([(
        si(1),
        Binding {
            recording: rec(1),
            appearance: None,
        },
    )]);
    let inputs_with = |from_ms, to_ms| {
        vec![Correction {
            observation: obs(2),
            verb: Verb::SetRecording,
            targets: Vec::new(),
            window: Some(Window {
                endpoint: ep(1),
                from_ms,
                to_ms,
                source_item: Some(si(1)),
            }),
            recording: Some(RecordingOverride {
                binding: Some(Binding {
                    recording: rec(9),
                    appearance: None,
                }),
            }),
        }]
    };

    // Open-ended and strictly containing bounds both match.
    for (from_ms, to_ms, expect) in [
        (None, None, rec(9)),
        (Some(10_000), Some(20_001), rec(9)),
        // Partially overlapping (`not_after_ms == to_ms` is outside `[from, to)`).
        (Some(10_000), Some(20_000), rec(1)),
        (Some(10_001), Some(30_000), rec(1)),
    ] {
        let corrs = inputs_with(from_ms, to_ms);
        let plays = derive(&Inputs {
            listens: &[],
            imports: &[],
            device_lines: &[],
            device_counters: &[counter],
            bindings: &bindings,
            corrections: &corrs,
            zone_periods: &[],
            rule: PlayRule::CURRENT,
            streams: &[],
            lengths: &HashMap::new(),
        });
        assert_eq!(plays.len(), 1);
        assert_eq!(plays[0].recording, Some(expect));
    }
}

#[test]
fn play_binding_stale_catches_placement_split_with_pinned_repeat() {
    let corrs = vec![Correction {
        observation: obs(10),
        verb: Verb::SetRecording,
        targets: vec![obs(2)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            }),
        }),
    }];
    let overrides = RecordingOverrides::build(&corrs);
    let stored = Some(Binding {
        recording: rec(1),
        appearance: Some(app(1)),
    });
    let members = [
        StoredPlayMember {
            observation: obs(1),
            endpoint: ep(1),
            source_item: Some(si(1)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: true,
            device_log: true,
            joined_repeat: false,
        },
        StoredPlayMember {
            observation: obs(2),
            endpoint: ep(2),
            source_item: Some(si(2)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: false,
            device_log: true,
            joined_repeat: true,
        },
    ];
    // When primary moves from `rec(1)` to `rec(2)`, even though repeat `obs(2)`
    // is pinned to `rec(1)`, the play must be marked stale so it splits.
    let moved_bindings = HashMap::from([
        (
            si(1),
            Binding {
                recording: rec(2),
                appearance: Some(app(2)),
            },
        ),
        (
            si(2),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
    ]);
    assert!(play_binding_stale(
        stored,
        Some(si(1)),
        &members,
        &overrides,
        |item| moved_bindings.get(&item).copied(),
    ));
}

#[test]
fn play_binding_stale_catches_moved_primary_with_pinned_echo_on_repeat() {
    let corrs = vec![Correction {
        observation: obs(10),
        verb: Verb::SetRecording,
        targets: vec![obs(3)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            }),
        }),
    }];
    let overrides = RecordingOverrides::build(&corrs);
    let stored = Some(Binding {
        recording: rec(1),
        appearance: Some(app(1)),
    });
    let members = [
        StoredPlayMember {
            observation: obs(1),
            endpoint: ep(1),
            source_item: Some(si(1)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: true,
            device_log: true,
            joined_repeat: false,
        },
        StoredPlayMember {
            observation: obs(2),
            endpoint: ep(2),
            source_item: Some(si(2)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: false,
            device_log: true,
            joined_repeat: true,
        },
        StoredPlayMember {
            observation: obs(3),
            endpoint: ep(3),
            source_item: Some(si(3)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: false,
            device_log: false,
            joined_repeat: false,
        },
    ];
    // Primary moved to `rec(2)` while repeat + pinned echo stayed on `rec(1)`:
    // full rebuild splits them before applying echo, so incremental check must
    // mark this play stale.
    let bindings = HashMap::from([
        (
            si(1),
            Binding {
                recording: rec(2),
                appearance: Some(app(2)),
            },
        ),
        (
            si(2),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
        (
            si(3),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
    ]);
    assert!(play_binding_stale(
        stored,
        Some(si(1)),
        &members,
        &overrides,
        |item| bindings.get(&item).copied(),
    ));
}

#[test]
fn play_binding_stale_keeps_device_log_with_repeat_and_newer_echo_override() {
    let corrs = vec![Correction {
        observation: obs(10),
        verb: Verb::SetRecording,
        targets: vec![obs(3)],
        window: None,
        recording: Some(RecordingOverride {
            binding: Some(Binding {
                recording: rec(9),
                appearance: Some(app(9)),
            }),
        }),
    }];
    let overrides = RecordingOverrides::build(&corrs);
    let stored = Some(Binding {
        recording: rec(9),
        appearance: Some(app(9)),
    });
    let members = [
        StoredPlayMember {
            observation: obs(1),
            endpoint: ep(1),
            source_item: Some(si(1)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: true,
            device_log: true,
            joined_repeat: false,
        },
        StoredPlayMember {
            observation: obs(2),
            endpoint: ep(2),
            source_item: Some(si(2)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: false,
            device_log: true,
            joined_repeat: true,
        },
        StoredPlayMember {
            observation: obs(3),
            endpoint: ep(3),
            source_item: Some(si(3)),
            window_time: ObservationWindowTime::At(Some(100)),
            primary: false,
            device_log: false,
            joined_repeat: false,
        },
    ];
    let bindings = HashMap::from([
        (
            si(1),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
        (
            si(2),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
        (
            si(3),
            Binding {
                recording: rec(1),
                appearance: Some(app(1)),
            },
        ),
    ]);
    assert!(!play_binding_stale(
        stored,
        Some(si(1)),
        &members,
        &overrides,
        |item| bindings.get(&item).copied(),
    ));
}

#[test]
fn classify_play_splits_uncounted_undated_future_and_dated() {
    let now = 1_700_000_000_000;
    assert_eq!(
        classify_play(false, false, Some(now - 1), Some(20231114), now),
        PlayDisposition::Uncounted
    );
    assert_eq!(
        classify_play(true, true, Some(now - 1), Some(20231114), now),
        PlayDisposition::Uncounted
    );
    assert_eq!(
        classify_play(true, false, None, Some(20231114), now),
        PlayDisposition::Undated
    );
    assert_eq!(
        classify_play(true, false, Some(now - 1), None, now),
        PlayDisposition::Undated
    );
    assert_eq!(
        classify_play(true, false, Some(now + 1), Some(20231114), now),
        PlayDisposition::Undated
    );
    assert_eq!(
        classify_play(true, false, Some(now), Some(20231114), now),
        PlayDisposition::Dated {
            at_ms: now,
            local_date: 20231114,
        }
    );
}

#[test]
fn starts_session_uses_played_ms_then_duration_then_start_and_crosses_midnight() {
    let m = 60_000;
    // 2026-08-03 23:55:00 UTC
    let t0 = 1_785_801_300_000;
    // First play always starts a session.
    let first = SessionPlay {
        started_at_ms: Some(t0),
        played_ms: Some(4 * m),
        duration_ms: Some(5 * m),
    };
    assert!(starts_session(None, first));

    // Gap from end (23:59) to 00:28:59.999 is < 30 min -> same session across midnight.
    let next_same = SessionPlay {
        started_at_ms: Some(t0 + 4 * m + SESSION_GAP_MS - 1),
        played_ms: Some(3 * m),
        duration_ms: None,
    };
    assert!(!starts_session(Some(first), next_same));

    // Exact 30-minute gap from end opens a new session.
    let next_new = SessionPlay {
        started_at_ms: Some(t0 + 4 * m + SESSION_GAP_MS),
        played_ms: Some(3 * m),
        duration_ms: None,
    };
    assert!(starts_session(Some(first), next_new));

    // Zero played_ms stays at start (does not fall back to duration_ms).
    let instant_skip = SessionPlay {
        started_at_ms: Some(t0),
        played_ms: Some(0),
        duration_ms: Some(10 * m),
    };
    assert!(starts_session(
        Some(instant_skip),
        SessionPlay {
            started_at_ms: Some(t0 + SESSION_GAP_MS),
            played_ms: None,
            duration_ms: None,
        }
    ));

    // Fallback to duration_ms when played_ms is absent (long track).
    let long_track = SessionPlay {
        started_at_ms: Some(t0),
        played_ms: None,
        duration_ms: Some(10 * m),
    };
    assert!(!starts_session(
        Some(long_track),
        SessionPlay {
            started_at_ms: Some(t0 + 39 * m),
            played_ms: None,
            duration_ms: None,
        }
    ));
    assert!(starts_session(
        Some(long_track),
        SessionPlay {
            started_at_ms: Some(t0 + 40 * m),
            played_ms: None,
            duration_ms: None,
        }
    ));

    // Start-to-start fallback when neither played_ms nor duration_ms is known.
    let scrobble = SessionPlay {
        started_at_ms: Some(t0),
        played_ms: None,
        duration_ms: None,
    };
    assert!(!starts_session(
        Some(scrobble),
        SessionPlay {
            started_at_ms: Some(t0 + SESSION_GAP_MS - 1),
            played_ms: None,
            duration_ms: None,
        }
    ));
    assert!(starts_session(
        Some(scrobble),
        SessionPlay {
            started_at_ms: Some(t0 + SESSION_GAP_MS),
            played_ms: None,
            duration_ms: None,
        }
    ));

    // Overlapping plays stay in the same session; undated plays start a session.
    assert!(!starts_session(
        Some(first),
        SessionPlay {
            started_at_ms: Some(t0 + m),
            played_ms: None,
            duration_ms: None,
        }
    ));
    assert!(starts_session(
        Some(first),
        SessionPlay {
            started_at_ms: None,
            played_ms: None,
            duration_ms: None,
        }
    ));
}

#[test]
fn when_filter_matches_weekdays_and_wraparound_hours() {
    let weekend_evening = WhenFilter {
        weekday_mask: (1 << 0) | (1 << 6),
        hours: Some((18, 23)),
    };
    assert!(weekend_evening.matches(Some(6), Some(18)));
    assert!(weekend_evening.matches(Some(0), Some(23)));
    assert!(!weekend_evening.matches(Some(5), Some(20)));
    assert!(!weekend_evening.matches(Some(6), Some(17)));
    assert!(!weekend_evening.matches(None, Some(20)));
    assert!(!weekend_evening.matches(Some(6), None));

    let late_night = WhenFilter {
        weekday_mask: 0,
        hours: Some((22, 3)),
    };
    for h in [22, 23, 0, 1, 2, 3] {
        assert!(late_night.matches(Some(2), Some(h)), "hour {h}");
    }
    for h in [4, 12, 21] {
        assert!(!late_night.matches(Some(2), Some(h)), "hour {h}");
    }
}
