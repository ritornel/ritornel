use ritornel_source::Priority::Interactive;
use ritornel_source::client::USER_AGENT;
use ritornel_source::fake::Fake;
use ritornel_source::{ExternalId, PictureCredit};
use serde_json::{Value, json};

use super::*;

const JSON: [(&str, &str); 1] = [("Content-Type", "application/json; charset=utf-8")];
const CLAIMS: &str = "action=wbgetclaims&entity=Q42&property=P18&format=json";
const INSTANCE_OF: &str = "action=wbgetclaims&entity=Q42&property=P31&format=json";

/// A fake of both services, whose requests go by what they ask about: the item, or
/// the title of the file.
fn fake() -> Fake {
    Fake::start("/", |path| {
        let title = path.split_once("&titles=").map(|(_, title)| title);
        let query = path.strip_prefix("w/api.php?");
        [title, query, Some(path)]
            .into_iter()
            .flatten()
            .map(str::to_owned)
            .collect()
    })
}

fn wikimedia(fake: &Fake) -> Wikimedia {
    Wikimedia::on_loopback(&fake.base_url()).unwrap()
}

fn item(id: &str) -> PictureKey {
    PictureKey::Id(ExternalId::new(ITEM, id))
}

fn file(name: &str) -> PictureKey {
    PictureKey::Id(ExternalId::new(FILE, name))
}

fn claim(rank: &str, name: &str) -> Value {
    json!({
        "type": "statement", "rank": rank, "mainsnak": {
            "snaktype": "value", "property": "P18", "datatype": "commonsMedia",
            "datavalue": {"value": name, "type": "string"},
        },
    })
}

fn claims(fake: &Fake, claims: &[Value]) {
    let reply = json!({"claims": {"P18": claims}}).to_string();
    fake.reply(CLAIMS.to_owned(), 200, &JSON, reply);
}

fn instance_claim(rank: &str, id: &str) -> Value {
    json!({
        "type": "statement", "rank": rank, "mainsnak": {
            "snaktype": "value", "property": "P31", "datatype": "wikibase-item",
            "datavalue": {"value": {"entity-type": "item", "id": id}, "type": "wikibase-entityid"},
        },
    })
}

fn instances(fake: &Fake, statements: &[Value]) {
    let reply = json!({"claims": {"P31": statements}}).to_string();
    fake.reply(INSTANCE_OF.to_owned(), 200, &JSON, reply);
}

fn address(name: &str) -> String {
    format!("https://upload.wikimedia.org/wikipedia/commons/a/ab/{name}")
}

fn copy(name: &str) -> String {
    format!("https://thumb.wikimedia.org/wikipedia/commons/thumb/a/ab/{name}/1280px-{name}")
}

/// What Commons says about a file of this size. Its copy is never smaller than was
/// asked for.
fn info(name: &str, (width, height): (u32, u32), mime: &str) -> Value {
    let is_copied = width > 1280;
    json!({
        "size": 54_817, "width": width, "height": height, "mime": mime,
        "url": address(name),
        "thumburl": if is_copied { copy(name) } else { address(name) },
        "thumbwidth": 1280, "thumbheight": 1280 * height / width,
        "descriptionurl": format!("https://commons.wikimedia.org/wiki/File:{name}"),
        "extmetadata": {
            "Artist": {"value": "<a href=\"//w.example\">Wren &amp; Bram</a>", "source": "x"},
            "LicenseShortName": {"value": "CC BY-SA 4.0", "source": "x"},
        },
    })
}

fn page(name: &str, info: &Value) -> String {
    let page = json!({"pageid": 7, "ns": 6, "title": format!("File:{name}"), "imageinfo": [info]});
    json!({"batchcomplete": true, "query": {"pages": [page]}}).to_string()
}

/// Has a file of this size and type.
fn has(fake: &Fake, name: &str, size: (u32, u32), mime: &str) {
    let page = page(name, &info(name, size, mime));
    fake.reply(format!("File%3A{name}"), 200, &JSON, page);
}

/// The references of what is offered.
async fn offered(fake: &Fake, key: &PictureKey) -> Vec<String> {
    let offers = wikimedia(fake)
        .offers(key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    offers.into_iter().map(|offer| offer.reference).collect()
}

#[tokio::test]
async fn wide_picture_of_an_item_is_a_portrait_and_a_header() {
    let fake = fake();
    claims(&fake, &[claim("normal", "Moss.jpg")]);
    has(&fake, "Moss.jpg", (4000, 2000), "image/jpeg");
    let key = item("Q42");
    let wikimedia = wikimedia(&fake);
    assert!(wikimedia.takes(&key));
    let offers = wikimedia
        .offers(&key, SubjectKind::Unknown, Interactive)
        .await
        .unwrap()
        .into_offers();
    let offer = |kind, name: &str| PictureOffer {
        kind,
        found_by: key.clone(),
        reference: format!("{name}/File:Moss.jpg"),
        address: copy("Moss.jpg"),
        size: Some((1280, 640)),
        credit: Some(PictureCredit {
            line: "Wren & Bram — CC BY-SA 4.0 (Wikimedia Commons)".to_owned(),
            link: Some("https://commons.wikimedia.org/wiki/File:Moss.jpg".to_owned()),
        }),
    };
    let expected = [
        offer(PictureKind::ArtistPortrait, "portrait"),
        offer(PictureKind::ArtistHeader, "header"),
    ];
    assert_eq!(offers, expected);
    let seen = fake.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].path, format!("/w/api.php?{CLAIMS}"));
    let query = "action=query&format=json&formatversion=2&prop=imageinfo&redirects=1\
        &iiprop=url%7Csize%7Cmime%7Cextmetadata&iiurlwidth=1280&titles=File%3AMoss.jpg";
    assert_eq!(seen[1].path, format!("/w/api.php?{query}"));
    assert!(seen.iter().all(|seen| seen.user_agent == USER_AGENT));
}

#[tokio::test]
async fn header_has_to_be_wide() {
    let fake = fake();
    for (size, is_header) in [
        ((1280, 640), true),
        ((1279, 640), false),
        ((1300, 1000), true),
        ((1300, 1001), false),
        ((1200, 1199), false),
        ((2000, 3000), false),
    ] {
        has(&fake, "Moss.png", size, "image/png");
        let mut expected = vec!["portrait/File:Moss.png"];
        expected.extend(is_header.then_some("header/File:Moss.png"));
        assert_eq!(
            offered(&fake, &file("Moss.png")).await,
            expected,
            "{size:?}"
        );
    }
}

#[tokio::test]
async fn picture_no_wider_than_the_copy_is_offered_as_it_was_uploaded() {
    let fake = fake();
    let wikimedia = wikimedia(&fake);
    for (size, expected) in [
        ((400, 300), (address("Moss.jpg"), (400, 300))),
        ((1280, 1000), (address("Moss.jpg"), (1280, 1000))),
        ((2560, 1000), (copy("Moss.jpg"), (1280, 500))),
    ] {
        has(&fake, "Moss.jpg", size, "image/jpeg");
        let offers = wikimedia
            .offers(&file("Moss.jpg"), SubjectKind::Unknown, Interactive)
            .await;
        let offer = offers.unwrap().into_offers().remove(0);
        assert_eq!((offer.address, offer.size.unwrap()), expected);
    }
}

#[tokio::test]
async fn best_rank_is_read_and_a_deprecated_one_never() {
    let fake = fake();
    for name in ["A.jpg", "B.jpg", "C.jpg"] {
        has(&fake, name, (600, 800), "image/jpeg");
    }
    let unknown = json!({"rank": "preferred", "mainsnak": {"snaktype": "somevalue"}});
    let [worst, normal, best, blank] = [
        claim("deprecated", "A.jpg"),
        claim("normal", "B.jpg"),
        claim("preferred", "C.jpg"),
        claim("preferred", " "),
    ];
    for (given, expected) in [
        (vec![&worst, &normal, &best], vec!["portrait/File:C.jpg"]),
        (vec![&worst, &normal], vec!["portrait/File:B.jpg"]),
        (vec![&unknown, &normal], vec!["portrait/File:B.jpg"]),
        (vec![&blank, &normal], vec!["portrait/File:B.jpg"]),
        (vec![&worst], vec![]),
    ] {
        let given: Vec<_> = given.into_iter().cloned().collect();
        claims(&fake, &given);
        assert_eq!(offered(&fake, &item("Q42")).await, expected);
    }
}

#[tokio::test]
async fn every_file_of_an_item_is_asked_about_up_to_a_limit() {
    let fake = fake();
    let names: Vec<_> = (0..9).map(|nth| format!("{nth}.jpg")).collect();
    for name in &names {
        has(&fake, name, (600, 800), "image/jpeg");
    }
    let mut given = vec![claim("normal", "a|b.jpg"), claim("normal", " ")];
    given.extend(names.iter().map(|name| claim("normal", name)));
    claims(&fake, &given);
    let expected: Vec<_> = (0..5)
        .map(|nth| format!("portrait/File:{nth}.jpg"))
        .collect();
    assert_eq!(offered(&fake, &item("Q42")).await, expected);
}

#[tokio::test]
async fn item_without_a_picture_is_an_answer() {
    let fake = fake();
    for reply in [
        r#"{"claims":{}}"#,
        r#"{"claims":[]}"#,
        r#"{"error":{"code":"no-such-entity","info":"SENTINEL"}}"#,
    ] {
        fake.reply(CLAIMS.to_owned(), 200, &JSON, reply);
        assert_eq!(offered(&fake, &item("Q42")).await, [""; 0], "{reply}");
    }
}

#[tokio::test]
async fn file_that_is_not_there_is_an_answer() {
    let fake = fake();
    let missing = json!({"ns": 6, "title": "File:Moss.jpg", "missing": true});
    let missing = json!({"batchcomplete": true, "query": {"pages": [missing]}});
    fake.reply(
        "File%3AMoss.jpg".to_owned(),
        200,
        &JSON,
        missing.to_string(),
    );
    assert_eq!(offered(&fake, &file("Moss.jpg")).await, [""; 0]);
}

#[tokio::test]
async fn what_cannot_be_read_as_a_picture_is_passed_over() {
    let fake = fake();
    for mime in [
        "image/svg+xml",
        "image/webp",
        "image/tiff",
        "image/gif",
        "application/pdf",
        "video/webm",
        "audio/ogg",
    ] {
        has(&fake, "Moss", (4000, 2000), mime);
        assert_eq!(offered(&fake, &file("Moss")).await, [""; 0], "{mime}");
    }
}

#[tokio::test]
async fn file_that_was_renamed_goes_by_its_new_name() {
    let fake = fake();
    let new = page("New.jpg", &info("New.jpg", (600, 800), "image/jpeg"));
    fake.reply("File%3AOld+%26+%C3%A9.jpg".to_owned(), 200, &JSON, new);
    let offered = offered(&fake, &file("Old & é.jpg")).await;
    assert_eq!(offered, ["portrait/File:New.jpg"]);
}

#[tokio::test]
async fn file_that_says_nothing_of_itself_is_credited_to_commons() {
    let fake = fake();
    let mut info = info("Moss.jpg", (600, 800), "image/jpeg");
    for said in [json!([]), json!(null), json!({"Artist": {"value": 7}})] {
        info["extmetadata"] = said;
        fake.reply(
            "File%3AMoss.jpg".to_owned(),
            200,
            &JSON,
            page("Moss.jpg", &info),
        );
        let offers = wikimedia(&fake)
            .offers(&file("Moss.jpg"), SubjectKind::Unknown, Interactive)
            .await;
        let credit = offers.unwrap().into_offers().remove(0).credit.unwrap();
        assert_eq!(credit.line, "Wikimedia Commons");
    }
}

#[tokio::test]
async fn file_without_a_page_is_credited_without_a_link() {
    let fake = fake();
    let mut info = info("Moss.jpg", (600, 800), "image/jpeg");
    info["descriptionurl"] = json!("");
    let page = page("Moss.jpg", &info);
    fake.reply("File%3AMoss.jpg".to_owned(), 200, &JSON, page);
    let offers = wikimedia(&fake)
        .offers(&file("Moss.jpg"), SubjectKind::Unknown, Interactive)
        .await;
    let credit = offers.unwrap().into_offers().remove(0).credit.unwrap();
    assert_eq!(credit.link, None);
}

#[tokio::test]
async fn service_that_could_not_answer_may_later() {
    let fake = fake();
    let wikimedia = wikimedia(&fake);
    let error = r#"{"error":{"code":"ratelimited","info":"SENTINEL"}}"#;
    fake.reply(CLAIMS.to_owned(), 200, &JSON, error);
    fake.reply("File%3AMoss.jpg".to_owned(), 200, &JSON, error);
    for (key, name) in [
        (item("Q42"), "Wikidata"),
        (file("Moss.jpg"), "Wikimedia Commons"),
        (file("404.jpg"), "Wikimedia Commons"),
    ] {
        let failed = wikimedia
            .offers(&key, SubjectKind::Unknown, Interactive)
            .await
            .unwrap_err();
        assert!(!failed.is_unreadable() && !failed.is_denied(), "{failed}");
        let shown = failed.to_string();
        assert!(
            shown.starts_with(name) && !shown.contains("SENTINEL"),
            "{shown}"
        );
    }
}

#[tokio::test]
async fn reply_that_is_not_as_expected_is_a_failure() {
    let fake = fake();
    let wikimedia = wikimedia(&fake);
    for body in [
        "SENTINEL",
        "{}",
        r#"{"claims":false}"#,
        r#"{"claims":["SENTINEL"]}"#,
        r#"{"claims":{"P18":["SENTINEL"]}}"#,
        r#"{"query":{"pages":[{"title":"SENTINEL","imageinfo":[{}]}]}}"#,
    ] {
        for (path, key) in [(CLAIMS, item("Q42")), ("File%3AMoss.jpg", file("Moss.jpg"))] {
            fake.reply(path.to_owned(), 200, &JSON, body);
            let failed = wikimedia
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .unwrap_err();
            assert!(failed.is_unreadable(), "{failed}");
            assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
        }
    }
}

#[tokio::test]
async fn nothing_is_sent_for_what_it_is_not_asked_by() {
    let fake = fake();
    let wikimedia = wikimedia(&fake);
    let names = PictureKey::Names {
        artist: "Moss Arcade".to_owned(),
        title: "Low Tide".to_owned(),
    };
    let mut refused = vec![
        names,
        PictureKey::Id(ExternalId::new("discogs:artist", "42")),
    ];
    refused.extend(["", "42", "Q042", "Q42&x=1", "q42"].map(item));
    refused.extend(["", " ", "../a.jpg", "a\\b.jpg", "a|b.jpg", "a\n.jpg"].map(file));
    refused.push(file(&"a".repeat(241)));
    for key in refused {
        assert!(!wikimedia.takes(&key), "{key:?}");
        assert!(
            wikimedia
                .offers(&key, SubjectKind::Unknown, Interactive)
                .await
                .is_err(),
            "{key:?}"
        );
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn picture_is_downloaded_from_where_it_was_offered() {
    let fake = fake();
    has(&fake, "Moss.jpg", (600, 800), "image/jpeg");
    let wikimedia = wikimedia(&fake);
    let offers = wikimedia
        .offers(&file("Moss.jpg"), SubjectKind::Unknown, Interactive)
        .await;
    let mut offer = offers.unwrap().into_offers().remove(0);
    offer.address = format!("{}picture", fake.base_url());
    fake.reply("picture".to_owned(), 200, &[], "picture");
    let there = wikimedia.download(&offer, Interactive).await.unwrap();
    assert!(there.is_some());
}

#[test]
fn both_hosts_of_pictures_are_known() {
    for address in [address("Moss.jpg"), copy("Moss.jpg")] {
        let host = address.split('/').nth(2).unwrap().to_owned();
        assert!(HABITS.hosts.contains(&host.as_str()), "{host}");
    }
}

#[tokio::test]
async fn stopping_ends_both_lookups() {
    let fake = fake();
    let wikimedia = wikimedia(&fake);
    wikimedia.stop();
    for (key, why) in [
        (item("Q42"), "Wikidata lookup stopped"),
        (file("Moss.jpg"), "Wikimedia Commons lookup stopped"),
    ] {
        let stopped = wikimedia
            .offers(&key, SubjectKind::Unknown, Interactive)
            .await
            .unwrap_err();
        assert_eq!(stopped.to_string(), why);
    }
    assert_eq!(fake.seen(), []);
}

#[tokio::test]
async fn wikidata_wait_also_holds_commons() {
    let fake = fake();
    let source = wikimedia(&fake);
    fake.refuse_once(CLAIMS.to_owned(), 429, &[("Retry-After", "3600")]);
    for key in [item("Q42"), file("Moss.jpg")] {
        let error = source
            .offers(&key, SubjectKind::Unknown, Interactive)
            .await
            .unwrap_err();
        assert!(error.retry_after().unwrap() > Duration::from_secs(3500));
    }
    assert_eq!(fake.seen().len(), 1);
}

#[tokio::test]
async fn person_subject_rejects_group_wikidata_item_without_asking_commons() {
    for group_class in ["Q215380", "Q5741069", "Q2088357", "Q43229", "Q18127"] {
        let fake = fake();
        claims(&fake, &[claim("normal", "Band.jpg")]);
        instances(&fake, &[instance_claim("normal", group_class)]);
        has(&fake, "Band.jpg", (1500, 900), "image/jpeg");
        let answer = wikimedia(&fake)
            .offers(&item("Q42"), SubjectKind::Person, Interactive)
            .await
            .unwrap();
        assert_eq!(
            answer,
            PictureOffers::empty(EmptyOffers::KindMismatch {
                expected: SubjectKind::Person,
                actual: SubjectKind::Group,
            }),
            "{group_class}"
        );
        // Only P18 and P31 were fetched; Commons imageinfo was never called.
        assert_eq!(fake.seen().len(), 2, "{group_class}");
    }
}

#[tokio::test]
async fn group_subject_rejects_human_wikidata_item_without_asking_commons() {
    let fake = fake();
    claims(&fake, &[claim("normal", "Solo.jpg")]);
    instances(&fake, &[instance_claim("normal", "Q5")]);
    has(&fake, "Solo.jpg", (1500, 900), "image/jpeg");
    let answer = wikimedia(&fake)
        .offers(&item("Q42"), SubjectKind::Group, Interactive)
        .await
        .unwrap();
    assert_eq!(
        answer,
        PictureOffers::empty(EmptyOffers::KindMismatch {
            expected: SubjectKind::Group,
            actual: SubjectKind::Person,
        })
    );
    assert_eq!(fake.seen().len(), 2);
}

#[tokio::test]
async fn matching_or_ambiguous_wikidata_kind_keeps_offers() {
    for (expected, p31) in [
        (SubjectKind::Person, vec![instance_claim("normal", "Q5")]),
        (
            SubjectKind::Group,
            vec![instance_claim("normal", "Q215380")],
        ),
        (SubjectKind::Person, vec![]),
        (
            SubjectKind::Person,
            vec![
                instance_claim("normal", "Q5"),
                instance_claim("normal", "Q215380"),
            ],
        ),
        (
            SubjectKind::Person,
            vec![instance_claim("deprecated", "Q215380")],
        ),
    ] {
        let fake = fake();
        claims(&fake, &[claim("normal", "Moss.jpg")]);
        instances(&fake, &p31);
        has(&fake, "Moss.jpg", (800, 800), "image/jpeg");
        let answer = wikimedia(&fake)
            .offers(&item("Q42"), expected, Interactive)
            .await
            .unwrap();
        assert_eq!(answer.into_offers().len(), 1, "{expected:?} {p31:?}");
    }
}

#[tokio::test]
async fn no_such_entity_and_empty_claims_distinguish_negative_reasons() {
    let fake = fake();
    fake.reply(
        CLAIMS.to_owned(),
        200,
        &JSON,
        r#"{"error":{"code":"no-such-entity","info":"SENTINEL"}}"#,
    );
    let not_found = wikimedia(&fake)
        .offers(&item("Q42"), SubjectKind::Person, Interactive)
        .await
        .unwrap();
    assert_eq!(not_found, PictureOffers::empty(EmptyOffers::NotFound));

    fake.reply(CLAIMS.to_owned(), 200, &JSON, r#"{"claims":{}}"#);
    let empty = wikimedia(&fake)
        .offers(&item("Q42"), SubjectKind::Person, Interactive)
        .await
        .unwrap();
    assert_eq!(empty, PictureOffers::empty(EmptyOffers::NoPictures));
    // P31 was never fetched when P18 was absent or empty.
    assert_eq!(fake.seen().len(), 2);
}
