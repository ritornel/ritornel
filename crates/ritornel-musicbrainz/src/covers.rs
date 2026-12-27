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

/// What the names of an upload's copies end in, by their longest side. `large` is of 500
/// pixels, and `small` of 250.
const COPIES: [&str; 5] = ["-1200", "-500", "-250", "-large", "-small"];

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

    /// Downloads the largest copy of a picture that is there, or else the upload. Only
    /// word that one is not there leads to the next: while the archive is down, the
    /// largest is waited for.
    async fn largest(&self, address: &str, priority: Priority) -> Result<Option<Download>, Error> {
        let mut lookup = self.client.join(priority);
        for address in candidates(address) {
            let picture = lookup.picture(&address).await?;
            if picture.is_some() {
                return Ok(picture);
            }
        }
        Ok(None)
    }
}

/// An address without what may follow the name of its file.
fn without_query(address: &str) -> &str {
    let end = address.find(['?', '#']).unwrap_or(address.len());
    address.get(..end).unwrap_or(address)
}

/// An address without its extension, and that with its dot, both without a query.
fn split(address: &str) -> (&str, &str) {
    let address = without_query(address);
    let dot = address.rfind('.');
    let split = dot.and_then(|dot| address.split_at_checked(dot));
    split
        .filter(|(_, extension)| !extension.contains('/'))
        .unwrap_or((address, ""))
}

/// The address of an upload without its extension, by its own or that of a copy.
fn stem(address: &str) -> &str {
    let (mut stem, _) = split(address);
    while let Some(upload) = COPIES.iter().find_map(|copy| stem.strip_suffix(copy)) {
        stem = upload;
    }
    stem
}

/// Where a picture may be, the best first. The archive makes copies of 1,200 pixels that
/// its lists may leave out, and lists copies that it does not have.
fn candidates(address: &str) -> Vec<String> {
    let stem = stem(address);
    let mut all = vec![format!("{stem}-1200.jpg"), format!("{stem}-500.jpg")];
    if !all.iter().any(|copy| copy == without_query(address)) {
        all.push(address.to_owned());
    }
    all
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
    #[serde(default)]
    image: String,
    /// The copies that the archive lists, by their longest side or by a name.
    #[serde(default)]
    thumbnails: BTreeMap<String, String>,
}

/// Reads the fronts among the pictures of a release or a release group, in the
/// archive's order. One without any address is left out. It uses no network and no clock.
fn read_covers(body: &str, key: &PictureKey) -> Result<Vec<PictureOffer>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let list: List = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        Error::unreadable(format!(
            "the Cover Art Archive's list is not as expected: line {line}, column {column}"
        ))
    })?;
    let fronts = list.images.into_iter().filter(Image::is_front);
    Ok(fronts.filter_map(|image| image.offer(key)).collect())
}

impl Image {
    fn is_front(&self) -> bool {
        self.front || self.types.iter().any(|of| of == "Front")
    }

    /// `None` where neither the upload nor a copy has an address.
    fn offer(self, key: &PictureKey) -> Option<PictureOffer> {
        let copies = ["1200", "500", "large", "250", "small"].iter();
        let copies = copies.filter_map(|side| self.thumbnails.get(*side));
        let mut addresses = std::iter::once(&self.image).chain(copies);
        let address = addresses.find(|address| !without_query(address).is_empty())?;
        // It lists its addresses without the `s`, and answers with it.
        let (base, path) = match address.strip_prefix("http://coverartarchive.org/") {
            Some(path) => (BASE_URL, path),
            None => ("", address.as_str()),
        };
        // That of the upload, also where only a copy is listed: see `needs_refresh`.
        let address = format!("{base}{}{}", stem(path), split(path).1);
        Some(PictureOffer {
            kind: PictureKind::AlbumCover,
            found_by: key.clone(),
            reference: match self.id {
                ImageId::Number(id) => id.to_string(),
                ImageId::Text(id) => id,
            },
            address,
            size: None,
            credit: None,
        })
    }
}

impl PictureSource for CoverArtArchive {
    fn gate(&self) -> Option<&ritornel_source::client::Gate> {
        Some(self.client.gate())
    }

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
        self.client.operation(self.ask(key, priority))
    }

    fn download<'a>(
        &'a self,
        offer: &'a PictureOffer,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<Download>, Error>> {
        self.client
            .operation(self.largest(&offer.address, priority))
    }

    /// An offer once had the address of a copy, which says nothing of the upload. One that
    /// was stored from the largest copy is as good as it gets.
    fn needs_refresh(&self, address: &str, is_dropped: bool) -> bool {
        let (name, _) = split(address);
        stem(address) != name && (is_dropped || !name.ends_with("-1200"))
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
                offer("12", "12.png"),
                offer("13", "13.png"),
                offer("14", "14.png"),
            ];
            assert_eq!(offers, expected, "{kind}");
        }
    }

    /// It would be asked for again for ever otherwise.
    #[tokio::test]
    async fn address_of_an_offer_is_never_that_of_a_copy() {
        let (_, archive) = fake();
        for (upload, copies, expected) in [
            ("a/1.png", json!({"1200": "a/1-1200.jpg"}), "a/1.png"),
            ("", json!({"1200": "a/1-1200.jpg", "500": "b"}), "a/1.jpg"),
            ("", json!({"1200": "", "500": "a/1-500.jpg"}), "a/1.jpg"),
            ("", json!({"large": "a/1-large.jpg"}), "a/1.jpg"),
            ("a/1-500-500.jpg", json!({}), "a/1.jpg"),
            ("a.b/1", json!({}), "a.b/1"),
            ("a/1.png?v=3.2", json!({}), "a/1.png"),
            ("a/1-500.jpg?v=3.2#a.b", json!({}), "a/1.jpg"),
        ] {
            let mut image = image(json!(12), true, &["Front"], &[]);
            image["image"] = upload.into();
            image["thumbnails"] = copies;
            let offers = read_covers(&list(&[image]), &key(RELEASE)).unwrap();
            let address = &*offers[0].address;
            assert_eq!(address, expected, "{upload}");
            for is_dropped in [false, true] {
                assert!(!archive.needs_refresh(address, is_dropped), "{address}");
            }
        }
    }

    #[test]
    fn upload_that_is_not_listed_is_known_by_its_copies() {
        for (copies, expected) in [
            (Some(json!({"500": "a/12-500.jpg"})), Some("a/12.jpg")),
            (Some(json!({"250": "a/12-250.jpg"})), Some("a/12.jpg")),
            (Some(json!({"small": "a/12-small.jpg"})), Some("a/12.jpg")),
            (Some(json!({"250": "", "small": ""})), None),
            (Some(json!({})), None),
            (None, None),
        ] {
            let mut broken = image(json!(12), true, &["Front"], &[]);
            let fields = broken.as_object_mut().unwrap();
            fields.remove("image");
            fields.remove("thumbnails");
            fields.extend(copies.map(|copies| ("thumbnails".to_owned(), copies)));
            // What is wrong with one says nothing of the others.
            let whole = image(json!(13), true, &["Front"], &[]);
            let offers = read_covers(&list(&[broken, whole]), &key(RELEASE)).unwrap();
            let first = (offers.len() == 2).then(|| offers[0].address.as_str());
            assert_eq!(first, expected);
            assert_eq!(offers.last().unwrap().reference, "13");
        }
    }

    #[tokio::test]
    async fn offer_of_a_copy_is_asked_for_again() {
        let (_, archive) = fake();
        for (file, if_there, if_dropped) in [
            ("12-1200.jpg", false, true),
            ("12-500.jpg", true, true),
            ("12-250.jpg", true, true),
            ("12-large.jpg", true, true),
            ("12-small.jpg", true, true),
            ("12.jpg", false, false),
            ("12.png", false, false),
            ("1200.jpg", false, false),
            ("12.png?v=3.2", false, false),
            ("12-500.jpg?v=3.2", true, true),
            ("12-1200.jpg#a.b", false, true),
        ] {
            let address = format!("https://coverartarchive.org/release/{ID}/{file}");
            let again = [false, true].map(|of| archive.needs_refresh(&address, of));
            assert_eq!(again, [if_there, if_dropped], "{file}");
        }
    }

    /// Whether anything is downloaded of an offer with this address, where these files
    /// answer with these statuses and no other is there, and which were asked for.
    async fn download(address: &str, files: &[(&str, u16)]) -> (Result<bool, Error>, String) {
        let (fake, archive) = fake();
        for (file, status) in files {
            fake.reply((*file).to_owned(), *status, &[], "a picture");
        }
        let offer = PictureOffer {
            kind: PictureKind::AlbumCover,
            found_by: key(RELEASE),
            reference: "12".to_owned(),
            address: format!("{}{address}", fake.base_url()),
            size: None,
            credit: None,
        };
        let there = archive.download(&offer, Interactive).await;
        let asked: Vec<String> = fake.seen().into_iter().map(|seen| seen.path).collect();
        (there.map(|there| there.is_some()), asked.join(" "))
    }

    #[tokio::test]
    async fn largest_copy_that_is_there_is_downloaded() {
        let (large, small, upload) = ("a/12-1200.jpg", "a/12-500.jpg", "a/12.png");
        let all = "/a/12-1200.jpg /a/12-500.jpg /a/12.png";
        for (files, there, asked) in [
            (&[(large, 200), (small, 200)][..], true, "/a/12-1200.jpg"),
            (
                &[(small, 200), (upload, 200)],
                true,
                "/a/12-1200.jpg /a/12-500.jpg",
            ),
            (&[(large, 410), (small, 410), (upload, 200)], true, all),
            (&[(upload, 200)], true, all),
            (&[], false, all),
        ] {
            let found = download(upload, files).await;
            assert_eq!(found, (Ok(there), asked.to_owned()));
        }
    }

    /// Also by what an older reader stored.
    #[tokio::test]
    async fn no_address_is_asked_for_twice() {
        for (address, asked) in [
            ("12-1200.jpg", "/12-1200.jpg /12-500.jpg"),
            ("12-500.jpg", "/12-1200.jpg /12-500.jpg"),
            ("12-large.jpg", "/12-1200.jpg /12-500.jpg /12-large.jpg"),
            ("12.jpg", "/12-1200.jpg /12-500.jpg /12.jpg"),
            ("12.png?v=3.2", "/12-1200.jpg /12-500.jpg /12.png?v=3.2"),
            ("12-500.jpg?v=3.2", "/12-1200.jpg /12-500.jpg"),
        ] {
            let found = download(address, &[]).await;
            assert_eq!(found, (Ok(false), asked.to_owned()), "{address}");
        }
    }

    #[tokio::test]
    async fn smaller_copy_does_not_stand_in_while_the_archive_is_down() {
        for status in [429, 500, 503] {
            let files = [
                ("12-1200.jpg", status),
                ("12-500.jpg", 200),
                ("12.png", 200),
            ];
            let (there, seen) = download("12.png", &files).await;
            assert!(there.is_err(), "{status}");
            assert!(seen.split(' ').all(|path| path == "/12-1200.jpg"), "{seen}");
        }
    }

    /// Its list has only the names from before there were copies of 1,200 pixels.
    #[tokio::test]
    async fn copy_that_is_not_listed_is_asked_for_first() {
        let (fake, archive) = fake();
        let mut image = image(json!(12), true, &["Front"], &[]);
        image["image"] = format!("{}12.png", fake.base_url()).into();
        for side in ["large", "small"] {
            image["thumbnails"][side] = format!("{}12-{side}.jpg", fake.base_url()).into();
        }
        fake.reply(format!("release/{ID}"), 200, &JSON, list(&[image]));
        fake.reply("12-1200.jpg".to_owned(), 200, &[], "a picture");
        let offers = archive.offers(&key(RELEASE), Interactive).await.unwrap();
        let there = archive.download(&offers[0], Interactive).await;
        assert!(there.unwrap().is_some());
        assert_eq!(fake.seen().last().unwrap().path, "/12-1200.jpg");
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
