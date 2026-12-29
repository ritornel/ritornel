//! Artists and albums that their matches join, through real scans and stored
//! decisions. See "Reconciliation" in docs/internals/identity.md.

use ritornel_contract::{AlbumPage, AlbumRef, AnswerVerb, AnswersParams, ArtistPage, ListParams};
use ritornel_domain::library::Kind;
use ritornel_source::Details;

use super::by_hand::refuse;
use super::*;
use crate::artwork::{ARTIST, ArtworkOf};
use crate::credit_sources::{documents, store as keep};
use crate::credit_tests::mp3;
use crate::reconciliation::{disc_sets as found_sets, reconcile};
use crate::{Command, Fingerprint, WriteRequest};

const TRIO: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_TRIO: &str = "00000000-0000-4000-8000-0000000000a2";

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.curate",
        command: None,
        client: None,
    }
}

fn by_artist(name: &str, mbid: &str) -> Vec<Contributor> {
    vec![Contributor {
        name: name.to_owned(),
        ids: vec![ExternalId::new(ARTIST, mbid)],
        own_name: None,
        placeholder: false,
    }]
}

/// A folder of these songs, with the log of its rip.
fn rip(rig: &mut Rig, folder: &str, album: &str, songs: &[Song], seed: u32) {
    files(
        rig,
        folder,
        songs,
        seed,
        &[("TALB", album), ("TPE2", "Moss Arcade")],
    );
    let path = format!("{folder}/rip.log");
    write(rig, &path, log(songs, 0).as_bytes());
}

/// A release on these discs, of which the one at `place` is asked about.
fn on_discs(edition: &str, album: &str, media: &[&[Song]], place: usize) -> DiscRelease {
    let mut release = pressing(edition, album, 1987, media);
    for (at, medium) in release.media.iter_mut().enumerate() {
        medium.is_disc = at == place;
    }
    release
}

/// Attaches the release of this title to the one that its disc is said to be of.
async fn attach(rig: &Rig, title: &str, songs: &[Song], release: DiscRelease) {
    let release_media = release.media.len();
    let fake = Fake {
        discs: BTreeMap::from([(disc_id(songs), vec![release])]),
        ..Fake::default()
    };
    let read = rig.library.identifiable().unwrap().unwrap();
    let mut releases = read.releases.into_iter();
    let (id, evidence) = releases.find(|(_, of)| of.album.names[0] == title).unwrap();
    let decision = decided(&evidence, &fake).await;
    // With another disc of audio it is left to the listener, or to its other discs.
    let is_part = release_media > 1;
    assert_eq!(decision.is_held_as_part(), is_part, "{title}");
    assert_eq!(decision.outcome == DecisionOutcome::Attached, !is_part);
    let stored = rig
        .library
        .store_decisions(read.mark, BTreeMap::from([(id, decision)]).into());
    assert!(stored.unwrap());
}

/// Keeps what MusicBrainz says of a release: who it is by, and its discs.
fn describe(rig: &Rig, edition: &str, artists: Vec<Contributor>, media: &[&[Song]], titled: bool) {
    let details = Details {
        media_titles: match titled {
            true => vec![None, Some("Night Side".to_owned())],
            false => Vec::new(),
        },
        ..Details::default()
    };
    let release = ReleaseCredits {
        edition: ExternalId::new(MUSICBRAINZ, edition),
        artists,
        tracks: media.iter().flat_map(|songs| tracks(songs)).collect(),
        disc_tracks: media.iter().map(|songs| songs.len()).collect(),
        details,
        ..tagged(&FIRST).1.releases.remove(0)
    };
    let asked = crate::identification::Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: edition.to_owned(),
    };
    let documents = documents("musicbrainz", &FAKE_CREDITS, &asked, Some(&release));
    keep(&rig.library, documents).unwrap();
}

fn join(rig: &Rig) -> bool {
    let changed = reconcile(&rig.library, &attaching("")).unwrap();
    // Nothing is left to do, and what is shown is what a whole projection makes.
    assert!(!reconcile(&rig.library, &attaching("")).unwrap());
    assert!(rig.library.plan().unwrap().is_none());
    changed
}

/// The page of each album on the wall, by title.
fn albums(rig: &Rig) -> BTreeMap<String, AlbumPage> {
    let list = rig
        .library
        .list_albums(&ListParams::default(), false)
        .unwrap();
    let pages = list.items.into_iter().map(|tile| {
        let page = rig.library.album_page(tile.album).unwrap().unwrap();
        (page.tile.title.clone().unwrap(), page)
    });
    pages.collect()
}

fn titles(rig: &Rig) -> Vec<String> {
    albums(rig).into_keys().collect()
}

fn artist(rig: &Rig, name: &str) -> ArtistPage {
    let list = rig.library.list_artists(&ListParams::default()).unwrap();
    let mut rows = list.items.into_iter();
    let row = rows.find(|row| row.name.as_deref() == Some(name)).unwrap();
    rig.library
        .artist_page(row.artist_id.into())
        .unwrap()
        .unwrap()
}

fn wall(rig: &Rig) -> Vec<(String, u64)> {
    let list = rig.library.list_artists(&ListParams::default()).unwrap();
    let rows = list.items.into_iter();
    rows.map(|row| (row.name.unwrap(), row.album_count))
        .collect()
}

fn answered(_: i64, id: Id, _: bool) -> String {
    id.to_string()
}

fn undo(rig: &Rig, answer: &str) {
    let undone = rig
        .library
        .undo(request(), vec![answer.parse().unwrap()], |_, _, _| {
            String::new()
        });
    assert!(undone.unwrap().projected);
}

/// Has the listener choose this edition for the release of this title.
fn choose(rig: &Rig, number: u8, title: &str, edition: &str) {
    let release = super::by_hand::open(rig)[title];
    super::by_hand::choose(&rig.library, number, release, edition).unwrap();
}

/// The revision that a join leaves alone when it changes nothing.
fn catalog(rig: &Rig) -> String {
    rig.one("SELECT catalog_revision FROM library_meta")
}

/// How many disc sets were ever stored.
fn sets_stored(rig: &Rig) -> String {
    rig.one("SELECT count(*) FROM curation_decision WHERE kind = 'disc_set'")
}

/// What is shown of an invented library is written with it, and is not what its files say.
/// In the larger one a file is also to be marked for review, which moves it nowhere.
#[test]
fn library_with_no_matches_is_left_as_it_is() {
    for (albums, seed) in [(2, 23), (40, 3)] {
        let rig = Rig::new();
        let plan = crate::invent::Plan {
            albums,
            seed,
            root: rig.scratch.path().join("invented"),
            now_ms: 1_794_780_000_000,
            cover_sides: (16, 16),
        };
        crate::invent::seed(&rig.library, &rig.server, &plan, |_, _| {}).unwrap();
        let before = catalog(&rig);
        assert!(
            !reconcile(&rig.library, &attaching("")).unwrap(),
            "{albums}"
        );
        assert_eq!(catalog(&rig), before);
        assert_eq!(rig.library.unreconciled(&attaching("")).unwrap(), None);
    }
}

/// A new library stays at the revision that it was made at.
#[test]
fn look_is_not_noted_without_files() {
    let rig = Rig::new();
    let revision = rig.revision();
    assert!(!reconcile(&rig.library, &attaching("")).unwrap());
    assert_eq!(rig.revision(), revision);
}

mod disc_sets {
    use super::*;

    const MAIN: &str = "Moss Arcade/Tin Weather/One";
    const BONUS: &str = "Moss Arcade/Tin Weather/Two";
    const BOTH: [&[Song]; 2] = [&FIRST, &SECOND];

    /// Two folders of one release, each matched to it by its own disc.
    async fn folders(paths: [&str; 2], bonus: &str) -> Rig {
        folders_of(Rig::new(), paths, bonus).await
    }

    async fn folders_of(mut rig: Rig, paths: [&str; 2], bonus: &str) -> Rig {
        rip(&mut rig, paths[0], "Tin Weather", &FIRST, 10);
        rip(&mut rig, paths[1], bonus, &SECOND, 20);
        rig.scan();
        match_both(&rig, bonus).await;
        rig
    }

    async fn match_both(rig: &Rig, bonus: &str) {
        for (at, (title, songs)) in [("Tin Weather", &FIRST), (bonus, &SECOND)]
            .iter()
            .enumerate()
        {
            let mut release = on_discs("set", "g", &BOTH, at);
            // The files of a bonus disc have its own title, and MusicBrainz the set's.
            release.title = (*title).to_owned();
            attach(rig, title, *songs, release).await;
        }
        describe(rig, "set", moss_arcade(), &BOTH, true);
    }

    fn releases(rig: &Rig) -> Vec<Id> {
        let read = rig.library.identifiable().unwrap().unwrap();
        let mut all: Vec<Id> = read.releases.into_iter().map(|(id, _)| id).collect();
        all.sort();
        all
    }

    #[tokio::test]
    async fn two_folders_of_one_release_are_its_discs() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        let before = releases(&rig);
        assert_eq!(titles(&rig), ["Night Side", "Tin Weather"]);
        assert!(join(&rig));

        let all = albums(&rig);
        assert_eq!(all.len(), 1);
        let page = &all["Tin Weather"];
        assert_eq!((page.tracks.len(), page.versions.len()), (6, 0));
        let discs: Vec<_> = page
            .discs
            .iter()
            .map(|of| (of.disc, of.title.as_deref()))
            .collect();
        assert_eq!(discs, [(1, None), (2, Some("Night Side"))]);
        let places: Vec<_> = page.tracks.iter().map(|of| (of.disc, of.track)).collect();
        assert_eq!(places[3], (Some(2), Some(1)));

        // What was decided of either half is withdrawn, and there is one release to look
        // up. The set stands meanwhile, though nothing is matched.
        let found = checked(&rig, &attaching(""), READER);
        assert_eq!((found.withdrawn.len(), found.pending.len()), (2, 1));
        settle(&rig, &attaching(""));
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
        // The release read alone is as in the whole library.
        assert_eq!(evidence(&rig).len(), 1);

        // The files name the release by now, so it is looked up by that and fits whole.
        let evidence = &found.pending[0].1;
        assert!(evidence.identifiers.iter().all(|of| of[0].value == "set"));
        let mut fake = tagged(&FIRST).1;
        fake.releases[0].edition = ExternalId::new(MUSICBRAINZ, "set");
        fake.releases[0].tracks = BOTH.iter().flat_map(|songs| tracks(songs)).collect();
        fake.releases[0].disc_tracks = vec![3, 3];
        store(&rig, decided(evidence, &fake).await);
        assert_eq!(fate(&rig, ""), SETTLED);
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
        assert_eq!(releases(&rig).len(), 1);
        assert!(before.contains(&releases(&rig)[0]));
    }

    /// A start goes by the catalog's marks, which say nothing of the matches. What was
    /// left of these is found by the first look after it, and a set that was stored and
    /// not shown by the start itself.
    #[tokio::test]
    async fn reconciliation_cut_off_anywhere_is_finished() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(rig.library.catalog_is_current().unwrap());
        assert!(rig.library.unreconciled(&attaching("")).unwrap().is_some());

        rig.library.fail_next_catalog_projections(1);
        assert!(reconcile(&rig.library, &attaching("")).unwrap());
        assert_eq!((sets_stored(&rig), titles(&rig).len()), ("1".to_owned(), 2));
        assert!(!rig.library.catalog_is_current().unwrap());
        assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);
        assert!(rig.library.catalog_is_current().unwrap());
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    #[tokio::test]
    async fn start_looks_at_nothing_that_was_looked_at() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        rig.restart();
        let revision = rig.revision();
        assert_eq!(rig.library.unreconciled(&attaching("")).unwrap(), None);
        assert!(!join(&rig));
        assert_eq!(rig.revision(), revision);
    }

    #[tokio::test]
    async fn start_finds_matches_stored_before_the_stop() {
        let mut rig = Rig::on_disk();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
        rig.scan();
        assert!(!join(&rig));
        match_both(&rig, "Night Side").await;
        rig.restart();
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    /// A set is stored first and shown then, and a kill may come in between.
    #[tokio::test]
    async fn start_looks_again_where_a_look_was_cut_off() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        rig.library.fail_next_catalog_projections(1);
        assert!(reconcile(&rig.library, &attaching("")).unwrap());
        assert_eq!(titles(&rig).len(), 2);
        rig.restart();
        let policy = attaching("");
        assert!(rig.library.unreconciled(&policy).unwrap().is_some());
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    /// It projects the catalog by its own rules and this one does so again, which moves no
    /// revision of the catalog.
    #[tokio::test]
    async fn start_looks_again_after_another_version_ran() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        let before = catalog(&rig);
        let of_other = "UPDATE library_setting
             SET value_json = json_set(value_json, '$.catalog', 10), rev = ?1
             WHERE key = 'identity.versions'";
        let scoped = request().scoped(
            ritornel_store::WriteScope::Arbitrary,
            ritornel_store::InvalidationSet::NONE,
        );
        let written = rig.library.write(scoped, move |write| {
            let changed = write.connection().execute(of_other, [write.rev()])?;
            Ok(changed.to_string())
        });
        assert_eq!(written.unwrap().result_json, "1");
        rig.restart();
        assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);
        assert_eq!(catalog(&rig), before);
        let policy = attaching("");
        assert!(rig.library.unreconciled(&policy).unwrap().is_some());
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    #[tokio::test]
    async fn stop_leaves_a_look_to_the_next_start() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        let (policy, revision) = (attaching(""), rig.revision());
        rig.library.stop_resolving();
        assert!(matches!(
            reconcile(&rig.library, &policy),
            Err(crate::Error::WriterStopped)
        ));
        assert_eq!(rig.revision(), revision);
        rig.restart();
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    /// The catalog is read into memory for it once the server stops, and it is made all the
    /// same. The next start shows it.
    #[tokio::test]
    async fn correction_is_made_during_a_stop() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        let both = releases(&rig);
        rig.restart();
        rig.library.stop_resolving();
        let shown = rig.library.preview_merge(Kind::Release, &both).unwrap();
        assert_eq!((shown.now.len(), shown.after.len()), (2, 1));
        let merged = rig
            .library
            .merge(request(), Kind::Release, both, answered)
            .unwrap();
        assert!(!merged.projected);
        rig.restart();
        assert!(rig.library.catch_up_catalog_unbounded().unwrap().projected);
        assert_eq!(titles(&rig).len(), 1);
    }

    fn edit_title(rig: &Rig, title: &str) -> bool {
        let release = releases(rig)[0];
        let edited =
            rig.library
                .set_metadata_edit(request(), Kind::Release, release, "album", title);
        edited.unwrap().projected
    }

    #[tokio::test]
    async fn look_takes_over_a_correction() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        assert!(edit_title(&rig, "Tin Weather, Again"));
        assert!(rig.library.is_resident_resolved());
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather, Again"]);
    }

    #[tokio::test]
    async fn look_resolves_what_was_added_or_moved() {
        let mut rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        assert!(edit_title(&rig, "Tin Weather, Again"));
        rip(&mut rig, "Moss Arcade/Late", "Late", &FIRST, 30);
        rig.scan();
        assert!(!rig.library.is_resident_resolved());
        let both = releases(&rig);
        let merged = rig
            .library
            .merge(request(), Kind::Release, both, answered)
            .unwrap();
        assert!(!rig.library.is_resident_resolved());
        undo(&rig, &merged.written.result_json);
        assert!(!rig.library.is_resident_resolved());
    }

    #[tokio::test]
    async fn look_resolves_a_correction_that_was_not_projected() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        assert!(edit_title(&rig, "Tin Weather, Again"));
        rig.library.fail_next_catalog_projections(10);
        assert!(!edit_title(&rig, "Tin Weather"));
        assert!(!rig.library.is_resident_resolved());
    }

    #[tokio::test]
    async fn look_resolves_files_that_were_not_projected() {
        let mut rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        assert!(edit_title(&rig, "Tin Weather, Again"));
        rip(&mut rig, "Moss Arcade/Late", "Late", &FIRST, 30);
        rig.library.fail_next_catalog_projections(10);
        let source = rig.main.clone();
        assert!(
            rig.try_scan(&source, crate::ScanSettings::default())
                .is_err()
        );
        assert!(!rig.library.is_resident_resolved());
    }

    /// The next start projects the catalog, and looks at what is shown then.
    #[tokio::test]
    async fn look_is_not_noted_while_the_catalog_is_behind() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        rig.library.fail_next_catalog_projections(10);
        let release = releases(&rig)[0];
        let edited = rig.library.set_metadata_edit(
            request(),
            Kind::Release,
            release,
            "album",
            "Tin Weather, Again",
        );
        assert!(!edited.unwrap().projected);
        let kept = "SELECT rev FROM library_setting WHERE key = 'identity.reconciled'";
        let before = rig.one(kept);
        assert!(!reconcile(&rig.library, &attaching("")).unwrap());
        assert_eq!(rig.one(kept), before);
        rig.restart();
        let policy = attaching("");
        assert!(rig.library.unreconciled(&policy).unwrap().is_some());
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather, Again"]);
    }

    #[tokio::test]
    async fn other_rules_have_a_start_look_again() {
        let mut rig = folders_of(Rig::on_disk(), [MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        let other = attaching("disc_id.outcome = \"ask\"");
        assert!(rig.library.unreconciled(&other).unwrap().is_some());
        let program = "SELECT json_extract(value_json, '$.program') FROM library_setting
             WHERE key = 'identity.reconciled'";
        assert_eq!(rig.one(program), env!("CARGO_PKG_VERSION"));
        // What an earlier or a later release of the program looked at.
        let of_other = "UPDATE library_setting
             SET value_json = json_set(value_json, '$.program', '0.0.1')
             WHERE key = 'identity.reconciled'";
        let written = rig.library.write(
            request().scoped(
                ritornel_store::WriteScope::NonCatalog,
                ritornel_store::InvalidationSet::NONE,
            ),
            move |write| Ok(write.connection().execute(of_other, [])?.to_string()),
        );
        assert_eq!(written.unwrap().result_json, "1");
        rig.restart();
        let policy = attaching("");
        assert!(rig.library.unreconciled(&policy).unwrap().is_some());
    }

    #[tokio::test]
    async fn split_holds_until_it_is_undone() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        let before = releases(&rig);
        join(&rig);
        settle(&rig, &attaching(""));
        let release = releases(&rig)[0];
        let split = rig
            .library
            .split_release(request(), release, answered)
            .unwrap();
        assert!(split.projected);
        assert_eq!(titles(&rig), ["Night Side", "Tin Weather"]);
        assert_eq!(releases(&rig), before);
        assert!(albums(&rig).values().all(|page| page.discs.is_empty()));
        // Each is to be looked up by itself again, and that joins them no more.
        assert_eq!(checked(&rig, &attaching(""), READER).pending.len(), 2);
        match_both(&rig, "Night Side").await;
        assert!(!join(&rig));
        assert_eq!(titles(&rig).len(), 2);
        // It is an answer as others are.
        let ledger = rig
            .library
            .answers(AnswersParams::default())
            .unwrap()
            .answers;
        assert_eq!(
            (&ledger[0].verb, ledger[0].files),
            (&AnswerVerb::KeepApart, 6)
        );
        assert_eq!(ledger[0].title.as_deref(), Some("Tin Weather"));
        assert!(
            rig.library
                .split_release(request(), before[0], answered)
                .is_err()
        );

        undo(&rig, &split.written.result_json);
        assert_eq!(titles(&rig), ["Tin Weather"]);
        assert_eq!(albums(&rig)["Tin Weather"].discs.len(), 2);
        assert!(!join(&rig));
    }

    #[tokio::test]
    async fn refused_release_takes_its_set_apart() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        join(&rig);
        let release = releases(&rig)[0];
        refuse(&rig.library, 1, release, "set").unwrap();
        assert!(join(&rig));
        assert_eq!(titles(&rig).len(), 2);
        assert!(!join(&rig));
    }

    /// Without a word of either's title, and among an artist's other albums.
    #[tokio::test]
    async fn folders_that_were_not_kept_as_one_stay_two() {
        let mut rig = Rig::new();
        rip(
            &mut rig,
            "Moss Arcade/Tin Weather",
            "Tin Weather",
            &FIRST,
            10,
        );
        rip(
            &mut rig,
            "Moss Arcade/Night Side",
            "Night Side",
            &SECOND,
            20,
        );
        files(
            &mut rig,
            "Moss Arcade/Copper",
            &FIRST[..1],
            30,
            &[("TALB", "Copper")],
        );
        rig.scan();
        match_both(&rig, "Night Side").await;
        assert!(!join(&rig));
        assert_eq!(titles(&rig), ["Copper", "Night Side", "Tin Weather"]);
        // Right in the library's root no folder says anything.
        let rig = folders(["Tin Weather", "Night Side"], "Night Side").await;
        assert!(!join(&rig));
    }

    #[tokio::test]
    async fn one_title_is_enough_wherever_the_folders_are() {
        let rig = folders(
            ["Rips/Tin Weather", "Other/Bonus"],
            "Tin Weather (Bonus Disc)",
        )
        .await;
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    #[tokio::test]
    async fn discs_of_two_sources_stay_two() {
        // A lossy copy of the second disc.
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        for (number, (title, _)) in (1..).zip(SECOND) {
            let track = number.to_string();
            let tags = [
                ("TIT2", title),
                ("TALB", "Night Side"),
                ("TPE1", "Moss Arcade"),
                ("TPE2", "Moss Arcade"),
                ("TRCK", &track),
            ];
            write(&mut rig, &format!("{BONUS}/{number}.mp3"), &mp3(4, &tags));
        }
        rig.scan();
        let both = |rig: &Rig| rig.library.set_parts(|_| true).unwrap();
        attach(&rig, "Tin Weather", &FIRST, on_discs("set", "g", &BOTH, 0)).await;
        let night = super::super::by_hand::open(&rig)["Night Side"];
        by_hand::choose(&rig.library, 1, night, "set").unwrap();
        describe(&rig, "set", moss_arcade(), &BOTH, true);
        assert_eq!(both(&rig)[0].parts.len(), 2);
        assert!(!join(&rig));
        assert_eq!(titles(&rig).len(), 2);

        // A lossless download beside a rip: it has no log.
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        let tags = [("TALB", "Night Side"), ("TPE2", "Moss Arcade")];
        files(&mut rig, BONUS, &SECOND, 20, &tags);
        rig.scan();
        attach(&rig, "Tin Weather", &FIRST, on_discs("set", "g", &BOTH, 0)).await;
        let night = super::super::by_hand::open(&rig)["Night Side"];
        by_hand::choose(&rig.library, 1, night, "set").unwrap();
        describe(&rig, "set", moss_arcade(), &BOTH, true);
        assert_eq!(both(&rig)[0].parts.len(), 2);
        assert!(!join(&rig));
        assert_eq!(titles(&rig).len(), 2);
    }

    #[tokio::test]
    async fn albums_that_no_release_has_together_stay_two() {
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
        rig.scan();
        // One album by its release group, on two releases of a disc each.
        attach(
            &rig,
            "Tin Weather",
            &FIRST,
            on_discs("one", "g", &[&FIRST], 0),
        )
        .await;
        let mut night = on_discs("two", "g", &[&SECOND], 0);
        night.title = "Night Side".to_owned();
        attach(&rig, "Night Side", &SECOND, night).await;
        describe(&rig, "one", moss_arcade(), &[&FIRST], false);
        describe(&rig, "two", moss_arcade(), &[&SECOND], false);
        assert!(!join(&rig));
        assert_eq!(titles(&rig).len(), 2);
        // A release with both, but divided otherwise.
        let divided: [&[Song]; 2] = [&[FIRST[0], FIRST[1]], &[FIRST[2], SECOND[0]]];
        describe(&rig, "one", moss_arcade(), &divided, false);
        assert!(!join(&rig));
    }

    #[tokio::test]
    async fn bonus_disc_joins_an_album_that_was_matched_to_another_edition() {
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        rip(&mut rig, BONUS, "Tin Weather Bonus Disc", &SECOND, 20);
        rig.scan();
        attach(
            &rig,
            "Tin Weather",
            &FIRST,
            on_discs("one", "g", &[&FIRST], 0),
        )
        .await;
        let mut bonus = on_discs("set", "g", &BOTH, 1);
        bonus.title = "Tin Weather Bonus Disc".to_owned();
        attach(&rig, "Tin Weather Bonus Disc", &SECOND, bonus).await;
        // Its document is of before the media were stored: the match tells them.
        describe(&rig, "set", moss_arcade(), &BOTH, false);
        crate::invent::testing::tamper(
            &rig.library,
            "UPDATE credit_document SET document_zstd = zstd_compress(replace(
               CAST(zstd_decompress(document_zstd) AS TEXT), ',\"media_tracks\":[3,3]', ''))",
        );
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
        let discs = &albums(&rig)["Tin Weather"].discs;
        assert!(discs.iter().all(|disc| disc.title.is_none()), "{discs:?}");
    }

    /// The precondition that was wrong is put right on the disk, and a scan is enough.
    #[tokio::test]
    async fn set_is_made_once_a_scan_finds_its_folders_together() {
        let mut rig = Rig::new();
        rip(
            &mut rig,
            "Moss Arcade/Tin Weather",
            "Tin Weather",
            &FIRST,
            10,
        );
        rip(&mut rig, "Other/Night Side", "Night Side", &SECOND, 20);
        rig.scan();
        match_both(&rig, "Night Side").await;
        assert!(!join(&rig));
        let (from, to) = (rig.root().join("Other"), rig.root().join("Moss Arcade"));
        std::fs::rename(from.join("Night Side"), to.join("Night Side")).unwrap();
        rig.scan();
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    #[tokio::test]
    async fn set_is_made_once_no_other_album_is_beside_it() {
        let mut rig = Rig::new();
        rip(
            &mut rig,
            "Moss Arcade/Tin Weather",
            "Tin Weather",
            &FIRST,
            10,
        );
        rip(
            &mut rig,
            "Moss Arcade/Night Side",
            "Night Side",
            &SECOND,
            20,
        );
        files(
            &mut rig,
            "Moss Arcade/Copper",
            &FIRST[..1],
            30,
            &[("TALB", "Copper")],
        );
        rig.scan();
        match_both(&rig, "Night Side").await;
        assert!(!join(&rig));
        std::fs::rename(
            rig.root().join("Moss Arcade/Copper"),
            rig.root().join("Copper"),
        )
        .unwrap();
        rig.scan();
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Copper", "Tin Weather"]);
    }

    #[tokio::test]
    async fn set_is_made_once_a_missing_log_is_scanned() {
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        let tags = [("TALB", "Night Side"), ("TPE2", "Moss Arcade")];
        files(&mut rig, BONUS, &SECOND, 20, &tags);
        rig.scan();
        attach(&rig, "Tin Weather", &FIRST, on_discs("set", "g", &BOTH, 0)).await;
        choose(&rig, 1, "Night Side", "set");
        describe(&rig, "set", moss_arcade(), &BOTH, true);
        assert!(!join(&rig));
        write(
            &mut rig,
            &format!("{BONUS}/rip.log"),
            log(&SECOND, 0).as_bytes(),
        );
        rig.scan();
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    /// Adds a file to the second disc of a set that is there, splits it, and gives how
    /// many tracks each album has.
    fn split_with_an_added_file(rig: &Rig) -> Vec<(String, usize)> {
        let release = releases(rig)[0];
        assert_eq!(albums(rig)["Tin Weather"].tracks.len(), 7);
        let split = rig.library.split_release(request(), release, answered);
        assert!(split.unwrap().projected);
        let all = albums(rig).into_iter();
        all.map(|(title, page)| (title, page.tracks.len()))
            .collect()
    }

    fn parted(bonus: &str) -> Vec<(String, usize)> {
        vec![("Tin Weather".to_owned(), 3), (bonus.to_owned(), 4)]
    }

    const EXTRA: [Song; 1] = [("Copper Wire", 77)];

    /// Without logs, so that both discs may be in one folder.
    fn choose_both(rig: &Rig, bonus: &str) {
        choose(rig, 1, "Tin Weather", "set");
        choose(rig, 2, bonus, "set");
        describe(rig, "set", moss_arcade(), &BOTH, false);
    }

    #[test]
    fn file_added_to_a_disc_goes_with_it_when_both_share_a_folder() {
        let bonus = "Tin Weather (Bonus Disc)";
        let mut rig = Rig::new();
        let tags = |album| [("TALB", album), ("TPE2", "Moss Arcade")];
        files(&mut rig, FOLDER, &FIRST, 10, &tags("Tin Weather"));
        files(&mut rig, FOLDER, &SECOND, 20, &tags(bonus));
        rig.scan();
        choose_both(&rig, bonus);
        assert!(join(&rig));
        let more = [("TALB", bonus), ("TPE2", "Moss Arcade"), ("TRCK", "4")];
        files(&mut rig, FOLDER, &EXTRA, 40, &more);
        rig.scan();
        assert_eq!(split_with_an_added_file(&rig), parted(bonus));
    }

    #[test]
    fn file_added_to_a_disc_goes_with_it_when_two_roots_have_the_folder() {
        let mut rig = Rig::new();
        let other = rig.add_root("other");
        let to = rig.scratch.path().join("other").join(FOLDER);
        std::fs::create_dir_all(to.parent().unwrap()).unwrap();
        // Both are called alike, in the one folder of either root.
        let bonus = "Tin Weather [Bonus Disc]";
        let tags = |album| [("TALB", album), ("TPE2", "Moss Arcade")];
        files(&mut rig, FOLDER, &SECOND, 20, &tags(bonus));
        std::fs::rename(rig.root().join(FOLDER), &to).unwrap();
        files(&mut rig, FOLDER, &FIRST, 10, &tags("Tin Weather"));
        rig.scan();
        rig.try_scan(&other, crate::ScanSettings::default())
            .unwrap();
        choose_both(&rig, bonus);
        assert!(join(&rig));
        let more = [("TALB", bonus), ("TPE2", "Moss Arcade"), ("TRCK", "4")];
        files(&mut rig, "New", &EXTRA, 40, &more);
        std::fs::rename(
            rig.root().join("New/01 Copper Wire.aiff"),
            to.join("04.aiff"),
        )
        .unwrap();
        rig.try_scan(&other, crate::ScanSettings::default())
            .unwrap();
        assert_eq!(split_with_an_added_file(&rig), parted(bonus));
    }

    /// The album whose bonus disc is proposed as its second, with both matched too.
    fn proposed() -> (Rig, Vec<ritornel_contract::Confirmation>) {
        let rig = crate::proposal_tests::album();
        choose(&rig, 1, "Tin Weather", "set");
        choose(&rig, 2, "Tin Weather (Bonus Disc)", "set");
        let main: [Song; 3] = [("Paper Kites", 75), ("Low Tide", 120), ("Salt Roads", 90)];
        let bonus: [Song; 2] = [("Glass Harbour", 200), ("Far Lights", 300)];
        describe(&rig, "set", moss_arcade(), &[&main, &bonus], false);
        let answers = answers(&rig);
        (rig, answers)
    }

    /// A yes to each of the two discs' albums, the first disc's first.
    fn answers(rig: &Rig) -> Vec<ritornel_contract::Confirmation> {
        let list = rig.library.curation_list(true).unwrap().proposals;
        let mut albums: Vec<_> = list.into_iter().filter(|of| of.kind == "album").collect();
        albums.sort_by_key(|of| of.folder.clone());
        let yes = albums
            .into_iter()
            .map(|of| ritornel_contract::Confirmation {
                proposal_id: of.proposal_id,
                mb_release_group_id: crate::proposal_tests::GROUP.to_owned(),
                mb_release_id: None,
                fingerprint: of.fingerprint,
            });
        yes.collect()
    }

    fn confirm(rig: &Rig, answers: Vec<ritornel_contract::Confirmation>) {
        let done = rig
            .library
            .confirm(request(), answers, |_, _, _| String::new());
        assert!(done.unwrap().projected);
    }

    #[test]
    fn preview_of_a_yes_about_a_set_is_what_the_yes_does() {
        for both in [false, true] {
            let (rig, _) = proposed();
            assert!(join(&rig));
            let mut answers = answers(&rig);
            answers.truncate(if both { 2 } else { 1 });
            let choices: Vec<_> = answers
                .iter()
                .map(|of| ritornel_contract::Choice {
                    proposal_id: of.proposal_id,
                    mb_release_group_id: Some(of.mb_release_group_id.clone()),
                    mb_release_id: None,
                })
                .collect();
            let shown = rig.library.preview(&choices).unwrap();
            confirm(&rig, answers);
            let mut now: Vec<(Option<String>, u32)> = albums(&rig)
                .into_values()
                .map(|page| (page.tile.title, page.tracks.len() as u32))
                .collect();
            now.sort();
            let after = shown.after.into_iter().map(|of| (of.title, of.tracks));
            let mut after: Vec<_> = after.collect();
            after.sort();
            assert_eq!(after, now, "both: {both}");
        }
    }

    #[test]
    fn set_that_a_person_answered_about_is_none_to_split() {
        let (rig, _) = proposed();
        assert!(join(&rig));
        assert_eq!(albums(&rig)["Tin Weather"].discs.len(), 2);
        confirm(&rig, answers(&rig));
        let page = &albums(&rig)["Tin Weather"];
        // One album by the person's word now, and not by the set.
        assert_eq!((page.tracks.len(), page.discs.len()), (5, 0));
        let split = rig
            .library
            .split_release(request(), page.release_id.into(), answered);
        assert!(split.is_err());
    }

    #[test]
    fn set_with_no_effect_is_not_stored() {
        let (rig, answers) = proposed();
        confirm(&rig, answers[..1].to_vec());
        let revision = catalog(&rig);
        assert!(!join(&rig));
        assert_eq!(
            (sets_stored(&rig), catalog(&rig)),
            ("0".to_owned(), revision)
        );

        let (rig, _) = proposed();
        let apart = albums(&rig).into_values();
        let apart = apart.map(|page| page.release_id.into()).collect();
        rig.library.keep_apart(request(), apart, answered).unwrap();
        let revision = catalog(&rig);
        assert!(!join(&rig));
        assert_eq!(
            (sets_stored(&rig), catalog(&rig)),
            ("0".to_owned(), revision)
        );
    }

    fn date(rig: &Rig, release: Id, date: &str) {
        let edited = rig
            .library
            .set_metadata_edit(request(), Kind::Release, release, "date", date);
        assert!(edited.unwrap().projected);
    }

    /// What is shown of two albums that a person edited each of.
    fn shown_apart(rig: &Rig) -> Vec<(String, Option<i64>, Option<String>, usize)> {
        let pages = albums(rig).into_iter();
        pages
            .map(|(title, page)| {
                let credit = page.tile.artist_credit.map(|of| of.text);
                (title, page.tile.year, credit, page.tracks.len())
            })
            .collect()
    }

    fn both_edited() -> Vec<(String, Option<i64>, Option<String>, usize)> {
        [("Night Side", 1992), ("Tin Weather", 1991)]
            .map(|(title, year)| {
                let by = Some("Moss Arcade".to_owned());
                (title.to_owned(), Some(year), by, 3)
            })
            .to_vec()
    }

    #[tokio::test]
    async fn two_albums_that_a_person_edited_are_no_set() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        let ids = ["Tin Weather", "Night Side"].map(|of| albums(&rig)[of].release_id.into());
        date(&rig, ids[0], "1991");
        date(&rig, ids[1], "1992");
        assert_eq!(shown_apart(&rig), both_edited());
        assert!(!join(&rig));
        assert_eq!(sets_stored(&rig), "0");
        assert_eq!(shown_apart(&rig), both_edited());
        // With one of the edits taken back they are.
        let back = rig
            .library
            .withdraw_metadata_edit(request(), Kind::Release, ids[1], "date");
        assert!(back.unwrap().unwrap().projected);
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
    }

    /// The set was there first, and both were edited while it was split.
    #[tokio::test]
    async fn set_that_edits_keep_from_being_one_release_is_withdrawn() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        assert!(join(&rig));
        let release = releases(&rig)[0];
        let split = rig.library.split_release(request(), release, answered);
        let ids = ["Tin Weather", "Night Side"].map(|of| albums(&rig)[of].release_id.into());
        date(&rig, ids[0], "1991");
        date(&rig, ids[1], "1992");
        undo(&rig, &split.unwrap().written.result_json);
        assert_eq!(shown_apart(&rig), both_edited());
        match_both(&rig, "Night Side").await;
        assert!(join(&rig));
        assert_eq!(shown_apart(&rig), both_edited());
        assert!(!join(&rig));
        assert_eq!(sets_stored(&rig), "1");
    }

    #[tokio::test]
    async fn document_that_comes_while_sets_are_looked_for_is_not_missed() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        let forgotten = "DELETE FROM credit_document";
        rig.library
            .write(
                request().scoped(
                    ritornel_store::WriteScope::Arbitrary,
                    ritornel_store::InvalidationSet::NONE,
                ),
                move |write| {
                    write.connection().execute(forgotten, [])?;
                    Ok(String::new())
                },
            )
            .unwrap();
        let policy = attaching("");
        let looked_at = rig.library.unreconciled(&policy).unwrap().unwrap();
        let found = found_sets(&rig.library, &policy).unwrap();
        assert!(found.is_empty());
        describe(&rig, "set", moss_arcade(), &BOTH, true);
        assert!(!rig.library.reconcile(found, looked_at).unwrap());
        assert!(rig.library.unreconciled(&policy).unwrap().is_some());
        // The second look of `join` finds nothing, and there is no third.
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
        assert_eq!(rig.library.unreconciled(&policy).unwrap(), None);
    }

    /// The decision about the release of this title, changed so and stored again.
    fn amend(rig: &Rig, title: &str, change: impl FnOnce(&mut StoredDecision)) {
        let mut read = rig.library.identifiable().unwrap().unwrap();
        let mut all = read.releases.iter();
        let id = all.find(|(_, of)| of.album.names[0] == title).unwrap().0;
        let mut decision = read.decisions.remove(&id).unwrap();
        change(&mut decision);
        let all = BTreeMap::from([(id, decision)]).into();
        assert!(rig.library.store_decisions(read.mark, all).unwrap());
    }

    fn outcomes(rig: &Rig) -> Vec<DecisionOutcome> {
        let read = rig.library.identifiable().unwrap().unwrap();
        read.decisions.values().map(|of| of.outcome).collect()
    }

    /// What credits are wanted of: matches, and what discs are only suggested to be of.
    fn wanted(rig: &Rig) -> (usize, Vec<String>) {
        let read = rig.library.credited(|_| true).unwrap();
        let set = Identifier {
            scheme: MUSICBRAINZ.to_owned(),
            value: "set".to_owned(),
        };
        // An answer about it is waited for as long.
        let is_wanted = rig.library.is_matched_to(&set, |_| true).unwrap();
        assert_eq!(is_wanted, read.parts.iter().any(|of| of.to == set));
        let parts = read.parts.into_iter().map(|of| of.to.value);
        (read.albums.len(), parts.collect())
    }

    #[tokio::test]
    async fn disc_alone_stays_suggested_until_its_sibling_is_there() {
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        rig.scan();
        attach(&rig, "Tin Weather", &FIRST, on_discs("set", "g", &BOTH, 0)).await;
        // What it is a disc of is asked about, and it is credited by nothing.
        assert_eq!(wanted(&rig), (0, vec!["set".to_owned()]));
        describe(&rig, "set", moss_arcade(), &BOTH, true);
        assert!(!join(&rig));
        settle(&rig, &attaching(""));
        assert_eq!(outcomes(&rig), [DecisionOutcome::Suggested]);
        assert_eq!(sets_stored(&rig), "0");
        rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
        rig.scan();
        let mut bonus = on_discs("set", "g", &BOTH, 1);
        bonus.title = "Night Side".to_owned();
        attach(&rig, "Night Side", &SECOND, bonus).await;
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);
        assert_eq!(albums(&rig)["Tin Weather"].discs.len(), 2);
    }

    #[tokio::test]
    async fn disc_that_anything_else_holds_is_in_no_set() {
        for reason in [
            None,
            Some("album"),
            Some("album_type"),
            Some("artist"),
            Some("disc_conflict"),
            Some("download_only"),
            Some("incomplete_answer"),
            Some("lengths"),
            Some("missing_gaps"),
            Some("performer"),
            Some("rival"),
            Some("search_details"),
            Some("short_release"),
            Some("sibling_set"),
            Some("titles"),
            Some("track_count"),
            Some("unknown_length"),
            Some("va_tracks"),
            Some("version"),
        ] {
            let rig = folders([MAIN, BONUS], "Night Side").await;
            amend(&rig, "Night Side", |of| {
                of.reason = reason.map(str::to_owned)
            });
            assert!(!join(&rig), "{reason:?}");
            assert_eq!(sets_stored(&rig), "0", "{reason:?}");
        }
        // The same word is said of what only looks like some media of a release.
        for step in ["toc", "search", "file_identifier"] {
            let rig = folders([MAIN, BONUS], "Night Side").await;
            amend(&rig, "Night Side", |of| of.step = Some(step.to_owned()));
            assert!(!join(&rig), "{step}");
        }
        let rig = folders([MAIN, BONUS], "Night Side").await;
        amend(&rig, "Night Side", |of| {
            of.matched.as_mut().unwrap().edition_track_count = None;
        });
        assert!(!join(&rig));
        // Neither is it asked what such a release has on its discs.
        let rig = folders([MAIN, BONUS], "Night Side").await;
        assert_eq!(wanted(&rig), (0, vec!["set".to_owned()]));
        for title in ["Tin Weather", "Night Side"] {
            amend(&rig, title, |of| of.reason = Some("rival".to_owned()));
        }
        assert_eq!(wanted(&rig), (0, Vec::new()));
    }

    /// Its files may be another disc, which goes before that others are missing.
    #[tokio::test]
    async fn disc_without_its_gaps_is_held_for_them() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        let read = rig.library.identifiable().unwrap().unwrap();
        let mut evidence = read.releases.into_iter().map(|(_, of)| of);
        let is_first = |of: &Evidence| of.album.names[0] == "Tin Weather";
        let mut evidence = evidence.find(is_first).unwrap();
        evidence.discs[0].gapless = true;
        let release = on_discs("set", "g", &BOTH, 0);
        let fake = Fake {
            discs: BTreeMap::from([(disc_id(&FIRST), vec![release])]),
            ..Fake::default()
        };
        let found = decided(&evidence, &fake).await;
        assert_eq!(found.reason.as_deref(), Some("missing_gaps"));
        assert!(!found.is_held_as_part());
    }

    /// A hub of before said only that its other discs are missing.
    #[tokio::test]
    async fn stored_reason_hides_no_missing_gaps() {
        const SHORT: [Song; 3] = [("Paper Tides", 1_000), ("Low Sun", 1_100), ("Relay", 900)];
        const LOGGED: [Song; 3] = [("Paper Tides", 1_075), ("Low Sun", 1_210), ("Relay", 900)];
        for (songs, is_one) in [(&LOGGED, true), (&SHORT, false)] {
            let mut rig = Rig::new();
            let tags = [("TALB", "Tin Weather"), ("TPE2", "Moss Arcade")];
            files(&mut rig, MAIN, songs, 10, &tags);
            let path = format!("{MAIN}/rip.log");
            write(&mut rig, &path, log(&LOGGED, 0).as_bytes());
            rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
            rig.scan();
            let both: [&[Song]; 2] = [&LOGGED, &SECOND];
            for (at, title) in ["Tin Weather", "Night Side"].into_iter().enumerate() {
                let mut release = on_discs("set", "g", &both, at);
                release.title = title.to_owned();
                let fake = Fake {
                    discs: BTreeMap::from([(disc_id(both[at]), vec![release])]),
                    ..Fake::default()
                };
                let read = rig.library.identifiable().unwrap().unwrap();
                let mut all = read.releases.iter();
                let (id, evidence) = all.find(|(_, of)| of.album.names[0] == title).unwrap();
                let mut decision = decided(evidence, &fake).await;
                assert_eq!(decision.outcome, DecisionOutcome::Suggested);
                decision.reason = Some("part_of_set".to_owned());
                let all = BTreeMap::from([(*id, decision)]).into();
                assert!(rig.library.store_decisions(read.mark, all).unwrap());
            }
            describe(&rig, "set", moss_arcade(), &both, false);
            assert_eq!(join(&rig), is_one);
        }
    }

    /// Policy 10 was of before there were such reasons, and is still the policy.
    #[tokio::test]
    async fn suggestions_with_no_reason_are_given_theirs() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        for title in ["Tin Weather", "Night Side"] {
            amend(&rig, title, |of| of.reason = None);
        }
        assert!(!join(&rig));
        settle(&rig, &attaching(""));
        let reasons = |rig: &Rig| {
            let read = rig.library.identifiable().unwrap().unwrap();
            let all = read.decisions.into_values();
            all.map(|of| of.reason).collect::<Vec<_>>()
        };
        assert_eq!(
            reasons(&rig),
            [
                Some("part_of_set".to_owned()),
                Some("part_of_set".to_owned())
            ]
        );
        // Once is enough, though each is looked up again where that can be done.
        let again = checked(&rig, &attaching(""), READER);
        assert_eq!((again.demoted.len(), again.pending.len()), (0, 2));
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);

        // Not one that is by something else, or is of other files or another policy.
        let ask = attaching("disc_id.outcome = \"ask\"").recorded_version();
        let changes: [fn(&mut StoredDecision, &str); 4] = [
            |of, _| of.step = Some("toc".to_owned()),
            |of, _| of.matched.as_mut().unwrap().edition_track_count = None,
            |of, _| of.evidence.describing = [0; 32],
            |of, ask| of.versions.policy = ask.to_owned(),
        ];
        for (at, change) in changes.into_iter().enumerate() {
            let rig = folders([MAIN, BONUS], "Night Side").await;
            amend(&rig, "Night Side", |of| {
                of.reason = None;
                change(of, &ask);
            });
            settle(&rig, &attaching(""));
            assert!(reasons(&rig).contains(&None), "{at}");
            assert!(!join(&rig), "{at}");
        }
    }

    /// Two lookups that say otherwise of the third medium settle nothing.
    #[tokio::test]
    async fn medium_is_no_audio_only_if_every_lookup_says_so() {
        let three: [&[Song]; 3] = [&FIRST, &SECOND, &super::super::tiers::THIRD];
        for (formats, is_one) in [
            (["DVD-Video", "DVD-Video"], true),
            (["DVD-Video", "CD"], false),
            (["CD", "DVD-Video"], false),
        ] {
            let mut rig = Rig::new();
            rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
            rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
            rig.scan();
            for (at, title) in ["Tin Weather", "Night Side"].into_iter().enumerate() {
                let mut release = on_discs("set", "g", &three, at);
                release.title = title.to_owned();
                release.media[2].format = Some(formats[at].to_owned());
                attach(&rig, title, three[at], release).await;
            }
            describe(&rig, "set", moss_arcade(), &three, false);
            assert_eq!(join(&rig), is_one, "{formats:?}");
        }
    }

    /// The listener's own policy leaves every match to them, and this one with it.
    #[tokio::test]
    async fn policy_that_only_asks_makes_no_set_of_suggestions() {
        let ask = attaching("disc_id.outcome = \"ask\"");
        for made_by in [attaching("").recorded_version(), ask.recorded_version()] {
            let rig = folders([MAIN, BONUS], "Night Side").await;
            for title in ["Tin Weather", "Night Side"] {
                amend(&rig, title, |of| of.versions.policy = made_by.clone());
            }
            assert!(!reconcile(&rig.library, &ask).unwrap());
            assert_eq!(sets_stored(&rig), "0");
        }
        // Nor do suggestions of that policy count for one that attaches.
        let rig = folders([MAIN, BONUS], "Night Side").await;
        amend(&rig, "Night Side", |of| {
            of.versions.policy = ask.recorded_version();
        });
        assert!(!join(&rig));
    }

    #[tokio::test]
    async fn set_that_lacks_a_disc_of_audio_is_not_made() {
        let three: [&[Song]; 3] = [&FIRST, &SECOND, &super::super::tiers::THIRD];
        // Unless the other medium has no audio, as that of a film.
        for (format, is_one) in [("CD", false), ("DVD-Video", true)] {
            let mut rig = Rig::new();
            rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
            rip(&mut rig, BONUS, "Night Side", &SECOND, 20);
            rig.scan();
            for (at, title) in ["Tin Weather", "Night Side"].into_iter().enumerate() {
                let mut release = on_discs("set", "g", &three, at);
                release.title = title.to_owned();
                release.media[2].format = Some(format.to_owned());
                attach(&rig, title, three[at], release).await;
            }
            describe(&rig, "set", moss_arcade(), &three, false);
            assert_eq!(join(&rig), is_one, "{format}");
        }
    }

    /// Matches of before such were held are suggestions now. They say why, so that they
    /// make a set also where nothing can be looked up.
    #[tokio::test]
    async fn discs_that_were_attached_before_are_a_set_once_demoted() {
        let rig = folders([MAIN, BONUS], "Night Side").await;
        for title in ["Tin Weather", "Night Side"] {
            amend(&rig, title, |of| {
                (of.outcome, of.reason) = (DecisionOutcome::Attached, None);
            });
        }
        settle(&rig, &attaching(""));
        assert_eq!(outcomes(&rig), [DecisionOutcome::Suggested; 2]);
        assert_eq!(wanted(&rig).1, ["set"]);
        assert!(join(&rig));
        assert_eq!(titles(&rig), ["Tin Weather"]);

        // One whose files say something else by now is demoted for more than that.
        let mut rig = Rig::new();
        rip(&mut rig, MAIN, "Tin Weather", &FIRST, 10);
        rig.scan();
        attach(&rig, "Tin Weather", &FIRST, on_discs("set", "g", &BOTH, 0)).await;
        amend(&rig, "Tin Weather", |of| {
            (of.outcome, of.reason) = (DecisionOutcome::Attached, None);
        });
        rip(&mut rig, MAIN, "Tin Weather!", &FIRST, 10);
        rig.scan();
        let left = settle(&rig, &attaching("")).unwrap();
        assert_eq!(
            (left.outcome, left.reason),
            (DecisionOutcome::Suggested, None)
        );
    }

    /// The bonus disc has a title of its own, and is among the artist's other albums.
    #[tokio::test]
    async fn folders_of_one_name_side_by_side_were_kept_as_one() {
        for (folder, is_one) in [
            ("Moss Arcade/Tin Weather [Deluxe Edition Bonus Disc]", true),
            ("Moss Arcade/Tin Weather Bonus Disc", true),
            ("Moss Arcade/Night Side", false),
            // Not beside each other.
            ("Other/Tin Weather [Bonus Disc]", false),
        ] {
            let mut rig = Rig::new();
            rip(
                &mut rig,
                "Moss Arcade/Tin Weather",
                "Tin Weather",
                &FIRST,
                10,
            );
            rip(&mut rig, folder, "Night Side", &SECOND, 20);
            files(
                &mut rig,
                "Moss Arcade/Copper",
                &FIRST[..1],
                30,
                &[("TALB", "Copper")],
            );
            rig.scan();
            match_both(&rig, "Night Side").await;
            assert_eq!(join(&rig), is_one, "{folder}");
        }
    }
}

mod copies {
    use super::*;

    #[tokio::test]
    async fn copies_of_one_album_are_versions_until_kept_separate() {
        let mut rig = Rig::new();
        rip(&mut rig, "A/One", "Tin Weather Vol. 2", &FIRST, 10);
        rip(&mut rig, "B/Two", "Tin Weather Volume Two", &FIRST, 40);
        rig.scan();
        for (title, edition) in [("Tin Weather Vol. 2", "1"), ("Tin Weather Volume Two", "2")] {
            let mut release = on_discs(edition, "g", &[&FIRST], 0);
            release.title = title.to_owned();
            attach(&rig, title, &FIRST, release).await;
        }
        assert!(join(&rig));
        let all = albums(&rig);
        assert_eq!(all.len(), 1);
        let page = all.values().next().unwrap();
        assert_eq!(page.versions.len(), 1);
        // Nothing of the match changes with it.
        assert_eq!(checked(&rig, &attaching(""), READER).pending.len(), 0);

        let both = vec![page.release_id.into(), page.versions[0].release_id.into()];
        let apart = rig.library.keep_apart(request(), both, answered).unwrap();
        assert_eq!(titles(&rig).len(), 2);
        assert!(!join(&rig));
        undo(&rig, &apart.written.result_json);
        assert_eq!(titles(&rig).len(), 1);
    }
}

mod artists {
    use super::*;

    /// An album by each spelling, and each matched to one by the artist of that ID.
    async fn two_albums(names: [&str; 2], ids: [&str; 2]) -> Rig {
        two_albums_of(Rig::new(), names, ids).await
    }

    async fn two_albums_of(mut rig: Rig, names: [&str; 2], ids: [&str; 2]) -> Rig {
        let albums = [("Tin Weather", FIRST, 10), ("Night Side", SECOND, 20)];
        for ((title, songs, seed), name) in albums.iter().zip(names) {
            let tags = [("TALB", *title), ("TPE1", name), ("TPE2", name)];
            files(&mut rig, title, songs, *seed, &tags);
            write(
                &mut rig,
                &format!("{title}/rip.log"),
                log(songs, 0).as_bytes(),
            );
        }
        rig.scan();
        for (((title, songs, _), name), id) in albums.iter().zip(names).zip(ids) {
            let mut release = on_discs(title, title, &[songs], 0);
            release.title = (*title).to_owned();
            release.artists = by_artist(name, id);
            release.album_artists = by_artist(name, id);
            attach(&rig, title, songs, release).await;
            describe(&rig, title, by_artist("The Moss Trio", id), &[songs], false);
        }
        rig
    }

    /// The IDs that an artist's pictures are looked for by.
    fn matched_id(rig: &Rig, artist: &ArtistPage) -> Option<String> {
        let of = ArtworkOf::Portrait(artist.artist.artist_id.into());
        let record = rig.library.artwork_record(of).unwrap()?;
        record.of.matched().map(|id| id.value.clone())
    }

    /// What a projection resolved is taken over by a look only for the credits of then.
    #[tokio::test]
    async fn credits_stored_since_a_projection_join_the_artists() {
        let rig = two_albums(["Moss Trio", "The Moss Trio"], [TRIO, OTHER_TRIO]).await;
        assert!(!join(&rig));
        let release = albums(&rig)["Tin Weather"].release_id.into();
        let edited =
            rig.library
                .set_metadata_edit(request(), Kind::Release, release, "date", "1987");
        assert!(edited.unwrap().projected);
        for title in ["Tin Weather", "Night Side"] {
            let songs = if title == "Tin Weather" {
                FIRST
            } else {
                SECOND
            };
            describe(
                &rig,
                title,
                by_artist("The Moss Trio", TRIO),
                &[&songs],
                false,
            );
        }
        assert!(join(&rig));
        assert_eq!(wall(&rig), [("The Moss Trio".to_owned(), 2)]);
    }

    #[tokio::test]
    async fn start_joins_artists_that_were_matched_before_the_stop() {
        let names = ["Moss Trio", "The Moss Trio"];
        let mut rig = two_albums_of(Rig::on_disk(), names, [TRIO; 2]).await;
        rig.restart();
        assert!(join(&rig));
        assert_eq!(wall(&rig), [("The Moss Trio".to_owned(), 2)]);
    }

    #[tokio::test]
    async fn two_spellings_of_one_artist_have_one_page_until_kept_separate() {
        let rig = two_albums(["Moss Trio", "The Moss Trio"], [TRIO; 2]).await;
        assert_eq!(wall(&rig).len(), 2);
        assert!(join(&rig));
        assert_eq!(wall(&rig), [("The Moss Trio".to_owned(), 2)]);
        let page = artist(&rig, "The Moss Trio");
        assert_eq!(page.also_tagged_as.len(), 1);
        let alias = &page.also_tagged_as[0];
        assert_eq!(alias.name, "Moss Trio");
        assert_eq!(matched_id(&rig, &page).as_deref(), Some(TRIO));
        // An artist changes nothing of what an album is identified by.
        assert_eq!(checked(&rig, &attaching(""), READER).pending.len(), 0);
        let rebuilt = rig.library.rebuild_display(request()).unwrap();
        assert!(rebuilt.0.catalog_revision > 0);
        assert_eq!(wall(&rig).len(), 1);

        let both = vec![page.artist.artist_id.into(), alias.artist_id.into()];
        let apart = rig
            .library
            .keep_artists_apart(request(), both, answered)
            .unwrap();
        assert!(apart.projected);
        assert_eq!(wall(&rig).len(), 2);
        assert!(!join(&rig));
        for name in ["Moss Trio", "The Moss Trio"] {
            let page = artist(&rig, name);
            assert!(page.also_tagged_as.is_empty());
            // Each has the portrait of the one ID, as before.
            assert_eq!(matched_id(&rig, &page).as_deref(), Some(TRIO));
        }
        // It goes before a merge, which is refused.
        let both =
            ["Moss Trio", "The Moss Trio"].map(|name| artist(&rig, name).artist.artist_id.into());
        let merged = rig
            .library
            .merge(request(), Kind::Artist, both.to_vec(), answered);
        assert!(merged.is_err());

        undo(&rig, &apart.written.result_json);
        assert_eq!(wall(&rig).len(), 1);
        assert!(!join(&rig));
    }

    #[tokio::test]
    async fn one_name_of_two_artists_has_two_pages() {
        let mut rig = two_albums(["Moss Trio"; 2], [TRIO, OTHER_TRIO]).await;
        let before = artist(&rig, "Moss Trio");
        // The two IDs are pooled, so there is no portrait of either.
        assert_eq!(matched_id(&rig, &before), None);
        assert!(join(&rig));
        assert_eq!(
            wall(&rig),
            [("Moss Trio".to_owned(), 1), ("Moss Trio".to_owned(), 1)]
        );
        let list = rig
            .library
            .list_artists(&ListParams::default())
            .unwrap()
            .items;
        let ids: std::collections::BTreeSet<_> = list
            .iter()
            .map(|row| {
                let page = rig
                    .library
                    .artist_page(row.artist_id.into())
                    .unwrap()
                    .unwrap();
                matched_id(&rig, &page)
            })
            .collect();
        let both = [TRIO, OTHER_TRIO].map(|id| Some(id.to_owned()));
        assert_eq!(ids, both.into());
        assert!(
            list.iter()
                .any(|row| row.artist_id == before.artist.artist_id)
        );

        // Another scan, and an album that nothing is known of, leave it so.
        let tags = [
            ("TALB", "Copper"),
            ("TPE1", "Moss Trio"),
            ("TPE2", "Moss Trio"),
        ];
        files(&mut rig, "Copper", &FIRST[..1], 50, &tags);
        rig.scan();
        assert!(!join(&rig));
        let mut counts: Vec<u64> = wall(&rig).into_iter().map(|(_, albums)| albums).collect();
        counts.sort_unstable();
        assert_eq!(counts, [1, 2]);

        // A person may say that they are one.
        let both: Vec<Id> = list.iter().map(|row| row.artist_id.into()).collect();
        let merged = rig
            .library
            .merge(request(), Kind::Artist, both, answered)
            .unwrap();
        assert_eq!(wall(&rig), [("Moss Trio".to_owned(), 3)]);
        undo(&rig, &merged.written.result_json);
        assert_eq!(wall(&rig).len(), 2);
    }

    #[tokio::test]
    async fn refused_match_takes_the_artists_apart_again() {
        let rig = two_albums(["Moss Trio", "The Moss Trio"], [TRIO; 2]).await;
        join(&rig);
        assert!(!rig.library.is_resident_resolved(), "new credits");
        let release = super::super::by_hand::open(&rig)["Night Side"];
        refuse(&rig.library, 1, release, "Night Side").unwrap();
        assert!(join(&rig));
        assert_eq!(wall(&rig).len(), 2);
    }
}

mod merges {
    use super::*;

    fn three(ids: [Option<&str>; 3]) -> Rig {
        let mut rig = Rig::new();
        let names = ["Iris Vane", "Moss Trio", "Orla Finch"];
        for ((name, id), seed) in names.iter().zip(ids).zip([10, 20, 30]) {
            let mut tags = vec![("TALB", *name), ("TPE1", *name), ("TPE2", *name)];
            let of = ["MusicBrainz Artist Id", "MusicBrainz Album Artist Id"];
            let of = of.map(|tag| format!("{tag}\0{}", id.unwrap_or_default()));
            if id.is_some() {
                tags.extend(of.iter().map(|tag| ("TXXX", tag.as_str())));
            }
            files(&mut rig, name, &FIRST[..1], seed, &tags);
        }
        rig.scan();
        rig
    }

    fn id(rig: &Rig, name: &str) -> Id {
        artist(rig, name).artist.artist_id.into()
    }

    #[test]
    fn merge_is_previewed_made_once_and_undone() {
        let rig = three([None; 3]);
        let [iris, trio, orla] = ["Iris Vane", "Moss Trio", "Orla Finch"].map(|of| id(&rig, of));
        let revision = rig.revision();
        let shown = rig
            .library
            .preview_merge(Kind::Artist, &[iris, trio])
            .unwrap();
        let shapes = |of: &[ritornel_contract::ArtistShape]| {
            let of = of.iter();
            of.map(|of| (of.name.clone(), of.albums, of.tracks))
                .collect::<Vec<_>>()
        };
        let one = |name: &str| (name.to_owned(), 1, 1);
        assert_eq!(
            shapes(&shown.artists_now),
            [one("Iris Vane"), one("Moss Trio")]
        );
        assert_eq!(
            shapes(&shown.artists_after),
            [("Moss Trio".to_owned(), 2, 2)]
        );
        assert_eq!(rig.revision(), revision);

        let command = || WriteRequest {
            command: Some(Command {
                id: Id::from_bytes([0xe1; 16]),
                fingerprint: Fingerprint::of("merge", &[1]),
            }),
            ..request()
        };
        let merge = |from, to| {
            rig.library
                .merge(command(), Kind::Artist, vec![from, to], answered)
        };
        let first = merge(iris, trio).unwrap().written;
        assert!(merge(iris, trio).unwrap().written.replayed);
        assert_eq!(wall(&rig).len(), 2);
        assert_eq!(
            artist(&rig, "Moss Trio").also_tagged_as[0].name,
            "Iris Vane"
        );

        // A cycle is none: by either name they are one already.
        let merge = |from, to| {
            rig.library
                .merge(request(), Kind::Artist, vec![from, to], answered)
        };
        for (from, to) in [(trio, iris), (iris, trio), (orla, orla)] {
            assert!(merge(from, to).is_err());
        }
        // The merged one stands for whom it leads to.
        let second = merge(iris, orla).unwrap().written;
        assert_eq!(wall(&rig), [("Orla Finch".to_owned(), 3)]);
        assert!(merge(orla, iris).is_err());

        let shown = rig
            .library
            .preview_undo(&[second.result_json.parse().unwrap()])
            .unwrap();
        assert_eq!((shown.artists_now.len(), shown.artists_after.len()), (1, 2));
        undo(&rig, &first.result_json);
        assert_eq!(wall(&rig).len(), 2);
        undo(&rig, &second.result_json);
        assert_eq!(wall(&rig).len(), 3);
        assert!(rig.library.plan().unwrap().is_none());
        let ledger = rig
            .library
            .answers(AnswersParams::default())
            .unwrap()
            .answers;
        assert_eq!(ledger.last().unwrap().verb, AnswerVerb::Merge);
        assert_eq!(
            ledger.last().unwrap().title.as_deref(),
            Some("Iris Vane / Moss Trio")
        );
    }

    /// A merge that a keep-apart holds back is still there once that is undone.
    #[test]
    fn merge_that_would_close_a_cycle_later_is_refused() {
        let rig = three([None; 3]);
        let [iris, trio, orla] = ["Iris Vane", "Moss Trio", "Orla Finch"].map(|of| id(&rig, of));
        let merge = |from, to| {
            let both = vec![from, to];
            rig.library.merge(request(), Kind::Artist, both, answered)
        };
        merge(iris, orla).unwrap();
        merge(orla, trio).unwrap();
        let apart = rig
            .library
            .keep_artists_apart(request(), vec![iris, orla], answered);
        assert!(merge(trio, iris).is_err());
        let both = [trio, iris];
        assert!(rig.library.preview_merge(Kind::Artist, &both).is_err());
        undo(&rig, &apart.unwrap().written.result_json);
        assert_eq!(wall(&rig), [("Moss Trio".to_owned(), 3)]);
    }

    #[test]
    fn undo_of_one_merge_of_a_chain_is_previewed() {
        let rig = three([None; 3]);
        let release = |title: &str| albums(&rig)[title].release_id.into();
        let [one, two, three]: [Id; 3] = ["Iris Vane", "Moss Trio", "Orla Finch"].map(release);
        let merge = |from, to| {
            let done = rig
                .library
                .merge(request(), Kind::Release, vec![from, to], answered);
            done.unwrap().written.result_json
        };
        let first = merge(one, two);
        merge(two, three);
        let shown = rig.library.preview_undo(&[first.parse().unwrap()]).unwrap();
        let tracks = |of: &[ritornel_contract::AlbumShape]| {
            of.iter().map(|of| of.tracks).collect::<Vec<_>>()
        };
        assert_eq!(tracks(&shown.now), [3]);
        assert_eq!(tracks(&shown.after).iter().sum::<u32>(), 3);
        assert_eq!(shown.after.len(), 2);
    }

    #[test]
    fn artists_of_two_ids_are_not_merged() {
        let rig = three([Some(TRIO), Some(OTHER_TRIO), None]);
        let [iris, trio, orla] = ["Iris Vane", "Moss Trio", "Orla Finch"].map(|of| id(&rig, of));
        let merge = |from, to| {
            rig.library
                .merge(request(), Kind::Artist, vec![from, to], answered)
        };
        assert!(merge(iris, trio).is_err());
        assert!(
            rig.library
                .preview_merge(Kind::Artist, &[iris, trio])
                .is_err()
        );
        // Nor through one that has none.
        merge(orla, trio).unwrap();
        assert!(merge(iris, orla).is_err());
        assert_eq!(wall(&rig).len(), 2);
    }

    #[test]
    fn releases_are_merged_unless_kept_apart() {
        let rig = three([None; 3]);
        let release = |title: &str| albums(&rig)[title].release_id.into();
        let [one, other]: [Id; 2] = ["Iris Vane", "Moss Trio"].map(release);
        let shown = rig
            .library
            .preview_merge(Kind::Release, &[one, other])
            .unwrap();
        assert_eq!((shown.now.len(), shown.after.len()), (2, 1));
        let merge = || {
            rig.library
                .merge(request(), Kind::Release, vec![one, other], answered)
        };
        let merged = merge().unwrap().written;
        assert_eq!(titles(&rig).len(), 2);
        let page = rig.library.album_page(AlbumRef::Release { id: one.into() });
        assert_eq!(page.unwrap().unwrap().release_id, other.into());
        undo(&rig, &merged.result_json);
        assert_eq!(titles(&rig).len(), 3);
        rig.library
            .keep_apart(request(), vec![one, other], answered)
            .unwrap();
        assert!(merge().is_err());
    }
}

/// Changes whose first projection is not the last word on the library that it leaves.
mod second_looks {
    use super::*;

    /// A file of the invented artist, by its song's place and seed.
    fn put(rig: &mut Rig, path: &str, album: &str, (number, song): (usize, Song), seed: u32) {
        let number = number.to_string();
        let tags = [
            ("TIT2", song.0),
            ("TPE1", "Moss Arcade"),
            ("TRCK", &number),
            ("TALB", album),
            ("TPE2", "Moss Arcade"),
        ];
        write(rig, path, &aiff(song.1, seed, &tags));
    }

    fn release(rig: &Rig, title: &str) -> Id {
        albums(rig)[title].release_id.into()
    }

    fn correct(rig: &Rig, kind: Kind, of: Id, field: &str, value: &str) {
        let edited = rig
            .library
            .set_metadata_edit(request(), kind, of, field, value);
        assert!(edited.unwrap().projected);
    }

    /// Expects that nothing is left to change where a look would take over what was resolved,
    /// and nowhere once the looks are done: a resolution of all that is stored tells.
    fn settled(rig: &Rig, what: &str) {
        let policy = attaching("");
        if rig.library.is_resident_resolved() {
            assert!(rig.library.plan().unwrap().is_none(), "taken over: {what}");
        }
        let looks = (0..8).take_while(|_| reconcile(&rig.library, &policy).unwrap());
        assert!(looks.count() < 8, "it goes on: {what}");
        assert!(rig.library.plan().unwrap().is_none(), "left: {what}");
    }

    /// The copy leaves its corrected album for a release of its own, as that keeps it from
    /// the other corrected one. Only then is it nobody's, and goes there.
    #[test]
    fn retagged_copy_reaches_another_corrected_album() {
        let mut rig = Rig::new();
        for (at, song) in (1..).zip(FIRST) {
            put(
                &mut rig,
                &format!("Mixed/a{at}.aiff"),
                "Tin Weather",
                (at, song),
                10,
            );
        }
        put(
            &mut rig,
            "Mixed/copy.aiff",
            "Tin Weather",
            (1, FIRST[0]),
            40,
        );
        for (at, song) in (1..).zip(SECOND).skip(1) {
            put(
                &mut rig,
                &format!("Mixed/b{at}.aiff"),
                "Night Side",
                (at, song),
                20,
            );
        }
        rig.scan();
        for title in ["Tin Weather", "Night Side"] {
            correct(&rig, Kind::Release, release(&rig, title), "date", "1987");
        }
        settled(&rig, "the corrections");
        put(&mut rig, "Mixed/copy.aiff", "Night Side", (1, FIRST[0]), 40);
        rig.scan();
        assert!(rig.library.plan().unwrap().is_some());
        settled(&rig, "the copy");
        assert_eq!(albums(&rig)["Night Side"].tracks.len(), 3);
    }

    /// The same of an edition and two corrected albums.
    #[test]
    fn renamed_edition_reaches_another_corrected_album() {
        let mut rig = Rig::new();
        for (folder, album, seed) in [
            ("One", "Tin Weather", 10),
            ("Two", "Tin Weather", 40),
            ("Three", "Tin Weather", 70),
            ("Four", "Night Side", 100),
        ] {
            rip(&mut rig, folder, album, &FIRST, seed);
        }
        rig.scan();
        for title in ["Tin Weather", "Night Side"] {
            let group = albums(&rig)[title].release_group_id.into();
            correct(&rig, Kind::ReleaseGroup, group, "original_date", "1987");
        }
        settled(&rig, "the corrections");
        let edition = albums(&rig)["Tin Weather"].versions[0].release_id.into();
        correct(&rig, Kind::Release, edition, "album", "Night Side");
        assert!(rig.library.plan().unwrap().is_some());
        settled(&rig, "the edition");
        assert_eq!(albums(&rig)["Night Side"].versions.len(), 1);
    }

    /// Each of these projections changes one thing alone in what the next would resolve.
    #[test]
    fn look_resolves_after_what_moves_nothing_else() {
        let mut rig = Rig::new();
        rip(&mut rig, "One", "Tin Weather", &FIRST, 10);
        rip(&mut rig, "Two", "Tin Weather", &FIRST, 40);
        rip(&mut rig, "Three", "Night Side", &FIRST, 70);
        rig.scan();
        let edition = albums(&rig)["Tin Weather"].versions[0].release_id.into();
        correct(&rig, Kind::Release, edition, "album", "Night Side");
        assert!(!rig.library.is_resident_resolved(), "an edition moved");

        put(
            &mut rig,
            "Three/copy.aiff",
            "Night Side",
            (1, FIRST[0]),
            100,
        );
        rig.scan();
        assert!(!rig.library.is_resident_resolved(), "a file came");

        let scoped = request().scoped(
            ritornel_store::WriteScope::Arbitrary,
            ritornel_store::InvalidationSet::NONE,
        );
        let older = "UPDATE library_meta SET normalizer_version = normalizer_version - 1";
        let write = rig.library.write(scoped, |write| {
            write.connection().execute_batch(older)?;
            Ok(String::new())
        });
        write.unwrap();
        rig.library.catch_up_catalog().unwrap();
        assert!(!rig.library.is_resident_resolved(), "other names");
    }

    /// How many random series are run, each of its own number and always the same.
    const SERIES: u64 = 6;

    struct Random(u64);

    impl Random {
        fn below(&mut self, end: usize) -> usize {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut of = self.0;
            of = (of ^ (of >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            of = (of ^ (of >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            ((of ^ (of >> 31)) % end as u64) as usize
        }

        fn of<T: Clone>(&mut self, all: &[T]) -> T {
            all[self.below(all.len())].clone()
        }
    }

    const ALBUMS: [&str; 4] = [
        "Tin Weather",
        "Night Side",
        "Tin Weather Vol. 2",
        "Tin Weather (Bonus Disc)",
    ];
    const CHANGES: [&str; 17] = [
        "match",
        "match",
        "credit",
        "date",
        "group date",
        "title",
        "artist",
        "merge",
        "apart",
        "undo",
        "undo",
        "retag",
        "retag",
        "retag",
        "add",
        "remove",
        "restart",
    ];

    /// Attaches a release at MusicBrainz, as a lookup would.
    fn attached_to(rig: &Rig, random: &mut Random) {
        let read = rig.library.identifiable().unwrap().unwrap();
        if read.releases.is_empty() {
            return;
        }
        let (release, evidence) = random.of(&read.releases);
        let at_service = random.of(&["1", "2", "3"]);
        let album = random.of(&["g", "h"]);
        let mut found = on_discs(at_service, album, &[&FIRST], 0);
        found.title = evidence.album.names[0].clone();
        let found = crate::identification::Match {
            found: crate::identification::candidate(
                &ReleaseCredits {
                    edition: found.edition,
                    album: Some(found.album),
                    ..tagged(&FIRST).1.releases.remove(0)
                },
                None,
            ),
            fit: ritornel_domain::identify::Fit::Exact,
            complete: true,
            reason: None,
        };
        let versions = Versions {
            policy: attaching("").recorded_version(),
            reader: READER.to_owned(),
        };
        let decision = Identified {
            step: Some("disc_id"),
            decision: Decision::Attach(found),
        };
        let decision = decision.into_stored(&evidence, versions).unwrap();
        let all = BTreeMap::from([(release, decision)]).into();
        assert!(rig.library.store_decisions(read.mark, all).unwrap());
    }

    /// Corrected albums whose files move between them, twins in one folder, editions, and
    /// matches that come at any time.
    #[test]
    fn random_changes_leave_nothing_to_resolve() {
        for series in 0..SERIES {
            let mut random = Random(series);
            let mut rig = Rig::on_disk();
            let (mut files, mut seed) = (Vec::<String>::new(), 0);
            let mut store = |rig: &mut Rig, random: &mut Random, path: &str| {
                seed += 10;
                let songs = random.of(&[FIRST, FIRST, SECOND]);
                let at = random.below(3);
                put(rig, path, random.of(&ALBUMS), (at + 1, songs[at]), seed);
            };
            for at in 0..14 {
                files.push(format!("{}/{at}.aiff", random.of(&["One", "Two", "Three"])));
                store(&mut rig, &mut random, &files[at]);
            }
            rig.scan();
            let mut answers = Vec::new();
            let mut done = Vec::new();
            for _ in 0..20 {
                let change = random.of(&CHANGES);
                done.push(change);
                let pages: Vec<AlbumPage> = albums(&rig).into_values().collect();
                let page = random.of(&pages);
                let release: Id = page.release_id.into();
                let edit = |kind, of, field, value: &str| {
                    let edited = rig
                        .library
                        .set_metadata_edit(request(), kind, of, field, value);
                    edited.unwrap();
                };
                let year = random.of(&["1987", "1990"]);
                match change {
                    "match" => attached_to(&rig, &mut random),
                    "credit" => {
                        let by = by_artist("The Moss Trio", random.of(&[TRIO, OTHER_TRIO]));
                        describe(&rig, random.of(&["1", "2", "3"]), by, &[&FIRST], false);
                    }
                    "date" => edit(Kind::Release, release, "date", year),
                    "group date" => {
                        let group = page.release_group_id.into();
                        edit(Kind::ReleaseGroup, group, "original_date", year);
                    }
                    "title" => edit(Kind::Release, release, "album", random.of(&ALBUMS)),
                    "artist" => {
                        let artist = artist(&rig, &wall(&rig)[0].0).artist.artist_id.into();
                        edit(Kind::Artist, artist, "name", random.of(&["Moss", "Arcade"]));
                    }
                    "merge" | "apart" => {
                        let both = vec![release, random.of(&pages).release_id.into()];
                        let made = match change {
                            "merge" => {
                                let library = &rig.library;
                                library.merge(request(), Kind::Release, both, answered)
                            }
                            _ => rig.library.keep_apart(request(), both, answered),
                        };
                        // Two that are one already are refused.
                        answers.extend(made.ok().map(|made| made.written.result_json));
                    }
                    "undo" if !answers.is_empty() => {
                        let answer = answers.swap_remove(random.below(answers.len()));
                        undo(&rig, &answer);
                    }
                    "retag" => {
                        for _ in 0..=random.below(3) {
                            let path = random.of(&files);
                            store(&mut rig, &mut random, &path);
                        }
                        rig.scan();
                    }
                    "add" => {
                        files.push(format!("One/{}.aiff", 100 + done.len()));
                        store(&mut rig, &mut random, files.last().unwrap());
                        rig.scan();
                    }
                    "remove" if files.len() > 6 => {
                        let path = files.swap_remove(random.below(files.len()));
                        std::fs::remove_file(rig.root().join(path)).unwrap();
                        rig.scan();
                    }
                    "restart" => rig.restart(),
                    _ => {}
                }
                settled(&rig, &format!("series {series}: {done:?}"));
            }
        }
    }
}
