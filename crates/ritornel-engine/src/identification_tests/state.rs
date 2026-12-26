//! How each release stands with its match: that a row, a filtered list and the
//! counts say the same of it.

use ritornel_contract::{
    AlbumLocateTarget, AlbumsLocateParams, FILTER_VERSION, Filter, Identification,
    IdentificationListParams, IdentificationOutcome, ListParams, MatchState, Predicate, SortKey,
};

use super::by_hand::{choose, refuse};
use super::*;
use crate::identification::PendingEvidence;

const STATES: [MatchState; 4] = [
    MatchState::Matched,
    MatchState::Review,
    MatchState::Looking,
    MatchState::Unmatched,
];

fn in_state(state: MatchState) -> ListParams {
    ListParams {
        filter: Some(Filter {
            version: FILTER_VERSION,
            predicate: Predicate::Match { state },
        }),
        sort: Some(SortKey::Title),
        ..ListParams::default()
    }
}

/// The titles of the albums that a list has for each state.
fn listed(rig: &Rig, lookups: bool) -> [Vec<String>; 4] {
    STATES.map(|state| {
        let page = rig.library.list_albums(&in_state(state), lookups).unwrap();
        assert_eq!(page.total as usize, page.items.len());
        page.items
            .into_iter()
            .filter_map(|tile| tile.title)
            .collect()
    })
}

/// The same by the row of each release.
fn by_row(rig: &Rig, lookups: bool) -> [Vec<String>; 4] {
    let releases = releases(rig);
    let state_of = |release: &Id| {
        let params = IdentificationListParams {
            release_id: Some((*release).into()),
            ..Default::default()
        };
        let list = rig.library.identifications(&params, lookups).unwrap();
        list.identifications[0].state.clone().unwrap()
    };
    STATES.map(|state| {
        let all = releases.iter().filter(|(_, id)| state_of(id) == state);
        all.map(|(title, _)| title.clone()).collect()
    })
}

/// Every release, by its title.
fn releases(rig: &Rig) -> BTreeMap<String, Id> {
    let read = rig.library.read(|connection| {
        let mut all = connection.prepare("SELECT display_title, public_uuid FROM release")?;
        let all = all.query_map([], |row| Ok((row.get(0)?, Id::from_bytes(row.get(1)?))))?;
        Ok(all.collect::<Result<BTreeMap<_, _>, _>>()?)
    });
    read.unwrap()
}

/// Albums of three files, in the order of their titles.
fn albums(titles: &[&str]) -> Rig {
    let mut rig = Rig::new();
    for (seed, title) in (1..).zip(titles) {
        files(&mut rig, title, &FIRST, seed * 10, &[("TALB", title)]);
    }
    rig.scan();
    rig
}

/// Stores a decision like this one about the release of this title.
async fn decide(rig: &Rig, title: &str, fake: &Fake, policy: &Policy) {
    let read = rig.library.identifiable().unwrap().unwrap();
    let id = releases(rig)[title];
    let (_, evidence) = read.releases.iter().find(|(of, _)| *of == id).unwrap();
    // As it was before anything was refused.
    let mut ripped = evidence.clone();
    ripped.refused.clear();
    let made_of = ripped.hashes().unwrap();
    ripped.discs = vec![disc(&FIRST, 0)];
    ripped.album.names = vec!["Tin Weather".to_owned()];
    let mut decision = decided_by(policy, &ripped, fake).await;
    decision.evidence = made_of;
    let all = BTreeMap::from([(id, decision)]).into();
    assert!(rig.library.store_decisions(read.mark, all).unwrap());
}

fn texts(of: [&[&str]; 4]) -> [Vec<String>; 4] {
    of.map(|titles| titles.iter().map(|title| (*title).to_owned()).collect())
}

/// One album of each outcome, one that was refused, one that misses a file and
/// one that was never looked at.
async fn one_of_each() -> Rig {
    let titles = [
        "Attached",
        "Chosen",
        "Gone",
        "Nothing",
        "Refused",
        "Suggested",
        "Tied",
        "Waiting",
    ];
    let mut rig = albums(&titles);
    let one = pressing("1", "g", 1987, &[&FIRST]);
    let two = [one.clone(), pressing("2", "h", 1987, &[&FIRST])];
    let one = std::slice::from_ref(&one);
    let (attach, ask) = (attaching(""), attaching("disc_id.outcome = \"ask\""));
    for (title, fake, policy) in [
        ("Attached", known(one), &attach),
        ("Nothing", Fake::default(), &attach),
        ("Refused", known(one), &attach),
        ("Suggested", known(one), &ask),
        ("Tied", known(&two), &attach),
    ] {
        decide(&rig, title, &fake, policy).await;
    }
    let ids = releases(&rig);
    choose(&rig.library, 1, ids["Chosen"], "7").unwrap();
    refuse(&rig.library, 2, ids["Refused"], "1").unwrap();
    // What was found before is still stored, as until the next check.
    decide(&rig, "Refused", &known(one), &attach).await;
    std::fs::remove_file(rig.root().join("Gone/03 Relay.aiff")).unwrap();
    rig.scan();
    rig
}

#[tokio::test]
async fn row_and_list_say_the_same() {
    let rig = one_of_each().await;
    let matched: &[&str] = &["Attached", "Chosen"];
    let review: &[&str] = &["Suggested", "Tied"];
    let on = texts([
        matched,
        review,
        &["Refused", "Waiting"],
        &["Gone", "Nothing"],
    ]);
    let off = texts([
        matched,
        review,
        &[],
        &["Gone", "Nothing", "Refused", "Waiting"],
    ]);
    for (lookups, expected) in [(true, on), (false, off)] {
        assert_eq!(listed(&rig, lookups), expected, "{lookups}");
        assert_eq!(by_row(&rig, lookups), expected, "{lookups}");
    }
}

/// After a check, those that the hub is looking for are all that it has left of
/// the undecided.
#[tokio::test]
async fn undecided_that_are_outstanding_are_looked_for() {
    let rig = one_of_each().await;
    let policy = attaching("");
    let found = checked(&rig, &policy, READER);
    let read = rig.library.identifiable().unwrap().unwrap();
    let settled = rig
        .library
        .settle_decisions(read.mark, found.demoted, found.withdrawn);
    assert!(settled.unwrap());
    let versions = Versions {
        policy: policy.recorded_version(),
        reader: READER.to_owned(),
    };
    let undecided: std::collections::BTreeSet<Id> = {
        let decided = rig.library.identifiable().unwrap().unwrap().decisions;
        let pending = found.pending.iter().map(|(id, _)| *id);
        pending.filter(|id| !decided.contains_key(id)).collect()
    };
    let pending = found.pending.into_iter();
    let pending: PendingEvidence = pending
        .filter(|(id, _)| undecided.contains(id))
        .map(|(id, evidence)| (id, evidence.hashes().unwrap()))
        .collect();
    let counts = rig
        .library
        .identification_counts(Some((&pending, &versions)));
    let counts = counts.unwrap();
    let [_, _, looking, unmatched] = listed(&rig, true);
    assert_eq!(counts.outstanding, Some(looking.len() as u32));
    // The one without all its files is undecided too, and is not looked up.
    assert_eq!(counts.undecided, looking.len() as u32 + 1);
    assert!(unmatched.contains(&"Gone".to_owned()));
}

/// A tile is of each state that any release of its group is in.
#[tokio::test]
async fn tile_goes_by_any_of_its_releases() {
    let mut rig = Rig::new();
    let group = "MusicBrainz Release Group Id\0c9fdb94c-4975-4ed6-a96f-ef6d80bb7738";
    for (seed, title) in [(10, "Tin Weather"), (40, "Tin Weather (Deluxe)")] {
        let id = format!(
            "MusicBrainz Album Id\0{:08}-0000-4000-8000-000000000001",
            seed
        );
        let tags = [("TALB", title), ("TXXX", group), ("TXXX", &*id)];
        files(&mut rig, title, &FIRST, seed, &tags);
    }
    rig.scan();
    let tiles = rig
        .library
        .list_albums(&ListParams::default(), true)
        .unwrap();
    assert_eq!((tiles.total, releases(&rig).len()), (1, 2));
    choose(&rig.library, 1, releases(&rig)["Tin Weather (Deluxe)"], "7").unwrap();
    let [matched, review, looking, unmatched] = listed(&rig, true).map(|of| of.len());
    assert_eq!((matched, review, looking, unmatched), (1, 0, 1, 0));
}

/// Two releases of one album, of which the tile shows the one with more
/// tracks by itself, given first.
fn album_of_two() -> (Rig, [Id; 2]) {
    let mut rig = Rig::new();
    let group = "MusicBrainz Release Group Id\x000c9fdb94c-4975-4ed6-a96f-ef6d80bb7738";
    let titles = ["Tin Weather (Deluxe)", "Tin Weather"];
    for ((seed, title), year) in [40, 10].into_iter().zip(titles).zip(["2007", "1987"]) {
        let id = format!("MusicBrainz Album Id\0{seed:08}-0000-4000-8000-000000000001");
        let tags = [
            ("TALB", title),
            ("TXXX", group),
            ("TXXX", &*id),
            ("TDRC", year),
        ];
        files(
            &mut rig,
            title,
            &FIRST[..(seed / 10).min(3) as usize],
            seed,
            &tags,
        );
    }
    rig.scan();
    let of = releases(&rig);
    let ids = titles.map(|title| of[title]);
    (rig, ids)
}

/// The release that the only tile of a list shows, and its title and tracks.
fn tile(rig: &Rig, params: &ListParams) -> Option<(Id, String, u64)> {
    let page = rig.library.list_albums(params, false).unwrap();
    assert!(page.items.len() < 2);
    let tile = page.items.into_iter().next()?;
    assert!(matches!(
        tile.album,
        ritornel_contract::AlbumRef::ReleaseGroup { .. }
    ));
    Some((tile.shown_release_id?.into(), tile.title?, tile.track_count))
}

/// A tile stands for its group, and shows the release that is in the state asked
/// for.
#[tokio::test]
async fn tile_shows_a_release_in_the_state() {
    let (rig, [whole, short]) = album_of_two();
    let shown = |of: Id| {
        Some(if of == whole {
            (whole, "Tin Weather (Deluxe)".to_owned(), 3)
        } else {
            (short, "Tin Weather".to_owned(), 1)
        })
    };
    let any = ListParams::default();
    let [matched, unmatched] = [MatchState::Matched, MatchState::Unmatched].map(in_state);
    // Both are in one state, so the tile is as it is by itself.
    assert_eq!(tile(&rig, &any), shown(whole));
    assert_eq!(tile(&rig, &unmatched), shown(whole));
    assert_eq!(tile(&rig, &matched), None);
    choose(&rig.library, 1, short, "7").unwrap();
    assert_eq!(tile(&rig, &any), shown(whole));
    assert_eq!(tile(&rig, &matched), shown(short));
    assert_eq!(tile(&rig, &unmatched), shown(whole));
    choose(&rig.library, 2, whole, "8").unwrap();
    assert_eq!(tile(&rig, &matched), shown(whole));
    assert_eq!(tile(&rig, &unmatched), None);
}

/// Every page of the list of one outcome, by the titles of its releases.
fn pages(rig: &Rig, outcome: Option<&str>, limit: u32) -> Vec<Vec<Identification>> {
    let mut params = IdentificationListParams {
        outcome: outcome.map(IdentificationOutcome::parse),
        limit: Some(limit),
        ..Default::default()
    };
    let mut pages = Vec::new();
    loop {
        let list = rig.library.identifications(&params, true).unwrap();
        pages.push(list.identifications);
        params.before_release_id = list.next_release_id;
        if params.before_release_id.is_none() {
            return pages;
        }
    }
}

fn title(of: &Identification) -> &str {
    of.release.as_ref().unwrap().title.as_deref().unwrap()
}

/// Who asks for the undecided is given them all, in pages, and who does not is
/// given what was decided.
#[tokio::test]
async fn undecided_are_listed_as_pending() {
    let rig = one_of_each().await;
    let expected = ["Waiting", "Refused", "Gone"];
    for limit in [1, 2, 50] {
        let pages = pages(&rig, Some("pending"), limit);
        assert!(pages.iter().all(|page| page.len() <= limit as usize));
        let all: Vec<_> = pages.into_iter().flatten().collect();
        assert_eq!(all.iter().map(title).collect::<Vec<_>>(), expected);
        let states = all.iter().map(|of| of.state.clone().unwrap());
        assert_eq!(
            states.collect::<Vec<_>>(),
            [
                MatchState::Looking,
                MatchState::Looking,
                MatchState::Unmatched
            ]
        );
        for of in &all {
            assert_eq!(of.outcome, IdentificationOutcome::Pending);
            assert_eq!((&of.matched, &of.tied[..]), (&None, &[][..]));
            // It is the row that the release has by its ID.
            let alone = IdentificationListParams {
                release_id: Some(of.release_id),
                ..Default::default()
            };
            let alone = rig.library.identifications(&alone, true).unwrap();
            assert_eq!(&alone.identifications[..], std::slice::from_ref(of));
        }
        assert_eq!(all[0].decided_at_ms, 0);
        assert_eq!(all[2].release.as_ref().unwrap().missing_track_count, 1);
    }
    // They are those that the counts have as undecided.
    let counts = rig.library.identification_counts(None).unwrap();
    assert_eq!(counts.undecided, 3);
    let others = pages(&rig, None, 50).concat();
    let others: Vec<_> = others.iter().map(title).collect();
    let decided = [
        "Tied",
        "Suggested",
        "Refused",
        "Nothing",
        "Chosen",
        "Attached",
    ];
    assert_eq!(others, decided);
}

/// The order, the place of an album and the other conditions are as in any list.
#[tokio::test]
async fn filter_narrows_as_any_other() {
    let rig = one_of_each().await;
    let nested = |state| {
        let mut params = in_state(state);
        let filter = params.filter.as_mut().unwrap();
        filter.predicate = Predicate::All {
            of: vec![
                filter.predicate.clone(),
                Predicate::AddedWithin { days: 30 },
            ],
        };
        params
    };
    let page = rig.library.list_albums(&nested(MatchState::Review), true);
    assert_eq!(page.unwrap().total, 2);
    let review = rig.library.list_albums(&in_state(MatchState::Review), true);
    let target = AlbumLocateTarget::Album {
        album: review.unwrap().items[1].album,
    };
    let locate = |state| {
        let params = AlbumsLocateParams {
            filter: in_state(state).filter,
            sort: Some(SortKey::Title),
            text: None,
            as_of_at_ms: None,
            target: target.clone(),
        };
        rig.library.locate_album(&params, true).unwrap().index
    };
    assert_eq!(locate(MatchState::Review), Some(1));
    assert_eq!(locate(MatchState::Matched), None);
    // No list of anything else takes it.
    rig.library
        .list_tracks(&in_state(MatchState::Matched))
        .unwrap_err();
}

/// A tile shows one release, which cannot be in two states.
#[tokio::test]
async fn filter_takes_one_state() {
    let (rig, [whole, _]) = album_of_two();
    choose(&rig.library, 1, whole, "8").unwrap();
    let state = |state| Predicate::Match { state };
    let (matched, unmatched) = (state(MatchState::Matched), state(MatchState::Unmatched));
    let inner = Predicate::All {
        of: vec![unmatched.clone()],
    };
    for of in [
        [matched.clone(), unmatched.clone()],
        [unmatched, matched.clone()],
        [matched.clone(), matched.clone()],
        [matched, inner],
    ] {
        let mut params = in_state(MatchState::Matched);
        params.filter.as_mut().unwrap().predicate = Predicate::All { of: of.to_vec() };
        let refused = rig.library.list_albums(&params, false).unwrap_err();
        assert!(
            refused.to_string().contains("a list has one match state"),
            "{refused}"
        );
    }
}

/// A match is none of the history, so its list can be read while that is made
/// again.
#[tokio::test]
async fn list_waits_for_no_rebuild_of_the_history() {
    let rig = one_of_each().await;
    crate::invent::testing::tamper(
        &rig.library,
        "UPDATE library_meta SET history_rebuild_pending = 1",
    );
    assert_eq!(listed(&rig, true)[0], ["Attached", "Chosen"]);
    let plays = ListParams {
        sort: Some(SortKey::Plays),
        ..in_state(MatchState::Matched)
    };
    rig.library.list_albums(&plays, true).unwrap_err();
}
