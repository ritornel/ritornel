//! What is asked again and what is not, once something went wrong: a new
//! reader, a restart, a service out of order, or a match that goes.

use super::*;

/// The releases that Discogs was asked about, each once.
fn asked_releases(rig: &Rig) -> BTreeSet<String> {
    let asked = rig.asked_discogs().into_iter();
    asked
        .filter(|path| path.starts_with("/releases/"))
        .collect()
}

/// The first page of a list whose second page is gone.
fn list_that_changed() -> String {
    let rows: Vec<Value> = (0..100)
        .map(|nth| {
            json!({"id": 80_000_000 + nth, "major_formats": ["CD"], "country": "UK",
                "released": "1987"})
        })
        .collect();
    let pagination = json!({"page": 1, "pages": 2, "per_page": 100, "items": 150});
    json!({"pagination": pagination, "versions": rows}).to_string()
}

pub(super) fn linked_with_master(n: u64) -> [String; 2] {
    [
        format!("release/{}", edition(n, 1)),
        format!("master/{}", master(n)),
    ]
}

/// What was read once is not given up for a page of an error, for the word that
/// there is no such release, or for an outage. Only the last is asked again.
#[tokio::test]
async fn good_document_outlives_any_other_answer() {
    let second = edition(1, 2);
    type Answer = fn(&FakeDiscogs, u64);
    let answers: [(&str, Answer); 3] = [
        ("unreadable", |fake, id| fake.release(id, UNREADABLE)),
        ("absent", |fake, id| {
            fake.refuse(id, 404, &[("Content-Type", "application/json")]);
        }),
        ("busy", |fake, id| fake.refuse(id, 503, &[])),
    ];
    for (what, answer) in answers {
        let mut rig = Rig::started(1, With::Token);
        rig.settled(1).await;
        let before = rig.stored("discogs:release", second).unwrap();
        assert!(before.is_some());
        rig.old_reader("discogs");
        answer(&rig.discogs, second);
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(
            rig.stored("discogs:release", second).unwrap(),
            before,
            "{what}"
        );
        assert_eq!(is_complete(&rig), what != "busy", "{what}");
        let asked = rig.asked_discogs().len();
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(rig.asked_discogs().len() == asked, what != "busy", "{what}");
        rig.stop().await;
    }
}

/// So it is with the release that names the editions, which stay.
#[tokio::test]
async fn good_release_outlives_a_reply_that_cannot_be_read() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    let editions = rig.editions(1);
    rig.old_reader("musicbrainz");
    rig.musicbrainz
        .release(&release_id(1), &json!({"title": ""}));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert!(is_complete(&rig));
    let kept = rig.stored("musicbrainz:release", release_id(1));
    assert_eq!(kept.unwrap().unwrap().title, "Album 1");
    assert_eq!(rig.editions(1), editions);
    rig.stop().await;
}

/// The choice before stands until another is made, and what turned out to be of
/// no use is never in it.
#[tokio::test]
async fn choice_stands_until_the_next_one() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.discogs.release(first, UNREADABLE);
    rig.start();
    rig.settled(1).await;
    let others = Some(vec![edition(1, 2), edition(1, 3)]);
    assert_eq!(rig.editions(1), others);
    // The next reader can read it, and it is another album. The list fails.
    rig.discogs.release(first, &printed(1, first, 4));
    rig.old_reader("discogs");
    for _ in 0..2 {
        rig.discogs.refuse_versions_once(master(1), 1, 400, &[]);
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(rig.editions(1), others);
        assert!(!is_complete(&rig));
    }
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), others);
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// Another album with the same track list, as Discogs describes it.
pub(super) fn misprinted(id: u64) -> String {
    let mut printed: Value = serde_json::from_str(&printed(1, id, 3)).unwrap();
    printed["title"] = json!("Distant Shore");
    printed.to_string()
}

/// The list of the album may give another edition that was merged into the one
/// that misleads. Its reply says so, and nothing is asked for in its place.
#[tokio::test]
async fn rejected_link_does_not_return_under_a_listed_id() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    let other = misprinted(first);
    rig.discogs.release(first, &other);
    rig.discogs.release(second, &other);
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![third]));
    let asked = [release(first), list(1), release(second), release(third)];
    assert_eq!(rig.asked_discogs(), asked);
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// What a link turns out to be is known before the list is there. The others
/// stay when that fails.
#[tokio::test]
async fn misleading_link_leaves_the_choice_that_stands() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    rig.discogs.release(first, &misprinted(first));
    rig.discogs.refuse_versions_once(master(1), 1, 400, &[]);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![second, third]));
    assert!(!is_complete(&rig));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![second, third]));
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// What is stored tells the linked edition from those that the album's list
/// gave. It is none of them once it turns out to be another album, be the list
/// there or not.
#[tokio::test]
async fn choice_says_which_edition_is_the_linked_one() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.linked_edition(), Some(first));
    rig.discogs.release(first, &misprinted(first));
    rig.discogs.refuse_versions_once(master(1), 1, 400, &[]);
    rig.old_reader("discogs");
    for is_complete in [false, true] {
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(super::is_complete(&rig), is_complete);
        assert_eq!(rig.editions(1), Some(vec![second, third]));
        assert_eq!(rig.linked_edition(), None);
    }
    rig.discogs.release(first, &printed(1, first, 3));
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    assert_eq!(rig.linked_edition(), Some(first));
    rig.stop().await;
}

/// Editions are chosen by what the release links to and by its pressing. When a
/// listener has it looked up again and either has changed there, so may they.
#[tokio::test]
async fn release_that_leads_elsewhere_has_its_editions_chosen_again() {
    let linked = |to: u64| described(1, &[format!("release/{to}")]);
    let mut elsewhere = linked(edition(1, 1));
    elsewhere["country"] = json!("JP");
    let other = edition(2, 4);
    let mut printed: Value = serde_json::from_str(&printed(1, other, 3)).unwrap();
    printed["master_id"] = json!(master(2));
    let all = [1, 2, 3].map(|nth| edition(1, nth)).to_vec();
    let changes = [
        (linked(edition(1, 1)), vec![], all.clone()),
        (elsewhere, vec![list(1)], all),
        (linked(other), vec![release(other), list(2)], vec![other]),
    ];
    for (release, expected, editions) in changes {
        let mut rig = Rig::started(1, With::Token);
        rig.settled(1).await;
        rig.discogs.release(other, &printed.to_string());
        rig.discogs
            .versions(master(2), 1, &versions(&[(other, 1987)]));
        rig.musicbrainz.release(&release_id(1), &release);
        let asked = (rig.asked().len(), rig.asked_discogs().len());
        look_up(&rig, 0x91, &release_id(1)).await;
        rig.settled(1).await;
        // All of it is there, so another run asks for none of it.
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(rig.asked().len(), asked.0 + 1);
        assert_eq!(rig.asked_discogs()[asked.1..], expected);
        assert_eq!(rig.editions(1), Some(editions));
        assert!(is_complete(&rig));
        rig.stop().await;
    }
}

/// An album whose three editions are in, and of which the next reader is listed
/// the first and a fourth that Discogs does not give.
async fn with_a_fourth_that_fails() -> Rig {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    let [first, fourth] = [1, 4].map(|nth| edition(1, nth));
    rig.discogs
        .versions(master(1), 1, &versions(&[(first, 1987), (fourth, 1988)]));
    rig.discogs.refuse(fourth, 400, &[]);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    rig
}

/// The editions that an album has are not given up for others that are not in.
#[tokio::test]
async fn choice_waits_for_its_last_edition() {
    let rig = with_a_fourth_that_fails().await;
    let [first, second, third, fourth] = [1, 2, 3, 4].map(|nth| edition(1, nth));
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    assert!(!is_complete(&rig));
    rig.discogs.release(fourth, &printed(1, fourth, 3));
    rig.pass_time(HOUR).await;
    until("chosen", || is_complete(&rig)).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, fourth]));
    rig.stop().await;
}

/// A crash in the middle of it leaves the choice before too, and costs one more
/// list and what was under way.
#[tokio::test]
async fn choice_that_was_cut_off_is_worked_out_again() {
    let mut rig = with_a_fourth_that_fails().await;
    let [first, second, third, fourth] = [1, 2, 3, 4].map(|nth| edition(1, nth));
    rig.discogs.release(fourth, &printed(1, fourth, 3));
    let held = rig.discogs.hold(fourth);
    let asked = rig.asked_discogs().len();
    rig.restart(With::Token).await;
    until("asked for it", || rig.asked_discogs().len() == asked + 2).await;
    rig.crash(With::Token).await;
    assert_eq!(rig.editions(1), Some(vec![first, second, third]));
    rig.start();
    until("asked again", || rig.asked_discogs().len() == asked + 4).await;
    drop(held);
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![first, fourth]));
    let again = [list(1), release(fourth), list(1), release(fourth)];
    assert_eq!(rig.asked_discogs()[asked..], again);
    rig.stop().await;
}

/// A server of another version may have read one edition and not come to choose.
/// Its document is not this reader's, though the choice is.
#[tokio::test]
async fn edition_that_another_reader_asked_about_is_asked_for_again() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    let second = edition(1, 2);
    rig.tamper(&format!(
        "UPDATE credit_document SET asked_version = 1 WHERE value = '{second}'"
    ));
    let asked = rig.asked_discogs().len();
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs()[asked..], [list(1), release(second)]);
    rig.stop().await;
}

/// The release names the editions. While nothing of it can be read, none is
/// chosen and Discogs is not asked.
#[tokio::test]
async fn nothing_is_chosen_without_a_release_to_go_by() {
    type Answer = fn(&FakeMusicBrainz);
    let answers: [(&str, Answer); 2] = [
        ("absent", |fake| fake.refuse(&release_id(1), 404)),
        ("unreadable", |fake| {
            fake.release(&release_id(1), &json!({"title": ""}));
        }),
    ];
    for (what, answer) in answers {
        let mut rig = Rig::started(1, With::NoToken);
        rig.settled(1).await;
        rig.tamper("DELETE FROM credit_document");
        answer(&rig.musicbrainz);
        rig.restart(With::Token).await;
        rig.settled(1).await;
        let said = outcome(&rig, "musicbrainz:release", release_id(1));
        assert_eq!(said.as_deref(), Some(what));
        assert_eq!(rig.editions(1), None, "{what}");
        let left = rig
            .core
            .with_library(|_, library| left(&rig.core, library).unwrap().0);
        assert_eq!(left.unwrap().again, None, "{what}");
        assert_eq!(rig.asked_discogs(), [""; 0], "{what}");
        rig.stop().await;
    }
}

/// Puts something else in the place of what was found about this, as if the
/// reader of now had stored it.
pub(super) fn replace(rig: &Rig, of: Subject, body: &str) {
    let version = rig.read().documents[&of].version;
    let document = Document {
        of,
        snapshot: None,
        version,
        said: Said::Found(body.to_owned()),
    };
    rig.core
        .with_library(|_, library| store(library, vec![document]).unwrap())
        .unwrap();
}

/// What is stored and cannot be read is as if it had never been asked for, the
/// release of an album and a link of it alike.
#[tokio::test]
async fn damaged_document_is_asked_for_again() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    rig.crash(With::Token).await;
    let of_release = subject_of("musicbrainz:release", release_id(1));
    replace(&rig, of_release, "{}");
    rig.start();
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert_eq!((rig.asked().len(), rig.asked_discogs().len()), (2, 4));

    rig.crash(With::Token).await;
    let first = edition(1, 1);
    // A reader of now, which has yet to choose.
    replace(&rig, subject_of("discogs:release", first), "");
    rig.tamper("UPDATE credit_album SET basis = 'none'");
    rig.start();
    rig.settled(1).await;
    assert!(is_complete(&rig));
    assert_eq!(rig.asked_discogs()[4..], [release(first), list(1)]);
    rig.stop().await;
}

/// A linked edition that is asked for again may name another master. The editions
/// are chosen by that one, also when its list fails at first.
#[tokio::test]
async fn repaired_link_has_its_editions_chosen_again() {
    let mut rig = Rig::started(1, With::Token);
    rig.settled(1).await;
    let first = edition(1, 1);
    let mut repaired: Value = serde_json::from_str(&printed(1, first, 3)).unwrap();
    repaired["master_id"] = json!(master(2));
    rig.discogs.release(first, &repaired.to_string());
    rig.discogs
        .versions(master(2), 1, &versions(&[(first, 1987)]));
    rig.discogs.refuse_versions_once(master(2), 1, 400, &[]);
    rig.crash(With::Token).await;
    let of = subject_of("discogs:release", first);
    replace(&rig, of.clone(), "{}");
    lock(&rig.core.crediting().damaged).insert(of);
    let asked = rig.asked_discogs().len();
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs()[asked..], [release(first), list(2)]);
    assert!(!is_complete(&rig));
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs()[asked + 2..], [list(2)]);
    assert_eq!(rig.editions(1), Some(vec![first]));
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// Bytes that are no text at all are a damaged document too, and no failure of
/// the database. Any answer takes their place.
#[tokio::test]
async fn damaged_bytes_are_asked_for_again() {
    // The start of a frame, a frame of what is no text, and no frame.
    for bytes in ["X'28B52FFD'", "zstd_compress(X'FF')", "X'00'"] {
        let mut rig = Rig::started(1, With::Token);
        rig.settled(1).await;
        rig.crash(With::Token).await;
        let second = edition(1, 2);
        let damage = format!(
            "UPDATE credit_document SET document_zstd = {bytes}
             WHERE source = 'musicbrainz' OR value = '{second}'"
        );
        rig.core
            .with_library(|_, library| {
                library
                    .run_on_writer_for_test(move |connection| Ok(connection.execute(&damage, [])?))
            })
            .unwrap()
            .unwrap();
        assert_eq!(rig.stored("discogs:release", second), Some(None));
        rig.tamper("UPDATE credit_album SET basis = 'none'");
        rig.discogs.release(second, UNREADABLE);
        rig.old_reader("discogs");
        rig.start();
        rig.settled(1).await;
        assert!(is_complete(&rig));
        assert_eq!(rig.asked().len(), 2);
        assert!(is_unread(&rig, "discogs:release", second));
        rig.stop().await;
    }
}

/// A document in another format is asked for again, and one that says less does
/// not take its place while it can be read. Once it cannot be, any may.
#[tokio::test]
async fn document_in_another_format_is_asked_for_again() {
    let second = edition(1, 2);
    let of = || subject_of("discogs:release", second);
    for is_readable in [true, false] {
        let mut rig = Rig::started(1, With::Token);
        rig.settled(1).await;
        rig.crash(With::Token).await;
        let before = rig.stored("discogs:release", second).unwrap();
        if !is_readable {
            replace(&rig, of(), r#"{"format":0,"title":"Album 1"}"#);
        }
        // The number has both versions in it, and that of the format is last.
        rig.tamper("UPDATE credit_document SET asked_version = asked_version - 1");
        rig.discogs.release(second, UNREADABLE);
        let asked = rig.asked_discogs().len();
        rig.start();
        rig.settled(1).await;
        assert!(is_complete(&rig));
        assert_eq!(asked_releases(&rig).len(), 3);
        assert_eq!(rig.asked_discogs().len(), asked + 4);
        let now = rig.stored("discogs:release", second).unwrap();
        assert_eq!(now, before.filter(|_| is_readable));
        assert_eq!(is_unread(&rig, "discogs:release", second), !is_readable);
        rig.stop().await;
    }
}

/// An ID as SQL writes its bytes.
fn hex(id: Id) -> String {
    ritornel_contract::hex::encode(id.as_bytes())
}

/// What a listener plays most is asked about first.
#[tokio::test]
async fn album_that_is_played_most_comes_first() {
    let mut rig = Rig::started(3, With::NoToken);
    rig.settled(3).await;
    let before = rig.read().albums;
    let [first, second, third] = [0, 1, 2].map(|at| before[at].release);
    rig.crash(With::NoToken).await;
    for (release, plays) in [(second, 2), (third, 7)] {
        let id = hex(release);
        rig.tamper(&format!(
            "UPDATE release SET plays = {plays} WHERE public_uuid = X'{id}'"
        ));
    }
    let albums = rig.read().albums.into_iter();
    let order: Vec<Id> = albums.map(|album| album.release).collect();
    assert_eq!(order, [third, second, first]);
}

impl Rig {
    /// The releases that are to be asked about now, in order.
    fn queue(&self) -> Vec<Id> {
        let left = self
            .core
            .with_library(|_, library| left(&self.core, library).unwrap().0);
        let queue = left.unwrap().now.into_iter();
        queue.map(|(_, album)| album.release).collect()
    }
}

/// Discogs may have the cover that an album lacks, or has only a small one of, and MusicBrainz
/// has none.
#[tokio::test]
async fn album_without_a_cover_comes_first_at_discogs() {
    let mut rig = Rig::started(5, With::NoToken);
    rig.settled(5).await;
    let albums = rig.read().albums;
    rig.crash(With::Token).await;
    let releases = [0, 1, 2, 3, 4].map(|at| albums[at].release);
    let [own, shown, hidden, artless, small] = releases;
    let row = |release: Id| {
        format!(
            "(SELECT id FROM entity WHERE public_uuid = X'{}')",
            hex(release)
        )
    };
    for (release, plays) in releases.into_iter().zip([9, 8, 7, 2, 1]) {
        let row = row(release);
        rig.tamper(&format!(
            "UPDATE release SET plays = {plays} WHERE id = {row}"
        ));
    }
    rig.tamper(&format!(
        "INSERT INTO image
           (id, public_uuid, content_hash, mime_type, width, height, size_bytes, rev)
         VALUES (1, randomblob(16), randomblob(32), 'image/png', 300, 300, 100, 1),
           (2, randomblob(16), randomblob(32), 'image/png', 299, 299, 100, 1);
         UPDATE release SET display_image_id = 1 WHERE id = {};
         UPDATE release SET display_image_id = 2 WHERE id = {};",
        row(own),
        row(small)
    ));
    for (release, override_own, image, source) in
        [(shown, 0, "1", "'tin'"), (hidden, 1, "NULL", "NULL")]
    {
        rig.tamper(&format!(
            "INSERT INTO artwork_display
               (subject_kind, subject_key, entity_id, override_own, image_id, source, reference,
                edition_unsure, shown_at_ms, rev)
             VALUES ('album_cover', '{release}', {}, {override_own}, {image}, {source}, {source},
                0, 0, 1)",
            row(release)
        ));
    }
    assert_eq!(rig.queue(), [artless, small, own, shown, hidden]);

    let crediting = rig.core.crediting();
    *lock(&crediting.looked_at) = Some(albums[2].to.clone());
    assert_eq!(rig.queue(), [hidden, artless, small, own, shown]);
    *lock(&crediting.looked_at) = None;

    // What failed comes after all else, whichever of it failed first.
    tokio::time::pause();
    for failed in [0, 3] {
        let key = ("discogs", albums[failed].to.clone());
        lock(&crediting.trouble).failed.insert(key, Instant::now());
        tokio::time::advance(HOUR).await;
    }
    assert_eq!(rig.queue(), [small, shown, hidden, artless, own]);

    rig.tamper("DELETE FROM credit_document");
    assert_eq!(rig.queue(), releases);
}

/// A source of editions beside Discogs, which has every release that is asked
/// for and lists none.
#[derive(Debug, Default)]
struct Press {
    asked: Mutex<Vec<String>>,
}

impl CreditSource for Press {
    fn description(&self) -> &ritornel_source::Description {
        &ritornel_source::Description {
            key: "press",
            name: "Press",
            pace: Duration::ZERO,
            concurrency: 1,
            backoff: &[],
        }
    }

    fn credit_description(&self) -> &'static ritornel_source::CreditDescription {
        &ritornel_source::CreditDescription {
            evidence: Evidence::Editions,
            supplies: &[],
            reader_version: 4,
        }
    }

    fn takes(&self, release: &ExternalId) -> bool {
        release.scheme == "press:release"
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        _: Priority,
    ) -> ritornel_source::BoxFuture<'a, Result<Option<ReleaseCredits>, SourceError>> {
        lock(&self.asked).push(release.value.clone());
        let mut found = ritornel_discogs::read_release(&printed(1, 1, 3)).unwrap();
        found.edition = release.clone();
        Box::pin(async { Ok(Some(found)) })
    }
}

/// Another source of editions has a choice of its own, and a document of its own
/// about whatever it is asked. Neither has the other asked again.
#[tokio::test]
async fn each_source_of_editions_keeps_its_own_choice() {
    let mut rig = Rig::started(1, With::NoToken);
    rig.settled(1).await;
    let of = subject_of("musicbrainz:release", release_id(1));
    let mut release = rig.stored(&of.id.scheme, &of.id.value).unwrap().unwrap();
    release.links.push(ExternalId::new("press:release", "7"));
    let version = rig.read().documents[&of].version;
    let description = ritornel_source::CreditDescription {
        evidence: Evidence::Recordings,
        supplies: &[],
        reader_version: version / 1_000,
    };
    let linked = documents(&of.source, &description, &of.id, Some(&release));
    rig.core
        .with_library(|_, library| store(library, linked).unwrap())
        .unwrap();

    let press = Arc::new(Press::default());
    let with_press = |rig: &mut Rig| {
        let mut services = services(&rig.musicbrainz, &rig.discogs, With::Token);
        let credits = services.providers.credits.as_mut().unwrap();
        credits
            .sources
            .push(Arc::clone(&press) as Arc<dyn CreditSource>);
        (rig.core, rig.session) = reopened(&rig.core, &rig.scratch, services);
        rig.start();
    };
    rig.halt().await;
    with_press(&mut rig);
    rig.settled(1).await;
    let choices = |rig: &Rig| rig.read().albums[0].choices.clone();
    let first = choices(&rig);
    assert_eq!(first.keys().collect::<Vec<_>>(), ["discogs", "press"]);
    assert_eq!(first["discogs"].documents.len(), 3);
    let id = identifier(&ExternalId::new("press:release", "7"));
    assert_eq!(first["press"].documents, [id]);
    assert!(first["press"].basis.contains("press 4001, revision "));
    assert_eq!(*lock(&press.asked), ["7"]);

    rig.old_reader("discogs");
    let basis = &first["press"].basis;
    rig.tamper(&format!(
        "UPDATE credit_album SET basis = '{basis}' WHERE source = 'press'"
    ));
    rig.halt().await;
    let asked = rig.asked_discogs().len();
    with_press(&mut rig);
    rig.settled(1).await;
    assert_eq!(choices(&rig), first);
    assert_eq!(rig.asked_discogs().len(), asked + 4);
    assert_eq!(*lock(&press.asked), ["7"]);
    rig.stop().await;
}

/// A link of no use counts for the eight that are asked about, wherever the
/// choice was cut off.
#[tokio::test]
async fn eight_releases_are_asked_about_whatever_becomes_of_them() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.discogs.release(first, &printed(1, first, 4));
    let all: Vec<(u64, u32)> = (1..=12).map(|nth| (edition(1, nth), 1987)).collect();
    rig.discogs.versions(master(1), 1, &versions(&all));
    let held = rig.discogs.hold(edition(1, 5));
    rig.start();
    until("asked for the fifth", || asked_releases(&rig).len() == 5).await;
    rig.restart(With::Token).await;
    drop(held);
    rig.settled(1).await;
    assert_eq!(rig.editions(1).unwrap().len(), 7);
    assert_eq!(asked_releases(&rig).len(), 8);
    // The list, and it and what was under way when it stopped once more.
    assert_eq!(rig.asked_discogs().len(), 8 + 1 + 2);
    rig.stop().await;
}

/// A master that is not there is not asked for again by the same reader.
#[tokio::test]
async fn missing_master_is_asked_for_once() {
    let mut rig = Rig::new(1, With::Token);
    let links = ["master/71".to_owned()];
    rig.musicbrainz
        .release(&release_id(1), &described(1, &links));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(Vec::new()));
    assert_eq!(
        outcome(&rig, "discogs:master", 71).as_deref(),
        Some("absent")
    );
    // Another choice, by a new reader of the release, needs no request there.
    rig.old_reader("musicbrainz");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs(), ["/masters/71/versions"]);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs().len(), 2);
    rig.stop().await;
}

/// Pages that do not make one list say nothing of the reader. They are asked
/// for again.
#[tokio::test]
async fn list_that_changes_between_pages_is_tried_again() {
    let mut rig = Rig::new(1, With::Token);
    rig.discogs.versions(master(1), 1, &list_that_changed());
    rig.start();
    rig.settled(1).await;
    assert_eq!(outcome(&rig, "discogs:master", master(1)), None);
    assert_eq!(rig.editions(1), None);
    let all = [(edition(1, 1), 1987), (edition(1, 2), 1988)];
    rig.discogs.versions(master(1), 1, &versions(&all));
    rig.pass_time(HOUR).await;
    until("chosen", || rig.editions(1).is_some()).await;
    rig.settled(1).await;
    assert_eq!(rig.editions(1).unwrap().len(), 2);
    rig.stop().await;
}

/// The page of this number of a list of a hundred editions a page.
fn page_of(page: u64, pages: u64, items: u64) -> String {
    let first = 80_000_000 + (page - 1) * 100;
    let rows: Vec<Value> = (first..80_000_000 + items.min(page * 100))
        .map(|id| json!({"id": id, "major_formats": ["CD"], "country": "UK", "released": "1987"}))
        .collect();
    let pagination = json!({"page": page, "pages": pages, "per_page": 100, "items": items});
    json!({"pagination": pagination, "versions": rows}).to_string()
}

/// A new reader that gets no list, as it cannot be read or is gone, keeps the
/// editions that the list before gave.
#[tokio::test]
async fn choice_without_a_list_keeps_the_editions_of_the_one_before() {
    let gone = r#"{"message": "The requested resource was not found."}"#;
    for (what, list) in [("unreadable", UNREADABLE), ("gone", gone)] {
        let mut rig = Rig::new(1, With::Token);
        let all: Vec<(u64, u32)> = (1..=8).map(|nth| (edition(1, nth), 1987)).collect();
        for (id, _) in &all {
            rig.discogs.release(*id, &printed(1, *id, 3));
        }
        rig.discogs.versions(master(1), 1, &versions(&all));
        rig.start();
        rig.settled(1).await;
        let chosen = rig.editions(1);
        assert_eq!(chosen.as_ref().unwrap().len(), 8);
        if what == "gone" {
            rig.discogs.no_versions(master(1));
        } else {
            rig.discogs.versions(master(1), 1, list);
        }
        rig.old_reader("discogs");
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert!(is_complete(&rig), "{what}");
        assert_eq!(rig.editions(1), chosen, "{what}");
        // It is not made again by the same reader.
        let asked = rig.asked_discogs().len();
        rig.restart(With::Token).await;
        rig.settled(1).await;
        assert_eq!(rig.asked_discogs().len(), asked, "{what}");
        rig.stop().await;
    }
}

/// One that no longer is the album leaves the choice all the same.
#[tokio::test]
async fn choice_without_a_list_drops_a_link_that_misleads() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.start();
    rig.settled(1).await;
    rig.discogs.release(first, &printed(1, first, 4));
    rig.discogs.versions(master(1), 1, UNREADABLE);
    rig.old_reader("discogs");
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let others = vec![edition(1, 2), edition(1, 3)];
    assert_eq!(rig.editions(1), Some(others));
    rig.stop().await;
}

/// A link that misleads is not taken from the list by the ID that it has now.
#[tokio::test]
async fn rejected_link_does_not_return_by_its_other_id() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, now] = [1, 2, 51].map(|nth| edition(1, nth));
    rig.musicbrainz
        .release(&release_id(1), &described(1, &linked_with_master(1)));
    rig.discogs.release(first, &printed(1, now, 4));
    rig.discogs.release(now, &printed(1, now, 4));
    let listed = [(now, 1986), (first, 1987), (second, 1988)];
    rig.discogs.versions(master(1), 1, &versions(&listed));
    rig.start();
    rig.settled(1).await;
    assert_eq!(rig.editions(1), Some(vec![second]));
    assert_eq!(rig.asked_discogs().len(), 3);
    rig.stop().await;
}

/// A link that was merged is one edition, whichever of its IDs is listed, and
/// one request of the eight, also when the choice is cut off.
#[tokio::test]
async fn merged_link_is_one_of_the_eight() {
    for is_cut_off in [false, true] {
        let mut rig = Rig::new(1, With::Token);
        let (first, now) = (edition(1, 1), edition(1, 51));
        rig.discogs.release(first, &printed(1, now, 3));
        rig.discogs.release(now, &printed(1, now, 3));
        let listed = [now].into_iter().chain((1..=12).map(|nth| edition(1, nth)));
        let listed: Vec<(u64, u32)> = listed.map(|id| (id, 1987)).collect();
        rig.discogs.versions(master(1), 1, &versions(&listed));
        let held = rig.discogs.hold(edition(1, 4));
        rig.start();
        until("asked for the fourth", || asked_releases(&rig).len() == 4).await;
        if is_cut_off {
            rig.restart(With::Token).await;
        }
        drop(held);
        rig.settled(1).await;
        let chosen: Vec<u64> = (1..=8).map(|nth| edition(1, nth)).collect();
        assert_eq!(rig.editions(1), Some(chosen));
        assert_eq!(asked_releases(&rig).len(), 8);
        assert!(!asked_releases(&rig).contains(&release(now)));
        rig.stop().await;
    }
}

/// The page reads what the link was tested by, and nothing that the service
/// says of it by another ID in the same choice.
#[tokio::test]
async fn link_is_read_as_it_was_tested() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, now] = [1, 2, 51].map(|nth| edition(1, nth));
    rig.discogs.release(first, &printed(1, now, 3));
    let listed = [(now, 1986), (first, 1987), (second, 1988)];
    rig.discogs.versions(master(1), 1, &versions(&listed));
    rig.start();
    rig.settled(1).await;
    // The next reader cannot read what the old ID gives, and what has the new
    // one is another album by now. The second edition was merged into the old.
    rig.discogs.release(first, UNREADABLE);
    rig.discogs.release(now, &printed(1, now, 4));
    rig.discogs.release(second, &printed(1, first, 4));
    rig.old_reader("discogs");
    let asked = rig.asked_discogs().len();
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let editions = rig.editions(1).unwrap();
    assert_eq!(editions, [first, second]);
    let read = rig.stored("discogs:release", first).unwrap().unwrap();
    assert_eq!(
        (read.tracks.len(), read.edition.value),
        (3, now.to_string())
    );
    let expected = [release(first), list(1), release(second)];
    assert_eq!(rig.asked_discogs()[asked..], expected);
    rig.stop().await;
}

/// The album that goes by this row's match is not this one.
fn refuse(rig: &Rig) {
    let row = rig.call("identification.list", json!({}))["identifications"][0].clone();
    let refusal = json!({
        "commandId": CommandId::from(Id::from_bytes([0x93; 16])), "releaseId": row["releaseId"],
        "seen": row["seen"], "named": row["matched"]["edition"],
    });
    rig.call("identification.refuse", refusal);
}

/// A list of several pages ends with the match too.
#[tokio::test]
async fn refused_match_ends_a_list_between_its_pages() {
    let mut rig = Rig::new(1, With::Token);
    for page in 1..=3 {
        let body = page_of(page as u64, 3, 201);
        rig.discogs.versions(master(1), page, &body);
    }
    let held = rig.discogs.hold_versions(master(1), 1);
    rig.start();
    until("asked for the list", || rig.asked_discogs().len() == 2).await;
    refuse(&rig);
    // It is over before the page comes.
    rig.settled(0).await;
    drop(held);
    rig.pass_time(HOUR).await;
    assert_eq!(rig.asked_discogs(), [release(edition(1, 1)), list(1)]);
    rig.stop().await;
}

/// So does a request that waits to be sent again.
#[tokio::test]
async fn refused_match_ends_a_request_that_waits_out_a_rest() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.refuse(first, 429, &[("Retry-After", "2")]);
    rig.start();
    until("asked for the first", || !rig.asked_discogs().is_empty()).await;
    refuse(&rig);
    rig.settled(0).await;
    // sleep: past the rest, after which it would be sent again.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.asked_discogs(), [release(first)]);
    rig.stop().await;
}

#[tokio::test]
async fn provider_cooldown_leaves_credits_pending_until_reset() {
    let mut rig = Rig::new(1, With::Token);
    let first = edition(1, 1);
    rig.discogs.refuse(first, 429, &[("Retry-After", "120")]);
    rig.start();
    until("asked Discogs", || !rig.asked_discogs().is_empty()).await;
    rig.settled(1).await;
    assert_eq!(rig.asked_discogs(), [release(first)]);
    assert!(
        rig.jobs()
            .iter()
            .all(|job| job.state == JobState::Succeeded)
    );
    assert!(
        !lock(&rig.core.crediting().trouble)
            .rests
            .contains_key("discogs")
    );
    rig.discogs.release(first, &printed(1, first, 3));
    rig.pass_time(Duration::from_secs(121)).await;
    until("editions after reset", || rig.editions(1).is_some()).await;
    rig.stop().await;
}

/// Discogs asks for a rest, again and again, with an album answered in between. What
/// the first job left of the albums is no new work.
#[tokio::test]
async fn repeated_cooldowns_leave_one_job() {
    let mut rig = Rig::new(3, With::Token);
    let headers = [("Retry-After", "120")];
    for n in 1..=3 {
        rig.discogs.refuse(edition(n, 1), 429, &headers);
    }
    rig.start();
    until("asked Discogs", || !rig.asked_discogs().is_empty()).await;
    rig.settled(3).await;
    let jobs = rig.jobs().len();
    let mut asked = rig.asked_discogs().len();
    assert_eq!(asked, 1);
    let mut answered = 0;
    for round in 0..6 {
        // Every other time the album that was refused is answered, and the next one
        // is refused.
        if round % 2 == 1 {
            let refused = rig.asked_discogs().pop().unwrap();
            let is_of = |n: &u64| refused == release(edition(*n, 1));
            let n = (1..=3).find(is_of).unwrap();
            let of = u32::try_from(n).unwrap();
            rig.discogs
                .release(edition(n, 1), &printed(of, edition(n, 1), 3));
            answered += 1;
        }
        rig.pass_time(Duration::from_secs(121)).await;
        let all_in = answered == 3;
        until("tried again", || {
            let is_asked = rig.asked_discogs().len() > asked;
            let covered = (1..=3).filter(|n| rig.editions(*n).is_some()).count();
            is_asked && covered == answered
        })
        .await;
        rig.settled(3).await;
        asked = rig.asked_discogs().len();
        assert_eq!(rig.jobs().len(), jobs, "round {round}");
        let failed = lock(&rig.core.crediting().trouble).failed.len();
        assert_eq!(failed, 0);
        assert_eq!(is_complete(&rig), all_in);
    }
    assert!(lock(&rig.core.crediting().trouble).deferred.is_empty());
    rig.stop().await;
}

/// The refusal that begins a cooldown is the fifth in a row, so it is an outage: the
/// job says so, and what it left has a job once Discogs answers.
#[tokio::test]
async fn outage_goes_before_a_cooldown() {
    let mut rig = Rig::new(3, With::Token);
    for n in 1..=3 {
        rig.discogs
            .refuse(edition(n, 1), 429, &[("Retry-After", "120")]);
    }
    let failed = SourceError::source("Discogs failed");
    for _ in 0..4 {
        note_answer(&rig.core, "discogs", false, Some(&failed));
    }
    rig.start();
    until("asked Discogs", || !rig.asked_discogs().is_empty()).await;
    rig.settled(3).await;
    let jobs = rig.jobs();
    assert_eq!((jobs[0].state, jobs[0].failed), (JobState::Failed, 0));
    let why = jobs[0].error.clone().unwrap();
    assert!(why.contains("429"), "{why}");
    assert!(lock(&rig.core.crediting().trouble).deferred.is_empty());
    rig.pass_time(Duration::from_secs(121)).await;
    assert_eq!(rig.asked_discogs().len(), 1);
    // The first try after the hour begins a cooldown too, and is no recovery yet.
    rig.pass_time(HOUR).await;
    until("tried again", || rig.asked_discogs().len() == 2).await;
    rig.settled(3).await;
    assert_eq!(rig.jobs().len(), jobs.len());
    for n in 1..=3 {
        let id = edition(n.into(), 1);
        rig.discogs.release(id, &printed(n, id, 3));
    }
    rig.pass_time(Duration::from_secs(121)).await;
    until("recovered", || (1..=3).all(|n| rig.editions(n).is_some())).await;
    rig.settled(3).await;
    assert_eq!(rig.jobs().len(), jobs.len() + 1);
    rig.stop().await;
}

/// The first answer after an outage is the last that Discogs has quota for. What the
/// outage left still has a job, once the cooldown ends.
#[tokio::test]
async fn recovery_that_spends_the_quota_still_has_a_job() {
    let mut rig = Rig::new(3, With::Token);
    let spent = [
        ("Content-Type", "application/json"),
        ("X-Discogs-Ratelimit-Remaining", "0"),
        ("Retry-After", "120"),
    ];
    for n in 1..=3 {
        rig.discogs.refuse(edition(n, 1), 404, &spent);
    }
    let failed = SourceError::source("Discogs failed");
    for _ in 0..5 {
        note_answer(&rig.core, "discogs", false, Some(&failed));
    }
    rig.start();
    rig.settled(3).await;
    let jobs = rig.jobs().len();
    assert!(rig.asked_discogs().is_empty());
    rig.pass_time(HOUR + Duration::from_secs(1)).await;
    until("answered", || rig.asked_discogs().len() == 1).await;
    rig.settled(3).await;
    {
        let trouble = lock(&rig.core.crediting().trouble);
        assert!(!trouble.out.contains("discogs") && trouble.deferred.is_empty());
    }
    assert_eq!((rig.asked_discogs().len(), rig.jobs().len()), (1, jobs));
    for n in 1..=3 {
        let id = edition(n.into(), 1);
        rig.discogs.release(id, &printed(n, id, 3));
    }
    rig.pass_time(Duration::from_secs(121)).await;
    until("recovered", || (1..=3).all(|n| rig.editions(n).is_some())).await;
    rig.settled(3).await;
    assert_eq!(rig.jobs().len(), jobs + 1);
    rig.stop().await;
}

/// The operator pauses Discogs while the request that begins a cooldown is under way.
#[tokio::test]
async fn pause_during_a_refusal_defers_no_album() {
    let mut rig = Rig::new(3, With::Token);
    let held = [1, 2, 3].map(|n| {
        rig.discogs
            .refuse(edition(n, 1), 429, &[("Retry-After", "120")]);
        rig.discogs.hold(edition(n, 1))
    });
    rig.start();
    until("asked Discogs", || !rig.asked_discogs().is_empty()).await;
    let pause = |on| {
        let paused = rig
            .core
            .with_stores(|stores| stores.server().pause_provider(Some("discogs"), on));
        paused.unwrap().unwrap();
    };
    pause(true);
    drop(held);
    rig.settled(3).await;
    let trouble = &rig.core.crediting().trouble;
    assert!(lock(trouble).provider.contains_key("discogs"));
    assert!(lock(trouble).deferred.is_empty());
    assert_eq!(rig.asked_discogs().len(), 1);
    rig.stop().await;
}

/// Failures in a row are counted from one job to the next.
#[tokio::test]
async fn failures_are_counted_across_jobs() {
    let mut rig = Rig::started(6, With::NoToken);
    rig.settled(6).await;
    rig.crash(With::Token).await;
    for n in 1..=6 {
        rig.discogs.refuse(edition(n, 1), 400, &[]);
    }
    // Three of them are no match yet, for the job before to end without them.
    rig.tamper(
        "UPDATE release_identification SET outcome = 'suggested'
         WHERE release_id IN (SELECT release_id FROM release_identification LIMIT 3)",
    );
    rig.start();
    rig.settled(3).await;
    assert_eq!(rig.asked_discogs().len(), 3);
    let jobs = rig.jobs().len();
    rig.tamper("UPDATE release_identification SET outcome = 'attached'");
    rig.core.crediting().wake();
    rig.settled(6).await;
    assert!(rig.jobs().len() > jobs);
    assert_eq!(rig.asked_discogs().len(), 5);
    rig.stop().await;
}

/// This many albums whose linked edition Discogs refuses, once a job has given
/// it up for the hour.
async fn with_discogs_down(albums: u32) -> Rig {
    let mut rig = Rig::new(albums, With::Token);
    for n in 1..=albums {
        rig.discogs.refuse(edition(n.into(), 1), 400, &[]);
    }
    rig.start();
    rig.settled(albums as usize).await;
    rig
}

/// Lets hours pass, in each of which five albums are tried.
async fn hours_pass(rig: &Rig, albums: usize, hours: usize) {
    for _ in 0..hours {
        let asked = rig.asked_discogs().len();
        rig.pass_time(HOUR).await;
        until("tried again", || rig.asked_discogs().len() == asked + 5).await;
        rig.settled(albums).await;
    }
}

/// An outage leaves the job that it began in, however long it lasts.
#[tokio::test]
async fn outage_leaves_one_job() {
    let rig = with_discogs_down(7).await;
    let jobs = rig.jobs().len();
    hours_pass(&rig, 7, 3).await;
    assert_eq!(rig.jobs().len(), jobs);
    rig.stop().await;
}

/// Once the service is back, a job says how far the albums are that it was never
/// asked about.
#[tokio::test]
async fn albums_that_an_outage_left_have_a_job() {
    let rig = with_discogs_down(12).await;
    let jobs = rig.jobs().len();
    hours_pass(&rig, 12, 1).await;
    for n in 1..=12 {
        let first = edition(n.into(), 1);
        rig.discogs.release(first, &printed(n, first, 3));
    }
    rig.pass_time(HOUR).await;
    until("fetched all", || {
        (1..=12).all(|n| rig.editions(n).is_some())
    })
    .await;
    rig.settled(12).await;
    let after = rig.jobs();
    assert_eq!(after.len(), jobs + 1);
    // All but the one that showed that the service is back.
    assert_eq!((after[0].done, after[0].failed), (11, 0));
    rig.stop().await;
}

/// One edition that always fails is tried each hour, with no job for it.
#[tokio::test]
async fn failure_that_lasts_leaves_one_job() {
    let mut rig = Rig::new(2, With::Token);
    rig.discogs.refuse(edition(1, 2), 400, &[]);
    rig.start();
    rig.settled(2).await;
    let jobs = rig.jobs().len();
    let asked = |rig: &Rig| {
        let asked = rig.asked_discogs().into_iter();
        asked.filter(|path| *path == release(edition(1, 2))).count()
    };
    for hour in 1..=3 {
        rig.pass_time(HOUR).await;
        until("tried again", || asked(&rig) == hour + 1).await;
        rig.settled(2).await;
    }
    assert_eq!(rig.jobs().len(), jobs);
    rig.stop().await;
}

/// A match that comes while something is tried again is new work, and has a job
/// as any other. The try does not take it along.
#[tokio::test]
async fn match_that_comes_during_a_try_has_a_job() {
    let mut rig = Rig::new(2, With::Token);
    let second = edition(1, 2);
    rig.discogs.refuse(second, 400, &[]);
    rig.start();
    rig.settled(2).await;
    let set = |outcome: &str| {
        rig.tamper(&format!(
            "UPDATE release_identification SET outcome = '{outcome}'
             WHERE edition_value = '{}'",
            release_id(2)
        ));
    };
    // The other album is no match yet, and was never asked about.
    set("suggested");
    rig.tamper(&format!(
        "DELETE FROM credit_album WHERE match_value = '{0}';
         DELETE FROM credit_document WHERE value = '{0}'",
        release_id(2)
    ));
    let (jobs, asked) = (rig.jobs().len(), rig.asked().len());
    let held = rig.discogs.hold(second);
    let tries = || {
        let asked = rig.asked_discogs().into_iter();
        asked.filter(|path| *path == release(second)).count()
    };
    let before = tries();
    rig.pass_time(HOUR).await;
    until("tried again", || tries() > before).await;
    assert_eq!(rig.jobs().len(), jobs);
    set("attached");
    rig.core.crediting().wake();
    drop(held);
    until("chosen for the other", || rig.editions(2).is_some()).await;
    rig.settled(2).await;
    let after = rig.jobs();
    assert_eq!((after.len(), rig.asked().len()), (jobs + 1, asked + 1));
    // Its release and its editions, and not what was tried again.
    assert_eq!((after[0].done, after[0].failed), (2, 0));
    rig.stop().await;
}

/// Two albums that are matched to the two IDs of one release are asked about at
/// once.
#[tokio::test]
async fn one_reply_serves_both_ids_of_a_merged_release() {
    let mut rig = Rig::started(2, With::NoToken);
    rig.settled(2).await;
    let ids: Vec<String> = rig
        .read()
        .albums
        .into_iter()
        .map(|album| album.to.value)
        .collect();
    rig.crash(With::NoToken).await;
    rig.tamper("DELETE FROM credit_document");
    // The one that is asked about first became the other.
    rig.musicbrainz.merge(&ids[0], &ids[1]);
    let asked = rig.asked().len();
    rig.start();
    rig.settled(2).await;
    assert_eq!(rig.asked()[asked..], ids);
    let of = |id: &String| rig.stored("musicbrainz:release", id).unwrap().unwrap();
    assert_eq!(of(&ids[0]), of(&ids[1]));
    rig.stop().await;
}

/// Eight albums, of which seven have yet to have their release asked about, and
/// MusicBrainz refuses each of them.
async fn with_musicbrainz_down() -> Rig {
    let mut rig = Rig::started(8, With::NoToken);
    rig.settled(8).await;
    rig.crash(With::Token).await;
    for n in 2..=8 {
        rig.musicbrainz.refuse(&release_id(n), 400);
        let id = release_id(n);
        rig.tamper(&format!("DELETE FROM credit_document WHERE value = '{id}'"));
    }
    rig
}

/// One service that is down is left alone after five requests, and the other
/// goes on.
#[tokio::test]
async fn one_service_goes_on_without_the_other() {
    let mut rig = with_musicbrainz_down().await;
    let asked = rig.asked().len();
    rig.start();
    rig.settled(8).await;
    assert_eq!(rig.asked().len() - asked, 5);
    assert_eq!(rig.asked_discogs().len(), 4);
    assert!(is_complete_but_for_time(&rig));
    // Nothing is chosen for an album before its release was asked about.
    let chosen = (1..=8).filter(|n| rig.editions(*n).is_some());
    assert_eq!(chosen.collect::<Vec<_>>(), [1]);
    let failed = rig
        .jobs()
        .into_iter()
        .find(|job| job.state == JobState::Failed);
    let error = failed.unwrap().error.unwrap();
    assert_eq!(error, "MusicBrainz will not take this request (400)");
    rig.stop().await;
}

/// It is left alone in the middle of an album too, which goes on where it was.
#[tokio::test]
async fn album_waits_while_its_service_is_left_alone() {
    let mut rig = Rig::new(1, With::Token);
    let all: Vec<(u64, u32)> = (1..=8).map(|nth| (edition(1, nth), 1987)).collect();
    rig.discogs.versions(master(1), 1, &versions(&all));
    for (id, _) in &all[1..] {
        rig.discogs.release(*id, UNREADABLE);
    }
    rig.start();
    rig.settled(1).await;
    // The linked one, the list, and five that cannot be read.
    assert_eq!(rig.asked_discogs().len(), 7);
    assert!(is_complete_but_for_time(&rig));
    rig.pass_time(HOUR).await;
    // The list again, and the last two.
    until("asked for the rest", || rig.asked_discogs().len() == 10).await;
    rig.settled(1).await;
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// Whether all that is left is to be asked later.
pub(super) fn is_complete_but_for_time(rig: &Rig) -> bool {
    let left = rig
        .core
        .with_library(|_, library| left(&rig.core, library).unwrap().0);
    let left = left.unwrap();
    left.now.is_empty() && left.again.is_some()
}

/// The hour of one service passes while the job is at work with the other. It
/// ends all the same, and what is left is asked for when its time comes.
#[tokio::test]
async fn job_ends_when_a_service_may_be_asked_again_meanwhile() {
    let mut rig = with_musicbrainz_down().await;
    let asked = rig.asked().len();
    let held = rig.discogs.hold(edition(1, 1));
    rig.start();
    until("asked Discogs", || !rig.asked_discogs().is_empty()).await;
    assert_eq!(rig.asked().len() - asked, 5);
    lock(&rig.core.crediting().trouble)
        .rests
        .insert("musicbrainz", Instant::now());
    drop(held);
    until("ended", || rig.jobs().iter().all(|job| job.state.ended())).await;
    rig.settled(8).await;
    assert_eq!(rig.asked_discogs().len(), 4);
    // The two that had not been asked about, and not the five that failed.
    assert_eq!(rig.asked().len() - asked, 7);
    rig.pass_time(HOUR).await;
    until("asked again", || rig.asked().len() - asked > 7).await;
    rig.settled(8).await;
    rig.stop().await;
}

/// An album whose hour passes while the job is at work with another is tried
/// again by it. The job lists it once, by what it failed for last.
#[tokio::test]
async fn album_that_fails_twice_in_a_job_is_listed_once() {
    let mut rig = Rig::new(2, With::Token);
    rig.discogs.refuse(edition(2, 1), 400, &[]);
    let held = rig.discogs.hold(edition(1, 1));
    rig.start();
    until("asked about both", || rig.asked_discogs().len() == 2).await;
    assert_eq!(rig.asked_discogs()[0], release(edition(2, 1)));
    rig.discogs.refuse(edition(2, 1), 405, &[]);
    lock(&rig.core.crediting().trouble).failed.clear();
    drop(held);
    rig.settled(2).await;
    let again = rig.asked_discogs().into_iter();
    assert_eq!(again.filter(|of| *of == release(edition(2, 1))).count(), 2);
    let job = rig.jobs().into_iter().find(|job| job.failed > 0).unwrap();
    assert_eq!(job.failed, 1);
    let job = ritornel_contract::JobId::from(job.public_id);
    let detail = rig.call("jobs.get", json!({"jobId": job}));
    let [failed] = &detail["failedItems"].as_array().unwrap()[..] else {
        panic!("{detail}");
    };
    let detail = failed["detail"].as_str().unwrap();
    assert!(detail.contains("(405)"), "{detail}");
    rig.stop().await;
}

/// Nothing more is asked about an album that was matched wrongly. What came
/// before stays.
#[tokio::test]
async fn refused_match_ends_what_is_asked_about_it() {
    let mut rig = Rig::new(1, With::Token);
    let [first, second, third] = [1, 2, 3].map(|nth| edition(1, nth));
    let held = rig.discogs.hold(second);
    rig.start();
    until("asked for the second", || rig.asked_discogs().len() == 3).await;
    refuse(&rig);
    rig.settled(0).await;
    drop(held);
    assert_eq!(rig.asked_discogs().len(), 3);
    assert!(rig.stored("discogs:release", first).is_some());
    // The request that was under way is dropped.
    for id in [second, third] {
        assert_eq!(rig.stored("discogs:release", id), None);
    }
    rig.stop().await;
}

/// A server that is stopped in order leaves its job to the next run, which
/// finishes it.
#[tokio::test]
async fn next_run_finishes_the_job_of_the_one_before() {
    let mut rig = Rig::new(1, With::Token);
    let held = rig.discogs.hold(edition(1, 2));
    rig.start();
    until("asked for the second", || rig.asked_discogs().len() == 3).await;
    rig.halt().await;
    let job = rig.jobs()[0].public_id;
    drop(held);
    rig.restart(With::Token).await;
    rig.settled(1).await;
    let jobs = rig.jobs();
    let finished = jobs.iter().find(|of| of.public_id == job).unwrap();
    assert_eq!(finished.state, JobState::Succeeded);
    assert!(is_complete(&rig));
    rig.stop().await;
}

/// Whether a release at MusicBrainz and one at Discogs, as their services give
/// them, are one album.
fn are_one(musicbrainz: &Value, discogs: &str) -> bool {
    let ours = ritornel_musicbrainz::read_release(&musicbrainz.to_string()).unwrap();
    let theirs = ritornel_discogs::read_release(discogs).unwrap();
    ritornel_engine::credit_sources::is_same_album(&ours, &theirs, &policy("")).is_ok()
}

/// MusicBrainz says beside the title that a record is live, and Discogs in it.
#[test]
fn live_record_is_linked_to_a_live_one() {
    let studio = described(1, &[]);
    let mut live = studio.clone();
    live["release-group"]["secondary-types"] = json!(["Live"]);
    let mut noted = studio.clone();
    noted["disambiguation"] = json!("live at the Harbour");
    let printed_studio = printed(1, edition(1, 1), 3);
    let printed_live = printed_studio.replace("Album 1", "Album 1 (Live)");
    assert!(are_one(&studio, &printed_studio));
    assert!(!are_one(&studio, &printed_live));
    for ours in [live, noted] {
        assert!(!are_one(&ours, &printed_studio));
        assert!(are_one(&ours, &printed_live));
    }
}

#[test]
fn length_that_musicbrainz_lacks_says_nothing_against_a_link() {
    let mut ours = described(1, &[]);
    ours["media"][0]["tracks"][1]["length"] = Value::Null;
    let theirs = printed(1, edition(1, 1), 3);
    assert!(are_one(&ours, &theirs));
    // Lengths of 75, 80 and 85 frames, of which the last is said to be longer.
    let longer = theirs.replacen("\"duration\":\"\"", "\"duration\":\"3:00\"", 1);
    assert!(!are_one(&ours, &longer));
}
