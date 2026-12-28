use ritornel_contract::{CommandId, PlayerId, QueueEntryId, ServerId};
use std::path::Path;
use std::time::Instant;

use ritornel_client::Client;
use ritornel_contract::methods::{LibraryCreate, LibraryScan, SourcesAdd};
use ritornel_contract::{
    CONTRACT_VERSION, ClientKind, Frame, HelloParams, LibraryCreateParams, LinkPlayerEvent,
    MediaTarget, OutputInfo, OutputMode, PlaybackEvent, PlayerSummary, PresenceHello, Repeat,
    Response, ScanStartParams, SourcesAddParams, TokenRole, Topic, TrackSummary,
};
use ritornel_engine::{OsEntropy, SystemClock};
use ritornel_playback::{PlayerState, Status};
use serde_json::json;
use tokio::runtime::Handle;

use super::*;
use crate::data_dir::HeldDir;
use crate::media_session::{Controls, Key, Keys, MediaSession};
use crate::session::SessionGrant;
use crate::testing::{PNG, Scratch};
use crate::{Bounds, Listen, Run, Server};

#[path = "../../../../../fixtures/support/tone.rs"]
mod tone;

const WAIT: Duration = Duration::from_secs(60);

/// What the system's media session shows.
#[derive(Debug, Clone, Default, PartialEq)]
struct Shown {
    title: Option<String>,
    cover: Option<std::path::PathBuf>,
    status: Option<Status>,
    position_ms: i64,
    /// As the metadata last gave it.
    duration_ms: Option<i64>,
}

#[derive(Default)]
struct Screen {
    /// `None` while the session is closed.
    shown: Option<Shown>,
    keys: Option<Keys>,
    opened: usize,
}

/// The system's media session, for a test to look at and press keys on.
#[derive(Clone, Default)]
struct System(Arc<Mutex<Screen>>);

impl System {
    /// Starts `core`'s media session on it. Waits off the runtime.
    fn attach(core: &Arc<Core>) -> Self {
        let system = Self::default();
        let screen = system.clone();
        let session =
            MediaSession::start_on(Arc::downgrade(core), Handle::current(), move |keys, _| {
                let mut held = lock(&screen.0);
                held.keys = Some(keys);
                held.shown = Some(Shown::default());
                held.opened += 1;
                drop(held);
                Some(Panel(screen.clone()))
            })
            .unwrap();
        core.attach_media_session(session);
        system
    }

    fn shown(&self) -> Option<Shown> {
        lock(&self.0).shown.clone()
    }

    fn press(&self, key: Key) {
        let keys = lock(&self.0)
            .keys
            .clone()
            .expect("the session never opened");
        keys(key);
    }

    /// Waits until what is shown, or that nothing is, holds.
    async fn until(&self, what: &str, holds: impl Fn(Option<&Shown>) -> bool) {
        until(what, || {
            let shown = self.shown();
            (holds(shown.as_ref()), shown)
        })
        .await;
    }

    async fn until_shows(&self, title: &str, status: Status) {
        self.until(&format!("showed {title} {status:?}"), |shown| {
            shown.is_some_and(|shown| {
                shown.title.as_deref() == Some(title) && shown.status == Some(status)
            })
        })
        .await;
    }

    async fn until_closed(&self) {
        self.until("closed", |shown| shown.is_none()).await;
    }
}

struct Panel(System);

impl Panel {
    fn change(&self, change: impl FnOnce(&mut Shown)) {
        change(lock(&self.0.0).shown.get_or_insert_default());
    }
}

impl Controls for Panel {
    fn set_track(&mut self, state: &PlayerState, cover: Option<&Path>) {
        let track = state.current.as_ref().and_then(|now| now.track.as_ref());
        self.change(|shown| {
            shown.title = track.and_then(|track| track.title.clone());
            shown.cover = cover.map(Path::to_owned);
            shown.duration_ms = state.duration_ms;
        });
    }

    fn set_state(&mut self, state: &PlayerState) {
        self.change(|shown| {
            shown.status = Some(state.status);
            shown.position_ms = state.position_ms;
        });
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        lock(&self.0.0).shown = None;
    }
}

async fn until<S: std::fmt::Debug>(what: &str, look: impl Fn() -> (bool, S)) {
    let deadline = Instant::now() + WAIT;
    loop {
        let (holds, seen) = look();
        if holds {
            return;
        }
        assert!(Instant::now() < deadline, "it never {what}: {seen:?}");
        // sleep: between looks at what other threads change, with no event.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn id(byte: u8) -> Id {
    Id::from_bytes([byte; 16])
}

fn state(revision: u64, status: PlaybackStatus, title: &str) -> PlaybackState {
    PlaybackState {
        revision,
        status,
        entry_id: Some(id(0xe1).into()),
        index: Some(0),
        track: Some(TrackSummary {
            track_id: id(0xa1).into(),
            recording_id: None,
            release_id: None,
            title: Some(title.to_owned()),
            artist: Some("The Artist".to_owned()),
            album: None,
            disc_number: None,
            track_number: None,
            duration_ms: Some(200_000),
            image_id: None,
            rating: None,
            loved: false,
        }),
        copy: None,
        position_ms: 20_000,
        duration_ms: Some(200_000),
        volume: 1.0,
        muted: false,
        shuffle: false,
        repeat: Repeat::Off,
        output: OutputInfo {
            name: "null".to_owned(),
            mode: OutputMode::Shared,
            sample_rate_hz: 0,
            channels: 0,
            problem: None,
        },
        queue_revision: 1,
        queue_length: 1,
    }
}

/// A hub's core, and the players linked to it.
struct Hub {
    core: Arc<Core>,
    system: System,
    _scratch: Scratch,
}

impl Hub {
    fn new() -> Self {
        Self::with_services(super::super::CoreServices::default())
    }

    fn with_services(services: super::super::CoreServices) -> Self {
        let (core, scratch) = crate::testing::core_with(services);
        let system = System::attach(&core);
        Self {
            core,
            system,
            _scratch: scratch,
        }
    }

    /// A session of a client on this machine.
    fn client(&self) -> Arc<Session> {
        let session = self.core.open_session(SessionGrant::OWNER).unwrap();
        session.greet();
        session
    }

    /// Makes a client's call, off the runtime.
    async fn call(
        &self,
        session: &Arc<Session>,
        method: &'static str,
        params: Value,
    ) -> Result<Value, RpcError> {
        let (core, session) = (Arc::clone(&self.core), Arc::clone(session));
        tokio::task::spawn_blocking(move || core.call(&session, method, Some(params)))
            .await
            .unwrap()
    }

    async fn set_target(&self, session: &Arc<Session>, player: Option<Id>) -> Option<Id> {
        let params = json!(MediaTarget {
            player_id: player.map(Into::into)
        });
        let answer = self
            .call(session, "playback.setMediaTarget", params)
            .await
            .unwrap();
        (serde_json::from_value::<MediaTarget>(answer)
            .unwrap()
            .player_id)
            .map(Into::into)
    }

    async fn until_heard(&self, heard: Heard) {
        until(&format!("heard that it is {heard:?}"), || {
            let target = lock(&self.core.media_target.0);
            let known = target.followed.as_ref().map(|followed| followed.heard);
            (known == Some(heard), known)
        })
        .await;
    }

    fn target(&self) -> Option<Id> {
        self.core.media_followed().map(|(player, _)| player)
    }

    /// Links the player `peer`.
    fn link(&self, peer: Id) -> Speaker {
        let session = self
            .core
            .open_link(peer, SessionGrant::for_role(TokenRole::Personal))
            .unwrap();
        let hello = HelloParams {
            name: "Kitchen".to_owned(),
            kind: ClientKind::Server,
            version: "1".to_owned(),
            contract_version: CONTRACT_VERSION,
            min_contract_version: ritornel_contract::MIN_CONTRACT_VERSION,
            presence: Some(PresenceHello {
                has_player: true,
                sends_now_playing: false,
                player: Some(PlayerSummary {
                    status: PlaybackStatus::Stopped,
                    output: None,
                    title: None,
                }),
                audio_problem: None,
            }),
        };
        self.core
            .with_stores(|stores| self.core.hello(stores, &session, &hello))
            .unwrap()
            .unwrap();
        let speaker = Speaker {
            core: Arc::clone(&self.core),
            session,
            state: Arc::new(Mutex::new(state(1, PlaybackStatus::Stopped, "Salt Road"))),
            asked: Arc::default(),
            fail_get: Arc::default(),
            get_seen: Arc::default(),
        };
        tokio::spawn(speaker.clone().answer());
        speaker
    }
}

/// A linked player: it answers the hub's calls and keeps what it was asked.
#[derive(Clone)]
struct Speaker {
    core: Arc<Core>,
    session: Arc<Session>,
    state: Arc<Mutex<PlaybackState>>,
    asked: Arc<Mutex<Vec<(String, Value)>>>,
    fail_get: Arc<std::sync::atomic::AtomicBool>,
    get_seen: Arc<Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>>>,
}

impl Speaker {
    async fn answer(self) {
        while let Some(frame) = self.session.next().await {
            let Frame::Request(request) = frame else {
                continue;
            };
            let outcome = if request.method == "playback.get" {
                if let Some(tx) = lock(&self.get_seen).as_ref() {
                    let _ = tx.send(());
                }
                if self.fail_get.load(std::sync::atomic::Ordering::Acquire) {
                    Err(RpcError::new(
                        ErrorCode::Unavailable,
                        "temporary player error",
                    ))
                } else {
                    Ok(json!(*lock(&self.state)))
                }
            } else {
                let params = request.params.unwrap_or_default();
                lock(&self.asked).push((request.method, params));
                Ok(json!({}))
            };
            self.session.answered(Response {
                id: Some(request.id),
                outcome,
            });
        }
    }

    /// Changes what it plays, and reports it.
    fn now(&self, status: PlaybackStatus, title: &str) {
        let state = {
            let mut held = lock(&self.state);
            *held = state(held.revision + 1, status, title);
            held.clone()
        };
        self.report(state);
    }

    fn report(&self, state: PlaybackState) {
        let event = PlaybackEvent {
            player_id: None,
            state,
        };
        self.core
            .link_event(&self.session, LinkPlayerEvent::Playback(Box::new(event)))
            .unwrap();
    }

    async fn until_asked(&self, method: &str) -> Value {
        let asked = || {
            lock(&self.asked)
                .iter()
                .find(|(asked, _)| asked == method)
                .map(|(_, params)| params.clone())
        };
        until(&format!("asked for {method}"), || {
            (asked().is_some(), lock(&self.asked).clone())
        })
        .await;
        asked().unwrap()
    }
}

fn command(byte: u8, player: Id) -> Value {
    json!({ "commandId": CommandId::from(id(byte)), "playerId": PlayerId::from(player) })
}

const KITCHEN: Id = Id::from_bytes([8; 16]);

#[test]
fn only_the_calls_that_play_take_the_keys_with_them() {
    let on = json!({ "playerId": PlayerId::from(KITCHEN) });
    for method in [
        "playback.play",
        "playback.resume",
        "playback.skip",
        "playback.jump",
    ] {
        assert_eq!(plays_on(method, Some(&on)), Some(Some(KITCHEN)), "{method}");
        assert_eq!(plays_on(method, Some(&json!({}))), Some(None), "{method}");
    }
    for method in [
        "playback.get",
        "playback.pause",
        "playback.stop",
        "playback.set",
        "playback.seek",
        "queue.window",
        "queue.edit",
    ] {
        assert_eq!(plays_on(method, Some(&on)), None, "{method}");
    }
    let add = json!({ "type": "add", "playerId": PlayerId::from(KITCHEN), "playIfEmpty": true });
    assert_eq!(plays_on("queue.edit", Some(&add)), Some(Some(KITCHEN)));
    let moved =
        json!({ "fromPlayerId": PlayerId::from(id(1)), "toPlayerId": PlayerId::from(KITCHEN) });
    assert_eq!(plays_on("playback.move", Some(&moved)), Some(Some(KITCHEN)));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_followed_is_shown_and_takes_the_keys() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    let desktop = hub.client();
    assert_eq!(hub.set_target(&desktop, Some(KITCHEN)).await, Some(KITCHEN));
    hub.system.until_shows("Salt Road", Status::Playing).await;
    assert!(hub.system.shown().unwrap().position_ms >= 20_000);

    // Each key names what it must, and no player: it has been routed.
    hub.system.press(Key::Toggle);
    let paused = speaker.until_asked("playback.pause").await;
    assert_eq!(paused.get("playerId"), None);
    hub.system.press(Key::Next);
    let skipped = speaker.until_asked("playback.skip").await;
    assert_eq!(skipped["fromEntryId"], json!(QueueEntryId::from(id(0xe1))));
    assert_eq!(skipped["direction"], "next");
    hub.system.press(Key::Seek(90_000));
    let sought = speaker.until_asked("playback.seek").await;
    assert_eq!(sought["positionMs"], 90_000);
    hub.system.press(Key::Volume(0.5));
    assert_eq!(speaker.until_asked("playback.set").await["volume"], 0.5);

    // It keeps up with what the player reports.
    speaker.now(PlaybackStatus::Paused, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Paused).await;
    hub.system.press(Key::Toggle);
    speaker.until_asked("playback.resume").await;
}

#[cfg(feature = "upnp")]
#[tokio::test(flavor = "multi_thread")]
async fn an_external_player_of_this_hub_takes_the_keys_until_it_has_gone() {
    use crate::external::discovery::Devices;
    let hub = Hub::with_services(super::super::CoreServices {
        external_start: Some(("127.0.0.1:9".parse().unwrap(), id(2))),
        ..Default::default()
    });
    let mock = crate::external::mock::Mock::new().await;
    let device = mock.device().await;
    let player = device.player_id;
    let desktop = hub.client();
    let key = json!({ "commandId": CommandId::from(id(1)) });
    hub.call(&desktop, "library.create", key).await.unwrap();
    hub.core.start_external_players().unwrap();
    let following = tokio::spawn(crate::dispatch::follow_devices(Arc::clone(&hub.core)));
    let unknown = json!(MediaTarget {
        player_id: Some(player.into())
    });
    let refused = hub
        .call(&desktop, "playback.setMediaTarget", unknown)
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorCode::NotFound);

    hub.core
        .devices
        .send_replace(Devices::from([(player, device)]));
    assert_eq!(hub.set_target(&desktop, Some(player)).await, Some(player));
    hub.until_heard(Heard::Reachable(PlaybackStatus::Stopped))
        .await;
    // With nothing to show the session is closed, and the key is pressed as
    // it would be passed on.
    let core = Arc::clone(&hub.core);
    tokio::task::spawn_blocking(move || core.media_key(Key::Volume(0.5)))
        .await
        .unwrap();
    let sent = || lock(&mock.firmware).calls.clone();
    until("turned the device down", || {
        let sent = sent();
        let volume = sent.iter().find(|(name, _)| name == "SetVolume");
        (
            volume.is_some_and(|(_, args)| args["DesiredVolume"] == "50"),
            sent.len(),
        )
    })
    .await;
    // Asked for still, it is waited for.
    hub.core.devices.send_replace(Devices::new());
    hub.until_heard(Heard::Unreachable).await;
    assert_eq!(hub.target(), Some(player));
    hub.core.close_session(&desktop);
    assert_eq!(hub.target(), None);
    following.abort();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_no_client_here_asked_for_never_takes_the_keys() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let studio = hub.link(id(9));
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    // Another linked server's client plays on the player, through this hub.
    let command = command(0xc1, KITCHEN);
    hub.call(&studio.session, "playback.resume", command)
        .await
        .unwrap();
    speaker.until_asked("playback.resume").await;
    speaker.now(PlaybackStatus::Playing, "Paper Wings");
    assert_eq!(hub.target(), None);
    // Nor may a linked server point this machine's keys.
    let params = json!({ "playerId": PlayerId::from(KITCHEN) });
    let refused = hub
        .call(&studio.session, "playback.setMediaTarget", params)
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorCode::Forbidden);
    // What follows it is taken in order, so this shows nothing before it.
    let desktop = hub.client();
    hub.set_target(&desktop, Some(id(9))).await;
    studio.now(PlaybackStatus::Playing, "Field Notes");
    hub.system.until_shows("Field Notes", Status::Playing).await;
    assert_eq!(lock(&hub.system.0).opened, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn playing_on_another_player_takes_the_keys_there_until_it_stops() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let cli = hub.client();
    lock(&speaker.state).status = PlaybackStatus::Playing;
    hub.call(&cli, "playback.resume", command(0xc1, KITCHEN))
        .await
        .unwrap();
    // The command ends, and the keys stay.
    hub.core.close_session(&cli);
    hub.system.until_shows("Salt Road", Status::Playing).await;
    speaker.now(PlaybackStatus::Stopped, "Salt Road");
    hub.system.until_closed().await;
    assert_eq!(hub.target(), None);
    // What another plays there later is not shown here.
    speaker.now(PlaybackStatus::Playing, "Paper Wings");
    assert_eq!(hub.target(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_asked_for_is_followed_through_a_stop_while_who_asked_is_there() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    hub.system.until_shows("Salt Road", Status::Playing).await;
    speaker.now(PlaybackStatus::Stopped, "Salt Road");
    hub.system.until_closed().await;
    assert_eq!(hub.target(), Some(KITCHEN));
    speaker.now(PlaybackStatus::Playing, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Playing).await;

    // The window closes while it plays: the keys stay until it stops.
    hub.core.close_session(&desktop);
    assert_eq!(hub.target(), Some(KITCHEN));
    speaker.now(PlaybackStatus::Paused, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Paused).await;
    speaker.now(PlaybackStatus::Stopped, "Paper Wings");
    hub.system.until_closed().await;
    assert_eq!(hub.target(), None);

    // Closed while it is stopped, nothing is left to follow.
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    hub.until_heard(Heard::Reachable(PlaybackStatus::Stopped))
        .await;
    hub.core.close_session(&desktop);
    assert_eq!(hub.target(), None);
}

/// A speaker that is back and playing, at someone else's asking, is not
/// shown, and its keys are not taken.
async fn is_not_followed_again(hub: &Hub) {
    let opened = lock(&hub.system.0).opened;
    let back = hub.link(KITCHEN);
    back.now(PlaybackStatus::Playing, "Paper Wings");
    assert_eq!(hub.target(), None);
    // What is followed after it is the first thing shown since.
    let studio = hub.link(id(9));
    studio.now(PlaybackStatus::Playing, "Field Notes");
    let desktop = hub.client();
    hub.set_target(&desktop, Some(id(9))).await;
    hub.system.until_shows("Field Notes", Status::Playing).await;
    assert_eq!(lock(&hub.system.0).opened, opened + 1);
    assert_eq!(*lock(&back.asked), []);
}

#[tokio::test(flavor = "multi_thread")]
async fn who_asked_for_a_player_out_of_reach_leaves_nothing_following_it() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    hub.core.close_session(&speaker.session);
    let desktop = hub.client();
    assert_eq!(hub.set_target(&desktop, Some(KITCHEN)).await, Some(KITCHEN));
    hub.until_heard(Heard::Unreachable).await;
    assert_eq!(hub.target(), Some(KITCHEN));
    hub.core.close_session(&desktop);
    assert_eq!(hub.target(), None);
    is_not_followed_again(&hub).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_lost_after_who_asked_for_it_closed_is_not_followed_again() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    hub.system.until_shows("Salt Road", Status::Playing).await;
    hub.core.close_session(&desktop);
    assert_eq!(hub.target(), Some(KITCHEN));
    // It goes without saying that it stopped.
    hub.core.close_session(&speaker.session);
    hub.system.until_closed().await;
    assert_eq!(hub.target(), None);
    is_not_followed_again(&hub).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_two_clients_asked_for_is_followed_until_both_have_gone() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let (first, second) = (hub.client(), hub.client());
    hub.set_target(&first, Some(KITCHEN)).await;
    hub.set_target(&second, Some(KITCHEN)).await;
    hub.until_heard(Heard::Reachable(PlaybackStatus::Stopped))
        .await;
    hub.core.close_session(&second);
    assert_eq!(hub.target(), Some(KITCHEN));
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    hub.system.until_shows("Salt Road", Status::Playing).await;
    speaker.now(PlaybackStatus::Stopped, "Salt Road");
    hub.system.until_closed().await;
    hub.core.close_session(&first);
    assert_eq!(hub.target(), None);

    // One that closed before its call was carried out asks for nothing.
    let (core, gone) = (Arc::clone(&hub.core), hub.client());
    core.close_session(&gone);
    tokio::task::spawn_blocking(move || core.follow(KITCHEN, Some(&gone)))
        .await
        .unwrap()
        .unwrap();
    until("let it go once it was read", || {
        let target = hub.target();
        (target.is_none(), target)
    })
    .await;
}

/// A stop on its way when a call plays there again ends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_overtaken_by_a_call_that_plays_is_not_the_end() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let cli = hub.client();
    lock(&speaker.state).status = PlaybackStatus::Playing;
    hub.call(&cli, "playback.resume", command(0xc1, KITCHEN))
        .await
        .unwrap();
    hub.system.until_shows("Salt Road", Status::Playing).await;
    let (_, following) = hub.core.media_followed().unwrap();

    // The stop is said, and the player is playing again by the time it is
    // read.
    lock(&speaker.state).revision = 9;
    speaker.report(state(8, PlaybackStatus::Stopped, "Salt Road"));
    speaker.now(PlaybackStatus::Playing, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Playing).await;
    assert_eq!(hub.target(), Some(KITCHEN));

    // Or it was read before the call was carried out.
    let stopped = || Some(state(20, PlaybackStatus::Stopped, "Paper Wings"));
    let plays = hub.core.media_plays(following);
    hub.call(&cli, "playback.resume", command(0xc2, KITCHEN))
        .await
        .unwrap();
    assert!(hub.core.media_heard(following, stopped(), plays));
    assert_eq!(hub.target(), Some(KITCHEN));
    // With none since, it is over.
    let plays = hub.core.media_plays(following);
    assert!(!hub.core.media_heard(following, stopped(), plays));
    assert_eq!(hub.target(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_length_that_arrives_late_is_shown() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    let mut unread = state(2, PlaybackStatus::Playing, "Salt Road");
    unread.duration_ms = None;
    *lock(&speaker.state) = unread;
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    hub.system.until_shows("Salt Road", Status::Playing).await;
    assert_eq!(hub.system.shown().unwrap().duration_ms, None);
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    hub.system
        .until("showed the length", |shown| {
            shown.is_some_and(|shown| shown.duration_ms == Some(200_000))
        })
        .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_out_of_reach_is_not_shown_until_it_is_back() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    hub.system.until_shows("Salt Road", Status::Playing).await;
    hub.core.close_session(&speaker.session);
    hub.system.until_closed().await;
    assert_eq!(hub.target(), Some(KITCHEN));
    // A key does nothing while it is away.
    hub.system.press(Key::Toggle);

    let back = hub.link(KITCHEN);
    // Started again, it counts its states from the start.
    assert!(lock(&back.state).revision < lock(&speaker.state).revision);
    back.now(PlaybackStatus::Paused, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Paused).await;

    // Nothing is followed once the target is this server's own.
    assert_eq!(hub.set_target(&desktop, None).await, None);
    hub.system.until_closed().await;
    assert_eq!(hub.target(), None);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_player_started_again_unnoticed_is_read_afresh() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    lock(&speaker.state).revision = 50;
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    let desktop = hub.client();
    hub.set_target(&desktop, Some(KITCHEN)).await;
    hub.system.until_shows("Salt Road", Status::Playing).await;
    // One late from before is not shown.
    speaker.report(state(3, PlaybackStatus::Paused, "Late"));
    *lock(&speaker.state) = state(1, PlaybackStatus::Playing, "Salt Road");
    speaker.now(PlaybackStatus::Paused, "Paper Wings");
    hub.system.until_shows("Paper Wings", Status::Paused).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_target_is_a_linked_player_or_this_servers_own() {
    let hub = Hub::new();
    hub.link(KITCHEN);
    let desktop = hub.client();
    let params = json!({ "playerId": PlayerId::from(id(0x77)) });
    let refused = hub
        .call(&desktop, "playback.setMediaTarget", params)
        .await
        .unwrap_err();
    assert_eq!(refused.kind(), ErrorCode::NotFound);
    let own = hub.core.server_id();
    assert_eq!(hub.set_target(&desktop, Some(own)).await, None);
    assert_eq!(hub.target(), None);

    // A server with no media session follows nothing.
    let (core, _scratch) = crate::testing::core();
    let session = core.open_session(SessionGrant::OWNER).unwrap();
    core.media_follows_play(&session, Some(KITCHEN));
    assert!(core.media_followed().is_none());
}

/// Two running servers: a hub with one song, which has a cover, and a
/// satellite, each with a player and a client.
struct Pair {
    hub: Server,
    hub_client: Client,
    hub_system: System,
    desk: Server,
    desk_client: Client,
    desk_system: System,
    song: Value,
    _scratch: Scratch,
}

async fn play_server(scratch: &Scratch, name: &str) -> (Server, System) {
    let server = Server::start_run(
        HeldDir::take(scratch.path().join(name)).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds::default(),
        Run {
            playback: crate::PlaybackRun {
                output: Some(crate::Output::Null { speed: 1 }),
                ..Default::default()
            },
            ..Run::default()
        },
    )
    .await
    .unwrap();
    let system = System::attach(server.core());
    (server, system)
}

async fn client_of(server: &Server) -> Client {
    let (out, incoming) = server.connect_in_memory(TokenRole::Owner);
    let client = Client::over_memory(out, incoming);
    let hello = json!({
        "name": "listener",
        "kind": "cli",
        "version": "1",
        "contractVersion": CONTRACT_VERSION,
        "minContractVersion": ritornel_contract::MIN_CONTRACT_VERSION,
    });
    client.call_raw("server.hello", hello).await.unwrap();
    client
}

fn key() -> Id {
    ritornel_client::idempotency_key().unwrap()
}

impl Pair {
    async fn start() -> Self {
        let scratch = Scratch::new();
        let (hub, hub_system) = play_server(&scratch, "hub").await;
        let (desk, desk_system) = play_server(&scratch, "desk").await;
        let mut hub_client = client_of(&hub).await;
        let desk_client = client_of(&desk).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        let music = scratch.path().join("music");
        std::fs::create_dir(&music).unwrap();
        let seconds = u32::try_from(WAIT.as_secs()).unwrap() + 1;
        tone::write_aiff(&music.join("tone.aiff"), "Tone", "1", 440.0, seconds);
        std::fs::write(music.join("cover.png"), PNG).unwrap();
        let source = hub_client
            .call::<SourcesAdd>(&SourcesAddParams {
                command_id: key().into(),
                name: "music".to_owned(),
                path: music.to_str().unwrap().to_owned(),
            })
            .await
            .unwrap()
            .source;
        hub_client
            .subscribe(&[Topic::Jobs, Topic::Players])
            .await
            .unwrap();
        let scan = hub_client
            .call::<LibraryScan>(&ScanStartParams {
                command_id: key().into(),
                source_id: source.source_id,
            })
            .await
            .unwrap()
            .job;
        loop {
            if let Some(Ok(Event::Jobs(event))) = hub_client.next_event().await
                && event.job.job_id == scan.job_id
                && event.job.state.ended()
            {
                break;
            }
        }
        let found = hub_client
            .call_raw("sources.items", json!({ "path": music }))
            .await
            .unwrap();
        let song = found["tracks"][0]["trackId"].clone();
        let routes = [hub.endpoint().to_string()];
        let invite = hub_client
            .call_raw(
                "link.invite",
                json!({ "routes": routes, "role": "personal" }),
            )
            .await
            .unwrap();
        desk_client
            .call_raw(
                "link.manage",
                json!({
                    "type": "join",
                    "commandId": CommandId::from(key()),
                    "link": invite["link"],
                }),
            )
            .await
            .unwrap();
        while hub.core().require_online_player(desk.server_id()).is_err() {
            assert!(hub_client.next_event().await.is_some());
        }
        Self {
            hub,
            hub_client,
            hub_system,
            desk,
            desk_client,
            desk_system,
            song,
            _scratch: scratch,
        }
    }

    /// Plays the song on `player`, or on the client's own.
    async fn play(&self, client: &Client, player: Option<Id>) {
        let play = json!({
            "commandId": CommandId::from(key()),
            "playerId": player.map(PlayerId::from),
            "source": { "type": "tracks", "trackIds": [self.song] },
        });
        client.call_raw("playback.play", play).await.unwrap();
    }

    async fn status(client: &Client, player: Option<Id>) -> Value {
        let state = client
            .call_raw(
                "playback.get",
                json!({ "playerId": player.map(PlayerId::from) }),
            )
            .await
            .unwrap();
        state["status"].clone()
    }

    async fn until_status(client: &Client, player: Option<Id>, status: &str) {
        let deadline = Instant::now() + WAIT;
        while Self::status(client, player).await != status {
            assert!(Instant::now() < deadline, "it never was {status}");
            // sleep: between looks at the player, until the deadline.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    async fn stop(self) {
        self.desk.stop().await.unwrap();
        self.hub.stop().await.unwrap();
    }
}

async fn bounded(test: impl Future<Output = ()>) {
    tokio::time::timeout(2 * WAIT, test)
        .await
        .expect("the test never ended");
}

fn title(shown: Option<&Shown>) -> Option<&str> {
    shown?.title.as_deref()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_hub_controls_a_satellites_player_until_its_own_plays() {
    bounded(async {
        let pair = Pair::start().await;
        let desk = Some(pair.desk.server_id());
        pair.play(&pair.hub_client, desk).await;
        pair.hub_system
            .until("showed the satellite's song", |shown| {
                title(shown).is_some()
                    && shown.is_some_and(|shown| shown.status == Some(Status::Playing))
            })
            .await;
        // The machine that plays shows its own player, and follows none.
        pair.desk_system
            .until("showed its own song", |shown| title(shown).is_some())
            .await;
        assert!(pair.desk.core().media_followed().is_none());

        pair.hub_system.press(Key::Pause);
        Pair::until_status(&pair.desk_client, None, "paused").await;
        pair.hub_system
            .until("showed the pause", |shown| {
                shown.is_some_and(|shown| shown.status == Some(Status::Paused))
            })
            .await;

        // The hub's own player plays: the keys come back to it.
        pair.play(&pair.hub_client, None).await;
        assert!(pair.hub.core().media_followed().is_none());
        pair.hub_system
            .until("showed its own song", |shown| {
                shown.is_some_and(|shown| shown.status == Some(Status::Playing))
            })
            .await;
        pair.hub_system.press(Key::Pause);
        Pair::until_status(&pair.hub_client, None, "paused").await;
        // What the hub's player did was nothing to the satellite's machine.
        assert!(pair.desk.core().media_followed().is_none());
        pair.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_controls_the_hubs_player_and_shows_its_cover() {
    bounded(async {
        let pair = Pair::start().await;
        let hub = pair.hub.server_id();
        pair.play(&pair.desk_client, Some(hub)).await;
        pair.desk_system
            .until("showed the hub's song with its cover", |shown| {
                shown.is_some_and(|shown| {
                    shown.status == Some(Status::Playing)
                        && shown.cover.as_ref().is_some_and(|cover| cover.exists())
                })
            })
            .await;
        assert!(pair.hub.core().media_followed().is_none());

        pair.desk_system.press(Key::Toggle);
        Pair::until_status(&pair.hub_client, None, "paused").await;
        pair.desk_system
            .until("showed the pause", |shown| {
                shown.is_some_and(|shown| shown.status == Some(Status::Paused))
            })
            .await;
        pair.desk_system.press(Key::Play);
        Pair::until_status(&pair.hub_client, None, "playing").await;

        // The hub clears its queue.
        pair.hub_client
            .call_raw(
                "queue.edit",
                json!({ "type": "clear", "commandId": CommandId::from(key()) }),
            )
            .await
            .unwrap();
        pair.desk_system.until_closed().await;
        assert!(pair.desk.core().media_followed().is_none());

        // Asked for, it is followed until the hub goes.
        let params = json!({ "playerId": PlayerId::from(hub) });
        let answer = pair
            .desk_client
            .call_raw("playback.setMediaTarget", params)
            .await
            .unwrap();
        assert_eq!(answer, json!({ "playerId": PlayerId::from(hub) }));
        pair.play(&pair.hub_client, None).await;
        pair.desk_system
            .until("showed the hub's song", |shown| title(shown).is_some())
            .await;
        pair.hub.stop().await.unwrap();
        pair.desk_system.until_closed().await;
        pair.desk.stop().await.unwrap();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_move_takes_the_keys_with_the_music() {
    bounded(async {
        let pair = Pair::start().await;
        let (hub, desk) = (pair.hub.server_id(), pair.desk.server_id());
        pair.play(&pair.hub_client, None).await;
        Pair::until_status(&pair.hub_client, None, "playing").await;
        let move_of = async |from: Id, to: Id| {
            let state = pair
                .hub_client
                .call_raw("playback.get", json!({ "playerId": PlayerId::from(from) }))
                .await
                .unwrap();
            json!({
                "commandId": CommandId::from(key()),
                "fromPlayerId": PlayerId::from(from),
                "toPlayerId": PlayerId::from(to),
                "entryId": state["entryId"],
            })
        };
        let move_it = async |movement: &Value| {
            let hub = &pair.hub_client;
            hub.call_raw("playback.move", movement.clone()).await
        };
        move_it(&move_of(hub, desk).await).await.unwrap();
        Pair::until_status(&pair.desk_client, None, "playing").await;
        until("followed the music", || {
            let followed = pair.hub.core().media_followed().map(|(player, _)| player);
            (followed == Some(desk), followed)
        })
        .await;
        pair.hub_system.press(Key::Pause);
        Pair::until_status(&pair.desk_client, None, "paused").await;
        pair.hub_system.press(Key::Play);
        Pair::until_status(&pair.desk_client, None, "playing").await;

        // The hub lets go of where the first move came from in the background,
        // and refuses one that overlaps until then: the same command is sent
        // again. Any other refusal is one.
        let back = move_of(desk, hub).await;
        let deadline = Instant::now() + WAIT;
        while let Err(refused) = move_it(&back).await {
            assert!(
                matches!(&refused, ritornel_client::Error::Call(error)
                    if error.kind() == ErrorCode::Unavailable
                        && error.message == "a move is in progress on this player"),
                "{refused:?}"
            );
            assert!(Instant::now() < deadline, "the first move was never over");
            // sleep: between tries, until the deadline; no event says the hub
            // has let go.
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        Pair::until_status(&pair.hub_client, None, "playing").await;
        assert!(pair.hub.core().media_followed().is_none());
        pair.hub_system.press(Key::Pause);
        Pair::until_status(&pair.hub_client, None, "paused").await;
        pair.stop().await;
    })
    .await;
}

/// A session that asked for the player is open throughout, which would keep
/// a player merely out of reach followed.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_unlinked_is_followed_no_more_on_its_hub() {
    bounded(async {
        let pair = Pair::start().await;
        let desk = pair.desk.server_id();
        let params = json!({ "playerId": PlayerId::from(desk) });
        pair.hub_client
            .call_raw("playback.setMediaTarget", params.clone())
            .await
            .unwrap();
        pair.play(&pair.hub_client, Some(desk)).await;
        pair.hub_system
            .until("showed the satellite's song", |shown| {
                title(shown).is_some()
            })
            .await;
        pair.hub_client
            .call_raw(
                "link.manage",
                json!({
                    "type": "unlink",
                    "commandId": CommandId::from(key()),
                    "serverId": ServerId::from(desk),
                }),
            )
            .await
            .unwrap();
        assert!(pair.hub.core().media_followed().is_none());
        pair.hub_system.until_closed().await;
        let refused = pair
            .hub_client
            .call_raw("playback.setMediaTarget", params)
            .await;
        assert!(
            matches!(&refused, Err(ritornel_client::Error::Call(error))
                if error.kind() == ErrorCode::NotFound),
            "{refused:?}"
        );
        pair.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_that_leaves_its_hub_follows_none_of_its_players() {
    bounded(async {
        let pair = Pair::start().await;
        let hub = pair.hub.server_id();
        pair.desk_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(hub) }),
            )
            .await
            .unwrap();
        pair.play(&pair.desk_client, Some(hub)).await;
        pair.desk_system
            .until("showed the hub's song", |shown| title(shown).is_some())
            .await;
        pair.desk_client
            .call_raw(
                "link.manage",
                json!({ "type": "unlink", "commandId": CommandId::from(key()) }),
            )
            .await
            .unwrap();
        assert!(pair.desk.core().media_followed().is_none());
        pair.desk_system.until_closed().await;
        // The hub plays on, and nothing of it is shown here.
        assert_eq!(Pair::status(&pair.hub_client, None).await, "playing");
        assert_eq!(pair.desk_system.shown(), None);
        pair.stop().await;
    })
    .await;
}

/// Following a player uses an internal async subscription rather than opening a
/// synthetic client session, so it succeeds even when `max_sessions` is full.
#[tokio::test(flavor = "multi_thread")]
async fn following_a_player_uses_no_client_session_slot() {
    let hub = Hub::new();
    let speaker = hub.link(KITCHEN);
    speaker.now(PlaybackStatus::Playing, "Salt Road");
    let desktop = hub.client();
    let _filler_a = hub.client();
    let _filler_b = hub.client();
    assert!(
        hub.core.open_session(SessionGrant::OWNER).is_none(),
        "all client session slots should be occupied"
    );

    assert_eq!(hub.set_target(&desktop, Some(KITCHEN)).await, Some(KITCHEN));
    hub.system.until_shows("Salt Road", Status::Playing).await;
    assert_eq!(hub.core.sessions().len(), 4);

    hub.core.stop_media_target(Duration::from_secs(5)).await;
    assert!(hub.core.media_followed().is_none());
}

/// Stopping a server cleanly cancels and joins active media-target followers on
/// both hub and satellite without hanging or leaking tasks.
#[tokio::test(flavor = "multi_thread")]
async fn stopping_a_server_joins_an_active_media_target_follower() {
    bounded(async {
        let pair = Pair::start().await;
        let hub_id = pair.hub.server_id();
        let desk_id = pair.desk.server_id();
        pair.hub_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(desk_id) }),
            )
            .await
            .unwrap();
        pair.play(&pair.hub_client, Some(desk_id)).await;
        pair.hub_system
            .until("hub shows satellite track", |shown| title(shown).is_some())
            .await;
        // Ask the satellite to follow the hub after the satellite is already
        // playing, so both servers hold an active follower when stopped.
        pair.desk_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(hub_id) }),
            )
            .await
            .unwrap();

        let hub_core = Arc::clone(pair.hub.core());
        let desk_core = Arc::clone(pair.desk.core());
        assert!(hub_core.media_followed().is_some());
        assert!(desk_core.media_followed().is_some());
        pair.stop().await;
        assert!(hub_core.media_followed().is_none());
        assert!(desk_core.media_followed().is_none());
    })
    .await;
}

/// When the hub cannot admit the satellite's media-event stream (e.g., all hub
/// session slots are occupied after the satellite's ordinary uplink is open),
/// the follower must not bypass subscribe-before-read by calling `playback.get`
/// over the ordinary uplink (which would also refresh the hub's wake window).
#[tokio::test(flavor = "multi_thread")]
async fn satellite_does_not_read_when_media_subscription_is_refused() {
    bounded(async {
        let pair = Pair::start().await;
        let hub_id = pair.hub.server_id();
        pair.play(&pair.hub_client, None).await;
        Pair::until_status(&pair.hub_client, None, "playing").await;

        // Open the satellite's ordinary uplink connection first.
        pair.desk_client
            .call_raw("players.list", json!({}))
            .await
            .unwrap();

        // Fill every remaining session slot on the hub so `subscribe_media` is
        // refused while `uplink.call` over the already-open uplink still works.
        let mut fillers = Vec::new();
        while let Some(session) = pair.hub.core().open_session(SessionGrant::OWNER) {
            fillers.push(session);
        }

        pair.desk_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(hub_id) }),
            )
            .await
            .unwrap();

        let desk_core = Arc::clone(pair.desk.core());
        until("refused event stream marks target unreachable", || {
            let heard = lock(&desk_core.media_target.0)
                .followed
                .as_ref()
                .map(|followed| followed.heard);
            (
                heard == Some(Heard::Unreachable),
                format!("heard {heard:?}"),
            )
        })
        .await;
        assert_eq!(pair.desk_system.shown(), None);

        // A follower-only HTTP 503 refusal must not mark a healthy hub away,
        // clear its shared hub metadata, or arm the shared reconnect backoff.
        let desk_uplink = desk_core.uplink().unwrap();
        assert!(!desk_uplink.away(), "healthy hub must stay reachable");
        assert!(
            desk_uplink.snapshot().1.is_some(),
            "shared hub metadata must remain populated"
        );
        pair.desk_client
            .call_raw("players.list", json!({}))
            .await
            .unwrap();

        // Stop the follower and release all filler slots, then verify a fresh
        // ordinary uplink connection succeeds right away (no `failed_at_ms`
        // backoff from the follower's HTTP 503).
        desk_core.unfollow();
        for session in &fillers {
            pair.hub.core().close_session(session);
        }
        drop(fillers);
        desk_uplink.clear_own();
        let check = Arc::clone(&desk_uplink);
        tokio::task::spawn_blocking(move || check.call("players.list", json!({})))
            .await
            .unwrap()
            .expect("fresh uplink call must not be blocked by follower 503 backoff");

        pair.stop().await;
    })
    .await;
}

/// Once shutdown begins (clearing the followed remote target), a queued media
/// key must not divert onto the local player or resume it after its final
/// shutdown checkpoint.
#[tokio::test(flavor = "multi_thread")]
async fn queued_media_key_during_shutdown_does_not_resume_local_player() {
    bounded(async {
        let pair = Pair::start().await;
        let desk_id = pair.desk.server_id();
        // Load a local track on the hub, then pause it.
        pair.play(&pair.hub_client, None).await;
        Pair::until_status(&pair.hub_client, None, "playing").await;
        pair.hub_client
            .call_raw(
                "playback.pause",
                json!({ "commandId": CommandId::from(key()) }),
            )
            .await
            .unwrap();
        Pair::until_status(&pair.hub_client, None, "paused").await;

        // Follow the satellite so media keys point away from the hub's player.
        pair.hub_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(desk_id) }),
            )
            .await
            .unwrap();
        assert_eq!(
            pair.hub.core().media_followed().map(|(id, _)| id),
            Some(desk_id)
        );

        // Shutdown clears the remote target; a late queued Play key must be
        // dropped rather than resuming the paused local player.
        let hub_core = Arc::clone(pair.hub.core());
        hub_core.begin_shutdown();
        assert!(hub_core.media_followed().is_none());
        let key_core = Arc::clone(&hub_core);
        tokio::task::spawn_blocking(move || key_core.media_key(Key::Play))
            .await
            .unwrap();
        assert!(!hub_core.playing());

        // Shutting down the local player also removes it so nothing can resume
        // it after the final checkpoint.
        let shut_core = Arc::clone(&hub_core);
        tokio::task::spawn_blocking(move || shut_core.shutdown_player())
            .await
            .unwrap();
        assert!(!hub_core.has_player());

        pair.stop().await;
    })
    .await;
}

/// With only one hub session slot free and no open ordinary uplink connection,
/// a satellite follower reuses its subscribed hub connection for its initial
/// `playback.get` read and subsequent media keys rather than opening a second
/// hub socket.
#[tokio::test(flavor = "multi_thread")]
async fn satellite_follows_and_handles_media_key_with_one_free_hub_slot() {
    bounded(async {
        let pair = Pair::start().await;
        let hub_id = pair.hub.server_id();
        pair.play(&pair.hub_client, None).await;
        Pair::until_status(&pair.hub_client, None, "playing").await;
        pair.hub_client
            .call_raw(
                "playback.pause",
                json!({ "commandId": CommandId::from(key()) }),
            )
            .await
            .unwrap();
        Pair::until_status(&pair.hub_client, None, "paused").await;

        // Ensure the satellite has no open ordinary uplink connection, then
        // occupy every hub session slot except one.
        pair.desk.core().uplink().unwrap().clear_own();
        let mut fillers = Vec::new();
        while let Some(session) = pair.hub.core().open_session(SessionGrant::OWNER) {
            fillers.push(session);
        }
        let free_slot = fillers.pop().expect("at least one filler slot");
        pair.hub.core().close_session(&free_slot);
        drop(free_slot);
        let before_ids: BTreeSet<u64> = pair
            .hub
            .core()
            .sessions()
            .iter()
            .map(|session| session.id())
            .collect();

        pair.desk_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(hub_id) }),
            )
            .await
            .unwrap();
        pair.desk_system
            .until(
                "satellite shows paused hub track using single hub slot",
                |s| {
                    s.as_ref()
                        .is_some_and(|st| st.status == Some(Status::Paused))
                },
            )
            .await;

        // Media keys reuse the same subscribed hub connection without needing
        // a second hub session slot.
        pair.desk_system.press(Key::Play);
        Pair::until_status(&pair.hub_client, None, "playing").await;
        pair.desk_system
            .until("satellite shows playing hub track before disconnect", |s| {
                s.as_ref()
                    .is_some_and(|st| st.status == Some(Status::Playing))
            })
            .await;
        assert!(!pair.desk.core().uplink().unwrap().has_own());

        // Force the follower's hub connection closed while keeping the hub at
        // the exact same one-free-slot capacity. Even a media key pressed
        // while disconnected must not open `uplink.own` and steal the sole
        // hub slot; recovery must re-subscribe on that single slot.
        let follower_sessions: Vec<_> = pair
            .hub
            .core()
            .sessions()
            .into_iter()
            .filter(|session| !before_ids.contains(&session.id()))
            .collect();
        assert_eq!(follower_sessions.len(), 1);
        let desk_core = Arc::clone(pair.desk.core());
        // Free one hub slot while clearing `Followed.hub` so a buggy fallback
        // to `Uplink::call` would open and cache `uplink.own` instead of
        // hitting 503; verify the key neither opens `uplink.own` nor pauses
        // the hub.
        let temp_slot = fillers.pop().expect("a second filler slot");
        pair.hub.core().close_session(&temp_slot);
        drop(temp_slot);
        if let Some(followed) = lock(&desk_core.media_target.0).followed.as_mut() {
            followed.hub = None;
        }
        let key_core = Arc::clone(&desk_core);
        tokio::task::spawn_blocking(move || key_core.media_key(Key::Pause))
            .await
            .unwrap();
        assert!(!pair.desk.core().uplink().unwrap().has_own());
        let hub_state = pair
            .hub_client
            .call_raw("playback.get", json!({}))
            .await
            .unwrap();
        assert_eq!(hub_state["status"], "playing");
        fillers.push(
            pair.hub
                .core()
                .open_session(SessionGrant::OWNER)
                .expect("refill temporary hub slot"),
        );

        pair.hub.core().close_session(&follower_sessions[0]);
        pair.hub_client
            .call_raw(
                "playback.pause",
                json!({ "commandId": CommandId::from(key()) }),
            )
            .await
            .unwrap();
        Pair::until_status(&pair.hub_client, None, "paused").await;
        pair.desk_system
            .until("satellite reconnects and shows paused hub track", |s| {
                s.as_ref()
                    .is_some_and(|st| st.status == Some(Status::Paused))
            })
            .await;
        pair.desk_system.press(Key::Play);
        Pair::until_status(&pair.hub_client, None, "playing").await;
        assert!(!pair.desk.core().uplink().unwrap().has_own());

        for session in &fillers {
            pair.hub.core().close_session(session);
        }
        drop(fillers);
        pair.stop().await;
    })
    .await;
}

/// Unrelated playback events from another player must not reset a held target's
/// `ASK_AGAIN` retry deadline while the followed player is still unread.
#[tokio::test(start_paused = true)]
async fn unrelated_playback_events_do_not_postpone_held_target_retry() {
    use std::sync::atomic::Ordering;

    let hub = Hub::new();
    let kitchen = hub.link(KITCHEN);
    let bedroom = hub.link(id(10));
    kitchen.fail_get.store(true, Ordering::Release);
    let (get_tx, mut get_rx) = tokio::sync::mpsc::unbounded_channel();
    *lock(&kitchen.get_seen) = Some(get_tx);

    let desktop = hub.client();
    assert_eq!(hub.set_target(&desktop, Some(KITCHEN)).await, Some(KITCHEN));
    get_rx.recv().await.expect("initial playback.get");
    let deadline = Instant::now() + WAIT;
    while lock(&hub.core.media_target.0)
        .followed
        .as_ref()
        .map(|followed| followed.heard)
        != Some(Heard::Unreachable)
    {
        assert!(Instant::now() < deadline, "never marked unreachable");
        tokio::task::yield_now().await;
    }
    // Let `Following::drive` enter its `select!` and arm the retry deadline.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    let start = tokio::time::Instant::now();

    // Kitchen can answer again, without emitting `Event::Players` or its own
    // playback event; bedroom emits unrelated playback events every 4s.
    *lock(&kitchen.state) = state(2, PlaybackStatus::Playing, "Salt Road");
    kitchen.fail_get.store(false, Ordering::Release);

    tokio::time::advance(Duration::from_secs(4)).await;
    bedroom.now(PlaybackStatus::Playing, "Noise 1");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(get_rx.try_recv().is_err(), "retried too early at 4s");

    tokio::time::advance(Duration::from_secs(4)).await;
    bedroom.now(PlaybackStatus::Playing, "Noise 2");
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert!(get_rx.try_recv().is_err(), "retried too early at 8s");

    // Tokio's paused clock advances directly to the retry deadline: ~10s if
    // preserved across unrelated events, vs ~18s if bedroom's 8s event reset it.
    get_rx.recv().await.expect("retry playback.get");
    let elapsed = start.elapsed();
    assert!(
        elapsed >= ASK_AGAIN && elapsed < Duration::from_secs(12),
        "unrelated events postponed retry deadline to {elapsed:?}"
    );

    let deadline = Instant::now() + WAIT;
    while hub.system.shown().as_ref().and_then(|s| s.title.as_deref()) != Some("Salt Road") {
        assert!(Instant::now() < deadline, "recovered track never shown");
        tokio::task::yield_now().await;
    }
    hub.core.stop_media_target(Duration::from_secs(5)).await;
}

/// When a satellite's presence marks the hub away (`hub_changed`) while the
/// follower's own hub socket stays open, local `Event::Players` must clear OS
/// controls immediately, release an unheld target, and recover a held target
/// once the hub answers again.
#[tokio::test(flavor = "multi_thread")]
async fn satellite_clears_and_releases_target_when_hub_becomes_away_with_open_stream() {
    bounded(async {
        let pair = Pair::start().await;
        let hub_id = pair.hub.server_id();
        let desk_core = Arc::clone(pair.desk.core());
        let desk_uplink = desk_core.uplink().unwrap();

        // Unheld target: playing on the hub follows it without `asked_by`.
        pair.play(&pair.desk_client, Some(hub_id)).await;
        pair.desk_system
            .until("satellite shows playing hub track", |shown| {
                shown.is_some_and(|st| st.status == Some(Status::Playing))
            })
            .await;
        assert_eq!(desk_core.media_followed().map(|(id, _)| id), Some(hub_id));

        // Mark the hub away while keeping the follower's hub socket open.
        desk_uplink.lost_for_test("presence ping timed out");
        desk_core.hub_changed();
        pair.desk_system.until_closed().await;
        until("unheld target released on hub outage", || {
            let followed = desk_core.media_followed();
            (followed.is_none(), followed)
        })
        .await;

        // Restore hub reachability via a fresh uplink hello, then follow held.
        desk_uplink.clear_own();
        let recover = Arc::clone(&desk_uplink);
        tokio::task::spawn_blocking(move || recover.call("players.list", json!({})))
            .await
            .unwrap()
            .unwrap();
        assert!(!desk_uplink.away());

        pair.desk_client
            .call_raw(
                "playback.setMediaTarget",
                json!({ "playerId": PlayerId::from(hub_id) }),
            )
            .await
            .unwrap();
        pair.desk_system
            .until("satellite shows held hub track", |shown| {
                shown.is_some_and(|st| st.status == Some(Status::Playing))
            })
            .await;

        // Held target clears OS controls and becomes unreachable while staying
        // followed, then recovers immediately once the hub answers again.
        until("held target marked unreachable on hub outage", || {
            // At each look, as presence is soon back.
            desk_uplink.lost_for_test("presence ping timed out");
            desk_core.hub_changed();
            let heard = lock(&desk_core.media_target.0)
                .followed
                .as_ref()
                .map(|followed| followed.heard);
            let closed = pair.desk_system.shown().is_none();
            (closed && heard == Some(Heard::Unreachable), heard)
        })
        .await;
        assert_eq!(desk_core.media_followed().map(|(id, _)| id), Some(hub_id));

        desk_uplink.clear_own();
        let recover = Arc::clone(&desk_uplink);
        tokio::task::spawn_blocking(move || recover.call("players.list", json!({})))
            .await
            .unwrap()
            .unwrap();
        assert!(!desk_uplink.away());
        pair.desk_system
            .until("held target recovers immediately on hub return", |shown| {
                shown.is_some_and(|st| st.status == Some(Status::Playing))
            })
            .await;

        pair.stop().await;
    })
    .await;
}

/// The follower's connection may have died with the network, so it goes with
/// the others when the hub is lost, though the hub is back before it looks.
#[tokio::test(flavor = "multi_thread")]
async fn follower_connection_goes_though_the_hub_is_back_at_once() {
    bounded(async {
        let pair = Pair::start().await;
        let desk_core = Arc::clone(pair.desk.core());
        let desk_uplink = desk_core.uplink().unwrap();
        pair.play(&pair.desk_client, Some(pair.hub.server_id()))
            .await;
        pair.desk_system
            .until("satellite shows playing hub track", |shown| {
                shown.is_some_and(|st| st.status == Some(Status::Playing))
            })
            .await;
        let connection = || {
            let state = lock(&desk_core.media_target.0);
            state.followed.as_ref().and_then(|f| f.hub.clone())
        };
        let old = connection().unwrap();

        let info = desk_uplink.snapshot().1.unwrap();
        desk_uplink.lost_for_test("presence ping timed out");
        desk_uplink.answered_for_test(info);
        desk_core.hub_changed();
        until("follower connects again", || {
            let new = connection().is_some_and(|now| !Arc::ptr_eq(&now, &old));
            (new, new)
        })
        .await;

        pair.stop().await;
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn disposal_clears_local_media_session_while_preserving_followed() {
    let (core, _scratch) = crate::testing::core();
    let system = System::attach(&core);
    let mut local_track = ritornel_playback::TrackDisplay::new(Id::from_bytes([2; 16]));
    local_track.title = Some("Local Song".to_owned());
    let local_state = PlayerState {
        revision: 1,
        status: Status::Playing,
        current: Some(ritornel_playback::NowPlaying {
            entry_id: Id::from_bytes([1; 16]),
            index: 0,
            track: Some(local_track),
            format: None,
        }),
        position_ms: 0,
        duration_ms: Some(120_000),
        queue_revision: 1,
        queue_length: 1,
        shuffle: false,
        repeat: ritornel_playback::Repeat::Off,
        output: Default::default(),
        output_mode: OutputMode::Shared,
        output_failing: None,
        volume: 1.0,
        muted: false,
        seeks: 0,
    };
    core.show_in_media_session(Some(&local_state));
    system.until_shows("Local Song", Status::Playing).await;

    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        core.own
            .open
            .with_state_for_test(|| panic!("poison open for disposal"));
    }));
    core.dispose_poisoned_slot(&core.own);
    system.until_closed().await;

    let followed = PlaybackState {
        revision: 1,
        status: PlaybackStatus::Paused,
        entry_id: Some(QueueEntryId::from(Id::from_bytes([3; 16]))),
        index: Some(0),
        track: Some(TrackSummary {
            track_id: Id::from_bytes([4; 16]).into(),
            recording_id: None,
            release_id: None,
            title: Some("Remote Song".to_owned()),
            artist: None,
            album: None,
            disc_number: None,
            track_number: None,
            duration_ms: Some(120_000),
            image_id: None,
            rating: None,
            loved: false,
        }),
        copy: None,
        position_ms: 500,
        duration_ms: Some(120_000),
        volume: 1.0,
        muted: false,
        shuffle: false,
        repeat: Repeat::Off,
        output: OutputInfo {
            name: "Remote".to_owned(),
            mode: OutputMode::Shared,
            sample_rate_hz: 48_000,
            channels: 2,
            problem: None,
        },
        queue_revision: 1,
        queue_length: 1,
    };
    let media = core.media_session().unwrap();
    core.show_in_media_session(Some(&local_state));
    system.until_shows("Local Song", Status::Playing).await;
    media.show_followed(Some(followed));
    system.until_shows("Remote Song", Status::Paused).await;

    let opened_before = lock(&system.0).opened;
    core.dispose_poisoned_slot(&core.own);
    // Followed preservation across `Own(None)` is deterministically verified by
    // `media_session::tests::shows_own_none_preserves_followed_then_closes_on_show_own`;
    // here we check `dispose_poisoned_slot` clears `own` without closing/reopening it.
    let shown = system
        .shown()
        .expect("followed session closed on local disposal");
    assert_eq!(shown.title.as_deref(), Some("Remote Song"));
    assert_eq!(shown.status, Some(Status::Paused));
    assert_eq!(shown.position_ms, 500);
    assert_eq!(lock(&system.0).opened, opened_before);

    // Switching back to the disposed local player must close rather than
    // resurrecting the cleared local state, confirming `Own(None)` ran.
    media.show_own();
    system.until_closed().await;
    assert_eq!(lock(&system.0).opened, opened_before);
    core.stop_media_session();
}
