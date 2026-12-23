//! Which album a disc is, from MusicBrainz's reply about its disc ID.

use serde::Serialize;
use serde_json::Value;

/// Who something is credited to.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Credit {
    /// As it is printed, join phrases and all.
    pub text: String,
    pub sort: String,
    pub names: Vec<String>,
    pub ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Song {
    pub title: String,
    pub artist: Credit,
    pub recording_id: String,
    pub track_id: String,
}

/// One release that holds the disc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Album {
    pub release_id: String,
    pub group_id: Option<String>,
    pub title: String,
    pub artist: Credit,
    pub date: Option<String>,
    /// When the album first came out, in any edition.
    pub first_date: Option<String>,
    pub country: Option<String>,
    pub barcode: Option<String>,
    pub status: Option<String>,
    pub kinds: Vec<String>,
    pub note: Option<String>,
    pub disc: u32,
    pub discs: u32,
    pub has_cover: bool,
    pub songs: Vec<Song>,
}

/// The releases a reply names that list a song for each track, the likeliest
/// first.
pub fn read(reply: &str, disc_id: &str, tracks: usize) -> Vec<Album> {
    let Ok(reply) = serde_json::from_str::<Value>(reply) else {
        return Vec::new();
    };
    reply
        .get("releases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|release| album(release, disc_id, tracks))
        .collect()
}

/// Puts the likeliest release first: the one with the barcode the disc itself
/// carries, then an official one, one with a cover, and the earliest.
pub fn rank(albums: &mut [Album], barcode: Option<&str>) {
    // A UPC of 12 digits is an EAN of 13 with a 0 before it.
    let plain = |code: &str| code.trim_start_matches('0').to_owned();
    let own = barcode.map(plain);
    albums.sort_by_cached_key(|album| {
        (
            own.is_none() || album.barcode.as_deref().map(plain) != own,
            album.status.as_deref() != Some("Official"),
            !album.has_cover,
            album.date.clone().unwrap_or_else(|| "9999".to_owned()),
            album.release_id.clone(),
        )
    });
}

fn text(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn album(release: &Value, disc_id: &str, tracks: usize) -> Option<Album> {
    let media = release.get("media")?.as_array()?;
    let medium = media.iter().find(|medium| {
        medium
            .get("discs")
            .and_then(Value::as_array)
            .is_some_and(|discs| {
                discs
                    .iter()
                    .any(|d| text(d, "id").as_deref() == Some(disc_id))
            })
    })?;
    let artist = credit(release.get("artist-credit"));
    let songs: Vec<Song> = medium
        .get("tracks")?
        .as_array()?
        .iter()
        .filter_map(|track| {
            let recording = track.get("recording")?;
            Some(Song {
                title: text(track, "title").or_else(|| text(recording, "title"))?,
                artist: credit(
                    track
                        .get("artist-credit")
                        .or(recording.get("artist-credit")),
                ),
                recording_id: text(recording, "id")?,
                track_id: text(track, "id")?,
            })
        })
        .collect();
    if songs.len() != tracks {
        return None;
    }
    let group = release.get("release-group");
    let mut kinds: Vec<String> = group
        .and_then(|g| text(g, "primary-type"))
        .into_iter()
        .collect();
    kinds.extend(
        group
            .and_then(|g| g.get("secondary-types")?.as_array())
            .into_iter()
            .flatten()
            .filter_map(|kind| kind.as_str().map(str::to_owned)),
    );
    Some(Album {
        release_id: text(release, "id")?,
        group_id: group.and_then(|g| text(g, "id")),
        title: text(release, "title")?,
        artist,
        date: text(release, "date"),
        first_date: group.and_then(|g| text(g, "first-release-date")),
        country: text(release, "country"),
        barcode: text(release, "barcode"),
        status: text(release, "status"),
        kinds,
        note: text(release, "disambiguation"),
        disc: medium
            .get("position")
            .and_then(Value::as_u64)
            .map_or(1, |n| n as u32),
        discs: media.len() as u32,
        has_cover: release
            .pointer("/cover-art-archive/front")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        songs,
    })
}

fn credit(value: Option<&Value>) -> Credit {
    let mut credit = Credit::default();
    for part in value.and_then(Value::as_array).into_iter().flatten() {
        let artist = part.get("artist");
        let name = text(part, "name")
            .or_else(|| text(artist?, "name"))
            .unwrap_or_default();
        // A join phrase's spaces matter.
        let join = part.get("joinphrase").and_then(Value::as_str).unwrap_or("");
        let sort = artist
            .and_then(|a| text(a, "sort-name"))
            .unwrap_or_else(|| name.clone());
        credit.text.push_str(&name);
        credit.text.push_str(join);
        credit.sort.push_str(&sort);
        credit.sort.push_str(join);
        credit.names.push(name);
        credit.ids.extend(artist.and_then(|a| text(a, "id")));
    }
    credit
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn release(id: &str, barcode: &str, date: &str, status: &str) -> Value {
        json!({
            "id": id, "title": "Paper Tides", "date": date, "status": status,
            "barcode": barcode, "country": "XE",
            "artist-credit": [
                {"name": "Orla Finch", "joinphrase": " & ",
                 "artist": {"id": "a1", "name": "Orla Finch", "sort-name": "Finch, Orla"}},
                {"name": "The Lanterns", "joinphrase": "",
                 "artist": {"id": "a2", "name": "The Lanterns", "sort-name": "Lanterns, The"}}
            ],
            "release-group": {"id": "g1", "primary-type": "Album",
                "secondary-types": ["Live"], "first-release-date": "1999-05-01"},
            "cover-art-archive": {"front": true},
            "media": [
                {"position": 1, "discs": [{"id": "other"}], "tracks": []},
                {"position": 2, "discs": [{"id": "disc"}], "tracks": [
                    {"id": "t1", "title": "Low Water", "recording": {"id": "r1", "title": "Low Water"}}
                ]}
            ]
        })
    }

    #[test]
    fn release_is_read_for_the_medium_the_disc_is() {
        let reply = json!({"releases": [release("r", "1", "2001", "Official")]}).to_string();
        let albums = read(&reply, "disc", 1);
        let album = &albums[0];
        assert_eq!((album.disc, album.discs), (2, 2));
        assert_eq!(album.artist.text, "Orla Finch & The Lanterns");
        assert_eq!(album.artist.sort, "Finch, Orla & Lanterns, The");
        assert_eq!(album.kinds, ["Album", "Live"]);
        assert_eq!(album.songs[0].recording_id, "r1");
        // A release that lists other tracks than the disc has says nothing.
        assert!(read(&reply, "disc", 2).is_empty());
        assert!(read(&reply, "unknown", 1).is_empty());
    }

    #[test]
    fn disc_with_a_barcode_picks_its_own_edition() {
        let reply = json!({"releases": [
            release("early", "111111111111", "1999", "Official"),
            release("late", "222222222222", "2005", "Official"),
            release("fake", "", "1990", "Bootleg"),
        ]})
        .to_string();
        let mut albums = read(&reply, "disc", 1);
        rank(&mut albums, None);
        assert_eq!(albums[0].release_id, "early");
        rank(&mut albums, Some("0222222222222"));
        assert_eq!(albums[0].release_id, "late");
        assert_eq!(albums[2].release_id, "fake");
    }
}
