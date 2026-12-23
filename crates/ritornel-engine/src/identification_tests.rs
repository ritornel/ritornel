//! Identification of an invented library: what each release is identified by,
//! and what the steps make of a source's answers. See
//! docs/internals/identification.md.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::Duration;

use ritornel_catalog::identification::{Disc, Evidence};
use ritornel_domain::identify::Misfit;
use ritornel_domain::layout::Toc;
use ritornel_source::{
    BoxFuture, Contributor, CreditDescription, CreditSource, Description, DiscRelease, DiscSource,
    Error, ExternalId, Medium, Pressing, Priority, ReleaseCredits, Resolves, Track, TrackKind,
};

use crate::Id;
use crate::identification::{
    Decision, Identified, Identifier, Policy, Releases, Services, identify,
};
use crate::proposal_tests::{aiff, write};
use crate::scan_tests::Rig;

const FOLDER: &str = "Moss Arcade/Tin Weather";

/// A track of the invented album: its title and its sectors.
type Song = (&'static str, u32);

const FIRST: [Song; 3] = [("Paper Tides", 75), ("Low Sun", 120), ("Relay", 90)];
const SECOND: [Song; 3] = [("Harbour", 105), ("Quarry Road", 60), ("Vane", 150)];

fn disc_id(songs: &[Song]) -> String {
    let mut starts = vec![0];
    for (_, sectors) in songs {
        starts.push(starts.last().unwrap() + u64::from(*sectors));
    }
    let lead_out = starts.pop().unwrap();
    Toc { starts, lead_out }.disc_id().unwrap()
}

/// The disc ID when the first track starts 30 sectors later.
fn shifted(songs: &[Song]) -> String {
    let mut starts = vec![30];
    for (_, sectors) in songs {
        starts.push(starts.last().unwrap() + u64::from(*sectors));
    }
    let lead_out = starts.pop().unwrap();
    Toc { starts, lead_out }.disc_id().unwrap()
}

/// A rip log's table of these tracks, the first starting at `start`.
fn log(songs: &[Song], mut start: u32) -> String {
    let mut text = String::from("Exact Audio Copy V1.6\n");
    for (number, (_, sectors)) in (1..).zip(songs) {
        let end = start + sectors - 1;
        text.push_str(&format!(
            "  {number} | 0:00.00 | 0:01.00 | {start} | {end}\n"
        ));
        start += sectors;
    }
    text
}

/// The disc of these tracks, the first being this one of the album's files.
fn disc(songs: &[Song], first: usize) -> Disc {
    Disc {
        files: (first..first + songs.len()).collect(),
        ids: vec![disc_id(songs)],
    }
}

/// Writes the files of a disc, tagged with these besides their own titles and
/// numbers. `seed` tells their audio from other discs'.
fn files(rig: &mut Rig, folder: &str, songs: &[Song], seed: u32, tags: &[(&str, &str)]) {
    for (number, (title, sectors)) in (1..).zip(songs) {
        let track = number.to_string();
        let mut all = vec![("TIT2", *title), ("TPE1", "Moss Arcade"), ("TRCK", &track)];
        all.extend_from_slice(tags);
        let bytes = aiff(*sectors, seed + number, &all);
        write(rig, &format!("{folder}/{number:0>2} {title}.aiff"), &bytes);
    }
}

/// An album of two discs, each in its folder with its log.
fn set() -> Rig {
    let mut rig = Rig::new();
    for (disc, songs, seed) in [("1", FIRST, 10), ("2", SECOND, 20)] {
        let folder = format!("{FOLDER}/CD{disc}");
        let tags = [("TALB", "Tin Weather"), ("TPOS", disc)];
        files(&mut rig, &folder, &songs, seed, &tags);
        write(
            &mut rig,
            &format!("{folder}/rip.log"),
            log(&songs, 0).as_bytes(),
        );
    }
    rig.scan();
    rig
}

/// The first disc alone, with a sidecar of this name and text.
fn single(tags: &[(&str, &str)], sidecar: &str, text: &str) -> Rig {
    let mut rig = Rig::new();
    let mut all = vec![("TALB", "Tin Weather")];
    all.extend_from_slice(tags);
    files(&mut rig, FOLDER, &FIRST, 10, &all);
    write(&mut rig, &format!("{FOLDER}/{sidecar}"), text.as_bytes());
    rig.scan();
    rig
}

fn ripped() -> Rig {
    single(&[], "rip.log", &log(&FIRST, 0))
}

/// What each release is identified by, by its album's name.
fn evidence(rig: &Rig) -> BTreeMap<String, Evidence> {
    let releases = rig.library.read(Releases::read).unwrap();
    let all = releases.ids().map(|id| releases.evidence(id).unwrap());
    all.map(|of| (of.album.names[0].clone(), of)).collect()
}

fn only(rig: &Rig) -> Evidence {
    let mut all = evidence(rig);
    assert_eq!(all.len(), 1, "{all:?}");
    all.pop_first().unwrap().1
}

#[test]
fn files_are_given_in_playing_order() {
    let found = only(&set());
    assert_eq!(found.album.names, ["Tin Weather"]);
    let titles: Vec<_> = found
        .album
        .files
        .iter()
        .map(|of| of.title.as_str())
        .collect();
    let songs = FIRST.iter().chain(&SECOND);
    assert_eq!(titles, songs.map(|(title, _)| *title).collect::<Vec<_>>());
    assert_eq!(found.album.files[0].artist, "Moss Arcade");
    assert_eq!(found.album.files[0].length_ms, Some(1_000));
    assert_eq!(found.discs, [disc(&FIRST, 0), disc(&SECOND, 3)]);
}

#[test]
fn names_that_most_files_give_come_first() {
    let mut rig = Rig::new();
    for (folder, songs, seed, album, artist) in [
        ("a", &FIRST[..1], 10, "Tin Weather (Live)", "Fern Depot"),
        ("b", &FIRST[1..], 20, "Tin Weather", "Moss Arcade"),
    ] {
        let tags = [("TALB", album), ("TPE2", artist)];
        files(&mut rig, folder, songs, seed, &tags);
    }
    rig.scan();
    // As one release, which only a correction of the listener's makes it.
    let one = "UPDATE track SET release_id = (SELECT min(id) FROM release)";
    crate::invent::testing::tamper(&rig.library, one);
    let releases = rig.library.read(Releases::read).unwrap();
    let mut found = releases.ids().map(|id| releases.evidence(id).unwrap());
    let album = found.next().unwrap().album;
    assert_eq!(album.names, ["Tin Weather", "Tin Weather (Live)"]);
    assert_eq!(album.artists, ["Moss Arcade", "Fern Depot"]);
}

#[test]
fn title_comes_from_the_files_name_without_a_tag() {
    let mut rig = Rig::new();
    let bytes = aiff(75, 1, &[("TALB", "Tin Weather"), ("TRCK", "1")]);
    write(&mut rig, "a/01 Paper Tides.aiff", &bytes);
    rig.scan();
    assert_eq!(only(&rig).album.files[0].title, "Paper Tides");
}

#[test]
fn albums_in_one_folder_do_not_share_discs() {
    let mut rig = Rig::new();
    files(&mut rig, "a", &FIRST, 10, &[("TALB", "Tin Weather")]);
    files(&mut rig, "a", &SECOND, 20, &[("TALB", "Copper Hours")]);
    write(&mut rig, "a/one.log", log(&FIRST, 0).as_bytes());
    write(&mut rig, "a/two.log", log(&SECOND, 0).as_bytes());
    // Tracks 1 and 2 of one with track 3 of the other are neither's disc.
    let mixed = [FIRST[0], FIRST[1], SECOND[2]];
    write(&mut rig, "a/mixed.log", log(&mixed, 0).as_bytes());
    rig.scan();
    let found = evidence(&rig);
    assert_eq!(found["Tin Weather"].discs, [disc(&FIRST, 0)]);
    assert_eq!(found["Copper Hours"].discs, [disc(&SECOND, 0)]);
}

#[test]
fn layout_that_may_not_be_the_discs_is_left_out() {
    let mut sheet = String::new();
    for (number, (title, _)) in (1..).zip(FIRST) {
        sheet.push_str(&format!(
            "FILE \"{number:0>2} {title}.aiff\" WAVE\n  TRACK {number:0>2} AUDIO\n    \
             INDEX 01 00:00:00\n"
        ));
    }
    let found = only(&single(&[], "a.cue", &sheet));
    assert_eq!(found.discs, [disc(&FIRST, 0)]);
    // It prints the ID of another disc.
    let other = format!("REM DISCID 0100AA03\n{sheet}");
    let found = only(&single(&[], "a.cue", &other));
    assert_eq!(found.discs, []);
}

#[test]
fn one_file_of_a_whole_disc_gives_none() {
    let mut rig = Rig::new();
    let bytes = aiff(285, 1, &[("TALB", "Tin Weather")]);
    write(&mut rig, "a/Tin Weather.aiff", &bytes);
    write(&mut rig, "a/rip.log", log(&FIRST, 0).as_bytes());
    rig.scan();
    assert_eq!(only(&rig).discs, []);
}

#[test]
fn logs_that_differ_about_a_disc_are_of_one_disc() {
    let mut rig = ripped();
    write(
        &mut rig,
        &format!("{FOLDER}/other.log"),
        log(&FIRST, 30).as_bytes(),
    );
    rig.scan();
    let found = only(&rig);
    assert_eq!((found.discs.len(), found.discs[0].ids.len()), (1, 2));
}

#[test]
fn layouts_that_overlap_give_no_disc() {
    // Two discs in one folder, and a log of tracks from both.
    let mixed = [FIRST[0], FIRST[1], SECOND[2]];
    let mut rig = Rig::new();
    for (disc, songs, seed) in [("1", FIRST, 10), ("2", SECOND, 20)] {
        let tags = [("TALB", "Tin Weather"), ("TPOS", disc)];
        files(&mut rig, "a", &songs, seed, &tags);
        write(
            &mut rig,
            &format!("a/{disc}.log"),
            log(&songs, 0).as_bytes(),
        );
    }
    rig.scan();
    assert_eq!(only(&rig).discs.len(), 2);
    write(&mut rig, "a/mixed.log", log(&mixed, 0).as_bytes());
    rig.scan();
    assert!(only(&rig).discs.is_empty());
}

#[test]
fn files_that_are_gone_are_not_the_albums() {
    let mut rig = ripped();
    std::fs::remove_file(rig.root().join(FOLDER).join("03 Relay.aiff")).unwrap();
    rig.scan();
    let found = only(&rig);
    assert_eq!(found.album.files.len(), 2);
    assert_eq!(found.discs, []);
}

/// A source with the answers a test gives it. It fails about the disc
/// `broken`, and knows no other.
#[derive(Debug, Default)]
struct Fake {
    discs: BTreeMap<String, Vec<DiscRelease>>,
    releases: Vec<ReleaseCredits>,
    broken: Option<String>,
    /// Whether it answers with its releases in turn, whatever is asked for, as
    /// a service does that has made one release of several.
    merged: bool,
    asked: Mutex<Vec<String>>,
}

const FAKE: Description = Description {
    key: "musicbrainz",
    name: "MusicBrainz",
    pace: Duration::ZERO,
    concurrency: 1,
    backoff: &[],
};

const FAKE_CREDITS: CreditDescription = CreditDescription {
    evidence: ritornel_source::Evidence::Recordings,
    resolves: &[Resolves {
        scheme: "musicbrainz:release",
        tag_keys: &[],
    }],
    supplies: &[],
    reader_version: 1,
};

impl Fake {
    fn ask(&self, id: &str, priority: Priority) -> Result<(), Error> {
        assert_eq!(priority, Priority::Background);
        self.asked.lock().unwrap().push(id.to_owned());
        if self.broken.as_deref() == Some(id) {
            return Err(Error::source("could not be reached"));
        }
        Ok(())
    }
}

impl DiscSource for Fake {
    fn description(&self) -> &'static Description {
        &FAKE
    }

    fn reader_version(&self) -> u32 {
        1
    }

    fn disc_releases<'a>(
        &'a self,
        disc_id: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<DiscRelease>, Error>> {
        Box::pin(async move {
            self.ask(disc_id, priority)?;
            Ok(self.discs.get(disc_id).cloned().unwrap_or_default())
        })
    }
}

/// An identifier that the fake cannot be asked by.
const UNUSABLE: &str = "not an ID";

impl CreditSource for Fake {
    fn description(&self) -> &'static Description {
        &FAKE
    }

    fn credit_description(&self) -> &'static CreditDescription {
        &FAKE_CREDITS
    }

    fn takes(&self, release: &ExternalId) -> bool {
        release.scheme == "musicbrainz:release" && release.value != UNUSABLE
    }

    fn release_credits<'a>(
        &'a self,
        release: &'a ExternalId,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<ReleaseCredits>, Error>> {
        Box::pin(async move {
            self.ask(&release.value, priority)?;
            if release.value == UNUSABLE {
                return Err(Error::source("refused"));
            }
            if self.merged {
                let nth = self.asked.lock().unwrap().len() - 1;
                return Ok(Some(self.releases[nth % self.releases.len()].clone()));
            }
            let mut known = self.releases.iter();
            Ok(known.find(|of| of.edition == *release).cloned())
        })
    }
}

fn moss_arcade() -> Vec<Contributor> {
    vec![Contributor {
        name: "Moss Arcade".to_owned(),
        own_name: None,
        ids: Vec::new(),
        placeholder: false,
    }]
}

fn tracks(songs: &[Song]) -> Vec<Track> {
    let tracks = songs.iter().map(|(title, sectors)| Track {
        title: (*title).to_owned(),
        length: Some(Duration::from_millis(u64::from(*sectors) * 40 / 3)),
        kind: TrackKind::Ordinary,
        recording: None,
    });
    tracks.collect()
}

/// "Tin Weather" on these discs, the first being the one asked about.
fn pressing(edition: &str, album: &str, year: u16, media: &[&[Song]]) -> DiscRelease {
    DiscRelease {
        edition: ExternalId::new("musicbrainz:release", edition),
        album: ExternalId::new("musicbrainz:release-group", album),
        title: "Tin Weather".to_owned(),
        album_title: None,
        version_notes: Vec::new(),
        artists: moss_arcade(),
        album_artists: moss_arcade(),
        pressing: Pressing::new([], None, Some(year)),
        media: (0..)
            .zip(media)
            .map(|(place, songs)| Medium {
                is_disc: place == 0,
                tracks: tracks(songs),
            })
            .collect(),
    }
}

fn known(releases: &[DiscRelease]) -> Fake {
    Fake {
        discs: BTreeMap::from([(disc_id(&FIRST), releases.to_vec())]),
        ..Fake::default()
    }
}

/// What comes of identifying by `overrides` of the policy.
async fn found_by(overrides: &str, evidence: &Evidence, fake: &Fake) -> Result<Identified, Error> {
    let policy = Policy::effective(&overrides.parse().unwrap()).unwrap();
    let services = Services {
        releases: &[fake],
        discs: fake,
    };
    identify(evidence, &policy, services).await
}

async fn found(evidence: &Evidence, fake: &Fake) -> Identified {
    found_by("", evidence, fake).await.unwrap()
}

/// The step, and the album, edition and whether it is owned, of what was
/// attached.
fn attached(found: Identified) -> (&'static str, Option<String>, String, bool) {
    let Decision::Attach(of) = found.decision else {
        panic!("{found:?}");
    };
    let album = of.album.map(|album| album.value);
    (found.step.unwrap(), album, of.edition.id.value, of.owned)
}

fn nothing(step: Option<&'static str>, misfit: Misfit) -> Identified {
    Identified {
        step,
        decision: Decision::Nothing(misfit),
    }
}

#[tokio::test]
async fn pressings_on_a_disc_attach_their_album() {
    let evidence = only(&ripped());
    let (first, later) = (
        pressing("2", "g", 1987, &[&FIRST]),
        pressing("1", "g", 1991, &[&FIRST]),
    );
    let one = attached(found(&evidence, &known(std::slice::from_ref(&later))).await);
    assert_eq!(one, ("disc_id", Some("g".to_owned()), "1".to_owned(), true));
    let two = attached(found(&evidence, &known(&[later, first])).await);
    assert_eq!(
        two,
        ("disc_id", Some("g".to_owned()), "2".to_owned(), false)
    );
}

#[tokio::test]
async fn two_albums_on_a_disc_attach_neither() {
    let two = ["g", "h"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    let found = found(&only(&ripped()), &known(&two)).await;
    assert_eq!(
        (found.step, found.decision),
        (Some("disc_id"), Decision::Tie)
    );
}

#[tokio::test]
async fn failure_is_told_from_an_unknown_disc() {
    let evidence = only(&ripped());
    let mut fake = Fake::default();
    let unknown = nothing(Some("disc_id"), Misfit::NoCandidate);
    assert_eq!(found(&evidence, &fake).await, unknown);
    fake.broken = Some(disc_id(&FIRST));
    let failed = found_by("", &evidence, &fake).await;
    assert_eq!(failed.unwrap_err().to_string(), "could not be reached");
}

#[tokio::test]
async fn set_is_a_release_that_has_every_disc() {
    let evidence = only(&set());
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let mut on_second = both.clone();
    on_second.media[0].is_disc = false;
    on_second.media[1].is_disc = true;
    let mut fake = known(std::slice::from_ref(&both));
    fake.discs.insert(disc_id(&SECOND), vec![on_second]);
    assert_eq!(attached(found(&evidence, &fake).await).2, "1");
    // The second disc is the first medium too.
    fake.discs.insert(disc_id(&SECOND), vec![both.clone()]);
    let same = nothing(Some("disc_id"), Misfit::Discs);
    assert_eq!(found(&evidence, &fake).await, same);
    // The first disc alone rules every release out, so the second is not
    // asked about.
    let short = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let other = nothing(Some("disc_id"), Misfit::TrackCount);
    assert_eq!(found(&evidence, &short).await, other);
    assert_eq!(*short.asked.lock().unwrap(), [disc_id(&FIRST)]);
    // Two albums may still be told apart by it.
    let more = pressing("2", "h", 1987, &[&FIRST, &SECOND]);
    let mut tie = known(&[both.clone(), more]);
    let mut on_second = both;
    on_second
        .media
        .iter_mut()
        .for_each(|of| of.is_disc = !of.is_disc);
    tie.discs.insert(disc_id(&SECOND), vec![on_second]);
    assert_eq!(attached(found(&evidence, &tie).await).2, "1");
}

#[tokio::test]
async fn release_told_of_in_two_ways_is_a_failure() {
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let of_another = pressing("1", "h", 1987, &[&FIRST]);
    let mut live = one.clone();
    live.version_notes.push("Live".to_owned());
    for other in [of_another, live] {
        for both in [[one.clone(), other.clone()], [other.clone(), one.clone()]] {
            // In one answer.
            let evidence = only(&ripped());
            found_by("", &evidence, &known(&both)).await.unwrap_err();
            // In the answers about two IDs of one disc.
            let mut rig = ripped();
            write(
                &mut rig,
                &format!("{FOLDER}/other.log"),
                log(&FIRST, 30).as_bytes(),
            );
            rig.scan();
            let [first, second] = both;
            let mut fake = known(&[first]);
            fake.discs.insert(shifted(&FIRST), vec![second]);
            found_by("", &only(&rig), &fake).await.unwrap_err();
        }
    }
    let twice = attached(found(&only(&ripped()), &known(&[one.clone(), one])).await);
    assert_eq!((twice.2.as_str(), twice.3), ("1", true));
}

#[tokio::test]
async fn medium_that_is_the_disc_has_its_tracks() {
    let mut empty = pressing("1", "g", 1987, &[&[], &FIRST]);
    let found_on = found(&only(&ripped()), &known(&[empty.clone()])).await;
    assert_eq!(found_on, nothing(Some("disc_id"), Misfit::Discs));
    empty
        .media
        .iter_mut()
        .for_each(|of| of.is_disc = !of.is_disc);
    assert!(attached(found(&only(&ripped()), &known(&[empty])).await).3);
}

#[tokio::test]
async fn edition_is_owned_only_with_every_disc_known() {
    let mut rig = set();
    let both = known(&[pressing("1", "g", 1987, &[&FIRST, &SECOND])]);
    std::fs::remove_file(rig.root().join(FOLDER).join("CD2/rip.log")).unwrap();
    rig.scan();
    let found = attached(found(&only(&rig), &both).await);
    assert_eq!((found.0, found.3), ("disc_id", false));
}

#[tokio::test]
async fn version_notes_keep_a_live_release_out() {
    let mut live = pressing("1", "g", 1987, &[&FIRST]);
    live.version_notes.push("Live".to_owned());
    let found = found(&only(&ripped()), &known(&[live])).await;
    assert_eq!(found, nothing(Some("disc_id"), Misfit::Version));
}

#[tokio::test]
async fn disc_step_that_may_only_ask_attaches_nothing() {
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let ask = "disc_id.outcome = \"ask\"";
    let found = found_by(ask, &only(&ripped()), &fake).await;
    let found = found.unwrap();
    assert_eq!(found.step, Some("disc_id"));
    assert!(matches!(found.decision, Decision::Ask(_)), "{found:?}");
}

#[test]
fn release_that_the_files_are_tagged_with_is_given() {
    let id = "00000000-0000-4000-8000-0000000000c9";
    let tag = format!("MusicBrainz Album Id\0{id}");
    let found = only(&single(&[("TXXX", &tag)], "rip.log", ""));
    let values: Vec<_> = found
        .identifiers
        .iter()
        .flatten()
        .map(|of| &of.value)
        .collect();
    assert_eq!(values, [id; 3]);
    assert_eq!(found.identifiers[0][0].scheme, "musicbrainz:release");
}

#[tokio::test]
async fn either_id_of_one_disc_will_do() {
    let mut evidence = only(&ripped());
    evidence.discs[0].ids.insert(0, "another".to_owned());
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    assert_eq!(attached(found(&evidence, &fake).await).2, "1");
    assert_eq!(fake.asked.lock().unwrap().len(), 2);
}

/// The disc, tagged with a release that `Fake` knows as this one of `songs`.
fn tagged(songs: &[Song]) -> (Evidence, Fake) {
    const TAGGED: &str = "00000000-0000-4000-8000-0000000000c9";
    let mut evidence = only(&ripped());
    for of in &mut evidence.identifiers {
        of.push(crate::identification::Identifier {
            scheme: "musicbrainz:release".to_owned(),
            value: TAGGED.to_owned(),
        });
    }
    let on_disc = pressing("1", "g", 1987, &[&FIRST]);
    let mut fake = known(std::slice::from_ref(&on_disc));
    fake.releases.push(ReleaseCredits {
        edition: ExternalId::new("musicbrainz:release", TAGGED),
        title: on_disc.title,
        album_title: None,
        version_notes: Vec::new(),
        artists: on_disc.artists,
        album_artists: on_disc.album_artists,
        pressing: on_disc.pressing,
        tracks: tracks(songs),
        credits: Vec::new(),
        links: Vec::new(),
        details: ritornel_source::Details::default(),
    });
    (evidence, fake)
}

#[tokio::test]
async fn identifier_in_the_files_comes_first() {
    let (evidence, fake) = tagged(&FIRST);
    let (step, album, edition, owned) = attached(found(&evidence, &fake).await);
    assert_eq!((step, album, owned), ("file_identifier", None, false));
    assert!(edition.ends_with("c9"));
    assert_eq!(fake.asked.lock().unwrap().len(), 1);
    // One that does not fit leaves it to the disc.
    let (evidence, fake) = tagged(&SECOND);
    assert_eq!(attached(found(&evidence, &fake).await).0, "disc_id");
}

#[tokio::test]
async fn tie_or_failure_ends_the_search() {
    let (mut evidence, mut fake) = tagged(&FIRST);
    let mut other = fake.releases[0].clone();
    other.edition.value = "other".to_owned();
    let mut identifier = evidence.identifiers[0][0].clone();
    identifier.value = other.edition.value.clone();
    evidence.identifiers[0].push(identifier);
    fake.releases.push(other);
    let tie = found(&evidence, &fake).await;
    assert_eq!(
        (tie.step, tie.decision),
        (Some("file_identifier"), Decision::Tie)
    );
    fake.broken = Some("other".to_owned());
    found_by("", &evidence, &fake).await.unwrap_err();
    assert!(!fake.asked.lock().unwrap().contains(&disc_id(&FIRST)));
}

#[tokio::test]
async fn match_to_ask_about_leaves_later_steps_to_attach() {
    let ask = "file_identifier.outcome = \"ask\"";
    let (evidence, mut fake) = tagged(&FIRST);
    let found = found_by(ask, &evidence, &fake).await;
    assert_eq!(attached(found.unwrap()).0, "disc_id");
    // Nothing later does better.
    fake.discs.clear();
    let found = found_by(ask, &evidence, &fake).await;
    let found = found.unwrap();
    assert_eq!(found.step, Some("file_identifier"));
    assert!(matches!(found.decision, Decision::Ask(_)), "{found:?}");
}

#[tokio::test]
async fn nothing_is_asked_without_enough_to_go_by() {
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let none = Evidence {
        discs: Vec::new(),
        ..only(&ripped())
    };
    assert_eq!(
        found(&none, &fake).await,
        nothing(None, Misfit::NoCandidate)
    );
    let (mut few, _) = tagged(&FIRST);
    few.album.files.pop();
    let short = nothing(Some("file_identifier"), Misfit::TooFewFiles);
    assert_eq!(found(&few, &fake).await, short);
    assert!(fake.asked.lock().unwrap().is_empty());
}

#[test]
fn library_that_has_yet_to_be_migrated_is_refused() {
    let scratch = crate::testing::Scratch::new();
    let path = crate::testing::scanned_library(scratch.path());
    let last = "DROP TRIGGER schema_migration_no_delete;
                DELETE FROM schema_migration
                WHERE version = (SELECT max(version) FROM schema_migration)";
    let connection = rusqlite::Connection::open(&path).unwrap();
    connection.execute_batch(last).unwrap();
    drop(connection);
    let refused = Releases::open(&path).unwrap_err().to_string();
    assert!(refused.contains("needs migration"), "{refused}");
}

/// The library file is read as it is, by its path, and left alone.
#[test]
fn library_is_read_in_place() {
    let scratch = crate::testing::Scratch::new();
    let path = crate::testing::scanned_library(scratch.path());
    let before = std::fs::read(&path).unwrap();
    let releases = Releases::open(&path).unwrap();
    let ids: Vec<Id> = releases.ids().collect();
    assert!(!ids.is_empty());
    assert!(ids.iter().all(|id| releases.evidence(*id).is_some()));
    assert!(releases.evidence(Id::from_bytes([9; 16])).is_none());
    assert_eq!(std::fs::read(&path).unwrap(), before);
    Releases::open(&scratch.path().join("none.db")).unwrap_err();
}

/// Ten tracks in the order of their titles, no two of one length.
const TEN: [Song; 10] = [
    ("Amber", 60),
    ("Brook", 65),
    ("Copper", 70),
    ("Dune", 75),
    ("Ember", 80),
    ("Fern", 85),
    ("Gale", 90),
    ("Harbour", 95),
    ("Iris", 100),
    ("Jetty", 105),
];

/// [`TEN`] in files without a number, found in one scan, which has them by name,
/// and logs that have them in these orders.
fn unnumbered(logs: &[&[Song]]) -> Rig {
    let mut rig = Rig::new();
    for (seed, (title, sectors)) in (1..).zip(TEN) {
        let tags = [
            ("TIT2", title),
            ("TPE1", "Moss Arcade"),
            ("TALB", "Tin Weather"),
        ];
        let bytes = aiff(sectors, seed, &tags);
        write(&mut rig, &format!("{FOLDER}/{title}.aiff"), &bytes);
    }
    for (number, songs) in (1..).zip(logs) {
        write(
            &mut rig,
            &format!("{FOLDER}/{number}.log"),
            log(songs, 0).as_bytes(),
        );
    }
    rig.scan();
    rig
}

#[tokio::test]
async fn layout_in_another_order_than_the_files_gives_no_disc() {
    let mut swapped = TEN;
    swapped.swap(8, 9);
    assert_eq!(only(&unnumbered(&[&TEN])).discs, [disc(&TEN, 0)]);
    // Nine titles in ten are in order, and every length is near enough.
    let evidence = only(&unnumbered(&[&swapped]));
    assert_eq!(evidence.discs, []);
    let fake = Fake {
        discs: BTreeMap::from([(
            disc_id(&swapped),
            vec![pressing("1", "g", 1987, &[&swapped])],
        )]),
        ..Fake::default()
    };
    let found = found(&evidence, &fake).await;
    assert_eq!((found.step, fake.asked.lock().unwrap().len()), (None, 0));
    // Two orders contradict each other, and neither is taken.
    for logs in [[&TEN, &swapped], [&swapped, &TEN]] {
        let logs = logs.map(|songs| &songs[..]);
        assert_eq!(only(&unnumbered(&logs)).discs, []);
    }
}

#[test]
fn retired_file_is_not_the_albums() {
    let mut rig = ripped();
    // Another song takes its place, on another album.
    let tags = [
        ("TIT2", "Vane"),
        ("TPE1", "Fern Depot"),
        ("TALB", "Copper Hours"),
    ];
    let path = format!("{FOLDER}/03 Relay.aiff");
    write(&mut rig, &path, &aiff(400, 99, &tags));
    rig.scan();
    let retired = "SELECT count(*) FROM source_item WHERE retired_at_ms IS NOT NULL";
    assert_eq!(rig.one(retired), "1");
    assert_eq!(evidence(&rig)["Tin Weather"].album.files.len(), 2);
}

/// Evidence that carries these identifiers on every file, and no disc.
fn carrying(identifiers: &[(&str, &str)]) -> Evidence {
    let mut evidence = only(&ripped());
    evidence.discs.clear();
    for of in &mut evidence.identifiers {
        let all = identifiers.iter().map(|(scheme, value)| Identifier {
            scheme: (*scheme).to_owned(),
            value: (*value).to_owned(),
        });
        of.extend(all);
    }
    evidence
}

const MUSICBRAINZ: &str = "musicbrainz:release";

/// The release that [`tagged`] tags the files with, by other identifiers.
fn releases(values: &[&str]) -> Fake {
    let one = tagged(&FIRST).1.releases.remove(0);
    let releases = values.iter().map(|value| ReleaseCredits {
        edition: ExternalId::new(MUSICBRAINZ, *value),
        ..one.clone()
    });
    Fake {
        releases: releases.collect(),
        ..Fake::default()
    }
}

#[tokio::test]
async fn identifiers_left_untried_leave_a_match_to_ask_about() {
    let ids = ["a", "b", "c", "d", "e"];
    let carried = ids.map(|id| (MUSICBRAINZ, id));
    let fake = releases(&["a"]);
    let few = found(&carrying(&carried[..4]), &fake).await;
    assert!(matches!(few.decision, Decision::Attach(_)), "{few:?}");
    let many = found(&carrying(&carried), &fake).await;
    assert!(matches!(many.decision, Decision::Ask(_)), "{many:?}");
}

#[tokio::test]
async fn identifiers_that_no_service_takes_are_no_tries() {
    let mut carried = vec![(MUSICBRAINZ, UNUSABLE)];
    carried.extend(["1", "2", "3", "4"].map(|id| ("discogs:release", id)));
    carried.push((MUSICBRAINZ, "a"));
    let (evidence, fake) = (carrying(&carried), releases(&["a"]));
    let discogs_first = "file_identifier.schemes = [\"discogs:release\", \"musicbrainz:release\"]";
    let found = found_by(discogs_first, &evidence, &fake).await.unwrap();
    assert_eq!(attached(found).2, "a");
    assert_eq!(*fake.asked.lock().unwrap(), ["a"]);
}

#[tokio::test]
async fn two_accounts_of_one_tagged_release_are_a_failure() {
    let evidence = carrying(&[(MUSICBRAINZ, "a"), (MUSICBRAINZ, "b")]);
    // Both are now known as one.
    let mut fake = releases(&["c", "c"]);
    fake.merged = true;
    assert_eq!(attached(found(&evidence, &fake).await).2, "c");
    fake.releases[1].version_notes.push("Live".to_owned());
    found_by("", &evidence, &fake).await.unwrap_err();
    fake.releases.reverse();
    found_by("", &evidence, &fake).await.unwrap_err();
}

#[test]
fn disc_that_two_logs_agree_on_is_known_once() {
    let mut rig = ripped();
    for path in ["again.log", "Misc/rip.log", "../rip.log"] {
        let path = format!("{FOLDER}/{path}").replace("Tin Weather/../", "");
        write(&mut rig, &path, log(&FIRST, 0).as_bytes());
    }
    rig.scan();
    assert_eq!(only(&rig).discs, [disc(&FIRST, 0)]);
}

#[test]
fn files_without_numbers_are_in_the_order_they_were_found() {
    let mut rig = Rig::new();
    // By name in one scan, and after those of the scans before.
    for (seed, found) in [(1, &["Brook", "Dune"][..]), (9, &["Copper", "Amber"])] {
        for (more, title) in (0..).zip(found) {
            let bytes = aiff(
                75 + 5 * (seed + more),
                seed + more,
                &[("TALB", "Tin Weather")],
            );
            write(&mut rig, &format!("a/{title}.aiff"), &bytes);
        }
        rig.scan();
    }
    let files = only(&rig).album.files;
    let titles: Vec<_> = files.iter().map(|of| of.title.as_str()).collect();
    assert_eq!(titles, ["Brook", "Dune", "Amber", "Copper"]);
}

#[tokio::test]
async fn discs_without_numbers_in_one_folder_fit_nothing() {
    let mut rig = Rig::new();
    for (name, songs, seed) in [("1", FIRST, 10), ("2", SECOND, 20)] {
        files(&mut rig, "a", &songs, seed, &[("TALB", "Tin Weather")]);
        write(
            &mut rig,
            &format!("a/{name}.log"),
            log(&songs, 0).as_bytes(),
        );
    }
    rig.scan();
    // Their tracks take turns, and each log has its own in order.
    let evidence = only(&rig);
    let places: Vec<_> = evidence.discs.iter().map(|of| of.files.clone()).collect();
    assert_eq!(places, [[0, 3, 5], [1, 2, 4]]);
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST, &SECOND])]);
    let found = found(&evidence, &fake).await;
    assert!(matches!(found.decision, Decision::Nothing(_)), "{found:?}");
}
