//! External players in history: the endpoint each has beside its server's
//! own, what a listen there records, and that a chain runs across them.

use ritornel_contract::{HardwareKind, PlayedVia};
use ritornel_store::{InvalidationSet, WriteScope};

use super::*;

const KITCHEN: Id = Id::from_bytes([0xe5; 16]);

/// A listen of track `track` on the external player.
fn on_device(at: &Library, key: u8, track: usize, start: i64, played_ms: i64) -> ListenRecord {
    ListenRecord {
        player_id: Some(KITCHEN.into()),
        copy_kind: "stream_master".to_owned(),
        hardware_kind: Some(HardwareKind::Speaker.into()),
        via: Some(PlayedVia::Upnp.into()),
        ..at.listen(key, track, start, played_ms)
    }
}

/// Each player endpoint: its name, its player and its server.
fn endpoints(library: &LibraryStore) -> Vec<(String, Id, Id)> {
    library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT e.name, e.player_uuid, s.public_uuid FROM history_endpoint e
                 JOIN server s ON s.id = e.server_id WHERE e.kind = 'player' ORDER BY e.id",
            )?;
            let rows = statement.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    Id::from_bytes(row.get(1)?),
                    Id::from_bytes(row.get(2)?),
                ))
            })?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

/// What each listen says it was rendered on, by the endpoint that reported it.
fn rendered(library: &LibraryStore) -> Vec<String> {
    library
        .read(|connection| {
            let mut statement = connection.prepare(
                "SELECT e.name || ' ' || json_extract(o.record, '$.copyKind') || ' '
                        || coalesce(json_extract(o.record, '$.hardwareKind'), '-') || ' '
                        || coalesce(json_extract(o.record, '$.via'), '-')
                 FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.kind = 'capture'
                 ORDER BY o.id",
            )?;
            let rows = statement.query_map([], |row| row.get(0))?;
            Ok(rows.collect::<Result<_, _>>()?)
        })
        .unwrap()
}

fn ingest_from(library: &LibraryStore, record: &ListenRecord) -> Result<Ingested, Error> {
    library.history().ingest_listen(
        record,
        SendStamps {
            sent_at_ms: record.ended_at_ms,
            sent_mono_ms: record.ended_mono_ms.unwrap(),
            sent_boot: record.boot_id.into(),
        },
        None,
    )
}

#[test]
fn an_external_player_has_an_endpoint_of_its_own_named_as_it_is_called() {
    let at = library();
    let own = at.server.server_id;
    let ensure = |server, player, name: &str| {
        at.library
            .history()
            .ensure_external_player(server, player, name)
    };
    let revision = || at.library.meta().unwrap().revision;
    let before = revision();
    ensure(own, KITCHEN, "Kitchen").unwrap();
    assert_eq!(revision(), before + 1);
    // Called the same again, it takes no revision.
    ensure(own, KITCHEN, "Kitchen").unwrap();
    assert_eq!(revision(), before + 1);
    ensure(own, KITCHEN, "Kitchen speaker").unwrap();
    assert_eq!(
        endpoints(&at.library),
        [
            ("player".to_owned(), own, own),
            ("Kitchen speaker".to_owned(), KITCHEN, own)
        ]
    );
    // A server's own player is not one, nor one of a server this library
    // does not know, nor another server's.
    assert!(matches!(ensure(own, own, "Desk"), Err(Error::Invalid(_))));
    let desk = Id::from_bytes([0x0d; 16]);
    assert!(matches!(
        ensure(desk, Id::from_bytes([0xe6; 16]), "Attic"),
        Err(Error::NotFound(_))
    ));
    at.library.register_server(desk, "attic", None).unwrap();
    assert!(matches!(
        ensure(desk, KITCHEN, "Kitchen"),
        Err(Error::Invalid(_))
    ));
    // Registered again, a server keeps the one player that is its own.
    at.library.register_server(own, "desk", None).unwrap();
    assert_eq!(
        endpoints(&at.library)
            .iter()
            .filter(|(_, player, _)| *player == own)
            .count(),
        1
    );
}

#[test]
fn a_listen_on_an_external_player_is_kept_at_its_endpoint_and_taken_once() {
    let at = library();
    let own = at.server.server_id;
    at.library
        .history()
        .ensure_external_player(own, KITCHEN, "Kitchen")
        .unwrap();
    let here = at.listen(1, 0, T0, 240_000);
    let there = on_device(&at, 2, 1, T0 + 10 * MINUTE, 300_000);
    for record in [&here, &there] {
        assert!(matches!(
            at.send(record, PlayRule::CURRENT),
            Ingested::Stored(_)
        ));
        assert_eq!(at.send(record, PlayRule::CURRENT), Ingested::Duplicate);
    }
    assert_eq!(
        rendered(&at.library),
        ["player master - -", "Kitchen stream_master speaker upnp"]
    );
    // A capture keeps its ID as its public ID, so the same listen ID at the
    // other endpoint is refused, and nothing is written.
    let reused = on_device(&at, 1, 0, T0 + 30 * MINUTE, 240_000);
    let stamps = at.stamps(&reused);
    let refused = ingest_listen_by(&at.library.history(), &reused, stamps, PlayRule::CURRENT);
    assert!(
        matches!(refused, Err(Error::CommandMismatch { .. })),
        "{refused:?}"
    );
    // And with another payload at its own, a conflict.
    let mut same_key = there.clone();
    same_key.seek_count = 4;
    assert_eq!(at.send(&same_key, PlayRule::CURRENT), Ingested::Conflict);
    assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);

    // A listen of a server's own player says nothing of any of it, as it
    // did before there were others.
    let payload: String = at
        .library
        .read(|connection| {
            Ok(connection.query_row(
                "SELECT record FROM history_observation WHERE id = 1",
                [],
                |row| row.get(0),
            )?)
        })
        .unwrap();
    for word in ["\"playerId\"", "hardwareKind", "via"] {
        assert!(!payload.contains(word), "{payload}");
    }

    let scratch = crate::testing::Scratch::new();
    at.library
        .history()
        .export_record(scratch.path(), T0 + 99 * MINUTE)
        .unwrap();
    let read = |file: &str| std::fs::read_to_string(scratch.path().join(file)).unwrap();
    let manifest: serde_json::Value = serde_json::from_str(&read("manifest.json")).unwrap();
    let kitchen = manifest["endpoints"]
        .as_array()
        .unwrap()
        .iter()
        .find(|endpoint| endpoint["name"] == "Kitchen")
        .unwrap();
    assert_eq!(
        kitchen["playerId"],
        ritornel_contract::PlayerId::from(KITCHEN).to_string()
    );
    assert_eq!(
        kitchen["serverId"],
        ritornel_contract::ServerId::from(own).to_string()
    );
    let listens: Vec<serde_json::Value> = read("observations.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(listens[0]["capture"].get("hardwareKind"), None);
    assert_eq!(listens[1]["endpointId"], kitchen["endpointId"]);
    assert_eq!(listens[1]["capture"]["copyKind"], "stream_master");
    assert_eq!(listens[1]["capture"]["hardwareKind"], "speaker");
    assert_eq!(listens[1]["capture"]["via"], "upnp");
}

#[test]
fn a_listen_is_refused_at_another_servers_player_and_taken_where_its_endpoint_is_not_there_yet() {
    let at = library();
    let own = at.server.server_id;
    let desk = Id::from_bytes([0x0d; 16]);
    at.library.register_server(desk, "attic", None).unwrap();
    // As after a restore from a backup older than the endpoint.
    let there = on_device(&at, 1, 0, T0, 240_000);
    assert!(matches!(
        ingest_from(&at.library, &there),
        Ok(Ingested::Stored(_))
    ));
    assert_eq!(
        endpoints(&at.library).last(),
        Some(&("player".to_owned(), KITCHEN, own))
    );
    at.library
        .history()
        .ensure_external_player(own, KITCHEN, "Kitchen")
        .unwrap();
    assert_eq!(
        endpoints(&at.library).last(),
        Some(&("Kitchen".to_owned(), KITCHEN, own))
    );
    for wrong in [
        // Another server's external player, and another server itself.
        ListenRecord {
            played_on_server_id: desk.into(),
            ..on_device(&at, 2, 0, T0, 240_000)
        },
        ListenRecord {
            player_id: Some(own.into()),
            played_on_server_id: desk.into(),
            ..on_device(&at, 3, 0, T0, 240_000)
        },
        // A server this library does not know.
        ListenRecord {
            played_on_server_id: Id::from_bytes([0x0f; 16]).into(),
            ..on_device(&at, 4, 0, T0, 240_000)
        },
        ListenRecord {
            copy_kind: "borrowed".to_owned(),
            ..on_device(&at, 5, 0, T0, 240_000)
        },
    ] {
        assert!(
            matches!(ingest_from(&at.library, &wrong), Err(Error::BadListen(_))),
            "{wrong:?}"
        );
    }
    assert_eq!(
        at.count("SELECT count(*) FROM history_observation WHERE kind = 'capture'"),
        1
    );
}

/// One track begun at a satellite's player, carried on at an external
/// player and finished at the hub's own, whichever listen arrives first.
#[test]
fn a_listen_carried_on_between_players_is_one_play_whatever_order_they_arrive_in() {
    for order in [[0, 1, 2], [2, 1, 0], [1, 0, 2]] {
        let at = library();
        let desk = Id::from_bytes([0x0d; 16]);
        at.library.register_server(desk, "attic", None).unwrap();
        at.library
            .history()
            .ensure_external_player(at.server.server_id, KITCHEN, "Kitchen")
            .unwrap();
        let part = |record: ListenRecord, from: i64, to: i64| ListenRecord {
            start_position_ms: from,
            end_position_ms: to,
            max_position_ms: to,
            heard_ranges: vec![[from, to]],
            ..record
        };
        let mut first = part(at.listen(1, 0, T0, 80_000), 0, 80_000);
        first.played_on_server_id = desk.into();
        first.end_reason = "stopped".to_owned();
        let mut second = part(on_device(&at, 2, 0, T0 + 82_000, 80_000), 80_000, 160_000);
        second.continues_observation_id = Some(first.observation_id);
        second.start_reason = "resume".to_owned();
        second.end_reason = "stopped".to_owned();
        let mut third = part(at.listen(3, 0, T0 + 164_000, 80_000), 160_000, 240_000);
        third.continues_observation_id = Some(second.observation_id);
        third.start_reason = "resume".to_owned();
        let records = [first, second, third];
        for at_index in order {
            assert!(matches!(
                at.send(&records[at_index], PlayRule::CURRENT),
                Ingested::Stored(_)
            ));
        }
        let [play] = <[PlayRow; 1]>::try_from(
            at.library
                .history()
                .recent_plays(at.listener, 10, None)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(play.played_ms, Some(240_000));
        assert_eq!(
            play.listens
                .iter()
                .map(|listen| listen.listen_id)
                .collect::<Vec<_>>(),
            records.map(|record| Id::from(record.observation_id)),
            "{order:?}"
        );
        assert_eq!(at.rebuild(PlayRule::CURRENT, true).changed, 0);
    }
}

#[test]
fn endpoint_names_one_player_only_when_it_is_a_player() {
    let at = library();
    at.library
        .history()
        .ensure_external_player(at.server.server_id, KITCHEN, "Kitchen")
        .unwrap();
    at.send(&at.listen(1, 0, T0, 240_000), PlayRule::CURRENT);
    at.library
        .write(
            WriteRequest {
                method: "test.service",
                command: None,
                client: None,
            }
            .scoped(WriteScope::NonCatalog, InvalidationSet::NONE),
            |write| {
                write.connection().execute(
                    "INSERT INTO history_endpoint (public_uuid, kind, name, rev)
                     VALUES (randomblob(16), 'service', 'Invented service', 1)",
                    [],
                )?;
                Ok(String::new())
            },
        )
        .unwrap();
    let player = at.count("SELECT min(id) FROM history_endpoint WHERE kind = 'player'");
    let service = at.count("SELECT id FROM history_endpoint WHERE kind = 'service'");
    let server = at.count("SELECT id FROM server LIMIT 1");
    let refused = [
        // A second endpoint of one player, one that names none, and another
        // kind that does.
        format!(
            "INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev, player_uuid)
             VALUES (randomblob(16), 'player', {server}, 'again', 1, (SELECT player_uuid
               FROM history_endpoint WHERE id = {player}))"
        ),
        format!(
            "INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev)
             VALUES (randomblob(16), 'player', {server}, 'nobody', 1)"
        ),
        "INSERT INTO history_endpoint (public_uuid, kind, name, rev, player_uuid)
         VALUES (randomblob(16), 'service', 'x', 1, randomblob(16))"
            .to_owned(),
        format!(
            "INSERT INTO history_endpoint (public_uuid, kind, server_id, name, rev, player_uuid)
             VALUES (randomblob(16), 'player', {server}, 'short', 1, x'01')"
        ),
        // One that stops naming its player, or becomes another kind, and
        // another kind that comes to name one.
        format!("UPDATE history_endpoint SET player_uuid = NULL WHERE id = {player}"),
        format!("UPDATE history_endpoint SET kind = 'import' WHERE id = {player}"),
        format!("UPDATE history_endpoint SET player_uuid = randomblob(16) WHERE id = {service}"),
        format!(
            "UPDATE history_endpoint SET kind = 'player', server_id = {server}
             WHERE id = {service}"
        ),
        // A listen is still immutable.
        "UPDATE history_observation SET record = '{}' WHERE kind = 'capture'".to_owned(),
    ];
    for sql in refused {
        let outcome = at.library.write(
            WriteRequest {
                method: "test.refused",
                command: None,
                client: None,
            }
            .scoped(WriteScope::Arbitrary, InvalidationSet::ALL_VISIBLE),
            {
                let sql = sql.clone();
                move |write| {
                    write.connection().execute(&sql, [])?;
                    Ok(String::new())
                }
            },
        );
        assert!(outcome.is_err(), "{sql}");
    }
}
