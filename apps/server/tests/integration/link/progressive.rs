use ritornel_client::contract::methods::{
    LibraryCreate, PlaybackSeek, PlaybackStop, ServerStatus, TracksList,
};
use ritornel_client::contract::{LibraryCreateParams, NoParams, PlaybackSeekParams};

use super::cache::{heard, kept, play, resume, state, until, write_track};
use super::*;

/// How long a slow hub waits before each part of a master, 256 KiB or what is
/// left of the range asked for: long enough that a master of minutes is far
/// from whole when its start is heard.
const PACE: Duration = Duration::from_secs(1);

/// Ten minutes, 9.6 MB, and one, 960 kB, for those played to their end.
const LONG: u32 = 600;
const SHORT: u32 = 60;

/// A hub with one track of `seconds`, sent a part each `pace`, and a satellite
/// that plays at `speed`, not linked to it yet, with a client of each.
async fn hub_of_one_track(
    scratch: &Scratch,
    seconds: u32,
    pace: Option<Duration>,
    speed: u32,
) -> (Server, Client, Server, Client) {
    let music = scratch.data_dir("music");
    write_track(&music.join("a.wav"), seconds, 100);
    let hub = Server::start_run(
        HeldDir::take(scratch.data_dir("hub")).unwrap(),
        Listen::on_port(0),
        Arc::new(SystemClock),
        Arc::new(OsEntropy),
        Bounds {
            stop_grace: Duration::from_millis(100),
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
        // Far faster than the hub sends it.
        let (hub, hub_client, desk, mut desk_client) =
            hub_of_one_track(&scratch, SHORT, Some(PACE * 2), 100).await;
        let port = hub.endpoint().port();
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let id = track(&desk_client).await;
        play(&desk_client, &[id.into()]).await;
        heard(&desk_client, id.into()).await;
        // It waits for more, and says so.
        let waits = until(&desk_client, |state| {
            state.status == PlaybackStatus::Buffering && state.position_ms > 0
        })
        .await;
        assert!(waits.copy.is_some(), "{waits:?}");

        drop(hub_client);
        hub.stop().await.unwrap();
        let paused = until(&desk_client, |state| state.status == PlaybackStatus::Paused).await;
        assert!(paused.position_ms >= waits.position_ms, "{paused:?}");
        assert!(paused.position_ms < u64::from(SHORT) * 1000);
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

        // Wait until the relay has filled the TCP buffers and stalled in write_all.
        let mut last = 0usize;
        let mut stable = 0u32;
        loop {
            // sleep: probing for TCP backpressure saturation in the relay.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let cur: usize = relay.heard.lock().unwrap().iter().map(Vec::len).sum();
            if cur > 0 && cur == last {
                stable += 1;
                if stable >= 5 {
                    break;
                }
            } else {
                stable = 0;
                last = cur;
            }
        }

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
        let answer = ritornel_client::get_media_over(
            tls(&hub).await,
            hub.endpoint(),
            &path,
            Some(&credential),
            sent.len(),
        )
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
