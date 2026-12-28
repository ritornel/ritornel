//! Artists and albums that are joined by what the lookups found, on a running server.

use super::*;
use crate::identifying::tests::write_tagged_by;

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
    let apart = json!({"type": "keep_apart", "artistIds": both});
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
         UPDATE artist SET listed = 1, filed_name = lower(display_name);",
    );
    rig.crash(With::NoLookups).await;
    assert_eq!(artists(&rig).len(), 2);
    rig.start();
    until("joined them again", || artists(&rig).len() == 1).await;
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
