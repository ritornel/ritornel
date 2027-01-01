use ritornel_client::contract::methods::{
    LibraryCreate, PlaybackSeek, PlaybackStop, ServerStatus, TracksList,
};
use ritornel_client::contract::{LibraryCreateParams, NoParams, PlaybackSeekParams};

use super::cache::{heard, kept, play, resume, state, until, write_track, write_wav};
use super::*;

/// How long a slow hub waits before each part of a master, 256 KiB or what is
/// left of the range asked for: long enough that a master of minutes is far
/// from whole when its start is heard.
const PACE: Duration = Duration::from_secs(1);

/// Ten minutes, 9.6 MB, and one, 960 kB, for those played to their end.
const LONG: u32 = 600;
const SHORT: u32 = 60;

/// A hub with one track written by `write`, sent a part each `pace`, and a
/// satellite that plays at `speed`, not linked to it yet, with a client of
/// each.
async fn hub_of(
    scratch: &Scratch,
    pace: Option<Duration>,
    speed: u32,
    write: impl FnOnce(&Path),
) -> (Server, Client, Server, Client) {
    let music = scratch.data_dir("music");
    write(&music);
    let hub = Server::start_run(
        HeldDir::take(scratch.data_dir("hub")).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds {
            stop_grace: Duration::from_millis(100),
            // Keep idle keep-alive connections open past backpressure-test
            // read deadlines so hub idle close + relay shutdown cannot mask a
            // missing TLS flush.
            header_wait: Duration::from_secs(60),
            ..Bounds::default()
        },
        Run {
            audio_pace: pace,
            ..Run::default()
        },
    )
    .await
    .unwrap();
    let mut hub_client = client(scratch, "hub", &hub).await;
    hub_client
        .call::<LibraryCreate>(&LibraryCreateParams {
            command_id: key().into(),
        })
        .await
        .unwrap();
    scan_folder(&mut hub_client, &music).await;
    let desk = start_playing_with(scratch, "desk", speed, None).await;
    let desk_client = client(scratch, "desk", &desk).await;
    (hub, hub_client, desk, desk_client)
}

/// A hub with one WAV track of `seconds`, sent a part each `pace`, and a
/// satellite that plays at `speed`, not linked to it yet, with a client of
/// each.
async fn hub_of_one_track(
    scratch: &Scratch,
    seconds: u32,
    pace: Option<Duration>,
    speed: u32,
) -> (Server, Client, Server, Client) {
    hub_of(scratch, pace, speed, |music| {
        write_track(&music.join("a.wav"), seconds, 100);
    })
    .await
}

/// The one track there is.
async fn track(client: &Client) -> ritornel_client::contract::Id {
    (song_ids(&client.call::<TracksList>(&songs()).await.unwrap().items)[0]).into()
}

async fn stop(client: &Client) {
    client
        .call::<PlaybackStop>(&PlaybackCommandParams {
            player_id: None,
            command_id: key().into(),
        })
        .await
        .unwrap();
}

async fn seek(client: &Client, position_ms: u64) {
    let entry_id = state(client).await.entry_id.unwrap();
    client
        .call::<PlaybackSeek>(&PlaybackSeekParams {
            player_id: None,
            command_id: key().into(),
            entry_id,
            position_ms,
        })
        .await
        .unwrap();
}

/// Waits until the master is kept, and holds it to the hub's.
async fn whole(scratch: &Scratch) {
    let sent = std::fs::read(scratch.data_dir("music").join("a.wav")).unwrap();
    while kept(scratch).is_empty() {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(kept(scratch)[0].1 == sent);
    assert_eq!(partial(scratch), Vec::<PathBuf>::new());
}

async fn failed_reason(client: &Client) -> Option<String> {
    let window = client
        .call::<QueueWindow>(&QueueWindowParams {
            player_id: None,
            offset: 0,
            limit: None,
            order: None,
        })
        .await
        .unwrap();
    window.entries[0].failed_reason.clone()
}

/// A track begins long before its master is whole, and a seek far past what
/// has come is played from there, what was passed over still to come.
#[tokio::test(flavor = "multi_thread")]
async fn a_track_begins_and_is_sought_in_before_its_master_is_whole() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) =
            hub_of_one_track(&scratch, LONG, Some(PACE), 1).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        assert_eq!(partial(&scratch).len(), 1);
        assert_eq!(kept(&scratch), []);

        seek(&desk_client, 500_000).await;
        let sought = until(&desk_client, |state| {
            state.status == PlaybackStatus::Playing && state.position_ms > 500_000
        })
        .await;
        assert!(sought.position_ms < 560_000, "{sought:?}");
        assert_eq!(partial(&scratch).len(), 1);
        assert_eq!(kept(&scratch), []);
        assert_eq!(failed_reason(&desk_client).await, None);
    })
    .await;
}

/// Pulled in ranges, out of order, over connections kept open, what is kept
/// is the master.
#[tokio::test(flavor = "multi_thread")]
async fn a_master_pulled_out_of_order_is_kept_whole() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) =
            hub_of_one_track(&scratch, LONG, Some(Duration::from_millis(100)), 1).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        seek(&desk_client, 400_000).await;
        until(&desk_client, |state| state.position_ms > 400_000).await;
        seek(&desk_client, 200_000).await;
        until(&desk_client, |state| {
            state.status == PlaybackStatus::Playing
                && (200_001..300_000).contains(&state.position_ms)
        })
        .await;
        whole(&scratch).await;
        // Played again, it is the one kept.
        stop(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        whole(&scratch).await;
    })
    .await;
}

/// A hub that goes while a master comes leaves what has come playing, and
/// then the player paused where it got to. Back, it is played on from there
/// as one listen, to the end.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_goes_as_a_master_comes_pauses_it_where_it_got_to() {
    bounded(async {
        let scratch = Scratch::new();
        // Match the null output's native 48 kHz stereo format so debug playback
        // skips software resampling and stays far ahead of the hub's paced chunks
        // (256 KiB / PACE = 1.37x real time vs 8x playback, ~30 chunks total),
        // while staying above the 30 s play rule so the resumed listen still counts.
        let seconds = 40;
        let (hub, hub_client, desk, mut desk_client) = hub_of(&scratch, Some(PACE), 8, |music| {
            write_wav(&music.join("a.wav"), seconds, 48_000, 2, 100);
        })
        .await;
        let port = hub.endpoint().port();
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        // It waits for more, and says so.
        let waits = until(&desk_client, |state| {
            assert_ne!(state.status, PlaybackStatus::Stopped, "{state:?}");
            state.status == PlaybackStatus::Buffering && state.position_ms > 0
        })
        .await;
        assert!(waits.copy.is_some(), "{waits:?}");

        drop(hub_client);
        hub.stop().await.unwrap();
        let paused = until(&desk_client, |state| {
            assert_ne!(state.status, PlaybackStatus::Stopped, "{state:?}");
            state.status == PlaybackStatus::Paused
        })
        .await;
        assert!(paused.position_ms >= waits.position_ms, "{paused:?}");
        assert!(paused.position_ms < u64::from(seconds) * 1000);
        assert_eq!(
            paused.track.map(|track| track.track_id),
            Some(Into::into(id))
        );
        assert_eq!(failed_reason(&desk_client).await, None);
        assert_eq!(kept(&scratch), []);

        // All it sends from now on comes at once.
        let _hub = restart_hub(&scratch, port).await;
        while desk_client
            .call::<ServerStatus>(&NoParams {})
            .await
            .unwrap()
            .hub
            .unwrap()
            .answers
            != Some(true)
        {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        desk_client.subscribe(&[Topic::Playback]).await.unwrap();
        resume(&desk_client).await;
        loop {
            if let Event::Playback(event) = desk_client.next_event().await.unwrap().unwrap() {
                let state = event.state;
                assert!(
                    state.position_ms >= paused.position_ms
                        || state.status == PlaybackStatus::Stopped,
                    "{state:?}"
                );
                if state.status == PlaybackStatus::Stopped {
                    break;
                }
            }
        }
        assert_eq!(failed_reason(&desk_client).await, None);
        whole(&scratch).await;
        delivered(&scratch).await;
        let heard = at_hub(&scratch, desk.server_id());
        assert_eq!(heard.len(), 1, "{heard:?}");
    })
    .await;
}

/// The wire between a satellite and its hub: slow until it is mended, and dead
/// while it is cut.
struct Wire {
    address: std::net::SocketAddr,
    slow: Arc<std::sync::atomic::AtomicBool>,
    cut: tokio::sync::watch::Sender<bool>,
    /// How many connections died of the cut with a master on them.
    dropped: tokio::sync::watch::Receiver<usize>,
}

impl Wire {
    async fn to(hub: std::net::SocketAddr) -> Self {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let slow = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let cut = tokio::sync::watch::Sender::new(false);
        let (drops, dropped) = tokio::sync::watch::channel(0);
        let drops = Arc::new(drops);
        let (slowly, dies) = (Arc::clone(&slow), cut.subscribe());
        tokio::spawn(async move {
            while let Ok((mut satellite, _)) = listener.accept().await {
                let (slowly, mut dies) = (Arc::clone(&slowly), dies.clone());
                let drops = Arc::clone(&drops);
                tokio::spawn(async move {
                    let sent = std::sync::atomic::AtomicUsize::new(0);
                    let passes = async {
                        let mut hub = tokio::net::TcpStream::connect(hub).await.unwrap();
                        let (mut from_hub, mut to_hub) = hub.split();
                        let (mut from_satellite, mut to_satellite) = satellite.split();
                        let up = tokio::io::copy(&mut from_satellite, &mut to_hub);
                        let down = async {
                            let mut chunk = vec![0; 16 * 1024];
                            while let Ok(read @ 1..) = from_hub.read(&mut chunk).await {
                                if to_satellite.write_all(&chunk[..read]).await.is_err() {
                                    break;
                                }
                                sent.fetch_add(read, Ordering::SeqCst);
                                // An answer's first bytes come at once. By the byte,
                                // so that the size of a read makes no difference.
                                if slowly.load(Ordering::SeqCst) {
                                    let pace = Duration::from_nanos(12_207 * read as u64);
                                    // sleep: a slow wire is one that takes time.
                                    tokio::time::sleep(pace).await;
                                }
                            }
                        };
                        tokio::select! { _ = up => (), () = down => () }
                    };
                    tokio::select! { () = passes => (), _ = dies.wait_for(|cut| *cut) => {
                        // More than any other answer here is long.
                        if sent.load(Ordering::SeqCst) > 256 * 1024 {
                            drops.send_modify(|dropped| *dropped += 1);
                        }
                    } }
                });
            }
        });
        Self {
            address,
            slow,
            cut,
            dropped,
        }
    }
}

/// A song heard before its cover has come plays on when the link is lost, and
/// what is kept once it is back is the hub's file, with the cover.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_lost_before_the_cover_comes_leaves_the_song_playing_and_the_master_whole() {
    // At 80 KiB a second the cover takes 100 s, or longer. It is passed over as
    // long as the hub answers in a quarter of that.
    const COVER: usize = 8 << 20;
    bounded(async {
        let scratch = Scratch::new();
        // Two minutes of silence at 32 kbit/s, after a tag that is all cover.
        let frame = [&[0xff, 0xfb, 0x10, 0xc0][..], &[0; 100]].concat();
        let pixels = (0..COVER)
            .map(|at| (at % 251) as u8 + 1)
            .collect::<Vec<_>>();
        let tag = [21, 14, 7, 0].map(|shift| ((COVER + 10) >> shift) as u8 & 127);
        let size = u32::try_from(COVER).unwrap().to_be_bytes();
        let head = [&b"ID3\x03\0\0"[..], &tag, b"APIC", &size, &[0; 2]].concat();
        let sent = [head.clone(), pixels, frame.repeat(4_600)].concat();
        let song = head.len() + COVER;
        let (hub, hub_client, _desk, desk_client) = hub_of(&scratch, None, 1, |music| {
            std::fs::create_dir_all(music).unwrap();
            std::fs::write(music.join("a.mp3"), &sent).unwrap();
        })
        .await;
        let mut wire = Wire::to(hub.endpoint()).await;
        let routes = vec![wire.address.to_string()];
        let invited = LinkInviteParams {
            routes,
            ..Default::default()
        };
        let link = hub_client.call::<LinkInvite>(&invited).await.unwrap().link;
        join(&desk_client, link.expose()).await.unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        // All of the song comes first.
        let came = loop {
            let came = std::fs::read(
                partial(&scratch)
                    .first()
                    .expect("the cover came with the song"),
            )
            .unwrap();
            if came[song..] == sent[song..] {
                break came;
            }
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        assert!(
            came[song - 1] == 0,
            "the cover came before the link was lost"
        );

        // The cover is on its way as the link goes: some of what had not come has.
        let missing = head.len()
            + came[head.len()..song]
                .iter()
                .position(|byte| *byte == 0)
                .unwrap();
        while std::fs::read(&partial(&scratch)[0]).unwrap()[missing] == 0 {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        wire.cut.send_replace(true);
        wire.dropped.wait_for(|dropped| *dropped > 0).await.unwrap();
        let lost_at = state(&desk_client).await.position_ms;
        until(&desk_client, |state| {
            assert_eq!(state.status, PlaybackStatus::Playing, "{state:?}");
            state.position_ms > lost_at + 2_000
        })
        .await;
        assert_eq!(kept(&scratch), []);

        wire.slow.store(false, Ordering::SeqCst);
        wire.cut.send_replace(false);
        while kept(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(kept(&scratch)[0].1 == sent);
        assert_eq!(partial(&scratch), Vec::<PathBuf>::new());
        let state = state(&desk_client).await;
        assert_eq!(state.status, PlaybackStatus::Playing, "{state:?}");
        assert_eq!(failed_reason(&desk_client).await, None);
    })
    .await;
}

/// A track left for one already kept, or stopped, is no longer pulled, and is
/// not kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_track_left_as_it_comes_is_not_pulled_any_further() {
    bounded(async {
        let scratch = Scratch::new();
        write_track(&scratch.data_dir("music").join("b.wav"), 2, 200);
        let (hub, hub_client, _desk, mut desk_client) =
            hub_of_one_track(&scratch, LONG, Some(PACE), 1).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let listed = desk_client.call::<TracksList>(&songs()).await.unwrap();
        let of_seconds = |wanted: u32| {
            listed
                .items
                .iter()
                .find_map(|song| {
                    (song.duration_ms == Some(i64::from(wanted) * 1000)).then_some(song.track_id)
                })
                .unwrap()
        };
        let (long, short) = (of_seconds(LONG), of_seconds(2));
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: vec![short],
            },
        )
        .await;
        let none_comes = async || {
            while !partial(&scratch).is_empty() || kept(&scratch).len() != 1 {
                // sleep: between looks; the test's WAIT bounds them.
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        none_comes().await;
        let only = kept(&scratch);

        play(&desk_client, &[long]).await;
        heard(&desk_client, long).await;
        assert_eq!(partial(&scratch).len(), 1);
        play(&desk_client, &[short]).await;
        heard(&desk_client, short).await;
        none_comes().await;
        assert!(kept(&scratch) == only);

        play(&desk_client, &[long]).await;
        heard(&desk_client, long).await;
        assert_eq!(partial(&scratch).len(), 1);
        stop(&desk_client).await;
        none_comes().await;
        assert!(kept(&scratch) == only);

        // And before any of it is heard, as it buffers.
        play(&desk_client, &[long]).await;
        while partial(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop(&desk_client).await;
        none_comes().await;
        assert!(kept(&scratch) == only);
    })
    .await;
}

/// What came of a master before its hub went is let go of as the satellite
/// leaves that hub, and is not played from a link made after.
#[tokio::test(flavor = "multi_thread")]
async fn what_came_of_a_master_goes_with_the_link_it_came_through() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) =
            hub_of_one_track(&scratch, LONG, Some(PACE), 1).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        assert_eq!(partial(&scratch).len(), 1);
        drop(hub_client);
        hub.stop().await.unwrap();
        changes::unlink(&desk_client, None).await.unwrap();
        while !cached(&scratch).is_empty() {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(state(&desk_client).await.status, PlaybackStatus::Stopped);
    })
    .await;
}

/// A hub of an older build, which sends a master whole whatever it is asked
/// for, is waited for in order.
#[tokio::test(flavor = "multi_thread")]
async fn a_hub_that_takes_no_ranges_sends_a_master_whole_and_it_plays() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, mut desk_client) =
            hub_of_one_track(&scratch, SHORT, None, 100).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        relay.hides_ranges.store(true, Ordering::SeqCst);
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, link.expose()).await.unwrap();
        let id = track(&desk_client).await;
        play_to_the_end(
            &mut desk_client,
            PlaySource::Tracks {
                track_ids: vec![id.into()],
            },
        )
        .await;
        assert_eq!(failed_reason(&desk_client).await, None);
        whole(&scratch).await;
        // Asked for once, and not again for what came out of order.
        assert_eq!(relay.requests(route::AUDIO), [1]);
    })
    .await;
}

/// The test relay must flush TLS writes so the tail of a keep-alive HTTP
/// response is never left buffered in `tokio-rustls` under backpressure.
#[tokio::test(flavor = "multi_thread")]
async fn relay_flushes_keep_alive_response_tail_under_backpressure() {
    bounded(async {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) = hub_of_one_track(&scratch, 240, None, 1).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        whole(&scratch).await;
        let name = kept(&scratch)[0]
            .0
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let (item, revision) = name.rsplit_once('-').unwrap();
        let item = ritornel_client::contract::SourceItemId::from(item.parse::<Id>().unwrap());
        let path = format!("{}/{}/{item}/{revision}", route::AUDIO, TrackId::from(id));
        let sent = std::fs::read(scratch.data_dir("music").join("a.wav")).unwrap();
        let token: String = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
            .unwrap()
            .query_row("SELECT secret_token FROM hub_link", [], |row| row.get(0))
            .unwrap();
        let key = hex::decode_array::<32>(&hub.public_key()).unwrap();

        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.set_recv_buffer_size(4096).unwrap();
        let tcp = socket.connect(relay.address).await.unwrap();
        let mut stream = ritornel_server::test_support::handshake_with_hub(tcp, key)
            .await
            .unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\n\
             Host: {}\r\n\
             Authorization: Bearer {token}\r\n\
             Connection: keep-alive\r\n\r\n",
            relay.address
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();

        let mut received = Vec::with_capacity(sent.len() + 512);
        let mut buf = [0u8; 4096];
        let body = tokio::time::timeout(Duration::from_secs(15), async {
            let body_start = loop {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(n > 0, "unexpected EOF before headers");
                received.extend_from_slice(&buf[..n]);
                if let Some(pos) = received.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };
            while received.len() - body_start < sent.len() {
                let n = stream.read(&mut buf).await.unwrap();
                assert!(
                    n > 0,
                    "unexpected EOF at {} of {}",
                    received.len() - body_start,
                    sent.len()
                );
                received.extend_from_slice(&buf[..n]);
                if (received.len() - body_start) % (32 * 1024) < buf.len() {
                    // sleep: slow reader keeps the relay backpressured through the final TLS write.
                    tokio::time::sleep(Duration::from_millis(2)).await;
                }
            }
            received[body_start..body_start + sent.len()].to_vec()
        })
        .await
        .unwrap_or_else(|_| {
            panic!(
                "relay stalled: received {} of {} bytes (relay heard {})",
                received.len(),
                sent.len(),
                relay
                    .heard
                    .lock()
                    .unwrap()
                    .iter()
                    .map(Vec::len)
                    .sum::<usize>()
            )
        });
        assert!(body == sent);
    })
    .await;
}

/// What the hub answers for a range of a master, and for a whole one.
#[tokio::test(flavor = "multi_thread")]
async fn a_master_is_sent_whole_or_in_ranges_to_a_link_session() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) =
            hub_of_one_track(&scratch, SHORT, None, 1).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        whole(&scratch).await;
        let name = kept(&scratch)[0]
            .0
            .file_stem()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let (item, revision) = name.rsplit_once('-').unwrap();
        let item = ritornel_client::contract::SourceItemId::from(item.parse::<Id>().unwrap());
        let path = format!("{}/{}/{item}/{revision}", route::AUDIO, TrackId::from(id));
        let sent = std::fs::read(scratch.data_dir("music").join("a.wav")).unwrap();
        let token: String = rusqlite::Connection::open(scratch.data_dir("desk").join("server.db"))
            .unwrap()
            .query_row("SELECT secret_token FROM hub_link", [], |row| row.get(0))
            .unwrap();
        let credential = Credential::new(&token);
        let mut connection = ritornel_client::Connection::over(tls(&hub).await, hub.endpoint())
            .await
            .unwrap();
        // One connection answers one range after another.
        for range in [0..10, 44..1000, 900_000..sent.len() as u64] {
            let mut answer = connection
                .get_range(&path, &credential, range.clone())
                .await
                .unwrap();
            assert!(!answer.is_whole());
            assert_eq!(answer.total(), sent.len() as u64);
            let mut body = Vec::new();
            while let Some(chunk) = answer.chunk().await.unwrap() {
                body.extend_from_slice(&chunk);
            }
            assert!(body == sent[range.start as usize..range.end as usize]);
        }
        let past = sent.len() as u64..sent.len() as u64 + 1;
        let refused = connection
            .get_range(&path, &credential, past)
            .await
            .unwrap_err();
        assert!(refused.to_string().contains("416"), "{refused}");
        // One that asks for none has the whole, as a satellite of an older
        // build asks.
        let mut connection = ritornel_client::Connection::over(tls(&hub).await, hub.endpoint())
            .await
            .unwrap();
        let answer = connection
            .get_media(&path, Some(&credential), sent.len())
            .await
            .unwrap();
        assert_eq!(answer.status, 200);
        assert!(answer.body == sent);

        // HEAD matches GET status and range/length headers with an empty body.
        for (range, expected_status, expected_len) in [
            (None, "200", sent.len()),
            (Some("bytes=0-9"), "206", 10),
        ] {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut stream = tls(&hub).await;
            let mut req = format!(
                "HEAD {path} HTTP/1.1\r\nHost: {}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n",
                hub.endpoint()
            );
            if let Some(range) = range {
                req.push_str(&format!("Range: {range}\r\n"));
            }
            req.push_str("\r\n");
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8(raw).unwrap();
            let (head, body) = text.split_once("\r\n\r\n").unwrap();
            assert!(
                head.starts_with(&format!("HTTP/1.1 {expected_status}")),
                "{head}"
            );
            assert!(body.is_empty(), "{head}");
            let lower = head.to_ascii_lowercase();
            assert!(lower.contains("content-type: application/octet-stream"), "{lower}");
            assert!(lower.contains("accept-ranges: bytes"), "{lower}");
            assert!(
                lower.contains(&format!("content-length: {expected_len}")),
                "{lower}"
            );
        }
    })
    .await;
}

/// Writes a valid 44.1 kHz mono 16-bit verbatim FLAC of `seconds` seconds,
/// optionally with a 10-second seek table, so progressive-seek tests can cover
/// both indexed and unindexed FLAC searches without an external encoder.
fn write_flac(path: &Path, seconds: u32, with_seek_table: bool) {
    const SAMPLE_RATE: u32 = 44_100;
    const BLOCK_SIZE: u16 = 4096;
    fn crc8(bytes: &[u8]) -> u8 {
        let mut crc = 0u8;
        for &byte in bytes {
            crc ^= byte;
            for _ in 0..8 {
                crc = if crc & 0x80 != 0 {
                    (crc << 1) ^ 0x07
                } else {
                    crc << 1
                };
            }
        }
        crc
    }
    fn crc16(bytes: &[u8]) -> u16 {
        let mut crc = 0u16;
        for &byte in bytes {
            crc ^= u16::from(byte) << 8;
            for _ in 0..8 {
                crc = if crc & 0x8000 != 0 {
                    (crc << 1) ^ 0x8005
                } else {
                    crc << 1
                };
            }
        }
        crc
    }
    fn push_utf8_number(out: &mut Vec<u8>, value: u32) {
        if value < 0x80 {
            out.push(value as u8);
        } else if value < 0x800 {
            out.push(0xC0 | (value >> 6) as u8);
            out.push(0x80 | (value & 0x3F) as u8);
        } else {
            out.push(0xE0 | (value >> 12) as u8);
            out.push(0x80 | ((value >> 6) & 0x3F) as u8);
            out.push(0x80 | (value & 0x3F) as u8);
        }
    }

    let frame_count =
        (u64::from(seconds) * u64::from(SAMPLE_RATE)).div_ceil(u64::from(BLOCK_SIZE)) as u32;
    let total_samples = u64::from(frame_count) * u64::from(BLOCK_SIZE);
    let mut payload = Vec::with_capacity(usize::from(BLOCK_SIZE) * 2);
    for i in 0..usize::from(BLOCK_SIZE) {
        let sample: i16 = if (i / 50) % 2 == 0 { 1000 } else { -1000 };
        payload.extend_from_slice(&sample.to_be_bytes());
    }

    let mut frames = Vec::with_capacity(frame_count as usize * (payload.len() + 16));
    let mut seek_points = Vec::new();
    let stride = (10 * SAMPLE_RATE) / u32::from(BLOCK_SIZE);
    for index in 0..frame_count {
        let offset = frames.len() as u64;
        if with_seek_table && index % stride == 0 {
            seek_points.push((u64::from(index) * u64::from(BLOCK_SIZE), offset));
        }
        let start = frames.len();
        frames.extend_from_slice(&[0xFF, 0xF8, 0xC9, 0x08]);
        push_utf8_number(&mut frames, index);
        let header_crc = crc8(&frames[start..]);
        frames.push(header_crc);
        frames.push(0x02);
        frames.extend_from_slice(&payload);
        let frame_crc = crc16(&frames[start..]);
        frames.extend_from_slice(&frame_crc.to_be_bytes());
    }

    let mut out = Vec::with_capacity(64 + seek_points.len() * 18 + frames.len());
    out.extend_from_slice(b"fLaC");
    // STREAMINFO metadata block (type 0, length 34).
    let info_header = if seek_points.is_empty() { 0x80 } else { 0x00 };
    out.extend_from_slice(&[info_header, 0, 0, 34]);
    out.extend_from_slice(&BLOCK_SIZE.to_be_bytes());
    out.extend_from_slice(&BLOCK_SIZE.to_be_bytes());
    out.extend_from_slice(&[0; 6]);
    let packed = (u64::from(SAMPLE_RATE) << 44) | (15u64 << 36) | total_samples;
    out.extend_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&[0; 16]);
    if !seek_points.is_empty() {
        let len = (seek_points.len() * 18) as u32;
        out.push(0x83);
        out.extend_from_slice(&len.to_be_bytes()[1..]);
        for (sample, offset) in seek_points {
            out.extend_from_slice(&sample.to_be_bytes());
            out.extend_from_slice(&offset.to_be_bytes());
            out.extend_from_slice(&BLOCK_SIZE.to_be_bytes());
        }
    }
    out.extend_from_slice(&frames);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, out).unwrap();
}

/// Seeking in an arriving FLAC reuses its media connection across search steps,
/// adding at most one audio-carrying connection through the relay after leaving
/// the initial sequential range.
async fn assert_flac_seek_reuses_media_connection(with_seek_table: bool) {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, _desk, desk_client) =
            hub_of(&scratch, Some(Duration::from_millis(250)), 1, |music| {
                write_flac(&music.join("a.flac"), 120, with_seek_table);
            })
            .await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, link.expose()).await.unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        assert_eq!(partial(&scratch).len(), 1);
        assert_eq!(kept(&scratch), []);
        let before = relay.requests(route::AUDIO);

        seek(&desk_client, 75_000).await;
        let sought = until(&desk_client, |state| {
            state.status == PlaybackStatus::Playing && state.position_ms >= 75_000
        })
        .await;
        assert!(sought.position_ms < 85_000, "{sought:?}");
        assert_eq!(failed_reason(&desk_client).await, None);
        let after = relay.requests(route::AUDIO);
        let opened = after.len().saturating_sub(before.len());
        let added_requests = after.iter().sum::<usize>() - before.iter().sum::<usize>();
        assert!(
            added_requests >= 2,
            "with_seek_table={with_seek_table}: expected multiple range requests \
             during seek (before={before:?}, after={after:?})"
        );
        assert!(
            opened <= 1,
            "with_seek_table={with_seek_table}: seek opened {opened} new connections \
             (before={before:?}, after={after:?})"
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn flac_seek_with_seek_table_reuses_media_connection() {
    assert_flac_seek_reuses_media_connection(true).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn flac_seek_without_seek_table_reuses_media_connection() {
    assert_flac_seek_reuses_media_connection(false).await;
}
