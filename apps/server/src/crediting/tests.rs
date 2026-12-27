//! Fetching credits for an invented library, against a fake MusicBrainz and a
//! fake Discogs.

use std::path::Path;
use std::time::Duration;

use ritornel_contract::{CommandId, Frame, Request, RequestId, RpcError};
use ritornel_discogs::fake::FakeDiscogs;
use ritornel_discogs::{Discogs, Token};
use ritornel_engine::{Id, JobState, ScanSettings, SystemClock};
use ritornel_musicbrainz::MusicBrainz;
use ritornel_musicbrainz::fake::FakeMusicBrainz;
use ritornel_source::PictureSource;
use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::*;
use crate::config::{Lookups, MusicBrainzServer, Origins};
use crate::dispatch::corrections::services_over;
use crate::dispatch::corrections::tests::scanned_with;
use crate::dispatch::{CoreServices, LookupRun};
use crate::identifying::tests::{
    fitting_release, policy, release_id, reopened, until, write_tagged,
};
use crate::jobs::Worker;
use crate::session::Session;
use crate::testing::Scratch;

mod read;
mod state;
mod status;
mod wiring;

/// Discogs's master of the album number `n`, and its editions.
pub(crate) fn master(n: u64) -> u64 {
    70_020_000 + n
}

pub(crate) fn edition(n: u64, nth: u64) -> u64 {
    70_010_000 + n * 100 + nth
}

/// How a run reaches the services.
#[derive(Clone, Copy, PartialEq, Eq)]
enum With {
    Token,
    NoToken,
    NoLookups,
    /// With a token, and the switch of one service off.
    NoDiscogs,
    NoMusicBrainz,
}

struct Rig {
    core: Arc<Core>,
    session: Arc<Session>,
    scratch: Scratch,
    musicbrainz: FakeMusicBrainz,
    discogs: FakeDiscogs,
    running: Option<(Worker, Vec<JoinHandle<()>>)>,
    boots: u8,
}

/// The album number `n` as MusicBrainz describes it, with these links to
/// Discogs.
pub(crate) fn described(n: u32, links: &[String]) -> Value {
    let mut release = fitting_release(&release_id(n));
    release["title"] = json!(format!("Album {n}"));
    release["release-group"]["title"] = json!(format!("Album {n}"));
    let links = links.iter().map(|to| {
        json!({"type": "discogs", "target-type": "url", "attributes": [],
            "url": {"id": release_id(900), "resource": format!("https://www.discogs.com/{to}")}})
    });
    release["relations"] = links.collect();
    release
}

/// An edition of the album number `n` as Discogs describes it.
pub(crate) fn printed(n: u32, id: u64, tracks: u32) -> String {
    let artist = json!({"id": 501, "name": "Fern Depot", "anv": ""});
    let lines = (1..=tracks).map(|at| {
        json!({"position": at.to_string(), "type_": "track", "title": "A Song", "duration": ""})
    });
    json!({
        "id": id, "title": format!("Album {n}"), "artists": [artist], "extraartists": [],
        "tracklist": lines.collect::<Vec<_>>(), "formats": [{"name": "CD"}], "country": "UK",
        "year": 1987, "master_id": master(n.into()),
    })
    .to_string()
}

/// The list of a master's editions, each of its year.
pub(crate) fn versions(all: &[(u64, u32)]) -> String {
    let rows: Vec<Value> = all
        .iter()
        .map(|(id, year)| {
            json!({"id": id, "major_formats": ["Vinyl"], "country": "Japan",
                "released": year.to_string()})
        })
        .collect();
    let pagination = json!({"page": 1, "pages": 1, "per_page": 100, "items": rows.len()});
    json!({"pagination": pagination, "versions": rows}).to_string()
}

fn services(musicbrainz: &FakeMusicBrainz, discogs: &FakeDiscogs, with: With) -> CoreServices {
    let asked = MusicBrainz::on_loopback(&musicbrainz.base_url()).unwrap();
    let (catalogue, online) = services_over(asked, policy(""));
    let token = Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();
    let discogs = Discogs::new(&token, Some(&discogs.base_url())).unwrap();
    let discogs_run = DiscogsRun {
        token: (with != With::NoToken).then_some(token),
        ..DiscogsRun::default()
    };
    let discogs = Arc::new(discogs) as Arc<dyn CreditSource>;
    let lookups = Lookups {
        enabled: with != With::NoLookups,
        musicbrainz: with != With::NoMusicBrainz,
        discogs: with != With::NoDiscogs,
        ..Lookups::default()
    };
    let credits = online.credits((with != With::NoToken).then_some(discogs), lookups);
    CoreServices {
        catalogue: Some(catalogue),
        online: (lookups.enabled && lookups.musicbrainz).then_some(online),
        credits: lookups.enabled.then_some(credits),
        lookups: LookupRun::new(
            lookups,
            &MusicBrainzServer::default(),
            &discogs_run,
            &crate::ArtistKeys::default(),
            &Origins::default(),
        ),
        policy: Some(policy("")),
        ..CoreServices::default()
    }
}

impl Rig {
    /// This many albums, each tagged with its release and linked to the first
    /// of its three editions.
    fn new(albums: u32, with: With) -> Self {
        let musicbrainz = FakeMusicBrainz::start();
        let discogs = FakeDiscogs::start();
        let scratch = Scratch::new();
        for n in 1..=albums {
            let folder = scratch.path().join("music");
            write_tagged(&folder, &format!("Album {n}"), &release_id(n));
            let first = edition(n.into(), 1);
            let release = described(n, &[format!("release/{first}")]);
            musicbrainz.release(&release_id(n), &release);
            let all: Vec<u64> = (1..=3).map(|nth| edition(n.into(), nth)).collect();
            for id in &all {
                discogs.release(*id, &printed(n, *id, 3));
            }
            let listed: Vec<(u64, u32)> = all.into_iter().zip(1987..).collect();
            discogs.versions(master(n.into()), 1, &versions(&listed));
        }
        let services = services(&musicbrainz, &discogs, with);
        let (core, scratch, session) = scanned_with(scratch, services, Arc::new(SystemClock));
        Self {
            core,
            session,
            scratch,
            musicbrainz,
            discogs,
            running: None,
            boots: 0,
        }
    }

    /// Runs the worker and both tasks, as a server does.
    fn start(&mut self) {
        self.boots += 1;
        let boot = Id::from_bytes([self.boots; 16]);
        self.core
            .with_stores(|stores| stores.server().requeue_jobs_of_other_runs(boot).unwrap());
        let worker = Worker::start(Arc::clone(&self.core), boot, ScanSettings::default());
        let identifying = crate::identifying::run(Arc::clone(&self.core), policy(""));
        let tasks = vec![
            tokio::spawn(identifying),
            tokio::spawn(run(Arc::clone(&self.core))),
            tokio::spawn(crate::lookup_hints::run(Arc::clone(&self.core))),
        ];
        self.running = Some((worker.unwrap(), tasks));
    }

    fn started(albums: u32, with: With) -> Self {
        let mut rig = Self::new(albums, with);
        rig.start();
        rig
    }

    /// Ends the run where it is, with nothing written about it, as a crash
    /// does, and opens the databases again.
    async fn crash(&mut self, with: With) {
        if let Some((worker, tasks)) = self.running.take() {
            for task in tasks {
                task.abort();
                let _ = task.await;
            }
            self.core.wait_in_flight().await;
            worker.stop();
        }
        let services = services(&self.musicbrainz, &self.discogs, with);
        (self.core, self.session) = reopened(&self.core, &self.scratch, services);
    }

    async fn restart(&mut self, with: With) {
        self.crash(with).await;
        self.start();
    }

    async fn stop(mut self) {
        self.halt().await;
    }

    /// Stops it in order, and leaves its databases open.
    async fn halt(&mut self) {
        self.core.begin_shutdown();
        let (worker, tasks) = self.running.take().unwrap();
        for task in tasks {
            task.await.unwrap();
        }
        tokio::task::spawn_blocking(move || worker.stop())
            .await
            .unwrap();
    }

    /// The jobs that fetched credits, the last first.
    fn jobs(&self) -> Vec<Job> {
        let jobs = self
            .core
            .with_stores(|stores| stores.server().jobs(100).unwrap());
        let mut jobs = jobs.unwrap();
        jobs.retain(|job| job.kind == JOB);
        jobs
    }

    fn read(&self) -> Credited {
        let read = self
            .core
            .with_library(|_, library| library.credited().unwrap());
        read.unwrap()
    }

    /// Waits until every album is matched, and nothing of theirs is left to be
    /// asked now.
    async fn settled(&self, albums: usize) {
        until("fetched all that there is", || {
            // Each looked at once the one before holds, as they come about in
            // this order.
            if self.read().albums.len() != albums {
                return false;
            }
            let left = self
                .core
                .with_library(|_, library| left(&self.core, library).unwrap().0);
            left.unwrap().now.is_empty() && self.jobs().iter().all(|job| job.state.ended())
        })
        .await;
    }

    /// The editions that the credits of the album number `n` are taken from.
    fn editions(&self, n: u32) -> Option<Vec<u64>> {
        let albums = self.read().albums;
        let album = albums.iter().find(|album| album.to.value == release_id(n));
        let editions = &album?.choices.get("discogs")?.documents;
        let ids = editions.iter().map(|id| id.value.parse().unwrap());
        Some(ids.collect())
    }

    /// Which of them is said to be the one that MusicBrainz links to.
    fn linked_edition(&self) -> Option<u64> {
        let mut choices = self.read().albums.remove(0).choices;
        let linked = choices.remove("discogs")?.linked?;
        Some(linked.value.parse().unwrap())
    }

    /// Where the covers are that Discogs offers for the first album.
    fn covers(&self) -> Vec<String> {
        let linked = self.linked_edition();
        let stored = linked.and_then(|id| self.stored("discogs:release", id)?);
        let token = Token::find(|_| Some("SENTINEL".to_owned()), Path::new("")).unwrap();
        let discogs = Discogs::new(&token, Some(&self.discogs.base_url())).unwrap();
        let offers = stored.iter().flat_map(|of| discogs.offers_in(of));
        offers.map(|offer| offer.address).collect()
    }

    /// What the document about this holds, if there is one.
    fn stored(&self, scheme: &str, value: impl ToString) -> Option<Option<ReleaseCredits>> {
        let of = subject_of(scheme, value);
        let read = self
            .core
            .with_library(|_, library| library.credit_document(&of).unwrap());
        read.unwrap().map(|document| credits_in(&document))
    }

    /// The releases that MusicBrainz was asked about, in order.
    fn asked(&self) -> Vec<String> {
        let seen = self.musicbrainz.seen().into_iter();
        let paths = seen.map(|seen| seen.path.trim_start_matches("/ws/2/release/").to_owned());
        paths
            .map(|path| path.split('?').next().unwrap().to_owned())
            .collect()
    }

    /// The paths that Discogs was asked for, in order.
    fn asked_discogs(&self) -> Vec<String> {
        let seen = self.discogs.seen().into_iter();
        seen.map(|seen| seen.path.split('?').next().unwrap().to_owned())
            .collect()
    }

    fn tamper(&self, sql: &str) {
        let library = self.scratch.path().join("data/library.db");
        let db = rusqlite::Connection::open(library).unwrap();
        db.execute_batch(sql).unwrap();
    }

    /// As if the reader of a service's replies had been another when they were
    /// read, and the editions chosen.
    fn old_reader(&self, service: &str) {
        self.tamper(&format!(
            "UPDATE credit_document SET reader_version = 1, asked_version = 1
             WHERE scheme LIKE '{service}:%';
             UPDATE credit_album SET basis = 'an older reader'"
        ));
    }

    fn call(&self, method: &str, params: Value) -> Value {
        let request = Frame::Request(Request {
            id: RequestId::Number(1),
            method: method.to_owned(),
            params: Some(params),
        });
        let Some(Frame::Response(response)) = self.core.dispatch(&self.session, request) else {
            panic!("a request gets a response");
        };
        response.outcome.unwrap()
    }

    /// Lets this much time pass for a task that has nothing to do.
    async fn pass_time(&self, time: Duration) {
        let looked = self.core.in_flight_rx();
        until("rested", || *looked.borrow() == 0).await;
        tokio::time::pause();
        // sleep: on the paused clock, which passes only once the tasks wait
        // for their next turn.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::advance(time).await;
        // sleep: the same, so that what the time has woken has started its
        // job, or has none to start.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::resume();
    }
}

/// What a service is asked about, by a scheme of its own.
fn subject_of(scheme: &str, value: impl ToString) -> Subject {
    let (source, _) = scheme.split_once(':').unwrap();
    Subject {
        source: source.to_owned(),
        id: Identifier {
            scheme: scheme.to_owned(),
            value: value.to_string(),
        },
    }
}

fn release(id: u64) -> String {
    format!("/releases/{id}")
}

fn list(n: u64) -> String {
    format!("/masters/{}/versions", master(n))
}

const HOUR: Duration = Duration::from_secs(60 * 60);

#[tokio::test]
async fn album_has_its_release_and_then_its_editions() {
    let rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    // The reply that the album was identified by is asked for once.
    assert_eq!(rig.asked(), [release_id(1)]);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    assert_eq!(
        rig.asked_discogs(),
        [release(first), list(1), release(second), release(third)]
    );
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    let kept = rig.stored("musicbrainz:release", release_id(1));
    assert_eq!(kept.unwrap().unwrap().title, "Album 1");
    for id in [first, second, third] {
        let kept = rig.stored("discogs:release", id).unwrap().unwrap();
        assert_eq!(kept.edition.value, id.to_string());
    }
    for job in rig.jobs() {
        assert_eq!(job.state, JobState::Succeeded, "{job:?}");
        assert_eq!(job.total, Some(job.done));
    }
    rig.stop().await;
}

/// All that is stored counts, so a run asks for what the one before did not
/// get to.
#[tokio::test]
async fn restart_goes_on_where_it_stopped() {
    let mut rig = Rig::new(1, With::Token);
    let _held = rig.discogs.hold(edition(1, 2));
    rig.start();
    until("asked for the second", || rig.asked_discogs().len() == 3).await;
    // There is no choice before all of it is in.
    assert_eq!(rig.editions(1), None);
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    let asked = [
        release(first),
        list(1),
        release(second),
        // The list is not kept, and nothing else is asked for twice.
        list(1),
        release(second),
        release(third),
    ];
    assert_eq!(rig.asked_discogs(), asked);
    assert_eq!(rig.asked(), [release_id(1)]);
    rig.stop().await;
}

/// The linked edition is stored before the others are chosen.
#[tokio::test]
async fn restart_before_the_choice_keeps_the_linked_edition() {
    let mut rig = Rig::new(1, With::Token);
    rig.discogs.refuse_versions_once(master(1), 1, 400, &[]);
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), None);
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let asked = rig.asked_discogs();
    assert_eq!(asked[..3], [release(edition(1, 1)), list(1), list(1)]);
    assert_eq!(asked.len(), 5);
    rig.stop().await;
}

/// The newest album comes first of those played alike, and no edition is asked
/// for while a release is left.
#[tokio::test]
async fn every_release_is_asked_for_before_any_edition() {
    let mut rig = Rig::started(3, With::NoToken);
    rig.settled(3).await;
    let newest: Vec<String> = rig
        .read()
        .albums
        .into_iter()
        .map(|album| album.to.value)
        .collect();
    rig.crash(With::Token).await;
    rig.tamper("DELETE FROM credit_document");
    let held = rig.musicbrainz.hold(&newest[2]);
    rig.start();
    until("asked for the last", || rig.asked().len() == 6).await;
    assert_eq!(rig.asked()[3..], newest);
    assert_eq!(rig.asked_discogs(), [""; 0]);
    drop(held);
    rig.settled(3).await;
    let first_asked: Vec<String> = rig.asked_discogs().into_iter().step_by(4).collect();
    let linked = newest.iter().map(|id| {
        let n: u64 = id.rsplit('-').next().unwrap().parse().unwrap();
        release(edition(n, 1))
    });
    assert_eq!(first_asked, linked.collect::<Vec<_>>());
    rig.stop().await;
}

/// Has the only album matched to this release of MusicBrainz, as a listener does.
async fn look_up(rig: &Rig, command: u8, to: &str) {
    try_look_up(rig, command, to).await.unwrap();
}

async fn try_look_up(rig: &Rig, command: u8, to: &str) -> Result<Value, RpcError> {
    let row = rig.call("identification.list", json!({}))["identifications"][0].clone();
    let params = json!({
        "commandId": CommandId::from(Id::from_bytes([command; 16])),
        "releaseId": row["releaseId"], "seen": row["seen"], "mode": "look_up",
        "named": {"scheme": "musicbrainz:release", "value": to},
    });
    let request = Request {
        id: RequestId::Number(1),
        method: "identification.choose".to_owned(),
        params: Some(params),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let answer = Core::dispatch_request_async(core, session, request).await;
    let Frame::Response(response) = answer else {
        panic!("a request gets a response");
    };
    response.outcome
}

/// What a listener named was looked up, and is not asked for again.
#[tokio::test]
async fn release_that_was_chosen_by_hand_is_asked_for_once() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    let other = release_id(60);
    let mut named = described(1, &[]);
    named["id"] = json!(other);
    rig.musicbrainz.release(&other, &named);
    look_up(&rig, 0x91, &other).await;
    until("has the other", || {
        let album = rig.read().albums.pop().unwrap();
        album.to.value == other && rig.stored("musicbrainz:release", &album.to.value).is_some()
    })
    .await;
    rig.settled(1).await;
    assert_eq!(rig.asked(), [release_id(1), other]);
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked().len(), 2);
    rig.stop().await;
}

#[tokio::test]
async fn token_that_comes_later_adds_the_editions() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 0));
    assert_eq!(rig.editions(1), None);
    assert!(rig.stored("musicbrainz:release", release_id(1)).is_some());
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 4));
    rig.stop().await;
}

#[tokio::test]
async fn nothing_is_asked_with_lookups_off() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    rig.restart(With::NoLookups).await;
    rig.core.crediting().wake();
    rig.pass_time(HOUR).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 0));
    // What is there stays.
    assert!(rig.stored("musicbrainz:release", release_id(1)).is_some());
    rig.stop().await;
}

/// What a switch turns off is not asked, with a token or without. The other
/// service goes on, and what is stored stays.
#[tokio::test]
async fn service_that_is_switched_off_is_not_asked() {
    let mut rig = Rig::started(1, With::NoDiscogs);
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 0));
    assert_eq!(rig.editions(1), None);
    // Discogs is asked by what MusicBrainz said when it was on.
    rig.restart(With::NoMusicBrainz).await;
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 4));
    assert!(rig.editions(1).is_some());
    // Nothing is chosen again for a switch.
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 4));

    // An older word of MusicBrainz's is good enough while it is off, and is
    // asked for again once it is on.
    rig.old_reader("musicbrainz");
    rig.old_reader("discogs");
    rig.restart(With::NoMusicBrainz).await;
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (1, 8));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (2, 9));
    // Without a word of it there is nothing to go by.
    rig.crash(With::NoMusicBrainz).await;
    rig.tamper("DELETE FROM credit_document; DELETE FROM credit_album");
    rig.start();
    rig.settled(1).await;
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (2, 9));
    rig.stop().await;
}

/// A match may be an album of which no release is known. Neither service is
/// asked about that.
#[tokio::test]
async fn album_without_an_edition_has_nothing_to_ask() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    rig.crash(With::Token).await;
    only_an_album(&rig);
    let asked = rig.asked().len();
    rig.start();
    rig.settled(1).await;
    let to = rig.read().albums.remove(0).to;
    assert_eq!((&*to.scheme, &*to.value), ("discogs:master", "70020001"));
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (asked, 0));
    rig.stop().await;
}

/// Makes the only match one with an album that is known by its master alone.
fn only_an_album(rig: &Rig) {
    rig.tamper(
        "UPDATE release_identification
         SET edition_scheme = NULL, edition_value = NULL, album_scheme = 'discogs:master',
             album_value = '70020001'",
    );
}

/// An album without a link has nothing to choose from.
#[tokio::test]
async fn album_without_a_link_has_no_editions() {
    let mut rig = Rig::new(1, With::Token);
    rig.musicbrainz.release(&release_id(1), &described(1, &[]));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(Vec::new()));
    assert_eq!(rig.asked_discogs(), [""; 0]);
    rig.stop().await;
}

/// The album number 1, linked to `link` at Discogs, where its first edition has a
/// picture.
fn with_a_picture(link: String) -> Rig {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    let mut release: Value = serde_json::from_str(&printed(1, first, 3)).unwrap();
    release["images"] = json!([{"type": "primary", "uri": "https://i.discogs.com/front.jpeg",
        "width": 600, "height": 590}]);
    rig.discogs.release(first, &release.to_string());
    rig.musicbrainz
        .release(&release_id(1), &described(1, &[link]));
    rig.start();
    rig
}

/// Credits have stored what covers go by.
#[tokio::test]
async fn cover_of_the_linked_edition_takes_no_request() {
    let rig = with_a_picture(format!("release/{}", edition(1, 1)));
    rig.settled(1).await;
    let asked = rig.asked_discogs().len();
    assert_eq!(rig.covers(), ["https://i.discogs.com/front.jpeg"]);
    assert_eq!(rig.asked_discogs().len(), asked);
    rig.stop().await;
}

/// The same edition is chosen, but from the list of the master.
#[tokio::test]
async fn album_with_only_a_link_to_a_master_has_no_cover() {
    let rig = with_a_picture(format!("master/{}", master(1)));
    rig.settled(1).await;
    assert!(rig.editions(1).unwrap().contains(&edition(1, 1)));
    assert_eq!(rig.covers(), [""; 0]);
    rig.stop().await;
}

/// A link may be to another version of the album. Its own album is the one
/// that MusicBrainz links to then.
#[tokio::test]
async fn linked_edition_that_is_no_match_is_not_used() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.release(first, &printed(1, first, 4));
    let links = [format!("release/{first}"), format!("master/{}", master(1))];
    rig.musicbrainz
        .release(&release_id(1), &described(1, &links));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![edition(1, 2), edition(1, 3)]));
    rig.stop().await;
}

#[tokio::test]
async fn album_has_no_more_than_eight_editions() {
    let mut rig = Rig::new(1, With::Token);
    let all: Vec<(u64, u32)> = (1..=12).map(|nth| (edition(1, nth), 1987)).collect();
    rig.discogs.versions(master(1), 1, &versions(&all));
    rig.start();
    rig.settled(1).await;
    let first_eight: Vec<u64> = (1..=8).map(|nth| edition(1, nth)).collect();
    assert_eq!(rig.editions(1), Some(first_eight));
    assert_eq!(rig.asked_discogs().len(), 9);
    // One that Discogs does not have is an answer too.
    assert_eq!(rig.stored("discogs:release", edition(1, 8)), Some(None));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 9);
    rig.stop().await;
}

/// A failure is no answer: nothing is stored for it, the job says what it was
/// of, and it is asked again an hour later.
#[tokio::test]
async fn failure_is_tried_again_after_an_hour() {
    let mut rig = Rig::new(2, With::Token);
    let second = edition(1, 2);
    rig.discogs.refuse(second, 400, &[]);
    rig.start();
    rig.settled(2).await;
    assert_eq!(rig.stored("discogs:release", second), None);
    assert!(rig.stored("discogs:release", edition(2, 3)).is_some());
    let failed = |rig: &Rig| {
        let jobs = rig.jobs();
        jobs.iter().filter(|job| job.failed > 0).count()
    };
    assert_eq!(failed(&rig), 1);
    let job = rig.jobs().into_iter().find(|job| job.failed > 0).unwrap();
    let listed = rig.call(
        "jobs.get",
        json!({"jobId": ritornel_contract::JobId::from(job.public_id)}),
    );
    let detail = listed["failedItems"][0]["detail"].as_str().unwrap();
    assert_eq!(detail, "Album 1: Discogs will not take this request (400)");
    let asked = rig.asked_discogs().len();
    rig.core.crediting().wake();
    rig.pass_time(HOUR / 2).await;
    assert_eq!(rig.asked_discogs().len(), asked);

    rig.discogs.release(second, &printed(1, second, 3));
    rig.pass_time(HOUR / 2).await;
    until("asked again", || {
        rig.stored("discogs:release", second).is_some()
    })
    .await;
    rig.settled(2).await;
    // Only for what failed and what came after it, by a list of now.
    assert_eq!(
        rig.asked_discogs()[asked..],
        [list(1), release(second), release(edition(1, 3))]
    );
    rig.stop().await;
}

/// The token is wrong for every album, so it is not sent again.
#[tokio::test]
async fn refused_token_ends_what_is_asked_with_it() {
    for status in [401, 403] {
        refused_with(status).await;
    }
}

async fn refused_with(status: u16) {
    let mut rig = Rig::new(3, With::Token);
    for n in 1..=3 {
        rig.discogs.refuse(edition(n, 1), status, &[]);
    }
    rig.start();
    rig.settled(3).await;
    let failed: Vec<String> = rig
        .jobs()
        .into_iter()
        .filter(|job| job.state == JobState::Failed)
        .map(|job| job.error.unwrap())
        .collect();
    let why = format!(
        "Discogs refuses who is asking ({status}): its token is not used again until the server \
         restarts"
    );
    assert_eq!(failed, [why]);
    rig.core.crediting().wake();
    rig.pass_time(2 * HOUR).await;
    rig.settled(3).await;
    assert_eq!(rig.asked_discogs().len(), 1);
    // MusicBrainz stands.
    for n in 1..=3 {
        assert!(rig.stored("musicbrainz:release", release_id(n)).is_some());
    }
    // The token is in the header and nowhere else: not in the raw files, nor in
    // what is stored compressed.
    assert_eq!(
        rig.discogs.seen()[0].authorization,
        "Discogs token=SENTINEL"
    );
    let has_token = |bytes: &[u8]| bytes.windows(8).any(|part| part == b"SENTINEL");
    let documents = rig.read().documents.into_keys();
    for of in documents {
        let read = rig
            .core
            .with_library(|_, library| library.credit_document(&of).unwrap());
        let Said::Found(body) = read.flatten().unwrap().said else {
            panic!("{of:?}");
        };
        assert!(!has_token(body.as_bytes()), "{of:?}");
    }
    rig.tamper("PRAGMA wal_checkpoint(TRUNCATE)");
    for file in ["library.db", "server.db"] {
        let bytes = std::fs::read(rig.scratch.path().join("data").join(file)).unwrap();
        assert!(!has_token(&bytes), "{file}");
    }
    rig.stop().await;
}

/// A service that answers nothing is left alone for an hour, and the albums
/// that it was not asked about come first then.
#[tokio::test]
async fn service_that_is_down_is_left_alone() {
    let mut rig = Rig::new(7, With::Token);
    for n in 1..=7 {
        rig.discogs.refuse(edition(n, 1), 400, &[]);
    }
    rig.start();
    rig.settled(7).await;
    let asked = rig.asked_discogs();
    assert_eq!(asked.len(), 5, "{asked:?}");
    let failed = rig
        .jobs()
        .into_iter()
        .find(|job| job.state == JobState::Failed);
    let error = failed.unwrap().error.unwrap();
    assert_eq!(error, "Discogs will not take this request (400)");
    rig.pass_time(HOUR).await;
    until("asked again", || rig.asked_discogs().len() > asked.len()).await;
    let next = &rig.asked_discogs()[asked.len()];
    assert!(!asked.contains(next), "{next}");
    rig.stop().await;
}

/// The one asked for became another, and is not asked for again.
#[tokio::test]
async fn release_that_was_merged_is_kept_by_both_ids() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    rig.tamper("DELETE FROM credit_document");
    let mut became = described(1, &[]);
    became["id"] = json!(release_id(50));
    rig.musicbrainz.release(&release_id(50), &became);
    rig.musicbrainz.merge(&release_id(1), &release_id(50));
    rig.restart(With::NoToken).await;
    rig.settled(1).await;
    let of = |id| {
        rig.stored("musicbrainz:release", release_id(id))
            .unwrap()
            .unwrap()
    };
    assert_eq!(of(1), of(50));
    assert_eq!(of(1).edition.value, release_id(50));
    let asked = rig.asked().len();
    rig.restart(With::NoToken).await;
    rig.settled(1).await;
    assert_eq!(rig.asked().len(), asked);
    rig.stop().await;
}

/// So it is with an edition, be it the linked one or another.
#[tokio::test]
async fn edition_that_was_merged_is_asked_for_once() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    let [first_now, second_now] = [51, 52].map(|nth| edition(1, nth));
    rig.discogs.release(first, &printed(1, first_now, 3));
    rig.discogs.release(second, &printed(1, second_now, 3));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    for (old, now) in [(first, first_now), (second, second_now)] {
        let of = |id| rig.stored("discogs:release", id).unwrap().unwrap();
        assert_eq!((of(old), of(now)), (of(now), of(old)));
        assert_eq!(of(old).edition.value, now.to_string());
    }
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 4);
    rig.stop().await;
}

/// Only the service whose replies are read otherwise is asked about releases
/// again. The editions are chosen again under either.
#[tokio::test]
async fn new_reader_has_its_documents_fetched_again() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    let editions = rig.editions(1);
    let (asked, printed) = (rig.asked().len(), rig.asked_discogs().len());
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked().len(), asked);
    let [first, second, third] = [1, 2, 3].map(|nth| release(edition(1, nth)));
    assert_eq!(
        rig.asked_discogs()[printed..],
        [first, list(1), second, third]
    );
    rig.old_reader("musicbrainz");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked().len(), asked + 1);
    assert_eq!(rig.asked_discogs()[printed + 4..], [list(1)]);
    assert_eq!(rig.editions(1), editions);
    rig.stop().await;
}

#[tokio::test]
async fn job_that_is_cancelled_waits_for_the_hour() {
    let mut rig = Rig::new(1, With::Token);
    let held = rig.discogs.hold(edition(1, 1));
    rig.start();
    until("asked", || !rig.asked_discogs().is_empty()).await;
    let command = CommandId::from(Id::from_bytes([0xee; 16]));
    let job = ritornel_contract::JobId::from(rig.jobs()[0].public_id);
    rig.call("jobs.cancel", json!({"commandId": command, "jobId": job}));
    until("cancelled", || rig.jobs()[0].state == JobState::Canceled).await;
    drop(held);
    rig.core.crediting().wake();
    rig.pass_time(HOUR / 2).await;
    assert_eq!(rig.asked_discogs().len(), 1);
    rig.pass_time(HOUR / 2).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 5);
    rig.stop().await;
}

#[tokio::test]
async fn stop_leaves_the_job_for_the_next_run() {
    let mut rig = Rig::new(1, With::Token);
    let _held = rig.discogs.hold(edition(1, 1));
    rig.start();
    until("asked", || !rig.asked_discogs().is_empty()).await;
    let jobs = rig
        .core
        .with_stores(|stores| stores.server_handle())
        .unwrap();
    rig.stop().await;
    let jobs = jobs.jobs(100).unwrap();
    let left = jobs
        .iter()
        .find(|job| job.kind == JOB && !job.state.ended());
    assert_eq!(left.unwrap().state, JobState::Running);
}

/// A page of JSON that is nothing a release could be read from.
const UNREADABLE: &str = r#"{"message": "SENTINEL"}"#;

/// Whether all of the first album's editions are in, with nothing to be asked
/// later either.
fn is_complete(rig: &Rig) -> bool {
    let left = rig
        .core
        .with_library(|_, library| left(&rig.core, library).unwrap().0);
    let left = left.unwrap();
    rig.editions(1).is_some() && left.now.is_empty() && left.again.is_none()
}

/// The outcome that is stored about this, if any is.
fn outcome(rig: &Rig, scheme: &str, value: impl ToString) -> Option<String> {
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    let mut found = db
        .prepare("SELECT outcome FROM credit_document WHERE scheme = ?1 AND value = ?2")
        .unwrap();
    let mut found = found
        .query_map([scheme, &value.to_string()], |row| row.get(0))
        .unwrap();
    found.next().map(Result::unwrap)
}

fn is_unread(rig: &Rig, scheme: &str, value: impl ToString) -> bool {
    outcome(rig, scheme, value).as_deref() == Some("unreadable")
}

/// What came and cannot be read is in, and is not asked for again by the same
/// reader. The job names it.
#[tokio::test]
async fn edition_that_cannot_be_read_is_in() {
    let mut rig = Rig::new(1, With::Token);
    let second = edition(1, 2);
    rig.discogs.release(second, UNREADABLE);
    rig.start();
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert!(is_unread(&rig, "discogs:release", second));
    assert!(rig.stored("discogs:release", edition(1, 3)).is_some());
    let job = rig.jobs().into_iter().find(|job| job.failed > 0).unwrap();
    assert_eq!((job.state, job.failed), (JobState::Succeeded, 1));
    let id = ritornel_contract::JobId::from(job.public_id);
    let listed = rig.call("jobs.get", json!({ "jobId": id }));
    let detail = listed["failedItems"][0]["detail"].as_str().unwrap();
    let expected = format!(
        "Album 1: Discogs's release reply is not as expected: line 1, column 23 \
         (discogs:release {second})"
    );
    assert_eq!(detail, expected);
    let asked = rig.asked_discogs().len();
    rig.core.crediting().wake();
    rig.pass_time(2 * HOUR).await;
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), asked);

    rig.discogs.release(second, &printed(1, second, 3));
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert!(is_complete(&rig));
    let read = rig.stored("discogs:release", second).unwrap().unwrap();
    assert_eq!(read.title, "Album 1");
    rig.stop().await;
}

/// Nothing tells whether it is an edition of the album, until another reader
/// can.
#[tokio::test]
async fn link_that_cannot_be_read_is_tested_by_the_next_reader() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.release(first, UNREADABLE);
    rig.start();
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert_eq!(rig.editions(1), Some(Vec::new()));
    rig.discogs.release(first, &printed(1, first, 3));
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let all = [1, 2, 3].map(|nth| edition(1, nth)).to_vec();
    assert_eq!(rig.editions(1), Some(all));
    rig.stop().await;
}

/// The same reader has nothing new to say of it, also when the choice is made
/// again for another edition that failed.
#[tokio::test]
async fn unreadable_link_is_not_asked_for_again() {
    let mut rig = Rig::new(1, With::Token);
    let [first, third] = [1, 3].map(|nth| edition(1, nth));
    let links = [format!("release/{first}"), format!("master/{}", master(1))];
    rig.musicbrainz
        .release(&release_id(1), &described(1, &links));
    rig.discogs.release(first, UNREADABLE);
    rig.discogs.refuse(third, 400, &[]);
    rig.start();
    rig.settled(1).await;
    assert!(!is_complete(&rig));
    let asked = rig.asked_discogs().len();
    rig.discogs.release(third, &printed(1, third, 3));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert_eq!(rig.asked_discogs()[asked..], [list(1), release(third)]);
    rig.stop().await;
}

/// The linked edition is all that there is then.
#[tokio::test]
async fn list_that_cannot_be_read_keeps_no_album_waiting() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.versions(master(1), 1, UNREADABLE);
    rig.start();
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert!(is_unread(&rig, "discogs:master", master(1)));
    assert!(rig.stored("discogs:release", first).unwrap().is_some());
    let asked = rig.asked_discogs();
    assert_eq!(asked, [release(first), list(1)]);
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 2);

    let listed = [(first, 1987), (edition(1, 2), 1988)];
    rig.discogs.versions(master(1), 1, &versions(&listed));
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, edition(1, 2)]));
    rig.stop().await;
}

/// The release itself names the editions, so there are none before it is read.
#[tokio::test]
async fn release_that_cannot_be_read_is_asked_for_by_the_next_reader() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    rig.tamper("DELETE FROM credit_document");
    rig.musicbrainz
        .release(&release_id(1), &json!({"title": ""}));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert!(is_unread(&rig, "musicbrainz:release", release_id(1)));
    assert_eq!(rig.editions(1), None);
    assert_eq!(rig.asked_discogs(), [""; 0]);
    let asked = rig.asked().len();
    rig.pass_time(2 * HOUR).await;
    rig.settled(1).await;
    assert_eq!(rig.asked().len(), asked);

    let first = format!("release/{}", edition(1, 1));
    rig.musicbrainz
        .release(&release_id(1), &described(1, &[first]));
    rig.old_reader("musicbrainz");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1).unwrap().len(), 3);
    rig.stop().await;
}

/// A service that is out of order is no reason to give an edition up.
#[tokio::test]
async fn temporary_failure_leaves_the_editions_open() {
    for status in [429, 500, 503] {
        let mut rig = Rig::new(1, With::Token);
        let second = edition(1, 2);
        rig.discogs.refuse(second, status, &[]);
        rig.start();
        rig.settled(1).await;
        assert!(!is_complete(&rig), "{status}");
        assert_eq!(rig.stored("discogs:release", second), None, "{status}");
        rig.discogs.release(second, &printed(1, second, 3));
        rig.pass_time(HOUR).await;
        until("complete", || is_complete(&rig)).await;
        rig.settled(1).await;
        rig.stop().await;
    }
}

/// One whose every reply is odd may be out of order too, so it is left alone
/// after five.
#[tokio::test]
async fn service_that_gives_nothing_readable_is_left_alone() {
    let mut rig = Rig::new(7, With::Token);
    for n in 1..=7 {
        rig.discogs.release(edition(n, 1), UNREADABLE);
    }
    rig.start();
    rig.settled(7).await;
    assert_eq!(rig.asked_discogs().len(), 5);
    let is_marked = |n: &u32| is_unread(&rig, "discogs:release", edition((*n).into(), 1));
    assert_eq!((1..=7).filter(is_marked).count(), 5);
    let failed = |job: &Job| job.state == JobState::Failed;
    assert_eq!(rig.jobs().iter().filter(|job| failed(job)).count(), 1);
    rig.stop().await;
}

/// Store a fresh reply through the credit worker, without sending a credits event.
#[cfg(all(feature = "artist-pictures", feature = "itunes"))]
pub(crate) async fn store_release(core: &Arc<Core>, reply: Value) {
    let services = core.services.credits.clone().unwrap();
    let release = ritornel_musicbrainz::read_release(&reply.to_string()).unwrap();
    let id = identifier(&release.edition);
    let source = services
        .sources
        .iter()
        .find(|source| source.takes(&release.edition))
        .unwrap();
    let docs = documents(
        "musicbrainz",
        source.credit_description(),
        &id,
        Some(&release),
    );
    Pass::new(core, None, services).store(docs).await.unwrap();
}
