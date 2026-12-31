//! Which albums are identified first, as nobody is asked for a cover before that.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::SyncSender;

use ritornel_engine::credit_sources::{Said, store};

use super::*;
use crate::identifying;
use crate::identifying::tests::reopened_by;
use crate::reconciler::note_answer;

/// Album 1 has a cover, 2 has one that was found, 3 has one hidden, 4 has none and 5 has a
/// small one. They were played in that order, 1 the most.
fn five() -> Rig {
    let fakes = Fakes::start();
    for n in 1..=5 {
        fakes.describes(n, "CD");
    }
    let rig = Rig::over(fakes, ON, "", |music| {
        for n in 1..=5 {
            write_tagged(music, &format!("Album {n}"), &release_id(n));
        }
        for (n, side) in [(1, 300), (5, 200)] {
            let cover = music.join(format!("Album {n}/cover.png"));
            std::fs::write(cover, png_of(RED, (side, side))).unwrap();
        }
    });
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    db.execute_batch(
        "UPDATE release SET plays = 10 - CAST(substr(display_title, 7) AS INTEGER);
         INSERT INTO artwork_display
           (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
            edition_unsure, shown_at_ms, rev)
         SELECT 'album_cover', id, id, display_title = 'Album 3',
           iif(display_title = 'Album 2', (SELECT min(id) FROM image), NULL),
           iif(display_title = 'Album 2', 'tin', NULL),
           iif(display_title = 'Album 2', 'tin', NULL), 0, 0, 1
         FROM release WHERE display_title IN ('Album 2', 'Album 3')",
    )
    .unwrap();
    rig
}

impl Rig {
    /// The albums whose release MusicBrainz was asked about, in order.
    fn identified(&self) -> Vec<u32> {
        let seen = self.fakes.musicbrainz.seen().into_iter();
        let number = |path: &str| (1..=5).find(|n| path.contains(&release_id(*n)));
        seen.filter_map(|seen| number(&seen.path)).collect()
    }

    async fn identifies(&mut self, order: [u32; 5]) {
        self.start();
        self.settled().await;
        assert_eq!(self.identified(), order);
        self.stop().await;
    }
}

/// Each is asked about once, whatever the order.
#[tokio::test]
async fn album_without_a_cover_goes_first() {
    five().identifies([4, 5, 1, 2, 3]).await;
}

#[tokio::test]
async fn album_in_focus_goes_before_one_without_a_cover() {
    let mut rig = five();
    rig.focus(2);
    rig.identifies([2, 4, 5, 1, 3]).await;
}

/// What failed waits for all that did not, and then the longest wait ends first.
#[tokio::test]
async fn failed_album_without_a_cover_holds_up_no_other() {
    let mut rig = five();
    identifying::plan(&rig.core, &policy("")).unwrap();
    // Nothing runs yet that `pass_time` could wait for.
    tokio::time::pause();
    for n in [1, 4] {
        let release = rig.page(n).release_id;
        let left = |library: &LibraryStore| identifying::left(&rig.core, library).unwrap();
        let left = rig.core.with_library(|_, library| left(library));
        let need = left.flatten().unwrap().remove(&release.into()).unwrap();
        let attempts = &rig.core.reconciler().attempts;
        attempts.failed(&rig.core, &need, "bad".to_owned()).await;
        tokio::time::advance(Duration::from_secs(60)).await;
    }
    tokio::time::advance(RETRY_AFTER).await;
    tokio::time::resume();
    rig.identifies([5, 2, 3, 1, 4]).await;
}

/// One album is looked up, and then its cover, with nothing running beside it.
#[tokio::test]
async fn cover_shows_before_albums_that_have_one_are_identified() {
    let rig = five();
    let front = format!("release/{}", release_id(4));
    rig.fakes.has_fronts(&front, &[("4", GREEN)]);
    let ready = identifying::plan(&rig.core, &policy("")).unwrap().ready;
    let Some(Task::Identify(first)) = ready.into_values().flatten().next() else {
        panic!("nothing is left to identify");
    };
    identifying::carry(&rig.core, *first).await.unwrap();
    identifying::store_decided(&rig.core).await.unwrap();
    while let Some(Task::Picture(search)) = rig.plan().ready.into_values().flatten().next() {
        carry(&rig.core, *search).await.unwrap();
    }
    assert_eq!(rig.source(4).as_deref(), Some("coverartarchive"));
    assert_eq!(rig.identified(), [4]);
}

/// Album 1, matched, and what is planned for it at iTunes alone, which has nothing.
async fn planned_at_itunes(policy: &str) -> (Rig, Search) {
    let fakes = Fakes::start();
    fakes.describes(1, "CD");
    let mut rig = matched(1, fakes).await;
    let itunes = Lookups {
        coverartarchive: false,
        ..ON
    };
    rig.reopen(itunes, policy).await;
    let lane = rig.plan().ready.remove("itunes");
    let Some(Task::Picture(search)) = lane.and_then(|mut lane| lane.pop_front()) else {
        panic!("nothing is planned at iTunes");
    };
    (rig, *search)
}

impl Rig {
    /// Has the stored release of album 1 say another barcode, as when it is asked for again.
    fn has_barcode(&self, barcode: &str) {
        let of = Subject {
            source: "musicbrainz".to_owned(),
            id: Identifier {
                scheme: "musicbrainz:release".to_owned(),
                value: release_id(1),
            },
        };
        let change = |library: &LibraryStore| {
            let mut document = library.credit_document(&of).unwrap().unwrap();
            let Said::Found(body) = &mut document.said else {
                panic!("the release is not stored");
            };
            assert!(body.contains(BARCODE));
            *body = body.replace(BARCODE, barcode);
            store(library, vec![document]).unwrap();
        };
        self.core.with_library(|_, library| change(library));
    }

    /// The barcodes that iTunes was asked by.
    fn barcodes(&self) -> Vec<String> {
        let seen = self.fakes.itunes.seen().into_iter();
        let barcode = |path: &str| Some(path.split_once("upc=")?.1.split('&').next()?.to_owned());
        seen.filter_map(|seen| barcode(&seen.path)).collect()
    }
}

#[tokio::test]
async fn album_is_asked_about_by_what_is_stored_by_then() {
    let (rig, search) = planned_at_itunes("").await;
    rig.has_barcode("700000000029");
    carry(&rig.core, search).await.unwrap();
    assert_eq!(rig.barcodes(), ["700000000029"]);
}

/// By this clock a search comes a year after the plan that it is of.
#[derive(Debug)]
struct SlowPlan {
    searches: AtomicUsize,
    /// Whether it is that late from then on, and not for searches alone.
    stays: bool,
}

impl ritornel_engine::Clock for SlowPlan {
    fn now_ms(&self) -> i64 {
        let is_search = GROUNDS.try_with(|_| ()).is_ok();
        let before = self.searches.fetch_add(is_search.into(), Ordering::SeqCst);
        let is_later = is_search || self.stays && before > 0;
        let years = i64::from(is_later);
        SystemClock.now_ms() + years * 365 * 24 * 60 * 60 * 1000
    }
}

impl SlowPlan {
    /// One album that the archive had nothing of, so that iTunes is next. When the lane of
    /// iTunes has it, the archive's answers are too old, and it would be asked first.
    async fn started(stays: bool) -> (Rig, Arc<Self>) {
        let fakes = Fakes::start();
        fakes.describes(1, "CD");
        fakes.has_fronts(&format!("release/{}", release_id(1)), &[]);
        fakes.has_fronts(&format!("release-group/{}", group_id(1)), &[]);
        let without = Lookups {
            itunes: false,
            ..ON
        };
        let mut rig = Rig::with(1, fakes, without, "");
        rig.start();
        rig.settled().await;
        rig.stop().await;
        assert_eq!(rig.fakes.asked_archive().len(), 2);
        let clock = Arc::new(Self {
            searches: AtomicUsize::new(0),
            stays,
        });
        let services = rig.fakes.services(ON, "");
        (rig.core, rig.session) =
            reopened_by(&rig.core, &rig.scratch, services, Arc::clone(&clock) as _);
        // It rests until all else is done, so that nothing else has pictures planned after.
        let failed: Result<(), _> = Err(SourceError::source("iTunes failed"));
        let outages =
            (0..5).filter_map(|_| note_answer(&rig.core, "itunes", false, failed.as_ref().err()));
        assert_eq!(outages.count(), 1);
        rig.start();
        rig.settled().await;
        assert_eq!(clock.searches(), 0);
        rig.pass_time(HOUR + Duration::from_secs(1)).await;
        clock.searched(1).await;
        idle(&rig.core).await;
        (rig, clock)
    }

    fn searches(&self) -> usize {
        self.searches.load(Ordering::SeqCst)
    }

    async fn searched(&self, times: usize) {
        until("searched", || self.searches() >= times).await;
    }
}

/// That time has passed tells nobody.
#[tokio::test]
async fn answers_that_run_out_before_a_search_are_asked_for_within_a_minute() {
    let (mut rig, clock) = SlowPlan::started(true).await;
    rig.pass_time(Duration::from_secs(30)).await;
    assert_eq!(clock.searches(), 1);
    assert_eq!(rig.fakes.asked_archive().len(), 2);
    rig.pass_time(Duration::from_secs(31)).await;
    until("asked the archive again", || {
        rig.fakes.asked_archive().len() > 2
    })
    .await;
    rig.stop().await;
}

/// Whatever they differ by, the plan and the look before a request.
#[tokio::test]
async fn search_with_nothing_to_do_is_planned_once_a_minute() {
    let (mut rig, clock) = SlowPlan::started(false).await;
    for searches in 1..4 {
        rig.pass_time(Duration::from_secs(30)).await;
        assert_eq!(clock.searches(), searches);
        rig.pass_time(Duration::from_secs(31)).await;
        clock.searched(searches + 1).await;
        idle(&rig.core).await;
        assert_eq!(clock.searches(), searches + 1);
    }
    assert_eq!(rig.fakes.asked_archive().len(), 2);
    assert_eq!(rig.fakes.asked_itunes(), [""; 0]);
    rig.stop().await;
}

/// It is stored between two requests of one search.
#[tokio::test]
async fn request_goes_by_what_came_in_during_the_one_before() {
    let names_first = r#"order = ["itunes.names", "itunes.barcode"]"#;
    let (rig, search) = planned_at_itunes(names_first).await;
    let held = rig.fakes.itunes.hold("search");
    let core = Arc::clone(&rig.core);
    let search = tokio::spawn(async move { carry(&core, search).await });
    until("asked by names", || !rig.fakes.asked_itunes().is_empty()).await;
    rig.has_barcode("700000000029");
    drop(held);
    search.await.unwrap().unwrap();
    assert_eq!(rig.fakes.asked_itunes(), ["/search", "/lookup"]);
    assert_eq!(rig.barcodes(), ["700000000029"]);
}

/// Albums that the archive has a front of each, whose lists it holds back until what comes
/// with them is dropped. All are identified, and one is asked about.
async fn held(albums: u32) -> (Rig, Vec<SyncSender<()>>) {
    let fakes = Fakes::start();
    let mut held = Vec::new();
    for n in 1..=albums {
        fakes.describes(n, "CD");
        let list = format!("release/{}", release_id(n));
        fakes.has_fronts(&list, &[(&n.to_string(), GREEN)]);
        held.push(fakes.archive.hold(&list));
    }
    let rig = Rig::started(albums, fakes);
    until("identified all and asked about one", || {
        rig.coverage("identification")["outstanding"] == 0 && !rig.listed().is_empty()
    })
    .await;
    rig.pass_time(Duration::ZERO).await;
    (rig, held)
}

impl Rig {
    /// The albums whose fronts the archive was asked to list, in order.
    fn listed(&self) -> Vec<String> {
        let asked = self.fakes.asked_archive().into_iter();
        asked.filter(|path| path.starts_with("/release/")).collect()
    }

    /// Those that wait for the archive, by their titles.
    fn ahead(&self) -> Vec<String> {
        let mut plan = self.plan();
        let lane = plan.ready.remove("coverartarchive").unwrap_or_default();
        let titles = lane.into_iter().filter_map(|task| match task {
            Task::Picture(search) => match *search {
                Search::For(_, wanted, _) => match wanted.record.of.known_by {
                    KnownBy::Album { title, .. } => Some(title),
                    KnownBy::Artist(_) => None,
                },
                Search::Pick(_) => None,
            },
            _ => None,
        });
        titles.collect()
    }
}

/// What it is one of is planned already, and it is the last of that.
#[tokio::test]
async fn album_that_is_opened_goes_before_what_is_planned() {
    let (mut rig, held) = held(6).await;
    assert!(!rig.plan().is_awaited);
    let last = rig.ahead().pop().unwrap();
    let last: u32 = last.trim_start_matches("Album ").parse().unwrap();
    rig.focus(last);
    rig.pass_time(Duration::ZERO).await;
    // So each thing that is found from now on has the rest planned at once.
    assert!(rig.plan().is_awaited);
    drop(held);
    rig.settled().await;
    assert!(!rig.plan().is_awaited);
    let mut listed = rig.listed();
    assert_eq!(listed[1], format!("/release/{}", release_id(last)));
    // Each was asked about once.
    listed.sort();
    listed.dedup();
    assert_eq!(listed.len(), 6);
    assert_eq!(rig.listed().len(), 6);
    rig.stop().await;
}

#[tokio::test]
async fn scan_that_begins_leaves_what_is_planned_for_later() {
    let (mut rig, held) = held(6).await;
    let scan = rig.core.enter_scan();
    drop(held);
    idle(&rig.core).await;
    assert_eq!(rig.listed().len(), 1);
    drop(scan);
    rig.settled().await;
    assert_eq!(rig.listed().len(), 6);
    rig.stop().await;
}

#[tokio::test]
async fn lane_holds_a_part_of_a_large_library() {
    let (mut rig, held) = held(66).await;
    assert_eq!(rig.ahead().len(), 64);
    drop(held);
    rig.settled().await;
    assert_eq!(rig.listed().len(), 66);
    rig.stop().await;
}
