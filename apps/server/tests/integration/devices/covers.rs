//! A server that finds a cover for an album without art, with loopback fakes in
//! place of the services: what clients are shown and told, what a device is not
//! sent, and what becomes of it when a backup is put back.

use ritornel_client::contract::methods::{
    AlbumsGet, AlbumsList, ArtworkChoose, ArtworkLook, ArtworkOffersCall, LibraryCoverage,
    MediaTokenCall, PlaybackGet, PlaybackPlay,
};
use ritornel_client::contract::{
    AlbumGetParams, AlbumPage, ArtworkChoice, ArtworkChooseParams, ArtworkInForce,
    ArtworkKeyProgress, ArtworkKeyState, ArtworkLookParams, ArtworkOffers, ArtworkOffersParams,
    ArtworkSubject, CoverSource, CoverageMeasure, CoverageOf, CoverageParams, CoverageState,
    ImageId, ListParams, MEDIA_TOKEN_PARAM, PlaySource, PlaybackGetParams, PlaybackPlayParams,
    route,
};
use ritornel_musicbrainz::fake::FakeMusicBrainz;
use ritornel_playback::Output;
use ritornel_server::{ArtworkRun, Lookups, MusicBrainzServer, PlaybackRun};
use ritornel_source::fake::Fake;
use serde_json::json;

use super::*;

const RELEASE: &str = "00000001-0000-4000-8000-000000000000";
const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

/// The services. MusicBrainz has the album that the files name, and the archive a
/// front of its release.
struct Fakes {
    musicbrainz: FakeMusicBrainz,
    archive: Fake,
    itunes: Fake,
}

impl Fakes {
    fn start() -> Self {
        let whole = |path: &str| vec![path.to_owned()];
        let fakes = Self {
            musicbrainz: FakeMusicBrainz::start(),
            archive: Fake::start("/", whole),
            itunes: Fake::start("/", whole),
        };
        let artist = json!([{"name": "Moss Arcade",
            "artist": {"id": "00000009-0000-4000-8000-000000000000", "name": "Moss Arcade"}}]);
        let track = |(at, (_, title)): (usize, &(&str, &str))| {
            json!({"title": title, "length": 600,
                "recording": {"id": format!("0000002{at}-0000-4000-8000-000000000000"),
                    "relations": []}})
        };
        let tracks: Vec<_> = TRACKS.iter().enumerate().map(track).collect();
        let release = json!({
            "id": RELEASE, "title": "Tin Weather", "disambiguation": "",
            "artist-credit": artist, "relations": [],
            "release-group": {"id": "00000003-0000-4000-8000-000000000000",
                "title": "Tin Weather", "secondary-types": [], "artist-credit": artist,
                "relations": []},
            "media": [{"format": "CD", "track-count": 3, "tracks": tracks}],
        });
        fakes.musicbrainz.release(RELEASE, &release);
        let file = format!("{}front.png", fakes.archive.base_url());
        let list = json!({"images": [{"id": 1, "front": true, "types": ["Front"],
            "thumbnails": {}, "image": file}]});
        let list = list.to_string();
        fakes
            .archive
            .reply(format!("release/{RELEASE}"), 200, &JSON, list);
        fakes
            .archive
            .reply("front-1200.jpg".to_owned(), 200, &[], picture());
        fakes
    }

    fn run(&self, enabled: bool) -> Run {
        Run {
            lookups: Lookups {
                enabled,
                ..Lookups::default()
            },
            musicbrainz: MusicBrainzServer::new(Some(&self.musicbrainz.base_url()), Some(0))
                .unwrap(),
            artwork: ArtworkRun {
                coverartarchive_url: Some(self.archive.base_url()),
                itunes_url: Some(self.itunes.base_url()),
                ..ArtworkRun::default()
            },
            playback: PlaybackRun {
                output: Some(Output::Null { speed: 1 }),
                ..PlaybackRun::default()
            },
            ..Run::default()
        }
    }
}

fn picture() -> Vec<u8> {
    png([200, 30, 30])
}

fn other_picture() -> Vec<u8> {
    png([30, 30, 200])
}

fn png(colour: [u8; 3]) -> Vec<u8> {
    let mut written = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(300, 300, image::Rgb(colour))
        .write_to(&mut written, image::ImageFormat::Png)
        .unwrap();
    written.into_inner()
}

/// The album as [`write_album`] has it, with the release that it is at
/// MusicBrainz in the tags of each file.
fn write_tagged(music: &Path) {
    write_album(music, "Moss Arcade");
    for number in 1..=TRACKS.len() {
        let path = music.join(format!("Tin Weather/{number:02}.mp3"));
        let mut bytes = std::fs::read(&path).unwrap();
        let text = format!("\0MusicBrainz Album Id\0{RELEASE}");
        let mut frame = b"TXXX".to_vec();
        frame.extend(u32::try_from(text.len()).unwrap().to_be_bytes());
        frame.extend([0, 0]);
        frame.extend(text.as_bytes());
        let size = bytes[6..10]
            .iter()
            .fold(0, |size, byte| (size << 7) | usize::from(*byte));
        let size = u32::try_from(size + frame.len()).unwrap();
        for (at, shift) in [21, 14, 7, 0].into_iter().enumerate() {
            bytes[6 + at] = u8::try_from((size >> shift) & 0x7f).unwrap();
        }
        bytes.splice(10..10, frame);
        std::fs::write(&path, bytes).unwrap();
    }
}

impl Rig {
    async fn coverage(&self, measure: CoverageMeasure) -> CoverageOf {
        let params = CoverageParams::default();
        let coverage = self.client.call::<LibraryCoverage>(&params).await;
        let mut measures = coverage.unwrap().measures.into_iter();
        measures.find(|of| of.measure == measure).unwrap()
    }

    /// How far the only album's cover is.
    async fn cover_state(&self) -> CoverageState {
        let covers = self.coverage(CoverageMeasure::Covers).await;
        assert_eq!(covers.total, 1);
        covers.states[0].state.clone()
    }

    async fn wall(&self) -> Option<ImageId> {
        let page = self.client.call::<AlbumsList>(&ListParams::default()).await;
        page.unwrap().items[0].image_id
    }

    async fn page(&self) -> AlbumPage {
        let page = self.client.call::<AlbumsList>(&ListParams::default()).await;
        let album = page.unwrap().items[0].album;
        let params = AlbumGetParams { album };
        self.client.call::<AlbumsGet>(&params).await.unwrap()
    }

    async fn offers(&self) -> ArtworkOffers {
        let page = self.client.call::<AlbumsList>(&ListParams::default()).await;
        let album = page.unwrap().items[0].album;
        let subject = ArtworkSubject::AlbumCover { album };
        let params = ArtworkOffersParams { subject };
        self.client
            .call::<ArtworkOffersCall>(&params)
            .await
            .unwrap()
    }

    async fn until_covered(&self) -> ImageId {
        loop {
            if let Some(art) = self.wall().await {
                return art;
            }
            tick().await;
        }
    }

    /// What the route of pictures answers for this one.
    async fn image(&self, art: ImageId) -> (u16, Vec<u8>) {
        let token = self.client.call::<MediaTokenCall>(&NoParams {}).await;
        let token = token.unwrap().token.into_inner();
        let path = format!("{}/{art}/128?{MEDIA_TOKEN_PARAM}={token}", route::IMAGES);
        let answer = ritornel_client::get(self.server().endpoint(), &path, None).await;
        let answer = answer.unwrap();
        (answer.status, answer.body)
    }
}

/// With no change to any client the album has a cover on the wall, on its page and
/// in the player. What a device is synced to stays as it was.
#[tokio::test]
async fn matched_album_without_art_gains_a_cover_everywhere_but_on_devices() {
    bounded(async {
        let fakes = Fakes::start();
        let held = fakes.archive.hold(&format!("release/{RELEASE}"));
        let mut rig = Rig::with_music(fakes.run(true), None, write_tagged).await;
        rig.client.subscribe(&[Topic::Library]).await.unwrap();
        while fakes.archive.seen().is_empty() {
            tick().await;
        }
        assert_eq!(rig.cover_state().await, CoverageState::Waiting);
        assert_eq!(rig.wall().await, None);
        let page = rig.page().await;
        assert_eq!(page.cover_source, None);
        let play = PlaybackPlayParams {
            player_id: None,
            command_id: key().into(),
            source: PlaySource::Tracks {
                track_ids: page.tracks.iter().map(|track| track.track_id).collect(),
            },
            start: None,
            context: None,
            shuffle: None,
        };
        rig.client.call::<PlaybackPlay>(&play).await.unwrap();
        let (device, _) = rig.folder("player").await;
        rig.want_everything(device).await;
        let before = rig.ready(device).await.plan.unwrap();
        let rows = rig.rows(device, Of::Plan(before.plan_revision)).await;
        assert_eq!(rows.len(), TRACKS.len());

        drop(held);
        let art = loop {
            let event = rig.client.next_event().await.unwrap().unwrap();
            if let Event::Library(event) = event
                && event.changed.contains(&LibraryChange::Artwork)
            {
                assert_eq!(event.changed, [LibraryChange::Artwork]);
                break rig.wall().await.unwrap();
            }
        };
        let page = rig.page().await;
        assert_eq!(page.tile.image_id, Some(art));
        let source = CoverSource {
            source: "coverartarchive".to_owned(),
            edition_unsure: false,
            credit: None,
            credit_url: None,
        };
        assert_eq!(page.cover_source, Some(source));
        let params = PlaybackGetParams::default();
        let playing = rig.client.call::<PlaybackGet>(&params).await.unwrap();
        let track = playing.track.unwrap();
        assert_eq!(track.image_id, Some(art));
        let (status, jpeg) = rig.image(art).await;
        assert_eq!((status, &jpeg[..2]), (200, &[0xff, 0xd8][..]));
        assert_eq!(rig.cover_state().await, CoverageState::Fetched);
        while rig.coverage(CoverageMeasure::Covers).await.outstanding > 0 {
            tick().await;
        }

        // Nothing was even worked out again for the device.
        let after = rig.ready(device).await.plan.unwrap();
        assert_eq!(after, before);
        assert_eq!(rig.rows(device, Of::Plan(after.plan_revision)).await, rows);
        assert_eq!(fakes.itunes.seen().len(), 0);
    })
    .await;
}

/// A device keeps the art of the files whatever shows in its place, and has nothing
/// worked out again.
#[tokio::test]
async fn choice_over_own_art_leaves_devices_as_they_are() {
    bounded(async {
        let fakes = Fakes::start();
        let with_art = |music: &Path| {
            write_tagged(music);
            std::fs::write(music.join("Tin Weather/cover.png"), other_picture()).unwrap();
        };
        let rig = Rig::with_music(fakes.run(true), None, with_art).await;
        let own = rig.until_covered().await;
        while rig.coverage(CoverageMeasure::Identification).await.covered == 0 {
            tick().await;
        }
        let (device, _) = rig.folder("player").await;
        rig.want_everything(device).await;
        let before = rig.ready(device).await.plan.unwrap();
        let rows = rig.rows(device, Of::Plan(before.plan_revision)).await;

        let offers = rig.offers().await;
        let look = ArtworkLookParams {
            command_id: key().into(),
            target: *offers.target.known().unwrap(),
        };
        assert!(rig.client.call::<ArtworkLook>(&look).await.unwrap().looking);
        let offers = loop {
            let offers = rig.offers().await;
            let is_asking = |key: &ArtworkKeyProgress| key.state == ArtworkKeyState::Asking;
            if offers.pick_state != Some(ArtworkKeyState::Asking)
                && !offers.keys.iter().any(is_asking)
            {
                break offers;
            }
            tick().await;
        };
        assert_eq!(offers.in_force, ArtworkInForce::Own);
        let check = async |offers: ArtworkOffers, choice, shows| {
            let choose = ArtworkChooseParams {
                command_id: key().into(),
                target: *offers.target.known().unwrap(),
                seen: offers.seen,
                choice,
            };
            rig.client.call::<ArtworkChoose>(&choose).await.unwrap();
            assert_eq!(rig.wall().await, shows);
            assert_ne!(rig.wall().await, Some(own));
            let after = rig.ready(device).await.plan.unwrap();
            assert_eq!(after, before);
            assert_eq!(rig.rows(device, Of::Plan(after.plan_revision)).await, rows);
        };
        let tile_id = offers.tiles[1].tile_id.clone();
        let image = offers.tiles[1].image_id.expect("front was downloaded");
        check(offers, ArtworkChoice::Tile { tile_id }, Some(image)).await;
        check(rig.offers().await, ArtworkChoice::None {}, None).await;
    })
    .await;
}

/// No backup has the downloaded pictures, nor their index.
#[tokio::test]
async fn restored_hub_shows_a_cover_only_once_it_has_it_again() {
    bounded(async {
        let fakes = Fakes::start();
        let mut rig = Rig::with_music(fakes.run(true), None, write_tagged).await;
        let art = rig.until_covered().await;
        assert_eq!(rig.image(art).await.0, 200);
        rig.stop().await;
        std::fs::remove_dir_all(rig.scratch.data_dir().join("cache")).unwrap();
        rig.store()
            .transact(|tx, _, _| Ok(tx.execute("DELETE FROM picture_cache", [])?))
            .unwrap();
        let asked = fakes.archive.seen().len();

        rig.begin_with(fakes.run(false), None).await;
        assert_eq!(rig.wall().await, None);
        assert_eq!(rig.page().await.cover_source, None);
        // Of a client that knows the picture from before.
        assert_eq!(rig.image(art).await.0, 404);
        assert_eq!(rig.cover_state().await, CoverageState::Off);
        assert_eq!(fakes.archive.seen().len(), asked);
        rig.stop().await;

        rig.begin_with(fakes.run(true), None).await;
        let again = rig.until_covered().await;
        assert_eq!(rig.image(again).await.0, 200);
        // What the archive said stands: only the picture was asked for.
        assert_eq!(fakes.archive.seen().len(), asked + 1);
        assert_eq!(fakes.itunes.seen().len(), 0);
    })
    .await;
}
