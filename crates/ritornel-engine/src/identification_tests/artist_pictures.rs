//! Artist pictures found by release credits in an invented library.

use ritornel_contract::ListParams;
use ritornel_store::InvalidationSet;

use super::by_hand::{accept, attached_match, choose, matched, open, undo};
use super::refused_covers::refuse;
use super::*;
use crate::WriteRequest;
use crate::artwork::{
    ARTIST, ArtworkAnswer, ArtworkOf, ArtworkOffer, ArtworkRole, KeyKind, NewChoice, OfferId,
};
use crate::artwork_tests::{by as asked_by, covers, id, png};
use crate::covers::FetchedPicture;
use crate::credit_sources::{documents, store as keep};

const FIRST_ID: &str = "00000000-0000-4000-8000-0000000000a1";
const OTHER_ID: &str = "00000000-0000-4000-8000-0000000000b2";

fn person(name: &str, mbid: &str) -> Contributor {
    Contributor {
        name: name.to_owned(),
        ids: vec![ExternalId::new(ARTIST, mbid)],
        own_name: None,
        placeholder: false,
    }
}

fn credit(rig: &Rig, value: &str, artists: Vec<Contributor>) {
    let mut release = releases(&[value]).releases.remove(0);
    release.artists = artists;
    let asked = id(MUSICBRAINZ, value);
    let docs = documents("musicbrainz", &FAKE_CREDITS, &asked, Some(&release));
    keep(&rig.library, docs).unwrap();
}

/// The batch and the individual reads must agree for both roles.
fn check(rig: &Rig, expected: &[(&str, &str)]) {
    let library = &rig.library;
    let artists = library.list_artists(&ListParams::default()).unwrap().items;
    for role in [ArtworkRole::Portrait, ArtworkRole::Header] {
        let wanted = library.artwork_wanted(role).unwrap();
        assert_eq!(wanted.len(), expected.len(), "{wanted:?}");
        for artist in &artists {
            let of = if role == ArtworkRole::Portrait {
                ArtworkOf::Portrait(artist.artist_id.into())
            } else {
                ArtworkOf::Header(artist.artist_id.into())
            };
            let record = library.artwork_record(of).unwrap().unwrap();
            let found = expected
                .iter()
                .find(|(name, _)| Some(*name) == artist.name.as_deref());
            let expected = found.map(|(_, value)| id(ARTIST, value));
            assert_eq!(record.of.matched(), expected.as_ref(), "{artist:?}");
            assert_eq!(wanted.contains(&record), expected.is_some());
        }
    }
}

fn display(rig: &Rig) -> Vec<OfferId> {
    let library = &rig.library;
    let covers = covers(rig);
    let picture = FetchedPicture::decode(png(224, [90, 20, 70])).unwrap();
    let mut shown = Vec::new();
    for role in [ArtworkRole::Portrait, ArtworkRole::Header] {
        let state = library.artwork_wanted(role).unwrap().remove(0).of;
        let by = asked_by(KeyKind::Artist);
        let offer = ArtworkOffer {
            reference: role.name().to_owned(),
            address: Some("https://pictures.invalid/one".to_owned()),
            size: None,
            credit: None,
        };
        let key = OfferId {
            of: state.of,
            by: by.clone(),
            reference: offer.reference.clone(),
        };
        let answer = ArtworkAnswer {
            of: state.clone(),
            by,
            cassette_only: false,
            offers: vec![offer],
        };
        assert!(library.store_artwork_answer(answer).unwrap());
        let stored =
            covers.store_fetched_picture(library, &rig.server, &state, key.clone(), &picture);
        assert!(stored.unwrap().is_some());
        assert!(
            covers
                .show_fetched_picture(library, &rig.server, key.clone())
                .unwrap()
        );
        shown.push(key);
    }
    assert_eq!(rig.one("SELECT count(*) FROM artwork_display"), "2");
    shown
}

#[tokio::test]
async fn refusal_clears_both_pictures_at_commit() {
    let (rig, release) = attached_match().await;
    credit(&rig, "1", vec![person("Arcade, Moss", FIRST_ID)]);
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
    let offers = display(&rig);
    let before = rig.revision();
    let written = refuse(&rig, release);
    assert_eq!(
        written.touched,
        InvalidationSet::IDENTIFICATION | InvalidationSet::ARTWORK
    );
    assert_eq!(rig.revision(), before + 1);
    check(&rig, &[]);
    for offer in offers {
        assert!(
            !covers(&rig)
                .show_fetched_picture(&rig.library, &rig.server, offer)
                .unwrap()
        );
    }
}

#[tokio::test]
async fn suggested_cover_never_identifies_an_artist() {
    let (mut rig, release) = matched(&attaching("disc_id.outcome = \"ask\"")).await;
    rig.library = rig.library.with_suggested_covers(true);
    credit(&rig, "1", vec![person("Moss Arcade", FIRST_ID)]);
    check(&rig, &[]);
    let chosen = accept(&rig.library, 1, release, "1").unwrap();
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
    display(&rig);
    undo(&rig.library, 2, chosen).unwrap();
    check(&rig, &[]);
}

#[tokio::test]
async fn damaged_or_placeholder_credits_supply_no_id() {
    let (rig, _) = attached_match().await;
    for value in [
        "not-an-id",
        "89ad4ac3-39f7-470e-963a-56509c546377",
        "125ec42a-7229-4250-afc5-e057484327fe",
        "9BE7F096-97EC-4615-8957-8D40B5DCBC41",
    ] {
        credit(&rig, "1", vec![person("Moss Arcade", value)]);
        check(&rig, &[]);
    }
    let mut nobody = person("Moss Arcade", FIRST_ID);
    nobody.placeholder = true;
    credit(&rig, "1", vec![nobody, person("Somebody Else", OTHER_ID)]);
    check(&rig, &[]);
    let mut wrong = person("Moss Arcade", FIRST_ID);
    wrong.ids[0].scheme = MUSICBRAINZ.to_owned();
    credit(&rig, "1", vec![wrong]);
    check(&rig, &[]);
}

#[test]
fn tags_win_over_release_credits() {
    let tag = format!("MusicBrainz Artist Id\0{FIRST_ID}");
    let rig = single(&[("TXXX", &tag)], "rip.log", &log(&FIRST, 0));
    choose(&rig.library, 1, open(&rig)["Tin Weather"], "1").unwrap();
    credit(&rig, "1", vec![person("Moss Arcade", OTHER_ID)]);
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
}

#[test]
fn joint_credit_uses_each_name_and_leaves_out_the_track_artist() {
    let mut rig = Rig::new();
    let tags = [
        ("TIT2", "Relay"),
        ("TALB", "Tin Weather"),
        ("TPE1", "Moss Arcade"),
        ("TPE2", "Orla Finch; Harbour Strings"),
        ("TXXX", "ALBUMARTISTS\0Orla Finch\0Harbour Strings"),
    ];
    write(
        &mut rig,
        "Joint/01.mp3",
        &crate::credit_tests::mp3(4, &tags),
    );
    rig.scan();
    choose(&rig.library, 1, open(&rig)["Tin Weather"], "1").unwrap();
    let mut first = person("O. Finch", FIRST_ID);
    first.own_name = Some("ORLA-Finch".to_owned());
    let other = person("Harbour  STRINGS", OTHER_ID);
    credit(
        &rig,
        "1",
        vec![
            other.clone(),
            first.clone(),
            person("Moss Arcade", FIRST_ID),
        ],
    );
    check(
        &rig,
        &[("Orla Finch", FIRST_ID), ("Harbour Strings", OTHER_ID)],
    );
    credit(&rig, "1", vec![other]);
    check(&rig, &[("Harbour Strings", OTHER_ID)]);
    credit(&rig, "1", vec![first, person("Orla Finch", OTHER_ID)]);
    check(&rig, &[]);
}

#[test]
fn symbols_and_title_placeholders_can_name_artists() {
    for name in ["!!!", "Untitled", "NA"] {
        let rig = single(&[("TPE2", name)], "rip.log", &log(&FIRST, 0));
        choose(&rig.library, 1, open(&rig)["Tin Weather"], "1").unwrap();
        credit(&rig, "1", vec![person(name, FIRST_ID)]);
        check(&rig, &[(name, FIRST_ID)]);
    }
}

#[test]
fn compilation_does_not_take_a_solo_credit() {
    let rig = single(&[("TPE2", "Various Artists")], "rip.log", &log(&FIRST, 0));
    choose(&rig.library, 1, open(&rig)["Tin Weather"], "1").unwrap();
    credit(&rig, "1", vec![person("Moss Arcade", FIRST_ID)]);
    check(&rig, &[]);
}

fn pair(other: &str) -> Rig {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
    files(
        &mut rig,
        "Second",
        &SECOND,
        20,
        &[("TALB", "Elsewhere"), ("TPE2", other)],
    );
    rig.scan();
    let albums = open(&rig);
    choose(&rig.library, 1, albums["Tin Weather"], "1").unwrap();
    choose(&rig.library, 2, albums["Elsewhere"], "2").unwrap();
    credit(&rig, "1", vec![person("Moss Arcade", FIRST_ID)]);
    rig
}

#[test]
fn conflicting_release_clears_both_pictures() {
    let rig = pair("Moss Arcade");
    display(&rig);
    let before = rig.revision();
    credit(&rig, "2", vec![person("Moss Arcade", OTHER_ID)]);
    assert_eq!(rig.revision(), before + 1);
    check(&rig, &[]);
    credit(&rig, "2", vec![person("Moss Arcade", FIRST_ID)]);
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
}

fn request() -> WriteRequest {
    WriteRequest {
        method: "test.pick",
        command: None,
        client: None,
    }
}

fn pick(rig: &Rig, of: ArtworkOf, choice: NewChoice) -> Id {
    let library = &rig.library;
    let seen = library
        .artwork_choices(of.target().unwrap().into())
        .unwrap()
        .unwrap()
        .seen;
    let chosen = library
        .choose_artwork(request(), (of, seen), choice, None, |_, id| id.to_string())
        .unwrap();
    chosen.result_json.parse().unwrap()
}

#[test]
fn choice_follows_every_alias_until_undone() {
    let rig = pair("Glass Orchard");
    let library = &rig.library;
    let of = library.artwork_wanted(ArtworkRole::Portrait).unwrap()[0]
        .of
        .of;
    let decision = pick(&rig, of, NewChoice::Nothing);
    let count = || rig.one("SELECT count(*) FROM artwork_display WHERE override_own = 1");
    assert_eq!(count(), "1");
    credit(&rig, "2", vec![person("Glass Orchard", FIRST_ID)]);
    assert_eq!(count(), "2");
    assert_eq!(library.subjects_of_choice(decision).unwrap().len(), 2);
    credit(&rig, "2", vec![person("Glass Orchard", OTHER_ID)]);
    assert_eq!(count(), "1");
    credit(&rig, "2", vec![person("Glass Orchard", FIRST_ID)]);
    library
        .undo_artwork_choice(request(), decision, vec![], |_| String::new())
        .unwrap();
    assert_eq!(count(), "0");
}

#[test]
fn automatic_withdraws_both_choices_until_undone() {
    let rig = pair("Glass Orchard");
    let library = &rig.library;
    let portraits = |name: &str| {
        let artists = library.list_artists(&ListParams::default()).unwrap().items;
        let artist = artists
            .iter()
            .find(|a| a.name.as_deref() == Some(name))
            .unwrap();
        ArtworkOf::Portrait(artist.artist_id.into())
    };
    let local = portraits("Glass Orchard");
    let shared = portraits("Moss Arcade");
    pick(&rig, local, NewChoice::Nothing);
    pick(&rig, shared, NewChoice::Nothing);
    credit(&rig, "2", vec![person("Glass Orchard", FIRST_ID)]);
    let chosen = |of| library.artwork_record(of).unwrap().unwrap().is_chosen;
    assert!(chosen(local) && chosen(shared));
    let automatic = pick(&rig, local, NewChoice::Automatic);
    assert!(!chosen(local) && !chosen(shared));
    library
        .undo_artwork_choice(request(), automatic, vec![], |_| String::new())
        .unwrap();
    assert!(chosen(local) && chosen(shared));
    // The local choice still stands when the shared ID goes away.
    credit(&rig, "2", vec![person("Glass Orchard", OTHER_ID)]);
    assert!(chosen(local) && chosen(shared));
}

const VARIOUS: &str = "89ad4ac3-39f7-470e-963a-56509c546377";

#[test]
fn localized_compilation_tag_blocks_a_solo_credit() {
    let mut rig = Rig::new();
    let tag = format!("MusicBrainz Album Artist Id\0{VARIOUS}");
    for (album, songs, seed) in [("Tin Weather", FIRST, 10), ("Elsewhere", SECOND, 20)] {
        let tags = [
            ("TALB", album),
            ("TPE2", "Verschiedene Interpreten"),
            ("TXXX", &tag),
        ];
        files(&mut rig, album, &songs, seed, &tags);
    }
    rig.scan();
    let albums = open(&rig);
    choose(&rig.library, 1, albums["Tin Weather"], "1").unwrap();
    choose(&rig.library, 2, albums["Elsewhere"], "2").unwrap();
    credit(&rig, "1", vec![person("Moss Arcade", FIRST_ID)]);
    check(&rig, &[]);
    credit(&rig, "2", vec![person("Various Artists", VARIOUS)]);
    check(&rig, &[]);
}

#[test]
fn placeholder_credit_conflicts_with_a_soloist() {
    let rig = pair("Moss Arcade");
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
    credit(&rig, "2", vec![person("Various Artists", VARIOUS)]);
    check(&rig, &[]);
    let mut placeholder = person("Nobody", FIRST_ID);
    placeholder.placeholder = true;
    credit(&rig, "2", vec![placeholder]);
    check(&rig, &[]);
}

#[tokio::test]
async fn departed_release_stops_conflicting_at_rescan() {
    let mut rig = Rig::new();
    let mut fake = releases(&[FIRST_ID, OTHER_ID]);
    fake.releases[1].title = "Elsewhere".to_owned();
    for (release, seed) in fake.releases.iter().zip([10, 20]) {
        let tag = format!("MusicBrainz Album Id\0{}", release.edition.value);
        let tags = [("TALB", release.title.as_str()), ("TXXX", &tag)];
        files(&mut rig, &release.title, &FIRST, seed, &tags);
    }
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    let mut decisions = BTreeMap::new();
    for (id, evidence) in read.releases {
        let decision = decided(&evidence, &fake).await;
        assert_eq!(decision.outcome, DecisionOutcome::Attached);
        decisions.insert(id, decision);
    }
    assert_eq!(decisions.len(), 2);
    assert!(
        rig.library
            .store_decisions(read.mark, decisions.into())
            .unwrap()
    );
    credit(&rig, FIRST_ID, vec![person("Moss Arcade", FIRST_ID)]);
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
    credit(&rig, OTHER_ID, vec![person("Moss Arcade", OTHER_ID)]);
    check(&rig, &[]);
    // Missing files keep their release. Moving the surviving album over the
    // deleted one's paths retires the old items in the same scan.
    let deleted = rig.root().join("Elsewhere");
    std::fs::remove_dir_all(&deleted).unwrap();
    std::fs::rename(rig.root().join("Tin Weather"), deleted).unwrap();
    assert_eq!(rig.scan().retired, 3);
    let gone = "SELECT i.edition_value FROM release_identification i
                JOIN release r ON r.id = i.release_id WHERE r.tile_key IS NULL";
    assert_eq!(rig.rows(gone), [OTHER_ID]);
    check(&rig, &[("Moss Arcade", FIRST_ID)]);
}
