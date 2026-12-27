//! Fetching pictures for an invented library, against fakes of the services.

use std::path::Path;
use std::time::Duration;

use ritornel_contract::{CommandId, Event, Frame, LibraryChange, Request, RequestId, Topic};
use ritornel_discogs::fake::FakeDiscogs;
use ritornel_engine::{ScanSettings, SystemClock};
use ritornel_musicbrainz::MusicBrainz;
use ritornel_musicbrainz::fake::FakeMusicBrainz;
use ritornel_source::fake::Fake;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::covers::PolicyChanges;
use crate::crediting::DiscogsRun;
use crate::crediting::tests::{described, edition, printed};
use crate::dispatch::CoreServices;
use crate::dispatch::corrections::tests::scanned_with;
use crate::identifying::tests::{policy, release_id, reopened, until, write_tagged};
use crate::jobs::Worker;
use crate::providers::{Providers, services_over};
use crate::session::Session;
use crate::testing::Scratch;
use crate::{ArtistKeys, ArtworkRun, Lookups, Run};

mod artists;
mod changes;
mod choices;
mod looks;
mod shapes;
mod small_own;
mod status;
mod suggestions;

const HOUR: Duration = Duration::from_secs(60 * 60);
const BARCODE: &str = "700000000012";
const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

/// How many pixels wide and high a picture is, unless a test says so. No cover of this
/// size is small.
const SIDE: u32 = 500;

/// A PNG of this colour.
fn png(colour: [u8; 3]) -> Vec<u8> {
    png_of(colour, (SIDE, SIDE))
}

/// The same of this size.
fn png_of(colour: [u8; 3], (width, height): (u32, u32)) -> Vec<u8> {
    let mut written = std::io::Cursor::new(Vec::new());
    image::RgbImage::from_pixel(width, height, image::Rgb(colour))
        .write_to(&mut written, image::ImageFormat::Png)
        .unwrap();
    written.into_inner()
}

/// The services that this run may ask. None has a cover until a test says so.
struct Fakes {
    musicbrainz: FakeMusicBrainz,
    discogs: FakeDiscogs,
    archive: Fake,
    itunes: Fake,
    fanarttv: Fake,
    theaudiodb: Fake,
    wikimedia: Fake,
    /// What the settings change of how albums are identified.
    identification: &'static str,
    /// Whether they have covers looked for by suggested matches.
    suggested_covers: bool,
}

/// The album number `n` of its own at MusicBrainz.
fn group_id(n: u32) -> String {
    release_id(500 + n)
}

impl Fakes {
    fn start() -> Self {
        // One reply for each kind of question, whatever it asks for.
        let itunes = |path: &str| vec![path.split('?').next().unwrap_or_default().to_owned()];
        let fakes = Self {
            musicbrainz: FakeMusicBrainz::start(),
            discogs: FakeDiscogs::start(),
            archive: Fake::start("/", |path| vec![path.to_owned()]),
            itunes: Fake::start("/", itunes),
            fanarttv: Fake::start("/", |path| vec![path.to_owned()]),
            theaudiodb: Fake::start("/", |path| {
                let is_question = path.contains("artist-mb.php");
                vec![if is_question { "artist" } else { path }.to_owned()]
            }),
            wikimedia: Fake::start("/", |path| {
                let key = match path {
                    _ if path.contains("wbgetclaims") => "claims",
                    _ if path.contains("action=query") => "file",
                    _ => path,
                };
                vec![key.to_owned()]
            }),
            identification: "",
            suggested_covers: false,
        };
        let nobody = r#"{"artists": null}"#;
        fakes
            .theaudiodb
            .reply("artist".to_owned(), 200, &JSON, nobody);
        fakes
            .wikimedia
            .reply("claims".to_owned(), 200, &JSON, r#"{"claims": {}}"#);
        for kind in ["lookup", "search"] {
            fakes.has_albums(kind, &[]);
        }
        fakes
    }

    /// Has the archive list these fronts under a path, each with a large copy of its
    /// own colour, or say that it has none.
    fn has_fronts(&self, path: &str, fronts: &[(&str, [u8; 3])]) {
        let fronts = fronts
            .iter()
            .map(|(name, colour)| (*name, *colour, (SIDE, SIDE)));
        self.has_fronts_of(path, &fronts.collect::<Vec<_>>());
    }

    /// The same, where each copy is of this size.
    fn has_fronts_of(&self, path: &str, fronts: &[(&str, [u8; 3], (u32, u32))]) {
        if fronts.is_empty() {
            let page = "<p>No cover art found for release</p>";
            return self.archive.reply(path.to_owned(), 404, &[], page);
        }
        let images = fronts.iter().map(|(name, colour, size)| {
            let copy = format!("{name}-1200.jpg");
            self.archive.reply(copy, 200, &[], png_of(*colour, *size));
            json!({"id": name, "front": true, "types": ["Front"], "thumbnails": {},
                "image": format!("{}{name}.png", self.archive.base_url())})
        });
        let list = json!({ "images": images.collect::<Vec<_>>() }).to_string();
        self.archive.reply(path.to_owned(), 200, &JSON, list);
    }

    /// Has iTunes answer a `lookup` or a `search` with these albums.
    fn has_albums(&self, kind: &str, titles: &[(&str, [u8; 3])]) {
        let albums = (1..).zip(titles).map(|(id, (title, colour))| {
            let file = format!("image/thumb/{kind}{id}");
            self.itunes
                .reply(format!("{file}/1500x1500bb.png"), 200, &[], png(*colour));
            json!({"wrapperType": "collection", "collectionId": id, "artistName": "Fern Depot",
                "collectionName": title,
                "artworkUrl100": format!("{}{file}/100x100bb.png", self.itunes.base_url())})
        });
        let reply = json!({ "results": albums.collect::<Vec<_>>() }).to_string();
        self.itunes.reply(kind.to_owned(), 200, &JSON, reply);
    }

    /// Has MusicBrainz describe the album number `n`, on this medium, with a link
    /// to its first edition at Discogs.
    fn describes(&self, n: u32, format: &str) {
        let first = edition(n.into(), 1);
        let mut release = described(n, &[format!("release/{first}")]);
        release["release-group"]["id"] = json!(group_id(n));
        release["barcode"] = json!(BARCODE);
        release["media"][0]["format"] = json!(format);
        self.musicbrainz.release(&release_id(n), &release);
        self.prints(n, None);
    }

    /// Has Discogs describe that edition, with a picture of this colour or none.
    fn prints(&self, n: u32, picture: Option<[u8; 3]>) {
        let first = edition(n.into(), 1);
        let mut release: Value = serde_json::from_str(&printed(n, first, 3)).unwrap();
        // One edition is enough here.
        release.as_object_mut().unwrap().remove("master_id");
        if let Some(colour) = picture {
            let file = format!("pictures/{first}.png");
            self.discogs.file(&file, 200, &png(colour));
            release["images"] = json!([{"type": "primary", "width": 600, "height": 600,
                "uri": format!("{}{file}", self.discogs.base_url())}]);
        }
        self.discogs.release(first, &release.to_string());
    }

    /// The paths that the archive was asked for, in order.
    fn asked_archive(&self) -> Vec<String> {
        let seen = self.archive.seen().into_iter();
        seen.map(|seen| seen.path).collect()
    }

    /// The questions that iTunes was asked, without the pictures.
    fn asked_itunes(&self) -> Vec<String> {
        let seen = self.itunes.seen().into_iter();
        let paths = seen.map(|seen| seen.path.split('?').next().unwrap().to_owned());
        paths.filter(|path| !path.contains("image")).collect()
    }

    fn artwork(&self, policy: &str) -> ArtworkRun {
        ArtworkRun {
            changes: PolicyChanges {
                policy: policy.parse().unwrap(),
                suggested_covers: self.suggested_covers,
                ..PolicyChanges::default()
            },
            coverartarchive_url: Some(self.archive.base_url()),
            itunes_url: Some(self.itunes.base_url()),
            fanarttv_url: Some(self.fanarttv.base_url()),
            theaudiodb_url: Some(self.theaudiodb.base_url()),
            wikimedia_url: Some(self.wikimedia.base_url()),
        }
    }

    fn keys() -> ArtistKeys {
        let key = |name: &str| (name == "RITORNEL_FANARTTV_KEY").then(|| "SENTINEL".to_owned());
        ArtistKeys::find(key, Path::new(""))
    }

    /// Those of a listener who has no token for Discogs.
    fn services_without_token(&self) -> CoreServices {
        self.with_discogs(ON, "", DiscogsRun::default())
    }

    fn services(&self, lookups: Lookups, policy_of: &str) -> CoreServices {
        let token = |_: &str| Some("SENTINEL".to_owned());
        let discogs = DiscogsRun {
            token: ritornel_discogs::Token::find(token, Path::new("")).ok(),
            base_url: Some(self.discogs.base_url()),
            ..DiscogsRun::default()
        };
        self.with_discogs(lookups, policy_of, discogs)
    }

    fn with_discogs(&self, lookups: Lookups, policy_of: &str, discogs: DiscogsRun) -> CoreServices {
        let asked = MusicBrainz::on_loopback(&self.musicbrainz.base_url()).unwrap();
        let policy = policy(self.identification);
        let source = services_over(asked, Arc::clone(&policy));
        let run = Run {
            lookups,
            discogs,
            artwork: self.artwork(policy_of),
            artist_keys: Self::keys(),
            ..Run::default()
        };
        let policies = run.artwork.policies().unwrap();
        CoreServices {
            providers: Providers::lookups(&run, Some(source), &policies),
            artwork_policies: Some(policies),
            suggested_covers: self.suggested_covers,
            policy: Some(policy),
            ..CoreServices::default()
        }
    }
}

const ON: Lookups = Lookups {
    enabled: true,
    musicbrainz: true,
    discogs: true,
    coverartarchive: true,
    itunes: true,
    itunes_names: true,
    fanarttv: true,
    theaudiodb: true,
    wikimedia: true,
};
const OFF: Lookups = Lookups {
    enabled: false,
    ..ON
};

struct Rig {
    core: Arc<Core>,
    session: Arc<Session>,
    scratch: Scratch,
    fakes: Fakes,
    running: Option<(Worker, Vec<JoinHandle<()>>)>,
    boots: u8,
}

impl Rig {
    /// Albums 1 to `albums`, none with art. MusicBrainz has those of them that a
    /// test describes, by the release that their files are tagged with.
    fn new(albums: u32, fakes: Fakes) -> Self {
        Self::with(albums, fakes, ON, "")
    }

    fn with(albums: u32, fakes: Fakes, lookups: Lookups, policy: &str) -> Self {
        Self::over(fakes, lookups, policy, |music| {
            for n in 1..=albums {
                write_tagged(music, &format!("Album {n}"), &release_id(n));
            }
        })
    }

    /// The same over the music that `write` puts there.
    fn over(fakes: Fakes, lookups: Lookups, policy: &str, write: impl FnOnce(&Path)) -> Self {
        let scratch = Scratch::new();
        write(&scratch.path().join("music"));
        let services = fakes.services(lookups, policy);
        let (core, scratch, session) = scanned_with(scratch, services, Arc::new(SystemClock));
        Self {
            core,
            session,
            scratch,
            fakes,
            running: None,
            boots: 0,
        }
    }

    /// Runs the worker and the tasks, as a server does.
    fn start(&mut self) {
        self.start_without_covers();
        self.start_covers();
    }

    fn start_covers(&mut self) {
        let (_, tasks) = self.running.as_mut().unwrap();
        tasks.push(tokio::spawn(run(Arc::clone(&self.core))));
        tasks.push(tokio::spawn(looks(Arc::clone(&self.core))));
    }

    fn start_without_covers(&mut self) {
        self.boots += 1;
        let boot = Id::from_bytes([self.boots; 16]);
        self.core
            .with_stores(|stores| stores.server().requeue_jobs_of_other_runs(boot).unwrap());
        let worker = Worker::start(Arc::clone(&self.core), boot, ScanSettings::default());
        let identifying =
            crate::identifying::run(Arc::clone(&self.core), policy(self.fakes.identification));
        let tasks = vec![
            tokio::spawn(identifying),
            tokio::spawn(crate::crediting::run(Arc::clone(&self.core))),
            tokio::spawn(crate::lookup_hints::run(Arc::clone(&self.core))),
        ];
        self.session.subscribe(&[Topic::Library, Topic::Lookups]);
        self.running = Some((worker.unwrap(), tasks));
    }

    fn started(albums: u32, fakes: Fakes) -> Self {
        let mut rig = Self::new(albums, fakes);
        rig.start();
        rig
    }

    async fn stop(&mut self) {
        self.core.begin_shutdown();
        let (worker, tasks) = self.running.take().unwrap();
        for task in tasks {
            task.await.unwrap();
        }
        tokio::task::spawn_blocking(move || worker.stop())
            .await
            .unwrap();
        self.core.wait_in_flight().await;
    }

    /// Stops it, and opens its databases again with these settings.
    async fn reopen(&mut self, lookups: Lookups, policy: &str) {
        if self.running.is_some() {
            self.stop().await;
        }
        let services = self.fakes.services(lookups, policy);
        (self.core, self.session) = reopened(&self.core, &self.scratch, services);
    }

    fn call(&self, method: &str, params: Value) -> Value {
        self.answer(method, params).unwrap()
    }

    fn answer(&self, method: &str, params: Value) -> Result<Value, ritornel_contract::RpcError> {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        response.outcome
    }

    /// The album number `n` on the wall.
    fn tile(&self, n: u32) -> Value {
        let page = self.call("albums.list", json!({}));
        let title = format!("Album {n}");
        let mut tiles = page["items"].as_array().unwrap().iter();
        tiles.find(|tile| tile["title"] == title).unwrap().clone()
    }

    /// Its page, without anybody looking at it.
    fn page(&self, n: u32) -> ritornel_contract::AlbumPage {
        let album = serde_json::from_value(self.tile(n)["ref"].clone()).unwrap();
        let page = self
            .core
            .with_library(|_, library| library.album_page(album).unwrap());
        page.unwrap().unwrap()
    }

    /// Which service the cover of the album number `n` is of, if one shows.
    fn source(&self, n: u32) -> Option<String> {
        self.page(n).cover_source.map(|of| of.source)
    }

    /// The colour that its cover has, as clients are served it.
    async fn colour(&self, n: u32) -> Option<[u8; 3]> {
        let art = self.page(n).tile.image_id?;
        let jpeg = self.core.cover(art.into(), 64).await.ok()?;
        let picture = image::load_from_memory(&jpeg).unwrap().to_rgb8();
        let (width, height) = picture.dimensions();
        Some(picture.get_pixel(width / 2, height / 2).0)
    }

    fn status(&self) -> Value {
        self.call("lookups.status", json!({}))["artwork"].clone()
    }

    /// Waits until every album is identified and has its credits, and nothing can
    /// be done now for any cover.
    async fn settled(&self) {
        until("settled", || {
            // The last change is looked at, as only then it is known what is left, and
            // none comes while that is worked out.
            let mark = || {
                let mark = |library: &LibraryStore| library.identification_mark().unwrap();
                self.core.with_library(|_, library| mark(library)).unwrap()
            };
            let before = mark();
            let seen = self.core.identifying().pending().map(|(mark, _)| mark);
            if self.core.services.providers.online.is_some() && (seen.is_none() || seen != before) {
                return false;
            }
            let status = self.call("lookups.status", json!({}));
            let is_done = |stage: &Value| {
                let state = stage["activity"]["state"].as_str().unwrap();
                ["idle", "waiting", "off"].contains(&state)
            };
            let credits = status["credits"]["services"].as_array().unwrap();
            let is_owed = |of: &Value| of["outstanding"] != 0;
            let services = self.core.services.providers.artwork.clone();
            let is_left = services.is_some_and(|of| {
                let plan = plan(&self.core, &of).unwrap();
                !plan.now.is_empty() || !plan.picks.is_empty()
            });
            status["identification"]["outstanding"] == 0
                && !credits.iter().any(is_owed)
                && ["identification", "credits", "artwork"]
                    .iter()
                    .all(|stage| is_done(&status[*stage]))
                && !is_left
                && mark() == before
        })
        .await;
    }

    /// What clients were told of the library since this was last asked.
    fn told(&self) -> Vec<LibraryChange> {
        let events = self.session.drain().into_iter().filter_map(|frame| {
            let Frame::Notification(event) = frame else {
                return None;
            };
            match serde_json::from_value(event.params?).ok()? {
                Event::Library(event) => Some(event.changed),
                _ => None,
            }
        });
        events.flatten().collect()
    }

    fn rows(&self, sql: &str) -> Vec<String> {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        let mut all = db.prepare(sql).unwrap();
        let rows = all.query_map([], |row| row.get(0)).unwrap();
        rows.collect::<Result<_, _>>().unwrap()
    }

    /// The listener refuses what the album number 1 is matched to.
    fn refuse(&self) {
        let release = ritornel_contract::ReleaseId::from(self.page(1).release_id);
        let listed = self.call("identification.list", json!({ "releaseId": release }));
        let row = &listed["identifications"][0];
        let refused = json!({
            "commandId": CommandId::from(Id::from_bytes([0xd0; 16])), "releaseId": release,
            "seen": row["seen"], "named": row["matched"]["edition"],
        });
        self.call("identification.refuse", refused);
    }

    /// The listener says that the album number 1 is the release `n`. Gives the ID of
    /// that decision.
    async fn choose(&self, n: u32) -> Value {
        let release = self.page(1).release_id;
        let listed = self.call("identification.list", json!({ "releaseId": release }));
        let choice = json!({
            "commandId": CommandId::from(Id::from_bytes([0xd2; 16])), "releaseId": release,
            "seen": listed["identifications"][0]["seen"], "mode": "look_up",
            "named": {"scheme": "musicbrainz:release", "value": release_id(n)},
        });
        let request = Request {
            id: RequestId::Number(2),
            method: "identification.choose".to_owned(),
            params: Some(choice),
        };
        let (core, session) = (Arc::clone(&self.core), Arc::clone(&self.session));
        let Frame::Response(response) = Core::dispatch_request_async(core, session, request).await
        else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap()["decisionId"].clone()
    }

    /// Lets this much time pass for tasks that have nothing to do.
    async fn pass_time(&self, time: Duration) {
        let looked = self.core.in_flight_rx();
        until("rested", || *looked.borrow() == 0).await;
        tokio::time::pause();
        // sleep: on the paused clock, which passes only once the tasks wait for
        // their next turn.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::advance(time).await;
        // sleep: the same, so that they have begun what is due.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::resume();
    }
}

const RED: [u8; 3] = [200, 30, 30];
const GREEN: [u8; 3] = [30, 200, 30];
const BLUE: [u8; 3] = [30, 30, 200];

/// Whether a picture that was scaled and encoded is of this colour.
fn is_near(found: Option<[u8; 3]>, colour: [u8; 3]) -> bool {
    let near = |(a, b): (u8, u8)| a.abs_diff(b) < 12;
    found.is_some_and(|found| found.into_iter().zip(colour).all(near))
}

#[tokio::test]
async fn archive_is_asked_by_release_and_then_by_its_group() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[]);
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[("7", RED)]);
    let mut rig = Rig::new(1, fakes);
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let asked = [
        format!("/release/{}", release_id(1)),
        format!("/release-group/{}", group_id(1)),
        "/7-1200.jpg".to_owned(),
    ];
    assert_eq!(rig.fakes.asked_archive(), asked);
    assert_eq!(rig.fakes.itunes.seen().len(), 0);
    let source = rig.page(1).cover_source.unwrap();
    assert_eq!(
        (source.source.as_str(), source.edition_unsure),
        ("coverartarchive", true)
    );
    assert_eq!((source.credit, source.credit_url), (None, None));
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

#[tokio::test]
async fn unmatched_album_is_looked_for_by_its_names() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    fakes.has_albums("search", &[("Another Album", RED), ("Album 1", GREEN)]);
    let mut rig = Rig::started(1, fakes);
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let source = rig.page(1).cover_source.unwrap();
    assert_eq!(
        (source.source.as_str(), source.edition_unsure),
        ("itunes", true)
    );
    assert!(is_near(rig.colour(1).await, GREEN));
    let sent = rig.fakes.itunes.seen()[0].path.clone();
    assert_eq!(
        sent,
        "/search?term=Fern+Depot+Album+1&limit=50&entity=album"
    );
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    rig.stop().await;
}

#[tokio::test]
async fn cover_of_a_linked_release_has_its_credit() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    for path in ["release", "release-group"] {
        let id = if path == "release" {
            release_id(1)
        } else {
            group_id(1)
        };
        fakes.has_fronts(&format!("{path}/{id}"), &[]);
    }
    let mut rig = Rig::started(1, fakes);
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let page = rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    let link = format!("https://www.discogs.com/release/{}", edition(1, 1));
    assert_eq!(
        page["coverSource"],
        json!({"source": "discogs", "editionUnsure": false,
            "credit": "Data provided by Discogs", "creditUrl": link})
    );
    assert!(is_near(rig.colour(1).await, BLUE));
    // It was asked for the picture, and once about the release that it is of.
    let seen = rig.fakes.discogs.seen();
    let picture = seen.last().unwrap();
    assert!(picture.path.contains("pictures"), "{seen:?}");
    assert_eq!(picture.authorization, "");
    assert_eq!(seen.len(), 2);
    rig.stop().await;
}

/// The archive cannot be reached. That sends no name to anybody else.
#[tokio::test]
async fn failure_never_falls_through() {
    let fakes = Fakes::start();
    for n in 1..=6 {
        fakes.describes(n, "CD");
        fakes
            .archive
            .reply(format!("release/{}", release_id(n)), 500, &JSON, "{}");
    }
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    // It has the match already, so it is no album without one.
    let mut rig = Rig::with(
        6,
        fakes,
        Lookups {
            itunes: false,
            coverartarchive: false,
            ..ON
        },
        "",
    );
    rig.start();
    rig.settled().await;
    rig.reopen(ON, "").await;
    rig.start();
    until("left the archive alone", || {
        rig.resting("coverartarchive").is_some()
    })
    .await;
    rig.settled().await;
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    // Each of five albums has its two attempts, and the sixth none.
    assert_eq!(rig.fakes.asked_archive().len(), 10);
    assert_eq!(
        rig.status()["kinds"][0]["states"],
        json!([{"state": "failed", "count": 6}])
    );
    assert_eq!(rig.status()["activity"]["state"], "waiting");
    assert_eq!(
        rig.status()["activity"]["nextAtMs"].as_u64().unwrap() / 60_000,
        rig.resting("coverartarchive").unwrap() / 60_000
    );
    for n in 1..=6 {
        rig.fakes
            .has_fronts(&format!("release/{}", release_id(n)), &[("1", RED)]);
    }
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("covered", || (1..=6).all(|n| rig.source(n).is_some())).await;
    assert_eq!(rig.resting("coverartarchive"), None);
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

/// The same when a picture that a service offers cannot be had for now.
#[tokio::test]
async fn failed_download_is_waited_for() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(
        &format!("release/{}", release_id(1)),
        &[("1", RED), ("2", GREEN)],
    );
    fakes.archive.reply("1-1200.jpg".to_owned(), 503, &[], "");
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("tried", || rig.status()["activity"]["state"] == "waiting").await;
    assert!(
        !rig.fakes
            .asked_archive()
            .contains(&"/2-1200.jpg".to_owned())
    );
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 1);
    rig.fakes
        .archive
        .reply("1-1200.jpg".to_owned(), 200, &[], png(RED));
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("covered", || rig.source(1).is_some()).await;
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// These albums, matched and with their credits, with nobody asked for a cover yet
/// and nothing running.
async fn matched(albums: u32, fakes: Fakes) -> Rig {
    let nobody = Lookups {
        itunes: false,
        coverartarchive: false,
        ..ON
    };
    let mut rig = Rig::with(albums, fakes, nobody, "discogs.linked_release.on = false");
    rig.start();
    rig.settled().await;
    rig.reopen(ON, "").await;
    rig
}

#[tokio::test]
async fn offer_that_is_no_picture_gives_way_to_the_next() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let fronts = [("1", RED), ("2", RED), ("3", GREEN)];
    fakes.has_fronts(&format!("release/{}", release_id(1)), &fronts);
    fakes
        .archive
        .reply("1-1200.jpg".to_owned(), 404, &[], "gone");
    fakes
        .archive
        .reply("2-1200.jpg".to_owned(), 200, &[], "<p>a page</p>");
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    assert!(is_near(rig.colour(1).await, GREEN));
    let offers = "SELECT status FROM artwork_offer ORDER BY source_order";
    assert_eq!(rig.rows(offers), ["dropped", "dropped", "stored"]);
    rig.stop().await;
}

/// Two albums, each with an offer as an older reader stored it, which had the address of
/// a copy of this size and came to this. Their covers are as they were then.
async fn read_before(copy: &str, status: &str) -> Rig {
    let fakes = Fakes::start();
    for n in 1..=2 {
        fakes.describes(n, "CD");
        fakes.has_fronts(
            &format!("release/{}", release_id(n)),
            &[(&n.to_string(), RED)],
        );
        fakes.has_fronts(&format!("release-group/{}", group_id(n)), &[]);
    }
    let mut rig = matched(2, fakes).await;
    rig.start();
    until("covered", || (1..=2).all(|n| rig.source(n).is_some())).await;
    rig.settled().await;
    rig.stop().await;
    let has_picture = status == "stored";
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute_batch(&format!(
        "UPDATE artwork_offer SET address = replace(address, '.png', '{copy}.jpg'),
           status = '{status}', image_id = iif({has_picture}, image_id, NULL);
         DELETE FROM artwork_display WHERE NOT {has_picture}"
    ))
    .unwrap();
    rig.reopen(ON, "").await;
    rig
}

#[tokio::test]
async fn cover_from_a_small_copy_is_replaced_by_the_large_one() {
    let mut rig = read_before("-500", "stored").await;
    assert!(is_near(rig.colour(1).await, RED));
    let asked = rig.fakes.asked_archive().len();
    for n in 1..=2 {
        let copy = format!("{n}-1200.jpg");
        rig.fakes.archive.reply(copy, 200, &[], png(GREEN));
    }
    rig.start();
    until("replaced", || {
        let addresses = rig.rows("SELECT address FROM artwork_offer WHERE status = 'stored'");
        addresses.len() == 2 && addresses.iter().all(|of| of.ends_with(".png"))
    })
    .await;
    rig.settled().await;
    for n in 1..=2 {
        assert!(is_near(rig.colour(n).await, GREEN));
    }
    // Each was asked about and downloaded once, and the small ones are gone.
    assert_eq!(rig.fakes.asked_archive().len(), asked + 4);
    assert_eq!(rig.rows("SELECT hex(content_hash) FROM image").len(), 1);
    rig.stop().await;
}

/// The album of the release was found to have the same small copy, which shows until the
/// large one is there. That may turn out to be the same picture, and what the other key
/// finds may be as sure to be of the edition.
#[tokio::test]
async fn large_copy_replaces_one_that_two_keys_found() {
    for (colour, is_unsure) in [(GREEN, true), (RED, true), (GREEN, false)] {
        let mut rig = read_before("-500", "stored").await;
        let library = rig.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        for n in 1..=2 {
            let (release, group) = (release_id(n), group_id(n));
            for table in ["artwork_lookup", "artwork_offer"] {
                db.execute_batch(&format!(
                    "CREATE TEMP TABLE same AS SELECT * FROM {table} WHERE lookup_key = '{release}';
                     UPDATE same SET key_kind = 'release_group', lookup_key = '{group}';
                     INSERT INTO {table} SELECT * FROM same;
                     DROP TABLE same;"
                ))
                .unwrap();
            }
            let copy = format!("{n}-1200.jpg");
            rig.fakes.archive.reply(copy, 200, &[], png(colour));
        }
        db.execute_batch(&format!(
            "UPDATE artwork_offer SET edition_unsure = {is_unsure}
             WHERE key_kind = 'release_group'"
        ))
        .unwrap();
        drop(db);
        rig.start();
        until("downloaded", || {
            let stored = "SELECT address FROM artwork_offer
                          WHERE key_kind = 'release' AND status = 'stored'";
            let stored = rig.rows(stored);
            stored.len() == 2 && stored.iter().all(|of| of.ends_with(".png"))
        })
        .await;
        rig.settled().await;
        for n in 1..=2 {
            assert!(is_near(rig.colour(n).await, colour));
            assert!(!rig.page(n).cover_source.unwrap().edition_unsure);
        }
        rig.stop().await;
    }
}

/// Only the first front that can be used shows, so how the others are stored is nothing
/// to ask the archive about.
#[tokio::test]
async fn older_offer_after_the_cover_is_not_asked_for_again() {
    for (copy, status) in [("-500", "pending"), ("-1200", "dropped")] {
        let mut rig = read_before("-1200", "stored").await;
        let library = rig.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute_batch(&format!(
            "CREATE TEMP TABLE other AS SELECT * FROM artwork_offer;
             UPDATE other SET reference = 'other', source_order = 1, status = '{status}',
               image_id = NULL, address = replace(address, '-1200.jpg', '0{copy}.jpg');
             INSERT INTO artwork_offer SELECT * FROM other;"
        ))
        .unwrap();
        drop(db);
        let asked = rig.fakes.asked_archive();
        rig.start();
        rig.settled().await;
        assert_eq!(rig.fakes.asked_archive(), asked, "{copy} {status}");
        assert!(is_near(rig.colour(1).await, RED));
        rig.stop().await;
    }
}

/// Its list had a copy that was not there, and said nothing of the upload.
#[tokio::test]
async fn dropped_copy_gives_way_to_the_upload() {
    let mut rig = read_before("-1200", "dropped").await;
    assert_eq!(rig.source(1), None);
    for n in 1..=2 {
        let copy = format!("{n}-1200.jpg");
        rig.fakes.archive.reply(copy, 404, &[], "gone");
        let upload = format!("{n}.png");
        rig.fakes.archive.reply(upload, 200, &[], png(GREEN));
    }
    rig.start();
    until("covered", || (1..=2).all(|n| rig.source(n).is_some())).await;
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("coverartarchive"));
    assert!(is_near(rig.colour(1).await, GREEN));
    rig.stop().await;
}

/// What an album without any picture has is asked about once.
#[tokio::test]
async fn upload_that_is_gone_too_is_not_asked_for_again() {
    let mut rig = read_before("-1200", "dropped").await;
    for n in 1..=2 {
        let copy = format!("{n}-1200.jpg");
        rig.fakes.archive.reply(copy, 404, &[], "gone");
    }
    rig.start();
    until("dropped again", || {
        let dropped = "SELECT address FROM artwork_offer WHERE status = 'dropped'";
        let dropped = rig.rows(dropped);
        dropped.len() == 2 && dropped.iter().all(|of| of.ends_with(".png"))
    })
    .await;
    rig.settled().await;
    let asked = rig.fakes.asked_archive();
    rig.core.artwork().wake();
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive(), asked);
    rig.stop().await;
}

#[tokio::test]
async fn cover_from_the_large_copy_is_not_asked_for_again() {
    let mut rig = read_before("-1200", "stored").await;
    let asked = rig.fakes.asked_archive();
    rig.start();
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive(), asked);
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// The archive cannot be reached. The small cover shows until it can.
#[tokio::test]
async fn cover_that_cannot_be_replaced_yet_stays() {
    let mut rig = read_before("-500", "stored").await;
    let before = rig.fakes.asked_archive().len();
    let list = |n| format!("release/{}", release_id(n));
    for n in 1..=2 {
        rig.fakes.archive.reply(list(n), 500, &JSON, "{}");
    }
    rig.start();
    until("tried", || rig.status()["activity"]["state"] == "waiting").await;
    rig.settled().await;
    // Each has its two attempts.
    let asked = rig.fakes.asked_archive().len();
    assert_eq!(asked, before + 4);
    rig.core.artwork().wake();
    rig.pass_time(HOUR / 2).await;
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive().len(), asked);
    assert!(is_near(rig.colour(1).await, RED));
    for n in 1..=2 {
        rig.fakes.has_fronts(&list(n), &[(&n.to_string(), GREEN)]);
    }
    rig.pass_time(HOUR).await;
    until("replaced", || {
        let small = "SELECT address FROM artwork_offer WHERE address LIKE '%-500.jpg'";
        rig.rows(small).is_empty() && (1..=2).all(|n| rig.source(n).is_some())
    })
    .await;
    assert!(is_near(rig.colour(1).await, GREEN));
    rig.stop().await;
}

#[tokio::test]
async fn cassette_comes_after_all_others() {
    // Whether iTunes has the album by its names, and which cover shows.
    for (by_names, source, colour) in [(true, "itunes", GREEN), (false, "coverartarchive", RED)] {
        let fakes = Fakes::start();
        fakes.describes(1, "Cassette");
        fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
        fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
        if by_names {
            fakes.has_albums("search", &[("Album 1", GREEN)]);
        }
        let mut rig = matched(1, fakes).await;
        rig.start();
        until("covered", || rig.source(1).is_some()).await;
        rig.settled().await;
        assert_eq!(rig.source(1).as_deref(), Some(source));
        assert!(is_near(rig.colour(1).await, colour));
        // Its album and its names were asked about first, and it only then.
        let asked = rig.fakes.asked_archive();
        assert_eq!(asked[0], format!("/release-group/{}", group_id(1)));
        assert_eq!(asked.len(), if by_names { 1 } else { 3 });
        assert_eq!(rig.fakes.asked_itunes()[0], "/search");
        rig.stop().await;
    }
}

/// The names of an album go to nobody while its match may still be found.
#[tokio::test]
async fn names_wait_until_the_album_is_identified() {
    let fakes = Fakes::start();
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    let held = fakes.musicbrainz.hold(&release_id(1));
    let mut rig = Rig::started(1, fakes);
    until("asked which album it is", || {
        !rig.fakes.musicbrainz.seen().is_empty()
    })
    .await;
    let waiting = json!({"kind": "cover", "subjects": 1, "outstanding": 1,
        "states": [{"state": "waiting", "count": 1}]});
    assert_eq!(rig.status()["kinds"][0], waiting);
    // Nor is it for one that somebody looks at.
    rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    let looked = rig.core.in_flight_rx();
    until("looked", || *looked.borrow() == 0).await;
    assert_eq!(rig.fakes.itunes.seen().len(), 0);
    drop(held);
    until("covered", || rig.source(1).is_some()).await;
    assert_eq!(rig.source(1).as_deref(), Some("itunes"));
    rig.stop().await;
}

/// A better key has the cover that shows give way.
#[tokio::test]
async fn cover_of_the_match_takes_the_place_of_one_by_names() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    fakes.has_fronts(&format!("release/{}", release_id(2)), &[("1", RED)]);
    let mut rig = Rig::started(1, fakes);
    until("covered by its names", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("itunes"));
    // The listener knows which release it is.
    rig.fakes.describes(2, "CD");
    rig.choose(2).await;
    until("covered by its match", || {
        rig.source(1).as_deref() == Some("coverartarchive")
    })
    .await;
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

#[tokio::test]
async fn refused_match_takes_its_cover_with_it() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[]);
    // It is found by the album, and refused with the release.
    fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[("1", RED)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    rig.told();
    rig.refuse();
    assert_eq!(rig.page(1).tile.image_id, None);
    let by_match = "SELECT key_kind FROM artwork_lookup
                    WHERE subject_kind = 'album_cover' AND match_scheme IS NOT NULL";
    assert_eq!(rig.rows(by_match), [""; 0]);
    let told = rig.told();
    assert_eq!(
        told,
        [LibraryChange::Identification, LibraryChange::Artwork]
    );
    // Then there are its names.
    rig.settled().await;
    assert_eq!(rig.fakes.asked_itunes().last().unwrap(), "/search");
    assert_eq!(rig.rows(by_match), [""; 0]);
    rig.stop().await;
}

/// The answer was on its way when the match was refused.
#[tokio::test]
async fn late_answer_of_a_refused_match_is_not_stored() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let path = format!("release/{}", release_id(1));
    fakes.has_fronts(&path, &[("1", RED)]);
    let held = fakes.archive.hold(&path);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("asked", || !rig.fakes.asked_archive().is_empty()).await;
    rig.refuse();
    drop(held);
    rig.settled().await;
    assert_eq!(rig.source(1), None);
    let covers = "SELECT key_kind FROM artwork_lookup WHERE subject_kind = 'album_cover'";
    assert_eq!(rig.rows(covers), ["names"]);
    assert_eq!(rig.fakes.asked_archive().len(), 1);
    rig.stop().await;
}

/// Its files have a picture by the time that one arrives, or that there turns out to
/// be none.
#[tokio::test]
async fn album_with_its_own_art_is_left_alone() {
    for (status, file) in [
        (200, png(RED)),
        (404, Vec::new()),
        (200, b"a page".to_vec()),
    ] {
        own_art_comes_before(status, file).await;
    }
}

async fn own_art_comes_before(status: u16, file: Vec<u8>) {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    fakes
        .archive
        .reply("1-1200.jpg".to_owned(), status, &[], file);
    let held = fakes.archive.hold("1-1200.jpg");
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("asked", || rig.fakes.asked_archive().len() == 2).await;
    let own = rig.scratch.path().join("music/Album 1/cover.png");
    std::fs::write(own, png(BLUE)).unwrap();
    rig.rescan();
    until("scanned", || rig.page(1).tile.image_id.is_some()).await;
    drop(held);
    rig.settled().await;
    assert_eq!(rig.page(1).cover_source, None);
    assert!(is_near(rig.colour(1).await, BLUE));
    assert_eq!(rig.rows("SELECT status FROM artwork_offer"), ["pending"]);
    assert_eq!(rig.status()["kinds"][0]["subjects"], 0);
    rig.stop().await;
}

/// The files say that it is another album by now.
#[tokio::test]
async fn retagged_album_does_not_keep_the_cover_of_its_old_names() {
    let fakes = Fakes::start();
    fakes.musicbrainz.refuse(&release_id(1), 404);
    fakes.has_albums("search", &[("Album 1", GREEN)]);
    let mut rig = Rig::started(1, fakes);
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    let music = rig.scratch.path().join("music");
    std::fs::remove_dir_all(music.join("Album 1")).unwrap();
    write_tagged(&music, "Album 2", &release_id(1));
    std::fs::rename(music.join("Album 2"), music.join("Album 1")).unwrap();
    rig.rescan();
    let titles = || rig.rows("SELECT display_title FROM release WHERE tile_key IS NOT NULL");
    until("retagged", || titles() == ["Album 2"]).await;
    rig.settled().await;
    assert_eq!(rig.source(2), None);
    assert_eq!(rig.fakes.asked_itunes().len(), 2);
    rig.stop().await;
}

/// The one that somebody looks at goes before those that were played most.
#[tokio::test]
async fn album_that_is_looked_at_comes_first() {
    let fakes = Fakes::start();
    for n in 1..=4 {
        fakes.describes(n, "CD");
        fakes.has_fronts(
            &format!("release/{}", release_id(n)),
            &[(&n.to_string(), RED)],
        );
    }
    // The last that came is asked about first.
    let held = fakes.archive.hold(&format!("release/{}", release_id(4)));
    let mut rig = matched(4, fakes).await;
    let order: Vec<String> = rig.rows("SELECT display_title FROM release ORDER BY id DESC");
    assert_eq!(order[0], "Album 4", "{order:?}");
    rig.start();
    until("asked", || !rig.fakes.asked_archive().is_empty()).await;
    rig.call("albums.get", json!({"ref": rig.tile(1)["ref"]}));
    drop(held);
    until("covered", || (1..=4).all(|n| rig.source(n).is_some())).await;
    let asked = rig.fakes.asked_archive();
    let place = |n: u32| {
        let path = format!("/release/{}", release_id(n));
        asked.iter().position(|of| *of == path).unwrap()
    };
    assert!(place(1) < place(2) && place(1) < place(3), "{asked:?}");
    rig.stop().await;
}

/// The cache has lost a cover, which a client finds out. It is told that there is
/// none, and the cover comes again, but not at once.
#[tokio::test]
async fn cover_that_the_cache_has_lost_is_downloaded_again() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    let mut rig = matched(1, fakes).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    for entry in std::fs::read_dir(rig.scratch.path().join("data/cache/pictures")).unwrap() {
        std::fs::remove_file(entry.unwrap().path()).unwrap();
    }
    let art = rig.page(1).tile.image_id.unwrap();
    assert_eq!(
        rig.core.cover(art.into(), 64).await,
        Err(crate::NoCover::NotFound)
    );
    assert_eq!(rig.page(1).tile.image_id, None);
    rig.settled().await;
    assert_eq!(rig.fakes.asked_archive().len(), 2);
    rig.pass_time(HOUR + Duration::from_secs(60)).await;
    until("covered again", || rig.source(1).is_some()).await;
    assert!(is_near(rig.colour(1).await, RED));
    rig.stop().await;
}

/// The order and the rules are the listener's to change.
#[tokio::test]
async fn policy_of_the_settings_is_followed() {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    fakes.prints(1, Some(BLUE));
    fakes.has_fronts(&format!("release/{}", release_id(1)), &[("1", RED)]);
    let mut rig = matched(1, fakes).await;
    let first = r#"order = ["discogs.linked_release", "coverartarchive.release",
        "coverartarchive.release_group", "itunes.barcode", "itunes.names"]"#;
    rig.reopen(ON, first).await;
    rig.start();
    until("covered", || rig.source(1).is_some()).await;
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("discogs"));
    assert_eq!(rig.fakes.asked_archive(), [""; 0]);
    // As shipped, the other goes first, and takes its place.
    rig.reopen(ON, "").await;
    assert_eq!(rig.source(1).as_deref(), Some("discogs"));
    rig.start();
    until("covered", || {
        rig.source(1).as_deref() == Some("coverartarchive")
    })
    .await;
    rig.settled().await;
    // What a service said before counts once it is switched off.
    rig.reopen(
        Lookups {
            coverartarchive: false,
            itunes: false,
            discogs: false,
            ..ON
        },
        "",
    )
    .await;
    rig.start();
    rig.settled().await;
    assert_eq!(rig.source(1).as_deref(), Some("coverartarchive"));
    rig.stop().await;
}

/// Discogs refuses the token. It is not asked for pictures either.
#[tokio::test]
async fn refused_token_ends_the_pictures_too() {
    let fakes = Fakes::start();
    for n in 1..=2 {
        fakes.describes(n, "CD");
        fakes.prints(n, Some(BLUE));
    }
    fakes.discogs.refuse(edition(1, 1), 401, &[]);
    fakes.discogs.refuse(edition(2, 1), 401, &[]);
    let mut rig = Rig::with(
        2,
        fakes,
        Lookups {
            coverartarchive: false,
            itunes: false,
            ..ON
        },
        "",
    );
    rig.start();
    until("refused", || {
        let status = rig.call("lookups.status", json!({}));
        let services = status["services"].as_array().unwrap().clone();
        services.iter().any(|of| of["token"] == "refused")
    })
    .await;
    until("idle", || rig.status()["activity"]["state"] == "idle").await;
    assert_eq!(rig.status()["kinds"][0]["outstanding"], 0);
    assert_eq!(rig.fakes.discogs.seen().len(), 1);
    rig.stop().await;
}

impl Rig {
    /// Until when a service is left alone.
    fn resting(&self, key: &str) -> Option<u64> {
        let status = self.call("lookups.status", json!({}));
        let services = status["services"].as_array().unwrap().clone();
        let service = services.into_iter().find(|of| of["key"] == key).unwrap();
        service["resting"]["endsAtMs"].as_u64()
    }

    fn rescan(&self) {
        let sources = self.call("sources.list", json!({}));
        let scan = json!({"commandId": CommandId::from(self.core.new_id().unwrap()),
            "sourceId": sources["sources"][0]["sourceId"]});
        self.call("library.scan", scan);
    }
}

mod registration {
    use super::*;

    /// The keys of the services that are left once `off` has turned switches off.
    fn allowed(off: impl Fn(&mut Lookups)) -> Vec<&'static str> {
        sources(off).iter().map(|of| of.description().key).collect()
    }

    fn sources(off: impl Fn(&mut Lookups)) -> Vec<Arc<dyn PictureSource>> {
        let token =
            ritornel_discogs::Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();

        let mut lookups = Lookups {
            enabled: true,
            ..Lookups::default()
        };
        off(&mut lookups);
        // Nothing is sent there.
        let nowhere = Some("http://127.0.0.1:9/".to_owned());
        let run = ArtworkRun {
            coverartarchive_url: nowhere.clone(),
            itunes_url: nowhere.clone(),
            fanarttv_url: nowhere.clone(),
            theaudiodb_url: nowhere.clone(),
            wikimedia_url: nowhere,
            ..ArtworkRun::default()
        };
        let run = Run {
            lookups,
            artwork: run,
            artist_keys: Fakes::keys(),
            discogs: DiscogsRun {
                token: Some(token),
                ..Default::default()
            },
            ..Default::default()
        };
        let policies = run.artwork.policies().unwrap();
        let providers = Providers::lookups(&run, None, &policies);
        providers
            .artwork
            .map(|artwork| artwork.sources)
            .unwrap_or_default()
    }

    #[test]
    fn each_service_has_a_switch() {
        type Switch = fn(&mut Lookups) -> &mut bool;
        let switches: [(&str, Switch); 6] = [
            ("coverartarchive", |of| &mut of.coverartarchive),
            ("itunes", |of| &mut of.itunes),
            ("fanarttv", |of| &mut of.fanarttv),
            ("theaudiodb", |of| &mut of.theaudiodb),
            ("wikimedia", |of| &mut of.wikimedia),
            ("discogs", |of| &mut of.discogs),
        ];
        let all = switches.map(|(key, _)| key);
        assert_eq!(allowed(|_| ()), all);
        assert_eq!(allowed(|of| of.enabled = false), [""; 0]);
        for (off, switch) in switches {
            let left: Vec<_> = all.into_iter().filter(|key| *key != off).collect();
            assert_eq!(allowed(|of| *switch(of) = false), left);
        }
    }

    /// A key that a service does not take is refused before anything is sent.
    #[test]
    fn switch_for_names_leaves_barcodes() {
        let (artist, title) = ("Moss Arcade".to_owned(), "Low Tide".to_owned());
        let names = PictureKey::Names {
            artist: artist.clone(),
            title: title.clone(),
        };
        let barcode = PictureKey::Barcode {
            barcode: "700000000012".to_owned(),
            artist,
            title,
        };
        let taken = |by_names: bool, key| {
            let sources = sources(|of| of.itunes_names = by_names);
            sources.iter().filter(|of| of.takes(key)).count()
        };
        assert_eq!((taken(true, &names), taken(true, &barcode)), (1, 1));
        assert_eq!((taken(false, &names), taken(false, &barcode)), (0, 1));
    }
}
