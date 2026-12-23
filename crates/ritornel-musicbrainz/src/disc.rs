//! MusicBrainz as a [`DiscSource`]: the reader of the reply to a disc
//! lookup, for what an album is identified by. [`read_disc`] uses no network
//! and no clock, so the same reply always reads the same.

use std::fmt;

use ritornel_source::{
    BoxFuture, Catalogue, Description, DiscRelease, DiscSource, Error, ExternalId, Pressing,
    Priority, Reply,
};
use serde::Deserialize;

use crate::release::{ArtistCredit, Medium, RELEASE, contributors, is_mbid};
use crate::{DESCRIPTION, MusicBrainz, is_not_found};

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

/// Reads the reply to a lookup of the disc `disc_id` with
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES). A disc MusicBrainz does not know
/// is on no release.
pub fn read_disc(disc_id: &str, reply: &Reply) -> Result<Vec<DiscRelease>, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let at = |error: serde_json::Error| {
        let (line, column) = (error.line(), error.column());
        unexpected(format_args!("line {line}, column {column}"))
    };
    if is_not_found(reply)? {
        return Ok(Vec::new());
    }
    if reply.status != 200 {
        return Err(unexpected(format_args!("status {}", reply.status)));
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
        // One that is not MusicBrainz's fails the whole reply, as the others
        // may only seem to be the one album without it.
        let id = |text: String| {
            let id = Some(text).filter(|text| is_mbid(text));
            id.map(|id| id.to_ascii_lowercase())
                .ok_or_else(|| unexpected("an ID that is none of MusicBrainz's"))
        };
        let group = self.release_group;
        let mut version_notes = group.secondary_types;
        version_notes.extend(Some(self.disambiguation).filter(|note| !note.is_empty()));
        Ok(DiscRelease {
            edition: ExternalId::new(RELEASE, id(self.id)?),
            album: ExternalId::new(RELEASE_GROUP, id(group.id)?),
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
    ) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>> {
        Box::pin(async move {
            let reply = self.ask_disc(&self.disc(disc_id), priority).await?;
            let disc_id = disc_id.to_owned();
            tokio::task::spawn_blocking(move || read_disc(&disc_id, &reply))
                .await
                .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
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
    const EDITION: &str = "00000000-0000-4000-8000-0000000000c1";
    const ALBUM: &str = "00000000-0000-4000-8000-0000000000b1";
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

    async fn asked(fake: &FakeMusicBrainz) -> Result<Vec<DiscRelease>, Error> {
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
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
}
