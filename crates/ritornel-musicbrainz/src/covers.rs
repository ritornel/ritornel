//! The Cover Art Archive as a [`PictureSource`]: the fronts that it has
//! for a MusicBrainz release, or for a release group. What leaves the machine is
//! that ID. See "Pictures" in docs/internals/plugins.md.

use std::collections::BTreeMap;

use ritornel_source::client::{Client, Habits};
use ritornel_source::{
    BoxFuture, Description, Download, Error, PictureKey, PictureKind, PictureOffer, PictureSource,
    Priority, is_mbid,
};
use serde::Deserialize;

use crate::release::{RELEASE, RELEASE_GROUP};

const BASE_URL: &str = "https://coverartarchive.org/";

/// The archive, and the pace that MusicBrainz is asked at: it states none of its
/// own. A redirect takes a turn too, and each of its answers has two.
const DESCRIPTION: Description = Description {
    key: "coverartarchive",
    name: "Cover Art Archive",
    ..crate::DESCRIPTION
};

/// It holds nothing itself, and sends every request on to the Internet Archive.
const HABITS: Habits = Habits {
    hosts: &["coverartarchive.org", "archive.org"],
    busy_is_403: false,
    nothing_is_a_page: true,
    json_as_javascript: false,
};

/// The most a list of pictures may hold: that of a thousand takes less.
const MAX_LIST_BYTES: usize = 1024 * 1024;

/// The Cover Art Archive, asked on the caller's Tokio runtime.
#[derive(Debug)]
pub struct CoverArtArchive {
    client: Client,
}

impl CoverArtArchive {
    /// What it is, and the pace that it is asked at.
    pub const DESCRIPTION: &Description = &DESCRIPTION;

    /// Where it is.
    pub const BASE_URL: &str = BASE_URL;

    /// The client of the archive. Nothing is sent.
    pub fn new() -> Result<Self, Error> {
        let client = Client::new(&DESCRIPTION, BASE_URL, None)?.with(HABITS);
        Ok(Self { client })
    }

    /// The client of a fake at a loopback address, with no pause but one it
    /// asks for. Any other address is refused.
    #[cfg(any(test, feature = "fake"))]
    pub fn on_loopback(url: &str) -> Result<Self, Error> {
        let description = Description {
            pace: std::time::Duration::ZERO,
            backoff: &[],
            ..DESCRIPTION
        };
        let client = Client::on_loopback(&description, url, None)?.with(HABITS);
        Ok(Self { client })
    }

    async fn ask(&self, key: &PictureKey, priority: Priority) -> Result<Vec<PictureOffer>, Error> {
        let path = path(key).ok_or_else(|| {
            Error::source("the Cover Art Archive is asked only by a release or release group ID")
        })?;
        let reply = self
            .client
            .join(priority)
            .get(&path, MAX_LIST_BYTES)
            .await?;
        if reply.status == 200 {
            return read_covers(&reply.body, key);
        }
        // Its own answer. Any other is about the request, or from elsewhere.
        if reply.body.contains("No cover art found") {
            return Ok(Vec::new());
        }
        Err(Error::source(
            "the Cover Art Archive's reply that there is nothing was not its own (404)",
        ))
    }
}

/// Where the pictures of a release or a release group are listed.
fn path(key: &PictureKey) -> Option<String> {
    let PictureKey::Id(id) = key else { return None };
    let kind = match id.scheme.as_str() {
        RELEASE => "release",
        RELEASE_GROUP => "release-group",
        _ => return None,
    };
    is_mbid(&id.value).then(|| format!("{kind}/{}", id.value))
}

/// The parts of a list that are read.
#[derive(Deserialize)]
struct List {
    images: Vec<Image>,
}

/// The archive's number for a picture, or the same as text.
#[derive(Deserialize)]
#[serde(untagged)]
enum ImageId {
    Number(u64),
    Text(String),
}

#[derive(Deserialize)]
struct Image {
    id: ImageId,
    /// Whether it is the one front that the archive shows for the release.
    front: bool,
    /// Such as `Front`, `Back` or `Booklet`. One picture may be several.
    types: Vec<String>,
    /// The picture as it was uploaded.
    image: String,
    /// Smaller copies, by their longest side. A list may have only the names
    /// from before those: `large` is of 500 pixels.
    thumbnails: BTreeMap<String, String>,
}

/// Reads the fronts among the pictures of a release or a release group, in the
/// archive's order. It uses no network and no clock.
fn read_covers(body: &str, key: &PictureKey) -> Result<Vec<PictureOffer>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let list: List = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        Error::unreadable(format!(
            "the Cover Art Archive's list is not as expected: line {line}, column {column}"
        ))
    })?;
    let fronts = list.images.into_iter().filter(Image::is_front);
    Ok(fronts.map(|image| image.offer(key)).collect())
}

impl Image {
    fn is_front(&self) -> bool {
        self.front || self.types.iter().any(|of| of == "Front")
    }

    fn offer(self, key: &PictureKey) -> PictureOffer {
        // An upload may be of any size and kind. Its copies are JPEGs.
        let copy = ["1200", "500", "large"]
            .iter()
            .filter_map(|side| self.thumbnails.get(*side))
            .find(|address| !address.is_empty());
        let address = copy.unwrap_or(&self.image);
        // It lists its addresses without the `s`, and answers with it.
        let address = match address.strip_prefix("http://coverartarchive.org/") {
            Some(path) => format!("{BASE_URL}{path}"),
            None => address.clone(),
        };
        PictureOffer {
            kind: PictureKind::AlbumCover,
            found_by: key.clone(),
            reference: match self.id {
                ImageId::Number(id) => id.to_string(),
                ImageId::Text(id) => id,
            },
            address,
            size: None,
            credit: None,
        }
    }
}

impl PictureSource for CoverArtArchive {
    fn description(&self) -> &Description {
        &DESCRIPTION
    }

    fn takes(&self, key: &PictureKey) -> bool {
        path(key).is_some()
    }

    fn offers<'a>(
        &'a self,
        key: &'a PictureKey,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<PictureOffer>, Error>> {
        Box::pin(self.ask(key, priority))
    }

    fn download<'a>(
        &'a self,
        offer: &'a PictureOffer,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Download>, Error>> {
        Box::pin(async move { self.client.join(priority).picture(&offer.address).await })
    }

    fn stop(&self) {
        self.client.stop();
    }
}

#[cfg(test)]
mod tests {
    use ritornel_source::ExternalId;
    use ritornel_source::Priority::Interactive;
    use ritornel_source::fake::Fake;
    use serde_json::{Value, json};

    use super::*;

    const ID: &str = "00000001-0000-4000-8000-000000000000";
    const JSON: [(&str, &str); 1] = [("Content-Type", "application/json")];
    const PAGE: [(&str, &str); 1] = [("Content-Type", "text/html; charset=utf-8")];

    fn fake() -> (Fake, CoverArtArchive) {
        let fake = Fake::start("/", |path| vec![path.to_owned()]);
        let archive = CoverArtArchive::on_loopback(&fake.base_url()).unwrap();
        (fake, archive)
    }

    fn key(scheme: &str) -> PictureKey {
        PictureKey::Id(ExternalId::new(scheme, ID))
    }

    /// A picture as the archive lists it, with copies of these sides.
    fn image(id: Value, front: bool, types: &[&str], sides: &[&str]) -> Value {
        let at = format!("http://coverartarchive.org/release/{ID}/{id}").replace('"', "");
        let copies = sides.iter().map(|side| {
            let copy = format!("{at}-{side}.jpg");
            ((*side).to_owned(), copy.into())
        });
        let copies: serde_json::Map<String, Value> = copies.collect();
        json!({"approved": true, "front": front, "back": false, "types": types, "id": id,
            "comment": "", "edit": 1, "image": format!("{at}.png"), "thumbnails": copies})
    }

    fn list(images: &[Value]) -> String {
        let release = format!("https://musicbrainz.org/release/{ID}");
        json!({"images": images, "release": release}).to_string()
    }

    #[tokio::test]
    async fn fronts_of_a_release_and_of_its_group_are_offered() {
        let (fake, archive) = fake();
        let sides = ["250", "500", "1200", "small", "large"];
        let images = [
            image(json!(11), false, &["Back"], &sides),
            image(json!(12), true, &["Front"], &sides),
            image(json!("13"), false, &["Front", "Booklet"], &["250", "500"]),
            image(json!(14), false, &["Front"], &[]),
        ];
        for (scheme, kind) in [(RELEASE, "release"), (RELEASE_GROUP, "release-group")] {
            fake.reply(format!("{kind}/{ID}"), 200, &JSON, list(&images));
            let key = key(scheme);
            let offers = archive.offers(&key, Interactive).await.unwrap();
            let offer = |id: &str, file: &str| PictureOffer {
                kind: PictureKind::AlbumCover,
                found_by: key.clone(),
                reference: id.to_owned(),
                address: format!("https://coverartarchive.org/release/{ID}/{file}"),
                size: None,
                credit: None,
            };
            let expected = [
                offer("12", "12-1200.jpg"),
                offer("13", "13-500.jpg"),
                offer("14", "14.png"),
            ];
            assert_eq!(offers, expected, "{kind}");
        }
    }

    #[test]
    fn largest_copy_that_has_an_address_is_offered() {
        for (copies, expected) in [
            (json!({"1200": "a", "500": "b", "large": "c"}), "a"),
            (json!({"1200": "", "500": "b", "large": "c"}), "b"),
            (json!({"250": "d", "small": "d", "large": "c"}), "c"),
            (json!({"1200": "", "500": "", "large": ""}), "whole"),
            (json!({"250": "d", "small": "d"}), "whole"),
        ] {
            let mut image = image(json!(12), true, &["Front"], &[]);
            image["image"] = "whole".into();
            image["thumbnails"] = copies.clone();
            let offers = read_covers(&list(&[image]), &key(RELEASE)).unwrap();
            assert_eq!(offers[0].address, expected, "{copies}");
        }
    }

    #[test]
    fn picture_without_a_number_is_a_failure() {
        for id in [json!(null), json!([]), json!({}), json!(true), json!(-1)] {
            let image = image(id.clone(), true, &["Front"], &["1200"]);
            let failed = read_covers(&list(&[image]), &key(RELEASE)).unwrap_err();
            assert!(failed.is_unreadable(), "{id}");
        }
    }

    /// As it always sends one on.
    #[tokio::test]
    async fn list_is_read_where_the_archive_sends_it_on_to() {
        let (fake, archive) = fake();
        let to = |path| [("Location", path)];
        fake.reply(
            format!("release/{ID}"),
            307,
            &to("/download/index.json"),
            "",
        );
        fake.reply(
            "download/index.json".to_owned(),
            302,
            &to("/0/index.json"),
            "",
        );
        let images = [image(json!(12), true, &["Front"], &["1200"])];
        fake.reply("0/index.json".to_owned(), 200, &JSON, list(&images));
        let offers = archive.offers(&key(RELEASE), Interactive).await.unwrap();
        assert_eq!(offers.len(), 1);
    }

    #[tokio::test]
    async fn only_its_own_word_says_that_there_is_nothing() {
        let (fake, archive) = fake();
        let path = format!("release/{ID}");
        let own = format!("<p>No cover art found for release {ID}</p>");
        fake.reply(path.clone(), 404, &PAGE, own);
        let none = archive.offers(&key(RELEASE), Interactive).await;
        assert_eq!(none, Ok(Vec::new()));
        fake.reply(path.clone(), 404, &PAGE, "<p>Sign in to the network</p>");
        assert!(archive.offers(&key(RELEASE), Interactive).await.is_err());
        fake.reply(path, 200, &PAGE, "<p>Sign in to the network</p>");
        assert!(archive.offers(&key(RELEASE), Interactive).await.is_err());
    }

    #[tokio::test]
    async fn list_that_is_not_as_expected_is_a_failure() {
        let (fake, archive) = fake();
        let mut image = image(json!(12), true, &["Front"], &["1200"]);
        image.as_object_mut().unwrap().remove("types");
        for body in ["{}".to_owned(), "SENTINEL".to_owned(), list(&[image])] {
            fake.reply(format!("release/{ID}"), 200, &JSON, body);
            let failed = archive
                .offers(&key(RELEASE), Interactive)
                .await
                .unwrap_err();
            assert!(failed.is_unreadable(), "{failed}");
            assert!(!failed.to_string().contains("SENTINEL"), "{failed}");
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_for_what_it_is_not_asked_by() {
        let (fake, archive) = fake();
        let names = PictureKey::Names {
            artist: "Moss Arcade".to_owned(),
            title: "Low Tide".to_owned(),
        };
        let not_an_id = PictureKey::Id(ExternalId::new(RELEASE, "../release-group"));
        for key in [key("musicbrainz:recording"), not_an_id, names] {
            assert!(!archive.takes(&key), "{key:?}");
            assert!(archive.offers(&key, Interactive).await.is_err(), "{key:?}");
        }
        assert_eq!(fake.seen(), []);
    }
}
