//! MusicBrainz as a [`ReleaseDetailsSource`]: fetches rich release metadata
//! for CD ripping using [`RIP_RELEASE_INCLUDES`], separate from
//! [`DISC_INCLUDES`](crate::DISC_INCLUDES) and
//! [`RELEASE_INCLUDES`](crate::RELEASE_INCLUDES).

use std::collections::HashSet;
use std::fmt;

use ritornel_source::{
    BoxFuture, Description, DetailArtist, DetailCredit, DetailLabel, DetailMedium, DetailTrack,
    Error, Priority, ReleaseDetails, ReleaseDetailsSource, is_mbid,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::{KEY, MAX_REPLY_BYTES, MusicBrainz, is_not_found};

/// Inclusions for CD-rip release detail lookups. Kept separate from
/// [`DISC_INCLUDES`](crate::DISC_INCLUDES) so existing cached disc lookups in
/// `library.db` never suffer cache misses.
pub const RIP_RELEASE_INCLUDES: &str =
    "artist-credits+recordings+release-groups+labels+discids+isrcs+genres";

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRelease {
    id: String,
    title: String,
    #[serde(default)]
    disambiguation: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    packaging: Option<String>,
    #[serde(default)]
    country: Option<String>,
    #[serde(default)]
    date: Option<String>,
    #[serde(default, deserialize_with = "opt_text")]
    barcode: Option<String>,
    #[serde(default)]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    release_group: Option<MbReleaseGroup>,
    #[serde(default)]
    label_info: Vec<MbLabelInfo>,
    #[serde(default)]
    genres: Vec<MbGenre>,
    #[serde(default)]
    cover_art_archive: Option<MbCoverArtArchive>,
    #[serde(default)]
    media: Vec<MbMedium>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbReleaseGroup {
    id: String,
    #[serde(default)]
    primary_type: Option<String>,
    #[serde(default)]
    secondary_types: Vec<String>,
    #[serde(default)]
    first_release_date: Option<String>,
    #[serde(default)]
    genres: Vec<MbGenre>,
}

#[derive(Deserialize)]
struct MbArtistCredit {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    joinphrase: String,
    artist: MbArtist,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbArtist {
    #[serde(default)]
    id: Option<String>,
    name: String,
    #[serde(default)]
    sort_name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbLabelInfo {
    #[serde(default)]
    catalog_number: Option<String>,
    #[serde(default)]
    label: Option<MbLabel>,
}

#[derive(Deserialize)]
struct MbLabel {
    name: String,
}

#[derive(Deserialize)]
struct MbGenre {
    name: String,
    #[serde(default)]
    count: Option<i64>,
}

#[derive(Deserialize)]
struct MbCoverArtArchive {
    #[serde(default)]
    front: bool,
}

#[derive(Deserialize)]
struct MbMedium {
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default, deserialize_with = "opt_text")]
    format: Option<String>,
    #[serde(default)]
    discs: Vec<MbDisc>,
    #[serde(default)]
    pregap: Option<MbTrack>,
    #[serde(default)]
    tracks: Vec<MbTrack>,
}

#[derive(Deserialize)]
struct MbDisc {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbTrack {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    position: Option<u32>,
    #[serde(default)]
    number: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    recording: Option<MbRecording>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct MbRecording {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    length: Option<u64>,
    #[serde(default)]
    artist_credit: Vec<MbArtistCredit>,
    #[serde(default)]
    isrcs: Vec<String>,
}

/// Text, or `None` for null / non-string values.
fn opt_text<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    let value = Value::deserialize(from)?;
    Ok(value.as_str().map(str::to_owned))
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

fn unexpected(what: impl fmt::Display) -> Error {
    Error::unreadable(format!(
        "MusicBrainz's release details reply is not as expected: {what}"
    ))
}

fn validate_optional_mbid(raw: Option<String>, what: &str) -> Result<Option<String>, Error> {
    let Some(trimmed) = non_empty(raw) else {
        return Ok(None);
    };
    if is_mbid(&trimmed) {
        Ok(Some(trimmed.to_ascii_lowercase()))
    } else {
        Err(unexpected(format_args!(
            "a {what} ID that is none of MusicBrainz's"
        )))
    }
}

fn read_credit(parts: &[MbArtistCredit]) -> Result<DetailCredit, Error> {
    let mut artists = Vec::with_capacity(parts.len());
    for part in parts {
        let id = validate_optional_mbid(part.artist.id.clone(), "artist")?;
        let name = non_empty(part.name.clone())
            .or_else(|| non_empty(Some(part.artist.name.clone())))
            .unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        artists.push(DetailArtist {
            name,
            sort_name: non_empty(part.artist.sort_name.clone()),
            join_phrase: part.joinphrase.clone(),
            id,
        });
    }
    Ok(DetailCredit { artists })
}

fn read_track(track: MbTrack, default_position: u32) -> Result<DetailTrack, Error> {
    let position = track.position.unwrap_or(default_position);
    let number = non_empty(track.number).unwrap_or_else(|| position.to_string());
    let track_id = validate_optional_mbid(track.id, "track")?;
    let (rec_id, rec_title, rec_length, rec_credit, rec_isrcs) = match track.recording {
        Some(rec) => (
            validate_optional_mbid(rec.id, "recording")?,
            non_empty(rec.title),
            rec.length,
            rec.artist_credit,
            rec.isrcs,
        ),
        None => (None, None, None, Vec::new(), Vec::new()),
    };
    let title = non_empty(track.title).or(rec_title).unwrap_or_default();
    let track_artist = read_credit(&track.artist_credit)?;
    let rec_artist = read_credit(&rec_credit)?;
    let artist = if !track_artist.is_empty() {
        track_artist
    } else {
        rec_artist
    };
    let mut seen_isrc = HashSet::new();
    let isrcs = rec_isrcs
        .into_iter()
        .filter_map(|s| non_empty(Some(s)))
        .filter(|s| seen_isrc.insert(s.clone()))
        .collect();
    Ok(DetailTrack {
        position,
        number,
        title,
        artist,
        duration_ms: track.length.or(rec_length),
        recording_id: rec_id,
        track_id,
        isrcs,
    })
}

fn read_genres(primary: &[MbGenre], secondary: &[MbGenre]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for genre in primary.iter().chain(secondary) {
        if genre.count.is_some_and(|count| count < 0) {
            continue;
        }
        let name = genre.name.trim();
        if name.is_empty() {
            continue;
        }
        if seen.insert(name.to_ascii_lowercase()) {
            out.push(name.to_owned());
        }
    }
    out
}

/// Parses a MusicBrainz `/ws/2/release/<mbid>` JSON body into neutral
/// [`ReleaseDetails`].
pub fn read_release_details(body: &str) -> Result<ReleaseDetails, Error> {
    let release: MbRelease = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(format_args!("line {line}, column {column}"))
    })?;
    if !is_mbid(&release.id) {
        return Err(unexpected("an ID that is none of MusicBrainz's"));
    }
    let release_id = release.id.to_ascii_lowercase();
    let title =
        non_empty(Some(release.title)).ok_or_else(|| unexpected("release title is empty"))?;

    let (group_id, primary_type, secondary_types, first_date, group_genres) =
        match release.release_group {
            Some(group) => {
                if !is_mbid(&group.id) {
                    return Err(unexpected(
                        "a release-group ID that is none of MusicBrainz's",
                    ));
                }
                let secondary = group
                    .secondary_types
                    .into_iter()
                    .filter_map(|s| non_empty(Some(s)))
                    .collect();
                (
                    Some(group.id.to_ascii_lowercase()),
                    non_empty(group.primary_type),
                    secondary,
                    non_empty(group.first_release_date),
                    group.genres,
                )
            }
            None => (None, None, Vec::new(), None, Vec::new()),
        };

    let mut seen_labels = HashSet::new();
    let mut labels = Vec::new();
    for info in release.label_info {
        let Some(name) = info.label.and_then(|l| non_empty(Some(l.name))) else {
            continue;
        };
        let catalog_number = non_empty(info.catalog_number);
        let key = (
            name.to_ascii_lowercase(),
            catalog_number.as_ref().map(|c| c.to_ascii_lowercase()),
        );
        if seen_labels.insert(key) {
            labels.push(DetailLabel {
                name,
                catalog_number,
            });
        }
    }

    let genres = read_genres(&release.genres, &group_genres);
    let has_front_cover = release.cover_art_archive.is_some_and(|caa| caa.front);
    let cover_urls = if has_front_cover {
        vec![format!(
            "https://coverartarchive.org/release/{release_id}/front-1200"
        )]
    } else {
        Vec::new()
    };

    let media = release
        .media
        .into_iter()
        .enumerate()
        .map(|(index, medium)| {
            let position = medium.position.unwrap_or(index as u32 + 1);
            let disc_ids = medium
                .discs
                .into_iter()
                .filter_map(|d| non_empty(Some(d.id)))
                .collect();
            let pregap = medium
                .pregap
                .map(|track| read_track(track, 0))
                .transpose()?;
            let tracks = medium
                .tracks
                .into_iter()
                .enumerate()
                .map(|(t_idx, track)| read_track(track, t_idx as u32 + 1))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(DetailMedium {
                position,
                title: non_empty(medium.title),
                format: non_empty(medium.format),
                disc_ids,
                pregap,
                tracks,
            })
        })
        .collect::<Result<Vec<_>, Error>>()?;

    Ok(ReleaseDetails {
        source: KEY,
        release_id,
        group_id,
        title,
        artist: read_credit(&release.artist_credit)?,
        date: non_empty(release.date),
        first_date,
        country: non_empty(release.country),
        barcode: non_empty(release.barcode),
        status: non_empty(release.status),
        disambiguation: non_empty(release.disambiguation),
        packaging: non_empty(release.packaging),
        primary_type,
        secondary_types,
        labels,
        genres,
        has_front_cover,
        cover_urls,
        media,
    })
}

impl ReleaseDetailsSource for MusicBrainz {
    fn description(&self) -> &Description {
        &self.description
    }

    fn release_details<'a>(
        &'a self,
        release_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseDetails>, Error>> {
        self.client
            .operation(self.ask_release_details(release_id, priority))
    }

    fn stop(&self) {
        self.client.stop();
    }
}

impl MusicBrainz {
    async fn ask_release_details(
        &self,
        release_id: &str,
        priority: Priority,
    ) -> Result<Option<ReleaseDetails>, Error> {
        if !is_mbid(release_id) {
            return Err(Error::unreadable(
                "MusicBrainz is asked for release details only by a release ID",
            ));
        }
        let path = format!("release/{release_id}?inc={RIP_RELEASE_INCLUDES}&fmt=json");
        let mut lookup = self.client.join(priority);
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        drop(lookup);
        if is_not_found(&reply)? {
            return Ok(None);
        }
        if reply.status != 200 {
            return Err(unexpected(format_args!("status {}", reply.status)));
        }
        tokio::task::spawn_blocking(move || read_release_details(&reply.body))
            .await
            .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::DISC_INCLUDES;
    use crate::fake::FakeMusicBrainz;

    const RELEASE_ID: &str = "11111111-2222-4333-8444-555555555555";
    const GROUP_ID: &str = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    const ARTIST_1: &str = "00000001-0000-4000-8000-000000000001";
    const ARTIST_2: &str = "00000002-0000-4000-8000-000000000002";
    const REC_PREGAP: &str = "00000010-0000-4000-8000-000000000010";
    const REC_1: &str = "00000011-0000-4000-8000-000000000011";
    const TRACK_PREGAP: &str = "00000020-0000-4000-8000-000000000020";
    const TRACK_1: &str = "00000021-0000-4000-8000-000000000021";

    fn sample_release() -> Value {
        json!({
            "id": RELEASE_ID,
            "title": "Salt & Glass",
            "disambiguation": "deluxe edition",
            "status": "Official",
            "packaging": "Digipak",
            "country": "XE",
            "date": "2018-04-20",
            "barcode": "0123456789012",
            "artist-credit": [
                {
                    "name": "Orla Finch",
                    "joinphrase": " & ",
                    "artist": {
                        "id": ARTIST_1,
                        "name": "Orla Finch",
                        "sort-name": "Finch, Orla"
                    }
                },
                {
                    "name": "The Lanterns",
                    "joinphrase": "",
                    "artist": {
                        "id": ARTIST_2,
                        "name": "The Lanterns",
                        "sort-name": "Lanterns, The"
                    }
                }
            ],
            "release-group": {
                "id": GROUP_ID,
                "primary-type": "Album",
                "secondary-types": ["Live"],
                "first-release-date": "2017-11-01",
                "genres": [
                    {"name": "Folk", "count": 4},
                    {"name": "Ambient", "count": 2}
                ]
            },
            "label-info": [
                {"catalog-number": "HAR-042", "label": {"name": "Harbour Press"}},
                {"catalog-number": null, "label": {"name": "North Wind"}},
                {"catalog-number": "har-042", "label": {"name": "Harbour Press"}}
            ],
            "genres": [
                {"name": "Chamber Folk", "count": 3},
                {"name": "folk", "count": 1}
            ],
            "cover-art-archive": {"front": true},
            "media": [
                {
                    "position": 1,
                    "title": "Harbour Side",
                    "format": "CD",
                    "discs": [{"id": "49HHV7Eb8UKF3aQiNmu1GR8vKTY-"}],
                    "pregap": {
                        "id": TRACK_PREGAP,
                        "position": 0,
                        "number": "0",
                        "title": "Hidden Prelude",
                        "length": 45000,
                        "recording": {
                            "id": REC_PREGAP,
                            "title": "Hidden Prelude",
                            "isrcs": ["USZZZ1800000"]
                        }
                    },
                    "tracks": [
                        {
                            "id": TRACK_1,
                            "position": 1,
                            "number": "1",
                            "title": "Low Tide",
                            "length": 212000,
                            "artist-credit": [
                                {
                                    "name": "Orla Finch",
                                    "joinphrase": " feat. ",
                                    "artist": {
                                        "id": ARTIST_1,
                                        "name": "Orla Finch",
                                        "sort-name": "Finch, Orla"
                                    }
                                },
                                {
                                    "name": "The Lanterns",
                                    "joinphrase": "",
                                    "artist": {
                                        "id": ARTIST_2,
                                        "name": "The Lanterns",
                                        "sort-name": "Lanterns, The"
                                    }
                                }
                            ],
                            "recording": {
                                "id": REC_1,
                                "title": "Low Tide",
                                "isrcs": ["USZZZ1800001", "USZZZ1800002", "USZZZ1800001"]
                            }
                        }
                    ]
                }
            ]
        })
    }

    #[test]
    fn disc_includes_remains_unchanged_for_cache_compatibility() {
        assert_eq!(DISC_INCLUDES, "artist-credits+release-groups+recordings");
        assert_eq!(
            RIP_RELEASE_INCLUDES,
            "artist-credits+recordings+release-groups+labels+discids+isrcs+genres"
        );
    }

    #[test]
    fn parses_rich_release_details_with_multi_artist_labels_genres_and_pregap() {
        let details = read_release_details(&sample_release().to_string()).unwrap();
        assert_eq!(details.source, "musicbrainz");
        assert_eq!(details.release_id, RELEASE_ID);
        assert_eq!(details.group_id.as_deref(), Some(GROUP_ID));
        assert_eq!(details.title, "Salt & Glass");
        assert_eq!(details.artist.text(), "Orla Finch & The Lanterns");
        assert_eq!(details.artist.sort(), "Finch, Orla & Lanterns, The");
        assert_eq!(details.artist.names(), ["Orla Finch", "The Lanterns"]);
        assert_eq!(details.artist.ids(), [ARTIST_1, ARTIST_2]);
        assert_eq!(details.date.as_deref(), Some("2018-04-20"));
        assert_eq!(details.first_date.as_deref(), Some("2017-11-01"));
        assert_eq!(details.country.as_deref(), Some("XE"));
        assert_eq!(details.barcode.as_deref(), Some("0123456789012"));
        assert_eq!(details.status.as_deref(), Some("Official"));
        assert_eq!(details.disambiguation.as_deref(), Some("deluxe edition"));
        assert_eq!(details.packaging.as_deref(), Some("Digipak"));
        assert_eq!(details.primary_type.as_deref(), Some("Album"));
        assert_eq!(details.secondary_types, ["Live"]);
        assert_eq!(
            details.labels,
            vec![
                DetailLabel {
                    name: "Harbour Press".to_owned(),
                    catalog_number: Some("HAR-042".to_owned()),
                },
                DetailLabel {
                    name: "North Wind".to_owned(),
                    catalog_number: None,
                },
            ]
        );
        assert_eq!(details.genres, ["Chamber Folk", "folk", "Ambient"]);
        assert!(details.has_front_cover);
        assert_eq!(
            details.cover_urls,
            [format!(
                "https://coverartarchive.org/release/{RELEASE_ID}/front-1200"
            )]
        );
        assert_eq!(details.media.len(), 1);
        let medium = &details.media[0];
        assert_eq!(medium.position, 1);
        assert_eq!(medium.title.as_deref(), Some("Harbour Side"));
        assert_eq!(medium.format.as_deref(), Some("CD"));
        assert_eq!(medium.disc_ids, ["49HHV7Eb8UKF3aQiNmu1GR8vKTY-"]);

        let pregap = medium.pregap.as_ref().unwrap();
        assert_eq!(pregap.position, 0);
        assert_eq!(pregap.number, "0");
        assert_eq!(pregap.title, "Hidden Prelude");
        assert_eq!(pregap.duration_ms, Some(45_000));
        assert_eq!(pregap.recording_id.as_deref(), Some(REC_PREGAP));
        assert_eq!(pregap.track_id.as_deref(), Some(TRACK_PREGAP));
        assert_eq!(pregap.isrcs, ["USZZZ1800000"]);

        assert_eq!(medium.tracks.len(), 1);
        let track = &medium.tracks[0];
        assert_eq!(track.position, 1);
        assert_eq!(track.title, "Low Tide");
        assert_eq!(track.artist.text(), "Orla Finch feat. The Lanterns");
        assert_eq!(track.artist.names(), ["Orla Finch", "The Lanterns"]);
        assert_eq!(track.artist.ids(), [ARTIST_1, ARTIST_2]);
        assert_eq!(track.isrcs, ["USZZZ1800001", "USZZZ1800002"]);
    }

    #[test]
    fn rejects_malformed_json_and_invalid_ids() {
        let err = read_release_details("{not valid").unwrap_err();
        assert!(err.is_unreadable());
        assert!(!err.to_string().contains("not valid"));

        let mut bad_id = sample_release();
        bad_id["id"] = json!("not-a-uuid");
        let err = read_release_details(&bad_id.to_string()).unwrap_err();
        assert!(err.is_unreadable());

        let mut bad_group = sample_release();
        bad_group["release-group"]["id"] = json!("bad");
        assert!(
            read_release_details(&bad_group.to_string())
                .unwrap_err()
                .is_unreadable()
        );

        let mut bad_artist = sample_release();
        bad_artist["artist-credit"][0]["artist"]["id"] = json!("bad");
        assert!(
            read_release_details(&bad_artist.to_string())
                .unwrap_err()
                .is_unreadable()
        );

        let mut bad_recording = sample_release();
        bad_recording["media"][0]["tracks"][0]["recording"]["id"] = json!("bad");
        assert!(
            read_release_details(&bad_recording.to_string())
                .unwrap_err()
                .is_unreadable()
        );

        let mut bad_track = sample_release();
        bad_track["media"][0]["tracks"][0]["id"] = json!("bad");
        assert!(
            read_release_details(&bad_track.to_string())
                .unwrap_err()
                .is_unreadable()
        );
    }

    #[test]
    fn partial_artist_ids_preserve_positions_without_misaligning_ids_list() {
        let mut release = sample_release();
        release["artist-credit"] = json!([
            {
                "name": "Artist A",
                "joinphrase": " & ",
                "artist": {"name": "Artist A"}
            },
            {
                "name": "Artist B",
                "joinphrase": "",
                "artist": {"id": ARTIST_2, "name": "Artist B"}
            }
        ]);
        let details = read_release_details(&release.to_string()).unwrap();
        assert_eq!(details.artist.names(), ["Artist A", "Artist B"]);
        assert_eq!(details.artist.artists[0].id, None);
        assert_eq!(details.artist.artists[1].id.as_deref(), Some(ARTIST_2));
        assert!(details.artist.ids().is_empty());
    }

    #[tokio::test]
    async fn fetches_release_details_over_client_and_handles_404_and_invalid_id() {
        let fake = FakeMusicBrainz::start();
        fake.release_details(RELEASE_ID, &sample_release());
        let mb = MusicBrainz::on_loopback(&fake.base_url()).unwrap();

        let fetched = mb
            .release_details(RELEASE_ID, Priority::Interactive)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(fetched.title, "Salt & Glass");
        assert_eq!(
            fake.seen()[0].path,
            format!("/ws/2/release/{RELEASE_ID}?inc={RIP_RELEASE_INCLUDES}&fmt=json")
        );

        let missing_id = "99999999-0000-4000-8000-000000000000";
        fake.reply(missing_id, 404, r#"{"error":"Not Found"}"#);
        let missing = mb
            .release_details(missing_id, Priority::Interactive)
            .await
            .unwrap();
        assert!(missing.is_none());

        let invalid = mb
            .release_details("../escape", Priority::Interactive)
            .await
            .unwrap_err();
        assert!(invalid.is_unreadable());
        assert_eq!(fake.seen().len(), 2);
    }
}
