//! MusicBrainz as a [`DiscSource`]: the lookup by a table of contents, and the
//! readers of the replies to it and to a disc lookup, for what an album is
//! identified by. [`read_disc`] and [`read_close`] use no network and no
//! clock, so the same reply always reads the same.

use std::collections::HashSet;
use std::fmt;

use ritornel_source::{
    BoxFuture, Catalogue, CloseReleases, Description, DiscRelease, DiscSource, Error, ExternalId,
    Pressing, Priority, Reply, Toc,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::release::{ArtistCredit, Medium, RELEASE, RELEASE_GROUP, contributors, identity, page};
use crate::{DISC_INCLUDES, MAX_PAGES, MAX_REPLY_BYTES, MusicBrainz, PAGE_LIMIT, is_not_found};

/// The sectors before a disc's audio, which a table of contents counts.
const LEAD_IN: u64 = 150;

/// MusicBrainz counts at most this many releases ahead of the requested offset.
const CLOSEST: usize = 25;

/// Raised when [`read_disc`] or [`read_close`] would read the same reply
/// differently.
const READER_VERSION: u32 = 2;

/// The parts of the reply that are read. A field that always comes with
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES) is required, so that a reply
/// without it is a failure and never a release that says less.
#[derive(Deserialize)]
struct Disc {
    id: String,
    releases: Vec<Release>,
}

/// A page of the releases close to a table of contents, how many are known
/// so far, and how many come before the page.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Close {
    release_count: usize,
    release_offset: usize,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Release {
    #[serde(default, deserialize_with = "crate::release::text")]
    pub barcode: Option<String>,
    pub id: String,
    pub title: String,
    /// What tells it from others of its title, or empty.
    pub disambiguation: String,
    pub artist_credit: Vec<ArtistCredit>,
    /// Neither comes for a release that MusicBrainz has no date or place of.
    pub country: Option<String>,
    pub date: Option<String>,
    pub release_group: ReleaseGroup,
    pub media: Vec<DiscMedium>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct ReleaseGroup {
    pub id: String,
    pub title: String,
    /// Such as `Live` or `Remix`, beside `Album` or `Single`.
    pub secondary_types: Vec<String>,
    pub artist_credit: Vec<ArtistCredit>,
}

#[derive(Deserialize)]
pub(crate) struct DiscMedium {
    /// The discs it is known to be: pressings of one medium may differ.
    pub discs: Vec<DiscId>,
    #[serde(flatten)]
    pub medium: Medium,
}

#[derive(Deserialize)]
pub(crate) struct DiscId {
    id: String,
}

/// Reads the reply to a lookup of the disc `disc_id` with
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES). A disc MusicBrainz does not know
/// is on no release.
pub fn read_disc(disc_id: &str, reply: &Reply) -> Result<Vec<DiscRelease>, Error> {
    if is_not_found(reply)? {
        return Ok(Vec::new());
    }
    let disc: Disc = parsed(reply)?;
    if disc.id != disc_id {
        return Err(unexpected("it is about another disc"));
    }
    let read = disc
        .releases
        .into_iter()
        .map(|release| release.read(Some(disc_id)));
    read.collect()
}

/// Reads one page of the reply to a lookup by a table of contents: how many
/// releases are known so far, how many come before the page, and those on it.
/// With none close there is a page of none, and no 404.
pub fn read_close(reply: &Reply) -> Result<(usize, usize, Vec<DiscRelease>), Error> {
    let close: Close = parsed(reply)?;
    let read = close.releases.into_iter().map(|release| release.read(None));
    let releases = read.collect::<Result<_, _>>()?;
    Ok((close.release_count, close.release_offset, releases))
}

pub(crate) fn parsed<T: DeserializeOwned>(reply: &Reply) -> Result<T, Error> {
    if reply.status != 200 {
        return Err(unexpected(format_args!("status {}", reply.status)));
    }
    // Only where it went wrong: serde's own message quotes the reply.
    serde_json::from_str(&reply.body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(format_args!("line {line}, column {column}"))
    })
}

/// A failure to read the reply. `what` never holds anything the reply says,
/// as the message is logged.
pub(crate) fn unexpected(what: impl fmt::Display) -> Error {
    Error::source(format!(
        "MusicBrainz's list of releases is not as expected: {what}"
    ))
}

impl Release {
    /// The release, named by this disc ID or else by something other than one.
    pub(crate) fn read(self, disc_id: Option<&str>) -> Result<DiscRelease, Error> {
        if !self.media.iter().all(|of| of.medium.is_whole()) {
            return Err(unexpected("a disc without all its tracks"));
        }
        // One that is not MusicBrainz's fails the whole reply, as the others
        // may only seem to be the one album without it.
        let known = |scheme, id: &str| {
            identity(scheme, id).ok_or_else(|| unexpected("an ID that is none of MusicBrainz's"))
        };
        let group = self.release_group;
        Ok(DiscRelease {
            barcode: self.barcode.filter(|code| !code.is_empty()),
            edition: known(RELEASE, &self.id)?,
            album: known(RELEASE_GROUP, &group.id)?,
            album_title: Some(group.title).filter(|title| *title != self.title),
            version_notes: group.secondary_types,
            disambiguation: Some(self.disambiguation).filter(|note| !note.is_empty()),
            title: self.title,
            artists: contributors(&self.artist_credit),
            composer_count: self
                .artist_credit
                .iter()
                .position(|credit| {
                    credit
                        .joinphrase
                        .as_ref()
                        .is_some_and(|join| join.contains(';'))
                })
                .map(|i| i + 1),
            album_artists: contributors(&group.artist_credit),
            pressing: Pressing::new(
                self.media.iter().filter_map(|of| of.medium.format.clone()),
                self.country,
                self.date.as_deref().and_then(Pressing::year_of),
            ),
            media: self.media.iter().map(|of| of.read(disc_id)).collect(),
        })
    }
}

impl DiscMedium {
    fn read(&self, disc_id: Option<&str>) -> ritornel_source::Medium {
        ritornel_source::Medium {
            is_disc: disc_id.is_some_and(|id| self.discs.iter().any(|disc| disc.id == id)),
            format: self.medium.format.clone(),
            track_artists: self.medium.track_artists(),
            tracks: self.medium.read(),
        }
    }
}

impl DiscSource for MusicBrainz {
    fn description(&self) -> &Description {
        &self.description
    }

    fn reader_version(&self) -> u32 {
        READER_VERSION
    }

    fn page(&self, release: &ExternalId) -> Option<String> {
        page(release)
    }

    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>> {
        self.client.operation(async move {
            let reply = self.ask_disc(&self.disc(disc_id), priority).await?;
            let disc_id = disc_id.to_owned();
            tokio::task::spawn_blocking(move || read_disc(&disc_id, &reply))
                .await
                .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
        })
    }

    fn close_releases<'a>(
        &'a self,
        toc: &'a Toc,
        priority: Priority,
    ) -> BoxFuture<'a, Result<CloseReleases, Error>> {
        self.client.operation(self.ask_close(toc, priority))
    }
}

impl MusicBrainz {
    /// The path of a lookup by a table of contents: the number of the first
    /// track, how many there are, where the last one ends and where each
    /// starts (<https://musicbrainz.org/doc/MusicBrainz_API#discid>). `-`
    /// stands for a disc ID, which would be looked up first. CD stubs are no
    /// releases. The media of every format are searched, as an album whose CD
    /// has no known ID may be there only as another.
    fn close_path(toc: &Toc, offset: usize) -> String {
        let sectors = std::iter::once(&toc.lead_out).chain(&toc.starts);
        let sectors: String = sectors.map(|at| format!("+{}", at + LEAD_IN)).collect();
        let tracks = toc.starts.len();
        format!(
            "discid/-?toc=1+{tracks}{sectors}&media-format=all&cdstubs=no\
             &inc={DISC_INCLUDES}&fmt=json&limit={PAGE_LIMIT}&offset={offset}"
        )
    }

    /// A page can end early when its releases have many tracks. The count can
    /// grow with the offset. After a full window, even reaching the reported
    /// count calls for another page, possibly an empty one.
    async fn ask_close(&self, toc: &Toc, priority: Priority) -> Result<CloseReleases, Error> {
        if !can_be_a_disc(toc) {
            return Err(Error::source(
                "MusicBrainz is asked only about a table of contents that a disc can have",
            ));
        }
        let mut lookup = self.client.join(priority);
        let mut releases: Vec<DiscRelease> = Vec::new();
        let mut editions = HashSet::new();
        let mut seen_count = 0;
        let mut budget = MAX_REPLY_BYTES;
        for _ in 0..MAX_PAGES {
            let path = Self::close_path(toc, releases.len());
            let reply = match lookup.get(&path, budget).await {
                Err(error) if error.is_too_large() && !releases.is_empty() => break,
                reply => reply?,
            };
            budget -= reply.body.len();
            let (count, offset, page) = tokio::task::spawn_blocking(move || read_close(&reply))
                .await
                .map_err(|_| Error::source("MusicBrainz reply task stopped"))??;
            if offset != releases.len()
                || count < seen_count
                || page.len() > PAGE_LIMIT
                || offset + page.len() > count
                || page.is_empty() && offset < count
                || page.iter().any(|of| !editions.insert(of.edition.clone()))
            {
                return Err(unexpected("pages that do not add up"));
            }
            seen_count = count;
            releases.extend(page);
            if releases.len() == count && count - offset < CLOSEST {
                return Ok(CloseReleases {
                    releases,
                    complete: true,
                });
            }
            if budget == 0 {
                break;
            }
        }
        Ok(CloseReleases {
            releases,
            complete: false,
        })
    }
}

/// Whether a table of contents is one that a CD can have, and MusicBrainz
/// takes: 1 to 99 tracks, each starting after the one before.
fn can_be_a_disc(toc: &Toc) -> bool {
    let ends = toc.starts.iter().skip(1).chain([&toc.lead_out]);
    (1..=99).contains(&toc.starts.len())
        && toc.starts.iter().zip(ends).all(|(start, end)| start < end)
        && toc.lead_out.checked_add(LEAD_IN).is_some()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_source::{ExternalId, TrackKind};
    use serde_json::{Value, json};

    use super::*;
    use crate::fake::FakeMusicBrainz;

    const DISC: &str = "YuBQA_w4y7cbiR1haQP4UVic4Ko-";
    const OTHER: &str = "oAA1ZY.4QOAq6tpdobDdb4M9qyc-";
    const EDITION: &str = "00000000-0000-4000-8000-0000000000c1";
    const ALBUM: &str = "00000000-0000-4000-8000-0000000000b1";
    const TIN_WEATHER: &str = include_str!("../../../fixtures/musicbrainz/disc-tin-weather.json");

    fn read_as(status: u16, body: &str) -> Result<Vec<DiscRelease>, Error> {
        let body = body.to_owned();
        read_disc(DISC, &Reply { status, body })
    }

    fn read(reply: &Value) -> Vec<DiscRelease> {
        read_as(200, &reply.to_string()).unwrap()
    }

    fn why(reply: &Value) -> String {
        read_as(200, &reply.to_string()).unwrap_err().to_string()
    }

    fn track(title: &str) -> Value {
        json!({"title": title, "length": 181_000, "recording": {"id": "r", "title": title}})
    }

    /// A live box of the disc and another, the disc with a hidden track and a
    /// film on it.
    fn boxed() -> Value {
        let artist = |name: &str| {
            json!([{"name": name, "joinphrase": "",
                    "artist": {"id": "a", "name": "The Moss Arcade"}}])
        };
        json!({
            "id": DISC,
            "releases": [{
                "id": EDITION,
                "title": "Tin Weather Nights",
                "disambiguation": "red box",
                "country": "XW",
                "date": "1987-10",
                "artist-credit": artist("Moss Arcade"),
                "release-group": {
                    "id": ALBUM,
                    "title": "Tin Weather",
                    "secondary-types": ["Live"],
                    "artist-credit": artist("The Moss Arcade"),
                },
                "media": [
                    {"position": 1, "format": "CD", "track-count": 1,
                     "discs": [{"id": OTHER}], "tracks": [track("Relay")]},
                    {"position": 2, "format": "CD", "track-count": 2,
                     "discs": [{"id": OTHER}, {"id": DISC}],
                     "pregap": track("Static"),
                     "tracks": [track("Low Sun"), track("Harbour")],
                     "data-tracks": [track("Film")]},
                    {"position": 3, "format": "DVD", "track-count": 0, "discs": []},
                ],
            }],
        })
    }

    #[test]
    fn classical_credit_can_name_more_than_one_composer() {
        let mut disc = boxed();
        let artist = |name: &str, join: &str| {
            json!({
                "name": name, "joinphrase": join,
                "artist": {"id": "a", "name": name}
            })
        };
        disc["releases"][0]["artist-credit"] = json!([
            artist("Ida Lute", ", "),
            artist("Orla Finch", "; "),
            artist("Harbour Strings", "")
        ]);
        assert_eq!(read(&disc)[0].composer_count, Some(2));
        assert_eq!(read(&boxed())[0].composer_count, None);
        disc["releases"][0]["barcode"] = json!([]);
        disc["releases"][0]["artist-credit"][1]["joinphrase"] = Value::Null;
        let read = read(&disc);
        assert_eq!(read[0].composer_count, None);
        assert_eq!(read[0].barcode, None);
    }

    #[test]
    fn release_is_told_from_its_album() {
        let [on] = &read(&boxed())[..] else {
            panic!("not one release");
        };
        assert_eq!(on.edition, ExternalId::new("musicbrainz:release", EDITION));
        assert_eq!(
            on.album,
            ExternalId::new("musicbrainz:release-group", ALBUM)
        );
        assert_eq!(on.title, "Tin Weather Nights");
        assert_eq!(on.album_title.as_deref(), Some("Tin Weather"));
        assert_eq!(on.version_notes, ["Live"]);
        assert_eq!(on.disambiguation.as_deref(), Some("red box"));
        assert_eq!(on.artists[0].name, "Moss Arcade");
        assert_eq!(on.album_artists[0].name, "The Moss Arcade");
        let formats = ["CD", "DVD"].map(str::to_owned);
        let pressing = Pressing::new(formats, Some("XW".to_owned()), Some(1987));
        assert_eq!(on.pressing, pressing);
    }

    #[test]
    fn media_say_which_is_the_disc() {
        let releases = read(&boxed());
        let is_disc: Vec<_> = releases[0].media.iter().map(|of| of.is_disc).collect();
        assert_eq!(is_disc, [false, true, false]);
    }

    #[test]
    fn hidden_and_data_tracks_keep_their_kind() {
        let releases = read(&boxed());
        let tracks = releases[0].media[1].tracks.iter();
        let tracks: Vec<_> = tracks.map(|of| (of.title.as_str(), of.kind)).collect();
        assert_eq!(
            tracks,
            [
                ("Static", TrackKind::Pregap),
                ("Low Sun", TrackKind::Ordinary),
                ("Harbour", TrackKind::Ordinary),
                ("Film", TrackKind::Data),
            ]
        );
        let length = releases[0].media[1].tracks[0].length;
        assert_eq!(length, Some(Duration::from_secs(181)));
    }

    #[test]
    fn title_and_note_that_say_nothing_are_left_out() {
        let mut plain = boxed();
        let release = &mut plain["releases"][0];
        release["title"] = json!("Tin Weather");
        release["disambiguation"] = json!("");
        release["release-group"]["secondary-types"] = json!([]);
        release.as_object_mut().unwrap().remove("date");
        release.as_object_mut().unwrap().remove("country");
        let read = read(&plain);
        assert_eq!(read[0].album_title, None);
        assert_eq!(read[0].version_notes, [""; 0]);
        assert_eq!(read[0].disambiguation, None);
        assert_eq!(
            (read[0].pressing.year, &read[0].pressing.country),
            (None, &None)
        );
    }

    #[test]
    fn only_musicbrainzs_own_not_found_is_an_unknown_disc() {
        for other in [
            r#"{"error":"no route to upstream"}"#,
            r#"["upstream missing"]"#,
        ] {
            read_as(404, other).unwrap_err();
        }
        let whole = boxed().to_string();
        for status in [201, 500] {
            read_as(status, &whole).unwrap_err();
        }
    }

    #[test]
    fn id_that_is_no_musicbrainz_id_fails_the_reply() {
        for wrong in ["", "not an ID"] {
            for of in ["/releases/0/id", "/releases/0/release-group/id"] {
                let mut reply = boxed();
                *reply.pointer_mut(of).unwrap() = json!(wrong);
                assert!(read_as(200, &reply.to_string()).is_err(), "{of}: {wrong}");
            }
        }
    }

    #[test]
    fn ids_are_read_in_lower_case() {
        let mut reply = boxed();
        reply["releases"][0]["id"] = json!("ABCDEF00-0000-4000-8000-0000000000C1");
        reply["releases"][0]["release-group"]["id"] = json!("ABCDEF00-0000-4000-8000-0000000000B1");
        let read = read(&reply);
        assert_eq!(
            read[0].edition.value,
            "abcdef00-0000-4000-8000-0000000000c1"
        );
        assert_eq!(read[0].album.value, "abcdef00-0000-4000-8000-0000000000b1");
    }

    #[test]
    fn reply_without_what_is_read_is_a_failure() {
        assert!(why(&json!({"id": DISC})).contains("not as expected"));
        let mut other = boxed();
        other["id"] = json!(OTHER);
        assert!(why(&other).ends_with("it is about another disc"));
        let mut short = boxed();
        short["releases"][0]["media"][1]["track-count"] = json!(3);
        assert!(why(&short).ends_with("a disc without all its tracks"));
        for field in ["disambiguation", "release-group", "artist-credit", "media"] {
            let mut without = boxed();
            let release = without["releases"][0].as_object_mut().unwrap();
            release.remove(field).unwrap();
            assert!(why(&without).contains("line "), "{field}");
        }
        for field in ["discs", "track-count"] {
            let mut without = boxed();
            let medium = without["releases"][0]["media"][0].as_object_mut().unwrap();
            medium.remove(field).unwrap();
            assert!(why(&without).contains("line "), "{field}");
        }
        // And it never repeats the reply.
        assert!(!why(&json!({"id": DISC, "releases": "Low Sun"})).contains("Low Sun"));
    }

    /// They may say that a release is another version, so without them it could be
    /// attached unseen.
    #[test]
    fn notes_may_be_empty_and_not_missing() {
        let mut empty = boxed();
        empty["release-count"] = json!(1);
        empty["release-offset"] = json!(0);
        empty["releases"][0]["disambiguation"] = json!("");
        empty["releases"][0]["release-group"]["secondary-types"] = json!([]);
        let by_both = |reply: &Value| {
            let body = reply.to_string();
            let by_contents = read_close(&Reply { status: 200, body });
            [read_as(200, &reply.to_string()), by_contents.map(|of| of.2)]
        };
        assert!(by_both(&empty).iter().all(Result::is_ok));
        for (of, field) in [
            ("/releases/0", "disambiguation"),
            ("/releases/0/release-group", "secondary-types"),
        ] {
            let mut without = empty.clone();
            let of = without.pointer_mut(of).unwrap().as_object_mut().unwrap();
            of.remove(field).unwrap();
            assert!(by_both(&without).iter().all(Result::is_err), "{field}");
        }
    }

    async fn asked(fake: &FakeMusicBrainz) -> Result<Vec<DiscRelease>, Error> {
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        musicbrainz.disc_releases(DISC, Priority::Background).await
    }

    #[tokio::test]
    async fn one_lookup_tells_every_release() {
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, TIN_WEATHER);
        let known = asked(&fake).await.unwrap();
        let media: Vec<_> = known.iter().map(|of| of.media.len()).collect();
        assert_eq!(media, [1, 2]);
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn every_page_of_a_long_answer_is_read() {
        let page = |numbers: std::ops::Range<usize>| {
            let mut reply: Value = serde_json::from_str(TIN_WEATHER).unwrap();
            let one = reply["releases"][0].clone();
            let releases = numbers.map(|number| {
                let mut release = one.clone();
                release["id"] = json!(format!("{number:08}-0000-4000-8000-0000000000c1"));
                release
            });
            reply["releases"] = releases.collect();
            reply.to_string()
        };
        for (last, releases) in [(25..25, 25), (25..30, 30)] {
            let fake = FakeMusicBrainz::start();
            fake.reply_page(DISC, 0, 200, &page(0..25));
            fake.reply_page(DISC, 25, 200, &page(last));
            let known = asked(&fake).await.unwrap();
            assert_eq!(known.len(), releases);
        }
    }

    #[tokio::test]
    async fn failure_is_not_an_unknown_disc() {
        let fake = FakeMusicBrainz::start();
        let unknown = asked(&fake).await.unwrap();
        assert_eq!(unknown, []);
        fake.reply(DISC, 400, "bad");
        let refused = asked(&fake).await.unwrap_err();
        assert!(refused.to_string().contains("(400)"), "{refused}");
    }

    const LAYOUT: fn() -> Toc = || Toc {
        starts: vec![0, 75, 195],
        lead_out: 285,
    };

    async fn close_to(fake: &FakeMusicBrainz) -> Result<CloseReleases, Error> {
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let layout = LAYOUT();
        let close = musicbrainz.close_releases(&layout, Priority::Background);
        close.await
    }

    /// A page of the releases close to a table of contents, of `count` in all.
    fn page(count: usize, offset: usize, numbers: std::ops::Range<usize>) -> String {
        let of_disc: Value = serde_json::from_str(TIN_WEATHER).unwrap();
        let releases = numbers.map(|number| {
            let mut release = of_disc["releases"][0].clone();
            release["id"] = json!(format!("{number:08}-0000-4000-8000-0000000000c1"));
            release
        });
        let releases: Vec<Value> = releases.collect();
        json!({"release-count": count, "release-offset": offset, "releases": releases}).to_string()
    }

    #[tokio::test]
    async fn table_of_contents_counts_the_lead_in() {
        let fake = FakeMusicBrainz::start();
        fake.reply("-", 200, &page(1, 0, 0..1));
        let close = close_to(&fake).await.unwrap().releases;
        assert_eq!(
            fake.seen()[0].path,
            "/ws/2/discid/-?toc=1+3+435+150+225+345&media-format=all&cdstubs=no\
             &inc=artist-credits+release-groups+recordings&fmt=json&limit=25&offset=0"
        );
        // It is of this very disc, which the answer does not say.
        assert_eq!(close.len(), 1);
        assert!(close[0].media.iter().all(|medium| !medium.is_disc));
    }

    #[tokio::test]
    async fn none_close_is_an_empty_page_and_no_404() {
        let fake = FakeMusicBrainz::start();
        close_to(&fake).await.unwrap_err();
        fake.reply("-", 200, &page(0, 0, 0..0));
        let none = CloseReleases {
            releases: Vec::new(),
            complete: true,
        };
        assert_eq!(close_to(&fake).await, Ok(none));
        // The reply about a disc is another.
        fake.reply("-", 200, TIN_WEATHER);
        close_to(&fake).await.unwrap_err();
    }

    /// What comes of these pages, each at its offset, and how many were asked
    /// for.
    async fn close_in(pages: &[(usize, String)]) -> (Result<CloseReleases, Error>, usize) {
        let fake = FakeMusicBrainz::start();
        for (at, page) in pages {
            fake.reply_page("-", *at, 200, page);
        }
        let close = close_to(&fake).await;
        (close, fake.seen().len())
    }

    #[tokio::test]
    async fn page_that_ends_early_is_followed_by_the_next() {
        let pages = [(0, 0..2), (2, 2..3), (3, 3..5)];
        let pages = pages.map(|(at, numbers)| (at, page(5, at, numbers)));
        let (close, asked) = close_in(&pages).await;
        assert_eq!((close.unwrap().releases.len(), asked), (5, 3));
        // One that is not there is a failure, and not the end.
        close_in(&pages[..2]).await.0.unwrap_err();
    }

    #[tokio::test]
    async fn sliding_count_reaches_every_reported_release() {
        let pages = [
            (0, 25, 3),
            (3, 28, 2),
            (5, 30, 2),
            (7, 32, 8),
            (15, 40, 9),
            (24, 49, 11),
            (35, 59, 22),
            (57, 59, 2),
        ];
        let pages = pages.map(|(at, count, len)| (at, page(count, at, at..at + len)));
        let (close, asked) = close_in(&pages).await;
        let close = close.unwrap();
        let ids: HashSet<_> = close.releases.iter().map(|of| &of.edition).collect();
        assert_eq!((asked, close.releases.len(), ids.len()), (8, 59, 59));
        assert!(close.complete);
    }

    #[tokio::test]
    async fn pages_that_do_not_go_together_are_a_failure() {
        for (first, second) in [
            // The count falls, even to the number already read.
            (page(25, 0, 0..20), page(24, 20, 20..24)),
            (page(25, 0, 0..20), page(20, 20, 0..0)),
            (page(25, 0, 0..20), page(28, 20, 19..22)),
            // The page is from another place.
            (page(24, 0, 0..20), page(24, 21, 20..24)),
            (page(24, 0, 0..20), page(24, 0, 20..24)),
            // It repeats a release, ends too soon, or holds too many.
            (page(24, 0, 0..20), page(24, 20, 19..23)),
            (page(24, 0, 0..20), page(24, 20, 0..0)),
            (page(24, 0, 0..20), page(24, 20, 20..25)),
        ] {
            let pages = [(0, first), (20, second)];
            let (close, asked) = close_in(&pages).await;
            let why = close.unwrap_err().to_string();
            assert!(
                why.contains("not as expected"),
                "{why}: {}",
                &pages[1].1[..60]
            );
            assert_eq!(asked, 2);
        }
        close_in(&[(0, page(26, 0, 0..26))]).await.0.unwrap_err();
        // Nor does the first start anywhere else.
        close_in(&[(0, page(1, 1, 0..1))]).await.0.unwrap_err();
    }

    #[tokio::test]
    async fn pages_share_one_allowance() {
        let padded = |at: usize, numbers| {
            let mut page: Value = serde_json::from_str(&page(4, at, numbers)).unwrap();
            page["pad"] = json!("x".repeat(MAX_REPLY_BYTES / 2));
            (at, page.to_string())
        };
        let (close, _) = close_in(&[padded(0, 0..2), padded(2, 2..4)]).await;
        let close = close.unwrap();
        assert_eq!(close.releases.len(), 2);
        assert!(!close.complete);
    }

    #[tokio::test]
    async fn full_window_needs_another_page() {
        let first = [(0, page(25, 0, 0..25)), (25, page(40, 25, 25..40))];
        let later = [
            (0, page(25, 0, 0..5)),
            (5, page(30, 5, 5..30)),
            (30, page(40, 30, 30..40)),
        ];
        for pages in [&first[..], &later[..]] {
            let (close, asked) = close_in(pages).await;
            let close = close.unwrap();
            assert_eq!((close.releases.len(), asked), (40, pages.len()));
            assert!(close.complete);
        }
    }

    #[tokio::test]
    async fn empty_page_confirms_the_end_only_at_the_count() {
        let pages = |count| [(0, page(25, 0, 0..25)), (25, page(count, 25, 25..25))];
        let (close, asked) = close_in(&pages(25)).await;
        let close = close.unwrap();
        assert_eq!((close.releases.len(), asked), (25, 2));
        assert!(close.complete);

        let (close, asked) = close_in(&pages(26)).await;
        assert_eq!(asked, 2);
        let why = close.unwrap_err().to_string();
        assert!(why.contains("pages that do not add up"), "{why}");
    }

    #[tokio::test]
    async fn short_final_window_completes_even_a_long_answer() {
        for count in [24, 25, 26, 30] {
            let pages = (0..count).step_by(20);
            let pages = pages.map(|at| (at, page(count, at, at..count.min(at + 20))));
            let (close, _) = close_in(&pages.collect::<Vec<_>>()).await;
            let close = close.unwrap();
            assert_eq!(close.releases.len(), count);
            assert!(close.complete);
        }
    }

    #[tokio::test]
    async fn pages_have_a_ceiling() {
        let pages = |count| (0..count).map(move |at| (at, page(count, at, at..at + 1)));
        let (close, asked) = close_in(&pages(MAX_PAGES).collect::<Vec<_>>()).await;
        assert_eq!(
            (close.unwrap().releases.len(), asked),
            (MAX_PAGES, MAX_PAGES)
        );
        let (close, asked) = close_in(&pages(MAX_PAGES + 1).collect::<Vec<_>>()).await;
        let close = close.unwrap();
        assert_eq!((close.releases.len(), asked), (MAX_PAGES, MAX_PAGES));
        assert!(!close.complete);
    }

    #[tokio::test]
    async fn table_of_contents_that_no_disc_has_is_not_asked_about() {
        let fake = FakeMusicBrainz::start();
        fake.reply("-", 200, &page(0, 0, 0..0));
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        for (starts, lead_out) in [
            (vec![], 9),
            (vec![4, 4], 9),
            (vec![4, 3], 9),
            (vec![4, 5], 5),
            (vec![4, 4], 3),
            (vec![0], u64::MAX),
            ((0..100).collect(), 200),
        ] {
            let toc = Toc { starts, lead_out };
            let asked = musicbrainz.close_releases(&toc, Priority::Background);
            assert!(asked.await.is_err(), "{toc:?}");
        }
        assert!(fake.seen().is_empty());
        let most = Toc {
            starts: (0..99).collect(),
            lead_out: 99,
        };
        let asked = musicbrainz.close_releases(&most, Priority::Background);
        assert!(asked.await.unwrap().complete);
    }
}
