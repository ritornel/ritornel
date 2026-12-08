use ritornel_contract::{AlbumRef, Phrase};

use crate::invent::testing::{NOW, library_drawing, tamper};
use crate::invent::{PlaysPlan, invent_plays};
use crate::{Id, LibraryStore, Today};

const DAY: i64 = 86_400_000;
const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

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

/// The artist with the most plays bound to their songs.
fn favourite(store: &LibraryStore) -> Id {
    store
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT a.public_uuid FROM play_event pe
                 JOIN recording r ON r.id = pe.recording_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = r.display_artist_credit_id
                 JOIN artist a ON a.id = acn.artist_id
                 WHERE pe.counts = 1
                 GROUP BY a.id ORDER BY count(*) DESC LIMIT 1",
                [],
                |row| Ok(Id::from_bytes(row.get(0)?)),
            )?)
        })
        .unwrap()
}

#[test]
fn a_page_counts_the_bound_plays_of_its_artist_and_its_album_as_counting_by_hand_does() {
    let invented = library_drawing(40);
    let store = &invented.store;
    let plan = PlaysPlan {
        plays: 4_000,
        seed: 3,
        now_ms: NOW,
        years: 12,
        zone_name: "Europe/London".to_owned(),
    };
    let stored = invent_plays(store, &plan, |_, _| {}).unwrap();
    assert!(stored > 3_900, "about as many as asked for: {stored}");
    // The same plan again stores nothing.
    assert_eq!(invent_plays(store, &plan, |_, _| {}).unwrap(), 0);
    let listener = store.history().default_listener().unwrap().unwrap();

    // About a fifth are of strangers, and reach no page.
    let (all, bound): (i64, i64) = store
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT count(*), count(recording_id) FROM play_event WHERE counts = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?)
        })
        .unwrap();
    assert!(
        (0.6..0.9).contains(&(bound as f64 / all as f64)),
        "{bound} of {all} bound"
    );

    let artist = favourite(store);
    let history = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    let (by_hand, first, last): (i64, i64, i64) = store
        .read(move |connection| {
            Ok(connection.query_row(
                "SELECT count(*), min(pe.local_date_ymd), max(pe.local_date_ymd) FROM play_event pe
                 JOIN recording r ON r.id = pe.recording_id
                 LEFT JOIN track ta ON ta.id = pe.track_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = coalesce(ta.display_artist_credit_id,
                                                      r.display_artist_credit_id)
                 WHERE acn.artist_id = (SELECT id FROM artist WHERE public_uuid = ?1)
                   AND pe.counts = 1 AND pe.excluded = 0",
                [artist.as_bytes()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )?)
        })
        .unwrap();
    assert_eq!(history.plays, u64::try_from(by_hand).unwrap());
    assert_eq!(
        history.years.iter().map(|year| year.plays).sum::<u64>(),
        history.plays,
        "every invented play has a date"
    );
    assert_eq!(
        history
            .first_played_date
            .as_deref()
            .map(|day| day.replace('-', "")),
        Some(first.to_string())
    );
    assert_eq!(
        history
            .last_played_date
            .as_deref()
            .map(|day| day.replace('-', "")),
        Some(last.to_string())
    );
    assert!(
        history
            .years
            .windows(2)
            .all(|pair| pair[0].year < pair[1].year)
    );
    let span = history.span.unwrap();
    assert_eq!((span.from_year, span.to_year), (2014, 2026));
    assert!(said(&history.sentence).starts_with("With you since "));

    // The records under the picture: most played first, each an Albums
    // tile, with every play of them counted on its own page.
    assert!(!history.records.is_empty() && history.records.len() <= 6);
    assert!(
        history
            .records
            .windows(2)
            .all(|pair| pair[0].plays >= pair[1].plays)
    );
    for record in &history.records {
        let album = store
            .history()
            .album_history(listener, record.tile.album, TODAY)
            .unwrap()
            .unwrap();
        assert!(album.plays >= record.plays, "{album:?} {record:?}");
        assert!(album.records.is_empty());
        assert_eq!(album.span, history.span);
        let peak = album
            .years
            .iter()
            .max_by_key(|year| (year.plays, -year.year))
            .unwrap();
        if album.plays == record.plays {
            assert_eq!(Some(peak.year), record.peak_year);
        }
        // Asked for by one of its releases, an album is its whole record.
        let group = store.album_page(record.tile.album).unwrap().unwrap();
        let by_release = store
            .history()
            .album_history(
                listener,
                AlbumRef::Release {
                    id: group.release_id,
                },
                TODAY,
            )
            .unwrap()
            .unwrap();
        assert_eq!(by_release, album);
    }

    // What the library does not have, it says so.
    let nobody = Id::from_bytes([0x99; 16]);
    assert_eq!(store.artist_history(listener, nobody, TODAY).unwrap(), None);
    assert_eq!(
        store
            .history()
            .album_history(
                listener,
                AlbumRef::ReleaseGroup { id: nobody.into() },
                TODAY
            )
            .unwrap(),
        None
    );
}

/// An invented library with `plays` plays over the three years before
/// [`NOW`], its listener, and the artist played most.
fn played(plays: usize) -> (crate::invent::testing::Library, Id, Id) {
    let invented = library_drawing(40);
    let plan = PlaysPlan {
        plays,
        seed: 3,
        now_ms: NOW,
        years: 3,
        zone_name: "Europe/London".to_owned(),
    };
    invent_plays(&invented.store, &plan, |_, _| {}).unwrap();
    let listener = invented
        .store
        .history()
        .default_listener()
        .unwrap()
        .unwrap();
    let artist = favourite(&invented.store);
    (invented, listener, artist)
}

/// An ID as an SQL blob literal.
fn blob(id: Id) -> String {
    let hex: String = id
        .as_bytes()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("x'{hex}'")
}

/// The counted plays of the artist whose public ID is `artist`, as SQL:
/// of songs credited to them as heard, by the appearance or else the
/// recording.
fn plays_of(artist: Id) -> String {
    let artist = blob(artist);
    format!(
        "SELECT pe.id FROM play_event pe
         JOIN recording r ON r.id = pe.recording_id
         LEFT JOIN track ta ON ta.id = pe.track_id
         JOIN artist_credit_name acn
           ON acn.artist_credit_id = coalesce(ta.display_artist_credit_id,
                                              r.display_artist_credit_id)
         WHERE acn.artist_id = (SELECT id FROM artist WHERE public_uuid = {artist})
           AND pe.counts = 1 AND pe.excluded = 0"
    )
}

#[test]
fn the_span_holds_every_local_year_played_across_the_date_line() {
    let (invented, listener, artist) = played(600);
    let store = &invented.store;
    let of_artist = plays_of(artist);
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = 1577788200000, local_date_ymd = 20200101
             WHERE id = ({of_artist} ORDER BY pe.id LIMIT 1);
             UPDATE play_event SET event_at_ms = 1577869200000, local_date_ymd = 20191231
             WHERE id = ({of_artist} ORDER BY pe.id LIMIT 1 OFFSET 1);
             UPDATE play_event SET event_at_ms = 1798713000000, local_date_ymd = 20270101
             WHERE id = ({of_artist} ORDER BY pe.id DESC LIMIT 1);
             UPDATE play_event SET event_at_ms = 1798714800000, local_date_ymd = 20261231
             WHERE id = ({of_artist} ORDER BY pe.id DESC LIMIT 1 OFFSET 2);
             UPDATE play_event SET event_at_ms = 1830254400000, local_date_ymd = 20280101
             WHERE id = ({of_artist} ORDER BY pe.id DESC LIMIT 1 OFFSET 1);"
        ),
    );
    // Noon UTC on New Year's Eve 2026.
    let today = Today {
        now_ms: 1_798_718_400_000,
        year: 2026,
        month: 12,
        date: 20261231,
    };
    let history = store
        .artist_history(listener, artist, today)
        .unwrap()
        .unwrap();
    let years: Vec<i32> = history.years.iter().map(|year| year.year).collect();
    assert_eq!((years.first(), years.last()), (Some(&2019), Some(&2027)));
    let span = history.span.unwrap();
    assert_eq!((span.from_year, span.to_year), (2019, 2027));
}

#[test]
fn a_first_or_last_play_with_no_local_date_has_no_day_but_keeps_its_month() {
    let (invented, listener, artist) = played(600);
    let store = &invented.store;
    let before = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    assert!(before.first_played_date.is_some() && before.last_played_date.is_some());
    tamper(
        store,
        &format!(
            "UPDATE play_event SET local_date_ymd = NULL
             WHERE id = ({} ORDER BY pe.event_at_ms DESC LIMIT 1)",
            plays_of(artist)
        ),
    );
    let after = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            &after.first_played_date,
            &after.last_played_date,
            &after.sentence
        ),
        (&before.first_played_date, &None, &before.sentence)
    );
    tamper(
        store,
        &format!(
            "UPDATE play_event SET local_date_ymd = NULL
             WHERE id = ({} ORDER BY pe.event_at_ms LIMIT 1)",
            plays_of(artist)
        ),
    );
    let after = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    assert_eq!(
        (
            &after.first_played_date,
            &after.last_played_date,
            &after.sentence
        ),
        (&None, &None, &before.sentence)
    );

    // With no local date anywhere, the chart has no years, but where the
    // listener's history begins is still known: with the artist.
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms =
               (SELECT min(event_at_ms) FROM play_event) - {DAY}
             WHERE id = ({} ORDER BY pe.event_at_ms LIMIT 1)",
            plays_of(artist)
        ),
    );
    let before = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    assert!(said(&before.sentence).contains("your first weeks"));
    tamper(store, "UPDATE play_event SET local_date_ymd = NULL");
    let after = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    // What it says after since when needs years, which there are not now.
    assert_eq!(
        (after.span, after.years.len(), &after.sentence[..2]),
        (None, 0, &before.sentence[..2])
    );
}

#[test]
fn played_most_skips_a_record_the_albums_list_no_longer_has() {
    let (invented, listener, artist) = played(4_000);
    let store = &invented.store;
    let artist_blob = blob(artist);
    // Credit the artist with a played song from each of eight records, and
    // every appearance as its song is credited.
    tamper(
        store,
        &format!(
            "UPDATE recording SET display_artist_credit_id = (
               SELECT acn.artist_credit_id FROM artist_credit_name acn
               JOIN artist a ON a.id = acn.artist_id WHERE a.public_uuid = {artist_blob} LIMIT 1)
             WHERE id IN (
               SELECT min(pe.recording_id) FROM play_event pe
               JOIN track ta ON ta.id = pe.track_id
               JOIN release rel ON rel.id = ta.release_id
               WHERE pe.counts = 1
               GROUP BY rel.release_group_id LIMIT 8);
             UPDATE track SET display_artist_credit_id = (
               SELECT r.display_artist_credit_id FROM recording r WHERE r.id = recording_id)"
        ),
    );
    let before = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    assert_eq!(before.records.len(), 6);
    let albums: Vec<AlbumRef> = before
        .records
        .iter()
        .map(|record| record.tile.album)
        .collect();
    // Every file of the six played most is gone from the library.
    let groups: Vec<String> = albums
        .iter()
        .map(|album| match album {
            AlbumRef::ReleaseGroup { id } => blob((*id).into()),
            AlbumRef::Release { .. } => panic!("a tile is of a record"),
        })
        .collect();
    tamper(
        store,
        &format!(
            "UPDATE source_item SET retired_at_ms = 1 WHERE id IN (
               SELECT a.source_item_id FROM placement a
               JOIN track ta ON ta.id = a.track_id
               JOIN release rel ON rel.id = ta.release_id
               JOIN release_group rg ON rg.id = rel.release_group_id
               WHERE rg.public_uuid IN ({groups_sql}));
             UPDATE release SET listed = 0, tile_key = NULL
             WHERE release_group_id IN (
               SELECT id FROM release_group WHERE public_uuid IN ({groups_sql})
             )",
            groups_sql = groups.join(", ")
        ),
    );
    let after = store
        .artist_history(listener, artist, TODAY)
        .unwrap()
        .unwrap();
    // The records after them take their places.
    assert!(!after.records.is_empty());
    assert!(
        after
            .records
            .iter()
            .all(|record| !albums.contains(&record.tile.album) && record.plays > 0)
    );
}
