//! End-to-end tests for the History counting foundation: fail-closed reads
//! during rebuilds, unified future-play cutoffs (#804 and `onThisDay`),
//! `heard_artist`-backed `history.stream` invariants, and unbound-capture
//! queued-track artist credit (#799).

use ritornel_contract::{AlbumRef, FactKind, HeardListParams};
use ritornel_store::{InvalidationSet, WriteScope};

use super::import_store_tests::{batch, record, rig};
use crate::invent::testing::{NOW, library_drawing, tamper};
use crate::{
    Error, Id, LISTEN_RECORD_VERSION, ListenRecord, Observations, SendStamps, Today, WriteRequest,
    ZonePeriodRow,
};

const HOUR: i64 = 3_600_000;
const DAY: i64 = 24 * HOUR;

const TODAY: Today = Today {
    now_ms: NOW,
    year: 2026,
    month: 11,
    date: 20261115,
};

fn set_zone(library: &crate::LibraryStore, listener: Id, zone: &str) {
    library
        .history()
        .set_zone_periods(
            WriteRequest {
                method: "history.setTimeZones",
                command: None,
                client: None,
            },
            listener,
            None,
            vec![ZonePeriodRow {
                zone_name: zone.to_owned(),
                from_ms: None,
                to_ms: None,
            }],
            |changed| changed.to_string(),
        )
        .unwrap();
}

#[test]
fn every_existing_history_read_fails_closed_while_history_rebuild_pending() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    rig.ingest(&batch(
        vec![record(NOW - DAY, "Amber Window", "Plain Sight", 0)],
        NOW - 2 * DAY,
        NOW,
    ));
    let artist_id = Id::from_bytes([0x11; 16]);
    let group_id = Id::from_bytes([0x22; 16]);
    let track_id = Id::from_bytes([0x33; 16]);

    rig.library
        .write(
            WriteRequest {
                method: "test.mark_rebuild",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "UPDATE library_meta SET history_rebuild_pending = 1 WHERE id = 1",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    assert!(matches!(
        history.recent_plays(listener, 10, None),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.plays_on_this_day(listener, 1114, NOW),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.history_stream(listener, TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.heard_artists(listener, HeardListParams::default(), TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.heard_albums(listener, HeardListParams::default(), TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.artist_history(listener, artist_id, TODAY, |_, keys| Ok(vec![
            None;
            keys.len()
        ])),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.album_history(
            listener,
            AlbumRef::ReleaseGroup {
                id: group_id.into()
            },
            TODAY
        ),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.heard_artist_history(listener, "amber window".into(), TODAY, |_, keys| Ok(
            vec![None; keys.len()]
        )),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.heard_album_history(listener, "amber window".into(), "plain sight".into(), TODAY),
        Err(Error::HistoryRebuilding)
    ));
    assert!(matches!(
        history.track_history(listener, track_id, TODAY),
        Err(Error::HistoryRebuilding)
    ));
}

#[test]
fn future_plays_do_not_skew_lean_back_time_of_day_comparison() {
    let drawn = library_drawing(4);
    let store = &drawn.store;
    let listener = store.history().default_listener().unwrap().unwrap();
    let listener_row_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM listener WHERE public_uuid = ?1",
                [listener.as_bytes().as_slice()],
                |r| r.get(0),
            )?)
        })
        .unwrap();
    // Pick two distinct release groups and one track appearance from each.
    let pairs: Vec<(i64, i64, Id)> = store
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ta.id, ta.recording_id, ta.public_uuid
                 FROM track ta
                 JOIN release rel ON rel.id = ta.release_id
                 GROUP BY rel.release_group_id
                 LIMIT 2",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, Id::from_bytes(r.get(2)?)))
            })?;
            Ok(rows.collect::<Result<Vec<_>, _>>()?)
        })
        .unwrap();
    assert_eq!(pairs.len(), 2);
    let (track_a, rec_a, appearance_a) = pairs[0];
    let (track_b, rec_b, _) = pairs[1];

    // Seed 30 past evening plays on album A (including one at exact `NOW`) and
    // 16 future morning plays on album B (`NOW + 1`..). Without the `#804`
    // cutoff on `PARTS_OF_DAY`, `2 * 30 * 46 >= 3 * 30 * 30` would falsely
    // emit `FactKind::TimeOfDay`.
    let mut sql = String::new();
    for i in 0..30_i64 {
        let at_ms = NOW - i * 60_000;
        sql.push_str(&format!(
            "INSERT INTO play_event \
               (public_uuid, listener_id, recording_id, track_id, event_at_ms, local_date_ymd, \
                local_hour, local_dow, utc_offset_minutes, time_anchor, clock_basis, zone_basis, \
                calendar_basis, evidence_class, outcome, counts, count_basis, play_rule_version, \
                grouper_version, excluded, is_ours, rev) \
             VALUES (randomblob(16), {listener_row_id}, {rec_a}, {track_a}, {at_ms}, 20261115, \
                     20, 6, 0, 'start', 'source_utc', 'assumed', 'zone', 'observed', 'listened', \
                     1, 'source_verdict', 2, 7, 0, 0, 1);\n"
        ));
    }
    for i in 1..=16_i64 {
        let at_ms = NOW + i * 1_000;
        sql.push_str(&format!(
            "INSERT INTO play_event \
               (public_uuid, listener_id, recording_id, track_id, event_at_ms, local_date_ymd, \
                local_hour, local_dow, utc_offset_minutes, time_anchor, clock_basis, zone_basis, \
                calendar_basis, evidence_class, outcome, counts, count_basis, play_rule_version, \
                grouper_version, excluded, is_ours, rev) \
             VALUES (randomblob(16), {listener_row_id}, {rec_b}, {track_b}, {at_ms}, 20261115, \
                     9, 6, 0, 'start', 'source_utc', 'assumed', 'zone', 'observed', 'listened', \
                     1, 'source_verdict', 2, 7, 0, 0, 1);\n"
        ));
    }
    tamper(store, &sql);

    let before = store
        .history()
        .track_history(listener, appearance_a, TODAY)
        .unwrap()
        .unwrap();
    assert!(
        !before.facts.iter().any(|f| f.kind == FactKind::TimeOfDay),
        "future plays must not skew time-of-day baseline: {:?}",
        before.facts
    );

    // Move album B's 16 morning plays to `<= NOW` (one at exact cutoff `NOW`):
    // now the listener truly has 30 evening + 16 morning plays, so album A
    // legitimately leans evening (`2 * 30 * 46 = 2760 >= 3 * 30 * 30 = 2700`).
    tamper(
        store,
        &format!(
            "UPDATE play_event SET event_at_ms = {NOW} - (id % 16) * 1000 \
             WHERE recording_id = {rec_b}"
        ),
    );
    let after = store
        .history()
        .track_history(listener, appearance_a, TODAY)
        .unwrap()
        .unwrap();
    assert!(
        after.facts.iter().any(|f| f.kind == FactKind::TimeOfDay),
        "past morning plays should let evening record show TimeOfDay: {:?}",
        after.facts
    );
}

#[test]
fn plays_on_this_day_excludes_future_dated_plays_but_keeps_exact_cutoff() {
    let rig = rig();
    let history = rig.library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&rig.library, listener, "UTC");
    // 2026-11-15 in UTC (`TODAY.date == 20261115`, `month_day == 1115`).
    let at_now = NOW;
    let future = NOW + 1_000;
    rig.ingest(&batch(
        vec![
            record(at_now, "Past Artist", "Now Song", 0),
            record(future, "Future Artist", "Future Song", 1),
        ],
        at_now - HOUR,
        future + HOUR,
    ));

    let on_this_day = history.plays_on_this_day(listener, 1115, NOW).unwrap();
    assert_eq!(on_this_day.len(), 1);
    assert_eq!(on_this_day[0].artist.as_deref(), Some("Past Artist"));
}

#[test]
fn stream_duet_layers_sum_to_total_while_rankings_credit_both_artists() {
    let drawn = library_drawing(4);
    let store = &drawn.store;
    let history = store.history();
    let listener = history.default_listener().unwrap().unwrap();
    let listener_row_id: i64 = store
        .read(|c| {
            Ok(c.query_row(
                "SELECT id FROM listener WHERE public_uuid = ?1",
                [listener.as_bytes().as_slice()],
                |r| r.get(0),
            )?)
        })
        .unwrap();

    // Seed two named artists with different first-heard years:
    // - Alpha (heard in 2023-06 and again in 2025-04 on a duet with Beta)
    // - Beta (first heard in 2025-04 on that duet, credited second)
    // The duet must contribute 1 play total to 2025-04 (under Alpha's 2023
    // layer) while `heard_artists` credits both Alpha (2) and Beta (1).
    let at_2023 = NOW - 3 * 365 * DAY;
    let at_2025 = NOW - 580 * DAY;
    tamper(
        store,
        &format!(
            "INSERT INTO heard_artist (id, name_key, name, rev)
             VALUES (901, 'alpha', 'Alpha', 1),
                    (902, 'beta', 'Beta', 1);
             INSERT INTO play_event
               (id, public_uuid, listener_id, event_at_ms, local_date_ymd, local_hour,
                local_dow, time_anchor, clock_basis, zone_basis, calendar_basis,
                evidence_class, outcome, counts, count_basis, play_rule_version,
                grouper_version, excluded, is_ours, rev)
             VALUES (9001, randomblob(16), {listener_row_id}, {at_2023}, 20230610, 12, 5,
                     'start', 'source_utc', 'assumed', 'zone', 'observed', 'listened', 1,
                     'source_verdict', 2, 7, 0, 0, 1),
                    (9002, randomblob(16), {listener_row_id}, {at_2025}, 20250410, 12, 3,
                     'start', 'source_utc', 'assumed', 'zone', 'observed', 'listened', 1,
                     'source_verdict', 2, 7, 0, 0, 1);
             INSERT INTO play_event_artist
               (id, play_event_id, heard_artist_id, listener_id, counted, local_date_ymd,
                event_at_ms, rev)
             VALUES (9101, 9001, 901, {listener_row_id}, 1, 20230610, {at_2023}, 1),
                    (9102, 9002, 901, {listener_row_id}, 1, 20250410, {at_2025}, 1),
                    (9103, 9002, 902, {listener_row_id}, 1, 20250410, {at_2025}, 1);"
        ),
    );

    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 2);
    for month in 0..stream.months as usize {
        let layered: u64 = stream.layers.iter().map(|l| l.plays[month]).sum();
        assert_eq!(layered, stream.total[month], "month {month}");
    }
    // Only the 2023 layer holds plays because Alpha is credited first on the duet.
    assert_eq!(stream.layers.len(), 1);
    assert_eq!(stream.layers[0].year, 2023);

    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    let alpha = artists.artists.iter().find(|a| a.name == "Alpha").unwrap();
    let beta = artists.artists.iter().find(|a| a.name == "Beta").unwrap();
    assert_eq!(alpha.heard.plays, 2);
    assert_eq!(beta.heard.plays, 1);
}

#[test]
fn unbound_capture_links_queued_track_into_heard_artist_and_stream() {
    let drawn = library_drawing(3);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    let (track_id, artist_name, server_id, source_item_id): (Id, String, Id, Id) = library
        .read(|c| {
            let (tu, aname, siu): ([u8; 16], String, [u8; 16]) = c.query_row(
                "SELECT ta.public_uuid, a.display_name, si.public_uuid
                 FROM track ta
                 JOIN placement p ON p.track_id = ta.id
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id = coalesce(ta.display_artist_credit_id,
                        (SELECT display_artist_credit_id FROM recording WHERE id = ta.recording_id))
                 JOIN artist a ON a.id = acn.artist_id
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            let su: [u8; 16] = c.query_row(
                "SELECT s.public_uuid FROM server s
                 JOIN library_meta m ON m.hub_server_id = s.id
                 WHERE m.id = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                Id::from_bytes(tu),
                aname,
                Id::from_bytes(su),
                Id::from_bytes(siu),
            ))
        })
        .unwrap();

    library
        .write(
            WriteRequest {
                method: "test.unbind_source_item",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                write.connection().execute(
                    "DELETE FROM placement WHERE source_item_id = (
                       SELECT id FROM source_item WHERE public_uuid = ?1)",
                    [source_item_id.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let started = NOW - 2 * HOUR;
    let boot = Id::from_bytes([0x57; 16]);
    let rec = ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0x58; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server_id.into(),
        track_id: track_id.into(),
        audio_asset_id: Id::from_bytes([0x56; 16]).into(),
        copy_kind: "master".into(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: source_item_id.into(),
        source_revision_number: 1,
        started_at_ms: started,
        zone_name: Some("UTC".into()),
        started_mono_ms: 10_000,
        boot_id: boot.into(),
        start_reason: "user_pick".into(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms: 180_000,
        heard_ranges: vec![[0, 180_000]],
        heard_ranges_approximate: false,
        max_position_ms: 180_000,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 180_000,
        end_reason: "finished".into(),
        ended_at_ms: started + 180_000,
        handoff_mono_ms: None,
        ended_mono_ms: Some(190_000),
        context_kind: "album".into(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    let stamps = SendStamps {
        sent_at_ms: started + 190_000,
        sent_mono_ms: 200_000,
        sent_boot: boot,
    };
    let _ = history
        .ingest(Observations::Listen {
            record: &rec,
            stamps,
        })
        .unwrap();

    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(
        artists
            .artists
            .iter()
            .any(|a| a.name == artist_name && a.artist_id.is_some()),
        "expected {artist_name} in {:?}",
        artists.artists
    );
    let stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(stream.total.iter().sum::<u64>(), 1);
    assert!(stream.artists.iter().any(|a| a == &artist_name));

    // Simulate an upgraded pre-PR database where existing unbound captures had
    // no `play_event_artist` rows yet: `history.stream` must still attribute
    // the play to the queued track's artist without waiting for a rebuild (#799).
    tamper(library, "DELETE FROM play_event_artist");
    let upgraded_stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(upgraded_stream.total.iter().sum::<u64>(), 1);
    assert!(
        upgraded_stream.artists.iter().any(|a| a == &artist_name),
        "expected pre-upgrade fallback artist {artist_name} in {:?}",
        upgraded_stream.artists
    );

    // Now re-bind the source item via `placement` and run `catalog_changed`:
    // the play stays attributed to the same artist before and after binding.
    library
        .write(
            WriteRequest {
                method: "test.rebind_source_item",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "INSERT INTO placement
                       (source_item_id, track_id, recording_id, method, rev)
                     SELECT si.id, ta.id, ta.recording_id, 'user', ?3
                     FROM source_item si, track ta
                     WHERE si.public_uuid = ?1 AND ta.public_uuid = ?2",
                    (
                        source_item_id.as_bytes().as_slice(),
                        track_id.as_bytes().as_slice(),
                        write.rev(),
                    ),
                )?;
                ritornel_history::catalog_changed(write, None)?;
                Ok(String::new())
            },
        )
        .unwrap();
    let bound_stream = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(bound_stream.total.iter().sum::<u64>(), 1);
    assert!(bound_stream.artists.iter().any(|a| a == &artist_name));
}

#[test]
fn catalog_change_relinks_unbound_capture_when_queued_track_credit_changes() {
    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    let (track_row, track_id, old_artist, new_credit, new_artist, server_id, source_item_id): (
        i64,
        Id,
        String,
        i64,
        String,
        Id,
        Id,
    ) = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ta.id, ta.public_uuid,
                        coalesce(ta.display_artist_credit_id, r.display_artist_credit_id) AS cid,
                        a.display_name, si.public_uuid
                 FROM track ta
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN placement p ON p.track_id = ta.id
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN artist_credit_name acn ON acn.artist_credit_id = cid
                 JOIN artist a ON a.id = acn.artist_id
                 GROUP BY a.id
                 LIMIT 2",
            )?;
            struct TrackArtistRow {
                track_row: i64,
                track_uuid: [u8; 16],
                credit_id: i64,
                artist_name: String,
                source_uuid: [u8; 16],
            }
            let rows: Vec<TrackArtistRow> = stmt
                .query_map([], |r| {
                    Ok(TrackArtistRow {
                        track_row: r.get(0)?,
                        track_uuid: r.get(1)?,
                        credit_id: r.get(2)?,
                        artist_name: r.get(3)?,
                        source_uuid: r.get(4)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            let su: [u8; 16] = c.query_row(
                "SELECT s.public_uuid FROM server s
                 JOIN library_meta m ON m.hub_server_id = s.id
                 WHERE m.id = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                rows[0].track_row,
                Id::from_bytes(rows[0].track_uuid),
                rows[0].artist_name.clone(),
                rows[1].credit_id,
                rows[1].artist_name.clone(),
                Id::from_bytes(su),
                Id::from_bytes(rows[0].source_uuid),
            ))
        })
        .unwrap();
    assert_ne!(old_artist, new_artist);

    library
        .write(
            WriteRequest {
                method: "test.unbind",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::STATS),
            move |write| {
                write.connection().execute(
                    "DELETE FROM placement WHERE source_item_id = (
                       SELECT id FROM source_item WHERE public_uuid = ?1)",
                    [source_item_id.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let started = NOW - 3 * HOUR;
    let boot = Id::from_bytes([0x61; 16]);
    let rec = ListenRecord {
        record_version: LISTEN_RECORD_VERSION,
        observation_id: Id::from_bytes([0x62; 16]).into(),
        listener_id: listener.into(),
        actor_session_id: None,
        played_on_server_id: server_id.into(),
        track_id: track_id.into(),
        audio_asset_id: Id::from_bytes([0x63; 16]).into(),
        copy_kind: "master".into(),
        player_id: None,
        hardware_kind: None,
        via: None,
        source_item_id: source_item_id.into(),
        source_revision_number: 1,
        started_at_ms: started,
        zone_name: Some("UTC".into()),
        started_mono_ms: 10_000,
        boot_id: boot.into(),
        start_reason: "user_pick".into(),
        continues_observation_id: None,
        start_position_ms: 0,
        track_duration_ms: 180_000,
        played_ms: 180_000,
        heard_ranges: vec![[0, 180_000]],
        heard_ranges_approximate: false,
        max_position_ms: 180_000,
        seek_count: 0,
        pause_count: 0,
        end_position_ms: 180_000,
        end_reason: "finished".into(),
        ended_at_ms: started + 180_000,
        handoff_mono_ms: None,
        ended_mono_ms: Some(190_000),
        context_kind: "album".into(),
        context_id: None,
        shuffle: false,
        output_name: None,
        platform: None,
    };
    let _ = history
        .ingest(Observations::Listen {
            record: &rec,
            stamps: SendStamps {
                sent_at_ms: started + 190_000,
                sent_mono_ms: 200_000,
                sent_boot: boot,
            },
        })
        .unwrap();

    // Update the queued track's credit to `new_credit` while the source stays
    // unbound, and run scoped `catalog_changed`.
    library
        .write(
            WriteRequest {
                method: "test.edit_queued_credit",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "UPDATE track SET display_artist_credit_id = ?1 WHERE id = ?2",
                    (new_credit, track_row),
                )?;
                let inputs = ritornel_store::HistoryInputs {
                    entities: vec![track_row],
                    ..Default::default()
                };
                ritornel_history::catalog_changed(write, Some(&inputs))?;
                Ok(String::new())
            },
        )
        .unwrap();

    let artists = history
        .heard_artists(listener, HeardListParams::default(), TODAY)
        .unwrap();
    assert!(
        artists.artists.iter().any(|a| a.name == new_artist),
        "expected {new_artist} after catalog_changed, got {:?}",
        artists.artists
    );
    assert!(
        !artists.artists.iter().any(|a| a.name == old_artist),
        "stale artist {old_artist} remained: {:?}",
        artists.artists
    );
    let rebuilt = history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt, "0", "incremental relink must match rebuild");
}

#[test]
fn duet_credit_reorder_updates_stream_layer_in_catalog_change_and_rebuild() {
    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    // Pick two distinct artists (A, B) and a bound track (track_a, rec_a,
    // source_a) plus a duet track (track_d, rec_d, source_d) credited A then B.
    let (
        artist_a,
        artist_b,
        track_a,
        source_a,
        track_d_row,
        track_d,
        source_d,
        duet_credit,
        server_id,
    ): (i64, i64, Id, Id, i64, Id, Id, i64, Id) = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT a.id, ta.id, ta.public_uuid, si.public_uuid,
                        coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
                 FROM track ta
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN placement p ON p.track_id = ta.id
                 JOIN source_item si ON si.id = p.source_item_id
                 JOIN artist_credit_name acn
                   ON acn.artist_credit_id =
                      coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
                 JOIN artist a ON a.id = acn.artist_id
                 GROUP BY a.id
                 LIMIT 2",
            )?;
            struct DuetPick {
                artist_id: i64,
                track_row: i64,
                track_uuid: [u8; 16],
                source_uuid: [u8; 16],
                credit_id: i64,
            }
            let rows: Vec<DuetPick> = stmt
                .query_map([], |r| {
                    Ok(DuetPick {
                        artist_id: r.get(0)?,
                        track_row: r.get(1)?,
                        track_uuid: r.get(2)?,
                        source_uuid: r.get(3)?,
                        credit_id: r.get(4)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            let su: [u8; 16] = c.query_row(
                "SELECT s.public_uuid FROM server s
                 JOIN library_meta m ON m.hub_server_id = s.id
                 WHERE m.id = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((
                rows[0].artist_id,
                rows[1].artist_id,
                Id::from_bytes(rows[0].track_uuid),
                Id::from_bytes(rows[0].source_uuid),
                rows[1].track_row,
                Id::from_bytes(rows[1].track_uuid),
                Id::from_bytes(rows[1].source_uuid),
                rows[1].credit_id,
                Id::from_bytes(su),
            ))
        })
        .unwrap();

    // Make `track_d`'s credit a duet: artist A at position 0, artist B at position 1.
    library
        .write(
            WriteRequest {
                method: "test.make_duet",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "DELETE FROM artist_credit_name WHERE artist_credit_id = ?1",
                    [duet_credit],
                )?;
                write.connection().execute(
                    "INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
                     VALUES (?1, 0, ?2, 'Artist A', ' & ', ?4),
                            (?1, 1, ?3, 'Artist B', '', ?4)",
                    (duet_credit, artist_a, artist_b, write.rev()),
                )?;
                write.connection().execute(
                    "UPDATE track SET display_artist_credit_id = ?1 WHERE id = ?2",
                    (duet_credit, track_d_row),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let ingest_at = |obs_byte: u8, tid: Id, sid: Id, at: i64| {
        let boot = Id::from_bytes([obs_byte; 16]);
        let rec = ListenRecord {
            record_version: LISTEN_RECORD_VERSION,
            observation_id: Id::from_bytes([obs_byte.wrapping_add(1); 16]).into(),
            listener_id: listener.into(),
            actor_session_id: None,
            played_on_server_id: server_id.into(),
            track_id: tid.into(),
            audio_asset_id: Id::from_bytes([0x77; 16]).into(),
            copy_kind: "master".into(),
            player_id: None,
            hardware_kind: None,
            via: None,
            source_item_id: sid.into(),
            source_revision_number: 1,
            started_at_ms: at,
            zone_name: Some("UTC".into()),
            started_mono_ms: 10_000,
            boot_id: boot.into(),
            start_reason: "user_pick".into(),
            continues_observation_id: None,
            start_position_ms: 0,
            track_duration_ms: 180_000,
            played_ms: 180_000,
            heard_ranges: vec![[0, 180_000]],
            heard_ranges_approximate: false,
            max_position_ms: 180_000,
            seek_count: 0,
            pause_count: 0,
            end_position_ms: 180_000,
            end_reason: "finished".into(),
            ended_at_ms: at + 180_000,
            handoff_mono_ms: None,
            ended_mono_ms: Some(190_000),
            context_kind: "album".into(),
            context_id: None,
            shuffle: false,
            output_name: None,
            platform: None,
        };
        let _ = history
            .ingest(Observations::Listen {
                record: &rec,
                stamps: SendStamps {
                    // Send at the fixture clock with a different boot so
                    // `date_listen` sees zero clock skew and preserves `started_at_ms`.
                    sent_at_ms: NOW,
                    sent_mono_ms: 200_000,
                    sent_boot: Id::from_bytes([obs_byte.wrapping_add(0x40); 16]),
                },
            })
            .unwrap();
    };
    // Solo A in 2023, then duet (A, B) in 2025: both land in 2023 layer.
    let at_2023 = NOW - 3 * 365 * DAY;
    let at_2025 = NOW - 580 * DAY;
    ingest_at(0x70, track_a, source_a, at_2023);
    ingest_at(0x72, track_d, source_d, at_2025);

    let before = history.history_stream(listener, TODAY).unwrap();
    assert_eq!(before.layers.len(), 1);
    assert_eq!(before.layers[0].year, 2023);

    // Reverse duet credit to (B at 0, A at 1) and trigger scoped catalog_changed.
    library
        .write(
            WriteRequest {
                method: "test.reverse_duet",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "DELETE FROM artist_credit_name WHERE artist_credit_id = ?1",
                    [duet_credit],
                )?;
                write.connection().execute(
                    "INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
                     VALUES (?1, 0, ?2, 'Artist B', ' & ', ?4),
                            (?1, 1, ?3, 'Artist A', '', ?4)",
                    (duet_credit, artist_b, artist_a, write.rev()),
                )?;
                let inputs = ritornel_store::HistoryInputs {
                    entities: vec![track_d_row],
                    ..Default::default()
                };
                ritornel_history::catalog_changed(write, Some(&inputs))?;
                Ok(String::new())
            },
        )
        .unwrap();

    let after = history.history_stream(listener, TODAY).unwrap();
    let years: Vec<i32> = after.layers.iter().map(|l| l.year).collect();
    assert_eq!(
        years,
        vec![2023, 2025],
        "reordered duet must move to B's 2025 layer"
    );

    // A full rebuild must agree with incremental order and never roll it back.
    let rebuilt = history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt, "0");

    // Reverse again directly in SQL without catalog_changed and prove rebuild
    // itself detects the credit-order change and fixes the layer.
    library
        .write(
            WriteRequest {
                method: "test.reverse_duet_raw",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "DELETE FROM artist_credit_name WHERE artist_credit_id = ?1",
                    [duet_credit],
                )?;
                write.connection().execute(
                    "INSERT INTO artist_credit_name
                       (artist_credit_id, position, artist_id, credited_name, join_phrase, rev)
                     VALUES (?1, 0, ?2, 'Artist A', ' & ', ?4),
                            (?1, 1, ?3, 'Artist B', '', ?4)",
                    (duet_credit, artist_a, artist_b, write.rev()),
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let rebuilt_back = history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt_back, "1");
    let final_stream = history.history_stream(listener, TODAY).unwrap();
    let final_years: Vec<i32> = final_stream.layers.iter().map(|l| l.year).collect();
    assert_eq!(final_years, vec![2023]);
}

#[test]
fn display_text_only_credit_edit_relinks_bound_and_unbound_plays() {
    let drawn = library_drawing(4);
    let library = &drawn.store;
    let history = library.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(library, listener, "UTC");

    struct TrackPick {
        row: i64,
        uuid: [u8; 16],
        source_uuid: [u8; 16],
        credit_id: i64,
    }
    let (bound, unbound, server_id): (TrackPick, TrackPick, Id) = library
        .read(|c| {
            let mut stmt = c.prepare(
                "SELECT ta.id, ta.public_uuid, si.public_uuid,
                        coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
                 FROM track ta
                 JOIN recording r ON r.id = ta.recording_id
                 JOIN placement p ON p.track_id = ta.id
                 JOIN source_item si ON si.id = p.source_item_id
                 GROUP BY coalesce(ta.display_artist_credit_id, r.display_artist_credit_id)
                 LIMIT 2",
            )?;
            let mut rows: Vec<TrackPick> = stmt
                .query_map([], |r| {
                    Ok(TrackPick {
                        row: r.get(0)?,
                        uuid: r.get(1)?,
                        source_uuid: r.get(2)?,
                        credit_id: r.get(3)?,
                    })
                })?
                .collect::<Result<_, _>>()?;
            let second = rows.pop().unwrap();
            let first = rows.pop().unwrap();
            let su: [u8; 16] = c.query_row(
                "SELECT s.public_uuid FROM server s
                 JOIN library_meta m ON m.hub_server_id = s.id
                 WHERE m.id = 1",
                [],
                |r| r.get(0),
            )?;
            Ok((first, second, Id::from_bytes(su)))
        })
        .unwrap();

    // Strip `artist_credit_name` rows so both credits are display-text-only, and
    // unbind the second source item so its capture links via queued track.
    let bound_credit = bound.credit_id;
    let unbound_credit = unbound.credit_id;
    let unbound_source = Id::from_bytes(unbound.source_uuid);
    library
        .write(
            WriteRequest {
                method: "test.display_text_only_setup",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                for (cid, label) in [
                    (bound_credit, "Glass Harbor"),
                    (unbound_credit, "Pine Vale"),
                ] {
                    write.connection().execute(
                        "DELETE FROM artist_credit_name WHERE artist_credit_id = ?1",
                        [cid],
                    )?;
                    write.connection().execute(
                        "UPDATE artist_credit SET display_text = ?1 WHERE id = ?2",
                        (label, cid),
                    )?;
                }
                write.connection().execute(
                    "DELETE FROM placement
                     WHERE source_item_id = (SELECT id FROM source_item WHERE public_uuid = ?1)",
                    [unbound_source.as_bytes().as_slice()],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();

    let ingest_one = |obs_byte: u8, tid: Id, sid: Id, at: i64| {
        let boot = Id::from_bytes([obs_byte; 16]);
        let rec = ListenRecord {
            record_version: LISTEN_RECORD_VERSION,
            observation_id: Id::from_bytes([obs_byte.wrapping_add(1); 16]).into(),
            listener_id: listener.into(),
            actor_session_id: None,
            played_on_server_id: server_id.into(),
            track_id: tid.into(),
            audio_asset_id: Id::from_bytes([0x88; 16]).into(),
            copy_kind: "master".into(),
            player_id: None,
            hardware_kind: None,
            via: None,
            source_item_id: sid.into(),
            source_revision_number: 1,
            started_at_ms: at,
            zone_name: Some("UTC".into()),
            started_mono_ms: 10_000,
            boot_id: boot.into(),
            start_reason: "user_pick".into(),
            continues_observation_id: None,
            start_position_ms: 0,
            track_duration_ms: 180_000,
            played_ms: 180_000,
            heard_ranges: vec![[0, 180_000]],
            heard_ranges_approximate: false,
            max_position_ms: 180_000,
            seek_count: 0,
            pause_count: 0,
            end_position_ms: 180_000,
            end_reason: "finished".into(),
            ended_at_ms: at + 180_000,
            handoff_mono_ms: None,
            ended_mono_ms: Some(190_000),
            context_kind: "album".into(),
            context_id: None,
            shuffle: false,
            output_name: None,
            platform: None,
        };
        let _ = history
            .ingest(Observations::Listen {
                record: &rec,
                stamps: SendStamps {
                    sent_at_ms: NOW,
                    sent_mono_ms: 200_000,
                    sent_boot: Id::from_bytes([obs_byte.wrapping_add(0x40); 16]),
                },
            })
            .unwrap();
    };
    ingest_one(
        0x81,
        Id::from_bytes(bound.uuid),
        Id::from_bytes(bound.source_uuid),
        NOW - 3 * HOUR,
    );
    ingest_one(
        0x83,
        Id::from_bytes(unbound.uuid),
        unbound_source,
        NOW - 2 * HOUR,
    );

    let initial = history.history_stream(listener, TODAY).unwrap();
    assert!(initial.artists.iter().any(|a| a == "Glass Harbor"));
    assert!(initial.artists.iter().any(|a| a == "Pine Vale"));

    // Rename the bound display-text credit and clear the unbound one, then
    // trigger scoped catalog_changed.
    let bound_row = bound.row;
    let unbound_row = unbound.row;
    library
        .write(
            WriteRequest {
                method: "test.edit_display_text_credits",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "UPDATE artist_credit SET display_text = 'Silver Harbor' WHERE id = ?1",
                    [bound_credit],
                )?;
                write.connection().execute(
                    "UPDATE artist_credit SET display_text = '' WHERE id = ?1",
                    [unbound_credit],
                )?;
                let inputs = ritornel_store::HistoryInputs {
                    entities: vec![bound_row, unbound_row],
                    ..Default::default()
                };
                ritornel_history::catalog_changed(write, Some(&inputs))?;
                Ok(String::new())
            },
        )
        .unwrap();

    let updated = history.history_stream(listener, TODAY).unwrap();
    assert!(
        updated.artists.iter().any(|a| a == "Silver Harbor"),
        "expected Silver Harbor in {:?}",
        updated.artists
    );
    assert!(
        !updated.artists.iter().any(|a| a == "Glass Harbor"),
        "old bound display-text artist survived in {:?}",
        updated.artists
    );
    assert!(
        !updated.artists.iter().any(|a| a == "Pine Vale"),
        "cleared unbound display-text artist survived in {:?}",
        updated.artists
    );
    assert_eq!(updated.total.iter().sum::<u64>(), 2);

    // Full rebuild must agree with incremental catalog_changed.
    let rebuilt = history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt, "0");

    // Case-only spelling edit ("Silver Harbor" -> "SILVER HARBOR") must also
    // relink incrementally and match rebuild.
    library
        .write(
            WriteRequest {
                method: "test.edit_display_text_case",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            move |write| {
                write.connection().execute(
                    "UPDATE artist_credit SET display_text = 'SILVER HARBOR' WHERE id = ?1",
                    [bound_credit],
                )?;
                let inputs = ritornel_store::HistoryInputs {
                    entities: vec![bound_row],
                    ..Default::default()
                };
                ritornel_history::catalog_changed(write, Some(&inputs))?;
                Ok(String::new())
            },
        )
        .unwrap();
    let recased = history.history_stream(listener, TODAY).unwrap();
    assert!(
        recased.artists.iter().any(|a| a == "SILVER HARBOR"),
        "expected SILVER HARBOR in {:?}",
        recased.artists
    );
    let rebuilt_case = history
        .rebuild_history(
            WriteRequest {
                method: "history.rebuild",
                command: None,
                client: None,
            },
            false,
            |r| r.changed.to_string(),
        )
        .unwrap();
    assert_eq!(rebuilt_case, "0");
}
