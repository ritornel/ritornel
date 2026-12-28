//! Who a write of the library is attributed to: the session that made the
//! call and what kind of thing holds it, whichever credential opened it.
//! Real servers inside the test, on a library of the audio fixtures, with
//! what they wrote read from their databases.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use ritornel_client::Client;
use ritornel_client::contract::methods::{
    CurationApply, HistorySetTimeZones, HistoryTimeZones, ImportsRun, ImportsStage, JobsGet,
    LibraryCreate, LibraryScan, LibrarySetRating, LinkInvite, LinkManage, Method, QueueEdit,
    SourcesAdd, SourcesList,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, CurationApplyParams, ErrorCode, HelloParams, Id, ImportAction,
    ImportsRunParams, ImportsStageParams, JobGetParams, JobState, KeepApartParams,
    LibraryCreateParams, LinkInviteParams, LinkManageParams, NoParams, PermissionSet, PlaySource,
    QueueAddParams, QueueEditParams, QueuePlace, RatingSetParams, ScanStartParams,
    SetTimeZonesParams, SourcesAddParams, SpotifyStream, TimeZonePeriod, TokenRole, UndoParams,
};
use ritornel_engine::{OsEntropy, SubjectKind, SystemClock};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};
use rusqlite::{Connection, types::Value};

use super::support::{Running, Scratch, Via, album, bounded, key, token_in};

/// Who a row says made it: its kind, and the session it was made through.
type Who = (String, Option<[u8; 16]>);

fn who(kind: &str, session: Id) -> Who {
    (kind.to_owned(), Some(*session.as_bytes()))
}

fn library(data_dir: &Path) -> Connection {
    Connection::open(data_dir.join("library.db")).unwrap()
}

/// The public ID of the session of `server.db` that `condition` finds.
fn session(data_dir: &Path, condition: &str) -> Id {
    let server = Connection::open(data_dir.join("server.db")).unwrap();
    Id::from_bytes(
        server
            .query_row(
                &format!(
                    "SELECT public_uuid FROM session WHERE revoked_at_ms IS NULL AND {condition}"
                ),
                [],
                |row| row.get(0),
            )
            .unwrap(),
    )
}

fn local_owner(data_dir: &Path) -> Id {
    session(
        data_dir,
        "peer_server_uuid IS NULL AND label = 'local owner'",
    )
}

/// Issues a session in a server's `server.db`, as a token of its own, and
/// returns its public ID.
fn issue(data_dir: &Path, byte: u8, kind: &str, role: &str) -> Id {
    let id = Id::from_bytes([byte; 16]);
    Connection::open(data_dir.join("server.db"))
        .unwrap()
        .execute(
            "INSERT INTO session (public_uuid, actor_kind, label, role, secret_token_hash, created_at_ms)
             VALUES (?1, ?2, 'a token', ?3, ?4, 0)",
            (id.as_bytes(), kind, role, [byte; 32]),
        )
        .unwrap();
    id
}

fn hello(name: &str) -> HelloParams {
    HelloParams {
        presence: None,
        name: name.to_owned(),
        kind: ClientKind::Cli,
        version: "1".to_owned(),
        contract_version: CONTRACT_VERSION,
        min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
    }
}

/// A client of the session `client` names.
async fn as_client(server: &Server, session: Id, kind: SubjectKind) -> Client {
    let client = ritornel_engine::Client { session, kind };
    let (outgoing, incoming) =
        server.connect_in_memory_as(client, PermissionSet::for_role(&TokenRole::Personal));
    let client = Client::over_memory(outgoing, incoming);
    client.hello(&hello("attribution-test")).await.unwrap();
    client
}

/// The newest row of `table`, as who it says made it.
fn newest(data_dir: &Path, table: &str) -> Who {
    library(data_dir)
        .query_row(
            &format!("SELECT actor_kind, actor_session_uuid FROM {table} ORDER BY id DESC LIMIT 1"),
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Who the newest library revision of `M` was made for.
fn revised<M: Method>(data_dir: &Path) -> Who {
    revised_as(data_dir, M::NAME)
}

/// Who the newest library revision written as `method` was made for.
fn revised_as(data_dir: &Path, method: &str) -> Who {
    library(data_dir)
        .query_row(
            "SELECT actor_kind, actor_session_uuid FROM library_revision
             WHERE method = ?1 ORDER BY rev DESC LIMIT 1",
            [method],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Gives the server `client` is of a library of two albums, scanned.
async fn scanned(scratch: &Scratch, client: &Client) {
    let folder = album(scratch);
    let other = folder.join("Field Notes/01.flac");
    std::fs::create_dir_all(other.parent().unwrap()).unwrap();
    let fixtures = Path::new("../../fixtures/audio");
    std::fs::copy(fixtures.join("b.no-artist.flac"), other).unwrap();
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    let job = client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    until_ended(client, job.job_id.into()).await;
}

/// The public ID of the first row of `table`.
fn row(data_dir: &Path, table: &str) -> Id {
    Id::from_bytes(
        library(data_dir)
            .query_row(
                &format!("SELECT public_uuid FROM {table} ORDER BY id LIMIT 1"),
                [],
                |row| row.get(0),
            )
            .unwrap(),
    )
}

/// Two releases that each have files.
fn two_releases(data_dir: &Path) -> Vec<Id> {
    let releases: Vec<Id> = library(data_dir)
        .prepare(
            "SELECT DISTINCT rel.public_uuid FROM placement a
             JOIN source_item si ON si.id = a.source_item_id AND si.item_kind = 'file'
             JOIN track ta ON ta.id = a.track_id
             JOIN release rel ON rel.id = ta.release_id
             WHERE si.retired_at_ms IS NULL
             ORDER BY rel.id LIMIT 2",
        )
        .unwrap()
        .query_map([], |row| row.get(0).map(Id::from_bytes))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(releases.len(), 2);
    releases
}

async fn until_ended(client: &Client, job: Id) {
    loop {
        let found = client
            .call::<JobsGet>(&JobGetParams { job_id: job.into() })
            .await
            .unwrap()
            .job;
        if found.state.ended() {
            assert_eq!(found.state, JobState::Succeeded, "{:?}", found.error);
            return;
        }
        // sleep: between looks at the job; the test's WAIT bounds them.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Makes one write of each kind as `client`, and checks that the library of
/// `data_dir` says `by` made each: a rating, a correction and its undo, the
/// zones, and an import applied and undone by its job.
async fn writes_are_attributed(client: &Client, data_dir: &Path, by: &Who) {
    client
        .call::<LibrarySetRating>(&RatingSetParams {
            command_id: key().into(),
            recording_id: (row(data_dir, "recording")).into(),
            rating: Some(80),
        })
        .await
        .unwrap();
    assert_eq!(&newest(data_dir, "listener_rating"), by);
    assert_eq!(&revised::<LibrarySetRating>(data_dir), by);

    let kept = client
        .call::<CurationApply>(&CurationApplyParams::KeepApart(KeepApartParams {
            command_id: key().into(),
            artist_ids: Vec::new(),
            release_ids: two_releases(data_dir)
                .into_iter()
                .map(Into::into)
                .collect::<Vec<_>>(),
        }))
        .await
        .unwrap();
    assert_eq!(&newest(data_dir, "curation_decision"), by);
    assert_eq!(&revised::<CurationApply>(data_dir), by);
    client
        .call::<CurationApply>(&CurationApplyParams::Undo(UndoParams {
            command_id: key().into(),
            decision_ids: kept
                .answers
                .iter()
                .map(|answer| answer.decision_id)
                .collect(),
        }))
        .await
        .unwrap();
    assert_eq!(&newest(data_dir, "curation_decision"), by);
    assert_eq!(&revised::<CurationApply>(data_dir), by);

    let zones = client.call::<HistoryTimeZones>(&NoParams {}).await.unwrap();
    client
        .call::<HistorySetTimeZones>(&SetTimeZonesParams {
            command_id: key().into(),
            periods: vec![TimeZonePeriod {
                zone_name: "Europe/London".to_owned(),
                from_date: None,
                until_date: None,
            }],
            expected_revision: Some(zones.revision),
        })
        .await
        .unwrap();
    assert_eq!(&revised::<HistorySetTimeZones>(data_dir), by);

    let run = key();
    client
        .call::<ImportsStage>(&ImportsStageParams {
            command_id: key().into(),
            import_run_id: run.into(),
            piece: 0,
            pieces: 1,
            reader: "ritornelctl 0.1.0".to_owned(),
            streams: vec![stream()],
        })
        .await
        .unwrap();
    let params = || ImportsRunParams {
        command_id: key().into(),
        action: ImportAction::DryRun,
        import_run_id: run.into(),
    };
    let job = client
        .call::<ImportsRun>(&ImportsRunParams {
            action: ImportAction::DryRun,
            ..params()
        })
        .await
        .unwrap()
        .job;
    until_ended(client, job.job_id.into()).await;
    let job = client
        .call::<ImportsRun>(&ImportsRunParams {
            action: ImportAction::Apply,
            ..params()
        })
        .await
        .unwrap()
        .job;
    until_ended(client, job.job_id.into()).await;
    let asked: Option<[u8; 16]> = library(data_dir)
        .query_row(
            "SELECT session_uuid FROM import_run ORDER BY id DESC LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(asked, by.1);
    assert_eq!(&revised_as(data_dir, "imports.apply"), by);
    let job = client
        .call::<ImportsRun>(&ImportsRunParams {
            action: ImportAction::Undo,
            ..params()
        })
        .await
        .unwrap()
        .job;
    until_ended(client, job.job_id.into()).await;
    assert_eq!(&revised_as(data_dir, "imports.undo"), by);

    // Each job names the session too, in the hub's own database.
    let jobs: BTreeSet<Vec<u8>> = Connection::open(data_dir.join("server.db"))
        .unwrap()
        .prepare(
            "SELECT s.public_uuid FROM job j JOIN session s ON s.id = j.created_by_session_id
             WHERE j.target_uuid = ?1",
        )
        .unwrap()
        .query_map([run.as_bytes()], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(jobs, BTreeSet::from([by.1.unwrap().to_vec()]));
}

fn stream() -> SpotifyStream {
    serde_json::from_value(serde_json::json!({
        "endedAtMs": 1_552_684_449_000_i64, "playedMs": 221_000,
        "trackUri": "spotify:track:0000000000000000000001", "title": "Low Tide",
        "artist": "Calla Brandt",
    }))
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_token_and_an_agent_are_attributed_by_their_own_sessions_and_never_the_local_owners() {
    bounded(async {
        let running = Running::start("ritornel-attribution-").await;
        let data_dir = running.data_dir();
        let token = issue(&data_dir, 0x7a, "person", "personal");
        let agent = issue(&data_dir, 0x7b, "agent", "personal");
        let owner = local_owner(&data_dir);
        assert!(![token, agent].contains(&owner));

        let client = running.greeted(Via::Socket).await;
        scanned(&running.scratch, &client).await;
        for via in [Via::Socket, Via::Memory] {
            let client = running.greeted(via).await;
            writes_are_attributed(&client, &data_dir, &who("person", owner)).await;
        }
        let client = as_client(&running.server, token, SubjectKind::Person).await;
        writes_are_attributed(&client, &data_dir, &who("person", token)).await;
        let client = as_client(&running.server, agent, SubjectKind::Agent).await;
        writes_are_attributed(&client, &data_dir, &who("agent", agent)).await;
        running.server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_retry_by_another_session_replays_the_receipt_and_leaves_the_first_one_named() {
    bounded(async {
        let running = Running::start("ritornel-attribution-").await;
        let data_dir = running.data_dir();
        let agent = issue(&data_dir, 0x7b, "agent", "personal");
        let owner = running.greeted(Via::Socket).await;
        scanned(&running.scratch, &owner).await;
        let agent_client = as_client(&running.server, agent, SubjectKind::Agent).await;
        let rating = RatingSetParams {
            command_id: key().into(),
            recording_id: (row(&data_dir, "recording")).into(),
            rating: Some(60),
        };
        let first = agent_client
            .call::<LibrarySetRating>(&rating)
            .await
            .unwrap();
        let again = owner.call::<LibrarySetRating>(&rating).await.unwrap();
        assert_eq!(first, again);
        assert_eq!(newest(&data_dir, "listener_rating"), who("agent", agent));
        running.server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rating_left_out_is_refused_and_a_null_one_takes_the_stars_away() {
    bounded(async {
        let running = Running::start("ritornel-rating-").await;
        let data_dir = running.data_dir();
        let owner = running.greeted(Via::Socket).await;
        scanned(&running.scratch, &owner).await;
        let recording = row(&data_dir, "recording");
        let params = |rating| {
            let command_id = key().into();
            let recording_id = recording.into();
            let params = RatingSetParams {
                command_id,
                recording_id,
                rating,
            };
            serde_json::to_value(params).unwrap()
        };
        let stars = || {
            library(&data_dir)
                .query_row(
                    "SELECT value, cleared FROM listener_rating ORDER BY id DESC LIMIT 1",
                    [],
                    |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, i64>(1)?)),
                )
                .unwrap()
        };
        let rate = |params| owner.call_raw(LibrarySetRating::NAME, params);
        rate(params(Some(60))).await.unwrap();
        assert_eq!(stars(), (Some(60), 0));
        let mut forgot = params(None);
        forgot.as_object_mut().unwrap().remove("rating");
        let refused = rate(forgot).await.unwrap_err();
        let invalid = matches!(&refused, ritornel_client::Error::Call(error)
            if error.kind() == ErrorCode::Invalid);
        assert!(invalid, "{refused}");
        assert_eq!(stars(), (Some(60), 0));
        rate(params(None)).await.unwrap();
        assert_eq!(stars(), (None, 1));
        running.server.stop().await.unwrap();
    })
    .await;
}

async fn start(data_dir: &Path) -> Server {
    Server::start(
        HeldDir::take(data_dir.to_owned()).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
    )
    .await
    .unwrap()
}

/// A client of `server` with its local credential, that has said hello.
async fn local(server: &Server, data_dir: &Path) -> Client {
    let credential = ritornel_client::Credential::new(token_in(data_dir));
    let client = Client::connect(server.endpoint(), &credential)
        .await
        .unwrap();
    client.hello(&hello("attribution-test")).await.unwrap();
    client
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_satellite_sends_is_attributed_to_the_satellite_by_its_link_session() {
    bounded(async {
        let scratch = Scratch::new("ritornel-attribution-");
        let (hub_dir, desk_dir) = (scratch.0.join("hub"), scratch.0.join("desk"));
        let hub = start(&hub_dir).await;
        let hub_client = local(&hub, &hub_dir).await;
        scanned(&scratch, &hub_client).await;
        let desk = start(&desk_dir).await;
        let desk_client = local(&desk, &desk_dir).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![hub.endpoint().to_string()],
                role: Some(TokenRole::Personal),
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        desk_client
            .call::<LinkManage>(&LinkManageParams::Join {
                command_id: key().into(),
                link,
            })
            .await
            .unwrap();

        // Through the satellite, its own client's calls reach the hub as
        // the satellite's, under the session the hub issued it.
        let linked = session(&hub_dir, "peer_server_uuid IS NOT NULL");
        assert_ne!(linked, local_owner(&hub_dir));
        writes_are_attributed(&desk_client, &hub_dir, &who("server", linked)).await;

        // The hub's own client is still the hub's local owner.
        let owner = local_owner(&hub_dir);
        writes_are_attributed(&hub_client, &hub_dir, &who("person", owner)).await;

        // A scan the satellite asks for is a job of its session; what the
        // scan writes is the server's own work.
        let sources = hub_client.call::<SourcesList>(&NoParams {}).await.unwrap();
        let job = desk_client
            .call::<LibraryScan>(&ScanStartParams {
                command_id: key().into(),
                source_id: sources.sources[0].source_id,
            })
            .await
            .unwrap()
            .job;
        let asked: Value = Connection::open(hub_dir.join("server.db"))
            .unwrap()
            .query_row(
                "SELECT s.public_uuid FROM job j JOIN session s ON s.id = j.created_by_session_id
                 WHERE j.public_uuid = ?1",
                [job.job_id.as_bytes()],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(asked, Value::Blob(linked.as_bytes().to_vec()));

        desk.stop().await.unwrap();
        hub.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn zones_decided_on_a_revision_they_have_moved_past_are_refused_and_the_current_one_is_said()
{
    bounded(async {
        let running = Running::start("ritornel-attribution-").await;
        let client = running.greeted(Via::Socket).await;
        client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let set = |idempotency_key: Id, zone: &str, expected_revision: Option<u64>| {
            let params = SetTimeZonesParams {
                command_id: idempotency_key.into(),
                periods: vec![TimeZonePeriod {
                    zone_name: zone.to_owned(),
                    from_date: None,
                    until_date: None,
                }],
                expected_revision,
            };
            let client = &client;
            async move { client.call::<HistorySetTimeZones>(&params).await }
        };
        let read = async || client.call::<HistoryTimeZones>(&NoParams {}).await.unwrap();

        assert_eq!(read().await.revision, 0);
        let first_key = key();
        let first = set(first_key, "Europe/London", Some(0)).await.unwrap();
        let after_first = read().await;
        assert!(after_first.revision > 0);
        set(key(), "Europe/Paris", Some(after_first.revision))
            .await
            .unwrap();
        let after_second = read().await;

        let Err(ritornel_client::Error::Call(refused)) =
            set(key(), "Asia/Tokyo", Some(after_first.revision)).await
        else {
            panic!("a stale set is refused");
        };
        assert_eq!(refused.data.code, ErrorCode::Conflict);
        assert_eq!(
            refused.data.details["currentRevision"],
            after_second.revision
        );
        assert_eq!(read().await, after_second);

        // Sent again, a command carried out before is answered as it was;
        // its key with another revision is another request.
        assert_eq!(
            set(first_key, "Europe/London", Some(0)).await.unwrap(),
            first
        );
        let Err(ritornel_client::Error::Call(refused)) =
            set(first_key, "Europe/London", Some(after_second.revision)).await
        else {
            panic!("a key names one request");
        };
        assert_eq!(refused.data.code, ErrorCode::IdempotencyMismatch);
        assert_eq!(read().await, after_second);

        // One that names no revision replaces what is there.
        set(key(), "Asia/Tokyo", None).await.unwrap();
        assert_eq!(read().await.periods[0].zone_name, "Asia/Tokyo");
        drop(client);
        running.server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn what_an_agent_queues_names_the_agents_session() {
    bounded(async {
        let scratch = Scratch::new("ritornel-attribution-");
        let data_dir = scratch.data_dir();
        let server = Server::start_run(
            HeldDir::take(data_dir.clone()).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds::default(),
            Run {
                playback: PlaybackRun {
                    output: Some(Output::Null { speed: 1 }),
                    ..PlaybackRun::default()
                },
                ..Run::default()
            },
        )
        .await
        .unwrap();
        let agent = issue(&data_dir, 0x7b, "agent", "personal");
        scanned(&scratch, &local(&server, &data_dir).await).await;
        let client = as_client(&server, agent, SubjectKind::Agent).await;
        client
            .call::<QueueEdit>(&QueueEditParams::Add(QueueAddParams {
                player_id: None,
                command_id: key().into(),
                source: PlaySource::Tracks {
                    track_ids: vec![(row(&data_dir, "track")).into()],
                },
                place: QueuePlace::End,
                context: None,
                play_if_empty: None,
                expected_revision: None,
            }))
            .await
            .unwrap();
        let queued: [u8; 16] = Connection::open(data_dir.join("server.db"))
            .unwrap()
            .query_row(
                "SELECT s.public_uuid FROM queue_entry q JOIN session s ON s.id = q.added_by_session_id",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(Id::from_bytes(queued), agent);
        server.stop().await.unwrap();
    })
    .await;
}
