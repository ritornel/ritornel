//! Reads Discogs's replies about a release, a master's editions and an artist.
//! It uses no network and no clock, so the same reply always reads the
//! same.

use std::fmt;
use std::num::NonZeroU64;
use std::time::Duration;

use ritornel_source::{
    Contributor, Credit, Details, Edition, Error, ExternalId, Label, Picture, Pressing,
    ReleaseCredits, Scope, Track, TrackKind,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::positions::Positions;
use crate::{ARTIST, MASTER, RELEASE, roles};

/// The version of both readers here. It goes up when either would read the
/// same reply differently.
pub(crate) const READER_VERSION: u32 = 7;

/// The artists that stand for nobody in particular.
const PLACEHOLDERS: [u64; 4] = [
    194,     // Various
    355,     // Unknown Artist
    118_760, // No Artist
    151_641, // Traditional
];

/// The parts of a release that are read. Required is what the rest cannot be
/// understood without, which Discogs always gives: which release it is, its
/// title and its track list, and of a credit whose it is, for what and on which
/// tracks. Discogs leaves out a list that would be empty, as it does with
/// `extraartists`, so a reply without another part is a release that has none.
#[derive(Deserialize)]
struct Release {
    id: NonZeroU64,
    title: String,
    #[serde(default)]
    artists: Vec<Artist>,
    #[serde(default)]
    extraartists: Vec<ExtraArtist>,
    tracklist: Vec<Line>,
    #[serde(default)]
    formats: Vec<Format>,
    country: Option<String>,
    /// 0 when it is not known.
    year: Option<u64>,
    /// 0 or none for a release with no other edition.
    master_id: Option<u64>,
    /// Left out for a release without pictures.
    #[serde(default, deserialize_with = "usable")]
    images: Vec<Image>,
    #[serde(default, deserialize_with = "usable")]
    labels: Vec<OnLabel>,
    #[serde(default, deserialize_with = "usable")]
    genres: Vec<String>,
    #[serde(default, deserialize_with = "usable")]
    styles: Vec<String>,
}

/// What of a list can be read. The credits do not need any of it, so a reply is
/// not refused for it.
pub(crate) fn usable<'de, D: Deserializer<'de>, T: DeserializeOwned>(
    from: D,
) -> Result<Vec<T>, D::Error> {
    let list = match Value::deserialize(from)? {
        Value::Array(list) => list,
        _ => Vec::new(),
    };
    let read = list.into_iter().map(serde_json::from_value);
    Ok(read.filter_map(Result::ok).collect())
}

#[derive(Deserialize)]
struct Image {
    /// `primary` or `secondary`.
    #[serde(rename = "type")]
    kind: String,
    /// The full size. Empty in a reply to a request without a token.
    uri: String,
    width: u32,
    height: u32,
}

#[derive(Deserialize)]
struct OnLabel {
    name: String,
    /// `none` for a release without one.
    #[serde(default)]
    catno: String,
}

#[derive(Deserialize)]
struct Artist {
    /// 0 for a name with no page of its own.
    id: u64,
    name: String,
    /// The name as it is printed there, or empty when it is `name`.
    #[serde(default)]
    anv: String,
}

#[derive(Deserialize)]
struct ExtraArtist {
    #[serde(flatten)]
    artist: Artist,
    role: String,
    /// The tracks it is for, or empty for the whole of what it is on.
    tracks: String,
}

/// What Discogs says a line of its track list is.
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum LineKind {
    Track,
    Heading,
    /// The name of a work whose parts are its `sub_tracks`.
    Index,
}

/// A line of the track list.
#[derive(Deserialize)]
struct Line {
    #[serde(rename = "type_")]
    kind: LineKind,
    /// Empty for a line that has none.
    #[serde(default)]
    position: String,
    title: String,
    #[serde(default)]
    duration: String,
    #[serde(default)]
    extraartists: Vec<ExtraArtist>,
    #[serde(default)]
    sub_tracks: Vec<Line>,
}

#[derive(Deserialize)]
struct Format {
    name: Option<String>,
}

/// Reads the reply about one release.
///
/// Each role that somebody is credited with is one credit. One given with
/// tracks, or on a track, is on those lines of the track list alone.
pub fn read_release(body: &str) -> Result<ReleaseCredits, Error> {
    let release: Release = parse("release", body)?;
    let mut lines = Vec::new();
    for line in &release.tracklist {
        line.collect(&mut lines);
    }
    let positions = Positions::new(lines.iter().map(|line| line.position.as_str()));

    let mut credits = Vec::new();
    for extra in &release.extraartists {
        let scope = if extra.tracks.trim().is_empty() {
            Scope::Album
        } else {
            Scope::Tracks(positions.read(&extra.tracks))
        };
        credits.extend(extra.credits(&scope));
    }
    for (place, line) in lines.iter().enumerate() {
        let scope = Scope::Tracks(vec![place]);
        let extras = line.extraartists.iter();
        credits.extend(extras.flat_map(|extra| extra.credits(&scope)));
    }

    let media = release.formats.iter().map(|of| of.name.clone());
    let media = media.collect();
    let artists: Vec<_> = release.artists.iter().map(Artist::credited).collect();
    let year = release.year.and_then(|year| year.try_into().ok());
    let formats = release.formats.into_iter().filter_map(|format| format.name);
    let master = release.master_id.filter(|id| *id != 0);
    Ok(ReleaseCredits {
        edition: ExternalId::new(RELEASE, release.id.to_string()),
        album: master.map(|id| ExternalId::new(MASTER, id.to_string())),
        title: release.title,
        // The reply has neither: the album's title is its master's, and what
        // Discogs says of a version is in the title.
        album_title: None,
        version_notes: Vec::new(),
        disambiguation: None,
        album_artists: artists.clone(),
        artists,
        pressing: Pressing::new(formats, release.country, year),
        tracks: lines
            .iter()
            .map(|line| Track {
                title: line.title.clone(),
                length: length(&line.duration),
                kind: match line.kind {
                    LineKind::Track => TrackKind::Ordinary,
                    LineKind::Heading | LineKind::Index => TrackKind::Heading,
                },
                recording: None,
            })
            .collect(),
        // The reply has the place of a track only as a text to print.
        disc_tracks: Vec::new(),
        credits,
        links: master
            .map(|id| ExternalId::new(MASTER, id.to_string()))
            .into_iter()
            .collect(),
        details: Details {
            media,
            pictures: pictures(release.images),
            labels: release.labels.into_iter().map(OnLabel::read).collect(),
            genres: release.genres,
            styles: release.styles,
            ..Details::default()
        },
    })
}

/// The parts of an artist that are read. Discogs leaves the list out for one
/// without pictures.
#[derive(Deserialize)]
struct ArtistPage {
    id: Option<NonZeroU64>,
    #[serde(default, deserialize_with = "usable")]
    images: Vec<Image>,
}

/// Reads the number that an artist goes by, if the reply says, and their pictures,
/// the main ones first and otherwise in Discogs's order. The number is another than
/// was asked for where the artist was merged into that one.
pub(crate) fn read_artist(body: &str) -> Result<(Option<NonZeroU64>, Vec<Picture>), Error> {
    let artist: ArtistPage = parse("artist", body)?;
    let mut pictures = pictures(artist.images);
    if artist.id.is_none() && pictures.is_empty() {
        return Err(unexpected("artist", "neither an ID nor a picture"));
    }
    pictures.sort_by_key(|picture| !picture.is_primary);
    Ok((artist.id, pictures))
}

/// The pictures that have an address.
fn pictures(images: Vec<Image>) -> Vec<Picture> {
    let images = images.into_iter().filter(|of| !of.uri.is_empty());
    images.map(Image::read).collect()
}

impl Image {
    fn read(self) -> Picture {
        Picture {
            address: self.uri,
            width: self.width,
            height: self.height,
            is_primary: self.kind == "primary",
        }
    }
}

impl OnLabel {
    fn read(self) -> Label {
        Label {
            name: self.name,
            catalogue_number: self.catno,
        }
    }
}

impl Line {
    /// This line, then those of its parts.
    fn collect<'a>(&'a self, lines: &mut Vec<&'a Line>) {
        lines.push(self);
        for part in &self.sub_tracks {
            part.collect(lines);
        }
    }
}

impl ExtraArtist {
    fn credits(&self, scope: &Scope) -> impl Iterator<Item = Credit> {
        roles::read(&self.role).map(|(role, class)| Credit {
            contributor: self.artist.credited(),
            class: class.to_owned(),
            role,
            scope: scope.clone(),
        })
    }
}

impl Artist {
    fn credited(&self) -> Contributor {
        let name = if self.anv.is_empty() {
            &self.name
        } else {
            &self.anv
        };
        let name = without_number(name);
        let own = without_number(&self.name);
        let id = (self.id != 0).then(|| ExternalId::new(ARTIST, self.id.to_string()));
        Contributor {
            name: name.to_owned(),
            own_name: (own != name).then(|| own.to_owned()),
            ids: id.into_iter().collect(),
            placeholder: PLACEHOLDERS.contains(&self.id),
        }
    }
}

/// The name without the number that Discogs tells artists of one name apart
/// by, as in `Ada Quill (2)`. It is no part of the name.
pub(crate) fn without_number(name: &str) -> &str {
    let numbered = name.strip_suffix(')').and_then(|name| {
        let (name, number) = name.rsplit_once(" (")?;
        let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
        is_number.then_some(name)
    });
    numbered.unwrap_or(name)
}

/// A length such as `3:36` or `1:02:03`. Discogs has it as free text, and
/// none is given for what is not one.
pub(crate) fn length(text: &str) -> Option<Duration> {
    let number = |part: &str| {
        let digits = (1..=4).contains(&part.len()) && part.bytes().all(|of| of.is_ascii_digit());
        part.parse::<u64>().ok().filter(|_| digits)
    };
    let mut parts = text.trim().split(':').map(number);
    let first = parts.next()??;
    let rest = parts.collect::<Option<Vec<u64>>>()?;
    let seconds = match rest[..] {
        [seconds] if seconds < 60 => first * 60 + seconds,
        [minutes, seconds] if minutes < 60 && seconds < 60 => (first * 60 + minutes) * 60 + seconds,
        _ => return None,
    };
    (seconds > 0).then(|| Duration::from_secs(seconds))
}

/// One page of a master's editions.
#[derive(Deserialize)]
struct Page {
    pagination: Pagination,
    versions: Vec<Version>,
}

/// Where a page is in its list.
#[derive(Deserialize)]
pub(crate) struct Pagination {
    /// This page, from 1.
    pub(crate) page: usize,
    pub(crate) pages: usize,
    /// The most editions that a page holds.
    pub(crate) per_page: usize,
    /// How many editions all the pages hold.
    pub(crate) items: usize,
}

#[derive(Deserialize)]
struct Version {
    id: NonZeroU64,
    /// What it is on. The `format` beside it holds only what describes that,
    /// such as `LP, Album`.
    #[serde(default)]
    major_formats: Vec<String>,
    country: Option<String>,
    /// A date, or a year, or 0 or empty when it is not known.
    released: Option<String>,
}

/// Reads one page of the reply about a master's editions.
pub(crate) fn read_editions(body: &str) -> Result<(Pagination, Vec<Edition>), Error> {
    let page: Page = parse("versions", body)?;
    let editions = page.versions.into_iter().map(|version| Edition {
        id: ExternalId::new(RELEASE, version.id.to_string()),
        pressing: Pressing::new(
            version.major_formats,
            version.country,
            version.released.as_deref().and_then(Pressing::year_of),
        ),
    });
    Ok((page.pagination, editions.collect()))
}

/// Reads a reply, or says only where it went wrong: serde's own message
/// quotes the reply.
pub(crate) fn parse<T: DeserializeOwned>(what: &str, body: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(what, format_args!("line {line}, column {column}"))
    })
}

/// A failure to read a reply. `problem` never holds anything the reply says,
/// as the message is logged.
pub(crate) fn unexpected(what: &str, problem: impl fmt::Display) -> Error {
    Error::unreadable(format!(
        "Discogs's {what} reply is not as expected: {problem}"
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn artist(id: u64, name: &str, anv: &str) -> Value {
        json!({
            "id": id, "name": name, "anv": anv, "join": "", "role": "", "tracks": "",
            "resource_url": "",
        })
    }

    /// Somebody credited with a role, on these tracks if any are named.
    fn extra(id: u64, name: &str, role: &str, tracks: &str) -> Value {
        let mut extra = artist(id, name, "");
        extra["role"] = json!(role);
        extra["tracks"] = json!(tracks);
        extra
    }

    fn track(position: &str, title: &str) -> Value {
        json!({"position": position, "type_": "track", "title": title, "duration": "3:36"})
    }

    /// The release "Tin Weather" by Moss Arcade.
    fn reply(extras: &[Value], lines: &[Value]) -> Value {
        json!({
            "id": 70010001,
            "title": "Tin Weather",
            "artists": [artist(501, "Moss Arcade (2)", "")],
            "extraartists": extras,
            "tracklist": lines,
            "formats": [
                {"name": "Vinyl", "qty": "2", "descriptions": ["LP", "Album"]},
                {"name": "CD", "qty": "1", "descriptions": ["Album"]},
                {"name": "Vinyl", "qty": "1", "descriptions": ["7\""]},
            ],
            "country": "UK",
            "year": 1987,
            "released": "1987-10-00",
            "master_id": 70020002,
        })
    }

    fn two_sides() -> [Value; 4] {
        [
            track("A1", "Paper Tides"),
            track("A2", "Low Sun"),
            track("B1", "Static"),
            track("B2", "Relay"),
        ]
    }

    fn read(reply: &Value) -> ReleaseCredits {
        read_release(&reply.to_string()).unwrap()
    }

    /// Each credit's name, artist number (0 for none), class, role and scope.
    fn listed(read: &ReleaseCredits) -> Vec<(&str, u64, &str, &str, Scope)> {
        let credits = read.credits.iter().map(|credit| {
            let number = match &credit.contributor.ids[..] {
                [] => 0,
                [id] => {
                    assert_eq!(id.scheme, "discogs:artist");
                    assert_ne!(id.value, "0");
                    id.value.parse().unwrap()
                }
                ids => panic!("{ids:?}"),
            };
            let name = credit.contributor.name.as_str();
            let role = credit.role.name.as_str();
            (
                name,
                number,
                credit.class.as_str(),
                role,
                credit.scope.clone(),
            )
        });
        credits.collect()
    }

    fn on(places: &[usize]) -> Scope {
        Scope::Tracks(places.to_vec())
    }

    #[test]
    fn release_says_what_it_is() {
        let read = read(&reply(&[], &two_sides()));
        let moss_arcade = [Contributor {
            name: "Moss Arcade".to_owned(),
            own_name: None,
            ids: vec![ExternalId::new("discogs:artist", "501")],
            placeholder: false,
        }];
        let edition = ExternalId::new("discogs:release", "70010001");
        assert_eq!(read.edition, edition);
        assert_eq!(read.title, "Tin Weather");
        assert_eq!(read.artists, moss_arcade);
        assert_eq!(read.album_artists, moss_arcade);
        let pressing = Pressing {
            formats: vec!["Vinyl".to_owned(), "CD".to_owned()],
            country: Some("UK".to_owned()),
            year: Some(1987),
        };
        assert_eq!(read.pressing, pressing);
        let master = ExternalId::new("discogs:master", "70020002");
        assert_eq!(read.album.as_ref(), Some(&master));
        assert_eq!(read.links, [master]);
    }

    /// As the service sends it to a request with a token.
    #[test]
    fn details_are_kept_as_the_service_words_them() {
        let image = |kind: &str, at: &str, width: u32| {
            json!({"type": kind, "uri": at, "resource_url": at, "uri150": "https://img.example/s",
                "width": width, "height": 600})
        };
        let label = |name: &str, catno: &str| {
            json!({"id": 801, "name": name, "catno": catno, "entity_type": "1",
                "entity_type_name": "Label", "resource_url": ""})
        };
        let mut release = reply(&[], &two_sides());
        release["images"] = json!([
            image("secondary", "https://img.example/back", 590),
            image("primary", "https://img.example/front", 600),
        ]);
        release["labels"] = json!([label("Fern Depot", "FD 12"), label("Low Tide", "none")]);
        release["genres"] = json!(["Rock", "Folk, World, & Country"]);
        release["styles"] = json!(["Indie Rock"]);
        let details = read(&release).details;
        let picture = |address: &str, width, is_primary| Picture {
            address: address.to_owned(),
            width,
            height: 600,
            is_primary,
        };
        let pictures = [
            picture("https://img.example/back", 590, false),
            picture("https://img.example/front", 600, true),
        ];
        assert_eq!(details.pictures, pictures);
        let labels = details.labels.iter();
        let labels: Vec<_> = labels
            .map(|of| (&*of.name, &*of.catalogue_number))
            .collect();
        assert_eq!(labels, [("Fern Depot", "FD 12"), ("Low Tide", "none")]);
        assert_eq!(details.genres, ["Rock", "Folk, World, & Country"]);
        assert_eq!(details.styles, ["Indie Rock"]);
        // Each line of the formats, also one that is named before or has no
        // name.
        let mut media = ["Vinyl", "CD", "Vinyl"].map(|name| Some(name.to_owned()));
        assert_eq!(details.media, media);
        release["formats"][1]["name"].take();
        media[1] = None;
        assert_eq!(read(&release).details.media, media);
    }

    /// Without a token the addresses of the pictures are empty. A release that
    /// has none of these leaves them out.
    #[test]
    fn details_that_are_missing_or_odd_cost_no_credits() {
        let mut release = reply(&[extra(12, "Odile Farrow", "Written-By", "")], &two_sides());
        let bare = read(&release);
        let details = Details {
            media: bare.details.media.clone(),
            ..Details::default()
        };
        assert_eq!(bare.details, details);
        release["images"] = json!([
            {"type": "primary", "uri": "", "width": 600, "height": 600},
            {"type": "secondary", "uri": "https://img.example/back", "width": null, "height": 1},
        ]);
        release["labels"] = json!([{"catno": "FD 12"}]);
        release["genres"] = Value::Null;
        release["styles"] = json!("Indie Rock");
        assert_eq!(read(&release), bare);
    }

    /// Discogs leaves `extraartists` out of a release that has credits on its
    /// tracks alone.
    #[test]
    fn release_without_credits_of_its_own_has_those_of_its_tracks() {
        let mut lines = two_sides();
        lines[1]["extraartists"] = json!([extra(13, "Bram Ostler", "Vocals", "")]);
        lines[3]["extraartists"] = json!([extra(12, "Odile Farrow", "Written-By", "")]);
        let whole = reply(&[], &lines);
        let mut bare = whole.clone();
        bare.as_object_mut().unwrap().remove("extraartists");
        let read = read(&bare);
        assert_eq!(
            listed(&read),
            [
                ("Bram Ostler", 13, "player", "Vocals", on(&[1])),
                ("Odile Farrow", 12, "writer", "Written-By", on(&[3])),
            ]
        );
        assert_eq!(read, super::read_release(&whole.to_string()).unwrap());
    }

    /// What says only how it was put out or by whom keeps no credit from being
    /// read.
    #[test]
    fn part_that_is_not_needed_may_be_missing() {
        let extras = [extra(10, "Wren Calloway", "Producer", "")];
        let whole = reply(&extras, &two_sides());
        for part in [
            "/artists",
            "/formats",
            "/formats/0/name",
            "/tracklist/0/position",
        ] {
            let mut cut = whole.clone();
            let (parent, field) = part.rsplit_once('/').unwrap();
            let parent = cut.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            parent.remove(field).unwrap();
            let read = read(&cut);
            assert_eq!((read.credits.len(), read.tracks.len()), (1, 4), "{part}");
        }
        let row = json!({"id": 70010001});
        let (_, read) = read_editions(&versions(&[row]).to_string()).unwrap();
        assert_eq!(read[0].pressing, Pressing::default());
    }

    #[test]
    fn unknown_facts_are_none() {
        let mut bare = reply(&[], &two_sides());
        bare["country"] = json!("");
        for no_year in [json!(0), json!(999), json!(19_870), json!(198_700)] {
            bare["year"] = no_year;
            assert_eq!(read(&bare).pressing.year, None);
        }
        for no_master in [json!(0), Value::Null] {
            bare["master_id"] = no_master;
            assert_eq!((read(&bare).links, read(&bare).album), (vec![], None));
        }
        for field in ["year", "country", "master_id"] {
            bare.as_object_mut().unwrap().remove(field);
        }
        let read = read(&bare);
        assert_eq!((read.pressing.year, read.pressing.country), (None, None));
        assert_eq!(read.links, []);
    }

    #[test]
    fn credit_is_on_the_album_or_on_its_tracks() {
        let extras = [
            extra(10, "Wren Calloway", "Producer", " "),
            extra(11, "Ivo Tamsin", "Mixed By", "A2 to B1"),
            extra(12, "Odile Farrow", "Cello", "A1, B2"),
        ];
        let mut lines = two_sides();
        lines[2]["extraartists"] = json!([extra(13, "Bram Ostler", "Vocals", "")]);
        assert_eq!(
            listed(&read(&reply(&extras, &lines))),
            [
                ("Wren Calloway", 10, "producer", "Producer", Scope::Album),
                ("Ivo Tamsin", 11, "mixing", "Mixed By", on(&[1, 2])),
                ("Odile Farrow", 12, "player", "Cello", on(&[0, 3])),
                ("Bram Ostler", 13, "player", "Vocals", on(&[2])),
            ]
        );
    }

    #[test]
    fn credit_on_unreadable_tracks_is_not_on_the_album() {
        let extras = [extra(11, "Ivo Tamsin", "Mixed By", "the last two")];
        let read = read(&reply(&extras, &two_sides()));
        assert_eq!(read.credits[0].scope, on(&[]));
    }

    #[test]
    fn one_person_has_a_credit_for_each_role() {
        let extras = [
            extra(13, "Bram Ostler", "Producer, Guitar [Lead, Slide]", ""),
            extra(13, "Bram Ostler", "Engineer [Mix]", "A1"),
        ];
        let read = read(&reply(&extras, &two_sides()));
        assert_eq!(
            listed(&read),
            [
                ("Bram Ostler", 13, "producer", "Producer", Scope::Album),
                ("Bram Ostler", 13, "player", "Guitar", Scope::Album),
                ("Bram Ostler", 13, "mixing", "Engineer", on(&[0])),
            ]
        );
        assert_eq!(read.credits[1].role.qualifiers[0].name, "Lead, Slide");
    }

    #[test]
    fn people_of_one_name_stay_apart_by_id() {
        let extras = [
            extra(14, "Ada Quill (2)", "Cello", ""),
            extra(15, "Ada Quill (13)", "Cello", ""),
            // A name with no page of its own.
            extra(0, "Ada Quill", "Cello", ""),
        ];
        assert_eq!(
            listed(&read(&reply(&extras, &two_sides()))),
            [14, 15, 0].map(|id| ("Ada Quill", id, "player", "Cello", Scope::Album))
        );
    }

    #[test]
    fn name_is_the_one_printed_here() {
        let mut varied = extra(14, "Ada Quill (2)", "Cello", "");
        varied["anv"] = json!("A. Quill");
        let read = read(&reply(&[varied], &[]));
        assert_eq!(listed(&read)[0].0, "A. Quill");
        let own = read.credits[0].contributor.own_name.as_deref();
        assert_eq!(own, Some("Ada Quill"));
        for (name, printed) in [
            ("Kestrel (2)", "Kestrel"),
            ("Kestrel (2) (3)", "Kestrel (2)"),
            ("Kestrel(2)", "Kestrel(2)"),
            ("Kestrel (Two)", "Kestrel (Two)"),
            ("Kestrel ()", "Kestrel ()"),
        ] {
            assert_eq!(without_number(name), printed);
        }
    }

    #[test]
    fn artist_for_nobody_in_particular_is_told_by_id() {
        let mut varied = extra(151_641, "Traditional", "Written-By", "");
        varied["anv"] = json!("Trad.");
        let extras = [
            varied,
            extra(194, "Various", "Cello", ""),
            extra(355, "Unknown Artist", "Cello", ""),
            extra(118_760, "No Artist", "Cello", ""),
            extra(14, "Traditional", "Cello", ""),
            extra(0, "Unknown Artist", "Cello", ""),
        ];
        let read = read(&reply(&extras, &[]));
        let credits = read.credits.iter();
        let marked: Vec<_> = credits.map(|of| of.contributor.placeholder).collect();
        assert_eq!(marked, [true, true, true, true, false, false]);
    }

    #[test]
    fn headings_and_parts_are_lines_of_the_track_list() {
        let mut heading = track("", "First Disc");
        heading["type_"] = json!("heading");
        heading["duration"] = json!("");
        let mut work = track("", "Harbour Suite");
        work["type_"] = json!("index");
        work["extraartists"] = json!([extra(12, "Odile Farrow", "Composed By", "")]);
        let mut second = track("1-2.2", "Ebb");
        second["extraartists"] = json!([extra(13, "Bram Ostler", "Oboe", "")]);
        work["sub_tracks"] = json!([track("1-2.1", "Flood"), second]);
        let extras = [
            extra(10, "Wren Calloway", "Producer", "1-1 to 1-2"),
            extra(11, "Ivo Tamsin", "Piano", "#3"),
        ];
        let lines = [heading, track("1-1", "Relay"), work, track("2-1", "Static")];
        let read = read(&reply(&extras, &lines));

        let kinds: Vec<_> = read.tracks.iter().map(|of| (&*of.title, of.kind)).collect();
        use TrackKind::{Heading, Ordinary};
        assert_eq!(
            kinds,
            [
                ("First Disc", Heading),
                ("Relay", Ordinary),
                ("Harbour Suite", Heading),
                ("Flood", Ordinary),
                ("Ebb", Ordinary),
                ("Static", Ordinary),
            ]
        );
        assert_eq!(
            listed(&read),
            [
                (
                    "Wren Calloway",
                    10,
                    "producer",
                    "Producer",
                    on(&[1, 2, 3, 4])
                ),
                ("Ivo Tamsin", 11, "player", "Piano", on(&[2])),
                ("Odile Farrow", 12, "writer", "Composed By", on(&[2])),
                ("Bram Ostler", 13, "player", "Oboe", on(&[4])),
            ]
        );
        assert_eq!(read.tracks[1].length, Some(Duration::from_secs(216)));
        assert_eq!(read.tracks[0].length, None);
    }

    #[test]
    fn line_is_what_discogs_says_whatever_its_position() {
        let of_kind = |position: &str, kind: &str| {
            let mut line = track(position, "Relay");
            line["type_"] = json!(kind);
            line
        };
        let lines = [
            of_kind("", "track"),
            of_kind("A1", "track"),
            of_kind("A2", "index"),
            of_kind("A3", "heading"),
        ];
        let read = read(&reply(&[], &lines));
        let kinds: Vec<_> = read.tracks.iter().map(|of| of.kind).collect();
        use TrackKind::{Heading, Ordinary};
        assert_eq!(kinds, [Ordinary, Ordinary, Heading, Heading]);
        // A kind that is not known is not guessed at.
        read_release(&reply(&[], &[of_kind("A1", "medley")]).to_string()).unwrap_err();
    }

    #[test]
    fn length_is_read_or_unknown() {
        for (text, seconds) in [
            ("3:36", 216),
            ("1:02:03", 3_723),
            // Only the first part may be 60 or more.
            ("90:59", 5_459),
            ("9999:59:59", 35_999_999),
        ] {
            assert_eq!(length(text), Some(Duration::from_secs(seconds)), "{text}");
        }
        let long = vec!["9999"; 40].join(":");
        for text in [
            "",
            "0:00",
            "216",
            "3:",
            ":36",
            "+3:36",
            "about 3:36",
            "1:60",
            "1:67",
            "1:60:00",
            "1:02:60",
            "1:2:3:4",
            "1:2:3:4:5:6:7:8:9:10:11:12",
            long.as_str(),
            "99999:00",
        ] {
            assert_eq!(length(text), None, "{text}");
        }
    }

    fn versions(rows: &[Value]) -> Value {
        json!({
            "pagination": {"page": 1, "pages": 1, "per_page": 100, "items": rows.len(), "urls": {}},
            "versions": rows,
        })
    }

    #[test]
    fn editions_say_how_they_were_put_out() {
        let row = |id: u64, formats: &[&str], country: &str, released: Value| {
            json!({
                "id": id, "major_formats": formats, "format": "LP, Album", "country": country,
                "released": released, "title": "Tin Weather",
            })
        };
        let rows = [
            row(70010001, &["Vinyl"], "UK", json!("1987-10-00")),
            row(70010003, &["CD", "Box Set"], "", json!("0")),
            row(70010004, &["CD"], "Japan", Value::Null),
        ];
        let (_, read) = read_editions(&versions(&rows).to_string()).unwrap();
        let edition = |id: &str, formats: &[&str], country: Option<&str>, year| Edition {
            id: ExternalId::new("discogs:release", id),
            pressing: Pressing {
                formats: formats.iter().map(|of| (*of).to_owned()).collect(),
                country: country.map(str::to_owned),
                year,
            },
        };
        assert_eq!(
            read,
            [
                edition("70010001", &["Vinyl"], Some("UK"), Some(1987)),
                edition("70010003", &["CD", "Box Set"], None, None),
                edition("70010004", &["CD"], Some("Japan"), None),
            ]
        );
    }

    #[test]
    fn id_of_zero_is_unexpected() {
        let mut release = reply(&[], &[]);
        release["id"] = json!(0);
        read_release(&release.to_string()).unwrap_err();
        for (id, fine) in [(70010001, true), (0, false)] {
            let row = json!({"id": id, "major_formats": [], "country": "", "released": ""});
            let read = read_editions(&versions(&[row]).to_string());
            assert_eq!(read.is_ok(), fine, "{id}");
        }
    }

    #[test]
    fn unexpected_reply_is_a_failure_that_does_not_quote_it() {
        let mut whole = reply(&[extra(10, "Wren Calloway", "Producer", "")], &two_sides());
        whole["tracklist"][0]["extraartists"] = json!([extra(13, "Bram Ostler", "Oboe", "")]);
        read(&whole);
        let refused = |reply: Value| {
            let why = read_release(&reply.to_string()).unwrap_err().to_string();
            let place = why.strip_prefix("Discogs's release reply is not as expected: ");
            assert!(place.unwrap().starts_with("line 1, column "), "{why}");
            assert!(!why.contains("SENTINEL") && why.len() < 100, "{why}");
        };
        for missing in [
            "/id",
            "/title",
            "/artists/0/id",
            "/extraartists/0/id",
            "/extraartists/0/name",
            "/extraartists/0/role",
            "/extraartists/0/tracks",
            "/tracklist",
            "/tracklist/0/type_",
            "/tracklist/0/title",
            "/tracklist/0/extraartists/0/tracks",
        ] {
            let mut cut = whole.clone();
            let (parent, field) = missing.rsplit_once('/').unwrap();
            let parent = cut.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            parent.remove(field).unwrap();
            refused(cut);
        }
        for wrong in ["/id", "/year", "/extraartists", "/tracklist/0"] {
            let mut quoting = whole.clone();
            *quoting.pointer_mut(wrong).unwrap() = json!("SENTINEL".repeat(10_000));
            refused(quoting);
        }
        for body in ["", "[]", "{}", r#"{"message":"Release not found."}"#] {
            read_release(body).unwrap_err();
            read_editions(body).err().unwrap();
        }
    }
}
