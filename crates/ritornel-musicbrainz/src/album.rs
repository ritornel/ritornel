//! MusicBrainz as an [`AlbumSource`]: the search for releases by name, the list
//! of a release group's releases, and the readers of both replies, which use no
//! network and no clock.

use ritornel_source::client::Lookup;
use ritornel_source::{
    AlbumReleases, AlbumSource, BoxFuture, Description, DiscRelease, Error, ExternalId,
    FoundRelease, Pressing, Priority, Reply, SearchPage,
};
use serde::Deserialize;
use url::form_urlencoded::byte_serialize;

use crate::disc::{DiscMedium, Release, ReleaseGroup, parsed, unexpected};
use crate::release::{Artist, ArtistCredit, Medium, RELEASE, RELEASE_GROUP, identity, page};
use crate::{MAX_REPLY_BYTES, MusicBrainz, PAGE_LIMIT, is_not_found};

/// What a list of releases asks to be included, for all that an edition is
/// compared by.
const ALBUM_INCLUDES: &str = "recordings+artist-credits+media+release-groups";

/// The most releases a search asks for, which is the most that MusicBrainz gives
/// at once. Many may be pressings of one album.
const MOST_FOUND: usize = 100;

/// A reply to a search. It says less of each release than a lookup does, so
/// little is required.
#[derive(Deserialize)]
struct Search {
    count: Option<u32>,
    offset: Option<u32>,
    releases: Vec<Found>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Found {
    id: String,
    title: String,
    #[serde(default)]
    artist_credit: Vec<FoundCredit>,
    date: Option<String>,
    release_group: Option<FoundGroup>,
    #[serde(default)]
    media: Vec<FoundMedium>,
}

/// An artist as a search has them: how they are credited is left out where it is
/// by their own name.
#[derive(Deserialize)]
struct FoundCredit {
    #[serde(default)]
    name: String,
    artist: Artist,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct FoundGroup {
    id: String,
    title: Option<String>,
    primary_type: Option<String>,
    #[serde(default)]
    secondary_types: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct FoundMedium {
    track_count: Option<usize>,
}

/// A page of a release group's releases, where it begins, and how many the group
/// has.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Album {
    release_count: u32,
    release_offset: u32,
    releases: Vec<Edition>,
}

/// A release of the group. Unlike in a disc's reply, by which an album may be
/// attached, its notes and those of its album may be left out, which is as if they
/// were empty. Its media come without the discs that they are.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Edition {
    #[serde(default, deserialize_with = "crate::release::text")]
    barcode: Option<String>,
    id: String,
    title: String,
    #[serde(default)]
    disambiguation: String,
    artist_credit: Vec<ArtistCredit>,
    country: Option<String>,
    date: Option<String>,
    release_group: EditionGroup,
    media: Vec<Medium>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct EditionGroup {
    id: String,
    title: String,
    #[serde(default)]
    secondary_types: Vec<String>,
    artist_credit: Vec<ArtistCredit>,
}

impl From<Edition> for Release {
    fn from(edition: Edition) -> Self {
        let group = edition.release_group;
        let media = edition.media.into_iter().map(|medium| DiscMedium {
            discs: Vec::new(),
            medium,
        });
        Self {
            id: edition.id,
            barcode: edition.barcode,
            title: edition.title,
            disambiguation: edition.disambiguation,
            artist_credit: edition.artist_credit,
            country: edition.country,
            date: edition.date,
            release_group: ReleaseGroup {
                id: group.id,
                title: group.title,
                secondary_types: group.secondary_types,
                artist_credit: group.artist_credit,
            },
            media: media.collect(),
        }
    }
}

/// Reads the reply to a search. A release without a release group is left out,
/// as nothing could be asked about its album.
pub fn read_search(reply: &Reply) -> Result<SearchPage, Error> {
    let search: Search = parsed(reply)?;
    let returned = u32::try_from(search.releases.len()).unwrap_or(u32::MAX);
    let read = search.releases.into_iter().filter_map(Found::read);
    Ok(SearchPage {
        hits: read.collect::<Result<_, _>>()?,
        returned,
        count: search.count,
        offset: search.offset,
    })
}

/// Reads the reply to a request for a release group's releases after the first
/// `offset`, or `None` when MusicBrainz has no such group. A page can end early
/// when its releases have many tracks, but an empty one before the end would have
/// the next begin where it did.
pub fn read_album(reply: &Reply, offset: u32) -> Result<Option<AlbumReleases>, Error> {
    if is_not_found(reply)? {
        return Ok(None);
    }
    let album: Album = parsed(reply)?;
    let releases = album.releases.into_iter();
    let releases = releases.map(|edition| Release::from(edition).read(None));
    let releases = releases.collect::<Result<Vec<DiscRelease>, _>>()?;
    if album.release_offset != offset || releases.is_empty() && offset < album.release_count {
        return Err(unexpected("a page that does not follow the one before"));
    }
    Ok(Some(AlbumReleases {
        releases,
        offset,
        count: album.release_count,
    }))
}

impl Found {
    fn read(self) -> Option<Result<FoundRelease, Error>> {
        let group = self.release_group?;
        let known = |scheme, id: &str| {
            identity(scheme, id).ok_or_else(|| unexpected("an ID that is none of MusicBrainz's"))
        };
        let ids =
            known(RELEASE, &self.id).and_then(|id| Ok((id, known(RELEASE_GROUP, &group.id)?)));
        let counts = self.media.iter().map(|of| of.track_count);
        let artists = self.artist_credit.iter();
        let artists = artists.map(|of| of.artist.credited(&of.name));
        let track_count = counts.sum::<Option<usize>>().filter(|count| *count > 0);
        Some(ids.map(|(edition, album)| {
            FoundRelease {
                edition,
                album,
                album_title: group.title.filter(|title| *title != self.title),
                title: self.title,
                artists: artists.collect(),
                year: self.date.as_deref().and_then(Pressing::year_of),
                kinds: group
                    .primary_type
                    .into_iter()
                    .chain(group.secondary_types)
                    .collect(),
                track_count,
                media: self.media.len(),
            }
        }))
    }
}

/// A name as a phrase of MusicBrainz's query language, which is Lucene's: with
/// every character that means something there escaped.
fn phrase(name: &str) -> String {
    let mut phrase = String::from('"');
    for c in name.trim().chars() {
        if r#"\+-!(){}[]^"~*?:/&|"#.contains(c) {
            phrase.push('\\');
        }
        phrase.push(c);
    }
    phrase.push('"');
    phrase
}

/// The path of a search for these names, those that are not blank, or `None`
/// without any (<https://musicbrainz.org/doc/MusicBrainz_API/Search>).
fn search_path(artist: &str, title: &str) -> Option<String> {
    let fields = [("release", title), ("artist", artist)].into_iter();
    let named = fields.filter(|(_, name)| !name.trim().is_empty());
    let terms: Vec<_> = named
        .map(|(field, name)| format!("{field}:{}", phrase(name)))
        .collect();
    let query: String = byte_serialize(terms.join(" AND ").as_bytes()).collect();
    (!terms.is_empty()).then(|| format!("release?query={query}&limit={MOST_FOUND}&fmt=json"))
}

impl AlbumSource for MusicBrainz {
    fn description(&self) -> &Description {
        &self.description
    }

    fn takes_album(&self, album: &ExternalId) -> bool {
        identity(RELEASE_GROUP, &album.value).is_some_and(|_| album.scheme == RELEASE_GROUP)
    }

    fn page(&self, release: &ExternalId) -> Option<String> {
        page(release)
    }

    fn search_releases<'a>(
        &'a self,
        artist: &'a str,
        title: &'a str,
        offset: u32,
        priority: Priority,
    ) -> BoxFuture<'a, Result<SearchPage, Error>> {
        self.client.operation(async move {
            let mut path = search_path(artist, title)
                .ok_or_else(|| Error::source("MusicBrainz is searched only for a name"))?;
            if offset != 0 {
                path.push_str(&format!("&offset={offset}"));
            }
            read_with(self.client.join_search(priority), path, read_search).await
        })
    }

    fn album_releases<'a>(
        &'a self,
        album: &'a ExternalId,
        offset: u32,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<AlbumReleases>, Error>> {
        self.client.operation(async move {
            if !self.takes_album(album) {
                let why = "MusicBrainz is asked for an album only by its release group's ID";
                return Err(Error::source(why));
            }
            let path = format!(
                "release?release-group={}&inc={ALBUM_INCLUDES}\
                 &limit={PAGE_LIMIT}&offset={offset}&fmt=json",
                album.value
            );
            let read = move |reply: &Reply| read_album(reply, offset);
            read_with(self.client.join(priority), path, read).await
        })
    }
}

/// Sends one request, and reads the reply off the async workers.
async fn read_with<T: Send + 'static>(
    mut lookup: Lookup<'_>,
    path: String,
    read: impl FnOnce(&Reply) -> Result<T, Error> + Send + 'static,
) -> Result<T, Error> {
    let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
    tokio::task::spawn_blocking(move || read(&reply))
        .await
        .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::fake::FakeMusicBrainz;

    const EDITION: &str = "00000000-0000-4000-8000-0000000000c1";
    const ALBUM: &str = "00000000-0000-4000-8000-0000000000b1";

    fn reply(body: &Value) -> Reply {
        Reply {
            status: 200,
            body: body.to_string(),
        }
    }

    fn credit() -> Value {
        json!([{"name": "Moss Arcade", "artist": {"id": "a", "name": "The Moss Arcade"}}])
    }

    /// A search's reply, with what it has beside what is read.
    fn found() -> Value {
        json!({
            "created": "2026-01-01T00:00:00.000Z", "count": 1, "offset": 0,
            "releases": [{
                "id": EDITION, "score": 100, "title": "Tin Weather (Deluxe)",
                "artist-credit": credit(), "date": "1987-10", "country": "XW",
                "release-group": {
                    "id": ALBUM, "title": "Tin Weather", "primary-type": "Album",
                },
                "media": [
                    {"id": "m", "disc-count": 2, "format": "CD", "track-count": 9},
                    {"id": "n", "disc-count": 0, "format": "CD", "track-count": 3},
                ],
            }],
        })
    }

    #[test]
    fn search_tells_each_release_and_its_album() {
        let [of] = &read_search(&reply(&found())).unwrap().hits[..] else {
            panic!("not one release");
        };
        assert_eq!(of.edition, ExternalId::new(RELEASE, EDITION));
        assert_eq!(of.album, ExternalId::new(RELEASE_GROUP, ALBUM));
        assert_eq!(of.title, "Tin Weather (Deluxe)");
        assert_eq!(of.album_title.as_deref(), Some("Tin Weather"));
        assert_eq!(of.artists[0].name, "Moss Arcade");
        assert_eq!(of.artists[0].own_name.as_deref(), Some("The Moss Arcade"));
        assert_eq!((of.year, of.track_count), (Some(1987), Some(12)));
        assert_eq!(of.kinds, ["Album"]);
    }

    #[test]
    fn search_need_not_tell_all_of_a_release() {
        let mut bare = found();
        let release = &mut bare["releases"][0];
        for field in ["artist-credit", "date", "media"] {
            release.as_object_mut().unwrap().remove(field).unwrap();
        }
        release["release-group"] = json!({"id": ALBUM, "secondary-types": ["Live"]});
        let read = read_search(&reply(&bare)).unwrap().hits;
        assert_eq!((read[0].year, read[0].track_count), (None, None));
        assert_eq!((read[0].artists.len(), &read[0].album_title), (0, &None));
        assert_eq!(read[0].kinds, ["Live"]);
        // Without an album there is nothing to ask about.
        let release = bare["releases"][0].as_object_mut().unwrap();
        release.remove("release-group").unwrap();
        let page = read_search(&reply(&bare)).unwrap();
        assert_eq!(
            (page.offset, page.count, page.returned),
            (Some(0), Some(1), 1)
        );
        assert!(page.hits.is_empty());
    }

    /// As the documented reply has it: a credit has no name but the artist's own.
    #[test]
    fn search_credits_an_artist_by_their_own_name() {
        let mut sparse = found()["releases"][0].take();
        sparse["artist-credit"] = json!([{"artist": {
            "id": "a", "name": "The Moss Arcade", "sort-name": "Moss Arcade, The",
        }}]);
        let artists = |releases: &[&Value]| -> Vec<_> {
            let read = read_search(&reply(&json!({ "releases": releases }))).unwrap();
            let artists = read.hits.into_iter().flat_map(|of| of.artists);
            artists.map(|of| (of.name, of.own_name)).collect()
        };
        let own = ("The Moss Arcade".to_owned(), None);
        assert_eq!(artists(&[&sparse]), std::slice::from_ref(&own));
        let whole = found()["releases"][0].take();
        let credited = ("Moss Arcade".to_owned(), Some("The Moss Arcade".to_owned()));
        let mixed = artists(&[&whole, &sparse, &whole]);
        assert_eq!(mixed, [credited.clone(), own, credited]);
    }

    #[test]
    fn reply_that_is_no_search_is_a_failure() {
        let mut wrong = found();
        wrong["releases"][0]["id"] = json!("not an ID");
        for body in [json!({}), wrong] {
            let failed = read_search(&reply(&body)).unwrap_err().to_string();
            assert!(failed.contains("not as expected"), "{failed}");
        }
    }

    /// The editions of an album as MusicBrainz lists them, which leaves out the
    /// discs that each medium is.
    fn listed() -> Value {
        let track = |title: &str| {
            let recording = json!({"id": "r", "title": title});
            json!({"title": title, "length": 181_000, "recording": recording})
        };
        json!({
            "release-count": 31, "release-offset": 0,
            "releases": [{
                "id": EDITION, "title": "Tin Weather", "disambiguation": "",
                "country": "XW", "date": "1987", "artist-credit": credit(),
                "release-group": {
                    "id": ALBUM, "title": "Tin Weather", "primary-type": "Album",
                    "secondary-types": ["Live"], "artist-credit": credit(),
                },
                "media": [
                    {"position": 1, "format": "CD", "track-count": 1,
                     "pregap": track("Static"), "tracks": [track("Low Sun")]},
                    {"position": 2, "format": "CD", "track-count": 1,
                     "tracks": [track("Relay")]},
                ],
            }],
        })
    }

    #[test]
    fn odd_barcode_and_null_joinphrase_leave_the_album_readable() {
        let mut body = listed();
        let release = &mut body["releases"][0];
        release["barcode"] = json!(17);
        release["artist-credit"][0]["joinphrase"] = Value::Null;
        let page = read_album(&reply(&body), 0).unwrap().unwrap();
        assert_eq!(page.releases[0].barcode, None);
        assert_eq!(page.releases[0].composer_count, None);
    }

    #[test]
    fn edition_keeps_track_artists_in_position() {
        let mut body = listed();
        let release = &mut body["releases"][0];
        release["barcode"] = json!("0000000000017");
        release["media"][0]["tracks"][0]["artist-credit"] = credit();
        release["media"][1]["tracks"][0]["recording"]["artist-credit"] = credit();
        let page = read_album(&reply(&body), 0).unwrap().unwrap();
        let edition = &page.releases[0];
        assert_eq!(edition.barcode.as_deref(), Some("0000000000017"));
        assert_eq!(edition.media[0].format.as_deref(), Some("CD"));
        assert!(edition.media[0].track_artists[0].is_empty());
        assert_eq!(edition.media[0].track_artists[1][0].name, "Moss Arcade");
        assert_eq!(edition.media[1].track_artists[0][0].name, "Moss Arcade");
    }

    #[test]
    fn album_tells_its_editions_with_their_media() {
        let read = read_album(&reply(&listed()), 0).unwrap().unwrap();
        assert_eq!((read.count, read.releases.len(), read.after()), (31, 1, 30));
        let of = &read.releases[0];
        assert_eq!(of.version_notes, ["Live"]);
        let media: Vec<_> = of.media.iter().map(|of| of.tracks.len()).collect();
        assert_eq!(media, [2, 1]);
        assert!(of.media.iter().all(|medium| !medium.is_disc));
    }

    #[test]
    fn edition_need_not_have_notes() {
        let mut sparse = listed();
        let release = sparse["releases"][0].as_object_mut().unwrap();
        release.remove("disambiguation").unwrap();
        let group = release["release-group"].as_object_mut().unwrap();
        group.remove("secondary-types").unwrap();
        let read = read_album(&reply(&sparse), 0).unwrap().unwrap();
        let of = &read.releases[0];
        assert_eq!((&of.disambiguation, of.version_notes.len()), (&None, 0));
    }

    #[test]
    fn unknown_album_has_no_editions() {
        let unknown = Reply {
            status: 404,
            body: r#"{"error":"Not Found"}"#.to_owned(),
        };
        assert_eq!(read_album(&unknown, 0), Ok(None));
        let mut short = listed();
        short["releases"][0]["media"][0]["track-count"] = json!(2);
        read_album(&reply(&short), 0).unwrap_err();
    }

    /// The page at `offset` of an album of `count` editions, with these many.
    fn page(count: u32, offset: u32, editions: u32) -> Value {
        let mut page = listed();
        let release = page["releases"][0].take();
        let releases = (offset..offset + editions).map(|number| {
            let mut release = release.clone();
            release["id"] = json!(format!("{number:08}-0000-4000-8000-0000000000c1"));
            release
        });
        page["releases"] = releases.collect();
        page["release-count"] = json!(count);
        page["release-offset"] = json!(offset);
        page
    }

    #[test]
    fn page_that_leads_nowhere_is_a_failure() {
        let read = |page: Value, offset| read_album(&reply(&page), offset);
        assert_eq!(read(page(20, 7, 5), 7).unwrap().unwrap().after(), 8);
        // It is another than was asked for, or has nothing before the end.
        for (page, offset) in [
            (page(20, 0, 7), 7),
            (page(20, 7, 0), 7),
            (page(20, 0, 0), 0),
        ] {
            read(page, offset).unwrap_err();
        }
        // The album has fewer by now, or none.
        for (count, offset) in [(20, 20), (18, 20), (0, 0)] {
            let last = read(page(count, offset, 0), offset).unwrap().unwrap();
            assert_eq!((last.releases.len(), last.after()), (0, 0));
        }
    }

    /// Every edition is given once, also where MusicBrainz ends a page early.
    #[tokio::test]
    async fn album_is_read_to_its_end_in_pages() {
        for (count, pages) in [(34, &[25, 9][..]), (20, &[7, 5, 8])] {
            let fake = FakeMusicBrainz::start();
            let mut offset = 0;
            for editions in pages {
                fake.album_page(ALBUM, offset, &page(count, offset, *editions));
                offset += editions;
            }
            let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
            let album = ExternalId::new(RELEASE_GROUP, ALBUM);
            let mut found = std::collections::BTreeSet::new();
            let mut lengths = Vec::new();
            loop {
                let offset = lengths.iter().sum();
                let listed = musicbrainz.album_releases(&album, offset, Priority::Interactive);
                let listed = listed.await.unwrap().unwrap();
                lengths.push(listed.releases.len() as u32);
                let after = listed.after();
                found.extend(listed.releases.into_iter().map(|of| of.edition.value));
                if after == 0 {
                    break;
                }
            }
            assert_eq!((&lengths[..], found.len()), (pages, count as usize));
        }
    }

    fn query(artist: &str, title: &str) -> Option<String> {
        let path = search_path(artist, title)?;
        let (_, query) = path.split_once('?').unwrap();
        let mut pairs = url::form_urlencoded::parse(query.as_bytes());
        pairs.find_map(|(key, value)| (key == "query").then(|| value.into_owned()))
    }

    #[test]
    fn names_are_searched_for_as_they_are_written() {
        for (artist, title, expected) in [
            (
                "Moss Arcade",
                "Tin Weather",
                r#"release:"Tin Weather" AND artist:"Moss Arcade""#,
            ),
            ("", " Tin Weather ", r#"release:"Tin Weather""#),
            ("Moss Arcade", " \t", r#"artist:"Moss Arcade""#),
            (
                r#"A/B "OR" C\"#,
                "What? (Part 1): *&|~^ [x] {y} +-!",
                concat!(
                    r#"release:"What\? \(Part 1\)\: \*\&\|\~\^ \[x\] \{y\} \+\-\!""#,
                    r#" AND artist:"A\/B \"OR\" C\\""#
                ),
            ),
            ("Élan", "雨 & #1", r#"release:"雨 \& #1" AND artist:"Élan""#),
        ] {
            assert_eq!(query(artist, title).as_deref(), Some(expected));
        }
        assert_eq!(search_path(" ", ""), None);
    }

    #[tokio::test]
    async fn each_question_is_one_request() {
        let fake = FakeMusicBrainz::start();
        fake.search(&found());
        fake.album(ALBUM, &listed());
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let ask = Priority::Interactive;
        let found = musicbrainz.search_releases("Moss Arcade", "Tin", 0, ask);
        assert_eq!(found.await.unwrap().hits.len(), 1);
        let album = ExternalId::new(RELEASE_GROUP, ALBUM);
        let listed = musicbrainz.album_releases(&album, 0, ask).await.unwrap();
        assert_eq!(listed.unwrap().count, 31);
        let seen: Vec<_> = fake.seen().into_iter().map(|seen| seen.path).collect();
        let browse = format!(
            "/ws/2/release?release-group={ALBUM}\
             &inc=recordings+artist-credits+media+release-groups&limit=25&offset=0&fmt=json"
        );
        let search = "/ws/2/release?query=release%3A%22Tin%22+AND+artist%3A%22Moss+Arcade%22\
                      &limit=100&fmt=json";
        assert_eq!(seen, [search, &browse]);
    }

    #[tokio::test]
    async fn nothing_else_is_sent() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let ask = Priority::Interactive;
        musicbrainz
            .search_releases("", " ", 0, ask)
            .await
            .unwrap_err();
        for (scheme, value) in [(RELEASE, ALBUM), (RELEASE_GROUP, "../x?y=1")] {
            let album = ExternalId::new(scheme, value);
            assert!(!musicbrainz.takes_album(&album));
            musicbrainz
                .album_releases(&album, 0, ask)
                .await
                .unwrap_err();
        }
        assert!(fake.seen().is_empty());
    }
}
