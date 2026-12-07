//! A rule's query as `sync_rule.query_json` keeps it: bare IDs and
//! `appearanceIds`, whichever version wrote it.

use ritornel_contract::{
    AlbumRef, ArtistId, Filter, ListKind, Predicate, Query, ReleaseGroupId, ReleaseId, TrackId,
};
use serde_json::json;

use crate::Id;
use crate::sync::SavedQuery;

const ARTIST: &str = "0000000a-0000-0000-0000-00000000000a";
const TRACK: &str = "0000000b-0000-0000-0000-00000000000b";

fn id(text: &str) -> Id {
    text.parse().unwrap()
}

fn read(predicate: serde_json::Value) -> Predicate {
    let json =
        json!({ "list": "songs", "query": { "filter": { "version": 1, "where": predicate } } });
    let saved = SavedQuery::read(&json.to_string()).unwrap();
    saved.query.filter.unwrap().predicate
}

#[test]
fn earlier_by_artist_rule_reads() {
    let predicate = read(json!({ "type": "by_artist", "artistId": ARTIST }));
    assert_eq!(
        predicate,
        Predicate::ByArtist {
            artist_id: id(ARTIST).into()
        }
    );
}

#[test]
fn earlier_tracks_rule_reads_appearance_ids() {
    let predicate = read(json!({ "type": "tracks", "appearanceIds": [TRACK] }));
    assert_eq!(
        predicate,
        Predicate::Tracks {
            track_ids: vec![id(TRACK).into()]
        }
    );
}

#[test]
fn earlier_nested_artists_and_albums_rule_reads() {
    let predicate = read(json!({ "type": "all", "of": [
        { "type": "artists", "artistIds": [ARTIST] },
        { "type": "albums", "albums": [
            { "type": "release_group", "id": ARTIST },
            { "type": "release", "id": TRACK },
        ] },
    ] }));
    let expected = Predicate::All {
        of: vec![
            Predicate::Artists {
                artist_ids: vec![ArtistId::from(id(ARTIST))],
            },
            Predicate::Albums {
                albums: vec![
                    AlbumRef::ReleaseGroup {
                        id: ReleaseGroupId::from(id(ARTIST)),
                    },
                    AlbumRef::Release {
                        id: ReleaseId::from(id(TRACK)),
                    },
                ],
            },
        ],
    };
    assert_eq!(predicate, expected);
}

#[test]
fn new_rule_is_stored_bare() {
    let saved = SavedQuery {
        list: ListKind::Songs,
        query: Query {
            filter: Some(Filter {
                version: 1,
                predicate: Predicate::All {
                    of: vec![
                        Predicate::ByArtist {
                            artist_id: ArtistId::from(id(ARTIST)),
                        },
                        Predicate::Tracks {
                            track_ids: vec![TrackId::from(id(TRACK))],
                        },
                    ],
                },
            }),
            ..Query::default()
        },
    };
    let stored: serde_json::Value = serde_json::from_str(&saved.stored().unwrap()).unwrap();
    assert_eq!(
        stored["query"]["filter"]["where"]["of"],
        json!([
            { "type": "by_artist", "artistId": ARTIST },
            { "type": "tracks", "appearanceIds": [TRACK] },
        ])
    );
    assert_eq!(SavedQuery::read(&stored.to_string()).unwrap(), saved);
}
