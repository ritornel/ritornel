//! Reads MusicBrainz's reply about one release into credits. It uses no
//! network and no clock, so the same reply always reads the same.

use std::collections::{BTreeMap, BTreeSet};

use ritornel_source::{
    Contributor, Credit, CreditDescription, Error, Evidence, ExternalId, ReleaseCredits, Resolves,
    Scope, Track, class,
};
use serde::Deserialize;

/// The version of [`read_release`]. It goes up whenever the same reply
/// would read differently, so that credits read by an older one can be told
/// apart and read again.
pub const RELEASE_READER_VERSION: u32 = 1;

/// What a release lookup asks to be included: its tracks' recordings, its
/// album, and the relationships of each of them and of the works recorded
/// to artists and to addresses elsewhere.
pub const RELEASE_INCLUDES: &str = "artist-credits+recordings+release-groups\
    +url-rels+artist-rels+work-rels\
    +recording-level-rels+work-level-rels+release-group-level-rels";

pub(crate) const RELEASE: &str = "musicbrainz:release";
const RECORDING: &str = "musicbrainz:recording";
const ARTIST: &str = "musicbrainz:artist";
const DISCOGS_RELEASE: &str = "discogs:release";
const DISCOGS_MASTER: &str = "discogs:master";

pub(crate) const CREDITS: CreditDescription = CreditDescription {
    evidence: Evidence::Recordings,
    resolves: &[Resolves {
        scheme: RELEASE,
        tag_keys: &[
            "MUSICBRAINZ_ALBUMID",
            "TXXX:MusicBrainz Album Id",
            "com.apple.iTunes:MusicBrainz Album Id",
        ],
    }],
    supplies: &[DISCOGS_RELEASE, DISCOGS_MASTER],
};

/// The class of a type of relationship to an artist, by MusicBrainz's exact
/// name for it. A change here changes [`RELEASE_READER_VERSION`].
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

/// The attribute that makes any credit one for business, whatever its type,
/// as an executive producer's is.
const EXECUTIVE: &str = "executive";

/// The parts of the reply that are read. A field that always comes with
/// [`RELEASE_INCLUDES`] is required, so that a reply without it is a
/// failure and never a release without credits.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Release {
    id: String,
    release_group: ReleaseGroup,
    media: Vec<Medium>,
    relations: Vec<Relation>,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct ReleaseGroup {
    artist_credit: Vec<ArtistCredit>,
    relations: Vec<Relation>,
}

#[derive(Deserialize)]
struct ArtistCredit {
    name: String,
    artist: Artist,
}

#[derive(Deserialize)]
struct Artist {
    id: String,
    name: String,
}

/// A disc. MusicBrainz lists the track hidden before the first, and the
/// data tracks after the last, apart from the others.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Medium {
    pregap: Option<ReleaseTrack>,
    #[serde(default)]
    tracks: Vec<ReleaseTrack>,
    #[serde(default)]
    data_tracks: Vec<ReleaseTrack>,
}

#[derive(Deserialize)]
struct ReleaseTrack {
    title: String,
    recording: Recording,
}

#[derive(Deserialize)]
struct Recording {
    id: String,
    relations: Vec<Relation>,
}

/// A relationship to an artist, a work, or an address elsewhere.
#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Relation {
    #[serde(rename = "type")]
    kind: String,
    attributes: Vec<String>,
    /// The text given with an attribute, by the attribute's name.
    #[serde(default)]
    attribute_values: BTreeMap<String, String>,
    /// How the artist is credited here, or empty when by their own name.
    #[serde(default)]
    target_credit: String,
    artist: Option<Artist>,
    work: Option<Work>,
    url: Option<Address>,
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
    let unexpected = |what| {
        Error::source(format!(
            "MusicBrainz's release reply is not as expected: {what}"
        ))
    };
    let release: Release =
        serde_json::from_str(body).map_err(|error| unexpected(error.to_string()))?;

    let mut tracks = Vec::new();
    let mut recordings = OnTracks::new();
    for track in release.media.iter().flat_map(Medium::tracks) {
        let recording = &track.recording;
        let (_, places) = recordings
            .entry(&recording.id)
            .or_insert((&recording.relations, BTreeSet::new()));
        places.insert(tracks.len());
        tracks.push(Track {
            title: track.title.clone(),
            recording: Some(ExternalId::new(RECORDING, &recording.id)),
        });
    }

    let mut works = OnTracks::new();
    for (relations, places) in recordings.values() {
        for relation in relations.iter().filter(|of| of.kind == "performance") {
            let Some(work) = &relation.work else { continue };
            let Some(relations) = &work.relations else {
                return Err(unexpected("a work without relations".to_owned()));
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
    for link in release.relations.iter().chain(&group.relations) {
        if let Some(link) = link.discogs()
            && !links.contains(&link)
        {
            links.push(link);
        }
    }

    Ok(ReleaseCredits {
        edition: Some(ExternalId::new(RELEASE, release.id)),
        album_artists: group
            .artist_credit
            .iter()
            .map(|credit| credit.artist.credited(&credit.name))
            .collect(),
        tracks,
        credits,
        links,
    })
}

/// The relationships of each recording or work, by its ID, and the places
/// of the tracks that hold it.
type OnTracks<'a> = BTreeMap<&'a str, (&'a Vec<Relation>, BTreeSet<usize>)>;

/// The credits among these relationships, all with this scope.
fn credits_in(relations: &[Relation], scope: &Scope) -> impl Iterator<Item = Credit> {
    relations.iter().filter_map(|relation| {
        let artist = relation.artist.as_ref()?;
        Some(Credit {
            contributor: artist.credited(&relation.target_credit),
            class: relation.class().to_owned(),
            role: relation.role(),
            scope: scope.clone(),
        })
    })
}

impl Medium {
    fn tracks(&self) -> impl Iterator<Item = &ReleaseTrack> {
        let hidden = self.pregap.iter();
        hidden.chain(&self.tracks).chain(&self.data_tracks)
    }
}

impl Artist {
    /// This artist as they are credited, or by their own name.
    fn credited(&self, credited_as: &str) -> Contributor {
        let name = if credited_as.is_empty() {
            &self.name
        } else {
            credited_as
        };
        Contributor {
            name: name.to_owned(),
            ids: vec![ExternalId::new(ARTIST, &self.id)],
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

    /// The type and its attributes, such as `instrument: guitar, solo`, in
    /// one order whichever way they came. Text given with an attribute
    /// follows it, as in `engineer: task (tape loops)`.
    fn role(&self) -> String {
        let mut attributes: Vec<String> = self
            .attributes
            .iter()
            .map(|name| match self.attribute_values.get(name) {
                Some(value) => format!("{name} ({value})"),
                None => name.clone(),
            })
            .collect();
        if attributes.is_empty() {
            return self.kind.clone();
        }
        attributes.sort();
        format!("{}: {}", self.kind, attributes.join(", "))
    }

    /// The Discogs release or master this links to, if it links to one:
    /// the number after that word in the address.
    fn discogs(&self) -> Option<ExternalId> {
        if self.kind != "discogs" {
            return None;
        }
        let address = url::Url::parse(&self.url.as_ref()?.resource).ok()?;
        let mut segments = address.path_segments()?;
        let scheme = segments.find_map(|segment| match segment {
            "release" => Some(DISCOGS_RELEASE),
            "master" => Some(DISCOGS_MASTER),
            _ => None,
        })?;
        let number = segments.next()?;
        // A title may follow the number, as in `1234-Low-Sun`.
        let (number, _) = number.split_once('-').unwrap_or((number, ""));
        let is_number = !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit());
        is_number.then(|| ExternalId::new(scheme, number))
    }
}

#[cfg(test)]
mod tests {
    use std::slice;

    use ritornel_source::{Catalogue, Priority};
    use serde_json::{Value, json};

    use super::*;
    use crate::MusicBrainz;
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
            "attribute-values": {},
            "target-credit": "",
            "artist": {"id": mbid(number), "name": name, "sort-name": name},
        })
    }

    fn to_work(number: u32, relations: &[Value]) -> Value {
        json!({
            "type": "performance",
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
            "recording": {"id": mbid(recording), "title": title, "relations": relations},
        })
    }

    /// The album "Tin Weather" by Moss Arcade.
    fn reply(of_release: &[Value], of_group: &[Value], tracks: &[Value]) -> Value {
        json!({
            "id": mbid(1),
            "title": "Tin Weather",
            "relations": of_release,
            "release-group": {
                "id": mbid(2),
                "relations": of_group,
                "artist-credit": [{
                    "name": "Moss Arcade",
                    "joinphrase": "",
                    "artist": {"id": mbid(3), "name": "The Moss Arcade"},
                }],
            },
            "media": [{"position": 1, "tracks": tracks}],
        })
    }

    fn read(reply: &Value) -> ReleaseCredits {
        read_release(&reply.to_string()).unwrap()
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
                credit.role.as_str(),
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
        let song = to_work(30, &[by("composer", &[], 12, "Odile Farrow")]);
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
        assert_eq!(
            read.edition,
            Some(ExternalId::new("musicbrainz:release", mbid(1)))
        );
        let artists = [Contributor {
            name: "Moss Arcade".to_owned(),
            ids: vec![ExternalId::new("musicbrainz:artist", mbid(3))],
        }];
        assert_eq!(read.album_artists, artists);
        assert_eq!(read.tracks[1].title, "Low Sun");
        let recording = ExternalId::new("musicbrainz:recording", mbid(21));
        assert_eq!(read.tracks[1].recording, Some(recording));
    }

    #[test]
    fn work_and_recording_on_several_tracks_are_each_read_once() {
        let song = to_work(30, &[by("lyricist", &[], 12, "Odile Farrow")]);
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
        two_discs["media"][0]["data-tracks"] = json!([track("Film", 24, &[])]);
        let second = json!({"position": 2, "tracks": [track("Low Sun", 21, &[solo])]});
        two_discs["media"].as_array_mut().unwrap().push(second);
        let read = read(&two_discs);
        let titles: Vec<&str> = read.tracks.iter().map(|of| of.title.as_str()).collect();
        assert_eq!(titles, ["Static", "Paper Tides", "Film", "Low Sun"]);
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
        let found: Vec<_> = listed(&read)
            .into_iter()
            .map(|(_, who, class, role, _)| (who, class, role))
            .collect();
        assert_eq!(
            found,
            [
                (13, "recording", "engineer: assistant"),
                (13, "player", "instrument: additional, guitar"),
                (13, "player", "instrument: cello"),
                (13, "player", "vocal: background vocals"),
            ]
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
        let mut worded = by("weather consultant", &["task"], 16, "Pim Hollis");
        worded["attribute-values"] = json!({"task": "rain, mostly"});
        let read = read(&reply(&[worded], &[], &[]));
        let role = "weather consultant: task (rain, mostly)";
        assert_eq!(
            listed(&read),
            [("Pim Hollis", 16, "other", role, Scope::Album)]
        );
    }

    #[test]
    fn executive_producer_is_business() {
        let executive = by("producer", &["executive"], 17, "Lena Marsh");
        let read = read(&reply(&[executive], &[], &[]));
        assert_eq!(
            listed(&read),
            [(
                "Lena Marsh",
                17,
                "business",
                "producer: executive",
                Scope::Album
            )]
        );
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
        let elsewhere = to_address("discography", "https://example.com/release/5");
        let unnumbered = to_address("discogs", "https://www.discogs.com/release/tin-weather");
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
        assert_eq!(links(&[elsewhere, unnumbered], &[]), []);
        // The same link twice is one.
        assert_eq!(links(&[release.clone(), release], &[]), [to_release]);
    }

    #[test]
    fn unexpected_reply_is_a_failure() {
        let whole = reply(&[], &[], &[track("Low Sun", 21, &[to_work(30, &[])])]);
        read(&whole);
        // Without what the inclusions bring, it does not read as a release
        // that credits nobody.
        for missing in [
            "/relations",
            "/release-group",
            "/release-group/relations",
            "/media",
            "/media/0/tracks/0/recording/relations",
            "/media/0/tracks/0/recording/relations/0/work/relations",
        ] {
            let mut cut = whole.clone();
            let (parent, field) = missing.rsplit_once('/').unwrap();
            let parent = cut.pointer_mut(parent).unwrap().as_object_mut().unwrap();
            parent.remove(field).unwrap();
            let failed = read_release(&cut.to_string()).unwrap_err();
            let expected = "MusicBrainz's release reply is not as expected: ";
            assert!(
                failed.to_string().starts_with(expected),
                "{missing}: {failed}"
            );
        }
        for body in ["", "[]", "{}", r#"{"error":"Not Found"}"#] {
            read_release(body).unwrap_err();
        }
    }

    async fn ask(
        musicbrainz: &MusicBrainz,
        scheme: &str,
        value: &str,
    ) -> Result<Option<ReleaseCredits>, Error> {
        let source = musicbrainz.credits().unwrap();
        let release = ExternalId::new(scheme, value);
        let asked = source.release_credits(&release, Priority::Background);
        asked.await
    }

    #[tokio::test]
    async fn release_is_one_request() {
        let fake = FakeMusicBrainz::start();
        let expected = reply(&[by("producer", &[], 10, "Wren Calloway")], &[], &[]);
        fake.reply(&mbid(1), 200, &expected.to_string());
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let found = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap();
        assert_eq!(found, Some(read(&expected)));
        let paths: Vec<String> = fake.seen().into_iter().map(|seen| seen.path).collect();
        let inclusions = "artist-credits+recordings+release-groups+url-rels+artist-rels\
            +work-rels+recording-level-rels+work-level-rels+release-group-level-rels";
        let path = format!("/ws/2/release/{}?inc={inclusions}&fmt=json", mbid(1));
        assert_eq!(paths, [path]);
    }

    #[tokio::test]
    async fn unknown_release_is_nothing_there() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        assert_eq!(ask(&musicbrainz, RELEASE, &mbid(1)).await, Ok(None));
        assert_eq!(fake.seen().len(), 1);
    }

    #[tokio::test]
    async fn unreadable_release_is_a_failure() {
        let fake = FakeMusicBrainz::start();
        fake.reply(&mbid(1), 200, "{}");
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let failed = ask(&musicbrainz, RELEASE, &mbid(1)).await.unwrap_err();
        assert_eq!(failed.retry_after(), None);
    }

    #[tokio::test]
    async fn only_a_release_id_is_sent() {
        let fake = FakeMusicBrainz::start();
        let musicbrainz = MusicBrainz::new(Some(&fake.base_url())).unwrap();
        let slashed = mbid(1).replace("-0000", "/0000");
        for (scheme, value) in [
            ("musicbrainz:recording", mbid(1).as_str()),
            ("discogs:release", "70010001"),
            (RELEASE, "../artist"),
            (RELEASE, &slashed),
        ] {
            ask(&musicbrainz, scheme, value).await.unwrap_err();
        }
        assert!(fake.seen().is_empty());
    }
}
