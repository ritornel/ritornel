//! A match in the form that `release_identification.basis_json` keeps it in.
//! It is a form of its own, so that what the rules compare can change without
//! making the rows that are there unreadable. See "Stored decisions" in
//! docs/internals/identification.md.
//!
//! A row may be from an earlier version or a later one. So a field that it has
//! and this does not is passed over, and one that may be left out is.

use ritornel_domain::identify::{Candidate, CandidateTrack, Identifier};
use serde::{Deserialize, Serialize};

/// A [`Candidate`] without its identifiers, which have columns of their own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StoredMatch {
    title: String,
    artist: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    formats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    version_notes: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    disambiguation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artists: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    composers: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    tracks: Vec<StoredTrack>,
    /// Empty also in the rows from before it was kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    edition_track_count: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    non_audio: Vec<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pressing_barcode: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    relaxed: bool,
}

/// A [`CandidateTrack`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredTrack {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    artists: Vec<String>,
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    length_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    hidden: bool,
}

impl From<&Candidate> for StoredMatch {
    fn from(of: &Candidate) -> Self {
        // Each field by its name, so that a new one is looked at here.
        let Candidate {
            edition: _,
            album: _,
            title,
            artist,
            year,
            country,
            formats,
            link,
            album_title,
            version_notes,
            disambiguation,
            artists,
            tracks,
            media,
            edition_track_count,
            non_audio,
            composers,
            barcode,
            relaxed,
        } = of.clone();
        let tracks = tracks.into_iter().map(|track| {
            let CandidateTrack {
                artists,
                hidden,
                title,
                length_ms,
            } = track;
            StoredTrack {
                artists,
                title,
                length_ms,
                hidden,
            }
        });
        Self {
            title,
            artist,
            year,
            country,
            formats,
            link,
            album_title,
            version_notes,
            disambiguation,
            artists,
            tracks: tracks.collect(),
            media,
            edition_track_count,
            non_audio,
            composers,
            pressing_barcode: barcode,
            relaxed,
        }
    }
}

impl StoredMatch {
    /// The match, with the identifiers that its row has.
    pub(crate) fn candidate(
        self,
        edition: Option<Identifier>,
        album: Option<Identifier>,
    ) -> Candidate {
        let tracks = self.tracks.into_iter().map(|track| CandidateTrack {
            artists: track.artists,
            hidden: track.hidden,
            title: track.title,
            length_ms: track.length_ms,
        });
        Candidate {
            edition,
            album,
            title: self.title,
            artist: self.artist,
            year: self.year,
            country: self.country,
            formats: self.formats,
            link: self.link,
            album_title: self.album_title,
            version_notes: self.version_notes,
            disambiguation: self.disambiguation,
            artists: self.artists,
            tracks: tracks.collect(),
            media: self.media,
            edition_track_count: self.edition_track_count,
            composers: self.composers,
            non_audio: self.non_audio,
            barcode: self.pressing_barcode,
            relaxed: self.relaxed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(scheme: &str, value: &str) -> Option<Identifier> {
        Some(Identifier {
            scheme: scheme.to_owned(),
            value: value.to_owned(),
        })
    }

    /// A release with all there is to say of one.
    fn release() -> Candidate {
        let texts = |all: &[&str]| all.iter().map(|text| (*text).to_owned()).collect();
        let track = |title: &str, length_ms, hidden| CandidateTrack {
            artists: Vec::new(),
            hidden,
            title: title.to_owned(),
            length_ms,
        };
        Candidate {
            edition: id("tin:release", "2"),
            album: id("tin:album", "a"),
            title: "Tin Weather".to_owned(),
            artist: "Moss Arcade".to_owned(),
            year: Some(1987),
            country: Some("JP".to_owned()),
            formats: texts(&["CD", "DVD"]),
            link: Some("https://tin.example/2".to_owned()),
            album_title: Some("Tin Weather Nights".to_owned()),
            version_notes: texts(&["Live"]),
            disambiguation: None,
            artists: texts(&["Moss Arcade"]),
            tracks: vec![
                track("Static", Some(4_000), true),
                track("Rain Desk", Some(180_000), false),
                track("Relay", None, false),
            ],
            media: Vec::new(),
            edition_track_count: None,
            composers: Vec::new(),
            non_audio: Vec::new(),
            barcode: None,
            relaxed: false,
        }
    }

    /// Rows with these very words are in the libraries of listeners.
    #[test]
    fn match_is_kept_as_this_json() {
        let alone = Candidate {
            edition: None,
            album: id("discogs:master", "70020002"),
            year: None,
            country: None,
            formats: Vec::new(),
            link: None,
            album_title: None,
            version_notes: Vec::new(),
            tracks: release().tracks.split_off(1),
            ..release()
        };
        let release_json = concat!(
            r#"{"title":"Tin Weather","artist":"Moss Arcade","year":1987,"country":"JP","#,
            r#""formats":["CD","DVD"],"link":"https://tin.example/2","#,
            r#""albumTitle":"Tin Weather Nights","versionNotes":["Live"],"#,
            r#""artists":["Moss Arcade"],"tracks":["#,
            r#"{"title":"Static","lengthMs":4000,"hidden":true},"#,
            r#"{"title":"Rain Desk","lengthMs":180000},{"title":"Relay"}]}"#
        );
        let alone_json = concat!(
            r#"{"title":"Tin Weather","artist":"Moss Arcade","artists":["Moss Arcade"],"#,
            r#""tracks":[{"title":"Rain Desk","lengthMs":180000},{"title":"Relay"}]}"#
        );
        for (of, json) in [(release(), release_json), (alone, alone_json)] {
            let stored = StoredMatch::from(&of);
            assert_eq!(serde_json::to_string(&stored).unwrap(), json);
            let read: StoredMatch = serde_json::from_str(json).unwrap();
            assert_eq!(read.candidate(of.edition.clone(), of.album.clone()), of);
        }
    }

    /// Rows without them have neither.
    #[test]
    fn note_and_media_are_kept_where_there_are_any() {
        let part = Candidate {
            disambiguation: Some("demo tape".to_owned()),
            media: vec![0, 3],
            edition_track_count: Some(6),
            ..release()
        };
        let json = serde_json::to_string(&StoredMatch::from(&part)).unwrap();
        assert!(json.contains(r#""disambiguation":"demo tape","#), "{json}");
        assert!(
            json.ends_with(r#""media":[0,3],"editionTrackCount":6}"#),
            "{json}"
        );
        let read: StoredMatch = serde_json::from_str(&json).unwrap();
        let read = read.candidate(part.edition.clone(), part.album.clone());
        assert_eq!(read.summary().track_count, 6);
        assert_eq!(read, part);
    }

    #[test]
    fn match_of_another_version_is_read() {
        let other = r#"{"title":"Tin Weather","artist":"Moss Arcade","barcode":"0123",
            "tracks":[{"title":"Rain Desk","lengthMs":180000,"isrc":["x"]}]}"#;
        let read: StoredMatch = serde_json::from_str(other).unwrap();
        let read = read.candidate(id("tin:release", "2"), None);
        assert_eq!((&*read.title, read.year), ("Tin Weather", None));
        assert_eq!((read.artists.len(), read.formats.len()), (0, 0));
        assert_eq!(read.tracks[0].length_ms, Some(180_000));
        // One that names nothing is none.
        serde_json::from_str::<StoredMatch>("{}").unwrap_err();
    }
}
