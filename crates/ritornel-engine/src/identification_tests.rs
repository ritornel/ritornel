//! Identification of an invented library: what each release is identified by,
//! and what the steps make of a source's answers. See
//! docs/internals/identification.md.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ritornel_catalog::identification::{Disc, Evidence};
use ritornel_domain::identify::Misfit;
use ritornel_domain::layout::Toc;
use ritornel_source::{
    AlbumReleases, AlbumSource, BoxFuture, CloseReleases, Contributor, CreditDescription,
    CreditSource, Description, DiscRelease, DiscSource, Error, ExternalId, FoundRelease, Medium,
    Pressing, Priority, ReleaseCredits, Track, TrackKind,
};

use crate::Id;
use crate::identification::{
    Checked, Decision, DecisionOutcome, Failed, Identified, Identifier, Mark, Policy, Releases,
    Services, StoredDecision, Versions, check, identify,
};
use crate::proposal_tests::{aiff, write};
use crate::scan_tests::Rig;

mod artist_pictures;
mod by_hand;
mod candidates;
mod copies;
mod credits;
mod layouts;
mod list_size;
mod one_release;
mod refused_covers;
mod search;
mod state;
mod suggested_covers;
mod tiers;

const FOLDER: &str = "Moss Arcade/Tin Weather";

/// A track of the invented album: its title and its sectors.
type Song = (&'static str, u32);

const FIRST: [Song; 3] = [("Paper Tides", 75), ("Low Sun", 120), ("Relay", 90)];
const SECOND: [Song; 3] = [("Harbour", 105), ("Quarry Road", 60), ("Vane", 150)];

/// The table of contents of these tracks, the first starting at `start`.
fn toc(songs: &[Song], start: u64) -> Toc {
    let mut starts = vec![start];
    for (_, sectors) in songs {
        starts.push(starts.last().unwrap() + u64::from(*sectors));
    }
    let lead_out = starts.pop().unwrap();
    Toc { starts, lead_out }
}

fn disc_id(songs: &[Song]) -> String {
    toc(songs, 0).disc_id().unwrap()
}

/// The disc ID when the first track starts 30 sectors later.
fn shifted(songs: &[Song]) -> String {
    toc(songs, 30).disc_id().unwrap()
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
        tocs: vec![toc(songs, 0)],
        gapless: false,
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
    one_release::both_ways(&rig.library);
    let releases = rig.library.read(Releases::read).unwrap();
    let mut all = BTreeMap::new();
    for of in releases.ids().map(|id| releases.evidence(id).unwrap()) {
        let had = all.insert(of.album.names[0].clone(), of);
        assert!(had.is_none(), "two releases of one name: {had:?}");
    }
    all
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
    assert_eq!((found.discs.len(), found.discs[0].tocs.len()), (1, 2));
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
fn release_that_misses_a_file_has_no_evidence() {
    let mut rig = ripped();
    std::fs::remove_file(rig.root().join(FOLDER).join("03 Relay.aiff")).unwrap();
    rig.scan();
    assert_eq!(evidence(&rig), BTreeMap::new());
}

/// A source with the answers a test gives it. It fails about the disc
/// `broken`, and knows no other.
#[derive(Debug, Default)]
struct Fake {
    discs: BTreeMap<String, Vec<DiscRelease>>,
    /// Those close to a table of contents, by the ID of its disc.
    close: BTreeMap<String, Vec<DiscRelease>>,
    /// The discs for which it may have more close releases than it says.
    cut_off: Vec<String>,
    releases: Vec<ReleaseCredits>,
    /// Those that a search finds, whatever for.
    found: Vec<FoundRelease>,
    /// The editions of each album.
    albums: BTreeMap<String, Vec<DiscRelease>>,
    broken: Option<String>,
    /// Whether it answers with its releases in turn, whatever is asked for, as
    /// a service does that has made one release of several.
    merged: bool,
    /// Whether it is a listener who asks.
    interactive: bool,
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
    supplies: &[],
    reader_version: 1,
};

impl Fake {
    fn ask(&self, id: &str, priority: Priority) -> Result<(), Error> {
        assert_eq!(priority == Priority::Interactive, self.interactive);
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

    fn close_releases<'a>(
        &'a self,
        toc: &'a ritornel_source::Toc,
        priority: Priority,
    ) -> BoxFuture<'a, Result<CloseReleases, Error>> {
        Box::pin(async move {
            let (starts, lead_out) = (toc.starts.clone(), toc.lead_out);
            let disc_id = Toc { starts, lead_out }.disc_id().unwrap();
            self.ask(&format!("close to {disc_id}"), priority)?;
            Ok(CloseReleases {
                releases: self.close.get(&disc_id).cloned().unwrap_or_default(),
                complete: !self.cut_off.contains(&disc_id),
            })
        })
    }
}

impl AlbumSource for Fake {
    fn description(&self) -> &'static Description {
        &FAKE
    }

    fn takes_album(&self, album: &ExternalId) -> bool {
        album.scheme == "musicbrainz:release-group"
    }

    fn search_releases<'a>(
        &'a self,
        artist: &'a str,
        title: &'a str,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Vec<FoundRelease>, Error>> {
        Box::pin(async move {
            self.ask(&format!("search {title} by {artist}"), priority)?;
            Ok(self.found.clone())
        })
    }

    fn album_releases<'a>(
        &'a self,
        album: &'a ExternalId,
        offset: u32,
        priority: Priority,
    ) -> BoxFuture<'a, Result<Option<AlbumReleases>, Error>> {
        Box::pin(async move {
            let after = match offset {
                0 => String::new(),
                _ => format!(" after {offset}"),
            };
            self.ask(&format!("editions of {}{after}", album.value), priority)?;
            let all = self.albums.get(&album.value);
            Ok(all.map(|all| AlbumReleases {
                releases: all.iter().skip(offset as usize).take(25).cloned().collect(),
                offset,
                count: all.len() as u32,
            }))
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
        disambiguation: None,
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

/// A source that knows no disc by its ID, and these to be close to each of
/// the discs of [`FIRST`] and [`SECOND`].
fn close(releases: &[DiscRelease]) -> Fake {
    let mut releases = releases.to_vec();
    for release in &mut releases {
        release.media.iter_mut().for_each(|of| of.is_disc = false);
    }
    let of = |songs: &[Song]| (disc_id(songs), releases.clone());
    Fake {
        close: BTreeMap::from([of(&FIRST), of(&SECOND)]),
        ..Fake::default()
    }
}

fn known(releases: &[DiscRelease]) -> Fake {
    Fake {
        discs: BTreeMap::from([(disc_id(&FIRST), releases.to_vec())]),
        ..Fake::default()
    }
}

/// The shipped policy, but that each step may attach and that no name is searched
/// for, with `overrides`.
fn attaching(overrides: &str) -> Policy {
    let steps = ["file_identifier", "disc_id", "toc"];
    let given = |step: &&&str| overrides.contains(&format!("{step}.outcome"));
    let may: String = steps
        .iter()
        .filter(|step| !given(step))
        .map(|step| format!("{step}.outcome = \"attach\"\n"))
        .collect();
    let policy = format!("{may}search.on = false\n{overrides}");
    Policy::effective(&policy.parse().unwrap()).unwrap()
}

/// What comes of identifying by `overrides` of a policy that attaches.
async fn found_by(overrides: &str, evidence: &Evidence, fake: &Fake) -> Result<Identified, Failed> {
    by(&attaching(overrides), evidence, fake).await
}

async fn by(policy: &Policy, evidence: &Evidence, fake: &Fake) -> Result<Identified, Failed> {
    let services = Services {
        releases: &[fake],
        discs: fake,
        albums: fake,
    };
    identify(evidence, policy, services, &mut 0, &mut Vec::new()).await
}

async fn found(evidence: &Evidence, fake: &Fake) -> Identified {
    found_by("", evidence, fake).await.unwrap()
}

/// The step, and the album and edition of what was attached.
fn attached(found: Identified) -> (&'static str, Option<String>, String) {
    let Decision::Attach(of) = found.decision else {
        panic!("{found:?}");
    };
    let album = of.found.album.map(|album| album.value);
    let edition = of.found.edition.unwrap().value;
    (found.step.unwrap(), album, edition)
}

/// The step that ended in a tie, and the releases of it.
fn tied(found: Identified) -> (&'static str, Vec<String>) {
    let Decision::Tie(of) = found.decision else {
        panic!("{found:?}");
    };
    let releases = of.into_iter().map(|of| of.edition.unwrap().value);
    (found.step.unwrap(), releases.collect())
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
    assert_eq!(one, ("disc_id", Some("g".to_owned()), "1".to_owned()));
    let two = attached(found(&evidence, &known(&[later, first])).await);
    assert_eq!(two, ("disc_id", Some("g".to_owned()), "2".to_owned()));
}

/// The files have the name the artist goes by, and the disc an older one.
#[tokio::test]
async fn artist_credited_by_another_name_fits() {
    let mut release = pressing("1", "g", 1987, &[&FIRST]);
    for of in [&mut release.artists, &mut release.album_artists] {
        of[0].name = "The Quill Brothers".to_owned();
    }
    let evidence = only(&ripped());
    let stranger = found(&evidence, &known(std::slice::from_ref(&release))).await;
    assert_eq!(stranger, nothing(Some("disc_id"), Misfit::Artist));
    release.artists[0].own_name = Some("Moss Arcade".to_owned());
    let found = found(&evidence, &known(&[release])).await;
    assert_eq!(attached(found).0, "disc_id");
}

/// The source has a credited artist for nobody in particular, by a name much
/// like that of the files' artist.
#[tokio::test]
async fn own_name_of_nobody_fits_no_artist() {
    let mut release = pressing("1", "g", 1987, &[&FIRST]);
    for of in [&mut release.artists, &mut release.album_artists] {
        of[0].name = "Guest Ensemble".to_owned();
        of[0].own_name = Some("[unknown]".to_owned());
        of[0].placeholder = true;
    }
    let mut evidence = only(&ripped());
    for file in &mut evidence.album.files {
        file.artist = "The Unknowns".to_owned();
    }
    let missed = found(&evidence, &known(std::slice::from_ref(&release))).await;
    assert_eq!(missed, nothing(Some("disc_id"), Misfit::Artist));
    // Files with the credited name still fit.
    for file in &mut evidence.album.files {
        file.artist = "Guest Ensemble".to_owned();
    }
    let found = found(&evidence, &known(&[release])).await;
    assert_eq!(attached(found).0, "disc_id");
}

#[tokio::test]
async fn two_albums_on_a_disc_attach_neither() {
    let two = ["g", "h"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    let found = found(&only(&ripped()), &known(&two)).await;
    assert_eq!(
        tied(found),
        ("disc_id", vec!["g".to_owned(), "h".to_owned()])
    );
}

#[tokio::test]
async fn failure_is_told_from_an_unknown_disc() {
    let evidence = only(&ripped());
    let mut fake = Fake::default();
    let unknown = nothing(Some("toc"), Misfit::NoCandidate);
    assert_eq!(found(&evidence, &fake).await, unknown);
    fake.broken = Some(disc_id(&FIRST));
    let failed = found_by("", &evidence, &fake).await.unwrap_err();
    assert_eq!(failed.step, "disc_id");
    assert_eq!(failed.error.to_string(), "could not be reached");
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
    assert_eq!(twice.2, "1");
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
    let found = attached(found(&only(&ripped()), &known(&[empty])).await);
    assert_eq!(found.2, "1");
}

#[tokio::test]
async fn set_with_one_disc_known_is_attached() {
    let mut rig = set();
    let both = known(&[pressing("1", "g", 1987, &[&FIRST, &SECOND])]);
    std::fs::remove_file(rig.root().join(FOLDER).join("CD2/rip.log")).unwrap();
    rig.scan();
    let found = attached(found(&only(&rig), &both).await);
    assert_eq!((found.0, found.2.as_str()), ("disc_id", "1"));
}

#[tokio::test]
async fn titles_keep_a_live_release_out_where_notes_do_not() {
    let live = |change: fn(&mut DiscRelease)| {
        let mut live = pressing("1", "g", 1987, &[&FIRST]);
        live.version_notes.push("Live".to_owned());
        change(&mut live);
        known(&[live])
    };
    let evidence = only(&ripped());
    let noted = found(&evidence, &live(|_| {})).await;
    assert_eq!(attached(noted).0, "disc_id");
    let version = nothing(Some("disc_id"), Misfit::Version);
    let titled = live(|of| of.title.push_str(" (Live)"));
    assert_eq!(found(&evidence, &titled).await, version);
    // Nor does a note say little when a length could say more.
    let unknown = live(|of| of.media[0].tracks[1].length = None);
    assert_eq!(found(&evidence, &unknown).await, version);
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
    evidence.discs[0].tocs.insert(0, toc(&SECOND, 0));
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    assert_eq!(attached(found(&evidence, &fake).await).2, "1");
    assert_eq!(fake.asked.lock().unwrap().len(), 2);
}

/// The release that [`tagged`] tags the files with.
const TAGGED: &str = "00000000-0000-4000-8000-0000000000c9";

/// The disc, tagged with a release that `Fake` knows as this one of `songs`.
fn tagged(songs: &[Song]) -> (Evidence, Fake) {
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
        album: Some(ExternalId::new("musicbrainz:release-group", "g")),
        title: on_disc.title,
        album_title: None,
        version_notes: Vec::new(),
        disambiguation: None,
        artists: on_disc.artists,
        album_artists: on_disc.album_artists,
        pressing: on_disc.pressing,
        tracks: tracks(songs),
        disc_tracks: Vec::new(),
        credits: Vec::new(),
        links: Vec::new(),
        details: ritornel_source::Details::default(),
    });
    (evidence, fake)
}

#[tokio::test]
async fn identifier_in_the_files_comes_first() {
    let (evidence, fake) = tagged(&FIRST);
    let (step, album, edition) = attached(found(&evidence, &fake).await);
    assert_eq!((step, album), ("file_identifier", Some("g".to_owned())));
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
    let (step, releases) = tied(tie);
    assert_eq!((step, releases.len()), ("file_identifier", 2));
    fake.broken = Some("other".to_owned());
    found_by("", &evidence, &fake).await.unwrap_err();
    assert!(!fake.asked.lock().unwrap().contains(&disc_id(&FIRST)));
}

#[tokio::test]
async fn nothing_is_asked_without_enough_to_go_by() {
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let none = Evidence {
        discs: Vec::new(),
        ..only(&ripped())
    };
    assert_eq!(found(&none, &fake).await, nothing(None, Misfit::NoEvidence));
    let mut few = only(&ripped());
    few.album.files.pop();
    let short = nothing(Some("toc"), Misfit::TooFewFiles);
    assert_eq!(found(&few, &fake).await, short);
    assert!(fake.asked.lock().unwrap().is_empty());
}

/// A single is told by the release ID in its tags, and by nothing else.
#[tokio::test]
async fn single_is_looked_up_by_its_identifier_alone() {
    for songs in [&FIRST[..1], &FIRST[..2]] {
        let (mut single, fake) = tagged(songs);
        single.album.files.truncate(songs.len());
        single.identifiers.truncate(songs.len());
        let (step, _, edition) = attached(found(&single, &fake).await);
        assert_eq!((step, &*edition), ("file_identifier", TAG));
        assert_eq!(fake.asked.lock().unwrap().len(), 1);
        // The fit test still decides.
        let (_, other) = tagged(&SECOND[..songs.len()]);
        let refused = found(&single, &other).await;
        assert_eq!(refused.step, Some("file_identifier"));
        let Decision::Nothing(misfit) = refused.decision else {
            panic!("{refused:?}");
        };
        assert!(misfit > Misfit::TooFewFiles, "{misfit:?}");
    }
}

/// The order in which the policy names the steps is the one they are tried in.
#[tokio::test]
async fn steps_are_tried_in_the_order_of_the_policy() {
    let (evidence, fake) = tagged(&FIRST);
    let order = "order = [\"disc_id\", \"file_identifier\", \"toc\"]";
    let by = async |policy: &str| {
        let found = found_by(policy, &evidence, &fake).await.unwrap();
        attached(found).0
    };
    assert_eq!(by("").await, "file_identifier");
    assert_eq!(by(order).await, "disc_id");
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

/// The library as the version before this table left it: what later versions
/// have otherwise is dropped, and made as it was then, with nothing in it.
fn library_of_version_2(dir: &std::path::Path) -> std::path::PathBuf {
    let path = crate::testing::scanned_library(dir);
    let connection = rusqlite::Connection::open(&path).unwrap();
    let clock = crate::testing::FixedClock::at(0);
    let mut before = rusqlite::Connection::open_in_memory().unwrap();
    crate::migrate::run(&mut before, &crate::migrate::LIBRARY[..2], &clock).unwrap();
    // The tables come first, before what is on them.
    let schema = |of: &rusqlite::Connection| -> Vec<(String, String)> {
        let mut all = of
            .prepare(
                "SELECT format('%s %s', type, name), sql FROM sqlite_schema
                 WHERE sql IS NOT NULL AND name NOT LIKE 'sqlite_%'
                 ORDER BY type <> 'table', name",
            )
            .unwrap();
        let all = all.query_map([], |row| Ok((row.get(0)?, row.get(1)?)));
        all.unwrap().collect::<Result<_, _>>().unwrap()
    };
    let then = schema(&before);
    let ledger = "DROP TRIGGER schema_migration_no_delete;
                  DELETE FROM schema_migration WHERE version > 2;";
    connection.execute_batch(ledger).unwrap();
    for (name, _) in schema(&connection).iter().filter(|of| !then.contains(of)) {
        let drop = name.replacen(' ', " IF EXISTS ", 1);
        connection.execute_batch(&format!("DROP {drop}")).unwrap();
    }
    let left = schema(&connection);
    for (_, sql) in then.iter().filter(|of| !left.contains(of)) {
        connection.execute_batch(sql).unwrap();
    }
    assert_eq!(schema(&connection), then);
    path
}

/// Every row of every table but the ledger, as text.
fn rows(path: &std::path::Path) -> BTreeMap<String, Vec<String>> {
    let connection = rusqlite::Connection::open(path).unwrap();
    let mut names = connection
        .prepare(
            "SELECT name FROM sqlite_schema
             WHERE type = 'table' AND name <> 'schema_migration' AND name NOT LIKE 'sqlite_%'
               AND name NOT LIKE 'search_text%'",
        )
        .unwrap();
    let names = names.query_map([], |row| row.get::<_, String>(0)).unwrap();
    let all = names.map(|name| {
        let name = name.unwrap();
        let mut of = connection
            .prepare(&format!("SELECT * FROM {name}"))
            .unwrap();
        let columns = of.column_count();
        let of = of.query_map([], |row| {
            let values = (0..columns).map(|at| row.get::<_, rusqlite::types::Value>(at));
            Ok(format!("{:?}", values.collect::<Result<Vec<_>, _>>()?))
        });
        let mut rows: Vec<String> = of.unwrap().collect::<Result<_, _>>().unwrap();
        rows.sort();
        (name, rows)
    });
    all.collect()
}

#[test]
fn library_gains_an_empty_table_and_nothing_else() {
    let scratch = crate::testing::Scratch::new();
    let path = library_of_version_2(scratch.path());
    let mut connection = rusqlite::Connection::open(&path).unwrap();
    // The listener's answers, one of them taken back, and a gap in the IDs.
    connection
        .execute_batch(
            "INSERT INTO curation_decision
               (id, public_uuid, kind, decision_origin, actor_kind, record, withdraws_id,
                decided_at_ms, rev)
             VALUES (3, randomblob(16), 'decline', 'actor', 'person', '{\"a\": 1}', NULL, 5, 1),
                    (4, randomblob(16), 'confirm', 'resolver', NULL, '{}', NULL, 6, 1),
                    (9, randomblob(16), 'withdraw', 'actor', 'agent', '{}', 3, 7, 1);",
        )
        .unwrap();
    let before = rows(&path);
    assert_eq!(
        (before["source_item"].len(), before["release"].len()),
        (2, 2)
    );
    assert_eq!(before["curation_decision"].len(), 3);
    let clock = crate::testing::FixedClock::at(0);
    let this = &crate::migrate::LIBRARY[..3];
    let done = crate::migrate::run(&mut connection, this, &clock).unwrap();
    assert_eq!((done.applied, done.version), (1, 3));
    let mut after = rows(&path);
    for table in ["release_identification", "credit_document", "credit_album"] {
        assert_eq!(after.remove(table), Some(Vec::new()), "{table}");
    }
    assert_eq!(after, before);
    crate::migrate::run(&mut connection, crate::migrate::LIBRARY, &clock).unwrap();
    assert!(Releases::open(&path).unwrap().ids().next().is_some());
}

/// What only reads takes a library that has yet to be migrated as it did
/// before, and leaves it at its version.
#[test]
fn library_before_this_table_is_read_and_not_changed() {
    use crate::backup::{self, Database};
    let scratch = crate::testing::Scratch::new();
    let path = library_of_version_2(scratch.path());
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(backup::recorded_schema(&path).unwrap(), Some(2));
    let to = crate::LIBRARY_SCHEMA_VERSION;
    let pending = backup::pending_migrations(&path, Database::Library).unwrap();
    assert_eq!(pending, Some(backup::Pending { from: 2, to }));
    let copy = scratch.path().join("copy.db");
    backup::copy_database(&path, &copy).unwrap();
    assert_eq!(backup::recorded_schema(&copy).unwrap(), Some(2));
    let refused = Releases::open(&path).unwrap_err().to_string();
    assert!(refused.contains("needs migration"), "{refused}");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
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

fn asked(fake: &Fake) -> Vec<String> {
    fake.asked.lock().unwrap().clone()
}

#[tokio::test]
async fn release_close_to_an_unknown_disc_attaches() {
    let evidence = only(&ripped());
    let one = pressing("2", "g", 1987, &[&FIRST]);
    let fake = close(std::slice::from_ref(&one));
    let said = attached(found(&evidence, &fake).await);
    assert_eq!(said, ("toc", Some("g".to_owned()), "2".to_owned()));
    let first = disc_id(&FIRST);
    assert_eq!(asked(&fake), [first.clone(), format!("close to {first}")]);
    // Several pressings, and a stranger of the same lengths.
    let mut stranger = pressing("0", "h", 1950, &[&FIRST]);
    stranger.title = "Copper Hours".to_owned();
    let fake = close(&[stranger.clone(), one, pressing("1", "g", 1991, &[&FIRST])]);
    assert_eq!(attached(found(&evidence, &fake).await).2, "2");
    let alone = found(&evidence, &close(&[stranger])).await;
    assert_eq!(alone, nothing(Some("toc"), Misfit::Album));
}

#[tokio::test]
async fn two_albums_close_to_a_disc_are_a_tie() {
    let two = ["g", "h"].map(|album| pressing(album, album, 1987, &[&FIRST]));
    let found = found(&only(&ripped()), &close(&two)).await;
    assert_eq!(tied(found).0, "toc");
}

#[tokio::test]
async fn toc_is_tried_only_when_nothing_was_found_before() {
    let evidence = only(&ripped());
    let good = pressing("1", "g", 1987, &[&FIRST]);
    let mut other = pressing("2", "h", 1987, &[&FIRST]);
    let tie = [good.clone(), other.clone()];
    other.title = "Copper Hours".to_owned();
    for (by_id, expected) in [
        (tie.to_vec(), "disc_id"),
        (vec![good.clone()], "disc_id"),
        // One that does not fit was found all the same.
        (vec![other], "disc_id"),
        (vec![], "toc"),
    ] {
        let mut fake = close(std::slice::from_ref(&good));
        fake.discs.insert(disc_id(&FIRST), by_id);
        assert_eq!(found(&evidence, &fake).await.step, Some(expected));
        assert_eq!(asked(&fake).len() == 2, expected == "toc", "{fake:?}");
    }
    // Nor after a tagged release that does not fit, unless the policy says so.
    let (evidence, mut fake) = tagged(&SECOND);
    fake.discs.clear();
    fake.close = close(&[good]).close;
    let first = found(&evidence, &fake).await;
    assert_eq!(first, nothing(Some("file_identifier"), Misfit::Titles));
    let after_all = "toc.only_without_candidate = false";
    let found = found_by(after_all, &evidence, &fake).await.unwrap();
    assert_eq!(attached(found).0, "toc");
}

#[tokio::test]
async fn known_disc_of_a_set_keeps_the_toc_out_in_any_order() {
    let evidence = only(&set());
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let mut on_second = both.clone();
    on_second
        .media
        .iter_mut()
        .for_each(|of| of.is_disc = !of.is_disc);
    for (songs, release) in [(&FIRST, both.clone()), (&SECOND, on_second)] {
        let mut fake = close(std::slice::from_ref(&both));
        fake.discs.insert(disc_id(songs), vec![release]);
        let found = found(&evidence, &fake).await;
        assert_eq!(found, nothing(Some("disc_id"), Misfit::Discs));
    }
}

#[tokio::test]
async fn set_close_to_its_discs_has_each_as_a_medium() {
    let evidence = only(&set());
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let fake = close(std::slice::from_ref(&both));
    assert_eq!(attached(found(&evidence, &fake).await).0, "toc");
    // The first disc's answer holds it, so the second is not asked about.
    let (first, second) = (disc_id(&FIRST), disc_id(&SECOND));
    let close_to = |id: &str| format!("close to {id}");
    let expected = [first.clone(), second.clone(), close_to(&first)];
    assert_eq!(asked(&fake), expected);
    // Only the second disc's answer does.
    let mut fake = close(std::slice::from_ref(&both));
    let stranger = close(&[pressing("9", "h", 1950, &[&FIRST])]);
    fake.close
        .insert(first.clone(), stranger.close[&first].clone());
    assert_eq!(attached(found(&evidence, &fake).await).2, "1");
    assert_eq!(asked(&fake).last().unwrap(), &close_to(&second));
    // All six tracks on one medium are no two discs.
    let songs: Vec<Song> = FIRST.iter().chain(&SECOND).copied().collect();
    let one = pressing("1", "g", 1987, &[&songs]);
    // Nor is a disc whose tracks are on two media.
    let split = pressing("1", "g", 1987, &[&FIRST, &SECOND[..1], &SECOND[1..]]);
    for other in [one, split] {
        let found = found(&evidence, &close(&[other])).await;
        assert_eq!(found, nothing(Some("toc"), Misfit::Discs));
    }
}

#[tokio::test]
async fn failed_lookup_by_toc_is_no_nothing() {
    let fake = Fake {
        broken: Some(format!("close to {}", disc_id(&FIRST))),
        ..Fake::default()
    };
    let failed = found_by("", &only(&ripped()), &fake).await.unwrap_err();
    assert_eq!(failed.step, "toc");
    assert_eq!(failed.error.to_string(), "could not be reached");
}

#[tokio::test]
async fn incomplete_answer_suggests_and_never_attaches() {
    let evidence = only(&ripped());
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let cut_off = |releases: &[DiscRelease]| Fake {
        cut_off: vec![disc_id(&FIRST)],
        ..close(releases)
    };
    let asked_about = found(&evidence, &cut_off(std::slice::from_ref(&one))).await;
    let Decision::Ask(of) = asked_about.decision else {
        panic!("{asked_about:?}");
    };
    assert_eq!((asked_about.step, of.complete), (Some("toc"), false));
    // Two albums are a tie, and one that does not fit is nothing.
    let mut other = pressing("2", "h", 1987, &[&FIRST]);
    let tie = found(&evidence, &cut_off(&[one, other.clone()])).await;
    assert_eq!(tied(tie).0, "toc");
    other.title = "Copper Hours".to_owned();
    let none = found(&evidence, &cut_off(&[other])).await;
    assert_eq!(none, nothing(Some("toc"), Misfit::Album));
}

/// By the policy file itself, with nothing laid over it.
#[tokio::test]
async fn shipped_policy_attaches_what_an_id_names_and_suggests_the_rest() {
    let shipped = Policy::shipped().unwrap();
    let ripped = only(&ripped());
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let one = std::slice::from_ref(&one);
    let cut_off = Fake {
        cut_off: vec![disc_id(&FIRST)],
        ..close(one)
    };
    let (named, tagged) = tagged(&FIRST);
    // More IDs than are looked up, so another may fit as well.
    let many = carrying(&["a", "b", "c", "d", "e"].map(|id| (MUSICBRAINZ, id)));
    for (evidence, fake, step, attaches, reason) in [
        (&named, &tagged, "file_identifier", true, None),
        (&ripped, &known(one), "disc_id", true, None),
        (&ripped, &close(one), "toc", false, None),
        (&ripped, &cut_off, "toc", false, Some("incomplete_answer")),
        (
            &many,
            &releases(&["a"]),
            "file_identifier",
            false,
            Some("incomplete_answer"),
        ),
    ] {
        let decision = decided_by(&shipped, evidence, fake).await;
        let outcome = if attaches {
            DecisionOutcome::Attached
        } else {
            DecisionOutcome::Suggested
        };
        assert_eq!(
            (decision.step.as_deref(), decision.outcome),
            (Some(step), outcome)
        );
        assert_eq!(decision.reason.as_deref(), reason, "{step}");
    }
}

#[tokio::test]
async fn answer_that_the_release_is_in_says_whether_it_is_complete() {
    let evidence = only(&set());
    let both = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    let (first, second) = (disc_id(&FIRST), disc_id(&SECOND));
    // Only the second disc's answer has it.
    for (cut_off, attaches) in [(&first, true), (&second, false)] {
        let mut fake = close(std::slice::from_ref(&both));
        fake.close.remove(&first);
        fake.cut_off.push(cut_off.clone());
        let found = found(&evidence, &fake).await;
        assert_eq!(matches!(found.decision, Decision::Attach(_)), attaches);
        assert_eq!(matches!(found.decision, Decision::Ask(_)), !attaches);
    }
}

#[tokio::test]
async fn identifier_that_no_service_knows_is_no_evidence() {
    let (mut evidence, fake) = tagged(&FIRST);
    evidence.discs.clear();
    for of in evidence.identifiers.iter_mut().flatten() {
        of.scheme = "discogs:release".to_owned();
    }
    assert_eq!(
        found(&evidence, &fake).await,
        nothing(None, Misfit::NoEvidence)
    );
    assert!(asked(&fake).is_empty());
}

#[tokio::test]
async fn answers_about_two_discs_that_differ_are_a_failure() {
    // A stranger that does not fit, told of in two ways.
    let mut stranger = pressing("1", "g", 1987, &[&FIRST, &SECOND]);
    stranger.title = "Copper Hours".to_owned();
    let mut fake = close(std::slice::from_ref(&stranger));
    stranger.version_notes.push("Live".to_owned());
    let other = close(&[stranger]).close[&disc_id(&SECOND)].clone();
    fake.close.insert(disc_id(&SECOND), other);
    let failed = found_by("", &only(&set()), &fake).await;
    assert!(failed.is_err(), "{failed:?}");
}

/// Puts a CUE sheet of the first disc, called `title`, at this path. Its files
/// are in `folder`, as the sheet has it.
fn put_sheet(rig: &mut Rig, path: &str, folder: &str, title: &str) {
    let mut sheet = format!("PERFORMER \"Moss Arcade\"\nTITLE \"{title}\"\n");
    for (number, (song, _)) in (1..).zip(FIRST) {
        sheet.push_str(&format!(
            "FILE \"{folder}{number:0>2} {song}.aiff\" WAVE\n  TRACK {number:0>2} AUDIO\n    \
             INDEX 01 00:00:00\n"
        ));
    }
    write(rig, &format!("{FOLDER}/{path}"), sheet.as_bytes());
}

#[tokio::test]
async fn cue_sheets_title_is_no_name_of_the_album() {
    const FULL: &str = "Tin Weather and Other Songs (Heatwave)";
    for (tag, title, sheets) in [
        ("Tin", FULL, &[("a.cue", "", FULL)][..]),
        // A sheet for the files of another folder.
        ("Tin", FULL, &[("Misc/a.cue", "../Copper Hours/", FULL)]),
        // Two titles that differ only in a note.
        (
            "Tin",
            FULL,
            &[
                ("a.cue", "", FULL),
                ("b.cue", "", "Tin Weather and Other Songs (Wavelength)"),
            ],
        ),
        // A tag that is only a sign.
        (
            "&",
            "And Other Weather",
            &[("a.cue", "", "And Other Weather")],
        ),
    ] {
        let mut rig = Rig::new();
        files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", tag)]);
        for (path, folder, title) in sheets {
            put_sheet(&mut rig, path, folder, title);
        }
        rig.scan();
        let evidence = only(&rig);
        assert_eq!(evidence.album.names, [tag]);
        assert_eq!(evidence.discs, [disc(&FIRST, 0)], "{sheets:?}");
        let mut release = pressing("1", "g", 1987, &[&FIRST]);
        release.title = title.to_owned();
        let releases = [release];
        for (fake, step) in [(known(&releases), "disc_id"), (close(&releases), "toc")] {
            let found = found(&evidence, &fake).await;
            assert_eq!(found, nothing(Some(step), Misfit::Album), "{sheets:?}");
        }
    }
}

#[tokio::test]
async fn step_that_asked_for_nothing_does_not_keep_the_toc_out() {
    // Under this policy the tagged identifier is not even looked up.
    let other = "file_identifier.schemes = [\"tin:release\"]";
    let (evidence, mut fake) = tagged(&FIRST);
    fake.discs.clear();
    fake.close = close(&[pressing("1", "g", 1987, &[&FIRST])]).close;
    let found = found_by(other, &evidence, &fake).await.unwrap();
    assert_eq!(attached(found).0, "toc");
}

/// Whichever steps may attach, the same lookups find the same album, and whether
/// the step that found it may attach only says what the answer is called. A
/// suggestion that fits exactly is another matter where a step is left that has
/// something to look up: see `search.rs`.
#[tokio::test]
async fn outcomes_of_the_steps_change_the_label_alone() {
    let on_disc = pressing("1", "g", 1987, &[&FIRST]);
    let other = pressing("2", "h", 1987, &[&FIRST]);
    let one = std::slice::from_ref(&on_disc);
    // More identifiers than are tried, so that a match by them is incomplete.
    let many = carrying(&["a", "b", "c", "d", "c9"].map(|id| (MUSICBRAINZ, id)));
    let mut many_ripped = many.clone();
    many_ripped.discs = only(&ripped()).discs;
    let with_disc = |discs: &[DiscRelease]| Fake {
        discs: known(discs).discs,
        ..releases(&["a"])
    };
    // The disc is of two albums, which a release in the tags spares it.
    let (named, mut tied) = tagged(&FIRST);
    tied.discs = known(&[on_disc.clone(), other.clone()]).discs;
    // The tagged release fits, and no log says anything of a disc.
    let mut bare = named.clone();
    bare.discs.clear();
    let cut_off = Fake {
        cut_off: vec![disc_id(&FIRST)],
        ..close(one)
    };
    let ripped = only(&ripped());
    let two = [on_disc.clone(), other];
    for (name, evidence, fake, step, asked) in [
        ("tags", &named, tagged(&FIRST).1, "file_identifier", 1),
        ("tags alone", &bare, tagged(&FIRST).1, "file_identifier", 1),
        ("tags spare a tie", &named, tied, "file_identifier", 1),
        ("tags do not fit", &named, tagged(&SECOND).1, "disc_id", 2),
        ("disc", &ripped, known(one), "disc_id", 1),
        ("disc of two albums", &ripped, known(&two), "disc_id", 1),
        ("contents", &ripped, close(one), "toc", 2),
        ("contents of two albums", &ripped, close(&two), "toc", 2),
        ("contents cut off", &ripped, cut_off, "toc", 2),
        ("many tags", &many, releases(&["a"]), "file_identifier", 4),
        (
            "disc after many",
            &many_ripped,
            with_disc(one),
            "disc_id",
            5,
        ),
        (
            "tie after many",
            &many_ripped,
            with_disc(&two),
            "disc_id",
            5,
        ),
        (
            "no disc after many",
            &many_ripped,
            with_disc(&[]),
            "file_identifier",
            5,
        ),
        ("nothing", &ripped, Fake::default(), "toc", 2),
    ] {
        let mut all = Vec::new();
        for labels in 0..8 {
            let steps = ["file_identifier", "disc_id", "toc"];
            let attaches = |at: usize| labels & (1 << at) != 0;
            if matches!(name, "tags" | "tags spare a tie") && !attaches(0) {
                continue;
            }
            let policy: String = (0..3)
                .map(|at| {
                    let outcome = if attaches(at) { "attach" } else { "ask" };
                    format!("{}.outcome = \"{outcome}\"\n", steps[at])
                })
                .collect();
            let policy = format!("{policy}search.on = false");
            let policy = Policy::effective(&policy.parse().unwrap()).unwrap();
            let found = by(&policy, evidence, &fake).await.unwrap();
            assert_eq!(found.step, Some(step), "{name}, {labels:03b}");
            let lookups = std::mem::take(&mut *fake.asked.lock().unwrap());
            assert_eq!(lookups.len(), asked, "{name}, {labels:03b}: {lookups:?}");
            let by_place = steps.iter().position(|of| *of == step).unwrap();
            let decision = match found.decision {
                Decision::Attach(of) => {
                    assert!(of.complete && attaches(by_place), "{name}, {labels:03b}");
                    Decision::Ask(of)
                }
                Decision::Ask(of) => {
                    let may = of.complete && attaches(by_place);
                    assert!(!may, "{name}, {labels:03b}");
                    Decision::Ask(of)
                }
                other => other,
            };
            all.push((decision, lookups));
        }
        assert!(all.iter().all(|of| *of == all[0]), "{name}: {all:?}");
    }
}

/// Only a usable answer starts the count again, whatever comes of the release.
#[tokio::test]
async fn unanswered_lookups_are_counted_in_a_row() {
    let count_by = async |policy: &str, evidence: &Evidence, fake: &Fake| {
        let services = Services {
            releases: &[fake],
            discs: fake,
            albums: fake,
        };
        let policy = Policy::effective(&policy.parse().unwrap()).unwrap();
        let mut unanswered = 3;
        let _ = identify(
            evidence,
            &policy,
            services,
            &mut unanswered,
            &mut Vec::new(),
        )
        .await;
        unanswered
    };
    let count = async |evidence: &Evidence, fake: &Fake| {
        count_by("search.on = false", evidence, fake).await
    };
    let (named, fake) = tagged(&FIRST);
    assert_eq!(count(&named, &fake).await, 0);
    // That it knows no such disc is an answer.
    let ripped = only(&ripped());
    assert_eq!(count(&ripped, &Fake::default()).await, 0);
    // Nothing was looked up.
    let mut bare = ripped.clone();
    bare.discs.clear();
    assert_eq!(count(&bare, &fake).await, 3);
    let broken = |id: String| Fake {
        broken: Some(id),
        ..Fake::default()
    };
    let disc = disc_id(&FIRST);
    assert_eq!(count(&ripped, &broken(disc.clone())).await, 4);
    // The first lookup was answered, and the second was not.
    let close_to = format!("close to {disc}");
    assert_eq!(count(&ripped, &broken(close_to)).await, 1);
    // An answer that contradicts itself is of no use.
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let two = [one.clone(), pressing("1", "h", 1987, &[&FIRST])];
    assert_eq!(count(&ripped, &known(&two)).await, 4);
    assert_eq!(count(&ripped, &close(&two)).await, 1);
    let mut twice = releases(&["c", "c"]);
    twice.merged = true;
    twice.releases[1].version_notes.push("Live".to_owned());
    let both = carrying(&[(MUSICBRAINZ, "a"), (MUSICBRAINZ, "b")]);
    assert_eq!(count(&both, &twice).await, 1);
    // The disc has two IDs. An answer about the first is one, whatever comes
    // of the second.
    let mut both = ripped.clone();
    both.discs[0].tocs.push(toc(&FIRST, 30));
    let only_first = broken(shifted(&FIRST));
    assert_eq!(count(&both, &only_first).await, 1);
    let mut contradicts = known(&two[..1]);
    contradicts.discs.insert(shifted(&FIRST), two[1..].to_vec());
    assert_eq!(count(&both, &contradicts).await, 1);
    // No disc can have this, so nothing is sent about it.
    let mut impossible = ripped.clone();
    impossible.discs[0].tocs[0].lead_out = 0;
    let silent = Fake::default();
    assert_eq!(count(&impossible, &silent).await, 3);
    assert!(asked(&silent).is_empty());
    assert_eq!(
        found(&impossible, &silent).await,
        nothing(None, Misfit::NoEvidence)
    );
    // Nor does it start the count again on the way to a disc that fails.
    let mut half = only(&set());
    half.discs[0].tocs[0].lead_out = 0;
    assert_eq!(count(&half, &broken(disc_id(&SECOND))).await, 4);
    // By the contents alone.
    let alone = "disc_id.on = false\nsearch.on = false";
    assert_eq!(count_by(alone, &ripped, &Fake::default()).await, 0);
    assert_eq!(count_by(alone, &ripped, &close(&two)).await, 4);
}

/// What each service is asked for is read by a reader of its own.
#[test]
fn decision_is_made_under_the_version_of_every_reader() {
    let fake = Fake::default();
    let services = Services {
        releases: &[&fake, &fake],
        discs: &fake,
        albums: &fake,
    };
    let policy = Policy::shipped().unwrap();
    let key = DiscSource::description(&fake).key;
    let releases = fake.credit_description().reader_version;
    let discs = fake.reader_version();
    let made = Versions {
        policy: policy.recorded_version(),
        reader: format!(
            "{key} releases {releases}, {key} releases {releases}, {key} discs {discs}"
        ),
    };
    assert_eq!(services.versions(&policy), made);
}

const READER: &str = "invented 1";

/// Stores this about the only release.
fn store(rig: &Rig, decision: StoredDecision) -> Mark {
    let read = rig.library.identifiable().unwrap().unwrap();
    let all = BTreeMap::from([(read.releases[0].0, decision)]).into();
    let stored = rig.library.store_decisions(read.mark, all);
    assert!(stored.unwrap());
    read.mark
}

async fn decided(evidence: &Evidence, fake: &Fake) -> StoredDecision {
    decided_by(&attaching(""), evidence, fake).await
}

async fn decided_by(policy: &Policy, evidence: &Evidence, fake: &Fake) -> StoredDecision {
    let versions = Versions {
        policy: policy.recorded_version(),
        reader: READER.to_owned(),
    };
    let found = by(policy, evidence, fake).await.unwrap();
    found.into_stored(evidence, versions).unwrap()
}

/// What a check finds under this policy, with replies now read by `reader`.
fn checked(rig: &Rig, policy: &Policy, reader: &str) -> Checked {
    let read = || rig.library.identifiable().unwrap().unwrap();
    let checked = check(read(), policy, Some(reader)).unwrap();
    // It is found as well where no service can be asked.
    let offline = check(read(), policy, None).unwrap();
    assert_eq!(
        (&offline.demoted, &offline.withdrawn),
        (&checked.demoted, &checked.withdrawn)
    );
    checked
}

/// Whether the only decision is demoted, is withdrawn, and is to be made
/// again, under the policy that attaches with these overrides.
fn fate(rig: &Rig, overrides: &str) -> (bool, bool, bool) {
    fate_by(rig, &attaching(overrides), READER)
}

fn fate_by(rig: &Rig, policy: &Policy, reader: &str) -> (bool, bool, bool) {
    let found = checked(rig, policy, reader);
    let some = |many: usize| {
        assert!(many <= 1);
        many == 1
    };
    (
        some(found.demoted.len()),
        some(found.withdrawn.len()),
        some(found.pending.len()),
    )
}

/// Does what the check says, and gives back the decision that is left.
fn settle(rig: &Rig, policy: &Policy) -> Option<StoredDecision> {
    let found = checked(rig, policy, READER);
    let read = || rig.library.identifiable().unwrap().unwrap();
    let settled = rig
        .library
        .settle_decisions(read().mark, found.demoted, found.withdrawn);
    assert!(settled.unwrap());
    read().decisions.pop_first().map(|(_, decision)| decision)
}

const SETTLED: (bool, bool, bool) = (false, false, false);
const DEMOTED: (bool, bool, bool) = (true, false, true);
const WITHDRAWN: (bool, bool, bool) = (false, true, true);
/// It stays as it is until it is made again.
const DUE: (bool, bool, bool) = (false, false, true);

fn retag(rig: &mut Rig, album: &str) {
    files(rig, FOLDER, &FIRST, 10, &[("TALB", album)]);
    rig.scan();
}

#[tokio::test]
async fn every_decision_reads_back_as_it_was_stored() {
    use DecisionOutcome::{Attached, Nothing, Suggested, Tie};
    let rig = ripped();
    let evidence = only(&rig);
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let two = [one.clone(), pressing("2", "h", 1987, &[&FIRST])];
    let one = std::slice::from_ref(&one);
    let cut_off = Fake {
        cut_off: vec![disc_id(&FIRST)],
        ..close(one)
    };
    let (named, tagged) = tagged(&FIRST);
    let none = Evidence::default();
    for (evidence, fake, outcome, reason) in [
        (&evidence, &known(one), Attached, None),
        // Without an album.
        (&named, &tagged, Attached, None),
        (&evidence, &cut_off, Suggested, Some("incomplete_answer")),
        (&evidence, &known(&two), Tie, None),
        (&evidence, &Fake::default(), Nothing, Some("no_candidate")),
        // Without a step.
        (&none, &Fake::default(), Nothing, Some("no_evidence")),
    ] {
        let decision = decided(evidence, fake).await;
        assert_eq!(
            (decision.outcome, decision.reason.as_deref()),
            (outcome, reason)
        );
        store(&rig, decision.clone());
        let read = rig.library.identifiable().unwrap().unwrap();
        let stored: Vec<_> = read.decisions.into_values().collect();
        assert_eq!(stored, [decision]);
    }
}

/// Another reader says nothing against a match. It stays till it is made again.
#[tokio::test]
async fn another_reader_has_a_release_identified_again() {
    let rig = ripped();
    assert_eq!(fate(&rig, ""), DUE);
    let one = pressing("1", "g", 1987, &[&FIRST]);
    for fake in [Fake::default(), known(&[one])] {
        store(&rig, decided(&only(&rig), &fake).await);
        assert_eq!(fate(&rig, ""), SETTLED);
        assert_eq!(fate_by(&rig, &attaching(""), "invented 2"), DUE);
    }
}

/// Two releases on one disc. The files' name is that of the first alone, until
/// it is halfway between the two.
async fn retagged_between(second_album: &str) -> (Rig, Fake) {
    let mut rig = ripped();
    let first = pressing("1", "g", 1987, &[&FIRST]);
    let mut second = pressing("2", second_album, 1991, &[&FIRST]);
    second.title = "Ten Feathers".to_owned();
    let fake = known(&[first, second]);
    let before = decided(&only(&rig), &fake).await;
    assert_eq!(before.outcome, DecisionOutcome::Attached);
    store(&rig, before);
    retag(&mut rig, "Tin Feathers");
    (rig, fake)
}

/// The release that was found fits still, and is no longer the only one.
#[tokio::test]
async fn retag_leaves_no_attachment_that_is_a_tie_now() {
    let (rig, fake) = retagged_between("h").await;
    let afresh = decided(&only(&rig), &fake).await;
    assert_eq!(afresh.outcome, DecisionOutcome::Tie);
    assert_eq!(fate(&rig, ""), DEMOTED);
    let left = settle(&rig, &attaching("")).unwrap();
    assert_eq!(left.outcome, DecisionOutcome::Suggested);
    assert_eq!(left.matched.unwrap().edition.unwrap().value, "1");
}

/// Another pressing of the album may fit the new tags, or stand for it.
#[tokio::test]
async fn retag_leaves_a_match_by_disc_as_a_suggestion() {
    let (rig, _) = retagged_between("g").await;
    assert_eq!(fate(&rig, ""), DEMOTED);
    // One that was a suggestion is just looked up again.
    let asks = Policy::effective(&"disc_id.outcome = \"ask\"".parse().unwrap()).unwrap();
    let mut rig = ripped();
    store(&rig, decided_by(&asks, &only(&rig), &one()).await);
    retag(&mut rig, "Tin Weather!");
    assert_eq!(fate_by(&rig, &asks, READER), DUE);
}

const TAG: &str = "00000000-0000-4000-8000-0000000000c9";

/// The disc, its files tagged with these release IDs and this album title.
fn named_by(rig: &mut Rig, ids: &[&str; 3], album: &str) {
    for ((number, (title, sectors)), id) in (1..).zip(FIRST).zip(ids) {
        let (track, id) = (number.to_string(), format!("MusicBrainz Album Id\0{id}"));
        let tags = [
            ("TIT2", title),
            ("TPE1", "Moss Arcade"),
            ("TRCK", track.as_str()),
            ("TALB", album),
            ("TXXX", id.as_str()),
        ];
        let bytes = aiff(sectors, 10 + number, &tags);
        write(rig, &format!("{FOLDER}/{number:0>2} {title}.aiff"), &bytes);
    }
    rig.scan();
}

/// Files that name the release attached to them, and what the service has.
async fn attached_by_name() -> Rig {
    let mut rig = Rig::new();
    named_by(&mut rig, &[TAG; 3], "Tin Weather");
    let (_, fake) = tagged(&FIRST);
    let found = decided(&only(&rig), &fake).await;
    assert_eq!(found.step.as_deref(), Some("file_identifier"));
    assert_eq!(found.outcome, DecisionOutcome::Attached);
    store(&rig, found);
    rig
}

/// Another search would look up the same ID and find the same release.
#[tokio::test]
async fn retag_leaves_a_match_that_the_files_name() {
    let mut rig = attached_by_name().await;
    let before = rig.library.identifiable().unwrap().unwrap().decisions;
    named_by(&mut rig, &[TAG; 3], "Tin Wether");
    assert_eq!(fate(&rig, ""), SETTLED);
    // Under other limits too, if it fits by them.
    assert_eq!(fate(&rig, "fit.names = 4"), SETTLED);
    let after = settle(&rig, &attaching("")).unwrap();
    assert_eq!(Some(&after), before.values().next());
    // Another reader of the replies still has it looked up again.
    assert_eq!(fate_by(&rig, &attaching(""), "invented 2"), DUE);
    // It does not stand where the step only asks, is off, or it does not fit.
    let ask = "file_identifier.outcome = \"ask\"";
    assert_eq!(fate(&rig, ask), DEMOTED);
    assert_eq!(fate(&rig, "file_identifier.on = false"), WITHDRAWN);
    assert_eq!(fate(&rig, "fit.album = 1.0"), WITHDRAWN);
    // Nor where a step before it may find another album by the new names.
    let order = "order = [\"disc_id\", \"file_identifier\", \"toc\"]";
    assert_eq!(fate(&rig, order), DEMOTED);
    named_by(&mut rig, &[TAG; 3], "Copper Hours");
    assert_eq!(fate(&rig, ""), WITHDRAWN);
}

#[tokio::test]
async fn retag_does_not_leave_a_match_that_the_files_do_not_name_alone() {
    const OTHER: &str = "00000000-0000-4000-8000-0000000000c8";
    let mut rig = attached_by_name().await;
    // One file named another release then, which did not fit, and does still.
    let two = |tags: &Rig| {
        let mut read = tags.library.identifiable().unwrap().unwrap();
        read.releases[0].1.identifiers[2][0].value = OTHER.to_owned();
        read
    };
    let before = two(&rig).releases[0].1.hashes().unwrap();
    named_by(&mut rig, &[TAG; 3], "Tin Wether");
    let mut read = two(&rig);
    let release = read.releases[0].0;
    read.decisions.get_mut(&release).unwrap().evidence = before;
    let found = check(read, &attaching(""), Some(READER)).unwrap();
    assert_eq!((found.demoted, found.withdrawn), (vec![release], vec![]));
    // Files that name another release were looked up by another.
    named_by(&mut rig, &[OTHER; 3], "Tin Wether");
    assert_eq!(fate(&rig, ""), WITHDRAWN);
}

fn one() -> Fake {
    known(&[pressing("1", "g", 1987, &[&FIRST])])
}

/// A match that was demoted is looked up again whatever becomes of the files
/// and the policy, and is not demoted twice.
#[tokio::test]
async fn demoted_match_is_due_until_it_is_looked_up() {
    let mut rig = ripped();
    let before = decided(&only(&rig), &one()).await;
    store(&rig, before.clone());
    retag(&mut rig, "Tin Weather!");
    settle(&rig, &attaching("")).unwrap();
    assert_eq!(fate(&rig, ""), DUE);
    retag(&mut rig, "Tin Weather");
    assert_eq!(fate(&rig, ""), DUE);
    store(&rig, decided(&only(&rig), &one()).await);
    assert_eq!(fate(&rig, ""), SETTLED);
    // One that does not fit is gone.
    retag(&mut rig, "Copper Hours");
    assert_eq!(fate(&rig, ""), WITHDRAWN);
    assert_eq!(settle(&rig, &attaching("")), None);
}

/// That nothing was found, or a tie, says nothing of files that are described
/// otherwise.
#[tokio::test]
async fn retag_withdraws_what_names_no_album() {
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let two = [one, pressing("2", "h", 1987, &[&FIRST])];
    for fake in [Fake::default(), known(&two)] {
        let mut rig = ripped();
        store(&rig, decided(&only(&rig), &fake).await);
        retag(&mut rig, "Tin Weather!");
        assert_eq!(fate(&rig, ""), WITHDRAWN);
    }
}

/// An album that a service knows by no release, as one that is only a master
/// at Discogs.
pub(crate) fn album_alone(decision: &StoredDecision) -> StoredDecision {
    let mut alone = decision.clone();
    let matched = alone.matched.as_mut().unwrap();
    matched.edition = None;
    matched.album = Some(Identifier {
        scheme: "discogs:master".to_owned(),
        value: "70020002".to_owned(),
    });
    alone
}

#[tokio::test]
async fn album_without_a_release_is_attached_and_checked_as_any_other() {
    let mut rig = ripped();
    let alone = album_alone(&decided(&only(&rig), &one()).await);
    store(&rig, alone.clone());
    let read = rig.library.identifiable().unwrap().unwrap();
    assert_eq!(read.decisions.into_values().collect::<Vec<_>>(), [alone]);
    assert_eq!(fate(&rig, ""), SETTLED);
    retag(&mut rig, "Tin Weather!");
    assert_eq!(fate(&rig, ""), DEMOTED);
    let left = settle(&rig, &attaching("")).unwrap();
    assert_eq!(left.matched.unwrap().id().unwrap().value, "70020002");
    retag(&mut rig, "Copper Hours");
    assert_eq!(fate(&rig, ""), WITHDRAWN);
}

/// Whatever was looked up is no longer what the files say, so what it found
/// says nothing of them, however well it fits.
#[tokio::test]
async fn decision_goes_with_the_evidence_that_identified_it() {
    let path = |name: &str| format!("{FOLDER}/{name}");
    // The same tracks in part, which cannot be the disc that the first log is.
    let conflicting = log(&FIRST[..2], 0);
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let by_id = known(std::slice::from_ref(&one));
    let by_contents = close(std::slice::from_ref(&one));
    type Change<'a> = (&'a str, &'a dyn Fn(&mut Rig));
    let changes: [Change<'_>; 4] = [
        ("the only log removed", &|rig| {
            std::fs::remove_file(rig.root().join(path("rip.log"))).unwrap();
        }),
        // A disc of another album, by its first track's start.
        ("the log replaced", &|rig| {
            write(rig, &path("rip.log"), log(&FIRST, 30).as_bytes());
        }),
        ("a conflicting log added", &|rig| {
            write(rig, &path("other.log"), conflicting.as_bytes());
        }),
        ("a release ID tagged", &|rig| {
            let id = "00000000-0000-4000-8000-0000000000c9";
            let id = format!("MusicBrainz Album Id\0{id}");
            let tags = [("TALB", "Tin Weather"), ("TXXX", id.as_str())];
            files(rig, FOLDER, &FIRST, 10, &tags);
        }),
    ];
    for (name, change) in changes {
        for fake in [&by_id, &by_contents] {
            let mut rig = ripped();
            let decision = decided(&only(&rig), fake).await;
            let matched = decision.matched.clone().unwrap();
            store(&rig, decision);
            change(&mut rig);
            rig.scan();
            // It fits as it did.
            let policy = Policy::shipped().unwrap();
            let album = only(&rig).album;
            ritornel_domain::identify::fit(&album, &matched, policy.limits()).unwrap();
            assert_eq!(fate(&rig, ""), WITHDRAWN, "{name}");
        }
    }
}

/// The policy in force counts at once, and not only once the release is looked
/// up again.
#[tokio::test]
async fn another_policy_demotes_a_match_or_withdraws_it() {
    let mut rig = Rig::new();
    write(
        &mut rig,
        &format!("{FOLDER}/rip.log"),
        log(&FIRST, 0).as_bytes(),
    );
    retag(&mut rig, "Tin Weathers");
    let off = "disc_id.on = false";
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1987, &[&FIRST]),
    ];
    store(&rig, decided(&only(&rig), &one()).await);
    assert_eq!(fate(&rig, off), WITHDRAWN);
    assert_eq!(fate(&rig, "fit.album = 1.0"), WITHDRAWN);
    // A policy that may find it still, and so may find another as well. The
    // one that now only asks attaches nothing.
    for other in ["fit.album = 0.7", "disc_id.outcome = \"ask\""] {
        assert_eq!(fate(&rig, other), DEMOTED, "{other}");
    }
    store(&rig, decided(&only(&rig), &known(&two)).await);
    assert_eq!(fate(&rig, "fit.album = 0.7"), WITHDRAWN);
    assert_eq!(fate(&rig, off), WITHDRAWN);
    // No step decided that there is nothing to look up.
    std::fs::remove_file(rig.root().join(FOLDER).join("rip.log")).unwrap();
    rig.scan();
    store(&rig, decided(&only(&rig), &Fake::default()).await);
    assert_eq!(fate(&rig, off), DUE);
}

#[tokio::test]
async fn match_by_a_scheme_that_is_not_tried_is_withdrawn() {
    let id = "00000000-0000-4000-8000-0000000000c9";
    let tag = format!("MusicBrainz Album Id\0{id}");
    let rig = single(&[("TXXX", &tag)], "rip.log", "");
    let (_, fake) = tagged(&FIRST);
    let found = decided(&only(&rig), &fake).await;
    assert_eq!(found.step.as_deref(), Some("file_identifier"));
    store(&rig, found);
    let schemes = |all: &str| format!("file_identifier.schemes = [{all}]");
    assert_eq!(fate(&rig, &schemes("\"discogs:release\"")), WITHDRAWN);
    let both = schemes("\"musicbrainz:release\", \"discogs:release\"");
    assert_eq!(fate(&rig, &both), SETTLED);
}

/// Nothing can be compared or looked up, and the policy counts all the same.
#[tokio::test]
async fn policy_counts_for_a_release_whose_files_are_all_away() {
    let mut rig = ripped();
    store(&rig, decided(&only(&rig), &one()).await);
    files(&mut rig, "b", &SECOND, 30, &[("TALB", "Copper Hours")]);
    std::fs::remove_dir_all(rig.root().join(FOLDER)).unwrap();
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    let release = *read.decisions.keys().next().unwrap();
    assert!(read.releases.iter().all(|(id, _)| *id != release));
    let found = |overrides: &str| {
        let found = checked(&rig, &attaching(overrides), READER);
        // The other release.
        assert_eq!(found.pending.len(), 1);
        (found.demoted, found.withdrawn)
    };
    assert_eq!(found(""), (vec![], vec![]));
    assert_eq!(found("disc_id.on = false"), (vec![], vec![release]));
    assert_eq!(found("disc_id.outcome = \"ask\""), (vec![release], vec![]));
}

#[tokio::test]
async fn late_write_changes_nothing() {
    let mut rig = ripped();
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let decision = decided(&only(&rig), &fake).await;
    let mark = store(&rig, decision.clone());
    files(&mut rig, "b", &SECOND, 30, &[("TALB", "Copper Hours")]);
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    assert_ne!(read.mark, mark);
    let release = *read.decisions.keys().next().unwrap();
    let revision = rig.library.meta().unwrap().revision;
    let all = BTreeMap::from([(release, decision)]).into();
    assert!(!rig.library.store_decisions(mark, all).unwrap());
    let withdrawn = rig
        .library
        .settle_decisions(mark, Vec::new(), vec![release]);
    assert!(!withdrawn.unwrap());
    // Not even a revision.
    assert_eq!(rig.library.meta().unwrap().revision, revision);
    let after = rig.library.identifiable().unwrap().unwrap();
    assert_eq!(after.decisions, read.decisions);
}

#[tokio::test]
async fn decision_about_a_release_that_is_no_more_is_withdrawn() {
    let rig = ripped();
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let mark = store(&rig, decided(&only(&rig), &fake).await);
    // It is of another release now, as after that one was joined to this.
    crate::invent::testing::tamper(
        &rig.library,
        "INSERT INTO entity (kind, public_uuid, rev)
         VALUES ('release', x'99999999999999999999999999999999', 1);
         UPDATE release_identification
         SET release_id = (SELECT id FROM entity
                           WHERE public_uuid = x'99999999999999999999999999999999');",
    );
    let old = Id::from_bytes([0x99; 16]);
    let now = checked(&rig, &attaching(""), READER);
    assert_eq!((now.withdrawn, now.pending.len()), (vec![old], 1));
    let settled = rig.library.settle_decisions(mark, Vec::new(), vec![old]);
    assert!(settled.unwrap());
    assert!(!rig.library.any_decision().unwrap());
}

/// A release that was joined to another stays in the catalog, and is no album
/// of its own.
#[tokio::test]
async fn decision_about_a_joined_release_is_withdrawn() {
    let mut rig = ripped();
    files(&mut rig, "b", &SECOND, 30, &[("TALB", "Copper Hours")]);
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let mut all = BTreeMap::new();
    for (release, evidence) in &read.releases {
        all.insert(*release, decided(evidence, &fake).await);
    }
    let [(joined, _), (into, _)] = &read.releases[..] else {
        panic!("{:?}", read.releases);
    };
    assert!(rig.library.store_decisions(read.mark, all.into()).unwrap());
    assert_eq!(checked(&rig, &attaching(""), READER).withdrawn, []);
    let row = |release: &Id| {
        let hex: String = release
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("(SELECT id FROM entity WHERE public_uuid = x'{hex}')")
    };
    crate::invent::testing::tamper(
        &rig.library,
        &format!(
            "INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
             VALUES ({}, 'release', {}, 1);",
            row(joined),
            row(into)
        ),
    );
    // The other has the files of both now.
    assert_eq!(
        checked(&rig, &attaching(""), READER).withdrawn,
        [*joined, *into]
    );
}

/// One damaged row costs its own release a lookup, and no other release
/// anything.
#[tokio::test]
async fn decision_that_cannot_be_read_counts_as_none() {
    let mut rig = ripped();
    files(&mut rig, "b", &SECOND, 30, &[("TALB", "Copper Hours")]);
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    let fake = known(&[pressing("1", "g", 1987, &[&FIRST])]);
    let mut all = BTreeMap::new();
    for (release, evidence) in &read.releases {
        all.insert(*release, decided(evidence, &fake).await);
    }
    let found = *all.iter().find(|(_, of)| of.matched.is_some()).unwrap().0;
    let stored = rig.library.store_decisions(read.mark, all.into());
    assert!(stored.unwrap());
    // Not what a match is, and JSON that is no text.
    for damaged in ["'{}'", "CAST(x'22ff22' AS TEXT)"] {
        let damage = format!(
            "UPDATE release_identification SET basis_json = {damaged}
             WHERE basis_json IS NOT NULL"
        );
        crate::invent::testing::tamper(&rig.library, &damage);
        let left = checked(&rig, &attaching(""), READER);
        let pending: Vec<Id> = left.pending.iter().map(|(release, _)| *release).collect();
        assert_eq!((left.withdrawn, pending), (Vec::new(), vec![found]));
    }
}

#[test]
fn row_that_contradicts_itself_is_refused() {
    let rig = ripped();
    let read = rig.library.identifiable().unwrap().unwrap();
    let release = read.releases[0].0;
    let tamper = |change: &str| {
        rig.library.run_on_writer_for_test({
            let change = change.to_owned();
            move |connection| {
                let transaction = connection.transaction()?;
                transaction.execute(
                    "INSERT INTO release_identification
                       (release_id, outcome, step, edition_scheme, edition_value, album_scheme,
                        album_value, basis_json, identifying_hash, describing_hash,
                        policy_version, reader_version, decided_at_ms, rev)
                     SELECT id, 'suggested', 'disc_id', 'a', 'b', 'c', 'd', '{}',
                            zeroblob(32), zeroblob(32), '1', '1', 1, 1
                     FROM entity WHERE public_uuid = ?1",
                    [release.as_bytes()],
                )?;
                transaction.execute(&format!("UPDATE release_identification SET {change}"), [])?;
                Ok(())
            }
        })
    };
    // Each is one change from a row that is taken.
    let no_edition = "edition_scheme = NULL, edition_value = NULL";
    let none = &format!("{no_edition}, basis_json = NULL");
    let no_album = "album_scheme = NULL, album_value = NULL";
    for taken in [
        "outcome = 'attached'".to_owned(),
        // A match is an album, a release of it, or both.
        no_album.to_owned(),
        no_edition.to_owned(),
        format!("outcome = 'tie', tied_json = '[]', {none}, {no_album}"),
        format!("outcome = 'nothing', {none}, {no_album}, step = NULL"),
    ] {
        tamper(&taken).unwrap();
    }
    for refused in [
        format!("outcome = 'other', {none}, {no_album}"),
        "outcome = 'tie', tied_json = '[]'".to_owned(),
        format!("outcome = 'tie', {none}, {no_album}"),
        "tied_json = '[]'".to_owned(),
        format!("outcome = 'tie', tied_json = '[', {none}, {no_album}"),
        "outcome = 'attached', step = NULL".to_owned(),
        "step = NULL".to_owned(),
        format!("outcome = 'tie', tied_json = '[]', {none}, {no_album}, step = NULL"),
        "step = ''".to_owned(),
        "reason = ''".to_owned(),
        "edition_scheme = NULL".to_owned(),
        "edition_value = NULL".to_owned(),
        "edition_scheme = ''".to_owned(),
        "edition_value = ''".to_owned(),
        "basis_json = NULL".to_owned(),
        "basis_json = '{'".to_owned(),
        "basis_json = ''".to_owned(),
        "album_scheme = NULL".to_owned(),
        "album_value = NULL".to_owned(),
        "album_scheme = ''".to_owned(),
        "album_value = ''".to_owned(),
        format!("{no_edition}, {no_album}"),
        format!("outcome = 'nothing', {none}"),
        format!("outcome = 'nothing', {no_edition}, {no_album}"),
        "identifying_hash = zeroblob(31)".to_owned(),
        "describing_hash = zeroblob(31)".to_owned(),
        "policy_version = ''".to_owned(),
        "reader_version = ''".to_owned(),
        "release_id = NULL".to_owned(),
    ] {
        assert!(tamper(&refused).is_err(), "{refused}");
    }
}

/// A rebuild of the catalog empties `release`, and never `entity`.
#[test]
fn decision_refers_to_the_durable_identity() {
    let rig = ripped();
    let target = rig.library.read(|connection| {
        let list =
            "SELECT \"table\", \"to\" FROM pragma_foreign_key_list('release_identification')";
        Ok(connection.query_row(list, [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?)
    });
    assert_eq!(target.unwrap(), ("entity".to_owned(), "id".to_owned()));
}

/// The release is the same one once the catalog is made again from nothing,
/// and so is its evidence.
#[test]
fn rebuilt_catalog_keeps_every_decision() {
    let scratch = crate::testing::Scratch::new();
    let path = crate::testing::scanned_library(scratch.path());
    let open = || {
        let clock = std::sync::Arc::new(crate::testing::FixedClock::at(2_000));
        let entropy = std::sync::Arc::new(crate::OsEntropy);
        crate::LibraryStore::open(&path, crate::testing::HUB, clock, entropy).unwrap()
    };
    let library = open();
    let read = library.identifiable().unwrap().unwrap();
    let (release, evidence) = &read.releases[0];
    let tie = Identified {
        step: Some("disc_id"),
        decision: Decision::Tie(Vec::new()),
    };
    let policy = attaching("");
    let versions = Versions {
        policy: policy.recorded_version(),
        reader: READER.to_owned(),
    };
    let decision = tie.into_stored(evidence, versions).unwrap();
    let all = BTreeMap::from([(*release, decision)]).into();
    assert!(library.store_decisions(read.mark, all).unwrap());
    let before = library.identifiable().unwrap().unwrap().decisions;
    library.close().unwrap();
    crate::resolver_task_tests::wipe_all_derived_tables(&path);
    let library = open();
    // Nothing is read while the catalog is behind.
    assert!(library.identifiable().unwrap().is_none());
    assert!(library.catch_up_catalog_unbounded().unwrap().projected);
    let read = library.identifiable().unwrap().unwrap();
    assert_eq!(read.decisions, before);
    let decided = *before.keys().next().unwrap();
    let found = check(read, &policy, Some(READER)).unwrap();
    assert_eq!((found.demoted, found.withdrawn), (Vec::new(), Vec::new()));
    // Only the other release is to be identified.
    assert_eq!(found.pending.len(), 1);
    assert_ne!(found.pending[0].0, decided);
    library.close().unwrap();
}
