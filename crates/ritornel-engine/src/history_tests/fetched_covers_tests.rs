//! That every read for display has a downloaded cover where it has the album's own,
//! and no read for a device does.

use ritornel_contract::{
    HeardListParams, HistoryPlaysParams, HistoryScope, HistorySearchParams, HistorySessionsParams,
    HistorySpanParams, HistorySubject, IdentificationListParams, ListParams, SpanGranularity,
    SpanLayers,
};
use ritornel_playback::Catalog as _;

use super::history_reads_tests::{TODAY, scrobble, set_zone};
use super::import_store_tests::batch;
use super::search_invalidation_tests::listen_record;
use crate::invent::testing::{Library, NOW, library_drawing, tamper};
use crate::{Id, Observations};

/// Each answer that has covers, by its name.
fn shown(library: &Library, listener: Id) -> Vec<(&'static str, String)> {
    let (store, history) = (&library.store, library.store.history());
    let list = ListParams::default();
    let tracks = store.list_tracks(&list).unwrap();
    let queued: Vec<Id> = tracks.items.iter().map(|of| of.track_id.into()).collect();
    let playing: Vec<_> = queued
        .iter()
        .map(|track| ritornel_playback::track_art(store, *track).unwrap())
        .collect();
    let albums = store.list_albums(&list, false).unwrap();
    let title = albums.items[0].title.clone().unwrap();
    let song = tracks.items[0].title.clone().unwrap();
    let release = store.track(queued[0]).unwrap().unwrap().release.unwrap();
    let identified = IdentificationListParams {
        release_id: Some(release.into()),
        ..IdentificationListParams::default()
    };
    let heard = HeardListParams::default;
    let artists = history.heard_artists(listener, heard(), TODAY).unwrap();
    let of_one = |subject: &Option<HistorySubject>| {
        Some(HistoryScope {
            subject: subject.clone(),
            ..HistoryScope::default()
        })
    };
    let records = history.heard_albums(listener, heard(), TODAY).unwrap();
    let unplayed = HistorySubject::song_recording(last_song(library).into());
    let about = |of: &HistorySubject| HistorySpanParams {
        scope: of_one(&Some(of.clone())),
        by: SpanGranularity::Month,
        top: None,
        layers: None,
    };
    let span = |layers, of| HistorySpanParams {
        scope: of_one(of),
        by: SpanGranularity::Month,
        top: None,
        layers: Some(layers),
    };
    let search = |query: &str| HistorySearchParams {
        query: query.to_owned(),
        scope: None,
        limit: None,
    };
    let of_artist = span(SpanLayers::Albums, &artists.artists[0].subject);
    let of_album = span(SpanLayers::Songs, &records.albums[0].subject);
    macro_rules! answers {
        ($($name:literal: $answer:expr,)*) => {
            vec![$(($name, format!("{:?}", $answer.unwrap()))),*]
        };
    }
    answers! {
        "albums": store.list_albums(&list, false),
        "artists": store.list_artists(&list),
        "search for an album": store.search(&title, 5),
        "search for a song": store.search(&song, 5),
        "identifications": store.identifications(&identified, true),
        "queue": store.tracks(&queued),
        "release to play": store.release_tracks(release),
        "playing": Ok::<_, ()>(playing),
        "heard artists": history.heard_artists(listener, heard(), TODAY),
        "heard albums": history.heard_albums(listener, heard(), TODAY),
        "heard songs": history.heard_songs(listener, heard(), TODAY),
        "span of albums": history.history_span(listener, of_artist, TODAY),
        "span of songs": history.history_span(listener, of_album, TODAY),
        "song without a play": history.history_span(listener, about(&unplayed), TODAY),
        "recent plays": history.recent_plays(listener, 2, None),
        "plays": history.history_plays(listener, HistoryPlaysParams::default(), TODAY),
        "sessions": history.history_sessions(listener, HistorySessionsParams::default(), TODAY),
        "history of an album": history.history_search(listener, search(&title), TODAY),
        "history of a song": history.history_search(listener, search(&song), TODAY),
    }
}

/// The recording of the last song, which [`played`] leaves out.
fn last_song(library: &Library) -> Id {
    let recording = library.store.read(|db| {
        let last = "SELECT r.public_uuid FROM track t JOIN recording r ON r.id = t.recording_id
                    ORDER BY t.id DESC LIMIT 1";
        Ok(db.query_row(last, [], |row| row.get("public_uuid"))?)
    });
    Id::from_bytes(recording.unwrap())
}

/// An invented library with a play of each song but the last, at a service that
/// names its album, or another one, or none. And two listens here: of a song whose
/// album is not known in the history, and of one that is bound to nothing.
fn played() -> (Library, Id) {
    let library = library_drawing(6);
    // No cover is small, unless a test says so.
    tamper(&library.store, "UPDATE image SET width = 640, height = 640");
    let history = library.store.history();
    let listener = history.default_listener().unwrap().unwrap();
    set_zone(&library.store, listener, "UTC");
    let account = history
        .ensure_service_account("lastfm", "tester", None)
        .unwrap();
    let songs: Vec<(String, String, String)> = library
        .store
        .read(|db| {
            let mut songs = db.prepare(
                "SELECT ac.display_text, r.display_title AS album, t.display_title AS title
                 FROM track t JOIN release r ON r.id = t.release_id
                 JOIN artist_credit ac ON ac.id = r.display_artist_credit_id ORDER BY t.id",
            )?;
            let songs = songs.query_map([], |row| {
                Ok((
                    row.get("display_text")?,
                    row.get("album")?,
                    row.get("title")?,
                ))
            })?;
            Ok(songs.collect::<Result<_, _>>()?)
        })
        .unwrap();
    let from = NOW - 40 * 86_400_000;
    let records = (0_i64..)
        .zip(&songs[..songs.len() - 1])
        .map(|(at, (artist, album, title))| {
            let album =
                [Some(album.as_str()), Some("Lost Tape"), None][usize::try_from(at % 3).unwrap()];
            scrobble(from + at * 300_000, artist, album, title, at.unsigned_abs())
        });
    history
        .ingest(Observations::Imports {
            account,
            batch: &batch(records.collect(), from, NOW),
            full: false,
        })
        .unwrap();
    let tracks = library.store.list_tracks(&ListParams::default()).unwrap();
    // Every play of the first song is of no known album.
    let of_the_song = "recording_id = (SELECT recording_id FROM play_event ORDER BY id DESC)";
    let of_the_last = "id = (SELECT max(id) FROM play_event)";
    for (key, unbound, plays) in [
        (0x71_u8, "heard_album_id = NULL", of_the_song),
        (
            0x72,
            "heard_album_id = NULL, track_id = NULL, recording_id = NULL",
            of_the_last,
        ),
    ] {
        let track = tracks.items[0].track_id.into();
        let at = NOW - 1_000_000 * (0x80 - i64::from(key));
        let (listen, stamps) = listen_record(
            &library.store,
            key,
            listener,
            track,
            at,
            150_000,
            Some("UTC"),
        );
        history.ingest_listen(&listen, stamps, None).unwrap();
        tamper(
            &library.store,
            &format!("UPDATE play_event SET {unbound} WHERE {plays}"),
        );
    }
    (library, listener)
}

/// Each answer as text, without the library's revision.
fn answers(library: &Library, listener: Id) -> Vec<(&'static str, String)> {
    let without_revision = |answer: String| -> String {
        let mut parts = answer.split("library_revision: ");
        let first = parts.next().unwrap_or_default().to_owned();
        parts.fold(first, |all, part| {
            all + part.trim_start_matches(|c: char| c.is_ascii_digit())
        })
    };
    let shown = shown(library, listener).into_iter();
    shown
        .map(|(name, answer)| (name, without_revision(answer)))
        .collect()
}

/// Has this picture show for every release with art of its own.
fn fetch(library: &Library, picture: &str) {
    let fetched = format!(
        "DELETE FROM artwork_display;
         INSERT INTO artwork_display
           (subject_kind, subject_key, entity_id, image_id, source, reference, edition_unsure,
            shown_at_ms, rev)
         SELECT 'album_cover', lower(hex(public_uuid)), id, {picture}, 'invented', 'a', 0, 1, 1
         FROM release WHERE display_image_id IS NOT NULL"
    );
    tamper(&library.store, &fetched);
}

/// The same pictures, as own art and then as downloaded covers: a read that takes
/// only one of the two answers otherwise.
#[test]
fn every_read_for_display_takes_a_fetched_cover() {
    let (library, listener) = played();
    let own = answers(&library, listener);
    // Own art goes before another picture.
    fetch(&library, "(SELECT max(id) FROM image)");
    assert_eq!(answers(&library, listener), own);
    fetch(&library, "display_image_id");
    tamper(&library.store, "UPDATE release SET display_image_id = NULL");
    assert_eq!(answers(&library, listener), own);
    // And each of them has a cover in it.
    tamper(&library.store, "DELETE FROM artwork_display");
    for ((name, own), (_, without)) in own.iter().zip(answers(&library, listener)) {
        assert_ne!(*own, without, "{name}");
    }
}

/// Gives every release with art of its own this small cover in its place.
fn has_small_art(library: &Library) {
    tamper(
        &library.store,
        "INSERT INTO image
           (public_uuid, content_hash, mime_type, width, height, size_bytes, dominant_color, rev)
         VALUES (zeroblob(16), zeroblob(32), 'image/png', 200, 200, 1, 300, 1);
         UPDATE release SET display_image_id =
           (SELECT id FROM image WHERE content_hash = zeroblob(32))
         WHERE display_image_id IS NOT NULL",
    );
}

/// A small cover gives way to a downloaded one, unless a listener chose it.
#[test]
fn every_read_for_display_takes_a_fetched_cover_over_small_art() {
    let (library, listener) = played();
    let large = answers(&library, listener);
    fetch(&library, "display_image_id");
    has_small_art(&library);
    assert_eq!(answers(&library, listener), large);
    tamper(
        &library.store,
        "UPDATE artwork_display
         SET override_own = 1, source = 'own', reference = 'own',
             image_id = (SELECT id FROM image WHERE content_hash = zeroblob(32))",
    );
    let chosen = answers(&library, listener);
    tamper(&library.store, "DELETE FROM artwork_display");
    let small = answers(&library, listener);
    assert_eq!(chosen, small);
    for ((name, large), (_, small)) in large.iter().zip(&small) {
        assert_ne!(large, small, "{name}");
    }
}

/// A listener's pick shows over another picture of the album's own, and where they
/// want none, none does.
#[test]
fn every_read_for_display_takes_an_override() {
    let (library, listener) = played();
    let own = answers(&library, listener);
    fetch(&library, "display_image_id");
    tamper(
        &library.store,
        "UPDATE artwork_display SET override_own = 1;
         UPDATE release SET display_image_id = (SELECT max(id) FROM image)
         WHERE display_image_id IS NOT NULL;",
    );
    assert_eq!(answers(&library, listener), own);
    tamper(
        &library.store,
        "UPDATE artwork_display SET image_id = NULL, source = NULL, reference = NULL",
    );
    let suppressed = answers(&library, listener);
    tamper(
        &library.store,
        "DELETE FROM artwork_display; UPDATE release SET display_image_id = NULL;",
    );
    assert_eq!(suppressed, answers(&library, listener));
}

/// The answers that have a portrait of an artist.
const WITH_PORTRAITS: [&str; 2] = ["artists", "heard artists"];

fn has_portrait(answer: &str) -> bool {
    answer.contains("portrait: true") || answer.contains("portrait: Some(true)")
}

fn portraits(library: &Library, listener: Id) -> Vec<(&'static str, String)> {
    let mut answers = answers(library, listener);
    answers.retain(|(name, _)| WITH_PORTRAITS.contains(name));
    answers
}

/// The same of an artist: a portrait of the picture folder, one that was downloaded,
/// and what a listener chose, which may be none and then gives way to no cover.
#[test]
fn every_read_for_display_takes_a_fetched_portrait() {
    let (library, listener) = played();
    let covers = portraits(&library, listener);
    let picture = "(SELECT max(id) FROM image)";
    let fetched = |change: &str| {
        let row = format!(
            "DELETE FROM artwork_display;
             INSERT INTO artwork_display
               (subject_kind, subject_key, entity_id, image_id, source, reference,
                edition_unsure, shown_at_ms, rev)
             SELECT 'artist_portrait', lower(hex(public_uuid)), id, {picture}, 'invented', 'a',
                    0, 1, 1
             FROM artist;
             {change}"
        );
        tamper(&library.store, &row);
    };
    fetched("");
    let downloaded = portraits(&library, listener);
    for ((name, cover), (_, portrait)) in covers.iter().zip(&downloaded) {
        assert_ne!(cover, portrait, "{name}");
        assert!(has_portrait(portrait), "{name}");
    }
    // The folder's goes before one that was downloaded, and not before a pick.
    tamper(
        &library.store,
        "INSERT INTO source (public_uuid, kind, name, server_id, created_at_ms, rev, role)
         SELECT randomblob(16), 'images', 'pictures', max(id), 1, 1, 'images' FROM server;
         INSERT INTO artist_image (artist_id, kind, image_id, folder_id, path, matched_by, rev)
         SELECT id, 'portrait', (SELECT min(id) FROM image),
                (SELECT id FROM source WHERE role = 'images'), 'a.png', 'name', 1
         FROM artist",
    );
    let of_folder = portraits(&library, listener);
    assert_ne!(of_folder, downloaded);
    fetched("UPDATE artwork_display SET override_own = 1");
    assert_eq!(portraits(&library, listener), downloaded);
    fetched(
        "UPDATE artwork_display
         SET override_own = 1, image_id = NULL, source = NULL, reference = NULL",
    );
    for (name, none) in portraits(&library, listener) {
        assert!(!has_portrait(&none), "{name}");
        assert!(none.contains("image_id: None"), "{name}");
    }
    tamper(&library.store, "DELETE FROM artwork_display");
    assert_eq!(portraits(&library, listener), of_folder);
    // A row that redirects to the artist has it, and not they themselves.
    tamper(
        &library.store,
        "INSERT INTO entity (id, kind, public_uuid, rev)
         SELECT 900000 + id, 'artist', randomblob(16), 1 FROM artist;
         INSERT INTO artist (id, public_uuid, display_name, rev)
         SELECT id, public_uuid, 'An earlier row', 1 FROM entity WHERE id > 900000;
         INSERT INTO entity_successor (entity_id, kind, successor_id, rev)
         SELECT id, 'artist', id - 900000, 1 FROM artist WHERE id > 900000;
         UPDATE artist_image SET artist_id = 900000 + artist_id;",
    );
    assert_eq!(portraits(&library, listener), of_folder);
}
