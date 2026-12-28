use std::task::Poll;

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;

type Answer = Result<Value, ritornel_client::Error>;

/// A satellite with a player, whose hub is reached through a relay and has one
/// long track.
struct Desk {
    client: Arc<Client>,
    relay: Relay,
    track: TrackRow,
    _servers: [Server; 2],
}

impl Desk {
    async fn new(scratch: &Scratch) -> Self {
        let hub = start(scratch, "hub").await;
        let mut hub_client = client(scratch, "hub", &hub).await;
        let create = LibraryCreateParams {
            command_id: key().into(),
        };
        hub_client.call::<LibraryCreate>(&create).await.unwrap();
        let music = scratch.data_dir("music");
        super::super::launch::long_track(&music);
        scan_folder(&mut hub_client, &music).await;
        let relay = Relay::to(scratch, "hub", &hub).await;
        // A call to the hub waits as long as the test may take, so one that is
        // held is never given up.
        let desk = Server::start_run(
            HeldDir::take(scratch.data_dir("desk")).unwrap(),
            Listen::on_port(0),
            Arc::new(SystemClock),
            Arc::new(OsEntropy),
            Bounds {
                hub_call_wait: support::WAIT,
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
            ..Default::default()
        };
        let invite = hub_client.call::<LinkInvite>(&invite).await.unwrap();
        join(&client, invite.link.expose()).await.unwrap();
        let listed = client.call::<TracksList>(&songs()).await.unwrap();
        Self {
            client: Arc::new(client),
            relay,
            track: listed.items[0].clone(),
            _servers: [hub, desk],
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
        std::future::poll_fn(|cx| {
            let _ = call.as_mut().poll(cx);
            Poll::Ready(())
        })
        .await;
        tokio::spawn(call)
    }

    /// The source that is the track, `times` over.
    fn tracks(&self, times: usize) -> Value {
        json!({ "type": "tracks", "trackIds": vec![self.track.track_id; times] })
    }

    /// Plays the track `ENTRIES` times over with nothing else set, and returns the
    /// queue's entries once it plays.
    async fn play_afresh(&self) -> Vec<String> {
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

#[tokio::test(flavor = "multi_thread")]
async fn own_player_obeys_while_its_hub_never_answers() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch).await;
        let entries = desk.play_afresh().await;

        desk.relay.hold(true);
        let songs = desk.send("history.songs", json!({ "limit": 10 })).await;
        let span = desk.send("history.span", json!({ "by": "year" })).await;
        let set = json!({ "commandId": command(), "volume": 0.25 });
        desk.ask("playback.set", set).await;
        let skip =
            json!({ "commandId": command(), "fromEntryId": entries[0], "direction": "next" });
        let skipped = desk.ask("playback.skip", skip.clone()).await;
        assert_eq!(skipped["entryId"], entries[1]);
        // Sent again, it is answered as before and skips nothing more.
        assert_eq!(desk.ask("playback.skip", skip).await, skipped);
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
        assert_eq!(state["entryId"], entries[1]);
        assert_eq!(state["volume"], 0.25);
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

/// The calls one seed makes, for a queue of `entries`. The same seed makes the
/// same calls whatever the entries' IDs are.
fn calls_of(seed: u64, desk: &Desk, entries: &[String]) -> Vec<(&'static str, Value)> {
    let mut dice = Dice(seed);
    // The entry played, as far as the calls so far say: a skip names it.
    let mut on = 0;
    let mut calls = Vec::new();
    for _ in 0..24 {
        let (at, other) = (dice.below(ENTRIES), dice.below(ENTRIES));
        let (method, mut params) = match dice.below(20) {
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
            17 if at == 0 => (
                "playback.play",
                json!({ "source": desk.tracks(3), "start": 1 }),
            ),
            17 => (
                "library.setRating",
                json!({ "recordingId": desk.track.recording_id, "rating": at * 10 }),
            ),
            _ => {
                let reads = [
                    "history.songs",
                    "library.stats",
                    "queue.window",
                    "history.span",
                ];
                let params = json!({ "by": "year" });
                calls.push((reads[at % 4], params));
                continue;
            }
        };
        params["commandId"] = json!(command());
        calls.push((method, params));
    }
    calls
}

/// Whether a call was carried out, or why it was not.
fn outcome(answer: Answer) -> Option<ErrorCode> {
    match answer {
        Ok(_) => None,
        Err(error) => Some(code(&error).unwrap_or_else(|| panic!("no answer: {error}"))),
    }
}

/// What the calls left behind, with each entry named by its place in the queue at
/// first, as the IDs of no two queues are the same.
async fn left(desk: &Desk, entries: &[String]) -> Value {
    let state = desk.settled().await;
    let queue: Vec<_> = desk
        .queue()
        .await
        .iter()
        .map(|entry| entries.iter().position(|first| first == entry))
        .collect();
    json!({
        "queue": queue,
        "status": state["status"], "index": state["index"], "volume": state["volume"],
        "muted": state["muted"], "repeat": state["repeat"],
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn commands_sent_at_once_leave_what_they_leave_one_at_a_time() {
    bounded(async {
        let scratch = Scratch::new();
        let desk = Desk::new(&scratch).await;
        desk.play_afresh().await;
        kept_masters(&scratch, &[desk.track.track_id]).await;
        for seed in 0..24 {
            let entries = desk.play_afresh().await;
            let calls = calls_of(seed, &desk, &entries);
            let named: Vec<_> = calls.iter().map(|(method, _)| *method).collect();
            let mut outcomes = Vec::new();
            for (method, params) in calls {
                outcomes.push(outcome(desk.client.call_raw(method, params).await));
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
                let answer = outcome(answer.await.unwrap());
                assert_eq!(answer, outcomes[at], "seed {seed}, call {at} of {named:?}");
            }
            let found = left(&desk, &entries).await;
            assert_eq!(found, expected, "seed {seed}: {named:?}");
        }
    })
    .await;
}
