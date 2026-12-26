use std::path::Path;

use ritornel_source::ExternalId;
use ritornel_source::Priority::Interactive;
use ritornel_source::fake::Fake;
use serde_json::{Value, json};

use super::*;

const ID: &str = "0000000a-0000-4000-8000-000000000000";
const PATH: &str = "SENTINEL/artist-mb.php?i=0000000a-0000-4000-8000-000000000000";
const JSON: [(&str, &str); 1] = [("Content-Type", "application/json; charset=utf-8")];

fn fake() -> Fake {
    Fake::start("/json/", |path| vec![path.to_owned()])
}

fn audiodb(fake: &Fake) -> TheAudioDb {
    let key = Key::find_or("SENTINEL", |_| None, Path::new("")).unwrap();
    TheAudioDb::on_loopback(&fake.base_url(), &key).unwrap()
}

fn artist(id: &str) -> PictureKey {
    PictureKey::Id(ExternalId::new(ARTIST, id))
}

fn address(name: &str) -> String {
    format!("https://r2.theaudiodb.com/images/media/artist/{name}.jpg")
}

fn reply(artists: Value) -> String {
    json!({"artists": artists}).to_string()
}

#[tokio::test]
async fn portrait_and_headers_are_offered() {
    let fake = fake();
    let body = reply(json!([
        {
            "idArtist": "7", "strArtist": "Moss Arcade", "strMusicBrainzID": ID,
            "strArtistThumb": address("thumb"), "strArtistLogo": address("logo"),
            "strArtistFanart": address("fanart"), "strArtistFanart2": null,
            "strArtistFanart3": "  ", "strArtistFanart4": address("fanart4"),
        },
        {"idArtist": "8", "strArtistThumb": address("other")},
    ]));
    fake.reply(PATH.to_owned(), 200, &JSON, body);
    let key = artist(&ID.to_uppercase());
    let audiodb = audiodb(&fake);
    assert!(audiodb.takes(&key));
    let offers = audiodb.offers(&key, Interactive).await.unwrap();
    let offer = |kind, name: &str| PictureOffer {
        kind,
        found_by: key.clone(),
        reference: format!("media/artist/{name}.jpg"),
        address: address(name),
        size: None,
        credit: Some(PictureCredit {
            line: "TheAudioDB".to_owned(),
            link: None,
        }),
    };
    let expected = [
        offer(PictureKind::ArtistPortrait, "thumb"),
        offer(PictureKind::ArtistHeader, "fanart"),
        offer(PictureKind::ArtistHeader, "fanart4"),
    ];
    assert_eq!(offers, expected);
    assert_eq!(fake.seen()[0].path, format!("/json/{PATH}"));
}

#[tokio::test]
async fn picture_that_takes_the_place_of_another_has_its_own_reference() {
    let fake = fake();
    let audiodb = audiodb(&fake);
    let mut references = Vec::new();
    for name in ["one", "two"] {
        let body = reply(json!([{"strArtistThumb": address(name)}]));
        fake.reply(PATH.to_owned(), 200, &JSON, body);
        let offers = audiodb.offers(&artist(ID), Interactive).await.unwrap();
        references.extend(offers.into_iter().map(|offer| offer.reference));
    }
    assert_eq!(references, ["media/artist/one.jpg", "media/artist/two.jpg"]);
}

#[tokio::test]
async fn page_with_a_404_does_not_refuse_the_key() {
    let fake = fake();
    let html = [("Content-Type", "text/html")];
    fake.reply(PATH.to_owned(), 404, &html, "<h1>Not Found</h1>");
    let failed = audiodb(&fake).offers(&artist(ID), Interactive).await;
    let failed = failed.unwrap_err();
    assert!(!failed.is_denied() && !failed.is_unreadable(), "{failed}");
}

#[tokio::test]
async fn unknown_artist_is_an_answer() {
    let fake = fake();
    for artists in [json!(null), json!([]), json!([{"idArtist": "7"}])] {
        fake.reply(PATH.to_owned(), 200, &JSON, reply(artists.clone()));
        let offers = audiodb(&fake).offers(&artist(ID), Interactive).await;
        assert_eq!(offers, Ok(Vec::new()), "{artists}");
    }
}

#[tokio::test]
async fn failure_does_not_show_the_key() {
    let fake = fake();
    let audiodb = audiodb(&fake);
    let mut shown = vec![format!("{audiodb:?}")];
    for status in [400, 401, 403, 404, 429, 500] {
        fake.reply(PATH.to_owned(), status, &JSON, r#"{"Message":"SENTINEL"}"#);
        let failed = audiodb.offers(&artist(ID), Interactive).await.unwrap_err();
        let is_denied = matches!(status, 401 | 403 | 404);
        assert_eq!(failed.is_denied(), is_denied, "{status}");
        shown.push(format!("{failed} {failed:?}"));
    }
    for body in ["{}", "SENTINEL", r#"{"artists":"SENTINEL"}"#] {
        fake.reply(PATH.to_owned(), 200, &JSON, body);
        let failed = audiodb.offers(&artist(ID), Interactive).await.unwrap_err();
        assert!(failed.is_unreadable(), "{failed}");
        shown.push(format!("{failed} {failed:?}"));
    }
    for shown in shown {
        assert!(!shown.contains("SENTINEL"), "{shown}");
    }
}

#[tokio::test]
async fn picture_is_downloaded_without_the_key() {
    let fake = fake();
    let offer = PictureOffer {
        kind: PictureKind::ArtistPortrait,
        found_by: artist(ID),
        reference: "thumb.jpg".to_owned(),
        address: format!("{}thumb.jpg", fake.base_url()),
        size: None,
        credit: None,
    };
    fake.reply("thumb.jpg".to_owned(), 200, &[], "picture");
    let there = audiodb(&fake).download(&offer, Interactive).await.unwrap();
    assert!(there.is_some());
    assert_eq!(fake.seen()[0].path, "/json/thumb.jpg");
    assert_eq!(fake.seen()[0].authorization, "");
}

#[tokio::test]
async fn nothing_is_sent_for_what_it_is_not_asked_by() {
    let fake = fake();
    let audiodb = audiodb(&fake);
    let names = PictureKey::Names {
        artist: "Moss Arcade".to_owned(),
        title: "Low Tide".to_owned(),
    };
    let release = PictureKey::Id(ExternalId::new("musicbrainz:release", ID));
    for key in [names, release, artist(""), artist("1&s=moss")] {
        assert!(!audiodb.takes(&key), "{key:?}");
        assert!(audiodb.offers(&key, Interactive).await.is_err(), "{key:?}");
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn stopped_source_sends_nothing() {
    let fake = fake();
    let audiodb = audiodb(&fake);
    audiodb.stop();
    let stopped = audiodb.offers(&artist(ID), Interactive).await.unwrap_err();
    assert_eq!(stopped.to_string(), "TheAudioDB lookup stopped");
    assert_eq!(fake.seen(), []);
}
