use ritornel_source::ExternalId;
use ritornel_source::Priority::Interactive;
use ritornel_source::fake::Fake;
use ritornel_source::secret::Secret;
use serde_json::json;

use super::*;

const ID: &str = "0000000a-0000-4000-8000-000000000000";
const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];

fn fake() -> Fake {
    Fake::start("/v3/", |path| vec![path.to_owned()])
}

fn fanart(fake: &Fake, personal: Option<&str>) -> FanartTv {
    let key = Key {
        project: Secret::new("SENTINEL-project").unwrap(),
        personal: personal.and_then(Secret::new),
    };
    FanartTv::on_loopback(&fake.base_url(), &key).unwrap()
}

fn artist(id: &str) -> PictureKey {
    PictureKey::Id(ExternalId::new(ARTIST, id))
}

fn address(kind: &str, id: u32) -> String {
    format!("https://assets.fanart.tv/fanart/{kind}-{id}.jpg")
}

fn picture(kind: &str, id: u32, likes: Value) -> Value {
    json!({"id": id.to_string(), "url": address(kind, id), "likes": likes, "lang": "en"})
}

#[tokio::test]
async fn most_liked_of_each_kind_comes_first() {
    let fake = fake();
    let (thumb, background) = ("artistthumb", "artistbackground");
    let reply = json!({
        "name": "Moss Arcade", "mbid_id": ID,
        background: [picture(background, 1, json!("2")), picture(background, 2, json!(11))],
        thumb: [
            picture(thumb, 3, json!("1")),
            picture(thumb, 4, json!("10")),
            picture(thumb, 5, json!("1")),
            picture(thumb, 6, json!("many")),
            picture(thumb, 7, json!(9)),
            picture(thumb, 9, json!("-3")),
            picture(thumb, 10, json!("99999999999999999999")),
        ],
        "hdmusiclogo": [picture("hdmusiclogo", 8, json!("99"))],
        "albums": {},
    });
    fake.reply(format!("music/{ID}"), 200, &JSON, reply.to_string());
    let key = artist(&ID.to_uppercase());
    let fanart = fanart(&fake, None);
    assert!(fanart.takes(&key));
    let offers = fanart
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    let offer = |kind, name: &str, id| PictureOffer {
        kind,
        found_by: key.clone(),
        reference: format!("{name}/{id}"),
        address: address(name, id),
        size: None,
        credit: None,
    };
    let mut expected: Vec<_> = [10, 4, 7, 3, 5, 6, 9]
        .map(|id| offer(PictureKind::ArtistPortrait, thumb, id))
        .into();
    expected.extend([2, 1].map(|id| offer(PictureKind::ArtistHeader, background, id)));
    assert_eq!(offers, expected);
    assert_eq!(fake.seen()[0].path, format!("/v3/music/{ID}"));
}

#[tokio::test]
async fn picture_without_an_address_or_a_name_is_passed_over() {
    let fake = fake();
    let thumbs = json!([
        {"id": "1", "url": "", "likes": "1"},
        {"id": "2", "url": null, "likes": "1"},
        {"id": "3", "likes": "1"},
        {"url": address("artistthumb", 4)},
        {"id": 5, "url": address("artistthumb", 5)},
    ]);
    let reply = json!({"artistthumb": thumbs}).to_string();
    fake.reply(format!("music/{ID}"), 200, &JSON, reply);
    let offers = fanart(&fake, None)
        .offers(&artist(ID), SubjectKind::Unknown, Interactive)
        .await;
    let references = offers
        .unwrap()
        .into_offers()
        .into_iter()
        .map(|offer| offer.reference);
    assert_eq!(references.collect::<Vec<_>>(), ["artistthumb/5"]);
}

#[tokio::test]
async fn keys_are_sent_in_headers_and_never_shown() {
    let fake = fake();
    let fanart = fanart(&fake, Some("SENTINEL-personal"));
    let path = format!("music/{ID}");
    let mut shown = vec![format!("{fanart:?}")];
    for status in [400, 401, 403, 429, 500] {
        fake.reply(path.clone(), status, &JSON, r#"{"error":"SENTINEL"}"#);
        let failed = fanart
            .offers(&artist(ID), SubjectKind::Unknown, Interactive)
            .await
            .unwrap_err();
        assert_eq!(failed.is_denied(), matches!(status, 401 | 403), "{status}");
        shown.push(format!("{failed} {failed:?}"));
    }
    for shown in shown {
        assert!(!shown.contains("SENTINEL"), "{shown}");
    }
    for seen in fake.seen() {
        assert_eq!(seen.path, format!("/v3/{path}"));
        assert_eq!(seen.header("api-key"), Some("SENTINEL-project"));
        assert_eq!(seen.header("client-key"), Some("SENTINEL-personal"));
    }
}

#[tokio::test]
async fn no_key_is_sent_for_a_picture() {
    let fake = fake();
    let fanart = fanart(&fake, Some("SENTINEL-personal"));
    let offer = PictureOffer {
        kind: PictureKind::ArtistPortrait,
        found_by: artist(ID),
        reference: "artistthumb/1".to_owned(),
        address: format!("{}music/{ID}", fake.base_url()),
        size: None,
        credit: None,
    };
    fake.reply(format!("music/{ID}"), 200, &[], "picture");
    assert!(
        fanart
            .download(&offer, Interactive)
            .await
            .unwrap()
            .is_some()
    );
    let seen = fake.seen();
    assert_eq!(seen.len(), 1);
    let keys = ["api-key", "client-key"].map(|name| seen[0].header(name));
    assert_eq!(keys, [None, None]);
}

#[tokio::test]
async fn unknown_artist_is_an_answer() {
    let fake = fake();
    let offers = fanart(&fake, None)
        .offers(&artist(ID), SubjectKind::Unknown, Interactive)
        .await;
    assert_eq!(offers.unwrap().into_offers(), Vec::new());
}

#[tokio::test]
async fn reply_that_is_not_as_expected_is_a_failure() {
    let fake = fake();
    for body in [
        "SENTINEL",
        "[]x",
        "[]",
        "null",
        r#"{"artistthumb":"SENTINEL"}"#,
    ] {
        fake.reply(format!("music/{ID}"), 200, &JSON, body);
        let failed = fanart(&fake, None)
            .offers(&artist(ID), SubjectKind::Unknown, Interactive)
            .await;
        let failed = failed.unwrap_err();
        assert!(failed.is_unreadable(), "{failed}");
        assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
    }
}

#[tokio::test]
async fn error_in_a_reply_is_no_answer() {
    let fake = fake();
    for (body, is_denied) in [
        (r#"{"status":"error"}"#, false),
        (
            r#"{"status":"error","error message":"SENTINEL down"}"#,
            false,
        ),
        (
            r#"{"status":"error","error message":"A valid API key is required"}"#,
            true,
        ),
        (
            r#"{"error":"missing api_key or client_key parameter"}"#,
            true,
        ),
    ] {
        fake.reply(format!("music/{ID}"), 200, &JSON, body);
        let failed = fanart(&fake, None)
            .offers(&artist(ID), SubjectKind::Unknown, Interactive)
            .await;
        let failed = failed.unwrap_err();
        assert_eq!(failed.is_denied(), is_denied, "{body}");
        assert!(!failed.is_unreadable(), "{body}");
        assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
    }
}

#[tokio::test]
async fn nothing_is_sent_for_what_it_is_not_asked_by() {
    let fake = fake();
    let fanart = fanart(&fake, None);
    let names = PictureKey::Names {
        artist: "Moss Arcade".to_owned(),
        title: "Low Tide".to_owned(),
    };
    let release = PictureKey::Id(ExternalId::new("musicbrainz:release", ID));
    for key in [names, release, artist(""), artist("../movies/1")] {
        assert!(!fanart.takes(&key), "{key:?}");
        assert!(
            fanart
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .is_err(),
            "{key:?}"
        );
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn stopped_source_sends_nothing() {
    let fake = fake();
    let fanart = fanart(&fake, None);
    fanart.stop();
    let stopped = fanart
        .offers(&artist(ID), SubjectKind::Unknown, Interactive)
        .await
        .unwrap_err();
    assert_eq!(stopped.to_string(), "Fanart.tv lookup stopped");
    assert_eq!(fake.seen(), []);
}
