//! A hub and a network speaker it was told of: the hub is a real server on
//! loopback, its own player on the null output, and the speaker a UPnP
//! renderer in the test process ([`speaker`]). See "External players" in
//! docs/internals/playback.md.

use ritornel_contract::{CommandId, PlayerId, QueueEntryId, TrackId};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ritornel_client::contract::methods::{
    LibraryCreate, LibraryScan, LibrarySetRating, ListOpen, PlaybackGet, PlaybackMove,
    PlayersListCall, QueueWindow, SourcesAdd,
};
use ritornel_client::contract::{
    CONTRACT_VERSION, ClientKind, Event, HelloParams, Id, LibraryCreateParams, ListKind,
    ListOpenParams, NoParams, OutputMode, OutputProblemReason, PlaybackGetParams,
    PlaybackMoveParams, PlaybackState, PlaybackStatus, PlayerInfo, PlayerKind, Query,
    QueueWindowParams, RatingSetParams, Row, ScanStartParams, SourcesAddParams, Topic, Window,
};
use ritornel_client::{Client, Credential};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_playback::{AudioRenderer, OutputOpener, RenderError};
use ritornel_server::{Bounds, HeldDir, Listen, Output, PlaybackRun, Run, Server};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};

use super::support::{Scratch, WAIT, bounded, key, lines, token_in};
use super::tone;
use speaker::{NAME, PLAYER, Speaker, TRACK_MS};

mod speaker;

const FIRST: &str = "Paper Kites";
const SECOND: &str = "River Stones";

/// Looks until `look` finds something.
async fn until<T, F: Future<Output = Option<T>>>(what: &str, look: impl Fn() -> F) -> T {
    let deadline = Instant::now() + WAIT;
    loop {
        if let Some(found) = look().await {
            return found;
        }
        assert!(Instant::now() < deadline, "never: {what}");
        // sleep: between looks at what the hub and the speaker do, with no
        // event for it.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// As [`until`], for something to hold.
async fn holds(what: &str, look: impl Fn() -> bool) {
    until(what, || async { look().then_some(()) }).await;
}

async fn greet(client: Client) -> Client {
    client
        .hello(&HelloParams {
            presence: None,
            name: "external-players-test".to_owned(),
            kind: ClientKind::Cli,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
        })
        .await
        .unwrap();
    client
}

/// A client of the server at `endpoint` with its local credential.
async fn client(data_dir: &Path, endpoint: std::net::SocketAddr) -> Client {
    let credential = Credential::new(token_in(data_dir));
    greet(Client::connect(endpoint, &credential).await.unwrap()).await
}

fn run() -> Run {
    Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 1 }),
            ..PlaybackRun::default()
        },
        ..Run::default()
    }
}

async fn start(data_dir: &Path, run: Run) -> Server {
    Server::start_run(
        HeldDir::take(data_dir.to_owned()).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        run,
    )
    .await
    .unwrap()
}

/// Makes a library of two tracks of [`TRACK_MS`], and says what they are.
async fn library(client: &mut Client, scratch: &Scratch) -> [Id; 2] {
    let folder = scratch.0.join("music");
    std::fs::create_dir_all(&folder).unwrap();
    let seconds = u32::try_from(TRACK_MS / 1000).unwrap();
    tone::write_aiff(&folder.join("01.aiff"), FIRST, "1", 440.0, seconds);
    tone::write_aiff(&folder.join("02.aiff"), SECOND, "2", 660.0, seconds);
    client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    let folder = folder.canonicalize().unwrap();
    let source = client
        .call::<SourcesAdd>(&SourcesAddParams {
            command_id: key().into(),
            name: "music".to_owned(),
            path: folder.to_str().unwrap().to_owned(),
        })
        .await
        .unwrap()
        .source;
    client.subscribe(&[Topic::Jobs]).await.unwrap();
    let job = client
        .call::<LibraryScan>(&ScanStartParams {
            command_id: key().into(),
            source_id: source.source_id,
        })
        .await
        .unwrap()
        .job;
    loop {
        if let Event::Jobs(event) = client.next_event().await.unwrap().unwrap()
            && event.job.job_id == job.job_id
            && event.job.state.ended()
        {
            break;
        }
    }
    client.unsubscribe(&[Topic::Jobs]).await.unwrap();
    let songs = client
        .call::<ListOpen>(&ListOpenParams {
            kind: ListKind::Songs,
            query: Query::default(),
            window: Some(Window {
                offset: 0,
                limit: 10,
            }),
            replaces: None,
        })
        .await
        .unwrap();
    [FIRST, SECOND].map(|title| {
        let of = songs.rows.iter().find_map(|row| match row {
            Row::Song(song) if song.title.as_deref() == Some(title) => Some(song.track_id.into()),
            _ => None,
        });
        of.unwrap()
    })
}

/// A hub with a library, and a speaker it was told of.
struct Hub {
    speaker: Speaker,
    server: Server,
    client: Client,
    tracks: [Id; 2],
    scratch: Scratch,
}

impl Hub {
    async fn new() -> Self {
        Self::with(run()).await
    }

    async fn with(run: Run) -> Self {
        let scratch = Scratch::new("ritornel-external-");
        let speaker = Speaker::new().await;
        let data_dir = scratch.data_dir();
        let run = Run {
            external_players: Some(vec![speaker.url.clone()]),
            ..run
        };
        let server = start(&data_dir, run).await;
        let mut client = client(&data_dir, server.endpoint()).await;
        let tracks = library(&mut client, &scratch).await;
        Self {
            speaker,
            server,
            client,
            tracks,
            scratch,
        }
    }

    async fn call(&self, method: &str, params: Value) -> Value {
        call(&self.client, method, params).await
    }

    async fn play(&self, player: Id) -> Value {
        let play = json!({
            "playerId": PlayerId::from(player),
            "source": { "type": "tracks", "trackIds": self.tracks.map(TrackId::from) },
        });
        self.call("playback.play", play).await
    }

    /// Plays to the speaker, and waits until it is heard there.
    async fn plays(&self) {
        self.found().await;
        self.play(PLAYER).await;
        self.heard(PLAYER).await;
    }

    async fn found(&self) -> PlayerInfo {
        found(&self.client).await
    }

    async fn state(&self, player: Id) -> PlaybackState {
        state(&self.client, player).await
    }

    /// Waits until `player` plays, a second or more on from where it was.
    async fn heard(&self, player: Id) -> PlaybackState {
        let from = self.state(player).await.position_ms;
        until("it is heard", || async {
            let state = self.state(player).await;
            let heard = state.status == PlaybackStatus::Playing;
            (heard && state.position_ms >= from + 1000).then_some(state)
        })
        .await
    }

    fn database(&self, name: &str) -> Connection {
        database(&self.scratch.data_dir(), name)
    }

    /// Waits for history to have `count` listens, and returns them.
    async fn listens(&self, count: usize) -> Vec<Listen1> {
        listens(&self.scratch.data_dir(), count).await
    }
}

async fn call(client: &Client, method: &str, mut params: Value) -> Value {
    params["commandId"] = json!(CommandId::from(key()));
    client
        .call_raw(method, params)
        .await
        .unwrap_or_else(|error| panic!("{method}: {error}"))
}

async fn state(client: &Client, player: Id) -> PlaybackState {
    let params = PlaybackGetParams {
        player_id: Some(player.into()),
    };
    client.call::<PlaybackGet>(&params).await.unwrap()
}

async fn row(client: &Client) -> Option<PlayerInfo> {
    let list = client.call::<PlayersListCall>(&NoParams {}).await.unwrap();
    list.players
        .into_iter()
        .find(|row| row.player_id == PLAYER.into())
}

async fn found(client: &Client) -> PlayerInfo {
    until("the speaker is listed", || async {
        row(client).await.filter(|row| row.reachable)
    })
    .await
}

fn database(data_dir: &Path, name: &str) -> Connection {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
    Connection::open_with_flags(data_dir.join(name), flags).unwrap()
}

fn count(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [PLAYER.as_bytes()], |row| row.get(0))
        .unwrap()
}

/// One listen, as history has it.
#[derive(Debug)]
struct Listen1 {
    id: Vec<u8>,
    /// The player whose endpoint it is at, and what that is called.
    player: Vec<u8>,
    endpoint: String,
    title: String,
    copy_kind: String,
    device_kind: Option<String>,
    via: Option<String>,
    output_name: Option<String>,
    platform: Option<String>,
    start_reason: String,
    end_reason: String,
    continues: Option<Vec<u8>>,
    ms_played: i64,
    end_position_ms: i64,
}

async fn listens(data_dir: &Path, count: usize) -> Vec<Listen1> {
    let db = database(data_dir, "library.db");
    let found = until(&format!("history has {count} listens"), || async {
        let mut statement = db
            .prepare(
                "SELECT o.external_key, e.player_uuid, e.name, o.record, o.continues_external_key
                 FROM history_observation o
                 JOIN history_endpoint e ON e.id = o.endpoint_id
                 WHERE o.kind = 'capture'
                 ORDER BY o.played_at_ms, o.id",
            )
            .unwrap();
        let rows = statement
            .query_map([], |row| {
                let record: Value = serde_json::from_str(&row.get::<_, String>(3)?).unwrap();
                let text = |key: &str| record[key].as_str().map(str::to_owned);
                let appearance: ritornel_client::contract::Id =
                    text("appearance").unwrap().parse().unwrap();
                Ok(Listen1 {
                    id: row.get(0)?,
                    player: row.get(1)?,
                    endpoint: row.get(2)?,
                    title: db.query_row(
                        "SELECT display_title FROM track WHERE public_uuid = ?1",
                        [appearance.as_bytes()],
                        |row| row.get(0),
                    )?,
                    copy_kind: text("copyKind").unwrap(),
                    device_kind: text("deviceKind"),
                    via: text("via"),
                    output_name: text("outputName"),
                    platform: text("platform"),
                    start_reason: text("startReason").unwrap(),
                    end_reason: text("endReason").unwrap(),
                    continues: row.get(4)?,
                    ms_played: record["msPlayed"].as_i64().unwrap(),
                    end_position_ms: record["endPositionMs"].as_i64().unwrap(),
                })
            })
            .unwrap();
        let listens: Vec<_> = rows.map(Result::unwrap).collect();
        (listens.len() >= count).then_some(listens)
    })
    .await;
    assert_eq!(found.len(), count, "{found:?}");
    found
}

impl Listen1 {
    /// Checks that it was heard on the speaker, from a file the hub sent it.
    fn was_on_the_speaker(&self) {
        assert_eq!(self.player, PLAYER.as_bytes(), "{self:?}");
        assert_eq!(self.endpoint, NAME);
        assert_eq!(self.copy_kind, "stream_master");
        assert_eq!(self.device_kind.as_deref(), Some("speaker"));
        assert_eq!(self.via.as_deref(), Some("upnp"));
        assert_eq!(self.output_name.as_deref(), Some(NAME));
        assert_eq!(self.platform, None);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_speaker_found_is_listed_and_nothing_is_kept_of_it_until_it_is_played_to() {
    bounded(async {
        let hub = Hub::new().await;
        let row = hub.found().await;
        assert_eq!(row.kind, PlayerKind::External);
        assert_eq!(row.server_id, hub.server.server_id().into());
        assert_eq!(
            (row.name.as_str(), row.is_local, row.fixed_volume),
            (NAME, false, true)
        );
        assert_eq!(row.status, Some(PlaybackStatus::Stopped));
        assert_eq!((row.title, row.external_source), (None, None));

        // Reading it keeps nothing either, and its volume is its own.
        let state = hub.state(PLAYER).await;
        assert_eq!(state.status, PlaybackStatus::Stopped);
        assert_eq!((state.volume, state.output.mode), (0.3, OutputMode::Direct));
        let window = QueueWindowParams {
            player_id: Some(PLAYER.into()),
            offset: 0,
            limit: None,
            order: None,
        };
        let queue = hub.client.call::<QueueWindow>(&window).await.unwrap();
        assert_eq!(queue.total, 0);
        let subscribed = json!({ "playerId": PlayerId::from(PLAYER), "topics": ["playback"] });
        hub.client
            .call_raw("events.subscribe", subscribed)
            .await
            .unwrap();
        // With no media session in this process there are no keys to point.
        let target = json!({ "playerId": PlayerId::from(PLAYER) });
        let target = hub.client.call_raw("playback.setMediaTarget", target).await;
        assert_eq!(target.unwrap(), json!({}));
        let unknown = json!({ "playerId": PlayerId::from(key()) });
        hub.client
            .call_raw("playback.setMediaTarget", unknown)
            .await
            .unwrap_err();
        // Nor does a call it cannot read.
        let nothing = json!({ "playerId": PlayerId::from(PLAYER) });
        hub.client
            .call_raw("playback.pause", nothing)
            .await
            .unwrap_err();

        let (server, library) = (hub.database("server.db"), hub.database("library.db"));
        let session = "SELECT count(*) FROM playback_session WHERE player_uuid = ?1";
        let endpoint = "SELECT count(*) FROM history_endpoint WHERE player_uuid = ?1";
        assert_eq!((count(&server, session), count(&library, endpoint)), (0, 0));
        hub.play(PLAYER).await;
        assert_eq!((count(&server, session), count(&library, endpoint)), (1, 1));
        hub.server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_speaker_fetches_each_track_and_runs_on_into_the_next() {
    bounded(async {
        let mut hub = Hub::new().await;
        hub.found().await;
        let topics = json!({
            "playerId": PlayerId::from(PLAYER),
            "topics": ["playback", "progress", "queue"],
        });
        hub.client
            .call_raw("events.subscribe", topics)
            .await
            .unwrap();
        hub.play(PLAYER).await;
        loop {
            let event = hub.client.next_event().await.unwrap().unwrap();
            if matches!(event, Event::List(_)) {
                continue;
            }
            assert_eq!(event.player(), Some(PLAYER), "{event:?}");
            if let Event::Progress(progress) = event
                && progress.playing
                && progress.position_ms > 0
            {
                break;
            }
        }
        let state = hub.state(PLAYER).await;
        assert_eq!(state.status, PlaybackStatus::Playing);
        assert_eq!(state.track.unwrap().title.as_deref(), Some(FIRST));
        assert_eq!(
            (state.output.name.as_str(), state.output.sample_rate_hz),
            (NAME, 8000)
        );
        let row = hub.found().await;
        assert_eq!(row.status, Some(PlaybackStatus::Playing));
        assert_eq!(row.title.as_deref(), Some(FIRST));
        assert_eq!(row.output.unwrap().name, NAME);
        // The hub's own player is another, and has nothing to say.
        let own = hub.state(hub.server.server_id()).await;
        assert_eq!((own.status, own.queue_length), (PlaybackStatus::Stopped, 0));

        let set = hub.speaker.calls("SetAVTransportURI");
        assert_eq!(set.len(), 1);
        assert!(set[0]["CurrentURIMetaData"].contains(FIRST));
        assert_eq!(hub.speaker.calls("Play").len(), 1);
        let fetched = hub.speaker.fetched().remove(0);
        assert!(set[0]["CurrentURI"].ends_with(&fetched.path));
        assert!(fetched.path.starts_with("/v1/stream/"));
        assert!(fetched.path.ends_with("/track.aiff"));
        let size = std::fs::metadata(hub.scratch.0.join("music/01.aiff"))
            .unwrap()
            .len();
        assert_eq!((fetched.status, fetched.bytes as u64), (206, size));
        assert!(
            fetched
                .head
                .contains(&format!("content-range: bytes 0-{}/{size}", size - 1))
        );

        // Near its end it is told of the next, and runs on into it.
        let near = json!({
            "playerId": PlayerId::from(PLAYER), "entryId": state.entry_id,
            "positionMs": TRACK_MS - 1000
        });
        hub.call("playback.seek", near).await;
        let next = |hub: &Hub| hub.speaker.calls("SetNextAVTransportURI").pop();
        holds("the next is queued behind the seek", || {
            !hub.speaker.calls("Seek").is_empty()
                && hub.speaker.next().is_some()
                && next(&hub).is_some_and(|set| set["NextURIMetaData"].contains(SECOND))
        })
        .await;
        until("it nears the end", || async {
            let state = hub.state(PLAYER).await;
            (state.position_ms + 1000 >= TRACK_MS).then_some(())
        })
        .await;
        hub.speaker.run_on();
        until("the next is the current track", || async {
            let state = hub.state(PLAYER).await;
            let title = state.track.and_then(|track| track.title);
            (title.as_deref() == Some(SECOND) && state.status == PlaybackStatus::Playing)
                .then_some(())
        })
        .await;
        // It went on by itself: the second was never loaded.
        assert_eq!(hub.speaker.calls("SetAVTransportURI").len(), 1);
        assert_eq!(hub.speaker.calls("Play").len(), 1);
        let first = hub.listens(1).await.remove(0);
        first.was_on_the_speaker();
        assert_eq!(
            (first.title.as_str(), first.end_reason.as_str()),
            (FIRST, "finished")
        );
        assert!(first.ms_played >= 1000, "{first:?}");

        // A stop tells the speaker to, and what was heard is kept.
        hub.heard(PLAYER).await;
        let scratch = hub.scratch;
        hub.server.stop().await.unwrap();
        assert_eq!(hub.speaker.calls("Stop").len(), 1);
        let second = listens(&scratch.data_dir(), 2).await.remove(1);
        second.was_on_the_speaker();
        assert_eq!(
            (second.title.as_str(), second.end_reason.as_str()),
            (SECOND, "shutdown")
        );
        assert_eq!(second.start_reason, "auto_advance");
    })
    .await;
}

#[cfg(feature = "lastfm")]
#[tokio::test(flavor = "multi_thread")]
async fn last_fm_is_told_what_the_speaker_plays_and_has_played() {
    use ritornel_lastfm::fake::{API_KEY, API_SECRET, FakeLastfm};
    bounded(async {
        let fake = FakeLastfm::start("someone", vec![]);
        let hub = Hub::with(Run {
            lastfm: ritornel_server::LastfmRun {
                credentials: Some(ritornel_lastfm::ApiCredentials::new(API_KEY, API_SECRET)),
                base_url: Some(fake.base_url()),
                ..Default::default()
            },
            ..run()
        })
        .await;
        fake.approve_after(0);
        let login = hub.client.call_raw("lastfm.signInStart", json!({})).await;
        let finish = json!({ "serviceAuthId": login.unwrap()["serviceAuthId"] });
        hub.call("lastfm.signInFinish", finish).await;
        // Nothing is sent before scrobbling is turned on.
        hub.plays().await;
        hub.heard(PLAYER).await;
        assert!(fake.now_playing().is_empty());
        hub.call("lastfm.setScrobbling", json!({ "on": true }))
            .await;
        let entry = hub.state(PLAYER).await.entry_id;
        let skip = json!({
            "playerId": PlayerId::from(PLAYER),
            "fromEntryId": entry,
            "direction": "next",
        });
        hub.call("playback.skip", skip).await;
        holds("Last.fm is told", || !fake.now_playing().is_empty()).await;
        let told = fake.now_playing().remove(0);
        assert_eq!(told["track"], SECOND);
        assert_eq!(told["artist"], "Invented Artist");
        // Half of it heard is a play, and is scrobbled once it ends.
        until("half of it is heard", || async {
            let state = hub.state(PLAYER).await;
            (state.position_ms > TRACK_MS / 2 + 1000).then_some(())
        })
        .await;
        hub.call(
            "playback.stop",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        holds("it is scrobbled", || !fake.scrobbled().is_empty()).await;
        let scrobbled = fake.scrobbled();
        assert_eq!(scrobbled.len(), 1, "{scrobbled:?}");
        assert_eq!(scrobbled[0].title, SECOND);
        hub.server.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_to_the_speaker_and_back_carries_the_queue_and_one_chain_of_listens() {
    bounded(async {
        let hub = Hub::new().await;
        let own = hub.server.server_id();
        hub.found().await;
        hub.play(own).await;
        let before = hub.heard(own).await;
        let entry = before.entry_id.unwrap();
        let moves = |from: Id, to: Id| {
            json!({
                "from": PlayerId::from(from),
                "to": PlayerId::from(to),
                "entryId": QueueEntryId::from(entry),
            })
        };
        hub.call("playback.move", moves(own, PLAYER)).await;

        let there = hub.heard(PLAYER).await;
        assert_eq!((there.entry_id, there.queue_length), (Some(entry), 2));
        assert!(there.position_ms >= before.position_ms);
        // It begins where the hub's player was, once it plays.
        let sought = hub.speaker.calls("Seek").remove(0);
        assert_eq!(sought["Unit"], "REL_TIME");
        assert_ne!(sought["Target"], "00:00:00");
        until("the hub's player lets the queue go", || async {
            let state = hub.state(own).await;
            (state.queue_length == 0).then_some(())
        })
        .await;
        let first = hub.listens(1).await.remove(0);
        assert_eq!(first.player, own.as_bytes());
        assert_eq!((&*first.copy_kind, first.via.as_deref()), ("master", None),);
        assert!(first.device_kind.is_none());
        assert!(first.platform.is_some());
        assert!(first.output_name.is_some());

        hub.call("playback.move", moves(PLAYER, own)).await;
        let back = hub.heard(own).await;
        assert_eq!((back.entry_id, back.queue_length), (Some(entry), 2));
        assert!(back.position_ms >= there.position_ms);
        holds("the speaker stops", || !hub.speaker.is_playing()).await;
        until("the speaker's player lets the queue go", || async {
            let state = hub.state(PLAYER).await;
            (state.queue_length == 0).then_some(())
        })
        .await;
        let second = hub.listens(2).await.remove(1);
        second.was_on_the_speaker();
        assert_eq!(second.continues.as_ref(), Some(&first.id));
        assert!(second.ms_played >= 1000, "{second:?}");

        hub.call("playback.stop", json!({})).await;
        let third = hub.listens(3).await.remove(2);
        assert_eq!(third.player, own.as_bytes());
        assert_eq!(third.continues, Some(second.id));
        // They are one play.
        let plays = count_of(
            &hub.database("library.db"),
            "SELECT count(*) FROM play_event",
        );
        assert_eq!(plays, 1);

        // A device that does not answer takes nothing from where it is.
        hub.play(own).await;
        let playing = hub.heard(own).await;
        let gone = json!({
            "from": PlayerId::from(own), "to": PlayerId::from(key()),
            "entryId": playing.entry_id,
            "commandId": CommandId::from(key()),
        });
        hub.client
            .call_raw("playback.move", gone)
            .await
            .unwrap_err();
        let still = hub.state(own).await;
        assert_eq!(still.status, PlaybackStatus::Playing);
        hub.server.stop().await.unwrap();
    })
    .await;
}

fn count_of(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |row| row.get(0)).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_speaker_taken_over_is_left_to_whoever_took_it() {
    bounded(async {
        let hub = Hub::new().await;
        hub.plays().await;
        hub.speaker.forget_calls();
        hub.speaker.taken_over();
        let state = until("the player waits", || async {
            let state = hub.state(PLAYER).await;
            (state.status == PlaybackStatus::Paused).then_some(state)
        })
        .await;
        let problem = state.output.problem.unwrap();
        assert_eq!(problem.reason, Some(OutputProblemReason::TakenOver));
        assert_eq!(problem.source.as_deref(), Some("AirPlay"));
        assert_eq!(state.queue_length, 2);
        assert!(state.position_ms >= 1000);
        let row = hub.found().await;
        assert_eq!(row.status, Some(PlaybackStatus::Paused));
        let listed = row.output.unwrap().problem.unwrap();
        assert_eq!(listed, problem);
        let listen = hub.listens(1).await.remove(0);
        listen.was_on_the_speaker();
        assert_eq!(listen.end_reason, "output_lost");
        // What took it plays on, until play takes it back.
        assert!(hub.speaker.is_playing());
        assert!(hub.speaker.calls("Stop").is_empty());
        hub.call(
            "playback.resume",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        let resumed = hub.heard(PLAYER).await;
        assert_eq!(resumed.output.problem, None);
        hub.server.stop().await.unwrap();
        let data_dir = hub.scratch.data_dir();
        let carried_on = listens(&data_dir, 2).await.remove(1);
        assert_eq!(carried_on.continues, Some(listen.id));
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_lists_plays_and_moves_to_the_speakers_of_its_hub() {
    bounded(async {
        let hub = Hub::new().await;
        hub.found().await;
        let desk_dir: PathBuf = hub.scratch.0.join("desk");
        let desk = start(&desk_dir, run()).await;
        let mut d = client(&desk_dir, desk.endpoint()).await;
        let routes = json!({
            "routes": [hub.server.endpoint().to_string()], "role": "personal"
        });
        let invite = hub.client.call_raw("link.invite", routes).await.unwrap();
        call(
            &d,
            "link.manage",
            json!({ "type": "join", "link": invite["link"] }),
        )
        .await;

        let row = until("the satellite lists the speaker", || async {
            row(&d).await.filter(|row| row.reachable)
        })
        .await;
        assert_eq!(row.kind, PlayerKind::External);
        assert_eq!(row.server_id, hub.server.server_id().into());
        assert!(!row.is_local);
        let topics = json!({ "playerId": PlayerId::from(PLAYER), "topics": ["playback"] });
        d.call_raw("events.subscribe", topics).await.unwrap();
        // Its own player has something to play, and the speaker takes it.
        let play =
            json!({ "source": { "type": "tracks", "trackIds": hub.tracks.map(TrackId::from) } });
        call(&d, "playback.play", play).await;
        let own = desk.server_id();
        until("the satellite plays", || async {
            let state = state(&d, own).await;
            (state.status == PlaybackStatus::Playing && state.position_ms >= 1000).then_some(())
        })
        .await;
        until("the hub knows the satellite's player", || async {
            let list = hub.client.call::<PlayersListCall>(&NoParams {}).await;
            let players = list.unwrap().players;
            let known = players
                .iter()
                .any(|p| p.player_id == own.into() && p.reachable);
            known.then_some(())
        })
        .await;
        let entry = state(&d, own).await.entry_id;
        let to = json!({
            "from": PlayerId::from(own),
            "to": PlayerId::from(PLAYER),
            "entryId": entry,
        });
        call(&d, "playback.move", to).await;
        loop {
            if let Event::Playback(event) = d.next_event().await.unwrap().unwrap()
                && event.player_id == Some(PLAYER.into())
                && event.state.status == PlaybackStatus::Playing
            {
                assert_eq!(event.state.entry_id, entry);
                break;
            }
        }
        hub.heard(PLAYER).await;
        call(
            &d,
            "playback.pause",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        holds("the speaker pauses", || !hub.speaker.is_playing()).await;
        assert_eq!(state(&d, PLAYER).await.status, PlaybackStatus::Paused);
        call(
            &d,
            "playback.stop",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        let listens = hub.listens(2).await;
        assert_eq!(listens[0].player, own.as_bytes());
        listens[1].was_on_the_speaker();
        assert_eq!(listens[1].continues.as_ref(), Some(&listens[0].id));
        desk.stop().await.unwrap();
        hub.server.stop().await.unwrap();
    })
    .await;
}

/// A hub in a process of its own, which a test may kill.
struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Process {
    fn start(data_dir: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ritornel-server"))
            .env("RITORNEL_TEST_NO_VOLUMES", "1")
            .arg("serve")
            .arg("--data-dir")
            .arg(data_dir)
            .args(["--listen", "127.0.0.1:0", "--output", "null"])
            .env("RITORNEL_TEST_COMPUTER_NAME", "Invented Hub")
            .env("RITORNEL_TEST_NO_MEDIA_SESSION", "1")
            .env_remove("RITORNEL_DATA_DIR")
            .env_remove("RITORNEL_LISTEN")
            .env_remove("RITORNEL_LOG_LEVEL")
            .env_remove("RITORNEL_BACKUP_DIR")
            .env_remove("RITORNEL_NAME")
            .env_remove("SCROBL_API_KEY")
            .env_remove("SCROBL_API_SECRET")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = lines(child.stdout.take().unwrap());
        let this = Self(child);
        let ready = stdout.recv_timeout(WAIT).unwrap();
        assert!(ready.starts_with("ready pid="), "{ready}");
        this
    }

    async fn client(data_dir: &Path) -> Client {
        let server = ritornel_client::local::find(data_dir).await.unwrap();
        greet(server.connect().await.unwrap()).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_dies_keeps_the_listen_and_comes_back_paused_and_silent() {
    bounded(async {
        let scratch = Scratch::new("ritornel-external-");
        let speaker = Speaker::new().await;
        let data_dir = scratch.data_dir();
        std::fs::create_dir_all(&data_dir).unwrap();
        let config = format!("[[external_players]]\nurl = \"{}\"\n", speaker.url);
        std::fs::write(data_dir.join("config.toml"), config).unwrap();
        let hub = Process::start(&data_dir);
        let mut client = Process::client(&data_dir).await;
        let tracks = library(&mut client, &scratch).await;
        found(&client).await;
        let play = json!({
            "playerId": PlayerId::from(PLAYER),
            "source": { "type": "tracks", "trackIds": tracks.map(TrackId::from) },
        });
        call(&client, "playback.play", play).await;
        // Past a checkpoint, so that it comes back to a place in the track.
        let staged = database(&data_dir, "server.db");
        until("a place in the track is saved", || async {
            let saved = "SELECT count(*) FROM observation_outbox
                 WHERE player_uuid = ?1 AND ended_at_ms IS NULL AND checkpoint_position_ms > 0";
            (count(&staged, saved) == 1).then_some(())
        })
        .await;
        drop(staged);
        // Linux may refuse, where a session has no logind, and Windows has no
        // way to ask yet.
        if cfg!(target_os = "macos") {
            let status = client.call_raw("link.status", json!({})).await.unwrap();
            assert_eq!(status["keptAwake"], true, "{status}");
        }
        // Its process is killed, with nothing saved on the way.
        drop(hub);
        drop(client);

        speaker.forget_calls();
        let hub = Process::start(&data_dir);
        let client = Process::client(&data_dir).await;
        let row = found(&client).await;
        assert_eq!(
            (&*row.name, row.status),
            (NAME, Some(PlaybackStatus::Paused))
        );
        let state = state(&client, PLAYER).await;
        assert_eq!(state.status, PlaybackStatus::Paused);
        assert_eq!((state.queue_length, state.index), (2, Some(0)));
        assert!(state.position_ms > 0);
        let listen = listens(&data_dir, 1).await.remove(0);
        listen.was_on_the_speaker();
        assert_eq!(listen.end_reason, "crash");
        assert_eq!(
            u64::try_from(listen.end_position_ms).unwrap(),
            state.position_ms
        );
        // The hub has talked to the speaker, and asked it for no sound.
        holds("the hub polls the speaker", || {
            speaker.calls("GetInfoEx").len() >= 2
        })
        .await;
        for action in [
            "SetAVTransportURI",
            "Play",
            "Seek",
            "Stop",
            "SetVolume",
            "SetMute",
        ] {
            assert!(speaker.calls(action).is_empty(), "{action}");
        }
        let status = client.call_raw("link.status", json!({})).await.unwrap();
        assert_eq!(status["keptAwake"], false, "{status}");
        // Play loads it afresh, and carries the listen on.
        let fetches = speaker.fetched().len();
        call(
            &client,
            "playback.resume",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        holds("the speaker fetches it again", || {
            speaker.fetched().len() > fetches && speaker.calls("Play").len() == 1
        })
        .await;
        until("it is heard from where it was", || async {
            let resumed = self::state(&client, PLAYER).await;
            let on = resumed.status == PlaybackStatus::Playing
                && resumed.position_ms > state.position_ms;
            on.then_some(())
        })
        .await;
        call(
            &client,
            "playback.stop",
            json!({ "playerId": PlayerId::from(PLAYER) }),
        )
        .await;
        let resumed = listens(&data_dir, 2).await.remove(1);
        resumed.was_on_the_speaker();
        assert_eq!(resumed.continues, Some(listen.id));
        drop(hub);
    })
    .await;
}

#[tokio::test]
async fn stalled_local_audio_open_does_not_block_independent_external_player() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let entered_op = Arc::clone(&entered);
    let opener = OutputOpener::new(move |_, _, cancel| {
        entered_op.notify_waiters();
        if cancel.wait_timeout(Duration::from_secs(30)).unwrap() {
            return Err(RenderError::cancelled());
        }
        Err(RenderError::output(
            OutputProblemReason::Unreachable,
            None,
            "stalled local dac",
        ))
    });
    let hub = Hub::with(Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 1 }),
            opener: Some(opener),
            ..PlaybackRun::default()
        },
        ..Run::default()
    })
    .await;
    hub.found().await;

    // Start playing on the local player whose audio open stalls for 30 s.
    let local_client = client(&hub.scratch.data_dir(), hub.server.endpoint()).await;
    let tracks = hub.tracks;
    let arrived = entered.notified();
    let _local_play = tokio::spawn(async move {
        let _ = local_client
            .call_raw(
                "playback.play",
                json!({
                    "commandId": CommandId::from(key()),
                    "source": { "type": "tracks", "trackIds": tracks.map(TrackId::from) },
                }),
            )
            .await;
    });
    arrived.await;

    // While the local player is stalled in Loading, the independent UPnP
    // PlayerActor starts playing, fetches audio, and advances normally.
    hub.play(PLAYER).await;
    hub.heard(PLAYER).await;
    let ext_state = state(&hub.client, PLAYER).await;
    assert_eq!(ext_state.status, PlaybackStatus::Playing);

    // Local player still reports Buffering without blocking.
    let local_state = hub
        .client
        .call::<PlaybackGet>(&PlaybackGetParams::default())
        .await
        .unwrap();
    assert_eq!(local_state.status, PlaybackStatus::Buffering);

    // Shutdown cancels the stalled local open and stops the external player cleanly.
    tokio::time::timeout(Duration::from_secs(5), hub.server.stop())
        .await
        .expect("server.stop must cancel stalled local open and stop external player")
        .unwrap();
}

#[tokio::test]
async fn tick_driven_handoff_stalled_open_does_not_block_reads_or_ratings() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let gate = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
    let (entered_op, gate_op) = (Arc::clone(&entered), Arc::clone(&gate));
    let opener = OutputOpener::new(move |output, curve, scope| {
        entered_op.notify_waiters();
        let (lock, cv) = &*gate_op;
        let mut released = lock.lock().unwrap();
        while !*released {
            if scope.is_cancelled() {
                return Err(RenderError::cancelled());
            }
            released = cv
                .wait_timeout(released, Duration::from_millis(10))
                .unwrap()
                .0;
        }
        AudioRenderer::open_with_curve(output, curve)
    });
    let hub = Hub::with(Run {
        playback: PlaybackRun {
            output: Some(Output::Null { speed: 1 }),
            opener: Some(opener),
            ..PlaybackRun::default()
        },
        ..Run::default()
    })
    .await;
    hub.found().await;

    // Start playback on the external UPnP player and look up its recording ID.
    hub.play(PLAYER).await;
    hub.heard(PLAYER).await;
    let ext_state = state(&hub.client, PLAYER).await;
    let entry_id = ext_state
        .entry_id
        .expect("external player has current entry");
    let recording_id = ext_state
        .track
        .as_ref()
        .and_then(|t| t.recording_id)
        .expect("playing track has recording_id");

    // Move playback from the external player to the hub's local player.
    // Handoff load installs `start_handoff` and returns; the local PlayerActor's
    // tick then performs the audio open without any client command holding it.
    let arrived = entered.notified();
    hub.client
        .call::<PlaybackMove>(&PlaybackMoveParams {
            command_id: key().into(),
            from: PLAYER.into(),
            to: hub.server.server_id().into(),
            entry_id,
        })
        .await
        .unwrap();
    arrived.await;

    // While the tick-driven open is stalled:
    // 1. playback.get responds immediately with Buffering.
    let local = tokio::time::timeout(
        Duration::from_secs(2),
        hub.client
            .call::<PlaybackGet>(&PlaybackGetParams::default()),
    )
    .await
    .expect("playback.get must not block on tick-driven stalled open")
    .unwrap();
    assert_eq!(local.status, PlaybackStatus::Buffering);

    // 2. library.setRating commits immediately without waiting on the stalled open.
    let rated = tokio::time::timeout(
        Duration::from_secs(2),
        hub.client.call::<LibrarySetRating>(&RatingSetParams {
            command_id: key().into(),
            recording_id,
            rating: Some(80),
        }),
    )
    .await
    .expect("ratings.set must not block on tick-driven stalled open")
    .unwrap();
    assert_eq!(rated.rating, Some(80));

    // Release the tick-driven open; playback resumes and applies the deferred rating.
    {
        let (lock, cv) = &*gate;
        *lock.lock().unwrap() = true;
        cv.notify_all();
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let local = hub
            .client
            .call::<PlaybackGet>(&PlaybackGetParams::default())
            .await
            .unwrap();
        if local.status == PlaybackStatus::Playing
            && local.track.as_ref().and_then(|t| t.rating) == Some(80)
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "tick-driven open did not finish Playing with rating=80: {local:?}"
        );
        tokio::task::yield_now().await;
    }

    hub.server.stop().await.unwrap();
}
