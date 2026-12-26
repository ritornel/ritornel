//! MusicBrainz as a [`CreditSource`]: one request about a release, and the
//! reader of its reply. [`read_release`] uses no network and no clock, so
//! the same reply always reads the same.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::Duration;

use ritornel_source::{
    BoxFuture, Contributor, Credit, CreditDescription, CreditSource, Description, Details, Error,
    Evidence, ExternalId, Pressing, Priority, Qualifier, ReleaseCredits, Role, Scope, Track,
    TrackKind, class,
};
use serde::{Deserialize, Deserializer};
use serde_json::Value;

use crate::{MAX_REPLY_BYTES, MusicBrainz, is_not_found};

/// What a release lookup asks to be included: its tracks' recordings, its
/// album, and the relationships of each of them and of the works recorded
/// to artists and to addresses elsewhere.
pub const RELEASE_INCLUDES: &str = "artist-credits+recordings+release-groups\
    +url-rels+artist-rels+work-rels\
    +recording-level-rels+work-level-rels+release-group-level-rels";

pub(crate) const RELEASE: &str = "musicbrainz:release";
pub(crate) const RELEASE_GROUP: &str = "musicbrainz:release-group";
const RECORDING: &str = "musicbrainz:recording";
const ARTIST: &str = "musicbrainz:artist";
const DISCOGS_RELEASE: &str = "discogs:release";
const DISCOGS_MASTER: &str = "discogs:master";

const CREDITS: CreditDescription = CreditDescription {
    evidence: Evidence::Recordings,
    supplies: &[DISCOGS_RELEASE, DISCOGS_MASTER],
    // Raised when `read_release` would read the same reply differently in what
    // is stored of it.
    reader_version: 7,
};

/// The class of a type of relationship to an artist, by MusicBrainz's exact
/// name for it. A change here raises the `reader_version` of [`CREDITS`].
fn class_of(kind: &str) -> &'static str {
    match kind {
        "producer" => class::PRODUCER,
        "writer" | "composer" | "lyricist" | "librettist" | "translator" => class::WRITER,
        "instrument" | "vocal" | "performer" | "programming" => class::PLAYER,
        "performing orchestra" | "conductor" | "chorus master" | "concertmaster" => class::PLAYER,
        "arranger" | "instrument arranger" | "vocal arranger" | "orchestrator" => class::PLAYER,
        "engineer" | "recording" | "editor" | "audio" | "sound" => class::RECORDING,
        "field recordist" | "balance" => class::RECORDING,
        "mix" | "remixer" | "mix-DJ" => class::MIXING,
        "mastering" => class::MASTERING,
        "lacquer cut" | "transfer" | "compiler" | "liner notes" => class::PRESSING,
        "photography" | "design" | "design/illustration" | "artwork" => class::ARTWORK,
        "art direction" | "graphic design" | "illustration" => class::ARTWORK,
        "artists and repertoire" | "legal representation" | "booking" => class::BUSINESS,
        "instrument technician" => class::BUSINESS,
        _ => class::OTHER,
    }
}

/// The artists that stand for nobody in particular: the special-purpose
/// artists of MusicBrainz's style guide. A change here raises the
/// `reader_version` of [`CREDITS`].
const PLACEHOLDERS: [&str; 12] = [
    "f731ccc4-e22a-43af-a747-64213329e088", // [anonymous]
    "33cf029c-63b0-41a0-9855-be2a3665fb3b", // [data]
    "314e1c25-dde7-4e4d-b2f4-0a7b9f7c56dc", // [dialogue]
    "eec63d3c-3b81-4ad4-b1e4-7c147d4d2b61", // [no artist]
    "9be7f096-97ec-4615-8957-8d40b5dcbc41", // [traditional]
    "125ec42a-7229-4250-afc5-e057484327fe", // [unknown]
    "89ad4ac3-39f7-470e-963a-56509c546377", // Various Artists
    "7e84f845-ac16-41fe-9ff8-df12eb32af55", // MusicBrainz Test Artist
    "66ea0139-149f-4a0c-8fbf-5ea9ec4a6e49", // [Disney]
    "a0ef7e1d-44ff-4039-9435-7d5fefdeecc9", // [theatre]
    "90068d37-bae7-4292-be4a-704c145bd616", // [church chimes]
    "80a8851f-444c-4539-892b-ad2a49292aa9", // [language instruction]
];

/// The attribute that makes any credit one for business, whatever its type,
/// as an executive producer's is.
const EXECUTIVE: &str = "executive";

/// The most recordings a release may hold for MusicBrainz to give their
/// relationships. Above it, it leaves them all out.
const MOST_RECORDINGS: usize = 500;

/// The parts of the reply that are read. A field that always comes with
/// [`RELEASE_INCLUDES`] is required, so that a reply without it is a
/// failure and never a release without credits.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    id: String,
    title: String,
    /// What tells it from others of its title, or empty.
    disambiguation: String,
    /// Empty for a release that is known to have none.
    #[serde(default, deserialize_with = "text")]
    barcode: Option<String>,
    artist_credit: Vec<ArtistCredit>,
    /// Neither comes for a release that MusicBrainz has no date or place of.
    country: Option<String>,
    date: Option<String>,
    release_group: ReleaseGroup,
    media: Vec<Medium>,
    relations: Vec<Relation>,
}

/// Text, or nothing where there is anything else. It is for what the credits do
/// not need, so that a reply is not refused for it.
fn text<'de, D: Deserializer<'de>>(from: D) -> Result<Option<String>, D::Error> {
    let said = Value::deserialize(from)?;
    Ok(said.as_str().map(str::to_owned))
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseGroup {
    id: String,
    title: String,
    /// Such as `Live` or `Remix`, beside `Album` or `Single`.
    secondary_types: Vec<String>,
    artist_credit: Vec<ArtistCredit>,
    relations: Vec<Relation>,
}

#[derive(Deserialize)]
pub(crate) struct ArtistCredit {
    name: String,
    artist: Artist,
}

#[derive(Deserialize)]
pub(crate) struct Artist {
    id: String,
    name: String,
}

/// A disc. MusicBrainz gives the track hidden before the first, and the
/// data tracks after the last, apart from the others, and leaves a list out
/// when it is empty.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) struct Medium {
    #[serde(default, deserialize_with = "text")]
    pub(crate) format: Option<String>,
    /// How many `tracks` there are, without the hidden and data ones.
    track_count: usize,
    pregap: Option<ReleaseTrack>,
    #[serde(default)]
    tracks: Vec<ReleaseTrack>,
    #[serde(default)]
    data_tracks: Vec<ReleaseTrack>,
}

#[derive(Deserialize)]
struct ReleaseTrack {
    title: String,
    /// In milliseconds.
    length: Option<u64>,
    recording: Recording,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
    /// Left out of a release of more than [`MOST_RECORDINGS`].
    relations: Option<Vec<Relation>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Relation {
    #[serde(rename = "type")]
    kind: String,
    attributes: Vec<String>,
    /// How an attribute is credited here, by the attribute's name.
    #[serde(default)]
    attribute_credits: BTreeMap<String, String>,
    /// The text given with an attribute, by the attribute's name.
    #[serde(default)]
    attribute_values: BTreeMap<String, String>,
    /// How the artist is credited here, or empty when by their own name.
    #[serde(default)]
    target_credit: String,
    #[serde(flatten)]
    target: Target,
}

/// What a relationship is to.
#[derive(Deserialize)]
#[serde(tag = "target-type", rename_all = "kebab-case")]
enum Target {
    Artist {
        artist: Artist,
    },
    Work {
        work: Work,
    },
    Url {
        url: Address,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Work {
    id: String,
    /// Only a recording's works come with theirs.
    relations: Option<Vec<Relation>>,
}

#[derive(Deserialize)]
struct Address {
    resource: String,
}

/// Reads the reply to a release lookup with [`RELEASE_INCLUDES`].
///
/// Each relationship to an artist is one credit. One on a recording, or on
/// a work it performs, is on the tracks that hold it, and is read once
/// however many do.
pub fn read_release(body: &str) -> Result<ReleaseCredits, Error> {
    // Only where it went wrong: serde's own message quotes the reply.
    let release: Release = serde_json::from_str(body).map_err(|error| {
        let (line, column) = (error.line(), error.column());
        unexpected(format_args!("line {line}, column {column}"))
    })?;
    if !release.media.iter().all(Medium::is_whole) {
        return Err(unexpected("a disc without all its tracks"));
    }
    let tracks: Vec<_> = release.media.iter().flat_map(Medium::tracks).collect();

    let mut recordings = OnTracks::new();
    for (place, (_, track)) in tracks.iter().enumerate() {
        let recording = &track.recording;
        let Some(relations) = &recording.relations else {
            return Err(without_relations(&tracks));
        };
        let (_, places) = recordings
            .entry(&recording.id)
            .or_insert((relations, BTreeSet::new()));
        places.insert(place);
    }

    let mut works = OnTracks::new();
    for (relations, places) in recordings.values() {
        for relation in relations.iter().filter(|of| of.kind == "performance") {
            let Target::Work { work } = &relation.target else {
                continue;
            };
            let Some(relations) = &work.relations else {
                return Err(unexpected("a work without relations"));
            };
            let (_, on) = works
                .entry(&work.id)
                .or_insert((relations, BTreeSet::new()));
            on.extend(places);
        }
    }

    let mut credits = Vec::new();
    credits.extend(credits_in(&release.relations, &Scope::Album));
    for (relations, places) in recordings.values().chain(works.values()) {
        let scope = Scope::Tracks(places.iter().copied().collect());
        credits.extend(credits_in(relations, &scope));
    }

    let group = &release.release_group;
    let mut links = Vec::new();
    for relation in release.relations.iter().chain(&group.relations) {
        if let Target::Url { url } = &relation.target
            && relation.kind == "discogs"
            && let Some(link) = discogs_id(&url.resource)
            && !links.contains(&link)
        {
            links.push(link);
        }
    }

    let known = |scheme, id: &str| {
        identity(scheme, id).ok_or_else(|| unexpected("an ID that is none of MusicBrainz's"))
    };
    Ok(ReleaseCredits {
        edition: known(RELEASE, &release.id)?,
        album: Some(known(RELEASE_GROUP, &group.id)?),
        album_title: Some(&group.title)
            .filter(|title| **title != release.title)
            .cloned(),
        version_notes: group.secondary_types.clone(),
        disambiguation: Some(release.disambiguation).filter(|note| !note.is_empty()),
        title: release.title,
        artists: contributors(&release.artist_credit),
        album_artists: contributors(&group.artist_credit),
        pressing: Pressing::new(
            release.media.iter().filter_map(|of| of.format.clone()),
            release.country,
            release.date.as_deref().and_then(Pressing::year_of),
        ),
        tracks: tracks.iter().map(|(kind, of)| of.read(*kind)).collect(),
        disc_tracks: release.media.iter().map(|of| of.tracks().count()).collect(),
        credits,
        links,
        details: Details {
            barcode: release.barcode.filter(|barcode| !barcode.is_empty()),
            media: release.media.iter().map(|of| of.format.clone()).collect(),
            // The reply has no pictures, and labels and genres are not asked for.
            ..Details::default()
        },
    })
}

/// A failure to read the reply. `what` says where, and never holds anything
/// the reply says, as the message is logged.
fn unexpected(what: impl fmt::Display) -> Error {
    Error::unreadable(format!(
        "MusicBrainz's release reply is not as expected: {what}"
    ))
}

/// Why a recording among these tracks came without its relationships.
fn without_relations(tracks: &[(TrackKind, &ReleaseTrack)]) -> Error {
    let recordings: BTreeSet<&str> = tracks
        .iter()
        .map(|(_, track)| track.recording.id.as_str())
        .collect();
    if recordings.len() > MOST_RECORDINGS {
        return Error::unreadable(format!(
            "MusicBrainz gives no recording credits for a release of more than \
             {MOST_RECORDINGS} recordings"
        ));
    }
    unexpected("a recording without relations")
}

/// The relationships of each recording or work, by its ID, and the places
/// of the tracks that hold it.
type OnTracks<'a> = BTreeMap<&'a str, (&'a Vec<Relation>, BTreeSet<usize>)>;

/// The credits among these relationships, all with this scope.
fn credits_in(relations: &[Relation], scope: &Scope) -> impl Iterator<Item = Credit> {
    relations.iter().filter_map(|relation| {
        let Target::Artist { artist } = &relation.target else {
            return None;
        };
        Some(Credit {
            contributor: artist.credited(&relation.target_credit),
            class: relation.class().to_owned(),
            role: relation.role(),
            scope: scope.clone(),
        })
    })
}

pub(crate) fn contributors(credited: &[ArtistCredit]) -> Vec<Contributor> {
    let contributors = credited.iter().map(|of| of.artist.credited(&of.name));
    contributors.collect()
}

/// The release or master at a Discogs address: `/release/1234`, with or
/// without a language before it and a title after it, as in
/// `/pt_BR/master/1234-Low-Sun`, and with or without a slash at the end.
fn discogs_id(address: &str) -> Option<ExternalId> {
    let address = url::Url::parse(address).ok()?;
    let at_discogs = matches!(address.scheme(), "http" | "https")
        && matches!(address.host_str(), Some("www.discogs.com" | "discogs.com"));
    if !at_discogs {
        return None;
    }
    let mut segments: Vec<&str> = address.path_segments()?.collect();
    if segments.last() == Some(&"") {
        segments.pop();
    }
    let (kind, page) = match segments[..] {
        [kind, page] => (kind, page),
        [language, kind, page] if is_language(language) => (kind, page),
        _ => return None,
    };
    let scheme = match kind {
        "release" => DISCOGS_RELEASE,
        "master" => DISCOGS_MASTER,
        _ => return None,
    };
    let (number, _) = page.split_once('-').unwrap_or((page, ""));
    // As a request for it takes one.
    let is_number = !number.starts_with('0')
        && (1..=19).contains(&number.len())
        && number.bytes().all(|byte| byte.is_ascii_digit());
    is_number.then(|| ExternalId::new(scheme, number))
}

/// Whether text is a language as Discogs writes one: `de` or `pt_BR`.
fn is_language(text: &str) -> bool {
    match text.as_bytes() {
        [a, b] => a.is_ascii_lowercase() && b.is_ascii_lowercase(),
        [a, b, b'_', c, d] => {
            a.is_ascii_lowercase()
                && b.is_ascii_lowercase()
                && c.is_ascii_uppercase()
                && d.is_ascii_uppercase()
        }
        _ => false,
    }
}

impl Medium {
    /// Whether it came with all its tracks.
    pub(crate) fn is_whole(&self) -> bool {
        self.track_count == self.tracks.len()
    }

    /// What its tracks say, in order.
    pub(crate) fn read(&self) -> Vec<Track> {
        self.tracks()
            .map(|(kind, track)| track.read(kind))
            .collect()
    }

    /// Its tracks in order.
    fn tracks(&self) -> impl Iterator<Item = (TrackKind, &ReleaseTrack)> {
        let of_kind = |kind| move |track| (kind, track);
        let pregap = self.pregap.iter().map(of_kind(TrackKind::Pregap));
        pregap
            .chain(self.tracks.iter().map(of_kind(TrackKind::Ordinary)))
            .chain(self.data_tracks.iter().map(of_kind(TrackKind::Data)))
    }
}

impl ReleaseTrack {
    fn read(&self, kind: TrackKind) -> Track {
        Track {
            title: self.title.clone(),
            length: self.length.map(Duration::from_millis),
            kind,
            recording: Some(ExternalId::new(RECORDING, &self.recording.id)),
        }
    }
}

impl Artist {
    /// This artist as they are credited, or by their own name.
    pub(crate) fn credited(&self, credited_as: &str) -> Contributor {
        let name = if credited_as.is_empty() {
            &self.name
        } else {
            credited_as
        };
        Contributor {
            name: name.to_owned(),
            own_name: Some(&self.name).filter(|own| *own != name).cloned(),
            ids: vec![ExternalId::new(ARTIST, &self.id)],
            placeholder: PLACEHOLDERS.contains(&self.id.as_str()),
        }
    }
}

impl Relation {
    fn class(&self) -> &'static str {
        if self.attributes.iter().any(|name| name == EXECUTIVE) {
            return class::BUSINESS;
        }
        class_of(&self.kind)
    }

    /// The type, qualified by its attributes.
    fn role(&self) -> Role {
        let qualifiers = self.attributes.iter().map(|name| Qualifier {
            name: name.clone(),
            credited_as: self
                .attribute_credits
                .get(name)
                .filter(|credited_as| !credited_as.is_empty() && *credited_as != name)
                .cloned(),
            value: self
                .attribute_values
                .get(name)
                .filter(|value| !value.is_empty())
                .cloned(),
        });
        Role {
            name: self.kind.clone(),
            qualifiers: qualifiers.collect(),
        }
    }
}

/// Whether text is a MusicBrainz ID: a UUID in its usual form.
fn is_mbid(text: &str) -> bool {
    text.len() == 36
        && text.bytes().enumerate().all(|(at, byte)| match at {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// What goes by this ID in a reply, in lower case, as MusicBrainz takes either.
/// `None` for text that is no MusicBrainz ID.
pub(crate) fn identity(scheme: &str, id: &str) -> Option<ExternalId> {
    is_mbid(id).then(|| ExternalId::new(scheme, id.to_ascii_lowercase()))
}

/// Over the client and the limiter that disc lookups use, so stopping
/// either stops both.
impl CreditSource for MusicBrainz {
    fn description(&self) -> &Description {
        &self.description
    }

    fn credit_description(&self) -> &'static CreditDescription {
        &CREDITS
    }

    fn takes(&self, release: &ExternalId) -> bool {
        takes(release)
    }

    fn page(&self, release: &ExternalId) -> Option<String> {
        page(release)
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        Box::pin(self.ask_release(release, priority))
    }

    fn stop(&self) {
        self.client.stop();
    }
}

/// Whether this is the ID of a release at MusicBrainz.
pub fn takes(release: &ExternalId) -> bool {
    release.scheme == RELEASE && is_mbid(&release.value)
}

/// The page about a release at MusicBrainz itself, whichever server is asked.
pub fn page(release: &ExternalId) -> Option<String> {
    let is_release = release.scheme == RELEASE;
    is_release.then(|| format!("https://musicbrainz.org/release/{}", release.value))
}

impl MusicBrainz {
    async fn ask_release(
        &self,
        release: &ExternalId,
        priority: Priority,
    ) -> Result<Option<ReleaseCredits>, Error> {
        if !self.takes(release) {
            return Err(Error::source(
                "MusicBrainz is asked for credits only by a release ID",
            ));
        }
        let path = format!("release/{}?inc={RELEASE_INCLUDES}&fmt=json", release.value);
        let mut lookup = self.client.join(priority);
        let reply = lookup.get(&path, MAX_REPLY_BYTES).await?;
        drop(lookup);
        if is_not_found(&reply)? {
            return Ok(None);
        }
        tokio::task::spawn_blocking(move || read_release(&reply.body))
            .await
            .map_err(|_| Error::source("MusicBrainz reply task stopped"))?
            .map(Some)
    }
}

#[cfg(test)]
mod tests {
    use std::slice;
    use std::sync::Arc;

    use ritornel_source::fake::until;
    use serde_json::json;

    use super::*;
    use crate::fake::FakeMusicBrainz;

    /// An invented ID: this number, in the form of a MusicBrainz ID.
    fn mbid(number: u32) -> String {
        format!("{number:08}-0000-4000-8000-000000000000")
    }

    /// A relationship to the artist with this number.
    fn by(kind: &str, attributes: &[&str], number: u32, name: &str) -> Value {
        json!({
            "type": kind,
            "target-type": "artist",
            "direction": "backward",
            "attributes": attributes,
            "attribute-credits": {},
            "attribute-values": {},
            "target-credit": "",
            "artist": {"id": mbid(number), "name": name, "sort-name": name},
        })
    }

    fn to_work(kind: &str, number: u32, relations: &[Value]) -> Value {
        json!({
            "type": kind,
            "target-type": "work",
            "attributes": [],
            "work": {"id": mbid(number), "title": "Low Sun", "relations": relations},
        })
    }

    fn to_address(kind: &str, resource: &str) -> Value {
        json!({
            "type": kind,
            "target-type": "url",
            "attributes": [],
            "url": {"id": mbid(900), "resource": resource},
        })
    }

    fn track(title: &str, recording: u32, relations: &[Value]) -> Value {
        json!({
            "title": title,
            "length": 181_000,
            "recording": {"id": mbid(recording), "title": title, "relations": relations},
        })
    }

    fn artist_credit(number: u32, name: &str, credited_as: &str) -> Value {
        json!([{"name": credited_as, "artist": {"id": mbid(number), "name": name}}])
    }

    /// The release "Tin Weather (Live)" by Moss Arcade, of an album by The
    /// Moss Arcade.
    fn reply(of_release: &[Value], of_group: &[Value], tracks: &[Value]) -> Value {
        json!({
            "id": mbid(1),
            "title": "Tin Weather (Live)",
            "disambiguation": "",
            "artist-credit": artist_credit(3, "The Moss Arcade", "Moss Arcade"),
            "relations": of_release,
            "release-group": {
                "id": mbid(2),
                "title": "Tin Weather",
                "secondary-types": [],
                "relations": of_group,
                "artist-credit": artist_credit(3, "The Moss Arcade", ""),
            },
            "media": [{"position": 1, "track-count": tracks.len(), "tracks": tracks}],
        })
    }

    fn read(reply: &Value) -> ReleaseCredits {
        read_release(&reply.to_string()).unwrap()
    }

    fn moss_arcade(name: &str) -> Contributor {
        Contributor {
            name: name.to_owned(),
            own_name: (name != "The Moss Arcade").then(|| "The Moss Arcade".to_owned()),
            ids: vec![ExternalId::new("musicbrainz:artist", mbid(3))],
            placeholder: false,
        }
    }

    fn why(reply: &Value) -> String {
        let failed = read_release(&reply.to_string()).unwrap_err();
        assert_eq!(failed.retry_after(), None);
        failed.to_string()
    }

    /// Each credit's name, artist number, class, role and scope.
    fn listed(read: &ReleaseCredits) -> Vec<(&str, u32, &str, &str, Scope)> {
        let credits = read.credits.iter().map(|credit| {
            let [id] = &credit.contributor.ids[..] else {
                panic!("not one ID: {credit:?}");
            };
            assert_eq!(id.scheme, "musicbrainz:artist");
            (
                credit.contributor.name.as_str(),
                id.value[..8].parse().unwrap(),
                credit.class.as_str(),
                credit.role.name.as_str(),
                credit.scope.clone(),
            )
        });
        credits.collect()
    }

    fn on(places: &[usize]) -> Scope {
        Scope::Tracks(places.to_vec())
    }

    #[test]
    fn credits_come_from_the_album_its_recordings_and_their_works() {
        let song = to_work(
            "performance",
            30,
            &[by("composer", &[], 12, "Odile Farrow")],
        );
        let read = read(&reply(
            &[by("producer", &[], 10, "Wren Calloway")],
            &[],
            &[
                track("Paper Tides", 20, &[]),
                track("Low Sun", 21, &[by("mix", &[], 11, "Ivo Tamsin"), song]),
            ],
        ));
        assert_eq!(
            listed(&read),
            [
                ("Wren Calloway", 10, "producer", "producer", Scope::Album),
                ("Ivo Tamsin", 11, "mixing", "mix", on(&[1])),
                ("Odile Farrow", 12, "writer", "composer", on(&[1])),
            ]
        );
    }

    #[test]
    fn release_is_told_from_its_album() {
        let mut other = reply(&[], &[], &[]);
        let read_here = read(&other);
        assert_eq!(read_here.title, "Tin Weather (Live)");
        assert_eq!(read_here.artists, [moss_arcade("Moss Arcade")]);
        assert_eq!(read_here.album_artists, [moss_arcade("The Moss Arcade")]);

        other["title"] = json!("Tin Weather (Demos)");
        assert_ne!(read(&other), read_here);
        let mut other = reply(&[], &[], &[]);
        other["artist-credit"] = artist_credit(4, "Glass Orchard", "Glass Orchard");
        let read_other = read(&other);
        assert_eq!(read_other.artists[0].ids[0].value, mbid(4));
        assert_eq!(read_other.album_artists, read_here.album_artists);
    }

    /// One whose format is not stated is there too, so the release is not taken
    /// for one of cassettes alone.
    #[test]
    fn each_medium_is_kept_with_its_format() {
        let mut two = reply(&[], &[], &[]);
        two["media"] = json!([
            {"position": 1, "track-count": 0, "format": "Cassette"},
            {"position": 2, "track-count": 0, "format": null},
            {"position": 3, "track-count": 0, "format": "Cassette"},
        ]);
        let cassette = || Some("Cassette".to_owned());
        assert_eq!(read(&two).details.media, [cassette(), None, cassette()]);
        // As the replies of other tests have it.
        assert_eq!(read(&reply(&[], &[], &[])).details.media, [None]);
    }

    #[test]
    fn barcode_is_kept_when_there_is_one() {
        let mut release = reply(&[], &[], &[]);
        assert_eq!(read(&release).details.barcode, None);
        for (barcode, kept) in [
            (json!("0600000000017"), Some("0600000000017")),
            (json!(""), None),
            (Value::Null, None),
        ] {
            release["barcode"] = barcode;
            assert_eq!(read(&release).details.barcode.as_deref(), kept);
        }
    }

    #[test]
    fn details_in_another_shape_cost_no_credits() {
        let credits = [by("producer", &[], 10, "Wren Calloway")];
        let mut release = reply(&credits, &[], &[track("Low Sun", 21, &[])]);
        let without = read(&release);
        assert_eq!(without.credits.len(), 1);
        for odd in [
            json!(600_000_000_017_u64),
            json!({}),
            json!([]),
            json!(true),
        ] {
            release["barcode"] = odd.clone();
            release["media"][0]["format"] = odd;
            assert_eq!(read(&release), without);
        }
        release["barcode"] = json!("");
        assert_eq!(read(&release), without);
    }

    #[test]
    fn artist_for_nobody_in_particular_is_told_by_id() {
        let mut traditional = by("composer", &[], 4, "[traditional]");
        traditional["artist"]["id"] = json!("9be7f096-97ec-4615-8957-8d40b5dcbc41");
        traditional["target-credit"] = json!("Trad.");
        let namesake = by("composer", &[], 5, "[traditional]");
        let mut various = reply(&[traditional, namesake], &[], &[]);
        various["artist-credit"][0]["artist"]["id"] = json!("89ad4ac3-39f7-470e-963a-56509c546377");
        let read = read(&various);
        let credits = read.credits.iter();
        let marked: Vec<_> = credits.map(|of| of.contributor.placeholder).collect();
        assert_eq!(marked, [true, false]);
        assert!(read.artists[0].placeholder && !read.album_artists[0].placeholder);
    }

    #[test]
    fn version_is_noted_beside_the_titles() {
        let mut noted = reply(&[], &[], &[]);
        let plain = read(&noted);
        assert_eq!(plain.album_title.as_deref(), Some("Tin Weather"));
        let album = ExternalId::new("musicbrainz:release-group", mbid(2));
        assert_eq!(plain.album, Some(album));
        assert_eq!(plain.version_notes, [""; 0]);
        assert_eq!(plain.disambiguation, None);
        noted["disambiguation"] = json!("rough mixes");
        noted["release-group"]["secondary-types"] = json!(["Live", "Remix"]);
        noted["release-group"]["title"] = noted["title"].clone();
        let read = read(&noted);
        assert_eq!(read.album_title, None);
        assert_eq!(read.version_notes, ["Live", "Remix"]);
        assert_eq!(read.disambiguation.as_deref(), Some("rough mixes"));
    }

    #[test]
    fn pressing_is_its_formats_country_and_year() {
        let mut put_out = reply(&[], &[], &[]);
        assert_eq!(read(&put_out).pressing, Pressing::default());
        put_out["country"] = json!("GB");
        put_out["date"] = json!("1987-10");
        put_out["media"] = json!([
            {"position": 1, "track-count": 0, "format": "CD"},
            {"position": 2, "track-count": 0, "format": "CD"},
            {"position": 3, "track-count": 0, "format": "12\" Vinyl"},
            {"position": 4, "track-count": 0, "format": null},
        ]);
        let pressing = Pressing {
            formats: vec!["CD".to_owned(), "12\" Vinyl".to_owned()],
            country: Some("GB".to_owned()),
            year: Some(1987),
        };
        assert_eq!(read(&put_out).pressing, pressing);
        put_out["date"] = json!("");
        assert_eq!(read(&put_out).pressing.year, None);
    }

    #[test]
    fn work_is_followed_only_from_its_performance() {
        let written = [by("composer", &[], 12, "Odile Farrow")];
        let quoted = to_work("quotation", 30, &written);
        let read = read(&reply(&[], &[], &[track("Low Sun", 21, &[quoted])]));
        assert_eq!(read.credits, []);
    }

    #[test]
    fn work_and_recording_on_several_tracks_are_each_read_once() {
        let song = to_work(
            "performance",
            30,
            &[by("lyricist", &[], 12, "Odile Farrow")],
        );
        let played = by("performer", &[], 13, "Bram Ostler");
        let first = track("Low Sun", 21, &[song.clone(), played.clone()]);
        let read = read(&reply(
            &[],
            &[],
            &[first.clone(), track("Low Sun (Demo)", 22, &[song]), first],
        ));
        assert_eq!(
            listed(&read),
            [
                ("Bram Ostler", 13, "player", "performer", on(&[0, 2])),
                ("Odile Farrow", 12, "writer", "lyricist", on(&[0, 1, 2])),
            ]
        );
    }

    #[test]
    fn places_run_across_discs_with_hidden_and_data_tracks() {
        let solo = by("vocal", &["lead vocals"], 13, "Bram Ostler");
        let mut two_discs = reply(&[], &[], &[track("Paper Tides", 20, &[])]);
        two_discs["media"][0]["pregap"] = track("Static", 19, &[]);
        let mut film = track("Film", 24, &[]);
        film["length"] = Value::Null;
        two_discs["media"][0]["data-tracks"] = json!([film]);
        let second = json!({
            "position": 2,
            "track-count": 1,
            "tracks": [track("Low Sun", 21, &[solo])],
        });
        two_discs["media"].as_array_mut().unwrap().push(second);
        let read = read(&two_discs);
        let tracks = [
            ("Static", Some(181), TrackKind::Pregap, 19),
            ("Paper Tides", Some(181), TrackKind::Ordinary, 20),
            ("Film", None, TrackKind::Data, 24),
            ("Low Sun", Some(181), TrackKind::Ordinary, 21),
        ]
        .map(|(title, seconds, kind, recording)| Track {
            title: title.to_owned(),
            length: seconds.map(Duration::from_secs),
            kind,
            recording: Some(ExternalId::new("musicbrainz:recording", mbid(recording))),
        });
        assert_eq!(read.tracks, tracks);
        assert_eq!(read.credits[0].scope, on(&[3]));
    }

    #[test]
    fn one_person_keeps_every_instrument_and_role() {
        let read = read(&reply(
            &[by("engineer", &["assistant"], 13, "Bram Ostler")],
            &[],
            &[track(
                "Low Sun",
                21,
                &[
                    by("instrument", &["guitar", "additional"], 13, "Bram Ostler"),
                    by("instrument", &["cello"], 13, "Bram Ostler"),
                    by("vocal", &["background vocals"], 13, "Bram Ostler"),
                ],
            )],
        ));
        let found: Vec<_> = read
            .credits
            .iter()
            .map(|Credit { class, role, .. }| {
                let qualifiers = role.qualifiers.iter().map(|of| of.name.as_str());
                (class.as_str(), role.name.as_str(), qualifiers.collect())
            })
            .collect();
        let expected: [(&str, &str, Vec<&str>); 4] = [
            ("recording", "engineer", vec!["assistant"]),
            ("player", "instrument", vec!["guitar", "additional"]),
            ("player", "instrument", vec!["cello"]),
            ("player", "vocal", vec!["background vocals"]),
        ];
        assert_eq!(found, expected);
    }

    #[test]
    fn qualifiers_keep_their_credited_spelling_and_text() {
        let named = ["violin", "solo", "task", "guest"];
        let mut played = by("instrument", &named, 13, "Bram Ostler");
        played["attribute-credits"] =
            json!({"violin": "second violin", "solo": "solo", "guest": ""});
        played["attribute-values"] = json!({"task": "tape loops, bells", "guest": ""});
        let qualifier = |name: &str, credited_as: Option<&str>, value: Option<&str>| Qualifier {
            name: name.to_owned(),
            credited_as: credited_as.map(str::to_owned),
            value: value.map(str::to_owned),
        };
        assert_eq!(
            read(&reply(&[played], &[], &[])).credits[0].role,
            Role {
                name: "instrument".to_owned(),
                qualifiers: vec![
                    qualifier("violin", Some("second violin"), None),
                    qualifier("solo", None, None),
                    qualifier("task", None, Some("tape loops, bells")),
                    qualifier("guest", None, None),
                ],
            }
        );
    }

    #[test]
    fn people_of_one_name_stay_apart_by_id() {
        let read = read(&reply(
            &[
                by("producer", &[], 14, "Ada Quill"),
                by("producer", &[], 15, "Ada Quill"),
            ],
            &[],
            &[],
        ));
        assert_eq!(
            listed(&read),
            [
                ("Ada Quill", 14, "producer", "producer", Scope::Album),
                ("Ada Quill", 15, "producer", "producer", Scope::Album),
            ]
        );
    }

    #[test]
    fn name_is_the_one_credited_here() {
        let mut credited = by("producer", &[], 14, "Ada Quill");
        credited["target-credit"] = json!("A. Quill");
        let read = read(&reply(&[credited], &[], &[]));
        assert_eq!(listed(&read)[0].0, "A. Quill");
    }

    #[test]
    fn unknown_type_is_kept_as_other() {
        let unknown = by("weather consultant", &["guest"], 16, "Pim Hollis");
        let read = read(&reply(&[unknown], &[], &[]));
        assert_eq!(
            listed(&read),
            [(
                "Pim Hollis",
                16,
                "other",
                "weather consultant",
                Scope::Album
            )]
        );
        assert_eq!(read.credits[0].role.qualifiers[0].name, "guest");
    }

    #[test]
    fn executive_makes_any_role_business() {
        let executives = ["producer", "engineer", "weather consultant"]
            .map(|kind| by(kind, &["executive"], 17, "Lena Marsh"));
        for credit in read(&reply(&executives, &[], &[])).credits {
            assert_eq!(credit.class, "business", "{credit:?}");
        }
    }

    #[test]
    fn types_are_classed_by_their_exact_names() {
        for (kind, class) in [
            ("librettist", "writer"),
            ("orchestrator", "player"),
            ("balance", "recording"),
            ("mix-DJ", "mixing"),
            ("mix-dj", "other"),
            ("mastering", "mastering"),
            ("liner notes", "pressing"),
            ("illustration", "artwork"),
            ("booking", "business"),
        ] {
            assert_eq!(class_of(kind), class, "{kind}");
        }
    }

    #[test]
    fn discogs_links_come_from_the_release_and_its_group() {
        let release = to_address("discogs", "https://www.discogs.com/release/70010001");
        let master = to_address(
            "discogs",
            "https://www.discogs.com/master/70020002-Tin-Weather",
        );
        let links = |of_release: &[Value], of_group: &[Value]| {
            let links = read(&reply(of_release, of_group, &[])).links;
            for link in &links {
                assert!(CREDITS.supplies.contains(&link.scheme.as_str()), "{link:?}");
            }
            links
        };
        let to_release = ExternalId::new("discogs:release", "70010001");
        let to_master = ExternalId::new("discogs:master", "70020002");
        let released = [release.clone()];
        let grouped = [master];
        assert_eq!(links(&released, &[]), slice::from_ref(&to_release));
        assert_eq!(links(&[], &grouped), slice::from_ref(&to_master));
        assert_eq!(links(&released, &grouped), [to_release.clone(), to_master]);
        // The same link twice is one.
        assert_eq!(links(&[release.clone(), release], &[]), [to_release]);
    }

    #[test]
    fn only_discogs_pages_are_links() {
        for (page, number) in [
            ("https://www.discogs.com/release/123", "123"),
            ("http://discogs.com/release/123-Tin-Weather", "123"),
            ("https://www.discogs.com/de/release/123", "123"),
            ("https://www.discogs.com/pt_BR/release/123-X", "123"),
            ("https://www.discogs.com/release/123/", "123"),
            ("https://www.discogs.com/de/release/123-X/", "123"),
            (
                "https://www.discogs.com/release/1234567890123456789",
                "1234567890123456789",
            ),
        ] {
            let expected = ExternalId::new("discogs:release", number);
            assert_eq!(discogs_id(page), Some(expected), "{page}");
        }
        for page in [
            "https://example.org/foo/release/123-X",
            "https://example.org/release/123",
            "https://discogs.com.example.org/release/123",
            "ftp://www.discogs.com/release/123",
            "https://www.discogs.com/foo/release/123",
            "https://www.discogs.com/release/123/foo",
            "https://www.discogs.com/release/tin-weather",
            "https://www.discogs.com/release/",
            "https://www.discogs.com/release//",
            "https://www.discogs.com/release/123//",
            "https://www.discogs.com/release/0",
            "https://www.discogs.com/release/0123",
            "https://www.discogs.com/release/12345678901234567890",
            "https://www.discogs.com/label/123",
            "release/123",
        ] {
            assert_eq!(discogs_id(page), None, "{page}");
        }
        // Another kind of relationship to such a page is not a link.
        let page = "https://www.discogs.com/release/123";
        let shop = to_address("purchase for mail-order", page);
        assert_eq!(read(&reply(&[shop], &[], &[])).links, []);
    }

    #[test]
    fn unexpected_reply_is_a_failure() {
        let song = to_work(
            "performance",
            30,
            &[by("composer", &[], 12, "Odile Farrow")],
        );
        let page = to_address("discogs", "https://www.discogs.com/release/70010001");
        let maker = by("producer", &[], 10, "Wren Calloway");
        let whole = reply(&[maker, page], &[], &[track("Low Sun", 21, &[song])]);
        read(&whole);
        // Without what the inclusions bring, it does not read as a release
        // that credits nobody.
        for missing in [
            "/title",
            "/disambiguation",
            "/artist-credit",
            "/relations",
            "/relations/0/target-type",
            "/relations/0/artist",
            "/relations/1/url",
            "/release-group",
            "/release-group/id",
            "/release-group/title",
            "/release-group/secondary-types",
            "/release-group/artist-credit",
            "/release-group/relations",
            "/media",
            "/media/0/track-count",
            "/media/0/tracks",
            "/media/0/tracks/0/recording/relations",
            "/media/0/tracks/0/recording/relations/0/work",
            "/media/0/tracks/0/recording/relations/0/work/relations",
            "/media/0/tracks/0/recording/relations/0/work/relations/0/artist",
        ] {
            let mut cut = whole.clone();
            let (parent, field) = missing.rsplit_once('/').unwrap();
            let parent = cut.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            parent.remove(field).unwrap();
            let why = why(&cut);
            let expected = "MusicBrainz's release reply is not as expected: ";
            assert!(why.starts_with(expected), "{missing}: {why}");
        }
        for body in ["", "[]", "{}", r#"{"error":"Not Found"}"#] {
            read_release(body).unwrap_err();
        }
    }

    #[tokio::test]
    async fn only_musicbrainzs_own_not_found_is_no_release() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let known = include_str!("../../../fixtures/musicbrainz/not-found.json");
        fake.reply(&mbid(1), 404, known);
        assert_eq!(ask(&musicbrainz, RELEASE, &mbid(1)).await, Ok(None));
        for other in [
            r#"{"error":"no route to upstream"}"#,
            r#"["upstream missing"]"#,
        ] {
            fake.reply(&mbid(1), 404, other);
            let failed = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap_err();
            assert!(
                failed.to_string().ends_with("not its own (404)"),
                "{failed}"
            );
        }
    }

    #[test]
    fn edition_goes_by_a_musicbrainz_id_in_lower_case() {
        let mut other = reply(&[], &[], &[]);
        other["id"] = json!("ABCDEF00-0000-4000-8000-0000000000C1");
        let edition = read(&other).edition;
        assert_eq!(edition.value, "abcdef00-0000-4000-8000-0000000000c1");
        for wrong in ["", "not an ID"] {
            other["id"] = json!(wrong);
            assert!(read_release(&other.to_string()).is_err(), "{wrong}");
        }
    }

    #[test]
    fn failure_does_not_quote_the_reply() {
        let secret = "https://pim:tin-weather@www.discogs.com/release/123";
        let mut wrong = to_address("discogs", "");
        wrong["url"] = json!(secret);
        let quoting = why(&reply(&[wrong], &[], &[]));
        let place = "MusicBrainz's release reply is not as expected: line 1, column ";
        let column = quoting.strip_prefix(place).unwrap();
        assert!(column.parse::<usize>().is_ok(), "{quoting}");

        let mut long = reply(&[], &[], &[]);
        long["media"][0]["track-count"] = json!("7".repeat(100_000));
        let why = why(&long);
        assert!(!why.contains("77") && why.len() < 100, "{why}");
    }

    #[test]
    fn disc_without_all_its_tracks_is_a_failure() {
        let mut short = reply(&[], &[], &[track("Low Sun", 21, &[])]);
        short["media"][0]["track-count"] = json!(3);
        assert!(why(&short).ends_with("a disc without all its tracks"));

        // An empty disc has no list of tracks, and hidden and data tracks
        // are not counted.
        let mut empty = reply(&[], &[], &[]);
        empty["media"] = json!([
            {"position": 1, "track-count": 0},
            {"position": 2, "track-count": 0, "data-tracks": [track("Film", 24, &[])]},
        ]);
        assert_eq!(read(&empty).tracks.len(), 1);
    }

    #[test]
    fn release_too_large_for_recording_credits_says_so() {
        let of = |recordings: u32| {
            let tracks: Vec<Value> = (0..recordings)
                .chain([0])
                .map(|number| {
                    let mut track = track("Chapter", 1000 + number, &[]);
                    let recording = track["recording"].as_object_mut().unwrap();
                    recording.remove("relations");
                    track
                })
                .collect();
            why(&reply(&[], &[], &tracks))
        };
        assert_eq!(
            of(501),
            "MusicBrainz gives no recording credits for a release of more than 500 recordings"
        );
        // One of 500, on 501 tracks, comes with them.
        assert_eq!(
            of(500),
            "MusicBrainz's release reply is not as expected: a recording without relations"
        );
    }

    #[test]
    fn service_is_asked_at_its_own_pace() {
        let musicbrainz = format!("{:?}", MusicBrainz::new(&crate::Server::default()).unwrap());
        assert!(
            musicbrainz.contains(
                "pace: 1.1s, concurrency: 1, backoff: [2s, 4s, 8s, 16s, 30s], jitter: 500ms,"
            ),
            "{musicbrainz}"
        );
    }

    #[test]
    fn declares_recording_evidence_by_release_id() {
        let source: &dyn CreditSource = &MusicBrainz::new(&crate::Server::default()).unwrap();
        let Description {
            key,
            pace,
            concurrency,
            ..
        } = *source.description();
        assert_eq!(
            (key, pace, concurrency),
            ("musicbrainz", Duration::from_millis(1_100), 1)
        );
        let CreditDescription { evidence, .. } = *source.credit_description();
        assert_eq!(evidence, Evidence::Recordings);
        let release = ExternalId::new(RELEASE, mbid(1));
        assert!(source.takes(&release));
        assert_eq!(
            source.page(&release),
            Some(format!("https://musicbrainz.org/release/{}", mbid(1)))
        );
        let album = ExternalId::new("musicbrainz:release-group", mbid(1));
        assert!(!source.takes(&album) && source.page(&album).is_none());
    }

    async fn ask(
        musicbrainz: &MusicBrainz,
        scheme: &str,
        value: &str,
    ) -> Result<Option<ReleaseCredits>, Error> {
        let release = ExternalId::new(scheme, value);
        let asked = musicbrainz.release_credits(&release, Priority::Background);
        asked.await
    }

    #[tokio::test]
    async fn release_is_one_request() {
        let fake = FakeMusicBrainz::start();
        let expected = reply(&[by("producer", &[], 10, "Wren Calloway")], &[], &[]);
        fake.reply(&mbid(1), 200, &expected.to_string());
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let found = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap();
        assert_eq!(found, Some(read(&expected)));
        let paths: Vec<String> = fake.seen().into_iter().map(|seen| seen.path).collect();
        let inclusions = "artist-credits+recordings+release-groups+url-rels+artist-rels\
            +work-rels+recording-level-rels+work-level-rels+release-group-level-rels";
        let path = format!("/ws/2/release/{}?inc={inclusions}&fmt=json", mbid(1));
        assert_eq!(paths, [path]);
    }

    #[tokio::test]
    async fn edition_is_the_one_in_the_reply() {
        let fake = FakeMusicBrainz::start();
        let mut merged = reply(&[], &[], &[]);
        merged["id"] = json!(mbid(5));
        fake.reply(&mbid(1), 200, &merged.to_string());
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let found = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap();
        let edition = ExternalId::new("musicbrainz:release", mbid(5));
        assert_eq!(found.unwrap().edition, edition);
    }

    #[tokio::test]
    async fn releases_and_discs_share_one_queue() {
        use ritornel_source::Priority::{Background, Interactive};
        const MOSS: &str = "MossArcade.TinWeather.Disc1-";
        const FERN: &str = "FernDepot.PaperTides.Disc01-";

        let fake = FakeMusicBrainz::start();
        let source = Arc::new(MusicBrainz::on_loopback(&fake.base_url()).unwrap());
        let disc = |id: &'static str, priority| {
            let source = Arc::clone(&source);
            tokio::spawn(async move {
                let catalogue: &dyn ritornel_source::Catalogue = &*source;
                catalogue.ask(&catalogue.disc(id), priority).await.unwrap();
            })
        };
        let release = |number, priority| {
            let source = Arc::clone(&source);
            tokio::spawn(async move {
                let release = ExternalId::new(RELEASE, mbid(number));
                source.release_credits(&release, priority).await.unwrap();
            })
        };
        // All queue behind the first, which has no reply yet.
        let held = fake.hold(MOSS);
        let mut asked = vec![disc(MOSS, Background)];
        until("asked for the first", || fake.seen().len() == 1).await;
        asked.push(release(1, Background));
        asked.push(disc(FERN, Background));
        asked.push(release(2, Interactive));
        // Each joins the queue when first run.
        tokio::task::yield_now().await;
        drop(held);
        for asking in asked {
            asking.await.unwrap();
        }
        let ids = [MOSS, &mbid(2), &mbid(1), FERN];
        for (seen, id) in fake.seen().iter().zip(ids) {
            assert!(seen.path.contains(id), "{} is not about {id}", seen.path);
        }
    }

    #[tokio::test]
    async fn busy_reply_says_how_long_to_wait() {
        let fake = FakeMusicBrainz::start();
        fake.reply_page_with(&mbid(1), 0, 503, &[("Retry-After", "30")], "");
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        // For a listener, who does not wait that long.
        let release = ExternalId::new(RELEASE, mbid(1));
        let asked = musicbrainz.release_credits(&release, Priority::Interactive);
        let rest = asked.await.unwrap_err().retry_after().unwrap();
        assert!((29..=30).contains(&rest.as_secs()), "{rest:?}");
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn stopped_source_asks_nothing() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        musicbrainz.stop();
        let stopped = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap_err();
        assert_eq!(stopped.to_string(), "MusicBrainz lookup stopped");
        assert!(fake.seen().is_empty());
    }

    #[tokio::test]
    async fn unknown_release_is_nothing_there() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        assert_eq!(ask(&musicbrainz, RELEASE, &mbid(1)).await, Ok(None));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn unreadable_release_is_a_failure() {
        let fake = FakeMusicBrainz::start();
        fake.reply(&mbid(1), 200, "{}");
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let failed = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap_err();
        assert_eq!(failed.retry_after(), None);
    }

    #[tokio::test]
    async fn only_a_release_id_is_sent() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::on_loopback(&fake.base_url()).unwrap();
        let slashed = mbid(1).replace("-0000", "/0000");
        let not_hex = mbid(1).replace('4', "g");
        for (scheme, value) in [
            ("musicbrainz:recording", mbid(1).as_str()),
            ("discogs:release", "70010001"),
            (RELEASE, "../artist"),
            (RELEASE, &slashed),
            (RELEASE, &not_hex),
        ] {
            ask(&musicbrainz, scheme, value).await.unwrap_err();
        }
        assert!(fake.seen().is_empty());
    }
}
