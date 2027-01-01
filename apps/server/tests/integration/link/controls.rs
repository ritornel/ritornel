use std::task::Poll;

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;

type Answer = Result<Value, ritornel_client::Error>;

/// A satellite with a player, whose hub is reached through a relay. Its clients may
/// change the library.
struct Desk {
    client: Arc<Client>,
    relay: Relay,
    /// A long track, and the only one unless there was other music.
    track: TrackRow,
    /// The hub, and the satellite.
    servers: [Server; 2],
}

impl Desk {
    /// One that waits `hub_call_wait` for each answer of its hub.
    async fn new(scratch: &Scratch, hub_call_wait: Duration) -> Self {
        let hub = start_playing_with(scratch, "hub", 1, None).await;
        let mut hub_client = client(scratch, "hub", &hub).await;
        let create = LibraryCreateParams {
            command_id: key().into(),
        };
        hub_client.call::<LibraryCreate>(&create).await.unwrap();
        let music = scratch.data_dir("music");
        super::super::launch::long_track(&music);
        scan_folder(&mut hub_client, &music).await;
        let relay = Relay::to(scratch, "hub", &hub).await;
        let desk = Server::start_run(
            HeldDir::take(scratch.data_dir("desk")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds {
                hub_call_wait,
                ..Bounds::default()
            },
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
        let client = client(scratch, "desk", &desk).await;
        let invite = LinkInviteParams {
            routes: vec![relay.address.to_string()],
            role: Some(TokenRole::Personal),
            ..Default::default()
        };
        let invite = hub_client.call::<LinkInvite>(&invite).await.unwrap();
        join(&client, invite.link.expose()).await.unwrap();
        let listed = client.call::<TracksList>(&songs()).await.unwrap().items;
        let longest = listed.into_iter().max_by_key(|track| track.duration_ms);
        Self {
            client: Arc::new(client),
            relay,
            track: longest.unwrap(),
            servers: [hub, desk],
        }
    }

    async fn ask(&self, method: &str, params: Value) -> Value {
        self.client.call_raw(method, params).await.unwrap()
    }

    /// Sends a call after those sent before it, and does not wait for its answer.
    async fn send(&self, method: &'static str, params: Value) -> JoinHandle<Answer> {
        let client = Arc::clone(&self.client);
        let mut call = Box::pin(async move { client.call_raw(method, params).await });
        // The first poll sends it, or gives it its place among those that wait to be.
        let first = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        tokio::spawn(async move {
            match first {
                Poll::Ready(answer) => answer,
                Poll::Pending => call.await,
            }
        })
    }

    /// The source that is the track, `times` over.
    fn tracks(&self, times: usize) -> Value {
        json!({ "type": "tracks", "trackIds": vec![self.track.track_id; times] })
    }

    /// Plays the track `ENTRIES` times over with nothing else set, and returns the
    /// queue's entries once it plays. The song has no rating then.
    async fn play_afresh(&self) -> Vec<String> {
        let unrated = json!({
            "commandId": command(), "recordingId": self.track.recording_id, "rating": null,
        });
        self.ask("library.setRating", unrated).await;
        let play = json!({ "commandId": command(), "source": self.tracks(ENTRIES), "start": 0 });
        self.ask("playback.play", play).await;
        let set = json!({ "commandId": command(), "volume": 1.0, "muted": false, "repeat": "off" });
        self.ask("playback.set", set).await;
        assert_eq!(self.settled().await["status"], "playing");
        self.queue().await
    }

    async fn queue(&self) -> Vec<String> {
        let window = self.ask("queue.window", json!({ "offset": 0 })).await;
        let entries = window["entries"].as_array().unwrap().iter();
        entries
            .map(|entry| entry["entryId"].as_str().unwrap().to_owned())
            .collect()
    }

    /// Waits until the satellite has fetched the song that plays and the one that
    /// follows, and asks no more of the hub for them: for each it asks for the
    /// copies, and then what the song shows.
    async fn next_is_fetched(&self) {
        let is_fetched = || {
            let heard = self.relay.heard.lock().unwrap();
            let places = |sent: &[u8], needle: &[u8]| -> Vec<usize> {
                let sent = sent.windows(needle.len()).enumerate();
                sent.filter_map(|(at, seen)| (seen == needle).then_some(at))
                    .collect()
            };
            heard.iter().any(|sent| {
                let shown = places(sent, ON_OWN);
                let copies = places(sent, b"\"copies\"");
                shown.last() > copies.get(1) && copies.len() == 2
            })
        };
        while !is_fetched() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// The tracks but for the long one.
    async fn short_tracks(&self) -> Vec<TrackRow> {
        let mut listed = self
            .client
            .call::<TracksList>(&songs())
            .await
            .unwrap()
            .items;
        listed.retain(|track| track.track_id != self.track.track_id);
        listed
    }

    /// The player's state as another client reads it, which waits for no read of
    /// this one's.
    async fn other_state(&self, scratch: &Scratch) -> Value {
        let other = client(scratch, "desk", &self.servers[1]).await;
        other.call_raw("playback.get", json!({})).await.unwrap()
    }

    /// The player's state once it waits for no music.
    async fn settled(&self) -> Value {
        loop {
            let state = self.ask("playback.get", json!({})).await;
            if state["status"] != "buffering" {
                return state;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }
}

const ENTRIES: usize = 6;

fn command() -> CommandId {
    key().into()
}

fn with_id(mut params: Value) -> Value {
    params["commandId"] = json!(command());
    params
}

#[tokio::test(flavor = "multi_thread")]
async fn own_player_obeys_while_its_hub_never_answers() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, support::WAIT).await;
        let entries = desk.play_afresh().await;

        desk.relay.hold(true);
        let songs = desk.send("history.songs", json!({ "limit": 10 })).await;
        let span = desk.send("history.span", json!({ "by": "year" })).await;
        let set = json!({ "commandId": command(), "volume": 0.25 });
        let answer = desk.ask("playback.set", set.clone()).await;
        let louder = json!({ "commandId": command(), "volume": 0.5 });
        desk.ask("playback.set", louder).await;
        // Sent again, it is answered as before and sets nothing more.
        assert_eq!(desk.ask("playback.set", set).await, answer);
        desk.ask("playback.pause", json!({ "commandId": command() }))
            .await;
        assert!(!songs.is_finished() && !span.is_finished());

        // What reads the player after all of these finds it as they left it.
        let state = desk.send("playback.get", json!({})).await;
        desk.relay.hold(false);
        songs.await.unwrap().unwrap();
        span.await.unwrap().unwrap();
        let state = state.await.unwrap().unwrap();
        assert_eq!(state["status"], "paused");
        assert_eq!(state["entryId"], entries[0]);
        assert_eq!(state["volume"], 0.5);
    })
    .await;
}

/// What only the session's own connection to the hub has carried: a span of history.
const ON_SESSIONS: &[u8] = b"\"buckets\"";
/// What only the satellite's own has: the hub's answer to `link.tracks`.
const ON_OWN: &[u8] = b"\"listenerId\"";

/// Both of the satellite's connections die without closing, with a read under way on
/// each.
#[tokio::test(flavor = "multi_thread")]
async fn pause_stop_and_volume_never_wait_for_dead_connections() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, support::WAIT).await;
        let entries = desk.play_afresh().await;
        desk.ask("history.span", json!({ "by": "year" })).await;
        let dead = [ON_SESSIONS, ON_OWN].map(|carried| desk.relay.stall(carried));
        let asked = || dead.map(|connection| desk.relay.asked_on(connection));
        let before = asked();

        // A session has one read under way at a time, so the other is another's.
        let other = client(&scratch, "desk", &desk.servers[1]).await;
        let own = tokio::spawn(async move { other.call_raw("queue.window", json!({})).await });
        let read = desk.send("history.songs", json!({ "limit": 6 })).await;
        while asked()
            .iter()
            .zip(before)
            .any(|(now, before)| *now == before)
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        for (method, mut params, status) in [
            ("playback.set", json!({ "volume": 0.5 }), "playing"),
            ("playback.set", json!({ "muted": true }), "playing"),
            ("playback.pause", json!({}), "paused"),
            ("playback.stop", json!({}), "stopped"),
        ] {
            params["commandId"] = json!(command());
            desk.ask(method, params).await;
            assert_eq!(desk.other_state(&scratch).await["status"], status);
        }
        assert!(
            !read.is_finished() && !own.is_finished(),
            "a control waited"
        );
        let state = desk.other_state(&scratch).await;
        assert_eq!(state["entryId"], entries[0]);
        assert_eq!(
            (&state["volume"], &state["muted"]),
            (&json!(0.5), &json!(true))
        );
    })
    .await;
}

/// The satellite's own connection dies without closing while Up next is read over
/// it, as when a computer sleeps or changes networks, and a new one would work. The
/// control is carried out at once, and what comes `then`, which may need the hub, as
/// if the read had never been: it waits until that is given up. With one song
/// repeated, it is fetched to follow itself, and the next in the queue is not.
async fn playback_goes_on_after(control: &'static str, params: Value, then: &'static str) {
    let scratch = Scratch::new();
    album(&scratch.0);
    let desk = Desk::new(&scratch, Bounds::default().hub_call_wait).await;
    let repeat = json!({ "commandId": command(), "repeat": "one" });
    desk.ask("playback.set", repeat).await;
    let tracks = [desk.track.track_id, desk.short_tracks().await[0].track_id];
    let source = json!({ "type": "tracks", "trackIds": tracks });
    let play = json!({ "commandId": command(), "source": source, "start": 0 });
    desk.ask("playback.play", play).await;
    assert_eq!(desk.settled().await["status"], "playing");
    desk.next_is_fetched().await;
    let entries = desk.queue().await;
    desk.relay.stall(ON_OWN);

    let up_next = desk.send("queue.window", json!({})).await;
    desk.ask(control, with_id(params)).await;
    assert!(!up_next.is_finished(), "{control} waited for the read");
    let (params, on) = match then {
        "playback.skip" => (json!({ "fromEntryId": entries[0], "direction": "next" }), 1),
        _ => (json!({}), 0),
    };
    let then = desk.send(then, with_id(params)).await;
    up_next.await.unwrap().unwrap();
    then.await.unwrap().unwrap();
    let state = desk.settled().await;
    assert_eq!(
        (&state["status"], &state["entryId"]),
        (&json!("playing"), &json!(entries[on]))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn next_song_plays_after_volume_and_a_dead_connection() {
    let volume = json!({ "volume": 0.5 });
    bounded(playback_goes_on_after(
        "playback.set",
        volume,
        "playback.skip",
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn song_resumes_after_a_pause_and_a_dead_connection() {
    bounded(playback_goes_on_after(
        "playback.pause",
        json!({}),
        "playback.resume",
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn song_resumes_after_a_stop_and_a_dead_connection() {
    bounded(playback_goes_on_after(
        "playback.stop",
        json!({}),
        "playback.resume",
    ))
    .await;
}

/// A connection dies without closing while a read waits on it, as when a computer
/// sleeps or changes networks, and a new one would work. A play that needs the same
/// connection starts once the read is given up, on the new one.
async fn play_outlives_a_dead_connection(carried: &'static [u8], read: Read, of_query: bool) {
    let scratch = Scratch::new();
    album(&scratch.0);
    let desk = Desk::new(&scratch, Bounds::default().hub_call_wait).await;
    desk.play_afresh().await;
    let short = desk.short_tracks().await;
    let release = short[0].release_id;
    let of_release = short.iter().filter(|track| track.release_id == release);
    let length = if of_query {
        short.len() + 1
    } else {
        of_release.count()
    };
    let source = match of_query {
        true => json!({ "type": "query", "collection": "tracks" }),
        false => json!({ "type": "release", "releaseId": release }),
    };
    desk.ask("history.span", json!({ "by": "year" })).await;
    desk.relay.stall(carried);

    let (method, params) = read.call();
    let read = desk.send(method, params).await;
    desk.ask("playback.pause", json!({ "commandId": command() }))
        .await;
    assert!(!read.is_finished(), "the pause waited for the read");
    let play = json!({ "commandId": command(), "source": source, "start": 0 });
    let play = desk.send("playback.play", play).await;
    // The queue is told from what is known here, and history cannot be.
    assert_eq!(read.await.unwrap().is_err(), of_query);
    play.await.unwrap().unwrap();
    assert_eq!(desk.queue().await.len(), length);
}

#[tokio::test(flavor = "multi_thread")]
async fn play_of_a_query_outlives_the_sessions_connection() {
    bounded(play_outlives_a_dead_connection(
        ON_SESSIONS,
        Read::Songs,
        true,
    ))
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn play_of_a_release_outlives_the_satellites_connection() {
    bounded(play_outlives_a_dead_connection(ON_OWN, Read::Queue, false)).await;
}

/// The session's connection dies without closing while a read waits on it: what the
/// satellite sends still arrives, and no answer comes back. A pause of the hub's
/// player goes ahead of the read and is carried out. Its answer is lost, so it is
/// sent again on a new connection, and does not undo what the hub was told meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn pause_of_the_hubs_player_is_sent_again_and_carried_out_once() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, Bounds::default().hub_call_wait).await;
        let at_hub = client(&scratch, "hub", &desk.servers[0]).await;
        let becomes = async |status: &str| loop {
            let state = at_hub.call_raw("playback.get", json!({})).await.unwrap();
            if state["status"] == status {
                break;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let play = json!({ "commandId": command(), "source": desk.tracks(1), "start": 0 });
        at_hub.call_raw("playback.play", play).await.unwrap();
        becomes("playing").await;
        desk.ask("history.span", json!({ "by": "year" })).await;
        desk.relay.stall(ON_SESSIONS);

        let read = desk.send("history.songs", json!({ "limit": 6 })).await;
        let hubs = PlayerId::from(desk.servers[0].server_id());
        let pause = json!({ "commandId": command(), "playerId": hubs });
        let pause = desk.send("playback.pause", pause).await;
        becomes("paused").await;
        assert!(!read.is_finished(), "the pause waited for the read");
        let resume = json!({ "commandId": command() });
        at_hub.call_raw("playback.resume", resume).await.unwrap();

        // Which of the two is given up first is not set. The read fails only if it is.
        let _ = read.await.unwrap();
        pause.await.unwrap().unwrap();
        let state = at_hub.call_raw("playback.get", json!({})).await.unwrap();
        assert_eq!(
            state["status"], "playing",
            "the pause was carried out twice"
        );
    })
    .await;
}

/// The session's connection dies without closing while several reads wait on it. The
/// first whose wait runs out fails, and the others are sent again on a new
/// connection.
#[tokio::test(flavor = "multi_thread")]
async fn reads_behind_the_one_that_finds_a_dead_connection_are_answered() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, Bounds::default().hub_call_wait).await;
        desk.ask("history.span", json!({ "by": "year" })).await;
        desk.relay.stall(ON_SESSIONS);

        let mut reads = Vec::new();
        for limit in 1..=5 {
            let read = desk.send("history.songs", json!({ "limit": limit })).await;
            reads.push(read);
        }
        let mut failed = 0;
        for read in reads {
            failed += usize::from(read.await.unwrap().is_err());
        }
        assert_eq!(failed, 1);
    })
    .await;
}

/// The same connection dies both ways, so a volume for the hub's player never
/// arrives. It fails, and is not sent again: that would bring back the sound that was
/// muted at the hub meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn volume_of_the_hubs_player_is_not_sent_again() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, Bounds::default().hub_call_wait).await;
        let at_hub = client(&scratch, "hub", &desk.servers[0]).await;
        desk.ask("history.span", json!({ "by": "year" })).await;
        desk.relay.stall(ON_SESSIONS);
        desk.relay.losing.store(true, Ordering::SeqCst);

        let read = desk.send("history.songs", json!({ "limit": 6 })).await;
        let hubs = PlayerId::from(desk.servers[0].server_id());
        let louder = json!({ "volume": 0.9, "muted": false, "playerId": hubs });
        let louder = desk.send("playback.set", with_id(louder)).await;
        let mute = with_id(json!({ "muted": true }));
        at_hub.call_raw("playback.set", mute).await.unwrap();

        // Which of the two is given up first is not set. The read fails only if it is.
        let _ = read.await.unwrap();
        let failed = louder.await.unwrap().unwrap_err();
        assert_eq!(code(&failed), Some(ErrorCode::Unavailable), "{failed}");
        let state = at_hub.call_raw("playback.get", json!({})).await.unwrap();
        assert_eq!(state["muted"], true);
    })
    .await;
}

/// A volume for the hub's player waits on a connection that two reads have waited on
/// for longer. One read gives that up, and the other is answered on a new one. The
/// volume fails later, and the hub is not held lost for it again.
#[tokio::test(flavor = "multi_thread")]
async fn hub_found_again_is_not_lost_by_what_still_waits_on_the_dead_connection() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, Duration::from_secs(4)).await;
        // What the satellite says of its hub to another client, which waits for none of these.
        let other = client(&scratch, "desk", &desk.servers[1]).await;
        let hub = async || {
            let status = other.call::<ServerStatus>(&NoParams {}).await.unwrap();
            let hub = status.hub.unwrap();
            (hub.answers, hub.since_at_ms, hub.problem)
        };
        desk.ask("history.span", json!({ "by": "year" })).await;
        let dead = desk.relay.stall(ON_SESSIONS);
        let before = desk.relay.asked_on(dead);

        let given_up = desk.send("history.songs", json!({ "limit": 6 })).await;
        let answered = desk.send("history.songs", json!({ "limit": 7 })).await;
        while desk.relay.asked_on(dead) == before {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        // sleep: the volume is sent later than the read, so that it is given up later.
        tokio::time::sleep(Duration::from_secs(2)).await;
        let hubs = PlayerId::from(desk.servers[0].server_id());
        let louder = with_id(json!({ "volume": 0.9, "playerId": hubs }));
        let louder = desk.send("playback.set", louder).await;

        // Both were on their way, so either may be the one that gives it up.
        let reads = [given_up.await.unwrap(), answered.await.unwrap()];
        assert_eq!(reads.iter().filter(|read| read.is_err()).count(), 1);
        let found_again = hub().await;
        assert_eq!(found_again.0, Some(true));
        assert!(!louder.is_finished(), "the volume was given up first");
        let failed = louder.await.unwrap().unwrap_err();
        assert_eq!(code(&failed), Some(ErrorCode::Unavailable), "{failed}");
        assert_eq!(hub().await, found_again);
    })
    .await;
}

/// The connection dies both ways, so the first copy of a pause never arrives.
#[tokio::test(flavor = "multi_thread")]
async fn pause_that_never_arrived_is_carried_out_when_sent_again() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, Duration::from_secs(4)).await;
        let at_hub = client(&scratch, "hub", &desk.servers[0]).await;
        let play = json!({ "commandId": command(), "source": desk.tracks(1), "start": 0 });
        at_hub.call_raw("playback.play", play).await.unwrap();
        desk.ask("history.span", json!({ "by": "year" })).await;
        desk.relay.stall(ON_SESSIONS);
        desk.relay.losing.store(true, Ordering::SeqCst);

        let hubs = PlayerId::from(desk.servers[0].server_id());
        desk.ask("playback.pause", with_id(json!({ "playerId": hubs })))
            .await;
        let state = at_hub.call_raw("playback.get", json!({})).await.unwrap();
        assert_eq!(state["status"], "paused");
    })
    .await;
}

/// Numbers that look random and are the same for one seed (SplitMix64).
struct Dice(u64);

impl Dice {
    fn below(&mut self, bound: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % bound as u64) as usize
    }
}

/// The reads among the calls. Each is one that the server answers.
#[derive(Debug, Clone, Copy)]
enum Read {
    Tracks,
    Stats,
    Songs,
    Span,
    Queue,
}

const READS: [Read; 5] = [
    Read::Tracks,
    Read::Stats,
    Read::Songs,
    Read::Span,
    Read::Queue,
];

impl Read {
    fn call(self) -> (&'static str, Value) {
        match self {
            Self::Tracks => ("tracks.list", json!({ "limit": 10 })),
            Self::Stats => ("library.stats", json!({})),
            Self::Songs => ("history.songs", json!({ "order": "plays", "limit": 6 })),
            Self::Span => ("history.span", json!({ "by": "month" })),
            Self::Queue => ("queue.window", json!({ "offset": 0 })),
        }
    }
}

/// The calls one seed makes, for a queue of `entries`. The same seed makes the
/// same calls whatever the entries' IDs are.
fn calls_of(seed: u64, desk: &Desk, entries: &[String]) -> Vec<(&'static str, Value)> {
    let mut dice = Dice(seed);
    // The entry played, as far as the calls so far say: a skip names it.
    let mut on = 0;
    let mut calls = Vec::new();
    for _ in 0..24 {
        let (at, other) = (dice.below(ENTRIES), dice.below(ENTRIES));
        let (method, mut params) = match dice.below(26) {
            0 | 1 => ("playback.pause", json!({})),
            2 | 3 => ("playback.resume", json!({})),
            4 => ("playback.stop", json!({})),
            5..=7 => (
                "playback.set",
                json!({ "volume": at as f64 / 8.0, "muted": other < 2 }),
            ),
            8 => {
                let repeat = ["off", "all", "one"][at % 3];
                ("playback.set", json!({ "repeat": repeat }))
            }
            9..=11 => {
                let from = &entries[on];
                on = (on + 1).min(ENTRIES - 1);
                (
                    "playback.skip",
                    json!({ "fromEntryId": from, "direction": "next" }),
                )
            }
            12 => {
                on = at;
                ("playback.jump", json!({ "entryId": entries[at] }))
            }
            13 => (
                "playback.seek",
                json!({ "entryId": entries[on], "positionMs": at * 1_000 }),
            ),
            14 => (
                "queue.edit",
                json!({ "type": "remove", "entryIds": [entries[at]] }),
            ),
            15 => (
                "queue.edit",
                json!({
                    "type": "move", "entryIds": [entries[at]],
                    "place": { "type": "after", "entryId": entries[other] },
                }),
            ),
            16 => (
                "queue.edit",
                json!({ "type": "add", "source": desk.tracks(1), "place": { "type": "next" } }),
            ),
            17 => {
                // One reads its tracks on the satellite's own connection, and the
                // other on that of the session, where the reads are.
                let query = json!({ "type": "query", "collection": "tracks" });
                let source = [desk.tracks(3), query][at % 2].clone();
                ("playback.play", json!({ "source": source, "start": 0 }))
            }
            18 => (
                "library.setRating",
                json!({ "recordingId": desk.track.recording_id, "rating": at * 10 }),
            ),
            _ => {
                calls.push(READS[other % READS.len()].call());
                continue;
            }
        };
        params["commandId"] = json!(command());
        calls.push((method, params));
    }
    calls
}

/// What a call came to. A read must succeed, and is what it answered but for its
/// revisions, which go on from one queue to the next. Of a command it is why it was
/// refused, if it was.
fn outcome(method: &str, answer: Answer, entries: &[String]) -> Value {
    match answer {
        Ok(window) if method == "queue.window" => queue_of(&window, entries),
        Ok(mut answer) if READS.iter().any(|read| read.call().0 == method) => {
            without_revisions(&mut answer);
            answer
        }
        Ok(_) => Value::Null,
        Err(error) => {
            assert_ne!(method, "library.setRating", "{error}");
            let code = code(&error).unwrap_or_else(|| panic!("no answer: {error}"));
            let is_read = READS.iter().any(|read| read.call().0 == method);
            assert!(!is_read, "{method} was refused: {error}");
            json!(format!("{code:?}"))
        }
    }
}

fn without_revisions(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            fields.retain(|name, _| !name.to_lowercase().ends_with("revision"));
            fields.values_mut().for_each(without_revisions);
        }
        Value::Array(items) => items.iter_mut().for_each(without_revisions),
        _ => {}
    }
}

/// A window of the queue with each entry named by its place in the queue at first,
/// as the IDs of no two queues are the same.
fn queue_of(window: &Value, entries: &[String]) -> Value {
    let shown = window["entries"].as_array().unwrap().iter();
    let places: Vec<_> = shown
        .map(|entry| entries.iter().position(|first| entry["entryId"] == *first))
        .collect();
    json!({ "entries": places, "on": window["currentIndex"], "total": window["total"] })
}

/// What the calls left behind.
async fn left(desk: &Desk, entries: &[String]) -> Value {
    let state = desk.settled().await;
    let window = desk.ask("queue.window", json!({ "offset": 0 })).await;
    json!({
        "queue": queue_of(&window, entries),
        "status": state["status"], "volume": state["volume"],
        "muted": state["muted"], "repeat": state["repeat"],
    })
}

/// The same calls are made one at a time, and then at once while the hub's answers
/// are held and let go at random, so that which of them wait differs from run to
/// run. Compared are what the reads answer, whether each command was carried out or
/// why not, and the player at the end. What a command answers is not, and entries
/// that were added are told apart from the first ones, but not from each other.
#[tokio::test(flavor = "multi_thread")]
async fn calls_sent_at_once_come_to_what_they_come_to_one_at_a_time() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch, support::WAIT).await;
        desk.play_afresh().await;
        kept_masters(&scratch, &[desk.track.track_id]).await;
        for seed in 0..24 {
            let entries = desk.play_afresh().await;
            let calls = calls_of(seed, &desk, &entries);
            let named: Vec<_> = calls.iter().map(|(method, _)| *method).collect();
            let (mut outcomes, mut queues) = (Vec::new(), Vec::new());
            for (method, params) in calls {
                let answer = desk.client.call_raw(method, params).await;
                outcomes.push(outcome(method, answer, &entries));
                let window = desk.ask("queue.window", json!({ "offset": 0 })).await;
                queues.push(queue_of(&window, &entries));
            }
            let expected = left(&desk, &entries).await;

            // The same again, with the hub's answers held and let go on the way.
            let entries = desk.play_afresh().await;
            let mut dice = Dice(!seed);
            let mut sent = Vec::new();
            for (method, params) in calls_of(seed, &desk, &entries) {
                desk.relay.hold(dice.below(3) > 0);
                sent.push(desk.send(method, params).await);
            }
            desk.relay.hold(false);
            for (at, answer) in sent.into_iter().enumerate() {
                let answer = outcome(named[at], answer.await.unwrap(), &entries);
                let said = format!("seed {seed}, call {at} of {named:?}");
                if named[at] == "queue.window" {
                    // Commands may have passed it: it is the queue then or later.
                    let is_known = queues[at..].contains(&answer);
                    assert!(is_known, "{said}: {answer}, not of {:?}", &queues[at..]);
                } else {
                    assert_eq!(answer, outcomes[at], "{said}");
                }
            }
            let found = left(&desk, &entries).await;
            assert_eq!(found, expected, "seed {seed}: {named:?}");
        }
    })
    .await;
}
