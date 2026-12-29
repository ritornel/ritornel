use ritornel_source::ExternalId;
use ritornel_source::Priority::Interactive;
use ritornel_source::fake::Fake;
use serde_json::{Value, json};

use super::*;

/// What Apple calls its JSON.
const SCRIPT: [(&str, &str); 1] = [("Content-Type", "text/javascript; charset=utf-8")];

const LOOKUP: &str = "lookup?upc=700000000012&entity=album";
const SEARCH: &str = "search?term=Moss+Arcade+Low+Tide&limit=50&entity=album";

fn fake() -> Fake {
    Fake::start("/", |path| vec![path.to_owned()])
}

fn itunes(fake: &Fake) -> ITunes {
    ITunes::on_loopback(&fake.base_url(), true).unwrap()
}

/// An album as iTunes describes it. Its picture is named for its ID.
fn album(id: u64, artist: &str, title: &str) -> Value {
    json!({
        "wrapperType": "collection", "collectionType": "Album", "collectionId": id,
        "artistName": artist, "collectionName": title, "trackCount": 9,
        "artworkUrl60": artwork(id, "60x60bb.jpg"), "artworkUrl100": artwork(id, "100x100bb.jpg"),
    })
}

fn artwork(id: u64, size: &str) -> String {
    format!("https://is1-ssl.mzstatic.com/image/thumb/Music/v4/{id}.jpg/{size}")
}

fn reply(results: &[Value]) -> String {
    json!({"resultCount": results.len(), "results": results}).to_string()
}

fn barcode(barcode: &str) -> PictureKey {
    PictureKey::Barcode {
        barcode: barcode.to_owned(),
        artist: "Moss Arcade".to_owned(),
        title: "Low Tide".to_owned(),
    }
}

fn names(artist: &str, title: &str) -> PictureKey {
    PictureKey::Names {
        artist: artist.to_owned(),
        title: title.to_owned(),
    }
}

/// The references of the covers that a fake with these results offers.
async fn offered(path: &str, key: &PictureKey, results: &[Value]) -> Vec<String> {
    let fake = fake();
    fake.reply(path.to_owned(), 200, &SCRIPT, reply(results));
    let offers = itunes(&fake)
        .offers(key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    assert_eq!(fake.seen().len(), 1);
    offers.into_iter().map(|offer| offer.reference).collect()
}

#[tokio::test]
async fn barcode_finds_a_cover() {
    let fake = fake();
    let found = album(7001, "Moss Arcade", "Low Tide");
    fake.reply(LOOKUP.to_owned(), 200, &SCRIPT, reply(&[found]));
    let key = barcode("0 700000-000012");
    let offers = itunes(&fake)
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    let offer = PictureOffer {
        kind: PictureKind::AlbumCover,
        found_by: key,
        reference: "7001/Music/v4/7001.jpg".to_owned(),
        address: artwork(7001, "1500x1500bb.jpg"),
        size: None,
        credit: None,
    };
    assert_eq!(offers, [offer]);
    assert_eq!(fake.seen()[0].path, format!("/{LOOKUP}"));
}

#[tokio::test]
async fn search_keeps_every_album_with_both_names() {
    let results = [
        album(1, "Fern Depot", "Low Tide"),
        album(2, "Moss Arcade", "Low Tide (Live)"),
        album(3, "Moss Arcáde", "Low Tide [Expanded Edition]"),
        album(4, "Moss Arcade", "Glass Orchard"),
        album(5, "moss arcade", "Low-Tide"),
    ];
    let offered = offered(SEARCH, &names(" Moss Arcade", "Low Tide "), &results).await;
    assert_eq!(offered, ["3/Music/v4/3.jpg", "5/Music/v4/5.jpg"]);
}

/// A single has the title of the album that it is from.
#[tokio::test]
async fn search_gives_another_format_last() {
    let results = [
        album(1, "Moss Arcade", "Low Tide - Single"),
        album(2, "Moss Arcade", "Low Tide - Episode"),
        album(3, "Arcade, Moss", "Low Tide - EP"),
        album(4, "Moss Arcade", "Low Tide (Deluxe Edition)"),
        album(5, "Moss, Arcade, Fern", "Low Tide"),
        album(6, "Moss Arcade", "Tide, Low"),
    ];
    let found = offered(SEARCH, &names("Moss Arcade", "Low Tide"), &results).await;
    let expected = ["4/Music/v4/4.jpg", "1/Music/v4/1.jpg", "3/Music/v4/3.jpg"];
    assert_eq!(found, expected);
}

/// Either name is still enough, and the order is Apple's.
#[tokio::test]
async fn barcode_finds_another_format() {
    let results = [
        album(1, "Fern Depot", "Low Tide - EP"),
        album(2, "Arcade, Moss", "Glass Orchard"),
        album(3, "Fern Depot", "Glass Orchard - EP"),
        album(4, "Fern Depot", "Low Tide"),
    ];
    let found = offered(LOOKUP, &barcode("700000000012"), &results).await;
    let expected = ["1/Music/v4/1.jpg", "2/Music/v4/2.jpg", "4/Music/v4/4.jpg"];
    assert_eq!(found, expected);
}

#[tokio::test]
async fn what_is_no_album_or_has_no_cover_is_passed_over() {
    let video = json!({"wrapperType": "track", "kind": "music-video", "trackId": 1,
        "artistName": "Moss Arcade", "trackName": "Low Tide", "artworkUrl100": "https://x/y"});
    let mut bare = album(2, "Moss Arcade", "Low Tide");
    bare.as_object_mut().unwrap().remove("artworkUrl100");
    let results = [video, bare, album(3, "Moss Arcade", "Low Tide")];
    let offered = offered(SEARCH, &names("Moss Arcade", "Low Tide"), &results).await;
    assert_eq!(offered, ["3/Music/v4/3.jpg"]);
}

#[tokio::test]
async fn nothing_found_is_an_answer() {
    assert_eq!(
        offered(LOOKUP, &barcode("700000000012"), &[]).await,
        [""; 0]
    );
}

#[tokio::test]
async fn nothing_is_sent_for_what_it_is_not_asked_by() {
    let fake = fake();
    let itunes = itunes(&fake);
    let release = ExternalId::new("musicbrainz:release", "1");
    let mut refused = vec![
        names("", "Low Tide"),
        names("Moss Arcade", " "),
        PictureKey::Id(release),
    ];
    for code in [
        "",
        "none",
        "70000000001",
        "70000000001x",
        "70000000000012",
        "７00000000012",
    ] {
        refused.push(barcode(code));
    }
    for key in refused {
        assert!(!itunes.takes(&key), "{key:?}");
        assert!(
            itunes
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .is_err(),
            "{key:?}"
        );
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn no_name_is_sent_without_the_search() {
    let fake = fake();
    let found = album(7001, "Moss Arcade", "Low Tide");
    fake.reply(LOOKUP.to_owned(), 200, &SCRIPT, reply(&[found]));
    let itunes = ITunes::on_loopback(&fake.base_url(), false).unwrap();
    let by_names = names("Moss Arcade", "Low Tide");
    assert!(!itunes.takes(&by_names));
    // As where they are switched off between the question and its request.
    let refused = itunes
        .offers(&by_names, SubjectKind::Unknown, Interactive)
        .await;
    assert!(refused.unwrap_err().is_held());
    let by_barcode = barcode("700000000012");
    let offers = itunes
        .offers(&by_barcode, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    assert_eq!(offers.len(), 1);
    assert_eq!(fake.seen().len(), 1);
    assert_eq!(fake.seen()[0].path, format!("/{LOOKUP}"));
}

#[tokio::test]
async fn names_are_written_into_the_address_whole() {
    let fake = fake();
    let key = names("Moss & Fern", "100% #1 / Ünder?");
    let _ = itunes(&fake)
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await;
    let term = "Moss+%26+Fern+100%25+%231+%2F+%C3%9Cnder%3F";
    let path = format!("/search?term={term}&limit=50&entity=album");
    assert_eq!(fake.seen()[0].path, path);
}

#[tokio::test]
async fn refusal_of_403_asks_to_slow_down() {
    let fake = fake();
    let itunes = itunes(&fake);
    let key = barcode("700000000012");
    let found = album(7001, "Moss Arcade", "Low Tide");
    fake.reply(LOOKUP.to_owned(), 200, &SCRIPT, reply(&[found]));
    fake.refuse_once(LOOKUP.to_owned(), 403, &[]);
    let offers = itunes
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    assert_eq!((offers.len(), fake.seen().len()), (1, 2));

    fake.reply(LOOKUP.to_owned(), 403, &[], "");
    let busy = itunes
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap_err();
    assert_eq!(busy.to_string(), "iTunes is busy (403): ask again later");
    assert!(!busy.is_denied());
}

#[tokio::test]
async fn reply_that_is_not_as_expected_is_a_failure() {
    let fake = fake();
    let itunes = itunes(&fake);
    let mut nameless = album(7001, "Moss Arcade", "Low Tide");
    nameless.as_object_mut().unwrap().remove("artistName");
    for body in ["{}".to_owned(), "SENTINEL".to_owned(), reply(&[nameless])] {
        fake.reply(LOOKUP.to_owned(), 200, &SCRIPT, body);
        let failed = itunes
            .offers(&barcode("700000000012"), SubjectKind::Unknown, Interactive)
            .await;
        let failed = failed.unwrap_err();
        assert!(failed.is_unreadable(), "{failed}");
        assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
    }
    fake.reply(SEARCH.to_owned(), 404, &SCRIPT, "{}");
    let gone = names("Moss Arcade", "Low Tide");
    let gone = itunes
        .offers(&gone, SubjectKind::Unknown, Interactive)
        .await
        .unwrap_err();
    assert_eq!(gone.to_string(), "iTunes failed (404)");
}

/// Whether it waits to be sent again or for its first turn. One by a barcode goes on.
#[tokio::test]
async fn search_under_way_ends_once_names_are_not_to_be_sent() {
    let fake = fake();
    let itunes = std::sync::Arc::new(itunes(&fake));
    let ask = |key: PictureKey| {
        let itunes = std::sync::Arc::clone(&itunes);
        tokio::spawn(async move {
            itunes
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .map(PictureOffers::into_offers)
        })
    };
    fake.refuse_once(SEARCH.to_owned(), 503, &[("Retry-After", "15")]);
    let search = ask(names("Moss Arcade", "Low Tide"));
    let is_asked = || !fake.seen().is_empty();
    ritornel_source::fake::until("searched", is_asked).await;
    itunes.search_by_names(false);
    assert!(search.await.unwrap().unwrap_err().is_held());
    assert_eq!(fake.seen().len(), 1);

    let fake = self::fake();
    let itunes = std::sync::Arc::new(self::itunes(&fake));
    let ask = |key: PictureKey| {
        let itunes = std::sync::Arc::clone(&itunes);
        tokio::spawn(async move {
            itunes
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .map(PictureOffers::into_offers)
        })
    };
    let found = album(7001, "Moss Arcade", "Low Tide");
    fake.reply(LOOKUP.to_owned(), 200, &SCRIPT, reply(&[found]));
    let held = fake.hold(LOOKUP);
    let lookup = ask(barcode("700000000012"));
    ritornel_source::fake::until("looked up", || !fake.seen().is_empty()).await;
    let search = ask(names("Moss Arcade", "Low Tide"));
    tokio::task::yield_now().await;
    itunes.search_by_names(false);
    assert!(search.await.unwrap().unwrap_err().is_held());
    drop(held);
    assert_eq!(lookup.await.unwrap().unwrap().len(), 1);
    assert_eq!(fake.seen().len(), 1);
}
