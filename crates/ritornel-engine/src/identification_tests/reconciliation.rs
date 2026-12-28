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
use crate::reconciliation::reconcile;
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
    let fake = Fake {
        discs: BTreeMap::from([(disc_id(songs), vec![release])]),
        ..Fake::default()
    };
    let read = rig.library.identifiable().unwrap().unwrap();
    let mut releases = read.releases.into_iter();
    let (id, evidence) = releases.find(|(_, of)| of.album.names[0] == title).unwrap();
    let decision = decided(&evidence, &fake).await;
    assert_eq!(decision.outcome, DecisionOutcome::Attached, "{title}");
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

mod disc_sets {
    use super::*;

    const MAIN: &str = "Moss Arcade/Tin Weather/One";
    const BONUS: &str = "Moss Arcade/Tin Weather/Two";
    const BOTH: [&[Song]; 2] = [&FIRST, &SECOND];

    /// Two folders of one release, each matched to it by its own disc.
    async fn folders(paths: [&str; 2], bonus: &str) -> Rig {
        let mut rig = Rig::new();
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
        let both = |rig: &Rig| rig.library.set_parts().unwrap();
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
        let mut rig = Rig::new();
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
