//! What an album is searched for by its names, and which of the albums that are
//! found it may be. See "By name" in docs/internals/identification.md.

use std::cmp::Reverse;

use super::names::{is_placeholder, is_various, key, tidy, without_note};
use super::policy::Limits;
use super::{Album, File, Identifier, Said};
use crate::catalog::pick;
use crate::normalize::artist_spelling;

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
        Self {
            artist: match Said::new(album, limits.fit).artist {
                Artist::Tagged(name) | Artist::Shared(name) => name,
                Artist::Various => "Various Artists".to_owned(),
                Artist::Unknown => String::new(),
            },
            title: title.map_or_else(String::new, |title| without_note(&title).to_owned()),
        }
    }
}

/// The album credit used both to search and to compare releases.
pub(super) enum Artist {
    Tagged(String),
    Shared(String),
    Various,
    Unknown,
}

impl Artist {
    pub(super) fn of(album: &Album, many: bool) -> Self {
        let tagged = album.artists.iter().map(|name| name.trim());
        let tags: Vec<_> = tagged.map(|name| (name, key(name))).collect();
        if tags.iter().any(|(_, form)| is_various(form)) {
            return Self::Various;
        }
        // A compilation may name a label, a DJ or just one track artist.
        // Trust the tag only if most files credit that artist first.
        let mut named = tags.into_iter().filter(|(_, form)| !is_placeholder(form));
        if let Some((first, form)) = named.next()
            && (!many || named.all(|(_, other)| other == form) && leads_most(&form, &album.files))
        {
            return Self::Tagged(first.to_owned());
        }
        match one_artist(&album.files) {
            Some(name) => Self::Shared(name),
            None if many => Self::Various,
            None => Self::Unknown,
        }
    }
}

/// Check whole names before the separators that join multiple artist tags.
/// The album artist's own name may also contain an ampersand.
fn leads_most(form: &str, files: &[File]) -> bool {
    let credits = files.iter().map(|file| artist_spelling(&file.artist));
    let leads = credits.filter(|credit| {
        key(credit) == form
            || credit
                .match_indices(" & ")
                .any(|(at, _)| key(credit.split_at(at).0) == form)
    });
    leads.count() > files.len() / 2
}

/// Keep a shared credit intact. If credits differ, try again without guests.
fn one_artist(files: &[File]) -> Option<String> {
    let names = files.iter().map(|file| file.artist.trim());
    shared_name(names.clone()).or_else(|| {
        let leads: Vec<_> = names.map(artist_spelling).collect();
        shared_name(leads.iter().map(String::as_str))
    })
}

/// Among equivalent names use the most common spelling, breaking ties in
/// playing order.
fn shared_name<'a>(names: impl Iterator<Item = &'a str> + Clone) -> Option<String> {
    let first = key(names.clone().next()?);
    if is_placeholder(&first) || !names.clone().all(|name| key(name) == first) {
        return None;
    }
    pick(names).map(str::to_owned)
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
    /// How many media the search lists.
    pub media: usize,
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
    /// One matching name leaves a possible two-out-of-three suggestion.
    pub shares_name: bool,
    /// A larger set by the same artist could contain this disc.
    pub possible_set: bool,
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
                shares_name: false,
                possible_set: false,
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
        of.possible_set |= hit.media > 1
            && artist >= fit.artist
            && hit.track_count.is_none_or(|tracks| tracks > numbered);
        of.shares_name |= artist >= fit.artist || name >= fit.album;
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
