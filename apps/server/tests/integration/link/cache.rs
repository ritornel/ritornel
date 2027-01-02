use ritornel_client::contract::methods::{
    AlbumsList, LibraryCreate, MediaTokenCall, PlaybackResume, TracksList,
};
use ritornel_client::contract::{LibraryCreateParams, MEDIA_TOKEN_PARAM, NoParams, PlaybackState};

use super::*;

type Id = ritornel_client::contract::Id;

/// A picture of one pixel, told from another by its colour.
fn picture(colour: &[u8; 12], crc: [u8; 4]) -> Vec<u8> {
    let mut png = vec![
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1, 8, 2,
        0, 0, 0, 144, 119, 83, 222, 0, 0, 0, 12, 73, 68, 65, 84,
    ];
    png.extend_from_slice(colour);
    png.extend_from_slice(&crc);
    png.extend_from_slice(&[0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130]);
    png
}

/// A track of `seconds` seconds at `rate` Hz with `channels` 16-bit PCM
/// channels, holding one level throughout.
pub(super) fn write_wav(path: &Path, seconds: u32, rate: u32, channels: u16, level: i16) {
    let block_align = channels * 2;
    let byte_rate = rate * u32::from(block_align);
    let data = seconds * byte_rate;
    let mut bytes = Vec::with_capacity(44 + data as usize);
    for part in [
        &b"RIFF"[..],
        &(36 + data).to_le_bytes(),
        b"WAVEfmt ",
        &16_u32.to_le_bytes(),
        &1_u16.to_le_bytes(),
        &channels.to_le_bytes(),
        &rate.to_le_bytes(),
        &byte_rate.to_le_bytes(),
        &block_align.to_le_bytes(),
        &16_u16.to_le_bytes(),
        b"data",
        &data.to_le_bytes(),
    ] {
        bytes.extend_from_slice(part);
    }
    let sample = level.to_le_bytes();
    for _ in 0..data / 2 {
        bytes.extend_from_slice(&sample);
    }
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// A track of `seconds` seconds, 16,000 bytes each, that holds one level
/// throughout.
pub(super) fn write_track(path: &Path, seconds: u32, level: i16) {
    write_wav(path, seconds, 8_000, 1, level);
}

pub(super) async fn state(client: &Client) -> PlaybackState {
    client
        .call::<PlaybackGet>(&PlaybackGetParams::default())
        .await
        .unwrap()
}

pub(super) async fn play(client: &Client, ids: &[TrackId]) {
    client
        .call::<PlaybackPlay>(&PlaybackPlayParams {
            player_id: None,
            command_id: key().into(),
            source: PlaySource::Tracks {
                track_ids: ids.to_vec(),
            },
            start: None,
            context: None,
            shuffle: None,
        })
        .await
        .unwrap();
}

pub(super) async fn pause(client: &Client) {
    client
        .call::<PlaybackPause>(&PlaybackCommandParams {
            player_id: None,
            command_id: key().into(),
        })
        .await
        .unwrap();
}

pub(super) async fn resume(client: &Client) {
    client
        .call::<PlaybackResume>(&PlaybackCommandParams {
            player_id: None,
            command_id: key().into(),
        })
        .await
        .unwrap();
}

/// Waits until the player is as `wanted` says.
pub(super) async fn until(
    client: &Client,
    wanted: impl Fn(&PlaybackState) -> bool,
) -> PlaybackState {
    loop {
        let state = state(client).await;
        if wanted(&state) {
            return state;
        }
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Waits until `client`'s player plays `track`, and some of it is heard.
pub(super) async fn heard(client: &Client, track: TrackId) {
    until(client, |state| {
        state.status == PlaybackStatus::Playing
            && state.position_ms > 0
            && state
                .track
                .as_ref()
                .is_some_and(|shown| shown.track_id == track)
    })
    .await;
}

/// What the kept masters hold, without those being pulled, or let go of as
/// this looks.
pub(super) fn kept(scratch: &Scratch) -> Vec<(PathBuf, Vec<u8>)> {
    let mut kept: Vec<_> = cached(scratch)
        .into_iter()
        .filter(|path| path.extension().is_some_and(|kind| kind != "part"))
        .filter_map(|path| {
            let held = std::fs::read(&path).ok()?;
            Some((path, held))
        })
        .collect();
    kept.sort();
    kept
}

/// How many masters the index holds to a digest.
fn held_to_digests(scratch: &Scratch) -> usize {
    std::fs::read(scratch.data_dir("desk").join("cache/audio-index.json"))
        .ok()
        .and_then(|index| serde_json::from_slice::<serde_json::Value>(&index).ok())
        .and_then(|index| Some(index["digests"].as_object()?.len()))
        .unwrap_or(0)
}

/// What the kept masters hold, once there are `count`, as the index says too,
/// and no other is coming.
async fn kept_whole(scratch: &Scratch, count: usize) -> Vec<(PathBuf, Vec<u8>)> {
    while !partial(scratch).is_empty()
        || kept(scratch).len() != count
        || held_to_digests(scratch) < count
    {
        // sleep: between looks; the test's WAIT bounds them.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    kept(scratch)
}

async fn linked_player_with_long_tracks(scratch: &Scratch) -> (Server, Client, Server, Client) {
    let music = scratch.data_dir("music");
    // Keep each track playing past the test deadline so `heard` and `pause` can catch it.
    write_track(&music.join("First.wav"), 90, 100);
    write_track(&music.join("Second.wav"), 90, 200);
    linked_player_of(scratch, &music, 1, None).await
}

/// A satellite restarted with its queue paused says what it is paused on at
/// once, whether or not the hub answers and whether or not the master is
/// still kept.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_satellite_says_what_it_is_paused_on() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, desk_client) = linked_player_with_long_tracks(&scratch).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play(&desk_client, &ids).await;
        heard(&desk_client, ids[0]).await;
        pause(&desk_client).await;
        let shown = state(&desk_client).await.track.unwrap();
        assert!(shown.title.is_some(), "{shown:?}");

        let restart = async |desk: Server, desk_client: Client| {
            drop(desk_client);
            desk.stop().await.unwrap();
            let desk = start_playing_with(&scratch, "desk", 1, None).await;
            let desk_client = client(&scratch, "desk", &desk).await;
            (desk, desk_client)
        };
        let (desk, desk_client) = restart(desk, desk_client).await;
        let again = state(&desk_client).await;
        assert_eq!(again.status, PlaybackStatus::Paused);
        let track = again.track.unwrap();
        assert_eq!((track.track_id, &track.title), (ids[0], &shown.title));
        assert_eq!(again.duration_ms, shown.duration_ms);

        // The hub away, and the master let go of.
        drop(hub_client);
        hub.stop().await.unwrap();
        std::fs::remove_dir_all(scratch.data_dir("desk").join("cache/audio")).unwrap();
        let (desk, desk_client) = restart(desk, desk_client).await;
        assert_eq!(state(&desk_client).await.track.unwrap().title, shown.title);
        // The index of this run held no master.
        let (desk, desk_client) = restart(desk, desk_client).await;
        assert_eq!(state(&desk_client).await.track.unwrap().title, shown.title);
        drop(desk_client);
        desk.stop().await.unwrap();
    })
    .await;
}

/// With nothing kept of what it is paused on, a restarted satellite reads it
/// from the hub without being asked to play.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_satellite_with_nothing_kept_asks_its_hub_what_it_is_paused_on() {
    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, desk, desk_client) = linked_player_with_long_tracks(&scratch).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        play(&desk_client, &ids).await;
        heard(&desk_client, ids[0]).await;
        pause(&desk_client).await;
        let shown = state(&desk_client).await.track.unwrap();
        drop(desk_client);
        desk.stop().await.unwrap();
        std::fs::remove_dir_all(scratch.data_dir("desk").join("cache")).unwrap();

        let desk = start_playing_with(&scratch, "desk", 1, None).await;
        let desk_client = client(&scratch, "desk", &desk).await;
        let again = until(&desk_client, |state| state.track.is_some()).await;
        assert_eq!(again.status, PlaybackStatus::Paused);
        assert_eq!(again.track.unwrap(), shown);
    })
    .await;
}

/// Covers come over one connection, kept open between them, until the link's
/// token is replaced.
#[tokio::test(flavor = "multi_thread")]
async fn a_satellite_fetches_covers_on_one_connection_kept_open() {
    bounded(async {
        let scratch = Scratch::new();
        let fixtures = Path::new("../../fixtures/audio");
        let music = scratch.data_dir("music");
        for (folder, fixture, cover) in [
            (
                "Tin Weather",
                "a.flac",
                picture(
                    &[120, 156, 99, 144, 11, 232, 1, 0, 1, 138, 0, 251],
                    [147, 186, 122, 255],
                ),
            ),
            (
                "Clear Signal",
                "b.compilation.flac",
                picture(
                    &[120, 156, 99, 232, 177, 145, 3, 0, 2, 62, 0, 231],
                    [111, 44, 64, 195],
                ),
            ),
        ] {
            let folder = music.join(folder);
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::copy(fixtures.join(fixture), folder.join("01.flac")).unwrap();
            std::fs::write(folder.join("cover.png"), cover).unwrap();
        }
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan_folder(&mut hub_client, &music).await;
        let relay = Relay::to(&scratch, "hub", &hub).await;
        let desk = start(&scratch, "desk").await;
        let desk_client = client(&scratch, "desk", &desk).await;
        let link = hub_client
            .call::<LinkInvite>(&LinkInviteParams {
                routes: vec![relay.address.to_string()],
                ..Default::default()
            })
            .await
            .unwrap()
            .link;
        join(&desk_client, link.expose()).await.unwrap();
        let albums = desk_client.call::<AlbumsList>(&songs()).await.unwrap();
        let arts: Vec<_> = albums
            .items
            .iter()
            .filter_map(|album| album.image_id)
            .collect();
        assert_eq!(arts.len(), 2, "{albums:?}");
        let token = desk_client
            .call::<MediaTokenCall>(&NoParams {})
            .await
            .unwrap()
            .token
            .into_inner();
        let cover = async |art: ImageId, size: u32| {
            let path = format!("{}/{art}/{size}?{MEDIA_TOKEN_PARAM}={token}", route::IMAGES);
            let stream = tokio::net::TcpStream::connect(desk.endpoint())
                .await
                .unwrap();
            let mut connection = ritornel_client::Connection::over(stream, desk.endpoint())
                .await
                .unwrap();
            let answer = connection.get_media(&path, None, 1 << 20).await.unwrap();
            answer.status
        };

        for art in &arts {
            for size in [128, 256, 512] {
                assert_eq!(cover(*art, size).await, 200);
            }
        }
        // One there is not says so, and leaves the connection open.
        assert_eq!(cover(Id::from_bytes([1; 16]).into(), 128).await, 404);
        assert_eq!(relay.requests(route::IMAGES), [7]);
        // One kept here is not asked for again.
        assert_eq!(cover(arts[0], 128).await, 200);
        assert_eq!(relay.requests(route::IMAGES), [7]);

        // A connection made with a token since replaced is not used again.
        changes::rotate(&desk_client, key()).await.unwrap();
        assert_eq!(cover(Id::from_bytes([2; 16]).into(), 128).await, 404);
        assert_eq!(cover(Id::from_bytes([3; 16]).into(), 128).await, 404);
        assert_eq!(relay.requests(route::IMAGES), [7, 2]);
    })
    .await;
}

/// A kept master damaged without its length changing is pulled again, and
/// never played as it is, with the hub there or away.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_master_of_the_same_length_is_pulled_again() {
    bounded(async {
        let scratch = Scratch::new();
        let (hub, hub_client, desk, mut desk_client) = linked_player(&scratch).await;
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        let first = || PlaySource::Tracks {
            track_ids: vec![ids[0]],
        };
        play_to_the_end(&mut desk_client, first()).await;
        let pulled = kept_whole(&scratch, 1).await;
        let (path, whole) = &pulled[0];
        let damage = || {
            let mut damaged = whole.clone();
            let at = damaged.len() / 2;
            damaged[at] ^= 0xff;
            let time = std::fs::metadata(path).unwrap().modified().unwrap();
            std::fs::write(path, damaged).unwrap();
            let file = std::fs::File::options().append(true).open(path).unwrap();
            file.set_modified(time).unwrap();
        };

        damage();
        play_to_the_end(&mut desk_client, first()).await;
        assert_eq!(kept_whole(&scratch, 1).await, pulled);

        // After a restart too: the digest is kept with the master.
        drop(desk_client);
        desk.stop().await.unwrap();
        damage();
        let desk = start_playing_with(&scratch, "desk", 100, None).await;
        let mut desk_client = client(&scratch, "desk", &desk).await;
        play_to_the_end(&mut desk_client, first()).await;
        assert_eq!(kept_whole(&scratch, 1).await, pulled);

        // With the hub away it is let go, and the track is not to blame.
        drop(hub_client);
        hub.stop().await.unwrap();
        damage();
        play(&desk_client, &ids[..1]).await;
        until(&desk_client, |state| state.status == PlaybackStatus::Paused).await;
        assert_eq!(kept(&scratch), []);
        let window = desk_client
            .call::<QueueWindow>(&QueueWindowParams {
                player_id: None,
                offset: 0,
                limit: None,
                order: None,
            })
            .await
            .unwrap();
        assert_eq!(window.entries[0].failed_reason, None);
    })
    .await;
}

#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
async fn cache_retries_eviction_after_a_reader_releases_its_handle() {
    use std::os::windows::fs::OpenOptionsExt;

    bounded(async {
        let scratch = Scratch::new();
        let (_hub, _hub_client, _desk, mut client) =
            linked_player_with(&scratch, 100, Some(1)).await;
        let ids = song_ids(&client.call::<TracksList>(&songs()).await.unwrap().items);
        let cache = scratch.data_dir("desk").join("cache/audio");
        std::fs::create_dir_all(&cache).unwrap();
        let locked = cache.join("older.flac");
        let other = cache.join("other.flac");
        std::fs::write(&locked, b"older master").unwrap();
        std::fs::write(&other, b"another master").unwrap();
        // Eviction visits the locked file before the one we watch disappear.
        std::fs::File::options()
            .write(true)
            .open(&locked)
            .unwrap()
            .set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        // FILE_SHARE_READ allows another reader but denies deletion.
        let reader = std::fs::File::options()
            .read(true)
            .share_mode(1)
            .open(&locked)
            .unwrap();
        // While a deleted file is still open somewhere, Windows denies access to it
        // instead of saying whether it exists. It is not gone until then.
        let is_gone = |path: &std::path::Path| matches!(path.try_exists(), Ok(false));
        play_to_the_end(
            &mut client,
            PlaySource::Tracks {
                track_ids: vec![ids[0]],
            },
        )
        .await;
        while !is_gone(&other) {
            // sleep: wait until the completed download has triggered a trim.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(locked.try_exists().unwrap());
        drop(reader);
        while !is_gone(&locked) {
            // sleep: wait for eviction after the reader lets go.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(kept(&scratch).len(), 1);
    })
    .await;
}

/// A master pulled long ago that plays again outlasts a pull that trims the
/// cache, and a restart, so it plays on while the hub is away.
#[tokio::test(flavor = "multi_thread")]
async fn the_master_playing_outlasts_a_pull_that_trims_the_cache() {
    bounded(async {
        let scratch = Scratch::new();
        let music = scratch.data_dir("music");
        for (name, level) in [("a", 100), ("b", 200), ("c", 300)] {
            write_track(&music.join(format!("{name}/{name}.wav")), 60, level);
        }
        let hub = start(&scratch, "hub").await;
        let mut hub_client = client(&scratch, "hub", &hub).await;
        hub_client
            .call::<LibraryCreate>(&LibraryCreateParams {
                command_id: key().into(),
            })
            .await
            .unwrap();
        scan_folder(&mut hub_client, &music).await;
        // Room for two.
        let room = Some(2_500_000);
        let desk = start_playing_with(&scratch, "desk", 1, room).await;
        let desk_client = client(&scratch, "desk", &desk).await;
        join(&desk_client, &invite(&hub, &hub_client).await)
            .await
            .unwrap();
        let ids = song_ids(
            &desk_client
                .call::<TracksList>(&songs())
                .await
                .unwrap()
                .items,
        );
        assert_eq!(ids.len(), 3);
        play(&desk_client, &ids[..1]).await;
        heard(&desk_client, ids[0]).await;
        let oldest = kept_whole(&scratch, 1).await;
        play(&desk_client, &ids[1..2]).await;
        heard(&desk_client, ids[1]).await;
        let second = kept_whole(&scratch, 2).await;

        // The first again, and the third after it, for which the second goes.
        play(&desk_client, &[ids[0], ids[2]]).await;
        heard(&desk_client, ids[0]).await;
        while kept_whole(&scratch, 2).await == second {
            // sleep: between looks; the test's WAIT bounds them.
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        pause(&desk_client).await;
        assert!(kept(&scratch).contains(&oldest[0]));

        drop(desk_client);
        desk.stop().await.unwrap();
        drop(hub_client);
        hub.stop().await.unwrap();
        let desk = start_playing_with(&scratch, "desk", 1, Some(1)).await;
        let desk_client = client(&scratch, "desk", &desk).await;
        assert_eq!(kept(&scratch), oldest);
        resume(&desk_client).await;
        heard(&desk_client, ids[0]).await;
    })
    .await;
}
