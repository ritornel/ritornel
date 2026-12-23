//! Reads Discogs's replies about a release and about a master's editions.
//! It uses no network and no clock, so the same reply always reads the
//! same.

use std::fmt;
use std::num::NonZeroU64;
use std::time::Duration;

use ritornel_source::{
    Contributor, Credit, Edition, Error, ExternalId, Pressing, ReleaseCredits, Scope, Track,
    TrackKind,
};
use serde::Deserialize;
use serde::de::DeserializeOwned;

use crate::positions::Positions;
use crate::{ARTIST, MASTER, RELEASE, roles};

/// The version of both readers here. It goes up when either would read the
/// same reply differently.
pub(crate) const READER_VERSION: u32 = 1;

/// The parts of a release that are read. What Discogs always gives is
/// required, so that a reply without it is a failure and never a release
/// without credits.
#[derive(Deserialize)]
struct Release {
    id: NonZeroU64,
    title: String,
    artists: Vec<Artist>,
    extraartists: Vec<ExtraArtist>,
    tracklist: Vec<Line>,
    formats: Vec<Format>,
    country: Option<String>,
    /// 0 when it is not known.
    year: Option<u64>,
    /// 0 or none for a release with no other edition.
    master_id: Option<u64>,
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

/// A track, a heading, or a work whose parts are its `sub_tracks`.
#[derive(Deserialize)]
struct Line {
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
    name: String,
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
    // A track list with no positions at all is all tracks.
    let positioned = lines.iter().any(|line| line.has_position());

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

    let artists: Vec<_> = release.artists.iter().map(Artist::credited).collect();
    let year = release.year.unwrap_or_default().to_string();
    let formats = release.formats.into_iter().map(|format| format.name);
    let master = release.master_id.filter(|id| *id != 0);
    Ok(ReleaseCredits {
        edition: ExternalId::new(RELEASE, release.id.to_string()),
        title: release.title,
        album_artists: artists.clone(),
        artists,
        pressing: Pressing::new(formats, release.country, &year),
        tracks: lines
            .iter()
            .map(|line| Track {
                title: line.title.clone(),
                length: length(&line.duration),
                kind: if positioned && !line.has_position() {
                    TrackKind::Heading
                } else {
                    TrackKind::Ordinary
                },
                recording: None,
            })
            .collect(),
        credits,
        links: master
            .map(|id| ExternalId::new(MASTER, id.to_string()))
            .into_iter()
            .collect(),
        details: ritornel_source::Details::default(),
    })
}

impl Line {
    /// This line, then those of its parts.
    fn collect<'a>(&'a self, lines: &mut Vec<&'a Line>) {
        lines.push(self);
        for part in &self.sub_tracks {
            part.collect(lines);
        }
    }

    fn has_position(&self) -> bool {
        !self.position.trim().is_empty()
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
        let id = (self.id != 0).then(|| ExternalId::new(ARTIST, self.id.to_string()));
        Contributor {
            name: without_number(name).to_owned(),
            ids: id.into_iter().collect(),
        }
    }
}

/// The name without the number that Discogs tells artists of one name apart
/// by, as in `Ada Quill (2)`. It is no part of the name.
fn without_number(name: &str) -> &str {
    let numbered = name.strip_suffix(')').and_then(|name| {
        let (name, number) = name.rsplit_once(" (")?;
        let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
        is_number.then_some(name)
    });
    numbered.unwrap_or(name)
}

/// A length such as `3:36` or `1:02:03`. Discogs has it as free text, and
/// none is given for what is not one.
fn length(text: &str) -> Option<Duration> {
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
            version.released.as_deref().unwrap_or_default(),
        ),
    });
    Ok((page.pagination, editions.collect()))
}

/// Reads a reply, or says only where it went wrong: serde's own message
/// quotes the reply.
fn parse<T: DeserializeOwned>(what: &str, body: &str) -> Result<T, Error> {
    serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(what, format_args!("line {line}, column {column}"))
    })
}

/// A failure to read a reply. `problem` never holds anything the reply says,
/// as the message is logged.
pub(crate) fn unexpected(what: &str, problem: impl fmt::Display) -> Error {
    Error::source(format!(
        "Discogs's {what} reply is not as expected: {problem}"
    ))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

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
            ids: vec![ExternalId::new("discogs:artist", "501")],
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
        assert_eq!(read.links, [ExternalId::new("discogs:master", "70020002")]);
    }

    #[test]
    fn unknown_facts_are_none() {
        let mut bare = reply(&[], &two_sides());
        bare["year"] = json!(0);
        bare["country"] = json!("");
        for no_master in [json!(0), Value::Null] {
            bare["master_id"] = no_master;
            assert_eq!(read(&bare).links, []);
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
            extra(10, "Wren Calloway", "Producer", ""),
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
        assert_eq!(listed(&read(&reply(&[varied], &[])))[0].0, "A. Quill");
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
    fn track_list_without_positions_is_all_tracks() {
        let read = read(&reply(&[], &[track("", "Relay"), track("", "Static")]));
        assert!(read.tracks.iter().all(|of| of.kind == TrackKind::Ordinary));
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
            "/artists",
            "/artists/0/id",
            "/extraartists",
            "/extraartists/0/role",
            "/extraartists/0/tracks",
            "/tracklist",
            "/tracklist/0/position",
            "/tracklist/0/extraartists/0/tracks",
            "/formats",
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
