//! Artists and albums that are joined by what the lookups found, on a running server.

use super::*;
use crate::dispatch::corrections::tests::{DISC, write_disc_of};
use crate::identifying::tests::{rescan, write_tagged_by};

/// Two albums, each by a spelling of one artist, who has one ID at MusicBrainz.
fn two_spellings() -> Rig {
    let (musicbrainz, discogs) = (FakeMusicBrainz::start(), FakeDiscogs::start());
    let scratch = Scratch::new();
    for (n, artist) in [(1, "Moss Trio"), (2, "The Moss Trio")] {
        let folder = scratch.path().join("music");
        write_tagged_by(&folder, &format!("Album {n}"), &release_id(n), artist);
        let mut release = described(n, &[]);
        let credit = json!([{"name": "The Moss Trio",
            "artist": {"id": release_id(9), "name": "The Moss Trio"}}]);
        release["artist-credit"] = credit.clone();
        release["release-group"]["artist-credit"] = credit;
        release["release-group"]["id"] = json!(release_id(30 + n));
        musicbrainz.release(&release_id(n), &release);
    }
    Rig::over(musicbrainz, discogs, scratch, With::NoToken)
}

fn artists(rig: &Rig) -> Vec<String> {
    let list = rig.call("artists.list", json!({}));
    let rows = list["items"].as_array().unwrap().iter();
    rows.map(|row| row["name"].as_str().unwrap().to_owned())
        .collect()
}

fn apply(rig: &Rig, number: u8, what: Value) -> Value {
    let mut params = what;
    params["commandId"] = json!(CommandId::from(Id::from_bytes([number; 16])));
    let done = rig.call("curation.apply", params);
    assert_eq!(
        (&done["status"], &done["moved"]),
        (&json!("done"), &json!(true))
    );
    done["answers"][0]["decisionId"].clone()
}

#[tokio::test]
async fn artist_of_two_spellings_is_one_once_both_albums_are_matched() {
    let mut rig = two_spellings();
    assert_eq!(artists(&rig), ["Moss Trio", "The Moss Trio"]);
    rig.start();
    until("joined the artists", || artists(&rig).len() == 1).await;
    assert_eq!(artists(&rig), ["The Moss Trio"]);
    let list = rig.call("artists.list", json!({}));
    let id = list["items"][0]["artistId"].clone();
    let page = rig.call("artists.get", json!({ "artistId": id }));
    let alias = &page["alsoTaggedAs"][0];
    assert_eq!(alias["name"], "Moss Trio");

    let both = json!([id, alias["artistId"]]);
    let apart = json!({"type": "keep_apart", "releaseIds": [], "artistIds": both});
    let answer = apply(&rig, 0xd1, apart);
    assert_eq!(artists(&rig).len(), 2);
    // Nothing that runs by itself joins them again, nor does a restart.
    idle(&rig.core).await;
    rig.restart(With::NoToken).await;
    rig.settled(2).await;
    assert_eq!(artists(&rig).len(), 2);
    let refused = json!({"mergeArtistIds": both});
    let request = Frame::Request(Request {
        id: RequestId::Number(1),
        method: "curation.preview".to_owned(),
        params: Some(refused),
    });
    let Some(Frame::Response(response)) = rig.core.dispatch(&rig.session, request) else {
        panic!("a request gets a response");
    };
    assert!(response.outcome.is_err());

    apply(&rig, 0xd2, json!({"type": "undo", "decisionIds": [answer]}));
    assert_eq!(artists(&rig), ["The Moss Trio"]);
    rig.stop().await;
}

/// A crash between the last lookup and the join loses nothing.
#[tokio::test]
async fn artists_are_joined_at_the_next_start_with_nothing_left_to_look_up() {
    let mut rig = two_spellings();
    rig.start();
    until("joined the artists", || artists(&rig).len() == 1).await;
    rig.crash(With::NoLookups).await;
    rig.tamper(
        "DELETE FROM entity_successor WHERE kind = 'artist';
         DELETE FROM library_setting WHERE key = 'identity.reconciled';
         UPDATE artist SET listed = 1, filed_name = lower(display_name);",
    );
    rig.crash(With::NoLookups).await;
    assert_eq!(artists(&rig).len(), 2);
    rig.start();
    until("joined them again", || artists(&rig).len() == 1).await;
    rig.stop().await;
}

/// How long the tracks of two discs are.
const DISCS: [[u32; 3]; 2] = [[75, 120, 90], [900, 1200, 1050]];

/// A service that knows a release of both discs, by the ID of either.
fn two_discs() -> (FakeMusicBrainz, FakeDiscogs) {
    let (musicbrainz, discogs) = (FakeMusicBrainz::start(), FakeDiscogs::start());
    let mut release = described(1, &["release/1".to_owned()]);
    release["title"] = json!("Tin Weather");
    release["release-group"]["title"] = json!("Tin Weather");
    let track = |number: usize, sectors: u32| {
        json!({"position": number, "number": number.to_string(), "title": "A Song",
            "length": sectors * 1000 / 75,
            "recording": {"id": release_id(10 + sectors), "title": "A Song", "relations": []}})
    };
    let by = json!([{"name": "Moss Arcade", "joinphrase": "",
        "artist": {"id": release_id(9), "name": "Moss Arcade"}}]);
    release["artist-credit"] = by.clone();
    release["release-group"]["artist-credit"] = by;
    // The IDs of discs with tracks of these lengths.
    let ids = [DISC, "8KwI3xNg7ORQqKz3Gyhxs4jCEJA-"];
    let media = (1..).zip(DISCS.iter().zip(&ids)).map(|(at, (of, id))| {
        let tracks = (1..)
            .zip(of)
            .map(|(number, sectors)| track(number, *sectors));
        json!({"position": at, "format": "CD", "track-count": 3, "discs": [{"id": id}],
            "tracks": tracks.collect::<Vec<_>>()})
    });
    release["media"] = media.collect();
    musicbrainz.release(&release_id(1), &release);
    for id in ids {
        let reply = json!({"id": id, "releases": [release]});
        musicbrainz.reply(id, 200, &reply.to_string());
    }
    (musicbrainz, discogs)
}

/// What is suggested stays so where a listener has all of it left to them, and then
/// nothing more is asked about it.
#[tokio::test]
async fn disc_is_asked_no_more_about_under_a_policy_that_only_asks() {
    let (musicbrainz, discogs) = two_discs();
    let scratch = Scratch::new();
    let folder = scratch.path().join("music/Tin Weather");
    write_disc_of(&folder.join("One"), "Tin Weather", "", DISCS[0]);
    write_disc_of(
        &folder.join("Two"),
        "Tin Weather (Bonus Disc)",
        "",
        DISCS[1],
    );
    let mut rig = Rig::over(musicbrainz, discogs, scratch, With::Asking);
    rig.start();
    let decided = |rig: &Rig| {
        let read = |library: &LibraryStore| library.identifiable().unwrap();
        let read = rig.core.with_library(|_, library| read(library));
        let decided = read.flatten().map(|read| read.decisions.into_values());
        decided.map_or(0, |all| all.filter(|of| of.is_held_as_part()).count())
    };
    until("suggested both", || decided(&rig) == 2).await;
    idle(&rig.core).await;
    let mut asked: Vec<_> = rig
        .musicbrainz
        .seen()
        .into_iter()
        .map(|of| of.path)
        .collect();
    asked.retain(|path| path.contains("/release/"));
    assert_eq!(asked, Vec::<String>::new());
    assert_eq!(
        rig.call("albums.list", json!({}))["items"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    rig.stop().await;
}

/// A rip of a disc, whose release has another. It is left to the listener, but what the
/// release has on each is asked for, and once the other disc is there the two are one.
#[tokio::test]
async fn discs_that_are_only_suggested_are_put_together_once_both_are_there() {
    let (musicbrainz, discogs) = two_discs();
    let scratch = Scratch::new();
    let folder = scratch.path().join("music/Tin Weather");
    write_disc_of(&folder.join("One"), "Tin Weather", "", DISCS[0]);
    let mut rig = Rig::over(musicbrainz, discogs, scratch, With::Token);
    rig.start();
    let fetched = |rig: &Rig| {
        let parts = rig.read().parts;
        let of = subject_of("musicbrainz:release", release_id(1));
        let said = rig
            .core
            .with_library(|_, library| library.credit_document(&of));
        !parts.is_empty() && said.unwrap().unwrap().is_some()
    };
    until("asked what the release has", || fetched(&rig)).await;
    idle(&rig.core).await;
    // It is no match for all that, so nothing is credited by it or looked for from it.
    assert_eq!(rig.read().albums.len(), 0);
    assert_eq!(rig.asked_discogs(), Vec::<String>::new());
    let pages = |rig: &Rig| {
        let list = rig.call("albums.list", json!({}));
        let tiles = list["items"].as_array().unwrap().clone().into_iter();
        let page = |tile: Value| rig.call("albums.get", json!({ "ref": tile["ref"] }));
        tiles.map(page).collect::<Vec<_>>()
    };
    assert_eq!(pages(&rig).len(), 1);

    write_disc_of(
        &folder.join("Two"),
        "Tin Weather (Bonus Disc)",
        "",
        DISCS[1],
    );
    rescan(&rig.core, |method, params| rig.call(method, params)).await;
    until("one album of two discs", || {
        let pages = pages(&rig);
        pages.len() == 1 && pages[0]["discs"].as_array().is_some_and(|of| of.len() == 2)
    })
    .await;
    // The two are the whole release, which is a match like any other.
    rig.settled(1).await;
    assert!(rig.read().parts.is_empty());
    rig.stop().await;
}

/// Neither a release and an artist, nor one of either, nor none is two of a kind.
#[tokio::test]
async fn answers_about_two_things_name_two_of_a_kind() {
    let rig = two_spellings();
    let list = rig.call("artists.list", json!({}));
    let artist = &list["items"][0]["artistId"];
    let tile = &rig.call("albums.list", json!({}))["items"][0]["ref"];
    let release = &rig.call("albums.get", json!({ "ref": tile }))["releaseId"];
    for ids in [
        json!({}),
        json!({"artistIds": [artist]}),
        json!({"artistIds": [artist, artist]}),
        json!({"artistIds": [artist], "releaseIds": [release]}),
    ] {
        for kind in ["keep_apart", "merge"] {
            let mut params = ids.clone();
            params["type"] = json!(kind);
            params["commandId"] = json!(CommandId::from(Id::from_bytes([0xd3; 16])));
            let request = Frame::Request(Request {
                id: RequestId::Number(1),
                method: "curation.apply".to_owned(),
                params: Some(params),
            });
            let Some(Frame::Response(response)) = rig.core.dispatch(&rig.session, request) else {
                panic!("a request gets a response");
            };
            let refused = response.outcome.unwrap_err();
            assert_eq!(
                refused.known_kind(),
                ritornel_contract::ErrorCode::Invalid,
                "{kind} {ids}"
            );
        }
    }
}
