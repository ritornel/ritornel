use std::sync::Arc;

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
fn page(page: usize, pages: usize, items: usize, ids: std::ops::Range<u64>) -> String {
    let rows: Vec<_> = ids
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
async fn incomplete_list_of_editions_is_a_failure() {
    let first = page(1, 2, 150, 1000..1100);
    for (second, why) in [
        (None, "a list without all its editions"),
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
    }
}

#[tokio::test]
async fn busy_and_refused_requests_are_failures_without_the_token() {
    let fake = FakeDiscogs::start();
    fake.refuse(MOSS, 429, &[("Retry-After", "30")]);
    fake.refuse(FERN, 401, &[]);
    fake.release(GLASS, r#"{"id":"SENTINEL"}"#);
    let discogs = discogs(&fake);
    let busy = ask(&discogs, MOSS).await.unwrap_err();
    assert_eq!(busy.retry_after(), Some(Duration::from_secs(30)));
    // A client of its own, as that one now waits out the 30 seconds.
    let other = Discogs::new(&token(), Some(&fake.base_url())).unwrap();
    let failures = [
        busy,
        ask(&other, FERN).await.unwrap_err(),
        ask(&other, GLASS).await.unwrap_err(),
    ];
    assert_eq!(
        failures[1].to_string(),
        "Discogs will not take this request (401)"
    );
    for shown in [format!("{failures:?}"), format!("{discogs:?}")] {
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
    // No more than 60 start in any minute, and none before the last ends.
    assert!(DESCRIPTION.pace * 60 >= Duration::from_secs(60));
    assert_eq!(DESCRIPTION.concurrency, 1);
}

#[tokio::test]
async fn listener_goes_before_the_background() {
    let fake = FakeDiscogs::start();
    let discogs = Arc::new(discogs(&fake));
    let release = |id: u64, priority| {
        let discogs = Arc::clone(&discogs);
        tokio::spawn(async move {
            let release = ExternalId::new(RELEASE, id.to_string());
            discogs.release_credits(&release, priority).await.unwrap();
        })
    };
    let editions = |priority| {
        let discogs = Arc::clone(&discogs);
        tokio::spawn(async move { list(&discogs, ALBUM, priority).await.map(drop).unwrap() })
    };
    // All queue behind the first, which has no reply yet.
    let held = fake.hold(MOSS);
    let mut asked = vec![release(MOSS, Background)];
    until("asked for the first", || fake.seen().len() == 1).await;
    asked.extend([
        release(FERN, Background),
        editions(Interactive),
        release(GLASS, Interactive),
    ]);
    // Each joins the queue when first run.
    tokio::task::yield_now().await;
    drop(held);
    for asking in asked {
        asking.await.unwrap();
    }
    let expected = [
        format!("/releases/{MOSS}"),
        format!("/masters/{ALBUM}/versions?page=1&per_page=100"),
        format!("/releases/{GLASS}"),
        format!("/releases/{FERN}"),
    ];
    assert_eq!(paths(&fake), expected);
}

#[tokio::test]
async fn stopped_source_asks_nothing() {
    let fake = FakeDiscogs::start();
    let discogs = discogs(&fake);
    discogs.stop();
    let stopped = ask(&discogs, MOSS).await.unwrap_err();
    assert_eq!(stopped.to_string(), "Discogs lookup stopped");
    assert!(fake.seen().is_empty());
}

#[test]
fn declares_edition_evidence_by_release_id() {
    let discogs = Discogs::new(&token(), None).unwrap();
    assert_eq!(discogs.description().key, "discogs");
    let declared = discogs.credit_description();
    assert_eq!(declared.evidence, Evidence::Editions);
    let [release] = declared.resolves else {
        panic!("not one scheme: {:?}", declared.resolves);
    };
    assert_eq!(release.scheme, "discogs:release");
    // As taggers write it in Vorbis comments, ID3v2 and MP4.
    let keys = [
        "DISCOGS_RELEASE_ID",
        "TXXX:DISCOGS_RELEASE_ID",
        "com.apple.iTunes:DISCOGS_RELEASE_ID",
    ];
    assert_eq!(release.tag_keys, keys);
    assert_eq!(declared.supplies, ["discogs:master"]);
    let editions = discogs.editions().unwrap();
    assert_eq!(editions.album_scheme(), "discogs:master");
}
