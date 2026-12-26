//! Detailed release metadata for CD ripping and edition matching: what an
//! online service says about one release, in a wire-independent shape.

use std::fmt;

use crate::{BoxFuture, Description, Error, Priority};

/// One artist entry in a release or track artist credit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailArtist {
    /// The artist name as credited on this release or track.
    pub name: String,
    /// The artist's sort name, when the source provides one.
    pub sort_name: Option<String>,
    /// Text placed after this artist's name to join it to the next artist.
    pub join_phrase: String,
    /// The artist's identifier at the source, if known.
    pub id: Option<String>,
}

/// Ordered artist credit preserving individual artists and join phrases.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DetailCredit {
    /// Artists in credit order.
    pub artists: Vec<DetailArtist>,
}

impl DetailCredit {
    /// Returns whether the credit contains no artists.
    pub fn is_empty(&self) -> bool {
        self.artists.is_empty()
    }

    /// Joins every artist's credited name with its join phrase.
    pub fn text(&self) -> String {
        let mut out = String::new();
        for artist in &self.artists {
            out.push_str(&artist.name);
            out.push_str(&artist.join_phrase);
        }
        out
    }

    /// Joins every artist's sort name (falling back to credited name) with its
    /// join phrase.
    pub fn sort(&self) -> String {
        let mut out = String::new();
        for artist in &self.artists {
            let name = artist.sort_name.as_deref().unwrap_or(&artist.name);
            out.push_str(name);
            out.push_str(&artist.join_phrase);
        }
        out
    }

    /// Individual non-empty artist names in credit order.
    pub fn names(&self) -> Vec<String> {
        self.artists
            .iter()
            .filter(|artist| !artist.name.is_empty())
            .map(|artist| artist.name.clone())
            .collect()
    }

    /// Individual artist identifiers in credit order.
    ///
    /// Returns an empty list if any named artist lacks an identifier so
    /// `ids()` never misaligns positionally with [`names()`](Self::names).
    /// Callers that need partial identifiers can inspect [`Self::artists`]
    /// directly.
    pub fn ids(&self) -> Vec<String> {
        let mut ids = Vec::with_capacity(self.artists.len());
        for artist in &self.artists {
            if artist.name.is_empty() {
                continue;
            }
            let Some(id) = &artist.id else {
                return Vec::new();
            };
            ids.push(id.clone());
        }
        ids
    }
}

/// A label and optional catalog number on a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailLabel {
    /// The label's name.
    pub name: String,
    /// The catalog number assigned by this label, if any.
    pub catalog_number: Option<String>,
}

/// One track on a medium.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailTrack {
    /// 1-based position on the medium (0 for a hidden pregap track).
    pub position: u32,
    /// Track number as printed (e.g. `"1"`, `"A1"`, `"0"`).
    pub number: String,
    /// The track's title.
    pub title: String,
    /// Track-level artist credit, if distinct or provided by the source.
    pub artist: DetailCredit,
    /// Track duration in milliseconds, when known.
    pub duration_ms: Option<u64>,
    /// Recording identifier at the source, when the source separates recordings
    /// from tracks.
    pub recording_id: Option<String>,
    /// Track identifier at the source, when known.
    pub track_id: Option<String>,
    /// ISRC codes associated with the track's recording.
    pub isrcs: Vec<String>,
}

/// One medium (disc) of a release.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DetailMedium {
    /// 1-based medium position within the release.
    pub position: u32,
    /// Disc subtitle, when named on the release.
    pub title: Option<String>,
    /// Medium format, such as `"CD"` or `"SHM-CD"`.
    pub format: Option<String>,
    /// Disc IDs attached to this medium at the source.
    pub disc_ids: Vec<String>,
    /// Hidden track one audio (pregap track before track 1), if any.
    pub pregap: Option<DetailTrack>,
    /// Ordinary numbered tracks on this medium, in order.
    pub tracks: Vec<DetailTrack>,
}

/// Full release metadata returned by a [`ReleaseDetailsSource`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReleaseDetails {
    /// Stable key of the source that produced these details (e.g.
    /// `"musicbrainz"` or `"discogs"`).
    pub source: &'static str,
    /// Release identifier at the source.
    pub release_id: String,
    /// Release group or master identifier at the source, if any.
    pub group_id: Option<String>,
    /// The release's title.
    pub title: String,
    /// Release-level artist credit.
    pub artist: DetailCredit,
    /// Release date as provided by the source (e.g. `"2001-05-14"` or `"2001"`).
    pub date: Option<String>,
    /// First release date of the album across editions, if known.
    pub first_date: Option<String>,
    /// Release country code or name, if known.
    pub country: Option<String>,
    /// Release barcode, if known.
    pub barcode: Option<String>,
    /// Release status, such as `"Official"` or `"Bootleg"`.
    pub status: Option<String>,
    /// Disambiguation comment distinguishing this edition, if any.
    pub disambiguation: Option<String>,
    /// Physical packaging, such as `"Jewel Case"` or `"Digipak"`.
    pub packaging: Option<String>,
    /// Primary release type, such as `"Album"`, `"EP"`, or `"Single"`.
    pub primary_type: Option<String>,
    /// Secondary release types, such as `"Live"` or `"Compilation"`.
    pub secondary_types: Vec<String>,
    /// Labels and catalog numbers for this release.
    pub labels: Vec<DetailLabel>,
    /// Genres (and styles, where applicable) for this release.
    pub genres: Vec<String>,
    /// Whether the source indicates front cover art is available.
    pub has_front_cover: bool,
    /// Cover image URLs provided by the source, primary first.
    pub cover_urls: Vec<String>,
    /// Media belonging to this release, in order.
    pub media: Vec<DetailMedium>,
}

/// A service that fetches rich release details by release identifier.
pub trait ReleaseDetailsSource: fmt::Debug + Send + Sync {
    /// What the source is, and the rate limits it keeps to.
    fn description(&self) -> &Description;

    /// Fetches detailed metadata for `release_id`.
    ///
    /// Returns `Ok(None)` when the service reports the release does not exist
    /// (HTTP 404), and `Err(...)` on transport, rate-limit, parse, or invalid-ID
    /// failures.
    fn release_details<'a>(
        &'a self,
        release_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseDetails>, Error>>;

    /// Called at shutdown to interrupt network waits and refuse future requests.
    fn stop(&self) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detail_credit_helpers_preserve_names_sort_and_ids() {
        let credit = DetailCredit {
            artists: vec![
                DetailArtist {
                    name: "Orla Finch".to_owned(),
                    sort_name: Some("Finch, Orla".to_owned()),
                    join_phrase: " & ".to_owned(),
                    id: Some("a1".to_owned()),
                },
                DetailArtist {
                    name: "The Lanterns".to_owned(),
                    sort_name: None,
                    join_phrase: String::new(),
                    id: Some("a2".to_owned()),
                },
            ],
        };
        assert!(!credit.is_empty());
        assert_eq!(credit.text(), "Orla Finch & The Lanterns");
        assert_eq!(credit.sort(), "Finch, Orla & The Lanterns");
        assert_eq!(credit.names(), ["Orla Finch", "The Lanterns"]);
        assert_eq!(credit.ids(), ["a1", "a2"]);
        assert!(DetailCredit::default().is_empty());
    }

    #[test]
    fn detail_credit_ids_clears_when_any_named_artist_lacks_an_id() {
        let partial = DetailCredit {
            artists: vec![
                DetailArtist {
                    name: "Artist A".to_owned(),
                    sort_name: None,
                    join_phrase: " & ".to_owned(),
                    id: None,
                },
                DetailArtist {
                    name: "Artist B".to_owned(),
                    sort_name: None,
                    join_phrase: String::new(),
                    id: Some("00000002-0000-4000-8000-000000000002".to_owned()),
                },
            ],
        };
        assert_eq!(partial.names(), ["Artist A", "Artist B"]);
        assert_eq!(partial.artists[0].id, None);
        assert_eq!(
            partial.artists[1].id.as_deref(),
            Some("00000002-0000-4000-8000-000000000002")
        );
        assert!(partial.ids().is_empty());
    }
}
