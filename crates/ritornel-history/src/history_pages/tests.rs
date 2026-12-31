use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use ritornel_contract::Phrase;
use ritornel_store::{SystemClock, migrate};
use rusqlite::trace::{TraceEvent, TraceEventCodes};
use rusqlite::{Connection, StatementStatus};

use super::{Facts, Today, began, sentence, span};

const NOW: i64 = 1_794_744_000_000;
const DAY: i64 = 86_400_000;
/// 15 November 2026, near enough to the invented libraries' now.
const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

/// A play `days` before [`TODAY`], on the local date `date`.
fn play(facts: &mut Facts, days: i64, date: i64) {
    facts.add(Some(NOW - days * DAY), Some(date), None, TODAY);
}

/// The sentence as text, with what is set apart in asterisks.
fn said(phrases: &[Phrase]) -> String {
    phrases
        .iter()
        .map(|phrase| {
            if phrase.strong {
                format!("*{}*", phrase.text)
            } else {
                phrase.text.clone()
            }
        })
        .collect()
}

#[test]
fn nothing_is_said_of_nothing_and_little_of_plays_with_no_day() {
    assert!(sentence(&Facts::default(), Some(NOW), TODAY).is_empty());
    let mut facts = Facts::default();
    for _ in 0..3 {
        facts.add(None, None, None, TODAY);
    }
    assert_eq!(said(&sentence(&facts, None, TODAY)), "Played *3 times*.");
}

#[test]
fn a_sentence_says_since_when_and_then_the_first_thing_that_is_true() {
    // Played this past year: how much.
    let mut facts = Facts::default();
    play(&mut facts, 3_000, 20180610);
    play(&mut facts, 40, 20261006);
    play(&mut facts, 10, 20261105);
    assert_eq!(
        said(&sentence(&facts, Some(NOW - 6_000 * DAY), TODAY)),
        "With you since *June 2018*. *2 plays* in the last year."
    );

    // Found in the history's first weeks.
    assert_eq!(
        said(&sentence(&facts, Some(NOW - 3_010 * DAY), TODAY)),
        "With you since your first weeks, *June 2018*. *2 plays* in the last year."
    );

    // Not played for two years: since when.
    let mut gone = Facts::default();
    play(&mut gone, 4_000, 20151201);
    play(&mut gone, 900, 20240530);
    assert_eq!(
        said(&sentence(&gone, Some(NOW - 6_000 * DAY), TODAY)),
        "With you since *December 2015*. Not played since *May 2024*."
    );

    // Played mostly in one year that is over, and in more than one.
    let mut mostly = Facts::default();
    for _ in 0..8 {
        play(&mut mostly, 2_000, 20210504);
    }
    for _ in 0..4 {
        play(&mut mostly, 400, 20251011);
    }
    assert_eq!(
        said(&sentence(&mostly, Some(NOW - 6_000 * DAY), TODAY)),
        "With you since *May 2021*, and most of all in *2021*."
    );

    // Neither: when last.
    let mut quiet = Facts::default();
    play(&mut quiet, 1_000, 20240219);
    play(&mut quiet, 500, 20250703);
    assert_eq!(
        said(&sentence(&quiet, Some(NOW - 6_000 * DAY), TODAY)),
        "With you since *February 2024*. Last played in *July 2025*."
    );
}

#[test]
fn a_year_is_most_of_all_only_when_it_is_past_and_holds_two_in_five() {
    // Most of it this year: not said, as the year is not over.
    let mut now = Facts::default();
    for _ in 0..12 {
        play(&mut now, 30, 20261016);
    }
    play(&mut now, 800, 20240808);
    assert!(
        said(&sentence(&now, Some(NOW - 6_000 * DAY), TODAY))
            .ends_with("*12 plays* in the last year.")
    );

    // Fewer than ten plays in all: too few to have a year of them.
    let mut few = Facts::default();
    for _ in 0..6 {
        play(&mut few, 2_000, 20210504);
    }
    play(&mut few, 300, 20260119);
    assert!(said(&sentence(&few, Some(NOW - 6_000 * DAY), TODAY)).ends_with("in the last year."));

    // Spread over five years: none holds two in five.
    let mut spread = Facts::default();
    for (year, days) in [
        (2020, 2_200),
        (2021, 1_800),
        (2022, 1_400),
        (2023, 1_000),
        (2024, 700),
    ] {
        for _ in 0..3 {
            play(&mut spread, days, year * 10_000 + 501);
        }
    }
    play(&mut spread, 200, 20260429);
    assert!(
        said(&sentence(&spread, Some(NOW - 6_000 * DAY), TODAY))
            .ends_with("*1 play* in the last year.")
    );
}

#[test]
fn a_large_count_is_grouped_in_thousands() {
    let mut facts = Facts::default();
    play(&mut facts, 4_000, 20150801);
    for _ in 0..1_234 {
        play(&mut facts, 100, 20260807);
    }
    assert!(said(&sentence(&facts, Some(NOW - 6_000 * DAY), TODAY)).contains("*1,234 plays*"));
}

#[test]
fn the_first_and_last_months_are_those_of_the_first_and_last_plays_dated_or_not() {
    let since = Some(NOW - 6_000 * DAY);
    // A dated play in 2023, and one five days ago whose source gave no
    // zone, so it has an instant and no local date.
    let mut recent = Facts::default();
    play(&mut recent, 1_250, 20230619);
    recent.add(Some(NOW - 5 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&recent, since, TODAY)),
        "With you since *June 2023*. *1 play* in the last year."
    );

    // Over two years ago, after the last dated play: the month of its
    // instant in UTC.
    let mut gone = Facts::default();
    play(&mut gone, 3_000, 20180610);
    gone.add(Some(NOW - 1_000 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&gone, since, TODAY)),
        "With you since *June 2018*. Not played since *February 2024*."
    );

    // Most of all in one year, unless the undated plays might outdo it.
    let mut mostly = Facts::default();
    for _ in 0..8 {
        play(&mut mostly, 2_000, 20210504);
    }
    for _ in 0..4 {
        play(&mut mostly, 400, 20251011);
    }
    assert!(said(&sentence(&mostly, since, TODAY)).ends_with("most of all in *2021*."));
    for _ in 0..8 {
        mostly.add(Some(NOW - 3_000 * DAY), None, None, TODAY);
    }
    assert!(!said(&sentence(&mostly, since, TODAY)).contains("most of all"));

    // Between one and two years ago: so it is here.
    let mut quiet = Facts::default();
    play(&mut quiet, 1_000, 20240219);
    quiet.add(Some(NOW - 500 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&quiet, since, TODAY)),
        "With you since *February 2024*. Last played in *July 2025*."
    );

    // An undated play years before the first dated one: its month, not
    // the dated one's.
    let mut before = Facts::default();
    play(&mut before, 900, 20240530);
    before.add(Some(NOW - 2_000 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&before, since, TODAY)),
        "With you since *May 2021*. Not played since *May 2024*."
    );

    // No play with a local date at all.
    let mut none = Facts::default();
    none.add(Some(NOW - 500 * DAY), None, None, TODAY);
    none.add(Some(NOW - 2_000 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&none, since, TODAY)),
        "With you since *May 2021*. Last played in *July 2025*."
    );
}

#[test]
fn a_play_dated_after_now_is_counted_and_never_said_as_past() {
    let since = Some(NOW - 6_000 * DAY);
    // Dated next year by a clock that was wrong: the last play said is
    // the one before now.
    let mut ahead = Facts::default();
    play(&mut ahead, 1_000, 20240219);
    play(&mut ahead, 500, 20250703);
    play(&mut ahead, -300, 20270911);
    assert_eq!(ahead.plays, 3);
    assert_eq!(ahead.last, Some((NOW - 500 * DAY, Some(20250703))));
    // Nor is it in a year.
    assert_eq!(ahead.years, [(2024, 1), (2025, 1)].into());
    assert_eq!(
        said(&sentence(&ahead, since, TODAY)),
        "With you since *February 2024*. Last played in *July 2025*."
    );

    // Not played for two years but for one dated ahead: still not played
    // since then.
    let mut gone = Facts::default();
    play(&mut gone, 4_000, 20151201);
    play(&mut gone, 900, 20240530);
    gone.add(Some(NOW + 40 * DAY), None, None, TODAY);
    assert_eq!(
        said(&sentence(&gone, since, TODAY)),
        "With you since *December 2015*. Not played since *May 2024*."
    );

    // Every play dated ahead: how many, and no month.
    let mut only = Facts::default();
    play(&mut only, -30, 20261215);
    play(&mut only, -60, 20270114);
    assert_eq!((only.first, only.last), (None, None));
    assert_eq!(said(&sentence(&only, since, TODAY)), "Played *2 times*.");

    // A play at this very instant is not ahead.
    let mut now = Facts::default();
    play(&mut now, 0, 20261115);
    assert_eq!(
        said(&sentence(&now, since, TODAY)),
        "With you since *November 2026*. *1 play* in the last year."
    );
}

#[test]
fn a_months_day_with_no_local_date_is_its_day_in_utc() {
    // 23:30 UTC on 31 January 2024.
    let at = 1_706_743_800_000;
    assert_eq!(super::month_of((at, None)), "January 2024");
    // Heard where it was already February, the local date says so.
    assert_eq!(super::month_of((at, Some(20240201))), "February 2024");
}

#[test]
fn of_plays_at_the_same_instant_one_with_a_local_date_is_first_and_last() {
    let at = 1_706_743_800_000;
    for dated_first in [true, false] {
        let mut facts = Facts::default();
        let mut add = |date| facts.add(Some(at), date, None, TODAY);
        if dated_first {
            add(Some(20240201));
            add(None);
        } else {
            add(None);
            add(Some(20240201));
        }
        let played = (at, Some(20240201));
        assert_eq!((facts.first, facts.last), (Some(played), Some(played)));
    }
}

#[test]
fn a_records_plays_count_its_undated_ones_and_only_dated_ones_have_a_year() {
    let mut facts = Facts::default();
    for _ in 0..3 {
        facts.add(Some(NOW - 5 * DAY), None, Some(7), TODAY);
    }
    facts.add(Some(NOW - 900 * DAY), Some(20240530), Some(7), TODAY);
    facts.add(None, None, Some(8), TODAY);
    // Dated after now: counted, and in no year, so never its peak.
    for _ in 0..2 {
        facts.add(Some(NOW + 300 * DAY), Some(20270911), Some(7), TODAY);
    }
    let seven = &facts.records[&7];
    assert_eq!(seven.plays, 6);
    assert_eq!(seven.years, [(2024, 1)].into());
    let eight = &facts.records[&8];
    assert_eq!((eight.plays, eight.years.len()), (1, 0));
}

/// The years of a history of `undated` plays that were imported and then `dated` ones,
/// a play an hour up to now with every fifth left out, and the steps SQLite takes to find
/// them and its first play.
fn span_of(undated: i64, dated: i64) -> (Option<(i32, i32)>, u32) {
    let mut conn = Connection::open_in_memory().unwrap();
    migrate::run(&mut conn, migrate::LIBRARY, &SystemClock).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA foreign_keys = OFF;
         WITH RECURSIVE n(back) AS
           (SELECT 1 UNION ALL SELECT back + 1 FROM n WHERE back < {undated} + {dated})
         INSERT INTO play_event (public_uuid, listener_id, event_at_ms, local_date_ymd,
                                 excluded, time_anchor, clock_basis, zone_basis, calendar_basis,
                                 evidence_class, outcome, counts, count_basis, play_rule_version,
                                 grouper_version, is_ours, rev)
         SELECT randomblob(16), 1, {NOW} - back * 3600000, iif(back <= {dated}, 20251231, NULL),
                back % 5 = 2, 'start', 'source_utc', 'none', 'none', 'observed', 'listened', 1,
                'source_verdict', 2, 7, 0, 1
         FROM n;
         ANALYZE"
    ))
    .unwrap();
    let steps = Arc::new(AtomicU32::new(0));
    let counted = Arc::clone(&steps);
    let profile = move |event: TraceEvent<'_>| {
        if let TraceEvent::Profile(statement, _) = event {
            let taken = statement.get_status(StatementStatus::VmStep);
            counted.fetch_add(taken.cast_unsigned(), Ordering::Relaxed);
        }
    };
    conn.trace_v2(TraceEventCodes::SQLITE_TRACE_PROFILE, Some(profile))
        .unwrap();
    let first = NOW - (undated + dated) * 3_600_000;
    assert_eq!(began(&conn, 1).unwrap(), Some(first));
    let years = span(&conn, 1, TODAY).unwrap();
    let years = years.map(|years| (years.from_year, years.to_year));
    (years, steps.load(Ordering::Relaxed))
}

#[test]
fn first_and_last_day_are_found_without_going_through_the_plays() {
    for (undated, dated) in [(20_000, 0), (20_000, 1), (20_000, 100), (200, 20_000)] {
        let (years, steps) = span_of(undated, dated);
        assert_eq!(years, (dated > 0).then_some((2025, 2026)));
        assert!(
            steps < 200,
            "{undated} undated, {dated} dated: {steps} steps"
        );
    }
}
