//! How each release stands with its match: that a row, a filtered list and the
//! counts say the same of it.

use ritornel_contract::{
    AlbumLocateTarget, AlbumsLocateParams, FILTER_VERSION, Filter, IdentificationListParams,
    ListParams, MatchState, Predicate, SortKey,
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
