use std::sync::Arc;

use ritornel_source::Picture;
use ritornel_source::Priority::{self, Background, Interactive};
use ritornel_source::client::USER_AGENT;
use ritornel_source::fake::until;
use serde_json::json;
use tokio::time::Instant;

use super::*;
use crate::fake::FakeDiscogs;

const MOSS: u64 = 70010001;
const FERN: u64 = 70010002;
const GLASS: u64 = 70010003;
const ALBUM: u64 = 70020001;

fn token() -> Token {
    let env = |_: &str| Some("SENTINEL".to_owned());
    Token::find(env, std::path::Path::new("")).unwrap()
}

fn discogs(fake: &FakeDiscogs) -> Discogs {
    Discogs::new(&token(), Some(&fake.base_url())).unwrap()
}

fn release(id: u64) -> String {
    let release = json!({
        "id": id, "title": "Tin Weather", "artists": [], "extraartists": [], "tracklist": [],
        "formats": [],
    });
    release.to_string()
}

/// A page of a list of this many pages and editions, with these on it.
fn page(page: usize, pages: usize, items: usize, ids: impl IntoIterator<Item = u64>) -> String {
    let rows: Vec<_> = ids
        .into_iter()
        .map(|id| json!({"id": id, "major_formats": ["CD"], "country": "UK", "released": "1987"}))
        .collect();
    let pagination = json!({"page": page, "pages": pages, "per_page": 100, "items": items});
    json!({"pagination": pagination, "versions": rows}).to_string()
}

async fn ask(discogs: &Discogs, id: u64) -> Result<Option<ReleaseCredits>, Error> {
    let release = ExternalId::new(RELEASE, id.to_string());
    discogs.release_credits(&release, Interactive).await
}

async fn list(discogs: &Discogs, id: u64, priority: Priority) -> Result<Vec<String>, Error> {
    let master = ExternalId::new(MASTER, id.to_string());
    let source = discogs.editions().unwrap();
    let editions = source.editions_of(&master, priority).await?;
    let ids = editions
        .into_iter()
        .flatten()
        .map(|edition| edition.id.value);
    Ok(ids.collect())
}

/// The path of each request so far.
fn paths(fake: &FakeDiscogs) -> Vec<String> {
    fake.seen().into_iter().map(|seen| seen.path).collect()
}

#[tokio::test]
async fn release_is_one_request_with_the_token() {
    let fake = FakeDiscogs::start();
    fake.release(MOSS, &release(MOSS));
    let discogs = discogs(&fake);
    let found = ask(&discogs, MOSS).await.unwrap().unwrap();
    assert_eq!(found.title, "Tin Weather");
    let [seen] = &fake.seen()[..] else {
        panic!("not one request");
    };
    assert_eq!(seen.path, format!("/releases/{MOSS}"));
    assert_eq!(seen.authorization, "Discogs token=SENTINEL");
    assert_eq!(seen.user_agent, USER_AGENT);
}

#[tokio::test]
async fn unknown_release_or_master_is_nothing_there() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    assert_eq!(ask(&discogs, MOSS).await, Ok(None));
    let master = ExternalId::new(MASTER, ALBUM.to_string());
    let editions = discogs.editions_of(&master, Interactive).await;
    assert_eq!(editions, Ok(None));
    assert_eq!(fake.seen().len(), 2);
}

#[tokio::test]
async fn script_is_neither_a_release_nor_word_that_there_is_none() {
    let fake = FakeDiscogs::start();
    for status in [200, 404] {
        fake.release_as(MOSS, status, "text/javascript", &release(MOSS));
        let why = format!("Discogs's reply ({status}) was not JSON");
        assert_eq!(ask(&discogs(&fake), MOSS).await, Err(Error::source(why)));
    }
}

#[tokio::test]
async fn editions_are_read_across_pages() {
    let fake = FakeDiscogs::start();
    fake.versions(ALBUM, 1, &page(1, 3, 203, 1000..1100));
    fake.versions(ALBUM, 2, &page(2, 3, 203, 1100..1200));
    fake.versions(ALBUM, 3, &page(3, 3, 203, 1200..1203));
    let listed = list(&discogs(&fake), ALBUM, Interactive).await.unwrap();
    let expected: Vec<String> = (1000..1203).map(|id| id.to_string()).collect();
    assert_eq!(listed, expected);
    let asked = [1, 2, 3].map(|page| format!("/masters/{ALBUM}/versions?page={page}&per_page=100"));
    assert_eq!(paths(&fake), asked);
}

#[tokio::test]
async fn list_goes_on_when_a_page_is_refused_at_first() {
    let fake = FakeDiscogs::start();
    fake.versions(ALBUM, 1, &page(1, 2, 150, 1000..1100));
    fake.versions(ALBUM, 2, &page(2, 2, 150, 1100..1150));
    fake.refuse_versions_once(ALBUM, 2, 429, &[]);
    let listed = list(&discogs(&fake), ALBUM, Interactive).await.unwrap();
    assert_eq!(listed.len(), 150);
    let asked = [1, 2, 2].map(|page| format!("/masters/{ALBUM}/versions?page={page}&per_page=100"));
    assert_eq!(paths(&fake), asked);
}

#[tokio::test]
async fn list_that_is_not_whole_or_changes_is_a_failure() {
    let first = page(1, 2, 150, 1000..1100);
    let changed = "a list that changed between pages";
    for (second, why) in [
        (None, changed),
        // One edition fewer, which the pages hold between them.
        (Some(page(2, 2, 149, 1100..1149)), changed),
        // No second page any more, and as many as the first held.
        (Some(page(2, 1, 100, 0..0)), changed),
        (Some(page(2, 3, 150, 1100..1150)), changed),
        (
            Some(page(2, 2, 150, 1100..1149)),
            "a list without all its editions",
        ),
        (Some(page(2, 2, 150, 1099..1149)), "an edition listed twice"),
        (Some(first.clone()), "another page than the one asked for"),
    ] {
        let fake = FakeDiscogs::start();
        fake.versions(ALBUM, 1, &first);
        if let Some(second) = second {
            fake.versions(ALBUM, 2, &second);
        }
        let failed = list(&discogs(&fake), ALBUM, Interactive).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            format!("Discogs's versions reply is not as expected: {why}")
        );
        // Each page can be read, but for the last one here.
        assert_eq!(failed.is_unreadable(), why.starts_with("another page"));
    }
}

#[tokio::test]
async fn list_of_editions_has_100_pages_at_most() {
    let fake = FakeDiscogs::start();
    for nth in 1..=100 {
        let first = 100 * nth as u64;
        fake.versions(ALBUM, nth, &page(nth, 100, 10_000, first..first + 100));
    }
    let listed = list(&discogs(&fake), ALBUM, Interactive).await.unwrap();
    assert_eq!(listed.len(), 10_000);
}

#[tokio::test]
async fn first_page_that_cannot_be_right_is_the_last_asked_for() {
    let full = || 1000..1100;
    let wrong_totals = "more or fewer editions than its pages hold";
    let wrong_page = "another page than the one asked for";
    // Another size of page than was asked for, whatever it holds.
    let of_one = page(1, 2, 2, 1000..1002).replace(r#""per_page":100"#, r#""per_page":1"#);
    for (reply, why) in [
        (page(1, 101, 10_100, full()), "too many pages"),
        (page(1, 100, 10_001, full()), wrong_totals),
        (page(1, 100, 9_900, full()), wrong_totals),
        (page(1, 1, 101, full()), wrong_totals),
        (page(1, 2, 100, full()), wrong_totals),
        (page(1, 0, 0, 0..0), wrong_totals),
        (
            page(1, 100, 10_000, full().take(99).chain([1000])),
            "an edition listed twice",
        ),
        (
            page(1, 2, 101, 1000..1101),
            "more editions than a page holds",
        ),
        (
            page(1, 1, 10_001, 1000..11_001),
            "more editions than a page holds",
        ),
        (page(2, 2, 150, full()), wrong_page),
        (of_one, wrong_page),
    ] {
        let fake = FakeDiscogs::start();
        fake.versions(ALBUM, 1, &reply);
        let failed = list(&discogs(&fake), ALBUM, Interactive).await.unwrap_err();
        assert_eq!(
            failed.to_string(),
            format!("Discogs's versions reply is not as expected: {why}")
        );
        assert_eq!(fake.seen().len(), 1, "{why}");
    }
}

#[tokio::test]
async fn master_without_editions_has_an_empty_page() {
    let fake = FakeDiscogs::start();
    fake.versions(ALBUM, 1, &page(1, 1, 0, 0..0));
    let listed = list(&discogs(&fake), ALBUM, Interactive).await;
    assert_eq!(listed, Ok(Vec::new()));
}

#[tokio::test]
async fn busy_and_refused_requests_are_failures_without_the_token() {
    let fake = FakeDiscogs::start();
    fake.refuse(MOSS, 429, &[("Retry-After", "30")]);
    fake.refuse(FERN, 401, &[]);
    fake.release(GLASS, r#"{"id":"SENTINEL"}"#);
    let discogs = discogs(&fake);
    let busy = ask(&discogs, MOSS).await.unwrap_err();
    let rest = busy.retry_after().unwrap();
    assert!((29..=30).contains(&rest.as_secs()), "{rest:?}");
    // A client of its own, as that one now waits out the 30 seconds.
    let other = Discogs::new(&token(), Some(&fake.base_url())).unwrap();
    let failures = [
        busy,
        ask(&other, FERN).await.unwrap_err(),
        ask(&other, GLASS).await.unwrap_err(),
    ];
    assert_eq!(
        failures[1].to_string(),
        "Discogs refuses who is asking (401)"
    );
    let fakes = [format!("{fake:?}"), format!("{:?}", fake.seen())];
    let clients = [format!("{failures:?}"), format!("{discogs:?}")];
    for shown in clients.into_iter().chain(fakes) {
        assert!(!shown.contains("SENTINEL"), "{shown}");
    }
    let elsewhere = Discogs::new(&token(), Some("https://example.com/")).unwrap_err();
    assert!(!format!("{elsewhere:?}").contains("SENTINEL"));
}

#[tokio::test]
async fn only_a_number_of_the_right_scheme_is_sent() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    for (scheme, value) in [
        (MASTER, "70020001"),
        ("musicbrainz:release", "70010001"),
        (RELEASE, "0"),
        // The same release, but another ID as text.
        (RELEASE, "070010001"),
        (RELEASE, "12345678901234567890"),
        (RELEASE, ""),
        (RELEASE, "1/../2"),
        (RELEASE, "70010001?page=2"),
    ] {
        let release = ExternalId::new(scheme, value);
        let asked = discogs.release_credits(&release, Interactive);
        asked.await.unwrap_err();
    }
    let release = ExternalId::new(RELEASE, "70010001");
    let asked = discogs.editions_of(&release, Interactive);
    asked.await.unwrap_err();
    assert!(fake.seen().is_empty());
}

#[tokio::test(start_paused = true)]
async fn releases_and_versions_keep_one_pace() {
    let fake = FakeDiscogs::start();
    // The limits that Discogs itself is asked within.
    let authorization = token().authorization();
    let client = Client::on_loopback(&DESCRIPTION, &fake.base_url(), Some(&authorization));
    let discogs = Arc::new(Discogs {
        client: client.unwrap(),
    });
    let began = Instant::now();
    let millisecond = Duration::from_millis(1);
    for nth in 1..=4 {
        let source = Arc::clone(&discogs);
        let asking = tokio::spawn(async move {
            if nth % 2 == 1 {
                ask(&source, MOSS).await.map(drop)
            } else {
                list(&source, ALBUM, Interactive).await.map(drop)
            }
        });
        if nth > 1 {
            let opens = began + DESCRIPTION.pace * (nth - 1);
            // sleep: a paused clock moves only once every other task waits,
            // so a request that could start sooner has.
            tokio::time::sleep_until(opens - millisecond).await;
            assert_eq!(fake.seen().len(), nth as usize - 1);
            tokio::time::advance(millisecond).await;
        }
        until("ended the lookup", || asking.is_finished()).await;
        asking.await.unwrap().unwrap();
        assert_eq!(fake.seen().len(), nth as usize);
    }
    // No more than 60 start in any minute, with some to spare for one that
    // arrives sooner than it was sent, and none before the last ends.
    assert!(DESCRIPTION.pace * 60 > Duration::from_secs(62));
    assert_eq!(DESCRIPTION.concurrency, 1);
}

#[tokio::test]
async fn listener_goes_before_the_background() {
    let fake = FakeDiscogs::start();
    let discogs = Arc::new(discogs(&fake));
    let release = |id: u64, priority| {
        let discogs = Arc::clone(&discogs);
        async move {
            let release = ExternalId::new(RELEASE, id.to_string());
            discogs.release_credits(&release, priority).await.unwrap();
        }
    };
    let held = fake.hold(MOSS);
    let first = tokio::spawn(release(MOSS, Background));
    until("asked for the first", || fake.seen().len() == 1).await;
    // Poll in order before releasing the first request. The newer of the
    // two explicit requests goes first, then the older, then background.
    let (_, editions, _, _) = tokio::join!(
        biased;
        release(FERN, Background),
        list(&discogs, ALBUM, Interactive),
        release(GLASS, Interactive),
        async { drop(held) },
    );
    first.await.unwrap();
    editions.unwrap();
    let expected = [
        format!("/releases/{MOSS}"),
        format!("/releases/{GLASS}"),
        format!("/masters/{ALBUM}/versions?page=1&per_page=100"),
        format!("/releases/{FERN}"),
    ];
    assert_eq!(paths(&fake), expected);
}

#[tokio::test]
async fn stopped_source_asks_nothing() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    CreditSource::stop(&discogs);
    let stopped = ask(&discogs, MOSS).await.unwrap_err();
    assert_eq!(stopped.to_string(), "Discogs lookup stopped");
    assert!(fake.seen().is_empty());
}

#[tokio::test]
async fn page_of_editions_has_a_size_of_its_own() {
    let fake = FakeDiscogs::start();
    let padded = |bytes: usize| {
        let page = page(1, 1, 1, [1000]);
        let space = " ".repeat(bytes - page.len());
        format!("{page}{space}")
    };
    fake.versions(ALBUM, 1, &padded(1024 * 1024));
    let discogs = discogs(&fake);
    list(&discogs, ALBUM, Interactive).await.unwrap();
    fake.versions(ALBUM, 1, &padded(1024 * 1024 + 1));
    let failed = list(&discogs, ALBUM, Interactive).await.unwrap_err();
    assert_eq!(failed.to_string(), "Discogs's reply was too large");
}

#[test]
fn service_is_asked_at_its_own_pace() {
    let discogs = format!("{:?}", Discogs::new(&token(), None).unwrap());
    assert!(
        discogs.contains("pace: 1.1s, concurrency: 1, backoff: [15s, 30s, 60s], jitter: 500ms,"),
        "{discogs}"
    );
}

#[test]
fn declares_edition_evidence_by_release_id() {
    let discogs: &dyn CreditSource = &Discogs::new(&token(), None).unwrap();
    assert_eq!(discogs.description().key, "discogs");
    let declared = discogs.credit_description();
    assert_eq!(declared.evidence, Evidence::Editions);
    let takes = |scheme| discogs.takes(&ExternalId::new(scheme, "70010001"));
    assert!(takes("discogs:release") && !takes("discogs:master"));
    assert_eq!(declared.supplies, ["discogs:master"]);
    let editions = discogs.editions().unwrap();
    assert_eq!(editions.album_scheme(), "discogs:master");
}

#[test]
fn only_a_release_number_is_taken() {
    let discogs: &dyn CreditSource = &discogs(&FakeDiscogs::start());
    let takes = |scheme: &str, value: &str| discogs.takes(&ExternalId::new(scheme, value));
    for usable in ["1", "70010001", "1234567890123456789"] {
        assert!(takes(RELEASE, usable), "{usable}");
        assert!(!takes(MASTER, usable), "{usable}");
    }
    for unusable in [
        "",
        "not-a-number",
        "0",
        "070010001",
        "-1",
        "12345678901234567890",
    ] {
        assert!(!takes(RELEASE, unusable), "{unusable}");
    }
}

#[test]
fn release_and_master_have_a_page() {
    let fake = FakeDiscogs::start();
    let page = |scheme, value| discogs(&fake).page(&ExternalId::new(scheme, value));
    let expected = |path| Some(format!("https://www.discogs.com/{path}"));
    assert_eq!(page(RELEASE, "70010001"), expected("release/70010001"));
    assert_eq!(page(MASTER, "70020001"), expected("master/70020001"));
    assert_eq!(page("musicbrainz:release", "1"), None);
}

/// A release with these pictures, by address and whether each is the main one,
/// as it is read back from where it was stored.
fn with_pictures(edition: &ExternalId, pictures: &[(&str, bool)]) -> ReleaseCredits {
    let mut read = read_release(&release(MOSS)).unwrap();
    read.edition = edition.clone();
    let pictures = pictures.iter().map(|(name, is_primary)| Picture {
        address: format!("https://i.discogs.com/{name}.jpeg"),
        width: 600,
        height: 590,
        is_primary: *is_primary,
    });
    read.details.pictures = pictures.collect();
    read
}

#[tokio::test]
async fn main_picture_is_offered_without_a_request() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    let id = ExternalId::new(RELEASE, MOSS.to_string());
    let offer = |name: &str| PictureOffer {
        kind: PictureKind::AlbumCover,
        found_by: PictureKey::Id(id.clone()),
        reference: format!("https://i.discogs.com/{name}.jpeg"),
        address: format!("https://i.discogs.com/{name}.jpeg"),
        size: Some((600, 590)),
        credit: Some(PictureCredit {
            line: "Data provided by Discogs".to_owned(),
            link: Some(format!("https://www.discogs.com/release/{MOSS}")),
        }),
    };
    let marked = with_pictures(&id, &[("back", false), ("front", true)]);
    assert_eq!(discogs.offers_in(&marked), [offer("front")]);
    let unmarked = with_pictures(&id, &[("first", false), ("second", false)]);
    assert_eq!(discogs.offers_in(&unmarked), [offer("first")]);
    assert_eq!(discogs.offers_in(&with_pictures(&id, &[])), []);
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn picture_without_a_size_is_offered_without_one() {
    let discogs = discogs(&FakeDiscogs::start());
    let id = ExternalId::new(RELEASE, MOSS.to_string());
    let mut release = with_pictures(&id, &[("front", true)]);
    for (width, height) in [(0, 0), (600, 0), (0, 590)] {
        let picture = &mut release.details.pictures[0];
        (picture.width, picture.height) = (width, height);
        let offers = discogs.offers_in(&release);
        assert_eq!(offers.len(), 1);
        assert_eq!(offers[0].size, None, "{width} by {height}");
    }
}

#[tokio::test]
async fn release_of_another_service_is_offered_nothing() {
    let discogs = discogs(&FakeDiscogs::start());
    for scheme in [MASTER, "musicbrainz:release"] {
        let id = ExternalId::new(scheme, ALBUM.to_string());
        let release = with_pictures(&id, &[("front", true)]);
        assert_eq!(discogs.offers_in(&release), [], "{scheme}");
    }
}

fn artist_key(value: &str) -> PictureKey {
    PictureKey::Id(ExternalId::new(ARTIST, value))
}

/// An artist's picture as Discogs lists it.
fn image(kind: &str, name: &str, width: u32) -> serde_json::Value {
    json!({
        "type": kind, "width": width, "height": 400,
        "uri": if name.is_empty() { String::new() } else { address(name) },
        "resource_url": address(name), "uri150": address("small"),
    })
}

fn address(name: &str) -> String {
    format!("https://i.discogs.com/{name}.jpeg")
}

#[tokio::test]
async fn pictures_of_an_artist_are_offered_with_the_main_one_first() {
    let fake = FakeDiscogs::start();
    let images = [
        image("secondary", "stage", 600),
        image("primary", "face", 500),
        image("secondary", "", 600),
        image("secondary", "crowd", 0),
    ];
    let artist = json!({"id": 72, "name": "Wren Calloway", "images": images});
    fake.artist(72, 200, &artist.to_string());
    let discogs = discogs(&fake);
    let key = artist_key("72");
    assert!(PictureSource::takes(&discogs, &key));
    let offers = discogs
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    let offer = |name: &str, size| PictureOffer {
        kind: PictureKind::ArtistPortrait,
        found_by: key.clone(),
        reference: address(name),
        address: address(name),
        size,
        credit: Some(PictureCredit {
            line: "Data provided by Discogs".to_owned(),
            link: Some("https://www.discogs.com/artist/72".to_owned()),
        }),
    };
    let expected = [
        offer("face", Some((500, 400))),
        offer("stage", Some((600, 400))),
        offer("crowd", None),
    ];
    assert_eq!(offers, expected);
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].path, "/artists/72");
    assert_eq!(seen[0].authorization, "Discogs token=SENTINEL");
}

#[tokio::test]
async fn credit_links_to_the_artist_that_the_reply_names() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    let key = artist_key("72");
    for (id, page) in [(json!(80), "80"), (json!(null), "72")] {
        let artist = json!({"id": id, "images": [image("primary", "face", 500)]});
        fake.artist(72, 200, &artist.to_string());
        let offer = discogs
            .offers(&key, SubjectKind::Unknown, Interactive)
            .await
            .unwrap()
            .into_offers()
            .remove(0);
        assert_eq!(offer.found_by, key);
        let link = offer.credit.unwrap().link.unwrap();
        assert_eq!(link, format!("https://www.discogs.com/artist/{page}"));
    }
}

#[tokio::test]
async fn artist_without_pictures_is_an_answer() {
    let fake = FakeDiscogs::start();
    fake.artist(72, 200, r#"{"id":72,"name":"Wren Calloway"}"#);
    fake.artist(73, 404, r#"{"message":"Artist not found."}"#);
    let discogs = discogs(&fake);
    let no_images = discogs
        .offers(&artist_key("72"), SubjectKind::Unknown, Interactive)
        .await
        .unwrap();
    assert_eq!(no_images, PictureOffers::empty(EmptyOffers::NoPictures));
    assert_eq!(no_images.into_offers(), Vec::new());
    let not_found = discogs
        .offers(&artist_key("73"), SubjectKind::Unknown, Interactive)
        .await
        .unwrap();
    assert_eq!(not_found, PictureOffers::empty(EmptyOffers::NotFound));
    assert_eq!(not_found.into_offers(), Vec::new());
}

#[tokio::test]
async fn artist_that_cannot_be_had_is_a_failure() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    for status in [401, 403] {
        fake.artist(72, status, r#"{"message":"SENTINEL"}"#);
        let denied = discogs
            .offers(&artist_key("72"), SubjectKind::Unknown, Interactive)
            .await;
        assert!(denied.unwrap_err().is_denied(), "{status}");
    }
    for body in ["SENTINEL", "{}", r#"{"id":"SENTINEL"}"#] {
        fake.artist(72, 200, body);
        let failed = discogs
            .offers(&artist_key("72"), SubjectKind::Unknown, Interactive)
            .await;
        let failed = failed.unwrap_err();
        assert!(failed.is_unreadable(), "{failed}");
        assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
    }
}

#[tokio::test]
async fn nothing_is_sent_for_pictures_of_what_is_no_artist() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    let mut refused: Vec<_> = ["", "0", "072", "-72", "7x", "72/releases", "７２"]
        .map(artist_key)
        .into();
    refused.push(PictureKey::Id(ExternalId::new(RELEASE, "72")));
    refused.push(PictureKey::Names {
        artist: "Wren Calloway".to_owned(),
        title: "Tin Weather".to_owned(),
    });
    for key in refused {
        assert!(!PictureSource::takes(&discogs, &key), "{key:?}");
        assert!(
            discogs
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .is_err(),
            "{key:?}"
        );
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn token_is_not_sent_for_a_picture() {
    let fake = FakeDiscogs::start();
    fake.release(MOSS, &release(MOSS));
    let discogs = discogs(&fake);
    let id = ExternalId::new(RELEASE, MOSS.to_string());
    let mut offer = discogs
        .offers_in(&with_pictures(&id, &[("front", true)]))
        .remove(0);
    ask(&discogs, MOSS).await.unwrap();
    // An address of the service that takes the token elsewhere.
    offer.address = format!("{}releases/{MOSS}", fake.base_url());
    assert!(
        discogs
            .download(&offer, Interactive)
            .await
            .unwrap()
            .is_some()
    );
    let sent = fake.seen().into_iter().map(|seen| seen.authorization);
    assert_eq!(sent.collect::<Vec<_>>(), ["Discogs token=SENTINEL", ""]);
}
