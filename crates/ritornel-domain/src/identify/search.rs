//! What an album is searched for by its names, and which of the albums that are
//! found it may be. See "By name" in docs/internals/identification.md.

use std::cmp::Reverse;

use super::names::{is_placeholder, key, tidy, without_note};
use super::policy::Limits;
use super::{Album, File, Identifier, Said};
use crate::catalog::pick;

/// What to search a service for. Either may be empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchTerms {
    /// The album's artist.
    pub artist: String,
    /// Its title.
    pub title: String,
}

impl SearchTerms {
    /// What the files say of their album: its title without what taggers add to
    /// it and without a note at its end, which a service often has elsewhere, and
    /// its artist, or what services credit an album of many to.
    pub fn of(album: &Album, limits: Limits<'_>) -> Self {
        let is_named = |name: &&String| !is_placeholder(&key(name));
        let title = album.names.iter().find(is_named);
        let title = title.map(|name| tidy(name));
        let only = one_artist(&album.files);
        let artist = album.artists.iter().chain(only).find(is_named);
        Self {
            artist: if Said::new(album, limits.fit).various {
                "Various Artists".to_owned()
            } else {
                artist
                    .map(|name| name.trim().to_owned())
                    .unwrap_or_default()
            },
            title: title.map_or_else(String::new, |title| without_note(&title).to_owned()),
        }
    }
}

/// The artist of every file, as most of them write the name, and of two ways as
/// common the first. Ways that differ in capitals and spaces are of one name.
/// `None` where files name others.
fn one_artist(files: &[File]) -> Option<&String> {
    let folded = |name: &str| {
        let words = name.split_whitespace().map(str::to_lowercase);
        words.collect::<Vec<_>>().join(" ")
    };
    let names = || files.iter().map(|file| &file.artist);
    let first = folded(names().next()?);
    names().all(|name| folded(name) == first).then_some(())?;
    pick(names())
}

/// An edition that a search found, by the little that is told of it there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchHit {
    /// The edition.
    pub edition: Identifier,
    /// The album that it is of.
    pub album: Identifier,
    /// Its title.
    pub title: String,
    /// The album's own title, where the service has another.
    pub album_title: Option<String>,
    /// Its artists as they are credited together, to show.
    pub artist: String,
    /// The names that they go under: each, and all together.
    pub artists: Vec<String>,
    /// The year it came out, where the service knows.
    pub year: Option<u16>,
    /// What kinds of album it is of, in the service's words.
    pub kinds: Vec<String>,
    /// How many tracks it has, where that is told.
    pub track_count: Option<usize>,
}

/// An album that a search found, by those of its editions that it did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumFound {
    /// What it is called at the service.
    pub album: Identifier,
    /// Its title.
    pub title: String,
    /// Its artists as they are credited together.
    pub artist: String,
    /// The earliest year known of the editions.
    pub year: Option<u16>,
    /// What kinds of album it is, in the service's words.
    pub kinds: Vec<String>,
    /// The numbers of tracks of the editions, each once and the least first.
    pub track_counts: Vec<usize>,
    /// How many editions were found.
    pub editions: usize,
    /// Whether its artist and its title are alike enough for one of its editions
    /// to fit.
    pub is_alike: bool,
}

/// The albums that these editions are of, the likeliest to be this one first:
/// those whose names are alike enough to fit, then those with an edition of as
/// many tracks as there are files, then the most alike, and of those alike in
/// all of it the one that the service gave first.
pub fn albums_found(album: &Album, hits: &[SearchHit], limits: Limits<'_>) -> Vec<AlbumFound> {
    let fit = limits.fit;
    let said = Said::new(album, fit);
    let numbered = album.files.iter().filter(|file| !file.hidden).count();
    let mut found: Vec<(AlbumFound, f64, f64)> = Vec::new();
    for hit in hits {
        let mut titles = vec![hit.title.as_str()];
        titles.extend(hit.album_title.as_deref());
        let artist = said.artist_likeness(&hit.artists);
        let name = said.name_likeness(&titles, fit);
        let known = found.iter().position(|(of, ..)| of.album == hit.album);
        let known = known.unwrap_or_else(|| {
            let of = AlbumFound {
                album: hit.album.clone(),
                title: hit.album_title.as_ref().unwrap_or(&hit.title).clone(),
                artist: hit.artist.clone(),
                year: None,
                kinds: hit.kinds.clone(),
                track_counts: Vec::new(),
                editions: 0,
                is_alike: false,
            };
            found.push((of, 0.0, 0.0));
            found.len() - 1
        });
        let Some((of, by_artist, by_name)) = found.get_mut(known) else {
            continue;
        };
        of.editions += 1;
        of.year = of.year.into_iter().chain(hit.year).min();
        of.track_counts.extend(hit.track_count);
        of.is_alike |= artist >= fit.artist && name >= fit.album;
        *by_artist = by_artist.max(artist);
        *by_name = by_name.max(name);
    }
    for (of, ..) in &mut found {
        of.track_counts.sort_unstable();
        of.track_counts.dedup();
    }
    let has_count = |of: &AlbumFound| {
        let mut counts = of.track_counts.iter();
        counts.any(|count| *count == numbered || *count == album.files.len())
    };
    found.sort_by(|(a, a_artist, a_name), (b, b_artist, b_name)| {
        let told = |of: &AlbumFound| Reverse((of.is_alike, has_count(of)));
        let alike = (b_artist + b_name).total_cmp(&(a_artist + a_name));
        told(a).cmp(&told(b)).then(alike)
    });
    found.into_iter().map(|(of, ..)| of).collect()
}
