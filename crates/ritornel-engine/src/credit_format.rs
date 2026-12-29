//! How what a source said about a release is stored: as JSON of the types
//! here, which nothing else uses. The types that a source is read into may
//! change with any release, and what is stored may not. What nothing reads is
//! left out: the recording of a track, how a credit spells a qualifier, and any
//! identifier of somebody after the first. The details of a release are kept
//! ahead of what is to read them, as each release would have to be asked for
//! again otherwise. See "What is stored" in
//! docs/internals/album-credits.md.

use std::time::Duration;

use ritornel_source::{self as source, ReleaseCredits};
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize};

/// The version of the format. **It goes up with any change that alters the bytes
/// below** or what they mean. Every document is then asked for again, and the
/// ones of before are shown until then if [`read`] still takes them.
pub(crate) const FORMAT: u32 = 1;

/// What a document of a release says it is.
const RELEASE: &str = "release";

/// What a document is, which is looked at before anything that it holds.
#[derive(Serialize, Deserialize)]
struct Envelope<T> {
    format: u32,
    kind: String,
    body: T,
}

#[derive(Serialize, Deserialize)]
struct Release {
    edition: Id,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album: Option<Id>,
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    album_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    version_notes: Vec<String>,
    artists: Vec<Person>,
    album_artists: Vec<Person>,
    formats: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    year: Option<u16>,
    tracks: Vec<Track>,
    credits: Vec<Credit>,
    links: Vec<Id>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    barcode: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media: Vec<Option<String>>,
    /// The titles of those media, and how many of the tracks are on each. A document
    /// from before they were kept has neither, and is not asked for again for them:
    /// what reads them does without.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media_titles: Vec<Option<String>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    media_tracks: Vec<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pictures: Vec<Picture>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    labels: Vec<Label>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    genres: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    styles: Vec<String>,
}

#[derive(Serialize, Deserialize)]
struct Picture {
    address: String,
    width: u32,
    height: u32,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    primary: bool,
}

#[derive(Serialize, Deserialize)]
struct Label {
    name: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    catalogue_number: String,
}

#[derive(Serialize, Deserialize)]
struct Id {
    scheme: String,
    value: String,
}

#[derive(Serialize, Deserialize)]
struct Person {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    own_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    id: Option<Id>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    placeholder: bool,
}

#[derive(Serialize, Deserialize)]
struct Track {
    title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    length_ms: Option<u64>,
    kind: Kind,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Ordinary,
    Pregap,
    Data,
    Heading,
}

#[derive(Serialize, Deserialize)]
struct Credit {
    person: Person,
    class: String,
    role: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    qualifiers: Vec<Qualifier>,
    /// Left out for the whole album. Empty when it is not known which.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tracks: Option<Vec<usize>>,
}

#[derive(Serialize, Deserialize)]
struct Qualifier {
    name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    value: Option<String>,
}

/// A release as it is stored.
pub(crate) fn write(release: &ReleaseCredits) -> Option<String> {
    let envelope = Envelope {
        format: FORMAT,
        kind: RELEASE.to_owned(),
        body: Release::from(release),
    };
    serde_json::to_string(&envelope).ok()
}

/// A release from what is stored, or `None` when this version cannot read it. It
/// is then as if it had never been asked for.
pub(crate) fn read(body: &str) -> Option<ReleaseCredits> {
    let of: Envelope<IgnoredAny> = serde_json::from_str(body).ok()?;
    match (of.format, &*of.kind) {
        // Another format is read here by the types that it had.
        (FORMAT, RELEASE) => {
            let release: Envelope<Release> = serde_json::from_str(body).ok()?;
            Some(release.body.into())
        }
        _ => None,
    }
}

/// Read just the release artists in one pass, skipping tracks and other credits.
pub(crate) fn read_artists(body: &str) -> Option<impl Iterator<Item = source::Contributor>> {
    #[derive(Deserialize)]
    struct ReleaseArtists {
        artists: Vec<Person>,
    }
    let release: Envelope<ReleaseArtists> = serde_json::from_str(body).ok()?;
    (release.format == FORMAT && release.kind == RELEASE)
        .then(|| release.body.artists.into_iter().map(Into::into))
}

/// Read just whom a release credits with a part in it, in one pass. Thanks and the like,
/// which a source has no class for, are none.
pub(crate) fn read_people(body: &str) -> impl Iterator<Item = source::ExternalId> {
    #[derive(Deserialize)]
    struct ReleaseCredits {
        credits: Vec<Part>,
    }
    #[derive(Deserialize)]
    struct Part {
        person: Known,
        class: String,
    }
    #[derive(Deserialize)]
    struct Known {
        id: Option<Id>,
    }
    let release = serde_json::from_str::<Envelope<ReleaseCredits>>(body).ok();
    let release = release.filter(|of| of.format == FORMAT && of.kind == RELEASE);
    let credits = release.into_iter().flat_map(|of| of.body.credits);
    let credits = credits.filter(|of| of.class != source::class::OTHER);
    credits.filter_map(|of| of.person.id).map(Into::into)
}

/// Whether [`read`] takes it.
pub(crate) fn is_readable(body: &str) -> bool {
    read(body).is_some()
}

impl From<&source::ExternalId> for Id {
    fn from(of: &source::ExternalId) -> Self {
        Self {
            scheme: of.scheme.clone(),
            value: of.value.clone(),
        }
    }
}

impl From<Id> for source::ExternalId {
    fn from(of: Id) -> Self {
        Self::new(of.scheme, of.value)
    }
}

impl From<&source::Contributor> for Person {
    fn from(of: &source::Contributor) -> Self {
        Self {
            name: of.name.clone(),
            own_name: of.own_name.clone(),
            id: of.ids.first().map(Into::into),
            placeholder: of.placeholder,
        }
    }
}

impl From<Person> for source::Contributor {
    fn from(of: Person) -> Self {
        Self {
            name: of.name,
            own_name: of.own_name,
            ids: of.id.map(Into::into).into_iter().collect(),
            placeholder: of.placeholder,
        }
    }
}

impl From<&source::Track> for Track {
    fn from(of: &source::Track) -> Self {
        let length = of.length.map(|length| length.as_millis());
        Self {
            title: of.title.clone(),
            length_ms: length.and_then(|length| length.try_into().ok()),
            kind: match of.kind {
                source::TrackKind::Ordinary => Kind::Ordinary,
                source::TrackKind::Pregap => Kind::Pregap,
                source::TrackKind::Data => Kind::Data,
                source::TrackKind::Heading => Kind::Heading,
            },
        }
    }
}

impl From<Track> for source::Track {
    fn from(of: Track) -> Self {
        Self {
            title: of.title,
            length: of.length_ms.map(Duration::from_millis),
            kind: match of.kind {
                Kind::Ordinary => source::TrackKind::Ordinary,
                Kind::Pregap => source::TrackKind::Pregap,
                Kind::Data => source::TrackKind::Data,
                Kind::Heading => source::TrackKind::Heading,
            },
            recording: None,
        }
    }
}

impl From<&source::Credit> for Credit {
    fn from(of: &source::Credit) -> Self {
        let qualifiers = of.role.qualifiers.iter().map(|of| Qualifier {
            name: of.name.clone(),
            value: of.value.clone(),
        });
        Self {
            person: (&of.contributor).into(),
            class: of.class.clone(),
            role: of.role.name.clone(),
            qualifiers: qualifiers.collect(),
            tracks: match &of.scope {
                source::Scope::Album => None,
                source::Scope::Tracks(places) => Some(places.clone()),
            },
        }
    }
}

impl From<Credit> for source::Credit {
    fn from(of: Credit) -> Self {
        let qualifiers = of.qualifiers.into_iter().map(|of| source::Qualifier {
            name: of.name,
            credited_as: None,
            value: of.value,
        });
        Self {
            contributor: of.person.into(),
            class: of.class,
            role: source::Role {
                name: of.role,
                qualifiers: qualifiers.collect(),
            },
            scope: of
                .tracks
                .map_or(source::Scope::Album, source::Scope::Tracks),
        }
    }
}

impl From<&source::Picture> for Picture {
    fn from(of: &source::Picture) -> Self {
        Self {
            address: of.address.clone(),
            width: of.width,
            height: of.height,
            primary: of.is_primary,
        }
    }
}

impl From<Picture> for source::Picture {
    fn from(of: Picture) -> Self {
        Self {
            address: of.address,
            width: of.width,
            height: of.height,
            is_primary: of.primary,
        }
    }
}

impl From<&source::Label> for Label {
    fn from(of: &source::Label) -> Self {
        Self {
            name: of.name.clone(),
            catalogue_number: of.catalogue_number.clone(),
        }
    }
}

impl From<Label> for source::Label {
    fn from(of: Label) -> Self {
        Self {
            name: of.name,
            catalogue_number: of.catalogue_number,
        }
    }
}

impl From<&ReleaseCredits> for Release {
    fn from(of: &ReleaseCredits) -> Self {
        let details = &of.details;
        // Both are among the notes here: no more is made of a stored release
        // than whether another is the same album, which takes them alike.
        let notes = of.version_notes.iter().chain(&of.disambiguation);
        Self {
            edition: (&of.edition).into(),
            album: of.album.as_ref().map(Into::into),
            title: of.title.clone(),
            album_title: of.album_title.clone(),
            version_notes: notes.cloned().collect(),
            artists: of.artists.iter().map(Into::into).collect(),
            album_artists: of.album_artists.iter().map(Into::into).collect(),
            formats: of.pressing.formats.clone(),
            country: of.pressing.country.clone(),
            year: of.pressing.year,
            tracks: of.tracks.iter().map(Into::into).collect(),
            credits: of.credits.iter().map(Into::into).collect(),
            links: of.links.iter().map(Into::into).collect(),
            barcode: details.barcode.clone(),
            media: details.media.clone(),
            media_titles: details.media_titles.clone(),
            // Of one medium there is nothing to tell apart.
            media_tracks: of
                .disc_tracks
                .iter()
                .copied()
                .filter(|_| of.disc_tracks.len() > 1)
                .collect(),
            pictures: details.pictures.iter().map(Into::into).collect(),
            labels: details.labels.iter().map(Into::into).collect(),
            genres: details.genres.clone(),
            styles: details.styles.clone(),
        }
    }
}

impl From<Release> for ReleaseCredits {
    fn from(of: Release) -> Self {
        Self {
            edition: of.edition.into(),
            album: of.album.map(Into::into),
            title: of.title,
            album_title: of.album_title,
            version_notes: of.version_notes,
            disambiguation: None,
            artists: of.artists.into_iter().map(Into::into).collect(),
            album_artists: of.album_artists.into_iter().map(Into::into).collect(),
            pressing: source::Pressing::new(of.formats, of.country, of.year),
            tracks: of.tracks.into_iter().map(Into::into).collect(),
            disc_tracks: of.media_tracks,
            credits: of.credits.into_iter().map(Into::into).collect(),
            links: of.links.into_iter().map(Into::into).collect(),
            details: source::Details {
                barcode: of.barcode,
                media: of.media,
                media_titles: of.media_titles,
                pictures: of.pictures.into_iter().map(Into::into).collect(),
                labels: of.labels.into_iter().map(Into::into).collect(),
                genres: of.genres,
                styles: of.styles,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use ritornel_source::{
        Contributor, Details, ExternalId, Pressing, Qualifier, Role, Scope, Track, TrackKind,
    };

    use super::*;

    /// A release with every part that is kept.
    fn whole() -> ReleaseCredits {
        let id = |kind: &str, value: &str| ExternalId::new(format!("tin:{kind}"), value);
        let person = |name: &str, own_name: Option<&str>, ids: &[&str]| Contributor {
            name: name.to_owned(),
            own_name: own_name.map(str::to_owned),
            ids: ids.iter().map(|value| id("artist", value)).collect(),
            placeholder: name == "Trad.",
        };
        let track = |title: &str, length: Option<u64>, kind| Track {
            title: title.to_owned(),
            length: length.map(Duration::from_millis),
            kind,
            recording: None,
        };
        let credit = |contributor, name: &str, qualifiers, scope| source::Credit {
            contributor,
            class: "player".to_owned(),
            role: Role {
                name: name.to_owned(),
                qualifiers,
            },
            scope,
        };
        let lead = Qualifier {
            name: "Lead".to_owned(),
            credited_as: None,
            value: Some("solo".to_owned()),
        };
        let picture = |name: &str, is_primary| source::Picture {
            address: format!("https://img.example/{name}"),
            width: 600,
            height: 590,
            is_primary,
        };
        let label = |name: &str, number: &str| source::Label {
            name: name.to_owned(),
            catalogue_number: number.to_owned(),
        };
        ReleaseCredits {
            edition: id("release", "1"),
            album: Some(id("master", "2")),
            title: "Tin Weather (Live)".to_owned(),
            album_title: Some("Tin Weather".to_owned()),
            version_notes: vec!["Live".to_owned()],
            disambiguation: None,
            artists: vec![person("Moss Arcade", None, &["3"])],
            album_artists: vec![person("The Moss Arcade", None, &["3"])],
            pressing: Pressing::new(["CD".to_owned()], Some("UK".to_owned()), Some(1987)),
            tracks: vec![
                track("Side One", None, TrackKind::Heading),
                track("Low Sun", Some(181_500), TrackKind::Ordinary),
                track("Hidden", None, TrackKind::Pregap),
                track("Film", None, TrackKind::Data),
            ],
            disc_tracks: Vec::new(),
            credits: vec![
                credit(
                    person("A. Quill", Some("Ada Quill"), &["5"]),
                    "Guitar",
                    vec![lead],
                    Scope::Tracks(vec![1, 2]),
                ),
                credit(person("Trad.", None, &[]), "Bells", vec![], Scope::Album),
                credit(
                    person("Tom Reed", None, &[]),
                    "Drums",
                    vec![],
                    Scope::Tracks(vec![]),
                ),
            ],
            links: vec![id("master", "2")],
            details: Details {
                barcode: Some("0600000000017".to_owned()),
                media: vec![Some("CD".to_owned()), None],
                media_titles: Vec::new(),
                pictures: vec![picture("front", true), picture("back", false)],
                labels: vec![label("Fern Depot", "FD 12"), label("Low Tide", "")],
                genres: vec!["Rock".to_owned()],
                styles: vec!["Indie Rock".to_owned()],
            },
        }
    }

    /// The bytes of version 1. Whoever has to change them raises [`FORMAT`], and
    /// decides whether documents of before can still be read.
    const STORED: &str = concat!(
        r#"{"format":1,"kind":"release","#,
        r#""body":{"edition":{"scheme":"tin:release","value":"1"},"#,
        r#""album":{"scheme":"tin:master","value":"2"},"title":"Tin Weather (Live)","#,
        r#""album_title":"Tin Weather","version_notes":["Live"],"#,
        r#""artists":[{"name":"Moss Arcade","id":{"scheme":"tin:artist","value":"3"}}],"#,
        r#""album_artists":[{"name":"The Moss Arcade","#,
        r#""id":{"scheme":"tin:artist","value":"3"}}],"#,
        r#""formats":["CD"],"country":"UK","year":1987,"#,
        r#""tracks":[{"title":"Side One","kind":"heading"},"#,
        r#"{"title":"Low Sun","length_ms":181500,"kind":"ordinary"},"#,
        r#"{"title":"Hidden","kind":"pregap"},{"title":"Film","kind":"data"}],"#,
        r#""credits":[{"person":{"name":"A. Quill","own_name":"Ada Quill","#,
        r#""id":{"scheme":"tin:artist","value":"5"}},"class":"player","role":"Guitar","#,
        r#""qualifiers":[{"name":"Lead","value":"solo"}],"tracks":[1,2]},"#,
        r#"{"person":{"name":"Trad.","placeholder":true},"class":"player","#,
        r#""role":"Bells"},{"person":{"name":"Tom Reed"},"class":"player","#,
        r#""role":"Drums","tracks":[]}],"links":[{"scheme":"tin:master","value":"2"}],"#,
        r#""barcode":"0600000000017","media":["CD",null],"#,
        r#""pictures":[{"address":"https://img.example/front","width":600,"height":590,"#,
        r#""primary":true},"#,
        r#"{"address":"https://img.example/back","width":600,"height":590}],"#,
        r#""labels":[{"name":"Fern Depot","catalogue_number":"FD 12"},{"name":"Low Tide"}],"#,
        r#""genres":["Rock"],"styles":["Indie Rock"]}}"#,
    );

    #[test]
    fn stored_bytes_are_these() {
        assert_eq!(FORMAT, 1);
        assert_eq!(write(&whole()).unwrap(), STORED);
        assert_eq!(read(STORED), Some(whole()));
        assert_eq!(
            read_artists(STORED).unwrap().collect::<Vec<_>>(),
            whole().artists
        );
    }

    /// One that was stored without the details has none.
    #[test]
    fn document_without_details_is_read() {
        let details = STORED.find(r#","barcode""#).unwrap();
        let before = format!("{}}}}}", &STORED[..details]);
        let without = ReleaseCredits {
            details: Details::default(),
            ..whole()
        };
        assert_eq!(read(&before), Some(without.clone()));
        assert_eq!(write(&without).unwrap(), before);
    }

    #[test]
    fn media_are_stored_where_there_are_several() {
        let set = ReleaseCredits {
            disc_tracks: vec![3, 1],
            details: Details {
                media_titles: vec![None, Some("Bonus Disc".to_owned())],
                ..whole().details
            },
            ..whole()
        };
        let stored = write(&set).unwrap();
        let media = r#""media_titles":[null,"Bonus Disc"],"media_tracks":[3,1],"#;
        assert!(stored.contains(media), "{stored}");
        assert_eq!(read(&stored), Some(set));
        let one = ReleaseCredits {
            disc_tracks: vec![4],
            ..whole()
        };
        assert_eq!(write(&one).unwrap(), STORED);
    }

    /// What nothing reads is not stored.
    #[test]
    fn parts_that_nothing_reads_are_left_out() {
        let mut release = whole();
        let another = ExternalId::new("tin:artist", "6");
        release.credits[0].contributor.ids.push(another);
        release.credits[0].role.qualifiers[0].credited_as = Some("first".to_owned());
        release.tracks[1].recording = Some(ExternalId::new("tin:recording", "4"));
        assert_eq!(write(&release).unwrap(), STORED);
    }

    /// As one of the notes, among which it always was.
    #[test]
    fn disambiguation_is_stored_as_a_note() {
        let release = ReleaseCredits {
            disambiguation: Some("demo tape".to_owned()),
            ..whole()
        };
        let stored = write(&release).unwrap();
        assert!(stored.contains(r#""version_notes":["Live","demo tape"],"#));
        let read = read(&stored).unwrap();
        assert_eq!(read.version_notes, ["Live", "demo tape"]);
        assert_eq!(read.disambiguation, None);
    }

    #[test]
    fn little_is_stored_of_a_release_that_says_little() {
        let nothing = Vec::new;
        let bare = ReleaseCredits {
            album: None,
            album_title: None,
            version_notes: Vec::new(),
            artists: nothing(),
            album_artists: nothing(),
            pressing: Pressing::default(),
            tracks: Vec::new(),
            credits: Vec::new(),
            links: Vec::new(),
            details: Details::default(),
            ..whole()
        };
        let stored = write(&bare).unwrap();
        assert!(stored.len() < 250, "{stored}");
        assert_eq!(read(&stored), Some(bare));
    }

    #[test]
    fn other_formats_and_damage_are_not_read() {
        let newer = STORED.replacen("\"format\":1", "\"format\":2", 1);
        let older = STORED.replacen("\"format\":1", "\"format\":0", 1);
        let cut = &STORED[..STORED.len() - 1];
        let unversioned = STORED.replacen("\"format\":1,", "", 1);
        let of_another_kind = STORED.replacen("\"kind\":\"release\"", "\"kind\":\"album\"", 1);
        for body in [
            &newer,
            &older,
            cut,
            &unversioned,
            &of_another_kind,
            "{}",
            "",
        ] {
            assert!(!is_readable(body), "{body}");
            assert!(read_artists(body).is_none(), "{body}");
        }
    }
}
