//! MusicBrainz as a [`DiscSource`]: the reader of the reply to a disc
//! lookup, for what an album is identified by. [`read_disc`] uses no network
//! and no clock, so the same reply always reads the same.

use std::fmt;

use ritornel_source::{
    BoxFuture, Catalogue, Description, DiscRelease, DiscReleases, DiscSource, Error, ExternalId,
    Pressing, Priority, Reply,
};
use serde::Deserialize;

use crate::release::{ArtistCredit, Medium, RELEASE, contributors};
use crate::{DESCRIPTION, MusicBrainz};

const RELEASE_GROUP: &str = "musicbrainz:release-group";

/// Raised when [`read_disc`] would read the same reply differently.
const READER_VERSION: u32 = 1;

/// The parts of the reply that are read. A field that always comes with
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES) is required, so that a reply
/// without it is a failure and never a release that says less.
#[derive(Deserialize)]
struct Disc {
    id: String,
    releases: Vec<Release>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    id: String,
    title: String,
    /// What tells it from others of its title, or empty.
    disambiguation: String,
    artist_credit: Vec<ArtistCredit>,
    /// Neither comes for a release that MusicBrainz has no date or place of.
    country: Option<String>,
    date: Option<String>,
    release_group: ReleaseGroup,
    media: Vec<DiscMedium>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseGroup {
    id: String,
    title: String,
    /// Such as `Live` or `Remix`, beside `Album` or `Single`.
    secondary_types: Vec<String>,
    artist_credit: Vec<ArtistCredit>,
}

#[derive(Deserialize)]
struct DiscMedium {
    /// The discs it is known to be: pressings of one medium may differ.
    discs: Vec<DiscId>,
    #[serde(flatten)]
    medium: Medium,
}

#[derive(Deserialize)]
struct DiscId {
    id: String,
}

/// What MusicBrainz says of a disc it does not know.
#[derive(Deserialize)]
struct NotFound {
    #[serde(rename = "error")]
    _error: String,
}

/// Reads the reply to a lookup of the disc `disc_id` with
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES). A disc MusicBrainz does not know
/// is on no release.
pub fn read_disc(disc_id: &str, reply: &Reply) -> Result<Vec<DiscRelease>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let at = |error: serde_json::Error| {
        let (line, column) = (error.line(), error.column());
        unexpected(format_args!("line {line}, column {column}"))
    };
    if reply.status == 404 {
        let _: NotFound = serde_json::from_str(&reply.body).map_err(at)?;
        return Ok(Vec::new());
    }
    let disc: Disc = serde_json::from_str(&reply.body).map_err(at)?;
    if disc.id != disc_id {
        return Err(unexpected("it is about another disc"));
    }
    let read = disc
        .releases
        .into_iter()
        .map(|release| release.read(disc_id));
    read.collect()
}

/// A failure to read the reply. `what` never holds anything the reply says,
/// as the message is logged.
fn unexpected(what: impl fmt::Display) -> Error {
    Error::source(format!(
        "MusicBrainz's disc reply is not as expected: {what}"
    ))
}

impl Release {
    fn read(self, disc_id: &str) -> Result<DiscRelease, Error> {
        if !self.media.iter().all(|of| of.medium.is_whole()) {
            return Err(unexpected("a disc without all its tracks"));
        }
        let group = self.release_group;
        let mut version_notes = group.secondary_types;
        version_notes.extend(Some(self.disambiguation).filter(|note| !note.is_empty()));
        Ok(DiscRelease {
            edition: ExternalId::new(RELEASE, self.id),
            album: ExternalId::new(RELEASE_GROUP, group.id),
            album_title: Some(group.title).filter(|title| *title != self.title),
            version_notes,
            title: self.title,
            artists: contributors(&self.artist_credit),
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
    fn read(&self, disc_id: &str) -> ritornel_source::Medium {
        ritornel_source::Medium {
            is_disc: self.discs.iter().any(|disc| disc.id == disc_id),
            tracks: self.medium.read(),
        }
    }
}

impl DiscSource for MusicBrainz {
    fn description(&self) -> &'static Description {
        &DESCRIPTION
    }

    fn reader_version(&self) -> u32 {
        READER_VERSION
    }

    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<DiscReleases, Error>> {
        Box::pin(async move {
            let (reply, requests) = self.ask_disc(&self.disc(disc_id), priority).await?;
            let disc_id = disc_id.to_owned();
            let releases = tokio::task::spawn_blocking(move || read_disc(&disc_id, &reply))
                .await
                .map_err(|_| Error::source("MusicBrainz reply task stopped"))??;
            Ok(DiscReleases { releases, requests })
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use ritornel_source::TrackKind;
    use serde_json::{Value, json};

    use super::*;
    use crate::fake::FakeMusicBrainz;

    const DISC: &str = "YuBQA_w4y7cbiR1haQP4UVic4Ko-";
    const OTHER: &str = "oAA1ZY.4QOAq6tpdobDdb4M9qyc-";
    const TIN_WEATHER: &str = include_str!("../../../fixtures/musicbrainz/disc-tin-weather.json");
    const NOT_FOUND: &str = include_str!("../../../fixtures/musicbrainz/not-found.json");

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
                "id": "e",
                "title": "Tin Weather Nights",
                "disambiguation": "red box",
                "country": "XW",
                "date": "1987-10",
                "artist-credit": artist("Moss Arcade"),
                "release-group": {
                    "id": "g",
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
    fn release_is_told_from_its_album() {
        let [on] = &read(&boxed())[..] else {
            panic!("not one release");
        };
        assert_eq!(on.edition, ExternalId::new("musicbrainz:release", "e"));
        assert_eq!(on.album, ExternalId::new("musicbrainz:release-group", "g"));
        assert_eq!(on.title, "Tin Weather Nights");
        assert_eq!(on.album_title.as_deref(), Some("Tin Weather"));
        assert_eq!(on.version_notes, ["Live", "red box"]);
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
        assert_eq!(
            (read[0].pressing.year, &read[0].pressing.country),
            (None, &None)
        );
    }

    #[test]
    fn unknown_disc_is_on_no_release() {
        assert_eq!(read_as(404, NOT_FOUND), Ok(Vec::new()));
        // A page from something in the way says nothing of the disc.
        read_as(404, r#"{"message": "no route"}"#).unwrap_err();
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

    async fn asked(fake: &FakeMusicBrainz) -> Result<DiscReleases, Error> {
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        musicbrainz.disc_releases(DISC, Priority::Background).await
    }

    #[tokio::test]
    async fn one_lookup_tells_every_release() {
        let fake = FakeMusicBrainz::start();
        fake.reply(DISC, 200, TIN_WEATHER);
        let known = asked(&fake).await.unwrap();
        let releases: Vec<_> = known.releases.iter().map(|of| of.media.len()).collect();
        assert_eq!((releases, known.requests), (vec![1, 2], 1));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn requests_of_a_long_answer_are_counted() {
        let page = |numbers: std::ops::Range<usize>| {
            let mut reply: Value = serde_json::from_str(TIN_WEATHER).unwrap();
            let one = reply["releases"][0].clone();
            let releases = numbers.map(|number| {
                let mut release = one.clone();
                release["id"] = json!(format!("e{number}"));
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
            assert_eq!((known.releases.len(), known.requests), (releases, 2));
        }
    }

    #[tokio::test]
    async fn failure_is_not_an_unknown_disc() {
        let fake = FakeMusicBrainz::start();
        let unknown = asked(&fake).await.unwrap();
        assert_eq!((unknown.releases, unknown.requests), (Vec::new(), 1));
        fake.reply(DISC, 503, "slow down");
        let busy = asked(&fake).await.unwrap_err();
        assert!(busy.to_string().contains("busy"), "{busy}");
    }
}
