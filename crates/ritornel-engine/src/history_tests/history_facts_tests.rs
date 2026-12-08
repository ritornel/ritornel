use ritornel_contract::{AlbumRef, Fact, FactKind};

use crate::Today;
use crate::invent::testing::{NOW, library_drawing, tamper};
use crate::invent::{PlaysPlan, invent_plays};
use crate::{Id, LibraryStore};

const DAY: i64 = 86_400_000;
const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

fn said(fact: &Fact) -> (String, String) {
    let head = fact
        .head
        .iter()
        .map(|phrase| {
            if phrase.strong {
                format!("*{}*", phrase.text)
            } else {
                phrase.text.clone()
            }
        })
        .collect();
    (head, fact.more.clone().unwrap_or_default())
}

fn of(facts: &[Fact], kind: FactKind) -> Option<(String, String)> {
    facts.iter().find(|fact| fact.kind == kind).map(said)
}

/// The record played most, and an appearance on it that was played.
fn favourite(store: &LibraryStore) -> (Id, Id) {
    store
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT rg.public_uuid, ta.public_uuid FROM play_event pe
                 JOIN track ta ON ta.id = pe.track_id
                 JOIN release rel ON rel.id = ta.release_id
                 JOIN release_group rg ON rg.id = rel.release_group_id
                 WHERE pe.counts = 1
                 GROUP BY rg.id ORDER BY count(*) DESC LIMIT 1",
                [],
                |row| Ok((Id::from_bytes(row.get(0)?), Id::from_bytes(row.get(1)?))),
            )?)
        })
        .unwrap()
}

#[test]
fn lean_back_counts_a_record_as_its_page_does() {
    let invented = library_drawing(40);
    let store = &invented.store;
    let listener = store.history().default_listener().unwrap().unwrap();
    // Before any plays, a song has nothing to say.
    let any: Id = store
        .read(|connection| {
            Ok(
                connection.query_row("SELECT public_uuid FROM track LIMIT 1", [], |row| {
                    Ok(Id::from_bytes(row.get(0)?))
                })?,
            )
        })
        .unwrap();
    let quiet = store
        .history()
        .track_history(listener, any, TODAY)
        .unwrap()
        .unwrap();
    assert!(quiet.facts.is_empty());

    let plan = PlaysPlan {
        plays: 4_000,
        seed: 3,
        now_ms: NOW,
        years: 12,
        zone_name: "Europe/London".to_owned(),
    };
    invent_plays(store, &plan, |_, _| {}).unwrap();
    let (group, appearance) = favourite(store);
    let history = store
        .history()
        .track_history(listener, appearance, TODAY)
        .unwrap()
        .unwrap();
    let page = store
        .history()
        .album_history(listener, AlbumRef::ReleaseGroup { id: group.into() }, TODAY)
        .unwrap()
        .unwrap();
    // When it was first heard, and how often since, are its page's.
    let (_, more) = of(&history.facts, FactKind::FirstHeard).unwrap();
    let first: Vec<u32> = page
        .first_played_date
        .as_deref()
        .unwrap()
        .split('-')
        .map(|part| part.parse().unwrap())
        .collect();
    assert!(more.starts_with(&format!("{} ", first[2])), "{more}");
    assert!(more.contains(&format!(" {}. ", first[0])), "{more}");
    let plays = page.plays.to_string();
    let plays = if plays.len() > 3 {
        format!(
            "{},{}",
            &plays[..plays.len() - 3],
            &plays[plays.len() - 3..]
        )
    } else {
        plays
    };
    assert!(more.ends_with(&format!(" {plays} plays since.")), "{more}");
    // Its song played most says how often.
    let (_, most) = of(&history.facts, FactKind::PlayedMost).unwrap();
    assert!(most.ends_with(" times."), "{most}");

    let nobody = Id::from_bytes([0x99; 16]);
    assert_eq!(
        store
            .history()
            .track_history(listener, nobody, TODAY)
            .unwrap(),
        None
    );
}

#[test]
fn a_songs_last_time_is_the_day_of_its_latest_play() {
    let invented = library_drawing(40);
    let store = &invented.store;
    let listener = store.history().default_listener().unwrap().unwrap();
    let plan = PlaysPlan {
        plays: 4_000,
        seed: 3,
        now_ms: NOW,
        years: 12,
        zone_name: "Europe/London".to_owned(),
    };
    invent_plays(store, &plan, |_, _| {}).unwrap();
    let (_, appearance) = favourite(store);
    let hex: String = appearance
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    let nth_play = |offset: u32| {
        format!(
            "(SELECT pe.id FROM play_event pe
              JOIN track ta ON ta.public_uuid = x'{hex}'
              LEFT JOIN entity_successor sta ON sta.entity_id = ta.id
              JOIN track cta ON cta.id = coalesce(sta.successor_id, ta.id)
              LEFT JOIN entity_successor sr ON sr.entity_id = cta.recording_id
              WHERE pe.recording_id = coalesce(sr.successor_id, cta.recording_id)
                AND pe.counts = 1 AND pe.excluded = 0
              ORDER BY pe.id LIMIT 1 OFFSET {offset})"
        )
    };
    let last_time = || {
        let history = store
            .history()
            .track_history(listener, appearance, TODAY)
            .unwrap()
            .unwrap();
        of(&history.facts, FactKind::RecordingPlays).unwrap().1
    };
    // Its two latest plays: at 00:30 on 16 November in Kiritimati (UTC+14),
    // and an hour and a half later at 01:59 on the 15th in Honolulu
    // (UTC−10). The later is today's, though the earlier has the later date.
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = {}, local_date_ymd = 20261116 WHERE id = {};
             UPDATE play_event SET event_at_ms = {}, local_date_ymd = 20261115 WHERE id = {};",
            NOW - 90 * 60_000,
            nth_play(0),
            NOW - 60_000,
            nth_play(1),
        ),
    );
    assert_eq!(last_time(), "The last time was earlier today.");
    // A play dated next month, by a clock that was wrong, is not the last.
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = {}, local_date_ymd = 20261225 WHERE id = {}",
            NOW + 40 * DAY,
            nth_play(2)
        ),
    );
    assert_eq!(last_time(), "The last time was earlier today.");
    // With no local date, the day of the latest play is not known, but
    // its month is that of its instant in UTC.
    tamper(
        store,
        &format!(
            "UPDATE play_event SET local_date_ymd = NULL WHERE id = {}",
            nth_play(1)
        ),
    );
    assert_eq!(last_time(), "The last time was in November 2026.");
    // Every play dated next month: still counted, and when the last was is
    // not said.
    let song = format!(
        "recording_id = (SELECT recording_id FROM play_event WHERE id = {})",
        nth_play(0)
    );
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = {} WHERE {song}",
            NOW + 40 * DAY
        ),
    );
    let history = store
        .history()
        .track_history(listener, appearance, TODAY)
        .unwrap()
        .unwrap();
    let (head, more) = of(&history.facts, FactKind::RecordingPlays).unwrap();
    assert!(head.starts_with("You have played this song *") && more.is_empty());
    // With no instants, its plays are still counted, and when the last
    // was is not said.
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = NULL
             WHERE recording_id = (SELECT recording_id FROM play_event WHERE id = {})",
            nth_play(0)
        ),
    );
    let history = store
        .history()
        .track_history(listener, appearance, TODAY)
        .unwrap()
        .unwrap();
    let (head, more) = of(&history.facts, FactKind::RecordingPlays).unwrap();
    assert!(head.starts_with("You have played this song *") && more.is_empty());
}
