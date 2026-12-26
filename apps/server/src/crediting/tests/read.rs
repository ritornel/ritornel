//! `albums.credits`: what an album's page is given at each point, and what
//! reading it has asked for next.

use ritornel_contract::{Event, LibraryChange, LibraryEvent};

use super::state::{is_complete_but_for_time, linked_with_master, misprinted, replace};
use super::*;

/// The IDs of the library's releases, by the number of their album.
fn releases(rig: &Rig) -> BTreeMap<u32, String> {
    let albums = rig.read().albums.into_iter();
    let number = |id: &Identifier| id.value.rsplit('-').next().unwrap().parse().unwrap();
    albums
        .map(|album| {
            let release = ReleaseId::from(album.release).to_string();
            (number(&album.to), release)
        })
        .collect()
}

/// The only release of the library, matched or not.
fn only_release(rig: &Rig) -> String {
    let library = rig.scratch.path().join("data/library.db");
    let db = rusqlite::Connection::open(library).unwrap();
    let id = "SELECT public_uuid FROM release";
    let id: [u8; 16] = db.query_row(id, [], |row| row.get(0)).unwrap();
    ReleaseId::from(Id::from_bytes(id)).to_string()
}

fn credits(rig: &Rig, release: &str) -> Value {
    rig.call(
        "albums.credits",
        json!({"ref": {"type": "release", "id": release}}),
    )
}

/// Each service's state.
fn states(credits: &Value) -> Vec<&str> {
    let providers = credits["providers"].as_array().unwrap().iter();
    providers.map(|of| of["state"].as_str().unwrap()).collect()
}

fn subscribe(rig: &Rig) {
    rig.call("events.subscribe", json!({"topics": ["library"]}));
}

/// Whether clients were told since this was last called that credits changed.
fn told(rig: &Rig) -> bool {
    let events = rig.session.drain().into_iter().filter_map(|frame| {
        let Frame::Notification(event) = frame else {
            return None;
        };
        serde_json::from_value(event.params?).ok()
    });
    let mut events = events.filter_map(|event| match event {
        Event::Library(LibraryEvent { changed, .. }) => Some(changed),
        _ => None,
    });
    events.any(|changed| changed.contains(&LibraryChange::Credits))
}

/// The numbers of the albums, the one that came last first, and the releases of
/// the library that they are, by number.
fn by_age(rig: &Rig) -> (Vec<u64>, BTreeMap<u64, String>) {
    let albums = rig.read().albums.into_iter();
    let number = |id: &Identifier| id.value.rsplit('-').next().unwrap().parse().unwrap();
    let numbers = albums.map(|album| number(&album.to)).collect();
    let releases = releases(rig).into_iter();
    (numbers, releases.map(|(n, id)| (n.into(), id)).collect())
}

/// Everybody's name, whatever they are under.
fn names(credits: &Value) -> Vec<String> {
    let sections = credits["sections"].as_array().unwrap().iter();
    let entries = sections.flat_map(|section| section["entries"].as_array().unwrap());
    entries
        .map(|entry| entry["name"].as_str().unwrap().to_owned())
        .collect()
}

/// The pages that each service's credits are from.
fn pages(credits: &Value) -> Vec<Vec<String>> {
    let providers = credits["providers"].as_array().unwrap().iter();
    let pages = providers.map(|of| of["pages"].as_array().unwrap().iter());
    let url = |page: &Value| page["url"].as_str().unwrap().to_owned();
    pages.map(|pages| pages.map(url).collect()).collect()
}

fn edition_page(id: u64) -> String {
    format!("https://www.discogs.com/release/{id}")
}

/// The album number `n`, whose first track Ada Quill plays on by MusicBrainz,
/// and whose editions print Tom Reed.
fn credited(rig: &Rig, n: u32) {
    credited_with(rig, n, &[format!("release/{}", edition(n.into(), 1))]);
}

/// The same with these links to Discogs.
fn credited_with(rig: &Rig, n: u32, links: &[String]) {
    rig.musicbrainz
        .release(&release_id(n), &played(described(n, links)));
    for nth in 1..=3 {
        let id = edition(n.into(), nth);
        let mut printed: Value = serde_json::from_str(&printed(n, id, 3)).unwrap();
        printed["extraartists"] =
            json!([{"id": 62, "name": "Tom Reed", "anv": "", "role": "Drums", "tracks": ""}]);
        rig.discogs.release(id, &printed.to_string());
    }
}

/// This release of MusicBrainz, whose first track Ada Quill plays on.
fn played(mut release: Value) -> Value {
    release["media"][0]["tracks"][0]["recording"]["relations"] = json!([{
        "type": "instrument", "target-type": "artist", "direction": "backward",
        "attributes": ["guitar"], "attribute-credits": {}, "attribute-values": {},
        "target-credit": "",
        "artist": {"id": release_id(31), "name": "Ada Quill", "sort-name": "Ada Quill"},
    }]);
    release
}

/// The page is MusicBrainz's until all editions are in, and then does not
/// change again.
#[tokio::test]
async fn editions_count_once_all_of_them_are_in() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    let held = rig.discogs.hold(edition(1, 3));
    rig.start();
    until("asked for the last", || rig.asked_discogs().len() == 4).await;
    let release = releases(&rig)[&1].clone();
    let before = credits(&rig, &release);
    assert_eq!(names(&before), ["Ada Quill"]);
    assert_eq!(states(&before), ["fetched", "waiting"]);
    drop(held);
    rig.settled(1).await;
    let after = credits(&rig, &release);
    assert_eq!(names(&after), ["Tom Reed"]);
    assert_eq!(states(&after), ["fetched", "fetched"]);
    let keys = [0, 1].map(|at| after["providers"][at]["key"].as_str().unwrap());
    assert_eq!(keys, ["musicbrainz", "discogs"]);
    // Nobody is shown by MusicBrainz's word any more.
    let editions = [1, 2, 3].map(|nth| edition_page(edition(1, nth)));
    assert_eq!(pages(&after), [vec![], editions.to_vec()]);
    let page = format!("https://musicbrainz.org/release/{}", release_id(1));
    assert_eq!(pages(&before), [vec![page], vec![]]);
    let row = rig.call("identification.list", json!({"releaseId": release}));
    assert_eq!(after["identification"], row["identifications"][0]);
    assert_eq!(after["identification"]["outcome"], "attached");
    assert_eq!(after["trackIds"].as_array().unwrap().len(), 3);
    rig.stop().await;
}

/// What a new reader or an outage leaves to be fetched again stays on the page
/// meanwhile, whichever service it is of.
#[tokio::test]
async fn failure_leaves_the_last_page_as_it_was() {
    let fail_release = |rig: &Rig| rig.musicbrainz.refuse(&release_id(1), 500);
    let fail_edition = |rig: &Rig| rig.discogs.refuse(edition(1, 2), 500, &[]);
    type Failure = fn(&Rig);
    let services: [(&str, Failure); 2] = [("musicbrainz", fail_release), ("discogs", fail_edition)];
    for (service, fail) in services {
        let mut rig = Rig::new(1, With::Token);
        credited(&rig, 1);
        rig.start();
        rig.settled(1).await;
        let release = releases(&rig)[&1].clone();
        let before = credits(&rig, &release);
        assert_eq!(names(&before), ["Tom Reed"]);
        let asked = (rig.asked().len(), rig.asked_discogs().len());
        rig.old_reader(service);
        fail(&rig);
        rig.restart(With::Token).await;
        rig.settled(1).await;
        // It was asked, and failed.
        if service == "discogs" {
            assert!(rig.asked_discogs()[asked.1..].contains(&self::release(edition(1, 2))));
        } else {
            assert!(rig.asked().len() > asked.0);
        }
        assert!(is_complete_but_for_time(&rig), "{service}");
        let after = credits(&rig, &release);
        assert_eq!(after["sections"], before["sections"], "{service}");
        assert_eq!(after["providers"], before["providers"], "{service}");
        rig.stop().await;
    }
}

/// A new reader may be listed another edition. Until that is in, and through a
/// crash, the page is made from the editions before.
#[tokio::test]
async fn edition_that_fails_takes_no_credits_away() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    let before = credits(&rig, &release);
    assert_eq!(names(&before), ["Tom Reed"]);
    let fourth = edition(1, 4);
    let listed = [(edition(1, 1), 1987), (fourth, 1988)];
    rig.discogs.versions(master(1), 1, &versions(&listed));
    rig.discogs.refuse(fourth, 500, &[]);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(credits(&rig, &release)["sections"], before["sections"]);

    rig.discogs.release(fourth, &printed(1, fourth, 3));
    let held = rig.discogs.hold(fourth);
    let asked = rig.asked_discogs().len();
    rig.restart(With::Token).await;
    until("asked for it", || rig.asked_discogs().len() == asked + 2).await;
    rig.crash(With::Token).await;
    assert_eq!(credits(&rig, &release)["sections"], before["sections"]);
    drop(held);
    rig.start();
    rig.settled(1).await;
    // The fourth credits nobody.
    let read = credits(&rig, &release);
    assert_eq!(pages(&read), [vec![], vec![edition_page(edition(1, 1))]]);
    rig.stop().await;
}

#[tokio::test]
async fn state_says_why_nothing_comes() {
    let of_editions = |rig: &Rig| {
        let release = releases(rig)[&1].clone();
        states(&credits(rig, &release))[1].to_owned()
    };
    let mut rig = Rig::new(1, With::NoToken);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    assert_eq!(of_editions(&rig), "no_token");
    let release = releases(&rig)[&1].clone();
    assert_eq!(names(&credits(&rig, &release)), ["Ada Quill"]);

    // What is stored is served with lookups off.
    rig.restart(With::NoLookups).await;
    let credits = credits(&rig, &release);
    assert_eq!(states(&credits), ["fetched", "lookups_off"]);
    assert_eq!(names(&credits), ["Ada Quill"]);

    let first = edition(1, 1);
    type Answer = fn(&FakeDiscogs, u64);
    let answers: [(&str, Answer); 3] = [
        ("token_refused", |fake, id| fake.refuse(id, 401, &[])),
        ("failed", |fake, id| fake.refuse(id, 400, &[])),
        ("unreadable", |fake, id| fake.release(id, UNREADABLE)),
    ];
    for (state, answer) in answers {
        answer(&rig.discogs, first);
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(of_editions(&rig), state);
    }

    // The word of an older reader is not the last one.
    rig.old_reader("discogs");
    let held = rig.discogs.hold(first);
    rig.restart(With::Token).await;
    assert_eq!(of_editions(&rig), "waiting");
    drop(held);

    rig.tamper("DELETE FROM credit_document; DELETE FROM credit_album");
    rig.musicbrainz.release(&release_id(1), &described(1, &[]));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(of_editions(&rig), "absent");
    rig.stop().await;
}

/// A service whose switch is off reads so, whatever else is in its way. What was
/// fetched stays. With MusicBrainz's off, Discogs is blocked where there is no
/// release of it to go by.
#[tokio::test]
async fn service_that_is_switched_off_says_so() {
    let mut rig = Rig::new(1, With::NoDiscogs);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    let read = |rig: &Rig| credits(rig, &release);
    assert_eq!(states(&read(&rig)), ["fetched", "lookups_off"]);
    rig.crash(With::NoMusicBrainz).await;
    assert_eq!(states(&read(&rig)), ["fetched", "waiting"]);
    rig.start();
    rig.settled(1).await;
    assert_eq!(states(&read(&rig)), ["fetched", "fetched"]);
    rig.restart(With::NoDiscogs).await;
    rig.settled(1).await;
    assert_eq!(states(&read(&rig)), ["fetched", "fetched"]);
    assert_eq!(names(&read(&rig)), ["Tom Reed"]);

    rig.crash(With::NoMusicBrainz).await;
    rig.tamper("DELETE FROM credit_document; DELETE FROM credit_album");
    assert_eq!(states(&read(&rig)), ["lookups_off", "blocked"]);
    // Nobody is asked first for it either.
    assert_eq!(*lock(&rig.core.crediting().looked_at), None);
}

/// An album that is matched to one of which no release is known has a page of
/// nobody, and nothing leads to it at either service.
#[tokio::test]
async fn album_without_an_edition_has_nobody() {
    let mut rig = Rig::new(1, With::NoToken);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    for (with, expected) in [
        (With::Token, ["absent", "absent"]),
        (With::NoToken, ["absent", "no_token"]),
        (With::NoLookups, ["lookups_off", "lookups_off"]),
    ] {
        rig.crash(with).await;
        only_an_album(&rig);
        let read = credits(&rig, &release);
        assert_eq!(states(&read), expected);
        assert_eq!(read["identification"]["outcome"], "attached");
        let matched = &read["identification"]["matched"];
        assert_eq!(matched["album"]["scheme"], "discogs:master");
        assert!(matched.get("edition").is_none());
        for part in ["sections", "trackIds"] {
            assert_eq!(read[part], json!([]), "{part}");
        }
        assert_eq!(*lock(&rig.core.crediting().looked_at), None);
    }
}

/// Discogs is asked by what MusicBrainz's release names. While there is nothing
/// to go by it is not waited for, and the album goes before no other.
#[tokio::test]
async fn editions_are_blocked_without_a_release() {
    type Answer = fn(&FakeMusicBrainz);
    let answers: [(&str, Answer); 3] = [
        ("failed", |fake| fake.refuse(&release_id(1), 400)),
        ("absent", |fake| fake.refuse(&release_id(1), 404)),
        ("unreadable", |fake| {
            fake.release(&release_id(1), &json!({"title": ""}));
        }),
    ];
    for (state, answer) in answers {
        let mut rig = Rig::started(1, With::NoToken);
        rig.settled(1).await;
        rig.crash(With::Token).await;
        rig.tamper("DELETE FROM credit_document");
        let release = releases(&rig)[&1].clone();
        assert_eq!(states(&credits(&rig, &release)), ["waiting", "waiting"]);
        answer(&rig.musicbrainz);
        rig.start();
        rig.settled(1).await;
        assert_eq!(states(&credits(&rig, &release)), [state, "blocked"]);
        assert_eq!(*lock(&rig.core.crediting().looked_at), None, "{state}");
        rig.old_reader("musicbrainz");
        rig.crash(With::Token).await;
        assert_eq!(states(&credits(&rig, &release)), ["waiting", "waiting"]);
    }
}

/// What is stored and cannot be read any more is no word that there is nothing.
/// It is waited for, and reading the page has it asked for again.
#[tokio::test]
async fn damaged_document_is_waited_for() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    let before = credits(&rig, &release);
    for nth in 1..=3 {
        let of = subject_of("discogs:release", edition(1, nth));
        replace(&rig, of, r#"{"format":0}"#);
    }
    let asked = rig.asked_discogs().len();
    assert!(is_complete(&rig));
    let held = rig.discogs.hold(edition(1, 1));
    let damaged = credits(&rig, &release);
    assert_eq!(states(&damaged), ["fetched", "waiting"]);
    assert_eq!(names(&damaged), ["Ada Quill"]);
    drop(held);
    until("asked again", || rig.asked_discogs().len() == asked + 4).await;
    rig.settled(1).await;
    assert_eq!(credits(&rig, &release)["sections"], before["sections"]);
    rig.stop().await;
}

/// What Discogs has as an edition, with this drummer.
fn drummed(printed: &str, name: &str) -> String {
    let mut printed: Value = serde_json::from_str(printed).unwrap();
    printed["extraartists"] =
        json!([{"id": 63, "name": name, "anv": "", "role": "Drums", "tracks": ""}]);
    printed.to_string()
}

/// A choice counts whole or not at all. What is owed, what is told and what is
/// shown go by one rule.
#[tokio::test]
async fn choice_that_is_not_usable_shows_nothing_and_is_owed() {
    let of = |nth| subject_of("discogs:release", edition(1, nth));
    let missing = |rig: &Rig| {
        let gone = edition(1, 3);
        rig.tamper(&format!(
            "DELETE FROM credit_document WHERE value = '{gone}'"
        ));
    };
    let undecodable = |rig: &Rig| replace(rig, of(3), "{}");
    let without_reason = |rig: &Rig| {
        rig.tamper("UPDATE credit_album SET documents_json = '[]'");
        replace(rig, of(1), "{}");
    };
    let body_of = |rig: &Rig, nth| {
        let read = |_: &Core, library: &LibraryStore| library.credit_document(&of(nth)).unwrap();
        let read = rig.core.with_library(|_, library| read(&rig.core, library));
        let Said::Found(body) = read.flatten().unwrap().said else {
            panic!("the edition is not there");
        };
        body
    };
    let rejected = |rig: &Rig| {
        let other = body_of(rig, 1).replace("Album 1", "Distant Shore");
        replace(rig, of(1), &other);
    };
    let of_another_source = |rig: &Rig| {
        // As many as the others, so that they would count.
        let documents = [7, 8, 9].map(|id: u64| {
            let body = body_of(rig, 1).replace("Tom Reed", "Wrong Person");
            Document {
                of: subject_of("press:release", id),
                snapshot: None,
                version: 1_001,
                said: Said::Found(body.replace(&edition(1, 1).to_string(), &id.to_string())),
            }
        });
        let choice = Choice {
            documents: documents.iter().map(|of| of.of.id.clone()).collect(),
            linked: None,
            basis: "1".to_owned(),
        };
        let to = rig.read().albums.remove(0).to;
        let put = |library: &LibraryStore| {
            store(library, documents.to_vec()).unwrap();
            library.store_credit_choice(to, "press".to_owned(), choice)
        };
        let put = rig.core.with_library(|_, library| put(library));
        put.unwrap().unwrap();
    };
    type Change<'a> = &'a dyn Fn(&Rig);
    let table: [(&str, Change<'_>, bool); 6] = [
        ("all are good", &|_| {}, true),
        ("one is missing", &missing, false),
        ("one cannot be read", &undecodable, false),
        ("none, for a link that is damaged", &without_reason, false),
        ("one is another album", &rejected, false),
        (
            "one more is of a source that is not asked",
            &of_another_source,
            true,
        ),
    ];
    let mut rig = Rig::new(1, With::Token);
    credited_with(&rig, 1, &linked_with_master(1));
    rig.start();
    rig.settled(1).await;
    for (what, change, is_usable) in table {
        rig.crash(With::Token).await;
        change(&rig);
        let page = credits(&rig, &only_release(&rig));
        let shown = if is_usable { "Tom Reed" } else { "Ada Quill" };
        assert_eq!(names(&page), [shown], "{what}");
        let state = if is_usable { "fetched" } else { "waiting" };
        assert_eq!(states(&page), ["fetched", state], "{what}");
        let (is_owed, told) = rig
            .core
            .with_library(|_, library| {
                let left = left(&rig.core, library).unwrap().0;
                let (read, there) = super::super::read(&rig.core, library).unwrap();
                let glance = Glance::new(&rig.core, &there);
                let told = glance.progress_of(&["discogs"], &read.albums[0], &[]);
                (!left.now.is_empty(), told.states())
            })
            .unwrap();
        assert_eq!(is_owed, !is_usable, "{what}");
        assert_eq!(told[1] == CreditState::Fetched, is_usable, "{what}");
        // It is made good.
        rig.start();
        rig.settled(1).await;
        let expected = if what == "one is another album" { 2 } else { 3 };
        let page = credits(&rig, &only_release(&rig));
        assert_eq!(names(&page), ["Tom Reed"], "{what}");
        assert_eq!(pages(&page)[1].len(), expected, "{what}");
        if expected == 2 {
            // It is the album after all by the next reply, in the same run.
            rig.old_reader("discogs");
            rig.core.crediting().wake();
            rig.settled(1).await;
            let page = credits(&rig, &only_release(&rig));
            assert_eq!(pages(&page)[1].len(), 3, "{what}");
        }
    }
    rig.stop().await;
}

/// The linked release is another album. The list of the master gives it again
/// by another ID.
#[tokio::test]
async fn other_album_is_not_shown_under_another_id() {
    let mut rig = Rig::new(1, With::Token);
    credited_with(&rig, 1, &linked_with_master(1));
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    let other = drummed(&misprinted(first), "Wrong Person");
    rig.discogs.release(first, &other);
    rig.discogs.release(second, &other);
    rig.start();
    rig.settled(1).await;
    let page = credits(&rig, &only_release(&rig));
    assert_eq!(names(&page), ["Tom Reed"]);
    assert_eq!(states(&page), ["fetched", "fetched"]);
    assert_eq!(pages(&page)[1], [edition_page(third)]);
    rig.stop().await;
}

/// The next reader finds that the linked release is another album, and gets no
/// list. The other editions stay on the page.
#[tokio::test]
async fn other_album_leaves_the_page_though_the_rest_fails() {
    let mut rig = Rig::new(1, With::Token);
    credited_with(&rig, 1, &linked_with_master(1));
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    rig.start();
    rig.settled(1).await;
    let other = drummed(&misprinted(first), "Wrong Person");
    rig.discogs.release(first, &other);
    rig.discogs.refuse_versions_once(master(1), 1, 400, &[]);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert!(is_complete_but_for_time(&rig));
    let page = credits(&rig, &only_release(&rig));
    assert_eq!(names(&page), ["Tom Reed"]);
    assert_eq!(states(&page), ["fetched", "fetched"]);
    assert_eq!(pages(&page)[1], [second, third].map(edition_page));
    rig.stop().await;
}

/// Whom one edition of three credits is outvoted, and stays so when another
/// edition cannot be read.
#[tokio::test]
async fn damaged_edition_turns_no_vote() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    let first = edition(1, 1);
    let one = drummed(&printed(1, first, 3), "Minority");
    rig.discogs.release(first, &one);
    rig.start();
    rig.settled(1).await;
    let before = credits(&rig, &only_release(&rig));
    assert_eq!(names(&before), ["Tom Reed"]);
    replace(&rig, subject_of("discogs:release", edition(1, 3)), "{}");
    let page = credits(&rig, &only_release(&rig));
    assert!(!names(&page).contains(&"Minority".to_owned()));
    rig.settled(1).await;
    let after = credits(&rig, &only_release(&rig));
    assert_eq!(after["sections"], before["sections"]);
    rig.stop().await;
}

/// A linked edition that is read again may name another master, whose editions
/// the page is made from then.
#[tokio::test]
async fn repaired_link_changes_the_page() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let id = only_release(&rig);
    rig.crash(With::Token).await;

    let first = edition(1, 1);
    replace(&rig, subject_of("discogs:release", first), "{}");
    let mut repaired: Value = serde_json::from_str(&printed(1, first, 3)).unwrap();
    repaired["master_id"] = json!(master(2));
    let repaired = drummed(&repaired.to_string(), "Right Person");
    rig.discogs.release(first, &repaired);
    rig.discogs
        .versions(master(2), 1, &versions(&[(first, 1987)]));
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "waiting"]);
    rig.start();
    rig.settled(1).await;
    assert_eq!(names(&credits(&rig, &id)), ["Right Person"]);
    rig.stop().await;
}

/// No edition is chosen when the only link is to another album. Once nothing
/// says so any more, that is no last word.
#[tokio::test]
async fn damaged_link_that_was_rejected_is_waited_for() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.release(first, &misprinted(first));
    rig.start();
    rig.settled(1).await;
    let id = only_release(&rig);
    assert_eq!(rig.editions(1), Some(vec![]));
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "absent"]);

    rig.crash(With::Token).await;
    replace(&rig, subject_of("discogs:release", first), "{}");
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "waiting"]);
    let asked = rig.asked_discogs().len();
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs()[asked..], [release(first)]);
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "absent"]);
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// Has the list of the album's master asked for in vain, as for another album,
/// by the reader that this document is of.
fn without_a_list(rig: &Rig, like: &Subject) {
    let no_list = Document {
        of: subject_of("discogs:master", master(1)),
        snapshot: None,
        version: rig.read().documents[like].version,
        said: Said::Absent,
    };
    let keep = |library: &LibraryStore| store(library, vec![no_list]);
    let kept = rig.core.with_library(|_, library| keep(library));
    kept.unwrap().unwrap();
}

/// The links to the album number 1: to its master, and then to eight releases.
fn master_and_eight() -> Vec<String> {
    let releases = (1..=8).map(|nth| format!("release/{}", edition(1, nth)));
    [format!("master/{}", master(1))]
        .into_iter()
        .chain(releases)
        .collect()
}

/// Which links are to editions is the same without a token. The last of eight
/// is the only one of the album, until MusicBrainz has another title for it.
#[tokio::test]
async fn edition_of_another_album_leaves_the_page_without_a_token_too() {
    let mut rig = Rig::new(1, With::Token);
    credited_with(&rig, 1, &master_and_eight());
    (1..=7).for_each(|nth| {
        let id = edition(1, nth);
        rig.discogs.release(id, &misprinted(id));
    });
    let eighth = edition(1, 8);
    let printed = drummed(&printed(1, eighth, 3), "Tom Reed");
    rig.discogs.release(eighth, &printed);
    rig.start();
    rig.settled(1).await;
    without_a_list(&rig, &subject_of("discogs:release", eighth));
    let id = only_release(&rig);
    assert_eq!(rig.editions(1), Some(vec![eighth]));
    assert_eq!(names(&credits(&rig, &id)), ["Tom Reed"]);

    rig.restart(With::NoToken).await;
    let mut renamed = described(1, &master_and_eight());
    renamed["title"] = json!("Low Tide");
    renamed["release-group"]["title"] = json!("Low Tide");
    rig.musicbrainz.release(&release_id(1), &renamed);
    look_up(&rig, 0x9c, &release_id(1)).await;
    rig.settled(1).await;
    // Of all albums together that is known once the page is read, and is told.
    let of_discogs = |rig: &Rig| {
        let status = rig.call("lookups.status", json!({}));
        status["credits"]["services"][1]["states"][0]["state"].clone()
    };
    for (with, state) in [(With::NoToken, "no_token"), (With::Token, "waiting")] {
        rig.crash(with).await;
        assert_eq!(of_discogs(&rig), "fetched");
        for is_new in [true, false] {
            rig.core.lookup_hints().sent();
            assert_eq!(names(&credits(&rig, &id)), [""; 0]);
            assert_eq!(rig.core.lookup_hints().is_owed(), is_new);
            assert_eq!(of_discogs(&rig), state);
        }
    }
}

/// Eight links are asked about, and the link to their album is none of them. It
/// has a document when another album had its list asked for in vain.
#[tokio::test]
async fn link_to_the_editions_is_not_counted_among_those_asked_about() {
    let mut rig = Rig::new(1, With::Token);
    credited_with(&rig, 1, &master_and_eight());
    (1..=8).for_each(|nth| {
        let id = edition(1, nth);
        rig.discogs.release(id, &misprinted(id));
    });
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 8);
    rig.crash(With::Token).await;
    let eighth = subject_of("discogs:release", edition(1, 8));
    without_a_list(&rig, &eighth);
    let id = only_release(&rig);
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "absent"]);
    replace(&rig, eighth, "{}");
    assert_eq!(states(&credits(&rig, &id)), ["fetched", "waiting"]);
}

/// Compressed bytes that are cut short are a damaged document. The page is made
/// without, and has it asked for again.
#[tokio::test]
async fn damaged_bytes_are_waited_for() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let before = credits(&rig, &only_release(&rig));
    rig.crash(With::Token).await;
    rig.tamper(
        "UPDATE credit_document SET document_zstd = X'28B52FFD' WHERE source = 'musicbrainz'",
    );
    let page = credits(&rig, &only_release(&rig));
    assert!(rig.core.lookup_hints().is_owed());
    rig.core.lookup_hints().sent();
    assert_eq!(credits(&rig, &only_release(&rig)), page);
    assert!(!rig.core.lookup_hints().is_owed());
    assert_eq!(states(&page), ["waiting", "fetched"]);
    assert_eq!(names(&page), ["Tom Reed"]);
    rig.start();
    rig.settled(1).await;
    let after = credits(&rig, &only_release(&rig));
    assert_eq!(after["providers"], before["providers"]);
    assert_eq!(after["sections"], before["sections"]);
    rig.stop().await;
}

/// A link that was wrong at MusicBrainz is corrected there, and a listener has
/// the release looked up again.
#[tokio::test]
async fn corrected_link_changes_the_page() {
    let mut rig = Rig::new(1, With::Token);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    let other = 70_010_104;
    let mut now: Value = serde_json::from_str(&printed(1, other, 3)).unwrap();
    now["master_id"] = json!(master(2));
    let now = drummed(&now.to_string(), "Right Person");
    rig.discogs.release(other, &now);
    rig.discogs
        .versions(master(2), 1, &versions(&[(other, 1987)]));
    let links = [format!("release/{other}")];
    rig.musicbrainz
        .release(&release_id(1), &described(1, &links));
    look_up(&rig, 0x98, &release_id(1)).await;
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let page = credits(&rig, &only_release(&rig));
    assert_eq!(names(&page), ["Right Person"]);
    assert_eq!(pages(&page)[1], [edition_page(other)]);
    rig.stop().await;
}

/// With lookups off nothing is waited for either.
#[tokio::test]
async fn damaged_document_is_nothing_with_lookups_off() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    rig.crash(With::NoLookups).await;
    let all: Vec<Subject> = rig.read().documents.into_keys().collect();
    all.into_iter().for_each(|of| replace(&rig, of, "{}"));
    let release = releases(&rig)[&1].clone();
    let read = credits(&rig, &release);
    assert_eq!(states(&read), ["lookups_off", "lookups_off"]);
}

/// A suggestion has no credits. Accepting it needs no lookup, and what was
/// told about it when it was found is there already.
#[tokio::test]
async fn album_has_no_credits_without_a_match() {
    let mut rig = Rig::new(1, With::NoToken);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    rig.crash(With::NoLookups).await;
    rig.tamper(
        "UPDATE release_identification SET outcome = 'suggested';
         DELETE FROM credit_album",
    );
    let release = only_release(&rig);
    let suggested = credits(&rig, &release);
    assert_eq!(suggested["identification"]["outcome"], "suggested");
    assert_eq!(suggested["sections"], json!([]));
    for part in ["providers", "trackIds"] {
        assert_eq!(suggested[part], json!([]));
    }

    let row = rig.call("identification.list", json!({}))["identifications"][0].clone();
    let params = json!({
        "commandId": CommandId::from(Id::from_bytes([0x92; 16])), "releaseId": release,
        "seen": row["seen"], "mode": "accept", "named": row["matched"]["edition"],
    });
    let request = Request {
        id: RequestId::Number(1),
        method: "identification.choose".to_owned(),
        params: Some(params),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let answer = Core::dispatch_request_async(core, session, request).await;
    assert!(matches!(answer, Frame::Response(response) if response.outcome.is_ok()));
    let accepted = credits(&rig, &release);
    assert_eq!(accepted["identification"]["outcome"], "chosen");
    assert_eq!(names(&accepted), ["Ada Quill"]);
}

/// A release that the files name and that has another title is suggested. Once
/// a listener accepts it, it is the album as any other that is chosen, though
/// it fits as little as before.
#[tokio::test]
async fn accepted_misfit_has_credits_and_stays() {
    let mut rig = Rig::new(1, With::NoToken);
    let mut other = played(described(1, &[]));
    other["title"] = json!("Copper Hours");
    other["release-group"]["title"] = json!("Copper Hours");
    rig.musicbrainz.release(&release_id(1), &other);
    rig.start();
    let release = only_release(&rig);
    let row = |rig: &Rig| credits(rig, &release)["identification"].clone();
    let is_suggested = |rig: &Rig| row(rig)["outcome"] == "suggested";
    until("suggested", || is_suggested(&rig)).await;
    assert_eq!(row(&rig)["reason"], "album");
    assert_eq!(credits(&rig, &release)["sections"], json!([]));
    // What was said as it was found would do, and is to be fetched here.
    rig.crash(With::NoToken).await;
    rig.tamper("DELETE FROM credit_document");
    rig.start();
    let shown = row(&rig);
    let choice = json!({
        "commandId": CommandId::from(Id::from_bytes([0x9c; 16])), "releaseId": release,
        "seen": shown["seen"], "mode": "accept", "named": shown["matched"]["edition"],
    });
    let request = Request {
        id: RequestId::Number(1),
        method: "identification.choose".to_owned(),
        params: Some(choice),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let answer = Core::dispatch_request_async(core, session, request).await;
    assert!(matches!(answer, Frame::Response(response) if response.outcome.is_ok()));
    let is_credited = |rig: &Rig| names(&credits(rig, &release)) == ["Ada Quill"];
    until("credited", || is_credited(&rig)).await;
    assert_eq!(rig.asked(), [release_id(1), release_id(1)]);

    // Neither a check with nobody to ask nor a scan takes it away.
    let chosen = row(&rig)["choiceDecisionId"].clone();
    for with in [With::NoLookups, With::NoToken] {
        rig.restart(with).await;
        rescan(&rig.core, |method, params| rig.call(method, params)).await;
        rig.pass_time(Duration::from_secs(1)).await;
        let now = row(&rig);
        assert_eq!(
            (&now["outcome"], &now["choiceDecisionId"]),
            (&json!("chosen"), &chosen)
        );
        assert!(is_credited(&rig));
    }
    assert_eq!(rig.asked().len(), 2);
    // Without the choice it is a misfit still.
    let undo = json!({"commandId": CommandId::from(Id::from_bytes([0x9d; 16])),
        "decisionId": chosen});
    rig.call("identification.undo", undo);
    until("suggested again", || is_suggested(&rig)).await;
    assert_eq!(row(&rig)["reason"], "album");
    rig.stop().await;
}

/// Somebody that MusicBrainz credits, by number.
fn by(kind: &str, attributes: &[&str], number: u32, name: &str) -> Value {
    json!({
        "type": kind, "target-type": "artist", "direction": "backward",
        "attributes": attributes, "attribute-credits": {}, "attribute-values": {},
        "target-credit": "",
        "artist": {"id": release_id(number), "name": name, "sort-name": name},
    })
}

/// Each heading, and who is under it for what.
fn page(credits: &Value) -> Vec<(String, Vec<String>)> {
    let sections = credits["sections"].as_array().unwrap().iter();
    let word = |of: &Value| of.as_str().unwrap().to_owned();
    sections
        .map(|section| {
            let entries = section["entries"].as_array().unwrap().iter();
            let entries = entries.map(|entry| {
                let roles = entry["roles"].as_array().unwrap().iter();
                let roles: Vec<String> = roles.map(|role| word(&role["text"])).collect();
                format!("{}: {}", word(&entry["name"]), roles.join(", "))
            });
            (word(&section["heading"]), entries.collect())
        })
        .collect()
}

fn under(heading: &str, entries: &[&str]) -> (String, Vec<String>) {
    let entries = entries.iter().map(|&entry| entry.to_owned());
    (heading.to_owned(), entries.collect())
}

/// MusicBrainz's word counts for the work on the music alone, be a credit on
/// the release or on a recording. The other classes are the editions', and
/// nobody that MusicBrainz credits in them is added.
#[tokio::test]
async fn classes_about_an_edition_are_the_editions_alone() {
    let mut rig = Rig::new(1, With::NoToken);
    let mut at_musicbrainz = described(1, &[format!("release/{}", edition(1, 1))]);
    let links = at_musicbrainz["relations"].as_array_mut().unwrap();
    links.extend([
        by("mastering", &[], 21, "Joan Pell"),
        by("design", &[], 22, "Otto Lane"),
        by("photography", &[], 23, "Ines Marsh"),
        by("liner notes", &[], 24, "Hal Crane"),
        by("legal representation", &[], 25, "Vera Stone"),
        by("producer", &["executive"], 26, "Max Field"),
        by("producer", &[], 27, "Rosa Finch"),
    ]);
    for track in at_musicbrainz["media"][0]["tracks"].as_array_mut().unwrap() {
        track["recording"]["relations"] = json!([
            by("instrument", &["guitar"], 31, "Ada Quill"),
            by("mix", &[], 32, "Tom Reed"),
            by("mastering", &[], 33, "Nell Frost"),
            by("producer", &["executive"], 34, "Lou Hart"),
            {"type": "performance", "target-type": "work", "attributes": [],
                "work": {"id": release_id(40), "title": "",
                    "relations": [by("composer", &[], 41, "Mae Holt")]}},
        ]);
    }
    rig.musicbrainz.release(&release_id(1), &at_musicbrainz);
    for nth in 1..=3 {
        let id = edition(1, nth);
        let mut printed: Value = serde_json::from_str(&printed(1, id, 3)).unwrap();
        let extra = |id: u64, name: &str, role: &str| {
            json!({"id": id, "name": name, "anv": "", "role": role,
                "tracks": ""})
        };
        printed["extraartists"] = json!([
            extra(61, "Ken Dale", "Mastered By"),
            extra(62, "Pia Wren", "Artwork By"),
            extra(63, "Sol Baker", "Executive-Producer"),
            extra(64, "Uma Frey", "Liner Notes"),
        ]);
        rig.discogs.release(id, &printed.to_string());
    }
    rig.start();
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    assert_eq!(
        page(&credits(&rig, &release)),
        [
            under("performers", &["Ada Quill: Guitar"]),
            under("writing", &["Mae Holt: Composer"]),
            under(
                "production_and_sound",
                &["Rosa Finch: Producer", "Tom Reed: Mixing engineer"]
            ),
        ]
    );
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(
        page(&credits(&rig, &release)),
        [
            under("performers", &["Ada Quill: Guitar"]),
            under("writing", &["Mae Holt: Composer"]),
            under(
                "production_and_sound",
                &[
                    "Rosa Finch: Producer",
                    "Tom Reed: Mixing engineer",
                    "Ken Dale: Mastering engineer"
                ]
            ),
            under("artwork", &["Pia Wren: Artwork"]),
            under("business", &["Sol Baker: Executive producer"]),
        ]
    );
    rig.stop().await;
}

/// Reading an album's credits has it asked about next, ahead of an album whose
/// editions are being fetched and of every release that is left.
#[tokio::test]
async fn album_that_is_looked_at_goes_first() {
    let mut rig = Rig::started(4, With::NoToken);
    rig.settled(4).await;
    let (numbers, releases) = by_age(&rig);
    let (newest, oldest) = (numbers[0], numbers[3]);
    let held = rig.discogs.hold(edition(newest, 2));
    rig.restart(With::Token).await;
    until("asked for the second", || rig.asked_discogs().len() == 3).await;
    credits(&rig, &releases[&oldest]);
    drop(held);
    rig.settled(4).await;
    let asked = rig.asked_discogs();
    let looked_at = [1, 2, 3].map(|nth| release(edition(oldest, nth)));
    let expected = [
        looked_at[0].clone(),
        list(oldest),
        looked_at[1].clone(),
        looked_at[2].clone(),
        // The one that was left goes on where it was, by a list of now.
        list(newest),
        release(edition(newest, 3)),
    ];
    assert_eq!(asked[3..9], expected);
    assert_eq!(asked.len(), 17);
    // Another look at what is all there asks for nothing.
    let wakes = *rig.core.crediting().wakes.borrow();
    credits(&rig, &releases[&oldest]);
    assert_eq!(*rig.core.crediting().wakes.borrow(), wakes);
    rig.stop().await;
}

/// Its editions go before the releases of the others too.
#[tokio::test]
async fn album_that_is_looked_at_is_asked_about_to_its_end() {
    let mut rig = Rig::started(3, With::NoToken);
    rig.settled(3).await;
    let releases = releases(&rig);
    rig.crash(With::Token).await;
    rig.tamper("DELETE FROM credit_document");
    let held = [2, 3].map(|n| rig.musicbrainz.hold(&release_id(n)));
    credits(&rig, &releases[&1]);
    rig.start();
    until("asked for its editions", || rig.asked_discogs().len() == 4).await;
    drop(held);
    rig.settled(3).await;
    rig.stop().await;
}

/// So does one that has a page already, which a new reader has yet to read
/// again.
#[tokio::test]
async fn album_with_a_page_to_be_read_again_goes_first_too() {
    let mut rig = Rig::started(3, With::Token);
    rig.settled(3).await;
    let (numbers, releases) = by_age(&rig);
    let (newest, oldest) = (numbers[0], numbers[2]);
    rig.old_reader("discogs");
    let held = rig.discogs.hold(edition(newest, 1));
    let asked = rig.asked_discogs().len();
    rig.restart(With::Token).await;
    until("asked for the first", || {
        rig.asked_discogs().len() == asked + 1
    })
    .await;
    let read = credits(&rig, &releases[&oldest]);
    assert_eq!(states(&read), ["fetched", "fetched"]);
    drop(held);
    rig.settled(3).await;
    assert_eq!(rig.asked_discogs()[asked + 1], release(edition(oldest, 1)));
    rig.stop().await;
}

/// Once nothing is left of it, it cuts no other album short.
#[tokio::test]
async fn album_that_was_looked_at_is_let_go() {
    let mut rig = Rig::started(2, With::NoToken);
    rig.settled(2).await;
    let (numbers, releases) = by_age(&rig);
    let (newest, oldest) = (numbers[0], numbers[1]);
    rig.crash(With::Token).await;
    credits(&rig, &releases[&oldest]);
    let held = rig.discogs.hold(edition(newest, 2));
    rig.start();
    until("asked for the newest", || rig.asked_discogs().len() == 7).await;
    assert_eq!(*lock(&rig.core.crediting().looked_at), None);
    // As for a match that changed elsewhere.
    rig.core.crediting().wake();
    drop(held);
    rig.settled(2).await;
    let asked = rig.asked_discogs();
    let lists = asked.iter().filter(|path| **path == list(newest));
    assert_eq!((asked.len(), lists.count()), (8, 1));
    rig.stop().await;
}

/// As if a service had said the same of the first album again, which moves what
/// its credits are made from.
fn say_again(rig: &Rig) {
    let of = subject_of("musicbrainz:release", release_id(1));
    let read = |_: &Core, library: &LibraryStore| {
        let document = library.credit_document(&of).unwrap().unwrap();
        store(library, vec![document]).unwrap();
    };
    rig.core
        .with_library(|_, library| read(&rig.core, library))
        .unwrap();
    rig.core.crediting().wake();
}

/// Clients are told together of all that changed in half a minute, and of
/// nothing when nothing has.
#[tokio::test]
async fn clients_are_told_every_half_minute_at_most() {
    let mut rig = Rig::started(2, With::NoToken);
    rig.settled(2).await;
    let (numbers, _) = by_age(&rig);
    let held = rig.discogs.hold(edition(numbers[1], 3));
    rig.crash(With::Token).await;
    subscribe(&rig);
    rig.start();
    until("is at the second", || {
        rig.asked_discogs()
            .contains(&release(edition(numbers[1], 3)))
    })
    .await;
    // The first is in, and waits for the other.
    assert!(!told(&rig));
    drop(held);
    until("told", || told(&rig)).await;
    rig.settled(2).await;

    say_again(&rig);
    rig.pass_time(TELL_EVERY / 3).await;
    say_again(&rig);
    rig.pass_time(TELL_EVERY / 3).await;
    assert!(!told(&rig));
    rig.pass_time(TELL_EVERY / 3).await;
    until("told once more", || told(&rig)).await;
    rig.core.crediting().wake();
    rig.pass_time(HOUR).await;
    assert!(!told(&rig));
    rig.stop().await;
}

/// Whoever looks at an album is told of it at once. What else has changed can
/// wait.
#[tokio::test]
async fn album_that_is_looked_at_is_told_at_once() {
    let mut rig = Rig::started(3, With::NoToken);
    rig.settled(3).await;
    let (numbers, releases) = by_age(&rig);
    let held = [2, 3].map(|nth| rig.discogs.hold(edition(numbers[1], nth)));
    let [second, third] = held;
    rig.crash(With::Token).await;
    subscribe(&rig);
    rig.start();
    let is_asked = |rig: &Rig, nth| {
        let edition = release(edition(numbers[1], nth));
        rig.asked_discogs().contains(&edition)
    };
    until("is at the second album", || is_asked(&rig, 2)).await;
    // They were told of something else only now.
    lock(&rig.core.crediting().known).told_at = Some(Instant::now());
    credits(&rig, &releases[&numbers[2]]);
    assert!(!told(&rig));
    drop(second);
    until("went on with the second album", || is_asked(&rig, 3)).await;
    assert!(told(&rig));
    drop(third);
    rig.settled(3).await;
    rig.pass_time(TELL_EVERY / 2).await;
    assert!(!told(&rig));
    rig.pass_time(TELL_EVERY / 2).await;
    until("told of the others", || told(&rig)).await;
    rig.stop().await;
}

/// A service's trouble changes what is told of an album too, though nothing is
/// stored for it: a refusal, a failure, and the end of its hour.
#[tokio::test]
async fn trouble_and_its_end_are_told() {
    for (status, state) in [(401, "token_refused"), (400, "failed")] {
        let mut rig = Rig::started(1, With::NoToken);
        rig.settled(1).await;
        rig.crash(With::Token).await;
        let third = edition(1, 3);
        rig.discogs.refuse(third, status, &[]);
        subscribe(&rig);
        let release = releases(&rig)[&1].clone();
        assert_eq!(states(&credits(&rig, &release))[1], "waiting");
        rig.start();
        until("told", || told(&rig)).await;
        rig.settled(1).await;
        assert_eq!(states(&credits(&rig, &release))[1], state);
        if state == "failed" {
            let held = rig.discogs.hold_versions(master(1), 1);
            let asked = rig.asked_discogs().len();
            rig.pass_time(HOUR).await;
            until("asked again", || rig.asked_discogs().len() > asked).await;
            assert_eq!(states(&credits(&rig, &release))[1], "waiting");
            assert!(told(&rig));
            drop(held);
        }
        rig.settled(1).await;
        rig.stop().await;
    }
}

/// An edition is of several albums when their masters name it. What is read of
/// it for one changes the page of the other, though that has failed itself.
#[tokio::test]
async fn album_changes_with_an_edition_that_it_shares() {
    let mut rig = Rig::new(2, With::Token);
    let shared = 70_019_999;
    let print = |name: &str| {
        let mut printed: Value = serde_json::from_str(&printed(1, shared, 3)).unwrap();
        printed["extraartists"] =
            json!([{"id": 62, "name": name, "anv": "", "role": "Drums", "tracks": ""}]);
        printed.to_string()
    };
    rig.discogs.release(shared, &print("Tom Reed"));
    for n in 1..=2 {
        let listed = [(edition(n, 1), 1987), (shared, 1988)];
        rig.discogs.versions(master(n), 1, &versions(&listed));
    }
    rig.start();
    rig.settled(2).await;
    let (numbers, releases) = by_age(&rig);
    let newest = &releases[&numbers[0]];
    assert_eq!(names(&credits(&rig, newest)), ["Tom Reed"]);
    let rev = |rig: &Rig| rig.read().albums[0].rev;
    let before = rev(&rig);

    rig.old_reader("discogs");
    rig.discogs.release(shared, &print("Tom Reeve"));
    rig.discogs
        .refuse_versions_once(master(numbers[0]), 1, 400, &[]);
    rig.restart(With::Token).await;
    rig.settled(2).await;
    assert!(is_complete_but_for_time(&rig));
    assert_eq!(names(&credits(&rig, newest)), ["Tom Reeve"]);
    // That is what clients are told by.
    assert!(rev(&rig) > before);
    rig.stop().await;
}

/// Two copies of an album that are matched to one release have one set of
/// credits.
#[tokio::test]
async fn releases_with_one_match_have_the_same_credits() {
    let mut rig = Rig::started(2, With::NoToken);
    rig.settled(2).await;
    let both: Vec<String> = releases(&rig).into_values().collect();
    rig.crash(With::Token).await;
    rig.tamper(&format!(
        "UPDATE release_identification SET edition_value = '{}'",
        release_id(1)
    ));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 4);
    let pages = [0, 1].map(|at| credits(&rig, &both[at]));
    assert_eq!(states(&pages[0]), ["fetched", "fetched"]);
    assert_eq!(pages[0]["providers"], pages[1]["providers"]);
    rig.stop().await;
}

/// What the answer says of the match is what the commands about it take.
#[tokio::test]
async fn match_is_refused_and_put_back_by_what_the_answer_says() {
    let rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    let release = releases(&rig)[&1].clone();
    let row = |rig: &Rig| credits(rig, &release)["identification"].clone();
    let matched = row(&rig);
    let command = |byte| CommandId::from(Id::from_bytes([byte; 16]));
    let refused = rig.call(
        "identification.refuse",
        json!({"commandId": command(0x94), "releaseId": release, "seen": matched["seen"],
            "named": matched["matched"]["edition"]}),
    );
    assert_ne!(row(&rig)["outcome"], "attached");
    let undo = |byte, decision: &Value| {
        let params = json!({"commandId": command(byte), "decisionId": decision});
        rig.call("identification.undo", params)
    };
    undo(0x95, &refused["decisionId"]);

    until("matched again", || row(&rig)["outcome"] == "attached").await;
    let matched = row(&rig);
    let params = json!({
        "commandId": command(0x96), "releaseId": release, "seen": matched["seen"],
        "mode": "accept", "named": matched["matched"]["edition"],
    });
    let request = Request {
        id: RequestId::Number(1),
        method: "identification.choose".to_owned(),
        params: Some(params),
    };
    let (core, session) = (Arc::clone(&rig.core), Arc::clone(&rig.session));
    let answer = Core::dispatch_request_async(core, session, request).await;
    assert!(matches!(answer, Frame::Response(response) if response.outcome.is_ok()));
    let chosen = row(&rig);
    assert_eq!(chosen["outcome"], "chosen");
    let undone = undo(0x97, &chosen["choiceDecisionId"]);
    assert_eq!(undone["undoesDecisionId"], chosen["choiceDecisionId"]);
    assert_ne!(row(&rig)["outcome"], "chosen");
    rig.stop().await;
}

/// The code that a read of this album is refused with.
fn refusal(rig: &Rig, method: &str, album: &Value) -> Option<ritornel_contract::ErrorCode> {
    let request = Frame::Request(Request {
        id: RequestId::Number(1),
        method: method.to_owned(),
        params: Some(json!({ "ref": album })),
    });
    let Some(Frame::Response(response)) = rig.core.dispatch(&rig.session, request) else {
        panic!("a request gets a response");
    };
    response.outcome.err().map(|refused| refused.data.code)
}

/// Naming the same release again looks it up and chooses nothing. What it says
/// by now is kept, and clients are told.
#[tokio::test]
async fn choice_that_is_refused_tells_of_the_release_it_looked_up() {
    let mut rig = Rig::new(1, With::NoToken);
    credited(&rig, 1);
    rig.start();
    rig.settled(1).await;
    look_up(&rig, 0x9a, &release_id(1)).await;
    rig.settled(1).await;
    let id = only_release(&rig);
    assert_eq!(names(&credits(&rig, &id)), ["Ada Quill"]);
    rig.pass_time(HOUR).await;
    subscribe(&rig);
    told(&rig);
    rig.musicbrainz.release(&release_id(1), &described(1, &[]));
    let refused = try_look_up(&rig, 0x9b, &release_id(1)).await.unwrap_err();
    let reason = refused.reason();
    assert_eq!(reason, Some(ritornel_contract::ErrorReason::AlreadyChosen));
    rig.pass_time(TELL_EVERY).await;
    until("told", || told(&rig)).await;
    assert_eq!(names(&credits(&rig, &id)), [""; 0]);
    rig.stop().await;
}

/// An album is found by all that `albums.get` finds it by, and no more.
#[tokio::test]
async fn album_is_found_as_its_page_is() {
    let mut rig = Rig::started(2, With::NoToken);
    rig.settled(2).await;
    let releases = releases(&rig);
    let of = |n: u32| json!({"type": "release", "id": releases[&n]});
    let page = rig.call("albums.get", json!({"ref": of(1)}));
    let group = json!({"type": "release_group", "id": page["releaseGroupId"]});
    let by_group = rig.call("albums.credits", json!({ "ref": group }));
    assert_eq!(by_group["releaseId"], json!(releases[&1]));
    assert_eq!(by_group, credits(&rig, &releases[&1]));
    rig.halt().await;

    let row = |n: u32| {
        let id: ReleaseId = releases[&n].parse().unwrap();
        format!(
            "(SELECT id FROM release WHERE hex(public_uuid) = '{}')",
            hex(Id::from(id))
        )
    };
    // The second became the first.
    rig.tamper(&format!(
        "INSERT INTO entity_successor (entity_id, successor_id, kind, rev)
         VALUES ({}, {}, 'release', 1)",
        row(2),
        row(1)
    ));
    assert_eq!(
        credits(&rig, &releases[&2])["releaseId"],
        by_group["releaseId"]
    );
    // Nothing is left of it.
    rig.tamper(&format!(
        "UPDATE release SET tile_key = NULL WHERE id = {}",
        row(1)
    ));
    let not_found = Some(ritornel_contract::ErrorCode::NotFound);
    for n in [1, 2] {
        for method in ["albums.get", "albums.credits"] {
            assert_eq!(refusal(&rig, method, &of(n)), not_found, "{method}");
        }
    }
}

fn hex(id: Id) -> String {
    id.as_bytes()
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect()
}

#[tokio::test]
async fn album_that_is_not_there_is_not_found() {
    let rig = Rig::new(1, With::NoLookups);
    let unknown = ReleaseId::from(Id::from_bytes([9; 16]));
    let refused = refusal(
        &rig,
        "albums.credits",
        &json!({"type": "release", "id": unknown}),
    );
    assert_eq!(refused, Some(ritornel_contract::ErrorCode::NotFound));
}
