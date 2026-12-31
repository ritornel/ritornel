//! What a listener decides about a match: what it stops the background from
//! finding, what becomes of it when files regroup, and that the catalog and
//! the other readers of the ledger take no notice.

use ritornel_contract::{
    AnswersParams, Identification, IdentificationListParams, IdentificationOutcome,
};
use ritornel_store::InvalidationSet;

use super::*;
use crate::identification::{Decided, Undone};
use crate::{Command, Error as StoreError, Fingerprint, LibraryStore, WriteRequest, Written};

fn request(number: u8) -> WriteRequest {
    WriteRequest {
        method: "test.decide",
        command: Some(Command {
            // The rig's own commands count up from 1.
            id: Id::from_bytes([0xd0 + number; 16]),
            fingerprint: Fingerprint::of("decide", &[number]),
        }),
        client: None,
    }
}

fn edition(value: &str) -> Identifier {
    Identifier {
        scheme: MUSICBRAINZ.to_owned(),
        value: value.to_owned(),
    }
}

/// The result that the commands here keep: the decision's ID, and for an undo
/// that of what it undid.
fn kept(_: i64, decision: Decided) -> String {
    decision.id.to_string()
}

fn undone(_: i64, undo: Undone) -> String {
    undo.undoes.to_string()
}

pub(super) type Done = Result<Id, StoreError>;

fn id_in(done: Result<Written, StoreError>) -> Done {
    Ok(done?.result_json.parse().unwrap())
}

/// What a client is given for a release now, to send with a decision about it.
pub(super) fn seen(library: &LibraryStore, release: Id) -> String {
    let params = IdentificationListParams {
        release_id: Some(release.into()),
        ..Default::default()
    };
    let row = library
        .identifications(&params, true)
        .unwrap()
        .identifications;
    row.into_iter()
        .next()
        .map(|row| row.seen)
        .unwrap_or_default()
}

pub(super) fn accept(library: &LibraryStore, number: u8, of: Id, value: &str) -> Done {
    accept_as(library, number, (of, seen(library, of)), value)
}

fn accept_as(library: &LibraryStore, number: u8, shown: (Id, String), value: &str) -> Done {
    id_in(library.accept_match(request(number), shown, edition(value), kept))
}

pub(super) fn refuse(library: &LibraryStore, number: u8, of: Id, value: &str) -> Done {
    refuse_as(library, number, (of, seen(library, of)), value)
}

fn refuse_as(library: &LibraryStore, number: u8, shown: (Id, String), value: &str) -> Done {
    id_in(library.refuse_match(request(number), shown, edition(value), kept))
}

pub(super) fn undo(library: &LibraryStore, number: u8, decision: Id) -> Done {
    id_in(library.undo_match_decision(request(number), decision, undone))
}

/// Chooses a release of this ID, as if it had been looked up.
pub(super) fn choose(library: &LibraryStore, number: u8, of: Id, value: &str) -> Done {
    choose_as(library, number, (of, seen(library, of)), value)
}

fn choose_as(library: &LibraryStore, number: u8, shown: (Id, String), value: &str) -> Done {
    let mut described = releases(&[value]).releases.remove(0);
    described.title = format!("Release {value}");
    let named = crate::identification::candidate(&described, None);
    id_in(library.choose_match(request(number), shown, named, kept))
}

fn is_stale(done: &Done) -> bool {
    matches!(done, Err(StoreError::PlanStale))
}

/// Refused as the row does not show that edition.
fn is_not_shown(done: &Done) -> bool {
    matches!(done, Err(StoreError::Invalid(_)))
}

/// What is listed about each release, the last to come first.
fn listed(rig: &Rig) -> Vec<Identification> {
    let list = rig
        .library
        .identifications(&IdentificationListParams::default(), true);
    list.unwrap().identifications
}

/// What is listed about this release.
fn row(rig: &Rig, release: Id) -> Identification {
    let params = IdentificationListParams {
        release_id: Some(release.into()),
        ..Default::default()
    };
    let list = rig.library.identifications(&params, true).unwrap();
    list.identifications.into_iter().next().unwrap()
}

/// The ID of the edition that a release is listed as.
fn edition_in(row: &Identification) -> &str {
    let matched = row.matched.as_ref().unwrap();
    &matched.edition.as_ref().unwrap().value
}

/// The releases that are to be looked at in the background, by album.
pub(super) fn open(rig: &Rig) -> BTreeMap<String, Id> {
    let read = rig.library.identifiable().unwrap().unwrap();
    let named = read
        .releases
        .into_iter()
        .map(|(id, of)| (of.album.names[0].clone(), id));
    named.collect()
}

/// What the release of this album is identified by.
fn only_named(rig: &Rig, album: &str) -> Evidence {
    let read = rig.library.identifiable().unwrap().unwrap();
    let mut releases = read.releases.into_iter().map(|(_, evidence)| evidence);
    releases.find(|of| of.album.names[0] == album).unwrap()
}

/// The only release, with "1" of album "g" stored as its match.
pub(super) async fn matched(policy: &Policy) -> (Rig, Id) {
    let rig = ripped();
    let release = open(&rig)["Tin Weather"];
    store(&rig, decided_by(policy, &only(&rig), &one()).await);
    (rig, release)
}

pub(super) async fn attached_match() -> (Rig, Id) {
    matched(&attaching("")).await
}

/// The library's revision, and those of its catalog.
fn revisions(rig: &Rig) -> (i64, i64, i64) {
    let read = rig.library.read(|connection| {
        Ok(connection.query_row(
            "SELECT rev, catalog_revision, projected_catalog_revision FROM library_meta",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )?)
    });
    read.unwrap()
}

/// The library is still to be resolved after the title, which takes a match from nobody.
#[tokio::test]
async fn match_is_refused_right_after_a_title_was_corrected() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    library.stop_resolver();
    let song = "SELECT hex(e.public_uuid) FROM recording r JOIN entity e ON e.id = r.id LIMIT 1";
    let song = u128::from_str_radix(&rig.one(song), 16).unwrap();
    let song = Id::from_bytes(song.to_be_bytes());
    let kind = ritornel_domain::library::Kind::Recording;
    let titled = library.set_metadata_edit(request(1), kind, song, "title", "Quiet Harbour");
    assert!(titled.unwrap().projected);
    assert!(refuse(library, 2, release, "1").is_ok());
}

/// The catalog is not made again for any of the three, and clients are told
/// that a decision changed and nothing else.
#[tokio::test]
async fn decisions_leave_the_catalog_where_it_is() {
    let (rig, release) = attached_match().await;
    let (_, catalog, projected) = revisions(&rig);
    let library = &rig.library;
    let shown = || (release, seen(library, release));
    let accepted = library.accept_match(request(1), shown(), edition("1"), kept);
    let refused = library.refuse_match(request(2), shown(), edition("1"), kept);
    let refusal = refused.as_ref().unwrap().result_json.parse().unwrap();
    let back = library.undo_match_decision(request(3), refusal, undone);
    for written in [accepted, refused, back] {
        let written = written.unwrap();
        assert_eq!(written.touched, InvalidationSet::IDENTIFICATION);
        assert_eq!(written.catalog_revision, catalog);
    }
    let after = revisions(&rig);
    assert_eq!((after.1, after.2), (catalog, projected));
    // Nor is there anything for the resolver to do once it is asked.
    let wait = library.catch_up_catalog().unwrap();
    assert_eq!(wait.resolved, crate::Resolved::default());
    assert_eq!(revisions(&rig), after);
}

/// An accepted match is kept as it was found, whether it was attached or
/// suggested, and there is nothing more to find out about the release.
#[tokio::test]
async fn accepted_match_is_the_listeners() {
    let asks = Policy::effective(&"disc_id.outcome = \"ask\"".parse().unwrap()).unwrap();
    for policy in [attaching(""), asks] {
        let (rig, release) = matched(&policy).await;
        let found = row(&rig, release);
        let decision = accept(&rig.library, 1, release, "1").unwrap();
        let chosen = row(&rig, release);
        assert_eq!(chosen.outcome, IdentificationOutcome::Chosen);
        assert_eq!(chosen.choice_decision_id, Some(decision.into()));
        assert_eq!(chosen.matched, found.matched);
        assert_eq!(open(&rig), BTreeMap::new());
        // It cannot be chosen again, be it accepted or named.
        let before = revisions(&rig);
        for again in [accept, choose] {
            let again = again(&rig.library, 2, release, "1");
            assert!(matches!(again, Err(StoreError::AlreadyChosen)), "{again:?}");
        }
        assert_eq!(revisions(&rig), before);
        assert_eq!(rig.one("SELECT count(*) FROM curation_decision"), "1");
    }
}

/// A row says what the release is here and there, with no other call.
#[tokio::test]
async fn row_tells_both_releases() {
    let (rig, release) = attached_match().await;
    let row = row(&rig, release);
    let here = row.release.unwrap();
    assert_eq!(here.title.as_deref(), Some("Tin Weather"));
    assert_eq!(here.artist.as_deref(), Some("Moss Arcade"));
    let there = row.matched.unwrap();
    assert_eq!(
        (&*there.title, &*there.artist),
        ("Tin Weather", "Moss Arcade")
    );
    assert_eq!((there.year, there.track_count), (Some(1987), 3));
    assert_eq!(there.album.unwrap().value, "g");
}

/// Each release of a tie is listed, and can be accepted or refused.
#[tokio::test]
async fn tie_is_the_listeners_to_settle() {
    let rig = ripped();
    let release = open(&rig)["Tin Weather"];
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1991, &[&FIRST]),
    ];
    let tie = decided(&only(&rig), &known(&two)).await;
    store(&rig, tie.clone());
    let read = rig.library.identifiable().unwrap().unwrap();
    assert_eq!(read.decisions[&release], tie);
    let listed = row(&rig, release);
    assert_eq!(listed.outcome, IdentificationOutcome::Tie);
    assert_eq!(listed.matched, None);
    let years: Vec<_> = listed
        .tied
        .iter()
        .map(|of| (&*of.edition.as_ref().unwrap().value, of.year))
        .collect();
    assert_eq!(years, [("1", Some(1987)), ("2", Some(1991))]);
    let chosen = accept(&rig.library, 1, release, "2").unwrap();
    assert_eq!(edition_in(&row(&rig, release)), "2");
    // Without the one that is refused, the other fits alone.
    undo(&rig.library, 2, chosen).unwrap();
    store(&rig, tie);
    refuse(&rig.library, 3, release, "2").unwrap();
    assert_eq!(attached(found(&only(&rig), &known(&two)).await).2, "1");
}

/// What was looked up before the choice was made is about the library as it
/// was, and is not stored.
#[tokio::test]
async fn job_under_way_stores_nothing_over_a_choice() {
    let (rig, release) = attached_match().await;
    let evidence = only(&rig);
    let mark = rig.library.identification_mark().unwrap().unwrap();
    let other = known(&[pressing("2", "h", 1987, &[&FIRST])]);
    let found = decided(&evidence, &other).await;
    accept(&rig.library, 1, release, "1").unwrap();
    let late = BTreeMap::from([(release, found)]);
    assert!(!rig.library.store_decisions(mark, late.into()).unwrap());
    assert_eq!(edition_in(&row(&rig, release)), "1");
    let read = rig.library.identifiable().unwrap().unwrap();
    assert!(read.releases.is_empty() && read.decisions.is_empty());
}

/// Any release can be named, and it takes the place of the match and of the
/// choice before.
#[tokio::test]
async fn named_release_replaces_what_was_there() {
    let (rig, release) = attached_match().await;
    let title = |rig: &Rig| row(rig, release).matched.unwrap().title;
    let first = choose(&rig.library, 1, release, "7").unwrap();
    assert_eq!(title(&rig), "Release 7");
    let second = choose(&rig.library, 2, release, "8").unwrap();
    assert_eq!(title(&rig), "Release 8");
    let listed = row(&rig, release);
    assert_eq!(listed.choice_decision_id, Some(second.into()));
    // The first is undone by the second, and does not come back with it.
    let again = undo(&rig.library, 3, first);
    assert!(matches!(again, Err(StoreError::Invalid(_))));
    assert_eq!(undo(&rig.library, 4, second).unwrap(), second);
    assert_eq!(open(&rig).len(), 1);
    assert_eq!(self::listed(&rig), []);
}

/// By every step: neither the release nor another of its album is found
/// again, and another album is.
#[tokio::test]
async fn refused_album_is_found_by_no_step() {
    let (rig, release) = attached_match().await;
    refuse(&rig.library, 1, release, "1").unwrap();
    let evidence = only(&rig);
    assert_eq!(evidence.refused.len(), 2);
    let same = pressing("1", "g", 1987, &[&FIRST]);
    let pressed_again = pressing("2", "g", 1991, &[&FIRST]);
    let other = pressing("3", "h", 1987, &[&FIRST]);
    for step in [known, close] {
        let refused = found(&evidence, &step(&[same.clone(), pressed_again.clone()])).await;
        let Decision::Nothing(misfit, None) = refused.decision else {
            panic!("{refused:?}");
        };
        assert_eq!(misfit.name(), "refused");
        // It is no candidate, so it makes no tie either.
        let left = found(&evidence, &step(&[same.clone(), other.clone()])).await;
        assert_eq!(attached(left).2, "3");
        // Two others are still a tie, whatever else was refused.
        let another = pressing("4", "i", 1987, &[&FIRST]);
        let tie = found(&evidence, &step(&[same.clone(), other.clone(), another])).await;
        assert!(matches!(tie.decision, Decision::Tie(of) if of.len() == 2));
    }
    // By an ID in the files too, be it of another release of the album.
    for named in ["1", "2"] {
        let mut tagged = carrying(&[(MUSICBRAINZ, named)]);
        tagged.refused.clone_from(&evidence.refused);
        let refused = found(&tagged, &releases(&[named])).await;
        assert_eq!(refused, nothing(Some("file_identifier"), Misfit::Refused));
    }
}

/// The album of a match by an ID in the files is known, so refusing the match
/// blocks the album for the discs too.
#[tokio::test]
async fn refused_tag_blocks_its_album() {
    let id = "00000000-0000-4000-8000-0000000000c9";
    let tag = format!("MusicBrainz Album Id\0{id}");
    let rig = single(&[("TXXX", &tag)], "rip.log", &log(&FIRST, 0));
    let release = open(&rig)["Tin Weather"];
    let (_, fake) = tagged(&FIRST);
    let by_tag = decided(&only(&rig), &fake).await;
    assert_eq!(by_tag.step.as_deref(), Some("file_identifier"));
    store(&rig, by_tag);
    assert_eq!(
        row(&rig, release).matched.unwrap().album.unwrap().value,
        "g"
    );
    refuse(&rig.library, 1, release, id).unwrap();
    // The disc is another release of that album, and so is one close to it.
    let nothing = decided(&only(&rig), &fake).await;
    assert_eq!(nothing.reason.as_deref(), Some("refused"));
    // A refused tag is no candidate, so the table of contents is asked about.
    let other = pressing("3", "h", 1987, &[&FIRST]);
    let fake = Fake {
        releases: fake.releases,
        ..close(&[other])
    };
    let left = attached(found(&only(&rig), &fake).await);
    assert_eq!((left.0, &*left.2), ("toc", "3"));
}

/// A release that a service joined to the refused one is refused by the ID
/// that it goes by now.
#[tokio::test]
async fn refused_release_is_known_by_the_id_it_came_with() {
    let mut named = carrying(&[(MUSICBRAINZ, "old")]);
    named.refused.insert(edition("1"));
    let joined = Fake {
        merged: true,
        ..releases(&["1"])
    };
    let refused = found(&named, &joined).await;
    assert_eq!(refused, nothing(Some("file_identifier"), Misfit::Refused));
}

/// The search goes on to what comes after the step that named the refused
/// release, as if that had named none.
#[tokio::test]
async fn refused_release_does_not_keep_the_toc_out() {
    let (rig, release) = attached_match().await;
    refuse(&rig.library, 1, release, "1").unwrap();
    let other = pressing("3", "h", 1987, &[&FIRST]);
    let fake = Fake {
        discs: one().discs,
        ..close(&[other])
    };
    let left = attached(found(&only(&rig), &fake).await);
    assert_eq!((left.0, left.2.as_str()), ("toc", "3"));
}

/// The match goes with the refusal, attached or suggested, and comes back once
/// that is undone and it is looked up.
#[tokio::test]
async fn refused_match_is_gone_until_the_refusal_is_undone() {
    let asks = Policy::effective(&"disc_id.outcome = \"ask\"".parse().unwrap()).unwrap();
    for policy in [attaching(""), asks] {
        let (rig, release) = matched(&policy).await;
        let before = decided_by(&policy, &only(&rig), &one()).await;
        let decision = refuse(&rig.library, 1, release, "1").unwrap();
        let read = rig.library.identifiable().unwrap().unwrap();
        assert!(read.decisions.is_empty());
        let [listed] = &listed(&rig)[..] else {
            panic!("one release");
        };
        assert_eq!(listed.outcome, IdentificationOutcome::Pending);
        assert_eq!((&listed.matched, listed.choice_decision_id), (&None, None));
        let [refusal] = &listed.refusals[..] else {
            panic!("{listed:?}");
        };
        assert_eq!(refusal.decision_id, decision.into());
        assert_eq!(refusal.release.edition.as_ref().unwrap().value, "1");
        assert_eq!(refusal.release.album.as_ref().unwrap().value, "g");
        assert_eq!(refusal.release.title, "Tin Weather");
        // It is looked up, and stays refused.
        let again = decided_by(&policy, &only(&rig), &one()).await;
        assert_eq!(again.reason.as_deref(), Some("refused"));
        store(&rig, again);
        assert_eq!(fate_by(&rig, &policy, READER), SETTLED);
        assert_eq!(self::listed(&rig)[0].refusals.len(), 1);

        undo(&rig.library, 2, decision).unwrap();
        assert_eq!(fate_by(&rig, &policy, READER), DUE);
        let after = decided_by(&policy, &only(&rig), &one()).await;
        assert_eq!(after, before);
    }
}

/// The outcome asked for is that of the whole, and not of what the background
/// found before a listener decided.
#[tokio::test]
async fn list_by_outcome_goes_by_the_decision() {
    let (mut rig, release) = attached_match().await;
    let of = |rig: &Rig, outcome| {
        let params = IdentificationListParams {
            outcome: Some(outcome),
            ..Default::default()
        };
        let list = rig.library.identifications(&params, true).unwrap();
        list.identifications.len()
    };
    use IdentificationOutcome::{Attached, Chosen, Pending};
    assert_eq!(
        [Attached, Chosen, Pending].map(|one| of(&rig, one)),
        [1, 0, 0]
    );
    accept(&rig.library, 1, release, "1").unwrap();
    assert_eq!(
        [Attached, Chosen, Pending].map(|one| of(&rig, one)),
        [0, 1, 0]
    );
    third_file_on(&mut rig, "Copper Hours");
    assert_eq!(
        [Attached, Chosen, Pending].map(|one| of(&rig, one)),
        [0, 0, 2]
    );
}

/// A stored decision that cannot be read counts as none, so its release is on
/// no page. It is given when it is asked about.
#[tokio::test]
async fn decision_that_cannot_be_read_is_listed_for_its_release_alone() {
    let (rig, release) = attached_match().await;
    crate::invent::testing::tamper(
        &rig.library,
        "UPDATE release_identification SET basis_json = '{}'",
    );
    assert_eq!(listed(&rig), []);
    let params = IdentificationListParams {
        release_id: Some(release.into()),
        ..Default::default()
    };
    let list = rig.library.identifications(&params, true).unwrap();
    let outcomes: Vec<_> = list.identifications.iter().map(|of| &of.outcome).collect();
    assert_eq!(outcomes, [&IdentificationOutcome::Pending]);
}

/// Undone, a choice leaves the release to be looked up as any other.
#[tokio::test]
async fn undone_choice_leaves_the_release_to_the_background() {
    let (rig, release) = attached_match().await;
    let decision = accept(&rig.library, 1, release, "1").unwrap();
    undo(&rig.library, 2, decision).unwrap();
    assert_eq!(open(&rig)["Tin Weather"], release);
    assert_eq!(fate(&rig, ""), DUE);
    assert_eq!(listed(&rig), []);
}

/// Refusing the choice itself takes it back too.
#[tokio::test]
async fn refused_choice_is_a_choice_no_more() {
    let (rig, release) = attached_match().await;
    accept(&rig.library, 1, release, "1").unwrap();
    assert!(is_not_shown(&refuse(&rig.library, 2, release, "2")));
    refuse(&rig.library, 2, release, "1").unwrap();
    let listed = listed(&rig).remove(0);
    assert_eq!(listed.outcome, IdentificationOutcome::Pending);
    assert_eq!(listed.choice_decision_id, None);
    assert_eq!(listed.refusals.len(), 1);
    assert_eq!(only(&rig).refused.len(), 2);
}

/// Moves the third file to another album, or back.
fn third_file_on(rig: &mut Rig, album: &str) {
    let tags = [
        ("TIT2", FIRST[2].0),
        ("TPE1", "Moss Arcade"),
        ("TRCK", "3"),
        ("TALB", album),
    ];
    let path = format!("{FOLDER}/03 {}.aiff", FIRST[2].0);
    write(rig, &path, &aiff(FIRST[2].1, 13, &tags));
    rig.scan();
}

/// A choice is about just the files it was made for. While they are apart it
/// waits, and says so on each release that has some of them.
#[tokio::test]
async fn choice_is_dormant_while_its_files_are_apart() {
    let (mut rig, release) = attached_match().await;
    let decision = accept(&rig.library, 1, release, "1").unwrap();
    third_file_on(&mut rig, "Copper Hours");
    // Both are left to the background again.
    assert_eq!(open(&rig).len(), 2);
    let both = listed(&rig);
    assert_eq!(both.len(), 2);
    for listed in &both {
        assert_eq!(listed.outcome, IdentificationOutcome::Pending);
        assert_eq!(listed.choice_decision_id, None);
        let [choice] = &listed.dormant_choices[..] else {
            panic!("{listed:?}");
        };
        assert_eq!(choice.decision_id, decision.into());
        assert_eq!(choice.release.title, "Tin Weather");
    }
    // What is found meanwhile is listed beside it.
    let read = rig.library.identifiable().unwrap().unwrap();
    let none = decided(&Evidence::default(), &Fake::default()).await;
    let all = BTreeMap::from([(release, none)]).into();
    assert!(rig.library.store_decisions(read.mark, all).unwrap());
    let meanwhile = row(&rig, release);
    assert_eq!(meanwhile.outcome, IdentificationOutcome::Nothing);
    assert_eq!(meanwhile.dormant_choices.len(), 1);

    third_file_on(&mut rig, "Tin Weather");
    let again = row(&rig, release);
    assert_eq!(again.outcome, IdentificationOutcome::Chosen);
    assert_eq!(again.dormant_choices, []);
    assert!(!open(&rig).contains_key("Tin Weather"));
    // What was found meanwhile says nothing now, and goes.
    let checked = checked(&rig, &attaching(""), READER);
    assert_eq!(
        (checked.withdrawn, checked.pending),
        (vec![release], vec![])
    );
}

/// An album is chosen for two files, and refused for them and a third, be it by
/// the same edition or by another. Back at two files, the choice is the older
/// word of the two, and waits for as long as the refusal stands.
#[tokio::test]
async fn choice_does_not_stand_against_a_later_refusal() {
    for edition in ["1", "2"] {
        let mut rig = ripped();
        third_file_on(&mut rig, "Copper Hours");
        let release = open(&rig)["Tin Weather"];
        let mut part = tagged(&FIRST[..2]).1.releases.remove(0);
        part.edition.value = edition.to_owned();
        let part = crate::identification::candidate(&part, None);
        let album = only_named(&rig, "Tin Weather").album;
        let limits = Policy::shipped().unwrap();
        ritornel_domain::identify::fit(&album, &part, limits.limits()).unwrap();
        let shown = (release, seen(&rig.library, release));
        let choice = rig.library.choose_match(request(1), shown, part, kept);
        let choice = id_in(choice).unwrap();

        third_file_on(&mut rig, "Tin Weather");
        store(&rig, decided(&only(&rig), &one()).await);
        let refusal = refuse(&rig.library, 2, release, "1").unwrap();
        third_file_on(&mut rig, "Copper Hours");
        let listed = row(&rig, release);
        assert_eq!(listed.outcome, IdentificationOutcome::Pending, "{edition}");
        assert_eq!((&listed.matched, listed.choice_decision_id), (&None, None));
        assert_eq!(listed.dormant_choices[0].decision_id, choice.into());
        assert_eq!(listed.refusals[0].decision_id, refusal.into());
        // It is the background's to look up, which passes over the refused.
        assert_eq!(open(&rig)["Tin Weather"], release);
        assert_eq!(only_named(&rig, "Tin Weather").refused.len(), 2);
        let checked = checked(&rig, &attaching(""), READER);
        assert!(checked.pending.iter().any(|(id, _)| *id == release));
        // Nobody is asked who made what was refused.
        assert_eq!(rig.library.credited(|_| true).unwrap().albums, []);

        undo(&rig.library, 3, refusal).unwrap();
        let again = row(&rig, release);
        assert_eq!(again.outcome, IdentificationOutcome::Chosen);
        assert_eq!(again.choice_decision_id, Some(choice.into()));
        assert_eq!(again.dormant_choices, []);
        assert_eq!(
            rig.library.credited(|_| true).unwrap().albums[0].to.value,
            edition
        );
        assert!(!open(&rig).contains_key("Tin Weather"));
    }
}

/// The other way round it is the choice that is the later word.
#[tokio::test]
async fn choice_stands_against_an_earlier_refusal() {
    let (rig, release) = attached_match().await;
    refuse(&rig.library, 1, release, "1").unwrap();
    choose(&rig.library, 2, release, "1").unwrap();
    let listed = row(&rig, release);
    assert_eq!(listed.outcome, IdentificationOutcome::Chosen);
    assert_eq!(
        (listed.refusals.len(), listed.dormant_choices.len()),
        (1, 0)
    );
}

/// Every dormant choice that has a file of the release is listed, and a new
/// choice takes the place of them all.
#[tokio::test]
async fn choices_that_share_a_file_do_not_outlive_a_new_one() {
    let (mut rig, release) = attached_match().await;
    third_file_on(&mut rig, "Copper Hours");
    let apart = open(&rig);
    let two = choose(&rig.library, 1, apart["Tin Weather"], "7").unwrap();
    let one = choose(&rig.library, 2, apart["Copper Hours"], "8").unwrap();
    third_file_on(&mut rig, "Tin Weather");
    let joined = row(&rig, release);
    let dormant = joined.dormant_choices.iter().map(|of| of.decision_id);
    let expected: Vec<ritornel_contract::DecisionId> = vec![two.into(), one.into()];
    assert_eq!(dormant.collect::<Vec<_>>(), expected);
    let all = choose(&rig.library, 3, release, "9").unwrap();
    let chosen = row(&rig, release);
    assert_eq!(chosen.choice_decision_id, Some(all.into()));
    assert_eq!(chosen.dormant_choices, []);
    for (number, old) in [(4, two), (5, one)] {
        let gone = undo(&rig.library, number, old);
        assert!(matches!(gone, Err(StoreError::Invalid(_))), "{gone:?}");
    }
    // Apart again, the new one alone waits.
    third_file_on(&mut rig, "Copper Hours");
    for listed in listed(&rig) {
        let [choice] = &listed.dormant_choices[..] else {
            panic!("{listed:?}");
        };
        assert_eq!(choice.decision_id, all.into());
    }
}

/// The decision would be about files that the listener was not shown, so it is
/// refused, and the release is as it was.
#[tokio::test]
async fn files_that_moved_since_leave_nothing_to_decide() {
    let (mut rig, release) = attached_match().await;
    let shown = (release, seen(&rig.library, release));
    third_file_on(&mut rig, "Copper Hours");
    let library = &rig.library;
    for decide in [accept_as, refuse_as, choose_as] {
        assert!(is_stale(&decide(library, 1, shown.clone(), "1")));
    }
    assert_eq!(rig.one("SELECT count(*) FROM curation_decision"), "0");
}

/// A match that was demoted is a suggestion for the files as they were then,
/// and not for what they become.
#[tokio::test]
async fn demoted_match_is_no_longer_accepted_once_files_are_retagged() {
    let (mut rig, release) = attached_match().await;
    retag(&mut rig, "Tin Weather!");
    settle(&rig, &attaching("")).unwrap();
    let shown = (release, seen(&rig.library, release));
    retag(&mut rig, "Copper Hours");
    assert!(is_stale(&accept_as(&rig.library, 1, shown, "1")));
    // As it is shown now, it can be.
    accept(&rig.library, 1, release, "1").unwrap();
}

/// Other audio takes the third track's place, and goes again: the files are as
/// they were, and one of them is another file.
fn replace_and_restore(rig: &mut Rig) {
    let path = format!("{FOLDER}/03 {}.aiff", FIRST[2].0);
    let other = [
        ("TIT2", "Vane"),
        ("TPE1", "Fern Depot"),
        ("TALB", "Copper Hours"),
    ];
    write(rig, &path, &aiff(400, 99, &other));
    rig.scan();
    third_file_on(rig, "Tin Weather");
}

#[tokio::test]
async fn file_that_took_anothers_place_is_not_the_one_shown() {
    let (mut rig, release) = attached_match().await;
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1991, &[&FIRST]),
    ];
    store(&rig, decided(&only(&rig), &known(&two)).await);
    let before = only(&rig);
    let shown = (release, seen(&rig.library, release));
    replace_and_restore(&mut rig);
    assert_eq!(only(&rig), before);
    let library = &rig.library;
    assert!(is_stale(&accept_as(library, 1, shown.clone(), "2")));
    assert!(is_stale(&choose_as(library, 1, shown, "7")));
}

/// Without a name for their album, the files are on no release.
#[tokio::test]
async fn untagged_files_leave_a_lookup_stale() {
    let (mut rig, release) = attached_match().await;
    let shown = (release, seen(&rig.library, release));
    files(&mut rig, FOLDER, &FIRST, 10, &[]);
    rig.scan();
    assert!(is_stale(&choose_as(&rig.library, 1, shown, "7")));
}

/// Another album that changes during a lookup changes nothing for this one.
#[tokio::test]
async fn change_elsewhere_does_not_spoil_a_lookup() {
    let (mut rig, release) = attached_match().await;
    let shown = (release, seen(&rig.library, release));
    let other = "Moss Arcade/Vane";
    files(&mut rig, other, &SECOND, 40, &[("TALB", "Vane")]);
    write(
        &mut rig,
        &format!("{other}/rip.log"),
        log(&SECOND, 0).as_bytes(),
    );
    // Also inside its folder, where no log is of its files.
    let inside = format!("{FOLDER}/Bonus");
    files(&mut rig, &inside, &SECOND, 50, &[("TALB", "Harbour")]);
    let logs = format!("{inside}/Logs/rip.log");
    write(&mut rig, &logs, log(&SECOND, 0).as_bytes());
    rig.scan();
    choose_as(&rig.library, 1, shown, "7").unwrap();
}

/// A log above a folder is of its files as long as no music is beside the log,
/// so a file there takes the disc away.
#[tokio::test]
async fn music_beside_a_log_above_changes_the_discs_and_the_value() {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
    write(&mut rig, "Moss Arcade/rip.log", log(&FIRST, 0).as_bytes());
    rig.scan();
    let release = open(&rig)["Tin Weather"];
    let (before, shown) = (evidence(&rig), seen(&rig.library, release));
    assert_eq!(before["Tin Weather"].discs.len(), 1);
    let tags = [("TIT2", "Vane"), ("TALB", "Copper Hours"), ("TRCK", "4")];
    write(&mut rig, "Moss Arcade/04 Vane.aiff", &aiff(75, 77, &tags));
    rig.scan();
    assert_eq!(evidence(&rig)["Tin Weather"].discs, []);
    assert_ne!(seen(&rig.library, release), shown);
}

/// The title and number of another album's file in the folder tell whether a
/// log is of it.
#[tokio::test]
async fn value_changes_with_the_tags_of_a_file_beside() {
    let mut rig = Rig::new();
    files(&mut rig, FOLDER, &FIRST, 10, &[("TALB", "Tin Weather")]);
    write(
        &mut rig,
        &format!("{FOLDER}/rip.log"),
        log(&FIRST, 0).as_bytes(),
    );
    let beside = format!("{FOLDER}/04 Vane.aiff");
    let tags = |number| [("TIT2", "Vane"), ("TALB", "Copper Hours"), ("TRCK", number)];
    write(&mut rig, &beside, &aiff(75, 77, &tags("4")));
    rig.scan();
    let release = open(&rig)["Tin Weather"];
    let shown = seen(&rig.library, release);
    write(&mut rig, &beside, &aiff(75, 77, &tags("5")));
    rig.scan();
    assert_ne!(seen(&rig.library, release), shown);
}

/// Only the value of the row is taken.
#[tokio::test]
async fn any_other_value_than_the_rows_is_stale() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let right = seen(library, release);
    assert_eq!(right.len(), 64);
    let wrong = [String::new(), "0".repeat(64), right[..63].to_owned()];
    for value in wrong {
        for decide in [accept_as, refuse_as, choose_as] {
            assert!(is_stale(&decide(library, 1, (release, value.clone()), "1")));
        }
    }
    accept_as(library, 1, (release, right), "1").unwrap();
}

/// The value is of all that a row shows and that a decision rests on: each of
/// these changes one thing, and makes it another.
#[tokio::test]
async fn value_changes_with_each_thing_it_stands_for() {
    type Change = fn(&mut Rig, Id);
    fn retagged(rig: &mut Rig, tags: &[(&str, &str)]) {
        let mut all = vec![("TALB", "Tin Weather")];
        all.extend_from_slice(tags);
        files(rig, FOLDER, &FIRST, 10, &all);
        rig.scan();
    }
    fn third(rig: &mut Rig, title: &str, number: &str, sectors: u32) {
        let tags = [
            ("TIT2", title),
            ("TPE1", "Moss Arcade"),
            ("TRCK", number),
            ("TALB", "Tin Weather"),
        ];
        let path = format!("{FOLDER}/03 {}.aiff", FIRST[2].0);
        write(rig, &path, &aiff(sectors, 13, &tags));
        rig.scan();
    }
    fn tampered(rig: &Rig, sql: &str) {
        crate::invent::testing::tamper(&rig.library, sql);
    }
    let changes: [(&str, Change); 25] = [
        ("album", |rig, _| retag(rig, "Tin Weathers")),
        ("artist", |rig, _| retagged(rig, &[("TPE2", "Fern Depot")])),
        ("title", |rig, _| third(rig, "Vane", "3", FIRST[2].1)),
        ("order", |rig, _| third(rig, FIRST[2].0, "7", FIRST[2].1)),
        ("length", |rig, _| third(rig, FIRST[2].0, "3", 91)),
        // Of no matter to the evidence.
        ("other tag", |rig, _| retagged(rig, &[("TCON", "Folk")])),
        ("identifier", |rig, _| {
            let id = "00000000-0000-4000-8000-0000000000c9";
            let tag = format!("MusicBrainz Album Id\0{id}");
            retagged(rig, &[("TXXX", &tag)]);
        }),
        ("disc", |rig, _| {
            write(
                rig,
                &format!("{FOLDER}/rip.log"),
                log(&FIRST, 30).as_bytes(),
            );
            rig.scan();
        }),
        ("log above", |rig, _| {
            write(rig, "Moss Arcade/rip.log", log(&FIRST, 30).as_bytes());
            rig.scan();
        }),
        ("log inside", |rig, _| {
            let logs = format!("{FOLDER}/Logs/rip.log");
            write(rig, &logs, log(&FIRST, 30).as_bytes());
            rig.scan();
        }),
        ("file beside", |rig, _| {
            // Of another album, in the folder that the log is of.
            let tags = [("TIT2", "Vane"), ("TALB", "Copper Hours"), ("TRCK", "4")];
            write(rig, &format!("{FOLDER}/04 Vane.aiff"), &aiff(75, 77, &tags));
            rig.scan();
        }),
        ("file", |rig, _| replace_and_restore(rig)),
        ("correction", |rig, _| {
            // As an answer to a proposal, before the catalog shows it.
            tampered(
                rig,
                "INSERT INTO curation_decision
                   (public_uuid, kind, decision_origin, actor_kind, record, decided_at_ms, rev)
                 SELECT randomblob(16), 'confirm', 'actor', 'person',
                        json_object('values', json_array(json_object(
                          'item', id, 'field', 'mb_release', 'ordinal', 0,
                          'value', '00000000-0000-4000-8000-0000000000c9',
                          'origin', 'library'))),
                        1, 1
                 FROM source_item WHERE item_kind = 'file' LIMIT 1",
            );
        }),
        ("missing file", |rig, _| {
            let file = format!("{FOLDER}/03 {}.aiff", FIRST[2].0);
            std::fs::remove_file(rig.root().join(file)).unwrap();
            rig.scan();
        }),
        ("shown title", |rig, release| {
            let kind = ritornel_domain::library::Kind::Release;
            let edit = request(40);
            let edited = rig
                .library
                .set_metadata_edit(edit, kind, release, "album", "Copper");
            assert!(edited.unwrap().projected);
        }),
        ("outcome", |rig, _| {
            tampered(
                rig,
                "UPDATE release_identification SET outcome = 'suggested'",
            );
        }),
        ("edition", |rig, _| {
            tampered(rig, "UPDATE release_identification SET edition_value = '2'");
        }),
        ("album there", |rig, _| {
            tampered(rig, "UPDATE release_identification SET album_value = 'h'");
        }),
        ("step", |rig, _| {
            tampered(rig, "UPDATE release_identification SET step = 'toc'")
        }),
        ("time", |rig, _| {
            tampered(rig, "UPDATE release_identification SET decided_at_ms = 7");
        }),
        ("tie", |rig, _| {
            tampered(
                rig,
                "UPDATE release_identification
                 SET outcome = 'tie', tied_json = '[]', edition_scheme = NULL,
                     edition_value = NULL, album_scheme = NULL, album_value = NULL,
                     basis_json = NULL",
            );
        }),
        ("policy", |rig, _| {
            tampered(
                rig,
                "UPDATE release_identification SET policy_version = '1'",
            );
        }),
        ("choice", |rig, release| {
            choose(&rig.library, 41, release, "7").unwrap();
        }),
        ("refusal", |rig, release| {
            refuse(&rig.library, 41, release, "1").unwrap();
        }),
        ("nothing found", |rig, _| {
            tampered(rig, "DELETE FROM release_identification")
        }),
    ];
    for (what, change) in changes {
        let (mut rig, release) = attached_match().await;
        let before = seen(&rig.library, release);
        assert_eq!(seen(&rig.library, release), before);
        change(&mut rig, release);
        assert_ne!(seen(&rig.library, release), before, "{what}");
    }
}

/// Without a log around, only the files' own revisions tell of a tag that is of
/// no matter to the evidence.
#[tokio::test]
async fn value_changes_with_any_tag_where_there_is_no_log() {
    let mut rig = Rig::new();
    let mut tags = vec![("TALB", "Tin Weather")];
    files(&mut rig, FOLDER, &FIRST, 10, &tags);
    rig.scan();
    let release = open(&rig)["Tin Weather"];
    let shown = seen(&rig.library, release);
    tags.push(("TCON", "Folk"));
    files(&mut rig, FOLDER, &FIRST, 10, &tags);
    rig.scan();
    assert_ne!(seen(&rig.library, release), shown);
}

/// So does which releases a tie is of, and each decision beside a match.
#[tokio::test]
async fn value_changes_with_a_ties_releases_and_with_dormant_choices() {
    let (mut rig, release) = attached_match().await;
    let evidence = only(&rig);
    let tie = async |other: &str| {
        let two = [("1", "g"), (other, "h")].map(|(id, of)| pressing(id, of, 1987, &[&FIRST]));
        decided(&evidence, &known(&two)).await
    };
    let mut values = Vec::new();
    for other in ["2", "3"] {
        store(&rig, tie(other).await);
        values.push(seen(&rig.library, release));
    }
    assert_ne!(values[0], values[1]);
    // The files are the same for both, and one was chosen for others before.
    third_file_on(&mut rig, "Copper Hours");
    let other = open(&rig)["Copper Hours"];
    choose(&rig.library, 1, other, "7").unwrap();
    third_file_on(&mut rig, "Tin Weather");
    let dormant = seen(&rig.library, release);
    let choice = row(&rig, release).dormant_choices[0].decision_id;
    undo(&rig.library, 2, choice.into()).unwrap();
    assert_ne!(seen(&rig.library, release), dormant);
}

/// Takes the second disc of [`set`] away, and gives back where it is.
fn without_second_disc(rig: &mut Rig) -> std::path::PathBuf {
    let out = rig.root().parent().unwrap().join("CD2");
    std::fs::rename(rig.root().join(FOLDER).join("CD2"), &out).unwrap();
    rig.scan();
    out
}

/// An album of two discs, of which one is away, is not the other alone. The
/// first disc by itself is a release of three tracks, which the hub would find
/// if it looked by what is there. It has nothing to look by, so there is no
/// such match to accept for all six files.
#[tokio::test]
async fn album_with_a_missing_disc_is_not_taken_for_the_other() {
    let mut rig = set();
    let release = open(&rig)["Tin Weather"];
    without_second_disc(&mut rig);
    let there = "SELECT count(*) FROM source_item WHERE missing_since_ms IS NULL
                 AND item_kind = 'file'";
    assert_eq!(rig.one(there), "3");
    assert_eq!(evidence(&rig), BTreeMap::new());
    assert_eq!(checked(&rig, &attaching(""), READER), Checked::default());
    let listed = row(&rig, release);
    assert_eq!(listed.outcome, IdentificationOutcome::Pending);
    let shown = listed.release.unwrap();
    assert_eq!((shown.track_count, shown.missing_track_count), (6, 3));
    let done = accept(&rig.library, 1, release, "1");
    assert!(is_not_shown(&done), "{done:?}");
}

/// What was found for the whole album stays while a part of it is away, and is
/// the listener's to accept, for all its files.
#[tokio::test]
async fn album_with_a_missing_disc_keeps_its_match() {
    let mut rig = set();
    let release = open(&rig)["Tin Weather"];
    let whole = [pressing("1", "g", 1987, &[&FIRST, &SECOND])];
    let mut fake = known(&whole);
    let mut second = whole.clone();
    second[0].media[0].is_disc = false;
    second[0].media[1].is_disc = true;
    fake.discs.insert(disc_id(&SECOND), second.to_vec());
    store(&rig, decided(&only(&rig), &fake).await);
    let before = row(&rig, release);
    assert_eq!(edition_in(&before), "1");
    let out = without_second_disc(&mut rig);
    assert_eq!(fate(&rig, ""), SETTLED);
    let away = row(&rig, release);
    assert_eq!(away.matched, before.matched);
    assert_ne!(away.seen, before.seen);
    let shown = (release, before.seen);
    assert!(is_stale(&accept_as(&rig.library, 1, shown, "1")));
    let choice = accept(&rig.library, 1, release, "1").unwrap();
    let there = away.matched.unwrap();
    assert_eq!(
        (there.track_count, away.release.unwrap().track_count),
        (6, 6)
    );
    // It is of all six files, so it stands once they are back.
    std::fs::rename(&out, rig.root().join(FOLDER).join("CD2")).unwrap();
    rig.scan();
    let back = row(&rig, release);
    assert_eq!(back.choice_decision_id, Some(choice.into()));
    assert_eq!(back.release.unwrap().missing_track_count, 0);
}

/// A track that was deleted for good stops the hub, and not the listener.
#[tokio::test]
async fn album_without_one_of_its_tracks_is_the_listeners_to_decide() {
    let (mut rig, release) = attached_match().await;
    let gone = rig.root().join(format!("{FOLDER}/03 {}.aiff", FIRST[2].0));
    std::fs::remove_file(gone).unwrap();
    rig.scan();
    assert_eq!(edition_in(&row(&rig, release)), "1");
    assert_eq!(fate(&rig, ""), SETTLED);
    let library = &rig.library;
    let refusal = refuse(library, 1, release, "1").unwrap();
    undo(library, 2, refusal).unwrap();
    // Nothing is looked up by itself, with no match any more either.
    assert_eq!(open(&rig), BTreeMap::new());
    let named = choose(library, 3, release, "7").unwrap();
    assert_eq!(edition_in(&row(&rig, release)), "7");
    let refused = refuse(library, 4, release, "7").unwrap();
    undo(library, 5, refused).unwrap();
    assert!(matches!(
        undo(library, 6, named),
        Err(StoreError::Invalid(_))
    ));
}

/// The first of a tie's releases, while a track is missing.
#[tokio::test]
async fn tie_can_be_settled_while_a_track_is_missing() {
    let (mut rig, release) = attached_match().await;
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1991, &[&FIRST]),
    ];
    store(&rig, decided(&only(&rig), &known(&two)).await);
    let gone = rig.root().join(format!("{FOLDER}/03 {}.aiff", FIRST[2].0));
    std::fs::remove_file(gone).unwrap();
    rig.scan();
    accept(&rig.library, 1, release, "2").unwrap();
    assert_eq!(edition_in(&row(&rig, release)), "2");
}

/// A new rip of an album leaves the files of the old one missing for good.
/// They are of the tracks that it has files for, so the album is whole.
#[tokio::test]
async fn album_that_was_ripped_again_is_whole() {
    let (mut rig, release) = attached_match().await;
    for (number, (title, sectors)) in (1..).zip(FIRST) {
        let old = rig
            .root()
            .join(format!("{FOLDER}/{number:0>2} {title}.aiff"));
        std::fs::remove_file(old).unwrap();
        let track = number.to_string();
        let tags = [
            ("TIT2", title),
            ("TPE1", "Moss Arcade"),
            ("TRCK", &*track),
            ("TALB", "Tin Weather"),
        ];
        let path = format!("{FOLDER}/{number} {title} again.aiff");
        write(&mut rig, &path, &aiff(sectors, 70 + number, &tags));
    }
    rig.scan();
    let missing = "SELECT count(*) FROM source_item WHERE missing_since_ms IS NOT NULL";
    assert_eq!(rig.one(missing), "3");
    assert_eq!(open(&rig)["Tin Weather"], release);
    assert_eq!(only(&rig).album.files.len(), 3);
    let shown = row(&rig, release).release.unwrap();
    assert_eq!((shown.track_count, shown.missing_track_count), (3, 0));
    accept(&rig.library, 1, release, "1").unwrap();
}

/// The evidence of the first disc alone.
fn only_first() -> Evidence {
    only(&ripped())
}

/// Stores this about a release that is not to be identified now.
fn store_for(rig: &Rig, release: Id, decision: StoredDecision) {
    let mark = rig.library.identification_mark().unwrap().unwrap();
    let all = BTreeMap::from([(release, decision)]).into();
    assert!(rig.library.store_decisions(mark, all).unwrap());
}

/// A choice that stands is not undone by a drive that is away, and can be
/// refused and undone meanwhile.
#[tokio::test]
async fn choice_can_be_undone_while_a_file_is_missing() {
    let (mut rig, release) = attached_match().await;
    let choice = accept(&rig.library, 1, release, "1").unwrap();
    let file = rig.root().join(format!("{FOLDER}/03 {}.aiff", FIRST[2].0));
    std::fs::remove_file(file).unwrap();
    rig.scan();
    let refusal = refuse(&rig.library, 2, release, "1").unwrap();
    undo(&rig.library, 3, refusal).unwrap();
    let again = undo(&rig.library, 4, choice);
    assert!(matches!(again, Err(StoreError::Invalid(_))));
}

/// Nothing is kept that the releases of a tie could be compared by, so it
/// goes with the evidence and with the policy.
#[tokio::test]
async fn tie_holds_for_its_evidence_and_policy_alone() {
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1991, &[&FIRST]),
    ];
    let tied = async || {
        let rig = ripped();
        store(&rig, decided(&only(&rig), &known(&two)).await);
        rig
    };
    let rig = tied().await;
    assert_eq!(fate(&rig, ""), SETTLED);
    // Fewer files than such a release would need, and a setting of another
    // step.
    for other in ["disc_id.min_files = 4", "toc.min_files = 4"] {
        assert_eq!(fate(&rig, other), WITHDRAWN, "{other}");
    }
    let mut rig = tied().await;
    retag(&mut rig, "Tin Weather!");
    assert_eq!(fate(&rig, ""), WITHDRAWN);
    // Also when there is nothing to look it up by now.
    let mut rig = tied().await;
    let file = rig.root().join(format!("{FOLDER}/03 {}.aiff", FIRST[2].0));
    std::fs::remove_file(file).unwrap();
    rig.scan();
    assert_eq!(fate(&rig, ""), SETTLED);
    let gone = (false, true, false);
    assert_eq!(fate(&rig, "disc_id.min_files = 4"), gone);
}

/// The ID in the files is of a release that the service has joined to one of
/// another album since. It is the ID that was refused.
#[tokio::test]
async fn refused_id_is_not_followed_to_what_it_became() {
    let mut tagged = carrying(&[(MUSICBRAINZ, "old")]);
    tagged.refused.insert(edition("old"));
    let mut joined = Fake {
        merged: true,
        ..releases(&["1"])
    };
    joined.releases[0].album = Some(ExternalId::new("musicbrainz:release-group", "other"));
    let refused = found(&tagged, &joined).await;
    assert_eq!(refused, nothing(Some("file_identifier"), Misfit::Refused));
    assert!(joined.asked.lock().unwrap().is_empty());
    // Another ID that the files carry is asked about all the same, and counts
    // as all there is.
    let ids = ["old", "1", "b", "c", "d"].map(|id| (MUSICBRAINZ, id));
    let mut many = carrying(&ids);
    many.refused.insert(edition("old"));
    let found = found(&many, &releases(&["1"])).await;
    assert!(matches!(found.decision, Decision::Attach(_)), "{found:?}");
}

/// What a service calls a release is not what a list can grow by.
#[tokio::test]
async fn row_is_bounded_whatever_names_say() {
    let (rig, release) = attached_match().await;
    let [long, word] = [375_000, 100].map(|many| "\u{1}".repeat(many));
    for number in 0..12 {
        let mut heavy = decided(&Evidence::default(), &Fake::default()).await;
        let mut candidate = decided(&only_first(), &one()).await.matched.unwrap();
        candidate.edition = Some(edition(&format!("{number:036}")));
        candidate.album = Some(edition(&format!("9{number:035}")));
        (candidate.title, candidate.artist) = (long.clone(), long.clone());
        (candidate.country, candidate.formats) = (Some(word.clone()), vec![word.clone(); 12]);
        heavy.outcome = DecisionOutcome::Attached;
        (heavy.step, heavy.reason) = (Some("disc_id".to_owned()), None);
        heavy.matched = Some(candidate);
        store_for(&rig, release, heavy);
        refuse(&rig.library, 1 + number, release, &format!("{number:036}")).unwrap();
    }
    let row = listed(&rig).remove(0);
    assert_eq!((row.refusals.len(), row.more_refusals), (10, 2));
    let last = &row.refusals[9].release;
    assert!(last.edition.as_ref().unwrap().value.ends_with("11"));
    assert_eq!(last.title.chars().count(), 200);
    assert!(last.title.ends_with('…'));

    // The heaviest that a row can be: every name as long as it may be, of
    // characters that take the most bytes, and every list full.
    let mut heaviest = row.clone();
    let shown = heaviest.release.as_mut().unwrap();
    shown.title = Some(last.title.clone());
    shown.artist = Some(last.title.clone());
    shown.image_id = Some(release.into());
    heaviest.dormant_choices.clone_from(&row.refusals);
    heaviest.tied = row.refusals.iter().map(|of| of.release.clone()).collect();
    heaviest.matched = Some(last.clone());
    let bytes = serde_json::to_vec(&heaviest).unwrap().len();
    assert!((160_000..170_000).contains(&bytes), "{bytes}");
}

/// A match from before the files were split is not listed beside a refusal of
/// it once they are together again.
#[tokio::test]
async fn regrouped_files_do_not_bring_a_refused_match_back() {
    let (mut rig, release) = attached_match().await;
    let old = rig.library.identifiable().unwrap().unwrap().decisions;
    let decision = refuse(&rig.library, 1, release, "1").unwrap();
    // As one left behind by a release that has gone through a split.
    let mark = rig.library.identification_mark().unwrap().unwrap();
    assert!(rig.library.store_decisions(mark, old.into()).unwrap());
    for album in ["Copper Hours", "Tin Weather"] {
        third_file_on(&mut rig, album);
        let listed = row(&rig, release);
        assert_eq!(listed.outcome, IdentificationOutcome::Pending, "{album}");
        assert_eq!(listed.matched, None);
        assert!(is_not_shown(&accept(&rig.library, 2, release, "1")));
    }
    // Undone, it is looked up again rather than found where it was.
    undo(&rig.library, 3, decision).unwrap();
    assert_eq!(listed(&rig), []);
}

/// A match that was found while a choice was dormant goes with the choice.
#[tokio::test]
async fn undone_choice_leaves_no_older_match() {
    let (mut rig, release) = attached_match().await;
    let old = rig.library.identifiable().unwrap().unwrap().decisions;
    let decision = choose(&rig.library, 1, release, "7").unwrap();
    third_file_on(&mut rig, "Copper Hours");
    let mark = rig.library.identification_mark().unwrap().unwrap();
    assert!(rig.library.store_decisions(mark, old.into()).unwrap());
    third_file_on(&mut rig, "Tin Weather");
    // It is not listed beside the choice, so it is not there to accept.
    assert_eq!(edition_in(&row(&rig, release)), "7");
    assert!(is_not_shown(&accept(&rig.library, 2, release, "1")));
    undo(&rig.library, 2, decision).unwrap();
    assert_eq!(listed(&rig), []);
}

/// A release that waits to be looked up was last decided about when the last
/// of its decisions was made, be that a refusal or a dormant choice.
#[tokio::test]
async fn pending_release_goes_by_its_last_decision() {
    let (mut rig, release) = attached_match().await;
    refuse(&rig.library, 1, release, "1").unwrap();
    let refused = row(&rig, release).decided_at_ms;
    // A scan takes a second of this clock.
    rig.scan();
    choose(&rig.library, 2, release, "7").unwrap();
    let chosen = row(&rig, release).decided_at_ms;
    assert!(chosen > refused);
    third_file_on(&mut rig, "Copper Hours");
    let pending = row(&rig, release);
    assert_eq!(pending.outcome, IdentificationOutcome::Pending);
    assert_eq!(pending.decided_at_ms, chosen);
}

/// A drive that is away takes none of the files a choice was made for.
#[tokio::test]
async fn choice_stands_while_a_file_is_missing() {
    let (mut rig, release) = attached_match().await;
    accept(&rig.library, 1, release, "1").unwrap();
    let file = rig.root().join(format!("{FOLDER}/03 {}.aiff", FIRST[2].0));
    std::fs::remove_file(file).unwrap();
    rig.scan();
    assert_eq!(listed(&rig)[0].outcome, IdentificationOutcome::Chosen);
    assert_eq!(open(&rig), BTreeMap::new());
}

/// A refusal is about each of its files, wherever it goes.
#[tokio::test]
async fn refusal_goes_with_any_of_its_files() {
    let (mut rig, release) = attached_match().await;
    let decision = refuse(&rig.library, 1, release, "1").unwrap();
    third_file_on(&mut rig, "Copper Hours");
    let apart = evidence(&rig);
    let refused: Vec<_> = apart.values().map(|of| of.refused.len()).collect();
    assert_eq!(refused, [2, 2]);
    assert!(listed(&rig).iter().all(|of| of.refusals.len() == 1));
    undo(&rig.library, 2, decision).unwrap();
    assert!(evidence(&rig).values().all(|of| of.refused.is_empty()));
}

/// Nothing is written of a command that is refused, and one that is sent
/// again is answered as it was.
#[tokio::test]
async fn refused_commands_write_nothing() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let ledger = || rig.one("SELECT count(*) FROM curation_decision");
    assert!(is_not_shown(&accept(library, 1, release, "2")));
    assert!(is_not_shown(&refuse(library, 1, release, "2")));
    let discogs = Identifier {
        scheme: "discogs:release".to_owned(),
        ..edition("1")
    };
    let shown = || (release, seen(library, release));
    let other_service = library.refuse_match(request(1), shown(), discogs, kept);
    assert!(is_not_shown(&id_in(other_service)));
    let nobody = Id::from_bytes([9; 16]);
    for done in [
        accept(library, 1, nobody, "1"),
        refuse(library, 1, nobody, "1"),
        undo(library, 1, nobody),
    ] {
        assert!(matches!(done, Err(StoreError::NotFound(_))), "{done:?}");
    }
    assert_eq!(ledger(), "0");
    let decision = refuse(library, 1, release, "1").unwrap();
    // The match is gone, so it can be refused no more. The command can.
    assert!(is_not_shown(&refuse(library, 2, release, "1")));
    assert_eq!(refuse(library, 1, release, "1").unwrap(), decision);
    assert_eq!(ledger(), "1");
    undo(library, 3, decision).unwrap();
    let again = undo(library, 4, decision);
    assert!(matches!(again, Err(StoreError::Invalid(_))));
    assert_eq!(ledger(), "2");
}

/// Leaves an edit that the catalog has yet to show.
fn leave_the_catalog_behind(rig: &Rig, release: Id, failures: usize) {
    rig.library.fail_next_catalog_projections(failures);
    let kind = ritornel_domain::library::Kind::Release;
    let edit = request(40);
    let written = rig
        .library
        .set_metadata_edit(edit, kind, release, "album", "Copper Hours");
    assert!(!written.unwrap().projected);
}

/// Its receipt answers a command before anything else is looked at: a catalog
/// that is behind stays behind.
#[tokio::test]
async fn repeated_command_moves_no_revision() {
    let (rig, release) = attached_match().await;
    let library = &rig.library;
    let accepted = accept(library, 1, release, "1").unwrap();
    let refused = refuse(library, 2, release, "1").unwrap();
    let back = undo(library, 3, refused).unwrap();
    let shown = (release, seen(library, release));
    leave_the_catalog_behind(&rig, release, 1);
    let before = revisions(&rig);
    assert!(before.2 < before.1);
    assert_eq!(accept(library, 1, release, "1").unwrap(), accepted);
    assert_eq!(refuse(library, 2, release, "1").unwrap(), refused);
    assert_eq!(undo(library, 3, refused).unwrap(), back);
    assert_eq!(choose_as(library, 1, shown.clone(), "7").unwrap(), accepted);
    // The ID of another command is refused as early, by each of them.
    let other = || WriteRequest {
        command: Some(Command {
            fingerprint: Fingerprint::of("decide", &[0]),
            ..request(1).command.unwrap()
        }),
        ..request(1)
    };
    for reused in [
        library.accept_match(other(), shown.clone(), edition("1"), kept),
        library.refuse_match(other(), shown, edition("1"), kept),
        library.undo_match_decision(other(), refused, undone),
    ] {
        assert!(matches!(reused, Err(StoreError::CommandMismatch { .. })));
    }
    assert_eq!(revisions(&rig), before);
}

/// The match may be another once the catalog shows the last change.
#[tokio::test]
async fn catalog_that_is_behind_leaves_nothing_to_decide() {
    let (rig, release) = attached_match().await;
    let shown = (release, seen(&rig.library, release));
    leave_the_catalog_behind(&rig, release, 3);
    // Neither by what was shown before nor by what is listed now.
    assert!(is_stale(&accept_as(&rig.library, 1, shown.clone(), "1")));
    assert!(is_stale(&accept(&rig.library, 1, release, "1")));
    assert!(is_stale(&choose_as(&rig.library, 1, shown, "7")));
    // It has caught up by the next try.
    accept(&rig.library, 1, release, "1").unwrap();
}

/// The library keeps a release of files that name no album any more.
#[tokio::test]
async fn release_without_files_cannot_be_decided_about() {
    let (mut rig, release) = attached_match().await;
    files(&mut rig, FOLDER, &FIRST, 10, &[]);
    rig.scan();
    assert_eq!(edition_in(&row(&rig, release)), "1");
    for decide in [accept, refuse, choose] {
        let done = decide(&rig.library, 1, release, "1");
        assert!(matches!(done, Err(StoreError::Invalid(_))), "{done:?}");
    }
    assert_eq!(rig.one("SELECT count(*) FROM curation_decision"), "0");
}

/// The files of a release that was joined to another are the other's, and so is
/// what is decided about them. The one that is no more is listed nowhere.
#[tokio::test]
async fn joined_release_is_neither_listed_nor_decided_about() {
    let mut rig = ripped();
    files(&mut rig, "b", &SECOND, 30, &[("TALB", "Copper Hours")]);
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    let mut all = BTreeMap::new();
    for (release, evidence) in &read.releases {
        all.insert(*release, decided(evidence, &one()).await);
    }
    assert!(rig.library.store_decisions(read.mark, all.into()).unwrap());
    let open = open(&rig);
    let (joined, into) = (open["Tin Weather"], open["Copper Hours"]);
    let shown = seen(&rig.library, joined);
    let row = |release: Id| {
        let bytes = release.as_bytes().iter();
        let hex: String = bytes.map(|byte| format!("{byte:02x}")).collect();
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
    let listed: Vec<_> = listed(&rig).iter().map(|of| of.release_id).collect();
    assert_eq!(listed, [into.into()]);
    assert_eq!(seen(&rig.library, joined), "");
    assert!(is_stale(&accept_as(&rig.library, 1, (joined, shown), "1")));
    // What is decided of the other is about the files of both.
    choose(&rig.library, 1, into, "7").unwrap();
    assert_eq!(
        rig.one("SELECT json_array_length(record, '$.items') FROM curation_decision"),
        "6"
    );
}

/// An album that a service knows by no release is attached, listed, accepted
/// and refused as any other, by its own ID.
#[tokio::test]
async fn album_without_a_release_is_the_listeners_to_decide() {
    let rig = ripped();
    let release = open(&rig)["Tin Weather"];
    let found = album_alone(&decided(&only(&rig), &one()).await);
    let master = Identifier {
        scheme: "discogs:master".to_owned(),
        value: "70020002".to_owned(),
    };
    let shown = || (release, seen(&rig.library, release));
    store(&rig, found.clone());
    assert_eq!(fate(&rig, ""), SETTLED);
    let listed = row(&rig, release);
    assert_eq!(listed.outcome, IdentificationOutcome::Attached);
    let matched = listed.matched.unwrap();
    assert_eq!(matched.edition, None);
    assert_eq!(matched.id().unwrap().value, master.value);

    let choice = rig
        .library
        .accept_match(request(1), shown(), master.clone(), kept);
    let choice = id_in(choice).unwrap();
    let chosen = row(&rig, release);
    assert_eq!(chosen.outcome, IdentificationOutcome::Chosen);
    assert_eq!(chosen.matched, Some(matched.clone()));
    let again = rig
        .library
        .accept_match(request(2), shown(), master.clone(), kept);
    assert!(matches!(again, Err(StoreError::AlreadyChosen)));
    undo(&rig.library, 2, choice).unwrap();

    store(&rig, found.clone());
    let refusal = rig
        .library
        .refuse_match(request(3), shown(), master.clone(), kept);
    let refusal = id_in(refusal).unwrap();
    assert_eq!(only(&rig).refused, [master].into());
    let refused = row(&rig, release);
    assert_eq!(refused.outcome, IdentificationOutcome::Pending);
    assert_eq!(refused.refusals[0].release, matched);
    // It is not listed again from an answer that came before.
    store(&rig, found);
    assert_eq!(row(&rig, release).matched, None);
    undo(&rig.library, 4, refusal).unwrap();
    assert_eq!(only(&rig).refused, [].into());
}

/// The rows of either kind, and a tie, word for word. The ledger's are never
/// written again.
#[tokio::test]
async fn what_is_stored_is_this_json() {
    let rig = ripped();
    let release = open(&rig)["Tin Weather"];
    let two = [
        pressing("1", "g", 1987, &[&FIRST]),
        pressing("2", "h", 1991, &[&FIRST]),
    ];
    // The first has all that there is to tell of one.
    let mut tie = decided(&only(&rig), &known(&two)).await;
    tie.tied[0].summary.country = Some("JP".to_owned());
    tie.tied[0].summary.formats = vec!["CD".to_owned(), "DVD".to_owned()];
    tie.tied[0].summary.link = Some("https://tin.example/1".to_owned());
    store(&rig, tie);
    let told = |edition: &str, album: &str, year: u16| {
        [
            format!(r#""edition":{{"scheme":"musicbrainz:release","value":"{edition}"}}"#),
            format!(r#""album":{{"scheme":"musicbrainz:release-group","value":"{album}"}}"#),
            format!(r#""title":"Tin Weather","artist":"Moss Arcade","year":{year}"#),
        ]
        .join(",")
    };
    let shown = r#""trackCount":3"#;
    let pressed = r#""country":"JP","formats":["CD","DVD"],"link":"https://tin.example/1""#;
    let [first, second] = [told("1", "g", 1987), told("2", "h", 1991)];
    let json = rig.one("SELECT tied_json FROM release_identification");
    let mut stored: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
    for of in &mut stored {
        let basis = of.as_object_mut().unwrap().remove("basis").unwrap();
        assert_eq!(basis["tracks"].as_array().unwrap().len(), 3);
    }
    let legacy = format!("[{{{first},{pressed},{shown}}},{{{second},{shown}}}]");
    assert_eq!(
        stored,
        serde_json::from_str::<Vec<serde_json::Value>>(&legacy).unwrap()
    );
    crate::invent::testing::tamper(
        &rig.library,
        &format!("UPDATE release_identification SET tied_json = '{legacy}'"),
    );
    assert_eq!(row(&rig, release).tied.len(), 2);
    assert_eq!(
        rig.one("SELECT tied_json FROM release_identification"),
        format!("[{{{first},{pressed},{shown}}},{{{second},{shown}}}]")
    );
    refuse(&rig.library, 1, release, "2").unwrap();
    store(&rig, decided(&only(&rig), &one()).await);
    accept(&rig.library, 2, release, "1").unwrap();
    let items = rig.one("SELECT json_group_array(id) FROM source_item");
    let row = rig.one("SELECT id FROM release");
    for (kind, told) in [("match_refusal", second), ("match_choice", first)] {
        assert_eq!(
            rig.one(&format!(
                "SELECT record FROM curation_decision WHERE kind = '{kind}'"
            )),
            format!(r#"{{"items":{items},"releaseId":{row},{told},{shown}}}"#)
        );
    }
}

/// A page has the last ten, and the release's own row the rest, each with the
/// ID to undo it by.
#[tokio::test]
async fn every_refusal_can_be_found_and_undone() {
    let (rig, release) = attached_match().await;
    let mut first = None;
    for number in 0..14 {
        let value = number.to_string();
        let one = pressing(&value, &format!("album {number}"), 1987, &[&FIRST]);
        store_for(&rig, release, decided(&only(&rig), &known(&[one])).await);
        let refusal = refuse(&rig.library, 1 + number, release, &value).unwrap();
        first.get_or_insert(refusal);
    }
    let paged = listed(&rig).remove(0);
    assert_eq!((paged.refusals.len(), paged.more_refusals), (10, 4));
    let alone = row(&rig, release);
    assert_eq!((alone.refusals.len(), alone.more_refusals), (14, 0));
    assert_eq!(alone.refusals[4..], paged.refusals);
    // It is one row all the same, and either shows what a decision rests on.
    assert_eq!(alone.seen, paged.seen);
    assert_eq!(alone.refusals[0].decision_id, first.unwrap().into());
    undo(&rig.library, 20, first.unwrap()).unwrap();
    assert_eq!(row(&rig, release).refusals.len(), 13);
}

/// A page ends before it is too heavy to send, whatever its limit.
#[tokio::test]
async fn page_of_heavy_rows_is_cut_short() {
    let mut rig = Rig::new();
    let song = [FIRST[0]];
    for number in 0..24 {
        let album = format!("Vane {number}");
        files(
            &mut rig,
            &album,
            &song,
            100 + 2 * number,
            &[("TALB", &album)],
        );
    }
    rig.scan();
    let read = rig.library.identifiable().unwrap().unwrap();
    // The most bytes for each of ten releases.
    let many = |id: u32| pressing(&id.to_string(), &id.to_string(), 1987, &[&FIRST]);
    let many: Vec<_> = (0..12).map(many).collect();
    let mut tie = decided(&only_first(), &known(&many)).await;
    for tied in &mut tie.tied {
        tied.summary.title = "\u{1}".repeat(200);
        tied.summary.artist.clone_from(&tied.summary.title);
    }
    let all = read.releases.iter().map(|(id, _)| (*id, tie.clone()));
    let all: BTreeMap<_, _> = all.collect();
    assert_eq!(all.len(), 24);
    assert!(rig.library.store_decisions(read.mark, all.into()).unwrap());
    let page = |before| {
        let params = IdentificationListParams {
            before_release_id: before,
            ..Default::default()
        };
        rig.library.identifications(&params, true).unwrap()
    };
    let first = page(None);
    let weight = serde_json::to_vec(&first).unwrap().len();
    assert!((400_000..600_000).contains(&weight), "{weight}");
    let rest = page(first.next_release_id);
    assert!(rest.identifications.len() > 1);
    assert_eq!(first.identifications.len() + rest.identifications.len(), 24);
    assert_eq!(rest.next_release_id, None);
}

/// The ledger's other answers are not these, on either side.
#[tokio::test]
async fn curation_answers_neither_list_nor_undo_match_decisions() {
    let (rig, release) = attached_match().await;
    let decision = accept(&rig.library, 1, release, "1").unwrap();
    let answers = rig.library.answers(AnswersParams::default()).unwrap();
    assert_eq!(answers.answers, []);
    assert!(matches!(
        rig.library.answer(decision),
        Err(StoreError::NotFound(_))
    ));
    let undone = rig
        .library
        .undo(request(2), vec![decision], |_, _, _| String::new());
    assert!(matches!(undone, Err(StoreError::NotFound(_))));
    // An edit is in the ledger too, and is no match to undo.
    let kind = ritornel_domain::library::Kind::Release;
    let edit = rig
        .library
        .set_metadata_edit(request(3), kind, release, "album", "Copper Hours");
    edit.unwrap();
    let edit =
        rig.one("SELECT hex(public_uuid) FROM curation_decision WHERE kind = 'metadata_edit'");
    let mut bytes = [0; 16];
    for (byte, digits) in bytes.iter_mut().zip(edit.as_bytes().chunks(2)) {
        *byte = u8::from_str_radix(std::str::from_utf8(digits).unwrap(), 16).unwrap();
    }
    assert!(matches!(
        undo(&rig.library, 4, Id::from_bytes(bytes)),
        Err(StoreError::NotFound(_))
    ));
    assert_eq!(listed(&rig)[0].outcome, IdentificationOutcome::Chosen);
}

/// A catalog made again from nothing takes no notice of them, and they hold.
#[test]
fn rebuilt_catalog_keeps_match_decisions() {
    let scratch = crate::testing::Scratch::new();
    let path = crate::testing::scanned_library(scratch.path());
    let open = || {
        let clock = std::sync::Arc::new(crate::testing::FixedClock::at(2_000));
        let entropy = std::sync::Arc::new(crate::OsEntropy);
        LibraryStore::open(&path, crate::testing::HUB, clock, entropy).unwrap()
    };
    let library = open();
    let release = library.identifiable().unwrap().unwrap().releases[0].0;
    choose(&library, 1, release, "1").unwrap();
    let all = IdentificationListParams::default();
    let before = library.identifications(&all, true).unwrap().identifications;
    library.close().unwrap();
    crate::resolver_task_tests::wipe_all_derived_tables(&path);
    let library = open();
    assert!(library.catch_up_catalog_unbounded().unwrap().projected);
    let after = library.identifications(&all, true).unwrap().identifications;
    assert_eq!((after.len(), &after), (1, &before));
    assert_eq!(after[0].outcome, IdentificationOutcome::Chosen);
    library.close().unwrap();
}

/// Chooses or refuses for every `nth` of these releases, in turn, and says how
/// many that are.
pub(super) fn decide_every(library: &LibraryStore, releases: &[Id], nth: usize) -> usize {
    let mut made = 0;
    for (number, release) in releases.iter().step_by(nth).enumerate() {
        let request = || WriteRequest {
            method: "test.decide",
            command: None,
            client: None,
        };
        let shown = (*release, seen(library, *release));
        let done = if number % 2 == 0 {
            library.accept_match(request(), shown, edition("1"), kept)
        } else {
            library.refuse_match(request(), shown, edition("1"), kept)
        };
        done.unwrap();
        made += 1;
    }
    made
}

#[tokio::test]
async fn automatic_summary_omits_pressing_details() {
    let rig = ripped();
    let mut edition = pressing("1", "g", 1987, &[&FIRST]);
    edition.pressing = Pressing::new(["CD".to_owned()], Some("XW".to_owned()), Some(1987));
    let decision = decided(&only(&rig), &known(&[edition])).await;
    assert_eq!(decision.matched.as_ref().unwrap().formats, ["CD"]);
    store(&rig, decision);
    let summary = listed(&rig).remove(0).matched.unwrap();
    assert!(summary.formats.is_empty());
    assert_eq!(summary.country, None);
    assert_eq!(summary.edition.unwrap().value, "1");
}
